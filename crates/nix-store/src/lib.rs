use std::borrow::Cow;
use std::ffi::{CStr, CString, c_char, c_int, c_uint, c_void};
use std::ptr::null_mut;
use std::slice;
use std::sync::{Arc, LazyLock, OnceLock};

use anyhow::{Context as _, Result, anyhow, bail};
use camino::{Utf8Path, Utf8PathBuf};
use itertools::Itertools as _;
use tracing::{instrument, warn};

use self::logging::{ErrorInfoBuilder, nix_logging_cxx};
use self::raw::{
	Store as c_store, StorePath as c_store_path, c_context, c_context_create, c_context_free,
	clear_err, err_NIX_ERR_KEY, err_NIX_ERR_NIX_ERROR, err_NIX_ERR_OVERFLOW, err_NIX_ERR_UNKNOWN,
	err_NIX_OK, err_code, err_info_msg, err_msg, libstore_init, libutil_init, set_err_msg,
	setting_get, setting_set, store_copy_closure, store_free, store_open, store_parse_path,
	store_path_free,
};

mod dev_env;
pub mod logging;

pub use self::dev_env::{DevEnv, Variable, decode_dev_env};

#[allow(
	non_upper_case_globals,
	non_camel_case_types,
	non_snake_case,
	dead_code
)]
pub mod raw {
	include!(concat!(env!("OUT_DIR"), "/bindings.rs"));
}

#[cxx::bridge]
mod store_cxx {
	struct AddFileToStoreResult {
		error: String,
		store_path: String,
		hash: String,
	}
	struct CxxProfileGeneration {
		id: u64,
		store_path: String,
		creation_time_unix: i64,
		current: bool,
	}
	struct CxxListGenerationsResult {
		error: String,
		generations: Vec<CxxProfileGeneration>,
	}
	struct CxxBuildResult {
		error: String,
		outputs: Vec<String>,
	}
	struct CxxEnvDerivation {
		error: String,
		drv_path: String,
	}
	struct CxxPathInfo {
		error: String,
		nar_hash: String,
		nar_size: u64,
		references: Vec<String>,
		sigs: Vec<String>,
	}
	unsafe extern "C++" {
		type Store;
		include!("nix-store/src/store.hh");

		#[allow(clippy::missing_safety_doc)]
		unsafe fn switch_profile(store: *mut Store, profile: &str, store_path: &str) -> String;

		#[allow(clippy::missing_safety_doc)]
		unsafe fn add_perm_root(store: *mut Store, store_path: &str, link: &str) -> String;

		fn show_config() -> String;

		#[allow(clippy::missing_safety_doc)]
		unsafe fn env_derivation(
			store: *mut Store,
			drv_path: &str,
			script: &str,
		) -> CxxEnvDerivation;

		#[allow(clippy::missing_safety_doc)]
		unsafe fn sign_closure(store: *mut Store, store_path: &str, key_file: &str) -> String;

		#[allow(clippy::missing_safety_doc)]
		unsafe fn add_file_to_store(
			store: *mut Store,
			name: &str,
			path: &str,
		) -> AddFileToStoreResult;

		fn list_generations(profile_path: &str) -> CxxListGenerationsResult;

		#[allow(clippy::missing_safety_doc)]
		unsafe fn build_drv_outputs(
			store: *mut Store,
			drv_path: &str,
			output_names_joined: &str,
		) -> CxxBuildResult;

		#[allow(clippy::missing_safety_doc)]
		unsafe fn substitute_paths(store: *mut Store, paths_joined: &str) -> CxxBuildResult;

		#[allow(clippy::missing_safety_doc)]
		unsafe fn is_valid_path(store: *mut Store, path: &str) -> bool;

		#[allow(clippy::missing_safety_doc)]
		unsafe fn query_path_info(store: *mut Store, path: &str) -> CxxPathInfo;

		#[allow(clippy::missing_safety_doc)]
		unsafe fn add_temp_root(store: *mut Store, path: &str) -> String;

		#[allow(clippy::missing_safety_doc)]
		unsafe fn compute_closure(store: *mut Store, path: &str) -> CxxBuildResult;

		#[allow(clippy::missing_safety_doc)]
		unsafe fn nar_from_path(
			store: *mut Store,
			path: &str,
			sink_data: usize,
			sink: fn(usize, &[u8]) -> bool,
		) -> String;

		fn enter_private_mount_namespace();
	}
}

