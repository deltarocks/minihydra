#![allow(dead_code)]

use nix_daemon::{
	BasicDerivation, BuildMode, Client, CopyEvent, FlightWaiter, PathInfo, StoreReadFactory,
	StoreWriteFactory, UnixDaemon, closure, copy_closure, copy_closure_parallel, in_span, plan,
	try_in_span,
};
use nix_store_path::{DrvPath, StorePath};
use tokio::io::empty;
use tokio::net::UnixStream;
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};
use tracing::Span;

type Conn = Client<OwnedReadHalf, OwnedWriteHalf>;

fn connect(stream: UnixStream) -> impl Future + Send {
	async move {
		let (reader, writer) = stream.into_split();
		Conn::connect(reader, writer).await
	}
}

fn connect_with_logger(stream: UnixStream) -> impl Future + Send {
	async move {
		let (reader, writer) = stream.into_split();
		Conn::connect_with_logger(reader, writer, Box::new(|_| {})).await
	}
}

fn open(daemon: UnixDaemon) -> impl Future + Send {
	async move {
		let reader = StoreReadFactory::open(&daemon).await;
		(reader, StoreWriteFactory::open(&daemon).await)
	}
}

fn queries(mut conn: Conn, path: StorePath, drv: DrvPath) -> impl Future + Send {
	async move {
		let paths = [path.clone()];
		conn.set_options().await?;
		conn.set_options_with(&[("cores", "1")]).await?;
		conn.query_valid_paths(&paths, false).await?;
		conn.query_path_info(&path).await?;
		conn.query_path_infos(&paths).await?;
		conn.add_temp_root(&path).await?;
		conn.add_temp_roots(&paths).await?;
		conn.query_active_builds().await?;
		conn.query_missing(&[path.to_string()]).await?;
		conn.query_derivation_output_map(&drv).await
	}
}

fn builds(mut conn: Conn, path: DrvPath, drv: BasicDerivation) -> impl Future + Send {
	async move {
		let targets = [path.to_string()];
		conn.build_paths_with_results(&targets, BuildMode::Normal)
			.await?;
		conn.build_derivation(&path, &drv, BuildMode::Normal).await
	}
}

fn nars(mut conn: Conn, info: PathInfo) -> impl Future + Send {
	async move {
		drop(conn.nar_from_path(&info.path, info.nar_size).await?);
		conn.add_to_store_nar(&info, empty(), true).await
	}
}

fn closures(mut src: Conn, mut dst: Conn, path: StorePath) -> impl Future + Send {
	async move {
		let roots = [path];
		closure(&mut src, &roots).await?;
		plan(&mut src, &mut dst, &roots).await?;
		copy_closure(&mut src, &mut dst, &roots, &mut |_: CopyEvent<'_>| {}).await
	}
}

fn parallel(src: UnixDaemon, dst: UnixDaemon, path: StorePath) -> impl Future + Send {
	async move { copy_closure_parallel(&src, &dst, &[path], 4, &mut |_: CopyEvent<'_>| {}).await }
}

fn settled(waiter: FlightWaiter<()>) -> impl Future + Send {
	waiter.settled()
}

fn spans(span: Span) -> impl Future + Send {
	async move {
		in_span(span.clone(), async {}).await;
		try_in_span(span, async { anyhow::Ok(()) }).await
	}
}
