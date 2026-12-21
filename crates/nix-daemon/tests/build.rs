use std::collections::BTreeMap;
use std::path::Path;
use std::process::Command;

use nix_daemon::{
	BasicDerivation, BuildMode, BuildStatus, DerivationOutput, StoreWriteFactory, UnixDaemon,
};
use nix_store_path::{DrvPath, StorePath};

const SOCKET: &str = "/nix/var/nix/daemon-socket/socket";

const EXPR: &str = r#"
derivation {
  name = "minihydra-wire-test";
  system = builtins.currentSystem;
  builder = "/bin/sh";
  args = [ "-c" "echo minihydra > $out" ];
}
"#;

/// Same build, but asking for a uid range, which is what makes nix run it inside a cgroup and
/// therefore what makes it able to report CPU times at all.
const CGROUP_EXPR: &str = r#"
derivation {
  name = "minihydra-cgroup-test";
  system = builtins.currentSystem;
  builder = "/bin/sh";
  args = [ "-c" "i=0; while [ $i -lt 300000 ]; do i=$((i+1)); done; echo minihydra > $out" ];
  requiredSystemFeatures = [ "uid-range" ];
}
"#;

fn nix(args: &[&str]) -> Option<String> {
	let out = Command::new("nix").args(args).output().ok()?;
	if !out.status.success() {
		eprintln!(
			"nix {args:?} failed: {}",
			String::from_utf8_lossy(&out.stderr)
		);
		return None;
	}
	Some(String::from_utf8_lossy(&out.stdout).trim().to_owned())
}

/// Instantiates a derivation with the real nix and rebuilds it through `BuildDerivation`, which is
/// the only way to be sure the wire format we hand the daemon is the one it expects.
async fn build_expr(expr: &str) -> Option<(StorePath, nix_daemon::BuildResult)> {
	if !Path::new(SOCKET).exists() {
		eprintln!("skipping: {SOCKET} is not present");
		return None;
	}
	let Some(drv_path) = nix(&[
		"--extra-experimental-features",
		"nix-command",
		"eval",
		"--impure",
		"--raw",
		"--expr",
		&format!("({expr}).drvPath"),
	]) else {
		eprintln!("skipping: could not instantiate the test derivation");
		return None;
	};

	let Some(shown) = nix(&[
		"--extra-experimental-features",
		"nix-command",
		"derivation",
		"show",
		&drv_path,
	]) else {
		eprintln!("skipping: could not read the test derivation");
		return None;
	};
	let shown: serde_json::Value = serde_json::from_str(&shown).expect("derivation json");
	let drv_path = DrvPath::parse(&drv_path).expect("nix returned a derivation path");
	// Recent nix nests everything under `derivations` keyed by base name, and renders output paths
	// as base names too.
	let base = drv_path.base_name().to_string();
	let json = shown
		.get("derivations")
		.and_then(|drvs| drvs.get(&base))
		.or_else(|| shown.get(drv_path.to_string()))
		.expect("the derivation we just instantiated");

	let out_path = json["outputs"]["out"]["path"]
		.as_str()
		.expect("an input addressed out path");
	let out_path = if out_path.starts_with('/') {
		StorePath::parse(out_path)
	} else {
		StorePath::from_base_name(drv_path.store().clone(), out_path)
	}
	.expect("an output store path");
	assert_eq!(out_path.store(), drv_path.store());

	let mut env = BTreeMap::new();
	for (key, value) in json["env"].as_object().expect("env is an object") {
		env.insert(key.clone(), value.as_str().unwrap_or_default().to_owned());
	}
	let mut outputs = BTreeMap::new();
	outputs.insert(
		"out".to_owned(),
		DerivationOutput::InputAddressed {
			path: out_path.clone(),
		},
	);

	let drv = BasicDerivation {
		outputs,
		input_srcs: Vec::new(),
		platform: json["system"].as_str().expect("a system").to_owned(),
		builder: json["builder"].as_str().expect("a builder").to_owned(),
		args: json["args"]
			.as_array()
			.expect("args")
			.iter()
			.map(|arg| arg.as_str().unwrap_or_default().to_owned())
			.collect(),
		env,
	};

	let mut client = StoreWriteFactory::open(&UnixDaemon::system())
		.await
		.expect("connecting to the local daemon");

	let result = client
		.build_derivation(&drv_path, &drv, BuildMode::Normal)
		.await
		.expect("the daemon should accept our derivation");

	assert!(
		result.status.is_success(),
		"build failed ({:?}): {}",
		result.status,
		result.error_msg
	);
	assert!(matches!(
		result.status,
		BuildStatus::Built | BuildStatus::AlreadyValid | BuildStatus::Substituted
	));

	let valid = client
		.query_valid_paths(std::slice::from_ref(&out_path), false)
		.await
		.expect("querying the built path");
	assert_eq!(valid, vec![out_path.clone()]);

	eprintln!(
		"built {out_path} status={:?} cpu_user={:?} cpu_system={:?}",
		result.status, result.cpu_user, result.cpu_system
	);

	client
		.add_temp_roots(std::slice::from_ref(&out_path))
		.await
		.expect("rooting the result");

	Some((out_path, result))
}

#[tokio::test]
async fn build_derivation_against_the_real_daemon() {
	build_expr(EXPR).await;
}

/// CPU accounting only exists when the build ran inside a cgroup, so this asks for a uid range to
/// get one. Reported rather than asserted: not every machine has `use-cgroups` turned on.
#[tokio::test]
async fn cgroup_builds_report_cpu_time() {
	let Some((_, result)) = build_expr(CGROUP_EXPR).await else {
		return;
	};
	match (result.cpu_user, result.cpu_system) {
		(Some(user), Some(system)) => {
			eprintln!("cgroup build reported user={user:?} system={system:?}")
		}
		_ => eprintln!(
			"this daemon reported no cpu time; `use-cgroups` and `auto-allocate-uids` must be on"
		),
	}
}
