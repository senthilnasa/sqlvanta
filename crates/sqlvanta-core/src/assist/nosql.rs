//! MongoDB and Redis / Valkey for the assistant: what is read from them for a
//! request, and whether the code of an answer is something their tab can run.
//!
//! What is described holds names only. Field names are read from a small
//! sample of documents, and key names are turned into patterns, since both can
//! themselves hold personal data.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use mongodb::bson::{doc, Bson, Document};

use super::context::TableInfo;
use super::{render_samples, Language, Schema};
use crate::engine::Session;
use crate::kv::keys::KeyType;
use crate::kv::{commands, RedisSession};
use crate::mongo::data::{self, index_name};
use crate::mongo::shell::{self, Action};
use crate::mongo::MongoSession;

/// Documents looked at to learn the fields of a collection.
const SAMPLED_DOCUMENTS: i64 = 20;
/// Collections whose fields and indexes are read.
const READ_COLLECTIONS: usize = 60;
/// Time the server may take for one sample.
const SAMPLE_MS: i64 = 2000;
/// Fields noted of one collection, and how deep.
const MAX_FIELDS: usize = 2000;
const MAX_DEPTH: usize = 8;
/// Time after which the rest of the collections go by name only.
const READ_FOR: Duration = Duration::from_secs(10);
/// Keys looked at to find the patterns, and `SCAN` calls made for that.
const SCANNED_KEYS: usize = 5000;
const SCAN_ROUNDS: usize = 40;
const MAX_PATTERNS: usize = 200;
/// Keys and elements of each shown as samples.
const SAMPLE_KEYS: usize = 3;
const SAMPLE_ELEMENTS: usize = 3;

// ---- MongoDB ----

/// Whether a field name looks like a value: an address, a number, an id.
fn looks_like_data(name: &str) -> bool {
    let digits = name.chars().filter(char::is_ascii_digit).count();
    let mut run = 0;
    let long_number = name.chars().any(|c| {
        run = if c.is_ascii_digit() { run + 1 } else { 0 };
        run >= 5
    });
    let hex = name.len() >= 16 && digits > 0 && name.chars().all(|c| c.is_ascii_hexdigit() || c == '-');
    name.contains('@') || long_number || hex || digits * 2 > name.len() || name.len() > 64
}

/// A field's path: names from the top, `None` for the elements of an array.
type Path = Vec<Option<String>>;

#[derive(Default)]
struct Found {
    documents: u64,
    /// The document counted last.
    last: u64,
    types: Vec<&'static str>,
}

/// Note the fields of `value` under `path`, in the order first seen.
fn walk(value: &Bson, path: &mut Path, document: u64, order: &mut Vec<Path>, found: &mut HashMap<Path, Found>) {
    if !path.is_empty() {
        if !found.contains_key(path) {
            // Names used as data would make thousands of fields.
            if order.len() >= MAX_FIELDS {
                return;
            }
            order.push(path.clone());
        }
        let f = found.entry(path.clone()).or_default();
        if f.last != document {
            f.last = document;
            f.documents += 1;
        }
        let kind = data::type_name(value);
        if !f.types.contains(&kind) {
            f.types.push(kind);
        }
    }
    if path.len() >= MAX_DEPTH {
        return;
    }
    match value {
        Bson::Document(d) => {
            for (name, v) in d {
                path.push(Some(name.clone()));
                walk(v, path, document, order, found);
                path.pop();
            }
        }
        Bson::Array(a) => {
            for v in a.iter().take(100) {
                path.push(None);
                walk(v, path, document, order, found);
                path.pop();
            }
        }
        _ => {}
    }
}

