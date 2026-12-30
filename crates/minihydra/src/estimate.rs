use std::collections::{BTreeMap, HashMap, HashSet};
use std::convert::Infallible;
use std::future::pending;
use std::sync::{Mutex, MutexGuard};
use std::time::Duration;

use futures::{StreamExt as _, stream};
use nix_store_path::{DrvPath, StorePath};
use tokio::select;
use tokio::task::spawn_blocking;
use tokio::time::{Instant, sleep};
use tokio_util::sync::CancellationToken;
use tracing::{Span, info, warn};

use crate::fleet::Fleet;
use crate::history::NodeHistory;
use crate::knowledge::Site;
use crate::pool::BuilderId;

mod simulate;

use simulate::{Answer, Delivery, Machine, Path, Snapshot, Spread, Work, simulate};

const EVERY: Duration = Duration::from_secs(2);
const LOAD_CONCURRENCY: usize = 32;
const WORTH_REPORTING_SECS: f64 = 10.0;

pub(crate) struct Planned {
	pub drv: DrvPath,
	pub dependencies: Vec<DrvPath>,
	pub inputs: Vec<StorePath>,
	pub outputs: Vec<StorePath>,
	pub accepted_by: Vec<BuilderId>,
}

struct Running {
	run: u64,
	builder: BuilderId,
	since: Instant,
	span: Span,
}

struct Build {
	order: usize,
	planned: Planned,
	history: Option<NodeHistory>,
	running: Option<Running>,
	finished: bool,
	runs: usize,
}

pub(crate) struct Destination {
	/// `None` for the local store.
	pub bandwidth: Option<f64>,
	pub early: HashSet<DrvPath>,
	pub remaining_bytes: u64,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Estimated {
	at: Instant,
	spread: Spread,
	unknown: usize,
}

struct RunState {
	span: Span,
	pending: HashSet<DrvPath>,
	destination: Option<Destination>,
	first: Option<Estimated>,
	noted: usize,
}

/// A run, and how many of its builds had no history when the calculation started.
type Judged = (u64, Option<usize>);

struct Question {
	snapshot: Snapshot,
	runs: Vec<Judged>,
	builds: Vec<DrvPath>,
}

#[derive(Default)]
struct State {
	next: u64,
	entered: usize,
	runs: BTreeMap<u64, RunState>,
	builds: HashMap<DrvPath, Build>,
}

#[derive(Default)]
pub(crate) struct Forecast {
	state: Mutex<State>,
	calculated: tokio::sync::Mutex<Option<Instant>>,
}

#[cfg(feature = "progress")]
fn show(span: &Span, left: Option<Spread>, total: bool) {
	use goodlog_progress::{SpanExt as _, TimeLeft};

	let secs = |secs: f64| Duration::from_secs_f64(secs.max(0.0));
	let left = left
		.map(|left| TimeLeft::new(secs(left.likely)).with_range(secs(left.low), secs(left.high)));
	span.pb_set_time_left(left);
	if total {
		span.pb_set_total_time_left(left);
	}
}

#[cfg(not(feature = "progress"))]
fn show(_span: &Span, _left: Option<Spread>, _total: bool) {}

fn short(secs: f64) -> String {
	let secs = secs.round() as u64;
	match secs {
		0..60 => format!("{secs}s"),
		60..3600 => format!("{}m", (secs + 30) / 60),
		_ => format!("{}h{:02}m", secs / 3600, secs % 3600 / 60),
	}
}

fn report(first: &Estimated, took: f64) -> String {
	let Spread { low, likely, high } = first.spread;
	let unknown = match first.unknown {
		0 => String::new(),
		count => format!(", {count} never built before"),
	};
	format!(
		"estimated {} ({} to {}{unknown}), took {}",
		short(likely),
		short(low),
		short(high),
		short(took)
	)
}

fn seed(drv: &DrvPath) -> u64 {
	let (first, _) = drv.hash().split_first_chunk().expect("a hash has 20 bytes");
	u64::from_le_bytes(*first)
}

impl Forecast {
	fn lock(&self) -> MutexGuard<'_, State> {
		self.state.lock().expect("poison")
	}

