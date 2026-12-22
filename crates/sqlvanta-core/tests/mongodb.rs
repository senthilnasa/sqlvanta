//! MongoDB against a real server (`SQLVANTA_TEST_MONGODB_URL`, skipped when
//! unset; the user needs `root`). Everything is called `sv_nosql_*` and is
//! dropped again.

use std::collections::BTreeMap;

use mongodb::bson::{doc, spec::BinarySubtype, Binary, Bson, DateTime, Document};
use sqlvanta_core::db::CancelToken;
use sqlvanta_core::engine::Session;
use sqlvanta_core::mongo::admin::RoleRef;
use sqlvanta_core::mongo::data::{self, FindSpec, Saved};
use sqlvanta_core::mongo::files::{read_manifest, FileFormat, OnDuplicate};
use sqlvanta_core::mongo::shell::{self, Action};
use sqlvanta_core::mongo::{json, MongoSession};
use sqlvanta_core::profile::ConnectionProfile;

fn unique(tag: &str) -> String {
    let t = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos() % 1_000_000_000;
    format!("sv_nosql_{tag}_{t}")
}

async fn open(read_only: bool) -> Option<Session> {
    let url = std::env::var("SQLVANTA_TEST_MONGODB_URL").ok().filter(|s| !s.is_empty())?;
    let (mut p, pw) = ConnectionProfile::from_url("mongo-test", &url).expect("url");
    p.read_only = read_only;
    Some(Session::connect(p, pw.as_deref()).await.expect("connect"))
}

fn mongo(s: &Session) -> &MongoSession {
    s.as_mongo().expect("a MongoDB session")
}

fn awkward() -> Vec<Document> {
    vec![
        doc! { "_id": 1, "name": "Ann", "tags": ["a", ["b", [{ "c": null }]]], "v": 1_i32, "price": "12.50".parse::<mongodb::bson::Decimal128>().unwrap(),
        "when": DateTime::from_millis(1_700_000_000_123), "blob": Binary { subtype: BinarySubtype::Generic, bytes: vec![0, 255, 254] },
        "big": 9_007_199_254_740_993_i64, "nested": { "a": { "b": { "c": 1.0 } } } },
        doc! { "_id": 2, "v": "text", "name": "Bob 🦀", "weird key $ .": [], "x": f64::NAN },
        doc! { "_id": 3, "v": { "now": "an object" }, "name": Bson::Null },
    ]
}

async fn command(m: &MongoSession, db: &str, text: &str) -> data::Reply {
    let s = shell::parse(text).unwrap_or_else(|e| panic!("{text}: {e}"));
    let Action::Run { command, cursor } = s.action else { panic!("{text}") };
    m.run(s.database.as_deref().unwrap_or(db), command, cursor, 1000, "").await.unwrap_or_else(|e| panic!("{text}: {e}"))
}