/// The fields of sampled documents as `(path, types, is the id)`, without
/// values. A name that looks like data, or that one object holds and the
/// others do not, is written `*`.
fn fields(documents: &[Document]) -> Vec<(String, String, bool)> {
    let (mut order, mut found) = (Vec::new(), HashMap::new());
    for (n, d) in documents.iter().enumerate() {
        walk(&Bson::Document(d.clone()), &mut Vec::new(), n as u64 + 1, &mut order, &mut found);
    }
    let sampled = documents.len() as u64;
    let mut children: HashMap<&[Option<String>], usize> = HashMap::new();
    for path in &order {
        *children.entry(&path[..path.len() - 1]).or_default() += 1;
    }
    let shown = |path: &Path| {
        let mut out = String::new();
        for i in 0..path.len() {
            let Some(name) = &path[i] else {
                out.push_str("[]");
                continue;
            };
            let parent = &path[..i];
            let held = found.get(&path[..=i]).map_or(0, |f| f.documents);
            let holders = found.get(parent).map_or(sampled, |f| f.documents);
            let many = children.get(parent).is_some_and(|n| *n > 20);
            let data = looks_like_data(name) || (many && held * 2 < holders) || (i > 0 && holders >= 3 && held == 1);
            if i > 0 {
                out.push('.');
            }
            out.push_str(if data { "*" } else { name });
        }
        out
    };
    let mut out: Vec<(String, Vec<&str>, u64)> = Vec::new();
    let mut at: HashMap<String, usize> = HashMap::new();
    for path in &order {
        let name = shown(path);
        let i = *at.entry(name.clone()).or_insert_with(|| {
            out.push((name, Vec::new(), 0));
            out.len() - 1
        });
        let f = &found[path];
        for kind in &f.types {
            if !out[i].1.contains(kind) {
                out[i].1.push(kind);
            }
        }
        out[i].2 = out[i].2.max(f.documents);
    }
    out.into_iter()
        .map(|(path, types, held)| {
            // Elements of arrays are not "missing" when an array is empty.
            let optional = held < sampled && !path.contains("[]") && !path.contains('*');
            let types = format!("{}{}", types.join("|"), if optional { "?" } else { "" });
            let id = path == "_id";
            (path, types, id)
        })
        .collect()
}

fn index_text(index: &Document) -> Option<String> {
    let key = index.get_document("key").ok()?;
    let name = index.get_str("name").map_or_else(|_| index_name(key), str::to_string);
    if name == "_id_" {
        return None;
    }
    let keys: Vec<String> = key
        .iter()
        .map(|(field, kind)| match kind {
            Bson::Int32(1) | Bson::Int64(1) => field.clone(),
            Bson::Double(d) if *d == 1.0 => field.clone(),
            other => format!("{field}: {other}"),
        })
        .collect();
    let unique = if index.get_bool("unique") == Ok(true) { "unique " } else { "" };
    Some(format!("{unique}index {name} ({})", keys.join(", ")))
}

/// A collection as it is described, from a sample of its documents.
pub fn describe_collection(name: &str, is_view: bool, documents: &[Document], indexes: &[Document]) -> TableInfo {
    TableInfo {
        name: name.to_string(),
        is_view,
        columns: fields(documents),
        indexes: Some(indexes.iter().filter_map(index_text).collect()),
        ..Default::default()
    }
}

fn mongo(session: &Session) -> Result<&MongoSession, String> {
    session.as_mongo().ok_or_else(|| "Not a MongoDB connection".to_string())
}

async fn documents(m: &MongoSession, db: &str, command: Document, limit: usize) -> Vec<Document> {
    let wait = Duration::from_millis(SAMPLE_MS as u64 + 1000);
    match tokio::time::timeout(wait, m.run(db, command, true, limit, "")).await {
        Ok(Ok(reply)) => reply.documents,
        _ => Vec::new(),
    }
}

/// The collections of a database with their field names, types and indexes.
/// Views are not sampled, as that runs their pipeline.
pub async fn read_collections(session: Arc<Session>, db: String) -> Result<Arc<Schema>, String> {
    let m = mongo(&session)?;
    let list = m.collections(&db).await.map_err(|e| e.to_string())?;
    let started = Instant::now();
    let mut tables = Vec::with_capacity(list.len());
    for (n, c) in list.iter().enumerate() {
        let (mut found, mut indexes) = (Vec::new(), Vec::new());
        if !c.is_view() && n < READ_COLLECTIONS && started.elapsed() < READ_FOR {
            let sample = doc! { "aggregate": &c.name, "pipeline": [ { "$sample": { "size": SAMPLED_DOCUMENTS } } ], "cursor": {},
            "maxTimeMS": SAMPLE_MS };
            found = documents(m, &db, sample, SAMPLED_DOCUMENTS as usize).await;
            indexes = m.indexes(&db, &c.name).await.unwrap_or_default();
        }
        tables.push(describe_collection(&c.name, c.is_view(), &found, &indexes));
    }
    Ok(Arc::new(Schema { tables }))
}

