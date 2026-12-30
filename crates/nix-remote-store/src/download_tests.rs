use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::Result;
use nix_daemon::testing::MemStore;
use nix_daemon::{PathInfo, StoreRead as _, copy_closure_parallel};
use nix_store_path::StorePath;
use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::time::sleep;
use tracing::field::{Field, Visit};
use tracing::span::{Attributes, Id, Record};
use tracing::{Event, Metadata, Subscriber, info_span};
use tracing_core::span::Current;

use crate::download::Patience;
use crate::{HttpCache, Netrc};

const IDLE: Duration = Duration::from_millis(300);
const SIZE: usize = 600_000;

#[derive(Clone, Copy)]
enum Answer {
	Whole,
	CutAt(usize),
	SilentAfter(usize),
	Silent,
	Slow,
	Status(u16),
}

#[derive(Default)]
struct Script {
	nar_answers: Vec<Answer>,
	info_answers: Vec<Answer>,
	no_ranges: bool,
	seen: Vec<(String, Option<usize>)>,
}

#[derive(Clone, Default)]
struct Server(Arc<Mutex<Script>>);

fn nar() -> Vec<u8> {
	(0..SIZE).map(|i| (i * i / 7) as u8).collect()
}

fn path(letter: char) -> StorePath {
	let hash = letter.to_string().repeat(32);
	StorePath::parse(&format!("/nix/store/{hash}-x")).expect("a valid path")
}

impl Server {
	async fn start(&self) -> String {
		let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
		let endpoint = format!("http://{}", listener.local_addr().expect("address"));
		let server = self.clone();
		tokio::spawn(async move {
			while let Ok((stream, _)) = listener.accept().await {
				let server = server.clone();
				tokio::spawn(async move { server.serve(stream).await });
			}
		});
		endpoint
	}

	async fn serve(&self, stream: TcpStream) -> std::io::Result<()> {
		let mut stream = BufReader::new(stream);
		loop {
			let mut request = String::new();
			while !request.ends_with("\r\n\r\n") {
				if stream.read_line(&mut request).await? == 0 {
					return Ok(());
				}
			}
			let file = request.split(' ').nth(1).expect("a path").to_owned();
			let start = request
				.to_lowercase()
				.split_once("range: bytes=")
				.map(|(_, r)| {
					let (start, _) = r.split_once('-').expect("a range");
					start.parse::<usize>().expect("a number")
				});
			let (body, answer, start) = {
				let mut script = self.0.lock().expect("poison");
				script.seen.push((file.clone(), start));
				let next = |answers: &mut Vec<Answer>| match answers.is_empty() {
					true => Answer::Whole,
					false => answers.remove(0),
				};
				let start = start.filter(|_| !script.no_ranges);
				if file == "/nix-cache-info" {
					(b"Priority: 40\n".to_vec(), Answer::Whole, None)
				} else if let Some(hash) = file.strip_suffix(".narinfo") {
					let hash = &hash[1..];
					let info = format!(
						"StorePath: /nix/store/{hash}-x\nURL: nar/{hash}\nCompression: none\n\
						 NarHash: sha256:0\nNarSize: {SIZE}\nReferences: \n"
					);
					(info.into_bytes(), next(&mut script.info_answers), None)
				} else {
					(nar(), next(&mut script.nar_answers), start)
				}
			};
			if let Answer::Status(status) = answer {
				let head = format!("HTTP/1.1 {status} X\r\nContent-Length: 0\r\n\r\n");
				stream.write_all(head.as_bytes()).await?;
				continue;
			}
			if let Answer::Silent = answer {
				sleep(Duration::from_secs(60)).await;
			}
			let total = body.len();
			let body = &body[start.unwrap_or(0)..];
			let status = match start {
				Some(start) => format!(
					"206 Partial Content\r\nContent-Range: bytes {start}-{}/{total}",
					total - 1
				),
				None => "200 OK".to_owned(),
			};
			let head = format!(
				"HTTP/1.1 {status}\r\nETag: \"v1\"\r\nContent-Length: {}\r\n\r\n",
				body.len()
			);
			stream.write_all(head.as_bytes()).await?;
			match answer {
				Answer::CutAt(at) => {
					stream.write_all(&body[..at]).await?;
					return stream.shutdown().await;
				}
				Answer::SilentAfter(at) => {
					stream.write_all(&body[..at]).await?;
					sleep(Duration::from_secs(60)).await;
				}
				Answer::Slow => {
					for part in body.chunks(SIZE / 8) {
						stream.write_all(part).await?;
						sleep(IDLE / 3).await;
					}
				}
				_ => stream.write_all(body).await?,
			}
		}
	}

