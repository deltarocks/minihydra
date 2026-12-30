use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::Result;
use nix_eval::watch::{ReadKind, SourceKind, WatchLog, WatchSet};
use nix_eval::{
	FetchSettings, FlakeLockFlags, FlakeReference, FlakeReferenceParseFlags, FlakeSettings, nix_go,
};
use tempfile::TempDir;

mod common;

use ReadKind::{Contents, Existence, Listing, Tree};

type Evaluated = (WatchSet, Result<String>);
type SetMode = fn(&mut FlakeLockFlags) -> Result<()>;

struct Fixture {
	dir: TempDir,
}

impl Fixture {
	fn new(files: &[(&str, &str)]) -> Self {
		let fixture = Self {
			dir: tempfile::tempdir().expect("tempdir"),
		};
		for (path, body) in files {
			fixture.write(path, body);
		}
		fixture
	}

	fn root(&self) -> PathBuf {
		self.dir.path().canonicalize().expect("fixture exists")
	}

	fn write(&self, path: &str, body: &str) {
		let path = self.root().join(path);
		fs::create_dir_all(path.parent().expect("file has parent")).expect("create dir");
		fs::write(path, body).expect("write fixture");
	}

	fn shell(&self, env: &str) {
		self.write("flake.nix", &flake("", env));
	}

	fn reads(&self, set: &WatchSet) -> BTreeMap<String, ReadKind> {
		let root = self.root();
		set.reads
			.iter()
			.map(|(path, kind)| {
				let path = path.strip_prefix(&root).expect("read inside fixture");
				(path.to_str().expect("utf-8").to_owned(), *kind)
			})
			.collect()
	}
}

fn flake(inputs: &str, env: &str) -> String {
	format!(
		r#"{{
			{inputs}
			outputs = inputs: {{
				devShells.x86_64-linux.default = derivation {{
					name = "shell";
					system = "x86_64-linux";
					builder = "/bin/sh";
					env = {env};
				}};
			}};
		}}"#
	)
}

fn eval(url: &str) -> Evaluated {
	eval_with(url, FlakeLockFlags::set_mode_virtual)
}

fn eval_with(url: &str, set_mode: SetMode) -> Evaluated {
	let log = WatchLog::new();
	let result = (|| {
		let fetch = FetchSettings::new();
		let mut settings = FlakeSettings::new()?;
		let parse = FlakeReferenceParseFlags::new(&settings)?;
		let (mut flake, _) = FlakeReference::new(url, &settings, &parse, &fetch)?;
		let mut lock = FlakeLockFlags::new(&settings)?;
		set_mode(&mut lock)?;
		let attrs = flake
			.lock_watched(&settings, &lock, &log)?
			.get_attrs(&mut settings)?;
		nix_go!(attrs.devShells["x86_64-linux"].default.env).to_string()
	})();
	(log.snapshot(), result)
}

fn eval_path(root: &Path) -> Evaluated {
	eval(&format!("path:{}", root.display()))
}

fn expect(entries: &[(&str, ReadKind)]) -> BTreeMap<String, ReadKind> {
	entries
		.iter()
		.map(|(path, kind)| ((*path).to_owned(), *kind))
		.collect()
}

#[test]
fn file_read() -> Result<()> {
	let Some(_store) = common::alone("file_read") else {
		return Ok(());
	};
	let fixture = Fixture::new(&[("data/value", "one"), ("unused", "")]);
	fixture.shell("builtins.readFile ./data/value");
	let (set, value) = eval_path(&fixture.root());
	assert_eq!(value?, "one");
	assert_eq!(
		fixture.reads(&set),
		expect(&[
			("data/value", Contents),
			("flake.lock", Existence),
			("flake.nix", Contents),
		])
	);
	assert_eq!(
		set.sources,
		BTreeMap::from([(fixture.root(), SourceKind::Path)])
	);
	Ok(())
}