	pub fn enter(&self, mut planned: Vec<Planned>) -> ForecastRun<'_> {
		planned.sort_unstable_by(|a, b| a.drv.cmp(&b.drv));
		let mut state = self.lock();
		let id = state.next;
		state.next += 1;
		let pending = planned.iter().map(|build| build.drv.clone()).collect();
		for planned in planned {
			state.entered += 1;
			let order = state.entered;
			state
				.builds
				.entry(planned.drv.clone())
				.or_insert_with(|| Build {
					order,
					planned,
					history: None,
					running: None,
					finished: false,
					runs: 0,
				})
				.runs += 1;
		}
		state.runs.insert(
			id,
			RunState {
				span: Span::current(),
				pending,
				destination: None,
				first: None,
				noted: 0,
			},
		);
		ForecastRun { forecast: self, id }
	}

	#[cfg(test)]
	pub fn latest(&self) -> Vec<Option<(f64, usize)>> {
		let state = self.lock();
		let first = |run: &RunState| run.first.map(|it| (it.spread.likely, it.unknown));
		state.runs.values().map(first).collect()
	}

	fn snapshot(&self, fleet: &Fleet) -> Question {
		let state = self.lock();
		let members = fleet.builders.view();
		let machine_of: HashMap<BuilderId, usize> = members
			.iter()
			.enumerate()
			.map(|(index, (id, _))| (*id, index))
			.collect();
		let mut open: Vec<(&DrvPath, &Build)> = state
			.builds
			.iter()
			.filter(|(_, build)| !build.finished)
			.collect();
		open.sort_unstable_by_key(|(_, build)| build.order);
		let build_of: HashMap<&DrvPath, usize> = open
			.iter()
			.enumerate()
			.map(|(index, (drv, _))| (*drv, index))
			.collect();

		let mut paths: Vec<Path> = Vec::new();
		let mut path_of: HashMap<StorePath, usize> = HashMap::new();
		for (_, build) in &open {
			let outputs = &build.planned.outputs;
			let bytes = build.history.as_ref().and_then(|known| known.nar_bytes);
			for output in outputs {
				path_of.insert(output.clone(), paths.len());
				paths.push(Path {
					bytes: bytes.unwrap_or(0) / outputs.len() as u64,
					references: Vec::new(),
				});
			}
		}
		let mut existing: Vec<StorePath> = open
			.iter()
			.flat_map(|(_, build)| &build.planned.inputs)
			.filter(|input| !path_of.contains_key(*input))
			.cloned()
			.collect();
		existing.sort_unstable();
		existing.dedup();
		let described = fleet.knowledge.described(&existing);
		for (path, info) in &described {
			path_of.entry(path.clone()).or_insert_with(|| {
				paths.push(Path {
					bytes: info.nar_size,
					references: Vec::new(),
				});
				paths.len() - 1
			});
		}
		for (path, info) in &described {
			paths[path_of[path]].references = info
				.references
				.iter()
				.filter_map(|reference| path_of.get(reference).copied())
				.collect();
		}

		let machines = members
			.iter()
			.map(|(id, builder)| {
				let mut holds = vec![false; paths.len()];
				for (path, index) in &path_of {
					holds[*index] = fleet.knowledge.holds(*id, builder, path);
				}
				Machine {
					slots: builder.caps.max_jobs,
					bandwidth: builder.store().bandwidth(),
					holds,
				}
			})
			.collect();

		let builds = open
			.iter()
			.map(|(drv, build)| simulate::Build {
				seed: seed(drv),
				dependencies: build
					.planned
					.dependencies
					.iter()
					.filter_map(|dependency| build_of.get(dependency).copied())
					.collect(),
				inputs: build
					.planned
					.inputs
					.iter()
					.filter_map(|input| path_of.get(input).copied())
					.collect(),
				outputs: build
					.planned
					.outputs
					.iter()
					.map(|output| path_of[output])
					.collect(),
				times: build
					.planned
					.accepted_by
					.iter()
					.filter_map(|id| {
						let machine = *machine_of.get(id)?;
						let times = build
							.history
							.as_ref()
							.map(|known| known.wall_secs_on(&members[machine].1.name))
							.unwrap_or_default();
						Some((machine, times))
					})
					.collect(),
				running: build.running.as_ref().and_then(|running| {
					Some(simulate::Running {
						machine: *machine_of.get(&running.builder)?,
						elapsed: running.since.elapsed().as_secs_f64(),
					})
				}),
			})
			.collect();

		let local = members
			.iter()
			.position(|(_, builder)| builder.store().is_local());
		let works = state
			.runs
			.values()
			.map(|run| Work {
				builds: run
					.pending
					.iter()
					.filter_map(|drv| build_of.get(drv).copied())
					.collect(),
				delivery: run.destination.as_ref().map(|destination| Delivery {
					machine: match destination.bandwidth {
						Some(_) => None,
						None => local,
					},
					early: destination
						.early
						.iter()
						.filter_map(|drv| build_of.get(drv).copied())
						.collect(),
					remaining_bytes: destination.remaining_bytes,
					bandwidth: destination
						.bandwidth
						.unwrap_or_else(|| fleet.local.bandwidth()),
				}),
			})
			.collect();
		let typical = open
			.iter()
			.filter_map(|(_, build)| build.history.as_ref())
			.map(|known| known.wall_secs)
			.collect();
		Question {
			snapshot: Snapshot {
				paths,
				machines,
				builds,
				works,
				typical,
			},
			runs: state
				.runs
				.iter()
				.map(|(id, run)| (*id, state.unknown(run)))
				.collect(),
			builds: open.iter().map(|(drv, _)| (*drv).clone()).collect(),
		}
	}

	async fn calculate(&self, fleet: &Fleet, now: bool) {
		let mut calculated = self.calculated.lock().await;
		if !now && calculated.is_some_and(|at| at.elapsed() < EVERY / 2) {
			return;
		}
		let Question {
			snapshot,
			runs,
			builds,
		} = self.snapshot(fleet);
		let at = Instant::now();
		let answer = match spawn_blocking(move || simulate(&snapshot)).await {
			Ok(answer) => answer,
			Err(e) => {
				warn!("estimating the time left: {e}");
				return;
			}
		};
		self.apply(at, &runs, &builds, answer);
		*calculated = Some(Instant::now());
	}

	fn apply(&self, at: Instant, judged: &[Judged], drvs: &[DrvPath], answer: Answer) {
		let mut state = self.lock();
		for ((id, unknown), spread) in judged.iter().zip(answer.works) {
			let Some(run) = state.runs.get_mut(id) else {
				continue;
			};
			let spread = spread.filter(|spread| unknown.is_some() && spread.likely >= 1.0);
			let unknown = unknown.unwrap_or(0);
			show(&run.span, spread, true);
			let noted = if spread.is_some() { unknown } else { 0 };
			if noted != run.noted {
				run.noted = noted;
				note_unknown(&run.span, noted);
			}
			if let Some(spread) = spread {
				run.first.get_or_insert(Estimated {
					at,
					spread,
					unknown,
				});
			}
		}
		for (index, left) in answer.running {
			let build = state.builds.get(&drvs[index]);
			let Some(running) = build.and_then(|build| build.running.as_ref()) else {
				continue;
			};
			let longer_than_usual = Spread {
				low: 0.0,
				likely: 0.0,
				high: 0.0,
			};
			show(
				&running.span,
				Some(left.unwrap_or(longer_than_usual)),
				false,
			);
		}
	}
}

