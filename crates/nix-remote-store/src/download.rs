use std::io;
use std::pin::Pin;
use std::time::Duration;

use anyhow::{Context as _, Error, Result, anyhow, bail};
use bytes::{Bytes, BytesMut};
use futures::future::BoxFuture;
use futures::stream::{Stream, try_unfold, unfold};
use reqwest::header::{CONTENT_RANGE, ETAG, HeaderValue, IF_RANGE, RANGE};
use reqwest::{RequestBuilder, Response, StatusCode};
use tokio::io::{AsyncRead, AsyncReadExt as _};
use tokio::sync::mpsc;
use tokio::task::{AbortHandle, spawn};
use tokio::time::{sleep, timeout};
use tokio_util::io::StreamReader;
use tracing::{Instrument as _, Span, debug};

use crate::narinfo::Compression;

const CHUNK: usize = 256 * 1024;
const CHUNKS_AHEAD: usize = 4;

#[derive(Debug, Clone, Copy)]
pub(crate) struct Patience {
	pub(crate) idle: Duration,
	pub(crate) tries: u32,
	pub(crate) delay: Duration,
}

impl Default for Patience {
	fn default() -> Self {
		Self {
			idle: Duration::from_secs(30),
			tries: 6,
			delay: Duration::from_millis(500),
		}
	}
}

/// Turns an answer that is not a success into an error.
pub(crate) type Check = fn(Response) -> BoxFuture<'static, Result<Response>>;

struct Tries {
	patience: Patience,
	failed: u32,
	what: String,
}

impl Tries {
	/// Waits before the next try, or gives up. The span of the transfer says that it is a retry.
	async fn failed(&mut self, error: Error) -> Result<()> {
		self.failed += 1;
		let Patience { tries, delay, .. } = self.patience;
		if self.failed >= tries {
			return Err(error.context(format!("{} failed {tries} times", self.what)));
		}
		let next = format!("try {} of {tries}: {}", self.failed + 1, error.root_cause());
		debug!("{}, {next}", self.what);
		Span::current().record("retry", &next);
		sleep(delay * 2u32.pow(self.failed - 1)).await;
		Ok(())
	}

	fn succeeded(&mut self) {
		if self.failed != 0 {
			self.failed = 0;
			Span::current().record("retry", "");
		}
	}

	async fn within<T>(&self, work: impl Future<Output = reqwest::Result<T>>) -> Result<T> {
		let idle = self.patience.idle;
		match timeout(idle, work).await {
			Ok(done) => Ok(done?),
			Err(_) => bail!("no data for {} s", idle.as_secs_f64()),
		}
	}
}

fn transient(status: StatusCode) -> bool {
	status.is_server_error()
		|| matches!(
			status,
			StatusCode::REQUEST_TIMEOUT | StatusCode::TOO_MANY_REQUESTS
		)
}

/// Fetches something small, such as a narinfo.
pub(crate) async fn text(
	request: RequestBuilder,
	patience: Patience,
	what: String,
) -> Result<(StatusCode, String)> {
	let mut tries = Tries {
		patience,
		failed: 0,
		what,
	};
	loop {
		let request = request.try_clone().expect("the request has no body");
		let fetched = tries.within(async {
			let response = request.send().await?;
			Ok((response.status(), response.text().await?))
		});
		let error = match fetched.await {
			Ok((status, _)) if transient(status) => anyhow!("the server answered {status}"),
			Ok(fetched) => {
				tries.succeeded();
				return Ok(fetched);
			}
			Err(e) => e,
		};
		tries.failed(error).await?;
	}
}

pub(crate) struct Download {
	request: RequestBuilder,
	check: Check,
	tries: Tries,
	response: Option<Response>,
	version: Option<HeaderValue>,
	offset: u64,
	skip: u64,
}

impl Download {
	pub(crate) async fn start(
		request: RequestBuilder,
		patience: Patience,
		what: String,
		check: Check,
	) -> Result<Self> {
		let mut download = Self {
			request,
			check,
			tries: Tries {
				patience,
				failed: 0,
				what,
			},
			response: None,
			version: None,
			offset: 0,
			skip: 0,
		};
		download.connect().await?;
		Ok(download)
	}

