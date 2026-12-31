use std::collections::HashMap;
use std::ffi::{CStr, CString, c_uint, c_void};
use std::ptr::{null, null_mut};
use std::sync::mpsc::channel;
use std::sync::{Arc, LazyLock, Once, OnceLock};
use std::time::Duration;
use std::{array, fmt, slice};

use anyhow::{Context, anyhow, bail};
use itertools::Itertools;
use nix_store_path::DrvPath;
use serde::Serialize;
use serde::de::DeserializeOwned;
use std::mem::transmute;

pub use anyhow::Result;
use nix_store::copy_nix_str;
pub use nix_store::{
	AddedFile, NixContext, NixErrorKind, PathInfo, ProfileGeneration, Store, StorePath,
	configure_default_store, get_setting, list_generations, set_setting,
};
use tracing::{instrument, warn};

use self::nix_cxx::set_fetcher_setting;
use self::nix_raw::{
	BindingsBuilder as c_bindings_builder, EvalState as c_eval_state, GC_SUCCESS,
	GC_allow_register_threads, GC_get_stack_base, GC_register_my_thread, GC_stack_base,
	GC_thread_is_registered, GC_unregister_my_thread, ListBuilder as c_list_builder, PrimOp,
	PrimOpFun, alloc_primop, alloc_value, bindings_builder_free, bindings_builder_insert,
	c_context, copy_value, eval_state_build, eval_state_builder_load, eval_state_builder_new,
	eval_state_builder_set_eval_setting, expr_eval_from_string, fetchers_settings,
	fetchers_settings_free, fetchers_settings_new, flake_lock, flake_lock_flags,
	flake_lock_flags_add_input_override, flake_lock_flags_free, flake_lock_flags_new,
	flake_lock_flags_set_mode_check, flake_lock_flags_set_mode_virtual,
	flake_lock_flags_set_mode_write_as_needed, flake_reference,
	flake_reference_and_fragment_from_string, flake_reference_parse_flags,
	flake_reference_parse_flags_free, flake_reference_parse_flags_new,
	flake_reference_parse_flags_set_base_directory, flake_settings, flake_settings_free,
	flake_settings_new, gc_now as gc_now_raw, get_attr_byname, get_attr_name_byidx, get_attrs_size,
	get_bool, get_list_byidx, get_list_size, get_string, get_type, has_attr_byname, init_bool,
	init_int, init_primop, init_string, libexpr_init, list_builder_free, list_builder_insert,
	locked_flake, locked_flake_free, locked_flake_get_output_attrs, make_attrs,
	make_bindings_builder, make_list, make_list_builder, realised_string, realised_string_free,
	realised_string_get_buffer_size, realised_string_get_buffer_start,
	realised_string_get_store_path, realised_string_get_store_path_count, register_primop,
	state_free, store_path_name, string_realise, value, value_call, value_decref, value_force,
	value_incref,
};

// Contains macros helpers
mod awaited;
pub mod drv;
mod evaluation;
pub use nix_store::logging;
#[doc(hidden)]
pub mod macros;
mod measure;
pub use measure::{Measured, interrupted};

#[doc(hidden)]
pub mod __macro_support {
	pub use std::collections::hash_map::HashMap;

	pub use anyhow::Context;
	pub use tokio::task::block_in_place;
}
pub mod util;
pub mod watch;

#[allow(
	non_upper_case_globals,
	non_camel_case_types,
	non_snake_case,
	dead_code
)]
mod nix_raw {
	include!(concat!(env!("OUT_DIR"), "/bindings.rs"));
}
#[cxx::bridge]
pub mod nix_cxx {
	unsafe extern "C++" {
		type nix_fetchers_settings;
		type nix_flake_lock_flags;
		include!("nix-eval/src/lib.hh");

		#[allow(clippy::missing_safety_doc)]
		unsafe fn set_lock_flags_use_registries(
			flags: *mut nix_flake_lock_flags,
			follow_setting: bool,
			value: bool,
		);

		#[allow(clippy::missing_safety_doc)]
		unsafe fn set_fetcher_setting(
			settings: *mut nix_fetchers_settings,
			setting: *const c_char,
			value: *const c_char,
		);

		fn on_eval_worker() -> bool;

		type EvalState;
		#[allow(clippy::missing_safety_doc)]
		unsafe fn shut_down_executor(state: *mut EvalState);
		fn stop_at_exit();
	}
	extern "Rust" {
		fn stop_evaluator_at_exit();
	}
}

#[derive(Debug, PartialEq, Eq)]
pub enum NixType {
	Thunk,
	Int,
	Float,
	Bool,
	String,
	Path,
	Null,
	Attrs,
	List,
	Function,
	External,
}
impl NixType {
	fn from_int(c: c_uint) -> Self {
		match c {
			0 => Self::Thunk,
			1 => Self::Int,
			2 => Self::Float,
			3 => Self::Bool,
			4 => Self::String,
			5 => Self::Path,
			6 => Self::Null,
			7 => Self::Attrs,
			8 => Self::List,
			9 => Self::Function,
			10 => Self::External,
			_ => unreachable!("unknown nix type: {c}"),
		}
	}
}

