use std::time::Duration;

use nix_store_path::DrvPath;
use serde::Serialize;

#[derive(Debug, Clone, Serialize)]
pub struct PhaseStats {
	pub name: String,
	pub secs: f64,
}

#[derive(Debug, Clone, Serialize)]
pub struct BuildStats {
	pub name: String,
	pub drv_path: DrvPath,
	pub system: String,
	pub builder: String,
	pub wall_secs: f64,
	pub cpu_user_secs: Option<f64>,
	pub cpu_system_secs: Option<f64>,
	pub times_built: u64,
	pub phases: Vec<PhaseStats>,
}

impl BuildStats {
	pub fn parallelism(&self) -> Option<f64> {
		let cpu = self.cpu_user_secs? + self.cpu_system_secs.unwrap_or(0.0);
		(self.wall_secs > 0.0).then(|| cpu / self.wall_secs)
	}
}

pub fn secs(duration: Option<Duration>) -> Option<f64> {
	duration.map(|duration| duration.as_secs_f64())
}
