//! Databases, collections, documents, indexes, validation and the sampled
//! schema of a MongoDB server.

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use mongodb::bson::{doc, Bson, Document};

use super::{err, json, MongoSession};
use crate::db::value::ColumnMeta;
use crate::db::{Cell, ResultSet};
use crate::{Error, Result};

#[derive(Debug, Clone, PartialEq)]
pub struct DatabaseInfo {
    pub name: String,
    pub size: i64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct CollectionInfo {
    pub name: String,
    /// `collection`, `view` or `timeseries`.
    pub kind: String,
    /// As given to `create`: validator, capped, view source, …
    pub options: Document,
}

impl CollectionInfo {
    pub fn is_view(&self) -> bool {
        self.kind == "view"
    }
}

/// What to show of a collection.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct FindSpec {
    pub filter: Document,
    pub projection: Document,
    pub sort: Document,
    pub skip: u64,
    pub limit: u64,
}

/// The reply to a statement.
#[derive(Debug, Clone, Default)]
pub struct Reply {
    pub documents: Vec<Document>,
    /// More documents than the limit.
    pub truncated: bool,
    pub duration: Duration,
}

/// What became of a change to one document.
#[derive(Debug, Clone, PartialEq)]
pub enum Saved {
    Done,
    /// Someone changed it since it was read; this is what is there now.
    Changed(Box<Document>),
    /// It is no longer there.
    Gone,
}

/// The name the server would give an index of these keys.
pub fn index_name(key: &Document) -> String {
    let part = |(k, v): (&String, &Bson)| {
        let v = v.as_str().map_or_else(|| json::compact(v), str::to_string);
        format!("{k}_{v}")
    };
    key.iter().map(part).collect::<Vec<_>>().join("_")
}

fn number(v: Option<&Bson>) -> i64 {
    match v {
        Some(Bson::Int32(n)) => *n as i64,
        Some(Bson::Int64(n)) => *n,
        Some(Bson::Double(n)) => *n as i64,
        _ => 0,
    }
}

/// The filter that finds exactly `original`: its `_id` and, checked by the
/// server in the same operation, every field as it was read.
fn unchanged(original: &Document) -> Result<Document> {
    let id = original.get("_id").ok_or_else(|| Error::invalid("The document has no _id, so it cannot be changed here"))?;
    Ok(doc! { "_id": { "$eq": id.clone() }, "$expr": { "$eq": ["$$ROOT", { "$literal": original.clone() }] } })
}

impl MongoSession {
    pub async fn databases(&self) -> Result<Vec<DatabaseInfo>> {
        let reply = self.command("admin", doc! { "listDatabases": 1 }).await?;
        let list = reply.get_array("databases").map(Vec::as_slice).unwrap_or_default();
        let mut out: Vec<DatabaseInfo> = list
            .iter()
            .filter_map(Bson::as_document)
            .map(|d| DatabaseInfo { name: d.get_str("name").unwrap_or("").into(), size: number(d.get("sizeOnDisk")) })
            .collect();
        out.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(out)
    }

    pub async fn collections(&self, db: &str) -> Result<Vec<CollectionInfo>> {
        let (docs, _) = self.cursor(db, doc! { "listCollections": 1, "authorizedCollections": true, "nameOnly": false }, 0).await?;
        let mut out: Vec<CollectionInfo> = docs
            .into_iter()
            .map(|d| CollectionInfo {
                name: d.get_str("name").unwrap_or("").into(),
                kind: d.get_str("type").unwrap_or("collection").into(),
                options: d.get_document("options").cloned().unwrap_or_default(),
            })
            .filter(|c| !c.name.starts_with("system."))
            .collect();
        out.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(out)
    }

    pub async fn indexes(&self, db: &str, coll: &str) -> Result<Vec<Document>> {
        Ok(self.cursor(db, doc! { "listIndexes": coll }, 0).await?.0)
    }

    /// A database exists once it holds a collection.
    pub async fn create_database(&self, db: &str, first_collection: &str) -> Result<()> {
        if self.databases().await?.iter().any(|d| d.name.eq_ignore_ascii_case(db)) {
            return Err(Error::invalid(format!("The database {db} already exists")));
        }
        self.create_collection(db, first_collection, Document::new()).await
    }