enum FunctorKind {
	Function,
	Functor,
}

pub fn gc_now() {
	unsafe { gc_now_raw() };
}

pub fn gc_register_my_thread() {
	assert_eq!(unsafe { GC_thread_is_registered() }, 0);

	let mut sb = GC_stack_base {
		mem_base: null_mut(),
	};
	let r = unsafe { GC_get_stack_base(&mut sb) };
	if r as u32 != GC_SUCCESS {
		panic!("failed to get thread stack base");
	}
	unsafe { GC_register_my_thread(&sb) };
}
pub fn gc_unregister_my_thread() {
	assert_eq!(unsafe { GC_thread_is_registered() }, 1);

	unsafe { GC_unregister_my_thread() };
}

pub struct ThreadRegisterGuard {}
impl ThreadRegisterGuard {
	#[allow(clippy::new_without_default)]
	pub fn new() -> Self {
		gc_register_my_thread();
		Self {}
	}
}
impl Drop for ThreadRegisterGuard {
	fn drop(&mut self) {
		gc_unregister_my_thread();
	}
}

struct GlobalState {
	// Store should be valid as long as EvalState is valid
	#[allow(dead_code)]
	store: Arc<Store>,
	state: EvalState,
}
impl GlobalState {
	fn new() -> Result<Self> {
		let mut ctx = NixContext::new();
		let store = nix_store::default_store();

		let builder = ctx.run_in_context(|c| unsafe {
			eval_state_builder_new(c.cast(), store.as_ptr().cast())
		})?;
		ctx.run_in_context(|c| unsafe { eval_state_builder_load(c.cast(), builder) })?;
		ctx.run_in_context(|c| unsafe {
			eval_state_builder_set_eval_setting(
				c.cast(),
				builder,
				c"lazy-trees".as_ptr(),
				c"true".as_ptr(),
			)
		})?;
		ctx.run_in_context(|c| unsafe {
			eval_state_builder_set_eval_setting(
				c.cast(),
				builder,
				c"lazy-locks".as_ptr(),
				c"true".as_ptr(),
			)
		})?;
		for (name, value) in EVALUATOR_SETTINGS.get_or_init(Vec::new) {
			ctx.run_in_context(|c| unsafe {
				eval_state_builder_set_eval_setting(
					c.cast(),
					builder,
					name.as_ptr(),
					value.as_ptr(),
				)
			})?;
		}
		let state = ctx
			.run_in_context(|c| unsafe { eval_state_build(c.cast(), builder) })
			.map(EvalState)?;
		#[cfg(feature = "progress")]
		unsafe {
			evaluation::counting::ffi::count_derivations(state.0.cast());
		}

		// Registered after the destructors of nix's statics, so it runs before them.
		nix_cxx::stop_at_exit();

		Ok(Self { store, state })
	}
}

static EVALUATOR_SETTINGS: OnceLock<Vec<(&'static CStr, &'static CStr)>> = OnceLock::new();

pub fn configure_evaluator(settings: &[(&'static CStr, &'static CStr)]) -> Result<()> {
	EVALUATOR_SETTINGS
		.set(settings.to_vec())
		.map_err(|_| anyhow!("the evaluator is already configured or in use"))
}

static GLOBAL_STATE: LazyLock<GlobalState> =
	LazyLock::new(|| GlobalState::new().expect("global state init shouldn't fail"));

/// Interrupts what nix still evaluates on its worker threads, and waits for them to end. Does nothing
/// if nothing was evaluated, or if it was called before. Nothing can be evaluated afterwards.
///
/// Nix notices the interruption only at some steps, such as when it needs a value that another thread
/// computes, and not inside a primop. So this can take a while, and must not be called from a primop.
///
/// The same happens by itself when the process exits, except that it then waits for 5 seconds at most.
pub fn stop_evaluator() {
	static STOPPED: Once = Once::new();
	if let Some(global) = LazyLock::get(&GLOBAL_STATE) {
		STOPPED.call_once(|| unsafe { nix_cxx::shut_down_executor(global.state.0.cast()) });
	}
}

const EXIT_GRACE: Duration = Duration::from_secs(5);

/// Suspended fibers must not be left to the destructors of nix's statics, which abort on them. They
/// are gone as soon as the shutdown begins, so a stuck worker doesn't have to keep the process.
fn stop_evaluator_at_exit() {
	let (stopped, done) = channel::<()>();
	let stopping = std::thread::Builder::new().spawn(move || {
		stop_evaluator();
		drop(stopped);
	});
	if stopping.is_ok() {
		let _ = done.recv_timeout(EXIT_GRACE);
	}
}

pub(crate) fn with_default_context<T>(
	f: impl FnOnce(*mut c_context, *mut c_eval_state) -> T,
) -> Result<T> {
	let state = GLOBAL_STATE.state.0;
	nix_store::with_context(|c| f(c.cast(), state))
}

