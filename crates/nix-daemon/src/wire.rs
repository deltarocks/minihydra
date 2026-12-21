use std::fmt::Display;
use std::io;
use std::pin::Pin;
use std::str::FromStr;
use std::task::{Context, Poll};

use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _, ReadBuf};

use crate::generated::BytesResult;
use crate::pds::{CodecError as _, Input, Output};
use crate::{Error, Result};

const CHUNK: usize = 64 * 1024;

pub struct Framed<R> {
	reader: R,
	buffer: Vec<u8>,
	consumed: usize,
}

impl<R: AsyncRead + Unpin> Framed<R> {
	pub fn new(reader: R) -> Self {
		Self {
			reader,
			buffer: Vec::new(),
			consumed: 0,
		}
	}

	fn consume(&mut self, n: usize) {
		self.consumed += n;
		if self.consumed == self.buffer.len() {
			self.buffer.clear();
			self.consumed = 0;
		}
	}

	async fn fill(&mut self) -> Result<()> {
		if self.consumed != 0 {
			self.buffer.drain(..self.consumed);
			self.consumed = 0;
		}
		self.buffer.reserve(CHUNK);
		if self.reader.read_buf(&mut self.buffer).await? == 0 {
			return Err(io::Error::from(io::ErrorKind::UnexpectedEof).into());
		}
		Ok(())
	}

	pub async fn recv<T>(&mut self, decode: impl Fn(&mut Input) -> BytesResult<T>) -> Result<T> {
		loop {
			let pending = &self.buffer[self.consumed..];
			let mut input = Input::new(pending);
			let needed = match decode(&mut input) {
				Ok(value) => {
					let read = input.offset();
					self.consume(read);
					return Ok(value);
				}
				Err(e) if e.is_not_enough_data() => input.needed().max(pending.len() + 1),
				Err(e) => return Err(Error::Protocol(e.to_string())),
			};
			while self.buffer.len() - self.consumed < needed {
				self.fill().await?;
			}
		}
	}
}

impl<R: AsyncRead + Unpin> AsyncRead for Framed<R> {
	fn poll_read(
		mut self: Pin<&mut Self>,
		cx: &mut Context<'_>,
		buf: &mut ReadBuf<'_>,
	) -> Poll<io::Result<()>> {
		let this = &mut *self;
		let pending = &this.buffer[this.consumed..];
		if pending.is_empty() {
			return Pin::new(&mut this.reader).poll_read(cx, buf);
		}
		let n = pending.len().min(buf.remaining());
		buf.put_slice(&pending[..n]);
		this.consume(n);
		Poll::Ready(Ok(()))
	}
}

pub fn encode(encode: impl FnOnce(&mut Output) -> BytesResult<()>) -> Result<Vec<u8>> {
	let mut output = Output::new();
	encode(&mut output).map_err(|e| Error::Protocol(e.to_string()))?;
	Ok(output.into_inner())
}

pub async fn send<W: AsyncWrite + Unpin>(
	writer: &mut W,
	message: impl FnOnce(&mut Output) -> BytesResult<()>,
) -> Result<()> {
	writer.write_all(&encode(message)?).await?;
	Ok(())
}

/// For strings whose content came out of a build - log lines, error messages - which nix treats as
/// raw bytes and compilers fill with whatever they like.
pub fn lossy(bytes: &[u8]) -> String {
	String::from_utf8_lossy(bytes).into_owned()
}

pub fn parse_path<P: FromStr<Err = nix_store_path::Error>>(path: &str) -> Result<P> {
	path.parse()
		.map_err(|e: nix_store_path::Error| Error::Protocol(e.to_string()))
}

pub fn parse_opt_path<P: FromStr<Err = nix_store_path::Error>>(path: &str) -> Result<Option<P>> {
	if path.is_empty() {
		return Ok(None);
	}
	parse_path(path).map(Some)
}

pub fn parse_paths<P: FromStr<Err = nix_store_path::Error>>(paths: &[String]) -> Result<Vec<P>> {
	paths.iter().map(|path| parse_path(path)).collect()
}

pub fn texts<P: Display>(items: &[P]) -> Vec<String> {
	items.iter().map(ToString::to_string).collect()
}

#[cfg(test)]
mod tests {
	use std::io::Cursor;

	use super::*;
	use crate::generated::{blob, text, word};

	struct Trickle<'a>(&'a [u8]);

	impl AsyncRead for Trickle<'_> {
		fn poll_read(
			mut self: Pin<&mut Self>,
			_cx: &mut Context<'_>,
			buf: &mut ReadBuf<'_>,
		) -> Poll<io::Result<()>> {
			if let Some((first, rest)) = self.0.split_first() {
				buf.put_slice(&[*first]);
				self.0 = rest;
			}
			Poll::Ready(Ok(()))
		}
	}

	#[tokio::test]
	async fn build_output_survives_invalid_utf8() {
		let encoded = encode(|out| blob::serialize(&b"gcc says \xff\xfe sometimes".to_vec(), out))
			.expect("write");

		let mut strict = Framed::new(Cursor::new(encoded.clone()));
		assert!(
			strict.recv(text::deserialize).await.is_err(),
			"structural strings stay strict"
		);

		let mut reader = Framed::new(Cursor::new(encoded));
		let text = lossy(&reader.recv(blob::deserialize).await.expect("lossy read"));
		assert_eq!(text, "gcc says \u{fffd}\u{fffd} sometimes");
	}

	#[tokio::test]
	async fn bytes_after_a_message_stay_readable() {
		let mut stream =
			encode(|out| text::serialize(&"store path".to_owned(), out)).expect("write");
		stream.extend_from_slice(b"nar bytes follow");

		let mut reader = Framed::new(Cursor::new(stream));
		assert_eq!(
			reader.recv(text::deserialize).await.expect("message"),
			"store path"
		);
		let mut rest = Vec::new();
		reader.read_to_end(&mut rest).await.expect("rest");
		assert_eq!(rest, b"nar bytes follow");
	}

	#[tokio::test]
	async fn a_message_arrives_in_pieces() {
		let mut stream =
			encode(|out| text::serialize(&"abcdefghijk".to_owned(), out)).expect("write");
		stream.extend_from_slice(&7u64.to_le_bytes());

		let mut reader = Framed::new(Trickle(&stream));
		assert_eq!(
			reader.recv(text::deserialize).await.expect("text"),
			"abcdefghijk"
		);
		assert_eq!(reader.recv(word::deserialize_bytes).await.expect("word"), 7);
	}

	#[tokio::test]
	async fn a_stream_ending_inside_a_message_is_an_io_error() {
		let stream = encode(|out| text::serialize(&"abcdefghijk".to_owned(), out)).expect("write");

		let mut reader = Framed::new(Cursor::new(stream[..stream.len() - 3].to_vec()));
		match reader.recv(text::deserialize).await {
			Err(Error::Io(e)) => assert_eq!(e.kind(), io::ErrorKind::UnexpectedEof),
			other => panic!("expected an io error, got {other:?}"),
		}
	}

	#[tokio::test]
	async fn padding_has_to_be_zero() {
		let mut stream = encode(|out| text::serialize(&"abc".to_owned(), out)).expect("write");
		*stream.last_mut().expect("padded") = 1;

		let mut reader = Framed::new(Cursor::new(stream));
		assert!(matches!(
			reader.recv(text::deserialize).await,
			Err(Error::Protocol(_))
		));
	}
}
