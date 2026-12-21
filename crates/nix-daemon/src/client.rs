use std::collections::HashSet;
use std::pin::pin;
use std::sync::OnceLock;

use nix_store_path::{DrvPath, StorePath};
use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _, Take};
use tokio::select;

use crate::wire;

use crate::derivation::{
	ActiveBuild, BasicDerivation, BuildMode, BuildResult, QueryMissing, derivation,
	parse_active_builds,
};
use crate::generated::{
	self, Request, Stderr, found, keyed_build_results, keyed_path_infos, missing, output_map,
	request, stderr, text, texts, trust, word,
};
use crate::log::{LogMessage, error_text, fields};
use crate::path_info::{PathInfo, unkeyed};
use crate::wire::{Framed, lossy, parse_opt_path, parse_path, parse_paths, send};
use crate::{Error, Result};

const WORKER_MAGIC_1: u64 = 0x6e697863;
const WORKER_MAGIC_2: u64 = 0x6478696f;

pub const CLIENT_VERSION: u64 = (1 << 8) | 38;
const MIN_MINOR: u64 = 23;
const FEATURE_MINOR: u64 = 38;

// Not advertised: `provenance` changes the layout of every path info we already parse, and
// `versionedAddToStoreMultiple` changes an op we do not implement. Feature sets are intersected, so
// staying silent keeps the wire identical to protocol 1.35.
pub const FEATURE_ADD_TEMP_ROOTS: &str = "addTempRoots";
pub const FEATURE_QUERY_ACTIVE_BUILDS: &str = "queryActiveBuilds";
pub const FEATURE_QUERY_PATH_INFOS: &str = "queryPathInfos";

/// Connections are opened all over the place, and a destination that disagrees with the caller
/// about which keys are trusted rejects perfectly good paths. Only a trusted client's overrides are
/// honoured; a daemon silently ignores the rest.
static FORWARDED: OnceLock<Vec<(String, String)>> = OnceLock::new();

pub fn forward_settings(settings: Vec<(String, String)>) {
	let _ = FORWARDED.set(settings);
}

fn forwarded_settings() -> &'static [(String, String)] {
	FORWARDED.get().map(Vec::as_slice).unwrap_or(&[])
}

pub const FORWARDED_SETTINGS: &[&str] = &[
	"trusted-public-keys",
	"substituters",
	"trusted-substituters",
];

pub const LOCAL_FORWARDED_SETTINGS: &[&str] = &["netrc-file"];

static FORWARDED_LOCAL: OnceLock<Vec<(String, String)>> = OnceLock::new();

pub fn forward_local_settings(settings: Vec<(String, String)>) {
	let _ = FORWARDED_LOCAL.set(settings);
}

pub(crate) fn local_forwarded_settings() -> &'static [(String, String)] {
	FORWARDED_LOCAL.get().map(Vec::as_slice).unwrap_or(&[])
}

const CLIENT_FEATURES: &[&str] = &[
	FEATURE_ADD_TEMP_ROOTS,
	FEATURE_QUERY_ACTIVE_BUILDS,
	FEATURE_QUERY_PATH_INFOS,
];

const FRAME_SIZE: usize = 64 * 1024;

pub type Logger = Box<dyn FnMut(LogMessage) + Send>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Trust {
	Trusted,
	NotTrusted,
	Unknown,
}

pub struct Client<R, W> {
	reader: Framed<R>,
	writer: W,
	minor: u64,
	features: HashSet<String>,
	daemon_version: Option<String>,
	trust: Trust,
	logger: Logger,
}

async fn process_stderr<R: AsyncRead + Unpin>(
	reader: &mut Framed<R>,
	minor: u64,
	logger: &mut Logger,
) -> Result<()> {
	loop {
		let message = reader
			.recv(|input| stderr::deserialize(input, stderr::Args { minor: &minor }))
			.await?;
		match message {
			Stderr::Last => return Ok(()),
			Stderr::Error(error) => return Err(Error::Daemon(error_text(error))),
			Stderr::Next(text) => {
				logger(LogMessage::Message { text: lossy(&text) });
			}
			Stderr::StartActivity(start) => {
				logger(LogMessage::StartActivity {
					id: start.id,
					level: start.level.into(),
					activity: start.activity.into(),
					text: lossy(&start.text),
					fields: fields(start.fields),
					parent: start.parent,
				});
			}
			Stderr::StopActivity(id) => {
				logger(LogMessage::StopActivity { id });
			}
			Stderr::Result(result) => {
				logger(LogMessage::Result {
					id: result.id,
					result: result.result.into(),
					fields: fields(result.fields),
				});
			}
			Stderr::Write(_) => {}
		}
	}
}