pub(crate) fn with_evaluation<T>(
	f: impl FnOnce(*mut c_context, *mut c_eval_state) -> T,
) -> Result<T> {
	let _evaluation = evaluation::Evaluation::enter();
	with_default_context(f)
}

pub struct FetchSettings(*mut fetchers_settings);
impl FetchSettings {
	pub fn new() -> Self {
		Self::try_new().expect("allocation should not fail")
	}
	fn try_new() -> Result<Self> {
		with_default_context(|c, _| unsafe { fetchers_settings_new(c) }).map(Self)
	}
	pub fn set(&mut self, setting: &CStr, value: &CStr) {
		unsafe {
			set_fetcher_setting(self.0.cast(), setting.as_ptr(), value.as_ptr());
		};
	}
}
unsafe impl Send for FetchSettings {}
unsafe impl Sync for FetchSettings {}

impl Default for FetchSettings {
	fn default() -> Self {
		Self::new()
	}
}

impl Drop for FetchSettings {
	fn drop(&mut self) {
		unsafe { fetchers_settings_free(self.0) };
	}
}
pub struct FlakeSettings(*mut flake_settings);
impl FlakeSettings {
	pub fn new() -> Result<Self> {
		with_default_context(|c, _| unsafe { flake_settings_new(c) }).map(Self)
	}
}
unsafe impl Send for FlakeSettings {}
unsafe impl Sync for FlakeSettings {}
impl Drop for FlakeSettings {
	fn drop(&mut self) {
		unsafe {
			flake_settings_free(self.0);
		}
	}
}

pub struct FlakeReferenceParseFlags(*mut flake_reference_parse_flags);
impl FlakeReferenceParseFlags {
	pub fn new(settings: &FlakeSettings) -> Result<Self> {
		with_default_context(|c, _| unsafe { flake_reference_parse_flags_new(c, settings.0) })
			.map(Self)
	}
	pub fn set_base_dir(&mut self, dir: &str) -> Result<()> {
		with_default_context(|c, _| {
			unsafe {
				flake_reference_parse_flags_set_base_directory(
					c,
					self.0,
					dir.as_ptr().cast(),
					dir.len(),
				)
			};
		})
	}
}
impl Drop for FlakeReferenceParseFlags {
	fn drop(&mut self) {
		unsafe {
			flake_reference_parse_flags_free(self.0);
		}
	}
}
pub struct FlakeLockFlags(*mut flake_lock_flags);
impl FlakeLockFlags {
	pub fn new(settings: &FlakeSettings) -> Result<Self> {
		let o = with_default_context(|c, _| unsafe { flake_lock_flags_new(c, settings.0) })
			.map(Self)?;
		with_default_context(|c, _| unsafe { flake_lock_flags_set_mode_check(c, o.0) })?;

		Ok(o)
	}
	pub fn set_mode_virtual(&mut self) -> Result<()> {
		with_default_context(|c, _| unsafe { flake_lock_flags_set_mode_virtual(c, self.0) })?;
		Ok(())
	}
	pub fn set_mode_write_as_needed(&mut self) -> Result<()> {
		with_default_context(|c, _| unsafe {
			flake_lock_flags_set_mode_write_as_needed(c, self.0)
		})?;
		Ok(())
	}
	pub fn set_use_registries(&mut self, use_registries: Option<bool>) {
		unsafe {
			nix_cxx::set_lock_flags_use_registries(
				self.0.cast(),
				use_registries.is_none(),
				use_registries.unwrap_or(false),
			);
		}
	}
	pub fn add_input_override(&mut self, input_path: &str, flake: &FlakeReference) -> Result<()> {
		let input_path = CString::new(input_path).context("input path contains a NUL byte")?;
		self.set_mode_virtual()?;
		with_default_context(|c, _| unsafe {
			flake_lock_flags_add_input_override(c, self.0, input_path.as_ptr(), flake.0)
		})?;
		Ok(())
	}
}
impl Drop for FlakeLockFlags {
	fn drop(&mut self) {
		unsafe {
			flake_lock_flags_free(self.0);
		}
	}
}

pub fn eval_store() -> Arc<Store> {
	nix_store::default_store()
}

#[repr(transparent)]
pub struct EvalState(*mut c_eval_state);
unsafe impl Send for EvalState {}
unsafe impl Sync for EvalState {}

impl Drop for EvalState {
	fn drop(&mut self) {
		unsafe {
			state_free(self.0);
		}
	}
}

