use std::fmt::Write as _;

/// A Valve KeyValues node: either a string leaf or an ordered table of children.
#[derive(Debug, Clone, PartialEq)]
pub enum Kv {
    Str(String),
    Obj(Vec<(String, Kv)>),
}

impl Kv {
    /// Looks up a direct child by key, case-insensitively, as Steam does.
    pub fn get(&self, key: &str) -> Option<&Kv> {
        match self {
            Kv::Obj(items) => items
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case(key))
                .map(|(_, v)| v),
            Kv::Str(_) => None,
        }
    }

    /// Walks a `/`-separated path of keys.
    pub fn path(&self, path: &str) -> Option<&Kv> {
        path.split('/').try_fold(self, |node, key| node.get(key))
    }

    pub fn str(&self) -> Option<&str> {
        match self {
            Kv::Str(s) => Some(s),
            Kv::Obj(_) => None,
        }
    }

    pub fn str_at(&self, path: &str) -> Option<&str> {
        self.path(path).and_then(Kv::str)
    }

    pub fn u64_at(&self, path: &str) -> Option<u64> {
        self.str_at(path).and_then(|s| s.trim().parse().ok())
    }

    pub fn entries(&self) -> &[(String, Kv)] {
        match self {
            Kv::Obj(items) => items,
            Kv::Str(_) => &[],
        }
    }

    pub fn set(&mut self, key: &str, value: Kv) {
        if let Kv::Obj(items) = self {
            match items.iter_mut().find(|(k, _)| k.eq_ignore_ascii_case(key)) {
                Some(slot) => slot.1 = value,
                None => items.push((key.to_string(), value)),
            }
        }
    }

    /// Serialises as text KeyValues with tabs, the layout Steam writes for appmanifests.
    pub fn to_text(&self, root_key: &str) -> String {
        let mut out = String::new();
        write_node(&mut out, root_key, self, 0);
        out
    }
}

fn write_node(out: &mut String, key: &str, node: &Kv, depth: usize) {
    let indent = "\t".repeat(depth);
    match node {
        Kv::Str(value) => {
            let _ = writeln!(out, "{indent}\"{}\"\t\t\"{}\"", escape(key), escape(value));
        }
        Kv::Obj(items) => {
            let _ = writeln!(out, "{indent}\"{}\"\n{indent}{{", escape(key));
            for (k, v) in items {
                write_node(out, k, v, depth + 1);
            }
            let _ = writeln!(out, "{indent}}}");
        }
    }
}

fn escape(s: &str) -> String {
    s.replace('\\', "\\\\").replace('"', "\\\"")
}

/// Parses text KeyValues into a root table holding every top-level pair.
pub fn parse(input: &str) -> Kv {
    let mut lexer = Lexer {
        chars: input.trim_start_matches('\u{feff}').as_bytes(),
        pos: 0,
    };
    Kv::Obj(parse_table(&mut lexer))
}

fn parse_table(lexer: &mut Lexer) -> Vec<(String, Kv)> {
    let mut items = Vec::new();
    while let Some(token) = lexer.next() {
        let key = match token {
            Token::Close => break,
            Token::Open => continue,
            Token::Text(key) => key,
        };
        match lexer.next() {
            Some(Token::Text(value)) => items.push((key, Kv::Str(value))),
            Some(Token::Open) => items.push((key, Kv::Obj(parse_table(lexer)))),
            Some(Token::Close) | None => break,
        }
    }
    items
}

/// Parses binary KeyValues (package info, shortcuts.vdf); numbers become decimal strings.
pub fn parse_binary(data: &[u8]) -> Kv {
    let mut pos = 0;
    Kv::Obj(binary_table(data, &mut pos))
}

fn binary_table(data: &[u8], pos: &mut usize) -> Vec<(String, Kv)> {
    let mut items = Vec::new();
    while let Some(&kind) = data.get(*pos) {
        *pos += 1;
        if kind == 8 || kind == 11 {
            break;
        }
        let Some(key) = cstr(data, pos) else { break };
        let value = match kind {
            0 => Kv::Obj(binary_table(data, pos)),
            1 => match cstr(data, pos) {
                Some(s) => Kv::Str(s),
                None => break,
            },
            2 | 4 | 6 => match take::<4>(data, pos) {
                Some(b) => Kv::Str(i32::from_le_bytes(b).to_string()),
                None => break,
            },
            3 => match take::<4>(data, pos) {
                Some(b) => Kv::Str(f32::from_le_bytes(b).to_string()),
                None => break,
            },
            7 | 10 => match take::<8>(data, pos) {
                Some(b) => Kv::Str(u64::from_le_bytes(b).to_string()),
                None => break,
            },
            _ => break,
        };
        items.push((key, value));
    }
    items
}

