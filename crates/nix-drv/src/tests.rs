use std::collections::HashMap;

use nix_store_path::{DrvPath, StorePath};

use crate::{DrvGraph, DrvNode, DrvOutput, DrvSource, STRUCTURED_ATTRS_KEY};

fn drv(name: &str) -> DrvPath {
	DrvPath::parse(&format!(
		"/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-{name}.drv"
	))
	.expect("fixture path")
}

fn out(name: &str) -> StorePath {
	StorePath::parse(&format!(
		"/nix/store/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-{name}"
	))
	.expect("fixture path")
}

fn src(name: &str) -> StorePath {
	StorePath::parse(&format!(
		"/nix/store/cccccccccccccccccccccccccccccccc-{name}"
	))
	.expect("fixture path")
}

#[test]
fn input_addressed() {
	let text = format!(
		r#"Derive([("dev","{dev}","",""),("out","{out}","","")],[("{dep}",["lib","out"])],["{src}"],"x86_64-linux","/bin/sh",["-c","echo \"hi\"\\n"],[("name","hello"),("multi","a\nb\tc\\d"),("requiredSystemFeatures","kvm big-parallel")])"#,
		dev = out("hello-dev"),
		out = out("hello"),
		dep = drv("dep"),
		src = src("builder.sh"),
	);
	let node = DrvNode::parse(&drv("hello"), &text).expect("parses");
	assert_eq!(node.name, "hello");
	assert_eq!(node.system, "x86_64-linux");
	assert_eq!(node.builder, "/bin/sh");
	assert_eq!(node.args, ["-c", "echo \"hi\"\\n"]);
	assert_eq!(node.env["multi"], "a\nb\tc\\d");
	assert_eq!(node.required_system_features, ["kvm", "big-parallel"]);
	assert_eq!(
		node.input_drvs,
		HashMap::from([(drv("dep"), vec!["lib".to_owned(), "out".to_owned()])])
	);
	assert_eq!(node.input_srcs, [src("builder.sh")]);
	assert_eq!(node.output_path("out"), Some(&out("hello")));
	assert_eq!(node.output_path("dev"), Some(&out("hello-dev")));
	assert!(node.structured_attrs.is_none());
}

#[test]
fn fixed_output_keeps_its_path_and_wire_hash() {
	let text = format!(
		r#"Derive([("out","{out}","r:sha256","0d5f60154382fee10b114a1c34e785d8b1f492073ae2d3a6f7b147687b366aa0")],[],[],"builtin","builtin:fetchurl",[],[])"#,
		out = out("src.tar.gz"),
	);
	let node = DrvNode::parse(&drv("src.tar.gz"), &text).expect("parses");
	assert_eq!(
		node.outputs["out"],
		DrvOutput::CaFixed {
			path: out("src.tar.gz"),
			method_algo: "r:sha256".to_owned(),
			hash: "0d5f60154382fee10b114a1c34e785d8b1f492073ae2d3a6f7b147687b366aa0".to_owned(),
		}
	);
	assert_eq!(node.output_path("out"), Some(&out("src.tar.gz")));
}

#[test]
fn pathless_outputs() {
	let text = r#"Derive([("a","","r:sha256",""),("b","","r:sha256","impure"),("c","","","")],[],[],"x86_64-linux","/bin/sh",[],[])"#;
	let node = DrvNode::parse(&drv("ca"), text).expect("parses");
	assert_eq!(
		node.outputs["a"],
		DrvOutput::CaFloating {
			method_algo: "r:sha256".to_owned()
		}
	);
	assert_eq!(
		node.outputs["b"],
		DrvOutput::Impure {
			method_algo: "r:sha256".to_owned()
		}
	);
	assert_eq!(node.outputs["c"], DrvOutput::Deferred);
	assert!(node.outputs.values().all(|output| output.path().is_none()));
}

#[test]
fn structured_attrs_stay_verbatim_in_env() {
	let json = r#"{"requiredSystemFeatures":["kvm"],"outputChecks":{}}"#;
	let escaped = json.replace('"', "\\\"");
	let text = format!(
		r#"Derive([("out","{out}","","")],[],[],"x86_64-linux","/bin/sh",[],[("{STRUCTURED_ATTRS_KEY}","{escaped}"),("out","{out}")])"#,
		out = out("sa"),
	);
	let node = DrvNode::parse(&drv("sa"), &text).expect("parses");
	assert_eq!(node.env[STRUCTURED_ATTRS_KEY], json);
	assert_eq!(
		node.structured_attrs,
		Some(serde_json::json!({ "requiredSystemFeatures": ["kvm"], "outputChecks": {} }))
	);
	assert_eq!(node.required_system_features, ["kvm"]);
}

#[test]
fn malformed_derivations_are_rejected() {
	let ok = format!(
		r#"Derive([("out","{out}","","")],[],[],"x86_64-linux","/bin/sh",[],[])"#,
		out = out("x")
	);
	assert!(DrvNode::parse(&drv("x"), &ok).is_ok());
	assert!(DrvNode::parse(&drv("x"), &format!("{ok} ")).is_err());
	assert!(DrvNode::parse(&drv("x"), &ok[..ok.len() - 1]).is_err());
	assert!(DrvNode::parse(&drv("x"), r#"DrvWithVersion("xp-dyn-drv",[])"#).is_err());
	assert!(
		DrvNode::parse(
			&drv("x"),
			r#"Derive([("out","/elsewhere/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-x","","")],[],[],"s","b",[],[])"#
		)
		.is_err()
	);
}

struct Fixtures(HashMap<DrvPath, String>);

impl DrvSource for Fixtures {
	fn read(&mut self, drv_path: &DrvPath) -> anyhow::Result<String> {
		self.0
			.get(drv_path)
			.cloned()
			.ok_or_else(|| anyhow::anyhow!("no fixture for {drv_path}"))
	}
}

fn simple(name: &str, deps: &[&str]) -> String {
	let deps: Vec<String> = deps
		.iter()
		.map(|dep| format!(r#"("{}",["out"])"#, drv(dep)))
		.collect();
	format!(
		r#"Derive([("out","{}","","")],[{}],[],"x86_64-linux","/bin/sh",[],[])"#,
		out(name),
		deps.join(",")
	)
}

#[test]
fn graph_covers_every_root_once() {
	let mut source = Fixtures(HashMap::from([
		(drv("a"), simple("a", &["shared"])),
		(drv("b"), simple("b", &["shared"])),
		(drv("shared"), simple("shared", &[])),
	]));
	let graph =
		DrvGraph::resolve_from(&mut source, &[drv("a"), drv("b"), drv("a")]).expect("resolves");
	assert_eq!(graph.root, drv("a"));
	assert_eq!(graph.nodes.len(), 3);
	assert_eq!(
		graph.wanted_outputs(&["out".to_owned()]).len(),
		2,
		"wanted outputs walk from the first root only"
	);
}
