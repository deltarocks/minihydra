use std::collections::{BTreeMap, HashMap, HashSet};
use std::future::Future;
use std::mem;
use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};
use std::sync::{Arc, Mutex, PoisonError, Weak};
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, anyhow, bail};
use camino::Utf8PathBuf;
use futures::FutureExt as _;
use futures::future::{AbortHandle, abortable};
use futures::stream::{FuturesUnordered, StreamExt as _, TryStreamExt as _};
use nix_daemon::{
	BuildMode, BuildStatus, Field, Flight, FlightGuard, LogMessage, ResultType, SingleFlight,
	StoreReadFactory, StoreWrite as _, StoreWriteFactory, UnixDaemon, in_span, record_error,
	try_in_span,
};
use nix_drv::{DrvGraph, DrvNode, DrvOutput};
use nix_remote_store::{AtticCache, HttpCache};
use nix_store_path::{DrvPath, Pname, StorePath};
use tokio::{select, spawn};
use tokio::sync::{OnceCell, Semaphore, watch};
use tokio::task::JoinHandle;
use tokio::time::timeout_at;
use tokio_util::sync::CancellationToken;
use tracing::field::{Empty, display};
use tracing::{Instrument as _, Span, debug, info, warn};

#[cfg(feature = "progress")]
use goodlog_progress::SpanExt as _;

use crate::builder::{
	Builder, PROBE_CONCURRENCY, SUBSTITUTE_COST_SECS, VALID_BATCH, accepted_by_any, pick, pick_any,
};
use crate::convert::to_basic;
use crate::ensure::{Dst, PUSH_ROOTS, REALISE_LOCALLY, REALISE_ON, TRANSFER, ensure};
use crate::estimate::{Destination, Forecast, ForecastRun, Planned, is_local, remaining_bytes};
use crate::failure::{BuildFailure, FailureCache, FailureKind, NoBuilder, headline, plain};
use crate::fleet::Fleet;
use crate::graph::{Order, advance, failure_report, unbuildable_systems};
use crate::history::{History, NodeHistory};
use crate::knowledge::{Knowledge, Site};
use crate::log::{BuildAttempt, LogEnd, LogGuard, LogSink, SharedLog};
use crate::pool::{BuilderGone, BuilderId, Pool};
use crate::span::work_span;
use crate::stats::{BuildStats, PhaseStats, secs};
use crate::store::{BuilderConn, BuilderStore, valid_chunk};
use crate::target::Target;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CacheMode {
	/// The cache is not touched at all.
	Off,
	/// Build results are pushed to the cache, but paths move between machines directly. A failed
	/// push is a warning: the cache is a convenience here, not part of the critical path.
	#[default]
	Push,
	/// The cache is the transport. A builder that needs a path fetches it from the cache instead of
	/// receiving it from us, so a failed push is fatal - something downstream is going to look for
	/// that path and not find it.
	Transport,
}

impl CacheMode {
	pub fn uploads(self) -> bool {
		!matches!(self, Self::Off)
	}

	fn upload_is_fatal(self) -> bool {
		matches!(self, Self::Transport)
	}
}

/// Where the roots have to be once the run is over. Everything else in the closure is an
/// implementation detail of the build and may be left wherever it happened to land.
#[derive(Default)]
pub enum RootDest {
	/// Nowhere in particular; the caller only wanted the paths built.
	None,
	/// The local store, which is where they have to be to be gc-rooted here or relayed onwards.
	#[default]
	Local,
	/// A store that is not part of the pool - the deploy target. Paths go there from whoever built
	/// them, and the local store is skipped entirely.
	Store { name: String, store: BuilderStore },
	/// The cache, and nothing else. Whoever wants the roots substitutes them from there.
	Cache,
}

#[derive(Debug, Clone)]
pub struct HydraOpts {
	pub copy_jobs: usize,
	pub cache: CacheMode,
	pub stats_dir: Option<Utf8PathBuf>,
	// For transient errors
	pub build_attempts: usize,
	pub builder_wait: Option<Duration>,
	pub infra_failure_limit: Option<usize>,
}

impl Default for HydraOpts {
	fn default() -> Self {
		Self {
			copy_jobs: 4,
			cache: CacheMode::default(),
			stats_dir: None,
			build_attempts: 3,
			builder_wait: None,
			infra_failure_limit: None,
		}
	}
}

pub struct Job<'a> {
	pub graph: &'a DrvGraph,
	pub wants: Vec<Want>,
	pub roots: RootDest,
	pub target: Option<(String, BuilderStore)>,
	pub previous: Option<StorePath>,
	pub cancel: CancellationToken,
}

impl<'a> Job<'a> {
	pub fn root(graph: &'a DrvGraph, outputs: &[String], roots: RootDest) -> Self {
		Self {
			graph,
			wants: vec![Want {
				drv: graph.root.clone(),
				outputs: outputs.to_vec(),
			}],
			roots,
			target: None,
			previous: None,
			cancel: CancellationToken::new(),
		}
	}
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Want {
	pub drv: DrvPath,
	pub outputs: Vec<String>,
}

#[derive(Debug, Clone)]
pub enum DrvOutcome {
	Built(BuildStats),
	Present { on: String, waited: bool },
	Substituted { on: String },
	Failed(Arc<BuildFailure>),
	DependencyFailed { dep: DrvPath },
	Cancelled,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WantOutcome {
	Ok,
	Failed { cause: DrvPath },
	Cancelled,
}

#[derive(Debug, Clone)]
#[non_exhaustive]
pub enum BuildEvent {
	Planned {
		builds: usize,
		closure: usize,
		drvs: Vec<DrvPath>,
	},
	Started {
		drv: DrvPath,
		name: String,
		builder: String,
	},
	Skipped {
		drv: DrvPath,
		name: String,
		builder: String,
	},
	Progress {
		done: usize,
		total: usize,
		built: usize,
	},
	Finished {
		stats: BuildStats,
	},
	Failed {
		drv: DrvPath,
		name: String,
		error: String,
	},
	Retrying {
		drv: DrvPath,
		name: String,
		attempt: usize,
		max: usize,
		error: String,
	},
	Cancelled {
		drv: DrvPath,
		name: String,
		failed_dep: DrvPath,
	},
	Settled {
		drv: DrvPath,
		outcome: DrvOutcome,
	},
	Stopped {
		reason: String,
	},
}

pub struct BuildReport {
	pub outputs: HashMap<DrvPath, HashMap<String, StorePath>>,
	pub drvs: HashMap<DrvPath, DrvOutcome>,
	pub wants: Vec<WantOutcome>,
	pub delivery: Result<()>,
	pub cancelled: bool,
	pub aborted: Option<String>,
}

impl BuildReport {
	fn cancelled(wants: &[Want]) -> Self {
		Self {
			outputs: HashMap::new(),
			drvs: HashMap::new(),
			wants: vec![WantOutcome::Cancelled; wants.len()],
			delivery: Ok(()),
			cancelled: true,
			aborted: None,
		}
	}

