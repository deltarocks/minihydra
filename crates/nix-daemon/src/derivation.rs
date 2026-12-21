use std::collections::BTreeMap;
use std::time::Duration;

use nix_store_path::{DrvPath, StorePath};

use crate::wire::{lossy, texts};
use crate::{Error, Result, generated};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DerivationOutput {
	InputAddressed {
		path: StorePath,
	},
	CaFixed {
		path: StorePath,
		method_algo: String,
		hash: String,
	},
	CaFloating {
		method_algo: String,
	},
	Deferred,
	Impure {
		method_algo: String,
	},
}

impl DerivationOutput {
	fn wire(&self) -> (Option<&StorePath>, &str, &str) {
		match self {
			Self::InputAddressed { path } => (Some(path), "", ""),
			Self::CaFixed {
				path,
				method_algo,
				hash,
			} => (Some(path), method_algo, hash),
			Self::CaFloating { method_algo } => (None, method_algo, ""),
			Self::Deferred => (None, "", ""),
			Self::Impure { method_algo } => (None, method_algo, "impure"),
		}
	}

	pub fn path(&self) -> Option<&StorePath> {
		match self {
			Self::InputAddressed { path } | Self::CaFixed { path, .. } => Some(path),
			_ => None,
		}
	}
}

#[derive(Debug, Clone, Default)]
pub struct BasicDerivation {
	pub outputs: BTreeMap<String, DerivationOutput>,
	pub input_srcs: Vec<StorePath>,
	pub platform: String,
	pub builder: String,
	pub args: Vec<String>,
	pub env: BTreeMap<String, String>,
}

