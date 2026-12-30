mod client;
mod copy;
mod derivation;
mod factory;
#[allow(
	non_camel_case_types,
	non_snake_case,
	dead_code,
	unused_imports,
	unused_variables,
	unused_parens,
	unreachable_patterns,
	unreachable_pub,
	clippy::all,
	clippy::pedantic
)]
mod generated {
	include!(concat!(env!("OUT_DIR"), "/daemon/mod.rs"));
}
mod log;
mod pace;
mod path_info;
mod pds {
	pub use pds_bytes_runtime::*;
}
#[allow(unused_imports)]
mod pds_native;
mod single_flight;
mod span;
mod store;
#[cfg(feature = "testing")]
pub mod testing;
mod wire;

pub use client::{
	CLIENT_VERSION, Client, FEATURE_ADD_TEMP_ROOTS, FEATURE_QUERY_ACTIVE_BUILDS,
	FEATURE_QUERY_PATH_INFOS, FORWARDED_SETTINGS, LOCAL_FORWARDED_SETTINGS, Logger, Trust,
	forward_local_settings, forward_settings,
};
pub use copy::{Claims, CopyEvent, Plan, closure, copy_closure, copy_closure_parallel, plan};
pub use derivation::{
	ActiveBuild, BasicDerivation, BuildMode, BuildResult, BuildStatus, DerivationOutput,
	QueryMissing,
};
pub use factory::{Cloned, StoreReadFactory, StoreWriteFactory, UnixDaemon};
pub use log::{ActivityType, Field, LogMessage, ResultType, Verbosity};
pub use path_info::PathInfo;
pub use single_flight::{Flight, FlightGuard, FlightWaiter, SingleFlight};
pub use span::{in_span, record_error, try_in_span};
pub use store::{StoreRead, StoreWrite};

#[derive(Debug, thiserror::Error)]
pub enum Error {
	#[error("io error: {0}")]
	Io(#[from] std::io::Error),
	#[error("protocol error: {0}")]
	Protocol(String),
	#[error("nix daemon reported an error: {0}")]
	Daemon(String),
	#[error("nix daemon protocol 1.{0} is too old, 1.23 is the oldest supported")]
	TooOld(u64),
}

pub type Result<T, E = Error> = std::result::Result<T, E>;
