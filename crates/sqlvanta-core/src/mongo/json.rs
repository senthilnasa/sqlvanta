//! Documents as text. The reader takes JSON, Extended JSON and the literals of
//! mongosh (`ObjectId("…")`, `ISODate("…")`, unquoted keys, …). The writer
//! keeps every BSON type, so that text read back is the same document.
//!
//! Plain numbers are `Int32`, or `Int64` when they do not fit; numbers with a
//! decimal point or an exponent are `Double`. An `Int64` is written as
//! `{"$numberLong": "…"}`.

use base64::Engine as _;
use mongodb::bson::{oid::ObjectId, spec::BinarySubtype, Binary, Bson, DateTime, Decimal128, Document, Regex, Timestamp};

use crate::{Error, Result};

/// Deeper than any document the server accepts (100 levels).
const MAX_DEPTH: usize = 150;

/// Read one value; nothing but space and comments may follow.
pub fn parse(text: &str) -> Result<Bson> {
    let mut r = Reader::new(text);
    let v = r.value()?;
    r.space();
    if r.pos < r.text.len() {
        return Err(r.error("unexpected text after the value"));
    }
    Ok(v)
}

/// Read a document; an empty text is an empty document.
pub fn parse_document(text: &str) -> Result<Document> {
    if Reader::new(text).finished() {
        return Ok(Document::new());
    }
    match parse(text)? {
        Bson::Document(d) => Ok(d),
        _ => Err(Error::invalid("A document in braces is expected, such as { \"name\": \"x\" }")),
    }
}

pub(crate) struct Reader<'a> {
    pub text: &'a str,
    pub pos: usize,
    depth: usize,
}

impl<'a> Reader<'a> {
    pub fn new(text: &'a str) -> Self {
        Self { text, pos: 0, depth: 0 }
    }

    pub fn finished(&mut self) -> bool {
        self.space();
        self.pos >= self.text.len()
    }

    pub fn error(&self, what: &str) -> Error {
        let before = &self.text[..self.pos.min(self.text.len())];
        let line = before.matches('\n').count() + 1;
        let col = before.rsplit('\n').next().unwrap_or("").chars().count() + 1;
        Error::invalid(format!("Line {line}, column {col}: {what}"))
    }

