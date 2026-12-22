//! Text encodings of `.sql` files: detected on open, kept on save.

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Encoding {
    #[default]
    Utf8,
    Utf8Bom,
    Utf16Le {
        bom: bool,
    },
    Utf16Be {
        bom: bool,
    },
    /// Windows-1252.
    Ansi,
}

impl Encoding {
    pub fn label(self) -> &'static str {
        match self {
            Encoding::Utf8 => "UTF-8",
            Encoding::Utf8Bom => "UTF-8 with BOM",
            Encoding::Utf16Le { .. } => "UTF-16 LE",
            Encoding::Utf16Be { .. } => "UTF-16 BE",
            Encoding::Ansi => "ANSI (Windows-1252)",
        }
    }
}

/// Windows-1252 characters of 0x80..0xA0; unused codes map to themselves.
const HIGH: [u16; 32] = [
    0x20AC, 0x0081, 0x201A, 0x0192, 0x201E, 0x2026, 0x2020, 0x2021, 0x02C6, 0x2030, 0x0160, 0x2039, 0x0152, 0x008D, 0x017D, 0x008F, 0x0090,
    0x2018, 0x2019, 0x201C, 0x201D, 0x2022, 0x2013, 0x2014, 0x02DC, 0x2122, 0x0161, 0x203A, 0x0153, 0x009D, 0x017E, 0x0178,
];

fn utf16(bytes: &[u8], big: bool) -> Option<String> {
    if bytes.len() % 2 != 0 {
        return None;
    }
    let units = bytes.chunks(2).map(|c| if big { u16::from_be_bytes([c[0], c[1]]) } else { u16::from_le_bytes([c[0], c[1]]) });
    char::decode_utf16(units).collect::<Result<String, _>>().ok()
}

fn ansi(bytes: &[u8]) -> String {
    bytes
        .iter()
        .map(|&b| match b {
            0x80..=0x9F => char::from_u32(u32::from(HIGH[usize::from(b) - 0x80])).unwrap_or('\u{FFFD}'),
            b => b as char,
        })
        .collect()
}

/// UTF-16 without a mark: SQL is mostly ASCII, so every other byte is zero.
fn guess_utf16(bytes: &[u8]) -> Option<bool> {
    let sample = &bytes[..bytes.len().min(4000)];
    if sample.len() < 4 || bytes.len() % 2 != 0 {
        return None;
    }
    let zeros = |from: usize| sample.iter().skip(from).step_by(2).filter(|b| **b == 0).count() * 10 / (sample.len() / 2);
    match (zeros(0), zeros(1)) {
        (0, odd) if odd >= 4 => Some(false),
        (even, 0) if even >= 4 => Some(true),
        _ => None,
    }
}

/// The text of a file and how it was encoded.
pub fn decode(bytes: &[u8]) -> (String, Encoding) {
    if let Some(rest) = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]) {
        if let Ok(t) = std::str::from_utf8(rest) {
            return (t.to_string(), Encoding::Utf8Bom);
        }
    }
    for (mark, big) in [([0xFF, 0xFE], false), ([0xFE, 0xFF], true)] {
        if let Some(t) = bytes.strip_prefix(&mark).and_then(|r| utf16(r, big)) {
            return (t, if big { Encoding::Utf16Be { bom: true } } else { Encoding::Utf16Le { bom: true } });
        }
    }
    if let Some(big) = guess_utf16(bytes) {
        if let Some(t) = utf16(bytes, big) {
            return (t, if big { Encoding::Utf16Be { bom: false } } else { Encoding::Utf16Le { bom: false } });
        }
    }
    match std::str::from_utf8(bytes) {
        Ok(t) => (t.to_string(), Encoding::Utf8),
        Err(_) => (ansi(bytes), Encoding::Ansi),
    }
}

/// `text` in `enc`; `None` when ANSI cannot hold every character.
pub fn encode(text: &str, enc: Encoding) -> Option<Vec<u8>> {
    Some(match enc {
        Encoding::Utf8 => text.as_bytes().to_vec(),
        Encoding::Utf8Bom => [&[0xEF, 0xBB, 0xBF], text.as_bytes()].concat(),
        Encoding::Utf16Le { bom } | Encoding::Utf16Be { bom } => {
            let big = matches!(enc, Encoding::Utf16Be { .. });
            let units = bom.then_some(0xFEFF).into_iter().chain(text.encode_utf16());
            units.flat_map(|u| if big { u.to_be_bytes() } else { u.to_le_bytes() }).collect()
        }
        Encoding::Ansi => text
            .chars()
            .map(|c| {
                let u = c as u32;
                if u < 0x80 || (0xA0..0x100).contains(&u) {
                    Some(u as u8)
                } else {
                    HIGH.iter().position(|h| u32::from(*h) == u).map(|i| 0x80 + i as u8)
                }
            })
            .collect::<Option<Vec<u8>>>()?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips() {
        let text = "SELECT 'café €' FROM t;\r\n";
        for enc in [
            Encoding::Utf8,
            Encoding::Utf8Bom,
            Encoding::Utf16Le { bom: true },
            Encoding::Utf16Be { bom: true },
            Encoding::Utf16Le { bom: false },
            Encoding::Utf16Be { bom: false },
            Encoding::Ansi,
        ] {
            let bytes = encode(text, enc).unwrap();
            assert_eq!(decode(&bytes), (text.to_string(), enc), "{enc:?}");
        }
        assert!(encode("日本", Encoding::Ansi).is_none());
    }
}
