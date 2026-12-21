use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;
use std::{env, io};

use anyhow::{Context as _, Result, anyhow, bail};
use bytes::Bytes;
use futures::{SinkExt as _, StreamExt as _, TryStreamExt as _};
use nix_daemon::{Claims, PathInfo, StoreRead, StoreReadFactory, StoreWrite, StoreWriteFactory};
use nix_store_path::StorePath;
use reqwest::header::{HeaderMap, HeaderValue};
use reqwest::{Client, StatusCode};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt as _};
use tokio_util::io::StreamReader;
use tracing::debug;

use crate::narinfo::{Compression, NAR_STALL_TIMEOUT, NARINFO_CONCURRENCY, parse_narinfo};

pub const ENDPOINT_ENV: &str = "ATTIC_ENDPOINT";
pub const TOKEN_ENV: &str = "ATTIC_TOKEN";

const NAR_INFO_HEADER: &str = "X-Attic-Nar-Info";
const PREAMBLE_HEADER: &str = "X-Attic-Nar-Info-Preamble-Size";
const PREAMBLE_THRESHOLD: usize = 4 * 1024;
const MISSING_BATCH: usize = 500;
const CHUNK_SIZE: usize = 64 * 1024;

#[derive(Serialize)]
struct UploadPathNarInfo<'a> {
	cache: &'a str,
	store_path_hash: String,
	store_path: &'a StorePath,
	references: Vec<String>,
	system: Option<&'a str>,
	deriver: Option<String>,
	sigs: &'a [String],
	ca: Option<&'a str>,
	nar_hash: String,
	nar_size: u64,
}

#[derive(Serialize)]
struct GetMissingPathsRequest<'a> {
	cache: &'a str,
	store_path_hashes: Vec<String>,
}

#[derive(Deserialize)]
struct GetMissingPathsResponse {
	missing_paths: Vec<String>,
}

#[derive(Deserialize)]
struct ErrorResponse {
	error: String,
	message: String,
}

fn nar_hash(info: &PathInfo) -> String {
	if info.nar_hash.contains(':') {
		info.nar_hash.clone()
	} else {
		format!("sha256:{}", info.nar_hash)
	}
}

#[derive(Default)]
struct Known {
	infos: HashMap<StorePath, (PathInfo, Compression)>,
	valid: HashSet<StorePath>,
}

#[derive(Clone)]
pub struct AtticCache {
	http: Client,
	downloads: Client,
	endpoint: String,
	cache: String,
	known: Arc<Mutex<Known>>,
	/// Deduplication of concurrent uploads
	claims: Arc<Claims>,
}

impl AtticCache {
	pub fn new(endpoint: &str, cache: String, token: &str) -> Result<Self> {
		let mut endpoint = endpoint.to_owned();
		if !endpoint.ends_with('/') {
			endpoint.push('/');
		}

		let mut headers = HeaderMap::new();
		let mut auth = HeaderValue::from_str(&format!("bearer {token}"))
			.map_err(|_| anyhow!("attic token is not a valid header value"))?;
		auth.set_sensitive(true);
		headers.insert(reqwest::header::AUTHORIZATION, auth);

		let http = Client::builder()
			.user_agent("fleet")
			.default_headers(headers.clone())
			.connect_timeout(Duration::from_secs(30))
			// .read_timeout(Duration::from_secs(120))
			.tcp_keepalive(Duration::from_secs(30))
			.pool_idle_timeout(Duration::from_secs(30))
			.timeout(Duration::from_secs(30 * 60))
			.build()
			.context("building the attic http client")?;

		let downloads = Client::builder()
			.user_agent("fleet")
			.default_headers(headers)
			.connect_timeout(Duration::from_secs(30))
			.tcp_keepalive(Duration::from_secs(30))
			.pool_idle_timeout(Duration::from_secs(30))
			.read_timeout(NAR_STALL_TIMEOUT)
			.build()
			.context("building the attic download client")?;

		Ok(Self {
			http,
			downloads,
			endpoint,
			cache,
			known: Arc::default(),
			claims: Arc::new(Claims::default()),
		})
	}

	pub fn from_env(cache: String) -> Result<Self> {
		let endpoint =
			env::var(ENDPOINT_ENV).with_context(|| format!("{ENDPOINT_ENV} is not set"))?;
		let token = env::var(TOKEN_ENV).with_context(|| format!("{TOKEN_ENV} is not set"))?;
		Self::new(&endpoint, cache, &token)
	}

