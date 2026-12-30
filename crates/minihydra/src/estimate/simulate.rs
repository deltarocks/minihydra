use std::cmp::Reverse;
use std::collections::BinaryHeap;

const ROUNDS: u64 = 50;

pub(crate) struct Path {
	pub bytes: u64,
	pub references: Vec<usize>,
}

pub(crate) struct Machine {
	pub slots: usize,
	pub bandwidth: f64,
	pub holds: Vec<bool>,
}

pub(crate) struct Running {
	pub machine: usize,
	pub elapsed: f64,
}

pub(crate) struct Build {
	pub seed: u64,
	pub dependencies: Vec<usize>,
	pub inputs: Vec<usize>,
	pub outputs: Vec<usize>,
	/// Known build times per machine that accepts it. Empty when it was never built.
	pub times: Vec<(usize, Vec<f64>)>,
	pub running: Option<Running>,
}

pub(crate) struct Delivery {
	/// The machine that is the destination, if it is one.
	pub machine: Option<usize>,
	pub early: Vec<usize>,
	pub remaining_bytes: u64,
	pub bandwidth: f64,
}

pub(crate) struct Work {
	pub builds: Vec<usize>,
	pub delivery: Option<Delivery>,
}

pub(crate) struct Snapshot {
	pub paths: Vec<Path>,
	pub machines: Vec<Machine>,
	pub builds: Vec<Build>,
	pub works: Vec<Work>,
	pub typical: Vec<f64>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Spread {
	pub low: f64,
	pub likely: f64,
	pub high: f64,
}

impl Spread {
	fn of(mut values: Vec<f64>) -> Option<Self> {
		values.sort_by(f64::total_cmp);
		let at = |share: f64| {
			let last = values.len().checked_sub(1)?;
			Some(values[(last as f64 * share).round() as usize])
		};
		Some(Self {
			low: at(0.2)?,
			likely: at(0.5)?,
			high: at(0.8)?,
		})
	}
}

/// splitmix64, https://prng.di.unimi.it/splitmix64.c
fn mix(seed: u64, round: u64) -> u64 {
	let mut z = seed.wrapping_add(round.wrapping_add(1).wrapping_mul(0x9e37_79b9_7f4a_7c15));
	z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
	z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
	z ^ (z >> 31)
}

fn choose(times: &[f64], seed: u64, round: u64) -> Option<f64> {
	let index = mix(seed, round).checked_rem(times.len() as u64)?;
	Some(times[index as usize])
}

/// `None` when it runs longer than any known build.
fn time_left(times: &[f64], elapsed: f64, seed: u64, round: u64) -> Option<f64> {
	let longer: Vec<f64> = times
		.iter()
		.copied()
		.filter(|time| *time > elapsed)
		.collect();
	choose(&longer, seed, round).map(|time| time - elapsed)
}

/// The time left of a running build with known build times, from the same choices as the works.
/// `None` when it runs longer than any of them.
fn running_left(build: &Build) -> Option<Option<Spread>> {
	let running = build.running.as_ref()?;
	let (_, times) = build
		.times
		.iter()
		.find(|(machine, times)| *machine == running.machine && !times.is_empty())?;
	Some(Spread::of(
		(0..ROUNDS)
			.filter_map(|round| time_left(times, running.elapsed, build.seed, round))
			.collect(),
	))
}

pub(crate) struct Answer {
	pub works: Vec<Option<Spread>>,
	pub running: Vec<(usize, Option<Spread>)>,
}

fn millis(secs: f64) -> u64 {
	(secs.max(0.0) * 1000.0) as u64
}

struct Copies {
	seen: Vec<u32>,
	walk: u32,
	stack: Vec<usize>,
}

impl Copies {
	/// Bytes the machine lacks, or `None` once they exceed `limit`.
	fn missing(
		&mut self,
		paths: &[Path],
		holds: &[bool],
		inputs: &[usize],
		limit: u64,
	) -> Option<u64> {
		self.walk += 1;
		self.stack.clear();
		self.stack.extend(inputs);
		let mut bytes = 0;
		while let Some(path) = self.stack.pop() {
			if holds[path] || self.seen[path] == self.walk {
				continue;
			}
			self.seen[path] = self.walk;
			bytes += paths[path].bytes;
			if bytes > limit {
				return None;
			}
			self.stack.extend(&paths[path].references);
		}
		Some(bytes)
	}

