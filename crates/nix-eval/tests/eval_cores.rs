use std::ffi::CStr;
use std::fs::read_to_string;
use std::process::abort;
use std::sync::mpsc::channel;
use std::sync::{Condvar, Mutex};
use std::thread::{scope, sleep, spawn};
use std::time::Duration;

use anyhow::Result;
use camino::Utf8Path;
use nix_eval::{Measured, NativeFn, ThreadRegisterGuard, Value, configure_evaluator, set_setting};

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