	pub fn failures(&self) -> HashMap<DrvPath, String> {
		self.drvs
			.iter()
			.filter_map(|(drv, outcome)| match outcome {
				DrvOutcome::Failed(failure) => Some((drv.clone(), failure.message.clone())),
				_ => None,
			})
			.collect()
	}
}

enum Step {
	Built(Box<BuildStats>),
	Present { on: String },
	Substituted { on: String },
}

fn as_failure(drv_path: &DrvPath, node: &DrvNode, error: anyhow::Error) -> BuildFailure {
	match error.downcast::<BuildFailure>() {
		Ok(failure) => failure,
		Err(error) => BuildFailure {
			drv: drv_path.clone(),
			name: node.name.clone(),
			builder: None,
			status: None,
			kind: if error.chain().any(|cause| cause.is::<NoBuilder>()) {
				FailureKind::NoBuilder
			} else {
				FailureKind::Infrastructure
			},
			message: format!("{error:#}"),
			cached: false,
		},
	}
}

fn fixed_output(node: &DrvNode) -> bool {
	node.outputs
		.values()
		.any(|output| matches!(output, DrvOutput::CaFixed { .. }))
}

fn failure_kind(fixed_output: bool, status: BuildStatus, message: &str) -> FailureKind {
	if matches!(
		status,
		BuildStatus::TransientFailure
			| BuildStatus::MiscFailure
			| BuildStatus::TimedOut
			| BuildStatus::NoSubstituters
	) {
		return FailureKind::Infrastructure;
	}
	let lower = message.to_lowercase();
	if TRANSIENT_PATTERNS
		.iter()
		.any(|pattern| lower.contains(pattern))
	{
		return FailureKind::Infrastructure;
	}
	if fixed_output && status != BuildStatus::HashMismatch && !lower.contains("hash mismatch") {
		return FailureKind::Infrastructure;
	}
	FailureKind::Build
}

fn retryable(error: &anyhow::Error) -> bool {
	transient(error)
		|| error
			.downcast_ref::<BuildFailure>()
			.is_some_and(|failure| failure.kind == FailureKind::Infrastructure)
}

type Events<'a> = &'a (dyn Fn(BuildEvent) + Send + Sync);

const RETRY_DELAY: Duration = Duration::from_secs(5);

const TRANSIENT_PATTERNS: &[&str] = &[
	"(transientfailure)",
	"(timedout)",
	"could not resolve host",
	"couldn't resolve host",
	"temporary failure in name resolution",
	"timed out",
	"timeout was reached",
	"connection reset",
	"connection refused",
	"couldn't connect to server",
	"broken pipe",
	"unexpected end-of-file",
	"unexpected eof",
	"transfer closed with",
	"ssl connect error",
	"http error 5",
	"network is unreachable",
	"no route to host",
	"too many open files",
];

fn transient(error: &anyhow::Error) -> bool {
	if error.chain().any(|cause| cause.is::<BuilderGone>()) {
		return true;
	}
	let text = format!("{error:#}").to_lowercase();
	TRANSIENT_PATTERNS
		.iter()
		.any(|pattern| text.contains(pattern))
}

fn is_error_message(text: &str) -> bool {
	plain(text).trim_start().starts_with("error:")
}

type Resolved = HashMap<DrvPath, HashMap<String, StorePath>>;

#[derive(Default)]
pub(crate) struct Plan {
	builds: HashMap<DrvPath, Vec<String>>,
	resolved: Resolved,
}

/// Output paths of one derivation. Input addressed outputs are already in the drv JSON, but fixed
/// output ones are not (nix cannot print them without a store dir), so those get
/// resolved through the local daemon, which has every `.drv` because we just evaluated them.
/// `BuildDerivation` sends the whole output set, so a fixed output we never asked for still needs its path on the wire.
async fn resolve_into(
	resolved: &mut Resolved,
	drv_path: &DrvPath,
	node: &DrvNode,
	local: &mut BuilderConn,
) -> Result<()> {
	if resolved.contains_key(drv_path) {
		return Ok(());
	}
	let mut here = HashMap::new();
	let mut unresolved = false;
	for name in node.outputs.keys() {
		match node.output_path(name) {
			Some(path) => {
				here.insert(name.clone(), path.clone());
			}
			None => unresolved = true,
		}
	}
	if unresolved {
		let map = local
			.query_derivation_output_map(drv_path)
			.await
			.with_context(|| format!("querying the outputs of {drv_path}"))?;
		for (name, path) in map {
			let Some(path) = path else { continue };
			here.insert(name, path);
		}
	}
	resolved.insert(drv_path.clone(), here);
	Ok(())
}

fn output_paths(
	resolved: &Resolved,
	drv_path: &DrvPath,
	names: &[String],
) -> Result<Vec<StorePath>> {
	let here = resolved
		.get(drv_path)
		.ok_or_else(|| anyhow!("{drv_path} is not in the graph"))?;
	names
		.iter()
		.map(|name| {
			here.get(name)
				.cloned()
				.ok_or_else(|| anyhow!("the path of output {name} of {drv_path} is unknown"))
		})
		.collect()
}

fn sorted(names: &HashSet<String>) -> Vec<String> {
	let mut names: Vec<String> = names.iter().cloned().collect();
	names.sort_unstable();
	names
}

fn inputs_of(node: &DrvNode, resolved: &Resolved) -> Result<Vec<StorePath>> {
	let mut inputs: Vec<StorePath> = node.input_srcs.clone();
	for (dep, names) in &node.input_drvs {
		inputs.extend(output_paths(resolved, dep, names)?);
	}
	inputs.sort();
	inputs.dedup();
	Ok(inputs)
}

fn plan_builds(
	graph: &DrvGraph,
	wants: &[Want],
	resolved: &Resolved,
	anywhere: impl Fn(&StorePath) -> bool,
) -> Result<HashMap<DrvPath, Vec<String>>> {
	let mut builds = HashMap::new();
	let mut wanted: HashMap<DrvPath, HashSet<String>> = HashMap::new();
	for want in wants {
		wanted
			.entry(want.drv.clone())
			.or_default()
			.extend(want.outputs.iter().cloned());
	}
	let mut frontier: Vec<DrvPath> = wanted.keys().cloned().collect();
	frontier.sort_unstable();
	while !frontier.is_empty() {
		let mut resolved_frontier = Vec::with_capacity(frontier.len());
		for drv_path in mem::take(&mut frontier) {
			let names = sorted(&wanted[&drv_path]);
			let outs = output_paths(resolved, &drv_path, &names)?;
			resolved_frontier.push((drv_path, names, outs));
		}
		let level = advance(graph, &mut wanted, resolved_frontier, &anywhere)?;
		builds.extend(level.builds);
		frontier = level.next;
	}
	Ok(builds)
}

async fn deliver_roots(
	roots: &[StorePath],
	fleet: &Fleet,
	dest: &RootDest,
	target: Option<&Target<'_>>,
) -> Result<()> {
	match dest {
		RootDest::None => Ok(()),
		RootDest::Local => try_in_span(
			work_span!("materialising the result", on = "local"),
			ensure(
				fleet,
				Dst::Local,
				roots,
				REALISE_LOCALLY,
				"the result",
				target,
			),
		)
		.await
		.context("materialising the result locally"),
		RootDest::Store { name, store } => try_in_span(
			work_span!("delivering the result", to = %name),
			ensure(
				fleet,
				Dst::Foreign { name, store },
				roots,
				REALISE_ON,
				"the result",
				None,
			),
		)
		.await
		.with_context(|| format!("delivering the result to {name}")),
		RootDest::Cache => try_in_span(
			work_span!("delivering the result", to = "attic"),
			ensure(fleet, Dst::Attic, roots, PUSH_ROOTS, "the result", target),
		)
		.await
		.context("delivering the result to the cache"),
	}
}

pub(crate) struct Run<'a> {
	pub fleet: &'a Fleet,
	pub plan: &'a Plan,
	pub roots: &'a RootDest,
	pub on_event: Events<'a>,
	pub target: Option<Target<'a>>,
	uploads: Mutex<Vec<JoinHandle<()>>>,
	predicted: OnceCell<HashSet<Pname>>,
	eager: Semaphore,
	forecast: Option<ForecastRun<'a>>,
}

impl Run<'_> {
	fn emit(&self, event: BuildEvent) {
		if let (Some(forecast), BuildEvent::Settled { drv, outcome }) = (&self.forecast, &event) {
			forecast.settled(drv, matches!(outcome, DrvOutcome::Cancelled));
		}
		(self.on_event)(event);
	}

