use std::fs::{create_dir_all, read, write};
use std::io::ErrorKind;
use std::marker::PhantomData;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use camino::{Utf8Component, Utf8Path, Utf8PathBuf};
use serde::{Deserialize, Serialize};
use tracing::{debug, warn};

use crate::evaluation::Evaluation;

const RECENT: usize = 10;

static INTERRUPTIONS: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct Sample {
	pub secs: f64,
	/// `None` when they were not counted, without the `progress` feature.
	pub derivations: Option<usize>,
}

#[derive(Default, Serialize, Deserialize)]
struct Recorded {
	recent: Vec<Sample>,
}

fn file(dir: &Utf8Path, name: &str) -> Option<Utf8PathBuf> {
	let name = Utf8Path::new(name);
	let plain = name
		.components()
		.all(|part| matches!(part, Utf8Component::Normal(_)));
	(plain && name.file_name().is_some()).then(|| dir.join("eval").join(format!("{name}.json")))
}

fn load(file: &Utf8Path) -> Vec<Sample> {
	let bytes = match read(file) {
		Ok(bytes) => bytes,
		Err(e) => {
			if e.kind() != ErrorKind::NotFound {
				warn!("reading {file}: {e}");
			}
			return Vec::new();
		}
	};
	match serde_json::from_slice::<Recorded>(&bytes) {
		Ok(recorded) => recorded.recent,
		Err(e) => {
			debug!("discarding unreadable {file}: {e}");
			Vec::new()
		}
	}
}

fn save(file: &Utf8Path, mut recent: Vec<Sample>, sample: Sample) -> anyhow::Result<()> {
	recent.push(sample);
	let extra = recent.len().saturating_sub(RECENT);
	recent.drain(..extra);
	if let Some(dir) = file.parent() {
		create_dir_all(dir)?;
	}
	write(file, serde_json::to_vec(&Recorded { recent })?)?;
	Ok(())
}

/// Shows on the current span how long an evaluation still takes, and remembers how long it took.
///
/// Everything evaluated on this thread until it ends counts as one evaluation. Only [`Measured::done`]
/// remembers it: a measurement that is dropped, such as after an error, is forgotten.
pub struct Measured {
	file: Option<Utf8PathBuf>,
	known: Vec<Sample>,
	started: Instant,
	interruptions: u64,
	evaluation: Evaluation,
	_this_thread: PhantomData<*const ()>,
}

impl Measured {
	/// Evaluations of the same `name`, such as `web-1/toplevel/config`, are compared with each other.
	/// They are kept in the `eval` folder of `dir`, which can be the `stats_dir` of minihydra.
	pub fn start(dir: &Utf8Path, name: &str) -> Self {
		let file = file(dir, name);
		if file.is_none() {
			warn!("not measuring the evaluation of {name:?}, which is no usable file name");
		}
		let known = file.as_deref().map(load).unwrap_or_default();
		let evaluation = Evaluation::enter();
		evaluation.expect(&known);
		Self {
			file,
			known,
			started: Instant::now(),
			interruptions: INTERRUPTIONS.load(Ordering::Relaxed),
			evaluation,
			_this_thread: PhantomData,
		}
	}

	pub fn done(self) {
		let Some(file) = self.file else { return };
		if self.interruptions != INTERRUPTIONS.load(Ordering::Relaxed) {
			debug!("{file}: not remembering an interrupted evaluation");
			return;
		}
		let sample = Sample {
			secs: self.started.elapsed().as_secs_f64(),
			derivations: self.evaluation.derivations(),
		};
		if let Err(e) = save(&file, self.known, sample) {
			warn!("writing {file}: {e:#}");
		}
	}
}

/// Tells that evaluation waits for something else, such as a password, so that no measurement in
/// progress is remembered. Can be called from any thread.
pub fn interrupted() {
	INTERRUPTIONS.fetch_add(1, Ordering::Relaxed);
}

#[cfg(test)]
mod tests {
	use camino::Utf8Path;

	use super::{RECENT, Sample, file, load, save};

	#[test]
	fn names_stay_inside_the_folder() {
		let dir = Utf8Path::new("/stats");
		assert_eq!(
			file(dir, "web-1/toplevel/config").expect("a file"),
			"/stats/eval/web-1/toplevel/config.json"
		);
		for bad in ["", "..", "../web-1", "/web-1", "web-1/../../x"] {
			assert_eq!(file(dir, bad), None, "{bad:?}");
		}
	}

	#[test]
	fn the_newest_are_kept() {
		let dir = tempfile::tempdir().expect("tempdir");
		let dir = Utf8Path::from_path(dir.path()).expect("utf-8");
		let file = file(dir, "web-1/config").expect("a file");
		for secs in 0..RECENT + 3 {
			let sample = Sample {
				secs: secs as f64,
				derivations: Some(secs),
			};
			save(&file, load(&file), sample).expect("save");
		}
		let known = load(&file);
		assert_eq!(known.len(), RECENT);
		assert_eq!(known[0].derivations, Some(3));
	}
}