	fn known(&self) -> MutexGuard<'_, Known> {
		self.known
			.lock()
			.expect("the known paths are never poisoned")
	}

	fn url(&self, rest: &str) -> String {
		format!("{}{rest}", self.endpoint)
	}

	async fn missing_batch(&self, hashes: Vec<String>) -> Result<Vec<String>> {
		let response = self
			.http
			.post(self.url("_api/v1/get-missing-paths"))
			.timeout(Duration::from_secs(120))
			.json(&GetMissingPathsRequest {
				cache: &self.cache,
				store_path_hashes: hashes,
			})
			.send()
			.await
			.context("querying missing paths")?;
		let response = check(response).await?;
		let missing: GetMissingPathsResponse = response
			.json()
			.await
			.context("decoding the missing paths response")?;
		Ok(missing.missing_paths)
	}

	async fn narinfo(&self, path: &StorePath) -> Result<Option<(PathInfo, Compression)>> {
		let hash = path.hash_part();
		let response = self
			.http
			.get(self.url(&format!("{}/{hash}.narinfo", self.cache)))
			.timeout(Duration::from_secs(120))
			.send()
			.await
			.with_context(|| format!("fetching the narinfo of {path}"))?;
		if response.status() == StatusCode::NOT_FOUND {
			return Ok(None);
		}
		let response = check(response)
			.await
			.with_context(|| format!("fetching the narinfo of {path}"))?;
		let body = response
			.text()
			.await
			.with_context(|| format!("reading the narinfo of {path}"))?;
		let parsed = parse_narinfo(path, &body)?;
		Ok(Some((parsed.info, parsed.compression)))
	}

	pub async fn pin(&self, name: &str, path: &StorePath) -> Result<()> {
		let response = self
			.http
			.put(self.url(&format!("_api/v1/pins/{}/{name}", self.cache)))
			.json(&path)
			.send()
			.await
			.context("pinning a path")?;
		check(response).await?;
		Ok(())
	}
}

async fn check(response: reqwest::Response) -> Result<reqwest::Response> {
	let status = response.status();
	if status.is_success() {
		return Ok(response);
	}
	let body = response.text().await.unwrap_or_default();
	if let Ok(error) = serde_json::from_str::<ErrorResponse>(&body) {
		if status == StatusCode::UNAUTHORIZED {
			bail!(
				"attic rejected the token ({}): {}; note that a missing cache is also reported as unauthorized",
				error.error,
				error.message
			);
		}
		bail!("attic returned {}: {}", error.error, error.message);
	}
	bail!("attic returned {status}: {body}");
}

impl StoreRead for AtticCache {
	async fn query_path_info(&mut self, path: &StorePath) -> Result<Option<PathInfo>> {
		let known = self.known().infos.get(path).cloned();
		if let Some((info, _)) = known {
			return Ok(Some(info));
		}
		let Some((info, compression)) = self.narinfo(path).await? else {
			return Ok(None);
		};
		self.known()
			.infos
			.insert(info.path.clone(), (info.clone(), compression));
		Ok(Some(info))
	}