#[derive(Debug)]
#[repr(i32)]
pub enum NixErrorKind {
	Unknown = err_NIX_ERR_UNKNOWN,
	Overflow = err_NIX_ERR_OVERFLOW,
	Key = err_NIX_ERR_KEY,
	Generic = err_NIX_ERR_NIX_ERROR,
}
impl NixErrorKind {
	fn from_int(v: c_int) -> Option<Self> {
		Some(match v {
			0 => return None,
			raw::err_NIX_ERR_UNKNOWN => Self::Unknown,
			raw::err_NIX_ERR_OVERFLOW => Self::Overflow,
			raw::err_NIX_ERR_KEY => Self::Key,
			raw::err_NIX_ERR_NIX_ERROR => Self::Generic,
			_ => {
				debug_assert!(false, "unexpected nix error kind: {v}");
				Self::Unknown
			}
		})
	}
}

#[repr(transparent)]
pub struct NixContext(*mut c_context);
impl NixContext {
	pub fn set_err_raw(&mut self, err: NixErrorKind, msg: &CStr) {
		unsafe { set_err_msg(self.0, err as c_int, msg.as_ptr()) };
	}
	pub fn set_err(&mut self, err: anyhow::Error) {
		let fmt = format!("{err:?}").replace("\0", "\\0");
		self.set_err_raw(
			NixErrorKind::Generic,
			&CString::new(fmt).expect("NUL bytes were just replaced"),
		);
	}
	pub fn new() -> Self {
		let ctx = unsafe { c_context_create() };
		Self(ctx)
	}
	pub fn as_ptr(&self) -> *mut c_context {
		self.0
	}
	fn error_kind(&self) -> Option<NixErrorKind> {
		let code = unsafe { err_code(self.0) };
		NixErrorKind::from_int(code)
	}
	fn error<'t>(&self) -> Option<(Cow<'t, str>, Option<Box<ErrorInfoBuilder>>)> {
		if let NixErrorKind::Generic = self.error_kind()? {
			let ei = unsafe { nix_logging_cxx::extract_error_info(self.0) };
			let mut err_out = String::new();
			unsafe {
				err_info_msg(
					null_mut(),
					self.0,
					Some(copy_nix_str),
					(&raw mut err_out).cast(),
				)
			};
			return Some((Cow::Owned(err_out), Some(ei)));
		};

		// TODO: Can throw error (resulting in panic) if unable to retrieve error. Should be able to resolve by passing context as a first argument,
		// but it looks ugly
		let str = unsafe { err_msg(null_mut(), self.0, null_mut()) };
		Some((unsafe { CStr::from_ptr(str) }.to_string_lossy(), None))
	}
	fn clean_err(&mut self) {
		unsafe {
			clear_err(self.0);
		}
	}

	fn bail_if_error(&self) -> Result<()> {
		if let Some((err, stack)) = self.error() {
			let mut e = Err(anyhow!("{err}"));
			if let Some(stack) = stack {
				for ele in stack.stack_frames {
					e = e.with_context(|| {
						if ele.pos.is_empty() {
							ele.msg
						} else {
							format!("{} at {}", ele.msg, ele.pos)
						}
					})
				}
			}
			return e.context("<nix frames>");
		};
		Ok(())
	}

	pub fn run_in_context<T>(&mut self, f: impl FnOnce(*mut c_context) -> T) -> Result<T> {
		self.clean_err();
		let o = f(self.0);
		let result = self.bail_if_error();
		self.clean_err();
		result.map(|()| o)
	}
}