    pub async fn drop_database(&self, db: &str) -> Result<()> {
        self.writable()?;
        self.command(db, doc! { "dropDatabase": 1 }).await.map(drop)
    }

    pub async fn create_collection(&self, db: &str, name: &str, options: Document) -> Result<()> {
        self.writable()?;
        let mut command = doc! { "create": name };
        command.extend(options);
        self.command(db, command).await.map(drop)
    }

    pub async fn rename_collection(&self, db: &str, from: &str, to: &str) -> Result<()> {
        self.writable()?;
        let command = doc! { "renameCollection": format!("{db}.{from}"), "to": format!("{db}.{to}") };
        self.command("admin", command).await.map(drop)
    }

    pub async fn drop_collection(&self, db: &str, name: &str) -> Result<()> {
        self.writable()?;
        self.command(db, doc! { "drop": name }).await.map(drop)
    }

    /// One page of a collection. `tag` marks the operation for [`Self::cancel`].
    pub async fn find(&self, db: &str, coll: &str, spec: &FindSpec, tag: &str) -> Result<Reply> {
        let mut c = doc! { "find": coll, "filter": spec.filter.clone() };
        if !spec.projection.is_empty() {
            c.insert("projection", spec.projection.clone());
        }
        if !spec.sort.is_empty() {
            c.insert("sort", spec.sort.clone());
        }
        if spec.skip > 0 {
            c.insert("skip", spec.skip as i64);
        }
        if spec.limit > 0 {
            c.insert("limit", spec.limit as i64);
        }
        self.run(db, c, true, 0, tag).await
    }

    /// How many documents match; estimated from the metadata when nothing is
    /// filtered.
    pub async fn count(&self, db: &str, coll: &str, filter: &Document) -> Result<(u64, bool)> {
        if filter.is_empty() {
            // Views have no metadata count.
            if let Ok(reply) = self.command(db, doc! { "count": coll, "maxTimeMS": 10_000 }).await {
                return Ok((number(reply.get("n")).max(0) as u64, false));
            }
        }
        let pipeline = vec![doc! { "$match": filter.clone() }, doc! { "$count": "n" }];
        let command = doc! { "aggregate": coll, "pipeline": pipeline, "cursor": {}, "maxTimeMS": 30_000 };
        let (docs, _) = self.cursor(db, command, 0).await?;
        Ok((docs.first().map_or(0, |d| number(d.get("n")).max(0) as u64), true))
    }

    /// Run one command of the query editor. `limit` caps the documents of a
    /// cursor (0 = all).
    pub async fn run(&self, db: &str, mut command: Document, cursor: bool, limit: usize, tag: &str) -> Result<Reply> {
        if super::shell::is_write(&command) {
            self.writable()?;
        }
        let name = command.keys().next().cloned().unwrap_or_default();
        // The tag lets a running operation be found and stopped.
        if !tag.is_empty() && !command.contains_key("comment") && self.info.major >= 5 {
            command.insert("comment", tag);
        }
        let started = Instant::now();
        let mut reply = if cursor {
            if name == "aggregate" && !command.contains_key("cursor") {
                command.insert("cursor", Document::new());
            }
            let (documents, truncated) = self.cursor(db, command, limit).await?;
            Reply { documents, truncated, ..Default::default() }
        } else {
            let mut d = self.command(db, command).await?;
            for noise in ["$clusterTime", "operationTime", "lsid"] {
                d.remove(noise);
            }
            // Show the values of distinct() and the like as rows.
            let documents = match d.get_array("values") {
                Ok(values) if name == "distinct" => values.iter().map(|v| doc! { "value": v.clone() }).collect(),
                _ => vec![d],
            };
            let truncated = limit > 0 && documents.len() > limit;
            let mut documents = documents;
            if limit > 0 {
                documents.truncate(limit);
            }
            Reply { documents, truncated, ..Default::default() }
        };
        reply.duration = started.elapsed();
        Ok(reply)
    }