pub struct FlakeReference(*mut flake_reference);
impl FlakeReference {
	#[instrument(name = "new-flake-reference", skip(flake, parse, fetch))]
	pub fn new(
		s: &str,
		flake: &FlakeSettings,
		parse: &FlakeReferenceParseFlags,
		fetch: &FetchSettings,
	) -> Result<(Self, String)> {
		let mut out = null_mut();
		let mut fragment = String::new();
		// let fetch_settings = fetcher_settings;
		with_default_context(|c, _| unsafe {
			flake_reference_and_fragment_from_string(
				c,
				fetch.0,
				flake.0,
				parse.0,
				s.as_ptr().cast(),
				s.len(),
				&mut out,
				Some(copy_nix_str),
				(&raw mut fragment).cast(),
			)
		})?;
		assert!(!out.is_null());

		Ok((Self(out), fragment))
	}
	#[instrument(name = "lock-flake", skip(self, fetch, flake, lock))]
	pub fn lock(
		&mut self,
		fetch: &FetchSettings,
		flake: &FlakeSettings,
		lock: &FlakeLockFlags,
	) -> Result<LockedFlake> {
		with_evaluation(|c, es| unsafe { flake_lock(c, fetch.0, flake.0, es, lock.0, self.0) })
			.map(LockedFlake)
	}
}
unsafe impl Send for FlakeReference {}
unsafe impl Sync for FlakeReference {}

pub struct LockedFlake(*mut locked_flake);
impl LockedFlake {
	pub fn get_attrs(&self, settings: &mut FlakeSettings) -> Result<Value> {
		with_evaluation(|c, es| unsafe { locked_flake_get_output_attrs(c, settings.0, es, self.0) })
			.map(Value)
	}
}
unsafe impl Send for LockedFlake {}
unsafe impl Sync for LockedFlake {}
impl Drop for LockedFlake {
	fn drop(&mut self) {
		unsafe {
			locked_flake_free(self.0);
		};
	}
}

type FieldName = [u8; 64];
fn init_field_name(v: &str) -> FieldName {
	let mut f = [0; 64];
	assert!(v.len() < 64, "max field name is 63 chars");
	assert!(
		v.bytes().all(|v| v != 0),
		"nul bytes are unsupported in field name"
	);
	f[0..v.len()].copy_from_slice(v.as_bytes());
	f
}

pub struct RealisedString(*mut realised_string);
impl fmt::Debug for RealisedString {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		self.as_str().fmt(f)
	}
}

impl RealisedString {
	pub fn as_str(&self) -> &str {
		let len = unsafe { realised_string_get_buffer_size(self.0) };
		let data: *const u8 = unsafe { realised_string_get_buffer_start(self.0) }.cast();
		let data = unsafe { slice::from_raw_parts(data, len) };
		std::str::from_utf8(data).expect("non-utf8 strings not supported")
	}
	pub fn path_count(&self) -> usize {
		unsafe { realised_string_get_store_path_count(self.0) }
	}
	pub fn path(&self, i: usize) -> String {
		assert!(i < self.path_count());
		let path = unsafe { realised_string_get_store_path(self.0, i) };
		let mut err_out = String::new();
		unsafe { store_path_name(path, Some(copy_nix_str), (&raw mut err_out).cast()) };
		err_out
	}
}

unsafe impl Send for RealisedString {}
impl Drop for RealisedString {
	fn drop(&mut self) {
		unsafe { realised_string_free(self.0) }
	}
}

#[repr(transparent)]
pub struct Value(*mut value);

unsafe impl Send for Value {}
unsafe impl Sync for Value {}

pub trait AsFieldName {
	fn as_field_name<T>(&self, v: impl FnOnce(FieldName) -> Result<T>) -> Result<T>;
	fn to_field_name(&self) -> Result<String>;
}
impl AsFieldName for Value {
	fn as_field_name<T>(&self, v: impl FnOnce(FieldName) -> Result<T>) -> Result<T> {
		let f = self.to_string()?;
		v(init_field_name(&f))
	}
	fn to_field_name(&self) -> Result<String> {
		self.to_string()
	}
}
impl<E> AsFieldName for E
where
	E: AsRef<str>,
{
	fn as_field_name<T>(&self, v: impl FnOnce(FieldName) -> Result<T>) -> Result<T> {
		let f = self.as_ref();
		v(init_field_name(f))
	}
	fn to_field_name(&self) -> Result<String> {
		Ok(self.as_ref().to_owned())
	}
}

struct AttrsBuilder(*mut c_bindings_builder);
impl AttrsBuilder {
	fn new(capacity: usize) -> Self {
		with_default_context(|c, es| unsafe { make_bindings_builder(c, es, capacity) })
			.map(Self)
			.expect("alloc should not fail")
	}
	fn insert(&mut self, k: &impl AsFieldName, v: Value) {
		k.as_field_name(|name| {
			with_default_context(|c, _| unsafe {
				bindings_builder_insert(c, self.0, name.as_ptr().cast(), v.0);
				// bindings_builder_insert doesn't do incref
			})
		})
		.expect("builder insert shouldn't fail");
	}
}
impl Drop for AttrsBuilder {
	fn drop(&mut self) {
		unsafe { bindings_builder_free(self.0) };
	}
}

struct ListBuilder(*mut c_list_builder, c_uint);
impl ListBuilder {
	fn new(capacity: usize) -> Self {
		with_default_context(|c, es| unsafe { make_list_builder(c, es, capacity) })
			.map(|l| Self(l, 0))
			.expect("alloc should not fail")
	}
}
impl ListBuilder {
	fn push(&mut self, v: Value) {
		with_default_context(|c, _| unsafe {
			list_builder_insert(
				c,
				self.0,
				{
					let v = self.1;
					self.1 += 1;
					v
				},
				v.0,
			)
		})
		.expect("list insert shouldn't fail");
	}
}
impl Drop for ListBuilder {
	fn drop(&mut self) {
		unsafe { list_builder_free(self.0) };
	}
}

