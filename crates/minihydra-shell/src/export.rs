use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;

use anyhow::Result;
use serde::{Deserialize, Serialize};

use crate::environment::{APPENDED, Environment};

pub const STATE: &str = "MINIHYDRA_SHELL";

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct State {
	pub dir: Option<PathBuf>,
	pub loaded: Option<String>,
	pub notice: Option<String>,
	previous: BTreeMap<String, Option<String>>,
}

pub type Changes = BTreeMap<String, Option<String>>;

pub fn switch(
	state: &State,
	dir: Option<PathBuf>,
	environment: Option<Environment>,
	notice: Option<String>,
	current: &HashMap<String, String>,
) -> Result<(State, Changes)> {
	let loaded = environment
		.as_ref()
		.map(|environment| environment.drv.clone());
	let mut next = State {
		dir,
		loaded,
		notice,
		previous: state.previous.clone(),
	};
	let mut changes = Changes::new();
	if next.loaded != state.loaded || (next.loaded.is_some() && next.dir != state.dir) {
		changes = state.previous.clone();
		next.previous.clear();
		for (name, value) in environment.into_iter().flat_map(|env| env.variables) {
			let before = match state.previous.get(&name) {
				Some(previous) => previous.clone(),
				None => current.get(&name).cloned(),
			};
			let value = match &before {
				Some(before) if APPENDED.contains(&name.as_str()) && !before.is_empty() => {
					format!("{value}:{before}")
				}
				_ => value,
			};
			next.previous.insert(name.clone(), before);
			changes.insert(name, Some(value));
		}
		changes.retain(|name, value| current.get(name) != value.as_ref());
	}
	if next != *state {
		let empty = next == State::default();
		changes.insert(
			STATE.to_owned(),
			(!empty).then(|| serde_json::to_string(&next)).transpose()?,
		);
	}
	Ok((next, changes))
}

pub fn fish(changes: &Changes) -> String {
	changes
		.iter()
		.map(|(name, value)| match value {
			Some(value) => {
				let value = value.replace('\\', r"\\").replace('\'', r"\'");
				format!("set -gx {name} '{value}';\n")
			}
			None => format!("set -e {name};\n"),
		})
		.collect()
}

#[cfg(test)]
mod tests {
	use super::*;

	fn apply(current: &mut HashMap<String, String>, changes: Changes) {
		for (name, value) in changes {
			match value {
				Some(value) => current.insert(name, value),
				None => current.remove(&name),
			};
		}
	}

	fn environment(drv: &str, variables: &[(&str, &str)]) -> Option<Environment> {
		Some(Environment {
			drv: drv.to_owned(),
			variables: variables
				.iter()
				.map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
				.collect(),
		})
	}

	#[test]
	fn enter_reload_leave() -> Result<()> {
		let original = HashMap::from([
			("PATH".to_owned(), "/usr/bin".to_owned()),
			("KEPT".to_owned(), "mine".to_owned()),
		]);
		let mut current = original.clone();
		let dir = Some(PathBuf::from("/p"));

		let first = environment("a", &[("PATH", "/a"), ("KEPT", "theirs"), ("NEW", "1")]);
		let (state, changes) = switch(
			&State::default(),
			dir.clone(),
			first.clone(),
			None,
			&current,
		)?;
		apply(&mut current, changes);
		assert_eq!(current["PATH"], "/a:/usr/bin");
		assert_eq!(current["KEPT"], "theirs");
		assert_eq!(serde_json::from_str::<State>(&current[STATE])?, state);

		let (same, changes) = switch(&state, dir.clone(), first, None, &current)?;
		assert_eq!((same, changes), (state.clone(), Changes::new()));

		let second = environment("b", &[("PATH", "/b")]);
		let (state, changes) = switch(&state, dir, second, None, &current)?;
		apply(&mut current, changes);
		assert_eq!(current["PATH"], "/b:/usr/bin");
		assert_eq!(current["KEPT"], "mine");
		assert!(!current.contains_key("NEW"));

		let (_, changes) = switch(&state, None, None, None, &current)?;
		apply(&mut current, changes);
		assert_eq!(current, original);
		Ok(())
	}

	#[test]
	fn fish_quoting() {
		let changes = Changes::from([
			("A".to_owned(), Some(r"it's \ $x".to_owned())),
			("B".to_owned(), None),
		]);
		assert_eq!(fish(&changes), "set -gx A 'it\\'s \\\\ $x';\nset -e B;\n");
	}
}