pub(crate) fn derivation(drv: &BasicDerivation) -> generated::Derivation {
	generated::Derivation {
		outputs: drv
			.outputs
			.iter()
			.map(|(name, output)| {
				let (path, method_algo, hash) = output.wire();
				generated::DerivationOutput {
					name: name.clone(),
					path: path.map(ToString::to_string).unwrap_or_default(),
					method_algo: method_algo.to_owned(),
					hash: hash.to_owned(),
				}
			})
			.collect(),
		input_srcs: texts(&drv.input_srcs),
		platform: drv.platform.clone(),
		builder: drv.builder.clone(),
		args: drv.args.clone(),
		env: drv
			.env
			.iter()
			.map(|(key, value)| generated::Pair {
				key: key.clone(),
				value: value.clone(),
			})
			.collect(),
	}
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BuildStatus {
	Built,
	Substituted,
	AlreadyValid,
	PermanentFailure,
	InputRejected,
	OutputRejected,
	TransientFailure,
	CachedFailure,
	TimedOut,
	MiscFailure,
	DependencyFailed,
	LogLimitExceeded,
	NotDeterministic,
	ResolvesToAlreadyValid,
	NoSubstituters,
	HashMismatch,
	Cancelled,
}

impl From<generated::BuildStatus> for BuildStatus {
	fn from(status: generated::BuildStatus) -> Self {
		use generated::BuildStatus as Wire;
		match status {
			Wire::Built => Self::Built,
			Wire::Substituted => Self::Substituted,
			Wire::AlreadyValid => Self::AlreadyValid,
			Wire::PermanentFailure => Self::PermanentFailure,
			Wire::InputRejected => Self::InputRejected,
			Wire::OutputRejected => Self::OutputRejected,
			Wire::TransientFailure => Self::TransientFailure,
			Wire::CachedFailure => Self::CachedFailure,
			Wire::TimedOut => Self::TimedOut,
			Wire::MiscFailure => Self::MiscFailure,
			Wire::DependencyFailed => Self::DependencyFailed,
			Wire::LogLimitExceeded => Self::LogLimitExceeded,
			Wire::NotDeterministic => Self::NotDeterministic,
			Wire::ResolvesToAlreadyValid => Self::ResolvesToAlreadyValid,
			Wire::NoSubstituters => Self::NoSubstituters,
			Wire::HashMismatch => Self::HashMismatch,
			Wire::Cancelled => Self::Cancelled,
		}
	}
}

impl BuildStatus {
	pub fn is_success(self) -> bool {
		matches!(
			self,
			Self::Built | Self::Substituted | Self::AlreadyValid | Self::ResolvesToAlreadyValid
		)
	}
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BuildMode {
	Normal,
	Repair,
	Check,
}

impl BuildMode {
	pub(crate) fn to_wire(self) -> u64 {
		match self {
			Self::Normal => 0,
			Self::Repair => 1,
			Self::Check => 2,
		}
	}
}

#[derive(Debug, Clone)]
pub struct BuildResult {
	pub status: BuildStatus,
	pub error_msg: String,
	pub times_built: u64,
	pub is_non_deterministic: bool,
	pub start_time: u64,
	pub stop_time: u64,
	pub cpu_user: Option<Duration>,
	pub cpu_system: Option<Duration>,
	pub built_outputs: Vec<(String, String)>,
}

fn micros(value: generated::OptionalMicros) -> Option<Duration> {
	match value {
		generated::OptionalMicros::None => None,
		generated::OptionalMicros::Some(micros) => {
			Some(Duration::from_micros(micros.max(0) as u64))
		}
	}
}

impl From<generated::BuildResult> for BuildResult {
	fn from(result: generated::BuildResult) -> Self {
		let (times_built, is_non_deterministic, start_time, stop_time) = match result.timing {
			Some(timing) => (
				timing.times_built,
				timing.is_non_deterministic != 0,
				timing.start_time,
				timing.stop_time,
			),
			None => (0, false, 0, 0),
		};
		let (cpu_user, cpu_system) = match result.cpu {
			Some(cpu) => (micros(cpu.user), micros(cpu.system)),
			None => (None, None),
		};
		let built_outputs = result
			.built_outputs
			.unwrap_or_default()
			.into_iter()
			.map(|output| (output.id, output.realisation))
			.collect();
		Self {
			status: result.status.into(),
			error_msg: lossy(&result.error_msg),
			times_built,
			is_non_deterministic,
			start_time,
			stop_time,
			cpu_user,
			cpu_system,
			built_outputs,
		}
	}
}

#[derive(Debug, Clone, Default)]
pub struct QueryMissing {
	pub will_build: Vec<DrvPath>,
	pub will_substitute: Vec<StorePath>,
	pub unknown: Vec<StorePath>,
	pub download_size: u64,
	pub nar_size: u64,
}

/// `derivation` is the store path base name (`<hash>-<name>.drv`), not a full path, and the durations
/// arrive as fractional seconds.
#[derive(Debug, Clone)]
pub struct ActiveBuild {
	pub derivation: String,
	pub start_time: f64,
	pub cpu_user: Option<Duration>,
	pub cpu_system: Option<Duration>,
}

fn seconds(value: Option<f64>) -> Option<Duration> {
	value.map(|value| Duration::from_secs_f64(value.max(0.0)))
}

pub(crate) fn parse_active_builds(json: &str) -> Result<Vec<ActiveBuild>> {
	#[derive(serde::Deserialize)]
	struct Raw {
		derivation: String,
		#[serde(default, rename = "startTime")]
		start_time: f64,
		#[serde(default)]
		utime: Option<f64>,
		#[serde(default)]
		stime: Option<f64>,
	}
	let raw: Vec<Raw> = serde_json::from_str(json)
		.map_err(|e| Error::Protocol(format!("active builds are not valid json: {e}")))?;
	Ok(raw
		.into_iter()
		.map(|raw| ActiveBuild {
			derivation: raw.derivation,
			start_time: raw.start_time,
			cpu_user: seconds(raw.utime),
			cpu_system: seconds(raw.stime),
		})
		.collect())
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::generated::{build_result, text, word};
	use crate::pds::Input;
	use crate::wire::encode;

	// Fixtures are nix's own characterization vectors, see
	// src/libstore-tests/data/worker-protocol in the nix tree. Each file holds three concatenated
	// BuildResults: OutputRejected, NotDeterministic, then a successful Built.
	async fn read_three(bytes: &[u8], minor: u64) -> Vec<BuildResult> {
		let mut input = Input::new(bytes);
		let mut out = Vec::new();
		for _ in 0..3 {
			let args = build_result::Args { minor: &minor };
			out.push(
				build_result::deserialize(&mut input, args)
					.expect("golden")
					.into(),
			);
		}
		assert_eq!(
			input.offset(),
			bytes.len(),
			"the whole fixture should be consumed"
		);
		out
	}

	#[tokio::test]
	async fn build_result_1_27() {
		let results = read_three(include_bytes!("../tests/data/build-result-1.27.bin"), 27).await;
		assert_eq!(results[0].status, BuildStatus::OutputRejected);
		assert_eq!(results[0].error_msg, "no idea why");
		assert_eq!(results[1].status, BuildStatus::NotDeterministic);
		assert_eq!(results[2].status, BuildStatus::Built);
		assert!(results[2].status.is_success());
		assert!(results[2].built_outputs.is_empty());
	}

	#[tokio::test]
	async fn build_result_1_28() {
		let results = read_three(include_bytes!("../tests/data/build-result-1.28.bin"), 28).await;
		assert_eq!(results[2].status, BuildStatus::Built);
		let outputs = &results[2].built_outputs;
		assert_eq!(outputs.len(), 2);
		assert!(outputs.iter().any(|(id, _)| id.ends_with("!foo")));
		assert!(outputs.iter().any(|(id, _)| id.ends_with("!bar")));
	}

	#[tokio::test]
	async fn build_result_1_29() {
		let results = read_three(include_bytes!("../tests/data/build-result-1.29.bin"), 29).await;
		assert_eq!(results[1].times_built, 3);
		assert!(results[1].is_non_deterministic);
		assert_eq!(results[1].start_time, 30);
		assert_eq!(results[1].stop_time, 50);
		assert_eq!(results[2].times_built, 1);
		assert_eq!(results[2].cpu_user, None);
	}

	#[tokio::test]
	async fn build_result_1_37() {
		let results = read_three(include_bytes!("../tests/data/build-result-1.37.bin"), 37).await;
		assert_eq!(results[0].cpu_user, None);
		assert_eq!(results[1].cpu_user, None);
		assert_eq!(results[2].cpu_user, Some(Duration::from_secs(500)));
		assert_eq!(results[2].cpu_system, Some(Duration::from_secs(604)));
		assert_eq!(results[2].built_outputs.len(), 2);
	}

	const SRC: &str = "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-src";
	const OUT: &str = "/nix/store/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-out";
	const FIXED: &str = "/nix/store/cccccccccccccccccccccccccccccccc-fixed";

	#[tokio::test]
	async fn derivation_wire_layout() {
		let mut drv = BasicDerivation {
			platform: "aarch64-linux".to_owned(),
			builder: "/bin/sh".to_owned(),
			args: vec!["-c".to_owned(), "true".to_owned()],
			input_srcs: vec![StorePath::parse(SRC).unwrap()],
			..Default::default()
		};
		drv.outputs.insert(
			"out".to_owned(),
			DerivationOutput::InputAddressed {
				path: StorePath::parse(OUT).unwrap(),
			},
		);
		drv.env.insert("name".to_owned(), "thing".to_owned());

		let buf =
			encode(|out| generated::derivation::serialize(&derivation(&drv), out)).expect("write");

		let mut cursor = Input::new(&buf);
		assert_eq!(word::deserialize_bytes(&mut cursor).unwrap(), 1);
		assert_eq!(text::deserialize(&mut cursor).unwrap(), "out");
		assert_eq!(text::deserialize(&mut cursor).unwrap(), OUT);
		assert_eq!(text::deserialize(&mut cursor).unwrap(), "");
		assert_eq!(text::deserialize(&mut cursor).unwrap(), "");
		assert_eq!(word::deserialize_bytes(&mut cursor).unwrap(), 1);
		assert_eq!(text::deserialize(&mut cursor).unwrap(), SRC);
		assert_eq!(text::deserialize(&mut cursor).unwrap(), "aarch64-linux");
		assert_eq!(text::deserialize(&mut cursor).unwrap(), "/bin/sh");
		assert_eq!(word::deserialize_bytes(&mut cursor).unwrap(), 2);
		assert_eq!(text::deserialize(&mut cursor).unwrap(), "-c");
		assert_eq!(text::deserialize(&mut cursor).unwrap(), "true");
		assert_eq!(word::deserialize_bytes(&mut cursor).unwrap(), 1);
		assert_eq!(text::deserialize(&mut cursor).unwrap(), "name");
		assert_eq!(text::deserialize(&mut cursor).unwrap(), "thing");
		assert_eq!(cursor.offset(), buf.len());
	}

	#[tokio::test]
	async fn ca_output_wire_forms() {
		let path = StorePath::parse(FIXED).unwrap();
		let fixed = DerivationOutput::CaFixed {
			path: path.clone(),
			method_algo: "r:sha256".to_owned(),
			hash: "abcd".to_owned(),
		};
		assert_eq!(fixed.wire(), (Some(&path), "r:sha256", "abcd"));
		assert_eq!(
			DerivationOutput::CaFloating {
				method_algo: "r:sha256".to_owned()
			}
			.wire(),
			(None, "r:sha256", "")
		);
		assert_eq!(DerivationOutput::Deferred.wire(), (None, "", ""));
		assert_eq!(
			DerivationOutput::Impure {
				method_algo: "r:sha256".to_owned()
			}
			.wire(),
			(None, "r:sha256", "impure")
		);
	}
}