fn cstr(data: &[u8], pos: &mut usize) -> Option<String> {
    let rest = data.get(*pos..)?;
    let end = rest.iter().position(|&b| b == 0)?;
    *pos += end + 1;
    Some(String::from_utf8_lossy(&rest[..end]).into_owned())
}

fn take<const N: usize>(data: &[u8], pos: &mut usize) -> Option<[u8; N]> {
    let bytes = data.get(*pos..*pos + N)?.try_into().ok()?;
    *pos += N;
    Some(bytes)
}

enum Token {
    Text(String),
    Open,
    Close,
}

struct Lexer<'a> {
    chars: &'a [u8],
    pos: usize,
}

impl Lexer<'_> {
    fn next(&mut self) -> Option<Token> {
        loop {
            self.skip_whitespace_and_comments();
            let byte = *self.chars.get(self.pos)?;
            match byte {
                b'{' => {
                    self.pos += 1;
                    return Some(Token::Open);
                }
                b'}' => {
                    self.pos += 1;
                    return Some(Token::Close);
                }
                b'[' => self.skip_conditional(),
                b'"' => return Some(Token::Text(self.quoted())),
                _ => return Some(Token::Text(self.bare())),
            }
        }
    }

    fn skip_whitespace_and_comments(&mut self) {
        while let Some(&b) = self.chars.get(self.pos) {
            if b.is_ascii_whitespace() || b == 0 {
                self.pos += 1;
            } else if b == b'/' && self.chars.get(self.pos + 1) == Some(&b'/') {
                while self.chars.get(self.pos).is_some_and(|&c| c != b'\n') {
                    self.pos += 1;
                }
            } else {
                break;
            }
        }
    }

    /// Skips platform conditionals such as `[$WIN32]`, which Steam evaluates and we ignore.
    fn skip_conditional(&mut self) {
        while self.chars.get(self.pos).is_some_and(|&c| c != b']') {
            self.pos += 1;
        }
        self.pos += 1;
    }

    fn quoted(&mut self) -> String {
        self.pos += 1;
        let mut buf = Vec::new();
        while let Some(&b) = self.chars.get(self.pos) {
            self.pos += 1;
            match b {
                b'"' => break,
                b'\\' => {
                    let escaped = self.chars.get(self.pos).copied().unwrap_or(b'\\');
                    self.pos += 1;
                    buf.push(match escaped {
                        b'n' => b'\n',
                        b't' => b'\t',
                        other => other,
                    });
                }
                other => buf.push(other),
            }
        }
        String::from_utf8_lossy(&buf).into_owned()
    }

    fn bare(&mut self) -> String {
        let start = self.pos;
        while self
            .chars
            .get(self.pos)
            .is_some_and(|&c| !c.is_ascii_whitespace() && !matches!(c, b'{' | b'}' | b'"'))
        {
            self.pos += 1;
        }
        String::from_utf8_lossy(&self.chars[start..self.pos]).into_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_nested_tables_and_escapes() {
        let kv = parse(
            "\"AppState\"\n{\n\t\"appid\"\t\t\"730\"\n\t// note\n\t\"name\"\t\"Say \\\"hi\\\"\"\n\t\"UserConfig\"\n\t{\n\t\t\"language\"\t\"english\"\n\t}\n}\n",
        );
        assert_eq!(kv.str_at("AppState/appid"), Some("730"));
        assert_eq!(kv.str_at("appstate/NAME"), Some("Say \"hi\""));
        assert_eq!(kv.str_at("AppState/UserConfig/language"), Some("english"));
    }

    #[test]
    fn round_trips_through_text() {
        let kv = parse("\"a\" { \"b\" \"c\" \"d\" { \"e\" \"f\\\\g\" } }");
        let root = kv.get("a").unwrap().clone();
        let again = parse(&root.to_text("a"));
        assert_eq!(again.get("a"), Some(&root));
    }

    #[test]
    fn ignores_conditionals() {
        let kv = parse("\"a\" { \"x\" \"1\" [$WIN32] \"y\" \"2\" }");
        assert_eq!(kv.str_at("a/y"), Some("2"));
    }
}
