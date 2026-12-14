//! A small reader for XML property lists, enough for `diskutil … -plist`.
//!
//! Supports `dict`, `array`, `key`, `string`, `integer`, `real`, `true`,
//! `false`, `data` and `date`, self-closing empty elements, comments, and the
//! five named XML entities plus numeric ones. Anything else is an error,
//! never a panic. Nesting is limited, so hostile input can't exhaust the
//! stack.

/// One value from a property list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Value {
    Dict(Vec<(String, Value)>),
    Array(Vec<Value>),
    String(String),
    Integer(i128),
    /// Kept as text: nothing here needs floating point.
    Real(String),
    Bool(bool),
    /// Base64 text, undecoded.
    Data(String),
    Date(String),
}

impl Value {
    /// The value for `key`, if this is a dict that has it.
    pub(crate) fn get(&self, key: &str) -> Option<&Value> {
        match self {
            Value::Dict(d) => d.iter().find(|(k, _)| k == key).map(|(_, v)| v),
            _ => None,
        }
    }

    pub(crate) fn str(&self, key: &str) -> Option<&str> {
        match self.get(key)? {
            Value::String(s) => Some(s.as_str()),
            _ => None,
        }
    }

    /// A non-empty, trimmed string.
    pub(crate) fn text(&self, key: &str) -> Option<String> {
        self.str(key).map(str::trim).filter(|s| !s.is_empty()).map(str::to_string)
    }

    pub(crate) fn u64(&self, key: &str) -> Option<u64> {
        match self.get(key)? {
            Value::Integer(i) => u64::try_from(*i).ok(),
            _ => None,
        }
    }

    pub(crate) fn bool(&self, key: &str) -> Option<bool> {
        match self.get(key)? {
            Value::Bool(b) => Some(*b),
            _ => None,
        }
    }

    /// The array under `key`; empty if it's missing or not an array.
    pub(crate) fn array(&self, key: &str) -> &[Value] {
        match self.get(key) {
            Some(Value::Array(a)) => a,
            _ => &[],
        }
    }
}

const MAX_DEPTH: usize = 64;

/// Parse a whole XML property list document.
pub(crate) fn parse(text: &str) -> Result<Value, String> {
    let mut p = Parser { s: text, pos: 0 };
    p.skip_misc()?;
    let tag = p.open_tag()?;
    let v = if tag.name == "plist" {
        if tag.empty {
            return Err("empty plist".into());
        }
        p.skip_misc()?;
        let inner = p.open_tag()?;
        let v = p.value(inner, 0)?;
        p.skip_misc()?;
        p.close_tag("plist")?;
        v
    } else {
        p.value(tag, 0)?
    };
    Ok(v)
}

struct Tag<'a> {
    name: &'a str,
    empty: bool,
}

struct Parser<'a> {
    s: &'a str,
    pos: usize,
}

impl<'a> Parser<'a> {
    fn rest(&self) -> &'a str {
        self.s.get(self.pos..).unwrap_or("")
    }

    fn skip_ws(&mut self) {
        let r = self.rest();
        self.pos += r.len() - r.trim_start().len();
    }

    /// Skip whitespace, the XML declaration, DOCTYPE and comments.
    fn skip_misc(&mut self) -> Result<(), String> {
        loop {
            self.skip_ws();
            let r = self.rest();
            let end = if r.starts_with("<?") {
                "?>"
            } else if r.starts_with("<!--") {
                "-->"
            } else if r.starts_with("<!") {
                ">"
            } else {
                return Ok(());
            };
            let i = r.find(end).ok_or("unterminated markup")?;
            self.pos += i + end.len();
        }
    }

    /// `<name attr="…">` or `<name/>`.
    fn open_tag(&mut self) -> Result<Tag<'a>, String> {
        let r = self.rest();
        if !r.starts_with('<') || r.starts_with("</") {
            return Err(format!("expected an element at byte {}", self.pos));
        }
        let end = r.find('>').ok_or("unterminated tag")?;
        let inner = &r[1..end];
        let empty = inner.ends_with('/');
        let inner = inner.trim_end_matches('/');
        let name = inner.split_whitespace().next().unwrap_or("");
        self.pos += end + 1;
        Ok(Tag { name, empty })
    }

    fn close_tag(&mut self, name: &str) -> Result<(), String> {
        self.skip_ws();
        let want = format!("</{name}");
        let r = self.rest();
        if !r.starts_with(&want) {
            return Err(format!("expected </{name}> at byte {}", self.pos));
        }
        let end = r.find('>').ok_or("unterminated closing tag")?;
        self.pos += end + 1;
        Ok(())
    }

    /// Character data up to the next `<`, entities decoded.
    fn text(&mut self, name: &str) -> Result<String, String> {
        let r = self.rest();
        let end = r.find('<').ok_or("unterminated text")?;
        let raw = &r[..end];
        self.pos += end;
        self.close_tag(name)?;
        Ok(unescape(raw))
    }

    fn value(&mut self, tag: Tag<'a>, depth: usize) -> Result<Value, String> {
        if depth > MAX_DEPTH {
            return Err("nested too deeply".into());
        }
        let name = tag.name;
        if tag.empty {
            return Ok(match name {
                "dict" => Value::Dict(Vec::new()),
                "array" => Value::Array(Vec::new()),
                "string" => Value::String(String::new()),
                "data" => Value::Data(String::new()),
                "true" => Value::Bool(true),
                "false" => Value::Bool(false),
                _ => return Err(format!("unexpected <{name}/>")),
            });
        }
        match name {
            "dict" => {
                let mut items = Vec::new();
                loop {
                    self.skip_misc()?;
                    if self.rest().starts_with("</") {
                        self.close_tag("dict")?;
                        return Ok(Value::Dict(items));
                    }
                    let k = self.open_tag()?;
                    if k.name != "key" {
                        return Err(format!("expected <key> in a dict, found <{}>", k.name));
                    }
                    let key = if k.empty { String::new() } else { self.text("key")? };
                    self.skip_misc()?;
                    let vt = self.open_tag()?;
                    let v = self.value(vt, depth + 1)?;
                    items.push((key, v));
                }
            }
            "array" => {
                let mut items = Vec::new();
                loop {
                    self.skip_misc()?;
                    if self.rest().starts_with("</") {
                        self.close_tag("array")?;
                        return Ok(Value::Array(items));
                    }
                    let t = self.open_tag()?;
                    items.push(self.value(t, depth + 1)?);
                }
            }
            "string" => Ok(Value::String(self.text("string")?)),
            "integer" => {
                let t = self.text("integer")?;
                t.trim().parse().map(Value::Integer).map_err(|_| format!("not an integer: {t:?}"))
            }
            "real" => Ok(Value::Real(self.text("real")?.trim().to_string())),
            "data" => Ok(Value::Data(self.text("data")?.split_whitespace().collect())),
            "date" => Ok(Value::Date(self.text("date")?.trim().to_string())),
            "true" | "false" => {
                self.close_tag(name)?;
                Ok(Value::Bool(name == "true"))
            }
            _ => Err(format!("unknown element <{name}>")),
        }
    }
}

