use std::collections::{HashMap, HashSet};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Result, anyhow, bail};
use nix_daemon::testing::{MemStore, info};
use nix_daemon::{
	BasicDerivation, BuildMode, BuildResult, BuildStatus, DerivationOutput, Field, LogMessage,
	Logger, PathInfo, ResultType, StoreRead, StoreWrite, Trust,
};
use nix_drv::{DrvGraph, DrvNode, DrvOutput};
use nix_store_path::{DrvPath, StorePath};
use tokio::io::AsyncRead;

use crate::builder::{Builder, BuilderCaps};
use crate::failure::{BuildFailure, FailureCache};
use crate::log::{BuildAttempt, BuildLog, LogEnd, LogSink};
use crate::schedule::{BuildEvent, CacheMode, HydraOpts};
use crate::store::BuilderStore;

pub type OutputMap = Vec<(String, Option<StorePath>)>;

pub enum Outcome {
	Fail {
		status: BuildStatus,
		message: String,
	},
	FailThenBuilt {
		times: usize,
		message: String,
	},
}

#[derive(Default)]
pub struct FakeDaemon {
	pub name: String,
	pub store: MemStore,
	pub substitutable: Mutex<HashMap<StorePath, PathInfo>>,
	pub roots: Mutex<HashSet<StorePath>>,
	pub builds: Mutex<HashMap<DrvPath, Outcome>>,
	pub built: Mutex<Vec<DrvPath>>,
	pub used: Mutex<HashSet<StorePath>>,
	pub options: Mutex<Vec<Vec<(String, String)>>>,
	pub output_map: Mutex<HashMap<DrvPath, OutputMap>>,
	pub build_calls: Mutex<HashMap<DrvPath, usize>>,
	pub build_logs: Mutex<HashMap<DrvPath, Vec<String>>>,
	pub build_lines: Mutex<HashMap<DrvPath, Vec<String>>>,
	pub build_delay: Mutex<HashMap<DrvPath, Duration>>,
	pub info_reads: Mutex<HashMap<StorePath, usize>>,
	pub info_delay: Mutex<Option<Duration>>,
	pub root_delay: Mutex<Option<Duration>>,
	pub down: AtomicBool,
	pub airgapped: AtomicBool,
}

impl FakeDaemon {
	pub fn new(name: &str) -> Arc<Self> {
		Arc::new(Self {
			name: name.to_owned(),
			..Self::default()
		})
	}

	pub fn holding(self: &Arc<Self>, infos: impl IntoIterator<Item = PathInfo>) -> Arc<Self> {
		for info in infos {
			self.store.insert(info);
		}
		self.clone()
	}

	pub fn substituting(self: &Arc<Self>, infos: impl IntoIterator<Item = PathInfo>) -> Arc<Self> {
		let mut substitutable = self.substitutable.lock().expect("lock");
		for info in infos {
			substitutable.insert(info.path.clone(), info);
		}
		drop(substitutable);
		self.clone()
	}

	pub fn on_build(self: &Arc<Self>, name: &str, outcome: Outcome) -> Arc<Self> {
		self.builds.lock().expect("lock").insert(drv(name), outcome);
		self.clone()
	}

	pub fn logging(self: &Arc<Self>, name: &str, messages: &[&str]) -> Arc<Self> {
		self.build_logs.lock().expect("lock").insert(
			drv(name),
			messages.iter().map(|m| (*m).to_owned()).collect(),
		);
		self.clone()
	}

	pub fn log_lines(self: &Arc<Self>, name: &str, lines: &[&str]) -> Arc<Self> {
		self.build_lines.lock().expect("lock").insert(
			drv(name),
			lines.iter().map(|line| (*line).to_owned()).collect(),
		);
		self.clone()
	}

	pub fn delaying(self: &Arc<Self>, name: &str, delay: Duration) -> Arc<Self> {
		self.build_delay
			.lock()
			.expect("lock")
			.insert(drv(name), delay);
		self.clone()
	}