    /// The server's explanation of a command.
    pub async fn explain(&self, db: &str, mut command: Document, verbosity: &str) -> Result<Document> {
        // Executing statistics would run writes for real on some versions.
        if super::shell::is_write(&command) {
            return Err(Error::invalid("Only reading statements can be explained here"));
        }
        command.remove("comment");
        self.command(db, doc! { "explain": command, "verbosity": verbosity }).await
    }

    /// Stop the operations marked with `tag`.
    pub async fn cancel(&self, tag: &str) -> Result<()> {
        let filter = doc! { "currentOp": 1, "$ownOps": true,
        "$or": [ { "command.comment": tag }, { "cursor.originatingCommand.comment": tag } ] };
        let reply = self.command("admin", filter).await?;
        for op in reply.get_array("inprog").map(Vec::as_slice).unwrap_or_default() {
            if let Some(id) = op.as_document().and_then(|d| d.get("opid")) {
                self.command("admin", doc! { "killOp": 1, "op": id.clone() }).await?;
            }
        }
        Ok(())
    }

    pub async fn insert(&self, db: &str, coll: &str, documents: Vec<Document>) -> Result<()> {
        self.writable()?;
        self.client.database(db).collection::<Document>(coll).insert_many(documents).await.map(drop).map_err(err)
    }

    async fn one(&self, db: &str, coll: &str, id: &Bson) -> Result<Option<Document>> {
        let c = doc! { "find": coll, "filter": { "_id": { "$eq": id.clone() } }, "limit": 1 };
        Ok(self.cursor(db, c, 1).await?.0.into_iter().next())
    }

    /// Why nothing matched [`unchanged`].
    async fn conflict(&self, db: &str, coll: &str, original: &Document) -> Result<Saved> {
        let id = original.get("_id").cloned().unwrap_or(Bson::Null);
        Ok(self.one(db, coll, &id).await?.map_or(Saved::Gone, |d| Saved::Changed(Box::new(d))))
    }

    /// Put `new` in place of `original`, unless it was changed meanwhile.
    pub async fn replace(&self, db: &str, coll: &str, original: &Document, new: Document) -> Result<Saved> {
        self.writable()?;
        if new.get("_id").is_some_and(|id| Some(id) != original.get("_id")) {
            return Err(Error::invalid("The _id of a document cannot be changed; duplicate it instead"));
        }
        let c = self.client.database(db).collection::<Document>(coll);
        let done = c.replace_one(unchanged(original)?, new).await.map_err(err)?;
        if done.matched_count == 1 {
            return Ok(Saved::Done);
        }
        self.conflict(db, coll, original).await
    }

    /// Delete `original`, unless it was changed meanwhile.
    pub async fn delete(&self, db: &str, coll: &str, original: &Document) -> Result<Saved> {
        self.writable()?;
        let c = self.client.database(db).collection::<Document>(coll);
        let done = c.delete_one(unchanged(original)?).await.map_err(err)?;
        if done.deleted_count == 1 {
            return Ok(Saved::Done);
        }
        self.conflict(db, coll, original).await
    }

    /// The whole document behind a row of a projected page.
    pub async fn document(&self, db: &str, coll: &str, id: &Bson) -> Result<Document> {
        self.one(db, coll, id).await?.ok_or_else(|| Error::invalid("The document is no longer there"))
    }

    pub async fn create_index(&self, db: &str, coll: &str, key: Document, mut options: Document) -> Result<()> {
        self.writable()?;
        if key.is_empty() {
            return Err(Error::invalid("An index needs at least one field"));
        }
        if !options.contains_key("name") {
            options.insert("name", index_name(&key));
        }
        let mut index = doc! { "key": key };
        index.extend(options);
        self.command(db, doc! { "createIndexes": coll, "indexes": [index] }).await.map(drop)
    }

    pub async fn drop_index(&self, db: &str, coll: &str, name: &str) -> Result<()> {
        self.writable()?;
        self.command(db, doc! { "dropIndexes": coll, "index": name }).await.map(drop)
    }

