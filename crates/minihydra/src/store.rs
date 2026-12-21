use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use anyhow::{Result, anyhow};
use nix_daemon::{
	BasicDerivation, BuildMode, BuildResult, Claims, Client, Logger, PathInfo, StoreRead,
	StoreReadFactory, StoreWrite, StoreWriteFactory, Trust, UnixDaemon,
};
use nix_remote_store::{NixClientStream, RemoteStore};
use nix_store_path::{DrvPath, StorePath};
use tokio::io::AsyncRead;
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};
use tokio::sync::Semaphore;

pub type LocalClient = Client<OwnedReadHalf, OwnedWriteHalf>;

type PathInfoCache = Arc<Mutex<HashMap<StorePath, PathInfo>>>;

const MAX_CONNECTIONS: usize = 24;
const MAX_LOCAL_CONNECTIONS: usize = 96;
const SEED_BANDWIDTH: f64 = 128.0 * 1024.0 * 1024.0;
const OBSERVABLE_BYTES: u64 = 8 * 1024 * 1024;
const BANDWIDTH_WEIGHT: f64 = 0.3;

pub(crate) const NEGATIVE_TTL: (&str, &str) = ("narinfo-cache-negative-ttl", "0");

pub(crate) async fn valid_chunk(
	store: &BuilderStore,
	chunk: &[StorePath],
) -> Result<Vec<StorePath>> {
	let mut conn = StoreReadFactory::open(store).await?;
	conn.query_valid_paths(chunk, false).await
}

pub struct BuilderStore {
	kind: StoreKind,
	infos: PathInfoCache,
	conns: Arc<Semaphore>,
	claims: Arc<Claims>,
	bandwidth: Mutex<f64>,
}

enum StoreKind {
	Local(UnixDaemon),
	Remote(RemoteStore),
	#[cfg(test)]
	Fake(Arc<crate::testing::FakeDaemon>),
}

impl BuilderStore {
	pub fn local(store: UnixDaemon) -> Self {
		Self {
			kind: StoreKind::Local(store),
			infos: PathInfoCache::default(),
			conns: Arc::new(Semaphore::new(MAX_LOCAL_CONNECTIONS)),
			claims: Arc::new(Claims::default()),
			bandwidth: Mutex::new(SEED_BANDWIDTH),
		}
	}

	pub fn remote(store: RemoteStore) -> Self {
		Self {
			kind: StoreKind::Remote(store),
			infos: PathInfoCache::default(),
			conns: Arc::new(Semaphore::new(MAX_CONNECTIONS)),
			claims: Arc::new(Claims::default()),
			bandwidth: Mutex::new(SEED_BANDWIDTH),
		}
	}

	#[cfg(test)]
	pub(crate) fn fake(daemon: Arc<crate::testing::FakeDaemon>) -> Self {
		Self {
			kind: StoreKind::Fake(daemon),
			infos: PathInfoCache::default(),
			conns: Arc::new(Semaphore::new(MAX_CONNECTIONS)),
			claims: Arc::new(Claims::default()),
			bandwidth: Mutex::new(SEED_BANDWIDTH),
		}
	}

	pub fn is_local(&self) -> bool {
		matches!(self.kind, StoreKind::Local(_))
	}

	pub fn budget(&self) -> Arc<Semaphore> {
		self.conns.clone()
	}

	pub fn claims(&self) -> &Claims {
		&self.claims
	}

	pub fn claims_shared(&self) -> Arc<Claims> {
		self.claims.clone()
	}

	pub fn bandwidth(&self) -> f64 {
		*self.bandwidth.lock().expect("poison")
	}

	pub fn observe_bandwidth(&self, bytes: u64, secs: f64) {
		if bytes < OBSERVABLE_BYTES || secs <= 0.0 {
			return;
		}
		let observed = bytes as f64 / secs;
		let mut bandwidth = self.bandwidth.lock().expect("poison");
		*bandwidth = *bandwidth * (1.0 - BANDWIDTH_WEIGHT) + observed * BANDWIDTH_WEIGHT;
	}
}

pub enum BuilderConn {
	Local(LocalClient, PathInfoCache),
	Remote(NixClientStream, PathInfoCache),
	#[cfg(test)]
	Fake(crate::testing::FakeConn, PathInfoCache),
}

impl BuilderConn {
	fn infos(&self) -> &PathInfoCache {
		match self {
			BuilderConn::Local(_, infos) | BuilderConn::Remote(_, infos) => infos,
			#[cfg(test)]
			BuilderConn::Fake(_, infos) => infos,
		}
	}

	fn cached(&self, paths: &[StorePath]) -> (Vec<PathInfo>, Vec<StorePath>) {
		let cache = self.infos().lock().expect("poison");
		let mut known = Vec::new();
		let mut ask = Vec::new();
		for path in paths {
			match cache.get(path) {
				Some(info) => known.push(info.clone()),
				None => ask.push(path.clone()),
			}
		}
		(known, ask)
	}

	fn cached_one(&self, path: &StorePath) -> Option<PathInfo> {
		self.infos().lock().expect("poison").get(path).cloned()
	}

	fn remember(&self, infos: &[PathInfo]) {
		let mut cache = self.infos().lock().expect("poison");
		for info in infos {
			cache.insert(info.path.clone(), info.clone());
		}
	}
}

macro_rules! delegate {
	($self:expr, $conn:ident => $body:expr) => {
		match $self {
			BuilderConn::Local($conn, _) => $body,
			BuilderConn::Remote($conn, _) => $body,
			#[cfg(test)]
			BuilderConn::Fake($conn, _) => $body,
		}
	};
}

