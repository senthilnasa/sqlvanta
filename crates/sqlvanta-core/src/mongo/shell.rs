//! The query language of the editor: the common calls of mongosh, read
//! without a JavaScript engine, and turned into server commands.
//!
//! Supported: `db.<name>.` (also `db["name"]` and `db.getCollection("name")`)
//! `find`, `findOne`, `aggregate`, `countDocuments`, `estimatedDocumentCount`,
//! `distinct`, `insertOne`, `insertMany`, `updateOne`, `updateMany`,
//! `replaceOne`, `deleteOne`, `deleteMany`, `findOneAndUpdate`,
//! `findOneAndReplace`, `findOneAndDelete`, `createIndex`, `dropIndex`,
//! `getIndexes`, `drop`, `stats`; the cursor calls `sort`, `skip`, `limit`,
//! `project`, `hint`, `collation`, `batchSize`, `maxTimeMS`, `allowDiskUse`,
//! `count`, `explain`, `toArray`, `pretty`; `db.runCommand`,
//! `db.adminCommand`, `db.getCollectionNames`, `db.createCollection`,
//! `db.createView`, `db.dropDatabase`, `db.stats`, `db.serverStatus`,
//! `db.currentOp`, `db.killOp`, `db.version`; `show dbs`, `show collections`,
//! `use <name>`; and a bare document, run as a command.
//!
//! Not supported: variables, functions, loops and other JavaScript.

use std::ops::Range;

use mongodb::bson::{doc, Bson, Document};

use super::json::Reader;
use crate::{Error, Result};

/// Every method name, for completion.
pub const METHODS: [&str; 34] = [
    "aggregate",
    "countDocuments",
    "createIndex",
    "deleteMany",
    "deleteOne",
    "distinct",
    "drop",
    "dropIndex",
    "estimatedDocumentCount",
    "explain",
    "find",
    "findOne",
    "findOneAndDelete",
    "findOneAndReplace",
    "findOneAndUpdate",
    "getIndexes",
    "insertMany",
    "insertOne",
    "replaceOne",
    "stats",
    "updateMany",
    "updateOne",
    "sort",
    "skip",
    "limit",
    "project",
    "hint",
    "collation",
    "batchSize",
    "maxTimeMS",
    "allowDiskUse",
    "count",
    "toArray",
    "pretty",
];
pub const DB_METHODS: [&str; 11] = [
    "adminCommand",
    "createCollection",
    "createView",
    "currentOp",
    "dropDatabase",
    "getCollectionNames",
    "killOp",
    "runCommand",
    "serverStatus",
    "stats",
    "version",
];