/// A few documents of each collection, by collection. Call only when the user
/// allows sample rows.
pub async fn read_mongo_samples(session: Arc<Session>, db: String, names: Vec<String>) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = names.into_iter().map(|n| (n, String::new())).collect();
    let Ok(m) = mongo(&session) else { return out };
    for (name, text) in &mut out {
        let find = doc! { "find": name.as_str(), "limit": SAMPLE_KEYS as i64, "singleBatch": true, "maxTimeMS": SAMPLE_MS };
        let found = documents(m, &db, find, SAMPLE_KEYS).await;
        if !found.is_empty() {
            *text = render_samples(name, &data::table(&found));
        }
    }
    out
}

/// The statement to ask the server to explain: one that only reads.
pub fn mongo_explainable(text: &str) -> Option<String> {
    let parts = shell::split(text);
    let [one] = parts.as_slice() else { return None };
    let one = &text[one.clone()];
    match shell::parse(one).ok()?.action {
        Action::Run { command, .. } => {
            let name = command.keys().next()?;
            let read = matches!(name.as_str(), "find" | "aggregate" | "count" | "distinct") && !shell::is_write(&command);
            read.then(|| one.to_string())
        }
        _ => None,
    }
}

fn plan_lines(step: &data::PlanStep, depth: usize, out: &mut String) {
    let details: Vec<String> = step.details.iter().map(|(k, v)| format!("{k}: {v}")).collect();
    let details = details.join(", ");
    let warning = step.warning.as_deref().map(|w| format!("  [{w}]")).unwrap_or_default();
    out.push_str(&format!("{}{} {details}{warning}\n", "  ".repeat(depth), step.title));
    for child in &step.children {
        plan_lines(child, depth + 1, out);
    }
}

/// The plan of a statement that passed [`mongo_explainable`]. The server
/// chooses it without running the statement.
pub async fn read_mongo_plan(session: Arc<Session>, db: String, statement: String) -> Result<String, String> {
    let m = mongo(&session)?;
    let s = shell::parse(&statement).map_err(|e| e.to_string())?;
    let Action::Run { command, .. } = s.action else { return Err("Only queries can be explained".into()) };
    let db = s.database.unwrap_or(db);
    let explained = m.explain(&db, command, "queryPlanner").await.map_err(|e| e.to_string())?;
    let mut out = String::new();
    plan_lines(&data::plan(&explained), 0, &mut out);
    Ok(out)
}

// ---- Redis ----

/// Words that name a kind of thing, not a particular one: the only parts after
/// the first that are kept in a key pattern.
const WORDS: &str = "account active api app attempts auth blacklist block bucket cache cart catalog channel chat comments config \
    conversation count counter counters daily data date day default details device email event events failed favorites feature \
    feed flag followers following friends geo global group groups history hits hourly id ids image inbox index info inventory \
    item items job jobs key keys lang last latest leaderboard likes limit limits list lock locks log login logs map mail member \
    members message messages meta metadata metrics month monthly name new notification notifications online order orders org \
    page payment pending permissions phone post posts preferences price prices processed product products profile project queue \
    rank rate ratelimit recent refresh report request requests reset result results role roles room rooms schedule score scores \
    search seen session sessions set settings state stats status stock stream subscription tag tags task tasks team tenant \
    temp tmp token tokens topic total type unread update updated url user users verify version views visits week weekly \
    whitelist worker workers year";

fn common(word: &str) -> bool {
    let word = word.to_ascii_lowercase();
    WORDS.split_whitespace().any(|w| w == word)
}

/// Letters, `_` and `-` only, and short: how a namespace is written.
fn plain_word(part: &str) -> bool {
    (1..=32).contains(&part.len()) && part.chars().all(|c| c.is_ascii_alphabetic() || c == '_' || c == '-')
}

const SEPARATORS: [char; 3] = [':', '/', '|'];

/// A part of a key name as it may be shown: `kept` words as they are,
/// `user_17` as `user_*`, anything else as `*`.
fn part(part: &str, kept: bool) -> String {
    if part.is_empty() || kept || common(part) {
        return part.to_string();
    }
    match part.find(['_', '-', '.']) {
        Some(i) if common(&part[..i]) => format!("{}*", &part[..=i]),
        _ => "*".to_string(),
    }
}

fn pattern(key: &str, namespaces: &HashSet<&str>) -> String {
    let mut out = String::new();
    let mut first = true;
    for piece in key.split_inclusive(SEPARATORS) {
        let name = piece.trim_end_matches(SEPARATORS);
        // The first part of a name with more parts is its namespace.
        let namespace = first && name.len() < piece.len() && namespaces.contains(name);
        out.push_str(&part(name, namespace));
        out.push_str(&piece[name.len()..]);
        first = false;
    }
    out
}

