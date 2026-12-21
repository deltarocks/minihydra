use clap::Parser;
use nix_daemon::{Client, LogMessage};
use nix_store_path::StorePath;
use tokio::io::{AsyncReadExt as _, split};
use tokio::net::UnixStream;

#[derive(Parser)]
struct Args {
	path: StorePath,
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
	let Args { path } = Args::parse();
	let socket = UnixStream::connect("/nix/var/nix/daemon-socket/socket").await?;
	let (reader, writer) = split(socket);
	let mut client = Client::connect_with_logger(
		reader,
		writer,
		Box::new(|msg: LogMessage| println!("log: {msg:?}")),
	)
	.await?;
	println!(
		"protocol 1.{}, nix {:?}, trust {:?}",
		client.minor_version(),
		client.daemon_version(),
		client.trust()
	);
	client.set_options().await?;

	let info = client.query_path_info(&path).await?;
	println!("info: {info:#?}");

	let nonexistent = StorePath::new(
		path.store().clone(),
		*path.hash(),
		format!("{}-nonexistent", path.name()),
	)?;
	let valid = client
		.query_valid_paths(&[path.clone(), nonexistent], false)
		.await?;
	println!("valid: {valid:?}");

	if let Some(info) = info {
		let mut nar = client.nar_from_path(&path, info.nar_size).await?;
		let mut buf = Vec::new();
		nar.read_to_end(&mut buf).await?;
		println!(
			"nar: {} bytes, expected {}, magic {:?}",
			buf.len(),
			info.nar_size,
			String::from_utf8_lossy(&buf[8..21])
		);
	}
	Ok(())
}