	fn predicts(&self, pname: &Pname) -> bool {
		matches!(self.roots, RootDest::Local | RootDest::Store { .. })
			&& self
				.predicted
				.get()
				.is_some_and(|names| names.contains(pname))
	}

	fn spawn_upload(&self, upload: impl Future<Output = ()> + Send + 'static) {
		self.uploads
			.lock()
			.expect("poison")
			.push(spawn(upload));
	}

	async fn finish_uploads(&self) {
		let handles = mem::take(&mut *self.uploads.lock().expect("poison"));
		for handle in handles {
			if let Err(e) = handle.await {
				warn!("an upload task did not finish: {e}");
			}
		}
	}

	fn skipped(&self, drv_path: &DrvPath, node: &DrvNode, builder: &Builder) {
		self.emit(BuildEvent::Skipped {
			drv: drv_path.clone(),
			name: node.name.clone(),
			builder: builder.name.clone(),
		});
	}
}

struct Progress {
	done: usize,
	total: usize,
	built: usize,
}

impl Progress {
	fn tick(&mut self, run: &Run<'_>) {
		self.done += 1;
		run.emit(BuildEvent::Progress {
			done: self.done,
			total: self.total,
			built: self.built,
		});
	}
}

async fn substitute_only(
	run: &Run<'_>,
	outs: &[StorePath],
	drv_path: &DrvPath,
	node: &DrvNode,
) -> Result<String> {
	let fleet = run.fleet;
	let (id, host, _assignment) = pick_any(&fleet.builders.view(), SUBSTITUTE_COST_SECS)?;

	let _permit = host.acquire_query().await;
	let mut conn = host.open().await?;
	host.root(outs).await?;

	let have = conn
		.query_valid_paths(outs, true)
		.await
		.with_context(|| format!("substituting the outputs of {} on {}", node.name, host.name))?;
	if have.len() != outs.len() {
		bail!("no substituter has the outputs of {} either", node.name);
	}

	run.skipped(drv_path, node, &host);
	fleet.knowledge.learn_present(Site::Builder(id), outs);
	Ok(host.name.clone())
}

async fn probe(fleet: &Fleet, node: &DrvNode, paths: &[StorePath]) {
	let probes = fleet
		.builders
		.view()
		.into_iter()
		.filter(|(_, builder)| builder.accepts(node))
		.map(|(id, builder)| async move {
			let site = Site::Builder(id);
			let ask: Vec<StorePath> = paths
				.iter()
				.filter(|path| !fleet.knowledge.known(site, path))
				.cloned()
				.collect();
			if ask.is_empty() {
				return;
			}
			let present = match builder.prime_valid(&ask).await {
				Ok(present) => present,
				Err(e) => {
					warn!("{}: probing {} paths: {e:#}", builder.name, ask.len());
					return;
				}
			};
			fleet.knowledge.learn(site, &present, &ask);
			let present: Vec<StorePath> = present.into_iter().collect();
			if let Err(e) = builder.root(&present).await {
				warn!("{}: rooting probed paths: {e:#}", builder.name);
			}
		});
	futures::future::join_all(probes).await;
}

