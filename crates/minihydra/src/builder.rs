use std::collections::HashSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use anyhow::{Context as _, Result, anyhow, bail};
use futures::future;
use futures::{StreamExt as _, TryStreamExt as _, stream};
use nix_daemon::{StoreReadFactory, Trust};
use nix_drv::DrvNode;
use nix_store_path::StorePath;
use tokio::spawn;
use tokio::sync::{Mutex, OwnedSemaphorePermit, Semaphore};
use tokio::time::timeout;
use tracing::{debug, trace, warn};

use crate::knowledge::Knowledge;
use crate::pool::{BuilderId, Member};
use crate::store::{BuilderConn, BuilderStore, NEGATIVE_TTL};

#[derive(Debug, Clone, Default)]
pub struct BuilderCaps {
	pub system: String,
	pub extra_platforms: Vec<String>,
	pub system_features: Vec<String>,
	pub max_jobs: usize,
}

impl BuilderCaps {
	pub fn parse_nix_config(text: &str) -> Self {
		let mut caps = Self::default();
		for line in text.lines() {
			let Some((key, value)) = line.split_once('=') else {
				continue;
			};
			let value = value.trim();
			let words = || {
				value
					.split_whitespace()
					.map(str::to_owned)
					.collect::<Vec<_>>()
			};
			match key.trim() {
				"system" => caps.system = value.to_owned(),
				"extra-platforms" => caps.extra_platforms = words(),
				"system-features" => caps.system_features = words(),
				// `auto` is left as 0 for the caller to fill in; it must not be expanded to the core
				// count, because `cores` defaults to 0 (all CPUs) and every job would then be
				// entitled to the whole machine.
				"max-jobs" => {
					caps.max_jobs = if value == "auto" {
						0
					} else {
						value.parse().unwrap_or(0)
					}
				}
				_ => {}
			}
		}
		caps
	}

	pub fn resolve_max_jobs(&mut self, default: usize) {
		if self.max_jobs == 0 {
			self.max_jobs = default.max(1);
		}
	}
}

pub struct Builder {
	pub name: String,
	pub caps: BuilderCaps,
	store: BuilderStore,
	/// Temp roots live exactly as long as the connection that registered them, so these are held open
	/// for the whole run. There are several because `root` is called up to three times per derivation
	/// and holds its connection across a round trip to the builder, with a single one, every derivation
	/// in the closure queues behind every other, which on a large run is the dominant cost.
	roots: Vec<Mutex<BuilderConn>>,
	next_root: AtomicUsize,
	idle: Mutex<Vec<BuilderConn>>,
	slots: Arc<Semaphore>,
	queries: Arc<Semaphore>,
	/// Milliseconds of expected work assigned here.
	assigned: Arc<AtomicUsize>,
}

/// Holds a derivation's claim on a builder for as long as that derivation is being worked on. Free
/// build slots are useless for scheduling on their own: a slot is only taken once the build itself
/// starts, which is long after the builder was chosen, so a whole wave of derivations picked in the
/// same pass would all see the same idle machine and pile onto it. Counting claims instead means the
/// second chooser sees the first one's decision.
pub struct Assignment(Arc<AtomicUsize>, usize);

impl Drop for Assignment {
	fn drop(&mut self) {
		self.0.fetch_sub(self.1, Ordering::Relaxed);
	}
}

pub(crate) const VALID_BATCH: usize = 4096;

pub(crate) const PROBE_CONCURRENCY: usize = 4;

const ROOT_CONNECTIONS: usize = 8;
const IDLE_CONNECTIONS: usize = 16;

/// Store queries and transfers are latency bound, not CPU bound, so they get their own allowance
/// instead of competing for the build slots. `max-jobs` is about how many builds a machine should run
/// at once, and using it to throttle metadata lookups serialises the whole scheduling pass.
const QUERY_CONCURRENCY: usize = 16;

/// Registering temp roots is a single cheap round trip, so anything near this means the connection is
/// gone rather than slow. The worker protocol has no timeouts of its own, and this one is holding a
/// query allowance while it waits.
pub(crate) const ROOT_TIMEOUT: Duration = Duration::from_secs(120);

impl Builder {
	/// Opens the connection that holds temp roots for the whole run.
	pub async fn connect(name: String, store: BuilderStore, caps: BuilderCaps) -> Result<Self> {
		let roots = StoreReadFactory::open(&store)
			.await
			.with_context(|| format!("connecting to the nix daemon on {name}"))?;

		if roots.trust() == Trust::NotTrusted && !store.is_local() {
			bail!(
				"the nix daemon on {name} does not trust us, so it will refuse to build \
				 input-addressed derivations; add our user to `trusted-users` there"
			);
		}
		if roots.trust() == Trust::Unknown {
			warn!("{name} did not report a trust level, assuming we are trusted");
		}

		let mut rooters = vec![Mutex::new(roots)];
		let extra =
			future::join_all((1..ROOT_CONNECTIONS).map(|_| StoreReadFactory::open(&store))).await;
		for opened in extra {
			match opened {
				Ok(conn) => rooters.push(Mutex::new(conn)),
				// One is enough to be correct, the rest only reduce queueing.
				Err(e) => {
					warn!("{name}: only {} rooting connections: {e}", rooters.len());
					break;
				}
			}
		}

		let slots = Arc::new(Semaphore::new(caps.max_jobs.max(1)));
		Ok(Self {
			name,
			caps,
			store,
			roots: rooters,
			next_root: AtomicUsize::new(0),
			idle: Mutex::new(Vec::new()),
			slots,
			queries: Arc::new(Semaphore::new(QUERY_CONCURRENCY)),
			assigned: Arc::new(AtomicUsize::new(0)),
		})
	}

