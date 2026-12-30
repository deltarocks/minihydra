use std::sync::Arc;

use anyhow::{Context as _, Result, anyhow};
use nix_daemon::{PathInfo, StoreRead as _, StoreReadFactory};
use nix_remote_store::{AtticCache, HttpCache};
use nix_store_path::StorePath;
use tokio::sync::Semaphore;

use crate::builder::Builder;
use crate::estimate::Forecast;
use crate::history::History;
use crate::knowledge::{Knowledge, Site};
use crate::log::LogSink;
use crate::pool::{BuilderId, Pool};
use crate::schedule::{CacheMode, HydraOpts};
use crate::store::{BuilderConn, BuilderStore};

pub(crate) struct Fleet {
	pub builders: Pool,
	pub local: BuilderStore,
	pub attic: Option<AtticCache>,
	pub substituters: Vec<HttpCache>,
	pub opts: HydraOpts,
	pub knowledge: Knowledge,
	pub history: History,
	pub forecast: Forecast,
	pub uploads: Arc<Semaphore>,
	pub logs: Option<Arc<dyn LogSink>>,
}

impl Fleet {
	pub fn builder(&self, id: BuilderId) -> Result<Arc<Builder>> {
		Ok(self.builders.get(id)?)
	}

	pub fn attic_uploading(&self) -> Option<&AtticCache> {
		self.attic.as_ref().filter(|_| self.opts.cache.uploads())
	}

	pub fn attic_transport(&self) -> Option<&AtticCache> {
		self.attic
			.as_ref()
			.filter(|_| self.opts.cache == CacheMode::Transport)
	}

	pub async fn infos_at(
		&self,
		site: Site,
		paths: &[StorePath],
		local_conn: &mut Option<BuilderConn>,
	) -> Result<Vec<PathInfo>> {
		match site {
			Site::Builder(id) => {
				let builder = self.builder(id)?;
				let mut conn = builder.take_conn().await?;
				let infos = conn.query_path_infos(paths).await.with_context(|| {
					format!("describing {} paths on {}", paths.len(), builder.name)
				})?;
				builder.put_conn(conn).await;
				Ok(infos)
			}
			Site::Local => {
				let mut conn = match local_conn.take() {
					Some(conn) => conn,
					None => StoreReadFactory::open(&self.local)
						.await
						.context("connecting to the local nix daemon")?,
				};
				let infos = conn.query_path_infos(paths).await.with_context(|| {
					format!("describing {} paths in the local store", paths.len())
				})?;
				*local_conn = Some(conn);
				Ok(infos)
			}
			Site::Attic => {
				let attic = self
					.attic
					.as_ref()
					.ok_or_else(|| anyhow!("no cache is configured"))?;
				let mut conn = StoreReadFactory::open(attic)
					.await
					.context("connecting to attic")?;
				conn.query_path_infos(paths)
					.await
					.with_context(|| format!("describing {} paths in attic", paths.len()))
			}
			Site::Substituter(index) => {
				let cache = &self.substituters[index];
				let mut conn = StoreReadFactory::open(cache)
					.await
					.with_context(|| format!("connecting to {}", cache.endpoint()))?;
				conn.query_path_infos(paths).await.with_context(|| {
					format!("describing {} paths in {}", paths.len(), cache.endpoint())
				})
			}
		}
	}
}
