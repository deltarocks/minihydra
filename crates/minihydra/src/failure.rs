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
