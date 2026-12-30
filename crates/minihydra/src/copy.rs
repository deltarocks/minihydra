use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use anyhow::Result;
#[cfg(feature = "progress")]
use goodlog_progress::SpanExt as _;
use nix_daemon::{
	Cloned, CopyEvent, StoreReadFactory, StoreWriteFactory, copy_closure_parallel, try_in_span,
};
use nix_remote_store::{AtticCache, HttpCache};
use nix_store_path::StorePath;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio::time::sleep;
use tracing::debug;

use crate::span::work_span;
use crate::store::BuilderStore;

/// Waited out after releasing a half claim, so that whoever did get both sides has a chance to finish
/// and hand its slots back before everyone grabs again.
const RETRY: Duration = Duration::from_millis(100);

/// A store that limits how many connections may be open to it at once.
pub trait Budgeted {
	/// Stores that cost nothing to connect to - the cache is just an http client - have no limit and
	/// never hold anyone up.
	fn budget(&self) -> Option<Arc<Semaphore>> {
		None
	}
}

impl Budgeted for BuilderStore {
	fn budget(&self) -> Option<Arc<Semaphore>> {
		Some(BuilderStore::budget(self))
	}
}

impl Budgeted for AtticCache {}
impl Budgeted for HttpCache {}
impl<S> Budgeted for Cloned<S> {}

/// A destination whose intake speed is worth remembering. Placement divides missing bytes by this,
/// so only builder stores - the places builds get scheduled onto - keep an estimate.
pub trait Throughput {
	fn observe(&self, bytes: u64, secs: f64) {
		let _ = (bytes, secs);
	}
}

impl Throughput for BuilderStore {
	fn observe(&self, bytes: u64, secs: f64) {
		self.observe_bandwidth(bytes, secs);
	}
}

impl Throughput for AtticCache {}
impl<S> Throughput for Cloned<S> {}

type Claim = (Option<OwnedSemaphorePermit>, Option<OwnedSemaphorePermit>);

/// Claims the right to open `want` connections to each side, or claims nothing.
///
/// A copy needs a reader and a writer at the same time, and they are limited separately - usually by
/// two different hosts. Claiming one and then queueing for the other deadlocks: several copies
/// each take a reader, all wait for a writer, and none can release its reader because none can finish.
fn try_claim(src: Option<Arc<Semaphore>>, dst: Option<Arc<Semaphore>>, want: u32) -> Option<Claim> {
	match (src, dst) {
		(None, None) => Some((None, None)),
		(Some(one), None) => one
			.try_acquire_many_owned(want)
			.ok()
			.map(|p| (Some(p), None)),
		(None, Some(one)) => one
			.try_acquire_many_owned(want)
			.ok()
			.map(|p| (None, Some(p))),
		(Some(a), Some(b)) if Arc::ptr_eq(&a, &b) => a
			.try_acquire_many_owned(want * 2)
			.ok()
			.map(|p| (Some(p), None)),
		(Some(a), Some(b)) => {
			let first = a.try_acquire_many_owned(want).ok()?;
			match b.try_acquire_many_owned(want) {
				Ok(second) => Some((Some(first), Some(second))),
				// `first` is dropped here, which is the whole point.
				Err(_) => None,
			}
		}
	}
}

/// The blocking form: retry until both sides are free at the same moment.
async fn claim(src: Option<Arc<Semaphore>>, dst: Option<Arc<Semaphore>>, want: u32) -> Claim {
	loop {
		if let Some(claimed) = try_claim(src.clone(), dst.clone(), want) {
			return claimed;
		}
		sleep(RETRY).await;
	}
}

fn merge(into: &mut Option<OwnedSemaphorePermit>, extra: Option<OwnedSemaphorePermit>) {
	match (into.as_mut(), extra) {
		(Some(held), Some(more)) => held.merge(more),
		(None, more) => *into = more,
		(Some(_), None) => {}
	}
}

pub async fn reporting<
	S: StoreReadFactory + Budgeted,
	D: StoreWriteFactory + Budgeted + Throughput,
>(
	why: &str,
	from: &str,
	to: &str,
	src: &S,
	dst: &D,
	paths: &[StorePath],
	jobs: usize,
) -> Result<()> {
	let what = format!("{why}: {from} -> {to}");
	// One pair is worth waiting for, since without it there is no copy at all. Extra workers only make
	// this copy faster, so they are taken from whatever is spare and never queued for.
	let (mut first, mut second) = claim(src.budget(), dst.budget(), 1).await;
	let mut pairs = 1;
	while pairs < jobs.max(1) {
		let Some((a, b)) = try_claim(src.budget(), dst.budget(), 1) else {
			break;
		};
		merge(&mut first, a);
		merge(&mut second, b);
		pairs += 1;
	}
	debug!("{what}: {pairs} of {jobs} workers");

	let span = work_span!("copying", what = why, from, to, unit = "bytes");
	let progress = span.clone();

	let started = std::time::Instant::now();
	let moved = Arc::new(std::sync::atomic::AtomicU64::new(0));
	let moved_in = moved.clone();
	let mut planned_bytes = 0u64;
	let mut deduplicated = 0u64;
	let mut on_event = move |event: CopyEvent<'_>| {
		let _entered = progress.enter();
		match event {
			CopyEvent::WaitingReader => {
				#[cfg(feature = "progress")]
				progress.pb_set_message("waiting reader");
			}
			CopyEvent::WaitingWriter => {
				#[cfg(feature = "progress")]
				progress.pb_set_message("waiting writer");
			}
			CopyEvent::Planning => {
				#[cfg(feature = "progress")]
				progress.pb_set_message("planning");
			}
			CopyEvent::Planned {
				paths,
				bytes,
				already_valid,
			} => {
				planned_bytes = bytes;
				let msg = if paths != 0 {
					let m = format!(
						"{what}: {paths} paths, {bytes} bytes, {already_valid} already present"
					);
					debug!("{m}");
					Some(m)
				} else {
					None
				};
				#[cfg(feature = "progress")]
				{
					if let Some(m) = msg {
						progress.pb_set_message(&m);
					} else {
						progress.pb_set_message("planned");
					}
					progress.pb_set_length(bytes);
					progress.pb_set_position(0);
				}
			}
			CopyEvent::PathStarted { done, total, .. } => {
				#[cfg(feature = "progress")]
				progress.pb_set_message(&format!("{done}/{total} paths"));
				let _ = (done, total);
			}
			CopyEvent::PathFinished { index, total, .. } => {
				#[cfg(feature = "progress")]
				progress.pb_set_message(&format!("{}/{total} paths", index + 1));
				let _ = (index, total);
			}
			CopyEvent::Transferred { bytes, left } => {
				moved_in.store(bytes, Ordering::Relaxed);
				#[cfg(feature = "progress")]
				{
					progress.pb_set_position(bytes);
					let left = left.map(goodlog_progress::TimeLeft::new);
					progress.pb_set_time_left(left);
					progress.pb_set_total_time_left(left);
				}
				let _ = left;
			}
			CopyEvent::Deduplicated { bytes } => {
				deduplicated += bytes;
				#[cfg(feature = "progress")]
				progress.pb_set_length(planned_bytes.saturating_sub(deduplicated));
			}
		}
	};
	try_in_span(
		span,
		copy_closure_parallel(src, dst, paths, pairs, &mut on_event),
	)
	.await?;
	dst.observe(
		moved.load(Ordering::Relaxed),
		started.elapsed().as_secs_f64(),
	);
	Ok(())
}
