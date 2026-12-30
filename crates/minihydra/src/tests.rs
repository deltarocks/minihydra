use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use nix_daemon::BuildStatus;
use nix_daemon::testing::info;
use nix_drv::DrvGraph;
use nix_remote_store::AtticCache;
use nix_store_path::StorePath;

use crate::builder::Builder;
use crate::failure::{BuildFailure, FailureKind};
use crate::schedule::{
	BuildEvent, BuildReport, CacheMode, DrvOutcome, Hydra, HydraOpts, Job, RootDest, SweepStats,
	Want, WantOutcome,
};
use crate::store::BuilderStore;
use crate::testing::*;
use tokio_util::sync::CancellationToken;

const X86: &str = "x86_64-linux";
const ARM: &str = "aarch64-linux";

fn hydra(local: &Arc<FakeDaemon>, builders: Vec<Arc<Builder>>, opts: HydraOpts) -> Hydra {
	Hydra::with_local(
		builders,
		None,
		Vec::new(),
		opts,
		BuilderStore::fake(local.clone()),
	)
	.expect("a fake fleet always has builders")
}

async fn run(
	hydra: &Hydra,
	graph: &DrvGraph,
	roots: RootDest,
	events: &Events,
) -> Result<BuildReport> {
	run_with(hydra, graph, roots, None, None, events).await
}

async fn run_with(
	hydra: &Hydra,
	graph: &DrvGraph,
	roots: RootDest,
	target: Option<&Arc<FakeDaemon>>,
	previous: Option<StorePath>,
	events: &Events,
) -> Result<BuildReport> {
	let mut job = Job::root(graph, &["out".to_owned()], roots);
	job.target = target.map(|daemon| (daemon.name.clone(), BuilderStore::fake(daemon.clone())));
	job.previous = previous;
	hydra.submit(job, &events.sink()).await
}

fn assert_rooted_before_use(daemons: &[&Arc<FakeDaemon>]) {
	for daemon in daemons {
		assert_eq!(
			daemon.used_without_root(),
			Vec::<StorePath>::new(),
			"{} read or built from paths it never rooted",
			daemon.name
		);
	}
}

#[tokio::test(start_paused = true)]
async fn plans_only_what_is_missing() {
	let local = FakeDaemon::new("local");
	let b0 = FakeDaemon::new("b0");
	let b1 = FakeDaemon::new("b1").holding([output("c", &[], 64)]);
	let hydra = hydra(
		&local,
		vec![builder(&b0, X86, 2).await, builder(&b1, X86, 2).await],
		opts(),
	);
	let graph = graph(
		"a",
		vec![
			node("a", &["b"], &[]),
			node("b", &["c"], &[]),
			node("c", &[], &[]),
		],
	);
	let events = Events::default();

	run(&hydra, &graph, RootDest::Local, &events)
		.await
		.expect("build");

	insta::assert_debug_snapshot!(summarize(&events.take()));
	assert_eq!(b1.built(), vec![drv("b"), drv("a")]);
	assert!(b0.built().is_empty());
	assert!(local.store.has(&out("a")));
	assert_rooted_before_use(&[&b0, &b1]);
}

#[tokio::test(start_paused = true)]
async fn placement_prefers_the_holder_of_large_inputs() {
	let local = FakeDaemon::new("local");
	let b0 = FakeDaemon::new("b0");
	let b1 = FakeDaemon::new("b1").holding([output("c", &[], 4 << 30)]);
	let hydra = hydra(
		&local,
		vec![builder(&b0, X86, 2).await, builder(&b1, X86, 2).await],
		opts(),
	);
	let graph = graph("b", vec![node("b", &["c"], &[]), node("c", &[], &[])]);
	let events = Events::default();

	run(&hydra, &graph, RootDest::None, &events)
		.await
		.expect("build");

	insta::assert_debug_snapshot!(summarize(&events.take()));
	assert_eq!(b1.built(), vec![drv("b")]);
	assert!(b0.built().is_empty());
	assert_eq!(
		b0.store.adds(&out("c")),
		0,
		"nothing was shipped to the idle builder"
	);
	assert_rooted_before_use(&[&b0, &b1]);
}

#[tokio::test(start_paused = true)]
async fn inputs_are_transferred_before_the_build() {
	let local = FakeDaemon::new("local");
	let b0 = FakeDaemon::new("b0");
	let b1 = FakeDaemon::new("b1").holding([output("c", &[], 4 << 30)]);
	let hydra = hydra(
		&local,
		vec![builder(&b0, X86, 2).await, builder(&b1, ARM, 2).await],
		opts(),
	);
	let graph = graph("b", vec![node("b", &["c"], &[]), node("c", &[], &[])]);
	let events = Events::default();

	run(&hydra, &graph, RootDest::Local, &events)
		.await
		.expect("build");

	insta::assert_debug_snapshot!(summarize(&events.take()));
	assert_eq!(b0.built(), vec![drv("b")]);
	assert_eq!(b0.store.adds(&out("c")), 1);
	assert!(b0.rooted(&out("c")));
	assert!(local.store.has(&out("b")));
	assert_rooted_before_use(&[&b0, &b1]);
}

#[tokio::test(start_paused = true)]
async fn substitutes_when_no_builder_accepts() {
	let local = FakeDaemon::new("local");
	let b0 = FakeDaemon::new("b0").substituting([output("a", &[], 64)]);
	let b1 = FakeDaemon::new("b1").substituting([output("a", &[], 64)]);
	let hydra = hydra(
		&local,
		vec![builder(&b0, X86, 2).await, builder(&b1, X86, 2).await],
		opts(),
	);
	let mut arm = node("a", &[], &[]);
	arm.system = ARM.to_owned();
	let graph = graph("a", vec![arm]);
	let events = Events::default();

	run(&hydra, &graph, RootDest::Local, &events)
		.await
		.expect("substituted");

	insta::assert_debug_snapshot!(summarize(&events.take()));
	assert_eq!(b0.build_calls("a") + b1.build_calls("a"), 0);
	assert!(local.store.has(&out("a")));
	assert_rooted_before_use(&[&b0, &b1]);
}

#[tokio::test(start_paused = true)]
async fn deploy_target_never_touches_local() {
	let local = FakeDaemon::new("local");
	let b0 = FakeDaemon::new("b0");
	let target = FakeDaemon::new("target");
	let hydra = hydra(&local, vec![builder(&b0, X86, 2).await], opts());
	let graph = graph("a", vec![node("a", &[], &[])]);
	let events = Events::default();

	run(
		&hydra,
		&graph,
		RootDest::Store {
			name: "target".to_owned(),
			store: BuilderStore::fake(target.clone()),
		},
		&events,
	)
	.await
	.expect("delivered");

	insta::assert_debug_snapshot!(summarize(&events.take()));
	assert!(target.store.has(&out("a")));
	assert!(!local.store.has(&out("a")));
	let negative_ttl = ("narinfo-cache-negative-ttl".to_owned(), "0".to_owned());
	assert!(
		target
			.options
			.lock()
			.expect("lock")
			.iter()
			.any(|options| options.contains(&negative_ttl)),
		"the target forgets cache misses before it is asked to substitute"
	);
	assert_rooted_before_use(&[&b0]);
}

#[tokio::test(start_paused = true)]
async fn airgapped_target_takes_a_copy_instead_of_substituting() {
	let local = FakeDaemon::new("local");
	let b0 = FakeDaemon::new("b0");
	let target = FakeDaemon::new("target").airgapped();
	let hydra = hydra(&local, vec![builder(&b0, X86, 2).await], opts());
	let graph = graph("a", vec![node("a", &[], &[])]);
	let events = Events::default();

	run(
		&hydra,
		&graph,
		RootDest::Store {
			name: "target".to_owned(),
			store: BuilderStore::fake(target.clone()),
		},
		&events,
	)
	.await
	.expect("delivered");

	assert!(target.store.has(&out("a")));
	assert_rooted_before_use(&[&b0]);
}