async fn build_one(
	run: &Run<'_>,
	drv_path: &DrvPath,
	node: &DrvNode,
	attempt: usize,
	building: &Span,
) -> Result<Step> {
	let fleet = run.fleet;
	let plan = run.plan;
	let knowledge = &fleet.knowledge;
	let retry = (attempt > 1).then_some(attempt);
	let Some(wanted) = plan.builds.get(drv_path) else {
		bail!("{drv_path} was never planned");
	};
	let outs = output_paths(&plan.resolved, drv_path, wanted)?;
	let inputs = inputs_of(node, &plan.resolved)?;
	let cost_secs = fleet
		.history
		.expected(&drv_path.pname())
		.await
		.map(|entry| entry.cost_secs())
		.unwrap_or(crate::builder::ASSUMED_BUILD_SECS);

	if let Some(id) = knowledge.holder_of_all(&outs) {
		let holder = fleet.builder(id)?;
		holder.root(&outs).await?;
		run.skipped(drv_path, node, &holder);
		return Ok(Step::Present {
			on: holder.name.clone(),
		});
	}

	in_span(
		work_span!("sizing inputs", drv = %node.name),
		knowledge.describe(&inputs, fleet),
	)
	.await;
	in_span(
		work_span!("probing inputs", drv = %node.name),
		probe(fleet, node, &knowledge.paths(&inputs)),
	)
	.await;

	let mut pool_changed = fleet.builders.subscribe();
	let deadline = fleet
		.opts
		.builder_wait
		.map(|wait| tokio::time::Instant::now() + wait);
	let (id, builder, _assignment) = loop {
		match pick(&fleet.builders.view(), node, &inputs, cost_secs, knowledge) {
			Ok(found) => break found,
			Err(no_builder) => {
				if let Some(deadline) = deadline
					&& timeout_at(deadline, pool_changed.changed()).await.is_ok()
				{
					continue;
				}
				return substitute_only(run, &outs, drv_path, node)
					.await
					.map_err(|e| anyhow::Error::new(NoBuilder(format!("{no_builder:#}: {e:#}"))))
					.map(|on| Step::Substituted { on });
			}
		}
	};

	// Everything up to the build itself is store metadata and transfers.
	let query_permit = builder.acquire_query().await;
	let mut conn = builder.take_conn().await?;

	// A concurrent gc on the builder must not be able to drop an input between the moment
	// we observe it and the moment the build consumes it.
	let mut rooted = outs.clone();
	rooted.extend(inputs.iter().cloned());
	builder.root(&rooted).await?;

	// substitute = false - substitution here is transitive: asking the builder to
	// substitute one output pulls that output's whole closure, so doing it per derivation turns a
	// cheap check into an unbounded download. What gets fetched is decided by us instead, below.
	let (valid, _) = try_in_span(
		work_span!(
			"checking outputs and inputs",
			drv = %node.name,
			on = %builder.name,
			attempt = retry
		),
		conn.partition_valid(&rooted, false),
	)
	.await
	.with_context(|| format!("checking {} on {}", node.name, builder.name))?;
	let valid: HashSet<StorePath> = valid.into_iter().collect();
	knowledge.learn_present(
		Site::Builder(id),
		&valid.iter().cloned().collect::<Vec<StorePath>>(),
	);

	let step = if !outs.is_empty() && outs.iter().all(|path| valid.contains(path)) {
		run.skipped(drv_path, node, &builder);
		builder.put_conn(conn).await;
		Step::Present {
			on: builder.name.clone(),
		}
	} else {
		let missing: Vec<StorePath> = inputs
			.iter()
			.filter(|path| !valid.contains(*path))
			.cloned()
			.collect();

		// Whatever the builder lacks has to come from us, from the builder that made it, or through a
		// substitution into the local store on the way.
		builder.put_conn(conn).await;
		if !missing.is_empty() {
			try_in_span(
				work_span!(
					"fetching inputs",
					drv = %node.name,
					on = %builder.name,
					needed_by = %node.name,
					attempt = retry
				),
				ensure(
					fleet,
					Dst::Builder {
						id,
						builder: &builder,
					},
					&missing,
					TRANSFER,
					&format!("inputs of {}", node.name),
					run.target.as_ref(),
				),
			)
			.await?;
		}

		// Inputs are in place, so from here on this is a real build and it has to wait for a slot.
		drop(query_permit);
		let _build_permit = builder.acquire().await;
		let mut conn = builder.take_conn().await?;

		run.emit(BuildEvent::Started {
			drv: drv_path.clone(),
			name: node.name.clone(),
			builder: builder.name.clone(),
		});

		building.record("on", display(&builder.name));
		if let Some(forecast) = &run.forecast {
			forecast.started(drv_path, id, building);
		}

		// Pooled connections outlive a single build, so the logger has to be replaced for every one
		// of them or the lines get attributed to whichever derivation ran first.
		let log = SharedLog::open(
			fleet.logs.as_ref(),
			BuildAttempt {
				drv: drv_path,
				name: &node.name,
				builder: &builder.name,
				retry: attempt,
			},
		);
		let _log_guard = LogGuard(log.clone());
		let sink = log.clone();
		let logged = format!("{}> ", node.name);
		let reported = building.clone();
		let errors = Arc::new(Mutex::new(Vec::<String>::new()));
		let collected = errors.clone();
		let phases = Arc::new(Mutex::new(Vec::<(String, Instant)>::new()));
		let marked = phases.clone();
		conn.set_logger(Box::new(move |msg| match msg {
			LogMessage::Result {
				result: ResultType::BuildLogLine | ResultType::PostBuildLogLine,
				fields,
				..
			} => {
				for field in &fields {
					if let Field::String(line) = field {
						info!(target: "minihydra", "{logged}{line}");
						sink.with(|log| log.line(line));
					}
				}
			}
			LogMessage::Result {
				result: ResultType::SetPhase,
				fields,
				..
			} => {
				if let Some(Field::String(phase)) = fields.first() {
					debug!(target: "minihydra", "{logged}{phase}");
					sink.with(|log| log.phase(phase));
					marked
						.lock()
						.expect("poison")
						.push((phase.clone(), Instant::now()));
					#[cfg(feature = "progress")]
					reported.pb_set_message(phase);
				}
				let _ = &reported;
			}
			// `done, expected, running, failed`, of which only the first two say anything useful about
			// a build that is going normally. Mostly fetches, where nix knows the byte count up front.
			LogMessage::Result {
				result: ResultType::Progress,
				fields,
				..
			} => {
				if let (Some(Field::Int(done)), Some(Field::Int(expected))) =
					(fields.first(), fields.get(1))
					&& *expected != 0
				{
					#[cfg(feature = "progress")]
					{
						reported.pb_set_length(*expected);
						reported.pb_set_position(*done);
					}
					let _ = (done, expected);
				}
				let _ = &reported;
			}
			LogMessage::Message { text } => {
				debug!(target: "minihydra", "{logged}{text}");
				sink.with(|log| log.message(&text));
				if is_error_message(&text) {
					collected
						.lock()
						.expect("poison")
						.push(text.trim_end().to_owned());
				}
			}
			_ => {}
		}));

		let basic = to_basic(node, &inputs);
		let started = Instant::now();
		let result = conn
			.build(drv_path, &basic, wanted, BuildMode::Normal)
			.instrument(building.clone())
			.await
			.with_context(|| format!("building {} on {}", node.name, builder.name))?;
		let wall = started.elapsed();
		let phases = phase_stats(&phases.lock().expect("poison"), Instant::now());

		if !result.status.is_success() {
			let mut error = format!(
				"{}: {}",
				headline(&node.name, &builder.name, result.status),
				result.error_msg
			);
			for message in errors.lock().expect("poison").iter() {
				if !result.error_msg.is_empty() && message.contains(result.error_msg.trim()) {
					continue;
				}
				error.push('\n');
				error.push_str(message);
			}
			let failure = BuildFailure {
				drv: drv_path.clone(),
				name: node.name.clone(),
				builder: Some(builder.name.clone()),
				status: Some(result.status),
				kind: failure_kind(fixed_output(node), result.status, &error),
				message: error,
				cached: false,
			};
			log.finish(LogEnd::Failed(&failure));
			return Err(failure.into());
		}
		log.finish(LogEnd::Built);

		// The daemon reports its own wall clock when it has one; ours also covers transfer waits.
		let wall_secs = if result.stop_time > result.start_time {
			(result.stop_time - result.start_time) as f64
		} else {
			wall.as_secs_f64()
		};

		conn.set_logger(Box::new(|_| {}));
		builder.put_conn(conn).await;
		let stats = BuildStats {
			name: node.name.clone(),
			drv_path: drv_path.clone(),
			system: node.system.clone(),
			builder: builder.name.clone(),
			wall_secs,
			cpu_user_secs: secs(result.cpu_user),
			cpu_system_secs: secs(result.cpu_system),
			times_built: result.times_built,
			phases,
		};
		if result.status == BuildStatus::Built {
			fleet.history.record(&stats).await;
		}
		Step::Built(Box::new(stats))
	};

	knowledge.learn_present(Site::Builder(id), &outs);

	if matches!(step, Step::Built(_))
		&& let Some(attic) = fleet.attic_uploading()
		&& !outs.is_empty()
	{
		if fleet.opts.cache.upload_is_fatal() {
			let _permit = fleet
				.uploads
				.acquire()
				.await
				.expect("the upload semaphore is never closed");
			crate::ensure::copy(
				fleet,
				&format!("outputs of {}", node.name),
				Site::Builder(id),
				&Dst::Attic,
				&outs,
			)
			.await
			.with_context(|| format!("uploading the outputs of {} to attic", node.name))?;
		} else {
			let why = format!("outputs of {}", node.name);
			let name = node.name.clone();
			let builder = builder.clone();
			let attic = attic.clone();
			let outs = outs.clone();
			let jobs = fleet.opts.copy_jobs;
			let uploads = fleet.uploads.clone();
			let uploading =
				work_span!("uploading", drv = %node.name, from = %builder.name, to = "attic");
			run.spawn_upload(async move {
				let _ = try_in_span(uploading, async move {
					let _permit = uploads
						.acquire_owned()
						.await
						.expect("the upload semaphore is never closed");
					let uploaded = crate::copy::reporting(
						&why,
						&builder.name,
						"attic",
						builder.store(),
						&attic,
						&outs,
						jobs,
					)
					.await;
					if let Err(e) = &uploaded {
						warn!("uploading the outputs of {name} to attic: {e:#}");
					}
					uploaded
				})
				.await;
			});
		}
	}

	Ok(step)
}

fn phase_stats(marks: &[(String, Instant)], ended: Instant) -> Vec<PhaseStats> {
	marks
		.iter()
		.enumerate()
		.map(|(i, (name, at))| PhaseStats {
			name: name.clone(),
			secs: marks
				.get(i + 1)
				.map_or(ended, |(_, next)| *next)
				.saturating_duration_since(*at)
				.as_secs_f64(),
		})
		.collect()
}

struct Running {
	handle: AbortHandle,
	won: Arc<AtomicBool>,
	span: Span,
}

pub struct Hydra {
	fleet: Fleet,
	gates: SingleFlight<DrvPath, ()>,
	owners: Mutex<HashMap<DrvPath, Weak<Span>>>,
	failures: Option<Arc<dyn FailureCache>>,
	interest: Interest,
	pins: Mutex<BTreeMap<u32, usize>>,
}

enum Gate {
	Won(FlightGuard<()>),
	Done,
}

