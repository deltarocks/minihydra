use std::collections::{HashMap, HashSet};
use std::fmt::Arguments;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{LazyLock, Mutex};
use std::thread::{self, ThreadId};

use camino::Utf8PathBuf;
use cxx::ExternType;
#[cfg(feature = "progress")]
use goodlog_progress::SpanExt as _;
use nix_store_path::DrvPath;
use tracing::field::Empty;
use tracing::{
	Level, Span, debug, debug_span, error, error_span, info, info_span, trace, trace_span, warn,
	warn_span,
};
use vte::Parser;

#[derive(Debug)]
enum ActivityType {
	Unknown = 0,
	CopyPath = 100,
	FileTransfer = 101,
	Realise = 102,
	CopyPaths = 103,
	Builds = 104,
	Build = 105,
	OptimiseStore = 106,
	VerifyPaths = 107,
	Substitute = 108,
	QueryPathInfo = 109,
	PostBuildHook = 110,
	BuildWaiting = 111,
	FetchTree = 112,
	FetchToStore = 113,
	Stringly = 10113,
}

const WRITING: &str = "writing derivations";

fn first_seen(kind: &'static str, value: u32) -> bool {
	static SEEN: LazyLock<Mutex<HashSet<(&'static str, u32)>>> = LazyLock::new(Mutex::default);
	SEEN.lock().expect("poison").insert((kind, value))
}

fn source_span(tree: &str, only_hashed: bool) -> Span {
	if only_hashed {
		debug_span!(target: "nix::trees", "hashing", tree, path = Empty)
	} else {
		debug_span!(target: "nix::trees", "copying", tree, path = Empty)
	}
}

fn named_span(
	name: &str,
	metadata: &HashMap<String, String>,
	into: impl FnOnce(Arguments<'_>) -> Span,
) -> Span {
	let get = |key: &str| metadata.get(key).map(String::as_str).unwrap_or_default();
	match name {
		"CopySourcePath" => source_span(get("nix.source.path"), false),
		"HashSourcePath" => source_span(get("nix.source.path"), true),
		"SubstitutionGoal" => {
			let drv = parse_drv(get("nix.store.path"));
			debug_span!(target: "nix::substitute", "obtaining", drv)
		}
		"FileTransferAttempt" => {
			let file = get("url.full");
			debug_span!(target: "nix::file-transfer", "requesting", file)
		}
		"QueryMissing" => debug_span!(target: "nix::remote", "querying"),
		"WritingDerivations" => {
			info_span!(target: "nix::derivations", WRITING, unit = "derivations")
		}
		"WaitingForLock" => info_span!(target: "nix::lock", "waiting for lock"),
		_ => into(format_args!("{name}")),
	}
}

fn strip_prefix_suffix<'s, 'p>(a: &'s str, pref: &'p str, suff: &'p str) -> Option<&'s str> {
	a.strip_prefix(pref)?.strip_suffix(suff)
}

fn parse_path(path: &str) -> Utf8PathBuf {
	Utf8PathBuf::from(strip_prefix_suffix(path, "\x1b[35;1m", "\x1b[0m").unwrap_or(path))
}

fn parse_drv(drv: &str) -> String {
	let drv = parse_path(drv);
	match DrvPath::parse(drv.as_str()) {
		Ok(drv) => drv.drv_name().to_owned(),
		Err(_) => drv.into_string(),
	}
}
fn parse_host(host: &str) -> &str {
	if host.is_empty() || host == "local" {
		return "local";
	}
	// https/ssh is the default
	host.strip_prefix("https://").unwrap_or(host)
}

impl ActivityType {
	fn name(&self) -> &'static str {
		match self {
			ActivityType::Unknown => "nix",
			ActivityType::CopyPath => "nix::copy-path",
			ActivityType::FileTransfer => "nix::file-transfer",
			ActivityType::Realise => "nix::realise",
			ActivityType::CopyPaths => "nix::copy-paths",
			ActivityType::Builds => "nix::builds",
			ActivityType::Build => "nix::build",
			ActivityType::OptimiseStore => "nix::optimise-store",
			ActivityType::VerifyPaths => "nix::verify-paths",
			ActivityType::Substitute => "nix::substitute",
			ActivityType::QueryPathInfo => "nix::query-path-info",
			ActivityType::PostBuildHook => "nix::post-build-hook",
			ActivityType::BuildWaiting => "nix::build-waiting",
			ActivityType::FetchTree => "nix::fetch-tree",
			ActivityType::FetchToStore => "nix::fetch-to-store",
			ActivityType::Stringly => "nix",
		}
	}
	fn format(
		&self,
		values: &[FieldValue],
		s: &str,
		into: impl FnOnce(Arguments<'_>) -> Span,
	) -> Span {
		use FieldValue::*;
		match (self, values) {
			(ActivityType::QueryPathInfo, [Str(drv), Str(host)]) => {
				let drv = parse_drv(drv);
				let host = parse_host(host);
				debug_span!(target: "nix::query-path-info", "querying", drv, host)
			}
			(ActivityType::Substitute, [Str(drv), Str(host)]) => {
				let drv = parse_drv(drv);
				let host = parse_host(host);
				debug_span!(target: "nix::substitute", "substituting", drv, host)
			}
			(ActivityType::CopyPath, [Str(drv), Str(from), Str(to)]) => {
				let drv = parse_drv(drv);
				let from = parse_host(from);
				let to = parse_host(to);
				debug_span!(target: "nix::copy-path", "copying", drv, from, to, unit = "bytes")
			}
			(ActivityType::Build, [Str(drv), Str(host), Int(_), Int(_)]) => {
				let drv = parse_drv(drv);
				let host = parse_host(host);
				info_span!(target: "nix::build", "building", drv, host)
			}
			(ActivityType::FileTransfer, [Str(file)]) => {
				info_span!(target: "nix::file-transfer", "downloading", file, unit = "bytes")
			}
			(ActivityType::FetchToStore, [Str(tree), Int(only_hashed)]) => {
				source_span(tree, *only_hashed != 0)
			}
			(ActivityType::Realise, []) => {
				debug_span!(target: "nix::realise", "realising")
			}
			(ActivityType::CopyPaths, []) => {
				debug_span!(target: "nix::copy-paths", "copying paths", unit = "paths")
			}
			// Umbrella progress activity. Nix emits it at lvlError ("always show"),
			// which would otherwise become a noisy ERROR `action` span — give it an
			// explicit debug level like the other container activities.
			(ActivityType::Builds, []) => {
				debug_span!(target: "nix::builds", "building")
			}
			(ActivityType::Unknown | ActivityType::Stringly, [])
				if s.starts_with("copying \"") && s.ends_with("\" to the store") =>
			{
				let tree = s
					.trim_start_matches("copying \"")
					.trim_end_matches("\" to the store");
				source_span(tree, false)
			}
			(ActivityType::Unknown | ActivityType::Stringly, [])
				if s.starts_with("copying '") && s.ends_with("' to the store") =>
			{
				let tree = s
					.trim_start_matches("copying '")
					.trim_end_matches("' to the store");
				source_span(tree, false)
			}
			(ActivityType::Unknown | ActivityType::Stringly, [])
				if s.starts_with("hashing '") && s.ends_with("'") =>
			{
				let tree = s.trim_start_matches("hashing '").trim_end_matches("'");
				source_span(tree, true)
			}
			(ActivityType::Unknown | ActivityType::Stringly, [])
				if s.starts_with("connecting to '") && s.ends_with("'") =>
			{
				let host = s
					.trim_start_matches("connecting to '")
					.trim_end_matches("'");
				debug_span!(target: "nix::remote", "connecting", host)
			}
			(ActivityType::Unknown | ActivityType::Stringly, [])
				if s.starts_with("copying outputs from '") && s.ends_with("'") =>
			{
				let host = s
					.trim_start_matches("copying outputs from '")
					.trim_end_matches("'");
				debug_span!(target: "nix::remote", "copying outputs", host)
			}
			(ActivityType::Unknown | ActivityType::Stringly, [])
				if s.starts_with("copying dependencies to '") && s.ends_with("'") =>
			{
				let host = s
					.trim_start_matches("copying dependencies to '")
					.trim_end_matches("'");
				debug_span!(target: "nix::remote", "copying dependencies", host)
			}
			(ActivityType::Unknown | ActivityType::Stringly, [])
				if s.starts_with("waiting for the upload lock to '") && s.ends_with("'") =>
			{
				let host = s
					.trim_start_matches("waiting for the upload lock to '")
					.trim_end_matches("'");
				debug_span!(target: "nix::remote", "waiting for upload lock", host)
			}
			(ActivityType::BuildWaiting, [])
				if s.starts_with("waiting for a machine to build '") && s.ends_with("'") =>
			{
				let drv = parse_drv(
					s.trim_start_matches("waiting for a machine to build '")
						.trim_end_matches("'"),
				);
				debug_span!(target: "nix::build-waiting", "waiting for available builder", drv)
			}
			(ActivityType::Unknown | ActivityType::Stringly, [])
				if s == "querying info about missing paths" =>
			{
				debug_span!(target: "nix::remote", "querying")
			}
			_ => into(format_args!("{}({values:?})", self.name())),
		}
	}
	fn from_int(v: u32) -> Self {
		match v {
			0 => Self::Unknown,
			100 => Self::CopyPath,
			101 => Self::FileTransfer,
			102 => Self::Realise,
			103 => Self::CopyPaths,
			104 => Self::Builds,
			105 => Self::Build,
			106 => Self::OptimiseStore,
			107 => Self::VerifyPaths,
			108 => Self::Substitute,
			109 => Self::QueryPathInfo,
			110 => Self::PostBuildHook,
			111 => Self::BuildWaiting,
			112 => Self::FetchTree,
			113 => Self::FetchToStore,
			10113 => Self::Stringly,
			_ => {
				if first_seen("activity", v) {
					warn!("unknown nix activity: {v}");
				}
				Self::Unknown
			}
		}
	}
}

#[derive(Debug)]
enum ResultType {
	FileLinked = 100,
	BuildLogLine = 101,
	UntrustedPath = 102,
	CorruptedPath = 103,
	SetPhase = 104,
	Progress = 105,
	SetExpected = 106,
	PostBuildLogLine = 107,
	FetchStatus = 108,
	FetchToStore = 109,

	Unknown = 999,
}
impl ResultType {
	fn from_int(v: u32) -> Self {
		match v {
			100 => Self::FileLinked,
			101 => Self::BuildLogLine,
			102 => Self::UntrustedPath,
			103 => Self::CorruptedPath,
			104 => Self::SetPhase,
			105 => Self::Progress,
			106 => Self::SetExpected,
			107 => Self::PostBuildLogLine,
			108 => Self::FetchStatus,
			109 => Self::FetchToStore,

			_ => Self::Unknown,
		}
	}
}
#[derive(Clone, Copy)]
enum Verbosity {
	Error,
	Warn,
	Notice,
	Info,
	Talkative,
	Chatty,
	Debug,
	Vomit,
}
impl From<Verbosity> for tracing::Level {
	fn from(val: Verbosity) -> Self {
		match val {
			Verbosity::Error => Level::ERROR,
			Verbosity::Warn => Level::WARN,
			Verbosity::Notice => Level::WARN,
			Verbosity::Info => Level::INFO,
			Verbosity::Talkative => Level::DEBUG,
			Verbosity::Chatty => Level::DEBUG,
			Verbosity::Debug => Level::DEBUG,
			Verbosity::Vomit => Level::TRACE,
		}
	}
}
impl Verbosity {
	fn from_int(u: u32) -> Self {
		[
			Self::Error,
			Self::Warn,
			Self::Notice,
			Self::Info,
			Self::Talkative,
			Self::Chatty,
			Self::Debug,
			Self::Vomit,
		]
		.get(u as usize)
		.cloned()
		.unwrap_or_else(|| {
			warn!("unknown log level: {u}");
			Verbosity::Vomit
		})
	}
}

static ADOPTERS: Mutex<Vec<(u64, ThreadId, Span)>> = Mutex::new(Vec::new());

/// Until it is dropped, work that nix does in threads of its own is shown in the span that was
/// current when this was created. When several threads have one, nothing tells whose work it is, and
/// it stays at the top.
pub struct Adopter(Option<u64>);

impl Adopter {
	#[allow(clippy::new_without_default)]
	pub fn new() -> Self {
		static NEXT: AtomicU64 = AtomicU64::new(0);
		let span = Span::current();
		if span.is_none() {
			return Self(None);
		}
		let id = NEXT.fetch_add(1, Ordering::Relaxed);
		ADOPTERS
			.lock()
			.expect("poison")
			.push((id, thread::current().id(), span));
		Self(Some(id))
	}

	fn span() -> Option<Span> {
		let adopters = ADOPTERS.lock().expect("poison");
		let (_, thread, span) = adopters.last()?;
		adopters
			.iter()
			.all(|(_, other, _)| other == thread)
			.then(|| span.clone())
	}
}

impl Drop for Adopter {
	fn drop(&mut self) {
		if let Some(id) = self.0 {
			ADOPTERS
				.lock()
				.expect("poison")
				.retain(|(other, ..)| *other != id);
		}
	}
}

static NIX_SPAN_MAPPING: LazyLock<Mutex<HashMap<u64, Span>>> =
	LazyLock::new(|| Mutex::new(HashMap::new()));

#[derive(Debug)]
enum FieldValue {
	Int(u64),
	Str(String),
}

struct StartActivityBuilder {
	activity_id: u64,
	verbosity: Verbosity,
	typ: u32,
	name: Option<String>,
	metadata: HashMap<String, String>,
	fields: Vec<FieldValue>,
}
impl StartActivityBuilder {
	fn add_int_field(&mut self, i: u64) {
		self.fields.push(FieldValue::Int(i));
	}
	fn add_string_field(&mut self, v: &[u8]) {
		let v = String::from_utf8_lossy(v);
		self.fields.push(FieldValue::Str(v.to_string()));
	}
	fn set_name(&mut self, name: &[u8]) {
		self.name = Some(String::from_utf8_lossy(name).into_owned());
	}
	fn add_metadata(&mut self, key: &[u8], value: &[u8]) {
		self.metadata.insert(
			String::from_utf8_lossy(key).into_owned(),
			String::from_utf8_lossy(value).into_owned(),
		);
	}
	fn span(&self, s: &str, into: impl FnOnce(Arguments<'_>) -> Span) -> Span {
		match &self.name {
			Some(name) => named_span(name, &self.metadata, into),
			None => ActivityType::from_int(self.typ).format(&self.fields, s, into),
		}
	}
	fn emit(&mut self, parent: u64, s: &str) {
		let mut mapping = NIX_SPAN_MAPPING.lock().expect("poison");

		let span = {
			let parent = mapping
				.get(&parent)
				.cloned()
				.or_else(|| Span::current().is_none().then(Adopter::span).flatten());
			let _in_parent = parent.as_ref().map(|p| p.enter());
			let level: Level = self.verbosity.into();
			if level == Level::ERROR {
				self.span(s, |v| error_span!("action", v))
			} else if level == Level::WARN {
				self.span(s, |v| warn_span!("action", v))
			} else if level == Level::INFO {
				self.span(s, |v| info_span!("action", v))
			} else if level == Level::DEBUG {
				self.span(s, |v| debug_span!("action", v))
			} else {
				self.span(s, |v| trace_span!("action", v))
			}
		};
		if !s.trim().is_empty() {
			let s = ansi_filter(s);
			#[cfg(feature = "progress")]
			{
				span.pb_set_message(&s);
			}
			let _e = span.enter();
			let level: Level = self.verbosity.into();
			if level == Level::ERROR {
				error!(target: "nix", "{}", s)
			} else if level == Level::WARN {
				warn!(target: "nix", "{}", s)
			} else if level == Level::INFO {
				info!(target: "nix", "{}", s)
			} else if level == Level::DEBUG {
				if s != "querying info about missing paths" {
					debug!(target: "nix", "{}", s)
				}
			} else {
				trace!(target: "nix", "{}", s)
			}
		} else {
			span.in_scope(|| {});
		}
		mapping.insert(self.activity_id, span);
	}
	fn emit_result(&mut self, ty: u32) {
		let mapping = NIX_SPAN_MAPPING.lock().expect("poison");

		let Some(parent) = mapping.get(&self.activity_id) else {
			panic!("unexpected result for dead parent");
		};

		let _in_parent = parent.enter();
		let res = ResultType::from_int(ty);

		use FieldValue::*;
		match (&res, self.fields.as_slice()) {
			(ResultType::FileLinked | ResultType::SetExpected, _) => {}
			(ResultType::BuildLogLine | ResultType::PostBuildLogLine, [Str(s)]) => {
				let s = ansi_filter(s);
				info!(target: "nix::build", "{s}");
			}
			(ResultType::UntrustedPath, [Str(path)]) => {
				warn!(target: "nix", "path is not trusted: {path}");
			}
			(ResultType::CorruptedPath, [Str(path)]) => {
				warn!(target: "nix", "path is corrupted: {path}");
			}
			(ResultType::FetchToStore, [Str(path)]) => {
				parent.record("path", path.as_str());
			}
			(ResultType::FetchStatus, [Str(_status)]) => {
				#[cfg(feature = "progress")]
				parent.pb_set_message(&ansi_filter(_status));
			}
			(ResultType::SetPhase, [Str(phase)]) => {
				// parent.pb_set_message(phase);
				debug!(target: "nix::phase", phase)
			}
			(ResultType::Progress, [Int(_done), Int(_expected), Int(_), Int(_)]) => {
				#[cfg(feature = "progress")]
				{
					parent.pb_set_length(*_expected);
					parent.pb_set_position(*_done);
					if parent.metadata().is_some_and(|m| m.name() == WRITING) {
						parent.pb_set_message(&format!("{_done} of {_expected}"));
					}
				}
			}
			_ => {
				if first_seen("result", ty) {
					warn!("unknown nix result: {ty} ({:?})", self.fields);
				}
			}
		}
	}
}
fn new_start_activity(activity_id: u64, lvl: u32, typ: u32) -> Box<StartActivityBuilder> {
	Box::new(StartActivityBuilder {
		activity_id,
		verbosity: Verbosity::from_int(lvl),
		typ,
		name: None,
		metadata: HashMap::new(),
		fields: vec![],
	})
}

fn emit_warn(v: &str) {
	warn!(target: "nix::eval", "{v}")
}
fn emit_stop(v: u64) {
	let mut mapping = NIX_SPAN_MAPPING.lock().expect("poison");
	mapping.remove(&v);
}
fn emit_log(lvl: u32, v: &[u8]) {
	let verbosity = Verbosity::from_int(lvl);
	let level: Level = verbosity.into();
	let v = String::from_utf8_lossy(v);
	if level == Level::ERROR {
		error!(target: "nix", "{v}")
	} else if level == Level::WARN {
		warn!(target: "nix", "{v}")
	} else if level == Level::INFO {
		info!(target: "nix", "{v}")
	} else if level == Level::DEBUG {
		if v != "querying info about missing paths" {
			debug!(target: "nix", "{v}")
		}
	} else {
		trace!(target: "nix", "{v}")
	}
}

struct AnsiFiltered {
	output: String,
}
impl vte::Perform for AnsiFiltered {
	fn print(&mut self, c: char) {
		self.output.push(c);
	}

	fn execute(&mut self, byte: u8) {
		// We don't want \r, bells, etc
		if byte == b'\n' {
			self.output.push('\n');
		} else if byte == b'\t' {
			// TODO: align output to the correct multiplier?
			self.output.push('\t');
		}
	}

	fn osc_dispatch(&mut self, _params: &[&[u8]], _bell_terminated: bool) {}
	fn esc_dispatch(&mut self, _intermediates: &[u8], _ignore: bool, _byte: u8) {}

	fn csi_dispatch(
		&mut self,
		params: &vte::Params,
		_intermediates: &[u8],
		_ignore: bool,
		action: char,
	) {
		use std::fmt::Write;
		if action != 'm' {
			// Only plain colors are enabled, everything other might corrupt the output
			return;
		}
		self.output.push_str("\x1b[");
		for (i, par) in params.iter().enumerate() {
			if i != 0 {
				let _ = write!(self.output, ";");
			}
			for (i, sub) in par.iter().enumerate() {
				if i != 0 {
					let _ = write!(self.output, ":");
				}
				let _ = write!(self.output, "{sub}");
			}
		}
		self.output.push(action);
	}
}
fn ansi_filter(i: &str) -> String {
	let mut out = AnsiFiltered {
		output: String::new(),
	};
	let mut parser = Parser::new();

	// For some reason it gets stuck with longer inputs
	for chunk in i.as_bytes().chunks(50) {
		parser.advance(&mut out, chunk);
	}

	out.output
}

#[derive(Debug)]
pub struct StackFrame {
	pub msg: String,
	pub pos: String,
}

#[derive(Debug)]
pub struct ErrorInfoBuilder {
	level: Level,
	msg: String,
	pub stack_frames: Vec<StackFrame>,
}
fn new_error_info(lvl: u32, v: &[u8]) -> Box<ErrorInfoBuilder> {
	let verbosity = Verbosity::from_int(lvl);
	let level: Level = verbosity.into();
	let v = String::from_utf8_lossy(v);
	Box::new(ErrorInfoBuilder {
		level,
		msg: v.to_string(),
		stack_frames: Vec::new(),
	})
}
impl ErrorInfoBuilder {
	fn push_stack_frame(&mut self, v: &[u8], pos: &[u8]) {
		let v = String::from_utf8_lossy(v);
		let pos = String::from_utf8_lossy(pos);
		self.stack_frames.push(StackFrame {
			msg: v.to_string(),
			pos: pos.to_string(),
		});
	}
	fn emit_error_info(&mut self) {
		let frames = self
			.stack_frames
			.iter()
			.map(|frame| format!("  {} at {}", frame.msg, frame.pos));
		for line in std::iter::once(self.msg.clone()).chain(frames) {
			match self.level {
				Level::ERROR => error!("{line}"),
				Level::WARN => warn!("{line}"),
				Level::INFO => info!("{line}"),
				Level::DEBUG => debug!("{line}"),
				Level::TRACE => trace!("{line}"),
			}
		}
	}
}

#[cxx::bridge]
pub mod nix_logging_cxx {
	extern "Rust" {
		type StartActivityBuilder;
		fn new_start_activity(activity_id: u64, lvl: u32, typ: u32) -> Box<StartActivityBuilder>;
		fn add_int_field(&mut self, i: u64);
		fn add_string_field(&mut self, v: &[u8]);
		fn set_name(&mut self, name: &[u8]);
		fn add_metadata(&mut self, key: &[u8], value: &[u8]);
		fn emit(&mut self, parent: u64, s: &str);
		fn emit_result(&mut self, ty: u32);
	}
	extern "Rust" {
		type ErrorInfoBuilder;
		fn new_error_info(lvl: u32, v: &[u8]) -> Box<ErrorInfoBuilder>;
		fn push_stack_frame(&mut self, v: &[u8], pos: &[u8]);
		fn emit_error_info(&mut self);
	}
	extern "Rust" {
		fn emit_warn(v: &str);
		fn emit_stop(id: u64);
		fn emit_log(lvl: u32, v: &[u8]);
	}
	unsafe extern "C++" {
		include!("nix-store/src/logging.hh");

		type nix_c_context = crate::raw::c_context;

		fn apply_tracing_logger();
		fn set_nix_verbosity(lvl: u32);
		unsafe fn extract_error_info(ctx: *const nix_c_context) -> Box<ErrorInfoBuilder>;
	}
}

unsafe impl ExternType for crate::raw::c_context {
	type Id = cxx::type_id!("nix_c_context");

	type Kind = cxx::kind::Opaque;
}

#[cfg(test)]
mod tests {
	use std::fmt::Debug;
	use std::sync::Arc;

	use tracing::field::{Field, Visit};
	use tracing::span::{Attributes, Id, Record};
	use tracing::subscriber::{NoSubscriber, set_default};
	use tracing::{Dispatch, Event, Metadata, Subscriber};
	use tracing_core::span::Current;

	use super::*;

	const TALKATIVE: u32 = 4;

	#[derive(Default)]
	struct Fields(String);

	impl Visit for Fields {
		fn record_debug(&mut self, field: &Field, value: &dyn Debug) {
			self.0.push_str(&format!(" {}={value:?}", field.name()));
		}
	}

	#[derive(Default)]
	struct Recorded {
		spans: Vec<(Option<usize>, String)>,
		metadata: Vec<&'static Metadata<'static>>,
		entered: Vec<usize>,
		events: Vec<(Level, String)>,
	}

	#[derive(Clone, Default)]
	struct Capture(Arc<Mutex<Recorded>>);

	impl Capture {
		fn tree(&self) -> Vec<String> {
			let recorded = self.0.lock().expect("poison");
			let depth = |mut at: usize| {
				let mut depth = 0;
				while let Some(parent) = recorded.spans[at].0 {
					depth += 1;
					at = parent;
				}
				depth
			};
			(0..recorded.spans.len())
				.map(|at| format!("{}{}", "  ".repeat(depth(at)), recorded.spans[at].1))
				.collect()
		}

		fn warnings(&self) -> Vec<String> {
			let recorded = self.0.lock().expect("poison");
			recorded
				.events
				.iter()
				.filter(|(level, _)| *level <= Level::WARN)
				.map(|(_, text)| text.trim().to_owned())
				.collect()
		}
	}

	impl Subscriber for Capture {
		fn enabled(&self, _: &Metadata<'_>) -> bool {
			true
		}

		fn new_span(&self, attrs: &Attributes<'_>) -> Id {
			let mut fields = Fields(attrs.metadata().name().to_owned());
			attrs.record(&mut fields);
			let mut recorded = self.0.lock().expect("poison");
			let parent = recorded.entered.last().copied();
			recorded.spans.push((parent, fields.0));
			recorded.metadata.push(attrs.metadata());
			Id::from_u64(recorded.spans.len() as u64)
		}

		fn record(&self, id: &Id, values: &Record<'_>) {
			let mut fields = Fields::default();
			values.record(&mut fields);
			let mut recorded = self.0.lock().expect("poison");
			recorded.spans[id.into_u64() as usize - 1]
				.1
				.push_str(&fields.0);
		}

		fn record_follows_from(&self, _: &Id, _: &Id) {}

		fn event(&self, event: &Event<'_>) {
			let mut fields = Fields::default();
			event.record(&mut fields);
			let mut recorded = self.0.lock().expect("poison");
			recorded.events.push((*event.metadata().level(), fields.0));
		}

		fn enter(&self, id: &Id) {
			let mut recorded = self.0.lock().expect("poison");
			recorded.entered.push(id.into_u64() as usize - 1);
		}

		fn exit(&self, _: &Id) {
			self.0.lock().expect("poison").entered.pop();
		}

		fn current_span(&self) -> Current {
			let recorded = self.0.lock().expect("poison");
			match recorded.entered.last() {
				Some(at) => Current::new(Id::from_u64(*at as u64 + 1), recorded.metadata[*at]),
				None => Current::none(),
			}
		}
	}

	fn capture(work: impl FnOnce()) -> Capture {
		static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());
		let _alone = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
		let capture = Capture::default();
		// https://github.com/tokio-rs/tracing/issues/3611
		let _second = Dispatch::new(NoSubscriber::default());
		let _guard = set_default(capture.clone());
		work();
		capture
	}

	fn named(id: u64, parent: u64, name: &str, metadata: &[(&str, &str)], text: &str) {
		let mut activity = new_start_activity(id, TALKATIVE, ActivityType::Stringly as u32);
		activity.set_name(name.as_bytes());
		for (key, value) in metadata {
			activity.add_metadata(key.as_bytes(), value.as_bytes());
		}
		activity.emit(parent, text);
	}

	fn result(id: u64, typ: u32, fields: &[&str]) {
		let mut result = new_start_activity(id, 0, typ);
		for field in fields {
			result.add_string_field(field.as_bytes());
		}
		result.emit_result(typ);
	}

	#[test]
	fn copied_sources_name_their_store_path() {
		let captured = capture(|| {
			for (id, name) in [(1001, "CopySourcePath"), (1002, "HashSourcePath")] {
				named(id, 0, name, &[("nix.source.path", "/src/a.patch")], "text");
				result(id, 109, &["/nix/store/x-a.patch"]);
				emit_stop(id);
			}
			for only_hashed in [0, 1] {
				let mut upstream = new_start_activity(1003, TALKATIVE, 113);
				upstream.add_string_field(b"/src/b");
				upstream.add_int_field(only_hashed);
				upstream.emit(0, "text");
				emit_stop(1003);
			}
			new_start_activity(1004, TALKATIVE, 0).emit(0, "copying '/src/c' to the store");
			result(1004, 109, &["/nix/store/x-c"]);
			emit_stop(1004);
		});

		assert_eq!(
			captured.tree(),
			[
				r#"copying tree="/src/a.patch" path="/nix/store/x-a.patch""#,
				r#"hashing tree="/src/a.patch" path="/nix/store/x-a.patch""#,
				r#"copying tree="/src/b""#,
				r#"hashing tree="/src/b""#,
				r#"copying tree="/src/c" path="/nix/store/x-c""#,
			]
		);
		assert!(captured.warnings().is_empty(), "{:?}", captured.warnings());
	}

	#[test]
	fn named_activities_keep_their_place_in_the_tree() {
		let captured = capture(|| {
			let store_path = [("nix.store.path", "/nix/store/x-zlib")];
			named(2001, 0, "SubstitutionGoal", &store_path, "");
			let mut download = new_start_activity(2002, TALKATIVE, 101);
			download.add_string_field(b"https://cache/x.nar");
			download.emit(2001, "downloading");
			let url = [("url.full", "https://cache/x.nar")];
			named(2003, 2002, "FileTransferAttempt", &url, "");
			named(2004, 0, "WaitingForLock", &[], "waiting for a lock");
			named(2005, 0, "SomethingNew", &[("a", "b")], "");
			named(2006, 0, "WritingDerivations", &[], "");
			let mut progress = new_start_activity(2006, 0, 105);
			for value in [1200, 7345, 0, 0] {
				progress.add_int_field(value);
			}
			progress.emit_result(105);
			for id in 2001..=2006 {
				emit_stop(id);
			}
		});

		assert_eq!(
			captured.tree(),
			[
				r#"obtaining drv="/nix/store/x-zlib""#,
				r#"  downloading file="https://cache/x.nar" unit="bytes""#,
				r#"    requesting file="https://cache/x.nar""#,
				"waiting for lock",
				"action v=SomethingNew",
				r#"writing derivations unit="derivations""#,
			]
		);
		assert!(captured.warnings().is_empty(), "{:?}", captured.warnings());
	}

	#[test]
	fn unknown_types_warn_once_each() {
		let captured = capture(|| {
			for id in 3001..3011 {
				new_start_activity(id, TALKATIVE, 9001).emit(0, "");
				result(id, 9002, &["/nix/store/x-a"]);
				result(id, 9003, &[]);
				emit_stop(id);
			}
		});

		assert_eq!(
			captured.warnings(),
			[
				"message=unknown nix activity: 9001",
				r#"message=unknown nix result: 9002 ([Str("/nix/store/x-a")])"#,
				"message=unknown nix result: 9003 ([])",
			]
		);
	}

	#[test]
	fn other_known_results_do_not_look_unknown() {
		let captured = capture(|| {
			new_start_activity(4001, TALKATIVE, 105).emit(0, "");
			let mut linked = new_start_activity(4001, 0, 100);
			linked.add_int_field(1);
			linked.add_int_field(2);
			linked.emit_result(100);
			let mut expected = new_start_activity(4001, 0, 106);
			expected.add_int_field(9004);
			expected.add_int_field(1);
			expected.emit_result(106);
			result(4001, 107, &["hook line"]);
			result(4001, 108, &["receiving objects"]);
			result(4001, 102, &["/nix/store/x-a"]);
			emit_stop(4001);
		});

		assert_eq!(
			captured.warnings(),
			["message=path is not trusted: /nix/store/x-a"]
		);
		let recorded = captured.0.lock().expect("poison");
		assert!(
			recorded
				.events
				.contains(&(Level::INFO, " message=hook line".to_owned())),
			"{:?}",
			recorded.events
		);
	}

	#[test]
	fn background_work_is_shown_where_it_was_started() {
		let captured = capture(|| {
			let background = |id| {
				let activity = [("nix.source.path", "/src")];
				named(id, 0, "CopySourcePath", &activity, "");
				emit_stop(id);
			};
			let host = info_span!("host");
			let adopter = host.in_scope(Adopter::new);
			background(5001);
			info_span!("other").in_scope(|| background(5002));
			let other_thread = (u64::MAX, thread::spawn(|| {}).thread().id(), Span::none());
			ADOPTERS.lock().expect("poison").insert(0, other_thread);
			background(5003);
			ADOPTERS.lock().expect("poison").remove(0);
			drop(adopter);
			background(5004);
		});

		assert_eq!(
			captured.tree(),
			[
				"host",
				r#"  copying tree="/src""#,
				"other",
				r#"  copying tree="/src""#,
				r#"copying tree="/src""#,
				r#"copying tree="/src""#,
			]
		);
	}
}
