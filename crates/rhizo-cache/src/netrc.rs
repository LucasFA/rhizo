//! Names and passwords for servers, from a file as curl reads it.

use rhizo_core::base64;

#[derive(Debug, Default, Clone, PartialEq)]
pub struct Netrc(Vec<Entry>);

#[derive(Debug, Default, Clone, PartialEq)]
struct Entry {
    /// `None` is for all servers.
    machine: Option<String>,
    login: String,
    password: String,
}

impl Netrc {
    pub fn parse(text: &str) -> Netrc {
        let mut entries: Vec<Entry> = Vec::new();
        let mut lines = text.lines();
        let mut last = None;
        while let Some(line) = lines.next() {
            if line.trim_start().starts_with('#') {
                continue;
            }
            for word in words(line) {
                match (last.take().as_deref(), &*word) {
                    (Some("machine"), _) => {
                        entries.push(Entry { machine: Some(word), ..Entry::default() });
                    }
                    (Some(key @ ("login" | "password")), _) => {
                        if let Some(entry) = entries.last_mut() {
                            *if key == "login" { &mut entry.login } else { &mut entry.password } = word;
                        }
                    }
                    (Some(_), _) => {}
                    (None, "default") => entries.push(Entry::default()),
                    (None, "macdef") => {
                        // Until an empty line.
                        lines.by_ref().find(|line| line.trim().is_empty());
                        break;
                    }
                    (None, "machine" | "login" | "password" | "account") => last = Some(word),
                    (None, _) => {}
                }
            }
        }
        Netrc(entries)
    }

    /// The `Authorization` for a URL.
    pub fn authorization(&self, url: &str) -> Option<String> {
        let (scheme, rest) = url.split_once("://")?;
        if !["http", "https"].contains(&scheme) {
            return None;
        }
        let server = rest.split(['/', '?', '#']).next()?;
        let host = match server.strip_prefix('[') {
            Some(v6) => v6.split(']').next()?,
            None => server.split(':').next()?,
        };
        let fits = |e: &&Entry| e.machine.as_ref().is_none_or(|m| m.eq_ignore_ascii_case(host));
        let entry = self.0.iter().find(fits).filter(|e| !e.login.is_empty() || !e.password.is_empty())?;
        Some(format!("Basic {}", base64::encode(format!("{}:{}", entry.login, entry.password).as_bytes())))
    }
}

/// Words can be in quotes, with `\` before a quote or another `\`.
fn words(line: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut chars = line.chars().peekable();
    loop {
        while chars.next_if(|c| c.is_whitespace()).is_some() {}
        let Some(first) = chars.next() else { return words };
        let mut word = String::new();
        if first == '"' {
            while let Some(c) = chars.next().filter(|c| *c != '"') {
                match c {
                    '\\' => word.extend(chars.next().map(|c| match c {
                        'n' => '\n',
                        'r' => '\r',
                        't' => '\t',
                        c => c,
                    })),
                    c => word.push(c),
                }
            }
        } else {
            word.push(first);
            while let Some(c) = chars.next_if(|c| !c.is_whitespace()) {
                word.push(c);
            }
        }
        words.push(word);
    }
}