#[tokio::test(start_paused = true)]
async fn airgapped_target_takes_what_local_already_holds() {
	let local = FakeDaemon::new("local").holding([output("a", &[], 64)]);
	let b0 = FakeDaemon::new("b0");
	let target = FakeDaemon::new("target").airgapped();
	let hydra = hydra(&local, vec![builder(&b0, X86, 2).await], opts());
	let graph = graph("a", vec![node("a", &[], &[])]);
	let events = Events::default();

	run(
		&hydra,
		&graph,
		RootDest::Store {
			name: "target".to_owned(),
			store: BuilderStore::fake(target.clone()),
		},
		&events,
	)
	.await
	.expect("delivered");

	assert!(target.store.has(&out("a")));
	assert_eq!(b0.build_calls("a"), 0);
}

#[tokio::test(start_paused = true)]
async fn orphan_inputs_are_substituted_locally_and_relayed() {
	let local = FakeDaemon::new("local").substituting([source("s", 64)]);
	let b0 = FakeDaemon::new("b0");
	let hydra = hydra(&local, vec![builder(&b0, X86, 2).await], opts());
	let graph = graph("a", vec![node("a", &[], &["s"])]);
	let events = Events::default();

	run(&hydra, &graph, RootDest::Local, &events)
		.await
		.expect("relayed");

	insta::assert_debug_snapshot!(summarize(&events.take()));
	assert!(local.store.has(&src("s")));
	assert!(b0.store.has(&src("s")));
	assert_eq!(b0.built(), vec![drv("a")]);
	assert_rooted_before_use(&[&b0]);
}

#[tokio::test(start_paused = true)]
async fn failure_taints_dependents() {
	let local = FakeDaemon::new("local");
	let b0 = FakeDaemon::new("b0").on_build(
		"c",
		Outcome::Fail {
			status: BuildStatus::PermanentFailure,
			message: "builder failed with exit code 1".to_owned(),
		},
	);
	let hydra = hydra(&local, vec![builder(&b0, X86, 2).await], opts());
	let graph = graph(
		"a",
		vec![
			node("a", &["b"], &[]),
			node("b", &["c"], &[]),
			node("c", &[], &[]),
		],
	);
	let events = Events::default();

	let error = match run(&hydra, &graph, RootDest::Local, &events).await {
		Ok(_) => panic!("the root cannot be built"),
		Err(error) => error,
	};

	insta::assert_debug_snapshot!(summarize(&events.take()));
	let text = format!("{error:#}");
	assert!(text.starts_with("1 derivation(s) failed:"), "{text}");
	assert!(text.contains("c ("), "{text}");
	assert_eq!(b0.build_calls("b"), 0);
	assert_eq!(b0.build_calls("a"), 0);
}

#[tokio::test(start_paused = true)]
async fn only_failed_builds_mark_their_span() {
	let (spans, _guards) = Spans::capture();
	let local = FakeDaemon::new("local");
	let b0 = FakeDaemon::new("b0")
		.on_build(
			"c",
			Outcome::Fail {
				status: BuildStatus::PermanentFailure,
				message: "exit code 1\nlast log line".to_owned(),
			},
		)
		.on_build(
			"flaky",
			Outcome::FailThenBuilt {
				times: 1,
				message: "connection reset by peer".to_owned(),
			},
		);
	let hydra = hydra(
		&local,
		vec![builder(&b0, X86, 2).await],
		HydraOpts {
			build_attempts: 2,
			..opts()
		},
	);
	let graph = graph(
		"a",
		vec![
			node("a", &["b", "flaky"], &[]),
			node("b", &["c"], &[]),
			node("c", &[], &[]),
			node("flaky", &[], &[]),
		],
	);

	let result = run(&hydra, &graph, RootDest::Local, &Events::default()).await;

	assert!(result.is_err());
	assert_eq!(b0.build_calls("flaky"), 2);
	let build = |name: &str, entered: bool, follows: &[&str]| BuildSpan {
		drv: name.to_owned(),
		entered,
		follows: follows.iter().map(|name| (*name).to_owned()).collect(),
		..BuildSpan::default()
	};
	assert_eq!(
		spans.builds(),
		[
			build("a", false, &["b", "flaky"]),
			build("b", false, &["c"]),
			BuildSpan {
				error: Some("exit code 1 (c failed on b0 (PermanentFailure))".to_owned()),
				..build("c", true, &[])
			},
			build("flaky", true, &[]),
		]
	);
}

#[tokio::test(start_paused = true)]
async fn failure_includes_daemon_errors() {
	let local = FakeDaemon::new("local");
	let b0 = FakeDaemon::new("b0")
		.logging(
			"a",
			&[
				"\x1b[35;1mwarning:\x1b[0m unable to download 'https://cache.example/nix-cache-info': HTTP error 401\n",
				"\x1b[31;1merror:\x1b[0m hash mismatch in fixed-output derivation '/nix/store/x-a.drv':\n         specified: sha256-A\n            got:    sha256-B\n",
			],
		)
		.on_build(
			"a",
			Outcome::Fail {
				status: BuildStatus::DependencyFailed,
				message: "build of resolved derivation '/nix/store/x-a.drv' failed".to_owned(),
			},
		);
	let hydra = hydra(&local, vec![builder(&b0, X86, 2).await], opts());
	let graph = graph("a", vec![node("a", &[], &[])]);
	let events = Events::default();

	let error = match run(&hydra, &graph, RootDest::Local, &events).await {
		Ok(_) => panic!("the root cannot be built"),
		Err(error) => error,
	};

	let text = format!("{error:#}");
	assert!(text.contains("build of resolved derivation"), "{text}");
	assert!(
		text.contains("hash mismatch in fixed-output derivation"),
		"{text}"
	);
	assert!(text.contains("got:    sha256-B"), "{text}");
	assert!(!text.contains("HTTP error 401"), "{text}");
	assert_eq!(b0.build_calls("a"), 1);
}

#[tokio::test(start_paused = true)]
async fn transient_failures_are_retried() {
	let local = FakeDaemon::new("local");
	let b0 = FakeDaemon::new("b0").on_build(
		"a",
		Outcome::FailThenBuilt {
			times: 1,
			message: "connection reset by peer".to_owned(),
		},
	);
	let hydra = hydra(
		&local,
		vec![builder(&b0, X86, 2).await],
		HydraOpts {
			build_attempts: 2,
			..opts()
		},
	);
	let graph = graph("a", vec![node("a", &[], &[])]);
	let events = Events::default();

	run(&hydra, &graph, RootDest::Local, &events)
		.await
		.expect("second attempt succeeds");

	insta::assert_debug_snapshot!(summarize(&events.take()));
	assert_eq!(b0.build_calls("a"), 2);
	assert!(local.store.has(&out("a")));
}

#[tokio::test(start_paused = true)]
async fn concurrent_jobs_build_a_shared_derivation_once() {
	let (spans, _guards) = Spans::capture();
	let local = FakeDaemon::new("local");
	let b0 = FakeDaemon::new("b0").delaying("c", Duration::from_secs(1));
	let hydra = hydra(&local, vec![builder(&b0, X86, 4).await], opts());
	let first = graph("a1", vec![node("a1", &["c"], &[]), node("c", &[], &[])]);
	let second = graph("a2", vec![node("a2", &["c"], &[]), node("c", &[], &[])]);
	let events_first = Events::default();
	let events_second = Events::default();

	let (first, second) = tokio::join!(
		run(&hydra, &first, RootDest::Local, &events_first),
		run(&hydra, &second, RootDest::Local, &events_second),
	);
	first.expect("first job");
	second.expect("second job");

	insta::assert_debug_snapshot!("concurrent_jobs_first", summarize(&events_first.take()));
	insta::assert_debug_snapshot!("concurrent_jobs_second", summarize(&events_second.take()));
	assert_eq!(b0.build_calls("c"), 1);
	assert!(local.store.has(&out("a1")));
	assert!(local.store.has(&out("a2")));
	assert_rooted_before_use(&[&b0]);
	let builds = spans.builds();
	assert_eq!(builds.len(), 4);
	assert!(
		builds.iter().all(|build| build.entered && !build.cancelled),
		"{builds:?}"
	);
	let shared: Vec<&[String]> = builds
		.iter()
		.filter(|build| build.drv == "c")
		.map(|build| build.follows.as_slice())
		.collect();
	assert!(
		matches!(shared[..], [[], [other]] | [[other], []] if other == "c"),
		"only the waiting build follows the other one: {builds:?}"
	);
}

