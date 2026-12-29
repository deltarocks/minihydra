use std::io::{BufRead as _, BufReader, Write as _};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context as _, Result, anyhow, bail};
use serde::{Deserialize, Serialize};

use crate::evaluate::{Options, Shell};
use crate::project;

#[derive(Debug, Serialize, Deserialize)]
pub enum Request {
	Enter { dir: PathBuf },
	Evaluate { dir: PathBuf, options: Options },
	Approve { dir: PathBuf, drv: String },
	Revoke { dir: PathBuf },
}

#[derive(Debug, Serialize, Deserialize)]
pub enum Response {
	Notice(Option<String>),
	Review { shell: Shell, changed: Vec<PathBuf> },
	Error(String),
}

pub fn send(request: &Request, timeout: Option<Duration>) -> Result<Response> {
	let path = project::socket()?;
	let mut stream = UnixStream::connect(&path).map_err(|error| {
		anyhow!(error).context("the daemon is not running, start it with minihydra-shell daemon")
	})?;
	stream.set_read_timeout(timeout)?;
	let mut line = serde_json::to_vec(request)?;
	line.push(b'\n');
	stream.write_all(&line)?;
	let mut reply = String::new();
	BufReader::new(stream)
		.read_line(&mut reply)
		.context("waiting for the daemon")?;
	if reply.is_empty() {
		bail!("the daemon closed the connection");
	}
	Ok(serde_json::from_str(&reply)?)
}
