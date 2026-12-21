use std::collections::HashSet;
use std::sync::Mutex;

use anyhow::{Context as _, Result, anyhow};
use futures::{StreamExt as _, TryStreamExt as _};
use nix_daemon::StoreReadFactory;
use nix_store_path::StorePath;
use tokio::time::timeout;

use crate::builder::{PROBE_CONCURRENCY, ROOT_TIMEOUT, VALID_BATCH};
use crate::store::{BuilderConn, BuilderStore, valid_chunk};

pub(crate) struct Target<'a> {
	pub name: &'a str,
	pub store: &'a BuilderStore,
	present: Mutex<HashSet<StorePath>>,
	roots: tokio::sync::Mutex<BuilderConn>,
}

impl<'a> Target<'a> {
	pub async fn connect(name: &'a str, store: &'a BuilderStore) -> Result<Self> {
		let roots = StoreReadFactory::open(store)
			.await
			.with_context(|| format!("connecting to the store of {name}"))?;
		Ok(Self {
			name,
			store,
			present: Mutex::new(HashSet::new()),
			roots: tokio::sync::Mutex::new(roots),
		})
	}

	pub async fn probe(&self, paths: &[StorePath]) -> Result<usize> {
		if paths.is_empty() {
			return Ok(0);
		}
		let queries: Vec<_> = paths
			.chunks(VALID_BATCH)
			.map(|chunk| valid_chunk(self.store, chunk))
			.collect();
		let chunks = futures::stream::iter(queries)
			.buffer_unordered(PROBE_CONCURRENCY)
			.try_collect::<Vec<_>>()
			.await
			.with_context(|| format!("asking {} which paths it has", self.name))?;
		let present: Vec<StorePath> = chunks.into_iter().flatten().collect();
		self.root(&present).await?;
		let count = present.len();
		self.present.lock().expect("poison").extend(present);
		Ok(count)
	}

	pub fn has(&self, path: &StorePath) -> bool {
		self.present.lock().expect("poison").contains(path)
	}

	pub fn held(&self, paths: &[StorePath]) -> Vec<StorePath> {
		let present = self.present.lock().expect("poison");
		paths
			.iter()
			.filter(|path| present.contains(*path))
			.cloned()
			.collect()
	}

	async fn root(&self, paths: &[StorePath]) -> Result<()> {
		let mut conn = self.roots.lock().await;
		for chunk in paths.chunks(VALID_BATCH) {
			timeout(ROOT_TIMEOUT, conn.add_temp_roots(chunk))
				.await
				.map_err(|_| anyhow!("rooting on {} timed out", self.name))?
				.with_context(|| format!("rooting {} paths on {}", chunk.len(), self.name))?;
		}
		Ok(())
	}
}