	fn copy(&mut self, paths: &[Path], holds: &mut [bool], inputs: &[usize]) {
		self.stack.clear();
		self.stack.extend(inputs);
		while let Some(path) = self.stack.pop() {
			if !holds[path] {
				holds[path] = true;
				self.stack.extend(&paths[path].references);
			}
		}
	}
}

fn play(snapshot: &Snapshot, dependents: &[Vec<usize>], round: u64) -> Vec<f64> {
	let Snapshot {
		paths,
		machines,
		builds,
		works,
		typical,
	} = snapshot;
	let mut holds: Vec<Vec<bool>> = machines.iter().map(|m| m.holds.clone()).collect();
	let mut slots: Vec<BinaryHeap<Reverse<u64>>> = machines
		.iter()
		.map(|machine| (0..machine.slots.max(1)).map(|_| Reverse(0)).collect())
		.collect();
	let mut copies = Copies {
		seen: vec![0; paths.len()],
		walk: 0,
		stack: Vec::new(),
	};
	let mut unmet: Vec<usize> = builds.iter().map(|b| b.dependencies.len()).collect();
	let mut ready_at = vec![0u64; builds.len()];
	let mut ends = vec![0u64; builds.len()];
	let mut built_on: Vec<Option<usize>> = vec![None; builds.len()];
	let mut ready: BinaryHeap<Reverse<(u64, usize)>> = builds
		.iter()
		.enumerate()
		.filter(|(index, build)| build.running.is_some() || unmet[*index] == 0)
		.map(|(index, build)| {
			let first = if build.running.is_some() { 0 } else { 1 };
			Reverse((first, index))
		})
		.collect();

	while let Some(Reverse((at, index))) = ready.pop() {
		let build = &builds[index];
		let known = |machine: usize| {
			build
				.times
				.iter()
				.find(|(id, times)| *id == machine && !times.is_empty())
				.map_or(typical.as_slice(), |(_, times)| times)
		};
		let (machine, end) = if let Some(running) = &build.running {
			let left = time_left(known(running.machine), running.elapsed, build.seed, round)
				.unwrap_or(running.elapsed * 0.2);
			slots[running.machine].pop();
			(Some(running.machine), millis(left))
		} else {
			let mut best: Option<(u64, usize)> = None;
			for (machine, _) in &build.times {
				let free = slots[*machine].peek().map_or(0, |free| free.0);
				let limit = best.map_or(u64::MAX, |(start, _)| start);
				if free >= limit {
					continue;
				}
				let bandwidth = machines[*machine].bandwidth.max(1.0);
				let most = (limit.saturating_sub(at) as f64 / 1000.0 * bandwidth) as u64;
				let Some(bytes) = copies.missing(paths, &holds[*machine], &build.inputs, most)
				else {
					continue;
				};
				let start = free.max(at + millis(bytes as f64 / bandwidth));
				if start < limit {
					best = Some((start, *machine));
				}
			}
			match best {
				Some((start, machine)) => {
					copies.copy(paths, &mut holds[machine], &build.inputs);
					slots[machine].pop();
					let time = choose(known(machine), build.seed, round).unwrap_or_default();
					(Some(machine), start + millis(time))
				}
				None => (None, at),
			}
		};
		if let Some(machine) = machine {
			slots[machine].push(Reverse(end));
			for output in &build.outputs {
				holds[machine][*output] = true;
			}
		}
		ends[index] = end;
		built_on[index] = machine;
		for dependent in &dependents[index] {
			ready_at[*dependent] = ready_at[*dependent].max(end);
			unmet[*dependent] = unmet[*dependent].saturating_sub(1);
			if unmet[*dependent] == 0 && builds[*dependent].running.is_none() {
				ready.push(Reverse((ready_at[*dependent].max(1), *dependent)));
			}
		}
	}

	works
		.iter()
		.map(|work| {
			let built = work.builds.iter().map(|b| ends[*b]).max().unwrap_or(0) as f64 / 1000.0;
			let Some(delivery) = &work.delivery else {
				return built;
			};
			let bandwidth = delivery.bandwidth.max(1.0);
			let mut early: Vec<(u64, u64)> = delivery
				.early
				.iter()
				.filter(|b| delivery.machine.is_none() || built_on[**b] != delivery.machine)
				.map(|b| {
					let bytes = builds[*b].outputs.iter().map(|path| paths[*path].bytes);
					(ends[*b], bytes.sum())
				})
				.collect();
			early.sort_unstable();
			let delivered = early.into_iter().fold(0.0f64, |done, (end, bytes)| {
				done.max(end as f64 / 1000.0) + bytes as f64 / bandwidth
			});
			built.max(delivered) + delivery.remaining_bytes as f64 / bandwidth
		})
		.collect()
}

/// Plays the rest of the builds forward, each time with other known build times, and returns when
/// each work ends.
pub(crate) fn simulate(snapshot: &Snapshot) -> Answer {
	let mut dependents: Vec<Vec<usize>> = vec![Vec::new(); snapshot.builds.len()];
	for (index, build) in snapshot.builds.iter().enumerate() {
		for dependency in &build.dependencies {
			dependents[*dependency].push(index);
		}
	}
	let mut ends: Vec<Vec<f64>> = vec![Vec::new(); snapshot.works.len()];
	for round in 0..ROUNDS {
		for (work, end) in play(snapshot, &dependents, round).into_iter().enumerate() {
			ends[work].push(end);
		}
	}
	Answer {
		works: ends.into_iter().map(Spread::of).collect(),
		running: snapshot
			.builds
			.iter()
			.enumerate()
			.filter_map(|(index, build)| Some((index, running_left(build)?)))
			.collect(),
	}
}

#[cfg(test)]
mod tests {
	use super::{Build, Delivery, Machine, Path, Running, Snapshot, Work, simulate};

