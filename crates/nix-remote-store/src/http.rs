use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use anyhow::{Context as _, Result, anyhow, bail};
use futures::{FutureExt as _, StreamExt as _, TryStreamExt as _};
use nix_daemon::{PathInfo, StoreRead, StoreReadFactory};
use nix_store_path::StorePath;
use reqwest::{Client, StatusCode};
use tokio::io::AsyncRead;

use crate::download::{Download, Patience, text};
use crate::narinfo::{Compression, NARINFO_CONCURRENCY, ParsedNarInfo, parse_narinfo};
use crate::netrc::{Credentials, Netrc};

#[derive(Default)]
struct Known {
	infos: HashMap<StorePath, PathInfo>,
	nars: HashMap<StorePath, (Compression, String)>,
	valid: HashSet<StorePath>,
}

#[derive(Clone)]
pub struct HttpCache {
	http: Client,
	/// Without HTTP/2, where one transfer that nobody reads stops all others on its connection.
	downloads: Client,
	pub(crate) patience: Patience,
	endpoint: String,
	credentials: Option<Credentials>,
	known: Arc<Mutex<Known>>,
	priority: i32,
}

impl HttpCache {
	pub async fn new(endpoint: &str, netrc: &Netrc) -> Result<Self> {
		let mut endpoint = endpoint.to_owned();
		if !endpoint.ends_with('/') {
			endpoint.push('/');
		}
		let url = reqwest::Url::parse(&endpoint).with_context(|| format!("parsing {endpoint}"))?;
		let credentials = url.host_str().and_then(|host| netrc.lookup(host));
		let client = || {
			Client::builder()
				.user_agent("fleet")
				.connect_timeout(Duration::from_secs(30))
				.tcp_keepalive(Duration::from_secs(30))
				.pool_idle_timeout(Duration::from_secs(30))
		};
		let building = || format!("building the http client for {endpoint}");
		let mut cache = Self {
			http: client().build().with_context(building)?,
			downloads: client().http1_only().build().with_context(building)?,
			patience: Patience::default(),
			endpoint,
			credentials,
			known: Arc::default(),
			priority: 0,
		};
		let what = format!("fetching nix-cache-info from {}", cache.endpoint());
		let request = cache.get(&cache.http, "nix-cache-info");
		let (status, info) = text(request, cache.patience, what.clone()).await?;
		if !status.is_success() {
			bail!("{what}: the server answered {status}");
		}
		for (name, value) in info.lines().filter_map(|line| line.split_once(':')) {
			if name == "Priority" {
				cache.priority = value.trim().parse().with_context(|| {
					format!("parsing the priority {value:?} of {}", cache.endpoint())
				})?;
			}
		}
		Ok(cache)
	}

	pub fn endpoint(&self) -> &str {
		self.endpoint.trim_end_matches('/')
	}

	pub fn priority(&self) -> i32 {
		self.priority
	}

