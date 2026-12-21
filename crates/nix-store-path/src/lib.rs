mod nix32;

use std::fmt;
use std::ops::Deref;
use std::str::FromStr;

use serde::de::Error as _;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::nix32::{HASH_BYTES, HASH_CHARS};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Error {
	path: String,
	reason: &'static str,
}

impl Error {
	fn new(path: impl Into<String>, reason: &'static str) -> Self {
		Self {
			path: path.into(),
			reason,
		}
	}
}

impl fmt::Display for Error {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		write!(f, "{:?} is not a store path: {}", self.path, self.reason)
	}
}

impl std::error::Error for Error {}

#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum StoreDir {
	Nix,
	Guix,
	Custom(String),
}

impl StoreDir {
	pub fn new(dir: &str) -> Self {
		if dir == "/nix/store" {
			Self::Nix
		} else if dir == "/gnu/store" {
			Self::Guix
		} else {
			Self::Custom(dir.to_owned())
		}
	}

	pub fn as_str(&self) -> &str {
		match self {
			Self::Nix => "/nix/store",
			Self::Guix => "/gnu/store",
			Self::Custom(dir) => dir,
		}
	}
}

impl fmt::Display for StoreDir {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.write_str(self.as_str())
	}
}

fn valid_name(name: &str) -> bool {
	!name.is_empty()
		&& !name.starts_with('.')
		&& name
			.bytes()
			.all(|b| b.is_ascii_alphanumeric() || b"+-._?=".contains(&b))
}

#[derive(Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct StorePath {
	store: StoreDir,
	hash: [u8; HASH_BYTES],
	name: String,
}

impl StorePath {
	pub fn new(
		store: StoreDir,
		hash: [u8; HASH_BYTES],
		name: impl Into<String>,
	) -> Result<Self, Error> {
		let name = name.into();
		if !valid_name(&name) {
			return Err(Error::new(name, "invalid name"));
		}
		Ok(Self { store, hash, name })
	}

	pub fn parse(path: &str) -> Result<Self, Error> {
		let Some((dir, base)) = path.rsplit_once('/') else {
			return Err(Error::new(path, "not absolute"));
		};
		if !dir.starts_with('/') {
			return Err(Error::new(path, "not inside a store directory"));
		}
		Self::from_base_name(StoreDir::new(dir), base)
	}

	pub fn from_base_name(store: StoreDir, base: &str) -> Result<Self, Error> {
		let Some((hash, name)) = base
			.split_at_checked(HASH_CHARS)
			.and_then(|(hash, rest)| Some((hash, rest.strip_prefix('-')?)))
		else {
			return Err(Error::new(base, "no hash part"));
		};
		let Some(hash) = nix32::decode(hash.as_bytes()) else {
			return Err(Error::new(base, "hash part is not nix32"));
		};
		if !valid_name(name) {
			return Err(Error::new(base, "invalid name"));
		}
		Ok(Self {
			store,
			hash,
			name: name.to_owned(),
		})
	}

	pub fn store(&self) -> &StoreDir {
		&self.store
	}

	pub fn hash(&self) -> &[u8; HASH_BYTES] {
		&self.hash
	}

	pub fn hash_part(&self) -> String {
		String::from_utf8(nix32::encode(&self.hash).to_vec()).expect("nix32 is ascii")
	}

	pub fn name(&self) -> &str {
		&self.name
	}

	pub fn base_name(&self) -> BaseName<'_> {
		BaseName(self)
	}

	pub fn pname(&self) -> Pname {
		Pname::of(&self.name)
	}
}

pub struct BaseName<'a>(&'a StorePath);

impl fmt::Display for BaseName<'_> {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		let hash = nix32::encode(&self.0.hash);
		f.write_str(std::str::from_utf8(&hash).expect("nix32 is ascii"))?;
		f.write_str("-")?;
		f.write_str(&self.0.name)
	}
}

impl fmt::Display for StorePath {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		write!(f, "{}/{}", self.store, self.base_name())
	}
}

impl fmt::Debug for StorePath {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		write!(f, "{:?}", self.to_string())
	}
}

impl FromStr for StorePath {
	type Err = Error;

	fn from_str(s: &str) -> Result<Self, Error> {
		Self::parse(s)
	}
}

impl Serialize for StorePath {
	fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
		serializer.collect_str(self)
	}
}

impl<'de> Deserialize<'de> for StorePath {
	fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
		String::deserialize(deserializer)?
			.parse()
			.map_err(D::Error::custom)
	}
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct DrvPath(StorePath);

impl DrvPath {
	pub fn parse(path: &str) -> Result<Self, Error> {
		StorePath::parse(path)?.try_into()
	}

	pub fn from_base_name(store: StoreDir, base: &str) -> Result<Self, Error> {
		StorePath::from_base_name(store, base)?.try_into()
	}

	pub fn as_store_path(&self) -> &StorePath {
		&self.0
	}

	pub fn into_store_path(self) -> StorePath {
		self.0
	}

	pub fn drv_name(&self) -> &str {
		self.0
			.name
			.strip_suffix(".drv")
			.expect("checked on construction")
	}

	pub fn pname(&self) -> Pname {
		Pname::of(self.drv_name())
	}
}

impl TryFrom<StorePath> for DrvPath {
	type Error = Error;

	fn try_from(path: StorePath) -> Result<Self, Error> {
		if path.name.len() > ".drv".len() && path.name.ends_with(".drv") {
			Ok(Self(path))
		} else {
			Err(Error::new(path.to_string(), "not a derivation"))
		}
	}
}

