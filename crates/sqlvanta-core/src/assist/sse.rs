//! Server-sent events, decoded from bytes that may be split anywhere.

/// The longest event worth buffering.
const MAX_EVENT: usize = 4 * 1024 * 1024;

#[derive(Default)]
pub struct Decoder {
    line: Vec<u8>,
    data: Option<String>,
    /// Every line is an event of its own (newline-delimited JSON).
    bare: bool,
}

impl Decoder {
    pub fn lines() -> Self {
        Self { bare: true, ..Self::default() }
    }

    /// The data of the events completed by `bytes`; `Err` when one grows
    /// beyond reason.
    pub fn feed(&mut self, bytes: &[u8]) -> Result<Vec<String>, ()> {
        let mut out = Vec::new();
        for &b in bytes {
            if b != b'\n' {
                self.line.push(b);
                if self.line.len() > MAX_EVENT {
                    return Err(());
                }
                continue;
            }
            if self.line.last() == Some(&b'\r') {
                self.line.pop();
            }
            // A whole line: it can be decoded without cutting a character.
            let line = String::from_utf8_lossy(&self.line);
            if self.bare {
                if !line.trim().is_empty() {
                    out.push(line.into_owned());
                }
            } else if line.is_empty() {
                out.extend(self.data.take());
            } else if let Some(value) = line.strip_prefix("data:") {
                let value = value.strip_prefix(' ').unwrap_or(value);
                match &mut self.data {
                    Some(d) => {
                        d.push('\n');
                        d.push_str(value);
                    }
                    None => self.data = Some(value.to_string()),
                }
                if self.data.as_ref().is_some_and(|d| d.len() > MAX_EVENT) {
                    return Err(());
                }
            }
            // `event:`, `id:` and comments are not needed: the data says what
            // it is.
            self.line.clear();
        }
        Ok(out)
    }

    /// An event the server did not end with an empty line.
    pub fn finish(&mut self) -> Vec<String> {
        let mut out = self.feed(b"\n").unwrap_or_default();
        out.extend(self.data.take());
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_inside_lines_and_characters() {
        let wire = "event: a\r\ndata: {\"t\":\"é€😀\"}\r\n\r\n: ping\n\ndata:one\ndata: two\n\n".as_bytes();
        for size in 1..=wire.len() {
            let mut d = Decoder::default();
            let got: Vec<String> = wire.chunks(size).flat_map(|c| d.feed(c).unwrap()).collect();
            assert_eq!(got, ["{\"t\":\"é€😀\"}", "one\ntwo"], "size {size}");
        }
        let mut d = Decoder::default();
        assert!(d.feed(b"data: last").unwrap().is_empty());
        assert_eq!(d.finish(), ["last"]);
    }
}
