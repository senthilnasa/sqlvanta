//! Checks of the language files against the texts of the sources.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use super::*;

fn sources(dir: &Path, out: &mut Vec<PathBuf>) {
    for e in std::fs::read_dir(dir).unwrap().flatten() {
        let p = e.path();
        if p.is_dir() {
            sources(&p, out);
        } else if p.extension().is_some_and(|x| x == "rs") && !p.ends_with("i18n.rs") && !p.ends_with("i18n_tests.rs") {
            out.push(p);
        }
    }
}

/// The string literal at the start of `text` and what follows it.
fn literal(text: &str) -> Option<(String, &str)> {
    let mut chars = text.trim_start().strip_prefix('"')?.chars();
    let mut out = String::new();
    loop {
        match chars.next()? {
            '"' => return Some((out, chars.as_str())),
            '\\' => match chars.next()? {
                'n' => out.push('\n'),
                't' => out.push('\t'),
                'r' => out.push('\r'),
                'u' => {
                    let code: String = chars.by_ref().skip(1).take_while(|c| *c != '}').collect();
                    out.push(char::from_u32(u32::from_str_radix(&code, 16).ok()?)?);
                }
                // A line continuation skips the indentation that follows.
                '\n' | '\r' => {
                    let rest = chars.as_str().trim_start();
                    chars = rest.chars();
                }
                c => out.push(c),
            },
            c => out.push(c),
        }
    }
}

/// Every translated text of the sources, with its singular form if counted.
fn texts() -> BTreeMap<String, Option<String>> {
    let mut files = Vec::new();
    sources(&Path::new(env!("CARGO_MANIFEST_DIR")).join("src"), &mut files);
    let mut out = BTreeMap::new();
    for f in &files {
        let code = std::fs::read_to_string(f).unwrap().replace("\r\n", "\n");
        for call in ["tr(", "tr!(", "trn!(", "mark("] {
            for (at, _) in code.match_indices(call) {
                let before = code[..at].chars().next_back();
                if before.is_some_and(|c| c.is_alphanumeric() || c == '_' || c == '.' || c == '<') {
                    continue;
                }
                let Some((first, rest)) = literal(&code[at + call.len()..]) else { continue };
                if call == "trn!(" {
                    let rest = rest.trim_start().strip_prefix(',').expect("trn! takes two texts");
                    let (other, _) = literal(rest).expect("trn! takes two texts");
                    out.insert(other, Some(first));
                } else {
                    out.entry(first).or_insert(None);
                }
            }
        }
    }
    out
}

/// A language file as written, repeated keys included.
struct Pairs(Vec<(String, Entry)>);

impl<'de> serde::Deserialize<'de> for Pairs {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct V;
        impl<'de> serde::de::Visitor<'de> for V {
            type Value = Pairs;
            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("a map of texts")
            }
            fn visit_map<A: serde::de::MapAccess<'de>>(self, mut map: A) -> Result<Pairs, A::Error> {
                let mut out = Vec::new();
                while let Some(pair) = map.next_entry()? {
                    out.push(pair);
                }
                Ok(Pairs(out))
            }
        }
        d.deserialize_map(V)
    }
}

/// The `{name}` places of a text.
fn places(text: &str) -> BTreeSet<&str> {
    let mut out = BTreeSet::new();
    for part in text.split('{').skip(1) {
        if let Some((name, _)) = part.split_once('}') {
            if !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
                out.insert(name);
            }
        }
    }
    out
}

#[test]
fn language_files_match_the_sources() {
    let texts = texts();
    let mut wrong = Vec::new();
    for language in &LANGUAGES[1..] {
        let code = language.code;
        let pairs: Pairs = serde_json::from_str(language.file).unwrap_or_else(|e| panic!("{code}: {e}"));
        let mut seen = BTreeSet::new();
        for (key, entry) in &pairs.0 {
            if !seen.insert(key) {
                wrong.push(format!("{code}: repeated: {key:?}"));
            }
            let Some(one) = texts.get(key) else {
                wrong.push(format!("{code}: not in the sources: {key:?}"));
                continue;
            };
            let expected = places(key);
            let forms = match entry {
                Entry::Text(t) => vec![t],
                Entry::Plural { one: a, other: b } => vec![a, b],
            };
            if one.is_some() != matches!(entry, Entry::Plural { .. }) {
                wrong.push(format!("{code}: counted texts, and only they, take \"one\" and \"other\": {key:?}"));
            }
            for (i, form) in forms.iter().enumerate() {
                // A singular form may say "one" in words.
                let fewer = i == 0 && forms.len() == 2 && places(form).is_subset(&expected);
                if places(form) != expected && !fewer {
                    wrong.push(format!("{code}: other places than {key:?}: {form:?}"));
                }
                // Texts glued to others bring their own spaces.
                if form.starts_with(' ') != key.starts_with(' ') || form.ends_with(' ') != key.ends_with(' ') {
                    wrong.push(format!("{code}: spaces at the ends differ: {key:?}"));
                }
                if form.trim().is_empty() {
                    wrong.push(format!("{code}: empty: {key:?}"));
                }
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// For contributors: `cargo test -p sqlvanta untranslated -- --ignored --nocapture`.
#[test]
#[ignore = "a list, not a check"]
fn untranslated() {
    let texts = texts();
    for (i, language) in LANGUAGES.iter().enumerate().skip(1) {
        let missing: Vec<&String> = texts.keys().filter(|k| !catalog(i).contains_key(*k)).collect();
        println!("== {}: {} of {} missing", language.code, missing.len(), texts.len());
        for key in missing {
            println!("{}", serde_json::to_string(key).unwrap());
        }
    }
}

#[test]
fn values_and_plural_forms() {
    assert_eq!(fill("{n} of {total} {x}", &[("n", &1), ("total", &"2")]), "1 of 2 {x}");
    assert_eq!(fill("{ {n}", &[("n", &1)]), "{ 1");
    // English follows the two source texts.
    assert_eq!(form(0, "1 page", "{n} pages", 1), "1 page");
    assert_eq!(form(0, "1 page", "{n} pages", 0), "{n} pages");
    // A language without the text keeps English.
    assert_eq!(form(2, "no such text", "no such texts", 0), "no such texts");
    assert_eq!(code_for("de_AT.UTF-8"), "de");
    assert_eq!(code_for("pt-PT"), "pt-BR");
    assert_eq!(code_for("C"), "en");
    assert_eq!(code_for("ja-JP"), "en");
    assert_eq!(code_for("es-419"), "es");
    assert_eq!(code_for("fr_CA.UTF-8@euro"), "fr");
    assert_eq!(code_for("hi-IN"), "hi");
    assert_eq!(code_for("ta_LK"), "ta");
    assert_eq!(code_for("POSIX"), "en");
    assert_eq!(code_for(""), "en");
}

/// Asks this computer; `--nocapture` shows the answer.
#[test]
fn system_language() {
    let locale = system_locale();
    println!("system locale {locale:?}, language {}", system());
    // Elsewhere a bare environment has none.
    #[cfg(windows)]
    assert!(locale.is_some_and(|l| l.len() >= 2));
}