#[tokio::test]
async fn documents_keep_their_types_and_conflicts_are_seen() {
    let Some(session) = open(false).await else { return };
    let m = mongo(&session);
    assert!(!m.info.version.is_empty() && !m.info.current_user.is_empty());
    let db = unique("docs");
    m.create_database(&db, "people").await.unwrap();
    assert!(m.create_database(&db, "again").await.is_err());
    m.insert(&db, "people", awkward()).await.unwrap();

    let spec = FindSpec { sort: doc! { "_id": 1 }, limit: 10, ..Default::default() };
    let got = m.find(&db, "people", &spec, "t1").await.unwrap().documents;
    let bytes = |d: &[Document]| d.iter().map(|d| mongodb::bson::to_vec(d).unwrap()).collect::<Vec<_>>();
    assert_eq!(bytes(&got), bytes(&awkward()));
    // Text shown in the editor reads back as the same document.
    assert!(got.iter().all(json::survives));
    let table = data::table(&got);
    assert_eq!(table.columns[0].name, "_id");
    assert_eq!(table.columns.iter().find(|c| c.name == "v").unwrap().type_name, "mixed");

    assert_eq!(m.count(&db, "people", &Document::new()).await.unwrap(), (3, false));
    assert_eq!(m.count(&db, "people", &doc! { "v": "text" }).await.unwrap(), (1, true));
    let spec =
        FindSpec { filter: doc! { "_id": { "$gt": 1 } }, projection: doc! { "name": 1 }, sort: doc! { "_id": -1 }, skip: 1, limit: 5 };
    let got = m.find(&db, "people", &spec, "t2").await.unwrap().documents;
    assert_eq!(got.len(), 1);
    assert_eq!(got[0].get_i32("_id").unwrap(), 2);

    // Optimistic concurrency: a change meanwhile is noticed, types included.
    let original = m.document(&db, "people", &Bson::Int32(1)).await.unwrap();
    let mut edited = original.clone();
    edited.insert("name", "Anna");
    assert_eq!(m.replace(&db, "people", &original, edited.clone()).await.unwrap(), Saved::Done);
    let again = m.document(&db, "people", &Bson::Int32(1)).await.unwrap();
    assert_eq!(bytes(std::slice::from_ref(&again)), bytes(std::slice::from_ref(&edited)));
    match m.replace(&db, "people", &original, edited.clone()).await.unwrap() {
        Saved::Changed(now) => assert_eq!(now.get_str("name").unwrap(), "Anna"),
        other => panic!("{other:?}"),
    }
    assert!(matches!(m.delete(&db, "people", &original).await.unwrap(), Saved::Changed(_)));
    let mut wrong_id = again.clone();
    wrong_id.insert("_id", 99);
    assert!(m.replace(&db, "people", &again, wrong_id).await.is_err());
    assert_eq!(m.delete(&db, "people", &again).await.unwrap(), Saved::Done);
    assert_eq!(m.delete(&db, "people", &again).await.unwrap(), Saved::Gone);
    let duplicate = m.insert(&db, "people", vec![doc! { "_id": 2 }]).await.unwrap_err().to_string();
    assert!(duplicate.contains("duplicate") || duplicate.contains("E11000"), "{duplicate}");
    m.drop_database(&db).await.unwrap();
    assert!(!m.databases().await.unwrap().iter().any(|d| d.name == db));
}

