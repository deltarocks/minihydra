use std::process::Stdio;
use std::time::Instant;

use anyhow::{Context as _, Result};
use clap::Parser;
use nix_daemon::{Client, CopyEvent, StoreWriteFactory, UnixDaemon, copy_closure_parallel};
use nix_store_path::StorePath;
use tokio::process::{Child, ChildStdin, ChildStdout, Command};

struct SpawnedDaemon {
	store: String,
}

impl StoreWriteFactory for SpawnedDaemon {
	type Writer = Client<ChildStdout, ChildStdin>;

	async fn open(&self) -> Result<Self::Writer> {
		let mut child: Child = Command::new("nix-daemon")
			.arg("--stdio")
			.arg("--store")
			.arg(&self.store)
			.stdin(Stdio::piped())
			.stdout(Stdio::piped())
			.spawn()
			.context("spawning nix-daemon")?;
		let mut client = Client::connect(
			child.stdout.take().expect("piped"),
			child.stdin.take().expect("piped"),
		)
		.await?;
		client.set_options().await?;
		Ok(client)
	}
}

#[derive(Parser)]
struct Args {
	path: StorePath,
	store: String,
	#[arg(default_value_t = 4)]
	concurrency: usize,
}

#[tokio::main]
async fn main() -> Result<()> {
	let Args {
		path,
		store,
		concurrency,
	} = Args::parse();

	let src = UnixDaemon::system();
	let dst = SpawnedDaemon { store };

	let started = Instant::now();
	let mut done = 0usize;
	copy_closure_parallel(&src, &dst, &[path], concurrency, &mut |event| match event {
		CopyEvent::Planned {
			paths,
			bytes,
			already_valid,
		} => println!("copying {paths} paths, {bytes} bytes, {already_valid} already there"),
		CopyEvent::PathFinished { total, info, .. } => {
			done += 1;
			println!("[{done}/{total}] {}", info.path);
		}
		CopyEvent::PathStarted { .. }
		| CopyEvent::Transferred { .. }
		| CopyEvent::Deduplicated { .. }
		| CopyEvent::WaitingReader
		| CopyEvent::WaitingWriter
		| CopyEvent::Planning => {}
	})
	.await?;
	println!(
		"done in {:?} with concurrency {concurrency}",
		started.elapsed()
	);
	Ok(())
}
