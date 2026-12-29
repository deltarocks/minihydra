use std::collections::BTreeMap;
use std::path::{Component, Path, PathBuf};
use std::time::SystemTime;

use anyhow::{Context as _, Result};
use nix_eval::watch::{ReadKind, SourceKind, WatchSet};
use notify::event::{EventKind, ModifyKind};
use notify::{Event, RecommendedWatcher, RecursiveMode, Watcher as _};
use tokio::sync::mpsc;

pub struct Watcher(#[allow(dead_code)] RecommendedWatcher);

impl Watcher {
	pub fn new(watch: WatchSet, changes: mpsc::Sender<()>) -> Result<Self> {
		let targets = targets(&watch);
		let mut watcher = notify::recommended_watcher(move |event: notify::Result<Event>| {
			if event.map_or(true, |event| relevant(&watch, &event)) {
				let _ = changes.try_send(());
			}
		})?;
		for (path, recursive) in targets {
			let mode = if recursive {
				RecursiveMode::Recursive
			} else {
				RecursiveMode::NonRecursive
			};
			watcher
				.watch(&path, mode)
				.with_context(|| format!("watching {}", path.display()))?;
		}
		Ok(Self(watcher))
	}
}

fn indexes(watch: &WatchSet) -> impl Iterator<Item = &PathBuf> {
	watch.sources.values().filter_map(|kind| match kind {
		SourceKind::Git { index } => index.as_ref(),
		SourceKind::Path => None,
	})
}

fn targets(watch: &WatchSet) -> BTreeMap<PathBuf, bool> {
	let mut out = BTreeMap::new();
	let mut add = |path: &Path, recursive: bool| {
		*out.entry(path.to_owned()).or_default() |= recursive;
	};
	let parent = |path: &Path| {
		path.ancestors()
			.skip(1)
			.find(|dir| dir.is_dir())
			.map(Path::to_owned)
	};
	for (path, kind) in &watch.reads {
		if let Some(dir) = parent(path) {
			add(&dir, false);
		}
		if path.is_dir() {
			match kind {
				ReadKind::Listing => add(path, false),
				ReadKind::Tree => add(path, true),
				ReadKind::Existence | ReadKind::Contents => {}
			}
		}
	}
	for index in indexes(watch) {
		if let Some(dir) = parent(index) {
			add(&dir, false);
		}
	}
	out
}

fn relevant(watch: &WatchSet, event: &Event) -> bool {
	if matches!(event.kind, EventKind::Access(_)) {
		return false;
	}
	let entry_changed = matches!(
		event.kind,
		EventKind::Any
			| EventKind::Create(_)
			| EventKind::Remove(_)
			| EventKind::Modify(ModifyKind::Name(_))
	);
	event.need_rescan()
		|| event.paths.iter().any(|path| {
			indexes(watch).any(|index| index == path)
				|| watch.reads.iter().any(|(read, kind)| {
					read == path
						|| (entry_changed && read.starts_with(path))
						|| match kind {
							ReadKind::Listing => entry_changed && path.parent() == Some(read),
							ReadKind::Tree => path
								.strip_prefix(read)
								.is_ok_and(|rest| !rest.components().any(is_git_dir)),
							ReadKind::Existence | ReadKind::Contents => false,
						}
				})
		})
}

fn is_git_dir(component: Component) -> bool {
	component.as_os_str() == ".git"
}

pub fn modified_since(watch: &WatchSet, start: SystemTime) -> bool {
	let now = SystemTime::now();
	watch.reads.keys().any(|path| {
		path.symlink_metadata()
			.and_then(|metadata| metadata.modified())
			.is_ok_and(|modified| modified > start && modified <= now)
	})
}

#[cfg(test)]
mod tests {
	use notify::event::{CreateKind, DataChange, RemoveKind};

	use super::*;

	#[test]
	fn relevant_events() {
		let watch = WatchSet {
			reads: BTreeMap::from([
				("/p/flake.nix".into(), ReadKind::Contents),
				("/p/list".into(), ReadKind::Listing),
				("/p/missing/file".into(), ReadKind::Existence),
				("/p/src".into(), ReadKind::Tree),
			]),
			sources: BTreeMap::from([(
				"/p".into(),
				SourceKind::Git {
					index: Some("/p/.git/index".into()),
				},
			)]),
		};
		let data = EventKind::Modify(ModifyKind::Data(DataChange::Any));
		let create = EventKind::Create(CreateKind::Any);
		let remove = EventKind::Remove(RemoveKind::Any);
		for (kind, path, expected) in [
			(data, "/p/flake.nix", true),
			(data, "/p/other", false),
			(create, "/p/other", false),
			(create, "/p/list/new", true),
			(remove, "/p/list/old", true),
			(data, "/p/list/old", false),
			(create, "/p/missing", true),
			(data, "/p/src/deep/file", true),
			(data, "/p/src/.git/index", false),
			(create, "/p/.git/index", true),
			(create, "/p/.git/HEAD", false),
		] {
			let event = Event::new(kind).add_path(path.into());
			assert_eq!(relevant(&watch, &event), expected, "{kind:?} {path}");
		}
	}
}
