macro_rules! work_span {
	($name:literal $(, $($fields:tt)+)?) => {
		tracing::info_span!(
			$name,
			$($($fields)+,)?
			error = tracing::field::Empty,
			cancelled = tracing::field::Empty
		)
	};
}
pub(crate) use work_span;
