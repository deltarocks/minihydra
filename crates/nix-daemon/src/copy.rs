use std::collections::{HashMap, HashSet};
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::task::{Context, Poll};
use std::time::Duration;

use anyhow::{Context as _, Result, bail};
use futures::StreamExt as _;
use futures::future::BoxFuture;
use futures::stream::FuturesUnordered;
use nix_store_path::StorePath;
use tokio::io::{AsyncRead, ReadBuf};
use tokio::select;
use tracing::field::Empty;
use tracing::{debug, info_span, warn};

use crate::factory::{StoreReadFactory, StoreWriteFactory};
use crate::pace::Pace;
use crate::path_info::PathInfo;
use crate::single_flight::{Flight, FlightGuard, FlightWaiter, SingleFlight};
use crate::span::try_in_span;
use crate::store::{StoreRead, StoreWrite};

/// How often a copy reports how far it has got.
const PROGRESS_EVERY: Duration = Duration::from_millis(250);

/// How many bytes between updates of a single transfer's own progress bar.
#[cfg(feature = "progress")]
const PATH_PROGRESS_STEP: u64 = 1024 * 1024;

/// Counts bytes as they are pulled out of the source.
struct Counting<R> {
	inner: R,
	counter: Arc<AtomicU64>,
	path_counter: Arc<AtomicU64>,
	#[cfg(feature = "progress")]
	span: tracing::Span,
	#[cfg(feature = "progress")]
	sent: u64,
	#[cfg(feature = "progress")]
	reported: u64,
}

impl<R: AsyncRead + Unpin> AsyncRead for Counting<R> {
	fn poll_read(
		mut self: Pin<&mut Self>,
		cx: &mut Context<'_>,
		buf: &mut ReadBuf<'_>,
	) -> Poll<std::io::Result<()>> {
		let before = buf.filled().len();
		let polled = Pin::new(&mut self.inner).poll_read(cx, buf);
		if polled.is_ready() {
			let read = buf.filled().len().saturating_sub(before);
			if read != 0 {
				self.counter.fetch_add(read as u64, Ordering::Relaxed);
				self.path_counter.fetch_add(read as u64, Ordering::Relaxed);
				#[cfg(feature = "progress")]
				{
					use goodlog_progress::SpanExt as _;
					let this = &mut *self;
					this.sent += read as u64;
					if this.sent - this.reported >= PATH_PROGRESS_STEP {
						this.reported = this.sent;
						this.span.pb_set_position(this.sent);
					}
				}
			}
		}
		polled
	}
}

#[derive(Debug, Clone)]
pub enum CopyEvent<'a> {
	WaitingReader,
	WaitingWriter,
	Planning,
	Planned {
		paths: usize,
		bytes: u64,
		already_valid: usize,
	},
	PathStarted {
		index: usize,
		total: usize,
		done: usize,
		info: &'a PathInfo,
	},
	PathFinished {
		index: usize,
		total: usize,
		info: &'a PathInfo,
	},
	/// Bytes read out of the source so far, across the whole copy. Emitted on a timer: a copy dominated by one large
	/// path would otherwise sit at zero for its whole duration and look wegded.
	Transferred {
		bytes: u64,
		/// Time left at the current speed, once that is known.
		left: Option<Duration>,
	},
	/// A planned path that a concurrent copy delivered instead. These bytes were planned but will never be
	/// counted in [`CopyEvent::Transferred`].
	Deduplicated {
		bytes: u64,
	},
}

/// Single-flight table for one destination. Concurrent copies whose closures overlap each claim a
/// path before transferring it; the losers wait for the winner's transfer. An entry is never removed:
/// a completed claim doubles as a record that the path is on the destination, so later copies skip it without asking.
#[derive(Debug, Default)]
pub struct Claims(SingleFlight<StorePath, ()>);

pub enum Claimed {
	/// This copy transfers the path; the guard must be completed when the destination has it.
	Won(ClaimGuard),
	/// Another copy is transferring the path; the receiver resolves when it settles.
	Wait(ClaimWaiter),
	/// A copy already finished transferring the path to this destination.
	Done,
}

