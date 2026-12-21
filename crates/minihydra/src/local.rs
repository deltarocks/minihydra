use anyhow::{Context as _, Result, bail};
use futures::future::join_all;
use nix_remote_store::{HttpCache, Netrc};
use tokio::process::Command;
use tracing::{debug, warn};

const TARGET: &str = "minihydra";

pub async fn local_config() -> Result<String> {
	let out = Command::new("nix")
		.args(["config", "show"])
		.output()
		.await
		.context("running `nix config show`")?;
	if !out.status.success() {
		bail!("`nix config show` failed: {}", out.status);
	}
	Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

pub async fn substituters_from(shown: &str) -> Vec<HttpCache> {
	let netrc = &netrc_from(shown);
	let urls = shown
		.lines()
		.filter_map(|line| line.split_once('='))
		.filter(|(key, _)| key.trim() == "substituters")
		.flat_map(|(_, value)| value.split_whitespace())
		.filter(|url| url.starts_with("https://") || url.starts_with("http://"));
	let mut caches: Vec<HttpCache> = join_all(urls.map(|url| async move {
		HttpCache::new(url, netrc)
			.await
			.inspect_err(|e| warn!(target: TARGET, "skipping substituter {url}: {e:#}"))
			.ok()
	}))
	.await
	.into_iter()
	.flatten()
	.collect();
	caches.sort_by_key(HttpCache::priority);
	caches
}

pub fn netrc_text(shown: &str) -> Option<String> {
	let path = shown.lines().find_map(|line| {
		let (key, value) = line.split_once('=')?;
		(key.trim() == "netrc-file").then(|| value.trim())
	})?;
	match std::fs::read_to_string(path) {
		Ok(text) => Some(text),
		Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
		Err(e) => {
			warn!(target: TARGET, "not using netrc {path}: {e}");
			None
		}
	}
}

fn netrc_from(shown: &str) -> Netrc {
	netrc_text(shown)
		.map(|text| Netrc::parse(&text))
		.unwrap_or_default()
}

pub fn forward_local_settings(shown: &str) {
	let mut forwarded = Vec::new();
	let mut local = Vec::new();
	for line in shown.lines() {
		let Some((key, value)) = line.split_once('=') else {
			continue;
		};
		let (key, value) = (key.trim(), value.trim());
		if value.is_empty() {
			continue;
		}
		if nix_daemon::FORWARDED_SETTINGS.contains(&key) {
			debug!(target: TARGET, "forwarding {key} to every daemon");
			forwarded.push((key.to_owned(), value.to_owned()));
		} else if nix_daemon::LOCAL_FORWARDED_SETTINGS.contains(&key) {
			debug!(target: TARGET, "forwarding {key} to the local daemon");
			local.push((key.to_owned(), value.to_owned()));
		}
	}
	nix_daemon::forward_settings(forwarded);
	nix_daemon::forward_local_settings(local);
}