#[tokio::test(start_paused = true)]
async fn overlapping_describes_query_each_path_once() {
	let local = FakeDaemon::new("local");
	let b0 = FakeDaemon::new("b0");
	let b1 = FakeDaemon::new("b1")
		.holding([output("base", &[], 4 << 30)])
		.slow_infos(Duration::from_millis(50));
	let hydra = hydra(
		&local,
		vec![builder(&b0, X86, 4).await, builder(&b1, X86, 4).await],
		opts(),
	);
	let graph = graph(
		"top",
		vec![
			node("top", &["left", "right"], &[]),
			node("left", &["base"], &[]),
			node("right", &["base"], &[]),
			node("base", &[], &[]),
		],
	);
	let events = Events::default();

	run(&hydra, &graph, RootDest::None, &events)
		.await
		.expect("build");

	let mut lines = summarize(&events.take());
	lines.sort();
	insta::assert_debug_snapshot!(lines);
	assert_eq!(b1.info_reads(&out("base")), 1);
	assert_eq!(b1.built().len(), 3);
	assert_rooted_before_use(&[&b0, &b1]);
}

#[tokio::test(start_paused = true)]
async fn present_paths_are_rooted_on_the_builder_that_has_them() {
	let local = FakeDaemon::new("local");
	let b0 = FakeDaemon::new("b0");
	let b1 = FakeDaemon::new("b1").holding([output("c", &[], 64), output("d", &[], 64)]);
	let hydra = hydra(
		&local,
		vec![builder(&b0, X86, 2).await, builder(&b1, X86, 2).await],
		opts(),
	);
	let graph = graph(
		"a",
		vec![
			node("a", &["c", "d"], &[]),
			node("c", &[], &[]),
			node("d", &[], &[]),
		],
	);
	let events = Events::default();

	run(&hydra, &graph, RootDest::None, &events)
		.await
		.expect("build");

	insta::assert_debug_snapshot!(summarize(&events.take()));
	assert!(b1.rooted(&out("c")));
	assert!(b1.rooted(&out("d")));
	assert!(!b0.rooted(&out("c")));
	assert_rooted_before_use(&[&b0, &b1]);
}

#[tokio::test(start_paused = true)]
async fn target_paths_are_neither_rebuilt_nor_fetched_elsewhere() {
	let local = FakeDaemon::new("local");
	let b0 = FakeDaemon::new("b0");
	let target = FakeDaemon::new("target").holding([output("c", &[], 4 << 30)]);
	let hydra = hydra(&local, vec![builder(&b0, X86, 2).await], opts());
	let graph = graph("a", vec![node("a", &["c"], &[]), node("c", &[], &[])]);
	let events = Events::default();

	run(
		&hydra,
		&graph,
		RootDest::Store {
			name: "target".to_owned(),
			store: BuilderStore::fake(target.clone()),
		},
		&events,
	)
	.await
	.expect("build");

	insta::assert_debug_snapshot!(summarize(&events.take()));
	assert_eq!(b0.build_calls("c"), 0, "the target already has c");
	assert_eq!(b0.built(), vec![drv("a")]);
	assert_eq!(b0.store.adds(&out("c")), 1, "c came from the target");
	assert!(target.store.has(&out("a")));
	assert!(target.rooted(&out("c")));
	assert_rooted_before_use(&[&b0, &target]);
}

#[tokio::test(start_paused = true)]
async fn target_serves_a_relay_build_without_being_the_destination() {
	let local = FakeDaemon::new("local");
	let b0 = FakeDaemon::new("b0");
	let target = FakeDaemon::new("target").holding([output("c", &[], 4 << 30)]);
	let hydra = hydra(&local, vec![builder(&b0, X86, 2).await], opts());
	let graph = graph("a", vec![node("a", &["c"], &[]), node("c", &[], &[])]);
	let events = Events::default();

	run_with(
		&hydra,
		&graph,
		RootDest::Local,
		Some(&target),
		None,
		&events,
	)
	.await
	.expect("build");

	insta::assert_debug_snapshot!(summarize(&events.take()));
	assert_eq!(b0.build_calls("c"), 0);
	assert!(local.store.has(&out("a")));
	assert!(
		local.store.has(&out("c")),
		"the result closure reached the local store"
	);
	assert!(
		!target.store.has(&out("a")),
		"a relay job never writes to the target"
	);
	assert_rooted_before_use(&[&b0, &target]);
}

#[tokio::test(start_paused = true)]
async fn predicted_runtime_paths_are_delivered_before_the_root_exists() {
	let local = FakeDaemon::new("local");
	let b0 = FakeDaemon::new("b0").on_build(
		"a",
		Outcome::Fail {
			status: BuildStatus::PermanentFailure,
			message: "builder failed with exit code 1".to_owned(),
		},
	);
	let previous = old("system");
	let target = FakeDaemon::new("target").holding([
		info(&previous, &[&old("b-1.0"), &old("unrelated")], 64),
		info(&old("b-1.0"), &[], 64),
		info(&old("unrelated"), &[], 64),
	]);
	let hydra = hydra(&local, vec![builder(&b0, X86, 2).await], opts());
	let graph = graph(
		"a",
		vec![
			node("a", &["b-2.0", "d"], &[]),
			node("b-2.0", &[], &[]),
			node("d", &[], &[]),
		],
	);
	let events = Events::default();

	let outcome = run_with(
		&hydra,
		&graph,
		RootDest::Store {
			name: "target".to_owned(),
			store: BuilderStore::fake(target.clone()),
		},
		None,
		Some(previous),
		&events,
	)
	.await;
	assert!(
		outcome.is_err(),
		"the root fails, so nothing is delivered at the end"
	);

	let mut lines = summarize(&events.take());
	lines.sort();
	insta::assert_debug_snapshot!(lines);
	assert!(
		target.store.has(&out("b-2.0")),
		"b was predicted and delivered early"
	);
	assert!(
		!target.store.has(&out("d")),
		"d was not in the previous closure"
	);
	assert_rooted_before_use(&[&b0, &target]);
}

#[tokio::test(start_paused = true)]
async fn rooting_finishes_after_its_caller_gives_up() {
	let b0 = FakeDaemon::new("b0").slow_roots(Duration::from_secs(10));
	let builder = builder(&b0, X86, 1).await;

	let abandoned = tokio::time::timeout(Duration::from_secs(1), builder.root(&[out("c")])).await;
	assert!(
		abandoned.is_err(),
		"the caller gave up before the daemon answered"
	);
	assert!(!b0.rooted(&out("c")));

	tokio::time::sleep(Duration::from_secs(20)).await;
	assert!(
		b0.rooted(&out("c")),
		"the call ran to completion without its caller"
	);

	builder
		.root(&[out("d")])
		.await
		.expect("the rooting connection is still usable");
	assert!(b0.rooted(&out("d")));
}

#[tokio::test(start_paused = true)]
async fn failure_events_carry_the_drv() {
	let local = FakeDaemon::new("local");
	let b0 = FakeDaemon::new("b0").on_build(
		"a",
		Outcome::Fail {
			status: BuildStatus::PermanentFailure,
			message: "builder failed with exit code 1".to_owned(),
		},
	);
	let hydra = hydra(&local, vec![builder(&b0, X86, 1).await], opts());
	let graph = graph("a", vec![node("a", &[], &[])]);
	let events = Events::default();

	assert!(
		run(&hydra, &graph, RootDest::None, &events).await.is_err(),
		"a fails"
	);

	let failed: Vec<_> = events
		.take()
		.into_iter()
		.filter_map(|event| match event {
			BuildEvent::Failed { drv, .. } => Some(drv),
			_ => None,
		})
		.collect();
	assert_eq!(failed, vec![drv("a")]);
}

fn wants(names: &[&str]) -> Vec<Want> {
	names
		.iter()
		.map(|name| Want {
			drv: drv(name),
			outputs: vec!["out".to_owned()],
		})
		.collect()
}

async fn run_wants(
	hydra: &Hydra,
	graph: &DrvGraph,
	wants: Vec<Want>,
	roots: RootDest,
	events: &Events,
) -> BuildReport {
	let mut job = Job::root(graph, &[], roots);
	job.wants = wants;
	hydra
		.run(job, &events.sink())
		.await
		.expect("no infrastructure failure")
}

