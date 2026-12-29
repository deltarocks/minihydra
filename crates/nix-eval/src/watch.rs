use std::collections::BTreeMap;
use std::ffi::OsString;
use std::os::unix::ffi::OsStringExt;
use std::path::{Path, PathBuf};

use anyhow::Result;
use cxx::SharedPtr;
use serde::{Deserialize, Serialize};

use crate::{FlakeLockFlags, FlakeReference, FlakeSettings, LockedFlake, with_default_context};

#[cxx::bridge]
mod ffi {
	#[repr(u8)]
	#[derive(Debug)]
	enum ReadKind {
		Existence,
		Listing,
		Contents,
		Tree,
	}
	struct RawRead {
		path: Vec<u8>,
		kind: ReadKind,
	}
	struct RawSource {
		path: Vec<u8>,
		git: bool,
	}

	unsafe extern "C++" {
		include!("nix-eval/src/watch.hh");

		type nix_c_context;
		type nix_flake_settings;
		type nix_flake_lock_flags;
		type nix_flake_reference;
		type nix_locked_flake;
		type EvalState;
		type WatchLog;

		fn new_watch_log() -> SharedPtr<WatchLog>;
		fn reads(self: &WatchLog) -> Vec<RawRead>;
		fn sources(self: &WatchLog) -> Vec<RawSource>;

		unsafe fn lock_flake_watched(
			context: *mut nix_c_context,
			settings: *mut nix_flake_settings,
			state: *mut EvalState,
			flags: *mut nix_flake_lock_flags,
			reference: *mut nix_flake_reference,
			log: SharedPtr<WatchLog>,
		) -> *mut nix_locked_flake;
	}
}

unsafe impl Send for ffi::WatchLog {}
unsafe impl Sync for ffi::WatchLog {}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum ReadKind {
	Existence,
	Listing,
	Contents,
	Tree,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum SourceKind {
	Path,
	Git { index: Option<PathBuf> },
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WatchSet {
	pub reads: BTreeMap<PathBuf, ReadKind>,
	pub sources: BTreeMap<PathBuf, SourceKind>,
}

#[derive(Clone)]
pub struct WatchLog(SharedPtr<ffi::WatchLog>);

impl WatchLog {
	#[allow(clippy::new_without_default)]
	pub fn new() -> Self {
		Self(ffi::new_watch_log())
	}

	pub fn snapshot(&self) -> WatchSet {
		WatchSet {
			reads: reduce(
				self.0
					.reads()
					.into_iter()
					.map(|read| (path(read.path), read_kind(read.kind)))
					.collect(),
			),
			sources: self
				.0
				.sources()
				.into_iter()
				.map(|source| {
					let root = path(source.path);
					let kind = if source.git {
						SourceKind::Git {
							index: git_index(&root),
						}
					} else {
						SourceKind::Path
					};
					(root, kind)
				})
				.collect(),
		}
	}
}

impl FlakeReference {
	#[tracing::instrument(name = "lock-flake-watched", skip_all)]
	pub fn lock_watched(
		&mut self,
		flake: &FlakeSettings,
		lock: &FlakeLockFlags,
		log: &WatchLog,
	) -> Result<LockedFlake> {
		with_default_context(|c, es| unsafe {
			ffi::lock_flake_watched(
				c.cast(),
				flake.0.cast(),
				es.cast(),
				lock.0.cast(),
				self.0.cast(),
				log.0.clone(),
			)
		})
		.map(|locked| LockedFlake(locked.cast()))
	}
}

fn path(bytes: Vec<u8>) -> PathBuf {
	OsString::from_vec(bytes).into()
}

fn read_kind(kind: ffi::ReadKind) -> ReadKind {
	match kind {
		ffi::ReadKind::Existence => ReadKind::Existence,
		ffi::ReadKind::Listing => ReadKind::Listing,
		ffi::ReadKind::Contents => ReadKind::Contents,
		ffi::ReadKind::Tree => ReadKind::Tree,
		_ => unreachable!("unknown read kind: {kind:?}"),
	}
}

fn reduce(reads: BTreeMap<PathBuf, ReadKind>) -> BTreeMap<PathBuf, ReadKind> {
	let mut out: Vec<(PathBuf, ReadKind)> = Vec::new();
	for (path, kind) in reads {
		if let Some((last, last_kind)) = out.last()
			&& path.starts_with(last)
		{
			match last_kind {
				ReadKind::Tree => continue,
				ReadKind::Existence => {
					out.pop();
				}
				ReadKind::Listing | ReadKind::Contents => {}
			}
		}
		out.push((path, kind));
	}
	out.into_iter().collect()
}

fn git_index(root: &Path) -> Option<PathBuf> {
	let dot_git = root.join(".git");
	if dot_git.is_dir() {
		return Some(dot_git.join("index"));
	}
	let link = std::fs::read_to_string(dot_git).ok()?;
	let git_dir = root
		.join(link.strip_prefix("gitdir:")?.trim())
		.canonicalize()
		.ok()?;
	Some(git_dir.join("index"))
}
