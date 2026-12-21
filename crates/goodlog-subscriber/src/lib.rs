mod log_tree;

use anyhow::Result;
use clap::Parser;
#[cfg(feature = "indicatif")]
use human_repr::HumanCount;
#[cfg(feature = "indicatif")]
use indicatif::{ProgressState, ProgressStyle};
use log_tree::TreeLayer;
use opentelemetry::trace::TracerProvider;
use opentelemetry_appender_tracing::layer::OpenTelemetryTracingBridge;
use opentelemetry_exporter_env::{
	OtlpBaseSettings, OtlpLogsSettings, OtlpTracesSettings, ResolvedOtlpSettings,
};
use opentelemetry_sdk::{logs::SdkLoggerProvider, trace::SdkTracerProvider};
#[cfg(feature = "indicatif")]
use tracing_indicatif::IndicatifLayer;
use tracing_subscriber::layer::SubscriberExt as _;
use tracing_subscriber::util::SubscriberInitExt as _;
use tracing_subscriber::{EnvFilter, Layer as _};

#[cfg(feature = "indicatif")]
const PROGRESS_TARGET_DENY: &[&str] = &[
	"tokio",
	"runtime",
	"iroh::endpoint",
	"iroh::socket::transports",
	"iroh::net_report",
	"portmapper",
];

#[cfg(feature = "indicatif")]
const PROGRESS_SPAN_DENY: &[&str] = &[
	"actor",
	"relay-actor",
	"reportgen-actor",
	"RemoteStateActor",
	"QADv4",
	"QADv6",
	"portmapper.service",
	"pkarr_publish",
];

#[derive(Parser)]
#[clap(next_help_heading = "Telemetry")]
pub struct LogOpts {
	/// Whatever opentelemetry logging should be enabled
	#[clap(long, env = "OTEL_FLEET")]
	otel: bool,
	#[clap(flatten)]
	otlp_base: OtlpBaseSettings,
	#[clap(flatten)]
	otel_logs: OtlpLogsSettings,
	#[clap(flatten)]
	otel_traces: OtlpTracesSettings,
}

pub fn setup_logging(opts: &LogOpts) -> Result<()> {
	#[cfg(feature = "indicatif")]
	let indicatif_layer = {
		use std::fmt;
		use std::time::Duration;

		IndicatifLayer::new().with_max_progress_bars(30, Some(ProgressStyle::default_spinner()))
			.with_span_child_prefix_indent("  ")
			.with_span_child_prefix_symbol("")
			.with_progress_style(
			ProgressStyle::with_template(
				"{span_child_prefix:.magenta}{chevron:.magenta}{span_name:<18.blue.bold} {wide_msg} {span_fields:.dim} {color_start}{download_progress} {elapsed}{color_end}",
			)
				.unwrap()
				.with_key("chevron", |_: &ProgressState, writer: &mut dyn fmt::Write| {
					let _ = write!(writer, "> ");
				})
				.with_key("download_progress", |state: &ProgressState, writer: &mut dyn fmt::Write| {
					let Some(len) = state.len() else {
						return;
					};
					let pos = state.pos();
					if pos > len {
						let _ = write!(writer, "{}", pos.human_count_bare());
					} else {
						let _ = write!(writer, "{} / {}", pos.human_count_bare(), len.human_count_bare());
					}
				})
				.with_key(
					"color_start",
					|state: &ProgressState, writer: &mut dyn fmt::Write| {
						let elapsed = state.elapsed();

						if elapsed > Duration::from_secs(60) {
							// Red
							let _ = write!(writer, "\x1b[{}m", 1 + 30);
						} else if elapsed > Duration::from_secs(30) {
							// Yellow
							let _ = write!(writer, "\x1b[{}m", 3 + 30);
						}
					},
				)
				.with_key(
					"color_end",
					|state: &ProgressState, writer: &mut dyn fmt::Write| {
						if state.elapsed() > Duration::from_secs(30) {
							let _ = write!(writer, "\x1b[0m");
						}
					},
				),
		)
	};

	// TODO: Default filter should be configurable
	let filter =
		EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("noq_udp=error,info"));

	let tree = {
		#[cfg(feature = "indicatif")]
		let writer = indicatif_layer.get_stderr_writer();
		#[cfg(not(feature = "indicatif"))]
		let writer = || std::io::stderr();
		TreeLayer::new(writer)
	};

	let reg = tracing_subscriber::registry();

	#[cfg(feature = "tokio-console")]
	let reg = reg.with(console_subscriber::spawn());

	#[cfg(feature = "indicatif")]
	let progress_filter = filter.clone();

	let reg = reg.with(tree.with_filter(filter));

	#[cfg(feature = "indicatif")]
	let reg = reg.with(
		indicatif_layer
			.with_filter(tracing_subscriber::filter::filter_fn(|meta| {
				!PROGRESS_TARGET_DENY
					.iter()
					.any(|target| meta.target().starts_with(target))
					&& !PROGRESS_SPAN_DENY.contains(&meta.name())
			}))
			.with_filter(progress_filter),
	);

	if opts.otel {
		let traces = ResolvedOtlpSettings::traces(&opts.otlp_base, &opts.otel_traces)?;
		let span_exporter = traces.span_exporter()?;
		let logs = ResolvedOtlpSettings::logs(&opts.otlp_base, &opts.otel_logs)?;
		let log_exporter = logs.log_exporter()?;

		let span_provider = SdkTracerProvider::builder()
			.with_batch_exporter(span_exporter)
			.build();
		let log_provider = SdkLoggerProvider::builder()
			.with_batch_exporter(log_exporter)
			.build();

		let logger = OpenTelemetryTracingBridge::new(&log_provider);
		let tracer = span_provider.tracer("fleet");

		reg.with(tracing_opentelemetry::layer().with_tracer(tracer))
			.with(logger)
			.init();
	} else {
		reg.init();
	}

	Ok(())
}