	pub fn store(&self) -> &BuilderStore {
		&self.store
	}

	pub fn accepts(&self, node: &DrvNode) -> bool {
		let system = node.system.as_str();
		// Builtin builders (`builtin:fetchurl` and friends) carry a system field but run anywhere.
		let platform_ok = system == self.caps.system
			|| system.starts_with("builtin")
			|| self.caps.extra_platforms.iter().any(|p| p == system);
		platform_ok
			&& node
				.required_system_features
				.iter()
				.all(|feature| self.caps.system_features.iter().any(|f| f == feature))
	}

	pub fn pending_secs(&self) -> f64 {
		self.assigned.load(Ordering::Relaxed) as f64 / 1000.0
	}

	fn assign(&self, cost_secs: f64) -> Assignment {
		let millis = (cost_secs.max(0.001) * 1000.0) as usize;
		self.assigned.fetch_add(millis, Ordering::Relaxed);
		Assignment(self.assigned.clone(), millis)
	}

	pub async fn acquire(&self) -> OwnedSemaphorePermit {
		self.slots
			.clone()
			.acquire_owned()
			.await
			.expect("the builder semaphore is never closed")
	}

	pub async fn acquire_query(&self) -> OwnedSemaphorePermit {
		self.queries
			.clone()
			.acquire_owned()
			.await
			.expect("the builder semaphore is never closed")
	}

	pub(crate) async fn open(&self) -> Result<BuilderConn> {
		let mut conn = StoreReadFactory::open(&self.store)
			.await
			.with_context(|| format!("opening a nix daemon connection to {}", self.name))?;

		if let Err(e) = conn
			.set_options_with(&[
				// We pick the machine, it should not pick another one.
				("builders", ""),
				// Nix remembers a substituter miss for an hour, so a path an
				// earlier run pushed to the cache still reads as absent here and gets rebuilt.
				NEGATIVE_TTL,
			])
			.await
		{
			warn!("{} rejected the option overrides: {e}", self.name);
		}
		Ok(conn)
	}

	pub(crate) async fn take_conn(&self) -> Result<BuilderConn> {
		let pooled = self.idle.lock().await.pop();
		if let Some(conn) = pooled {
			return Ok(conn);
		}
		self.open().await
	}

	/// Only hand back connections that are still in sync; a failed operation may have left unread
	/// data on the wire, so those should be dropped instead.
	pub(crate) async fn put_conn(&self, conn: BuilderConn) {
		let mut idle = self.idle.lock().await;
		if idle.len() >= IDLE_CONNECTIONS {
			return;
		}
		idle.push(conn);
	}

	/// One batched validity query for the whole closure, so the common case (a derivation whose
	/// output the builder already has) costs no round trip at all during scheduling. Only paths
	/// missing here need the per-derivation substituter query.
	pub(crate) async fn prime_valid(&self, paths: &[StorePath]) -> Result<HashSet<StorePath>> {
		if paths.is_empty() {
			return Ok(HashSet::new());
		}
		let queries: Vec<_> = paths
			.chunks(VALID_BATCH)
			.map(|chunk| self.valid_chunk(chunk))
			.collect();
		let chunks = stream::iter(queries)
			.buffer_unordered(PROBE_CONCURRENCY)
			.try_collect::<Vec<_>>()
			.await?;
		let present: HashSet<StorePath> = chunks.into_iter().flatten().collect();
		debug!(
			"{}: {} of {} paths already present",
			self.name,
			present.len(),
			paths.len()
		);
		Ok(present)
	}

	async fn valid_chunk(&self, chunk: &[StorePath]) -> Result<Vec<StorePath>> {
		let mut conn = self.take_conn().await?;
		let valid = conn
			.query_valid_paths(chunk, false)
			.await
			.with_context(|| format!("querying valid paths on {}", self.name))?;
		self.put_conn(conn).await;
		Ok(valid)
	}

	pub async fn root(self: &Arc<Self>, paths: &[StorePath]) -> Result<()> {
		for chunk in paths.chunks(VALID_BATCH) {
			let builder = self.clone();
			let chunk = chunk.to_vec();
			spawn(async move { builder.root_chunk(&chunk).await })
				.await
				.context("the rooting task did not finish")??;
		}
		Ok(())
	}

