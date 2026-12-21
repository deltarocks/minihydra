use std::process::Stdio;

use clap::Parser;
use nix_daemon::{Client, CopyEvent, copy_closure};
use nix_store_path::StorePath;
use tokio::io::split;
use tokio::net::UnixStream;
use tokio::process::Command;

#[derive(Parser)]
struct Args {
	path: StorePath,
	store: String,
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
	let Args { path, store } = Args::parse();

	let socket = UnixStream::connect("/nix/var/nix/daemon-socket/socket").await?;
	let (reader, writer) = split(socket);
	let mut src = Client::connect(reader, writer).await?;
	src.set_options().await?;

	let mut child = Command::new("nix-daemon")
		.arg("--stdio")
		.arg("--store")
		.arg(&store)
		.stdin(Stdio::piped())
		.stdout(Stdio::piped())
		.spawn()?;
	let mut dst = Client::connect(
		child.stdout.take().expect("piped"),
		child.stdin.take().expect("piped"),
	)
	.await?;
	dst.set_options().await?;
	println!(
		"destination {store}: protocol 1.{}, nix {:?}, trust {:?}",
		dst.minor_version(),
		dst.daemon_version(),
		dst.trust()
	);

	let mut copied = 0u64;
	copy_closure(&mut src, &mut dst, &[path], &mut |event| match event {
		CopyEvent::Planned {
			paths,
			bytes,
			already_valid,
		} => println!("copying {paths} paths, {bytes} bytes, {already_valid} already there"),
		CopyEvent::PathFinished { index, total, info } => {
			copied += info.nar_size;
			println!(
				"[{}/{total}] {} ({} bytes, {copied} total)",
				index + 1,
				info.path,
				info.nar_size
			);
		}
		CopyEvent::PathStarted { .. }
		| CopyEvent::Transferred { .. }
		| CopyEvent::Deduplicated { .. }
		| CopyEvent::WaitingReader
		| CopyEvent::WaitingWriter
		| CopyEvent::Planning => {}
	})
	.await?;
	Ok(())
}
