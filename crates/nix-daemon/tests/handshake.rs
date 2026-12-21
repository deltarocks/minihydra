use std::path::Path;

use nix_daemon::{
	FEATURE_ADD_TEMP_ROOTS, FEATURE_QUERY_ACTIVE_BUILDS, FEATURE_QUERY_PATH_INFOS,
	StoreReadFactory, StoreWriteFactory, UnixDaemon,
};
use nix_store_path::{StoreDir, StorePath};

const SOCKET: &str = "/nix/var/nix/daemon-socket/socket";

fn skip_without_daemon() -> bool {
	if Path::new(SOCKET).exists() {
		return false;
	}
	eprintln!("skipping: {SOCKET} is not present");
	true
}

#[tokio::test]
async fn handshake_reports_capabilities() {
	if skip_without_daemon() {
		return;
	}
	let mut client = StoreWriteFactory::open(&UnixDaemon::system())
		.await
		.expect("connecting to the local daemon");
	eprintln!(
		"minor=1.{} version={:?} trust={:?} add_temp_roots={} query_path_infos={} query_active_builds={}",
		client.minor_version(),
		client.daemon_version(),
		client.trust(),
		client.has_feature(FEATURE_ADD_TEMP_ROOTS),
		client.has_feature(FEATURE_QUERY_PATH_INFOS),
		client.has_feature(FEATURE_QUERY_ACTIVE_BUILDS),
	);
	assert!(client.minor_version() >= 23);
	client.set_options().await.expect("set options");
}

// The 1.38 bump only stays wire compatible as long as we never advertise the `provenance` feature,
// which would add a field to every path info. If that ever regresses, this stops parsing.
#[tokio::test]
async fn path_info_still_round_trips() {
	if skip_without_daemon() {
		return;
	}
	let mut client = StoreReadFactory::open(&UnixDaemon::system())
		.await
		.expect("connecting to the local daemon");
	client.set_options().await.expect("set options");

	let store = std::fs::read_dir(StoreDir::Nix.as_str()).expect("reading the store");
	let sample = store
		.filter_map(Result::ok)
		.filter_map(|entry| {
			StorePath::from_base_name(StoreDir::Nix, &entry.file_name().to_string_lossy()).ok()
		})
		.filter(|path| !path.name().ends_with(".lock") && !path.name().ends_with(".drv"))
		.take(16)
		.collect::<Vec<_>>();

	let valid = client
		.query_valid_paths(&sample, false)
		.await
		.expect("querying valid paths");
	let Some(path) = valid.first() else {
		eprintln!("skipping: no valid paths sampled from the store");
		return;
	};

	let info = client
		.query_path_info(path)
		.await
		.expect("querying path info")
		.expect("a valid path has info");
	assert_eq!(&info.path, path);
	assert!(!info.nar_hash.is_empty());

	let batched = client
		.query_path_infos(&valid)
		.await
		.expect("batch querying path info");
	assert_eq!(batched.len(), valid.len());

	// The batched op is a fleet extension, unlike the per path one nix itself uses, so the two are
	// compared field by field. Signatures are the field that matters: a copy whose path info lost them
	// is rejected by the destination for lacking a signature by a trusted key, and the source store
	// still looks perfectly signed when inspected by hand.
	for one in &batched {
		let single = client
			.query_path_info(&one.path)
			.await
			.expect("querying path info")
			.expect("a valid path has info");
		assert_eq!(
			one, &single,
			"the batched path info of {} disagrees with the per path one",
			one.path
		);
	}

	client
		.add_temp_roots(&valid)
		.await
		.expect("rooting the sampled paths");
}