    fn rest(&self) -> &'a str {
        &self.text[self.pos..]
    }

    pub fn peek(&mut self) -> Option<char> {
        self.space();
        self.rest().chars().next()
    }

    pub fn eat(&mut self, c: char) -> bool {
        if self.peek() == Some(c) {
            self.pos += c.len_utf8();
            return true;
        }
        false
    }

    pub fn expect(&mut self, c: char) -> Result<()> {
        if self.eat(c) {
            Ok(())
        } else {
            Err(self.error(&format!("'{c}' expected")))
        }
    }

    pub fn space(&mut self) {
        loop {
            let rest = self.rest();
            if let Some(c) = rest.chars().next().filter(|c| c.is_whitespace()) {
                self.pos += c.len_utf8();
            } else if rest.starts_with("//") {
                self.pos += rest.find('\n').unwrap_or(rest.len());
            } else if rest.starts_with("/*") {
                self.pos += rest.find("*/").map_or(rest.len(), |i| i + 2);
            } else {
                return;
            }
        }
    }

    /// A name: letters, digits, `_` and `$`, not starting with a digit.
    pub fn name(&mut self) -> Option<&'a str> {
        self.space();
        let rest = self.rest();
        let end = rest.find(|c: char| !(c.is_alphanumeric() || c == '_' || c == '$')).unwrap_or(rest.len());
        if end == 0 || rest.starts_with(|c: char| c.is_ascii_digit()) {
            return None;
        }
        self.pos += end;
        Some(&rest[..end])
    }

    pub fn string(&mut self) -> Result<String> {
        self.space();
        let quote = match self.rest().chars().next() {
            Some(q @ ('"' | '\'')) => q,
            _ => return Err(self.error("a text in quotes expected")),
        };
        self.pos += 1;
        let mut out = String::new();
        let mut chars = self.rest().char_indices();
        while let Some((i, c)) = chars.next() {
            if c == quote {
                self.pos += i + 1;
                return Ok(out);
            }
            if c != '\\' {
                out.push(c);
                continue;
            }
            let Some((_, e)) = chars.next() else { break };
            match e {
                'n' => out.push('\n'),
                't' => out.push('\t'),
                'r' => out.push('\r'),
                'b' => out.push('\u{8}'),
                'f' => out.push('\u{c}'),
                '0' => out.push('\0'),
                'u' => {
                    let mut code = hex4(&mut chars).ok_or_else(|| self.error("invalid \\u escape"))?;
                    if (0xd800..0xdc00).contains(&code) {
                        let pair = (chars.next(), chars.next());
                        let low = matches!(pair, (Some((_, '\\')), Some((_, 'u')))).then(|| hex4(&mut chars)).flatten();
                        let low = low.filter(|l| (0xdc00..0xe000).contains(l)).ok_or_else(|| self.error("half a surrogate pair"))?;
                        code = 0x10000 + ((code - 0xd800) << 10) + (low - 0xdc00);
                    }
                    out.push(char::from_u32(code).ok_or_else(|| self.error("invalid \\u escape"))?);
                }
                other => out.push(other),
            }
        }
        Err(self.error("the text is not closed"))
    }

    fn number(&mut self) -> Result<Bson> {
        self.space();
        let rest = self.rest();
        let signed = rest.starts_with(['-', '+']);
        if rest[signed as usize..].starts_with("Infinity") {
            self.pos += signed as usize + 8;
            return Ok(Bson::Double(if rest.starts_with('-') { f64::NEG_INFINITY } else { f64::INFINITY }));
        }
        let mut end = signed as usize;
        let mut real = false;
        for (i, c) in rest.char_indices().skip(end) {
            match c {
                '0'..='9' => {}
                '.' | 'e' | 'E' => real = true,
                '+' | '-' if rest[..i].ends_with(['e', 'E']) => {}
                _ => break,
            }
            end = i + 1;
        }
        let text = &rest[..end];
        let value = if real {
            text.parse::<f64>().ok().map(Bson::Double)
        } else {
            match text.parse::<i64>() {
                Ok(n) => Some(i32::try_from(n).map_or(Bson::Int64(n), Bson::Int32)),
                Err(_) => return Err(self.error("the number does not fit in 64 bits; use NumberDecimal(\"…\")")),
            }
        };
        let value = value.ok_or_else(|| self.error("invalid number"))?;
        self.pos += end;
        Ok(value)
    }

    pub fn value(&mut self) -> Result<Bson> {
        match self.peek() {
            Some('{') => self.document(),
            Some('[') => self.array(),
            Some('"' | '\'') => Ok(Bson::String(self.string()?)),
            Some('/') => self.regex(),
            Some(c) if c.is_ascii_digit() || matches!(c, '-' | '+' | '.') => self.number(),
            Some(_) => self.word(),
            None => Err(self.error("a value is expected")),
        }
    }

    /// Every way back into [`value`](Self::value) goes through here, so that
    /// no text can overflow the stack.
    fn nested<T>(&mut self, read: impl FnOnce(&mut Self) -> Result<T>) -> Result<T> {
        if self.depth >= MAX_DEPTH {
            return Err(self.error("nested too deeply"));
        }
        self.depth += 1;
        let out = read(self);
        self.depth -= 1;
        out
    }

    fn array(&mut self) -> Result<Bson> {
        self.nested(Self::array_body)
    }

    fn array_body(&mut self) -> Result<Bson> {
        self.expect('[')?;
        let mut out = Vec::new();
        while !self.eat(']') {
            out.push(self.value()?);
            if !self.eat(',') {
                self.expect(']')?;
                break;
            }
        }
        Ok(Bson::Array(out))
    }

    fn document(&mut self) -> Result<Bson> {
        let out = self.nested(Self::fields)?;
        self.wrapper(out)
    }

    fn fields(&mut self) -> Result<Document> {
        self.expect('{')?;
        let mut out = Document::new();
        while !self.eat('}') {
            let key = match self.peek() {
                Some('"' | '\'') => self.string()?,
                Some(c) if c.is_ascii_digit() => match self.number()? {
                    Bson::Int32(n) => n.to_string(),
                    Bson::Int64(n) => n.to_string(),
                    _ => return Err(self.error("a field name expected")),
                },
                _ => self.name().ok_or_else(|| self.error("a field name expected"))?.to_string(),
            };
            if key.contains('\0') {
                return Err(self.error("field names cannot hold a NUL character"));
            }
            self.expect(':')?;
            let value = self.value()?;
            if out.insert(key.clone(), value).is_some() {
                return Err(self.error(&format!("the field \"{key}\" appears twice")));
            }
            if !self.eat(',') {
                self.expect('}')?;
                break;
            }
        }
        Ok(out)
    }

    /// `{"$oid": …}` and the other Extended JSON forms; any other document
    /// is returned as it is.
    fn wrapper(&self, d: Document) -> Result<Bson> {
        let Some(first) = d.keys().next().filter(|k| k.starts_with('$')).cloned() else {
            return Ok(Bson::Document(d));
        };
        let bad = || self.error(&format!("invalid {first} value"));
        let one = d.len() == 1;
        let v = d.get(&first).cloned().unwrap_or(Bson::Null);
        let text = v.as_str();
        Ok(match first.as_str() {
            "$oid" if one => Bson::ObjectId(text.and_then(|s| ObjectId::parse_str(s).ok()).ok_or_else(bad)?),
            "$numberInt" if one => Bson::Int32(text.and_then(|s| s.parse().ok()).ok_or_else(bad)?),
            "$numberLong" if one => Bson::Int64(text.and_then(|s| s.parse().ok()).ok_or_else(bad)?),
            "$numberDouble" if one => Bson::Double(text.and_then(|s| s.parse().ok()).ok_or_else(bad)?),
            "$numberDecimal" if one => Bson::Decimal128(text.and_then(|s| s.parse::<Decimal128>().ok()).ok_or_else(bad)?),
            "$date" if one => Bson::DateTime(match &v {
                Bson::String(s) => parse_date(s).ok_or_else(bad)?,
                Bson::Int64(ms) => DateTime::from_millis(*ms),
                Bson::Int32(ms) => DateTime::from_millis(*ms as i64),
                Bson::DateTime(d) => *d,
                _ => return Err(bad()),
            }),
            "$uuid" if one => binary(4, text.and_then(|s| uuid::Uuid::parse_str(s).ok()).ok_or_else(bad)?.as_bytes().to_vec()),
            "$binary" if one => {
                let b = v.as_document().ok_or_else(bad)?;
                let data = b.get_str("base64").ok().and_then(|s| base64::engine::general_purpose::STANDARD.decode(s).ok());
                let sub = b.get_str("subType").ok().and_then(|s| u8::from_str_radix(s, 16).ok());
                binary(sub.ok_or_else(bad)?, data.ok_or_else(bad)?)
            }
            "$regularExpression" if one => {
                let r = v.as_document().ok_or_else(bad)?;
                let pattern = r.get_str("pattern").map_err(|_| bad())?.to_string();
                let options = r.get_str("options").map_err(|_| bad())?.to_string();
                Bson::RegularExpression(Regex { pattern, options })
            }
            "$timestamp" if one => {
                let t = v.as_document().ok_or_else(bad)?;
                let part = |k: &str| t.get(k).and_then(|x| x.as_i64().or_else(|| x.as_i32().map(i64::from)));
                let part = |k: &str| part(k).and_then(|n| u32::try_from(n).ok()).ok_or_else(bad);
                Bson::Timestamp(Timestamp { time: part("t")?, increment: part("i")? })
            }
            "$minKey" if one => Bson::MinKey,
            "$maxKey" if one => Bson::MaxKey,
            "$undefined" if one => Bson::Undefined,
            "$symbol" if one => Bson::Symbol(text.ok_or_else(bad)?.to_string()),
            "$code" if one => Bson::JavaScriptCode(text.ok_or_else(bad)?.to_string()),
            "$code" if d.len() == 2 && d.get_document("$scope").is_ok() => {
                Bson::JavaScriptCodeWithScope(mongodb::bson::JavaScriptCodeWithScope {
                    code: text.ok_or_else(bad)?.to_string(),
                    scope: d.get_document("$scope").map_err(|_| bad())?.clone(),
                })
            }
            // A query operator or an update such as {"$set": …}.
            _ => Bson::Document(d),
        })
    }

    fn regex(&mut self) -> Result<Bson> {
        self.space();
        self.pos += 1;
        let mut pattern = String::new();
        let mut class = false;
        let mut chars = self.rest().char_indices();
        while let Some((i, c)) = chars.next() {
            match c {
                '\\' => {
                    pattern.push(c);
                    if let Some((_, e)) = chars.next() {
                        if e == '/' {
                            pattern.pop();
                        }
                        pattern.push(e);
                    }
                    continue;
                }
                '[' => class = true,
                ']' => class = false,
                '\n' => break,
                '/' if !class => {
                    self.pos += i + 1;
                    let rest = self.rest();
                    let end = rest.find(|c: char| !c.is_ascii_alphabetic()).unwrap_or(rest.len());
                    self.pos += end;
                    let mut options: Vec<char> = rest[..end].chars().collect();
                    options.sort_unstable();
                    return Ok(Bson::RegularExpression(Regex { pattern, options: options.into_iter().collect() }));
                }
                _ => {}
            }
            pattern.push(c);
        }
        Err(self.error("the regular expression is not closed"))
    }

    /// The arguments of a call, after its name.
    pub fn arguments(&mut self) -> Result<Vec<Bson>> {
        self.nested(Self::argument_list)
    }

    fn argument_list(&mut self) -> Result<Vec<Bson>> {
        self.expect('(')?;
        let mut out = Vec::new();
        while !self.eat(')') {
            out.push(self.value()?);
            if !self.eat(',') {
                self.expect(')')?;
                break;
            }
        }
        Ok(out)
    }

    fn word(&mut self) -> Result<Bson> {
        let start = self.pos;
        let mut word = self.name().ok_or_else(|| self.error("a value is expected"))?;
        if word == "new" {
            word = self.name().ok_or_else(|| self.error("a type expected after new"))?;
        }
        match word {
            "true" => return Ok(Bson::Boolean(true)),
            "false" => return Ok(Bson::Boolean(false)),
            "null" => return Ok(Bson::Null),
            "undefined" => return Ok(Bson::Undefined),
            "NaN" => return Ok(Bson::Double(f64::NAN)),
            "Infinity" => return Ok(Bson::Double(f64::INFINITY)),
            "MinKey" | "MaxKey" => {
                if self.peek() == Some('(') {
                    self.arguments()?;
                }
                return Ok(if word == "MinKey" { Bson::MinKey } else { Bson::MaxKey });
            }
            _ => {}
        }
        const CALLS: [&str; 14] = [
            "ObjectId",
            "ISODate",
            "Date",
            "NumberLong",
            "Long",
            "NumberInt",
            "Int32",
            "NumberDecimal",
            "Decimal128",
            "Double",
            "Timestamp",
            "BinData",
            "UUID",
            "HexData",
        ];
        if !CALLS.contains(&word) {
            self.pos = start;
            return Err(self.error(&format!("'{word}' is not a value; put texts in quotes")));
        }
        let args = self.arguments()?;
        let bad = || self.error(&format!("invalid argument of {word}(…)"));
        let text = args.first().map(|a| match a {
            Bson::String(s) => s.clone(),
            other => other.to_string(),
        });
        let int = |i: usize| args.get(i).and_then(|a| a.as_i64().or_else(|| a.as_i32().map(i64::from)));
        Ok(match word {
            "ObjectId" => match &text {
                None => Bson::ObjectId(ObjectId::new()),
                Some(s) => Bson::ObjectId(ObjectId::parse_str(s).map_err(|_| bad())?),
            },
            "ISODate" | "Date" => match args.first() {
                None => Bson::DateTime(DateTime::now()),
                Some(Bson::String(s)) => Bson::DateTime(parse_date(s).ok_or_else(bad)?),
                Some(_) => Bson::DateTime(DateTime::from_millis(int(0).ok_or_else(bad)?)),
            },
            "NumberLong" | "Long" => Bson::Int64(text.and_then(|s| s.parse().ok()).ok_or_else(bad)?),
            "NumberInt" | "Int32" => Bson::Int32(text.and_then(|s| s.parse().ok()).ok_or_else(bad)?),
            "NumberDecimal" | "Decimal128" => Bson::Decimal128(text.and_then(|s| s.parse().ok()).ok_or_else(bad)?),
            "Double" => Bson::Double(text.and_then(|s| s.parse().ok()).ok_or_else(bad)?),
            "Timestamp" => {
                let part = |i| int(i).and_then(|n| u32::try_from(n).ok()).ok_or_else(bad);
                Bson::Timestamp(Timestamp { time: part(0)?, increment: part(1)? })
            }
            "BinData" => {
                let sub = int(0).and_then(|n| u8::try_from(n).ok()).ok_or_else(bad)?;
                let data = args.get(1).and_then(Bson::as_str).and_then(|s| base64::engine::general_purpose::STANDARD.decode(s).ok());
                binary(sub, data.ok_or_else(bad)?)
            }
            "HexData" => {
                let sub = int(0).and_then(|n| u8::try_from(n).ok()).ok_or_else(bad)?;
                binary(sub, args.get(1).and_then(Bson::as_str).and_then(unhex).ok_or_else(bad)?)
            }
            "UUID" => {
                let u = match &text {
                    Some(s) => uuid::Uuid::parse_str(s).map_err(|_| bad())?,
                    None => uuid::Uuid::new_v4(),
                };
                binary(4, u.as_bytes().to_vec())
            }
            _ => return Err(bad()),
        })
    }
}

