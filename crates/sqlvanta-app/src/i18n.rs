//! Translations of the interface.
//!
//! The English text in the source is the key: `tr("Save")`, `tr!("{n} rows",
//! n = count)` and `trn!("{n} row", "{n} rows", count, n = count)`. The other
//! languages are JSON files in `lang/`, built into the program; a text that is
//! missing there is shown in English. Finding a text allocates nothing.
//!
//! A text that is kept in a table and translated later is marked with [`mark`],
//! so that the tests see it. Never use a translated text as an egui id, or to
//! compare or store a value.

use std::collections::HashMap;
use std::fmt::{Display, Write};
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::OnceLock;

/// An interface language.
pub struct Language {
    /// Value of the `language` setting, and the name of the file.
    pub code: &'static str,
    /// The language's own name, as shown in the preferences.
    pub name: &'static str,
    file: &'static str,
    plural: Plural,
}

/// Which counts take the singular form (the CLDR categories `one` and `other`).
#[derive(Clone, Copy)]
enum Plural {
    /// English, Spanish, German, Tamil: 1.
    One,
    /// French, Portuguese (Brazil), Hindi: 0 and 1.
    ZeroOne,
}

pub const LANGUAGES: [Language; 7] = [
    Language { code: "en", name: "English", file: "{}", plural: Plural::One },
    Language { code: "es", name: "Espa\u{f1}ol", file: include_str!("../lang/es.json"), plural: Plural::One },
    Language { code: "fr", name: "Fran\u{e7}ais", file: include_str!("../lang/fr.json"), plural: Plural::ZeroOne },
    Language { code: "de", name: "Deutsch", file: include_str!("../lang/de.json"), plural: Plural::One },
    Language { code: "pt-BR", name: "Portugu\u{ea}s (Brasil)", file: include_str!("../lang/pt-BR.json"), plural: Plural::ZeroOne },
    Language {
        code: "hi",
        name: "\u{939}\u{93f}\u{928}\u{94d}\u{926}\u{940}",
        file: include_str!("../lang/hi.json"),
        plural: Plural::ZeroOne,
    },
    Language { code: "ta", name: "\u{ba4}\u{bae}\u{bbf}\u{bb4}\u{bcd}", file: include_str!("../lang/ta.json"), plural: Plural::One },
];

/// Index into [`LANGUAGES`] of the language shown.
static CURRENT: AtomicU8 = AtomicU8::new(0);

/// The forms of one text; `one` is used for counted texts only.
#[derive(serde::Deserialize, Debug)]
#[serde(untagged)]
enum Entry {
    Text(String),
    Plural { one: String, other: String },
}

type Catalog = HashMap<String, Entry>;

fn catalog(index: usize) -> &'static Catalog {
    static LOADED: [OnceLock<Catalog>; LANGUAGES.len()] = [const { OnceLock::new() }; LANGUAGES.len()];
    LOADED[index].get_or_init(|| {
        serde_json::from_str(LANGUAGES[index].file).unwrap_or_else(|e| {
            tracing::warn!("cannot read the {} translation: {e}", LANGUAGES[index].code);
            Catalog::new()
        })
    })
}

/// Show the language of the `language` setting; empty = the system's.
pub fn set(setting: &str) {
    let code = if setting.is_empty() { system() } else { setting };
    let index = LANGUAGES.iter().position(|l| l.code == code).filter(|i| can_show(LANGUAGES[*i].code));
    CURRENT.store(index.unwrap_or(0) as u8, Ordering::Relaxed);
}

/// Whether this computer has a font for the language's script.
pub fn can_show(code: &str) -> bool {
    match code {
        "hi" => crate::theme::has_devanagari(),
        "ta" => crate::theme::has_tamil(),
        _ => true,
    }
}

fn current() -> usize {
    CURRENT.load(Ordering::Relaxed) as usize
}

fn find(index: usize, en: &str) -> Option<&'static str> {
    if index == 0 {
        return None;
    }
    match catalog(index).get(en)? {
        Entry::Text(t) => Some(t),
        Entry::Plural { other, .. } => Some(other),
    }
}

