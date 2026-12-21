use std::future::Future;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result};
use tokio::net::UnixStream;
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};
use tracing::{debug, warn};

use crate::client::{Client, local_forwarded_settings};
use crate::copy::Claims;
use crate::store::{StoreRead, StoreWrite};

pub trait StoreReadFactory {
	type Reader: StoreRead + Send;

	fn open(&self) -> impl Future<Output = Result<Self::Reader>> + Send;
}

pub trait StoreWriteFactory {
	type Writer: StoreWrite + Send;

	fn open(&self) -> impl Future<Output = Result<Self::Writer>> + Send;

	/// The single-flight table shared by every copy into this destination; `None` opts out of
	/// deduplication. Factories handed out per destination should return the same table from every
	/// clone, or concurrent copies will not see each other.
	fn claims(&self) -> Option<&Claims> {
		None
	}

	/// Whether a path may only be added once its references are valid here. A nix daemon enforces
	/// this; a plain binary cache takes nars in any order, and holding its uploads to reference
	/// order serialises them for nothing.
	fn ordered(&self) -> bool {
		true
	}
}

pub struct Cloned<S>(pub S);

impl<S: StoreRead + Clone + Send + Sync> StoreReadFactory for Cloned<S> {
	type Reader = S;

	async fn open(&self) -> Result<S> {
		Ok(self.0.clone())
	}
}

impl<S: StoreWrite + Clone + Send + Sync> StoreWriteFactory for Cloned<S> {
	type Writer = S;

	async fn open(&self) -> Result<S> {
		Ok(self.0.clone())
	}
}

const ENFILE: i32 = 23;
const EMFILE: i32 = 24;

const CONNECT_RETRY_START: Duration = Duration::from_millis(20);
const CONNECT_RETRY_MAX: Duration = Duration::from_secs(1);
const CONNECT_RETRY_FOR: Duration = Duration::from_secs(15);

fn out_of_files(error: &std::io::Error) -> bool {
	matches!(error.raw_os_error(), Some(EMFILE | ENFILE))
}

pub struct UnixDaemon {
	socket: PathBuf,
	claims: Claims,
}

impl UnixDaemon {
	pub fn new(socket: impl AsRef<Path>) -> Self {
		Self {
			socket: socket.as_ref().to_owned(),
			claims: Claims::default(),
		}
	}

	pub fn system() -> Self {
		Self::new("/nix/var/nix/daemon-socket/socket")
	}

	async fn stream(&self) -> Result<UnixStream> {
		let started = Instant::now();
		let mut delay = CONNECT_RETRY_START;
		loop {
			let error = match UnixStream::connect(&self.socket).await {
				Ok(stream) => return Ok(stream),
				Err(error) if out_of_files(&error) && started.elapsed() < CONNECT_RETRY_FOR => {
					error
				}
				Err(error) => {
					return Err(error).with_context(|| {
						if started.elapsed().is_zero() {
							format!("connecting to {}", self.socket.display())
						} else {
							format!(
								"connecting to {} after retrying for {:.0?}",
								self.socket.display(),
								started.elapsed()
							)
						}
					});
				}
			};
			if delay == CONNECT_RETRY_START {
				warn!(
					"out of file descriptors, waiting to connect to {}: {error}",
					self.socket.display()
				);
			} else {
				debug!(
					"still out of file descriptors after {:.0?}",
					started.elapsed()
				);
			}
			tokio::time::sleep(delay).await;
			delay = (delay * 2).min(CONNECT_RETRY_MAX);
		}
	}

	async fn connect(&self) -> Result<Client<OwnedReadHalf, OwnedWriteHalf>> {
		let stream = self.stream().await?;
		let (reader, writer) = stream.into_split();
		let mut client = Client::connect(reader, writer)
			.await
			.context("nix daemon handshake")?;
		let local: Vec<(&str, &str)> = local_forwarded_settings()
			.iter()
			.map(|(key, value)| (key.as_str(), value.as_str()))
			.collect();
		client.set_options_with(&local).await?;
		Ok(client)
	}
}

impl StoreReadFactory for UnixDaemon {
	type Reader = Client<OwnedReadHalf, OwnedWriteHalf>;

	async fn open(&self) -> Result<Self::Reader> {
		self.connect().await
	}
}

impl StoreWriteFactory for UnixDaemon {
	type Writer = Client<OwnedReadHalf, OwnedWriteHalf>;

	async fn open(&self) -> Result<Self::Writer> {
		self.connect().await
	}

	fn claims(&self) -> Option<&Claims> {
		Some(&self.claims)
	}
}