	fn known(&self) -> MutexGuard<'_, Known> {
		self.known
			.lock()
			.expect("the known paths are never poisoned")
	}

	fn get(&self, client: &Client, file: &str) -> reqwest::RequestBuilder {
		let request = client.get(format!("{}{file}", self.endpoint));
		match &self.credentials {
			Some(credentials) => {
				request.basic_auth(&credentials.login, credentials.password.as_ref())
			}
			None => request,
		}
	}

	async fn narinfo(&self, path: &StorePath) -> Result<Option<ParsedNarInfo>> {
		let request = self.get(&self.http, &format!("{}.narinfo", path.hash_part()));
		let what = format!("fetching the narinfo of {path} from {}", self.endpoint());
		let (status, body) = text(request, self.patience, what.clone()).await?;
		// S3-backed caches answer 403 for keys that do not exist, so both mean "not here".
		if matches!(status, StatusCode::NOT_FOUND | StatusCode::FORBIDDEN) {
			return Ok(None);
		}
		if !status.is_success() {
			bail!("{what}: the server answered {status}");
		}
		parse_narinfo(path, &body).map(Some)
	}

	fn remember(&self, parsed: &ParsedNarInfo) {
		let mut known = self.known();
		if let Some(url) = &parsed.url {
			known
				.nars
				.insert(parsed.info.path.clone(), (parsed.compression, url.clone()));
		}
		known
			.infos
			.insert(parsed.info.path.clone(), parsed.info.clone());
		known.valid.insert(parsed.info.path.clone());
	}

	pub async fn query_valid(&self, paths: &[StorePath]) -> Result<Vec<StorePath>> {
		let mut valid = Vec::new();
		let ask: Vec<&StorePath> = {
			let known = self.known();
			paths
				.iter()
				.filter(|path| match known.valid.contains(*path) {
					true => {
						valid.push((*path).clone());
						false
					}
					false => true,
				})
				.collect()
		};

		let pending: Vec<_> = ask.iter().map(|path| self.narinfo(path)).collect();
		let fetched: Vec<Option<ParsedNarInfo>> = futures::stream::iter(pending)
			.buffer_unordered(NARINFO_CONCURRENCY)
			.try_collect()
			.await?;
		for parsed in fetched.into_iter().flatten() {
			self.remember(&parsed);
			valid.push(parsed.info.path.clone());
		}
		Ok(valid)
	}
}

impl StoreRead for HttpCache {
	async fn query_path_info(&mut self, path: &StorePath) -> Result<Option<PathInfo>> {
		let known = self.known().infos.get(path).cloned();
		if let Some(info) = known {
			return Ok(Some(info));
		}
		let Some(parsed) = self.narinfo(path).await? else {
			return Ok(None);
		};
		self.remember(&parsed);
		Ok(Some(parsed.info))
	}

	async fn query_path_infos(&mut self, paths: &[StorePath]) -> Result<Vec<PathInfo>> {
		let mut out = Vec::with_capacity(paths.len());
		let ask: Vec<&StorePath> = {
			let known = self.known();
			paths
				.iter()
				.filter(|path| match known.infos.get(*path) {
					Some(info) => {
						out.push(info.clone());
						false
					}
					None => true,
				})
				.collect()
		};
		if ask.is_empty() {
			return Ok(out);
		}

		let pending: Vec<_> = ask.iter().map(|path| self.narinfo(path)).collect();
		let fetched: Vec<Option<ParsedNarInfo>> = futures::stream::iter(pending)
			.buffer_unordered(NARINFO_CONCURRENCY)
			.try_collect()
			.await?;
		for parsed in fetched.into_iter().flatten() {
			self.remember(&parsed);
			out.push(parsed.info);
		}
		Ok(out)
	}

	async fn nar(&mut self, info: &PathInfo) -> Result<impl AsyncRead + Unpin + Send + '_> {
		let known = self.known().nars.get(&info.path).cloned();
		let (compression, url) = match known {
			Some(known) => known,
			None => {
				let parsed = self
					.narinfo(&info.path)
					.await?
					.ok_or_else(|| anyhow!("{} disappeared from {}", info.path, self.endpoint()))?;
				self.remember(&parsed);
				let url = parsed.url.ok_or_else(|| {
					anyhow!(
						"the narinfo of {} on {} has no URL",
						info.path,
						self.endpoint()
					)
				})?;
				(parsed.compression, url)
			}
		};

		let download = Download::start(
			self.get(&self.downloads, &url),
			self.patience,
			format!("fetching the nar of {} from {}", info.path, self.endpoint()),
			|response| async move { Ok(response.error_for_status()?) }.boxed(),
		)
		.await?;
		Ok(download.unpack(compression))
	}
}

impl StoreReadFactory for HttpCache {
	type Reader = HttpCache;

	async fn open(&self) -> Result<Self::Reader> {
		Ok(self.clone())
	}
}
