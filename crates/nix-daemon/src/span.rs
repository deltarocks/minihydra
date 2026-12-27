use anyhow::{Error, Result};
use tracing::{Instrument as _, Span};

struct Unfinished(Option<Span>);

impl Drop for Unfinished {
	fn drop(&mut self) {
		if let Some(span) = self.0.take() {
			span.record("cancelled", true);
		}
	}
}

fn first_line(text: &str) -> &str {
	text.lines()
		.map(str::trim)
		.find(|line| !line.is_empty())
		.unwrap_or("failed")
}

/// Sets the `error` field of a span to the cause of an error, followed by its context, since
/// the end is what gets cut off when there is little room.
pub fn record_error(span: &Span, error: &Error) {
	let mut parts: Vec<String> = error
		.chain()
		.map(|part| first_line(&part.to_string()).to_owned())
		.collect();
	let cause = parts.pop().expect("a chain starts with the error itself");
	if parts.is_empty() {
		span.record("error", cause);
	} else {
		span.record("error", format!("{cause} ({})", parts.join(": ")));
	}
}

/// Runs work in a span, whose `cancelled` field is set when the work is dropped before it ends.
pub fn in_span<T>(span: Span, work: impl Future<Output = T>) -> impl Future<Output = T> {
	let work = Box::pin(work.instrument(span.clone()));
	async move {
		let mut unfinished = Unfinished(Some(span));
		let output = work.await;
		unfinished.0 = None;
		output
	}
}

/// Like [`in_span`], and sets the `error` field when the work fails.
pub fn try_in_span<T>(
	span: Span,
	work: impl Future<Output = Result<T>>,
) -> impl Future<Output = Result<T>> {
	let work = in_span(span.clone(), work);
	async move {
		let result = work.await;
		if let Err(e) = &result {
			record_error(&span, e);
		}
		result
	}
}

#[cfg(test)]
mod tests {
	use tracing::Span;

	use super::try_in_span;

	#[test]
	fn wrapped_work_does_not_grow_the_future() {
		let work = async {
			let buffer = [0u8; 64 * 1024];
			tokio::task::yield_now().await;
			anyhow::Ok(buffer.len())
		};
		assert!(size_of_val(&work) >= 64 * 1024);
		let wrapped = try_in_span(Span::none(), try_in_span(Span::none(), work));
		assert!(size_of_val(&wrapped) < 1024, "{}", size_of_val(&wrapped));
	}
}
