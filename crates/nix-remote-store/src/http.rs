use std::collections::{HashMap, HashSet};
use std::io;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use anyhow::{Context as _, Result, anyhow};
use futures::{StreamExt as _, TryStreamExt as _};
use nix_daemon::{PathInfo, StoreRead, StoreReadFactory};
use nix_store_path::StorePath;
use reqwest::{Client, StatusCode};
use tokio::io::AsyncRead;
use tokio_util::io::StreamReader;

use crate::narinfo::{
	Compression, NAR_STALL_TIMEOUT, NARINFO_CONCURRENCY, ParsedNarInfo, parse_narinfo,
};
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
		let http = Client::builder()
			.user_agent("fleet")
			.connect_timeout(Duration::from_secs(30))
			.tcp_keepalive(Duration::from_secs(30))
			.pool_idle_timeout(Duration::from_secs(30))
			.read_timeout(NAR_STALL_TIMEOUT)
			.build()
			.with_context(|| format!("building the http client for {endpoint}"))?;
		let mut cache = Self {
			http,
			endpoint,
			credentials,
			known: Arc::default(),
			priority: 0,
		};
		let info = cache
			.get(format!("{}nix-cache-info", cache.endpoint))
			.timeout(Duration::from_secs(30))
			.send()
			.await
			.and_then(|response| response.error_for_status())
			.with_context(|| format!("fetching nix-cache-info from {}", cache.endpoint()))?
			.text()
			.await
			.with_context(|| format!("reading nix-cache-info from {}", cache.endpoint()))?;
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

	fn get(&self, url: String) -> reqwest::RequestBuilder {
		let request = self.http.get(url);
		match &self.credentials {
			Some(credentials) => {
				request.basic_auth(&credentials.login, credentials.password.as_ref())
			}
			None => request,
		}
	}

	async fn narinfo(&self, path: &StorePath) -> Result<Option<ParsedNarInfo>> {
		let hash = path.hash_part();
		let response = self
			.get(format!("{}{hash}.narinfo", self.endpoint))
			.timeout(Duration::from_secs(120))
			.send()
			.await
			.with_context(|| format!("fetching the narinfo of {path} from {}", self.endpoint()))?;
		// S3-backed caches answer 403 for keys that do not exist, so both mean "not here".
		if matches!(
			response.status(),
			StatusCode::NOT_FOUND | StatusCode::FORBIDDEN
		) {
			return Ok(None);
		}
		let response = response
			.error_for_status()
			.with_context(|| format!("fetching the narinfo of {path} from {}", self.endpoint()))?;
		let body = response
			.text()
			.await
			.with_context(|| format!("reading the narinfo of {path}"))?;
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

		let response = self
			.get(format!("{}{url}", self.endpoint))
			.send()
			.await
			.with_context(|| {
				format!("fetching the nar of {} from {}", info.path, self.endpoint())
			})?;
		let response = response.error_for_status().with_context(|| {
			format!("fetching the nar of {} from {}", info.path, self.endpoint())
		})?;

		let body = StreamReader::new(response.bytes_stream().map_err(io::Error::other));
		Ok(compression.decode(body))
	}
}

impl StoreReadFactory for HttpCache {
	type Reader = HttpCache;

	async fn open(&self) -> Result<Self::Reader> {
		Ok(self.clone())
	}
}