	pub fn slow_infos(self: &Arc<Self>, delay: Duration) -> Arc<Self> {
		*self.info_delay.lock().expect("lock") = Some(delay);
		self.clone()
	}

	pub fn airgapped(self: &Arc<Self>) -> Arc<Self> {
		self.airgapped
			.store(true, std::sync::atomic::Ordering::SeqCst);
		self.clone()
	}

	pub fn disconnect(&self) {
		self.down.store(true, std::sync::atomic::Ordering::SeqCst);
	}

	fn check_up(&self) -> Result<()> {
		if self.down.load(std::sync::atomic::Ordering::SeqCst) {
			bail!("connection reset by peer on {}", self.name);
		}
		Ok(())
	}

	pub fn slow_roots(self: &Arc<Self>, delay: Duration) -> Arc<Self> {
		*self.root_delay.lock().expect("lock") = Some(delay);
		self.clone()
	}

	pub fn info_reads(&self, path: &StorePath) -> usize {
		self.info_reads
			.lock()
			.expect("lock")
			.get(path)
			.copied()
			.unwrap_or(0)
	}

	pub fn built(&self) -> Vec<DrvPath> {
		self.built.lock().expect("lock").clone()
	}

	pub fn build_calls(&self, name: &str) -> usize {
		self.build_calls
			.lock()
			.expect("lock")
			.get(&drv(name))
			.copied()
			.unwrap_or(0)
	}

	pub fn rooted(&self, path: &StorePath) -> bool {
		self.roots.lock().expect("lock").contains(path)
	}

	pub fn used_without_root(&self) -> Vec<StorePath> {
		let roots = self.roots.lock().expect("lock");
		let mut unrooted: Vec<StorePath> = self
			.used
			.lock()
			.expect("lock")
			.iter()
			.filter(|path| !roots.contains(*path))
			.cloned()
			.collect();
		unrooted.sort();
		unrooted
	}

	fn substitute(&self, path: &StorePath) -> bool {
		let substitutable = self.substitutable.lock().expect("lock");
		let mut closure = Vec::new();
		let mut stack = vec![path.clone()];
		let mut seen = HashSet::new();
		while let Some(path) = stack.pop() {
			if !seen.insert(path.clone()) || self.store.has(&path) {
				continue;
			}
			let Some(info) = substitutable.get(&path) else {
				return false;
			};
			stack.extend(info.references.iter().cloned());
			closure.push(info.clone());
		}
		for info in closure {
			self.store.insert(info);
		}
		true
	}
}

#[derive(Clone)]
pub struct FakeConn(pub Arc<FakeDaemon>, MemStore, Option<Arc<Mutex<Logger>>>);

impl FakeConn {
	pub fn new(daemon: &Arc<FakeDaemon>) -> Self {
		Self(daemon.clone(), daemon.store.clone(), None)
	}

	pub fn trust(&self) -> Trust {
		Trust::Trusted
	}

	pub fn set_logger(&mut self, logger: Logger) {
		self.2 = Some(Arc::new(Mutex::new(logger)));
	}

	pub async fn set_options_with(&mut self, overrides: &[(&str, &str)]) -> Result<()> {
		self.0.options.lock().expect("lock").push(
			overrides
				.iter()
				.map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
				.collect(),
		);
		Ok(())
	}

	pub async fn query_valid_paths(
		&mut self,
		paths: &[StorePath],
		substitute: bool,
	) -> Result<Vec<StorePath>> {
		self.0.check_up()?;
		if substitute {
			if self.0.airgapped.load(std::sync::atomic::Ordering::SeqCst)
				&& paths.iter().any(|path| !self.0.store.has(path))
			{
				bail!(
					"unable to download narinfo on {}: SSL peer certificate was not OK",
					self.0.name
				);
			}
			for path in paths {
				if !self.0.store.has(path) {
					self.0.substitute(path);
				}
			}
		}
		self.1.query_valid(paths).await
	}

