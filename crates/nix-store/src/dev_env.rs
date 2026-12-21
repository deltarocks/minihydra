use std::collections::BTreeMap;

use anyhow::{Context as _, Result, anyhow, bail};
use serde::Serialize;

pub(crate) const ENV_DUMP_SH: &str = include_str!("env-dump.sh");

const DYNAMIC: &[&str] = &[
	"_",
	"DIRSTACK",
	"EPOCHREALTIME",
	"EPOCHSECONDS",
	"EUID",
	"FUNCNAME",
	"GROUPS",
	"HISTCMD",
	"HOSTNAME",
	"LINENO",
	"PIPESTATUS",
	"PWD",
	"RANDOM",
	"SECONDS",
	"SHLVL",
];

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "type", content = "value", rename_all = "lowercase")]
pub enum Variable {
	Var(String),
	Exported(String),
	Array(Vec<String>),
	Associative(BTreeMap<String, String>),
	Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DevEnv {
	pub version: u32,
	#[serde(rename = "bashFunctions")]
	pub bash_functions: BTreeMap<String, String>,
	pub variables: BTreeMap<String, Variable>,
	#[serde(rename = "structuredAttrs", skip_serializing_if = "Option::is_none")]
	pub structured_attrs: Option<BTreeMap<String, String>>,
}

struct Fields<'a>(std::slice::Split<'a, u8, fn(&u8) -> bool>);

fn nul(b: &u8) -> bool {
	*b == 0
}

impl<'a> Fields<'a> {
	fn new(dump: &'a [u8]) -> Self {
		let dump = dump.strip_suffix(b"\0").unwrap_or(dump);
		Self(dump.split(nul as fn(&u8) -> bool))
	}

	fn bytes(&mut self) -> Option<&'a [u8]> {
		self.0.next()
	}

	fn text(&mut self, what: &str) -> Result<String> {
		let bytes = self
			.bytes()
			.ok_or_else(|| anyhow!("the dump ends before {what}"))?;
		String::from_utf8(bytes.to_vec()).with_context(|| format!("{what} is not UTF-8"))
	}

	fn count(&mut self, what: &str) -> Result<usize> {
		self.text(what)?
			.parse()
			.with_context(|| format!("{what} is not a count"))
	}
}

fn ignored(name: &str) -> bool {
	name.starts_with("BASH_") || name.starts_with("COMP_") || DYNAMIC.contains(&name)
}

fn body(name: &str, definition: &str) -> Result<String> {
	let rest = definition
		.strip_prefix(name)
		.and_then(|rest| rest.trim_start_matches(' ').strip_prefix("()"))
		.ok_or_else(|| anyhow!("the definition of function {name} has no header"))?;
	let open = rest
		.find('{')
		.filter(|open| rest[..*open].trim().is_empty())
		.ok_or_else(|| anyhow!("function {name} is not a {{ }} block"))?;
	let close = rest
		.rfind('}')
		.filter(|close| *close > open && rest[close + 1..].trim().is_empty())
		.ok_or_else(|| anyhow!("function {name} is not a {{ }} block"))?;
	Ok(rest[open + 1..close].to_owned())
}

pub fn decode_dev_env(dump: &[u8]) -> Result<DevEnv> {
	let mut env = DevEnv {
		version: 1,
		bash_functions: BTreeMap::new(),
		variables: BTreeMap::new(),
		structured_attrs: None,
	};
	let mut fields = Fields::new(dump);
	while let Some(kind) = fields.bytes() {
		match kind {
			b"v" => {
				let flags = fields.text("variable flags")?;
				let name = fields.text("a variable name")?;
				let what = format!("the value of {name}");
				let value = if flags.contains('A') {
					let count = fields.count(&what)?;
					let mut entries = BTreeMap::new();
					for _ in 0..count {
						let key = fields.text(&what)?;
						entries.insert(key, fields.text(&what)?);
					}
					Variable::Associative(entries)
				} else if flags.contains('a') {
					let count = fields.count(&what)?;
					Variable::Array(
						(0..count)
							.map(|_| fields.text(&what))
							.collect::<Result<_>>()?,
					)
				} else {
					let value = fields.text(&what)?;
					match flags.as_str() {
						"-" => Variable::Var(value),
						"x" => Variable::Exported(value),
						_ => Variable::Unknown,
					}
				};
				if ignored(&name) || flags.len() > 1 {
					continue;
				}
				env.variables.insert(name, value);
			}
			b"f" => {
				let flags = fields.text("function flags")?;
				let name = fields.text("a function name")?;
				let definition = fields.text(&format!("the definition of {name}"))?;
				if flags != "f" {
					continue;
				}
				env.bash_functions
					.insert(name.clone(), body(&name, &definition)?);
			}
			b"s" => {
				let sh = fields.text(".attrs.sh")?;
				let json = fields.text(".attrs.json")?;
				env.structured_attrs = Some(BTreeMap::from([
					(".attrs.sh".to_owned(), sh),
					(".attrs.json".to_owned(), json),
				]));
			}
			other => bail!(
				"unknown record {:?} in the environment dump",
				String::from_utf8_lossy(other)
			),
		}
	}
	Ok(env)
}

#[cfg(test)]
mod tests {
	use super::*;

	fn dump(records: &[&[&str]]) -> Vec<u8> {
		records
			.iter()
			.flat_map(|record| record.iter())
			.flat_map(|field| [field.as_bytes(), b"\0"].concat())
			.collect()
	}

	#[test]
	fn records() {
		let env = decode_dev_env(&dump(&[
			&["v", "-", "plain", "a\nb"],
			&["v", "x", "PATH", "/bin"],
			&["v", "a", "list", "2", "one", ""],
			&["v", "A", "map", "1", "k k", "v"],
			&["v", "r", "ro", "1"],
			&["v", "ar", "BASH_VERSINFO", "1", "5"],
			&["v", "-", "LINENO", "12"],
			&["f", "f", "hook", "hook () \n{ \n    echo {}\n}"],
			&["f", "fx", "exported", "exported () \n{ \n    :\n}"],
		]))
		.unwrap();
		assert_eq!(
			env.variables,
			BTreeMap::from([
				("plain".to_owned(), Variable::Var("a\nb".to_owned())),
				("PATH".to_owned(), Variable::Exported("/bin".to_owned())),
				(
					"list".to_owned(),
					Variable::Array(vec!["one".to_owned(), String::new()])
				),
				(
					"map".to_owned(),
					Variable::Associative(BTreeMap::from([("k k".to_owned(), "v".to_owned())]))
				),
				("ro".to_owned(), Variable::Unknown),
			])
		);
		assert_eq!(
			env.bash_functions,
			BTreeMap::from([("hook".to_owned(), " \n    echo {}\n".to_owned())])
		);
		assert_eq!(env.structured_attrs, None);
	}

	#[test]
	fn truncated() {
		assert!(decode_dev_env(&dump(&[&["v", "a", "list", "2", "one"]])).is_err());
	}
}