	fn script(&self, script: Script) {
		*self.0.lock().expect("poison") = script;
	}

	fn nars(&self, nar_answers: &[Answer]) {
		self.script(Script {
			nar_answers: nar_answers.to_vec(),
			..Script::default()
		});
	}

	fn starts(&self) -> Vec<Option<usize>> {
		let script = self.0.lock().expect("poison");
		let nars = script
			.seen
			.iter()
			.filter(|(file, _)| file.starts_with("/nar/"));
		nars.map(|(_, start)| *start).collect()
	}
}

async fn cache(server: &Server) -> HttpCache {
	let mut cache = HttpCache::new(&server.start().await, &Netrc::default())
		.await
		.expect("the cache answers");
	cache.patience = Patience {
		idle: IDLE,
		tries: 4,
		delay: Duration::from_millis(10),
	};
	cache
}

async fn info(cache: &mut HttpCache) -> Result<PathInfo> {
	Ok(cache.query_path_info(&path('a')).await?.expect("it exists"))
}

async fn fetch(cache: &mut HttpCache) -> Result<Vec<u8>> {
	let info = info(cache).await?;
	let mut body = Vec::new();
	cache.nar(&info).await?.read_to_end(&mut body).await?;
	Ok(body)
}

fn text<T>(result: Result<T>) -> String {
	format!("{:#}", result.err().expect("it fails"))
}

#[tokio::test]
async fn a_dropped_download_continues_where_it_stopped() {
	let server = Server::default();
	let mut cache = cache(&server).await;
	server.nars(&[Answer::CutAt(200_000), Answer::CutAt(100_000)]);
	assert!(fetch(&mut cache).await.expect("it continues") == nar());
	assert_eq!(server.starts(), [None, Some(200_000), Some(300_000)]);
}

#[tokio::test]
async fn a_server_without_ranges_is_read_again_from_the_start() {
	let server = Server::default();
	let mut cache = cache(&server).await;
	server.script(Script {
		nar_answers: vec![Answer::CutAt(200_000)],
		no_ranges: true,
		..Script::default()
	});
	assert!(fetch(&mut cache).await.expect("it starts again") == nar());
}

#[tokio::test]
async fn a_silent_server_is_asked_again() {
	let server = Server::default();
	let mut cache = cache(&server).await;
	server.nars(&[Answer::Silent, Answer::SilentAfter(50_000)]);
	assert!(fetch(&mut cache).await.expect("it continues") == nar());
	assert_eq!(server.starts(), [None, None, Some(50_000)]);
}

#[tokio::test]
async fn a_server_that_stays_silent_is_given_up_on() {
	let server = Server::default();
	let mut cache = cache(&server).await;
	server.nars(&[Answer::Silent; 9]);
	let error = text(fetch(&mut cache).await);
	assert!(
		error.contains("failed 4 times") && error.ends_with("no data for 0.3 s"),
		"{error}"
	);
	assert_eq!(server.starts().len(), 4);
}

#[tokio::test]
async fn a_slow_download_may_take_longer_than_the_limit() {
	let server = Server::default();
	let mut cache = cache(&server).await;
	server.nars(&[Answer::Slow]);
	let started = Instant::now();
	assert!(fetch(&mut cache).await.expect("it is only slow") == nar());
	assert!(started.elapsed() > IDLE * 2);
	assert_eq!(server.starts(), [None]);
}

