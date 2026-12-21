use crate::generated;
use crate::wire::lossy;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verbosity {
	Error,
	Warn,
	Notice,
	Info,
	Talkative,
	Chatty,
	Debug,
	Vomit,
	Other(u64),
}

impl From<u64> for Verbosity {
	fn from(v: u64) -> Self {
		match v {
			0 => Self::Error,
			1 => Self::Warn,
			2 => Self::Notice,
			3 => Self::Info,
			4 => Self::Talkative,
			5 => Self::Chatty,
			6 => Self::Debug,
			7 => Self::Vomit,
			other => Self::Other(other),
		}
	}
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActivityType {
	Unknown,
	CopyPath,
	FileTransfer,
	Realise,
	CopyPaths,
	Builds,
	Build,
	OptimiseStore,
	VerifyPaths,
	Substitute,
	QueryPathInfo,
	PostBuildHook,
	BuildWaiting,
	FetchTree,
	Other(u64),
}

impl From<u64> for ActivityType {
	fn from(v: u64) -> Self {
		match v {
			0 => Self::Unknown,
			100 => Self::CopyPath,
			101 => Self::FileTransfer,
			102 => Self::Realise,
			103 => Self::CopyPaths,
			104 => Self::Builds,
			105 => Self::Build,
			106 => Self::OptimiseStore,
			107 => Self::VerifyPaths,
			108 => Self::Substitute,
			109 => Self::QueryPathInfo,
			110 => Self::PostBuildHook,
			111 => Self::BuildWaiting,
			112 => Self::FetchTree,
			other => Self::Other(other),
		}
	}
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResultType {
	FileLinked,
	BuildLogLine,
	UntrustedPath,
	CorruptedPath,
	SetPhase,
	Progress,
	SetExpected,
	PostBuildLogLine,
	FetchStatus,
	Other(u64),
}

impl From<u64> for ResultType {
	fn from(v: u64) -> Self {
		match v {
			100 => Self::FileLinked,
			101 => Self::BuildLogLine,
			102 => Self::UntrustedPath,
			103 => Self::CorruptedPath,
			104 => Self::SetPhase,
			105 => Self::Progress,
			106 => Self::SetExpected,
			107 => Self::PostBuildLogLine,
			108 => Self::FetchStatus,
			other => Self::Other(other),
		}
	}
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Field {
	Int(u64),
	String(String),
}

impl Field {
	pub fn as_int(&self) -> Option<u64> {
		match self {
			Self::Int(v) => Some(*v),
			Self::String(_) => None,
		}
	}
	pub fn as_str(&self) -> Option<&str> {
		match self {
			Self::String(v) => Some(v),
			Self::Int(_) => None,
		}
	}
}

#[derive(Debug, Clone)]
pub enum LogMessage {
	Message {
		text: String,
	},
	StartActivity {
		id: u64,
		level: Verbosity,
		activity: ActivityType,
		text: String,
		fields: Vec<Field>,
		parent: u64,
	},
	StopActivity {
		id: u64,
	},
	Result {
		id: u64,
		result: ResultType,
		fields: Vec<Field>,
	},
}

pub fn fields(fields: Vec<generated::Field>) -> Vec<Field> {
	fields
		.into_iter()
		.map(|field| match field {
			generated::Field::Int(v) => Field::Int(v),
			generated::Field::String(v) => Field::String(lossy(&v)),
		})
		.collect()
}

pub fn error_text(error: generated::ErrorBody) -> String {
	let error = match error {
		generated::ErrorBody::Old(error) => return lossy(&error.message),
		generated::ErrorBody::New(generated::NewError::Error(error)) => error,
	};
	let mut out = lossy(&error.message);
	for trace in error.traces {
		out.push_str("\n  ");
		out.push_str(&lossy(&trace.message));
	}
	out
}

#[cfg(test)]
mod tests {
	use std::io::Cursor;

	use super::*;
	use crate::generated::{blob, stderr, text, word};
	use crate::wire::{Framed, encode};
	use crate::{Error, Result};

	const STDERR_ERROR: u64 = 0x63787470;

	async fn read(stream: Vec<u8>, minor: u64) -> Result<generated::Stderr> {
		Framed::new(Cursor::new(stream))
			.recv(|input| stderr::deserialize(input, stderr::Args { minor: &minor }))
			.await
	}

	fn error_head(kind: &str, has_position: u64) -> Vec<u8> {
		encode(|out| {
			word::serialize_bytes(&STDERR_ERROR, out)?;
			text::serialize(&kind.to_owned(), out)?;
			word::serialize_bytes(&0, out)?;
			blob::serialize(&b"name".to_vec(), out)?;
			blob::serialize(&b"it broke \xff".to_vec(), out)?;
			word::serialize_bytes(&has_position, out)
		})
		.expect("write")
	}

	#[tokio::test]
	async fn error_with_traces() {
		let mut stream = error_head("Error", 0);
		stream.extend(
			encode(|out| {
				word::serialize_bytes(&1, out)?;
				word::serialize_bytes(&0, out)?;
				blob::serialize(&b"while building".to_vec(), out)
			})
			.expect("write"),
		);
		let generated::Stderr::Error(error) = read(stream, 38).await.expect("error") else {
			panic!("expected an error");
		};
		assert_eq!(error_text(error), "it broke \u{fffd}\n  while building");
	}

	#[tokio::test]
	async fn old_error() {
		let stream = encode(|out| {
			word::serialize_bytes(&STDERR_ERROR, out)?;
			blob::serialize(&b"it broke".to_vec(), out)?;
			word::serialize_bytes(&1, out)
		})
		.expect("write");
		let generated::Stderr::Error(error) = read(stream, 25).await.expect("error") else {
			panic!("expected an error");
		};
		assert_eq!(error_text(error), "it broke");
	}

	#[tokio::test]
	async fn positions_are_rejected_where_they_stand() {
		match read(error_head("Error", 1), 38).await {
			Err(Error::Protocol(e)) => assert!(e.contains("positions"), "{e}"),
			other => panic!("expected a protocol error, got {other:?}"),
		}
	}

	#[tokio::test]
	async fn other_values_are_not_errors() {
		match read(error_head("Warning", 0), 38).await {
			Err(Error::Protocol(e)) => assert_eq!(e, "expected an Error value, got Warning"),
			other => panic!("expected a protocol error, got {other:?}"),
		}
	}

	#[tokio::test]
	async fn requests_for_data_and_unknown_messages() {
		let read_request = 0x64617461u64.to_le_bytes().to_vec();
		assert!(matches!(
			read(read_request, 38).await,
			Err(Error::Protocol(_))
		));
		match read(0xabcu64.to_le_bytes().to_vec(), 38).await {
			Err(Error::Protocol(e)) => assert_eq!(e, "unknown message type 2748"),
			other => panic!("expected a protocol error, got {other:?}"),
		}
	}
}