async fn write_framed<W: AsyncWrite + Unpin, N: AsyncRead + Unpin>(
	writer: &mut W,
	mut nar: N,
) -> Result<()> {
	let mut buf = vec![0u8; FRAME_SIZE];
	loop {
		let read = nar.read(&mut buf).await?;
		if read == 0 {
			break;
		}
		writer.write_all(&(read as u64).to_le_bytes()).await?;
		writer.write_all(&buf[..read]).await?;
	}
	writer.write_all(&0u64.to_le_bytes()).await?;
	writer.flush().await?;
	Ok(())
}

impl<R: AsyncRead + Unpin, W: AsyncWrite + Unpin> Client<R, W> {
	pub async fn connect(reader: R, writer: W) -> Result<Self> {
		Self::connect_with_logger(reader, writer, Box::new(|_| {})).await
	}

	pub async fn connect_with_logger(reader: R, mut writer: W, mut logger: Logger) -> Result<Self> {
		let mut reader = Framed::new(reader);
		send(&mut writer, |out| {
			word::serialize_bytes(&WORKER_MAGIC_1, out)?;
			word::serialize_bytes(&CLIENT_VERSION, out)
		})
		.await?;
		writer.flush().await?;

		let magic = reader.recv(word::deserialize_bytes).await?;
		if magic != WORKER_MAGIC_2 {
			return Err(Error::Protocol(format!(
				"this is not a nix daemon, it greeted us with {magic:x}"
			)));
		}
		let daemon_version = reader.recv(word::deserialize_bytes).await?;
		if daemon_version & 0xff00 != CLIENT_VERSION & 0xff00 {
			return Err(Error::Protocol(format!(
				"unsupported daemon protocol major version {}",
				(daemon_version & 0xff00) >> 8
			)));
		}
		let minor = (daemon_version & 0xff).min(CLIENT_VERSION & 0xff);
		if minor < MIN_MINOR {
			return Err(Error::TooOld(minor));
		}

		let features = if minor >= FEATURE_MINOR {
			let offered = wire::texts(CLIENT_FEATURES);
			send(&mut writer, |out| texts::serialize(&offered, out)).await?;
			writer.flush().await?;
			reader
				.recv(texts::deserialize)
				.await?
				.into_iter()
				.filter(|feature| CLIENT_FEATURES.contains(&feature.as_str()))
				.collect()
		} else {
			HashSet::new()
		};

		send(&mut writer, |out| {
			word::serialize_bytes(&0, out)?;
			word::serialize_bytes(&0, out)
		})
		.await?;
		writer.flush().await?;

		let daemon_version = if minor >= 33 {
			Some(reader.recv(text::deserialize).await?)
		} else {
			None
		};
		let trust = if minor >= 35 {
			match reader.recv(trust::deserialize).await? {
				generated::Trust::Unknown => Trust::Unknown,
				generated::Trust::Trusted => Trust::Trusted,
				generated::Trust::NotTrusted => Trust::NotTrusted,
			}
		} else {
			Trust::Unknown
		};

		process_stderr(&mut reader, minor, &mut logger).await?;

		Ok(Self {
			reader,
			writer,
			minor,
			features,
			daemon_version,
			trust,
			logger,
		})
	}

	pub fn minor_version(&self) -> u64 {
		self.minor
	}

	pub fn has_feature(&self, feature: &str) -> bool {
		self.features.contains(feature)
	}

	pub fn daemon_version(&self) -> Option<&str> {
		self.daemon_version.as_deref()
	}

	pub fn trust(&self) -> Trust {
		self.trust
	}

	pub fn set_logger(&mut self, logger: Logger) {
		self.logger = logger;
	}

