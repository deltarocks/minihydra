use std::path::Path;

use anyhow::{Context as _, Result};
use nix_drv::DrvNode;
use nix_eval::watch::{WatchLog, WatchSet};
use nix_eval::{
	FetchSettings, FlakeLockFlags, FlakeReference, FlakeReferenceParseFlags, FlakeSettings,
	configure_evaluator, get_setting, init_libraries, nix_go,
};
use nix_store_path::{DrvPath, StorePath};
use serde::{Deserialize, Serialize};

const IFD_SETTING: &str = "allow-import-from-derivation";

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, clap::Args)]
pub struct Options {
	/// Let the evaluation read environment variables and files outside the flake
	#[arg(long)]
	pub impure: bool,
	/// Let the evaluation build derivations it imports from
	#[arg(long)]
	pub ifd: bool,
}

impl Options {
	pub fn unattended(self) -> bool {
		self == Self::default()
	}

	pub fn flags(self) -> String {
		let mut out = String::new();
		if self.impure {
			out.push_str(" --impure");
		}
		if self.ifd {
			out.push_str(" --ifd");
		}
		out
	}
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Evaluation {
	pub watch: WatchSet,
	pub outcome: Outcome,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum Outcome {
	Shell(Shell),
	Failed { message: String, needs_ifd: bool },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Shell {
	pub drv: String,
	pub packages: Vec<String>,
	pub shell_hook: String,
}

pub fn run(dir: &Path, options: Options) -> Result<Evaluation> {
	init_libraries();
	configure_evaluator(&[
		(
			c"pure-eval",
			if options.impure { c"false" } else { c"true" },
		),
		(
			c"allow-import-from-derivation",
			if options.ifd { c"true" } else { c"false" },
		),
	])?;
	let log = WatchLog::new();
	let outcome = match shell(dir, &log) {
		Ok(shell) => Outcome::Shell(shell),
		Err(error) => {
			let message = format!("{error:#}");
			Outcome::Failed {
				needs_ifd: !options.ifd && message.contains(IFD_SETTING),
				message,
			}
		}
	};
	Ok(Evaluation {
		watch: log.snapshot(),
		outcome,
	})
}

fn shell(dir: &Path, log: &WatchLog) -> Result<Shell> {
	let system = get_setting(c"system")?;
	let fetch = FetchSettings::new();
	let mut settings = FlakeSettings::new()?;
	let mut parse = FlakeReferenceParseFlags::new(&settings)?;
	parse.set_base_dir(dir.to_str().context("the project path is not UTF-8")?)?;
	let (mut flake, _) = FlakeReference::new(".", &settings, &parse, &fetch)?;
	let mut lock = FlakeLockFlags::new(&settings)?;
	lock.set_mode_virtual()?;
	let outputs = flake
		.lock_watched(&settings, &lock, log)?
		.get_attrs(&mut settings)?;
	let drv = nix_go!(outputs.devShells[{ system.as_str() }].default.drvPath).to_string()?;
	describe(&drv)
}

fn describe(drv: &str) -> Result<Shell> {
	let path = DrvPath::parse(drv)?;
	let text = std::fs::read_to_string(drv).with_context(|| format!("reading {drv}"))?;
	let node = DrvNode::parse(&path, &text)?;
	let value = |name: &str| -> Vec<String> {
		match &node.structured_attrs {
			Some(attrs) => match attrs.get(name) {
				Some(serde_json::Value::String(value)) => vec![value.clone()],
				Some(serde_json::Value::Array(values)) => values
					.iter()
					.filter_map(|value| value.as_str().map(str::to_owned))
					.collect(),
				_ => Vec::new(),
			},
			None => node.env.get(name).cloned().into_iter().collect(),
		}
	};
	let mut packages: Vec<String> = [
		"buildInputs",
		"nativeBuildInputs",
		"propagatedBuildInputs",
		"propagatedNativeBuildInputs",
	]
	.into_iter()
	.flat_map(value)
	.flat_map(|paths| {
		paths
			.split_whitespace()
			.filter_map(|path| StorePath::parse(path).ok())
			.map(|path| path.name().to_owned())
			.collect::<Vec<_>>()
	})
	.collect();
	packages.sort();
	packages.dedup();
	Ok(Shell {
		drv: drv.to_owned(),
		packages,
		shell_hook: value("shellHook").concat(),
	})
}
