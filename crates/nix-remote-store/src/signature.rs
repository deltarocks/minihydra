use anyhow::{Context as _, Result, bail, ensure};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use ed25519_dalek::{Signature, VerifyingKey};
use nix_daemon::PathInfo;

const NIX32: &[u8; 32] = b"0123456789abcdfghijklmnpqrsvwxyz";
const NIX32_CHARS: usize = 52;

fn nix32(hash: &[u8; 32]) -> String {
	(0..NIX32_CHARS)
		.rev()
		.map(|n| {
			let bit = n * 5;
			let (byte, shift) = (bit / 8, bit % 8);
			let high = hash.get(byte + 1).copied().unwrap_or(0);
			let digit = (u16::from_le_bytes([hash[byte], high]) >> shift) & 31;
			char::from(NIX32[usize::from(digit)])
		})
		.collect()
}

fn nix32_decode(text: &str) -> Option<[u8; 32]> {
	let mut hash = [0; 32];
	for (n, char) in text.bytes().rev().enumerate() {
		let digit = NIX32.iter().position(|known| *known == char)? as u16;
		let (byte, shift) = (n * 5 / 8, n * 5 % 8);
		let [low, high] = (digit << shift).to_le_bytes();
		*hash.get_mut(byte)? |= low;
		match hash.get_mut(byte + 1) {
			Some(next) => *next |= high,
			None if high != 0 => return None,
			None => {}
		}
	}
	Some(hash)
}

fn hex_decode(text: &str) -> Option<[u8; 32]> {
	let mut hash = [0; 32];
	for (byte, digits) in hash.iter_mut().zip(text.as_bytes().chunks(2)) {
		*byte = u8::from_str_radix(std::str::from_utf8(digits).ok()?, 16).ok()?;
	}
	Some(hash)
}

pub fn nar_hash(info: &PathInfo) -> Result<[u8; 32]> {
	let hash = &info.nar_hash;
	hash.strip_prefix("sha256:")
		.and_then(|digits| match digits.len() {
			NIX32_CHARS => nix32_decode(digits),
			64 => hex_decode(digits),
			_ => None,
		})
		.with_context(|| format!("{} has the unknown hash {hash:?}", info.path))
}

fn fingerprint(info: &PathInfo) -> Result<String> {
	let mut references: Vec<String> = info.references.iter().map(ToString::to_string).collect();
	references.sort_unstable();
	Ok(format!(
		"1;{};sha256:{};{};{}",
		info.path,
		nix32(&nar_hash(info)?),
		info.nar_size,
		references.join(",")
	))
}

pub struct TrustedKey {
	name: String,
	key: VerifyingKey,
}

impl TrustedKey {
	pub fn parse(text: &str) -> Result<Self> {
		let (name, key) = text.split_once(':').context("the key has no name")?;
		let key: [u8; 32] = STANDARD
			.decode(key)?
			.try_into()
			.ok()
			.context("the key is not 32 bytes long")?;
		Ok(Self {
			name: name.to_owned(),
			key: VerifyingKey::from_bytes(&key)?,
		})
	}

	pub fn check(&self, info: &PathInfo) -> Result<()> {
		let fingerprint = fingerprint(info)?;
		for (name, signature) in info.sigs.iter().filter_map(|sig| sig.split_once(':')) {
			if name != self.name {
				continue;
			}
			let signature = Signature::from_slice(&STANDARD.decode(signature)?)?;
			ensure!(
				self.key
					.verify_strict(fingerprint.as_bytes(), &signature)
					.is_ok(),
				"the signature of {} is wrong",
				info.path
			);
			return Ok(());
		}
		bail!("{} is not signed by {}", info.path, self.name)
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use nix_store_path::StorePath;

	const KEY: &str = "spaceide:uUAP6qHfc4K8hhLH3weH/INM6+k61Xi9z7a2OFW9ehs=";

	fn coreutils() -> PathInfo {
		let path = |name: &str| StorePath::parse(&format!("/nix/store/{name}")).unwrap();
		PathInfo {
			path: path("a50ml7za6h61m4mv4cdbvkl33c6sx5yn-coreutils-9.12"),
			deriver: None,
			nar_hash: "sha256:c83739b2269fada385c9d497359d6587a5356d4986811fc9366b385b4e9a79a8"
				.to_owned(),
			references: [
				"5smwg3fcf30jd7f1ga6imjaipbj0i0k9-gmp-with-cxx-6.3.0",
				"a50ml7za6h61m4mv4cdbvkl33c6sx5yn-coreutils-9.12",
				"hzr6xd6i4hxax19mj165p8nsy5n8l6ci-attr-2.6.0",
				"j7nqmiia4h15b5gsqjdv091nsg9i1axp-acl-2.4.0",
				"r3hvhzl5fxhrgn0rfy5g7rda17702pj4-glibc-2.44-57",
			]
			.map(path)
			.to_vec(),
			registration_time: 0,
			nar_size: 1751088,
			ultimate: false,
			sigs: vec!["spaceide:aHLUaUPx1kTCTvB86cLQQ3KrNedfKiMuyWVIup8zqv95q/4vuqUBjm3h2RkW7327a53Nr2s5tZrlgdvp7YgIAg==".to_owned()],
			ca: None,
		}
	}

	#[test]
	fn a_path_of_the_cache_is_trusted() {
		TrustedKey::parse(KEY).unwrap().check(&coreutils()).unwrap();
	}

	#[test]
	fn a_changed_path_is_not() {
		let key = TrustedKey::parse(KEY).unwrap();
		let mut other = coreutils();
		other.nar_size += 1;
		assert!(key.check(&other).is_err());
		let mut unsigned = coreutils();
		unsigned.sigs.clear();
		assert!(key.check(&unsigned).is_err());
	}

	#[test]
	fn hashes_survive_nix32() {
		let hash = nar_hash(&coreutils()).unwrap();
		assert_eq!(nix32_decode(&nix32(&hash)), Some(hash));
	}
}
