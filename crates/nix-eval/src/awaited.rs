use std::collections::BTreeMap;
use std::sync::mpsc::channel;
use std::sync::{LazyLock, Mutex};
use std::thread;

use crate::nix_raw::{get_int, init_apply};
use crate::{NativeFn, ThreadRegisterGuard, Value, with_default_context};

type Work = Box<dyn FnOnce() + Send>;

#[derive(Default)]
struct Pending {
	next: i64,
	works: BTreeMap<i64, Work>,
}

static PENDING: LazyLock<Mutex<Pending>> = LazyLock::new(Mutex::default);

fn run(id: i64) {
	let work = PENDING.lock().expect("poison").works.remove(&id);
	if let Some(work) = work {
		work();
	}
}

static RUN: LazyLock<Value> = LazyLock::new(|| {
	Value::new_primop(NativeFn::new(
		c"await",
		c"run what a primop waits for",
		[c"id"],
		|_, [id]: [&Value; 1]| {
			run(with_default_context(|c, _| unsafe { get_int(c, id.0) })?);
			Ok(Value::new_bool(true))
		},
	))
});

/// Runs the work on another thread, and lets this worker of nix's evaluator go on with its other
/// fibers in the meantime. The work may need values that those have begun, and nobody else can
/// finish them.
///
/// Nix suspends a fiber only while another thread computes a value it needs, so the work is made one.
pub(crate) fn suspended<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> T {
	let (start, started) = channel();
	let (finish, finished) = channel();
	let id = {
		let mut pending = PENDING.lock().expect("poison");
		let id = pending.next;
		pending.next += 1;
		let work = move || {
			let _ = start.send(());
			let _ = finish.send(work());
		};
		pending.works.insert(id, Box::new(work));
		id
	};
	let awaited = Value::new_uninit();
	let argument = Value::new_int(id);
	with_default_context(|c, _| unsafe { init_apply(c, awaited.0, RUN.0, argument.0) })
		.expect("apply initialization should not fail");

	let thread = thread::spawn({
		let awaited = awaited.clone();
		move || {
			let _gc = ThreadRegisterGuard::new();
			let awaited = awaited;
			let _ = awaited.force();
			run(id);
		}
	});
	// The other thread has to begin the value, or this one would compute it.
	let _ = started.recv();
	let _ = awaited.force();
	thread.join().expect("await_in_nix inner thread panicked");
	finished
		.recv()
		.expect("await_in_nix inner thread finished its work")
}