fn hex4(chars: &mut std::str::CharIndices) -> Option<u32> {
    (0..4).try_fold(0, |n, _| Some(n * 16 + chars.next()?.1.to_digit(16)?))
}

fn unhex(s: &str) -> Option<Vec<u8>> {
    let digits: Vec<u32> = s.chars().map(|c| c.to_digit(16)).collect::<Option<_>>()?;
    (digits.len() % 2 == 0).then(|| digits.chunks(2).map(|p| (p[0] * 16 + p[1]) as u8).collect())
}

fn binary(subtype: u8, bytes: Vec<u8>) -> Bson {
    Bson::Binary(Binary { subtype: BinarySubtype::from(subtype), bytes })
}

/// ISO 8601 with or without time zone (none means UTC), or a date.
pub fn parse_date(s: &str) -> Option<DateTime> {
    use chrono::{DateTime as Utc, NaiveDate, NaiveDateTime};
    let s = s.trim();
    let millis = Utc::parse_from_rfc3339(s)
        .map(|d| d.timestamp_millis())
        .or_else(|_| Utc::parse_from_str(s, "%Y-%m-%dT%H:%M:%S%.f%z").map(|d| d.timestamp_millis()))
        .ok()
        .or_else(|| {
            ["%Y-%m-%dT%H:%M:%S%.f", "%Y-%m-%d %H:%M:%S%.f", "%Y-%m-%dT%H:%M"]
                .iter()
                .find_map(|f| NaiveDateTime::parse_from_str(s.trim_end_matches('Z'), f).ok())
                .or_else(|| NaiveDate::parse_from_str(s, "%Y-%m-%d").ok()?.and_hms_opt(0, 0, 0))
                .map(|d| d.and_utc().timestamp_millis())
        })?;
    Some(DateTime::from_millis(millis))
}