#[tokio::test]
async fn statements_indexes_validation_schema_and_plans() {
    let Some(session) = open(false).await else { return };
    let m = mongo(&session);
    let db = unique("query");
    command(m, &db, "db.items.insertMany([{n: 1, t: 'red apple', d: ISODate()}, {n: 2, t: 'green pear'}, {n: 3}])").await;
    assert_eq!(command(m, &db, "db.items.find({n: {$gt: 1}}).sort({n: -1})").await.documents.len(), 2);
    assert_eq!(command(m, &db, "db.items.countDocuments({n: {$lt: 3}})").await.documents[0].get_i32("count").unwrap(), 2);
    assert_eq!(command(m, &db, "db.items.distinct('n')").await.documents.len(), 3);
    command(m, &db, "db.items.updateOne({n: 1}, {$inc: {n: 10}})").await;
    let sum = command(m, &db, "db.items.aggregate([{$group: {_id: null, s: {$sum: '$n'}}}])").await;
    assert_eq!(sum.documents[0].get_i32("s").unwrap(), 16);

    m.create_index(&db, "items", doc! { "n": 1 }, doc! { "unique": true }).await.unwrap();
    m.create_index(&db, "items", doc! { "d": 1 }, doc! { "expireAfterSeconds": 3600, "sparse": true }).await.unwrap();
    m.create_index(&db, "items", doc! { "t": "text" }, doc! {}).await.unwrap();
    m.create_index(&db, "items", doc! { "n": 1, "t": 1 }, doc! { "partialFilterExpression": { "n": { "$gt": 0 } } }).await.unwrap();
    let names: Vec<String> = m.indexes(&db, "items").await.unwrap().iter().map(|i| i.get_str("name").unwrap().to_string()).collect();
    for name in ["_id_", "n_1", "d_1", "t_text", "n_1_t_1"] {
        assert!(names.iter().any(|n| n == name), "{names:?}");
    }
    let explain = |text: &str| {
        let s = shell::parse(text).unwrap();
        let Action::Run { command, .. } = s.action else { panic!() };
        command
    };
    let plan = data::plan(&m.explain(&db, explain("db.items.find({n: 2})"), "executionStats").await.unwrap());
    assert!(format!("{plan:?}").contains("IXSCAN"), "{plan:?}");
    let plan = data::plan(
        &m.explain(&db, explain("db.items.aggregate([{$match: {x: 1}}, {$group: {_id: '$n'}}])"), "executionStats").await.unwrap(),
    );
    assert!(format!("{plan:?}").contains("COLLSCAN"), "{plan:?}");
    assert!(m.explain(&db, explain("db.items.deleteOne({})"), "executionStats").await.is_err());
    m.drop_index(&db, "items", "t_text").await.unwrap();

    m.set_validation(&db, "items", doc! { "n": { "$type": "number" } }, "strict", "error").await.unwrap();
    assert!(m.insert(&db, "items", vec![doc! { "n": "no" }]).await.is_err());
    let items = m.collections(&db).await.unwrap().into_iter().find(|c| c.name == "items").unwrap();
    assert!(items.options.contains_key("validator"));
    m.set_validation(&db, "items", doc! {}, "strict", "error").await.unwrap();
    m.insert(&db, "items", vec![doc! { "n": "yes" }]).await.unwrap();

    let schema = m.analyze(&db, "items", 100, "").await.unwrap();
    let n = schema.fields.iter().find(|f| f.path == "n").unwrap();
    assert_eq!((schema.sampled, n.documents, n.types.len()), (4, 4, 2));

    command(m, &db, "db.createView('big', 'items', [{$match: {n: {$gte: 3}}}])").await;
    let all = m.collections(&db).await.unwrap();
    assert!(all.iter().any(|c| c.name == "big" && c.is_view()));
    m.rename_collection(&db, "items", "things").await.unwrap();
    assert!(m.collections(&db).await.unwrap().iter().any(|c| c.name == "things"));
    m.drop_collection(&db, "things").await.unwrap();
    m.drop_database(&db).await.unwrap();
}