#[tokio::test]
async fn only_transient_answers_are_retried() {
	let server = Server::default();
	let mut cache = cache(&server).await;
	server.script(Script {
		nar_answers: vec![Answer::Status(503), Answer::Status(429)],
		info_answers: vec![Answer::Status(502), Answer::CutAt(10), Answer::Silent],
		..Script::default()
	});
	assert!(fetch(&mut cache).await.expect("it recovers") == nar());
	assert_eq!(server.starts().len(), 3);

	server.nars(&[Answer::Status(404)]);
	assert!(text(fetch(&mut cache).await).contains("404"));
	assert_eq!(server.starts().len(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_busy_reader_does_not_time_out() {
	let server = Server::default();
	let mut cache = cache(&server).await;
	server.nars(&[]);
	let info = info(&mut cache).await.expect("the narinfo");
	let mut reader = cache.nar(&info).await.expect("the nar");
	let mut body = vec![0; 1000];
	reader.read_exact(&mut body).await.expect("the start");
	sleep(IDLE * 2).await;
	std::thread::sleep(IDLE * 2);
	reader.read_to_end(&mut body).await.expect("the rest");
	assert!(body == nar());
	assert_eq!(server.starts(), [None]);
}

#[tokio::test]
async fn overlapping_copies_fetch_each_path_once() {
	let server = Server::default();
	let cache = cache(&server).await;
	server.nars(&[Answer::CutAt(1000)]);
	let store = MemStore::default();
	let copy = |letters: &str| {
		let roots: Vec<StorePath> = letters.chars().map(path).collect();
		let (cache, store) = (&cache, &store);
		async move { copy_closure_parallel(cache, store, &roots, 2, &mut |_| {}).await }
	};
	let (one, two, three) = tokio::join!(copy("abcd"), copy("dcba"), copy("bcdf"));
	one.and(two).and(three).expect("all copies succeed");

	let script = server.0.lock().expect("poison");
	let mut fresh: HashMap<&str, usize> = HashMap::new();
	for (file, start) in &script.seen {
		if file.starts_with("/nar/") && start.is_none() {
			*fresh.entry(file).or_default() += 1;
		}
	}
	assert_eq!(fresh.len(), 5);
	assert!(fresh.values().all(|times| *times == 1), "{fresh:?}");
}

#[derive(Clone, Default)]
struct Retries(Arc<Mutex<Vec<String>>>, Arc<Mutex<Vec<u64>>>);

impl Visit for Retries {
	fn record_debug(&mut self, _: &Field, _: &dyn std::fmt::Debug) {}
	fn record_str(&mut self, field: &Field, value: &str) {
		if field.name() == "retry" {
			self.0.lock().expect("poison").push(value.to_owned());
		}
	}
}

impl Subscriber for Retries {
	fn enabled(&self, metadata: &Metadata<'_>) -> bool {
		metadata.is_span() && metadata.target().starts_with("nix_")
	}
	fn new_span(&self, _: &Attributes<'_>) -> Id {
		Id::from_u64(1)
	}
	fn record(&self, _: &Id, values: &Record<'_>) {
		values.record(&mut self.clone());
	}
	fn record_follows_from(&self, _: &Id, _: &Id) {}
	fn event(&self, _: &Event<'_>) {}
	fn enter(&self, id: &Id) {
		self.1.lock().expect("poison").push(id.into_u64());
	}
	fn exit(&self, _: &Id) {
		self.1.lock().expect("poison").pop();
	}
	fn current_span(&self) -> Current {
		match self.1.lock().expect("poison").last() {
			Some(id) => Current::new(Id::from_u64(*id), span_metadata()),
			None => Current::none(),
		}
	}
}

fn span_metadata() -> &'static Metadata<'static> {
	static METADATA: std::sync::OnceLock<&'static Metadata<'static>> = std::sync::OnceLock::new();
	METADATA.get_or_init(|| {
		info_span!("transferring", retry = tracing::field::Empty)
			.metadata()
			.expect("an enabled span")
	})
}

#[tokio::test]
async fn a_retry_is_shown_until_data_arrives_again() {
	let server = Server::default();
	let mut cache = cache(&server).await;
	server.nars(&[Answer::SilentAfter(1000), Answer::Status(503)]);
	let retries = Retries::default();
	// https://github.com/tokio-rs/tracing/issues/3611
	let _second = tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default());
	let _guard = tracing::subscriber::set_default(retries.clone());
	let span = info_span!("transferring", retry = tracing::field::Empty);
	let body = tracing::Instrument::instrument(fetch(&mut cache), span).await;
	assert!(body.expect("it continues") == nar());
	assert_eq!(
		*retries.0.lock().expect("poison"),
		[
			"try 2 of 4: no data for 0.3 s",
			"try 3 of 4: the server answered 503 Service Unavailable",
			"",
		]
	);
}
