use std::process::Stdio;

use clap::Parser;
use nix_daemon::Client;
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

	let mut info = src.query_path_info(&path).await?.expect("valid path");
	info.sigs.clear();
	let nar = src.nar_from_path(&path, info.nar_size).await?;
	match dst.add_to_store_nar(&info, nar, true).await {
		Ok(()) => println!("unexpectedly accepted an unsigned path"),
		Err(e) => println!("rejected as expected: {e}"),
	}
	Ok(())
}