impl BuilderConn {
	pub fn trust(&self) -> Trust {
		delegate!(self, conn => conn.trust())
	}

	pub fn set_logger(&mut self, logger: Logger) {
		delegate!(self, conn => conn.set_logger(logger))
	}

	pub async fn set_options_with(&mut self, overrides: &[(&str, &str)]) -> Result<()> {
		delegate!(self, conn => Ok(conn.set_options_with(overrides).await?))
	}

	pub async fn query_valid_paths(
		&mut self,
		paths: &[StorePath],
		substitute: bool,
	) -> Result<Vec<StorePath>> {
		delegate!(self, conn => Ok(conn.query_valid_paths(paths, substitute).await?))
	}

	pub async fn partition_valid(
		&mut self,
		paths: &[StorePath],
		substitute: bool,
	) -> Result<(Vec<StorePath>, Vec<StorePath>)> {
		let valid: std::collections::HashSet<StorePath> = self
			.query_valid_paths(paths, substitute)
			.await?
			.into_iter()
			.collect();
		Ok(paths.iter().cloned().partition(|path| valid.contains(path)))
	}

	pub async fn add_temp_roots(&mut self, paths: &[StorePath]) -> Result<()> {
		delegate!(self, conn => Ok(conn.add_temp_roots(paths).await?))
	}

	pub async fn query_derivation_output_map(
		&mut self,
		drv_path: &DrvPath,
	) -> Result<Vec<(String, Option<StorePath>)>> {
		delegate!(self, conn => Ok(conn.query_derivation_output_map(drv_path).await?))
	}

	pub async fn build(
		&mut self,
		drv_path: &DrvPath,
		drv: &BasicDerivation,
		outputs: &[String],
		mode: BuildMode,
	) -> Result<BuildResult> {
		match self {
			BuilderConn::Local(conn, _) => {
				let target = format!("{drv_path}!{}", outputs.join(","));
				conn.build_paths_with_results(&[target], mode)
					.await?
					.into_iter()
					.next()
					.map(|(_, result)| result)
					.ok_or_else(|| {
						anyhow!("the local daemon returned no build result for {drv_path}")
					})
			}
			BuilderConn::Remote(conn, _) => Ok(conn.build_derivation(drv_path, drv, mode).await?),
			#[cfg(test)]
			BuilderConn::Fake(conn, _) => conn.build_derivation(drv_path, drv, mode).await,
		}
	}
}

impl StoreRead for BuilderConn {
	async fn query_path_info(&mut self, path: &StorePath) -> Result<Option<PathInfo>> {
		if let Some(info) = self.cached_one(path) {
			return Ok(Some(info));
		}
		let info: Option<PathInfo> =
			delegate!(self, conn => StoreRead::query_path_info(conn, path).await)?;
		if let Some(info) = &info {
			self.remember(std::slice::from_ref(info));
		}
		Ok(info)
	}

	async fn query_path_infos(&mut self, paths: &[StorePath]) -> Result<Vec<PathInfo>> {
		let (mut known, ask) = self.cached(paths);
		if ask.is_empty() {
			return Ok(known);
		}
		let fresh: Vec<PathInfo> =
			delegate!(self, conn => StoreRead::query_path_infos(conn, &ask).await)?;
		self.remember(&fresh);
		known.extend(fresh);
		Ok(known)
	}

	async fn nar(&mut self, info: &PathInfo) -> Result<impl AsyncRead + Unpin + Send + '_> {
		Ok(match self {
			BuilderConn::Local(conn, _) => Box::new(StoreRead::nar(conn, info).await?)
				as Box<dyn AsyncRead + Unpin + Send + '_>,
			BuilderConn::Remote(conn, _) => Box::new(StoreRead::nar(conn, info).await?),
			#[cfg(test)]
			BuilderConn::Fake(conn, _) => Box::new(StoreRead::nar(conn, info).await?),
		})
	}
}

impl StoreWrite for BuilderConn {
	async fn query_valid(&mut self, paths: &[StorePath]) -> Result<Vec<StorePath>> {
		delegate!(self, conn => StoreWrite::query_valid(conn, paths).await)
	}

	async fn add(&mut self, info: &PathInfo, nar: impl AsyncRead + Unpin + Send) -> Result<()> {
		match self {
			BuilderConn::Local(conn, _) => Ok(conn.add_to_store_nar(info, nar, false).await?),
			BuilderConn::Remote(conn, _) => Ok(conn.add_to_store_nar(info, nar, false).await?),
			#[cfg(test)]
			BuilderConn::Fake(conn, _) => StoreWrite::add(conn, info, nar).await,
		}
	}
}

impl BuilderStore {
	async fn connect(&self) -> Result<BuilderConn> {
		let infos = self.infos.clone();
		Ok(match &self.kind {
			StoreKind::Local(store) => {
				BuilderConn::Local(StoreReadFactory::open(store).await?, infos)
			}
			StoreKind::Remote(store) => {
				BuilderConn::Remote(StoreReadFactory::open(store).await?, infos)
			}
			#[cfg(test)]
			StoreKind::Fake(daemon) => BuilderConn::Fake(crate::testing::FakeConn::new(daemon), infos),
		})
	}
}

impl StoreReadFactory for BuilderStore {
	type Reader = BuilderConn;

	async fn open(&self) -> Result<BuilderConn> {
		self.connect().await
	}
}

impl StoreWriteFactory for BuilderStore {
	type Writer = BuilderConn;

	async fn open(&self) -> Result<BuilderConn> {
		self.connect().await
	}

	fn claims(&self) -> Option<&Claims> {
		Some(&self.claims)
	}
}