	async fn connect(&mut self) -> Result<()> {
		loop {
			let mut request = self.request.try_clone().expect("the request has no body");
			if self.offset != 0 {
				request = request.header(RANGE, format!("bytes={}-", self.offset));
				if let Some(version) = &self.version {
					request = request.header(IF_RANGE, version);
				}
			}
			let error = match self.tries.within(request.send()).await {
				Ok(response) if transient(response.status()) => {
					anyhow!("the server answered {}", response.status())
				}
				Ok(response) => {
					let response = (self.check)(response)
						.await
						.with_context(|| self.tries.what.clone())?;
					self.resume(&response)?;
					self.response = Some(response);
					return Ok(());
				}
				Err(e) => e,
			};
			self.tries.failed(error).await?;
		}
	}

	fn resume(&mut self, response: &Response) -> Result<()> {
		let headers = response.headers();
		self.version = headers
			.get(ETAG)
			.filter(|tag| !tag.as_bytes().starts_with(b"W/"))
			.cloned();
		self.skip = self.offset;
		if response.status() == StatusCode::PARTIAL_CONTENT {
			let start = headers
				.get(CONTENT_RANGE)
				.and_then(|range| range.to_str().ok()?.strip_prefix("bytes ")?.split_once('-'))
				.and_then(|(start, _)| start.parse::<u64>().ok())
				.filter(|start| *start <= self.offset)
				.with_context(|| format!("{}: unusable content range", self.tries.what))?;
			self.skip -= start;
		}
		Ok(())
	}

	async fn next(&mut self) -> Result<Option<Bytes>> {
		loop {
			let Some(response) = &mut self.response else {
				self.connect().await?;
				continue;
			};
			let error = match self.tries.within(response.chunk()).await {
				Ok(Some(mut chunk)) => {
					let skipped = self.skip.min(chunk.len() as u64);
					self.skip -= skipped;
					let chunk = chunk.split_off(skipped as usize);
					if chunk.is_empty() {
						continue;
					}
					self.offset += chunk.len() as u64;
					self.tries.succeeded();
					return Ok(Some(chunk));
				}
				Ok(None) => return Ok(None),
				Err(e) => e,
			};
			self.response = None;
			self.tries.failed(error).await?;
		}
	}

	fn stream(self) -> impl Stream<Item = io::Result<Bytes>> + Send {
		try_unfold(self, |mut download| async move {
			let chunk = download.next().await.map_err(io::Error::other)?;
			Ok(chunk.map(|chunk| (chunk, download)))
		})
	}

	/// Downloads and unpacks in a task of its own, so that whoever reads can be busy with other
	/// transfers without slowing this one down.
	pub(crate) fn unpack(
		self,
		compression: Compression,
	) -> impl AsyncRead + Unpin + Send + 'static {
		let (chunks, unpacked) = mpsc::channel::<io::Result<Bytes>>(CHUNKS_AHEAD);
		let task = spawn(
			async move {
				let stream: Pin<Box<dyn Stream<Item = io::Result<Bytes>> + Send>> =
					Box::pin(self.stream());
				let mut nar = compression.decode(StreamReader::new(stream));
				loop {
					let mut chunk = BytesMut::with_capacity(CHUNK);
					let read = nar.read_buf(&mut chunk).await;
					let ended = !matches!(read, Ok(n) if n != 0);
					let sent = match read {
						Ok(0) => break,
						Ok(_) => chunks.send(Ok(chunk.freeze())).await,
						Err(e) => chunks.send(Err(e)).await,
					};
					if ended || sent.is_err() {
						break;
					}
				}
			}
			.instrument(Span::current()),
		);
		let abort = AbortOnDrop(task.abort_handle());
		let stream = unfold(
			(unpacked, Some(task), abort),
			|(mut unpacked, mut task, abort)| async move {
				let chunk = match unpacked.recv().await {
					Some(chunk) => chunk,
					None => Err(io::Error::other(task.take()?.await.err()?)),
				};
				Some((chunk, (unpacked, task, abort)))
			},
		);
		StreamReader::new(Box::pin(stream))
	}
}

struct AbortOnDrop(AbortHandle);

impl Drop for AbortOnDrop {
	fn drop(&mut self) {
		self.0.abort();
	}
}