pub struct ClaimWaiter(FlightWaiter<()>);

impl ClaimWaiter {
	/// Resolves once the claim settles; `true` means the path arrived, `false` means the transfer
	/// failed or its copy was dropped, and someone has to take over.
	async fn settled(self) -> bool {
		self.0.settled().await.is_some()
	}
}

impl Claims {
	/// Whether the path has arrived at this destination through a claim, or is on its way. Meant for
	/// placement decisions, so an in-flight transfer counts: by the time whatever is being placed
	/// needs the path, the transfer has either landed or been taken over by someone who landed it.
	pub fn held(&self, path: &StorePath) -> bool {
		self.0.held(path)
	}

	pub fn forget_settled(&self) -> usize {
		self.0.retain(|_, _| false)
	}

	pub fn claim(&self, path: &StorePath) -> Claimed {
		match self.0.claim(path) {
			Flight::Won(guard) => Claimed::Won(ClaimGuard(guard)),
			Flight::Wait(waiter) => Claimed::Wait(ClaimWaiter(waiter)),
			Flight::Done(()) => Claimed::Done,
		}
	}
}

/// Owning side of a claim. Completing it marks the path as present on the destination for the rest
/// of the run; dropping it without completing - an error, or the whole copy being dropped - marks
/// it failed so a waiting copy takes the transfer over.
pub struct ClaimGuard(FlightGuard<()>);

impl ClaimGuard {
	fn complete(self) {
		self.0.complete(());
	}
}

pub struct Plan {
	pub missing: HashMap<StorePath, PathInfo>,
	pub already_valid: usize,
}

impl Plan {
	pub fn bytes(&self) -> u64 {
		self.missing.values().map(|info| info.nar_size).sum()
	}

	fn dependencies<'a>(&'a self, info: &'a PathInfo) -> impl Iterator<Item = &'a StorePath> {
		info.references
			.iter()
			.filter(|reference| *reference != &info.path && self.missing.contains_key(*reference))
	}

	fn order(&self) -> Vec<&PathInfo> {
		let mut out = Vec::with_capacity(self.missing.len());
		let mut done = HashSet::new();
		let mut stack = Vec::new();
		for root in self.missing.keys() {
			if done.contains(root) {
				continue;
			}
			stack.push((root, false));
			while let Some((path, expanded)) = stack.pop() {
				if expanded {
					if done.insert(path.clone()) {
						out.push(&self.missing[path]);
					}
					continue;
				}
				if done.contains(path) {
					continue;
				}
				stack.push((path, true));
				for reference in self.dependencies(&self.missing[path]) {
					if !done.contains(reference) {
						stack.push((reference, false));
					}
				}
			}
		}
		out
	}
}

pub async fn closure<S: StoreRead + Send>(
	src: &mut S,
	roots: &[StorePath],
) -> Result<HashMap<StorePath, PathInfo>> {
	let mut out: HashMap<StorePath, PathInfo> = HashMap::new();
	let mut frontier = roots.to_vec();

	while !frontier.is_empty() {
		frontier.sort_unstable();
		frontier.dedup();
		frontier.retain(|path| !out.contains_key(path));
		if frontier.is_empty() {
			break;
		}

		let infos = src
			.query_path_infos(&frontier)
			.await
			.with_context(|| format!("querying {} paths", frontier.len()))?;

		if infos.len() != frontier.len() {
			let found = infos.iter().map(|info| &info.path).collect::<HashSet<_>>();
			if let Some(missing) = frontier.iter().find(|path| !found.contains(path)) {
				bail!("{missing} is not valid in the source store");
			}
		}

		let mut next = Vec::new();
		for info in infos {
			for reference in &info.references {
				if !out.contains_key(reference) {
					next.push(reference.clone());
				}
			}
			out.insert(info.path.clone(), info);
		}
		frontier = next;
	}

	Ok(out)
}

