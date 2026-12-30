#![allow(dead_code)]

use nix_daemon::{StoreRead, StoreReadFactory, StoreWrite, StoreWriteFactory};
use nix_remote_store::{AtticCache, HttpCache, Netrc, RemoteStore};
use nix_store_path::StorePath;

fn new() -> impl Future + Send {
	async move { HttpCache::new("https://cache.nixos.org", &Netrc::default()).await }
}

fn query_valid(cache: HttpCache, path: StorePath) -> impl Future + Send {
	async move { cache.query_valid(&[path]).await }
}

fn pin(cache: AtticCache, path: StorePath) -> impl Future + Send {
	async move { cache.pin("name", &path).await }
}

fn reads<S: StoreReadFactory + Sync>(store: &S, path: StorePath) -> impl Future + Send {
	async move {
		let mut reader = store.open().await?;
		reader.query_path_info(&path).await
	}
}

fn writes<S: StoreWriteFactory + Sync>(store: &S, path: StorePath) -> impl Future + Send {
	async move {
		let mut writer = store.open().await?;
		writer.query_valid(&[path]).await
	}
}

fn stores(http: &HttpCache, attic: &AtticCache, remote: &RemoteStore, path: StorePath) {
	drop(reads(http, path.clone()));
	drop(reads(attic, path.clone()));
	drop(reads(remote, path.clone()));
	drop(writes(attic, path.clone()));
	drop(writes(remote, path));
}