	pub async fn add_temp_roots(&mut self, paths: &[StorePath]) -> Result<()> {
		let delay = *self.0.root_delay.lock().expect("lock");
		if let Some(delay) = delay {
			tokio::time::sleep(delay).await;
		}
		self.0
			.roots
			.lock()
			.expect("lock")
			.extend(paths.iter().cloned());
		Ok(())
	}

	pub async fn query_derivation_output_map(&mut self, drv_path: &DrvPath) -> Result<OutputMap> {
		self.0
			.output_map
			.lock()
			.expect("lock")
			.get(drv_path)
			.cloned()
			.ok_or_else(|| anyhow!("{drv_path} has no output map on {}", self.0.name))
	}

	pub async fn build_derivation(
		&mut self,
		drv_path: &DrvPath,
		drv: &BasicDerivation,
		_mode: BuildMode,
	) -> Result<BuildResult> {
		*self
			.0
			.build_calls
			.lock()
			.expect("lock")
			.entry(drv_path.clone())
			.or_default() += 1;
		for input in &drv.input_srcs {
			if !self.0.store.has(input) {
				bail!("{input} is not valid on {}", self.0.name);
			}
		}
		self.0
			.used
			.lock()
			.expect("lock")
			.extend(drv.input_srcs.iter().cloned());
		let lines = self
			.0
			.build_lines
			.lock()
			.expect("lock")
			.get(drv_path)
			.cloned();
		if let (Some(lines), Some(logger)) = (lines, &self.2) {
			let mut logger = logger.lock().expect("lock");
			for line in lines {
				logger(LogMessage::Result {
					id: 0,
					result: ResultType::BuildLogLine,
					fields: vec![Field::String(line)],
				});
			}
		}
		let delay = self
			.0
			.build_delay
			.lock()
			.expect("lock")
			.get(drv_path)
			.copied();
		if let Some(delay) = delay {
			tokio::time::sleep(delay).await;
		}
		self.0.check_up()?;
		let logs = self
			.0
			.build_logs
			.lock()
			.expect("lock")
			.get(drv_path)
			.cloned();
		if let (Some(logs), Some(logger)) = (logs, &self.2) {
			let mut logger = logger.lock().expect("lock");
			for text in logs {
				logger(LogMessage::Message { text });
			}
		}

		let outputs: Vec<PathInfo> = {
			let mut builds = self.0.builds.lock().expect("lock");
			match builds.get_mut(drv_path) {
				None => default_outputs(drv),
				Some(Outcome::Fail { status, message }) => {
					return Ok(failed(*status, message));
				}
				Some(Outcome::FailThenBuilt { times, message }) => {
					if *times > 0 {
						*times -= 1;
						return Ok(failed(BuildStatus::MiscFailure, message));
					}
					default_outputs(drv)
				}
			}
		};
		let built_outputs = outputs
			.iter()
			.map(|info| ("out".to_owned(), info.path.to_string()))
			.collect();
		for info in outputs {
			self.0.store.insert(info);
		}
		self.0.built.lock().expect("lock").push(drv_path.clone());
		Ok(BuildResult {
			status: BuildStatus::Built,
			error_msg: String::new(),
			times_built: 1,
			is_non_deterministic: false,
			start_time: 0,
			stop_time: 1,
			cpu_user: None,
			cpu_system: None,
			built_outputs,
		})
	}
}

fn failed(status: BuildStatus, message: &str) -> BuildResult {
	BuildResult {
		status,
		error_msg: message.to_owned(),
		times_built: 0,
		is_non_deterministic: false,
		start_time: 0,
		stop_time: 0,
		cpu_user: None,
		cpu_system: None,
		built_outputs: Vec::new(),
	}
}

fn default_outputs(drv: &BasicDerivation) -> Vec<PathInfo> {
	let references: Vec<&StorePath> = drv.input_srcs.iter().collect();
	drv.outputs
		.values()
		.filter_map(DerivationOutput::path)
		.map(|path| info(path, &references, 64))
		.collect()
}

