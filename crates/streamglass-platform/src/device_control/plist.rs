//! Minimal reader for the old-style (OpenStep) property lists `simctl listapps` prints.

use std::collections::BTreeMap;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Plist {
    String(String),
    Array(Vec<Plist>),
    Dict(BTreeMap<String, Plist>),
}

impl Plist {
    #[must_use]
    pub fn as_str(&self) -> Option<&str> {
        match self {
            Self::String(s) => Some(s),
            _ => None,
        }
    }

    #[must_use]
    pub fn as_dict(&self) -> Option<&BTreeMap<String, Plist>> {
        match self {
            Self::Dict(d) => Some(d),
            _ => None,
        }
    }

    #[must_use]
    pub fn get(&self, key: &str) -> Option<&Plist> {
        self.as_dict()?.get(key)
    }
}

const MAX_DEPTH: usize = 64;

pub fn parse(text: &str) -> Result<Plist, String> {
    let mut parser = Parser {
        chars: text.chars().collect(),
        pos: 0,
    };
    let value = parser.value(0)?;
    parser.skip_space();
    if parser.pos < parser.chars.len() {
        return Err(format!("unexpected text at {}", parser.pos));
    }
    Ok(value)
}

struct Parser {
    chars: Vec<char>,
    pos: usize,
}

impl Parser {
    fn peek(&self) -> Option<char> {
        self.chars.get(self.pos).copied()
    }

    fn expect(&mut self, c: char) -> Result<(), String> {
        self.skip_space();
        if self.peek() == Some(c) {
            self.pos += 1;
            Ok(())
        } else {
            Err(format!("expected '{c}' at {}", self.pos))
        }
    }

    fn skip_space(&mut self) {
        loop {
            match (self.peek(), self.chars.get(self.pos + 1).copied()) {
                (Some(c), _) if c.is_whitespace() => self.pos += 1,
                (Some('/'), Some('/')) => {
                    while self.peek().is_some_and(|c| c != '\n') {
                        self.pos += 1;
                    }
                }
                (Some('/'), Some('*')) => {
                    self.pos += 2;
                    while self.pos < self.chars.len()
                        && !(self.peek() == Some('*') && self.chars.get(self.pos + 1) == Some(&'/'))
                    {
                        self.pos += 1;
                    }
                    self.pos = (self.pos + 2).min(self.chars.len());
                }
                _ => return,
            }
        }
    }

    fn value(&mut self, depth: usize) -> Result<Plist, String> {
        if depth > MAX_DEPTH {
            return Err("nesting too deep".into());
        }
        self.skip_space();
        match self.peek() {
            Some('{') => self.dict(depth),
            Some('(') => self.array(depth),
            Some('"') => self.quoted().map(Plist::String),
            Some('<') => self.data().map(Plist::String),
            Some(c) if is_bare(c) => Ok(Plist::String(self.bare())),
            Some(c) => Err(format!("unexpected '{c}' at {}", self.pos)),
            None => Err("unexpected end".into()),
        }
    }

    fn dict(&mut self, depth: usize) -> Result<Plist, String> {
        self.pos += 1;
        let mut map = BTreeMap::new();
        loop {
            self.skip_space();
            if self.peek() == Some('}') {
                self.pos += 1;
                return Ok(Plist::Dict(map));
            }
            let Plist::String(key) = self.value(depth + 1)? else {
                return Err(format!("dictionary key must be a string at {}", self.pos));
            };
            self.expect('=')?;
            let value = self.value(depth + 1)?;
            self.expect(';')?;
            map.insert(key, value);
        }
    }

    fn array(&mut self, depth: usize) -> Result<Plist, String> {
        self.pos += 1;
        let mut items = Vec::new();
        loop {
            self.skip_space();
            if self.peek() == Some(')') {
                self.pos += 1;
                return Ok(Plist::Array(items));
            }
            items.push(self.value(depth + 1)?);
            self.skip_space();
            match self.peek() {
                Some(',') => self.pos += 1,
                Some(')') => {}
                _ => return Err(format!("expected ',' or ')' at {}", self.pos)),
            }
        }
    }

    fn quoted(&mut self) -> Result<String, String> {
        self.pos += 1;
        let mut out = String::new();
        while let Some(c) = self.peek() {
            self.pos += 1;
            match c {
                '"' => return Ok(out),
                '\\' => {
                    let Some(e) = self.peek() else { break };
                    self.pos += 1;
                    match e {
                        'n' => out.push('\n'),
                        't' => out.push('\t'),
                        'r' => out.push('\r'),
                        'U' | 'u' => {
                            let hex: String = self.chars[self.pos..]
                                .iter()
                                .take(4)
                                .take_while(|c| c.is_ascii_hexdigit())
                                .collect();
                            self.pos += hex.len();
                            if let Some(ch) =
                                u32::from_str_radix(&hex, 16).ok().and_then(char::from_u32)
                            {
                                out.push(ch);
                            }
                        }
                        other => out.push(other),
                    }
                }
                other => out.push(other),
            }
        }
        Err("unterminated string".into())
    }

    fn data(&mut self) -> Result<String, String> {
        let start = self.pos;
        while let Some(c) = self.peek() {
            self.pos += 1;
            if c == '>' {
                return Ok(self.chars[start..self.pos].iter().collect());
            }
        }
        Err("unterminated data".into())
    }

    fn bare(&mut self) -> String {
        let start = self.pos;
        while self.peek().is_some_and(is_bare) {
            self.pos += 1;
        }
        self.chars[start..self.pos].iter().collect()
    }
}

fn is_bare(c: char) -> bool {
    c.is_alphanumeric() || matches!(c, '_' | '$' | '+' | '/' | ':' | '.' | '-')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_simctl_listapps_shape() {
        let text = r#"{
    "com.example.app" =     {
        ApplicationType = User;
        CFBundleDisplayName = "Example \"Dev\"";
        CFBundleIdentifier = "com.example.app";
        CFBundleShortVersionString = "1.2";
        GroupContainers =         {
        };
        SBAppTags =         (
            hidden,
            "x y"
        );
    };
    /* comment */ com.apple.mobilesafari = { ApplicationType = System; CFBundleName = Safari; };
}"#;
        let plist = parse(text).unwrap();
        let app = plist.get("com.example.app").unwrap();
        assert_eq!(
            app.get("CFBundleDisplayName").and_then(Plist::as_str),
            Some("Example \"Dev\"")
        );
        assert_eq!(
            app.get("SBAppTags"),
            Some(&Plist::Array(vec![
                Plist::String("hidden".into()),
                Plist::String("x y".into())
            ]))
        );
        assert_eq!(
            plist
                .get("com.apple.mobilesafari")
                .and_then(|a| a.get("CFBundleName"))
                .and_then(Plist::as_str),
            Some("Safari")
        );
    }

    #[test]
    fn rejects_broken_input() {
        assert!(parse("{ a = b }").is_err());
        assert!(parse("{ a = \"b; }").is_err());
        assert!(parse(&"(".repeat(200)).is_err());
    }
}
