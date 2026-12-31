use std::env::{current_exe, var_os};
use std::fs::{Permissions, create_dir, read_dir, set_permissions, write};
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::Command;

use camino::Utf8Path;
use nix_eval::{configure_default_store, eval_store, init_libraries};
use tempfile::TempDir;

const ALONE: &str = "NIX_EVAL_TEST_ALONE";

pub struct OwnStore {
	dir: TempDir,
}

impl OwnStore {
	pub fn open() -> Self {
		let own = Self {
			dir: tempfile::tempdir().expect("tempdir"),
		};
		let root = Utf8Path::from_path(own.dir.path()).expect("utf-8");
		for sub in ["store", "state", "log"] {
			create_dir(root.join(sub)).expect("create dir");
		}
		configure_default_store(&format!(
			"local?store={root}/store&state={root}/state&log={root}/log"
		))
		.expect("a test has one store");
		init_libraries();
		eval_store()
			.parse_path(&root.join("store/00000000000000000000000000000000-own"))
			.expect("this test would write to a store that is not its own");
		own
	}

	#[allow(dead_code)]
	pub fn dir(&self) -> PathBuf {
		self.dir.path().join("store")
	}
}

impl Drop for OwnStore {
	fn drop(&mut self) {
		make_writable(self.dir.path());
	}
}

fn make_writable(dir: &Path) {
	let _ = set_permissions(dir, Permissions::from_mode(0o700));
	for entry in read_dir(dir).into_iter().flatten().flatten() {
		if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
			make_writable(&entry.path());
		}
	}
}

#[allow(dead_code)]
fn no_core_dumps() {
	let none = libc::rlimit {
		rlim_cur: 0,
		rlim_max: 0,
	};
	assert_eq!(unsafe { libc::setrlimit(libc::RLIMIT_CORE, &none) }, 0);
}

#[allow(dead_code)]
pub fn alone(test: &str) -> Option<OwnStore> {
	if let Some(ran) = var_os(ALONE) {
		no_core_dumps();
		write(ran, "").expect("write marker");
		return Some(OwnStore::open());
	}
	let dir = tempfile::tempdir().expect("tempdir");
	let ran = dir.path().join("ran");
	let status = Command::new(current_exe().expect("the test binary"))
		.args(["--exact", test, "--nocapture"])
		.env(ALONE, &ran)
		.status()
		.expect("the test binary runs");
	assert!(status.success(), "failed in a process of its own: {status}");
	assert!(ran.exists(), "there is no test named {test}");
	None
}