/// Group keys into patterns that hold no name of a particular thing, with
/// their types and counts. The most frequent come first.
///
/// Kept are common words such as `user` or `session`, and a first part that
/// is a plain word shared by several keys (unless there are so many of those
/// that they are more likely data). Every other part becomes `*`.
pub fn key_patterns(keys: &[(Vec<u8>, KeyType)]) -> Vec<TableInfo> {
    let mut firsts: HashMap<&str, usize> = HashMap::new();
    for (key, _) in keys {
        if let Some((first, _)) = std::str::from_utf8(key).ok().and_then(|k| k.split_once(SEPARATORS)) {
            if plain_word(first) {
                *firsts.entry(first).or_default() += 1;
            }
        }
    }
    let shared: HashSet<&str> = firsts.iter().filter(|f| *f.1 >= 3).map(|f| *f.0).collect();
    let namespaces = if shared.len() > 40 { HashSet::new() } else { shared };
    #[derive(Default)]
    struct Group {
        keys: usize,
        types: BTreeMap<&'static str, usize>,
        examples: Vec<Vec<u8>>,
    }
    let mut groups: BTreeMap<String, Group> = BTreeMap::new();
    for (key, kind) in keys {
        // A binary name is all data.
        let name = std::str::from_utf8(key).map_or_else(|_| "*".to_string(), |k| pattern(k, &namespaces));
        let g = groups.entry(name).or_default();
        g.keys += 1;
        *g.types.entry(kind.name()).or_default() += 1;
        if g.examples.len() < SAMPLE_KEYS {
            g.examples.push(key.clone());
        }
    }
    let mut out: Vec<(String, Group)> = groups.into_iter().collect();
    out.sort_by_key(|g| std::cmp::Reverse(g.1.keys));
    out.truncate(MAX_PATTERNS);
    out.into_iter()
        .map(|(name, g)| {
            let types: Vec<String> = g.types.iter().map(|(t, n)| format!("{t} × {n}")).collect();
            TableInfo { name, comment: types.join(", "), indexes: Some(Vec::new()), examples: g.examples, ..Default::default() }
        })
        .collect()
}

fn redis_of(session: &Session) -> Result<&RedisSession, String> {
    session.as_redis().ok_or_else(|| "Not a Redis connection".to_string())
}

/// The key patterns of a database, from a bounded `SCAN`.
pub async fn read_keys(session: Arc<Session>, db: String) -> Result<Arc<Schema>, String> {
    let r = redis_of(&session)?;
    let db: u32 = db.parse().map_err(|_| "Not a database number".to_string())?;
    let e = |e: crate::Error| e.to_string();
    let started = Instant::now();
    let (mut cursor, mut found, mut seen) = (0u64, Vec::new(), HashSet::new());
    for _ in 0..SCAN_ROUNDS {
        let (next, keys): (u64, Vec<Vec<u8>>) = r.query(db, redis::cmd("SCAN").arg(cursor).arg("COUNT").arg(500)).await.map_err(e)?;
        found.extend(keys.into_iter().filter(|k| seen.insert(k.clone())));
        cursor = next;
        if cursor == 0 || found.len() >= SCANNED_KEYS || started.elapsed() >= READ_FOR {
            break;
        }
    }
    found.truncate(SCANNED_KEYS);
    let mut keys = Vec::with_capacity(found.len());
    for chunk in found.chunks(500) {
        let mut pipe = redis::pipe();
        for k in chunk {
            pipe.cmd("TYPE").arg(k.as_slice());
        }
        let types: Vec<String> = r.pipeline(db, &pipe).await.map_err(e)?;
        // "none": gone since the scan.
        keys.extend(chunk.iter().zip(types).filter(|t| t.1 != "none").map(|(k, t)| (k.clone(), KeyType::parse(&t))));
    }
    Ok(Arc::new(Schema { tables: key_patterns(&keys) }))
}

