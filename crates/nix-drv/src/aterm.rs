use anyhow::{Result, bail};

pub(crate) struct Output {
	pub name: String,
	pub path: String,
	pub hash_algo: String,
	pub hash: String,
}

pub(crate) struct Derive {
	pub outputs: Vec<Output>,
	pub input_drvs: Vec<(String, Vec<String>)>,
	pub input_srcs: Vec<String>,
	pub platform: String,
	pub builder: String,
	pub args: Vec<String>,
	pub env: Vec<(String, String)>,
}

pub(crate) fn parse(text: &str) -> Result<Derive> {
	let mut parser = Parser {
		input: text.as_bytes(),
		pos: 0,
	};
	if text.starts_with("DrvWithVersion(") {
		bail!("dynamic derivations are not supported");
	}
	parser.literal("Derive(")?;
	let outputs = parser.list(|p| {
		p.literal("(")?;
		let name = p.string()?;
		p.literal(",")?;
		let path = p.string()?;
		p.literal(",")?;
		let hash_algo = p.string()?;
		p.literal(",")?;
		let hash = p.string()?;
		p.literal(")")?;
		Ok(Output {
			name,
			path,
			hash_algo,
			hash,
		})
	})?;
	parser.literal(",")?;
	let input_drvs = parser.list(|p| {
		p.literal("(")?;
		let path = p.string()?;
		p.literal(",")?;
		let outputs = p.list(Parser::string)?;
		p.literal(")")?;
		Ok((path, outputs))
	})?;
	parser.literal(",")?;
	let input_srcs = parser.list(Parser::string)?;
	parser.literal(",")?;
	let platform = parser.string()?;
	parser.literal(",")?;
	let builder = parser.string()?;
	parser.literal(",")?;
	let args = parser.list(Parser::string)?;
	parser.literal(",")?;
	let env = parser.list(|p| {
		p.literal("(")?;
		let key = p.string()?;
		p.literal(",")?;
		let value = p.string()?;
		p.literal(")")?;
		Ok((key, value))
	})?;
	parser.literal(")")?;
	if parser.pos != parser.input.len() {
		bail!("trailing data at byte {}", parser.pos);
	}
	Ok(Derive {
		outputs,
		input_drvs,
		input_srcs,
		platform,
		builder,
		args,
		env,
	})
}

struct Parser<'a> {
	input: &'a [u8],
	pos: usize,
}

impl Parser<'_> {
	fn literal(&mut self, expected: &str) -> Result<()> {
		if !self.input[self.pos..].starts_with(expected.as_bytes()) {
			bail!("expected {expected:?} at byte {}", self.pos);
		}
		self.pos += expected.len();
		Ok(())
	}

	fn list<T>(&mut self, mut item: impl FnMut(&mut Self) -> Result<T>) -> Result<Vec<T>> {
		self.literal("[")?;
		let mut items = Vec::new();
		if self.input.get(self.pos) == Some(&b']') {
			self.pos += 1;
			return Ok(items);
		}
		loop {
			items.push(item(self)?);
			match self.input.get(self.pos) {
				Some(b',') => self.pos += 1,
				Some(b']') => {
					self.pos += 1;
					return Ok(items);
				}
				_ => bail!("expected ',' or ']' at byte {}", self.pos),
			}
		}
	}

	fn string(&mut self) -> Result<String> {
		self.literal("\"")?;
		let mut out = Vec::new();
		loop {
			let Some(&byte) = self.input.get(self.pos) else {
				bail!("unterminated string");
			};
			self.pos += 1;
			match byte {
				b'"' => break,
				b'\\' => {
					let Some(&escaped) = self.input.get(self.pos) else {
						bail!("unterminated escape");
					};
					self.pos += 1;
					out.push(match escaped {
						b'n' => b'\n',
						b'r' => b'\r',
						b't' => b'\t',
						other => other,
					});
				}
				other => out.push(other),
			}
		}
		Ok(String::from_utf8(out)?)
	}
}