#[tokio::test]
async fn files_and_backups_round_trip_a_large_collection() {
    let Some(session) = open(false).await else { return };
    let m = mongo(&session);
    let db = unique("files");
    let dir = tempfile::tempdir().unwrap();
    let cancel = CancelToken::new();
    let mut docs: Vec<Document> = (0..100_000_i32)
        .map(|i| doc! { "_id": i, "name": format!("row {i}"), "half": f64::from(i) / 2.0, "even": i % 2 == 0, "o": { "n": i64::from(i) } })
        .collect();
    docs.extend(awkward().into_iter().map(|mut d| {
        d.insert("_id", format!("awkward-{}", d.get_i32("_id").unwrap()));
        d
    }));
    let total = docs.len() as u64;
    m.insert(&db, "big", docs).await.unwrap();
    m.create_index(&db, "big", doc! { "name": "text" }, doc! {}).await.unwrap();
    m.create_index(&db, "big", doc! { "half": -1 }, doc! { "unique": false }).await.unwrap();
    m.create_collection(&db, "capped", doc! { "capped": true, "size": 4096 }).await.unwrap();

    let checksum = |name: &'static str| {
        let db = db.clone();
        async move {
            let mut all = BTreeMap::new();
            let reply = m.find(&db, name, &FindSpec::default(), "").await.unwrap();
            for d in reply.documents {
                all.insert(json::compact(d.get("_id").unwrap()), mongodb::bson::to_vec(&d).unwrap());
            }
            all
        }
    };
    let before = checksum("big").await;
    assert_eq!(before.len() as u64, total);

    let zip = dir.path().join("b.zip");
    let mut seen = 0;
    assert_eq!(m.backup(&db, &[], &zip, &cancel, |_, n| seen = n).await.unwrap(), total);
    let manifest = read_manifest(&zip).unwrap();
    assert_eq!(manifest.collections.len(), 2);
    assert!(m.restore(&db, &zip, &[], false, &cancel, |_, _| {}).await.is_err());
    let copy = unique("copy");
    assert_eq!(m.restore(&copy, &zip, &[], false, &cancel, |_, _| {}).await.unwrap(), total);
    let restored =
        m.find(&copy, "big", &FindSpec { filter: doc! { "_id": "awkward-1" }, ..Default::default() }, "").await.unwrap().documents;
    assert_eq!(mongodb::bson::to_vec(&restored[0]).unwrap(), before["\"awkward-1\""]);
    let indexes: Vec<String> = m.indexes(&copy, "big").await.unwrap().iter().map(|i| i.get_str("name").unwrap().to_string()).collect();
    assert!(indexes.contains(&"name_text".to_string()) && indexes.contains(&"half_-1".to_string()), "{indexes:?}");
    let capped = m.collections(&copy).await.unwrap().into_iter().find(|c| c.name == "capped").unwrap();
    assert_eq!(capped.options.get_bool("capped"), Ok(true));
    assert_eq!(m.restore(&copy, &zip, &["capped".to_string()], true, &cancel, |_, _| {}).await.unwrap(), 0);

    // JSON Lines and JSON keep types; CSV guesses them.
    for format in [FileFormat::JsonLines, FileFormat::Json] {
        let path = dir.path().join(format!("x.{}", format.extension()));
        assert_eq!(m.export(&db, "big", doc! {}, format, &path, &cancel, |_| {}).await.unwrap(), total);
        let target = format!("from_{}", format.extension());
        let report = m.import(&copy, &target, &path, format, true, OnDuplicate::Stop, &cancel, |_| {}).await.unwrap();
        assert_eq!(report.inserted, total);
        let back = m.find(&copy, &target, &FindSpec { filter: doc! { "_id": "awkward-1" }, ..Default::default() }, "").await.unwrap();
        assert_eq!(mongodb::bson::to_vec(&back.documents[0]).unwrap(), before["\"awkward-1\""]);
        assert!(m.import(&copy, &target, &path, format, true, OnDuplicate::Stop, &cancel, |_| {}).await.is_err());
        let again = m.import(&copy, &target, &path, format, true, OnDuplicate::Skip, &cancel, |_| {}).await.unwrap();
        assert_eq!((again.inserted, again.skipped), (0, total));
    }
    let path = dir.path().join("x.csv");
    let filter = doc! { "_id": { "$type": "int", "$lt": 3 } };
    assert_eq!(m.export(&db, "big", filter, FileFormat::Csv, &path, &cancel, |_| {}).await.unwrap(), 3);
    m.import(&copy, "csv", &path, FileFormat::Csv, true, OnDuplicate::Replace, &cancel, |_| {}).await.unwrap();
    let back = m.find(&copy, "csv", &FindSpec { sort: doc! { "_id": 1 }, ..Default::default() }, "").await.unwrap().documents;
    assert_eq!(back[1].get_f64("half"), Ok(0.5));
    assert_eq!(back[1].get_document("o").unwrap().get_i64("n"), Ok(1));
    let again = m.import(&copy, "csv", &path, FileFormat::Csv, true, OnDuplicate::Replace, &cancel, |_| {}).await.unwrap();
    assert_eq!(again.replaced, 3);

    cancel.cancel();
    assert!(m.backup(&db, &[], &dir.path().join("c.zip"), &cancel, |_, _| {}).await.is_err());
    assert!(!dir.path().join("c.zip").exists() && !dir.path().join("c.zip.part").exists());
    m.drop_database(&db).await.unwrap();
    m.drop_database(&copy).await.unwrap();
}