/// Decode `&amp;`, `&lt;`, `&gt;`, `&quot;`, `&apos;`, `&#NN;` and `&#xHH;`.
/// Anything unrecognised is kept as it is.
fn unescape(s: &str) -> String {
    if !s.contains('&') {
        return s.to_string();
    }
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(i) = rest.find('&') {
        out.push_str(&rest[..i]);
        rest = &rest[i..];
        let decoded = rest.find(';').filter(|&j| j <= 10).and_then(|j| {
            let ent = &rest[1..j];
            let c = match ent {
                "amp" => Some('&'),
                "lt" => Some('<'),
                "gt" => Some('>'),
                "quot" => Some('"'),
                "apos" => Some('\''),
                _ => {
                    let n = if let Some(h) = ent.strip_prefix("#x").or_else(|| ent.strip_prefix("#X")) {
                        u32::from_str_radix(h, 16).ok()
                    } else {
                        ent.strip_prefix('#').and_then(|d| d.parse().ok())
                    };
                    n.and_then(char::from_u32)
                }
            };
            c.map(|c| (c, j))
        });
        match decoded {
            Some((c, j)) => {
                out.push(c);
                rest = &rest[j + 1..];
            }
            None => {
                out.push('&');
                rest = &rest[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_nested_values() -> Result<(), String> {
        let v = parse(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
	<!-- a comment -->
	<key>Name</key>
	<string>Tom &amp; Jerry&#39;s &lt;Card&gt; caf&#xE9;</string>
	<key>Size</key>
	<integer>63864569856</integer>
	<key>Neg</key>
	<integer>-5</integer>
	<key>Ratio</key>
	<real>0.5</real>
	<key>Yes</key>
	<true/>
	<key>No</key>
	<false/>
	<key>Empty</key>
	<string></string>
	<key>Short</key>
	<string/>
	<key>List</key>
	<array>
		<string>a</string>
		<dict/>
		<array/>
	</array>
	<key>Blob</key>
	<data>
	AAEC
	AwQ=
	</data>
</dict>
</plist>
"#,
        )?;
        assert_eq!(v.str("Name"), Some("Tom & Jerry's <Card> café"));
        assert_eq!(v.u64("Size"), Some(63_864_569_856));
        assert_eq!(v.u64("Neg"), None);
        assert_eq!(v.get("Neg"), Some(&Value::Integer(-5)));
        assert_eq!(v.bool("Yes"), Some(true));
        assert_eq!(v.bool("No"), Some(false));
        assert_eq!(v.text("Empty"), None);
        assert_eq!(v.str("Short"), Some(""));
        assert_eq!(v.array("List").len(), 3);
        assert_eq!(v.get("Blob"), Some(&Value::Data("AAECAwQ=".into())));
        assert_eq!(v.get("Ratio"), Some(&Value::Real("0.5".into())));
        assert!(v.array("Name").is_empty());
        Ok(())
    }

    #[test]
    fn bad_input_is_an_error_not_a_panic() {
        for bad in [
            "",
            "<plist>",
            "<plist version=\"1.0\"><dict><key>a</key></dict></plist>",
            "<plist><dict><string>x</string></dict></plist>",
            "<plist><integer>x</integer></plist>",
            "<plist><array><string>x</array></plist>",
            "<plist><foo/></plist>",
            "<!-- never ends",
            "<plist><dict><key>a",
            "<plist/>",
        ] {
            assert!(parse(bad).is_err(), "{bad:?}");
        }
        // Too deep.
        let deep = format!("{}{}", "<array>".repeat(200), "</array>".repeat(200));
        assert!(parse(&deep).is_err());
        // Odd ampersands survive.
        assert_eq!(unescape("a & b &bogus; &#xZZ;"), "a & b &bogus; &#xZZ;");
    }
}