/// One key and the start of its value as a line.
async fn sample_line(r: &RedisSession, db: u32, key: &[u8]) -> Option<String> {
    let kind: String = r.query(db, redis::cmd("TYPE").arg(key)).await.ok()?;
    let command = |name: &str, rest: &[&str]| {
        let mut c = redis::cmd(name);
        c.arg(key);
        for a in rest {
            c.arg(*a);
        }
        c
    };
    let value = match KeyType::parse(&kind) {
        KeyType::String => command("GETRANGE", &["0", "199"]),
        KeyType::Hash => command("HSCAN", &["0", "COUNT", "3"]),
        KeyType::List => command("LRANGE", &["0", "2"]),
        KeyType::Set => command("SSCAN", &["0", "COUNT", "3"]),
        KeyType::ZSet => command("ZRANGE", &["0", "2", "WITHSCORES"]),
        KeyType::Stream => command("XRANGE", &["-", "+", "COUNT", "1"]),
        KeyType::Other => return None,
    };
    let value: redis::Value = r.query(db, &value).await.ok()?;
    let mut parts = Vec::new();
    flatten(&value, &mut parts);
    // A scan also returns its cursor, and may return more than asked for.
    if matches!(KeyType::parse(&kind), KeyType::Hash | KeyType::Set) && !parts.is_empty() {
        parts.remove(0);
    }
    parts.truncate(SAMPLE_ELEMENTS * 2);
    Some(format!("{} ({kind}): {}", short(key), parts.join(" | ")))
}

fn short(bytes: &[u8]) -> String {
    let text = commands::escaped(&bytes[..bytes.len().min(60)]);
    if bytes.len() > 60 {
        format!("{text}…")
    } else {
        text
    }
}

fn flatten(value: &redis::Value, out: &mut Vec<String>) {
    use redis::Value;
    if out.len() > 2 * SAMPLE_ELEMENTS {
        return;
    }
    match value {
        Value::BulkString(b) => out.push(short(b)),
        Value::SimpleString(s) => out.push(short(s.as_bytes())),
        Value::Int(n) => out.push(n.to_string()),
        Value::Double(f) => out.push(f.to_string()),
        Value::Array(a) | Value::Set(a) => a.iter().for_each(|v| flatten(v, out)),
        Value::Map(m) => m.iter().for_each(|(k, v)| {
            flatten(k, out);
            flatten(v, out);
        }),
        _ => {}
    }
}

/// The names and first elements of a few keys of each pattern. Call only when
/// the user allows sample rows.
pub async fn read_key_samples(session: Arc<Session>, db: String, patterns: Vec<(String, Vec<Vec<u8>>)>) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = patterns.iter().map(|p| (p.0.clone(), String::new())).collect();
    let (Ok(r), Ok(db)) = (redis_of(&session), db.parse::<u32>()) else { return out };
    for ((name, keys), (_, text)) in patterns.iter().zip(&mut out) {
        for key in keys.iter().take(SAMPLE_KEYS) {
            if let Some(line) = sample_line(r, db, key).await {
                if text.is_empty() {
                    *text = format!("sample keys of {name}:\n");
                }
                text.push_str(&line);
                text.push('\n');
            }
        }
    }
    out
}

// ---- Answers ----

/// The code of an answer as it goes into the editor: without the prompts and
/// comment lines the Redis console would take for commands.
pub fn tidy(language: Language, code: &str) -> String {
    if language != Language::Redis {
        return code.to_string();
    }
    let line = |l: &str| {
        let l = l.trim();
        // `127.0.0.1:6379[2]> get a`
        let l = match l.split_once("> ") {
            Some((prompt, rest)) if prompt == "redis" || prompt.contains(":6379") || prompt.starts_with("127.0.0.1") => rest,
            _ => l,
        };
        (!l.is_empty() && !l.starts_with('#') && !l.starts_with("//")).then(|| l.to_string())
    };
    code.lines().filter_map(line).collect::<Vec<_>>().join("\n")
}

