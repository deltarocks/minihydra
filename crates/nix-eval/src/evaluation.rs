use nix_store::logging::Adopter;

use crate::measure::Sample;

pub(crate) struct Evaluation {
	_adopter: Adopter,
	#[cfg(feature = "progress")]
	counting: counting::Counting,
}

impl Evaluation {
	pub fn enter() -> Self {
		Self {
			_adopter: Adopter::new(),
			#[cfg(feature = "progress")]
			counting: counting::Counting::enter(),
		}
	}

	/// Shows the time left on the current span, from known times of the same evaluation.
	pub fn expect(&self, known: &[Sample]) {
		#[cfg(feature = "progress")]
		self.counting.expect(known);
		let _ = known;
	}

	pub fn derivations(&self) -> Option<usize> {
		#[cfg(feature = "progress")]
		return Some(self.counting.derivations());
		#[cfg(not(feature = "progress"))]
		None
	}
}

#[cfg(feature = "progress")]
pub(crate) mod counting {
	use std::collections::HashSet;
	use std::sync::{Arc, Mutex, MutexGuard};
	use std::time::{Duration, Instant};

	use cxx::UniquePtr;
	use goodlog_progress::{SpanExt as _, TimeLeft};
	use tracing::{Span, info_span};

	use crate::measure::Sample;

	const SHOWN_AFTER: Duration = Duration::from_secs(1);
	const UPDATE_EVERY: Duration = Duration::from_millis(100);

	#[cxx::bridge]
	pub mod ffi {
		unsafe extern "C++" {
			include!("nix-eval/src/evaluation.hh");

			type EvalState;
			unsafe fn count_derivations(state: *mut EvalState);

			type Counted;
			fn count_here(counter: Box<Counter>) -> UniquePtr<Counted>;
			fn current_counter() -> *const Counter;
		}
		extern "Rust" {
			type Counter;
			fn added(self: &Counter, path: &[u8]);
		}
	}

	struct Expected {
		known: Vec<Sample>,
		since: Instant,
		counted_before: usize,
		row: Span,
	}

	impl Expected {
		fn show(&self, counted: usize) {
			let passed = self.since.elapsed().as_secs_f64();
			let counted = counted - self.counted_before;
			self.row
				.pb_set_time_left(time_left(&self.known, passed, counted));
		}
	}

	impl Drop for Expected {
		fn drop(&mut self) {
			self.row.pb_set_time_left(None);
		}
	}

	/// `None` when nothing is known.
	fn time_left(known: &[Sample], passed: f64, counted: usize) -> Option<TimeLeft> {
		if known.is_empty() {
			return None;
		}
		let mut left: Vec<f64> = known
			.iter()
			.filter(|sample| sample.derivations.is_none_or(|all| all >= counted))
			.map(|sample| sample.secs - passed)
			.filter(|left| *left > 0.0)
			.collect();
		left.sort_by(f64::total_cmp);
		let Some(last) = left.len().checked_sub(1) else {
			return Some(TimeLeft::new(Duration::ZERO));
		};
		let at = |share: f64| Duration::from_secs_f64(left[(last as f64 * share).round() as usize]);
		Some(TimeLeft::new(at(0.5)).with_range(at(0.2), at(0.8)))
	}

	struct Current {
		started: Instant,
		updated: Instant,
		seen: HashSet<Box<[u8]>>,
		parent: Span,
		span: Option<Span>,
		expected: Option<Expected>,
	}

	/// Of one evaluation, whichever threads work on it. Empty once the evaluation ended, since nix may
	/// still finish something in the background that nobody asked for.
	#[derive(Clone)]
	pub(crate) struct Counter(Arc<Mutex<Option<Current>>>);

	impl Counter {
		fn lock(&self) -> MutexGuard<'_, Option<Current>> {
			self.0.lock().expect("poison")
		}

