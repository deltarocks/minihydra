use nix_store_path::{DrvPath, StorePath};

use crate::wire::{parse_opt_path, parse_paths};
use crate::{Result, generated};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PathInfo {
	pub path: StorePath,
	pub deriver: Option<DrvPath>,
	pub nar_hash: String,
	pub references: Vec<StorePath>,
	pub registration_time: u64,
	pub nar_size: u64,
	pub ultimate: bool,
	pub sigs: Vec<String>,
	pub ca: Option<String>,
}

fn optional(value: String) -> Option<String> {
	if value.is_empty() { None } else { Some(value) }
}

pub(crate) fn unkeyed(path: StorePath, info: generated::PathInfo) -> Result<PathInfo> {
	Ok(PathInfo {
		path,
		deriver: parse_opt_path(&info.deriver)?,
		nar_hash: info.nar_hash,
		references: parse_paths(&info.references)?,
		registration_time: info.registration_time,
		nar_size: info.nar_size,
		ultimate: matches!(info.ultimate, generated::Flag::Yes),
		sigs: info.sigs,
		ca: optional(info.ca),
	})
}