impl Value {
	pub fn new_primop(v: NativeFn) -> Self {
		let out = Self::new_uninit();
		with_default_context(|c, _| unsafe { init_primop(c, out.0, v.0) })
			.expect("primop initialization should not fail");
		out
	}
	pub fn new_attrs(v: HashMap<&str, Value>) -> Self {
		let out = Self::new_uninit();
		let mut b = AttrsBuilder::new(v.len());
		for (k, v) in v {
			b.insert(&k, v);
		}
		with_default_context(|c, _| unsafe { make_attrs(c, out.0, b.0) })
			.expect("attrs initialization should not fail");

		out
	}
	fn new_list<T: Into<Self>>(v: Vec<T>) -> Self {
		let out = Self::new_uninit();
		let mut b = ListBuilder::new(v.len());
		for v in v {
			b.push(v.into());
		}
		with_default_context(|c, _| unsafe { make_list(c, b.0, out.0) })
			.expect("list initialization should not fail");

		out
	}
	fn new_uninit() -> Self {
		let out = with_default_context(|c, es| unsafe { alloc_value(c, es) })
			.expect("value allocation should not fail");
		Self(out)
	}
	pub fn new_str(v: &str) -> Self {
		let s = CString::new(v).expect("string should not contain NULs");
		let out = Self::new_uninit();
		// String is copied, `s` is free to be dropped
		with_default_context(|c, _| unsafe { init_string(c, out.0, s.as_ptr()) })
			.expect("string initialization should not fail");
		out
	}
	pub fn new_int(i: i64) -> Self {
		let out = Self::new_uninit();
		with_default_context(|c, _| unsafe { init_int(c, out.0, i) })
			.expect("int initialization should not fail");
		out
	}
	pub fn new_bool(v: bool) -> Self {
		let out = Self::new_uninit();
		with_default_context(|c, _| unsafe { init_bool(c, out.0, v) })
			.expect("bool initialization should not fail");
		out
	}
	// TODO: As far as I can see, there is no way to get Thunks from nix public C api, so this function is useless
	// fn force(&mut self, st: &mut EvalState) -> Result<()> {
	// 	with_evaluation(|c, _| unsafe { value_force(c, st.0, self.0) })?;
	// 	Ok(())
	// }
	pub fn type_of(&self) -> NixType {
		let ty = with_default_context(|c, _| unsafe { get_type(c, self.0) })
			.expect("get_type should not fail");
		NixType::from_int(ty)
	}
	fn force(&self) -> Result<()> {
		with_default_context(|c, es| unsafe { value_force(c, es, self.0) })?;
		Ok(())
	}
	pub fn to_string(&self) -> Result<String> {
		let ty = self.type_of();
		if !matches!(ty, NixType::String) {
			bail!("unexpected type: {ty:?}, expected string");
		}
		let mut str_out = String::new();
		with_default_context(|c, _| unsafe {
			get_string(c, self.0, Some(copy_nix_str), (&raw mut str_out).cast())
		})?;

		Ok(str_out)
	}
	pub fn to_bool(&self) -> Result<bool> {
		let ty = self.type_of();
		if !matches!(ty, NixType::Bool) {
			bail!("unexpected type: {ty:?}, expected bool");
		}
		with_default_context(|c, _| unsafe { get_bool(c, self.0) })
	}
	pub fn to_realised_string(&self) -> Result<RealisedString> {
		with_evaluation(|c, es| unsafe { string_realise(c, es, self.0, false) }).map(RealisedString)

		// let store_paths = unsafe { nix_raw::realised_string_get_store_path_count(str) };
		// for i in 0..store_paths {
		// 	let store_path = unsafe { nix_raw::realised_string_get_store_path(str, i) };
		// 	nix_raw::store_path_name(store_path, callback, user_data);
		// }
		// dbg!(store_paths);
		// todo!();
	}

