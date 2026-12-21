use crate::headers::{to_hashmap, to_metadata_map};
use opentelemetry_otlp::{
	LogExporter, MetricExporter, SpanExporter, WithExportConfig as _, WithHttpConfig as _,
	WithTonicConfig as _,
};

use crate::{Error, OtlpProtocol, ResolvedOtlpSettings};

macro_rules! build_exporter {
	($exporter:ty, $settings:expr) => {{
		let s: &ResolvedOtlpSettings = $settings;
		match s.protocol {
			OtlpProtocol::Grpc => {
				let mut builder = <$exporter>::builder()
					.with_tonic()
					.with_endpoint(&s.endpoint)
					.with_metadata(
						s.headers
							.as_ref()
							.map(|s| to_metadata_map(s))
							.transpose()?
							.unwrap_or_default(),
					)
					.with_protocol(s.protocol.into())
					.with_timeout(s.timeout);
				if let Some(compression) = s.compression {
					builder = builder.with_compression(compression.into());
				}
				builder.build()
			}
			OtlpProtocol::HttpProtobuf | OtlpProtocol::HttpJson => <$exporter>::builder()
				.with_http()
				.with_endpoint(&s.endpoint)
				.with_headers(
					s.headers
						.as_ref()
						.map(|s| to_hashmap(s))
						.unwrap_or_default(),
				)
				.with_protocol(s.protocol.into())
				.with_timeout(s.timeout)
				.build(),
		}
	}};
}

impl ResolvedOtlpSettings {
	pub fn span_exporter(&self) -> Result<SpanExporter, Error> {
		Ok(build_exporter!(SpanExporter, self)?)
	}

	pub fn log_exporter(&self) -> Result<LogExporter, Error> {
		Ok(build_exporter!(LogExporter, self)?)
	}

	pub fn metric_exporter(&self) -> Result<MetricExporter, Error> {
		Ok(build_exporter!(MetricExporter, self)?)
	}
}
