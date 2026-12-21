const ALPHABET: &[u8; 32] = b"0123456789abcdfghijklmnpqrsvwxyz";

pub const HASH_BYTES: usize = 20;
pub const HASH_CHARS: usize = 32;

pub fn encode(hash: &[u8; HASH_BYTES]) -> [u8; HASH_CHARS] {
	let mut out = [0u8; HASH_CHARS];
	for (at, n) in (0..HASH_CHARS).rev().enumerate() {
		let bit = n * 5;
		let (i, j) = (bit / 8, bit % 8);
		let low = u16::from(hash[i]) >> j;
		let high = hash
			.get(i + 1)
			.map_or(0, |next| u16::from(*next) << (8 - j));
		out[at] = ALPHABET[usize::from((low | high) & 0x1f)];
	}
	out
}

pub fn decode(chars: &[u8]) -> Option<[u8; HASH_BYTES]> {
	if chars.len() != HASH_CHARS {
		return None;
	}
	let mut hash = [0u8; HASH_BYTES];
	for n in 0..HASH_CHARS {
		let c = chars[HASH_CHARS - n - 1];
		let digit = ALPHABET.iter().position(|a| *a == c)? as u16;
		let bit = n * 5;
		let (i, j) = (bit / 8, bit % 8);
		hash[i] |= (digit << j) as u8;
		if let Some(next) = hash.get_mut(i + 1) {
			*next |= (digit >> (8 - j)) as u8;
		}
	}
	Some(hash)
}

#[cfg(test)]
mod tests {
	use super::*;

	fn hex(s: &str) -> [u8; HASH_BYTES] {
		let mut out = [0u8; HASH_BYTES];
		for (i, byte) in out.iter_mut().enumerate() {
			*byte = u8::from_str_radix(&s[i * 2..i * 2 + 2], 16).unwrap();
		}
		out
	}

	#[test]
	fn matches_nix() {
		for (hex_hash, nix32) in [
			(
				"da39a3ee5e6b4b0d3255bfef95601890afd80709",
				"143xibwh31h9bvxzalr0sjvbbvpa6ffs",
			),
			(
				"0102030405060708090a0b0c0d0e0f1011121314",
				"2h9i448h1w70s30b184hh1q60l2060h1",
			),
		] {
			let hash = hex(hex_hash);
			assert_eq!(&encode(&hash), nix32.as_bytes());
			assert_eq!(decode(nix32.as_bytes()), Some(hash));
		}
	}

	#[test]
	fn rejects_garbage() {
		assert_eq!(decode(b"143xibwh31h9bvxzalr0sjvbbvpa6ff"), None);
		assert_eq!(decode(b"143xibwh31h9bvxzalr0sjvbbvpa6ffe"), None);
		assert_eq!(decode(b"o43xibwh31h9bvxzalr0sjvbbvpa6ffs"), None);
		assert_eq!(decode(b"u43xibwh31h9bvxzalr0sjvbbvpa6ffs"), None);
		assert_eq!(decode(b"t43xibwh31h9bvxzalr0sjvbbvpa6ffs"), None);
	}
}
