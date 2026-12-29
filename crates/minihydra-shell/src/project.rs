use std::collections::{BTreeMap, BTreeSet};
use std::io::{ErrorKind, Write as _};
use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result};
use nix_eval::watch::{ReadKind, WatchSet};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};

use crate::environment::Environment;
use crate::evaluate::Options;

pub fn find(from: &Path) -> Option<PathBuf> {
	from.ancestors()
		.find(|dir| dir.join("flake.nix").is_file())
		.map(Path::to_owned)
}

fn base(variable: &str, fallback: &str) -> Result<PathBuf> {
	if let Some(dir) = std::env::var_os(variable).map(PathBuf::from)
		&& dir.is_absolute()
	{
		return Ok(dir);
	}
	let home = std::env::var_os("HOME").context("HOME is not set")?;
	Ok(PathBuf::from(home).join(fallback))
}

pub fn socket() -> Result<PathBuf> {
	let dir = std::env::var_os("XDG_RUNTIME_DIR").context("XDG_RUNTIME_DIR is not set")?;
	Ok(PathBuf::from(dir).join("minihydra-shell.sock"))
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Record {
	pub approved: BTreeSet<String>,
	pub options: Options,
	pub watch: WatchSet,
	pub digests: BTreeMap<PathBuf, String>,
}

pub struct Project {
	pub dir: PathBuf,
	state: PathBuf,
}

impl Project {
	pub fn new(dir: PathBuf) -> Result<Self> {
		let id = hex::encode(Sha256::digest(dir.as_os_str().as_encoded_bytes()));
		let state = base("XDG_STATE_HOME", ".local/state")?
			.join("minihydra-shell")
			.join(id);
		Ok(Self { dir, state })
	}

	pub fn root(&self) -> PathBuf {
		self.state.join("root")
	}

	pub fn record(&self) -> Result<Option<Record>> {
		read(&self.state.join("record.json"))
	}

	pub fn environment(&self) -> Result<Option<Environment>> {
		read(&self.state.join("environment.json"))
	}

	pub fn save_record(&self, record: &Record) -> Result<()> {
		self.write("record.json", record)
	}

	pub fn save_environment(&self, environment: &Environment) -> Result<()> {
		self.write("environment.json", environment)
	}

	pub fn create(&self) -> Result<()> {
		std::fs::create_dir_all(&self.state)
			.with_context(|| format!("creating {}", self.state.display()))
	}

	pub fn forget(&self) -> Result<()> {
		match std::fs::remove_dir_all(&self.state) {
			Err(error) if error.kind() != ErrorKind::NotFound => Err(error.into()),
			_ => Ok(()),
		}
	}

	fn write(&self, name: &str, value: &impl Serialize) -> Result<()> {
		self.create()?;
		let mut file = tempfile::NamedTempFile::new_in(&self.state)?;
		file.write_all(&serde_json::to_vec(value)?)?;
		file.persist(self.state.join(name))?;
		Ok(())
	}
}

fn read<T: DeserializeOwned>(path: &Path) -> Result<Option<T>> {
	let bytes = match std::fs::read(path) {
		Ok(bytes) => bytes,
		Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
		Err(error) => return Err(error).with_context(|| format!("reading {}", path.display())),
	};
	serde_json::from_slice(&bytes)
		.map(Some)
		.with_context(|| format!("reading {}", path.display()))
}

pub fn digests(watch: &WatchSet) -> BTreeMap<PathBuf, String> {
	watch
		.reads
		.iter()
		.map(|(path, kind)| {
			let digest = digest(path, *kind).unwrap_or_else(|error| error.kind().to_string());
			(path.clone(), digest)
		})
		.collect()
}

fn digest(path: &Path, kind: ReadKind) -> std::io::Result<String> {
	let metadata = path.symlink_metadata()?;
	let bytes = match kind {
		ReadKind::Existence | ReadKind::Tree => return Ok(format!("{:?}", metadata.file_type())),
		ReadKind::Contents if metadata.is_symlink() => {
			path.read_link()?.into_os_string().into_encoded_bytes()
		}
		ReadKind::Contents => std::fs::read(path)?,
		ReadKind::Listing => {
			let mut entries = path
				.read_dir()?
				.map(|entry| {
					let entry = entry?;
					Ok(format!("{:?} {:?}", entry.file_name(), entry.file_type()?))
				})
				.collect::<std::io::Result<Vec<_>>>()?;
			entries.sort();
			entries.join("\n").into_bytes()
		}
	};
	Ok(hex::encode(Sha256::digest(bytes)))
}

pub fn changed(
	before: &BTreeMap<PathBuf, String>,
	after: &BTreeMap<PathBuf, String>,
) -> Vec<PathBuf> {
	before
		.keys()
		.chain(after.keys())
		.filter(|path| before.get(*path) != after.get(*path))
		.cloned()
		.collect::<BTreeSet<_>>()
		.into_iter()
		.collect()
}