#[tokio::test(start_paused = true)]
async fn sibling_failure_does_not_fail_other_wants() {
	let local = FakeDaemon::new("local");
	let b0 = FakeDaemon::new("b0").on_build(
		"c",
		Outcome::Fail {
			status: BuildStatus::PermanentFailure,
			message: "builder failed with exit code 1".to_owned(),
		},
	);
	let hydra = hydra(&local, vec![builder(&b0, X86, 2).await], opts());
	let graph = graph(
		"ok",
		vec![
			node("ok", &[], &[]),
			node("bad", &["c"], &[]),
			node("c", &[], &[]),
		],
	);
	let events = Events::default();

	let report = run_wants(
		&hydra,
		&graph,
		wants(&["ok", "bad"]),
		RootDest::Local,
		&events,
	)
	.await;

	assert_eq!(
		report.wants,
		vec![WantOutcome::Ok, WantOutcome::Failed { cause: drv("c") }]
	);
	assert!(matches!(report.drvs[&drv("ok")], DrvOutcome::Built(_)));
	assert!(matches!(
		&report.drvs[&drv("bad")],
		DrvOutcome::DependencyFailed { dep } if *dep == drv("c")
	));
	let DrvOutcome::Failed(failure) = &report.drvs[&drv("c")] else {
		panic!("c should have failed: {:?}", report.drvs[&drv("c")]);
	};
	assert_eq!(failure.status, Some(BuildStatus::PermanentFailure));
	assert_eq!(failure.builder.as_deref(), Some("b0"));
	assert!(report.delivery.is_ok());
	assert!(local.store.has(&out("ok")), "the good want was delivered");
	assert!(!local.store.has(&out("bad")));
	let settled = events
		.take()
		.iter()
		.filter(|event| matches!(event, BuildEvent::Settled { .. }))
		.count();
	assert_eq!(settled, 3, "every planned derivation settles exactly once");
}

#[tokio::test(start_paused = true)]
async fn many_wants_share_one_plan() {
	let local = FakeDaemon::new("local");
	let b0 = FakeDaemon::new("b0");
	let hydra = hydra(&local, vec![builder(&b0, X86, 4).await], opts());
	let names: Vec<String> = (0..20).map(|i| format!("leaf{i}")).collect();
	let mut nodes: Vec<_> = names
		.iter()
		.map(|name| node(name, &["base"], &[]))
		.collect();
	nodes.push(node("base", &[], &[]));
	let graph = graph("leaf0", nodes);
	let events = Events::default();

	let names: Vec<&str> = names.iter().map(String::as_str).collect();
	let report = run_wants(&hydra, &graph, wants(&names), RootDest::None, &events).await;

	assert!(report.wants.iter().all(|want| *want == WantOutcome::Ok));
	assert_eq!(b0.build_calls("base"), 1);
	assert_eq!(b0.built().len(), 21);
}

#[tokio::test(start_paused = true)]
async fn present_want_is_ok_without_building() {
	let local = FakeDaemon::new("local");
	let b0 = FakeDaemon::new("b0").holding([output("a", &[], 64)]);
	let hydra = hydra(&local, vec![builder(&b0, X86, 1).await], opts());
	let graph = graph("a", vec![node("a", &[], &[])]);
	let events = Events::default();

	let report = run_wants(&hydra, &graph, wants(&["a"]), RootDest::None, &events).await;

	assert_eq!(report.wants, vec![WantOutcome::Ok]);
	assert!(b0.built().is_empty());
	assert!(!report.drvs.contains_key(&drv("a")), "nothing was planned");
}

#[tokio::test(start_paused = true)]
async fn shared_build_is_logged_once() {
	let local = FakeDaemon::new("local");
	let b0 = FakeDaemon::new("b0")
		.delaying("c", Duration::from_secs(1))
		.log_lines("c", &["compiling c"]);
	let logs = Arc::new(RecordingSink::default());
	let hydra = hydra(&local, vec![builder(&b0, X86, 4).await], opts()).with_log_sink(logs.clone());
	let first = graph("a1", vec![node("a1", &["c"], &[]), node("c", &[], &[])]);
	let second = graph("a2", vec![node("a2", &["c"], &[]), node("c", &[], &[])]);
	let events = Events::default();

	let (first, second) = tokio::join!(
		run(&hydra, &first, RootDest::None, &events),
		run(&hydra, &second, RootDest::None, &events),
	);
	first.expect("first job");
	second.expect("second job");

	let for_c: Vec<Recorded> = logs
		.attempts()
		.into_iter()
		.filter(|attempt| attempt.drv == drv("c"))
		.collect();
	assert_eq!(
		for_c,
		vec![Recorded {
			drv: drv("c"),
			retry: 1,
			lines: vec!["compiling c".to_owned()],
			end: "built",
		}]
	);
}

#[tokio::test(start_paused = true)]
async fn each_retry_is_a_separate_attempt() {
	let local = FakeDaemon::new("local");
	let b0 = FakeDaemon::new("b0")
		.on_build(
			"a",
			Outcome::FailThenBuilt {
				times: 1,
				message: "connection reset by peer".to_owned(),
			},
		)
		.log_lines("a", &["trying"]);
	let logs = Arc::new(RecordingSink::default());
	let hydra = hydra(
		&local,
		vec![builder(&b0, X86, 1).await],
		HydraOpts {
			build_attempts: 2,
			..opts()
		},
	)
	.with_log_sink(logs.clone());
	let graph = graph("a", vec![node("a", &[], &[])]);

	run(&hydra, &graph, RootDest::None, &Events::default())
		.await
		.expect("second attempt succeeds");

	let ends: Vec<(usize, &str)> = logs
		.attempts()
		.iter()
		.map(|attempt| (attempt.retry, attempt.end))
		.collect();
	assert_eq!(ends, vec![(1, "failed"), (2, "built")]);
}

#[tokio::test(start_paused = true)]
async fn abandoned_build_log_ends_interrupted() {
	let local = FakeDaemon::new("local");
	let b0 = FakeDaemon::new("b0")
		.delaying("a", Duration::from_secs(60))
		.log_lines("a", &["started"]);
	let logs = Arc::new(RecordingSink::default());
	let hydra = hydra(&local, vec![builder(&b0, X86, 1).await], opts()).with_log_sink(logs.clone());
	let graph = graph("a", vec![node("a", &[], &[])]);
	let events = Events::default();

	let abandoned = tokio::time::timeout(
		Duration::from_secs(5),
		run(&hydra, &graph, RootDest::None, &events),
	)
	.await;
	assert!(abandoned.is_err(), "the job was dropped mid-build");

	assert_eq!(
		logs.attempts(),
		vec![Recorded {
			drv: drv("a"),
			retry: 1,
			lines: vec!["started".to_owned()],
			end: "interrupted",
		}]
	);
}

#[tokio::test(start_paused = true)]
async fn cached_failure_is_not_rebuilt() {
	let local = FakeDaemon::new("local");
	let b0 = FakeDaemon::new("b0");
	let hydra = hydra(&local, vec![builder(&b0, X86, 1).await], opts())
		.with_failure_cache(MemFailureCache::knowing("c", "c failed yesterday"));
	let graph = graph("a", vec![node("a", &["c"], &[]), node("c", &[], &[])]);

	let report = run_wants(
		&hydra,
		&graph,
		wants(&["a"]),
		RootDest::None,
		&Events::default(),
	)
	.await;

	assert_eq!(b0.build_calls("c"), 0);
	assert_eq!(b0.build_calls("a"), 0);
	let DrvOutcome::Failed(failure) = &report.drvs[&drv("c")] else {
		panic!("c should have failed: {:?}", report.drvs[&drv("c")]);
	};
	assert!(failure.cached);
	assert_eq!(failure.message, "c failed yesterday");
	assert_eq!(report.wants, vec![WantOutcome::Failed { cause: drv("c") }]);
}