	// Attic doesn't support batching of narinfo query, and default impl is sequential, we can just do parallel requests
	// instead.
	async fn query_path_infos(&mut self, paths: &[StorePath]) -> Result<Vec<PathInfo>> {
		let mut out = Vec::with_capacity(paths.len());
		let ask: Vec<&StorePath> = {
			let known = self.known();
			paths
				.iter()
				.filter(|path| match known.infos.get(*path) {
					Some((info, _)) => {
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

		let here = &*self;
		let pending: Vec<_> = ask.iter().map(|path| here.narinfo(path)).collect();
		let fetched: Vec<Option<(PathInfo, Compression)>> = futures::stream::iter(pending)
			.buffer_unordered(NARINFO_CONCURRENCY)
			.try_collect()
			.await?;

		let mut known = self.known();
		for (info, compression) in fetched.into_iter().flatten() {
			known
				.infos
				.insert(info.path.clone(), (info.clone(), compression));
			out.push(info);
		}
		Ok(out)
	}

	async fn nar(&mut self, info: &PathInfo) -> Result<impl AsyncRead + Unpin + Send + '_> {
		let known = self
			.known()
			.infos
			.get(&info.path)
			.map(|(_, compression)| *compression);
		let compression = match known {
			Some(compression) => compression,
			None => {
				self.narinfo(&info.path)
					.await?
					.ok_or_else(|| anyhow!("{} disappeared from the cache", info.path))?
					.1
			}
		};

		let hash = info.path.hash_part();
		let response = self
			.downloads
			.get(self.url(&format!("{}/nar/{hash}.nar", self.cache)))
			.send()
			.await
			.with_context(|| format!("fetching the nar of {}", info.path))?;
		let response = check(response)
			.await
			.with_context(|| format!("fetching the nar of {}", info.path))?;

		let body = StreamReader::new(response.bytes_stream().map_err(io::Error::other));
		Ok(compression.decode(body))
	}
}

impl StoreWrite for AtticCache {
	async fn query_valid(&mut self, paths: &[StorePath]) -> Result<Vec<StorePath>> {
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
		if ask.is_empty() {
			return Ok(valid);
		}

		let mut missing = Vec::new();
		for batch in ask.chunks(MISSING_BATCH) {
			let hashes = batch.iter().map(|path| path.hash_part()).collect();
			missing.extend(self.missing_batch(hashes).await?);
		}
		let missing = missing
			.into_iter()
			.collect::<std::collections::HashSet<_>>();
		let mut known = self.known();
		for path in ask {
			if !missing.contains(&path.hash_part()) {
				known.valid.insert(path.clone());
				valid.push(path.clone());
			}
		}
		Ok(valid)
	}

	async fn add(&mut self, info: &PathInfo, mut nar: impl AsyncRead + Unpin + Send) -> Result<()> {
		let references = info
			.references
			.iter()
			.map(|reference| reference.base_name().to_string())
			.collect::<Vec<_>>();
		let narinfo = UploadPathNarInfo {
			cache: &self.cache,
			store_path_hash: info.path.hash_part(),
			store_path: &info.path,
			references,
			system: None,
			deriver: info
				.deriver
				.as_ref()
				.map(|deriver| deriver.base_name().to_string()),
			sigs: &info.sigs,
			ca: info.ca.as_deref(),
			nar_hash: nar_hash(info),
			nar_size: info.nar_size,
		};
		let encoded = serde_json::to_vec(&narinfo).context("encoding the attic narinfo")?;

		let mut request = self.http.put(self.url("_api/v1/upload-path"));
		let preamble = if encoded.len() >= PREAMBLE_THRESHOLD {
			request = request.header(PREAMBLE_HEADER, encoded.len());
			Some(Bytes::from(encoded))
		} else {
			let value = HeaderValue::from_bytes(&encoded)
				.map_err(|_| anyhow!("the attic narinfo is not a valid header value"))?;
			request = request.header(NAR_INFO_HEADER, value);
			None
		};

		let (mut tx, rx) = futures::channel::mpsc::channel::<Result<Bytes, io::Error>>(4);
		let request = request.body(reqwest::Body::wrap_stream(rx)).send();

		let pump = async move {
			if let Some(preamble) = preamble
				&& tx.send(Ok(preamble)).await.is_err()
			{
				return;
			}
			let mut buf = vec![0u8; CHUNK_SIZE];
			loop {
				let read = match nar.read(&mut buf).await {
					Ok(0) => break,
					Ok(read) => read,
					Err(e) => {
						let _ = tx.send(Err(e)).await;
						return;
					}
				};
				if tx
					.send(Ok(Bytes::copy_from_slice(&buf[..read])))
					.await
					.is_err()
				{
					return;
				}
			}
		};

		let (_, response) = tokio::join!(pump, request);
		let response = response.with_context(|| format!("uploading {}", info.path))?;
		let response = check(response)
			.await
			.with_context(|| format!("uploading {}", info.path))?;
		debug!("uploaded {}", info.path);
		let _ = response.bytes().await;
		self.known().valid.insert(info.path.clone());
		Ok(())
	}
}

impl StoreReadFactory for AtticCache {
	type Reader = AtticCache;

	async fn open(&self) -> Result<Self::Reader> {
		Ok(self.clone())
	}
}

impl StoreWriteFactory for AtticCache {
	type Writer = AtticCache;

	async fn open(&self) -> Result<Self::Writer> {
		Ok(self.clone())
	}

	fn claims(&self) -> Option<&Claims> {
		Some(&self.claims)
	}

	// Attic takes nars in any order and never checks that references are present.
	fn ordered(&self) -> bool {
		false
	}
}
