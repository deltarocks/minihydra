use std::fmt::{Debug, Write as _};
use std::fs;
use std::sync::{Arc, Mutex};

use anyhow::Result;
use nix_eval::Value;
use tracing::field::{Field, Visit};
use tracing::span::{Attributes, Id, Record};
use tracing::{Event, Level, Metadata, Subscriber};

mod common;

#[derive(Default)]
struct Text(String);

impl Visit for Text {
	fn record_debug(&mut self, field: &Field, value: &dyn Debug) {
		let _ = write!(self.0, " {}={value:?}", field.name());
	}
}

#[derive(Clone, Default)]
struct Capture {
	spans: Arc<Mutex<Vec<String>>>,
	warnings: Arc<Mutex<Vec<String>>>,
}

impl Subscriber for Capture {
	fn enabled(&self, _: &Metadata<'_>) -> bool {
		true
	}

	fn new_span(&self, attrs: &Attributes<'_>) -> Id {
		let mut text = Text(attrs.metadata().name().to_owned());
		attrs.record(&mut text);
		let mut spans = self.spans.lock().expect("poison");
		spans.push(text.0);
		Id::from_u64(spans.len() as u64)
	}

	fn record(&self, id: &Id, values: &Record<'_>) {
		let mut text = Text::default();
		values.record(&mut text);
		self.spans.lock().expect("poison")[id.into_u64() as usize - 1].push_str(&text.0);
	}

	fn record_follows_from(&self, _: &Id, _: &Id) {}

	fn event(&self, event: &Event<'_>) {
		if *event.metadata().level() <= Level::WARN {
			let mut text = Text::default();
			event.record(&mut text);
			self.warnings.lock().expect("poison").push(text.0);
		}
	}

	fn enter(&self, _: &Id) {}
	fn exit(&self, _: &Id) {}
}

#[test]
fn copying_sources_does_not_warn() -> Result<()> {
	let _store = common::OwnStore::open();
	let capture = Capture::default();
	tracing::subscriber::set_global_default(capture.clone())?;
	let dir = tempfile::tempdir()?;
	let mut paths = Vec::new();
	for name in ["a.patch", "b.patch"] {
		let file = dir.path().canonicalize()?.join(name);
		fs::write(&file, name)?;
		let store_path = Value::eval(&format!(r#""${{{}}}""#, file.display()))?.to_string()?;
		paths.push((file, store_path));
	}

	let spans = capture.spans.lock().expect("poison");
	for (file, store_path) in paths {
		let expected = format!("tree={:?} path={store_path:?}", file.display().to_string());
		assert!(
			spans.iter().any(|span| span.ends_with(&expected)),
			"{expected} not in {spans:#?}"
		);
	}
	let warnings = capture.warnings.lock().expect("poison");
	assert!(
		!warnings.iter().any(|warning| warning.contains("unknown")),
		"{warnings:#?}"
	);
	Ok(())
}
