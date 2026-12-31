use std::ffi::CStr;
use std::fs::read_to_string;
use std::process::abort;
use std::sync::mpsc::channel;
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{scope, sleep, spawn};
use std::time::Duration;

use anyhow::Result;
use camino::Utf8Path;
use nix_eval::{
	Measured, NativeFn, ThreadRegisterGuard, Value, await_in_nix, configure_evaluator, gc_now,
	gc_register_my_thread, gc_unregister_my_thread, init_tokio_for_nix, set_setting,
	stop_evaluator,
};
use tokio::runtime::Builder;

mod common;

struct Gate(Mutex<bool>, Condvar);

impl Gate {
	const fn closed() -> Self {
		Self(Mutex::new(false), Condvar::new())
	}

	fn open(&self) {
		*self.0.lock().expect("poison") = true;
		self.1.notify_all();
	}

	fn wait(&self) {
		let open = self.0.lock().expect("poison");
		drop(self.1.wait_while(open, |open| !*open).expect("poison"));
	}
}

static SLOW_STARTED: Gate = Gate::closed();
static WORKER_REUSED: Gate = Gate::closed();
static ALL_DONE: Gate = Gate::closed();

fn primop(name: &'static CStr, run: fn(&Value) -> Result<i64>) {
	NativeFn::new(name, c"test", [c"arg"], move |_, [arg]: [&Value; 1]| {
		Ok(Value::new_int(run(arg)?))
	})
	.register();
}

/// Two workers, of which `occupied` blocks one, so that the rest shares the other.
/// The main thread computes `slow` until the shared worker has started its last task.
fn one_free_worker() {
	set_setting(c"extra-experimental-features", c"parallel-eval").expect("setting");
	configure_evaluator(&[(c"eval-cores", c"2")]).expect("configure");
	primop(c"__afterSlowStarted", |_| {
		SLOW_STARTED.wait();
		Ok(0)
	});
	primop(c"__occupied", |_| {
		ALL_DONE.wait();
		Ok(0)
	});
	primop(c"__slow", |_| {
		SLOW_STARTED.open();
		WORKER_REUSED.wait();
		sleep(Duration::from_millis(300));
		Ok(41)
	});
}

fn init_runtime() {
	let runtime = Builder::new_multi_thread()
		.enable_all()
		.on_thread_start(gc_register_my_thread)
		.on_thread_stop(gc_unregister_my_thread)
		.build()
		.expect("runtime");
	init_tokio_for_nix(Arc::new(runtime));
}

fn evaluate(expression: &'static str) -> Result<i64> {
	let (evaluated, result) = channel();
	spawn(move || {
		let _gc = ThreadRegisterGuard::new();
		let value = Value::eval(expression).and_then(|value| value.as_json::<i64>());
		let _ = evaluated.send(value);
	});
	result
		.recv_timeout(Duration::from_secs(20))
		.unwrap_or_else(|_| {
			eprintln!("the evaluation hangs");
			abort()
		})
}

#[test]
fn awaiting_does_not_stop_the_worker() {
	let Some(_store) = common::alone("awaiting_does_not_stop_the_worker") else {
		return;
	};
	one_free_worker();
	init_runtime();
	primop(c"__secret", |arg| {
		let arg = arg.clone();
		let secret = await_in_nix(async move {
			WORKER_REUSED.open();
			tokio::time::sleep(Duration::from_millis(50)).await;
			arg.get_field("shared")?.as_json::<i64>()
		});
		ALL_DONE.open();
		Ok(secret? * 100)
	});

	let secret = evaluate(
		r#"
		let
			slow = builtins.slow null;
			shared = builtins.seq (builtins.afterSlowStarted null) (slow + 1);
			needs = { inherit shared; };
			secret = builtins.seq needs (builtins.secret needs);
		in
		builtins.seq (builtins.parallel [ (builtins.occupied null) shared secret ] slow) secret
		"#,
	);
	assert_eq!(secret.expect("evaluates"), 4200);
}