enum Done<'a> {
	Build(&'a DrvPath, Result<Step>, bool),
	Aborted(&'a DrvPath),
	Delivered,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SweepStats {
	pub rows_evicted: usize,
	pub rows_kept: usize,
	pub infos_evicted: usize,
	pub gates_forgotten: usize,
	pub claims_forgotten: usize,
}

struct EpochPin<'a> {
	pins: &'a Mutex<BTreeMap<u32, usize>>,
	epoch: u32,
}

impl Drop for EpochPin<'_> {
	fn drop(&mut self) {
		let mut pins = self.pins.lock().expect("poison");
		if let Some(count) = pins.get_mut(&self.epoch) {
			*count -= 1;
			if *count == 0 {
				pins.remove(&self.epoch);
			}
		}
	}
}

struct Interest {
	counts: Mutex<HashMap<DrvPath, usize>>,
	version: watch::Sender<u64>,
}

impl Default for Interest {
	fn default() -> Self {
		Self {
			counts: Mutex::default(),
			version: watch::Sender::new(0),
		}
	}
}

impl Interest {
	fn register<'p>(&self, drvs: impl IntoIterator<Item = &'p DrvPath>) -> InterestGuard<'_> {
		let drvs: Vec<DrvPath> = drvs.into_iter().cloned().collect();
		let mut counts = self.counts.lock().expect("poison");
		for drv in &drvs {
			*counts.entry(drv.clone()).or_default() += 1;
		}
		InterestGuard {
			interest: self,
			drvs,
		}
	}

	fn wanted(&self, drv: &DrvPath) -> bool {
		self.counts
			.lock()
			.unwrap_or_else(PoisonError::into_inner)
			.contains_key(drv)
	}
}

struct InterestGuard<'a> {
	interest: &'a Interest,
	drvs: Vec<DrvPath>,
}

impl Drop for InterestGuard<'_> {
	fn drop(&mut self) {
		let mut counts = self
			.interest
			.counts
			.lock()
			.unwrap_or_else(PoisonError::into_inner);
		for drv in &self.drvs {
			if let Some(count) = counts.get_mut(drv) {
				*count -= 1;
				if *count == 0 {
					counts.remove(drv);
				}
			}
		}
		drop(counts);
		self.interest.version.send_modify(|version| *version += 1);
	}
}

async fn until_cancelled(cancel: &CancellationToken, work: impl Future<Output = ()>) {
	select! {
		() = work => {}
		() = cancel.cancelled() => {}
	}
}

const EAGER_DELIVERIES: usize = 2;

async fn deliver_early<'a>(run: &Run<'_>, outs: Vec<StorePath>) -> Done<'a> {
	let _permit = run.eager.acquire().await;
	if let Err(e) = try_in_span(
		work_span!("delivering early", paths = outs.len()),
		deliver_roots(&outs, run.fleet, run.roots, run.target.as_ref()),
	)
	.await
	{
		warn!("delivering early: {e:#}");
	}
	Done::Delivered
}

async fn predict(
	previous: &StorePath,
	fleet: &Fleet,
	target: Option<&Target<'_>>,
) -> Result<HashSet<Pname>> {
	let roots = [previous.clone()];
	let mut from_target = None;
	if let Some(target) = target {
		let mut conn = StoreReadFactory::open(target.store)
			.await
			.with_context(|| format!("connecting to the store of {}", target.name))?;
		if !conn.query_valid_paths(&roots, false).await?.is_empty() {
			from_target = Some(nix_daemon::closure(&mut conn, &roots).await?);
		}
	}
	let closure = match from_target {
		Some(closure) => closure,
		None => {
			let mut conn = StoreReadFactory::open(&fleet.local)
				.await
				.context("connecting to the local nix daemon")?;
			nix_daemon::closure(&mut conn, &roots).await?
		}
	};
	Ok(closure.keys().map(StorePath::pname).collect())
}

impl Hydra {
	pub fn new(
		builders: Vec<Arc<Builder>>,
		attic: Option<AtticCache>,
		substituters: Vec<HttpCache>,
		opts: HydraOpts,
	) -> Result<Self> {
		Self::with_local(
			builders,
			attic,
			substituters,
			opts,
			BuilderStore::local(UnixDaemon::system()),
		)
	}

	pub(crate) fn with_local(
		builders: Vec<Arc<Builder>>,
		attic: Option<AtticCache>,
		substituters: Vec<HttpCache>,
		opts: HydraOpts,
		local: BuilderStore,
	) -> Result<Self> {
		let history = History::open(opts.stats_dir.clone());
		let knowledge = Knowledge::new(substituters.len());
		let uploads = Arc::new(Semaphore::new(opts.copy_jobs.max(1)));
		let hydra = Self {
			fleet: Fleet {
				builders: Pool::new(),
				local,
				attic,
				substituters,
				opts,
				knowledge,
				history,
				forecast: Forecast::default(),
				uploads,
				logs: None,
			},
			gates: SingleFlight::default(),
			owners: Mutex::default(),
			failures: None,
			interest: Interest::default(),
			pins: Mutex::default(),
		};
		for builder in builders {
			hydra.add_builder(builder);
		}
		Ok(hydra)
	}

	pub fn add_builder(&self, builder: Arc<Builder>) -> BuilderId {
		let id = self.fleet.builders.add(builder);
		self.fleet.knowledge.attach(id);
		id
	}

	pub fn remove_builder(&self, id: BuilderId) -> Option<Arc<Builder>> {
		let removed = self.fleet.builders.remove(id)?;
		self.fleet.knowledge.detach(id);
		Some(removed)
	}

	pub fn builders(&self) -> Vec<(BuilderId, Arc<Builder>)> {
		self.fleet.builders.view()
	}

	pub async fn expected(&self, drv: &DrvPath) -> Option<NodeHistory> {
		self.fleet.history.expected(&drv.pname()).await
	}