/// A date as ISO 8601 with milliseconds; `None` outside the years 0 to 9999.
pub fn date_text(d: DateTime) -> Option<String> {
    use chrono::Datelike;
    let t = chrono::DateTime::from_timestamp_millis(d.timestamp_millis())?;
    (0..=9999).contains(&t.year()).then(|| t.format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string())
}

/// A text as a JSON string.
pub fn quote(s: &str) -> String {
    serde_json::Value::String(s.to_string()).to_string()
}

/// One line.
pub fn compact(v: &Bson) -> String {
    let mut out = String::new();
    write(&mut out, v, None);
    out
}

/// Indented by two spaces.
pub fn pretty(v: &Bson) -> String {
    let mut out = String::new();
    write(&mut out, v, Some(0));
    out
}

pub fn compact_document(d: &Document) -> String {
    compact(&Bson::Document(d.clone()))
}

pub fn pretty_document(d: &Document) -> String {
    pretty(&Bson::Document(d.clone()))
}

/// Whether `text` of this value reads back as exactly the same value.
pub fn survives(d: &Document) -> bool {
    let bytes = |d: &Document| mongodb::bson::to_vec(d).ok();
    parse_document(&pretty_document(d)).is_ok_and(|back| bytes(&back).is_some() && bytes(&back) == bytes(d))
}

