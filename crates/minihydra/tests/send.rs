#![allow(dead_code)]

use std::sync::Arc;

use minihydra::local::{local_config, substituters_from};
use minihydra::{
	BuildEvent, Builder, BuilderCaps, BuilderStore, CancellationToken, Hydra, Job, RootDest,
};
use nix_drv::DrvGraph;
use nix_store_path::{DrvPath, StorePath};

fn submit(hydra: &Hydra, graph: &DrvGraph) -> impl Future + Send {
	async move {
		let job = Job::root(graph, &["out".to_owned()], RootDest::Local);
		hydra.submit(job, &|_: BuildEvent| {}).await
	}
}

fn run(hydra: &Hydra, graph: &DrvGraph, store: BuilderStore) -> impl Future + Send {
	async move {
		let name = "target".to_owned();
		let mut job = Job::root(graph, &[], RootDest::Store { name, store });
		job.cancel = CancellationToken::new();
		hydra.run(job, &|_: BuildEvent| {}).await
	}
}

fn deliver(hydra: &Hydra, path: StorePath) -> impl Future + Send {
	async move { hydra.deliver(&[path], RootDest::Local).await }
}

fn expected(hydra: &Hydra, drv: DrvPath) -> impl Future + Send {
	async move { hydra.expected(&drv).await }
}

fn connect(store: BuilderStore, caps: BuilderCaps) -> impl Future + Send {
	async move { Builder::connect("builder".to_owned(), store, caps).await }
}

fn acquire(builder: Arc<Builder>) -> impl Future + Send {
	async move { (builder.acquire().await, builder.acquire_query().await) }
}

fn root(builder: Arc<Builder>, path: StorePath) -> impl Future + Send {
	async move { builder.root(&[path]).await }
}

fn local() -> impl Future + Send {
	async move { substituters_from(&local_config().await.unwrap_or_default()).await }
}
