use std::collections::HashMap;
use std::fs::create_dir_all;
use std::sync::Mutex;

use camino::{Utf8Path, Utf8PathBuf};
use nix_store_path::Pname;
use serde::{Deserialize, Serialize};
use tokio::fs;
use tracing::{debug, warn};

use crate::stats::{BuildStats, PhaseStats};

/// High, because a derivation's cost mostly changes when the derivation itself changed,
/// and then the old number is just stale.
const DECAY: f64 = 0.5;
const RECENT: usize = 10;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PhaseHistory {
	pub name: String,
	pub secs: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RecentBuild {
	pub builder: String,
	pub wall_secs: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NodeHistory {
	pub wall_secs: f64,
	pub cpu_secs: f64,
	pub builds: u64,
	#[serde(default)]
	pub phases: Vec<PhaseHistory>,
	#[serde(default)]
	pub recent: Vec<RecentBuild>,
	#[serde(default)]
	pub nar_bytes: Option<u64>,
}

fn merge_phases(old: &[PhaseHistory], new: &[PhaseStats]) -> Vec<PhaseHistory> {
	if new.is_empty() {
		return old.to_vec();
	}
	new.iter()
		.map(|phase| PhaseHistory {
			name: phase.name.clone(),
			secs: old
				.iter()
				.find(|known| known.name == phase.name)
				.map_or(phase.secs, |known| {
					known.secs * (1.0 - DECAY) + phase.secs * DECAY
				}),
		})
		.collect()
}

impl NodeHistory {
	pub fn cost_secs(&self) -> f64 {
		self.wall_secs.max(self.cpu_secs).max(1.0)
	}

	pub(crate) fn wall_secs_on(&self, builder: &str) -> Vec<f64> {
		let here: Vec<f64> = self
			.recent
			.iter()
			.filter(|build| build.builder == builder)
			.map(|build| build.wall_secs)
			.collect();
		if !here.is_empty() {
			return here;
		}
		if self.recent.is_empty() {
			return vec![self.wall_secs];
		}
		self.recent.iter().map(|build| build.wall_secs).collect()
	}
}

fn add_recent(mut recent: Vec<RecentBuild>, stats: &BuildStats) -> Vec<RecentBuild> {
	recent.push(RecentBuild {
		builder: stats.builder.clone(),
		wall_secs: stats.wall_secs,
	});
	let extra = recent.len().saturating_sub(RECENT);
	recent.drain(..extra);
	recent
}

pub struct History {
	dir: Option<Utf8PathBuf>,
	/// `None` records that the file was looked for and is not there, so a package built for the
	/// first time costs one stat, not one per placement.
	entries: Mutex<HashMap<Pname, Option<NodeHistory>>>,
}

impl History {
	pub fn open(dir: Option<Utf8PathBuf>) -> Self {
		let dir = match dir {
			Some(dir) => match create_dir_all(&dir) {
				Ok(()) => Some(dir),
				Err(e) => {
					warn!("build history disabled, cannot create {dir}: {e}");
					None
				}
			},
			None => None,
		};
		Self {
			dir,
			entries: Mutex::new(HashMap::new()),
		}
	}

	pub fn is_enabled(&self) -> bool {
		self.dir.is_some()
	}

	fn file(dir: &Utf8Path, pname: &Pname) -> Utf8PathBuf {
		dir.join(format!("{pname}.json"))
	}

	pub async fn expected(&self, pname: &Pname) -> Option<NodeHistory> {
		let dir = self.dir.as_deref()?;
		{
			let entries = self.entries.lock().expect("poison");
			if let Some(known) = entries.get(pname) {
				return known.clone();
			}
		}
		let loaded = match fs::read(Self::file(dir, pname)).await {
			Ok(bytes) => match serde_json::from_slice::<NodeHistory>(&bytes) {
				Ok(entry) => Some(entry),
				Err(e) => {
					debug!("discarding unreadable build history for {pname}: {e}");
					None
				}
			},
			Err(_) => None,
		};
		self.entries
			.lock()
			.expect("poison")
			.entry(pname.clone())
			.or_insert(loaded)
			.clone()
	}

	pub async fn record(&self, stats: &BuildStats) {
		let Some(dir) = self.dir.as_deref() else {
			return;
		};
		let pname = stats.drv_path.pname();
		let cpu = stats.cpu_user_secs.unwrap_or(0.0) + stats.cpu_system_secs.unwrap_or(0.0);

		let updated = {
			let mut entries = self.entries.lock().expect("poison");
			let updated = match entries.get(&pname).cloned().flatten() {
				Some(old) => NodeHistory {
					wall_secs: old.wall_secs * (1.0 - DECAY) + stats.wall_secs * DECAY,
					cpu_secs: old.cpu_secs * (1.0 - DECAY) + cpu * DECAY,
					builds: old.builds + 1,
					phases: merge_phases(&old.phases, &stats.phases),
					recent: add_recent(old.recent, stats),
					nar_bytes: old.nar_bytes,
				},
				None => NodeHistory {
					wall_secs: stats.wall_secs,
					cpu_secs: cpu,
					builds: 1,
					phases: merge_phases(&[], &stats.phases),
					recent: add_recent(Vec::new(), stats),
					nar_bytes: None,
				},
			};
			entries.insert(pname.clone(), Some(updated.clone()));
			updated
		};
		Self::save(dir, &pname, &updated).await;
	}

	pub async fn record_size(&self, pname: &Pname, nar_bytes: u64) {
		let Some(dir) = self.dir.as_deref() else {
			return;
		};
		let updated = {
			let mut entries = self.entries.lock().expect("poison");
			let Some(Some(entry)) = entries.get_mut(pname) else {
				return;
			};
			if entry.nar_bytes == Some(nar_bytes) {
				return;
			}
			entry.nar_bytes = Some(nar_bytes);
			entry.clone()
		};
		Self::save(dir, pname, &updated).await;
	}

	async fn save(dir: &Utf8Path, pname: &Pname, entry: &NodeHistory) {
		let encoded = match serde_json::to_vec(entry) {
			Ok(encoded) => encoded,
			Err(e) => {
				warn!("encoding build history for {pname}: {e}");
				return;
			}
		};
		if let Err(e) = fs::write(Self::file(dir, pname), encoded).await {
			warn!("writing build history for {pname}: {e}");
		}
	}
}

#[cfg(test)]
mod tests {
	use std::pin::pin;

	use futures::poll;

	use super::{History, NodeHistory, PhaseHistory, RecentBuild, merge_phases};
	use crate::stats::{BuildStats, PhaseStats};
	use crate::testing::drv;

	fn stats(phases: &[(&str, f64)]) -> Vec<PhaseStats> {
		phases
			.iter()
			.map(|(name, secs)| PhaseStats {
				name: (*name).to_owned(),
				secs: *secs,
			})
			.collect()
	}

	#[tokio::test]
	async fn a_build_recorded_during_a_lookup_is_kept() {
		let dir = tempfile::tempdir().expect("tempdir");
		let history = History::open(Some(dir.path().to_path_buf().try_into().expect("utf-8")));
		for package in 0..50 {
			let drv_path = drv(&format!("package{package}-1"));
			let pname = drv_path.pname();
			let mut lookup = pin!(history.expected(&pname));
			if poll!(lookup.as_mut()).is_ready() {
				continue;
			}
			history
				.record(&BuildStats {
					name: "package".to_owned(),
					drv_path,
					system: "x86_64-linux".to_owned(),
					builder: "b0".to_owned(),
					wall_secs: 5.0,
					cpu_user_secs: None,
					cpu_system_secs: None,
					times_built: 1,
					phases: Vec::new(),
				})
				.await;
			lookup.await;
			assert!(history.expected(&pname).await.is_some(), "{pname}");
		}
	}

	#[test]
	fn old_files_without_recent_builds_are_read() {
		let old = br#"{"wall_secs":12.5,"cpu_secs":40.0,"builds":3}"#;
		let old: NodeHistory = serde_json::from_slice(old).expect("history");
		assert_eq!(old.wall_secs_on("b0"), [12.5]);
	}

	#[test]
	fn times_of_the_same_builder_come_first() {
		let recent = |builder: &str, wall_secs| RecentBuild {
			builder: builder.to_owned(),
			wall_secs,
		};
		let known = NodeHistory {
			wall_secs: 1.0,
			cpu_secs: 1.0,
			builds: 2,
			phases: Vec::new(),
			recent: vec![recent("b0", 10.0), recent("b1", 90.0)],
			nar_bytes: None,
		};
		assert_eq!(known.wall_secs_on("b1"), [90.0]);
		assert_eq!(known.wall_secs_on("b2"), [10.0, 90.0]);
	}

	#[test]
	fn phases_average_by_name_in_the_newest_order() {
		let old = vec![
			PhaseHistory {
				name: "configurePhase".to_owned(),
				secs: 10.0,
			},
			PhaseHistory {
				name: "buildPhase".to_owned(),
				secs: 100.0,
			},
		];
		let merged = merge_phases(&old, &stats(&[("buildPhase", 50.0), ("checkPhase", 8.0)]));
		let got: Vec<(&str, f64)> = merged.iter().map(|p| (p.name.as_str(), p.secs)).collect();
		assert_eq!(got, [("buildPhase", 75.0), ("checkPhase", 8.0)]);
		assert_eq!(merge_phases(&old, &[]).len(), 2);
	}
}