impl StoreRead for FakeConn {
	async fn query_path_info(&mut self, path: &StorePath) -> Result<Option<PathInfo>> {
		*self
			.0
			.info_reads
			.lock()
			.expect("lock")
			.entry(path.clone())
			.or_default() += 1;
		let delay = *self.0.info_delay.lock().expect("lock");
		if let Some(delay) = delay {
			tokio::time::sleep(delay).await;
		}
		self.1.query_path_info(path).await
	}

	async fn nar(&mut self, info: &PathInfo) -> Result<impl AsyncRead + Unpin + Send + '_> {
		self.0.used.lock().expect("lock").insert(info.path.clone());
		self.1.nar(info).await
	}
}

impl StoreWrite for FakeConn {
	async fn query_valid(&mut self, paths: &[StorePath]) -> Result<Vec<StorePath>> {
		self.1.query_valid(paths).await
	}

	async fn add(&mut self, info: &PathInfo, nar: impl AsyncRead + Unpin + Send) -> Result<()> {
		self.1.add(info, nar).await
	}
}

fn store_path(path: String) -> StorePath {
	StorePath::parse(&path).expect("fixture paths are valid")
}

pub(crate) fn drv(name: &str) -> DrvPath {
	DrvPath::parse(&format!(
		"/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-{name}.drv"
	))
	.expect("fixture paths are valid")
}

pub(crate) fn out(name: &str) -> StorePath {
	store_path(format!(
		"/nix/store/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-{name}"
	))
}

pub(crate) fn old(name: &str) -> StorePath {
	store_path(format!(
		"/nix/store/dddddddddddddddddddddddddddddddd-{name}"
	))
}

pub(crate) fn src(name: &str) -> StorePath {
	store_path(format!(
		"/nix/store/cccccccccccccccccccccccccccccccc-{name}"
	))
}

pub(crate) fn node(name: &str, deps: &[&str], srcs: &[&str]) -> DrvNode {
	DrvNode {
		name: name.to_owned(),
		system: "x86_64-linux".to_owned(),
		builder: "/bin/sh".to_owned(),
		args: Vec::new(),
		env: HashMap::new(),
		structured_attrs: None,
		required_system_features: Vec::new(),
		input_drvs: deps
			.iter()
			.map(|dep| (drv(dep), vec!["out".to_owned()]))
			.collect(),
		input_srcs: srcs.iter().map(|s| src(s)).collect(),
		outputs: [(
			"out".to_owned(),
			DrvOutput::InputAddressed { path: out(name) },
		)]
		.into_iter()
		.collect(),
	}
}

pub(crate) fn graph(root: &str, nodes: Vec<DrvNode>) -> DrvGraph {
	DrvGraph {
		root: drv(root),
		nodes: nodes
			.into_iter()
			.map(|node| (drv(&node.name), node))
			.collect(),
	}
}

pub(crate) fn output(name: &str, references: &[&str], nar_size: u64) -> PathInfo {
	let references: Vec<StorePath> = references.iter().map(|r| out(r)).collect();
	let refs: Vec<&StorePath> = references.iter().collect();
	info(&out(name), &refs, nar_size)
}

pub(crate) fn source(name: &str, nar_size: u64) -> PathInfo {
	info(&src(name), &[], nar_size)
}

pub(crate) async fn builder(
	daemon: &Arc<FakeDaemon>,
	system: &str,
	max_jobs: usize,
) -> Arc<Builder> {
	let caps = BuilderCaps {
		system: system.to_owned(),
		extra_platforms: Vec::new(),
		system_features: Vec::new(),
		max_jobs,
	};
	Arc::new(
		Builder::connect(
			daemon.name.clone(),
			BuilderStore::fake(daemon.clone()),
			caps,
		)
		.await
		.expect("connecting to a fake daemon cannot fail"),
	)
}

#[derive(Default)]
pub(crate) struct Events(Mutex<Vec<BuildEvent>>);

impl Events {
	pub fn sink(&self) -> impl Fn(BuildEvent) + Send + Sync + '_ {
		move |event| self.0.lock().expect("lock").push(event)
	}

	pub fn take(&self) -> Vec<BuildEvent> {
		std::mem::take(&mut *self.0.lock().expect("lock"))
	}
}

