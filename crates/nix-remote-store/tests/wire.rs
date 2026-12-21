use std::convert::Infallible;
use std::sync::{Arc, Mutex};

use bytes::Bytes;
use http_body_util::{BodyExt as _, Full};
use hyper::body::Incoming;
use hyper::service::service_fn;
use hyper::{Request, Response};
use hyper_util::rt::TokioIo;
use nix_daemon::{PathInfo, StoreWrite};
use nix_remote_store::AtticCache;
use nix_store_path::{DrvPath, StorePath};
use serde_json::Value;
use tokio::net::TcpListener;
use tokio::spawn;

#[derive(Debug)]
struct Captured {
	path: String,
	narinfo: Option<String>,
	preamble: Option<usize>,
	body: Bytes,
}

type Log = Arc<Mutex<Vec<Captured>>>;

async fn handle(log: Log, req: Request<Incoming>) -> Result<Response<Full<Bytes>>, Infallible> {
	let path = req.uri().path().to_owned();
	assert_eq!(
		req.headers()
			.get("authorization")
			.map(|v| v.to_str().expect("ascii")),
		Some("bearer test-token")
	);
	let narinfo = req
		.headers()
		.get("X-Attic-Nar-Info")
		.map(|v| v.to_str().expect("ascii").to_owned());
	let preamble = req
		.headers()
		.get("X-Attic-Nar-Info-Preamble-Size")
		.map(|v| v.to_str().expect("ascii").parse().expect("number"));
	let body = req.collect().await.expect("body").to_bytes();

	let response = if path.ends_with("get-missing-paths") {
		let request: Value = serde_json::from_slice(&body).expect("json request");
		let hashes = request["store_path_hashes"].as_array().expect("array");
		let missing = hashes
			.iter()
			.map(|hash| hash.as_str().expect("string"))
			.filter(|hash| hash.starts_with('a'))
			.collect::<Vec<_>>();
		serde_json::json!({ "missing_paths": missing }).to_string()
	} else {
		serde_json::json!({ "kind": "Uploaded" }).to_string()
	};

	log.lock().expect("lock").push(Captured {
		path,
		narinfo,
		preamble,
		body,
	});
	Ok(Response::new(Full::new(Bytes::from(response))))
}

async fn server() -> (String, Log) {
	let log: Log = Arc::new(Mutex::new(Vec::new()));
	let listener = TcpListener::bind(("127.0.0.1", 0)).await.expect("bind");
	let port = listener.local_addr().expect("addr").port();
	let accept_log = log.clone();
	spawn(async move {
		loop {
			let (stream, _) = listener.accept().await.expect("accept");
			let log = accept_log.clone();
			spawn(async move {
				let service = service_fn(move |req| handle(log.clone(), req));
				let _ = hyper::server::conn::http1::Builder::new()
					.serve_connection(TokioIo::new(stream), service)
					.await;
			});
		}
	});
	(format!("http://127.0.0.1:{port}"), log)
}

fn path(path: &str) -> StorePath {
	StorePath::parse(path).expect("a valid store path")
}

fn info(name: &str, references: Vec<StorePath>) -> PathInfo {
	PathInfo {
		path: path(&format!(
			"/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-{name}"
		)),
		deriver: Some(
			DrvPath::parse(&format!(
				"/nix/store/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-{name}.drv"
			))
			.expect("a valid derivation path"),
		),
		nar_hash: "1f2b3c4d5e6f70818293a4b5c6d7e8f90a1b2c3d4e5f60718293a4b5c6d7e8f9".to_owned(),
		references,
		registration_time: 0,
		nar_size: 13,
		ultimate: true,
		sigs: vec!["key-1:sig".to_owned()],
		ca: None,
	}
}

#[tokio::test]
async fn query_valid_uses_hashes() {
	let (endpoint, log) = server().await;
	let mut cache = AtticCache::new(&endpoint, "test".to_owned(), "test-token").expect("client");

	let present = path("/nix/store/cccccccccccccccccccccccccccccccc-present");
	let absent = path("/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-absent");
	let valid = cache
		.query_valid(&[present.clone(), absent])
		.await
		.expect("query");
	assert_eq!(valid, vec![present]);

	let log = log.lock().expect("lock");
	let request: Value = serde_json::from_slice(&log[0].body).expect("json");
	assert_eq!(request["cache"], "test");
	assert_eq!(
		request["store_path_hashes"],
		serde_json::json!([
			"cccccccccccccccccccccccccccccccc",
			"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
		])
	);
}

#[tokio::test]
async fn upload_sends_narinfo_header() {
	let (endpoint, log) = server().await;
	let mut cache = AtticCache::new(&endpoint, "test".to_owned(), "test-token").expect("client");

	let info = info(
		"hello",
		vec![path("/nix/store/dddddddddddddddddddddddddddddddd-dep")],
	);
	let nar = b"nix-archive-1".as_slice();
	cache.add(&info, nar).await.expect("upload");

	let log = log.lock().expect("lock");
	let captured = &log[0];
	assert_eq!(captured.path, "/_api/v1/upload-path");
	assert_eq!(captured.preamble, None);
	assert_eq!(captured.body, Bytes::from_static(b"nix-archive-1"));

	let narinfo: Value = serde_json::from_str(captured.narinfo.as_ref().expect("header")).unwrap();
	assert_eq!(narinfo["cache"], "test");
	assert_eq!(
		narinfo["store_path_hash"],
		"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
	);
	assert_eq!(
		narinfo["store_path"],
		"/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-hello"
	);
	assert_eq!(
		narinfo["references"],
		serde_json::json!(["dddddddddddddddddddddddddddddddd-dep"])
	);
	assert_eq!(
		narinfo["deriver"],
		"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-hello.drv"
	);
	assert_eq!(
		narinfo["nar_hash"],
		"sha256:1f2b3c4d5e6f70818293a4b5c6d7e8f90a1b2c3d4e5f60718293a4b5c6d7e8f9"
	);
	assert_eq!(narinfo["nar_size"], 13);
	assert_eq!(narinfo["ca"], Value::Null);
	assert_eq!(narinfo["system"], Value::Null);
}

#[tokio::test]
async fn large_narinfo_moves_to_preamble() {
	let (endpoint, log) = server().await;
	let mut cache = AtticCache::new(&endpoint, "test".to_owned(), "test-token").expect("client");

	let references = (0..100)
		.map(|i| path(&format!("/nix/store/{:0>32}-reference-number-{i}", i)))
		.collect::<Vec<_>>();
	let info = info("big", references);
	let nar = b"nix-archive-1".as_slice();
	cache.add(&info, nar).await.expect("upload");

	let log = log.lock().expect("lock");
	let captured = &log[0];
	assert_eq!(captured.narinfo, None);
	let preamble = captured.preamble.expect("preamble size");
	assert!(preamble >= 4096);
	assert_eq!(captured.body.len(), preamble + 13);
	assert_eq!(&captured.body[preamble..], b"nix-archive-1");

	let narinfo: Value = serde_json::from_slice(&captured.body[..preamble]).expect("json preamble");
	assert_eq!(narinfo["references"].as_array().expect("array").len(), 100);
}