impl From<DrvPath> for StorePath {
	fn from(path: DrvPath) -> Self {
		path.0
	}
}

impl Deref for DrvPath {
	type Target = StorePath;

	fn deref(&self) -> &StorePath {
		&self.0
	}
}

impl AsRef<StorePath> for DrvPath {
	fn as_ref(&self) -> &StorePath {
		&self.0
	}
}

impl fmt::Display for DrvPath {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		self.0.fmt(f)
	}
}

impl FromStr for DrvPath {
	type Err = Error;

	fn from_str(s: &str) -> Result<Self, Error> {
		Self::parse(s)
	}
}

impl Serialize for DrvPath {
	fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
		self.0.serialize(serializer)
	}
}

impl<'de> Deserialize<'de> for DrvPath {
	fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
		StorePath::deserialize(deserializer)?
			.try_into()
			.map_err(D::Error::custom)
	}
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Pname(String);

impl Pname {
	/// The version starts at the first dash followed by something that is not a letter, same as nix's
	/// `parseDrvName`.
	pub fn of(name: &str) -> Self {
		let bytes = name.as_bytes();
		let end = (0..bytes.len())
			.find(|at| {
				bytes[*at] == b'-'
					&& bytes
						.get(at + 1)
						.is_some_and(|next| !next.is_ascii_alphabetic())
			})
			.unwrap_or(name.len());
		Self(name[..end].to_owned())
	}

	pub fn as_str(&self) -> &str {
		&self.0
	}
}

impl fmt::Display for Pname {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.write_str(&self.0)
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	const MESA: &str = "/nix/store/143xibwh31h9bvxzalr0sjvbbvpa6ffs-mesa-26.1.6";
	const MESA_DRV: &str = "/nix/store/143xibwh31h9bvxzalr0sjvbbvpa6ffs-mesa-26.1.6.drv";

	#[test]
	fn round_trips() {
		let path = StorePath::parse(MESA).unwrap();
		assert_eq!(path.store(), &StoreDir::Nix);
		assert_eq!(path.name(), "mesa-26.1.6");
		assert_eq!(path.hash_part(), "143xibwh31h9bvxzalr0sjvbbvpa6ffs");
		assert_eq!(
			path.base_name().to_string(),
			"143xibwh31h9bvxzalr0sjvbbvpa6ffs-mesa-26.1.6"
		);
		assert_eq!(path.to_string(), MESA);
		assert_eq!(format!("{path:?}"), format!("{MESA:?}"));
	}

	#[test]
	fn custom_store_dir() {
		let path = StorePath::parse("/tmp/store/143xibwh31h9bvxzalr0sjvbbvpa6ffs-x").unwrap();
		assert_eq!(path.store(), &StoreDir::Custom("/tmp/store".to_owned()));
		assert_eq!(
			path.to_string(),
			"/tmp/store/143xibwh31h9bvxzalr0sjvbbvpa6ffs-x"
		);
		assert_eq!(StoreDir::new("/nix/store"), StoreDir::Nix);
	}

	#[test]
	fn rejects_malformed() {
		for bad in [
			"143xibwh31h9bvxzalr0sjvbbvpa6ffs-mesa",
			"/143xibwh31h9bvxzalr0sjvbbvpa6ffs-mesa",
			"/nix/store/mesa",
			"/nix/store/143xibwh31h9bvxzalr0sjvbbvpa6ffs",
			"/nix/store/143xibwh31h9bvxzalr0sjvbbvpa6ffs-",
			"/nix/store/143xibwh31h9bvxzalr0sjvbbvpa6ffsxmesa",
			"/nix/store/e43xibwh31h9bvxzalr0sjvbbvpa6ffs-mesa",
			"/nix/store/143xibwh31h9bvxzalr0sjvbbvpa6ffs-.mesa",
			"/nix/store/143xibwh31h9bvxzalr0sjvbbvpa6ffs-me sa",
		] {
			assert!(StorePath::parse(bad).is_err(), "{bad}");
		}
	}

	#[test]
	fn drv_paths() {
		let drv = DrvPath::parse(MESA_DRV).unwrap();
		assert_eq!(drv.drv_name(), "mesa-26.1.6");
		assert_eq!(drv.pname(), Pname::of("mesa"));
		assert_eq!(drv.to_string(), MESA_DRV);
		assert!(DrvPath::parse(MESA).is_err());
		assert!(DrvPath::parse("/nix/store/143xibwh31h9bvxzalr0sjvbbvpa6ffs-.drv").is_err());
	}

	#[test]
	fn serde_as_string() {
		let drv = DrvPath::parse(MESA_DRV).unwrap();
		let json = serde_json::to_string(&drv).unwrap();
		assert_eq!(json, format!("{MESA_DRV:?}"));
		assert_eq!(serde_json::from_str::<DrvPath>(&json).unwrap(), drv);
		assert!(serde_json::from_str::<DrvPath>(&format!("{MESA:?}")).is_err());
	}

	#[test]
	fn pname_strips_versions() {
		assert_eq!(Pname::of("mesa-26.1.6").as_str(), "mesa");
		assert_eq!(
			Pname::of("kdepim-runtime-26.04.3").as_str(),
			"kdepim-runtime"
		);
		assert_eq!(Pname::of("gcc-15.2.0.tar.xz").as_str(), "gcc");
		assert_eq!(Pname::of("hello").as_str(), "hello");
		assert_eq!(Pname::of("openssl-3.6.0.tar.gz").as_str(), "openssl");
		assert_eq!(
			Pname::of("rust-analyzer-2026-01-01").as_str(),
			"rust-analyzer"
		);
	}
}
