use std::collections::VecDeque;
use std::time::Duration;

use tokio::time::Instant;

const WINDOW: Duration = Duration::from_secs(20);
const SETTLES_AFTER: Duration = Duration::from_secs(2);
const SAMPLE_EVERY: Duration = Duration::from_millis(200);

/// Time left of a transfer, from the speed of its last seconds.
#[derive(Debug, Default)]
pub(crate) struct Pace {
	samples: VecDeque<(Instant, u64)>,
}

impl Pace {
	/// `None` until the speed is known, and while nothing moves.
	pub fn left(&mut self, position: u64, length: u64) -> Option<Duration> {
		let now = Instant::now();
		if self
			.samples
			.back()
			.is_none_or(|(at, _)| now - *at >= SAMPLE_EVERY)
		{
			self.samples.push_back((now, position));
		}
		while self
			.samples
			.get(1)
			.is_some_and(|(at, _)| now - *at >= WINDOW)
		{
			self.samples.pop_front();
		}
		let (since, from) = *self.samples.front()?;
		let passed = now - since;
		let moved = position.saturating_sub(from);
		let remaining = length.saturating_sub(position);
		if passed < SETTLES_AFTER || moved == 0 || remaining == 0 {
			return None;
		}
		let secs = remaining as f64 * passed.as_secs_f64() / moved as f64;
		Duration::try_from_secs_f64(secs).ok()
	}
}

#[cfg(test)]
mod tests {
	use std::time::Duration;

	use tokio::time::advance;

	use super::Pace;

	const SECOND: Duration = Duration::from_secs(1);

	#[tokio::test(start_paused = true)]
	async fn the_last_seconds_decide() {
		let mut pace = Pace::default();
		assert_eq!(pace.left(0, 10_000), None);
		advance(SECOND).await;
		assert_eq!(pace.left(100, 10_000), None, "too early to tell");
		for second in 2..=40u64 {
			advance(SECOND).await;
			pace.left(second * 100, 10_000);
		}
		assert_eq!(pace.left(4_000, 10_000), Some(60 * SECOND));
		for second in 1..=20u64 {
			advance(SECOND).await;
			pace.left(4_000 + second * 200, 10_000);
		}
		assert_eq!(pace.left(8_000, 10_000), Some(10 * SECOND));
	}

	#[tokio::test(start_paused = true)]
	async fn a_stalled_transfer_has_no_time_left() {
		let mut pace = Pace::default();
		for second in 0..5u64 {
			pace.left(second * 100, 10_000);
			advance(SECOND).await;
		}
		let before = pace.left(400, 10_000).expect("a speed");
		advance(5 * SECOND).await;
		assert!(pace.left(400, 10_000).expect("a speed") > before);
		for _ in 0..25 {
			advance(SECOND).await;
			pace.left(400, 10_000);
		}
		assert_eq!(pace.left(400, 10_000), None);
	}

	#[tokio::test(start_paused = true)]
	async fn a_finished_transfer_has_no_time_left() {
		let mut pace = Pace::default();
		pace.left(0, 100);
		advance(5 * SECOND).await;
		assert_eq!(pace.left(100, 100), None);
	}
}