	fn pin_epoch(&self) -> EpochPin<'_> {
		let epoch = self.fleet.knowledge.epoch();
		*self
			.pins
			.lock()
			.unwrap_or_else(PoisonError::into_inner)
			.entry(epoch)
			.or_default() += 1;
		EpochPin {
			pins: &self.pins,
			epoch,
		}
	}

	pub fn sweep(&self) -> SweepStats {
		let knowledge = &self.fleet.knowledge;
		let current = knowledge.advance();
		let keep_since = self
			.pins
			.lock()
			.unwrap_or_else(PoisonError::into_inner)
			.keys()
			.next()
			.copied()
			.unwrap_or(current);
		let eviction = knowledge.evict(keep_since);
		let gates_forgotten = self.gates.retain(|_, _| false);
		self.owners
			.lock()
			.expect("poison")
			.retain(|_, span| span.strong_count() != 0);
		let mut claims_forgotten = self.fleet.local.claims().forget_settled();
		for (_, builder) in self.fleet.builders.view() {
			claims_forgotten += builder.store().claims().forget_settled();
		}
		if let Some(claims) = self
			.fleet
			.attic
			.as_ref()
			.and_then(StoreWriteFactory::claims)
		{
			claims_forgotten += claims.forget_settled();
		}
		SweepStats {
			rows_evicted: eviction.rows_evicted,
			rows_kept: eviction.rows_kept,
			infos_evicted: eviction.infos_evicted,
			gates_forgotten,
			claims_forgotten,
		}
	}

	#[cfg(test)]
	pub(crate) fn estimates(&self) -> Vec<Option<(f64, usize)>> {
		self.fleet.forecast.latest()
	}

	pub fn attic(&self) -> Option<&AtticCache> {
		self.fleet.attic.as_ref()
	}

	pub fn with_log_sink(mut self, sink: Arc<dyn LogSink>) -> Self {
		self.fleet.logs = Some(sink);
		self
	}

	pub fn with_failure_cache(mut self, cache: Arc<dyn FailureCache>) -> Self {
		self.failures = Some(cache);
		self
	}

	fn abort_unwanted(&self, handles: &HashMap<&DrvPath, Running>) {
		for (drv, running) in handles {
			if !running.won.load(AtomicOrdering::Acquire) || !self.interest.wanted(drv) {
				running.handle.abort();
			}
		}
	}

	async fn gate(&self, drv_path: &DrvPath, span: &Arc<Span>) -> Gate {
		loop {
			let waiter = {
				let mut owners = self.owners.lock().expect("poison");
				match self.gates.claim(drv_path) {
					Flight::Won(guard) => {
						owners.insert(drv_path.clone(), Arc::downgrade(span));
						return Gate::Won(guard);
					}
					Flight::Wait(waiter) => {
						if let Some(other) = owners.get(drv_path).and_then(Weak::upgrade) {
							span.follows_from(other.id());
						}
						waiter
					}
					Flight::Done(()) => return Gate::Done,
				}
			};
			waiter.settled().await;
		}
	}

	pub async fn submit(&self, job: Job<'_>, on_event: Events<'_>) -> Result<BuildReport> {
		let graph = job.graph;
		let mut report = self.run(job, on_event).await?;
		let failed = report.failures();
		if !failed.is_empty() {
			bail!(failure_report(graph, &failed));
		}
		mem::replace(&mut report.delivery, Ok(()))?;
		Ok(report)
	}

	pub async fn deliver(&self, paths: &[StorePath], dest: RootDest) -> Result<()> {
		deliver_roots(paths, &self.fleet, &dest, None).await
	}

	async fn plan(
		&self,
		graph: &DrvGraph,
		wants: &[Want],
		target: Option<&Target<'_>>,
	) -> Result<Plan> {
		let fleet = &self.fleet;
		let knowledge = &fleet.knowledge;
		for want in wants {
			if !graph.nodes.contains_key(&want.drv) {
				bail!("{} is not in the graph", want.drv);
			}
		}
		let mut local = StoreReadFactory::open(&fleet.local)
			.await
			.context("connecting to the local nix daemon")?;
		let mut plan = Plan::default();
		for (drv_path, node) in &graph.nodes {
			resolve_into(&mut plan.resolved, drv_path, node, &mut local).await?;
		}
		drop(local);

		let mut everything: Vec<StorePath> = plan
			.resolved
			.values()
			.flat_map(|outs| outs.values().cloned())
			.collect();
		everything.extend(
			graph
				.nodes
				.values()
				.flat_map(|node| node.input_srcs.iter().cloned()),
		);
		everything.sort_unstable();
		everything.dedup();
		let asked = everything.len();
		let probing = async {
			match target {
				Some(target) => try_in_span(
					work_span!("probing", on = target.name),
					target.probe(&everything),
				)
				.await
				.map(Some),
				None => Ok(None),
			}
		};
		let (located, probed) = tokio::join!(
			try_in_span(
				work_span!("locating", paths = asked),
				self.locate(everything.clone())
			),
			probing
		);
		located?;
		let on_target = match probed {
			Ok(hits) => hits,
			Err(e) => {
				debug!("the deploy target cannot be used as a source of paths: {e:#}");
				None
			}
		};
		let anywhere = |path: &StorePath| {
			knowledge.anywhere(path) || target.is_some_and(|target| target.has(path))
		};

		let mut asked_caches: HashSet<StorePath> = HashSet::new();
		let mut round = 0usize;
		loop {
			let builds = plan_builds(graph, wants, &plan.resolved, anywhere)?;
			let mut ask = Vec::new();
			for (drv_path, names) in &builds {
				for path in output_paths(&plan.resolved, drv_path, names)? {
					if !anywhere(&path) && asked_caches.insert(path.clone()) {
						ask.push(path);
					}
				}
			}
			let caches = fleet.attic_uploading().is_some() || !fleet.substituters.is_empty();
			if ask.is_empty() || !caches {
				plan.builds = builds;
				break;
			}
			round += 1;
			let hits = in_span(
				work_span!("asking caches", round, paths = ask.len()),
				self.probe_caches(&ask),
			)
			.await;
			debug!(
				"cache round {round}: {} of {} candidate outputs are cached, {} derivations planned so far",
				hits,
				ask.len(),
				builds.len()
			);
			if hits == 0 {
				plan.builds = builds;
				break;
			}
		}

		let summary = knowledge.summary(plan.resolved.values().flat_map(|outs| outs.values()));
		debug!(
			"planned {} builds out of {} derivations after {round} cache rounds; of {asked} paths \
			 located, {} are local, {} on a builder, {} in attic, {} in a substituter, {} on the target",
			plan.builds.len(),
			graph.nodes.len(),
			summary[0],
			summary[1],
			summary[2],
			summary[3],
			on_target.unwrap_or(0)
		);
		Ok(plan)
	}

	async fn locate(&self, ask: Vec<StorePath>) -> Result<()> {
		let fleet = &self.fleet;
		let knowledge = &fleet.knowledge;
		if ask.is_empty() {
			return Ok(());
		}

		let locally = async {
			let queries: Vec<_> = ask
				.chunks(VALID_BATCH)
				.map(|chunk| valid_chunk(&fleet.local, chunk))
				.collect();
			let chunks = futures::stream::iter(queries)
				.buffer_unordered(PROBE_CONCURRENCY)
				.try_collect::<Vec<_>>()
				.await
				.context("asking the local store which paths it has")?;
			Ok::<_, anyhow::Error>(chunks.into_iter().flatten().collect::<HashSet<StorePath>>())
		};
		let probes = fleet.builders.view().into_iter().map(|(id, builder)| {
			let ask = &ask;
			let name = builder.name.clone();
			try_in_span(work_span!("probing", builder = %name), async move {
				let present = builder.prime_valid(ask).await?;
				let paths: Vec<StorePath> = present.iter().cloned().collect();
				builder.root(&paths).await?;
				knowledge.learn(Site::Builder(id), &present, ask);
				anyhow::Ok(())
			})
			.map(move |probed| {
				if let Err(e) = probed {
					warn!("{name}: not using it as a source of paths: {e:#}");
				}
			})
		});
		let (locally, ()) = tokio::join!(locally, async {
			futures::future::join_all(probes).await;
		});
		knowledge.learn(Site::Local, &locally?, &ask);
		Ok(())
	}

	async fn probe_caches(&self, paths: &[StorePath]) -> usize {
		let fleet = &self.fleet;
		let knowledge = &fleet.knowledge;
		let mut rest: Vec<StorePath> = paths.to_vec();
		let mut found = 0;
		if let Some(attic) = fleet.attic_uploading()
			&& !rest.is_empty()
		{
			let hits = match StoreWriteFactory::open(attic).await {
				Ok(mut writer) => match writer.query_valid(&rest).await {
					Ok(hits) => hits,
					Err(e) => {
						warn!("asking attic which paths it has: {e:#}");
						Vec::new()
					}
				},
				Err(e) => {
					warn!("connecting to attic: {e:#}");
					Vec::new()
				}
			};
			let hits: HashSet<StorePath> = hits.into_iter().collect();
			knowledge.learn(Site::Attic, &hits, &rest);
			rest.retain(|path| !hits.contains(path));
			found += hits.len();
		}
		for (index, cache) in fleet.substituters.iter().enumerate() {
			if rest.is_empty() {
				break;
			}
			let hits = match cache.query_valid(&rest).await {
				Ok(hits) => hits,
				Err(e) => {
					warn!("asking {} which paths it has: {e:#}", cache.endpoint());
					continue;
				}
			};
			let hits: HashSet<StorePath> = hits.into_iter().collect();
			knowledge.learn(Site::Substituter(index), &hits, &rest);
			rest.retain(|path| !hits.contains(path));
			found += hits.len();
		}
		found
	}

	pub async fn run(&self, job: Job<'_>, on_event: Events<'_>) -> Result<BuildReport> {
		let _epoch = self.pin_epoch();
		let fleet = &self.fleet;
		let attempts = fleet.opts.build_attempts.max(1);
		let Job {
			graph,
			wants,
			roots,
			target: job_target,
			previous,
			cancel,
		} = job;

		let target_store: Option<(&str, &BuilderStore)> = match &roots {
			RootDest::Store { name, store } => Some((name, store)),
			_ => job_target
				.as_ref()
				.map(|(name, store)| (name.as_str(), store)),
		};
		let target = match target_store {
			Some((name, store)) => match Target::connect(name, store).await {
				Ok(target) => Some(target),
				Err(e) => {
					debug!("{name} cannot be used as a source of paths: {e:#}");
					None
				}
			},
			None => None,
		};

		let plan = select! {
			plan = try_in_span(
				work_span!("planning"),
				self.plan(graph, &wants, target.as_ref()),
			) => plan?,
			() = cancel.cancelled() => return Ok(BuildReport::cancelled(&wants)),
		};
		let mut interest = Some(self.interest.register(plan.builds.keys()));
		let pool = fleet.builders.view();
		let forecast = if fleet.history.is_enabled() && !plan.builds.is_empty() {
			let planned = plan
				.builds
				.iter()
				.map(|(drv, names)| {
					let node = &graph.nodes[drv];
					Ok(Planned {
						drv: drv.clone(),
						dependencies: node
							.input_drvs
							.keys()
							.filter(|dep| plan.builds.contains_key(*dep))
							.cloned()
							.collect(),
						inputs: inputs_of(node, &plan.resolved)?,
						outputs: output_paths(&plan.resolved, drv, names)?,
						accepted_by: pool
							.iter()
							.filter(|(_, builder)| builder.accepts(node))
							.map(|(id, _)| *id)
							.collect(),
					})
				})
				.collect::<Result<Vec<Planned>>>()?;
			Some(fleet.forecast.enter(planned))
		} else {
			None
		};
		let run = &Run {
			fleet,
			plan: &plan,
			roots: &roots,
			on_event,
			target,
			uploads: Mutex::new(Vec::new()),
			predicted: OnceCell::new(),
			eager: Semaphore::new(EAGER_DELIVERIES),
			forecast,
		};

		run.emit(BuildEvent::Planned {
			builds: plan.builds.len(),
			closure: graph.nodes.len(),
			drvs: plan.builds.keys().cloned().collect(),
		});

		// Warn up front rather than an hour in, but do not refuse: these may all be cached.
		let unbuildable =
			unbuildable_systems(graph, &plan.builds, |node| accepted_by_any(&pool, node));
		if !unbuildable.is_empty() {
			warn!(
				"no builder can build for {}; those derivations must come from a substituter",
				unbuildable.join(", ")
			);
		}

		let mut order = Order::new(graph, &plan.builds);
		let mut in_flight = FuturesUnordered::new();
		let mut outcomes: HashMap<DrvPath, DrvOutcome> = HashMap::new();
		let mut progress = Progress {
			done: 0,
			total: plan.builds.len(),
			built: 0,
		};

		let mut inputs: Vec<StorePath> = Vec::new();
		for drv_path in plan.builds.keys() {
			inputs.extend(inputs_of(&graph.nodes[drv_path], &plan.resolved)?);
		}
		inputs.sort_unstable();
		inputs.dedup();
		let sizing = until_cancelled(
			&cancel,
			in_span(
				work_span!("sizing inputs", paths = inputs.len()),
				fleet.knowledge.describe(&inputs, fleet),
			),
		);
		let predicting = until_cancelled(&cancel, async {
			let Some(previous) = previous.as_ref() else {
				return;
			};
			match predict(previous, fleet, run.target.as_ref()).await {
				Ok(names) => {
					debug!(
						"{} package names in the previous closure predict what gets delivered early",
						names.len()
					);
					let _ = run.predicted.set(names);
				}
				Err(e) => debug!("no early delivery, the previous closure is unreadable: {e:#}"),
			}
		});

		let ended = CancellationToken::new();
		let estimating = async {
			tokio::join!(sizing, predicting);
			let Some(forecast) = &run.forecast else {
				return;
			};
			forecast.load(fleet, plan.builds.keys()).await;
			let there = |path: &StorePath| match (run.roots, &run.target) {
				(RootDest::Store { .. }, Some(target)) => target.has(path),
				_ => is_local(fleet, path),
			};
			forecast.deliver_to(Destination {
				bandwidth: match run.roots {
					RootDest::Store { store, .. } => Some(store.bandwidth()),
					_ => None,
				},
				early: plan
					.builds
					.keys()
					.filter(|drv| run.predicts(&drv.pname()))
					.cloned()
					.collect(),
				remaining_bytes: remaining_bytes(
					fleet,
					&inputs,
					|path| run.predicts(&path.pname()),
					there,
				),
			});
			forecast.follow(fleet, &ended).await;
		};

		let mut spans: HashMap<&DrvPath, Span> = plan
			.builds
			.keys()
			.map(|path| {
				let name = &graph.nodes[path].name;
				(path, work_span!("building", drv = %name, on = Empty))
			})
			.collect();
		for (path, span) in &spans {
			for dep in graph.nodes[*path].input_drvs.keys() {
				if let Some(dependency) = spans.get(dep) {
					span.follows_from(dependency);
				}
			}
			#[cfg(feature = "progress")]
			span.pb_start();
		}

		let building = async {
			let mut cancelling = false;
			let mut infra_streak = 0usize;
			let mut aborted: Option<String> = None;
			let mut interest_changed = self.interest.version.subscribe();
			let mut handles: HashMap<&DrvPath, Running> = HashMap::new();
			let mut deliveries: Vec<AbortHandle> = Vec::new();
			// Not `while let Some(..) = in_flight.next()`: a taint cascade releases its dependents into `ready`
			// without putting anything in flight, and stopping there would leave the rest of the subtree
			// unreported.
			while !order.is_drained() || !in_flight.is_empty() {
				for path in order.take_ready() {
					let node = &graph.nodes[path];
					let span = spans.remove(path).expect("every planned build has a span");
					let settled = if cancelling || aborted.is_some() {
						span.record("cancelled", true);
						Some(DrvOutcome::Cancelled)
					} else if let Some(failed_dep) = order.tainted_by(path) {
						run.emit(BuildEvent::Cancelled {
							drv: path.clone(),
							name: node.name.clone(),
							failed_dep: failed_dep.clone(),
						});
						Some(DrvOutcome::DependencyFailed {
							dep: failed_dep.clone(),
						})
					} else {
						None
					};
					if let Some(outcome) = settled {
						run.emit(BuildEvent::Settled {
							drv: path.clone(),
							outcome: outcome.clone(),
						});
						outcomes.insert(path.clone(), outcome);
						progress.tick(run);
						order.release(path);
						continue;
					}
					let won = Arc::new(AtomicBool::new(false));
					let won_flag = won.clone();
					let running_span = span.clone();
					let span = Arc::new(span);
					let (future, handle) = abortable(async move {
						// Held for the whole derivation, so a second job wanting it waits here rather than
						// building it again on another machine.
						let gate = self.gate(path, &span).await;
						if matches!(gate, Gate::Won(_)) {
							won_flag.store(true, AtomicOrdering::Release);
						}
						let waited = matches!(gate, Gate::Done);
						let cached = match (&gate, &self.failures) {
							(Gate::Won(_), Some(cache)) => cache.lookup(path),
							_ => None,
						};
						let result = match cached {
							Some(message) => Err(BuildFailure {
								drv: path.clone(),
								name: node.name.clone(),
								builder: None,
								status: None,
								kind: FailureKind::Build,
								message,
								cached: true,
							}
							.into()),
							None => {
								let mut attempt = 1;
								let result = loop {
									let result = build_one(run, path, node, attempt, &span).await;
									match result {
										Err(e) if attempt < attempts && retryable(&e) => {
											run.emit(BuildEvent::Retrying {
												drv: path.clone(),
												name: node.name.clone(),
												attempt,
												max: attempts,
												error: format!("{e:#}"),
											});
											tokio::time::sleep(RETRY_DELAY * attempt.min(6) as u32)
												.await;
											attempt += 1;
										}
										result => break result,
									}
								};
								if let (Gate::Won(_), Some(cache), Err(e)) =
									(&gate, &self.failures, &result)
									&& let Some(failure) = e.downcast_ref::<BuildFailure>()
									&& failure.kind == FailureKind::Build
									&& failure.status.is_some()
								{
									cache.record(failure);
								}
								result
							}
						};
						match &result {
							Ok(_) => span.in_scope(|| {}),
							Err(e) => {
								let failure = e.downcast_ref::<BuildFailure>();
								match failure.and_then(BuildFailure::cause_first) {
									Some(error) => {
										span.record("error", error);
									}
									None => record_error(&span, e),
								}
							}
						}
						if let Gate::Won(guard) = gate
							&& result.is_ok()
						{
							guard.complete(());
						}
						Done::Build(path, result, waited)
					});
					handles.insert(
						path,
						Running {
							handle,
							won,
							span: running_span,
						},
					);
					in_flight.push(
						future
							.map(move |done| done.unwrap_or(Done::Aborted(path)))
							.boxed(),
					);
				}

				let next = select! {
					biased;
					() = cancel.cancelled(), if !cancelling => {
						cancelling = true;
						interest.take();
						for handle in &deliveries {
							handle.abort();
						}
						self.abort_unwanted(&handles);
						continue;
					}
					changed = interest_changed.changed(), if cancelling || aborted.is_some() => {
						if changed.is_ok() {
							self.abort_unwanted(&handles);
						}
						continue;
					}
					next = in_flight.next() => next,
				};
				let (finished, result, waited) = match next {
					Some(Done::Build(finished, result, waited)) => (finished, result, waited),
					Some(Done::Aborted(finished)) => {
						if let Some(running) = handles.remove(finished) {
							running.span.record("cancelled", true);
						}
						run.emit(BuildEvent::Settled {
							drv: finished.clone(),
							outcome: DrvOutcome::Cancelled,
						});
						outcomes.insert(finished.clone(), DrvOutcome::Cancelled);
						progress.tick(run);
						order.release(finished);
						continue;
					}
					Some(Done::Delivered) | None => continue,
				};
				handles.remove(finished);
				progress.tick(run);
				let node = &graph.nodes[finished];
				let outcome = match result {
					Ok(Step::Built(built)) => {
						let built = *built;
						run.emit(BuildEvent::Finished {
							stats: built.clone(),
						});
						progress.built += 1;
						if !cancelling
							&& run.predicts(&finished.pname())
							&& let Ok(outs) =
								output_paths(&plan.resolved, finished, &plan.builds[finished])
						{
							let (future, handle) = abortable(deliver_early(run, outs));
							deliveries.push(handle);
							in_flight.push(future.map(|_| Done::Delivered).boxed());
						}
						order.release(finished);
						DrvOutcome::Built(built)
					}
					Ok(Step::Present { on }) => {
						order.release(finished);
						DrvOutcome::Present { on, waited }
					}
					Ok(Step::Substituted { on }) => {
						order.release(finished);
						DrvOutcome::Substituted { on }
					}
					Err(e) => {
						let failure = as_failure(finished, node, e);
						run.emit(BuildEvent::Failed {
							drv: finished.clone(),
							name: node.name.clone(),
							error: failure.message.clone(),
						});
						order.taint(finished);
						order.release(finished);
						DrvOutcome::Failed(Arc::new(failure))
					}
				};
				match &outcome {
					DrvOutcome::Built(_) | DrvOutcome::Substituted { .. } => infra_streak = 0,
					DrvOutcome::Failed(failure) if failure.kind == FailureKind::Infrastructure => {
						infra_streak += 1;
						if let Some(limit) = fleet.opts.infra_failure_limit
							&& infra_streak >= limit
							&& aborted.is_none()
						{
							let reason = format!(
								"stopped after {infra_streak} infrastructure failures in a row, the last one: {}",
								failure.message
							);
							warn!("{reason}");
							run.emit(BuildEvent::Stopped {
								reason: reason.clone(),
							});
							aborted = Some(reason);
							interest.take();
							for handle in &deliveries {
								handle.abort();
							}
							self.abort_unwanted(&handles);
						}
					}
					_ => {}
				}
				run.emit(BuildEvent::Settled {
					drv: finished.clone(),
					outcome: outcome.clone(),
				});
				outcomes.insert(finished.clone(), outcome);
			}
			ended.cancel();
			(cancelling, aborted)
		};
		let ((), (cancelled, aborted)) = tokio::join!(estimating, building);
		drop(interest);

		let stuck = order.stuck();
		if stuck != 0 {
			warn!("{stuck} derivations never became ready, the graph may have a cycle");
		}

		let want_outcomes: Vec<WantOutcome> = wants
			.iter()
			.map(|want| match outcomes.get(&want.drv) {
				Some(DrvOutcome::Cancelled) => WantOutcome::Cancelled,
				None if cancelled && plan.builds.contains_key(&want.drv) => WantOutcome::Cancelled,
				Some(DrvOutcome::Failed(_)) => WantOutcome::Failed {
					cause: want.drv.clone(),
				},
				Some(DrvOutcome::DependencyFailed { dep }) => {
					WantOutcome::Failed { cause: dep.clone() }
				}
				_ => WantOutcome::Ok,
			})
			.collect();
		let mut roots = Vec::new();
		for (want, outcome) in wants.iter().zip(&want_outcomes) {
			if *outcome == WantOutcome::Ok {
				roots.extend(output_paths(&plan.resolved, &want.drv, &want.outputs)?);
			}
		}
		roots.sort_unstable();
		roots.dedup();

		let delivery = if cancelled || roots.is_empty() {
			Ok(())
		} else {
			let delivery = deliver_roots(&roots, fleet, run.roots, run.target.as_ref());
			match &run.forecast {
				Some(forecast) => forecast.during(fleet, delivery).await,
				None => delivery.await,
			}
		};
		if !cancelled
			&& !outcomes
				.values()
				.any(|outcome| matches!(outcome, DrvOutcome::Failed(_)))
		{
			if delivery.is_ok()
				&& let Some(forecast) = &run.forecast
			{
				forecast.report();
			}
			run.finish_uploads().await;
		}
		if fleet.history.is_enabled() {
			for (drv, names) in &plan.builds {
				if let Some(DrvOutcome::Built(_)) = outcomes.get(drv)
					&& let Some(bytes) =
						fleet
							.knowledge
							.nar_bytes(&output_paths(&plan.resolved, drv, names)?)
				{
					fleet.history.record_size(&drv.pname(), bytes).await;
				}
			}
		}

		Ok(BuildReport {
			outputs: plan.resolved.clone(),
			drvs: outcomes,
			wants: want_outcomes,
			delivery,
			cancelled,
			aborted,
		})
	}
}
