use std::error::Error;
use std::fmt;

use nix_daemon::BuildStatus;
use nix_store_path::DrvPath;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FailureKind {
	Build,
	Infrastructure,
	NoBuilder,
}

#[derive(Debug, Clone)]
pub struct BuildFailure {
	pub drv: DrvPath,
	pub name: String,
	pub builder: Option<String>,
	pub status: Option<BuildStatus>,
	pub message: String,
	pub cached: bool,
	pub kind: FailureKind,
}

pub(crate) fn headline(name: &str, builder: &str, status: BuildStatus) -> String {
	format!("{name} failed on {builder} ({status:?})")
}

pub(crate) fn plain(text: &str) -> String {
	let mut plain = String::with_capacity(text.len());
	let mut chars = text.chars();
	while let Some(c) = chars.next() {
		if c != '\x1b' {
			plain.push(c);
			continue;
		}
		if chars.next() == Some('[') {
			for c in chars.by_ref() {
				if ('\x40'..='\x7e').contains(&c) {
					break;
				}
			}
		}
	}
	plain
}

impl BuildFailure {
	/// The message with the cause before the headline. Also for a message from a
	/// [`FailureCache`], which comes without the builder and the status.
	pub(crate) fn cause_first(&self) -> Option<String> {
		let message = plain(&self.message);
		let rest = message.strip_prefix(&self.name)?;
		let (at, error) = rest.strip_prefix(" failed on ")?.split_once("): ")?;
		let headline = format!("{} failed on {at})", self.name);
		let mut lines = error.lines().map(str::trim).filter(|line| !line.is_empty());
		let first = lines.next()?;
		let wrapper = first.strip_prefix("error:").unwrap_or(first).trim();
		if wrapper.starts_with("Cannot build ")
			&& let Some(reason) = lines.find_map(|line| line.strip_prefix("Reason: "))
		{
			let reason = reason.trim_end_matches('.');
			let wrapper = wrapper.trim_end_matches('.');
			return Some(format!("{reason} ({headline}: {wrapper})"));
		}
		Some(format!("{first} ({headline})"))
	}
}

impl fmt::Display for BuildFailure {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.write_str(&self.message)
	}
}

impl Error for BuildFailure {}

#[derive(Debug)]
pub struct NoBuilder(pub String);

impl fmt::Display for NoBuilder {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.write_str(&self.0)
	}
}

impl Error for NoBuilder {}

pub trait FailureCache: Send + Sync + 'static {
	fn lookup(&self, drv: &DrvPath) -> Option<String>;
	fn record(&self, failure: &BuildFailure);
}
