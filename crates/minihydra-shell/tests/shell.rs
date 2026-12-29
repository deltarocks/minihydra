use std::collections::HashMap;
use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::thread::sleep;
use std::time::{Duration, Instant};

use tempfile::TempDir;

struct Session {
	dir: TempDir,
	daemon: Child,
	env: HashMap<String, String>,
}

fn command(dir: &Path) -> Command {
	let mut command = Command::new(env!("CARGO_BIN_EXE_minihydra-shell"));
	command
		.current_dir(dir.join("project"))
		.env("XDG_RUNTIME_DIR", dir)
		.env("XDG_STATE_HOME", dir.join("state"))
		.env_remove("MINIHYDRA_SHELL");
	command
}

fn bash() -> PathBuf {
	let path = std::env::var_os("PATH").expect("PATH is set");
	std::env::split_paths(&path)
		.map(|dir| dir.join("bash"))
		.find_map(|path| path.canonicalize().ok())
		.expect("bash is on PATH")
}

impl Session {
	fn new() -> Self {
		let dir = tempfile::tempdir().expect("tempdir");
		fs::create_dir(dir.path().join("project")).expect("create project");
		let daemon = Self::daemon(dir.path());
		Self {
			dir,
			daemon,
			env: HashMap::new(),
		}
	}

	fn daemon(dir: &Path) -> Child {
		let socket = dir.join("minihydra-shell.sock");
		let _ = fs::remove_file(&socket);
		let child = command(dir).arg("daemon").spawn().expect("spawn daemon");
		wait(|| socket.exists());
		child
	}

	fn restart(&mut self) {
		self.stop();
		self.daemon = Self::daemon(self.dir.path());
	}

	fn stop(&mut self) {
		self.daemon.kill().expect("kill daemon");
		self.daemon.wait().expect("reap daemon");
	}

	fn write(&self, name: &str, body: &str) {
		fs::write(self.dir.path().join("project").join(name), body).expect("write file");
	}

	fn flake(&self, attrs: &str) {
		let bash = bash();
		let store = bash.ancestors().nth(2).expect("bash is in a store path");
		self.write(
			"flake.nix",
			&format!(
				r#"{{
					outputs = _: {{
						devShells.x86_64-linux.default = derivation {{
							name = "shell";
							system = "x86_64-linux";
							outputs = [ "out" ];
							builder = builtins.appendContext "{}" {{
								"{}" = {{ path = true; }};
							}};
							{attrs}
						}};
					}};
				}}"#,
				bash.display(),
				store.display(),
			),
		);
	}

	fn allow(&self, flags: &[&str], answer: &str) -> Output {
		let mut child = command(self.dir.path())
			.arg("allow")
			.args(flags)
			.stdin(Stdio::piped())
			.stdout(Stdio::piped())
			.stderr(Stdio::piped())
			.spawn()
			.expect("spawn allow");
		let _ = writeln!(child.stdin.take().expect("stdin"), "{answer}");
		child.wait_with_output().expect("allow runs")
	}

	fn prompt(&mut self) -> String {
		let out = command(self.dir.path())
			.args(["export", "fish"])
			.envs(&self.env)
			.output()
			.expect("export runs");
		assert!(out.status.success());
		for line in text(&out.stdout).split_terminator(";\n") {
			if let Some(name) = line.strip_prefix("set -e ") {
				self.env.remove(name);
			} else {
				let (name, value) = line
					.strip_prefix("set -gx ")
					.and_then(|line| line.split_once(' '))
					.expect("a fish assignment");
				let value = value.trim_matches('\'');
				let value = value.replace(r"\'", "'").replace(r"\\", r"\");
				self.env.insert(name.to_owned(), value);
			}
		}
		text(&out.stderr)
	}

	fn prompt_until(&mut self, expected: &str) {
		let mut seen = String::new();
		let start = Instant::now();
		while !seen.contains(expected) {
			assert!(
				start.elapsed() < Duration::from_secs(60),
				"no {expected:?} in {seen}"
			);
			sleep(Duration::from_millis(50));
			seen.push_str(&self.prompt());
		}
	}

	fn value(&self) -> Option<&str> {
		self.env.get("VALUE").map(String::as_str)
	}
}

