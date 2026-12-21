use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;

use clap::Parser;
use nix_eval::{ThreadRegisterGuard, Value, init_libraries};

const COUNT: usize = 96;

#[derive(Parser)]
struct Args {
	#[arg(default_value_t = 8)]
	jobs: usize,
	#[arg(default_value_t = 5)]
	rounds: usize,
	#[arg(long, env = "PARFORCE_INNER", default_value_t = 20000)]
	inner: usize,
}

fn expression(inner: usize) -> String {
	format!(
		"builtins.genList (i: {{ assertion = builtins.foldl' (a: b: a + b + i) 0 (builtins.genList (x: x) {inner}); }}) {COUNT}"
	)
}

fn force_all(items: &[Value], jobs: usize) -> Vec<i64> {
	let results = (0..items.len())
		.map(|_| AtomicUsize::new(usize::MAX))
		.collect::<Vec<_>>();
	let next = AtomicUsize::new(0);
	std::thread::scope(|scope| {
		for _ in 0..jobs {
			scope.spawn(|| {
				let _gc = ThreadRegisterGuard::new();
				loop {
					let index = next.fetch_add(1, Ordering::Relaxed);
					let Some(item) = items.get(index) else {
						break;
					};
					let value: i64 = item
						.get_field("assertion")
						.expect("element has an assertion field")
						.as_json()
						.expect("assertion evaluates to an integer");
					results[index].store(value as usize, Ordering::Relaxed);
				}
			});
		}
	});
	results
		.iter()
		.map(|v| v.load(Ordering::Relaxed) as i64)
		.collect()
}

fn main() {
	init_libraries();

	let Args {
		jobs,
		rounds,
		inner,
	} = Args::parse();

	let serial = {
		let setup = Instant::now();
		let list = Value::eval(&expression(inner)).expect("evaluates");
		let after_eval = setup.elapsed();
		let items = (0..list.list_size().expect("list"))
			.map(|i| list.get_elem(i).expect("element"))
			.collect::<Vec<_>>();
		println!(
			"setup: eval {after_eval:?}, get_elem {:?}",
			setup.elapsed() - after_eval
		);
		let started = Instant::now();
		let out = force_all(&items, 1);
		println!("serial: {:?}, first element {}", started.elapsed(), out[0]);
		out
	};

	for round in 0..rounds {
		let list = Value::eval(&expression(inner)).expect("evaluates");
		let items = (0..list.list_size().expect("list"))
			.map(|i| list.get_elem(i).expect("element"))
			.collect::<Vec<_>>();
		let started = Instant::now();
		let parallel = force_all(&items, jobs);
		assert_eq!(parallel, serial, "round {round} produced different values");
		println!("round {round} with {jobs} jobs: {:?}", started.elapsed());
	}
	println!("all rounds matched the serial result");
}