async fn shared_permanent_failure(cache: Option<Arc<MemFailureCache>>) -> (usize, Arc<FakeDaemon>) {
	let local = FakeDaemon::new("local");
	let b0 = FakeDaemon::new("b0")
		.delaying("c", Duration::from_secs(1))
		.on_build(
			"c",
			Outcome::Fail {
				status: BuildStatus::PermanentFailure,
				message: "builder failed with exit code 1".to_owned(),
			},
		);
	let mut hydra = hydra(&local, vec![builder(&b0, X86, 4).await], opts());
	if let Some(cache) = cache {
		hydra = hydra.with_failure_cache(cache);
	}
	let first = graph("a1", vec![node("a1", &["c"], &[]), node("c", &[], &[])]);
	let second = graph("a2", vec![node("a2", &["c"], &[]), node("c", &[], &[])]);
	let events = Events::default();
	let _ = tokio::join!(
		run(&hydra, &first, RootDest::None, &events),
		run(&hydra, &second, RootDest::None, &events),
	);
	(b0.build_calls("c"), b0)
}

#[tokio::test(start_paused = true)]
async fn shared_permanent_failure_is_built_once_with_a_cache() {
	let cache = Arc::new(MemFailureCache::default());
	let (calls, _) = shared_permanent_failure(Some(cache.clone())).await;
	assert_eq!(calls, 1);
	assert_eq!(cache.recorded(), vec![drv("c")]);

	let (calls, _) = shared_permanent_failure(None).await;
	assert_eq!(calls, 2, "without a cache every waiter retries the build");
}

#[tokio::test(start_paused = true)]
async fn transient_failure_is_not_recorded() {
	let local = FakeDaemon::new("local");
	let b0 = FakeDaemon::new("b0").on_build(
		"a",
		Outcome::FailThenBuilt {
			times: 5,
			message: "connection reset by peer".to_owned(),
		},
	);
	let cache = Arc::new(MemFailureCache::default());
	let hydra =
		hydra(&local, vec![builder(&b0, X86, 1).await], opts()).with_failure_cache(cache.clone());
	let graph = graph("a", vec![node("a", &[], &[])]);

	let report = run_wants(
		&hydra,
		&graph,
		wants(&["a"]),
		RootDest::None,
		&Events::default(),
	)
	.await;

	assert_eq!(report.wants, vec![WantOutcome::Failed { cause: drv("a") }]);
	assert!(cache.recorded().is_empty());
}

fn cancellable<'a>(graph: &'a DrvGraph, token: &CancellationToken) -> Job<'a> {
	let mut job = Job::root(graph, &["out".to_owned()], RootDest::None);
	job.cancel = token.clone();
	job
}

async fn cancel_after(token: &CancellationToken, delay: Duration) {
	tokio::time::sleep(delay).await;
	token.cancel();
}

#[tokio::test(start_paused = true)]
async fn cancel_stops_pending_work() {
	let (spans, _guards) = Spans::capture();
	let local = FakeDaemon::new("local");
	let b0 = FakeDaemon::new("b0").delaying("c", Duration::from_secs(10));
	let hydra = hydra(&local, vec![builder(&b0, X86, 1).await], opts());
	let graph = graph(
		"a",
		vec![
			node("a", &["b"], &[]),
			node("b", &["c"], &[]),
			node("c", &[], &[]),
		],
	);
	let token = CancellationToken::new();
	let events = Events::default();
	let sink = events.sink();

	let (report, ()) = tokio::join!(
		hydra.run(cancellable(&graph, &token), &sink),
		cancel_after(&token, Duration::from_secs(1)),
	);
	let report = report.expect("no infrastructure failure");

	assert!(report.cancelled);
	assert_eq!(report.wants, vec![WantOutcome::Cancelled]);
	for name in ["a", "b", "c"] {
		assert!(
			matches!(report.drvs[&drv(name)], DrvOutcome::Cancelled),
			"{name}: {:?}",
			report.drvs[&drv(name)]
		);
	}
	assert!(b0.built().is_empty(), "c was aborted mid-build");
	assert_eq!(b0.build_calls("b"), 0);
	let builds = spans.builds();
	assert!(builds.iter().all(|build| build.cancelled), "{builds:?}");
	let entered: Vec<bool> = builds.iter().map(|build| build.entered).collect();
	assert_eq!(entered, [false, false, true], "only c had started");
}

#[tokio::test(start_paused = true)]
async fn cancel_keeps_a_shared_build_a_live_job_wants() {
	let local = FakeDaemon::new("local");
	let b0 = FakeDaemon::new("b0").delaying("c", Duration::from_secs(10));
	let hydra = hydra(&local, vec![builder(&b0, X86, 4).await], opts());
	let first = graph("a1", vec![node("a1", &["c"], &[]), node("c", &[], &[])]);
	let second = graph("a2", vec![node("a2", &["c"], &[]), node("c", &[], &[])]);
	let token = CancellationToken::new();
	let events = Events::default();
	let sink = events.sink();

	let late_second = async {
		tokio::time::sleep(Duration::from_millis(100)).await;
		hydra
			.run(
				Job::root(&second, &["out".to_owned()], RootDest::None),
				&sink,
			)
			.await
	};
	let (first, second, ()) = tokio::join!(
		hydra.run(cancellable(&first, &token), &sink),
		late_second,
		cancel_after(&token, Duration::from_secs(1)),
	);
	let first = first.expect("no infrastructure failure");
	let second = second.expect("no infrastructure failure");

	assert!(first.cancelled);
	assert!(
		matches!(first.drvs[&drv("c")], DrvOutcome::Built(_)),
		"the first job finished c for the second"
	);
	assert!(matches!(first.drvs[&drv("a1")], DrvOutcome::Cancelled));
	assert_eq!(second.wants, vec![WantOutcome::Ok]);
	assert_eq!(b0.build_calls("c"), 1);
	assert_eq!(b0.build_calls("a1"), 0);
}

#[tokio::test(start_paused = true)]
async fn cancelling_every_interested_job_aborts_the_build() {
	let local = FakeDaemon::new("local");
	let b0 = FakeDaemon::new("b0").delaying("c", Duration::from_secs(10));
	let hydra = hydra(&local, vec![builder(&b0, X86, 4).await], opts());
	let first = graph("a1", vec![node("a1", &["c"], &[]), node("c", &[], &[])]);
	let second = graph("a2", vec![node("a2", &["c"], &[]), node("c", &[], &[])]);
	let token = CancellationToken::new();
	let events = Events::default();
	let sink = events.sink();

	let (first, second, ()) = tokio::join!(
		hydra.run(cancellable(&first, &token), &sink),
		hydra.run(cancellable(&second, &token), &sink),
		cancel_after(&token, Duration::from_secs(1)),
	);

	assert!(first.expect("first").cancelled);
	assert!(second.expect("second").cancelled);
	assert!(b0.built().is_empty(), "nobody wanted c any more");
}

#[tokio::test(start_paused = true)]
async fn builder_added_mid_run_takes_waiting_work() {
	let local = FakeDaemon::new("local");
	let arm = FakeDaemon::new("arm");
	let x86 = FakeDaemon::new("x86");
	let hydra = hydra(
		&local,
		vec![builder(&arm, ARM, 1).await],
		HydraOpts {
			builder_wait: Some(Duration::from_secs(60)),
			..opts()
		},
	);
	let late = builder(&x86, X86, 1).await;
	let graph = graph("a", vec![node("a", &[], &[])]);
	let events = Events::default();

	let (built, ()) = tokio::join!(run(&hydra, &graph, RootDest::None, &events), async {
		tokio::time::sleep(Duration::from_secs(1)).await;
		hydra.add_builder(late.clone());
	});

	built.expect("built once a matching builder joined");
	assert_eq!(x86.built(), vec![drv("a")]);
	assert!(arm.built().is_empty());
}

