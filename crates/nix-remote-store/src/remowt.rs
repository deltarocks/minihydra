use anyhow::{Context as _, Result};
use camino::Utf8PathBuf;
use nix_daemon::{Client, StoreReadFactory, StoreWriteFactory};
use remowt_client::{PipeStream, Remowt};
use remowt_endpoints::nix_daemon::{Error as NixDaemonError, NixDaemonClient};
use tokio::io::{ReadHalf, WriteHalf};

pub struct RemoteStore {
	conn: Remowt,
	store: String,
	program: Option<String>,
	escalated: bool,
	netrc: Option<String>,
}

impl RemoteStore {
	pub fn new(conn: Remowt, store: String) -> Self {
		Self {
			conn,
			store,
			program: None,
			escalated: false,
			netrc: None,
		}
	}

	pub fn with_program(mut self, program: String) -> Self {
		self.program = Some(program);
		self
	}

	pub fn escalated(mut self) -> Self {
		self.escalated = true;
		self
	}

	pub fn with_netrc(mut self, netrc: String) -> Self {
		self.netrc = Some(netrc);
		self
	}

	async fn channel(&self) -> Result<(PipeStream, Option<Utf8PathBuf>)> {
		let nix: NixDaemonClient<_> = if self.escalated {
			self.conn.run0_endpoints().await?
		} else {
			self.conn.endpoints()
		};
		let (tunnel, rx) = self
			.conn
			.pipe(self.escalated, "nix-daemon")
			.await
			.context("failed to bind the nix daemon tunnel")?;
		let netrc = nix
			.serve_store(
				self.store.clone(),
				self.program.clone(),
				self.netrc.clone(),
				tunnel,
			)
			.await
			.map_err(|e| match (&e, self.conn.tunnel_report()) {
				(NixDaemonError::TunnelFailed(_), Some(report)) => {
					anyhow::anyhow!("{e} [client side: {report}]")
				}
				_ => e.into(),
			})?;
		let stream = rx
			.accept()
			.await
			.context("failed to accept the remote nix daemon connection")?;
		Ok((stream, netrc))
	}
}

impl StoreWriteFactory for RemoteStore {
	type Writer = NixClientStream;

	async fn open(&self) -> Result<NixClientStream> {
		let (stream, netrc) = self.channel().await?;
		let (reader, writer) = tokio::io::split(stream);
		let mut client = Client::connect(reader, writer)
			.await
			.context("remote nix daemon handshake")?;
		match &netrc {
			Some(path) => {
				client
					.set_options_with(&[("netrc-file", path.as_str())])
					.await?
			}
			None => client.set_options().await?,
		}
		Ok(client)
	}
}

impl StoreReadFactory for RemoteStore {
	type Reader = NixClientStream;

	async fn open(&self) -> Result<NixClientStream> {
		StoreWriteFactory::open(self).await
	}
}

pub type NixClientStream = Client<ReadHalf<PipeStream>, WriteHalf<PipeStream>>;