    /// Set the validation rules; an empty validator removes them.
    pub async fn set_validation(&self, db: &str, coll: &str, validator: Document, level: &str, action: &str) -> Result<()> {
        self.writable()?;
        let command = doc! { "collMod": coll, "validator": validator, "validationLevel": level, "validationAction": action };
        self.command(db, command).await.map(drop)
    }

    /// Field statistics of a random sample.
    pub async fn analyze(&self, db: &str, coll: &str, sample: u64, tag: &str) -> Result<Schema> {
        let c = doc! { "aggregate": coll, "pipeline": [ { "$sample": { "size": sample as i64 } } ], "cursor": {},
        "allowDiskUse": true };
        let reply = self.run(db, c, true, 0, tag).await?;
        Ok(Schema::of(&reply.documents))
    }
}

/// The type of a value, with the names of `$type`.
pub fn type_name(v: &Bson) -> &'static str {
    match v {
        Bson::Double(_) => "double",
        Bson::String(_) => "string",
        Bson::Document(_) => "object",
        Bson::Array(_) => "array",
        Bson::Binary(_) => "binData",
        Bson::Undefined => "undefined",
        Bson::ObjectId(_) => "objectId",
        Bson::Boolean(_) => "bool",
        Bson::DateTime(_) => "date",
        Bson::Null => "null",
        Bson::RegularExpression(_) => "regex",
        Bson::DbPointer(_) => "dbPointer",
        Bson::JavaScriptCode(_) => "javascript",
        Bson::Symbol(_) => "symbol",
        Bson::JavaScriptCodeWithScope(_) => "javascriptWithScope",
        Bson::Int32(_) => "int",
        Bson::Timestamp(_) => "timestamp",
        Bson::Int64(_) => "long",
        Bson::Decimal128(_) => "decimal",
        Bson::MinKey => "minKey",
        Bson::MaxKey => "maxKey",
    }
}

/// One field path of the sampled documents.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Field {
    /// `a.b`; `a[]` for the elements of an array.
    pub path: String,
    /// Documents holding it.
    pub documents: u64,
    /// How many values of each type.
    pub types: BTreeMap<&'static str, u64>,
    pub example: String,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct Schema {
    pub sampled: u64,
    /// In the order first seen.
    pub fields: Vec<Field>,
}

impl Schema {
    pub fn of(documents: &[Document]) -> Schema {
        let mut s = Schema { sampled: documents.len() as u64, fields: Vec::new() };
        let mut at = std::collections::HashMap::new();
        for d in documents {
            let mut seen = std::collections::HashSet::new();
            s.walk(&mut at, &mut seen, "", d, 0);
        }
        s
    }

    fn walk(
        &mut self,
        at: &mut std::collections::HashMap<String, usize>,
        seen: &mut std::collections::HashSet<usize>,
        prefix: &str,
        d: &Document,
        depth: usize,
    ) {
        for (k, v) in d {
            let path = if prefix.is_empty() { k.clone() } else { format!("{prefix}.{k}") };
            self.value(at, seen, path, v, depth);
        }
    }

    fn value(
        &mut self,
        at: &mut std::collections::HashMap<String, usize>,
        seen: &mut std::collections::HashSet<usize>,
        path: String,
        v: &Bson,
        depth: usize,
    ) {
        // Keys used as data would make thousands of rows.
        if self.fields.len() >= 2000 && !at.contains_key(&path) {
            return;
        }
        let i = *at.entry(path.clone()).or_insert_with(|| {
            self.fields.push(Field { path: path.clone(), example: json::compact(v).chars().take(80).collect(), ..Default::default() });
            self.fields.len() - 1
        });
        if seen.insert(i) {
            self.fields[i].documents += 1;
        }
        *self.fields[i].types.entry(type_name(v)).or_default() += 1;
        if depth >= 8 {
            return;
        }
        match v {
            Bson::Document(d) => self.walk(at, seen, &path, d, depth + 1),
            Bson::Array(a) => {
                for x in a.iter().take(100) {
                    self.value(at, seen, format!("{path}[]"), x, depth + 1);
                }
            }
            _ => {}
        }
    }
}