#[tokio::test(start_paused = true)]
async fn work_on_a_dropped_builder_is_retried_elsewhere() {
	let local = FakeDaemon::new("local");
	let b0 = FakeDaemon::new("b0").delaying("a", Duration::from_secs(10));
	let b1 = FakeDaemon::new("b1");
	let hydra = hydra(
		&local,
		vec![builder(&b0, X86, 1).await],
		HydraOpts {
			build_attempts: 2,
			..opts()
		},
	);
	let replacement = builder(&b1, X86, 1).await;
	let first = hydra.builders()[0].0;
	let graph = graph("a", vec![node("a", &[], &[])]);
	let events = Events::default();

	let (built, ()) = tokio::join!(run(&hydra, &graph, RootDest::None, &events), async {
		tokio::time::sleep(Duration::from_secs(1)).await;
		b0.disconnect();
		assert!(hydra.remove_builder(first).is_some());
		assert!(
			hydra.remove_builder(first).is_none(),
			"a stale id removes nothing"
		);
		hydra.add_builder(replacement.clone());
	});

	built.expect("the retry ran on the replacement");
	assert!(b0.built().is_empty());
	assert_eq!(b1.built(), vec![drv("a")]);
	let ids: Vec<_> = hydra.builders().into_iter().map(|(id, _)| id).collect();
	assert_eq!(ids.len(), 1);
	assert_ne!(ids[0], first, "the reused slot has a new generation");
}

#[tokio::test(start_paused = true)]
async fn empty_pool_fails_the_build_instead_of_panicking() {
	let local = FakeDaemon::new("local");
	let hydra = hydra(&local, Vec::new(), opts());
	let graph = graph("a", vec![node("a", &[], &[])]);

	let report = run_wants(
		&hydra,
		&graph,
		wants(&["a"]),
		RootDest::None,
		&Events::default(),
	)
	.await;

	assert_eq!(report.wants, vec![WantOutcome::Failed { cause: drv("a") }]);
	let DrvOutcome::Failed(failure) = &report.drvs[&drv("a")] else {
		panic!("{:?}", report.drvs[&drv("a")]);
	};
	assert!(
		failure.message.contains("pool is empty"),
		"{}",
		failure.message
	);
}

#[tokio::test(start_paused = true)]
async fn idle_sweep_forgets_everything_without_losing_work() {
	let local = FakeDaemon::new("local");
	let b0 = FakeDaemon::new("b0");
	let hydra = hydra(&local, vec![builder(&b0, X86, 1).await], opts());
	let graph = graph("a", vec![node("a", &["c"], &[]), node("c", &[], &[])]);
	let events = Events::default();

	run(&hydra, &graph, RootDest::None, &events)
		.await
		.expect("first run");
	let stats = hydra.sweep();
	assert!(stats.rows_evicted > 0);
	assert_eq!(stats.rows_kept, 0);
	assert_eq!(stats.gates_forgotten, 2);
	assert_eq!(
		hydra.sweep(),
		SweepStats::default(),
		"nothing is left to forget"
	);

	run(&hydra, &graph, RootDest::None, &events)
		.await
		.expect("second run");
	assert_eq!(b0.build_calls("a"), 1, "forgetting never means rebuilding");
	assert_eq!(b0.build_calls("c"), 1);
}

#[tokio::test(start_paused = true)]
async fn sweep_keeps_what_a_live_job_relies_on() {
	let local = FakeDaemon::new("local");
	let b0 = FakeDaemon::new("b0").delaying("a", Duration::from_secs(10));
	let hydra = hydra(&local, vec![builder(&b0, X86, 1).await], opts());
	let graph = graph("a", vec![node("a", &["c"], &[]), node("c", &[], &[])]);
	let events = Events::default();

	let (built, stats) = tokio::join!(run(&hydra, &graph, RootDest::Local, &events), async {
		tokio::time::sleep(Duration::from_secs(1)).await;
		hydra.sweep()
	});

	built.expect("the job finished after the sweep");
	assert_eq!(stats.rows_evicted, 0);
	assert!(stats.rows_kept > 0, "the live job's closure stays known");
	assert!(local.store.has(&out("a")));
}

#[tokio::test(start_paused = true)]
async fn infrastructure_failures_stop_the_job() {
	let local = FakeDaemon::new("local");
	let mut b0 = FakeDaemon::new("b0");
	let names = ["f1", "f2", "f3", "f4", "f5"];
	for name in names {
		b0 = b0.on_build(
			name,
			Outcome::Fail {
				status: BuildStatus::MiscFailure,
				message: "unable to download: Could not resolve host: crates.io".to_owned(),
			},
		);
	}
	let hydra = hydra(
		&local,
		vec![builder(&b0, X86, 1).await],
		HydraOpts {
			infra_failure_limit: Some(3),
			..opts()
		},
	);
	let graph = graph(
		"f1",
		names.iter().map(|name| node(name, &[], &[])).collect(),
	);
	let events = Events::default();

	let report = run_wants(&hydra, &graph, wants(&names), RootDest::Local, &events).await;

	assert!(
		report
			.aborted
			.as_deref()
			.is_some_and(|reason| reason.contains("3 infrastructure failures")),
		"{:?}",
		report.aborted
	);
	assert!(!report.cancelled);
	let failed: Vec<&BuildFailure> = report
		.drvs
		.values()
		.filter_map(|outcome| match outcome {
			DrvOutcome::Failed(failure) => Some(&**failure),
			_ => None,
		})
		.collect();
	assert_eq!(failed.len(), 3);
	assert!(
		failed
			.iter()
			.all(|failure| failure.kind == FailureKind::Infrastructure)
	);
	let cancelled = report
		.drvs
		.values()
		.filter(|outcome| matches!(outcome, DrvOutcome::Cancelled))
		.count();
	assert_eq!(cancelled, 2);
	let built: usize = names.iter().map(|name| b0.build_calls(name)).sum();
	assert_eq!(built, 3, "nothing is started after the breaker trips");
}

async fn failing(
	hydra: &Hydra,
	graph: &DrvGraph,
	roots: RootDest,
	target: Option<&Arc<FakeDaemon>>,
) -> Spans {
	let (spans, _guards) = Spans::capture();
	let _ = run_with(hydra, graph, roots, target, None, &Events::default()).await;
	spans
}

#[tokio::test(start_paused = true)]
async fn failed_input_copy_marks_its_spans() {
	let local = FakeDaemon::new("local").holding([source("s", 64)]);
	let b0 = FakeDaemon::new("b0").failing_writes(WriteFault::Refuse);
	let hydra = hydra(&local, vec![builder(&b0, X86, 2).await], opts());
	let graph = graph("a", vec![node("a", &[], &["s"])]);

	let spans = failing(&hydra, &graph, RootDest::None, None).await;

	assert_eq!(
		spans.failed(),
		["building", "copying", "fetching inputs", "transferring"]
	);
	assert!(spans.cancelled().is_empty(), "{:?}", spans.cancelled());
	let builds = spans.builds();
	assert!(builds[0].follows.is_empty(), "a retry can still build it");
}

#[tokio::test(start_paused = true)]
async fn cancelled_input_copy_marks_its_spans() {
	let (spans, _guards) = Spans::capture();
	let local = FakeDaemon::new("local").holding([source("s", 64)]);
	let b0 = FakeDaemon::new("b0").failing_writes(WriteFault::Hang);
	let hydra = hydra(&local, vec![builder(&b0, X86, 2).await], opts());
	let graph = graph("a", vec![node("a", &[], &["s"])]);
	let token = CancellationToken::new();
	let events = Events::default();
	let sink = events.sink();

	let (report, ()) = tokio::join!(
		hydra.run(cancellable(&graph, &token), &sink),
		cancel_after(&token, Duration::from_secs(1)),
	);

	assert!(report.expect("cancelled").cancelled);
	assert_eq!(
		spans.cancelled(),
		["building", "copying", "fetching inputs", "transferring"]
	);
	assert!(spans.failed().is_empty(), "{:?}", spans.failed());
}

#[tokio::test(start_paused = true)]
async fn failed_delivery_marks_its_spans() {
	let local = FakeDaemon::new("local").failing_writes(WriteFault::Refuse);
	let b0 = FakeDaemon::new("b0");
	let target = FakeDaemon::new("target")
		.airgapped()
		.failing_writes(WriteFault::Refuse);
	let hydra = hydra(&local, vec![builder(&b0, X86, 2).await], opts());
	let graph = graph("a", vec![node("a", &[], &[])]);

	let locally = failing(&hydra, &graph, RootDest::Local, None).await;
	let elsewhere = failing(
		&hydra,
		&graph,
		RootDest::Store {
			name: "target".to_owned(),
			store: BuilderStore::fake(target),
		},
		None,
	)
	.await;

	assert_eq!(
		locally.failed(),
		["copying", "materialising the result", "transferring"]
	);
	assert_eq!(
		elsewhere.failed(),
		[
			"copying",
			"delivering the result",
			"substituting",
			"transferring"
		]
	);
}