impl Default for NixContext {
	fn default() -> Self {
		Self::new()
	}
}
impl Drop for NixContext {
	fn drop(&mut self) {
		unsafe {
			c_context_free(self.0);
		}
	}
}

thread_local! {
	static CONTEXT: NixContext = NixContext::new();
}

pub fn with_context<T>(f: impl FnOnce(*mut c_context) -> T) -> Result<T> {
	let mut ctx = NixContext(CONTEXT.with(NixContext::as_ptr));
	let v = ctx.run_in_context(f);
	// It is reused for thread
	std::mem::forget(ctx);
	v
}

#[allow(clippy::missing_safety_doc)]
pub unsafe extern "C" fn copy_nix_str(start: *const c_char, n: c_uint, user_data: *mut c_void) {
	let s = unsafe { slice::from_raw_parts(start.cast::<u8>(), n as usize) };
	let s = std::str::from_utf8(s).expect("c string has invalid utf-8");
	unsafe { *user_data.cast::<String>() = s.to_owned() };
}

pub fn init() {
	let mut ctx = NixContext::new();
	ctx.run_in_context(|c| unsafe { libutil_init(c) })
		.expect("util init should not fail");
	ctx.run_in_context(|c| unsafe { libstore_init(c) })
		.expect("store init should not fail");

	store_cxx::enter_private_mount_namespace();

	nix_logging_cxx::apply_tracing_logger();

	if let Ok(verbosity) = std::env::var("FLEET_NIX_VERBOSITY")
		&& let Ok(verbosity) = verbosity.parse()
	{
		nix_logging_cxx::set_nix_verbosity(verbosity);
	}
}

pub fn show_config() -> String {
	store_cxx::show_config()
}

pub fn set_setting(s: &CStr, v: &CStr) -> Result<()> {
	with_context(|c| unsafe { setting_set(c, s.as_ptr(), v.as_ptr()) }).map(|_| ())
}

pub fn get_setting(s: &CStr) -> Result<String> {
	let mut out = String::new();
	with_context(|c| unsafe {
		setting_get(c, s.as_ptr(), Some(copy_nix_str), (&raw mut out).cast())
	})?;
	Ok(out)
}

#[derive(Debug)]
pub struct AddedFile {
	pub store_path: Utf8PathBuf,
	pub hash: String,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct ProfileGeneration {
	pub id: u64,
	pub store_path: Utf8PathBuf,
	pub creation_time_unix: i64,
	pub current: bool,
}

#[instrument]
pub fn list_generations(profile_path: &str) -> Result<Vec<ProfileGeneration>> {
	let res = store_cxx::list_generations(profile_path);
	if !res.error.is_empty() {
		bail!(
			"failed to list generations at {profile_path}: {}",
			res.error
		);
	}
	Ok(res
		.generations
		.into_iter()
		.map(|g| ProfileGeneration {
			id: g.id,
			store_path: Utf8PathBuf::from(g.store_path),
			creation_time_unix: g.creation_time_unix,
			current: g.current,
		})
		.collect())
}

static DEFAULT_STORE_URL: OnceLock<String> = OnceLock::new();

static DEFAULT_STORE: LazyLock<Arc<Store>> = LazyLock::new(|| {
	let url = DEFAULT_STORE_URL.get_or_init(|| "auto".to_owned());
	Arc::new(Store::open(url).expect("opening the default store shouldn't fail"))
});

pub fn configure_default_store(url: &str) -> Result<()> {
	DEFAULT_STORE_URL
		.set(url.to_owned())
		.map_err(|_| anyhow!("the default store is already configured or in use"))
}

pub fn default_store() -> Arc<Store> {
	DEFAULT_STORE.clone()
}

pub struct Store(*mut c_store);
unsafe impl Send for Store {}
unsafe impl Sync for Store {}

#[derive(Debug, Clone)]
pub struct PathInfo {
	pub nar_hash: String,
	pub nar_size: u64,
	pub references: Vec<Utf8PathBuf>,
	pub sigs: Vec<String>,
}

impl Store {
	pub fn open(uri: &str) -> Result<Self> {
		let uri = CString::new(uri)?;
		let ptr = with_context(|c| unsafe { store_open(c, uri.as_ptr(), null_mut()) })?;
		if ptr.is_null() {
			bail!("failed to open store");
		}
		Ok(Store(ptr))
	}