/// What to do with a parsed statement.
#[derive(Debug, Clone, PartialEq)]
pub struct Statement {
    /// `None`: the database of the tab.
    pub database: Option<String>,
    pub action: Action,
    /// Set by `explain()`: the verbosity.
    pub explain: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Action {
    /// A command; `cursor` when the reply is a cursor over documents.
    Run {
        command: Document,
        cursor: bool,
    },
    /// Switch the database of the tab.
    Use(String),
    Databases,
}

/// Commands that change nothing.
const READS: [&str; 24] = [
    "aggregate",
    "find",
    "count",
    "distinct",
    "listCollections",
    "listIndexes",
    "listDatabases",
    "dbStats",
    "collStats",
    "serverStatus",
    "ping",
    "hello",
    "isMaster",
    "ismaster",
    "buildInfo",
    "usersInfo",
    "rolesInfo",
    "currentOp",
    "getParameter",
    "hostInfo",
    "connectionStatus",
    "getCmdLineOpts",
    "connPoolStats",
    "top",
];

fn name_of(command: &Document) -> &str {
    command.keys().next().map_or("", String::as_str)
}

/// Whether a pipeline writes its result somewhere.
fn writes_out(command: &Document) -> bool {
    let stage = |s: &Bson| s.as_document().is_some_and(|d| d.contains_key("$out") || d.contains_key("$merge"));
    command.get_array("pipeline").is_ok_and(|p| p.iter().any(stage))
}

/// Whether a command changes data, structure or the server.
pub fn is_write(command: &Document) -> bool {
    let name = name_of(command);
    if name == "explain" {
        return command.get_document("explain").map_or(true, |inner| {
            // Explaining a write with execution statistics runs nothing, but
            // is refused on read-only connections like the write itself.
            is_write(inner)
        });
    }
    !READS.contains(&name) || writes_out(command)
}

/// A question to ask before running, for commands that remove a lot.
pub fn danger(command: &Document) -> Option<String> {
    let name = name_of(command);
    let target = command.get_str(name).unwrap_or("");
    let everything = |list: &str, filter: &str, many: &str| {
        command.get_array(list).is_ok_and(|a| {
            a.iter().filter_map(Bson::as_document).any(|op| {
                op.get_document(filter).is_ok_and(Document::is_empty) && op.get_bool(many).map_or_else(|_| op.get_i32(many) == Ok(0), |b| b)
            })
        })
    };
    Some(match name {
        "drop" => format!("Drop the collection “{target}” and all of its documents?"),
        "dropDatabase" => "Drop the whole database and everything in it?".into(),
        "dropIndexes" => format!("Drop an index of “{target}”?"),
        "dropUser" => format!("Drop the user “{target}”?"),
        "dropRole" => format!("Drop the role “{target}”?"),
        "dropAllUsersFromDatabase" | "dropAllRolesFromDatabase" => format!("Run {name}?"),
        "shutdown" => "Shut the server down?".into(),
        "delete" if everything("deletes", "q", "limit") => format!("Delete every document of “{target}”?"),
        "update" if everything("updates", "q", "multi") => format!("Update every document of “{target}”?"),
        "renameCollection" if command.get_bool("dropTarget") == Ok(true) => "Rename and drop the target collection?".into(),
        "aggregate" if writes_out(command) => "This pipeline writes into a collection and may replace it. Run it?".into(),
        _ => return None,
    })
}

/// Byte ranges of the statements of a script: separated by `;`, or by a new
/// line that starts another statement.
pub fn split(text: &str) -> Vec<Range<usize>> {
    let b = text.as_bytes();
    let (mut out, mut depth, mut start, mut i) = (Vec::new(), 0i32, 0, 0);
    let starts_statement = |rest: &str| ["db.", "db[", "show ", "use "].iter().any(|p| rest.starts_with(p)) || rest.starts_with('{');
    let push = |out: &mut Vec<Range<usize>>, from: usize, to: usize| {
        let part = &text[from..to];
        if !Reader::new(part).finished() {
            let lead = part.len() - part.trim_start().len();
            out.push(from + lead..from + part.trim_end().len());
        }
    };
    while i < b.len() {
        match b[i] {
            b'"' | b'\'' => {
                let q = b[i];
                i += 1;
                while i < b.len() && b[i] != q && b[i] != b'\n' {
                    i += if b[i] == b'\\' { 2 } else { 1 };
                }
            }
            b'/' if b.get(i + 1) == Some(&b'/') => {
                while i < b.len() && b[i] != b'\n' {
                    i += 1;
                }
                continue;
            }
            b'/' if b.get(i + 1) == Some(&b'*') => {
                i += 2;
                while i + 1 < b.len() && !(b[i] == b'*' && b[i + 1] == b'/') {
                    i += 1;
                }
                i += 1;
            }
            // A regular expression literal: only where a value can start.
            b'/' if text[..i].trim_end().ends_with([':', '(', ',', '[']) => {
                i += 1;
                while i < b.len() && b[i] != b'/' && b[i] != b'\n' {
                    i += if b[i] == b'\\' { 2 } else { 1 };
                }
            }
            b'{' | b'[' | b'(' => depth += 1,
            b'}' | b']' | b')' => depth -= 1,
            b';' if depth <= 0 => {
                push(&mut out, start, i);
                start = i + 1;
            }
            b'\n' if depth <= 0 && starts_statement(text[i + 1..].trim_start()) && !Reader::new(&text[start..i]).finished() => {
                push(&mut out, start, i);
                start = i + 1;
            }
            _ => {}
        }
        i += 1;
    }
    push(&mut out, start.min(text.len()), text.len());
    out
}

/// The statement holding (or ending before) the byte position `at`.
pub fn statement_at(text: &str, at: usize) -> Option<Range<usize>> {
    let all = split(text);
    all.iter().rev().find(|r| r.start <= at).or(all.first()).cloned()
}

/// Read one statement.
pub fn parse(text: &str) -> Result<Statement> {
    let mut r = Reader::new(text);
    let run = |database: Option<&str>, command: Document, cursor: bool| {
        Ok(Statement { database: database.map(str::to_string), action: Action::Run { command, cursor }, explain: None })
    };
    if r.peek() == Some('{') {
        let command = super::json::parse_document(text.trim().trim_end_matches(';'))?;
        if command.is_empty() {
            return Err(Error::invalid("The command is empty"));
        }
        let cursor = matches!(name_of(&command), "find" | "aggregate" | "listCollections" | "listIndexes");
        return run(None, command, cursor);
    }
    let word = r.name().ok_or_else(|| Error::invalid("A statement starts with db., show, use or { (a command)"))?;
    let plain = |s: Statement, r: &mut Reader| {
        r.eat(';');
        if r.finished() {
            Ok(s)
        } else {
            Err(r.error("one statement at a time: unexpected text"))
        }
    };
    match word {
        "use" => {
            r.space();
            let name = r.text[r.pos..].split([';', '\n']).next().unwrap_or("").trim().to_string();
            if name.is_empty() || name.contains(char::is_whitespace) {
                return Err(Error::invalid("use <database>"));
            }
            return Ok(Statement { database: None, action: Action::Use(name), explain: None });
        }
        "show" => {
            let what = r.name().unwrap_or("");
            let s = match what {
                "dbs" | "databases" => Statement { database: None, action: Action::Databases, explain: None },
                "collections" | "tables" => return run(None, doc! { "listCollections": 1, "nameOnly": false }, true),
                "users" => return run(None, doc! { "usersInfo": 1 }, false),
                "roles" => return run(None, doc! { "rolesInfo": 1 }, false),
                _ => return Err(Error::invalid("show dbs, show collections, show users or show roles")),
            };
            return plain(s, &mut r);
        }
        "db" => {}
        other => return Err(Error::invalid(format!("'{other}' is not supported. Statements start with db., show, use or {{"))),
    }

    // The names up to the first call; dots belong to the collection name.
    let mut names: Vec<String> = Vec::new();
    loop {
        if r.eat('[') {
            names.push(r.string()?);
            r.expect(']')?;
        } else if r.eat('.') {
            names.push(r.name().ok_or_else(|| r.error("a name expected"))?.to_string());
        } else {
            return Err(r.error("'.' or '(' expected"));
        }
        if r.peek() == Some('(') {
            break;
        }
    }
    let method = names.pop().unwrap_or_default();
    let args = r.arguments()?;
    let collection = if names.is_empty() {
        match method.as_str() {
            "getCollection" => {
                let name = args.first().and_then(Bson::as_str).ok_or_else(|| Error::invalid("getCollection(\"name\")"))?;
                r.expect('.')?;
                Some(name.to_string())
            }
            _ => None,
        }
    } else {
        Some(names.join("."))
    };
    let Some(collection) = collection else {
        let s = database_call(&method, &args)?;
        return plain(s, &mut r);
    };
    let mut method = if method == "getCollection" { r.name().ok_or_else(|| r.error("a method expected"))?.to_string() } else { method };
    let mut args = if names.is_empty() && r.peek() == Some('(') { r.arguments()? } else { args };

    // db.coll.explain().find()
    let mut explain = None;
    if method == "explain" {
        explain = Some(verbosity(&args));
        r.expect('.')?;
        method = r.name().ok_or_else(|| r.error("a method expected"))?.to_string();
        args = r.arguments()?;
    }
    let (mut command, mut cursor) = collection_call(&collection, &method, &args)?;

    while r.eat('.') {
        let name = r.name().ok_or_else(|| r.error("a method expected"))?.to_string();
        let args = r.arguments()?;
        chain(&mut command, &mut cursor, &mut explain, &method, &name, &args)?;
    }
    plain(Statement { database: None, action: Action::Run { command, cursor }, explain }, &mut r)
}

fn verbosity(args: &[Bson]) -> String {
    match args.first() {
        Some(Bson::String(s)) => s.clone(),
        _ => "executionStats".into(),
    }
}

fn document(args: &[Bson], i: usize, what: &str) -> Result<Document> {
    match args.get(i) {
        None => Ok(Document::new()),
        Some(Bson::Document(d)) => Ok(d.clone()),
        Some(_) => Err(Error::invalid(format!("{what} takes a document in braces"))),
    }
}

fn required(args: &[Bson], i: usize, what: &str) -> Result<Bson> {
    args.get(i).cloned().ok_or_else(|| Error::invalid(format!("{what}: an argument is missing")))
}

fn database_call(method: &str, args: &[Bson]) -> Result<Statement> {
    let run = |database: Option<&str>, command: Document, cursor: bool| {
        Ok(Statement { database: database.map(str::to_string), action: Action::Run { command, cursor }, explain: None })
    };
    let command = |i| -> Result<Document> {
        match args.get(i) {
            Some(Bson::String(name)) => Ok(doc! { name: 1 }),
            _ => {
                let d = document(args, i, method)?;
                if d.is_empty() {
                    Err(Error::invalid(format!("{method} needs a command")))
                } else {
                    Ok(d)
                }
            }
        }
    };
    match method {
        "runCommand" | "adminCommand" => {
            let c = command(0)?;
            let cursor = matches!(name_of(&c), "find" | "aggregate" | "listCollections" | "listIndexes");
            run((method == "adminCommand").then_some("admin"), c, cursor)
        }
        "getCollectionNames" => run(None, doc! { "listCollections": 1, "nameOnly": true }, true),
        "createCollection" => {
            let mut c = doc! { "create": required(args, 0, method)? };
            c.extend(document(args, 1, method)?);
            run(None, c, false)
        }
        "createView" => {
            let (name, on, pipeline) = (required(args, 0, method)?, required(args, 1, method)?, required(args, 2, method)?);
            run(None, doc! { "create": name, "viewOn": on, "pipeline": pipeline }, false)
        }
        "dropDatabase" => run(None, doc! { "dropDatabase": 1 }, false),
        "stats" => run(None, doc! { "dbStats": 1 }, false),
        "serverStatus" => run(Some("admin"), doc! { "serverStatus": 1 }, false),
        "currentOp" => run(Some("admin"), doc! { "currentOp": 1 }, false),
        "killOp" => run(Some("admin"), doc! { "killOp": 1, "op": required(args, 0, method)? }, false),
        "version" => run(Some("admin"), doc! { "buildInfo": 1 }, false),
        other => Err(Error::invalid(format!("db.{other}() is not supported; use db.runCommand({{…}})"))),
    }
}

fn collection_call(coll: &str, method: &str, args: &[Bson]) -> Result<(Document, bool)> {
    let filter = |i| document(args, i, method);
    let options = |i| document(args, i, method);
    let cmd = |c: Document| Ok((c, false));
    let update = |multi: bool| -> Result<(Document, bool)> {
        let mut op = doc! { "q": filter(0)?, "u": required(args, 1, method)?, "multi": multi };
        op.extend(options(2)?);
        cmd(doc! { "update": coll, "updates": [op] })
    };
    let find_one_and = |remove: bool| -> Result<(Document, bool)> {
        let mut c = doc! { "findAndModify": coll, "query": filter(0)? };
        if remove {
            c.insert("remove", true);
        } else {
            c.insert("update", required(args, 1, method)?);
        }
        for (k, v) in options(if remove { 1 } else { 2 })? {
            match k.as_str() {
                "projection" => c.insert("fields", v),
                "returnNewDocument" => c.insert("new", v),
                "returnDocument" => c.insert("new", v.as_str() == Some("after")),
                _ => c.insert(k, v),
            };
        }
        cmd(c)
    };
    match method {
        "find" | "findOne" => {
            let mut c = doc! { "find": coll, "filter": filter(0)? };
            if args.len() > 1 {
                c.insert("projection", filter(1)?);
            }
            if method == "findOne" {
                c.insert("limit", 1_i64);
                c.insert("singleBatch", true);
            }
            c.extend(options(2)?);
            Ok((c, true))
        }
        "aggregate" => {
            let (pipeline, rest) = match args.first() {
                Some(Bson::Array(a)) => (a.clone(), document(args, 1, method)?),
                _ => (args.to_vec(), Document::new()),
            };
            let mut c = doc! { "aggregate": coll, "pipeline": pipeline, "cursor": {} };
            c.extend(rest);
            Ok((c, true))
        }
        "countDocuments" => {
            let c = doc! { "aggregate": coll, "cursor": {},
            "pipeline": [ { "$match": filter(0)? }, { "$group": { "_id": Bson::Null, "count": { "$sum": 1 } } },
                          { "$project": { "_id": 0 } } ] };
            Ok((c, true))
        }
        "estimatedDocumentCount" => cmd(doc! { "count": coll }),
        "distinct" => {
            let key = required(args, 0, method)?;
            cmd(doc! { "distinct": coll, "key": key, "query": filter(1)? })
        }
        "insertOne" => cmd(doc! { "insert": coll, "documents": [required(args, 0, method)?] }),
        "insertMany" => match required(args, 0, method)? {
            Bson::Array(docs) => cmd(doc! { "insert": coll, "documents": docs }),
            _ => Err(Error::invalid("insertMany takes a list of documents")),
        },
        "updateOne" | "replaceOne" => update(false),
        "updateMany" => update(true),
        "deleteOne" | "deleteMany" => {
            if args.is_empty() {
                return Err(Error::invalid(format!("{method} needs a filter; {{}} matches every document")));
            }
            let limit = if method == "deleteOne" { 1 } else { 0 };
            cmd(doc! { "delete": coll, "deletes": [ { "q": filter(0)?, "limit": limit } ] })
        }
        "findOneAndUpdate" | "findOneAndReplace" => find_one_and(false),
        "findOneAndDelete" => find_one_and(true),
        "createIndex" => {
            let key = document(args, 0, method)?;
            let mut index = doc! { "key": key.clone() };
            index.extend(options(1)?);
            if !index.contains_key("name") {
                index.insert("name", super::data::index_name(&key));
            }
            cmd(doc! { "createIndexes": coll, "indexes": [index] })
        }
        "dropIndex" => cmd(doc! { "dropIndexes": coll, "index": required(args, 0, method)? }),
        "getIndexes" => Ok((doc! { "listIndexes": coll }, true)),
        "drop" => cmd(doc! { "drop": coll }),
        "stats" => {
            let c = doc! { "aggregate": coll, "pipeline": [ { "$collStats": { "storageStats": {} } } ], "cursor": {} };
            Ok((c, true))
        }
        other => Err(Error::invalid(format!("{other}() is not supported; use db.runCommand({{…}})"))),
    }
}

/// A call after the first one, such as `.sort({a: 1})`.
fn chain(command: &mut Document, cursor: &mut bool, explain: &mut Option<String>, method: &str, name: &str, args: &[Bson]) -> Result<()> {
    let find = matches!(method, "find" | "findOne");
    let aggregate = method == "aggregate";
    let only_find = || if find { Ok(()) } else { Err(Error::invalid(format!(".{name}() applies to find()"))) };
    let number = || {
        let n = args.first().and_then(|a| a.as_i64().or_else(|| a.as_i32().map(i64::from)));
        n.ok_or_else(|| Error::invalid(format!(".{name}() takes a whole number")))
    };
    match name {
        "sort" | "project" | "projection" => {
            only_find()?;
            let key = if name == "sort" { "sort" } else { "projection" };
            command.insert(key, document(args, 0, name)?);
        }
        "skip" | "limit" => {
            only_find()?;
            let n = number()?;
            // As mongosh: a negative limit is one batch of that size.
            if n < 0 {
                command.insert("singleBatch", true);
            }
            command.insert(name, n.saturating_abs());
        }
        "batchSize" if find => {
            command.insert("batchSize", number()?);
        }
        "maxTimeMS" => {
            command.insert("maxTimeMS", number()?);
        }
        "hint" | "collation" => {
            command.insert(name, required(args, 0, name)?);
        }
        "allowDiskUse" => {
            command.insert("allowDiskUse", args.first().and_then(Bson::as_bool).unwrap_or(true));
        }
        "count" => {
            only_find()?;
            let filter = command.get_document("filter").cloned().unwrap_or_default();
            let coll = command.get_str("find").unwrap_or("").to_string();
            *command = doc! { "count": coll, "query": filter };
            *cursor = false;
        }
        "explain" => *explain = Some(verbosity(args)),
        "toArray" | "pretty" if find || aggregate => {}
        other => return Err(Error::invalid(format!(".{other}() is not supported here"))),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn command(text: &str) -> Document {
        match parse(text).unwrap().action {
            Action::Run { command, .. } => command,
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn finds_and_cursor_calls() {
        let c = command("db.my.coll-less.find()".replace("-less", "_x").as_str());
        assert_eq!(c.get_str("find").unwrap(), "my.coll_x");
        let c = command("db.getCollection('a b').find({x: {$gt: 1}}, {y: 1}).sort({x: -1}).skip(5).limit(10);");
        assert_eq!(
            c,
            doc! {"find": "a b", "filter": {"x": {"$gt": 1}}, "projection": {"y": 1}, "sort": {"x": -1}, "skip": 5_i64, "limit": 10_i64}
        );
        assert_eq!(command("db[\"z\"].findOne()").get_i64("limit").unwrap(), 1);
        let s = parse("db.a.explain().find({})").unwrap();
        assert_eq!(s.explain.as_deref(), Some("executionStats"));
        assert_eq!(parse("db.a.find().explain('queryPlanner')").unwrap().explain.as_deref(), Some("queryPlanner"));
        assert_eq!(command("db.a.find({n: 1}).count()"), doc! {"count": "a", "query": {"n": 1}});
    }

    #[test]
    fn other_statements() {
        assert!(matches!(parse("show dbs").unwrap().action, Action::Databases));
        assert_eq!(parse("use shop;").unwrap().action, Action::Use("shop".into()));
        assert_eq!(command("{ ping: 1 }"), doc! {"ping": 1});
        assert_eq!(parse("db.adminCommand('ping')").unwrap().database.as_deref(), Some("admin"));
        assert_eq!(command("db.a.createIndex({x: 1, y: -1}, {unique: true})").get_array("indexes").unwrap().len(), 1);
        assert!(command("db.a.aggregate({$limit: 1}, {$limit: 1})").get_array("pipeline").unwrap().len() == 2);
        for bad in ["var x = 1", "db.a.find(", "db.a.frob()", "db.a.find().map(1)", "db.a.deleteMany()", "db.a.find() db.b.find()"] {
            assert!(parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn writes_and_dangers_are_recognised() {
        for read in ["db.a.find()", "db.a.aggregate([])", "db.a.countDocuments()", "db.a.distinct('x')", "db.stats()", "{ping: 1}"] {
            assert!(!is_write(&command(read)), "{read}");
        }
        for write in [
            "db.a.insertOne({})",
            "db.a.aggregate([{$out: 'b'}])",
            "db.a.drop()",
            "{createUser: 'x'}",
            "db.a.findOneAndDelete({})",
            "{shutdown: 1}",
        ] {
            assert!(is_write(&command(write)), "{write}");
        }
        assert!(danger(&command("db.a.deleteMany({})")).is_some());
        assert!(danger(&command("db.a.updateMany({}, {$set: {x: 1}})")).is_some());
        assert!(danger(&command("db.a.deleteMany({x: 1})")).is_none());
        assert!(danger(&command("db.a.deleteOne({})")).is_none());
        assert!(danger(&command("db.a.drop()")).is_some());
    }

    #[test]
    fn scripts_are_split_into_statements() {
        let text = "// top\ndb.a.find({s: ';'})\n  .sort({x:1})\ndb.b.find(); show dbs\n\nuse x\n{ ping: 1 }\n";
        let parts: Vec<&str> = split(text).into_iter().map(|r| &text[r]).collect();
        assert_eq!(parts.len(), 5, "{parts:?}");
        assert!(parts[0].starts_with("// top") && parts[0].ends_with(".sort({x:1})"), "{parts:?}");
        assert_eq!(parts[3], "use x");
        assert_eq!(&text[statement_at(text, text.find("sort").unwrap()).unwrap()], parts[0]);
    }
}
