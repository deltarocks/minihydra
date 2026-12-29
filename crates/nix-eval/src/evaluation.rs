use nix_store::logging::Adopter;

pub(crate) struct Evaluation {
	_adopter: Adopter,
	#[cfg(feature = "progress")]
	_counting: counting::Counting,
}

impl Evaluation {
	pub fn enter() -> Self {
		Self {
			_adopter: Adopter::new(),
			#[cfg(feature = "progress")]
			_counting: counting::Counting::enter(),
		}
	}
}

#[cfg(feature = "progress")]
pub(crate) mod counting {
	use std::cell::RefCell;
	use std::collections::HashSet;
	use std::time::{Duration, Instant};

	use goodlog_progress::SpanExt as _;
	use tracing::{Span, info_span};

	const SHOWN_AFTER: Duration = Duration::from_secs(1);
	const UPDATE_EVERY: Duration = Duration::from_millis(100);

	#[cxx::bridge]
	pub mod ffi {
		unsafe extern "C++" {
			include!("nix-eval/src/evaluation.hh");

			type EvalState;
			unsafe fn count_derivations(state: *mut EvalState);
		}
		extern "Rust" {
			fn derivation_added(path: &[u8]);
		}
	}

	struct Current {
		depth: usize,
		started: Instant,
		updated: Instant,
		seen: HashSet<Box<[u8]>>,
		span: Option<Span>,
	}

	thread_local! {
		static CURRENT: RefCell<Option<Current>> = const { RefCell::new(None) };
	}

	pub(crate) struct Counting;

	impl Counting {
		pub fn enter() -> Self {
			CURRENT.with_borrow_mut(|current| {
				current
					.get_or_insert_with(|| {
						let now = Instant::now();
						Current {
							depth: 0,
							started: now,
							updated: now,
							seen: HashSet::new(),
							span: None,
						}
					})
					.depth += 1;
			});
			Self
		}
	}

	impl Drop for Counting {
		fn drop(&mut self) {
			let _ended = CURRENT.with_borrow_mut(|current| {
				let inner = current.as_mut()?;
				inner.depth -= 1;
				if inner.depth == 0 {
					current.take()
				} else {
					None
				}
			});
		}
	}

	fn message(count: usize, path: &[u8]) -> String {
		let name = String::from_utf8_lossy(path);
		let name = name.split_once('-').map_or(&*name, |(_, name)| name);
		let name = name.strip_suffix(".drv").unwrap_or(name);
		format!("{count} derivations, now {name}")
	}

	fn derivation_added(path: &[u8]) {
		CURRENT.with_borrow_mut(|current| {
			let Some(current) = current else { return };
			if !current.seen.insert(path.into()) {
				return;
			}
			let now = Instant::now();
			if now - current.started < SHOWN_AFTER {
				return;
			}
			if current.span.is_some() && now - current.updated < UPDATE_EVERY {
				return;
			}
			current.updated = now;
			let span = current.span.get_or_insert_with(|| {
				let span = info_span!("instantiating");
				span.in_scope(|| {});
				span
			});
			span.pb_set_message(&message(current.seen.len(), path));
		});
	}

	#[cfg(test)]
	mod tests {
		use super::message;

		#[test]
		fn message_names_the_derivation() {
			assert_eq!(
				message(12, b"0c0c0c-firefox-145.0.drv"),
				"12 derivations, now firefox-145.0"
			);
		}
	}
}
