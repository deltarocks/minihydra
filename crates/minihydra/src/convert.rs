use std::collections::BTreeMap;

use nix_daemon::{BasicDerivation, DerivationOutput};
use nix_drv::{DrvNode, DrvOutput};
use nix_store_path::StorePath;

fn output(out: &DrvOutput) -> DerivationOutput {
	match out {
		DrvOutput::InputAddressed { path } => {
			DerivationOutput::InputAddressed { path: path.clone() }
		}
		DrvOutput::CaFixed {
			path,
			method_algo,
			hash,
		} => DerivationOutput::CaFixed {
			path: path.clone(),
			method_algo: method_algo.clone(),
			hash: hash.clone(),
		},
		DrvOutput::CaFloating { method_algo } => DerivationOutput::CaFloating {
			method_algo: method_algo.clone(),
		},
		DrvOutput::Impure { method_algo } => DerivationOutput::Impure {
			method_algo: method_algo.clone(),
		},
		DrvOutput::Deferred => DerivationOutput::Deferred,
	}
}

/// Builds the derivation we hand to `BuildDerivation`. Following nix's own `build-remote`, the
/// outputs of `inputDrvs` are folded into `inputSrcs` because a `BasicDerivation` has nowhere else
/// to carry them - but only when there were `inputDrvs` to begin with, since rewriting `inputSrcs`
/// of a derivation that had none would change the output ids of content addressed derivations.
pub fn to_basic(node: &DrvNode, flattened_inputs: &[StorePath]) -> BasicDerivation {
	let outputs = node
		.outputs
		.iter()
		.map(|(name, out)| (name.clone(), output(out)))
		.collect();

	let input_srcs = if node.input_drvs.is_empty() {
		node.input_srcs.clone()
	} else {
		flattened_inputs.to_vec()
	};

	BasicDerivation {
		outputs,
		input_srcs,
		platform: node.system.clone(),
		builder: node.builder.clone(),
		args: node.args.clone(),
		env: node
			.env
			.iter()
			.map(|(key, value)| (key.clone(), value.clone()))
			.collect::<BTreeMap<_, _>>(),
	}
}

#[cfg(test)]
mod tests {
	use nix_drv::STRUCTURED_ATTRS_KEY;

	use super::*;
	use crate::testing::{drv, out, src};

	#[test]
	fn wire_fields_pass_through_untouched() {
		let json = r#"{"b":1,  "a":2}"#;
		let text = format!(
			r#"Derive([("out","{out}","r:sha256","0d5f60154382fee10b114a1c34e785d8b1f492073ae2d3a6f7b147687b366aa0")],[],["{src}"],"x86_64-linux","/bin/sh",[],[("{STRUCTURED_ATTRS_KEY}","{json}")])"#,
			out = out("fod"),
			src = src("builder.sh"),
			json = json.replace('"', "\\\""),
		);
		let node = DrvNode::parse(&drv("fod"), &text).expect("parses");

		let basic = to_basic(&node, &[]);

		assert_eq!(
			basic.env[STRUCTURED_ATTRS_KEY], json,
			"re-encoding would change the hash"
		);
		assert_eq!(basic.input_srcs, vec![src("builder.sh")]);
		let DerivationOutput::CaFixed {
			path,
			method_algo,
			hash,
		} = &basic.outputs["out"]
		else {
			panic!("{:?}", basic.outputs["out"]);
		};
		assert_eq!(path, &out("fod"));
		assert_eq!(method_algo, "r:sha256");
		assert_eq!(
			hash,
			"0d5f60154382fee10b114a1c34e785d8b1f492073ae2d3a6f7b147687b366aa0"
		);
	}
}
