use std::collections::{HashMap, HashSet};

use anyhow::Result;
use nix_drv::{DrvGraph, DrvNode};
use nix_store_path::{DrvPath, StorePath};

pub(crate) struct Order<'a> {
	indeg: HashMap<&'a DrvPath, usize>,
	dependents: HashMap<&'a DrvPath, Vec<&'a DrvPath>>,
	ready: Vec<&'a DrvPath>,
	tainted: HashMap<&'a DrvPath, &'a DrvPath>,
}

impl<'a> Order<'a> {
	pub fn new(graph: &'a DrvGraph, builds: &HashMap<DrvPath, Vec<String>>) -> Self {
		let mut indeg: HashMap<&DrvPath, usize> = HashMap::new();
		let mut dependents: HashMap<&DrvPath, Vec<&DrvPath>> = HashMap::new();
		for path in builds.keys() {
			let (path, node) = graph
				.nodes
				.get_key_value(path)
				.expect("every planned build is in the graph");
			let deps = node
				.input_drvs
				.keys()
				.filter(|dep| builds.contains_key(*dep));
			let mut degree = 0;
			for dep in deps {
				degree += 1;
				dependents.entry(dep).or_default().push(path);
			}
			indeg.insert(path, degree);
		}
		let mut ready: Vec<&DrvPath> = indeg
			.iter()
			.filter(|(_, degree)| **degree == 0)
			.map(|(path, _)| *path)
			.collect();
		ready.sort_unstable();
		Self {
			indeg,
			dependents,
			ready,
			tainted: HashMap::new(),
		}
	}

	pub fn take_ready(&mut self) -> Vec<&'a DrvPath> {
		std::mem::take(&mut self.ready)
	}

	pub fn is_drained(&self) -> bool {
		self.ready.is_empty()
	}

	pub fn tainted_by(&self, path: &DrvPath) -> Option<&'a DrvPath> {
		self.tainted.get(path).copied()
	}

	pub fn release(&mut self, finished: &DrvPath) {
		let Some(deps) = self.dependents.get(finished) else {
			return;
		};
		for dep in deps {
			let entry = self
				.indeg
				.get_mut(dep)
				.expect("every dependent has a degree");
			*entry = entry.saturating_sub(1);
			if *entry == 0 {
				self.ready.push(dep);
			}
		}
	}

	pub fn taint(&mut self, failed: &'a DrvPath) {
		let mut queue: Vec<&DrvPath> = self.dependents.get(failed).cloned().unwrap_or_default();
		while let Some(node) = queue.pop() {
			if self.tainted.insert(node, failed).is_none()
				&& let Some(deps) = self.dependents.get(node)
			{
				queue.extend(deps.iter().copied());
			}
		}
	}

	pub fn stuck(&self) -> usize {
		self.indeg.values().filter(|degree| **degree != 0).count()
	}
}

pub(crate) fn failure_report(graph: &DrvGraph, failed: &HashMap<DrvPath, String>) -> String {
	let mut report = format!("{} derivation(s) failed:", failed.len());
	let mut sorted: Vec<_> = failed.iter().collect();
	sorted.sort_by(|a, b| a.0.cmp(b.0));
	for (path, error) in sorted {
		let name = graph
			.nodes
			.get(path)
			.map(|node| node.name.as_str())
			.unwrap_or("?");
		let error = error.replace('\n', "\n    ");
		report.push_str(&format!("\n\n  {name} ({path}):\n    {error}"));
	}
	report
}

pub(crate) fn unbuildable_systems<'a>(
	graph: &'a DrvGraph,
	builds: &HashMap<DrvPath, Vec<String>>,
	accepts: impl Fn(&DrvNode) -> bool,
) -> Vec<&'a str> {
	let mut unbuildable: Vec<&str> = builds
		.keys()
		.map(|path| &graph.nodes[path])
		.filter(|node| !accepts(node))
		.map(|node| node.system.as_str())
		.collect();
	unbuildable.sort_unstable();
	unbuildable.dedup();
	unbuildable
}

pub(crate) struct Level {
	pub builds: Vec<(DrvPath, Vec<String>)>,
	pub next: Vec<DrvPath>,
	pub srcs: Vec<StorePath>,
}

pub(crate) fn advance(
	graph: &DrvGraph,
	wanted: &mut HashMap<DrvPath, HashSet<String>>,
	frontier: Vec<(DrvPath, Vec<String>, Vec<StorePath>)>,
	anywhere: impl Fn(&StorePath) -> bool,
) -> Result<Level> {
	let mut level = Level {
		builds: Vec::new(),
		next: Vec::new(),
		srcs: Vec::new(),
	};
	for (drv_path, names, outs) in frontier {
		let node = &graph.nodes[&drv_path];
		if outs.iter().all(&anywhere) {
			continue;
		}
		for (dep, dep_names) in &node.input_drvs {
			let seen = wanted.entry(dep.clone()).or_default();
			let before = seen.len();
			seen.extend(dep_names.iter().cloned());
			if seen.len() != before {
				level.next.push(dep.clone());
			}
		}
		level.srcs.extend(node.input_srcs.iter().cloned());
		level.builds.push((drv_path, names));
	}
	level.next.sort_unstable();
	level.next.dedup();
	Ok(level)
}