#[test]
fn import() -> Result<()> {
	let Some(_store) = common::alone("import") else {
		return Ok(());
	};
	let fixture = Fixture::new(&[
		("dir/default.nix", "import ../other.nix"),
		("other.nix", r#""imported""#),
	]);
	fixture.shell("import ./dir");
	let (set, value) = eval_path(&fixture.root());
	assert_eq!(value?, "imported");
	assert_eq!(
		fixture.reads(&set),
		expect(&[
			("dir/default.nix", Contents),
			("flake.lock", Existence),
			("flake.nix", Contents),
			("other.nix", Contents),
		])
	);
	Ok(())
}

#[test]
fn read_dir_and_path_exists() -> Result<()> {
	let Some(_store) = common::alone("read_dir_and_path_exists") else {
		return Ok(());
	};
	let fixture = Fixture::new(&[("dir/a", ""), ("dir/b", "")]);
	fixture.shell(
		r#"if builtins.pathExists ./missing then "" else toString (builtins.attrNames (builtins.readDir ./dir))"#,
	);
	let (set, value) = eval_path(&fixture.root());
	assert_eq!(value?, "a b");
	assert_eq!(
		fixture.reads(&set),
		expect(&[
			("dir", Listing),
			("flake.lock", Existence),
			("flake.nix", Contents),
			("missing", Existence),
		])
	);
	Ok(())
}

#[test]
fn copied_sources() -> Result<()> {
	let Some(_store) = common::alone("copied_sources") else {
		return Ok(());
	};
	let fixture = Fixture::new(&[
		("whole/nested/a", ""),
		("filtered/kept", ""),
		("filtered/dropped", ""),
	]);
	fixture.shell(
		r#""${./whole}${builtins.path {
			path = ./filtered;
			filter = path: _: baseNameOf path != "dropped";
		}}""#,
	);
	let (set, value) = eval_path(&fixture.root());
	value?;
	assert_eq!(
		fixture.reads(&set),
		expect(&[
			("filtered", Listing),
			("filtered/dropped", Existence),
			("filtered/kept", Contents),
			("flake.lock", Existence),
			("flake.nix", Contents),
			("whole", Tree),
		])
	);
	Ok(())
}