pub(crate) fn summarize(events: &[BuildEvent]) -> Vec<String> {
	events
		.iter()
		.filter(|event| !matches!(event, BuildEvent::Settled { .. }))
		.map(|event| match event {
			BuildEvent::Planned {
				builds, closure, ..
			} => {
				format!("planned builds={builds} closure={closure}")
			}
			BuildEvent::Started { name, builder, .. } => format!("started {name} on {builder}"),
			BuildEvent::Skipped { name, builder, .. } => format!("skipped {name} on {builder}"),
			BuildEvent::Progress { done, total, built } => {
				format!("progress {done}/{total} built={built}")
			}
			BuildEvent::Finished { stats } => {
				format!("finished {} on {}", stats.name, stats.builder)
			}
			BuildEvent::Failed { name, error, .. } => format!("failed {name}: {error}"),
			BuildEvent::Retrying {
				name,
				attempt,
				max,
				error,
				..
			} => format!("retrying {name} {attempt}/{max}: {error}"),
			BuildEvent::Cancelled {
				name, failed_dep, ..
			} => {
				format!("cancelled {name} because of {failed_dep}")
			}
			BuildEvent::Stopped { reason } => format!("stopped: {reason}"),
			BuildEvent::Settled { .. } => unreachable!("filtered out above"),
		})
		.collect()
}

pub(crate) fn opts() -> HydraOpts {
	HydraOpts {
		copy_jobs: 2,
		cache: CacheMode::Off,
		stats_dir: None,
		build_attempts: 1,
		builder_wait: None,
		infra_failure_limit: None,
	}
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Recorded {
	pub drv: DrvPath,
	pub retry: usize,
	pub lines: Vec<String>,
	pub end: &'static str,
}

#[derive(Default)]
pub(crate) struct RecordingSink(Arc<Mutex<Vec<Recorded>>>);

impl RecordingSink {
	pub fn attempts(&self) -> Vec<Recorded> {
		self.0.lock().expect("lock").clone()
	}
}

struct RecordingLog {
	sink: Arc<Mutex<Vec<Recorded>>>,
	record: Recorded,
}

impl BuildLog for RecordingLog {
	fn line(&mut self, line: &str) {
		self.record.lines.push(line.to_owned());
	}

	fn finish(self: Box<Self>, end: LogEnd<'_>) {
		let mut record = self.record;
		record.end = match end {
			LogEnd::Built => "built",
			LogEnd::Failed(_) => "failed",
			LogEnd::Interrupted => "interrupted",
		};
		self.sink.lock().expect("lock").push(record);
	}
}

impl LogSink for RecordingSink {
	fn open(&self, attempt: BuildAttempt<'_>) -> Box<dyn BuildLog> {
		Box::new(RecordingLog {
			sink: self.0.clone(),
			record: Recorded {
				drv: attempt.drv.clone(),
				retry: attempt.retry,
				lines: Vec::new(),
				end: "",
			},
		})
	}
}

#[derive(Default)]
pub(crate) struct MemFailureCache(Mutex<HashMap<DrvPath, String>>);

impl MemFailureCache {
	pub fn knowing(name: &str, message: &str) -> Arc<Self> {
		let cache = Self::default();
		cache
			.0
			.lock()
			.expect("lock")
			.insert(drv(name), message.to_owned());
		Arc::new(cache)
	}

	pub fn recorded(&self) -> Vec<DrvPath> {
		let mut recorded: Vec<DrvPath> = self.0.lock().expect("poison").keys().cloned().collect();
		recorded.sort();
		recorded
	}
}

impl FailureCache for MemFailureCache {
	fn lookup(&self, drv: &DrvPath) -> Option<String> {
		self.0.lock().expect("lock").get(drv).cloned()
	}

	fn record(&self, failure: &BuildFailure) {
		self.0
			.lock()
			.expect("lock")
			.insert(failure.drv.clone(), failure.message.clone());
	}
}
