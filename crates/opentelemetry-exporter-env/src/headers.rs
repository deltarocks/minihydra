use std::collections::HashMap;

use http::HeaderMap;
use http::header::{InvalidHeaderName, InvalidHeaderValue};
use opentelemetry_otlp::tonic_types::metadata::MetadataMap;
use thiserror::Error;

fn parse_headers(headers: &str) -> impl Iterator<Item = (&str, &str)> {
	headers.split(',').map(|header| {
		let Some((key, value)) = header.split_once('=') else {
			return (header, "");
		};
		(key, value)
	})
}

// Not sure if it is a good idea to show the key or values, given that they might contain sensitive data
#[derive(Error, Debug)]
pub enum InvalidHeader {
	#[error(transparent)]
	Name(#[from] InvalidHeaderName),
	#[error(transparent)]
	Value(#[from] InvalidHeaderValue),
}

pub fn to_metadata_map(headers: &str) -> Result<MetadataMap, InvalidHeader> {
	let headers: Result<HeaderMap, InvalidHeader> = parse_headers(headers)
		.map(|(key, value)| Ok((key.parse()?, value.parse()?)))
		.collect();
	Ok(MetadataMap::from_headers(headers?))
}

pub fn to_hashmap(headers: &str) -> HashMap<String, String> {
	parse_headers(headers)
		.map(|(key, value)| (key.into(), value.into()))
		.collect()
}
