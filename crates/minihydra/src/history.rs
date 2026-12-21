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

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PhaseHistory {
	pub name: String,
	pub secs: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NodeHistory {
	pub wall_secs: f64,
	pub cpu_secs: f64,
	pub builds: u64,
	#[serde(default)]
	pub phases: Vec<PhaseHistory>,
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
			.insert(pname.clone(), loaded.clone());
		loaded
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
				},
				None => NodeHistory {
					wall_secs: stats.wall_secs,
					cpu_secs: cpu,
					builds: 1,
					phases: merge_phases(&[], &stats.phases),
				},
			};
			entries.insert(pname.clone(), Some(updated.clone()));
			updated
		};

		let encoded = match serde_json::to_vec(&updated) {
			Ok(encoded) => encoded,
			Err(e) => {
				warn!("encoding build history for {pname}: {e}");
				return;
			}
		};
		if let Err(e) = fs::write(Self::file(dir, &pname), encoded).await {
			warn!("writing build history for {pname}: {e}");
		}
	}
}

#[cfg(test)]
mod tests {
	use super::{PhaseHistory, merge_phases};
	use crate::stats::PhaseStats;

	fn stats(phases: &[(&str, f64)]) -> Vec<PhaseStats> {
		phases
			.iter()
			.map(|(name, secs)| PhaseStats {
				name: (*name).to_owned(),
				secs: *secs,
			})
			.collect()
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
