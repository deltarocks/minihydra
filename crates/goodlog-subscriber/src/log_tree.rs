//! Streaming, indented tree formatter.

use std::{
	fmt::Write as _,
	io::{IsTerminal as _, Write as _},
	sync::{
		Mutex, MutexGuard,
		atomic::{AtomicBool, Ordering},
	},
	time::{Duration, Instant},
};

use tracing::{Event, Level, Subscriber, field::Field, field::Visit, span::Attributes, span::Id};
use tracing_subscriber::{
	fmt::MakeWriter,
	layer::{Context, Layer},
	registry::{LookupSpan, Scope},
};

const NAME_LIMIT: usize = 18;

#[derive(Default)]
struct Fields {
	message: String,
	rest: String,
}

impl Visit for Fields {
	fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
		if field.name() == "message" {
			let _ = write!(self.message, "{value:?}");
		} else {
			let _ = write!(self.rest, " {}={:?}", field.name(), value);
		}
	}
}

impl Fields {
	fn render(&self) -> String {
		format!("{}{}", self.message, self.rest).trim().to_owned()
	}
}

struct SpanData {
	fields: String,
	started: Instant,
	opened: AtomicBool,
}

fn level_code(level: &Level) -> &'static str {
	match *level {
		// Red
		Level::ERROR => "31m",
		// Yellow
		Level::WARN => "33m",
		// Blue
		Level::INFO => "34m",
		// Default fg
		Level::DEBUG => "39m",
		// Gray
		Level::TRACE => "90m",
	}
}

fn gutter(depth: usize, sym: char) -> String {
	let mut s = "  ".repeat(depth);
	s.push(sym);
	s
}

fn fmt_dur(d: Duration) -> String {
	if d.as_secs_f64() >= 1.0 {
		format!("{:.2}s", d.as_secs_f64())
	} else if d.as_millis() >= 1 {
		format!("{}ms", d.as_millis())
	} else {
		format!("{}µs", d.as_micros())
	}
}

pub struct TreeLayer<W> {
	writer: W,
	color: bool,
	last: Mutex<Vec<Id>>,
}

impl<W> TreeLayer<W> {
	pub fn new(writer: W) -> Self {
		Self {
			writer,
			color: std::io::stderr().is_terminal() && std::env::var_os("NO_COLOR").is_none(),
			last: Mutex::new(vec![]),
		}
	}

	fn sgr(&self, code: &str) -> String {
		if self.color {
			format!("\x1b[{code}")
		} else {
			String::new()
		}
	}

	fn name_col(&self, mut target: &str, code: &str) -> String {
		let w = NAME_LIMIT;
		if target.len() > w {
			target = &target[..w];
		}
		if self.color {
			format!("\x1b[{code}\x1b[1m{target:>w$}\x1b[0m")
		} else {
			format!("{target:>w$}")
		}
	}

	fn print_ancestors<S>(
		&self,
		scope: Option<Scope<'_, S>>,
		out: &mut String,
	) -> (usize, MutexGuard<'_, Vec<Id>>)
	where
		S: Subscriber + for<'a> LookupSpan<'a>,
	{
		let scope: Vec<_> = scope.map(|s| s.from_root().collect()).unwrap_or_default();

		let mut last = self.last.lock().expect("poison");

		let skip = scope
			.iter()
			.enumerate()
			.take_while(|(i, s)| last.get(*i) == Some(&s.id()))
			.count();

		for (depth, span) in scope.iter().enumerate().skip(skip) {
			let ext = span.extensions();
			let Some(data) = ext.get::<SpanData>() else {
				continue;
			};
			let newly_open = !data.opened.swap(true, Ordering::Relaxed);
			let _ = writeln!(
				out,
				"{} {}{}{} {}{}{}",
				self.name_col(span.metadata().target(), "44m"),
				self.sgr("35m"),
				gutter(depth, if newly_open { '>' } else { '.' }),
				self.sgr("1m"),
				span.name(),
				data.fields,
				self.sgr("0m"),
			);
		}

		*last = scope.iter().map(|v| v.id()).collect();

		(scope.len(), last)
	}
}

impl<S, W> Layer<S> for TreeLayer<W>
where
	S: Subscriber + for<'a> LookupSpan<'a>,
	W: for<'a> MakeWriter<'a> + 'static,
{
	fn on_new_span(&self, attrs: &Attributes<'_>, id: &Id, ctx: Context<'_, S>) {
		let span = ctx.span(id).expect("new span exists");
		let mut fields = Fields::default();
		attrs.record(&mut fields);
		span.extensions_mut().insert(SpanData {
			fields: fields.rest,
			started: Instant::now(),
			opened: AtomicBool::new(false),
		});
	}

	fn on_event(&self, event: &Event<'_>, ctx: Context<'_, S>) {
		let mut out = String::new();

		let scope = ctx.event_scope(event);
		let (pad, _last) = self.print_ancestors(scope, &mut out);

		let mut fields = Fields::default();
		event.record(&mut fields);
		let message = fields.render();
		let meta = event.metadata();
		for (i, message) in message.split('\n').enumerate() {
			// Event line: black bg + colored target column, then indent + message.
			let _ = writeln!(
				out,
				"{}{}{}{}{}",
				self.sgr("40m"),
				self.name_col(
					if i == 0 { meta.target() } else { "|" },
					level_code(meta.level())
				),
				self.sgr("0m"),
				gutter(pad, ' '),
				message,
			);
		}

		let _ = self.writer.make_writer().write_all(out.as_bytes());
	}

	fn on_close(&self, id: Id, ctx: Context<'_, S>) {
		let Some(span) = ctx.span(&id) else { return };
		let (opened, dur) = span
			.extensions()
			.get::<SpanData>()
			.map_or((false, Duration::ZERO), |d| {
				(d.opened.load(Ordering::Relaxed), d.started.elapsed())
			});
		if !opened {
			return;
		}

		let mut out = String::new();
		let (_pad, _last) = self.print_ancestors(ctx.span_scope(&id), &mut out);

		let depth = span.scope().skip(1).count(); // ancestors == depth
		let _ = writeln!(
			out,
			"{} {}{}{} {}{} (Done in {}){}",
			self.name_col(span.metadata().target(), "44m"),
			self.sgr("35m"),
			gutter(depth, '<'),
			self.sgr("1m"),
			span.name(),
			self.sgr("22m"),
			fmt_dur(dur),
			self.sgr("0m"),
		);

		let _ = self.writer.make_writer().write_all(out.as_bytes());
	}
}