	pub fn parse_path(&self, path: &Utf8Path) -> Result<StorePath> {
		let path = CString::new(path.as_str()).expect("valid cstr");
		with_context(|c| StorePath(unsafe { store_parse_path(c, self.0, path.as_ptr()) }))
	}

	#[instrument(skip(self))]
	pub fn sign_closure(&self, path: &Utf8Path, key_file: &Utf8Path) -> Result<()> {
		let err = with_context(|_| unsafe {
			store_cxx::sign_closure(self.as_ptr().cast(), path.as_str(), key_file.as_str())
		})?
		.to_string();

		if err.is_empty() {
			Ok(())
		} else {
			bail!("failed to sign {path}: {err}");
		}
	}

	#[instrument(skip(self, dst))]
	pub fn copy_to(&self, dst: &Store, path: &Utf8Path) -> Result<()> {
		let sp = self
			.parse_path(path)
			.context("failed to parse store path")?;
		let rc =
			with_context(|c| unsafe { store_copy_closure(c, self.as_ptr(), dst.0, sp.as_ptr()) })?;
		if rc != err_NIX_OK {
			bail!("store_copy_closure failed (code {rc})");
		}
		Ok(())
	}

	/// Would only work with local store.
	#[instrument(skip(self))]
	pub fn switch_profile(&self, profile: &str, path: &Utf8Path) -> Result<()> {
		let msg =
			unsafe { store_cxx::switch_profile(self.as_ptr().cast(), profile, path.as_str()) };
		if msg.is_empty() {
			Ok(())
		} else {
			bail!("failed to switch profile {profile}: {msg}");
		}
	}

	/// Would only work with local store.
	#[instrument(skip(self))]
	pub fn add_perm_root(&self, path: &Utf8Path, link: &Utf8Path) -> Result<()> {
		let msg =
			unsafe { store_cxx::add_perm_root(self.as_ptr().cast(), path.as_str(), link.as_str()) };
		if msg.is_empty() {
			Ok(())
		} else {
			bail!("failed to add gc root {link}: {msg}");
		}
	}

	#[instrument(skip(self))]
	pub fn env_derivation(&self, drv: &Utf8Path) -> Result<Utf8PathBuf> {
		let res = unsafe {
			store_cxx::env_derivation(self.as_ptr().cast(), drv.as_str(), dev_env::ENV_DUMP_SH)
		};
		if !res.error.is_empty() {
			bail!(
				"failed to make the build environment of {drv}: {}",
				res.error
			);
		}
		Ok(Utf8PathBuf::from(res.drv_path))
	}

	#[instrument(skip(self))]
	pub fn add_file(&self, name: &str, path: &Utf8Path) -> Result<AddedFile> {
		let msg =
			unsafe { store_cxx::add_file_to_store(self.as_ptr().cast(), name, path.as_str()) };
		if !msg.error.is_empty() {
			bail!("failed to add {path} to store: {}", msg.error)
		}
		Ok(AddedFile {
			store_path: Utf8PathBuf::from(msg.store_path),
			hash: msg.hash,
		})
	}

	#[instrument(skip(self, paths))]
	pub fn substitute_paths(&self, paths: &[Utf8PathBuf]) -> Result<Vec<Utf8PathBuf>> {
		let joined = paths.iter().join("\n");
		let res = unsafe { store_cxx::substitute_paths(self.as_ptr().cast(), &joined) };
		if !res.error.is_empty() {
			warn!("substitute_paths reported: {}", res.error);
		}
		Ok(res.outputs.into_iter().map(Utf8PathBuf::from).collect())
	}