	pub fn has_field(&self, field: &str) -> Result<bool> {
		if !matches!(self.type_of(), NixType::Attrs) {
			bail!("invalid type: expected attrs");
		}

		let f = init_field_name(field);
		with_default_context(|c, es| unsafe { has_attr_byname(c, self.0, es, f.as_ptr().cast()) })
	}
	// pub fn derivation_path(&self) {
	// 	nix_raw::real
	// }
	pub fn list_fields(&self) -> Result<Vec<String>> {
		if !matches!(self.type_of(), NixType::Attrs) {
			bail!("invalid type: expected attrs");
		}

		let len = with_default_context(|c, _| unsafe { get_attrs_size(c, self.0) })?;
		let mut out = Vec::with_capacity(len as usize);

		for i in 0..len {
			let name =
				with_default_context(|c, es| unsafe { get_attr_name_byidx(c, self.0, es, i) })?;
			let c = unsafe { CStr::from_ptr(name) };
			out.push(c.to_str().expect("nix field names are utf-8").to_owned());
		}
		Ok(out)
	}
	pub fn list_size(&self) -> Result<usize> {
		if !matches!(self.type_of(), NixType::List) {
			bail!("invalid type: expected list");
		}
		Ok(with_default_context(|c, _| unsafe { get_list_size(c, self.0) })? as usize)
	}
	pub fn get_elem(&self, v: usize) -> Result<Self> {
		if !matches!(self.type_of(), NixType::List) {
			bail!("invalid type: expected list");
		}
		let len = with_default_context(|c, _| unsafe { get_list_size(c, self.0) })? as usize;
		if v >= len {
			bail!("oob list get: {v} >= {len}");
		}

		with_default_context(|c, es| unsafe { get_list_byidx(c, self.0, es, v as u32) }).map(Self)
	}
	pub fn attrs_update(self, other: Value /*, ignore_errors: bool*/) -> Result<Self> {
		let attrs_update_fn = Self::eval("a: b: a // b")?;

		attrs_update_fn
			.call(self)?
			.call(other)
			.context("attrs update")
	}
	pub fn get_field(&self, name: impl AsFieldName) -> Result<Self> {
		if !matches!(self.type_of(), NixType::Attrs) {
			bail!("invalid type: expected attrs");
		}

		name.as_field_name(|name| {
			with_evaluation(|c, es| unsafe { get_attr_byname(c, self.0, es, name.as_ptr().cast()) })
				.map(Self)
		})
		.with_context(|| format!("getting field {:?}", name.to_field_name()))
	}
	pub fn call(&self, v: Value) -> Result<Self> {
		let kind = self
			.functor_kind()
			.ok_or_else(|| anyhow!("can only call function or functor"))?;

		let function = match kind {
			FunctorKind::Function => self.clone(),
			FunctorKind::Functor => {
				let f = self
					.get_field("__functor")
					.context("getting functor value")?;
				assert_eq!(
					f.type_of(),
					NixType::Function,
					"invalid functor encountered"
				);
				f
			}
		};

		let out = Value::new_uninit();
		with_evaluation(|c, es| unsafe { value_call(c, es, function.0, v.0, out.0) })?;

		Ok(out)
	}
	pub fn eval(v: &str) -> Result<Self> {
		let s = CString::new(v).expect("expression shouldn't have internal NULs");
		let out = Self::new_uninit();
		with_evaluation(|c, es| unsafe {
			expr_eval_from_string(c, es, s.as_ptr(), c"/root".as_ptr(), out.0)
		})?;
		Ok(out)
	}
	fn for_output(&self, output: &str) -> Result<Self> {
		if !self.is_derivation() {
			bail!("expected derivation to build")
		}
		let output_name = self
			.get_field("outputName")
			.context("getting output name field")?
			.to_string()?;
		if output_name == output {
			return Ok(self.clone());
		}
		let out = self.get_field(output).context("getting target output")?;
		if !out.is_derivation() {
			bail!("unknown output: {output}");
		}
		Ok(out)
	}

	/// The derivation path backing an output, without realising anything.
	pub fn drv_path(&self, output: &str) -> Result<DrvPath> {
		let path = self
			.for_output(output)?
			.get_field("drvPath")
			.context("getting drvPath")?
			.to_string()?;
		Ok(DrvPath::parse(&path)?)
	}

	pub fn as_json<T: DeserializeOwned>(&self) -> Result<T> {
		let to_json = Self::eval("builtins.toJSON")?;
		let s = to_json.call(self.clone())?.to_string()?;
		Ok(serde_json::from_str(&s)?)
	}
	pub fn serialized<T: Serialize>(v: &T) -> Result<Self> {
		Self::eval(&nixlike::serialize(v)?)
	}

	// Convert to string/evaluate derivations/etc
	// fn to_string_weak(&self) -> Result<String> {
	// 	// TODO: For now, it works exactly like to_string, see the comment for fn force()
	// 	self.to_string()
	// }

	pub fn is_derivation(&self) -> bool {
		if !matches!(self.type_of(), NixType::Attrs) {
			return false;
		}
		let Some(ty) = self.get_field("type").ok() else {
			return false;
		};
		matches!(ty.to_string().as_deref(), Ok("derivation"))
	}
	fn functor_kind(&self) -> Option<FunctorKind> {
		match self.type_of() {
			NixType::Attrs => self
				.has_field("__functor")
				.expect("has_field shouldn't fail for attrs")
				.then_some(FunctorKind::Functor),
			NixType::Function => Some(FunctorKind::Function),
			_ => None,
		}
	}
	pub fn is_function(&self) -> bool {
		self.functor_kind().is_some()
	}
	pub fn is_null(&self) -> bool {
		matches!(self.type_of(), NixType::Null)
	}
	pub fn is_string(&self) -> bool {
		matches!(self.type_of(), NixType::String)
	}
	pub fn is_attrs(&self) -> bool {
		matches!(self.type_of(), NixType::Attrs)
	}
}