#[tokio::test]
async fn users_operations_cancel_and_read_only() {
    let Some(session) = open(false).await else { return };
    let m = mongo(&session);
    let db = unique("users");
    m.create_database(&db, "c").await.unwrap();
    let name = unique("user");
    let read = RoleRef { role: "read".into(), db: db.clone() };
    m.create_user(&db, &name, "throwaway-1x", std::slice::from_ref(&read)).await.unwrap();
    let find = |users: Vec<sqlvanta_core::mongo::admin::User>| users.into_iter().find(|u| u.name == name);
    assert_eq!(find(m.users().await.unwrap()).unwrap().roles, vec![read]);
    let write = RoleRef { role: "readWrite".into(), db: db.clone() };
    m.update_user(&db, &name, Some("throwaway-2x"), Some(std::slice::from_ref(&write))).await.unwrap();
    assert_eq!(find(m.users().await.unwrap()).unwrap().roles, vec![write]);
    assert!(m.roles(&db).await.unwrap().contains(&"dbOwner".to_string()));

    // The new user signs in against its database, and sees no other.
    let mut p = session.profile().clone();
    p.username = name.clone();
    p.database = db.clone();
    p.mongo.auth_source = String::new();
    let limited = Session::connect(p.clone(), Some("throwaway-2x")).await.unwrap();
    mongo(&limited).insert(&db, "c", vec![doc! { "a": 1 }]).await.unwrap();
    assert!(mongo(&limited).databases().await.is_ok());
    assert!(mongo(&limited).users().await.is_err());
    let wrong = Session::connect(p, Some("nope")).await.err().expect("refused").to_string();
    assert!(wrong.contains("Authentication failed") && !wrong.contains("nope"), "{wrong}");
    m.drop_user(&db, &name).await.unwrap();
    assert!(find(m.users().await.unwrap()).is_none());

    assert!(m.server_status().await.unwrap().contains_key("connections"));
    // A slow query, found and stopped by its tag.
    m.insert(&db, "c", (0..200).map(|i| doc! { "i": i }).collect()).await.unwrap();
    let slow = doc! { "find": "c", "filter": { "$where": "sleep(200) || true" } };
    let (running, stopped) = tokio::join!(m.run(&db, slow, true, 0, "sqlvanta-test-cancel"), async {
        for _ in 0..50 {
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
            if m.operations().await.unwrap().iter().any(|o| o.command.contains("sqlvanta-test-cancel") && o.kind == "query") {
                return m.cancel("sqlvanta-test-cancel").await;
            }
        }
        panic!("the query was not listed");
    });
    stopped.unwrap();
    assert!(running.unwrap_err().to_string().contains("interrupted"));

    let locked = open(true).await.unwrap();
    let ro = mongo(&locked);
    assert_eq!(ro.find(&db, "c", &FindSpec { limit: 1, ..Default::default() }, "").await.unwrap().documents.len(), 1);
    for text in ["db.c.insertOne({})", "db.c.drop()", "db.c.aggregate([{$out: 'x'}])", "{createUser: 'x', pwd: 'y', roles: []}"] {
        let Action::Run { command, cursor } = shell::parse(text).unwrap().action else { panic!() };
        let e = ro.run(&db, command, cursor, 10, "").await.unwrap_err().to_string();
        assert!(e.contains("read-only"), "{text}: {e}");
    }
    assert!(ro.insert(&db, "c", vec![doc! {}]).await.is_err());
    assert!(ro.drop_database(&db).await.is_err());
    assert!(ro.create_user(&db, "x", "y", &[]).await.is_err());
    m.drop_database(&db).await.unwrap();
    assert!(session.conn().await.is_err());
}

#[tokio::test]
async fn connection_test_reports_the_server() {
    let Some(session) = open(false).await else { return };
    let url = std::env::var("SQLVANTA_TEST_MONGODB_URL").unwrap();
    let (p, pw) = ConnectionProfile::from_url("t", &url).unwrap();
    let report = Session::test(&p, pw.as_deref()).await.unwrap();
    assert!(report.info.label().starts_with("MongoDB "));
    let mut dead = p.clone();
    dead.port = 1;
    dead.connect_timeout_secs = 2;
    let e = Session::test(&dead, pw.as_deref()).await.unwrap_err().to_string();
    assert!(e.contains("Cannot connect") && e.len() < 400, "{e}");
    drop(session);
}
