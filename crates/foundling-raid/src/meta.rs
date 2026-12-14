//! LVM2's text metadata: `key = value` lines, `name { … }` sections,
//! strings, integers and `[ … ]` lists, `#` comments (lvm2's "Text Format
//! Volume Group" as `lvm.conf`'s format documents it). Bounded: nesting,
//! item count and string length are capped, so hostile text can't exhaust
//! anything.

/// A parsed value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Value {
    Int(i64),
    /// Strings, and numbers that aren't integers (floats are kept as text).
    Str(String),
    List(Vec<Value>),
    Section(Section),
}

/// `name { … }`: its entries in order.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Section {
    pub entries: Vec<(String, Value)>,
}

impl Section {
    pub fn get(&self, key: &str) -> Option<&Value> {
        self.entries.iter().find(|(k, _)| k == key).map(|(_, v)| v)
    }

    pub fn int(&self, key: &str) -> Option<i64> {
        match self.get(key)? {
            Value::Int(i) => Some(*i),
            _ => None,
        }
    }

    pub fn uint(&self, key: &str) -> Option<u64> {
        u64::try_from(self.int(key)?).ok()
    }

    pub fn str(&self, key: &str) -> Option<&str> {
        match self.get(key)? {
            Value::Str(s) => Some(s),
            _ => None,
        }
    }

    pub fn list(&self, key: &str) -> Option<&[Value]> {
        match self.get(key)? {
            Value::List(l) => Some(l),
            _ => None,
        }
    }

    pub fn section(&self, key: &str) -> Option<&Section> {
        match self.get(key)? {
            Value::Section(s) => Some(s),
            _ => None,
        }
    }

    /// The sub-sections, in order.
    pub fn sections(&self) -> impl Iterator<Item = (&str, &Section)> {
        self.entries.iter().filter_map(|(k, v)| match v {
            Value::Section(s) => Some((k.as_str(), s)),
            _ => None,
        })
    }

    /// The strings of a list (`status = ["READ", "VISIBLE"]`).
    pub fn strings(&self, key: &str) -> Vec<&str> {
        self.list(key)
            .unwrap_or_default()
            .iter()
            .filter_map(|v| match v {
                Value::Str(s) => Some(s.as_str()),
                _ => None,
            })
            .collect()
    }
}

const MAX_DEPTH: usize = 16;
const MAX_ITEMS: usize = 200_000;

struct Parser<'a> {
    b: &'a [u8],
    pos: usize,
    items: usize,
}

/// Parse metadata text into its top-level section. `Err` names the byte
/// where it stopped making sense.
pub fn parse(text: &[u8]) -> Result<Section, String> {
    let mut p = Parser { b: text, pos: 0, items: 0 };
    let s = p.section(0)?;
    p.skip();
    if p.pos < p.b.len() {
        return Err(format!("unexpected text at byte {}", p.pos));
    }
    Ok(s)
}