	async fn finish(&mut self) -> Result<()> {
		self.writer.flush().await?;
		process_stderr(&mut self.reader, self.minor, &mut self.logger).await
	}

	async fn request(&mut self, request: Request) -> Result<()> {
		send(&mut self.writer, |out| request::serialize(&request, out)).await?;
		self.finish().await
	}

	pub async fn set_options(&mut self) -> Result<()> {
		self.set_options_with(&[]).await
	}

	pub async fn set_options_with(&mut self, overrides: &[(&str, &str)]) -> Result<()> {
		// Every nix command forwards its own resolved configuration to the daemon here, so what a
		// daemon applies to a request is the caller's settings, not only the ones it loaded at startup.
		let forwarded = forwarded_settings();
		let mut all: Vec<(&str, &str)> = forwarded
			.iter()
			.map(|(key, value)| (key.as_str(), value.as_str()))
			.collect();
		// Anything the caller asks for wins over the ambient configuration.
		all.retain(|(key, _)| !overrides.iter().any(|(theirs, _)| theirs == key));
		all.extend_from_slice(overrides);
		let overrides = &all[..];

		self.request(Request::SetOptions(generated::SetOptions {
			words: [0, 0, 0, 3, 1, 0, 1, 7, 0, 0, 0, 1],
			overrides: overrides
				.iter()
				.map(|(key, value)| generated::Pair {
					key: (*key).to_owned(),
					value: (*value).to_owned(),
				})
				.collect(),
		}))
		.await
	}

	pub async fn query_valid_paths(
		&mut self,
		paths: &[StorePath],
		substitute: bool,
	) -> Result<Vec<StorePath>> {
		self.request(Request::QueryValidPaths(generated::QueryValidPaths {
			paths: wire::texts(paths),
			substitute: (self.minor >= 27).then_some(u64::from(substitute)),
		}))
		.await?;
		parse_paths(&self.reader.recv(texts::deserialize).await?)
	}

	pub async fn query_path_info(&mut self, path: &StorePath) -> Result<Option<PathInfo>> {
		self.request(Request::QueryPathInfo(path.to_string()))
			.await?;
		match self.reader.recv(found::deserialize).await? {
			generated::Found::Missing => Ok(None),
			generated::Found::Default(_, info) => Ok(Some(unkeyed(path.clone(), info)?)),
		}
	}

	pub async fn add_temp_root(&mut self, path: &StorePath) -> Result<()> {
		self.request(Request::AddTempRoot(path.to_string())).await?;
		self.reader.recv(word::deserialize_bytes).await?;
		Ok(())
	}

	pub async fn add_temp_roots(&mut self, paths: &[StorePath]) -> Result<()> {
		if !self.has_feature(FEATURE_ADD_TEMP_ROOTS) {
			for path in paths {
				self.add_temp_root(path).await?;
			}
			return Ok(());
		}
		self.request(Request::AddTempRoots(wire::texts(paths)))
			.await?;
		self.reader.recv(word::deserialize_bytes).await?;
		Ok(())
	}

	pub async fn query_path_infos(&mut self, paths: &[StorePath]) -> Result<Vec<PathInfo>> {
		if !self.has_feature(FEATURE_QUERY_PATH_INFOS) {
			let mut out = Vec::new();
			for path in paths {
				if let Some(info) = self.query_path_info(path).await? {
					out.push(info);
				}
			}
			return Ok(out);
		}
		self.request(Request::QueryPathInfos(wire::texts(paths)))
			.await?;
		self.reader
			.recv(keyed_path_infos::deserialize)
			.await?
			.into_iter()
			.map(|keyed| unkeyed(parse_path(&keyed.path)?, keyed.info))
			.collect()
	}

	pub async fn query_active_builds(&mut self) -> Result<Vec<ActiveBuild>> {
		if !self.has_feature(FEATURE_QUERY_ACTIVE_BUILDS) {
			return Ok(Vec::new());
		}
		self.request(Request::QueryActiveBuilds).await?;
		let json = self.reader.recv(text::deserialize).await?;
		parse_active_builds(&json)
	}