/// The text in the language shown.
pub fn tr(en: &'static str) -> &'static str {
    find(current(), en).unwrap_or(en)
}

/// Like [`tr`], for a text that reaches the interface from elsewhere (the
/// names of object kinds and the like); unknown texts come back unchanged.
pub fn tr_or(en: &str) -> &str {
    find(current(), en).unwrap_or(en)
}

/// Marks a text kept in a table, to be translated with [`tr`] where it is shown.
pub const fn mark(en: &'static str) -> &'static str {
    en
}

/// A noun used inside a sentence: lower case, except in German, which keeps
/// the capital.
pub fn lower(noun: &str) -> String {
    if LANGUAGES[current()].code == "de" {
        noun.to_string()
    } else {
        noun.to_lowercase()
    }
}

/// Put values into the `{name}` places of a text. Unknown names stay.
pub fn fill(text: &str, values: &[(&str, &dyn Display)]) -> String {
    let mut out = String::with_capacity(text.len() + 16);
    let mut rest = text;
    while let Some(open) = rest.find('{') {
        out.push_str(&rest[..open]);
        rest = &rest[open..];
        let value = rest.find('}').and_then(|end| values.iter().find(|v| v.0 == &rest[1..end]).map(|v| (v.1, end)));
        match value {
            Some((value, end)) => {
                let _ = write!(out, "{value}");
                rest = &rest[end + 1..];
            }
            None => {
                out.push('{');
                rest = &rest[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

/// The form of a counted text for `count`, in the language shown.
pub fn plural(one: &'static str, other: &'static str, count: u64) -> &'static str {
    form(current(), one, other, count)
}

fn form(index: usize, one: &'static str, other: &'static str, count: u64) -> &'static str {
    let singular = match LANGUAGES[index].plural {
        Plural::One => count == 1,
        Plural::ZeroOne => count <= 1,
    };
    let english = if count == 1 { one } else { other };
    if index == 0 {
        return english;
    }
    match catalog(index).get(other) {
        Some(Entry::Plural { one, .. }) if singular => one,
        Some(Entry::Plural { other, .. }) | Some(Entry::Text(other)) => other,
        None => english,
    }
}

/// A translated text with named values.
macro_rules! tr {
    ($text:literal $(, $name:ident = $value:expr)+ $(,)?) => {
        $crate::i18n::fill($crate::i18n::tr($text), &[$((stringify!($name), &$value as &dyn std::fmt::Display)),+])
    };
}

/// A translated text whose form depends on a count.
macro_rules! trn {
    ($one:literal, $other:literal, $count:expr $(, $name:ident = $value:expr)* $(,)?) => {
        $crate::i18n::fill(
            $crate::i18n::plural($one, $other, $count as u64),
            &[$((stringify!($name), &$value as &dyn std::fmt::Display)),*],
        )
    };
}

/// The language of the operating system as a code of [`LANGUAGES`].
fn system() -> &'static str {
    static SYSTEM: OnceLock<&str> = OnceLock::new();
    SYSTEM.get_or_init(|| system_locale().map_or("en", |l| code_for(&l)))
}

/// `de_AT.UTF-8`, `de-AT` and `de` are all German.
fn code_for(locale: &str) -> &'static str {
    let language = locale.split(['-', '_', '.', '@']).next().unwrap_or_default().to_ascii_lowercase();
    LANGUAGES.iter().find(|l| l.code.split('-').next() == Some(&language)).map_or("en", |l| l.code)
}

#[cfg(windows)]
fn system_locale() -> Option<String> {
    #[link(name = "kernel32")]
    extern "system" {
        fn GetUserDefaultUILanguage() -> u16;
        fn LCIDToLocaleName(locale: u32, name: *mut u16, length: i32, flags: u32) -> i32;
    }
    let mut name = [0u16; 85];
    // SAFETY: the buffer is as long as passed, LOCALE_NAME_MAX_LENGTH.
    let length = unsafe { LCIDToLocaleName(u32::from(GetUserDefaultUILanguage()), name.as_mut_ptr(), name.len() as i32, 0) };
    (length > 1).then(|| String::from_utf16_lossy(&name[..length as usize - 1]))
}

/// The first of the user's preferred languages. Programs started from the
/// Finder get no `LANG`.
#[cfg(target_os = "macos")]
fn system_locale() -> Option<String> {
    let out = std::process::Command::new("/usr/bin/defaults").args(["read", "-g", "AppleLanguages"]).output().ok()?;
    let text = String::from_utf8(out.stdout).ok()?;
    let first = text.lines().map(|l| l.trim().trim_matches(['(', ')', ',', '"'])).find(|l| !l.is_empty());
    first.map(str::to_string)
}

#[cfg(not(any(windows, target_os = "macos")))]
fn system_locale() -> Option<String> {
    let var = |name| std::env::var(name).ok().filter(|v| !v.is_empty());
    let locale = var("LC_ALL").or_else(|| var("LC_MESSAGES")).or_else(|| var("LANG"))?;
    // `LANGUAGE` overrides them, except in the C locale.
    match var("LANGUAGE") {
        Some(list) if locale != "C" && locale != "POSIX" => list.split(':').find(|l| !l.is_empty()).map(str::to_string),
        _ => Some(locale),
    }
}

#[cfg(test)]
#[path = "i18n_tests.rs"]
mod tests;