impl From<String> for Value {
	fn from(value: String) -> Self {
		Value::new_str(&value)
	}
}
impl From<bool> for Value {
	fn from(value: bool) -> Self {
		Value::new_bool(value)
	}
}
impl From<&str> for Value {
	fn from(value: &str) -> Self {
		Value::new_str(value)
	}
}
impl<T> From<Vec<T>> for Value
where
	T: Into<Value>,
{
	fn from(value: Vec<T>) -> Self {
		Value::new_list(value)
	}
}

impl Clone for Value {
	fn clone(&self) -> Self {
		with_default_context(|c, _| unsafe { value_incref(c, self.0) })
			.expect("value incref should not fail");
		Self(self.0)
	}
}
impl Drop for Value {
	fn drop(&mut self) {
		with_default_context(|c, _| unsafe { value_decref(c, self.0) })
			.expect("value drop should not fail");
	}
}

static TOKIO_FOR_NIX: OnceLock<Arc<tokio::runtime::Runtime>> = OnceLock::new();

pub fn init_libraries() {
	unsafe { GC_allow_register_threads() };

	nix_store::init();
	NixContext::new()
		.run_in_context(|c| unsafe { libexpr_init(c.cast()) })
		.expect("expr init should not fail");
}

pub fn init_tokio_for_nix(tokio: Arc<tokio::runtime::Runtime>) {
	TOKIO_FOR_NIX
		.set(tokio)
		.expect("tokio for nix should only be initialized once");
}

pub fn await_in_nix<F: Send + 'static>(f: impl Future<Output = F> + Send + 'static) -> F {
	// It should be possible to do Handle::current(), but some of the planned features don't work well with that
	let runtime = TOKIO_FOR_NIX
		.get()
		.expect("init_tokio_for_nix was not called");
	if nix_cxx::on_eval_worker() {
		return awaited::suspended(move || runtime.block_on(f));
	}
	std::thread::spawn(move || {
		let _gc = ThreadRegisterGuard::new();
		runtime.block_on(f)
	})
	.join()
	.expect("await_in_nix inner thread panicked")
}

unsafe extern "C" fn nix_primop_closure_adapter<const N: usize>(
	user_data: *mut c_void,
	mut context: *mut c_context,
	state: *mut nix_raw::EvalState,
	args: *mut *mut value,
	ret: *mut value,
) {
	let user_closure: &UserClosure<N> = unsafe { &*user_data.cast_const().cast() };
	let args: [&Value; N] = array::from_fn(|i| {
		let v: &mut Value = unsafe { &mut *args.add(i).cast() };
		v as &Value
	});
	let ctx: &mut NixContext = unsafe { transmute(&mut context) };

	let state: &EvalState = unsafe { std::mem::transmute(&state) };

	match user_closure(state, args) {
		Ok(v) => {
			unsafe { copy_value(context, ret, v.0) };
		}
		Err(e) => {
			ctx.set_err(e);
		}
	}
}

type UserClosure<const N: usize> = Box<dyn Fn(&EvalState, [&Value; N]) -> Result<Value>>;

