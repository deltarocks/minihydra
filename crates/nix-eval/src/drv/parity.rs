use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Context as _, Result, bail};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use nix_drv::{DrvGraph, DrvNode, DrvOutput, STRUCTURED_ATTRS_KEY};
use nix_store_path::{DrvPath, StorePath};

use super::{Derivation, DrvParsed, DrvParsedOutput};
use crate::{
	GC_thread_is_registered, ThreadRegisterGuard, Value, common, eval_store, init_libraries,
};

fn store_path(drv_path: &DrvPath, path: &str) -> Result<StorePath> {
	Ok(if path.starts_with('/') {
		StorePath::parse(path)?
	} else {
		StorePath::from_base_name(drv_path.store().clone(), path)?
	})
}

fn method_prefix(method: &str) -> Result<&'static str> {
	Ok(match method {
		"flat" => "",
		"nar" => "r:",
		"text" => "text:",
		"git" => "git:",
		other => bail!("unknown content addressing method {other}"),
	})
}

fn from_sri(sri: &str) -> Result<(String, String)> {
	let (algo, encoded) = sri.split_once('-').context("not an SRI hash")?;
	Ok((algo.to_owned(), hex::encode(BASE64.decode(encoded)?)))
}

fn expected_output(drv_path: &DrvPath, name: &str, old: &DrvParsedOutput) -> Result<DrvOutput> {
	Ok(match old {
		DrvParsedOutput {
			path: Some(path), ..
		} => DrvOutput::InputAddressed {
			path: store_path(drv_path, path)?,
		},
		DrvParsedOutput {
			method: Some(method),
			hash: Some(sri),
			..
		} => {
			let (algo, hash) = from_sri(sri).with_context(|| format!("output {name}"))?;
			DrvOutput::CaFixed {
				path: StorePath::parse("/nix/store/00000000000000000000000000000000-unchecked")?,
				method_algo: format!("{}{algo}", method_prefix(method)?),
				hash,
			}
		}
		DrvParsedOutput {
			method: Some(method),
			hash_algo: Some(algo),
			impure,
			..
		} => {
			let method_algo = format!("{}{algo}", method_prefix(method)?);
			if *impure {
				DrvOutput::Impure { method_algo }
			} else {
				DrvOutput::CaFloating { method_algo }
			}
		}
		_ => DrvOutput::Deferred,
	})
}

fn same_output(new: &DrvOutput, expected: &DrvOutput) -> bool {
	match (new, expected) {
		(
			DrvOutput::CaFixed {
				method_algo: a,
				hash: x,
				..
			},
			DrvOutput::CaFixed {
				method_algo: b,
				hash: y,
				..
			},
		) => a == b && x == y,
		(new, expected) => new == expected,
	}
}

fn check(drv_path: &DrvPath, node: &DrvNode, old: &DrvParsed) -> Result<()> {
	let mut env = node.env.clone();
	env.remove(STRUCTURED_ATTRS_KEY);
	let old_env: BTreeMap<_, _> = old.env.iter().collect();
	let new_env: BTreeMap<_, _> = env.iter().collect();
	if new_env != old_env {
		bail!("env differs:\n  new {new_env:?}\n  old {old_env:?}");
	}
	if node.structured_attrs != old.structured_attrs {
		bail!("structured attrs differ");
	}
	if (&node.system, &node.builder, &node.args) != (&old.system, &old.builder, &old.args) {
		bail!("system, builder or args differ");
	}
	let srcs: BTreeSet<StorePath> = node.input_srcs.iter().cloned().collect();
	let old_srcs = old
		.inputs
		.srcs
		.iter()
		.map(|path| store_path(drv_path, path))
		.collect::<Result<BTreeSet<_>>>()?;
	if srcs != old_srcs {
		bail!("input sources differ");
	}
	let drvs: BTreeMap<String, BTreeSet<String>> = node
		.input_drvs
		.iter()
		.map(|(path, outputs)| (path.to_string(), outputs.iter().cloned().collect()))
		.collect();
	let old_drvs = old
		.inputs
		.drvs
		.iter()
		.map(|(path, entry)| {
			Ok((
				store_path(drv_path, path)?.to_string(),
				entry.outputs.iter().cloned().collect(),
			))
		})
		.collect::<Result<BTreeMap<_, _>>>()?;
	if drvs != old_drvs {
		bail!("input derivations differ:\n  new {drvs:?}\n  old {old_drvs:?}");
	}
	if node.outputs.len() != old.outputs.len() {
		bail!("output sets differ");
	}
	for (name, old_output) in &old.outputs {
		let new = node
			.outputs
			.get(name)
			.with_context(|| format!("output {name} is missing"))?;
		let expected = expected_output(drv_path, name, old_output)?;
		if !same_output(new, &expected) {
			bail!("output {name} differs: new {new:?}, old {old_output:?}");
		}
	}
	Ok(())
}

fn compare(roots: &[DrvPath]) -> Result<usize> {
	let graph = DrvGraph::resolve_many(roots)?;
	let store = eval_store();
	for (path, node) in &graph.nodes {
		let old = Derivation::from_path(&store, path)?.parsed()?;
		check(path, node, &old).with_context(|| format!("{path}"))?;
	}
	Ok(graph.nodes.len())
}

const SYNTHETIC: &str = r#"
let
  mk = attrs: derivation ({
    system = "x86_64-linux";
    builder = "/bin/sh";
    args = [ "-c" "echo \"quoted\"\n\ttabbed\\slash" ];
  } // attrs);
  fod = mk {
    name = "fod";
    outputHashMode = "recursive";
    outputHashAlgo = "sha256";
    outputHash = "0d5f60154382fee10b114a1c34e785d8b1f492073ae2d3a6f7b147687b366aa0";
  };
  flat = mk {
    name = "flat";
    outputHash = "sha256-b4afnqKCO9oWXgYHb9DeQ2berSwOjS27rSd9TxXDc/U=";
  };
  multi = mk {
    name = "multi";
    outputs = [ "out" "dev" "lib" ];
    weird = "line\nbreak \"and\" \\ back";
  };
  top = mk {
    name = "top";
    __structuredAttrs = true;
    requiredSystemFeatures = [ "kvm" ];
    deps = [ fod flat multi.dev multi.lib ];
    nested = { list = [ 1 2.5 true null "s" ]; };
    src = builtins.toFile "builder.sh" "echo hi";
  };
in
top.drvPath
"#;

#[test_log::test]
fn synthetic_closure_matches_the_c_api() -> Result<()> {
	let Some(_store) = common::alone("drv::parity::synthetic_closure_matches_the_c_api") else {
		return Ok(());
	};
	let _guard = (unsafe { GC_thread_is_registered() } == 0).then(ThreadRegisterGuard::new);
	let drv_path = DrvPath::parse(&Value::eval(SYNTHETIC)?.to_string()?)?;
	let checked = compare(&[drv_path])?;
	assert_eq!(checked, 4);
	Ok(())
}

#[test_log::test]
#[ignore = "set NIX_DRV_PARITY to space separated drv paths"]
fn real_closures_match_the_c_api() -> Result<()> {
	init_libraries();
	let _guard = (unsafe { GC_thread_is_registered() } == 0).then(ThreadRegisterGuard::new);
	let roots = std::env::var("NIX_DRV_PARITY")
		.context("NIX_DRV_PARITY is not set")?
		.split_whitespace()
		.map(DrvPath::parse)
		.collect::<Result<Vec<_>, _>>()?;
	let checked = compare(&roots)?;
	eprintln!("{checked} derivations match");
	Ok(())
}
