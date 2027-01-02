use std::fs::{self, File, FileTimes, Permissions};
use std::io::Write as _;
use std::os::unix::fs::{PermissionsExt as _, symlink};
use std::path::Path;
use std::pin::Pin;
use std::time::{Duration, SystemTime};

use anyhow::{Context as _, Result, bail, ensure};
use sha2::{Digest as _, Sha256};
use tokio::io::{AsyncRead, AsyncReadExt as _, BufReader};

const MAX_TOKEN: u64 = 4096;
const MAX_DEPTH: usize = 128;
const CHUNK: usize = 256 * 1024;

struct Input<R> {
	inner: BufReader<R>,
	hash: Sha256,
	size: u64,
}

impl<R: AsyncRead + Unpin + Send> Input<R> {
	async fn exact(&mut self, buf: &mut [u8]) -> Result<()> {
		self.inner
			.read_exact(buf)
			.await
			.context("the archive ends early")?;
		self.hash.update(&*buf);
		self.size += buf.len() as u64;
		Ok(())
	}

	async fn length(&mut self) -> Result<u64> {
		let mut length = [0; 8];
		self.exact(&mut length).await?;
		Ok(u64::from_le_bytes(length))
	}

	async fn padding(&mut self, length: u64) -> Result<()> {
		let mut padding = [0; 8];
		let padding = &mut padding[..(length.wrapping_neg() % 8) as usize];
		self.exact(padding).await?;
		ensure!(
			padding.iter().all(|byte| *byte == 0),
			"the archive has data in its padding"
		);
		Ok(())
	}

	async fn token(&mut self) -> Result<String> {
		let length = self.length().await?;
		ensure!(
			length <= MAX_TOKEN,
			"the archive has a name that is too long"
		);
		let mut token = vec![0; length as usize];
		self.exact(&mut token).await?;
		self.padding(length).await?;
		String::from_utf8(token).context("the archive has a name that is not UTF-8")
	}

	async fn expect(&mut self, expected: &str) -> Result<()> {
		let found = self.token().await?;
		ensure!(
			found == expected,
			"the archive has {found:?} where {expected:?} belongs"
		);
		Ok(())
	}

	async fn contents(&mut self, file: &mut File) -> Result<()> {
		let length = self.length().await?;
		let mut left = length;
		let mut chunk = vec![0; CHUNK];
		while left != 0 {
			let part = &mut chunk[..left.min(CHUNK as u64) as usize];
			self.exact(part).await?;
			file.write_all(part)?;
			left -= part.len() as u64;
		}
		self.padding(length).await
	}

	async fn regular(&mut self, to: &Path) -> Result<()> {
		let mut file = File::create_new(to)?;
		let mut mode = 0o444;
		let mut tag = self.token().await?;
		if tag == "executable" {
			self.expect("").await?;
			mode = 0o555;
			tag = self.token().await?;
		}
		ensure!(tag == "contents", "the archive has a file without contents");
		self.contents(&mut file).await?;
		seal(&file, mode)?;
		self.expect(")").await
	}

	async fn directory(&mut self, to: &Path, depth: usize) -> Result<()> {
		ensure!(depth < MAX_DEPTH, "the archive is nested too deeply");
		fs::create_dir(to)?;
		let mut last = String::new();
		loop {
			match self.token().await?.as_str() {
				")" => break,
				"entry" => {}
				other => bail!("the archive has {other:?} in a directory"),
			}
			self.expect("(").await?;
			self.expect("name").await?;
			let name = self.token().await?;
			ensure!(
				!matches!(name.as_str(), "" | "." | "..") && !name.contains(['/', '\0']),
				"the archive has a file named {name:?}"
			);
			ensure!(name > last, "the names in the archive are not in order");
			self.expect("node").await?;
			self.node(&to.join(&name), depth + 1).await?;
			self.expect(")").await?;
			last = name;
		}
		seal(&File::open(to)?, 0o555)
	}