#[tokio::test(start_paused = true)]
async fn failed_early_delivery_marks_its_span() {
	let (spans, _guards) = Spans::capture();
	let local = FakeDaemon::new("local");
	let b0 = FakeDaemon::new("b0").delaying("d", Duration::from_secs(1));
	let previous = old("system");
	let target = FakeDaemon::new("target")
		.holding([
			info(&previous, &[&old("b-1.0")], 64),
			info(&old("b-1.0"), &[], 64),
		])
		.failing_writes(WriteFault::Refuse);
	let hydra = hydra(&local, vec![builder(&b0, X86, 2).await], opts());
	let graph = graph(
		"a",
		vec![
			node("a", &["b-2.0", "d"], &[]),
			node("b-2.0", &[], &[]),
			node("d", &[], &[]),
		],
	);
	let roots = RootDest::Store {
		name: "target".to_owned(),
		store: BuilderStore::fake(target),
	};

	let _ = run_with(
		&hydra,
		&graph,
		roots,
		None,
		Some(previous),
		&Events::default(),
	)
	.await;

	assert!(
		spans.failed().contains(&"delivering early"),
		"{:?}",
		spans.failed()
	);
}

#[tokio::test(start_paused = true)]
async fn failed_relay_marks_its_span() {
	let local = FakeDaemon::new("local").airgapped();
	let b0 = FakeDaemon::new("b0");
	let hydra = hydra(&local, vec![builder(&b0, X86, 2).await], opts());
	let graph = graph("a", vec![node("a", &[], &["s"])]);

	let spans = failing(&hydra, &graph, RootDest::None, None).await;

	assert_eq!(
		spans.failed(),
		["building", "fetching inputs", "substituting for relay"]
	);
}

#[tokio::test(start_paused = true)]
async fn failed_queries_mark_their_spans() {
	let local = FakeDaemon::new("local");
	let b0 = FakeDaemon::new("b0");
	let target = FakeDaemon::new("target");
	let hydra = hydra(&local, vec![builder(&b0, X86, 2).await], opts());
	let graph = graph("a", vec![node("a", &[], &[])]);

	target.disconnect();
	let without_target = failing(&hydra, &graph, RootDest::None, Some(&target)).await;
	assert_eq!(without_target.failed(), ["probing"]);

	let other = self::graph("b", vec![node("b", &[], &[])]);
	b0.disconnect();
	let without_builder = failing(&hydra, &other, RootDest::None, None).await;
	assert_eq!(
		without_builder.failed(),
		["building", "checking outputs and inputs", "probing"]
	);

	local.disconnect();
	let without_local = failing(&hydra, &other, RootDest::None, None).await;
	assert_eq!(without_local.failed(), ["locating", "planning", "probing"]);
}

#[tokio::test]
async fn failed_uploads_mark_their_spans() {
	let local = FakeDaemon::new("local");
	let b0 = FakeDaemon::new("b0");
	let attic = AtticCache::new("http://127.0.0.1:1", "cache".to_owned(), "token").expect("attic");
	let hydra = Hydra::with_local(
		vec![builder(&b0, X86, 2).await],
		Some(attic),
		Vec::new(),
		HydraOpts {
			cache: CacheMode::Push,
			..opts()
		},
		BuilderStore::fake(local),
	)
	.expect("a fleet with a cache");
	let graph = graph("a", vec![node("a", &[], &[])]);

	let spans = failing(&hydra, &graph, RootDest::Cache, None).await;

	assert_eq!(
		spans.failed(),
		["copying", "copying", "delivering the result", "uploading"]
	);
}

#[tokio::test(start_paused = true)]
async fn cancelled_planning_marks_its_spans() {
	let (spans, _guards) = Spans::capture();
	let local = FakeDaemon::new("local");
	let b0 = FakeDaemon::new("b0");
	let hydra = hydra(&local, vec![builder(&b0, X86, 2).await], opts());
	b0.slow_queries(Duration::from_secs(10));
	let graph = graph("a", vec![node("a", &[], &[])]);
	let token = CancellationToken::new();
	let events = Events::default();
	let sink = events.sink();

	let (report, ()) = tokio::join!(
		hydra.run(cancellable(&graph, &token), &sink),
		cancel_after(&token, Duration::from_secs(1)),
	);

	assert!(report.expect("cancelled").cancelled);
	assert_eq!(spans.cancelled(), ["locating", "planning", "probing"]);
}

#[tokio::test(start_paused = true)]
async fn cancelled_sizing_marks_its_spans() {
	let (spans, _guards) = Spans::capture();
	let local = FakeDaemon::new("local")
		.holding([source("s", 64)])
		.slow_infos(Duration::from_secs(10));
	let b0 = FakeDaemon::new("b0");
	let hydra = hydra(&local, vec![builder(&b0, X86, 2).await], opts());
	let graph = graph("a", vec![node("a", &[], &["s"])]);
	let token = CancellationToken::new();
	let events = Events::default();
	let sink = events.sink();

	let (report, ()) = tokio::join!(
		hydra.run(cancellable(&graph, &token), &sink),
		cancel_after(&token, Duration::from_secs(1)),
	);

	assert!(report.expect("cancelled").cancelled);
	assert_eq!(
		spans.cancelled(),
		["building", "sizing inputs", "sizing inputs"]
	);
}

#[tokio::test(start_paused = true)]
async fn cancelled_input_probe_marks_its_span() {
	let (spans, _guards) = Spans::capture();
	let local = FakeDaemon::new("local").holding([
		info(&src("s"), &[&src("referenced")], 64),
		source("referenced", 64),
	]);
	let b0 = FakeDaemon::new("b0").delaying("c", Duration::from_secs(5));
	let hydra = hydra(&local, vec![builder(&b0, X86, 2).await], opts());
	let graph = graph("a", vec![node("a", &["c"], &["s"]), node("c", &[], &[])]);
	let token = CancellationToken::new();
	let events = Events::default();
	let sink = events.sink();

	let (report, (), ()) = tokio::join!(
		hydra.run(cancellable(&graph, &token), &sink),
		async {
			tokio::time::sleep(Duration::from_secs(2)).await;
			b0.slow_queries(Duration::from_secs(10));
		},
		cancel_after(&token, Duration::from_secs(7)),
	);

	assert!(report.expect("cancelled").cancelled);
	assert_eq!(spans.cancelled(), ["building", "probing inputs"]);
}

#[tokio::test]
async fn cancelled_cache_query_marks_its_span() {
	let (spans, _guards) = Spans::capture();
	let silent = tokio::net::TcpListener::bind("127.0.0.1:0")
		.await
		.expect("a free port");
	let endpoint = format!("http://{}", silent.local_addr().expect("bound"));
	let attic = AtticCache::new(&endpoint, "cache".to_owned(), "token").expect("attic");
	let b0 = FakeDaemon::new("b0");
	let hydra = Hydra::with_local(
		vec![builder(&b0, X86, 2).await],
		Some(attic),
		Vec::new(),
		HydraOpts {
			cache: CacheMode::Push,
			..opts()
		},
		BuilderStore::fake(FakeDaemon::new("local")),
	)
	.expect("a fleet with a cache");
	let graph = graph("a", vec![node("a", &[], &[])]);
	let token = CancellationToken::new();
	let events = Events::default();
	let sink = events.sink();

	let (report, ()) = tokio::join!(hydra.run(cancellable(&graph, &token), &sink), async {
		let _asked = silent.accept().await;
		token.cancel();
	});

	assert!(report.expect("cancelled").cancelled);
	assert_eq!(spans.cancelled(), ["asking caches", "planning"]);
}