	#[instrument(skip(self))]
	pub fn is_valid_path(&self, path: &Utf8Path) -> bool {
		unsafe { store_cxx::is_valid_path(self.as_ptr().cast(), path.as_str()) }
	}

	#[instrument(skip(self))]
	pub fn query_path_info(&self, path: &Utf8Path) -> Result<PathInfo> {
		let res = unsafe { store_cxx::query_path_info(self.as_ptr().cast(), path.as_str()) };
		if !res.error.is_empty() {
			bail!("failed to query path info for {path}: {}", res.error);
		}
		Ok(PathInfo {
			nar_hash: res.nar_hash,
			nar_size: res.nar_size,
			references: res.references.into_iter().map(Utf8PathBuf::from).collect(),
			sigs: res.sigs,
		})
	}

	/// The root is held for the lifetime of this process.
	#[instrument(skip(self))]
	pub fn add_temp_root(&self, path: &Utf8Path) -> Result<()> {
		let msg = unsafe { store_cxx::add_temp_root(self.as_ptr().cast(), path.as_str()) };
		if !msg.is_empty() {
			bail!("failed to add temp root for {path}: {msg}");
		}
		Ok(())
	}

	#[instrument(skip(self))]
	pub fn compute_closure(&self, path: &Utf8Path) -> Result<Vec<Utf8PathBuf>> {
		let res = unsafe { store_cxx::compute_closure(self.as_ptr().cast(), path.as_str()) };
		if !res.error.is_empty() {
			bail!("failed to compute closure of {path}: {}", res.error);
		}
		Ok(res.outputs.into_iter().map(Utf8PathBuf::from).collect())
	}

	#[instrument(skip(self, out))]
	pub fn nar_from_path(&self, path: &Utf8Path, out: &mut dyn std::io::Write) -> Result<()> {
		struct SinkState<'a> {
			out: &'a mut dyn std::io::Write,
			error: Option<std::io::Error>,
		}
		fn sink(state: usize, data: &[u8]) -> bool {
			let state = unsafe { &mut *(state as *mut SinkState) };
			match state.out.write_all(data) {
				Ok(()) => true,
				Err(e) => {
					state.error = Some(e);
					false
				}
			}
		}
		let mut state = SinkState { out, error: None };
		let msg = unsafe {
			store_cxx::nar_from_path(
				self.as_ptr().cast(),
				path.as_str(),
				(&raw mut state) as usize,
				sink,
			)
		};
		if let Some(e) = state.error {
			return Err(anyhow!(e).context(format!("nar sink failed for {path}")));
		}
		if !msg.is_empty() {
			bail!("failed to dump nar of {path}: {msg}");
		}
		Ok(())
	}

	#[instrument(skip(self))]
	pub fn build_drv_outputs(
		&self,
		drv_path: &Utf8Path,
		output_names: &[String],
	) -> Result<Vec<String>> {
		let joined = output_names.join("\n");
		let res = unsafe {
			store_cxx::build_drv_outputs(self.as_ptr().cast(), drv_path.as_str(), &joined)
		};
		if !res.error.is_empty() {
			bail!("build of {drv_path} failed: {}", res.error);
		}
		Ok(res.outputs)
	}

	#[instrument(skip(self))]
	pub fn store_dir(&self) -> Result<Utf8PathBuf> {
		let mut out = String::new();
		with_context(|c| unsafe {
			raw::store_get_storedir(c, self.as_ptr(), Some(copy_nix_str), (&raw mut out).cast())
		})?;
		let p = Utf8PathBuf::from(out);
		assert!(p.is_absolute());
		Ok(p)
	}

	pub fn as_ptr(&self) -> *mut c_store {
		self.0
	}
}
impl Drop for Store {
	fn drop(&mut self) {
		unsafe { store_free(self.0) }
	}
}

pub struct StorePath(*mut c_store_path);
impl StorePath {
	pub fn as_ptr(&self) -> *mut c_store_path {
		self.0
	}
}

impl Drop for StorePath {
	fn drop(&mut self) {
		unsafe { store_path_free(self.0) }
	}
}