pub async fn plan<S: StoreRead + Send, D: StoreWrite>(
	src: &mut S,
	dst: &mut D,
	roots: &[StorePath],
) -> Result<Plan> {
	let closure = closure(src, roots).await?;
	let all = closure.keys().cloned().collect::<Vec<_>>();
	let valid = dst
		.query_valid(&all)
		.await
		.context("querying the destination store")?
		.into_iter()
		.collect::<HashSet<_>>();
	let missing = closure
		.into_iter()
		.filter(|(path, _)| !valid.contains(path))
		.collect::<HashMap<_, _>>();
	Ok(Plan {
		missing,
		already_valid: valid.len(),
	})
}

pub async fn copy_closure<S: StoreRead + Send, D: StoreWrite>(
	src: &mut S,
	dst: &mut D,
	roots: &[StorePath],
	on_event: &mut (dyn FnMut(CopyEvent<'_>) + Send),
) -> Result<()> {
	let plan = plan(src, dst, roots).await?;
	let order = plan.order();

	on_event(CopyEvent::Planned {
		paths: order.len(),
		bytes: plan.bytes(),
		already_valid: plan.already_valid,
	});

	let total = order.len();
	for (index, info) in order.into_iter().enumerate() {
		on_event(CopyEvent::PathStarted {
			index,
			total,
			done: index,
			info,
		});
		let nar = src
			.nar(info)
			.await
			.with_context(|| format!("reading {}", info.path))?;
		dst.add(info, nar)
			.await
			.with_context(|| format!("writing {}", info.path))?;
		on_event(CopyEvent::PathFinished { index, total, info });
	}
	Ok(())
}

/// The destination reports a path with no valid signature and a path with no signature at all the
/// same way, so the error carries everything the signature is computed over. A nix signature covers
/// `1;<path>;<narHash>;<narSize>;<refs>`, so if the destination rejects a structurally sound
/// signature, one of these fields is not what the signer saw
fn describe_write(info: &PathInfo) -> String {
	if info.sigs.is_empty() {
		return format!(
			"writing {} (the source gave us no signature for it)",
			info.path
		);
	}
	let keys: Vec<&str> = info
		.sigs
		.iter()
		.map(|sig| sig.split_once(':').map(|(key, _)| key).unwrap_or(sig))
		.collect();
	format!(
		"writing {} (signed by {}; narHash {}, narSize {}, {} references, as the source reported \
		 them)",
		info.path,
		keys.join(", "),
		info.nar_hash,
		info.nar_size,
		info.references.len(),
	)
}

/// Cancelling a half finished open does not undo it: the peer
/// has already begun setting the connection up, and abandoning it mid-flight leaves that work stranded
/// on the far side, so a retry loop bounded by a short timeout produces a steady stream of orphans
/// rather than progress. Whoever calls this is expected to have reserved the right to both sides
/// first, which is the only place all-or-nothing can actually be enforced.
async fn open_pair<S: StoreReadFactory, D: StoreWriteFactory>(
	src: &S,
	dst: &D,
	on_event: &mut (dyn FnMut(CopyEvent<'_>) + Send),
) -> Result<(S::Reader, D::Writer)> {
	on_event(CopyEvent::WaitingReader);
	let reader = src.open().await.context("opening the source store")?;
	on_event(CopyEvent::WaitingWriter);
	let writer = dst.open().await.context("opening the destination store")?;
	Ok((reader, writer))
}

struct Moving {
	size: u64,
	moved: Arc<AtomicU64>,
	pace: Pace,
	#[cfg(feature = "progress")]
	span: tracing::Span,
}

impl Moving {
	fn left(&mut self) -> Option<Duration> {
		let left = self
			.pace
			.left(self.moved.load(Ordering::Relaxed), self.size);
		#[cfg(feature = "progress")]
		{
			use goodlog_progress::{SpanExt as _, TimeLeft};
			self.span.pb_set_time_left(left.map(TimeLeft::new));
		}
		left
	}
}

enum Launched<'a, R, W> {
	Mine {
		path: &'a StorePath,
		reader: R,
		writer: W,
		result: Result<()>,
	},
	Foreign {
		path: &'a StorePath,
		arrived: bool,
	},
}

pub async fn copy_closure_parallel<S: StoreReadFactory, D: StoreWriteFactory>(
	src: &S,
	dst: &D,
	roots: &[StorePath],
	concurrency: usize,
	on_event: &mut (dyn FnMut(CopyEvent<'_>) + Send),
) -> Result<()> {
	let concurrency = concurrency.max(1);
	let claims = dst.claims();

	let (mut reader, mut writer) = open_pair(src, dst, on_event).await?;
	on_event(CopyEvent::Planning);
	let plan = plan(&mut reader, &mut writer, roots).await?;

	let total = plan.missing.len();
	on_event(CopyEvent::Planned {
		paths: total,
		bytes: plan.bytes(),
		already_valid: plan.already_valid,
	});
	if total == 0 {
		return Ok(());
	}

	let mut waiting = HashMap::new();
	let mut dependents: HashMap<&StorePath, Vec<&StorePath>> = HashMap::new();
	let mut ready = Vec::new();
	if dst.ordered() {
		for (path, info) in &plan.missing {
			let unmet = plan.dependencies(info).count();
			if unmet == 0 {
				ready.push(path);
			} else {
				waiting.insert(path, unmet);
			}
			for dependency in plan.dependencies(info) {
				dependents.entry(dependency).or_default().push(path);
			}
		}
	} else {
		ready.extend(plan.missing.keys());
	}

	// The first pair is required; the rest only make the copy faster, so they are opportunistic - and
	// taken as pairs for the same reason the first one is. A half pair kept here would be a slot taken
	// out of the budget that this copy cannot even use, which is worse than running narrow.
	let mut idle = vec![(reader, writer)];
	for _ in 1..concurrency.min(total) {
		match open_pair(src, dst, on_event).await {
			Ok(pair) => idle.push(pair),
			Err(e) => {
				warn!(
					"copying with {} of {} workers: {e:#}",
					idle.len(),
					concurrency.min(total)
				);
				break;
			}
		}
	}

	let mut in_flight: FuturesUnordered<BoxFuture<'_, Launched<'_, S::Reader, D::Writer>>> =
		FuturesUnordered::new();
	let mut started = 0usize;
	let mut finished = 0usize;
	let transferred = Arc::new(AtomicU64::new(0));
	let mut ticker = tokio::time::interval(PROGRESS_EVERY);
	ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
	let mut pace = Pace::default();
	let mut moving: HashMap<&StorePath, Moving> = HashMap::new();
	let mut expected = plan.bytes();

	loop {
		// A claim is only ever taken with a transfer pair already in hand, so a claim always means
		// an active transfer. Claiming any earlier - at plan time, or while waiting for a pair -
		// would park the path behind this copy's queue while other copies with free capacity wait on
		// it: whoever can move a path right now is the right one to move it.
		while !ready.is_empty()
			&& let Some((mut reader, mut writer)) = idle.pop()
		{
			let path = ready.pop().expect("ready is not empty");
			let info = &plan.missing[path];
			let guard = match claims {
				None => None,
				Some(claims) => match claims.claim(path) {
					Claimed::Won(guard) => Some(guard),
					Claimed::Wait(waiter) => {
						idle.push((reader, writer));
						in_flight.push(Box::pin(async move {
							Launched::Foreign {
								path,
								arrived: waiter.settled().await,
							}
						}));
						continue;
					}
					Claimed::Done => {
						idle.push((reader, writer));
						expected = expected.saturating_sub(info.nar_size);
						on_event(CopyEvent::Deduplicated {
							bytes: info.nar_size,
						});
						settle(
							path,
							&plan,
							total,
							&mut finished,
							on_event,
							&mut dependents,
							&mut waiting,
							&mut ready,
						);
						continue;
					}
				},
			};
			on_event(CopyEvent::PathStarted {
				index: started,
				total,
				done: finished,
				info,
			});
			started += 1;
			let span = info_span!(
				"transferring",
				name = %info.path,
				unit = "bytes",
				retry = Empty,
				error = Empty,
				cancelled = Empty
			);
			#[cfg(feature = "progress")]
			{
				use goodlog_progress::SpanExt as _;
				span.pb_set_length(info.nar_size);
			}
			#[cfg(feature = "progress")]
			let path_span = span.clone();
			let counter = transferred.clone();
			let path_counter = Arc::new(AtomicU64::new(0));
			moving.insert(
				path,
				Moving {
					size: info.nar_size,
					moved: path_counter.clone(),
					pace: Pace::default(),
					#[cfg(feature = "progress")]
					span: span.clone(),
				},
			);
			in_flight.push(Box::pin(async move {
				let result = try_in_span(span, async {
					let nar = reader
						.nar(info)
						.await
						.with_context(|| format!("reading {}", info.path))?;
					let nar = Counting {
						inner: nar,
						counter,
						path_counter,
						#[cfg(feature = "progress")]
						span: path_span.clone(),
						#[cfg(feature = "progress")]
						sent: 0,
						#[cfg(feature = "progress")]
						reported: 0,
					};
					writer
						.add(info, nar)
						.await
						.with_context(|| describe_write(info))?;
					#[cfg(feature = "progress")]
					{
						use goodlog_progress::SpanExt as _;
						path_span.pb_set_position(info.nar_size);
					}
					anyhow::Ok(())
				})
				.await;
				if result.is_ok()
					&& let Some(guard) = guard
				{
					guard.complete();
				}
				Launched::Mine {
					path,
					reader,
					writer,
					result,
				}
			}));
		}

		if in_flight.is_empty() {
			if finished == total {
				return Ok(());
			}
			let stuck = waiting
				.keys()
				.take(3)
				.map(ToString::to_string)
				.collect::<Vec<_>>();
			bail!(
				"the closure has a reference cycle, {} paths cannot be ordered, for example {}",
				waiting.len(),
				stuck.join(", ")
			);
		}

		// Racing the tick against the transfers is what keeps the reported position moving while a
		// single large path is streaming; waiting only on `next()` would report nothing until it
		// finished, which is indistinguishable from a hang.
		let launched = loop {
			select! {
				biased;
				done = in_flight.next() => break done.expect("in flight is not empty"),
				_ = ticker.tick() => {
					let bytes = transferred.load(Ordering::Relaxed);
					let slowest = moving.values_mut().filter_map(Moving::left).max();
					let left = pace.left(bytes, expected).max(slowest);
					on_event(CopyEvent::Transferred { bytes, left });
				}
			}
		};
		let path = match launched {
			Launched::Mine {
				path,
				reader,
				writer,
				result,
			} => {
				moving.remove(path);
				result?;
				idle.push((reader, writer));
				path
			}
			Launched::Foreign {
				path,
				arrived: true,
			} => {
				debug!("{path} arrived through another copy");
				expected = expected.saturating_sub(plan.missing[path].nar_size);
				on_event(CopyEvent::Deduplicated {
					bytes: plan.missing[path].nar_size,
				});
				path
			}
			Launched::Foreign {
				path,
				arrived: false,
			} => {
				// The copy that owned the transfer died. Back into the queue: the next launch
				// attempt claims it and carries the transfer, or finds a new owner to wait on.
				debug!("{path} was dropped by another copy, queueing it here");
				ready.push(path);
				continue;
			}
		};
		settle(
			path,
			&plan,
			total,
			&mut finished,
			on_event,
			&mut dependents,
			&mut waiting,
			&mut ready,
		);
	}
}

#[allow(clippy::too_many_arguments)]
fn settle<'a>(
	path: &'a StorePath,
	plan: &'a Plan,
	total: usize,
	finished: &mut usize,
	on_event: &mut (dyn FnMut(CopyEvent<'_>) + Send),
	dependents: &mut HashMap<&'a StorePath, Vec<&'a StorePath>>,
	waiting: &mut HashMap<&'a StorePath, usize>,
	ready: &mut Vec<&'a StorePath>,
) {
	*finished += 1;
	on_event(CopyEvent::PathFinished {
		index: *finished - 1,
		total,
		info: &plan.missing[path],
	});
	for dependent in dependents.remove(path).unwrap_or_default() {
		let unmet = waiting
			.get_mut(dependent)
			.expect("a dependent is waiting for its dependencies");
		*unmet -= 1;
		if *unmet == 0 {
			waiting.remove(dependent);
			ready.push(dependent);
		}
	}
}