		fn added(&self, path: &[u8]) {
			if let Some(current) = &mut *self.lock() {
				current.added(path);
			}
		}
	}

	pub(crate) struct Counting {
		counter: Counter,
		/// Only of the outermost one.
		counted: Option<UniquePtr<ffi::Counted>>,
	}

	impl Counting {
		pub fn enter() -> Self {
			if let Some(counter) = unsafe { ffi::current_counter().as_ref() } {
				return Self {
					counter: counter.clone(),
					counted: None,
				};
			}
			let now = Instant::now();
			let counter = Counter(Arc::new(Mutex::new(Some(Current {
				started: now,
				updated: now,
				seen: HashSet::new(),
				parent: Span::current(),
				span: None,
				expected: None,
			}))));
			let counted = ffi::count_here(Box::new(counter.clone()));
			Self {
				counter,
				counted: Some(counted),
			}
		}

		pub fn expect(&self, known: &[Sample]) {
			let mut current = self.counter.lock();
			let Some(current) = &mut *current else { return };
			let expected = Expected {
				known: known.to_vec(),
				since: Instant::now(),
				counted_before: current.seen.len(),
				row: Span::current(),
			};
			expected.show(current.seen.len());
			current.expected = Some(expected);
		}

		pub fn derivations(&self) -> usize {
			self.counter.lock().as_ref().map_or(0, |current| {
				let before = current.expected.as_ref().map_or(0, |it| it.counted_before);
				current.seen.len() - before
			})
		}
	}

	impl Drop for Counting {
		fn drop(&mut self) {
			if self.counted.take().is_some() {
				let _ended = self.counter.lock().take();
			}
		}
	}

	fn message(count: usize, path: &[u8]) -> String {
		let name = String::from_utf8_lossy(path);
		let name = name.split_once('-').map_or(&*name, |(_, name)| name);
		let name = name.strip_suffix(".drv").unwrap_or(name);
		format!("{count} derivations, now {name}")
	}

	impl Current {
		fn added(&mut self, path: &[u8]) {
			if !self.seen.insert(path.into()) {
				return;
			}
			let now = Instant::now();
			if now - self.started < SHOWN_AFTER {
				return;
			}
			if self.span.is_some() && now - self.updated < UPDATE_EVERY {
				return;
			}
			self.updated = now;
			let span = self.span.get_or_insert_with(|| {
				let span = info_span!(parent: &self.parent, "instantiating");
				span.in_scope(|| {});
				span
			});
			span.pb_set_message(&message(self.seen.len(), path));
			if let Some(expected) = &self.expected {
				expected.show(self.seen.len());
			}
		}
	}

	#[cfg(test)]
	mod tests {
		use std::time::Duration;

		use goodlog_progress::TimeLeft;

		use super::{message, time_left};
		use crate::measure::Sample;

		fn known() -> [Sample; 3] {
			[(20.0, 100), (22.0, 110), (90.0, 7000)].map(|(secs, derivations)| Sample {
				secs,
				derivations: Some(derivations),
			})
		}

		#[test]
		fn time_left_comes_from_evaluations_that_can_still_match() {
			let secs = Duration::from_secs;
			let left = |passed, counted| time_left(&known(), passed, counted);
			assert_eq!(time_left(&[], 1.0, 0), None);
			assert_eq!(
				left(2.0, 50),
				Some(TimeLeft::new(secs(20)).with_range(secs(18), secs(88)))
			);
			let large = Some(TimeLeft::new(secs(80)).with_range(secs(80), secs(80)));
			assert_eq!(left(10.0, 500), large, "larger than the short ones");
			assert_eq!(left(95.0, 500), Some(TimeLeft::new(Duration::ZERO)));
		}

		#[test]
		fn message_names_the_derivation() {
			assert_eq!(
				message(12, b"0c0c0c-firefox-145.0.drv"),
				"12 derivations, now firefox-145.0"
			);
		}
	}
}
