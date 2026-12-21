use std::collections::HashMap;

use anyhow::{Result, bail};
use camino::Utf8PathBuf;
use nix_store_path::DrvPath;
use serde::Deserialize;

use crate::nix_raw::{derivation_free, derivation_to_json, store_drv_from_store_path};
use crate::{Store, copy_nix_str, with_default_context};

pub struct Derivation(*mut crate::nix_raw::derivation);
unsafe impl Send for Derivation {}

impl Derivation {
	pub fn from_path(store: &Store, drv_path: &DrvPath) -> Result<Self> {
		let store_path = store.parse_path(&Utf8PathBuf::from(drv_path.to_string()))?;
		let drv = with_default_context(|c, _| unsafe {
			store_drv_from_store_path(c, store.as_ptr().cast(), store_path.as_ptr().cast())
		});
		let drv = drv?;
		if drv.is_null() {
			bail!("failed to read derivation from {drv_path}");
		}
		Ok(Self(drv))
	}

	pub fn to_json_string(&self) -> Result<String> {
		let mut out = String::new();
		with_default_context(|c, _| unsafe {
			derivation_to_json(c, self.0, Some(copy_nix_str), (&raw mut out).cast())
		})?;
		Ok(out)
	}

	pub fn parsed(&self) -> Result<DrvParsed> {
		let s = self.to_json_string()?;
		Ok(serde_json::from_str(&s)?)
	}
}

impl Drop for Derivation {
	fn drop(&mut self) {
		unsafe { derivation_free(self.0) };
	}
}

#[derive(Debug, Deserialize)]
pub struct DrvParsed {
	pub inputs: DrvInputs,
	pub outputs: HashMap<String, DrvParsedOutput>,
	#[serde(default)]
	pub system: String,
	#[serde(default)]
	pub builder: String,
	#[serde(default)]
	pub args: Vec<String>,
	#[serde(default)]
	pub env: HashMap<String, String>,
	#[serde(default, rename = "structuredAttrs")]
	pub structured_attrs: Option<serde_json::Value>,
}

#[derive(Debug, Deserialize)]
pub struct DrvParsedOutput {
	#[serde(default)]
	pub path: Option<String>,
	#[serde(default)]
	pub method: Option<String>,
	#[serde(default, rename = "hashAlgo")]
	pub hash_algo: Option<String>,
	#[serde(default)]
	pub hash: Option<String>,
	#[serde(default)]
	pub impure: bool,
}

#[derive(Debug, Deserialize)]
pub struct DrvInputs {
	#[serde(default)]
	pub srcs: Vec<String>,
	#[serde(default)]
	pub drvs: HashMap<String, DrvInputEntry>,
}

#[derive(Debug, Deserialize)]
pub struct DrvInputEntry {
	pub outputs: Vec<String>,
}

#[cfg(test)]
mod parity;