fn write(out: &mut String, v: &Bson, indent: Option<usize>) {
    match v {
        Bson::Document(d) => list(out, ('{', '}'), d.len(), indent, |out, i, inner| {
            if let Some((k, v)) = d.iter().nth(i) {
                out.push_str(&quote(k));
                out.push_str(": ");
                write(out, v, inner);
            }
        }),
        Bson::Array(a) => list(out, ('[', ']'), a.len(), indent, |out, i, inner| write(out, &a[i], inner)),
        Bson::String(s) => out.push_str(&quote(s)),
        Bson::Int32(n) => out.push_str(&n.to_string()),
        Bson::Int64(n) => out.push_str(&format!("{{\"$numberLong\": \"{n}\"}}")),
        // Debug keeps the ".0" of whole numbers.
        Bson::Double(f) if f.is_finite() => out.push_str(&format!("{f:?}")),
        Bson::Double(f) => {
            let name = if f.is_nan() {
                "NaN"
            } else if *f > 0.0 {
                "Infinity"
            } else {
                "-Infinity"
            };
            out.push_str(&format!("{{\"$numberDouble\": \"{name}\"}}"));
        }
        Bson::Boolean(b) => out.push_str(&b.to_string()),
        Bson::Null => out.push_str("null"),
        Bson::ObjectId(o) => out.push_str(&format!("{{\"$oid\": \"{}\"}}", o.to_hex())),
        Bson::DateTime(d) => match date_text(*d) {
            Some(t) => out.push_str(&format!("{{\"$date\": \"{t}\"}}")),
            None => out.push_str(&format!("{{\"$date\": {{\"$numberLong\": \"{}\"}}}}", d.timestamp_millis())),
        },
        Bson::Decimal128(d) => out.push_str(&format!("{{\"$numberDecimal\": \"{d}\"}}")),
        Bson::Binary(b) => out.push_str(&format!(
            "{{\"$binary\": {{\"base64\": \"{}\", \"subType\": \"{:02x}\"}}}}",
            base64::engine::general_purpose::STANDARD.encode(&b.bytes),
            u8::from(b.subtype)
        )),
        Bson::RegularExpression(r) => {
            out.push_str(&format!("{{\"$regularExpression\": {{\"pattern\": {}, \"options\": {}}}}}", quote(&r.pattern), quote(&r.options)))
        }
        Bson::Timestamp(t) => out.push_str(&format!("{{\"$timestamp\": {{\"t\": {}, \"i\": {}}}}}", t.time, t.increment)),
        Bson::JavaScriptCode(c) => out.push_str(&format!("{{\"$code\": {}}}", quote(c))),
        Bson::JavaScriptCodeWithScope(c) => {
            out.push_str(&format!("{{\"$code\": {}, \"$scope\": ", quote(&c.code)));
            write(out, &Bson::Document(c.scope.clone()), None);
            out.push('}');
        }
        Bson::Symbol(s) => out.push_str(&format!("{{\"$symbol\": {}}}", quote(s))),
        Bson::MinKey => out.push_str("{\"$minKey\": 1}"),
        Bson::MaxKey => out.push_str("{\"$maxKey\": 1}"),
        Bson::Undefined => out.push_str("{\"$undefined\": true}"),
        // Deprecated and without a public form: shown, but cannot be written.
        Bson::DbPointer(_) => out.push_str("{\"$dbPointer\": \"(deprecated type, not editable)\"}"),
    }
}

