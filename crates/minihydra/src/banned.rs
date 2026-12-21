use std::collections::{HashMap, VecDeque};

use anyhow::{Context as _, Result, bail};
use nix_drv::DrvGraph;
use nix_store_path::DrvPath;
use regex::Regex;

fn chains_to_root(graph: &DrvGraph) -> HashMap<&DrvPath, &DrvPath> {
	let mut parent: HashMap<&DrvPath, &DrvPath> = HashMap::new();
	let mut queue = VecDeque::new();
	queue.push_back(&graph.root);
	while let Some(at) = queue.pop_front() {
		let Some(node) = graph.nodes.get(at) else {
			continue;
		};
		for dep in node.input_drvs.keys() {
			if *dep != graph.root && !parent.contains_key(dep) {
				parent.insert(dep, at);
				queue.push_back(dep);
			}
		}
	}
	parent
}

pub fn check_banned(graph: &DrvGraph, patterns: &[String]) -> Result<()> {
	if patterns.is_empty() {
		return Ok(());
	}
	let compiled: Vec<(&String, Regex)> = patterns
		.iter()
		.map(|pattern| {
			Regex::new(pattern)
				.map(|regex| (pattern, regex))
				.with_context(|| format!("compiling bannedPackages regex {pattern:?}"))
		})
		.collect::<Result<_>>()?;

	let mut hits: Vec<(&DrvPath, &str, &String)> = Vec::new();
	for (path, node) in &graph.nodes {
		if *path == graph.root {
			continue;
		}
		if let Some((pattern, _)) = compiled
			.iter()
			.find(|(_, regex)| regex.is_match(&node.name))
		{
			hits.push((path, node.name.as_str(), pattern));
		}
	}
	if hits.is_empty() {
		return Ok(());
	}
	hits.sort_unstable();

	let parent = chains_to_root(graph);
	let mut report = format!(
		"{} banned package(s) in the build closure of {}:",
		hits.len(),
		graph.root
	);
	for (path, name, pattern) in hits {
		report.push_str(&format!("\n\n  {name} (matched by {pattern:?}):"));
		let mut chain = vec![path];
		while let Some(up) = parent.get(chain.last().expect("chain is never empty")) {
			chain.push(up);
		}
		chain.reverse();
		for (depth, link) in chain.iter().enumerate() {
			report.push_str(&format!("\n  {}{link}", "  ".repeat(depth)));
		}
	}
	bail!(report);
}

#[cfg(test)]
mod tests {
	use std::collections::HashMap;

	use nix_drv::{DrvGraph, DrvNode};

	use super::check_banned;
	use crate::testing::drv;

	fn node(name: &str, inputs: &[&str]) -> DrvNode {
		DrvNode {
			name: name.to_owned(),
			system: "x86_64-linux".to_owned(),
			builder: "/bin/sh".to_owned(),
			args: Vec::new(),
			env: HashMap::new(),
			structured_attrs: None,
			required_system_features: Vec::new(),
			input_drvs: inputs
				.iter()
				.map(|dep| (drv(dep), vec!["out".to_owned()]))
				.collect(),
			input_srcs: Vec::new(),
			outputs: HashMap::new(),
		}
	}

	fn graph() -> DrvGraph {
		DrvGraph {
			root: drv("toplevel"),
			nodes: [
				(drv("toplevel"), node("toplevel", &["system-path"])),
				(drv("system-path"), node("system-path", &["tshark"])),
				(drv("tshark"), node("tshark-4.6.7", &["spandsp"])),
				(drv("spandsp"), node("spandsp-3.0.0", &["libsndfile"])),
				(drv("libsndfile"), node("libsndfile-1.2.2", &[])),
			]
			.into_iter()
			.collect(),
		}
	}

	#[test]
	fn clean_graph_passes() {
		check_banned(&graph(), &["^gtk4-".to_owned()]).expect("nothing matches");
	}

	#[test]
	fn hit_reports_the_chain() {
		let e = check_banned(&graph(), &["^libsndfile-".to_owned()]).expect_err("must match");
		let text = format!("{e:#}");
		assert!(text.contains("libsndfile-1.2.2"), "{text}");
		let spandsp = text.find("spandsp").expect("chain shows the puller");
		let sndfile = text
			.rfind("libsndfile")
			.expect("chain ends at the offender");
		assert!(spandsp < sndfile, "{text}");
	}

	#[test]
	fn bad_regex_is_an_error() {
		let e = check_banned(&graph(), &["(".to_owned()]).expect_err("must not compile");
		assert!(format!("{e:#}").contains("compiling"), "{e:#}");
	}
}