#[test]
fn path_input() -> Result<()> {
	let Some(_store) = common::alone("path_input") else {
		return Ok(());
	};
	let fixture = Fixture::new(&[
		(
			"dep/flake.nix",
			"{ outputs = _: { value = builtins.readFile ./value; }; }",
		),
		("dep/value", "from dep"),
	]);
	let dep = fixture.root().join("dep");
	fixture.write(
		"root/flake.nix",
		&flake(
			&format!(r#"inputs.dep.url = "path:{}";"#, dep.display()),
			"inputs.dep.value",
		),
	);
	let (set, value) = eval_path(&fixture.root().join("root"));
	assert_eq!(value?, "from dep");
	assert_eq!(
		fixture.reads(&set),
		expect(&[
			("dep", Tree),
			("root/flake.lock", Existence),
			("root/flake.nix", Contents),
		])
	);
	assert_eq!(
		set.sources.into_keys().collect::<Vec<_>>(),
		[dep, fixture.root().join("root")]
	);
	Ok(())
}

#[test]
fn locked_path_input() -> Result<()> {
	let Some(_store) = common::alone("locked_path_input") else {
		return Ok(());
	};
	let fixture = Fixture::new(&[
		(
			"dep/flake.nix",
			"{ outputs = _: { value = builtins.readFile ./value; }; }",
		),
		("dep/value", "from dep"),
	]);
	let dep = fixture.root().join("dep");
	fixture.write(
		"root/flake.nix",
		&flake(
			&format!(r#"inputs.dep.url = "path:{}";"#, dep.display()),
			"inputs.dep.value",
		),
	);
	let root = fixture.root().join("root");
	let (_, value) = eval_with(
		&format!("path:{}", root.display()),
		FlakeLockFlags::set_mode_write_as_needed,
	);
	assert_eq!(value?, "from dep");
	assert!(root.join("flake.lock").exists());

	let expected = expect(&[
		("dep", Tree),
		("root/flake.lock", Contents),
		("root/flake.nix", Contents),
	]);
	let (set, value) = eval_path(&root);
	assert_eq!(value?, "from dep");
	assert_eq!(fixture.reads(&set), expected);

	fixture.write("dep/value", "edited");
	let (set, value) = eval_path(&root);
	assert!(format!("{:#}", value.unwrap_err()).contains("NAR hash mismatch"));
	assert_eq!(fixture.reads(&set), expected);
	Ok(())
}

#[test]
fn relative_path_input() -> Result<()> {
	let Some(_store) = common::alone("relative_path_input") else {
		return Ok(());
	};
	let fixture = Fixture::new(&[
		(
			"dep/flake.nix",
			"{ outputs = _: { value = builtins.readFile ./value; }; }",
		),
		("dep/value", "from dep"),
		("dep/unused", ""),
	]);
	fixture.write(
		"flake.nix",
		&flake(r#"inputs.dep.url = "path:./dep";"#, "inputs.dep.value"),
	);
	let (set, value) = eval_path(&fixture.root());
	assert_eq!(value?, "from dep");
	assert_eq!(
		fixture.reads(&set),
		expect(&[
			("dep/flake.lock", Existence),
			("dep/flake.nix", Contents),
			("dep/value", Contents),
			("flake.lock", Existence),
			("flake.nix", Contents),
		])
	);
	Ok(())
}

#[test]
fn change_moves_the_set() -> Result<()> {
	let Some(_store) = common::alone("change_moves_the_set") else {
		return Ok(());
	};
	let fixture = Fixture::new(&[("choice.nix", "./a"), ("a", "first"), ("b", "second")]);
	fixture.shell("builtins.readFile (import ./choice.nix)");
	let (before, value) = eval_path(&fixture.root());
	assert_eq!(value?, "first");
	let (repeated, _) = eval_path(&fixture.root());
	assert_eq!(repeated, before);

	fixture.write("choice.nix", "./b");
	let (after, value) = eval_path(&fixture.root());
	assert_eq!(value?, "second");
	let (before, after) = (fixture.reads(&before), fixture.reads(&after));
	assert!(before.contains_key("a") && !before.contains_key("b"));
	assert!(after.contains_key("b") && !after.contains_key("a"));
	Ok(())
}

#[test]
fn failed_evaluation_keeps_reads() {
	let Some(_store) = common::alone("failed_evaluation_keeps_reads") else {
		return;
	};
	let fixture = Fixture::new(&[("broken.nix", "{")]);
	fixture.shell("import ./broken.nix");
	let (set, value) = eval_path(&fixture.root());
	assert!(value.is_err());
	assert_eq!(fixture.reads(&set)["broken.nix"], Contents);
}

// https://git-scm.com/docs/index-format
fn write_git_index(root: &Path, tracked: &[&str]) {
	let mut index = b"DIRC\0\0\0\x02".to_vec();
	index.extend((tracked.len() as u32).to_be_bytes());
	for path in tracked {
		let start = index.len();
		index.extend([0; 24]);
		index.extend(0o100644u32.to_be_bytes());
		index.extend([0; 12]);
		index.extend([1; 20]);
		index.extend((path.len() as u16).to_be_bytes());
		index.extend(path.as_bytes());
		let len = index.len() - start;
		index.extend(vec![0; 8 - len % 8]);
	}
	index.extend([0; 20]);
	fs::write(root.join(".git/index"), index).expect("write index");
}

#[test]
fn git_tracked_and_untracked() -> Result<()> {
	let Some(_store) = common::alone("git_tracked_and_untracked") else {
		return Ok(());
	};
	let fixture = Fixture::new(&[
		(".git/HEAD", "ref: refs/heads/main\n"),
		(".git/config", "[core]\n\trepositoryformatversion = 0\n"),
		("dir/tracked", ""),
		("dir/untracked", ""),
	]);
	let root = fixture.root();
	fs::create_dir_all(root.join(".git/objects"))?;
	fs::create_dir_all(root.join(".git/refs/heads"))?;
	fixture.shell("toString (builtins.attrNames (builtins.readDir ./dir))");
	let url = format!("git+file://{}", root.display());

	write_git_index(&root, &["dir/tracked", "flake.nix"]);
	let (set, value) = eval(&url);
	assert_eq!(value?, "tracked");
	assert_eq!(fixture.reads(&set)["dir"], Listing);
	assert_eq!(
		set.sources,
		BTreeMap::from([(
			root.clone(),
			SourceKind::Git {
				index: Some(root.join(".git/index"))
			}
		)])
	);

	fixture.shell("builtins.readFile ./dir/untracked");
	let (set, value) = eval(&url);
	assert!(format!("{:#}", value.unwrap_err()).contains("not tracked by Git"));
	assert_eq!(fixture.reads(&set)["dir/untracked"], Contents);

	write_git_index(&root, &["dir/tracked", "dir/untracked", "flake.nix"]);
	let (set, value) = eval(&url);
	assert_eq!(value?, "");
	assert_eq!(fixture.reads(&set)["dir/untracked"], Contents);
	Ok(())
}
