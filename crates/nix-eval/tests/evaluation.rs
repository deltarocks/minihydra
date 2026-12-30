use std::sync::{Arc, Mutex};

use anyhow::Result;
use nix_eval::Value;
use tracing::span::{Attributes, Id, Record};
use tracing::{Event, Metadata, Subscriber, info_span};

mod common;

#[derive(Clone, Default)]
struct Names(Arc<Mutex<Vec<(&'static str, bool)>>>);

impl Subscriber for Names {
	fn enabled(&self, metadata: &Metadata<'_>) -> bool {
		metadata.is_span()
	}

	fn new_span(&self, attrs: &Attributes<'_>) -> Id {
		let mut spans = self.0.lock().expect("poison");
		spans.push((attrs.metadata().name(), true));
		Id::from_u64(spans.len() as u64)
	}

	fn record(&self, _: &Id, _: &Record<'_>) {}
	fn record_follows_from(&self, _: &Id, _: &Id) {}
	fn event(&self, _: &Event<'_>) {}
	fn enter(&self, _: &Id) {}
	fn exit(&self, _: &Id) {}

	fn try_close(&self, id: Id) -> bool {
		self.0.lock().expect("poison")[id.into_u64() as usize - 1].1 = false;
		true
	}
}

const DERIVATIONS: &str = r#"
	builtins.foldl' (sum: i: sum + builtins.stringLength (derivation {
		name = "counted-${toString i}";
		system = "x86_64-linux";
		builder = "/bin/sh";
	}).drvPath) 0 (builtins.genList (i: i) 20)
"#;

#[test]
fn long_evaluations_show_what_they_instantiate() -> Result<()> {
	let store = common::OwnStore::open();
	let names = Names::default();
	tracing::subscriber::set_global_default(names.clone())?;
	let shown = || {
		let spans = names.0.lock().expect("poison");
		let shown = spans.iter().filter(|(name, _)| *name == "instantiating");
		shown.map(|(_, open)| *open).collect::<Vec<bool>>()
	};

	let _host = info_span!("evaluating").entered();
	Value::eval(DERIVATIONS)?;
	assert!(shown().is_empty(), "a short evaluation needs no row");

	let busy = "builtins.foldl' (a: b: a + b) 0 (builtins.genList (i: i) 1000000)";
	Value::eval(&format!(
		"let busy = _: {busy}; in builtins.seq (map busy [ 1 2 3 ]) \
		 (builtins.seq (builtins.foldl' (a: i: a + busy i) 0 (builtins.genList (i: i) 25)) \
		 ({}))",
		DERIVATIONS.replace("counted", "later")
	))?;
	assert_eq!(shown(), [false], "one row, closed with its evaluation");

	let written = std::fs::read_dir(store.dir())?
		.filter_map(|entry| entry.ok()?.file_name().into_string().ok())
		.filter(|name| name.contains("-counted-") && name.ends_with(".drv"))
		.count();
	assert_eq!(written, 20, "the derivations are in the store of the test");
	Ok(())
}