#[cfg(test)]
mod tests {
	use std::collections::{HashMap, HashSet};

	use nix_store_path::DrvPath;

	use super::{Order, advance, failure_report, unbuildable_systems};
	use crate::testing::{drv, graph, node, out};

	fn builds(names: &[&str]) -> HashMap<DrvPath, Vec<String>> {
		names
			.iter()
			.map(|name| (drv(name), vec!["out".to_owned()]))
			.collect()
	}

	fn diamond() -> nix_drv::DrvGraph {
		graph(
			"top",
			vec![
				node("top", &["left", "right"], &[]),
				node("left", &["base"], &[]),
				node("right", &["base"], &[]),
				node("base", &[], &[]),
			],
		)
	}

	#[test]
	fn diamond_releases_in_dependency_order() {
		let graph = diamond();
		let builds = builds(&["top", "left", "right", "base"]);
		let mut order = Order::new(&graph, &builds);
		assert_eq!(order.take_ready(), vec![&drv("base")]);
		assert!(order.is_drained());
		order.release(&drv("base"));
		let mut ready = order.take_ready();
		ready.sort();
		assert_eq!(ready, vec![&drv("left"), &drv("right")]);
		order.release(&drv("left"));
		assert!(order.take_ready().is_empty());
		order.release(&drv("right"));
		assert_eq!(order.take_ready(), vec![&drv("top")]);
		assert_eq!(order.stuck(), 0);
	}

	#[test]
	fn taint_cascades_transitively() {
		let graph = diamond();
		let builds = builds(&["top", "left", "right", "base"]);
		let mut order = Order::new(&graph, &builds);
		let base = graph.nodes.keys().find(|k| **k == drv("base")).unwrap();
		order.taint(base);
		assert_eq!(order.tainted_by(&drv("left")), Some(base));
		assert_eq!(order.tainted_by(&drv("right")), Some(base));
		assert_eq!(order.tainted_by(&drv("top")), Some(base));
		assert_eq!(order.tainted_by(&drv("base")), None);
	}

	#[test]
	fn cycle_leaves_nodes_stuck() {
		let graph = graph("a", vec![node("a", &["b"], &[]), node("b", &["a"], &[])]);
		let builds = builds(&["a", "b"]);
		let order = Order::new(&graph, &builds);
		assert!(order.is_drained());
		assert_eq!(order.stuck(), 2);
	}

	#[test]
	fn report_lists_failures_sorted_by_path() {
		let graph = diamond();
		let failed: HashMap<DrvPath, String> = [
			(drv("right"), "boom".to_owned()),
			(drv("base"), "bang".to_owned()),
		]
		.into_iter()
		.collect();
		let report = failure_report(&graph, &failed);
		assert!(report.starts_with("2 derivation(s) failed:"), "{report}");
		let base = report.find("base (").expect("base listed");
		let right = report.find("right (").expect("right listed");
		assert!(base < right, "{report}");
		assert!(
			report.contains("bang") && report.contains("boom"),
			"{report}"
		);
	}

	#[test]
	fn unbuildable_systems_are_deduplicated() {
		let mut graph = diamond();
		graph.nodes.get_mut(&drv("left")).unwrap().system = "aarch64-linux".to_owned();
		graph.nodes.get_mut(&drv("right")).unwrap().system = "aarch64-linux".to_owned();
		let builds = builds(&["top", "left", "right", "base"]);
		let unbuildable =
			unbuildable_systems(&graph, &builds, |node| node.system == "x86_64-linux");
		assert_eq!(unbuildable, vec!["aarch64-linux"]);
	}

	#[test]
	fn advance_stops_at_available_outputs_and_accumulates_wanted_names() {
		let graph = diamond();
		let mut wanted: HashMap<DrvPath, HashSet<String>> = HashMap::new();
		wanted.insert(drv("top"), ["out".to_owned()].into_iter().collect());
		let frontier = vec![(drv("top"), vec!["out".to_owned()], vec![out("top")])];
		let level = advance(&graph, &mut wanted, frontier, |_| false).expect("advance");
		assert_eq!(level.builds.len(), 1);
		assert_eq!(level.next, vec![drv("left"), drv("right")]);
		assert!(wanted.contains_key(&drv("left")));

		let frontier = vec![
			(drv("left"), vec!["out".to_owned()], vec![out("left")]),
			(drv("right"), vec!["out".to_owned()], vec![out("right")]),
		];
		let level =
			advance(&graph, &mut wanted, frontier, |path| *path == out("left")).expect("advance");
		assert_eq!(
			level.builds.len(),
			1,
			"left is available, only right is planned"
		);
		assert_eq!(level.next, vec![drv("base")]);

		let frontier = vec![(drv("base"), vec!["out".to_owned()], vec![out("base")])];
		let level = advance(&graph, &mut wanted, frontier, |_| false).expect("advance");
		assert!(level.next.is_empty());
	}
}