/// How a value looks in a grid cell.
pub fn cell(v: &Bson) -> Cell {
    match v {
        Bson::String(s) => Cell::Text(s.clone()),
        Bson::Int32(n) => Cell::Int(*n as i64),
        Bson::Int64(n) => Cell::Int(*n),
        Bson::Double(f) => Cell::Double(*f),
        Bson::Boolean(b) => Cell::Text(b.to_string()),
        // A missing field shows as NULL, a stored null as the word.
        Bson::Null => Cell::Text("null".into()),
        Bson::ObjectId(o) => Cell::Text(o.to_hex()),
        Bson::DateTime(d) => Cell::Text(json::date_text(*d).unwrap_or_else(|| json::compact(v))),
        Bson::Decimal128(d) => Cell::Text(d.to_string()),
        Bson::Binary(b) => Cell::Bytes(b.bytes.clone()),
        other => Cell::Text(json::compact(other)),
    }
}

/// Documents as a table of their top-level fields, `_id` first. Nested values
/// are JSON text, which the value viewer opens.
pub fn table(documents: &[Document]) -> ResultSet {
    let mut names: Vec<&str> = Vec::new();
    let mut index = std::collections::HashMap::new();
    let mut types: Vec<Option<&'static str>> = Vec::new();
    for d in documents {
        for (k, v) in d {
            let i = *index.entry(k.as_str()).or_insert_with(|| {
                names.push(k);
                types.push(None);
                names.len() - 1
            });
            let t = type_name(v);
            types[i] = match types[i] {
                None => Some(t),
                Some(old) if old == t || t == "null" => Some(old),
                Some("null") => Some(t),
                Some(_) => Some("mixed"),
            };
        }
    }
    let mut order: Vec<usize> = (0..names.len()).collect();
    order.sort_by_key(|i| (names[*i] != "_id", *i));
    let columns = order
        .iter()
        .map(|i| {
            let ty = types[*i].unwrap_or("null");
            ColumnMeta {
                name: names[*i].to_string(),
                org_name: names[*i].to_string(),
                table: String::new(),
                org_table: String::new(),
                schema: String::new(),
                type_name: ty.to_string(),
                numeric: matches!(ty, "int" | "long" | "double" | "decimal"),
                binary: ty == "binData",
                primary_key: names[*i] == "_id",
                not_null: false,
                auto_increment: false,
                unsigned: false,
            }
        })
        .collect();
    let rows = documents.iter().map(|d| order.iter().map(|i| d.get(names[*i]).map_or(Cell::Null, cell)).collect()).collect();
    ResultSet { columns, rows, truncated: false, total_rows: documents.len() as u64 }
}

/// One stage of an execution plan.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct PlanStep {
    pub title: String,
    pub details: Vec<(String, String)>,
    pub warning: Option<String>,
    pub rows: Option<f64>,
    pub children: Vec<PlanStep>,
}

fn details(d: &Document, skip: &[&str]) -> Vec<(String, String)> {
    d.iter()
        .filter(|(k, _)| !skip.contains(&k.as_str()))
        .map(|(k, v)| {
            let text = v.as_str().map_or_else(|| json::compact(v), str::to_string);
            (k.clone(), text.chars().take(300).collect())
        })
        .collect()
}

fn stage(d: &Document) -> PlanStep {
    // The slot engine wraps the readable plan in `queryPlan`.
    let d = d.get_document("queryPlan").unwrap_or(d);
    let name = d.get_str("stage").unwrap_or("?");
    let mut title = name.to_string();
    if let Ok(index) = d.get_str("indexName") {
        title = format!("{name} using {index}");
    }
    let mut children: Vec<PlanStep> = d.get_document("inputStage").map(stage).into_iter().collect();
    children.extend(d.get_array("inputStages").map(Vec::as_slice).unwrap_or_default().iter().filter_map(Bson::as_document).map(stage));
    let warning = (name == "COLLSCAN").then(|| "Collection scan: an index on the filtered fields would avoid it".to_string());
    let rows = d.get("nReturned").map(|v| number(Some(v)) as f64);
    PlanStep { title, details: details(d, &["inputStage", "inputStages", "stage"]), warning, rows, children }
}