fn list(
    out: &mut String,
    (open, close): (char, char),
    len: usize,
    indent: Option<usize>,
    mut item: impl FnMut(&mut String, usize, Option<usize>),
) {
    out.push(open);
    if len == 0 {
        out.push(close);
        return;
    }
    let inner = indent.map(|n| n + 1);
    for i in 0..len {
        if i > 0 {
            out.push(',');
            if inner.is_none() {
                out.push(' ');
            }
        }
        if let Some(n) = inner {
            out.push('\n');
            out.push_str(&"  ".repeat(n));
        }
        item(out, i, inner);
    }
    if let Some(n) = indent {
        out.push('\n');
        out.push_str(&"  ".repeat(n));
    }
    out.push(close);
}

#[cfg(test)]
mod tests {
    use super::*;
    use mongodb::bson::doc;

    fn awkward() -> Document {
        doc! {
            "_id": ObjectId::new(), "i": 5_i32, "l": 5_i64, "big": i64::MIN, "d": 5.0, "tiny": 1e-300, "nan": f64::NAN,
            "inf": f64::NEG_INFINITY, "dec": "1234567890.123456789012345678901234".parse::<Decimal128>().unwrap(),
            "when": DateTime::from_millis(1_700_000_000_123), "old": DateTime::from_millis(-99_999_999_999_999_999),
            "bin": Binary { subtype: BinarySubtype::Uuid, bytes: vec![1; 16] },
            "user": Binary { subtype: BinarySubtype::UserDefined(130), bytes: vec![0, 255, 254] },
            "re": Regex { pattern: "a/b\\d\"".into(), options: "i".into() },
            "ts": Timestamp { time: 7, increment: 9 }, "min": Bson::MinKey, "max": Bson::MaxKey, "u": Bson::Undefined,
            "code": Bson::JavaScriptCode("function(){}".into()), "sym": Bson::Symbol("s".into()),
            "text": "quote \" back \\ line\n tab\t nul\0 🦀 \u{2028}",
            "nested": [[1, "two", 3.0, null, true, {"a": []}], {}], "": "empty key", "a.b $c": 1,
        }
    }

