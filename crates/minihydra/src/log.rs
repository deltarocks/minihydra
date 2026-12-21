use std::sync::{Arc, Mutex};

use nix_store_path::DrvPath;

use crate::failure::BuildFailure;

pub struct BuildAttempt<'a> {
	pub drv: &'a DrvPath,
	pub name: &'a str,
	pub builder: &'a str,
	pub retry: usize,
}

pub enum LogEnd<'a> {
	Built,
	Failed(&'a BuildFailure),
	Interrupted,
}

pub trait LogSink: Send + Sync + 'static {
	fn open(&self, attempt: BuildAttempt<'_>) -> Box<dyn BuildLog>;
}

pub trait BuildLog: Send {
	fn line(&mut self, line: &str);
	fn phase(&mut self, _phase: &str) {}
	fn message(&mut self, _text: &str) {}
	fn finish(self: Box<Self>, end: LogEnd<'_>);
}

type Slot = Arc<Mutex<Option<Box<dyn BuildLog>>>>;

#[derive(Clone)]
pub(crate) struct SharedLog(Option<Slot>);

impl SharedLog {
	pub fn open(sink: Option<&Arc<dyn LogSink>>, attempt: BuildAttempt<'_>) -> Self {
		Self(sink.map(|sink| Arc::new(Mutex::new(Some(sink.open(attempt))))))
	}

	pub fn with(&self, f: impl FnOnce(&mut dyn BuildLog)) {
		if let Some(slot) = &self.0
			&& let Some(log) = slot.lock().expect("poison").as_mut()
		{
			f(log.as_mut());
		}
	}

	pub fn finish(&self, end: LogEnd<'_>) {
		if let Some(slot) = &self.0
			&& let Some(log) = slot.lock().expect("poison").take()
		{
			log.finish(end);
		}
	}
}

pub(crate) struct LogGuard(pub SharedLog);

impl Drop for LogGuard {
	fn drop(&mut self) {
		self.0.finish(LogEnd::Interrupted);
	}
}