fn planner(d: &Document) -> Option<PlanStep> {
    let winning = d.get_document("queryPlanner").ok()?.get_document("winningPlan").ok()?;
    let stats = d.get_document("executionStats").ok();
    let ran = stats.and_then(|s| s.get_document("executionStages").ok());
    // The stages with counts, unless the slot engine reports its own shape.
    let plan = match ran {
        Some(r) if r.contains_key("stage") && !winning.contains_key("queryPlan") => stage(r),
        _ => stage(winning),
    };
    let Some(stats) = stats else { return Some(plan) };
    let keep = ["nReturned", "executionTimeMillis", "totalKeysExamined", "totalDocsExamined"];
    let details = keep.iter().filter_map(|k| Some((k.to_string(), json::compact(stats.get(k)?)))).collect();
    let rows = stats.get("nReturned").map(|v| number(Some(v)) as f64);
    Some(PlanStep { title: "Query".into(), details, warning: None, rows, children: vec![plan] })
}

/// The reply of `explain` as a tree.
pub fn plan(explained: &Document) -> PlanStep {
    if let Some(p) = planner(explained) {
        return p;
    }
    // An aggregation: the stages run one after another, the last on top.
    let mut tree: Option<PlanStep> = None;
    for s in explained.get_array("stages").map(Vec::as_slice).unwrap_or_default().iter().filter_map(Bson::as_document) {
        let name = s.keys().find(|k| k.starts_with('$')).cloned().unwrap_or_else(|| "stage".into());
        let inner = s.get_document(&name).ok();
        let mut step = match inner.and_then(planner) {
            Some(p) => PlanStep { title: name, children: vec![p], ..Default::default() },
            None => PlanStep { title: name, details: details(s, &[]), ..Default::default() },
        };
        step.rows = s.get("nReturned").map(|v| number(Some(v)) as f64);
        step.children.extend(tree.take());
        tree = Some(step);
    }
    tree.unwrap_or_else(|| PlanStep {
        title: "Plan".into(),
        details: details(explained, &["$clusterTime", "operationTime"]),
        ..Default::default()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mixed_documents_make_one_table() {
        let docs = vec![doc! {"b": 1, "_id": 1}, doc! {"_id": 2, "b": "x", "c": {"d": [1]}}, doc! {"_id": 3, "b": Bson::Null}];
        let rs = table(&docs);
        assert_eq!(rs.columns.iter().map(|c| c.name.as_str()).collect::<Vec<_>>(), ["_id", "b", "c"]);
        assert_eq!((rs.columns[1].type_name.as_str(), rs.columns[1].numeric), ("mixed", false));
        assert_eq!(rs.rows[0][2], Cell::Null);
        assert_eq!(rs.rows[2][1], Cell::Text("null".into()));
        assert_eq!(rs.rows[1][2], Cell::Text("{\"d\": [1]}".into()));
    }

    #[test]
    fn schema_counts_paths_and_types() {
        let s = Schema::of(&[doc! {"a": [ {"x": 1}, {"x": "s"} ]}, doc! {"a": 2, "b": {"c": true}}]);
        let f = |p: &str| s.fields.iter().find(|f| f.path == p).unwrap();
        assert_eq!((f("a").documents, f("a").types["array"], f("a").types["int"]), (2, 1, 1));
        assert_eq!((f("a[].x").documents, f("a[].x").types.len()), (1, 2));
        assert_eq!(f("b.c").documents, 1);
    }

    #[test]
    fn plans_of_finds_and_pipelines() {
        let find = doc! { "queryPlanner": { "winningPlan": { "stage": "FETCH",
        "inputStage": { "stage": "IXSCAN", "indexName": "a_1" } } } };
        assert_eq!(plan(&find).children[0].title, "IXSCAN using a_1");
        let scan = doc! { "stage": "COLLSCAN" };
        let agg = doc! { "stages": [ { "$cursor": { "queryPlanner": { "winningPlan": scan } } }, { "$group": { "_id": "$a" } } ] };
        let p = plan(&agg);
        assert_eq!(p.title, "$group");
        assert!(p.children[0].children[0].warning.is_some());
        assert_eq!(index_name(&doc! {"a": 1, "b": "text"}), "a_1_b_text");
    }
}