    #[test]
    fn every_type_survives_a_round_trip() {
        let d = awkward();
        let text = pretty_document(&d);
        let back = parse_document(&text).unwrap();
        assert_eq!(mongodb::bson::to_vec(&back).unwrap(), mongodb::bson::to_vec(&d).unwrap(), "{text}");
        assert!(survives(&d));
        let line = compact_document(&d);
        assert!(!line.contains('\n'));
        assert_eq!(mongodb::bson::to_vec(&parse_document(&line).unwrap()).unwrap(), mongodb::bson::to_vec(&d).unwrap());
    }

    #[test]
    fn mongosh_literals() {
        let d = parse_document(
            "{ _id: ObjectId('64b7f0a1c2d3e4f5a6b7c8d9'), n: NumberLong(\"9007199254740993\"), when: ISODate('2024-02-29'),
               re: /a\\/b/mi, x: -2.5e3, $or: [{a: 1,},], // note
               u: UUID('00000000-0000-0000-0000-000000000001'), /* c */ dec: NumberDecimal('0.10'), big: 3000000000 }",
        )
        .unwrap();
        assert_eq!(d.get_object_id("_id").unwrap().to_hex(), "64b7f0a1c2d3e4f5a6b7c8d9");
        assert_eq!(d.get_i64("n").unwrap(), 9007199254740993);
        assert_eq!(d.get_i64("big").unwrap(), 3_000_000_000);
        assert_eq!(d.get_f64("x").unwrap(), -2500.0);
        assert_eq!(compact(d.get("re").unwrap()), "{\"$regularExpression\": {\"pattern\": \"a/b\", \"options\": \"im\"}}");
        assert_eq!(compact(d.get("dec").unwrap()), "{\"$numberDecimal\": \"0.10\"}");
        assert_eq!(compact(d.get("when").unwrap()), "{\"$date\": \"2024-02-29T00:00:00.000Z\"}");
        assert_eq!(d.get_array("$or").unwrap().len(), 1);
        assert_eq!(d.keys().next().unwrap(), "_id");
    }

    #[test]
    fn errors_say_where() {
        for bad in ["{a: }", "{a: 1", "{a: hello}", "{a: 1, a: 2}", "[1] x", "{a: ObjectId('x')}", "'open", "{\"$oid\": 5}"] {
            assert!(parse(bad).is_err(), "{bad}");
        }
        assert!(parse("{a:\n  oops}").unwrap_err().to_string().starts_with("Line 2, column 3"), "{:?}", parse("{a:\n  oops}"));
        assert!(parse(&"[".repeat(100_000)).is_err());
        for open in ["ObjectId(", "new Date(", "MinKey(", "{a: Long([", "[UUID({a: "] {
            let e = parse(&open.repeat(100_000)).unwrap_err().to_string();
            assert!(e.contains("nested too deeply"), "{open}: {e}");
        }
        // The depth is given back after each value.
        assert!(parse(&format!("[{}]", "[Long(1)], {a: 1}, ".repeat(MAX_DEPTH))).is_ok());
        assert_eq!(parse_document("  ").unwrap(), Document::new());
        assert_eq!(parse("\"\\ud83e\\udd80\"").unwrap(), Bson::String("🦀".into()));
    }
}
