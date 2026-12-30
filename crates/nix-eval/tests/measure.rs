use std::fs::read_to_string;

use anyhow::Result;
use camino::Utf8Path;
use nix_eval::{Measured, Value, interrupted};
use serde_json::Value as Json;

mod common;

#[test]
fn only_finished_evaluations_are_remembered() -> Result<()> {
	let _store = common::OwnStore::open();
	let dir = tempfile::tempdir()?;
	let dir = Utf8Path::from_path(dir.path()).expect("utf-8");
	let recent = || -> Vec<Json> {
		let Ok(text) = read_to_string(dir.join("eval/web-1/config.json")) else {
			return Vec::new();
		};
		let recorded: Json = serde_json::from_str(&text).expect("json");
		recorded["recent"].as_array().expect("a list").clone()
	};

	let failed = Measured::start(dir, "web-1/config");
	assert!(Value::eval("throw \"no\"").is_err());
	drop(failed);
	assert_eq!(recent().len(), 0);

	let asked = Measured::start(dir, "web-1/config");
	Value::eval("1")?;
	std::thread::spawn(interrupted).join().expect("no panic");
	asked.done();
	assert_eq!(recent().len(), 0);

	let measured = Measured::start(dir, "web-1/config");
	Value::eval("1")?;
	Value::eval("2")?;
	measured.done();
	let recent = recent();
	assert_eq!(recent.len(), 1);
	assert!(recent[0]["secs"].as_f64().is_some_and(|secs| secs > 0.0));
	Ok(())
}