	fn node<'a>(
		&'a mut self,
		to: &'a Path,
		depth: usize,
	) -> Pin<Box<dyn Future<Output = Result<()>> + Send + 'a>> {
		Box::pin(async move {
			self.expect("(").await?;
			self.expect("type").await?;
			match self.token().await?.as_str() {
				"regular" => self.regular(to).await,
				"directory" => self.directory(to, depth).await,
				"symlink" => {
					self.expect("target").await?;
					symlink(self.token().await?, to)?;
					self.expect(")").await
				}
				other => bail!("the archive has a file of the type {other:?}"),
			}
			.with_context(|| format!("unpacking {}", to.display()))
		})
	}
}

fn seal(file: &File, mode: u32) -> Result<()> {
	let epoch = SystemTime::UNIX_EPOCH + Duration::from_secs(1);
	file.set_times(FileTimes::new().set_accessed(epoch).set_modified(epoch))?;
	file.set_permissions(Permissions::from_mode(mode))?;
	Ok(())
}

pub struct Unpacked {
	pub hash: [u8; 32],
	pub size: u64,
}

pub async fn unpack(nar: impl AsyncRead + Unpin + Send, to: &Path) -> Result<Unpacked> {
	let mut input = Input {
		inner: BufReader::with_capacity(CHUNK, nar),
		hash: Sha256::new(),
		size: 0,
	};
	input.expect("nix-archive-1").await?;
	input.node(to, 0).await?;
	ensure!(
		input.inner.read(&mut [0]).await? == 0,
		"the archive goes on after its end"
	);
	Ok(Unpacked {
		hash: input.hash.finalize().into(),
		size: input.size,
	})
}

#[cfg(test)]
mod tests {
	use std::os::unix::fs::MetadataExt as _;

	use tempfile::tempdir;

	use super::*;

	fn nar(tokens: &[&str]) -> Vec<u8> {
		let mut nar = Vec::new();
		for token in ["nix-archive-1"].iter().chain(tokens) {
			nar.extend_from_slice(&(token.len() as u64).to_le_bytes());
			nar.extend_from_slice(token.as_bytes());
			nar.resize(nar.len().next_multiple_of(8), 0);
		}
		nar
	}

	fn directory(names: &[&str]) -> Vec<u8> {
		let mut tokens = vec!["(", "type", "directory"];
		for name in names {
			tokens.extend(["entry", "(", "name", name, "node"]);
			tokens.extend(["(", "type", "symlink", "target", "/etc", ")", ")"]);
		}
		tokens.push(")");
		nar(&tokens)
	}

	#[tokio::test]
	async fn files_are_unpacked_as_nix_does() {
		let dir = tempdir().unwrap();
		let nar = nar(&[
			"(",
			"type",
			"directory",
			"entry",
			"(",
			"name",
			"bin",
			"node",
			"(",
			"type",
			"regular",
			"executable",
			"",
			"contents",
			"hello",
			")",
			")",
			"entry",
			"(",
			"name",
			"link",
			"node",
			"(",
			"type",
			"symlink",
			"target",
			"bin",
			")",
			")",
			")",
		]);
		let to = dir.path().join("out");
		let unpacked = unpack(&nar[..], &to).await.unwrap();
		assert_eq!(unpacked.size, nar.len() as u64);
		assert_eq!(unpacked.hash, <[u8; 32]>::from(Sha256::digest(&nar)));
		assert_eq!(fs::read(to.join("link")).unwrap(), b"hello");
		let metadata = fs::metadata(to.join("bin")).unwrap();
		assert_eq!((metadata.mode() & 0o777, metadata.mtime()), (0o555, 1));
		fs::set_permissions(&to, Permissions::from_mode(0o755)).unwrap();
	}

	#[tokio::test]
	async fn names_that_leave_the_directory_are_refused() {
		for names in [
			&["../out"][..],
			&[".."],
			&["a/b"],
			&[""],
			&["a", "a"],
			&["b", "a"],
		] {
			let dir = tempdir().unwrap();
			let unpacked = unpack(&directory(names)[..], &dir.path().join("out")).await;
			assert!(unpacked.is_err(), "{names:?}");
		}
	}

	#[tokio::test]
	async fn an_archive_that_ends_early_or_goes_on_is_refused() {
		let whole = directory(&["a"]);
		let longer = [&whole[..], &[0]].concat();
		for nar in [&whole[..whole.len() - 1], &longer] {
			let dir = tempdir().unwrap();
			assert!(unpack(nar, &dir.path().join("out")).await.is_err());
		}
	}
}