/// Whether the tab can read `code`, with the parser it runs it with.
pub fn runnable(language: Language, code: &str) -> Result<(), String> {
    match language {
        Language::Sql => Ok(()),
        Language::Mongo => {
            for r in shell::split(code) {
                let line = code[..r.start].matches('\n').count() + 1;
                shell::parse(&code[r]).map_err(|e| format!("Line {line}: {e}"))?;
            }
            Ok(())
        }
        Language::Redis => {
            for (n, line) in tidy(language, code).lines().enumerate() {
                let problem = match commands::split(line) {
                    Err(e) => Some(e.to_string()),
                    Ok(args) => commands::unsupported(&args).map(str::to_string),
                };
                if let Some(p) = problem {
                    return Err(format!("Line {}: {p}", n + 1));
                }
            }
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fields_have_names_and_types_but_no_values() {
        let docs: Vec<Document> = (0..4)
            .map(|i| {
                let mut prefs = doc! { "theme": "dark-secret-value" };
                prefs.insert(format!("person{i}"), 1);
                let mut d = doc! { "_id": i, "email": "ann@example.org", "prefs": prefs, "tags": ["x"],
                "by_email": { "bob@example.org": 1 }, "2024-01-01": 5 };
                if i == 0 {
                    d.insert("rare", 1.5);
                }
                d
            })
            .collect();
        let t = describe_collection("people", false, &docs, &[doc! { "name": "_id_", "key": { "_id": 1 } }]);
        let got: Vec<String> = t.columns.iter().map(|c| format!("{} {}", c.0, c.1)).collect();
        assert_eq!(
            got,
            [
                "_id int",
                "email string",
                "prefs object",
                "prefs.theme string",
                "prefs.* int",
                "tags array",
                "tags[] string",
                "by_email object",
                "by_email.* int",
                "* int",
                "rare double?"
            ]
        );
        assert!(t.columns[0].2 && t.indexes == Some(Vec::new()));
        let index = doc! { "name": "email_1_at_-1", "key": { "email": 1, "at": -1 }, "unique": true };
        assert_eq!(index_text(&index).unwrap(), "unique index email_1_at_-1 (email, at: -1)");
    }

    #[test]
    fn key_patterns_hold_no_particular_names() {
        let key = |k: &str| (k.as_bytes().to_vec(), KeyType::Hash);
        let keys: Vec<(Vec<u8>, KeyType)> = [
            "user:123",
            "user:456",
            "user:alice@example.org",
            "shop:alice:cart",
            "shop:bob:cart",
            "shop:carol:profile",
            "session_9f8e7d",
            "leaderboard",
            "Alice Smith",
            "zed:secret-thing",
            "queue/jobs/42",
        ]
        .into_iter()
        .map(key)
        .chain([(vec![0xff, 0], KeyType::String)])
        .collect();
        let got = key_patterns(&keys);
        let names: Vec<&str> = got.iter().map(|t| t.name.as_str()).collect();
        for want in ["user:*", "shop:*:cart", "shop:*:profile", "session_*", "leaderboard", "*", "*:*", "queue/jobs/*"] {
            assert!(names.contains(&want), "{want} of {names:?}");
        }
        assert_eq!((got[0].name.as_str(), got[0].comment.as_str()), ("user:*", "hash × 3"));
        for secret in ["123", "alice", "Alice", "bob", "carol", "9f8e", "zed", "secret"] {
            assert!(!names.iter().any(|n| n.contains(secret)), "{secret} in {names:?}");
        }
        assert_eq!(got[0].examples.len(), 3);
        // Many different first parts are data, not namespaces.
        let many: Vec<(Vec<u8>, KeyType)> = (0..60u8)
            .flat_map(|i| {
                let name = format!("{}{}", (b'a' + i / 26) as char, (b'a' + i % 26) as char);
                (0..3).map(move |n| key(&format!("{name}:{n}")))
            })
            .collect();
        assert_eq!(key_patterns(&many).iter().map(|t| t.name.as_str()).collect::<Vec<_>>(), ["*:*"]);
    }

    #[test]
    fn answers_are_checked_with_the_tabs_own_parsers() {
        use Language::{Mongo, Redis};
        assert_eq!(runnable(Mongo, "// newest\ndb.orders.find().sort({at: -1}).limit(10)\ndb.orders.countDocuments()"), Ok(()));
        for bad in ["const x = 1", "db.a.find({at: {$gt: new Date(Date.now() - 1)}})", "db.a.find().forEach(printjson)"] {
            assert!(runnable(Mongo, bad).is_err(), "{bad}");
        }
        let code = "# count them\n127.0.0.1:6379> scan 0 match user:* count 100\n\nhgetall \"user:1\"";
        assert_eq!(tidy(Redis, code), "scan 0 match user:* count 100\nhgetall \"user:1\"");
        assert_eq!(runnable(Redis, code), Ok(()));
        assert!(runnable(Redis, "subscribe a").unwrap_err().starts_with("Line 1:"));
        assert!(runnable(Redis, "set a \"b").is_err());
    }

    #[test]
    fn only_reading_statements_are_explained() {
        assert!(mongo_explainable("db.a.find({x: 1});").is_some() && mongo_explainable("db.a.aggregate([])").is_some());
        for no in ["db.a.deleteMany({})", "db.a.aggregate([{$out: 'b'}])", "db.a.find() ; db.b.find()", "show dbs", ""] {
            assert!(mongo_explainable(no).is_none(), "{no}");
        }
    }
}