	fn build(seed: u64, dependencies: &[usize], times: &[f64]) -> Build {
		Build {
			seed,
			dependencies: dependencies.to_vec(),
			inputs: Vec::new(),
			outputs: Vec::new(),
			times: vec![(0, times.to_vec())],
			running: None,
		}
	}

	fn snapshot(slots: usize, builds: Vec<Build>) -> Snapshot {
		Snapshot {
			paths: Vec::new(),
			machines: vec![Machine {
				slots,
				bandwidth: 100.0,
				holds: Vec::new(),
			}],
			works: vec![Work {
				builds: (0..builds.len()).collect(),
				delivery: None,
			}],
			builds,
			typical: Vec::new(),
		}
	}

	fn likely(snapshot: &Snapshot) -> f64 {
		simulate(snapshot).works[0]
			.expect("an estimate")
			.likely
			.round()
	}

	#[test]
	fn the_longest_chain_counts_when_there_are_slots() {
		let builds = vec![
			build(1, &[], &[10.0]),
			build(2, &[0], &[20.0]),
			build(3, &[], &[5.0]),
		];
		assert_eq!(likely(&snapshot(4, builds)), 30.0);
	}

	#[test]
	fn builds_queue_for_slots() {
		let builds = (0..6).map(|i| build(i, &[], &[10.0])).collect();
		assert_eq!(likely(&snapshot(2, builds)), 30.0);
	}

	#[test]
	fn running_builds_keep_their_slot_for_the_rest_of_their_time() {
		let mut running = build(1, &[], &[30.0]);
		running.running = Some(Running {
			machine: 0,
			elapsed: 20.0,
		});
		assert_eq!(
			likely(&snapshot(1, vec![running, build(2, &[], &[5.0])])),
			15.0
		);
	}

	#[test]
	fn missing_inputs_are_copied_once_per_machine() {
		let mut builds = vec![build(1, &[], &[10.0]), build(2, &[0], &[10.0])];
		for build in &mut builds {
			build.inputs = vec![0];
		}
		let mut snapshot = snapshot(1, builds);
		snapshot.paths = vec![
			Path {
				bytes: 500,
				references: vec![1],
			},
			Path {
				bytes: 500,
				references: Vec::new(),
			},
		];
		snapshot.machines[0].holds = vec![false; 2];
		assert_eq!(likely(&snapshot), 30.0);
		snapshot.machines[0].holds = vec![true; 2];
		assert_eq!(likely(&snapshot), 20.0);
	}

	#[test]
	fn delivery_overlaps_with_builds() {
		let mut builds = vec![build(1, &[], &[10.0]), build(2, &[], &[30.0])];
		builds[0].outputs = vec![0];
		let mut snapshot = snapshot(2, builds);
		snapshot.paths = vec![Path {
			bytes: 1000,
			references: Vec::new(),
		}];
		snapshot.machines[0].holds = vec![false];
		snapshot.works[0].delivery = Some(Delivery {
			machine: None,
			early: vec![0, 1],
			remaining_bytes: 500,
			bandwidth: 100.0,
		});
		assert_eq!(likely(&snapshot), 35.0);
	}

	#[test]
	fn unlike_builds_make_a_range() {
		let builds = vec![build(7, &[], &[10.0, 20.0, 30.0, 40.0])];
		let spread = simulate(&snapshot(1, builds)).works[0].expect("an estimate");
		assert!(spread.low < spread.high, "{spread:?}");
	}

	fn running(times: &[f64], elapsed: f64) -> Snapshot {
		let mut build = build(1, &[], times);
		build.running = Some(Running {
			machine: 0,
			elapsed,
		});
		snapshot(1, vec![build])
	}

	#[test]
	fn a_build_longer_than_any_known_one_has_no_time_left() {
		let answer = simulate(&running(&[10.0, 20.0], 25.0));
		assert_eq!(answer.running, [(0, None)]);
	}

	#[test]
	fn a_host_waiting_for_one_build_has_as_much_time_left_as_the_build() {
		for elapsed in [0.0, 24.0, 50.0] {
			let answer = simulate(&running(&[20.0, 45.0, 80.0], elapsed));
			assert!(answer.running[0].1.is_some());
			assert_eq!(answer.running[0].1, answer.works[0], "after {elapsed} s");
		}
	}
}
