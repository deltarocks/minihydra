use std::time::Duration;

use nix_daemon::copy_closure_parallel;
use nix_daemon::testing::{MemStore, info, path};

fn seeded_source() -> MemStore {
	let src = MemStore::default();
	src.insert(info(&path("mesa"), &[], 4096));
	src.insert(info(&path("a"), &[&path("mesa")], 64));
	src.insert(info(&path("b"), &[&path("mesa")], 64));
	src
}

#[tokio::test(flavor = "multi_thread")]
async fn independent_paths_transfer_concurrently() {
	let src = MemStore::default();
	src.insert(info(&path("obs"), &[], 4096));
	src.insert(info(&path("miopen"), &[], 4096));
	src.insert(info(
		&path("system-path"),
		&[&path("obs"), &path("miopen")],
		64,
	));
	let dst = MemStore::default();
	dst.delay_add(&path("obs"), Duration::from_millis(150));
	dst.delay_add(&path("miopen"), Duration::from_millis(150));

	copy_closure_parallel(&src, &dst, &[path("system-path")], 2, &mut |_| {})
		.await
		.expect("copy");

	assert!(dst.has(&path("system-path")));
	assert_eq!(
		dst.state
			.peak_adds
			.load(std::sync::atomic::Ordering::SeqCst),
		2,
		"independent paths transfer in parallel when pairs are available"
	);
}

#[tokio::test(flavor = "multi_thread")]
async fn unordered_destination_ignores_reference_chains() {
	let src = MemStore::default();
	src.insert(info(&path("base"), &[], 4096));
	src.insert(info(&path("mid"), &[&path("base")], 4096));
	src.insert(info(&path("top"), &[&path("mid")], 4096));
	let dst = MemStore::unordered();
	for name in ["base", "mid", "top"] {
		dst.delay_add(&path(name), Duration::from_millis(150));
	}

	copy_closure_parallel(&src, &dst, &[path("top")], 3, &mut |_| {})
		.await
		.expect("copy");

	assert_eq!(
		dst.state
			.peak_adds
			.load(std::sync::atomic::Ordering::SeqCst),
		3,
		"a whole reference chain uploads at once when the destination does not order"
	);
}

#[tokio::test(flavor = "multi_thread")]
async fn overlapping_copies_transfer_shared_dependency_once() {
	let src = seeded_source();
	let dst = MemStore::default();
	dst.delay_add(&path("mesa"), Duration::from_millis(100));

	let roots_a = [path("a")];
	let roots_b = [path("b")];
	let mut sink_a = |_: nix_daemon::CopyEvent<'_>| {};
	let mut sink_b = |_: nix_daemon::CopyEvent<'_>| {};
	let (a, b) = tokio::join!(
		copy_closure_parallel(&src, &dst, &roots_a, 2, &mut sink_a),
		copy_closure_parallel(&src, &dst, &roots_b, 2, &mut sink_b),
	);
	a.expect("copy of a");
	b.expect("copy of b");

	assert!(dst.has(&path("a")));
	assert!(dst.has(&path("b")));
	assert!(dst.has(&path("mesa")));
	assert_eq!(
		dst.adds(&path("mesa")),
		1,
		"shared dependency uploaded once"
	);
}

#[tokio::test(flavor = "multi_thread")]
async fn waiter_takes_over_when_the_claimant_dies() {
	let src = seeded_source();
	let dst = MemStore::default();
	dst.delay_add(&path("mesa"), Duration::from_millis(50));
	dst.fail_next_add(&path("mesa"), 1);

	let roots_a = [path("a")];
	let roots_b = [path("b")];
	let mut sink_a = |_: nix_daemon::CopyEvent<'_>| {};
	let mut sink_b = |_: nix_daemon::CopyEvent<'_>| {};
	let (a, b) = tokio::join!(
		copy_closure_parallel(&src, &dst, &roots_a, 2, &mut sink_a),
		copy_closure_parallel(&src, &dst, &roots_b, 2, &mut sink_b),
	);

	let (failed, survived, root) = if a.is_err() {
		(a, b, path("b"))
	} else {
		(b, a, path("a"))
	};
	assert!(
		failed.is_err(),
		"the copy that hit the injected failure fails"
	);
	survived.expect("the waiting copy takes the transfer over");
	assert!(dst.has(&path("mesa")));
	assert!(dst.has(&root));
	assert_eq!(
		dst.adds(&path("mesa")),
		2,
		"one failed attempt, one takeover"
	);
}

#[tokio::test(flavor = "multi_thread")]
async fn later_copies_skip_paths_already_claimed_done() {
	let src = seeded_source();
	let dst = MemStore::default();

	copy_closure_parallel(&src, &dst, &[path("a")], 1, &mut |_| {})
		.await
		.expect("first copy");
	// The destination stops reporting mesa as valid, the way a laggy binary cache index would. The
	// completed claim from the first copy is what stops the second one from uploading it again.
	dst.state.hidden.lock().expect("lock").insert(path("mesa"));
	copy_closure_parallel(&src, &dst, &[path("b")], 1, &mut |_| {})
		.await
		.expect("second copy");

	assert_eq!(
		dst.adds(&path("mesa")),
		1,
		"a completed claim stands in for a destination query"
	);
}
