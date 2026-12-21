use std::future::Future;

use anyhow::Result;
use nix_store_path::StorePath;
use tokio::io::{AsyncRead, AsyncWrite};

use crate::client::Client;
use crate::path_info::PathInfo;

pub trait StoreRead {
	fn query_path_info(
		&mut self,
		path: &StorePath,
	) -> impl Future<Output = Result<Option<PathInfo>>> + Send;

	/// Invalid paths are omitted from the result rather than reported, so the caller has to compare
	/// lengths if it cares.
	fn query_path_infos(
		&mut self,
		paths: &[StorePath],
	) -> impl Future<Output = Result<Vec<PathInfo>>> + Send
	where
		Self: Send,
	{
		async move {
			let mut out = Vec::with_capacity(paths.len());
			for path in paths {
				if let Some(info) = self.query_path_info(path).await? {
					out.push(info);
				}
			}
			Ok(out)
		}
	}

	fn nar(
		&mut self,
		info: &PathInfo,
	) -> impl Future<Output = Result<impl AsyncRead + Unpin + Send + '_>> + Send;
}

pub trait StoreWrite {
	fn query_valid(
		&mut self,
		paths: &[StorePath],
	) -> impl Future<Output = Result<Vec<StorePath>>> + Send;

	fn add(
		&mut self,
		info: &PathInfo,
		nar: impl AsyncRead + Unpin + Send,
	) -> impl Future<Output = Result<()>> + Send;
}

impl<R: AsyncRead + Unpin + Send, W: AsyncWrite + Unpin + Send> StoreRead for Client<R, W> {
	async fn query_path_info(&mut self, path: &StorePath) -> Result<Option<PathInfo>> {
		Ok(Client::query_path_info(self, path).await?)
	}

	async fn query_path_infos(&mut self, paths: &[StorePath]) -> Result<Vec<PathInfo>> {
		Ok(Client::query_path_infos(self, paths).await?)
	}

	async fn nar(&mut self, info: &PathInfo) -> Result<impl AsyncRead + Unpin + Send + '_> {
		Ok(Client::nar_from_path(self, &info.path, info.nar_size).await?)
	}
}

impl<R: AsyncRead + Unpin + Send, W: AsyncWrite + Unpin + Send> StoreWrite for Client<R, W> {
	async fn query_valid(&mut self, paths: &[StorePath]) -> Result<Vec<StorePath>> {
		Ok(Client::query_valid_paths(self, paths, false).await?)
	}

	async fn add(&mut self, info: &PathInfo, nar: impl AsyncRead + Unpin + Send) -> Result<()> {
		Ok(Client::add_to_store_nar(self, info, nar, true).await?)
	}
}