impl Drop for Session {
	fn drop(&mut self) {
		let _ = self.daemon.kill();
		let _ = self.daemon.wait();
	}
}

fn text(bytes: &[u8]) -> String {
	String::from_utf8_lossy(bytes).into_owned()
}

fn wait(mut done: impl FnMut() -> bool) {
	let start = Instant::now();
	while !done() {
		assert!(start.elapsed() < Duration::from_secs(30), "timed out");
		sleep(Duration::from_millis(20));
	}
}

#[test]
fn review_load_change_and_revoke() {
	let mut session = Session::new();
	session.write("value.nix", r#""one""#);
	session.flake(r#"VALUE = import ./value.nix; shellHook = "export HOOKED=$VALUE-hook";"#);

	assert!(session.prompt().contains("not approved"));
	assert_eq!(session.value(), None);
	assert_eq!(session.prompt(), "");

	let refused = session.allow(&[], "n");
	assert!(!refused.status.success());
	session.prompt();
	assert_eq!(session.value(), None);

	let allowed = session.allow(&[], "y");
	assert!(allowed.status.success(), "{}", text(&allowed.stderr));
	assert!(text(&allowed.stdout).contains("export HOOKED=$VALUE-hook"));
	assert!(session.prompt().contains("shell loaded"));
	assert_eq!(session.value(), Some("one"), "{:?}", session.env);
	assert_eq!(session.env["HOOKED"], "one-hook");

	session.write("value.nix", r#""two""#);
	session.prompt_until("the shell changed (value.nix)");
	assert_eq!(session.value(), Some("one"));
	let allowed = session.allow(&[], "y");
	assert!(text(&allowed.stdout).contains("Changed since the last approval:\n  value.nix"));
	session.prompt();
	assert_eq!(session.value(), Some("two"));

	session.write("value.nix", r#""one""#);
	session.prompt_until("shell loaded");
	assert_eq!(session.value(), Some("one"));

	session.write("value.nix", "{");
	session.prompt_until("does not evaluate");
	assert_eq!(session.value(), Some("one"));
	session.write("value.nix", r#""two""#);
	session.prompt_until("shell loaded");
	assert_eq!(session.value(), Some("two"));

	session.stop();
	assert!(session.prompt().contains("daemon is not running"));
	assert_eq!(session.value(), Some("two"));
	session.write("value.nix", r#""three""#);
	session.restart();
	session.prompt_until("the shell changed (value.nix)");

	let revoked = command(session.dir.path())
		.arg("revoke")
		.status()
		.expect("revoke runs");
	assert!(revoked.success());
	assert!(session.prompt().contains("shell unloaded"));
	assert_eq!(session.value(), None);
}

#[test]
fn impure_shell_is_not_evaluated_unattended() {
	let mut session = Session::new();
	session.flake(r#"VALUE = if builtins.getEnv "HOME" == "" then "pure" else "impure";"#);
	assert!(session.allow(&[], "y").status.success());
	session.prompt();
	assert_eq!(session.value(), Some("pure"));

	assert!(session.allow(&["--impure"], "y").status.success());
	session.prompt();
	assert_eq!(session.value(), Some("impure"));

	session.restart();
	session.prompt();
	sleep(Duration::from_millis(500));
	session.prompt();
	assert_eq!(session.value(), Some("impure"));

	session.flake(r#"VALUE = "changed";"#);
	session.prompt_until("flake.nix changed, run minihydra-shell allow --impure");
	assert_eq!(session.value(), Some("impure"));
}

#[test]
fn import_from_derivation_asks_first() {
	let session = Session::new();
	session.flake(
		r#"VALUE = import (derivation {
			name = "ifd";
			system = "x86_64-linux";
			builder = "/bin/sh";
			args = [ "-c" "echo '\"built\"' > $out" ];
		});"#,
	);
	let refused = session.allow(&[], "y");
	assert!(!refused.status.success());
	assert!(text(&refused.stderr).contains("--ifd"));
}