#[test]
fn many_secrets_are_awaited_at_once() {
	let Some(_store) = common::alone("many_secrets_are_awaited_at_once") else {
		return;
	};
	configure_evaluator(&[(c"eval-cores", c"4")]).expect("configure");
	init_runtime();
	primop(c"__secret", |arg| {
		let arg = arg.clone();
		await_in_nix(async move {
			tokio::time::sleep(Duration::from_millis(2)).await;
			let sum = arg.get_field("sum")?.as_json::<i64>()?;
			if sum % 10 == 0 {
				gc_now();
			}
			Ok(sum)
		})
	});
	let sum = evaluate(
		r#"
		let
			busy = i: builtins.foldl' (a: b: a + b) i (builtins.genList (x: x) 2000);
			shared = builtins.genList (i: busy (i - i)) 7;
			secret = i: let
				needs = { sum = i + 0 * builtins.elemAt shared (i - i / 7 * 7) + 0 * before; };
				before = if i < 7 then 0 else builtins.elemAt secrets (i / 7);
			in builtins.seq needs (builtins.secret needs);
			secrets = builtins.genList secret 300;
		in
		builtins.seq (builtins.toJSON secrets) (builtins.foldl' (a: b: a + b) 0 secrets)
		"#,
	);
	assert_eq!(sum.expect("evaluates"), 300 * 299 / 2);
}

#[test]
fn an_error_stays_with_its_own_evaluation() {
	let Some(_store) = common::alone("an_error_stays_with_its_own_evaluation") else {
		return;
	};
	one_free_worker();
	primop(c"__useSlow", |arg| {
		SLOW_STARTED.wait();
		let slow = arg.get_field("slow")?.as_json::<i64>();
		ALL_DONE.open();
		slow
	});
	primop(c"__fail", |arg| {
		WORKER_REUSED.open();
		arg.get_field("missing")?.as_json::<i64>()
	});

	let used = evaluate(
		r#"
		let
			slow = builtins.slow null;
			needs = { inherit slow; };
			used = builtins.seq needs (builtins.useSlow needs);
			failed = builtins.seq needs (builtins.fail needs);
		in
		builtins.seq (builtins.parallel [ (builtins.occupied null) used failed ] slow) used
		"#,
	);
	assert_eq!(used.expect("evaluates"), 41);
}

const HOSTS: usize = 6;

fn derivations(host: usize) -> usize {
	200 + host * 10
}

fn host(host: usize) -> String {
	let derivations = derivations(host);
	format!(
		r#"
		let
			make = i: derivation {{
				name = "host-{host}-${{toString i}}";
				system = "x86_64-linux";
				builder = "/bin/sh";
				busy = builtins.foldl' (a: b: a + b) i (builtins.genList (x: x) 2000);
				deps = if i < 8 then [ ] else [ (builtins.elemAt all (i / 2)) (builtins.elemAt all (i / 3)) ];
			}};
			all = builtins.genList make {derivations};
		in map (d: d.drvPath) all
		"#
	)
}

#[test]
fn derivations_of_all_threads_count_for_their_evaluation() -> Result<()> {
	let name = "derivations_of_all_threads_count_for_their_evaluation";
	let Some(_store) = common::alone(name) else {
		return Ok(());
	};
	configure_evaluator(&[(c"eval-cores", c"4")])?;
	let dir = tempfile::tempdir()?;
	let dir = Utf8Path::from_path(dir.path()).expect("utf-8");
	Value::eval("1")?;
	scope(|scope| {
		for index in 0..HOSTS {
			scope.spawn(move || {
				let _gc = ThreadRegisterGuard::new();
				let measured = Measured::start(dir, &format!("host-{index}"));
				let paths: Vec<String> = Value::eval(&host(index))
					.expect("evaluates")
					.as_json()
					.expect("paths");
				assert_eq!(paths.len(), derivations(index));
				measured.done();
			});
		}
	});
	let counted: Vec<_> = (0..HOSTS)
		.map(|index| {
			let file = dir.join(format!("eval/host-{index}.json"));
			let recorded: serde_json::Value =
				serde_json::from_str(&read_to_string(file).expect("measured")).expect("json");
			recorded["recent"][0]["derivations"].as_u64()
		})
		.collect();
	let expected: Vec<_> = (0..HOSTS)
		.map(|index| cfg!(feature = "progress").then_some(derivations(index) as u64))
		.collect();
	assert_eq!(counted, expected);
	Ok(())
}

/// Leaves fibers suspended until `busy` is done, and reports an error in the meantime.
fn fail_while_others_wait(busy: &str) {
	set_setting(c"extra-experimental-features", c"parallel-eval").expect("setting");
	configure_evaluator(&[(c"eval-cores", c"8")]).expect("configure");
	primop(c"__begin", |_| {
		SLOW_STARTED.open();
		Ok(0)
	});
	primop(c"__afterBegin", |_| {
		SLOW_STARTED.wait();
		Ok(0)
	});
	primop(c"__soon", |_| {
		SLOW_STARTED.wait();
		sleep(Duration::from_millis(300));
		Ok(0)
	});
	primop(c"__stuck", |_| {
		loop {
			sleep(Duration::from_secs(60));
		}
	});
	let error = Value::eval(&format!(
		r#"
		let
			shared = builtins.seq (builtins.begin null) ({busy});
			waiting = i: builtins.seq (builtins.afterBegin i) (shared + i);
		in
		builtins.parallel ([ shared ] ++ builtins.genList waiting 20)
			(builtins.seq (builtins.soon null) (throw "expected"))
		"#
	));
	assert!(format!("{:#}", error.err().expect("throws")).contains("expected"));
}

const LONG: &str = "let many = f: builtins.foldl' (a: b: a + f b) 0 (builtins.genList (i: i) 10000); \
	in many (_: many (_: many (i: builtins.stringLength (builtins.toJSON i))))";

#[test]
fn a_stopped_evaluator_lets_the_process_exit() {
	let name = "a_stopped_evaluator_lets_the_process_exit";
	let Some(_store) = common::alone(name) else {
		return;
	};
	stop_evaluator();
	fail_while_others_wait(LONG);
	stop_evaluator();
	stop_evaluator();
}

#[test]
fn the_process_can_exit_without_stopping_the_evaluator() {
	let name = "the_process_can_exit_without_stopping_the_evaluator";
	let Some(_store) = common::alone(name) else {
		return;
	};
	fail_while_others_wait(LONG);
}

#[test]
fn a_stuck_primop_does_not_keep_the_process() {
	let name = "a_stuck_primop_does_not_keep_the_process";
	let Some(_store) = common::alone(name) else {
		return;
	};
	fail_while_others_wait("builtins.stuck null");
}
