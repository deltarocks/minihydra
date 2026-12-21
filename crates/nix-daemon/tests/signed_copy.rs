use std::path::Path;

use nix_daemon::{StoreReadFactory, UnixDaemon, copy_closure_parallel, forward_settings};
use nix_store_path::{StoreDir, StorePath};

const SOCKET: &str = "/nix/var/nix/daemon-socket/socket";

/// A second daemon, serving an empty store with `require-sigs` on, so that a copy through this crate
/// is checked the same way a deploy target checks it. Point this at a socket made with
/// `NIX_DAEMON_SOCKET_PATH=<sock> NIX_CONFIG='require-sigs = true' nix daemon --store <dir>`.
const DEST_SOCKET_ENV: &str = "NIX_DAEMON_TEST_SOCKET";

/// Copies a path that the local store holds with a signature into a store that demands one. The
/// signature is known good - it is the same bytes nix itself verifies - so a rejection here is this
/// crate mangling the path info it sends, not a key problem.
#[tokio::test]
async fn signed_path_survives_a_copy() {
	let Ok(dest) = std::env::var(DEST_SOCKET_ENV) else {
		eprintln!("skipping: {DEST_SOCKET_ENV} is not set");
		return;
	};
	if !Path::new(SOCKET).exists() {
		eprintln!("skipping: {SOCKET} is not present");
		return;
	}

	// The destination is started with an empty `trusted-public-keys`, so a signed path can only be
	// accepted if this list reaches it over `SetOptions`. That is what nix's own client does, and what
	// this crate has to do to agree with it.
	if let Ok(keys) = std::env::var("NIX_DAEMON_TEST_KEYS") {
		forward_settings(vec![("trusted-public-keys".to_owned(), keys)]);
	}

	let src = UnixDaemon::system();
	let mut reader = StoreReadFactory::open(&src)
		.await
		.expect("connecting to the local daemon");

	let store = std::fs::read_dir(StoreDir::Nix.as_str()).expect("reading the store");
	let sample = store
		.filter_map(Result::ok)
		.filter_map(|entry| {
			StorePath::from_base_name(StoreDir::Nix, &entry.file_name().to_string_lossy()).ok()
		})
		.filter(|path| !path.name().ends_with(".lock") && !path.name().ends_with(".drv"))
		.take(400)
		.collect::<Vec<_>>();

	let infos = reader
		.query_path_infos(&sample)
		.await
		.expect("querying path info");
	let mut candidates: Vec<_> = infos
		.into_iter()
		.filter(|info| !info.sigs.is_empty())
		.filter(|info| info.nar_size < 8 * 1024 * 1024)
		.collect();
	// References are part of what the signature covers, and a self reference is the case most likely
	// to be mishandled, so the widest ones go first rather than the cheapest.
	candidates.sort_by_key(|info| std::cmp::Reverse(info.references.len()));
	candidates.truncate(8);
	assert!(!candidates.is_empty(), "no signed path in the store");

	let dst = UnixDaemon::new(&dest);
	let mut failed = Vec::new();
	for info in &candidates {
		let refs_self = info.references.contains(&info.path);
		let result = copy_closure_parallel(&src, &dst, &[info.path.clone()], 1, &mut |_| {}).await;
		eprintln!(
			"{} refs={} self={} {}",
			info.path,
			info.references.len(),
			refs_self,
			match &result {
				Ok(()) => "ok".to_owned(),
				Err(e) => format!("FAILED: {e:#}"),
			}
		);
		if result.is_err() {
			failed.push(info.path.clone());
		}
	}
	assert!(failed.is_empty(), "signed paths were rejected: {failed:#?}");

	// Without this the test passes just as happily against a store that checks nothing.
	let unsigned: Vec<_> = reader
		.query_path_infos(&sample)
		.await
		.expect("querying path info")
		.into_iter()
		// A content addressed path verifies itself, so it is accepted with no signature at all and
		// would make this control pass against a store that checks nothing.
		.filter(|info| info.sigs.is_empty() && info.ca.is_none() && info.nar_size < 1024 * 1024)
		.collect();
	let Some(unsigned) = unsigned.first() else {
		panic!("no unsigned path to check the destination with");
	};
	let rejected =
		copy_closure_parallel(&src, &dst, &[unsigned.path.clone()], 1, &mut |_| {}).await;
	eprintln!("control, unsigned {}: {rejected:?}", unsigned.path);
	assert!(
		rejected.is_err(),
		"the destination accepted an unsigned path, so it is not checking signatures and this \
         test proves nothing"
	);
}
