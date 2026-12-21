#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Credentials {
	pub login: String,
	pub password: Option<String>,
}

#[derive(Debug, Default)]
struct Entry {
	machine: Option<String>,
	login: Option<String>,
	password: Option<String>,
}

#[derive(Debug, Default)]
pub struct Netrc {
	entries: Vec<Entry>,
}

fn tokens(line: &str) -> Vec<String> {
	let mut out = Vec::new();
	let mut chars = line.chars().peekable();
	loop {
		while chars.next_if(|c| c.is_whitespace()).is_some() {}
		let Some(&first) = chars.peek() else {
			return out;
		};
		let mut token = String::new();
		if first == '"' {
			chars.next();
			while let Some(c) = chars.next() {
				match c {
					'"' => break,
					'\\' => match chars.next() {
						Some('n') => token.push('\n'),
						Some('r') => token.push('\r'),
						Some('t') => token.push('\t'),
						Some(other) => token.push(other),
						None => break,
					},
					c => token.push(c),
				}
			}
		} else {
			while let Some(c) = chars.next_if(|c| !c.is_whitespace()) {
				token.push(c);
			}
		}
		out.push(token);
	}
}

impl Netrc {
	pub fn parse(text: &str) -> Self {
		let mut entries: Vec<Entry> = Vec::new();
		let mut in_macdef = false;
		for line in text.lines() {
			if in_macdef {
				in_macdef = !line.trim().is_empty();
				continue;
			}
			if line.trim_start().starts_with('#') {
				continue;
			}
			let mut words = tokens(line).into_iter();
			while let Some(word) = words.next() {
				match word.as_str() {
					"machine" => entries.push(Entry {
						machine: Some(words.next().unwrap_or_default()),
						..Entry::default()
					}),
					"default" => entries.push(Entry::default()),
					"login" | "password" | "account" => {
						let value = words.next();
						let Some(entry) = entries.last_mut() else {
							continue;
						};
						match word.as_str() {
							"login" => entry.login = value,
							"password" => entry.password = value,
							_ => {}
						}
					}
					"macdef" => {
						in_macdef = true;
						break;
					}
					_ => {}
				}
			}
		}
		Self { entries }
	}

	pub fn lookup(&self, host: &str) -> Option<Credentials> {
		let entry = self.entries.iter().find(|entry| match &entry.machine {
			Some(machine) => machine.eq_ignore_ascii_case(host),
			None => true,
		})?;
		if entry.login.is_none() && entry.password.is_none() {
			return None;
		}
		Some(Credentials {
			login: entry.login.clone().unwrap_or_default(),
			password: entry.password.clone(),
		})
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	fn creds(login: &str, password: &str) -> Option<Credentials> {
		Some(Credentials {
			login: login.to_owned(),
			password: Some(password.to_owned()),
		})
	}

	#[test]
	fn the_first_matching_machine_wins_over_a_later_default() {
		let netrc = Netrc::parse(
			"machine cache.example.org login me password one\n\
			 machine cache.example.org password two\n\
			 default login anon password three\n",
		);
		assert_eq!(netrc.lookup("CACHE.example.org"), creds("me", "one"));
		assert_eq!(netrc.lookup("other.example.org"), creds("anon", "three"));
	}

	#[test]
	fn a_token_alone_is_sent_with_an_empty_login() {
		let netrc = Netrc::parse("machine attic.example.org\n  password \"tok en\\\"\"\n");
		assert_eq!(netrc.lookup("attic.example.org"), creds("", "tok en\""));
		assert_eq!(netrc.lookup("example.org"), None);
	}

	#[test]
	fn comments_and_macros_are_skipped() {
		let netrc = Netrc::parse(
			"# machine hidden.example.org password nope\n\
			 macdef init\n\
			 machine inside.example.org password nope\n\
			 \n\
			 machine visible.example.org password yes\n",
		);
		assert_eq!(netrc.lookup("hidden.example.org"), None);
		assert_eq!(netrc.lookup("inside.example.org"), None);
		assert_eq!(netrc.lookup("visible.example.org"), creds("", "yes"));
	}
}