fn note_unknown(span: &Span, count: usize) {
	#[cfg(feature = "progress")]
	{
		use goodlog_progress::SpanExt as _;
		let message = match count {
			0 => String::new(),
			count => format!("{count} never built before"),
		};
		span.pb_set_message(&message);
	}
	let _ = (span, count);
}

pub(crate) struct ForecastRun<'a> {
	forecast: &'a Forecast,
	id: u64,
}

impl ForecastRun<'_> {
	pub fn started(&self, drv: &DrvPath, builder: BuilderId, span: &Span) {
		if let Some(build) = self.forecast.lock().builds.get_mut(drv) {
			build.running = Some(Running {
				run: self.id,
				builder,
				since: Instant::now(),
				span: span.clone(),
			});
		}
	}

	pub fn settled(&self, drv: &DrvPath, cancelled: bool) {
		let mut state = self.forecast.lock();
		let removed = state
			.runs
			.get_mut(&self.id)
			.is_some_and(|run| run.pending.remove(drv));
		if removed {
			state.leave(self.id, drv, cancelled);
		}
	}

	pub async fn load(&self, fleet: &Fleet, drvs: impl IntoIterator<Item = &DrvPath>) {
		let drvs: Vec<DrvPath> = drvs.into_iter().cloned().collect();
		let known: Vec<(DrvPath, Option<NodeHistory>)> = stream::iter(drvs)
			.map(|drv| async move {
				let history = fleet.history.expected(&drv.pname()).await;
				(drv, history)
			})
			.buffer_unordered(LOAD_CONCURRENCY)
			.collect()
			.await;
		let mut state = self.forecast.lock();
		for (drv, history) in known {
			if let Some(build) = state.builds.get_mut(&drv) {
				build.history = history;
			}
		}
	}

	pub fn deliver_to(&self, destination: Destination) {
		if let Some(run) = self.forecast.lock().runs.get_mut(&self.id) {
			run.destination = Some(destination);
		}
	}

	pub async fn follow(&self, fleet: &Fleet, ended: &CancellationToken) {
		let calculating = async {
			loop {
				let started = std::time::Instant::now();
				self.forecast.calculate(fleet, false).await;
				sleep(EVERY.max(started.elapsed() * 20)).await;
			}
		};
		select! {
			() = calculating => {}
			() = ended.cancelled() => {}
		}
	}

	pub async fn during<T>(&self, fleet: &Fleet, delivery: impl Future<Output = T>) -> T {
		let calculating = async {
			self.forecast.calculate(fleet, true).await;
			pending::<Infallible>().await
		};
		select! {
			delivered = delivery => delivered,
			never = calculating => match never {},
		}
	}

	pub fn report(&self) {
		let first = self.forecast.lock().runs[&self.id].first;
		let Some(first) = first else { return };
		let took = first.at.elapsed().as_secs_f64();
		if took.max(first.spread.likely) >= WORTH_REPORTING_SECS {
			info!("{}", report(&first, took));
		}
	}
}

