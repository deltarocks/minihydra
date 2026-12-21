use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Result, bail};
use nix_store_path::{StoreDir, StorePath};
use tokio::io::{AsyncRead, AsyncReadExt as _};

use crate::copy::Claims;
use crate::factory::{StoreReadFactory, StoreWriteFactory};
use crate::path_info::PathInfo;
use crate::store::{StoreRead, StoreWrite};

pub fn path(name: &str) -> StorePath {
	StorePath::new(StoreDir::Nix, [0; 20], name).expect("a valid store path name")
}

pub fn info(path: &StorePath, references: &[&StorePath], nar_size: u64) -> PathInfo {
	PathInfo {
		path: path.clone(),
		deriver: None,
		nar_hash: format!("sha256:{path}"),
		references: references.iter().map(|r| (*r).clone()).collect(),
		registration_time: 0,
		nar_size,
		ultimate: false,
		sigs: Vec::new(),
		ca: None,
	}
}

#[derive(Default)]
pub struct MemState {
	pub paths: Mutex<HashMap<StorePath, PathInfo>>,
	pub adds: Mutex<HashMap<StorePath, usize>>,
	pub fail_next_add: Mutex<HashMap<StorePath, usize>>,
	pub add_delay: Mutex<HashMap<StorePath, Duration>>,
	pub hidden: Mutex<HashSet<StorePath>>,
	pub active_adds: AtomicUsize,
	pub peak_adds: AtomicUsize,
}

#[derive(Clone)]
pub struct MemStore {
	pub state: Arc<MemState>,
	claims: Arc<Claims>,
	ordered: bool,
}

impl Default for MemStore {
	fn default() -> Self {
		Self {
			state: Arc::default(),
			claims: Arc::default(),
			ordered: true,
		}
	}
}

impl MemStore {
	pub fn unordered() -> Self {
		Self {
			ordered: false,
			..Self::default()
		}
	}

	pub fn insert(&self, info: PathInfo) {
		self.state
			.paths
			.lock()
			.expect("lock")
			.insert(info.path.clone(), info);
	}

	pub fn adds(&self, path: &StorePath) -> usize {
		self.state
			.adds
			.lock()
			.expect("lock")
			.get(path)
			.copied()
			.unwrap_or(0)
	}

	pub fn has(&self, path: &StorePath) -> bool {
		self.state.paths.lock().expect("lock").contains_key(path)
	}

	pub fn get(&self, path: &StorePath) -> Option<PathInfo> {
		self.state.paths.lock().expect("lock").get(path).cloned()
	}

	pub fn fail_next_add(&self, path: &StorePath, times: usize) {
		self.state
			.fail_next_add
			.lock()
			.expect("lock")
			.insert(path.clone(), times);
	}

	pub fn delay_add(&self, path: &StorePath, delay: Duration) {
		self.state
			.add_delay
			.lock()
			.expect("lock")
			.insert(path.clone(), delay);
	}
}

impl StoreRead for MemStore {
	async fn query_path_info(&mut self, path: &StorePath) -> Result<Option<PathInfo>> {
		Ok(self.state.paths.lock().expect("lock").get(path).cloned())
	}

	async fn nar(&mut self, info: &PathInfo) -> Result<impl AsyncRead + Unpin + Send + '_> {
		if !self.has(&info.path) {
			bail!("{} is not in the source store", info.path);
		}
		Ok(tokio::io::repeat(0).take(info.nar_size))
	}
}

impl StoreWrite for MemStore {
	async fn query_valid(&mut self, paths: &[StorePath]) -> Result<Vec<StorePath>> {
		let known = self.state.paths.lock().expect("lock");
		let hidden = self.state.hidden.lock().expect("lock");
		Ok(paths
			.iter()
			.filter(|path| known.contains_key(*path) && !hidden.contains(*path))
			.cloned()
			.collect())
	}

	async fn add(&mut self, info: &PathInfo, mut nar: impl AsyncRead + Unpin + Send) -> Result<()> {
		let active = self.state.active_adds.fetch_add(1, Ordering::SeqCst) + 1;
		self.state.peak_adds.fetch_max(active, Ordering::SeqCst);
		let _guard = scopeguard::guard(&self.state.active_adds, |active| {
			active.fetch_sub(1, Ordering::SeqCst);
		});
		let delay = self
			.state
			.add_delay
			.lock()
			.expect("lock")
			.get(&info.path)
			.copied();
		if let Some(delay) = delay {
			tokio::time::sleep(delay).await;
		}
		let mut sink = tokio::io::sink();
		tokio::io::copy(&mut nar, &mut sink).await?;
		*self
			.state
			.adds
			.lock()
			.expect("lock")
			.entry(info.path.clone())
			.or_default() += 1;
		{
			let mut failures = self.state.fail_next_add.lock().expect("lock");
			if let Some(left) = failures.get_mut(&info.path)
				&& *left > 0
			{
				*left -= 1;
				bail!("injected failure adding {}", info.path);
			}
		}
		if self.ordered {
			let known = self.state.paths.lock().expect("lock");
			for reference in &info.references {
				if reference != &info.path && !known.contains_key(reference) {
					bail!("{} was added before its reference {reference}", info.path);
				}
			}
		}
		self.insert(info.clone());
		Ok(())
	}
}

impl StoreReadFactory for MemStore {
	type Reader = MemStore;

	async fn open(&self) -> Result<MemStore> {
		Ok(self.clone())
	}
}

impl StoreWriteFactory for MemStore {
	type Writer = MemStore;

	async fn open(&self) -> Result<MemStore> {
		Ok(self.clone())
	}

	fn claims(&self) -> Option<&Claims> {
		Some(&self.claims)
	}

	fn ordered(&self) -> bool {
		self.ordered
	}
}
