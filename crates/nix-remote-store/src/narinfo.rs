use std::time::Duration;

use anyhow::{Context as _, Result, bail, ensure};
use async_compression::tokio::bufread::{BrotliDecoder, BzDecoder, XzDecoder, ZstdDecoder};
use nix_daemon::PathInfo;
use nix_store_path::{DrvPath, StorePath};
use tokio::io::{AsyncBufRead, AsyncRead};

pub(crate) const NARINFO_CONCURRENCY: usize = 16;
pub(crate) const NAR_STALL_TIMEOUT: Duration = Duration::from_secs(120);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum Compression {
	#[default]
	None,
	Zstd,
	Xz,
	Brotli,
	Bzip2,
}

impl Compression {
	pub(crate) fn parse(value: &str) -> Result<Self> {
		Ok(match value {
			"none" => Self::None,
			"zstd" => Self::Zstd,
			"xz" => Self::Xz,
			"br" | "brotli" => Self::Brotli,
			"bzip2" => Self::Bzip2,
			other => bail!("unsupported nar compression {other}"),
		})
	}

	pub(crate) fn decode<'a>(
		self,
		body: impl AsyncBufRead + Unpin + Send + 'a,
	) -> Box<dyn AsyncRead + Unpin + Send + 'a> {
		fn multi<D>(mut decoder: D) -> D
		where
			D: MultipleMembers,
		{
			decoder.multiple_members(true);
			decoder
		}
		match self {
			Self::None => Box::new(body),
			Self::Zstd => Box::new(multi(ZstdDecoder::new(body))),
			Self::Xz => Box::new(multi(XzDecoder::new(body))),
			Self::Brotli => Box::new(multi(BrotliDecoder::new(body))),
			Self::Bzip2 => Box::new(multi(BzDecoder::new(body))),
		}
	}
}

trait MultipleMembers {
	fn multiple_members(&mut self, enabled: bool);
}

macro_rules! multiple_members {
	($($decoder:ident),*) => {$(
		impl<R: AsyncBufRead> MultipleMembers for $decoder<R> {
			fn multiple_members(&mut self, enabled: bool) {
				$decoder::multiple_members(self, enabled);
			}
		}
	)*};
}
multiple_members!(ZstdDecoder, XzDecoder, BrotliDecoder, BzDecoder);

pub(crate) struct ParsedNarInfo {
	pub(crate) info: PathInfo,
	pub(crate) compression: Compression,
	pub(crate) url: Option<String>,
}

pub(crate) fn parse_narinfo(path: &StorePath, body: &str) -> Result<ParsedNarInfo> {
	let store_dir = path.store();

	let mut info = PathInfo {
		path: path.clone(),
		deriver: None,
		nar_hash: String::new(),
		references: Vec::new(),
		registration_time: 0,
		nar_size: 0,
		ultimate: false,
		sigs: Vec::new(),
		ca: None,
	};
	let mut compression = Compression::None;
	let mut url = None;
	for line in body.lines() {
		let Some((key, value)) = line.split_once(':') else {
			continue;
		};
		let value = value.trim();
		match key {
			"StorePath" => {
				let stated = StorePath::parse(value)
					.with_context(|| format!("the narinfo of {path} names an invalid path"))?;
				assert_eq!(stated.store(), store_dir);
				info.path = stated;
			}
			"URL" => url = Some(value.to_owned()),
			"Compression" => compression = Compression::parse(value)?,
			"NarHash" => info.nar_hash = value.to_owned(),
			"NarSize" => {
				info.nar_size = value
					.parse()
					.with_context(|| format!("the nar size of {path} is not a number"))?
			}
			"References" => {
				info.references = value
					.split_whitespace()
					.map(|name| StorePath::from_base_name(store_dir.clone(), name))
					.collect::<Result<_, _>>()
					.with_context(|| format!("the narinfo of {path} has an invalid reference"))?
			}
			"Deriver" if value != "unknown-deriver" => {
				info.deriver = Some(
					DrvPath::from_base_name(store_dir.clone(), value)
						.with_context(|| format!("the narinfo of {path} has an invalid deriver"))?,
				)
			}
			"Sig" => info.sigs.push(value.to_owned()),
			"CA" => info.ca = Some(value.to_owned()),
			_ => {}
		}
	}

	ensure!(
		!info.nar_hash.is_empty(),
		"the narinfo of {path} has no hash"
	);
	ensure!(info.nar_size != 0, "the narinfo of {path} has no size");
	Ok(ParsedNarInfo {
		info,
		compression,
		url,
	})
}

#[cfg(test)]
mod tests {
	use tokio::io::AsyncReadExt as _;

	use super::*;

	#[tokio::test]
	async fn bzip2_nars_decode() {
		let nar = b"nix-archive-1".repeat(1000);
		let mut packed = Vec::new();
		async_compression::tokio::bufread::BzEncoder::new(&nar[..])
			.read_to_end(&mut packed)
			.await
			.expect("compressing");
		let mut unpacked = Vec::new();
		Compression::parse("bzip2")
			.expect("bzip2 is supported")
			.decode(&packed[..])
			.read_to_end(&mut unpacked)
			.await
			.expect("decompressing");
		assert_eq!(unpacked, nar);
	}

	#[test]
	fn narinfo_paths_take_the_store_dir_of_the_request() {
		let path =
			StorePath::parse("/tmp/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-hello").expect("path");
		let body = "StorePath: /tmp/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-hello\n\
			NarHash: sha256:abcd\n\
			NarSize: 13\n\
			References: aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-hello bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-dep\n\
			Deriver: unknown-deriver\n";
		let parsed = parse_narinfo(&path, body).expect("a valid narinfo");
		assert_eq!(parsed.info.path, path);
		assert_eq!(parsed.info.deriver, None);
		assert_eq!(
			parsed
				.info
				.references
				.iter()
				.map(ToString::to_string)
				.collect::<Vec<_>>(),
			[
				"/tmp/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-hello",
				"/tmp/store/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-dep"
			]
		);
	}
}