impl State {
	/// How many builds of the run have no history, or `None` while that is too little for an
	/// estimate.
	fn unknown(&self, run: &RunState) -> Option<usize> {
		run.destination.as_ref()?;
		let unknown = run
			.pending
			.iter()
			.filter(|drv| self.builds[*drv].history.is_none())
			.count();
		(unknown == 0 || unknown < run.pending.len()).then_some(unknown)
	}

	fn leave(&mut self, run: u64, drv: &DrvPath, cancelled: bool) {
		let Some(build) = self.builds.get_mut(drv) else {
			return;
		};
		build.finished |= !cancelled;
		if build.finished || build.running.as_ref().is_some_and(|it| it.run == run) {
			build.running = None;
		}
		build.runs -= 1;
		if build.runs == 0 {
			self.builds.remove(drv);
		}
	}
}

impl Drop for ForecastRun<'_> {
	fn drop(&mut self) {
		let mut state = self.forecast.lock();
		let Some(run) = state.runs.remove(&self.id) else {
			return;
		};
		for drv in &run.pending {
			state.leave(self.id, drv, true);
		}
		if run.noted != 0 {
			note_unknown(&run.span, 0);
		}
		show(&run.span, None, true);
	}
}

pub(crate) fn remaining_bytes(
	fleet: &Fleet,
	inputs: &[StorePath],
	delivered: impl Fn(&StorePath) -> bool,
	there: impl Fn(&StorePath) -> bool,
) -> u64 {
	fleet
		.knowledge
		.described(inputs)
		.iter()
		.filter(|(path, _)| delivered(path) && !there(path))
		.map(|(_, info)| info.nar_size)
		.sum()
}

pub(crate) fn is_local(fleet: &Fleet, path: &StorePath) -> bool {
	fleet.knowledge.present(Site::Local, path)
}

#[cfg(test)]
mod tests {
	use tokio::time::Instant;

	use super::simulate::Spread;
	use super::{Estimated, report};

	#[test]
	fn the_report_compares_the_first_estimate_with_the_result() {
		let first = Estimated {
			at: Instant::now(),
			spread: Spread {
				low: 45.0,
				likely: 840.0,
				high: 4000.0,
			},
			unknown: 5,
		};
		assert_eq!(
			report(&first, 960.0),
			"estimated 14m (45s to 1h06m, 5 never built before), took 16m"
		);
	}
}