impl Parser<'_> {
    fn skip(&mut self) {
        while let Some(&c) = self.b.get(self.pos) {
            if c == b'#' {
                while self.b.get(self.pos).is_some_and(|&c| c != b'\n') {
                    self.pos += 1;
                }
            } else if c.is_ascii_whitespace() || c == 0 {
                self.pos += 1;
            } else {
                break;
            }
        }
    }

    fn err<T>(&self, what: &str) -> Result<T, String> {
        Err(format!("{what} at byte {}", self.pos))
    }

    fn ident(&mut self) -> Option<String> {
        let start = self.pos;
        while self.b.get(self.pos).is_some_and(|&c| c.is_ascii_alphanumeric() || b"_.+-".contains(&c)) {
            self.pos += 1;
        }
        (self.pos > start).then(|| String::from_utf8_lossy(&self.b[start..self.pos]).into_owned())
    }

    fn section(&mut self, depth: usize) -> Result<Section, String> {
        if depth > MAX_DEPTH {
            return self.err("nested too deep");
        }
        let mut s = Section::default();
        loop {
            self.skip();
            match self.b.get(self.pos) {
                None => return Ok(s),
                Some(b'}') if depth > 0 => {
                    self.pos += 1;
                    return Ok(s);
                }
                _ => {}
            }
            self.items += 1;
            if self.items > MAX_ITEMS {
                return self.err("too many items");
            }
            let Some(key) = self.ident() else { return self.err("expected a name") };
            self.skip();
            match self.b.get(self.pos) {
                Some(b'{') => {
                    self.pos += 1;
                    let sub = self.section(depth + 1)?;
                    s.entries.push((key, Value::Section(sub)));
                }
                Some(b'=') => {
                    self.pos += 1;
                    let v = self.value(depth)?;
                    s.entries.push((key, v));
                }
                _ => return self.err("expected '=' or '{'"),
            }
        }
    }

    fn value(&mut self, depth: usize) -> Result<Value, String> {
        self.skip();
        match self.b.get(self.pos) {
            Some(b'"') => self.string().map(Value::Str),
            Some(b'[') => {
                if depth > MAX_DEPTH {
                    return self.err("nested too deep");
                }
                self.pos += 1;
                let mut l = Vec::new();
                loop {
                    self.skip();
                    match self.b.get(self.pos) {
                        Some(b']') => {
                            self.pos += 1;
                            return Ok(Value::List(l));
                        }
                        Some(b',') => self.pos += 1,
                        None => return self.err("unfinished list"),
                        _ => {
                            self.items += 1;
                            if self.items > MAX_ITEMS {
                                return self.err("too many items");
                            }
                            l.push(self.value(depth + 1)?);
                        }
                    }
                }
            }
            Some(_) => {
                let Some(word) = self.ident() else { return self.err("expected a value") };
                Ok(word.parse::<i64>().map_or(Value::Str(word), Value::Int))
            }
            None => self.err("expected a value"),
        }
    }

    fn string(&mut self) -> Result<String, String> {
        self.pos += 1; // the opening quote
        let mut out = Vec::new();
        loop {
            match self.b.get(self.pos) {
                None => return self.err("unfinished string"),
                Some(b'"') => {
                    self.pos += 1;
                    return Ok(String::from_utf8_lossy(&out).into_owned());
                }
                Some(b'\\') => {
                    if let Some(&c) = self.b.get(self.pos + 1) {
                        out.push(c);
                    }
                    self.pos += 2;
                }
                Some(&c) => {
                    out.push(c);
                    self.pos += 1;
                }
            }
            if out.len() > 1 << 20 {
                return self.err("string too long");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_a_volume_group() {
        let t = br#"# Generated by LVM2
vg0 {
id = "abc-def"
seqno = 7
status = ["RESIZEABLE", "READ", "WRITE"]
extent_size = 8192	# 4 Megabytes
physical_volumes {
pv0 {
id = "x\"y"
pe_start = 2048
}
}
}
contents = "Text Format Volume Group"
version = 1
creation_time = 1700000000	# Tue Nov 14
"#;
        let s = parse(t).unwrap();
        let vg = s.section("vg0").unwrap();
        assert_eq!(vg.uint("seqno"), Some(7));
        assert_eq!(vg.strings("status"), ["RESIZEABLE", "READ", "WRITE"]);
        assert_eq!(vg.section("physical_volumes").unwrap().section("pv0").unwrap().str("id"), Some("x\"y"));
        assert_eq!(s.int("version"), Some(1));
    }

    #[test]
    fn hostile_text_is_an_error_not_a_crash() {
        for t in
            [&b"a {"[..], b"a = [", b"a = \"", b"= 3", b"a b", b"}", b"a = [[[[[[[[[[[[[[[[[[[[1]]]]]]]]]]]]]]]]]]]"]
        {
            let _ = parse(t);
        }
        let deep = "a {".repeat(100);
        assert!(parse(deep.as_bytes()).is_err());
    }
}