#[tokio::test(start_paused = true)]
async fn copy_errors_start_with_the_cause() {
	let mut signed = source("s", 64);
	signed.sigs = vec!["cache.example-1:c2lnbmF0dXJl".to_owned()];
	let local = FakeDaemon::new("local").holding([signed]);
	let b0 = FakeDaemon::new("b0").failing_writes(WriteFault::Refuse);
	let hydra = hydra(&local, vec![builder(&b0, X86, 2).await], opts());
	let graph = graph("a", vec![node("a", &[], &["s"])]);
	let (spans, _guards) = Spans::capture();
	let events = Events::default();

	let result = run(&hydra, &graph, RootDest::None, &events).await;

	let errors = spans.errors();
	assert_eq!(errors.len(), 4, "{errors:?}");
	for (name, error) in &errors {
		assert!(
			error.starts_with("no space left on b0 ("),
			"{name}: {error}"
		);
		assert!(
			error.contains("signed by cache.example-1"),
			"{name}: {error}"
		);
	}
	let returned = format!("{:#}", result.err().expect("the copy fails"));
	assert!(
		returned.contains("copying inputs of a: local -> b0: writing")
			&& returned.ends_with("no space left on b0"),
		"{returned}"
	);
}

#[tokio::test(start_paused = true)]
async fn build_errors_start_with_the_cause() {
	let local = FakeDaemon::new("local");
	let b0 = FakeDaemon::new("b0")
		.logging("a", &["error: hash mismatch\n  specified: A\n"])
		.on_build(
			"a",
			Outcome::Fail {
				status: BuildStatus::PermanentFailure,
				message: String::new(),
			},
		);
	let cache = MemFailureCache::knowing("b", "b failed on b1 (TimedOut): timed out\nlast line");
	let hydra = hydra(&local, vec![builder(&b0, X86, 2).await], opts()).with_failure_cache(cache);
	let (spans, _guards) = Spans::capture();

	for name in ["a", "b"] {
		let graph = graph(name, vec![node(name, &[], &[])]);
		let _ = run(&hydra, &graph, RootDest::None, &Events::default()).await;
	}

	assert_eq!(
		spans.errors(),
		[
			(
				"building",
				"error: hash mismatch (a failed on b0 (PermanentFailure))".to_owned()
			),
			(
				"building",
				"timed out (b failed on b1 (TimedOut))".to_owned()
			),
		]
	);
}

#[tokio::test(start_paused = true)]
async fn only_the_retry_of_a_copy_names_its_attempt() {
	let (spans, _guards) = Spans::capture();
	let local = FakeDaemon::new("local").holding([source("s", 64)]);
	let b0 = FakeDaemon::new("b0").failing_writes(WriteFault::Reset);
	let hydra = hydra(
		&local,
		vec![builder(&b0, X86, 2).await],
		HydraOpts {
			build_attempts: 2,
			..opts()
		},
	);
	let graph = graph("a", vec![node("a", &[], &["s"])]);
	let events = Events::default();

	let (result, ()) = tokio::join!(run(&hydra, &graph, RootDest::None, &events), async {
		tokio::time::sleep(Duration::from_secs(1)).await;
		*b0.write_fault.lock().expect("lock") = None;
	});

	result.expect("the second attempt succeeds");
	let second = Some("2".to_owned());
	assert_eq!(
		spans.attempts("fetching inputs"),
		[(true, None), (false, second.clone())]
	);
	assert_eq!(
		spans.attempts("checking outputs and inputs"),
		[(false, None), (false, second)]
	);
}

#[tokio::test(start_paused = true)]
async fn build_errors_start_with_the_reason_nix_gives() {
	let local = FakeDaemon::new("local");
	let message = "Cannot build '\x1b[35;1m/nix/store/x-a.drv\x1b[0m'.\n\
		Reason: \x1b[31;1mbuilder failed with exit code 2\x1b[0m.\n\
		Output paths:\n  \x1b[35;1m/nix/store/x-a\x1b[0m\n\
		Last 1 log lines:\n> Reason: none\n";
	let b0 = FakeDaemon::new("b0").on_build(
		"a",
		Outcome::Fail {
			status: BuildStatus::PermanentFailure,
			message: message.to_owned(),
		},
	);
	let hydra = hydra(&local, vec![builder(&b0, X86, 2).await], opts());
	let graph = graph("a", vec![node("a", &[], &[])]);
	let (spans, _guards) = Spans::capture();
	let events = Events::default();

	let result = run(&hydra, &graph, RootDest::None, &events).await;

	assert_eq!(
		spans.errors(),
		[(
			"building",
			"builder failed with exit code 2 \
			 (a failed on b0 (PermanentFailure): Cannot build '/nix/store/x-a.drv')"
				.to_owned()
		)]
	);
	let returned = format!("{:#}", result.err().expect("the build fails"));
	assert!(
		returned.contains("a failed on b0 (PermanentFailure): Cannot build"),
		"{returned}"
	);
}

fn remembering(dir: &tempfile::TempDir) -> HydraOpts {
	let dir = dir.path().to_path_buf().try_into().expect("utf-8");
	HydraOpts {
		stats_dir: Some(dir),
		..opts()
	}
}

fn chain() -> DrvGraph {
	graph(
		"app-1",
		vec![node("app-1", &["lib-1"], &[]), node("lib-1", &[], &[])],
	)
}

#[tokio::test(start_paused = true)]
async fn a_second_run_estimates_from_the_first() {
	let dir = tempfile::tempdir().expect("tempdir");
	let secs = Duration::from_secs;
	for round in 0..2 {
		let b0 = FakeDaemon::new("b0")
			.delaying("app-1", secs(40))
			.delaying("lib-1", secs(20));
		let hydra = hydra(
			&FakeDaemon::new("local"),
			vec![builder(&b0, X86, 2).await],
			remembering(&dir),
		);
		let graph = chain();
		let events = Events::default();
		let look = async {
			tokio::time::sleep(secs(5)).await;
			hydra.estimates()
		};
		let (report, estimates) = tokio::join!(run(&hydra, &graph, RootDest::None, &events), look);
		report.expect("build");
		if round == 0 {
			assert_eq!(estimates, [None], "nothing is known before the first build");
		} else {
			let (likely, unknown) = estimates[0].expect("an estimate");
			assert!((55.0..61.0).contains(&likely), "{likely}");
			assert_eq!(unknown, 0);
		}
		assert!(hydra.estimates().is_empty(), "a finished run is forgotten");
	}
}

#[tokio::test(start_paused = true)]
async fn hosts_share_the_slots_of_a_builder() {
	let dir = tempfile::tempdir().expect("tempdir");
	let secs = Duration::from_secs;
	let one = graph("one-1", vec![node("one-1", &[], &[])]);
	let two = graph("two-1", vec![node("two-1", &[], &[])]);
	let mut seen = Vec::new();
	for _ in 0..2 {
		let b0 = FakeDaemon::new("b0")
			.delaying("one-1", secs(30))
			.delaying("two-1", secs(30));
		let hydra = hydra(
			&FakeDaemon::new("local"),
			vec![builder(&b0, X86, 1).await],
			remembering(&dir),
		);
		let events = Events::default();
		let look = async {
			tokio::time::sleep(secs(5)).await;
			hydra.estimates()
		};
		let (first, second, estimates) = tokio::join!(
			run(&hydra, &one, RootDest::None, &events),
			run(&hydra, &two, RootDest::None, &events),
			look
		);
		first.expect("build");
		second.expect("build");
		seen = estimates;
	}
	let mut likely: Vec<f64> = seen
		.into_iter()
		.map(|estimate| estimate.expect("an estimate").0)
		.collect();
	likely.sort_by(f64::total_cmp);
	assert!((25.0..31.0).contains(&likely[0]), "{likely:?}");
	assert!((55.0..61.0).contains(&likely[1]), "{likely:?}");
}

#[tokio::test(start_paused = true)]
async fn a_substituted_output_is_not_remembered_as_a_build() {
	let dir = tempfile::tempdir().expect("tempdir");
	let b0 = FakeDaemon::new("b0").on_build("lib-1", Outcome::Substituted);
	let hydra = hydra(
		&FakeDaemon::new("local"),
		vec![builder(&b0, X86, 1).await],
		remembering(&dir),
	);
	run(&hydra, &chain(), RootDest::None, &Events::default())
		.await
		.expect("build");
	assert!(hydra.expected(&drv("lib-1")).await.is_none());
	let app = hydra.expected(&drv("app-1")).await.expect("history");
	assert_eq!(app.recent.len(), 1);
}
