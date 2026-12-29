use std::collections::{BTreeMap, HashMap};
use std::fmt::Write as _;
use std::path::Path;
use std::process::{Command, Stdio};

use anyhow::{Context as _, Result, bail};
use camino::{Utf8Path, Utf8PathBuf};
use nix_drv::DrvNode;
use nix_store::{DevEnv, Variable, decode_dev_env, default_store};
use nix_store_path::DrvPath;
use serde::{Deserialize, Serialize};

pub const APPENDED: &[&str] = &["PATH", "XDG_DATA_DIRS"];

// https://github.com/DeterminateSystems/nix-src/blob/v3.24.2/src/nix/develop.cc#L316
const IGNORED: &[&str] = &[
	"BASHOPTS",
	"HOME",
	"NIX_BUILD_TOP",
	"NIX_ENFORCE_PURITY",
	"NIX_LOG_FD",
	"NIX_REMOTE",
	"OLDPWD",
	"PPID",
	"PWD",
	"SHELL",
	"SHELLOPTS",
	"SHLVL",
	"SSL_CERT_FILE",
	"TEMP",
	"TEMPDIR",
	"TERM",
	"TMP",
	"TMPDIR",
	"TZ",
	"UID",
	"_",
];

const PRINT_ENVIRONMENT: &str = r#"while IFS= read -r -d '' entry; do printf '%s\0' "$entry"; done </proc/$$/environ >&3
printf 'end\0' >&3"#;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Environment {
	pub drv: String,
	pub variables: BTreeMap<String, String>,
}

pub fn build(drv: &Utf8Path, dir: &Path, root: &Utf8Path) -> Result<Environment> {
	nix_store::init();
	let store = default_store();
	store.add_temp_root(drv)?;
	let node = DrvNode::parse(
		&DrvPath::parse(drv.as_str())?,
		&std::fs::read_to_string(drv)?,
	)?;
	let env_drv = store.env_derivation(drv)?;
	let outputs = store.build_drv_outputs(&env_drv, &[])?;
	let dump = outputs
		.iter()
		.map(Utf8PathBuf::from)
		.map(|path| Ok((std::fs::read(&path)?, path)))
		.collect::<Result<Vec<_>>>()?
		.into_iter()
		.find(|(dump, _)| !dump.is_empty());
	let Some((dump, output)) = dump else {
		bail!("the environment of {drv} is empty");
	};
	store.add_perm_root(&output, root)?;
	Ok(Environment {
		drv: drv.to_string(),
		variables: run_shell_hook(&decode_dev_env(&dump)?, &node.builder, dir)?,
	})
}

fn quote(value: &str) -> String {
	format!("'{}'", value.replace('\'', r"'\''"))
}

fn script(env: &DevEnv, bash: &str) -> Result<String> {
	let mut out = String::from("exec 3>&1 1>&2\nunset shellHook\n");
	for name in APPENDED {
		writeln!(out, "__saved_{name}=${{{name}-}}")?;
	}
	for (name, value) in &env.variables {
		if IGNORED.contains(&name.as_str()) {
			continue;
		}
		match value {
			Variable::Var(value) => writeln!(out, "{name}={}", quote(value))?,
			Variable::Exported(value) => writeln!(out, "export {name}={}", quote(value))?,
			Variable::Array(values) => {
				let values: Vec<_> = values.iter().map(|value| quote(value)).collect();
				writeln!(out, "declare -a {name}=({})", values.join(" "))?;
			}
			Variable::Associative(values) => {
				let values: Vec<_> = values
					.iter()
					.map(|(key, value)| format!("[{}]={}", quote(key), quote(value)))
					.collect();
				writeln!(out, "declare -A {name}=({})", values.join(" "))?;
			}
			Variable::Unknown => {}
		}
	}
	for (name, body) in &env.bash_functions {
		writeln!(out, "{name} ()\n{{\n{body}}}")?;
	}
	for name in APPENDED {
		writeln!(
			out,
			"{name}=${{{name}-}}${{__saved_{name}:+:$__saved_{name}}}"
		)?;
	}
	writeln!(
		out,
		"eval \"${{shellHook:-}}\"\nexec {} --noprofile --norc -c {}",
		quote(bash),
		quote(PRINT_ENVIRONMENT),
	)?;
	Ok(out)
}

fn run_shell_hook(env: &DevEnv, bash: &str, dir: &Path) -> Result<BTreeMap<String, String>> {
	let file = tempfile::NamedTempFile::new()?;
	std::fs::write(&file, script(env, bash)?)?;
	let out = Command::new(bash)
		.args(["--noprofile", "--norc"])
		.arg(file.path())
		.current_dir(dir)
		.stdin(Stdio::null())
		.stderr(Stdio::inherit())
		.output()
		.with_context(|| format!("running {bash}"))?;
	let inherited: HashMap<String, String> = std::env::vars_os()
		.filter_map(|(name, value)| Some((name.into_string().ok()?, value.into_string().ok()?)))
		.collect();
	exported(&out.stdout, &inherited)
}

fn exported(dump: &[u8], inherited: &HashMap<String, String>) -> Result<BTreeMap<String, String>> {
	let Some(dump) = dump.strip_suffix(b"end\0") else {
		bail!("the shell hook ended the shell before its environment could be read");
	};
	let mut out = BTreeMap::new();
	for entry in dump.split(|byte| *byte == 0) {
		let Some((name, value)) = str::from_utf8(entry)
			.ok()
			.and_then(|entry| entry.split_once('='))
		else {
			continue;
		};
		if !name
			.chars()
			.all(|char| char.is_ascii_alphanumeric() || char == '_')
		{
			continue;
		}
		if IGNORED.contains(&name) || inherited.get(name).is_some_and(|old| old == value) {
			continue;
		}
		let value = match inherited.get(name).filter(|old| !old.is_empty()) {
			Some(old) if APPENDED.contains(&name) => {
				value.strip_suffix(&format!(":{old}")).unwrap_or(value)
			}
			_ => value,
		};
		out.insert(name.to_owned(), value.to_owned());
	}
	Ok(out)
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn keeps_what_the_shell_adds() {
		let inherited = HashMap::from([
			("PATH".to_owned(), "/usr/bin".to_owned()),
			("USER".to_owned(), "me".to_owned()),
		]);
		let dump = b"PATH=/dev/bin:/usr/bin\0USER=me\0A=b\nc=\0BASH_FUNC_f%%=()\0TERM=dumb\0end\0";
		assert_eq!(
			exported(dump, &inherited).unwrap(),
			BTreeMap::from([
				("A".to_owned(), "b\nc=".to_owned()),
				("PATH".to_owned(), "/dev/bin".to_owned()),
			])
		);
		assert!(exported(b"A=b\0", &inherited).is_err());
	}
}