	/// Asks, for a set of derived paths (`<drv>!<out>[,<out>]`, CLI's ^ is not supported), what this store would
	/// have to build versus what it could fetch.
	pub async fn query_missing(&mut self, targets: &[impl AsRef<str>]) -> Result<QueryMissing> {
		let targets = targets
			.iter()
			.map(|target| target.as_ref().to_owned())
			.collect();
		self.request(Request::QueryMissing(targets)).await?;
		let missing = self.reader.recv(missing::deserialize).await?;
		Ok(QueryMissing {
			will_build: parse_paths(&missing.will_build)?,
			will_substitute: parse_paths(&missing.will_substitute)?,
			unknown: parse_paths(&missing.unknown)?,
			download_size: missing.download_size,
			nar_size: missing.nar_size,
		})
	}

	pub async fn query_derivation_output_map(
		&mut self,
		drv_path: &DrvPath,
	) -> Result<Vec<(String, Option<StorePath>)>> {
		self.request(Request::QueryDerivationOutputMap(drv_path.to_string()))
			.await?;
		self.reader
			.recv(output_map::deserialize)
			.await?
			.into_iter()
			.map(|output| Ok((output.name, parse_opt_path(&output.path)?)))
			.collect()
	}

	pub async fn build_paths_with_results(
		&mut self,
		paths: &[impl AsRef<str>],
		mode: BuildMode,
	) -> Result<Vec<(String, BuildResult)>> {
		self.request(Request::BuildPathsWithResults(generated::BuildPaths {
			paths: paths.iter().map(|path| path.as_ref().to_owned()).collect(),
			mode: mode.to_wire(),
		}))
		.await?;
		let minor = self.minor;
		let results = self
			.reader
			.recv(|input| {
				keyed_build_results::deserialize(input, keyed_build_results::Args { minor: &minor })
			})
			.await?;
		Ok(results
			.into_iter()
			.map(|keyed| (keyed.path, keyed.result.into()))
			.collect())
	}

	pub async fn build_derivation(
		&mut self,
		drv_path: &DrvPath,
		drv: &BasicDerivation,
		mode: BuildMode,
	) -> Result<BuildResult> {
		self.request(Request::BuildDerivation(generated::BuildDerivation {
			path: drv_path.to_string(),
			derivation: derivation(drv),
			mode: mode.to_wire(),
		}))
		.await?;
		let minor = self.minor;
		let result = self
			.reader
			.recv(|input| {
				generated::build_result::deserialize(
					input,
					generated::build_result::Args { minor: &minor },
				)
			})
			.await?;
		Ok(result.into())
	}

	pub async fn nar_from_path(
		&mut self,
		path: &StorePath,
		nar_size: u64,
	) -> Result<Take<&mut Framed<R>>> {
		self.request(Request::NarFromPath(path.to_string())).await?;
		Ok((&mut self.reader).take(nar_size))
	}

	pub async fn add_to_store_nar<N: AsyncRead + Unpin>(
		&mut self,
		info: &PathInfo,
		nar: N,
		check_sigs: bool,
	) -> Result<()> {
		let writer = &mut self.writer;
		let request = Request::AddToStoreNar(generated::AddToStoreNar {
			path: info.path.to_string(),
			deriver: info
				.deriver
				.as_ref()
				.map(ToString::to_string)
				.unwrap_or_default(),
			nar_hash: info.nar_hash.clone(),
			references: wire::texts(&info.references),
			registration_time: info.registration_time,
			nar_size: info.nar_size,
			ultimate: u64::from(info.ultimate),
			sigs: info.sigs.clone(),
			ca: info.ca.clone().unwrap_or_default(),
			repair: 0,
			dont_check_sigs: u64::from(!check_sigs),
		});
		send(writer, |out| request::serialize(&request, out)).await?;
		writer.flush().await?;

		let reader = &mut self.reader;
		let logger = &mut self.logger;
		let minor = self.minor;

		let mut stderr = pin!(process_stderr(reader, minor, logger));
		let early = select! {
			res = stderr.as_mut() => Some(res),
			res = write_framed(writer, nar) => {
				res?;
				None
			}
		};
		match early {
			Some(res) => res,
			None => stderr.await,
		}
	}
}