pub struct NativeFn(*mut PrimOp);
impl NativeFn {
	pub fn new<const N: usize>(
		name: &'static CStr,
		doc: &'static CStr,
		args: [&'static CStr; N],
		f: impl Fn(&EvalState, [&Value; N]) -> Result<Value> + 'static,
	) -> Self {
		// Double-boxing to make it thin pointer, as vtable gets outside of first Box
		let closure: Box<UserClosure<N>> = Box::new(Box::new(f));
		let f: PrimOpFun = Some(nix_primop_closure_adapter::<N>);
		let mut args = args.into_iter().map(|v| v.as_ptr()).collect_vec();
		args.push(null());
		let args = args.as_mut_ptr();
		let primop = unsafe {
			alloc_primop(
				null_mut(),
				f,
				N as i32,
				name.as_ptr(),
				args,
				doc.as_ptr(),
				Box::into_raw(closure).cast(),
			)
		};

		assert!(!primop.is_null(), "primop allocation should not fail");

		Self(primop)
	}
	pub fn register(self) {
		unsafe { register_primop(null_mut(), self.0) };
	}
}

#[cfg(test)]
extern crate self as nix_eval;
#[cfg(test)]
#[path = "../tests/common/mod.rs"]
mod common;

#[test_log::test]
fn test_input_override() -> Result<()> {
	let Some(_store) = common::alone("test_input_override") else {
		return Ok(());
	};
	let _guard = (unsafe { GC_thread_is_registered() } == 0).then(ThreadRegisterGuard::new);
	let dir = tempfile::tempdir()?;
	let flake = |name: &str, body: &str| -> Result<camino::Utf8PathBuf> {
		let path = camino::Utf8PathBuf::try_from(dir.path().join(name))?;
		std::fs::create_dir(&path)?;
		std::fs::write(path.join("flake.nix"), body)?;
		Ok(path)
	};
	let original = flake("original", r#"{ outputs = _: { value = "original"; }; }"#)?;
	let replacement = flake(
		"replacement",
		r#"{ outputs = _: { value = "replacement"; }; }"#,
	)?;
	let root = flake(
		"root",
		&format!(
			r#"{{ inputs.dep.url = "path:{original}"; outputs = {{ dep, ... }}: {{ value = dep.value; }}; }}"#
		),
	)?;

	let fetch = FetchSettings::new();
	let settings = FlakeSettings::new()?;
	let parse = FlakeReferenceParseFlags::new(&settings)?;
	let value_with = |overrides: &[(&str, &camino::Utf8Path)]| -> Result<String> {
		let (mut flake, _) =
			FlakeReference::new(&format!("path:{root}"), &settings, &parse, &fetch)?;
		let mut lock = FlakeLockFlags::new(&settings)?;
		lock.set_mode_virtual()?;
		for (input, path) in overrides {
			let (with, _) =
				FlakeReference::new(&format!("path:{path}"), &settings, &parse, &fetch)?;
			lock.add_input_override(input, &with)?;
		}
		let attrs = flake
			.lock(&fetch, &settings, &lock)?
			.get_attrs(&mut FlakeSettings::new()?)?;
		Ok(nix_go_json!(attrs.value))
	};

	assert_eq!(value_with(&[])?, "original");
	assert_eq!(value_with(&[("dep", &replacement)])?, "replacement");
	Ok(())
}

#[test_log::test]
fn test_native() -> Result<()> {
	let Some(_store) = common::alone("test_native") else {
		return Ok(());
	};
	NativeFn::new(
		c"__uppercaseSuffix2",
		c"make string uppercase and add suffix",
		[c"str", c"suffix"],
		|_, [str, suffix]: [&Value; 2]| {
			let str = str.to_string()?;
			let suffix = suffix.to_string()?;
			Ok(Value::new_str(&format!("{}{suffix}", str.to_uppercase())))
		},
	)
	.register();

	let mut fetch_settings = FetchSettings::new();
	fetch_settings.set(c"warn-dirty", c"false");

	let manifest = format!("git+file://{}/../../", env!("CARGO_MANIFEST_DIR"));
	let flake = FlakeSettings::new()?;
	let parse = FlakeReferenceParseFlags::new(&flake)?;
	let (mut r, _) = FlakeReference::new(&manifest, &flake, &parse, &fetch_settings)?;
	let lock = FlakeLockFlags::new(&flake)?;
	let locked = r.lock(&fetch_settings, &flake, &lock)?;
	let attrs = locked.get_attrs(&mut FlakeSettings::new()?)?;

	let builtins = Value::eval("builtins")?;
	assert_eq!(builtins.type_of(), NixType::Attrs);

	assert_eq!(attrs.type_of(), NixType::Attrs);
	let test_data = nix_go!(attrs.testData);

	let test_string: String = nix_go_json!(test_data.testString);
	assert_eq!(test_string, "hello");

	let s = nix_go!(attrs.devShells["x86_64-linux"].default.drvPath);
	let s = CString::new(s.to_string()?).expect("path str is cstring");

	let uppercase_suffix = Value::new_primop(NativeFn::new(
		c"uppercase_suffix",
		c"make string uppercase and add suffix",
		[c"str", c"suffix"],
		|es, [str, suffix]: [&Value; 2]| {
			let str = str.to_string()?;
			let suffix = suffix.to_string()?;
			Ok(Value::new_str(&format!("{}{suffix}", str.to_uppercase())))
		},
	));

	let test_result: String = nix_go_json!(test_data.testPrimop(uppercase_suffix));
	assert_eq!(test_result, "PREFIX_BODY_SUFFIX");
	let test_result: String = nix_go_json!(builtins.uppercaseSuffix2("test")("suffix"));
	assert_eq!(test_result, "TESTsuffix");

	let drv_path = nix_go!(attrs.devShells["x86_64-linux"].default.drvPath).to_string()?;
	let graph = nix_drv::DrvGraph::resolve(&DrvPath::parse(&drv_path)?)?;
	eprintln!("dev shell dependency graph: {} nodes", graph.nodes.len());
	for (path, node) in &graph.nodes {
		if !node.input_drvs.is_empty() {
			eprintln!("  {} ({} deps)", node.name, node.input_drvs.len());
		}
	}

	Ok(())
}

// pub struct GcAlloc;
// unsafe impl GlobalAlloc for GcAlloc {
// 	unsafe fn alloc(&self, l: Layout) -> *mut u8 {
// 		let ptr = unsafe { GC_malloc(l.size()) };
// 		ptr.cast()
// 	}
// 	unsafe fn dealloc(&self, ptr: *mut u8, _: Layout) {
// 		// unsafe { GC_free(ptr.cast()) };
// 	}
//
// 	unsafe fn realloc(&self, ptr: *mut u8, _: Layout, new_size: usize) -> *mut u8 {
// 		let ptr = unsafe { GC_realloc(ptr.cast(), new_size) };
// 		ptr.cast()
// 	}
// }
//
// #[global_allocator]
// static GC: GcAlloc = GcAlloc;