	async fn root_chunk(&self, paths: &[StorePath]) -> Result<()> {
		if paths.is_empty() {
			return Ok(());
		}
		let which = self.next_root.fetch_add(1, Ordering::Relaxed) % self.roots.len();
		let mut conn = self.roots[which].lock().await;

		// A rooting connection is meant to live for the whole run - so a failure here is not a one-off. The
		// stream is left with a partly read reply on it, and every later call on the same connection
		// either misparses or waits for a message that will never arrive.
		match timeout(ROOT_TIMEOUT, conn.add_temp_roots(paths)).await {
			Ok(Ok(())) => return Ok(()),
			Ok(Err(e)) => warn!("{}: rooting failed, reconnecting: {e}", self.name),
			Err(_) => warn!("{}: rooting timed out, reconnecting", self.name),
		}

		// The old connection's temp roots die with it, but it is already unusable, and anything it was
		// holding was equally at risk the moment it broke.
		*conn = StoreReadFactory::open(&self.store)
			.await
			.with_context(|| format!("reopening a rooting connection to {}", self.name))?;
		timeout(ROOT_TIMEOUT, conn.add_temp_roots(paths))
			.await
			.map_err(|_| anyhow!("rooting on {} timed out on a fresh connection", self.name))?
			.with_context(|| format!("rooting {} paths on {}", paths.len(), self.name))
	}
}

/// To make builders which are equally loaded take turns instead of every tie landing on the same machine.
static ROTOR: AtomicUsize = AtomicUsize::new(0);

/// What a derivation with no recorded history is assumed to cost. Only the ratio to transfer time
/// matters: at gigabit seed bandwidth this makes ~4 GiB of missing inputs weigh as much as one
/// unknown build, so affinity breaks ties and near-ties rather than overriding load.
pub const ASSUMED_BUILD_SECS: f64 = 30.0;
pub const SUBSTITUTE_COST_SECS: f64 = 1.0;

pub(crate) fn accepted_by_any(builders: &[Member], node: &DrvNode) -> bool {
	builders.iter().any(|(_, builder)| builder.accepts(node))
}

/// Picks the cheapest builder that can run `node` and claims it; the claim lives as long as the
/// returned [`Assignment`]. Cost is expected seconds until the build could start: queue depth
/// relative to capacity, plus shipping whatever inuts the machine is missing. A machine that
/// already holds the big inputs wins unless it is busy enough that waiting out its queue costs more
/// than the transfer.
pub(crate) fn pick(
	builders: &[Member],
	node: &DrvNode,
	inputs: &[StorePath],
	cost_secs: f64,
	knowledge: &Knowledge,
) -> Result<(BuilderId, Arc<Builder>, Assignment)> {
	let candidates: Vec<usize> = builders
		.iter()
		.enumerate()
		.filter(|(_, (_, builder))| builder.accepts(node))
		.map(|(index, _)| index)
		.collect();
	if candidates.is_empty() {
		let available = builders
			.iter()
			.map(|(_, builder)| format!("{}={}", builder.name, builder.caps.system))
			.collect::<Vec<_>>()
			.join(", ");
		let features = if node.required_system_features.is_empty() {
			String::new()
		} else {
			format!(" features [{}]", node.required_system_features.join(" "))
		};
		bail!(
			"no builder accepts {} (system {}{features}); available: {available}",
			node.name,
			node.system,
		);
	}

	let scored: Vec<(usize, f64)> = candidates
		.iter()
		.map(|&index| {
			let (id, builder) = &builders[index];
			let load = builder.pending_secs() / builder.caps.max_jobs.max(1) as f64;
			let missing =
				knowledge.missing_bytes(inputs, |path| knowledge.holds(*id, builder, path));
			let transfer = missing as f64 / builder.store().bandwidth();
			trace!(
				builder = %builder.name,
				node = %node.name,
				load_secs = load,
				transfer_secs = transfer,
				missing_bytes = missing,
				"placement candidate"
			);
			(index, load + transfer)
		})
		.collect();

	let offset = ROTOR.fetch_add(1, Ordering::Relaxed) % scored.len();
	let index = scored
		.iter()
		.cycle()
		.skip(offset)
		.take(scored.len())
		.min_by(|a, b| a.1.total_cmp(&b.1))
		.expect("at least one candidate")
		.0;
	let (id, builder) = &builders[index];
	Ok((*id, builder.clone(), builder.assign(cost_secs)))
}

pub(crate) fn pick_any(
	builders: &[Member],
	cost_secs: f64,
) -> Result<(BuilderId, Arc<Builder>, Assignment)> {
	let index = (0..builders.len())
		.min_by(|a, b| {
			let (a, b) = (&builders[*a].1, &builders[*b].1);
			(a.pending_secs() / a.caps.max_jobs.max(1) as f64)
				.total_cmp(&(b.pending_secs() / b.caps.max_jobs.max(1) as f64))
		})
		.context("the builder pool is empty")?;
	let (id, builder) = &builders[index];
	Ok((*id, builder.clone(), builder.assign(cost_secs)))
}
