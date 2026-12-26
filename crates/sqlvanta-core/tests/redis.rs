//! Redis / Valkey against a real server (`SQLVANTA_TEST_REDIS_URL`, skipped
//! when unset; the user needs full access). Keys, users and channels are
//! called `sv_nosql_*` and removed again; database 9 is used and emptied.

use sqlvanta_core::db::CancelToken;
use sqlvanta_core::engine::Session;
use sqlvanta_core::kv::commands::{self, Outcome};
use sqlvanta_core::kv::keys::{Content, Edit, KeyType, Position, STRING_PREVIEW};
use sqlvanta_core::kv::RedisSession;
use sqlvanta_core::profile::ConnectionProfile;

const DB: u32 = 9;

async fn open(read_only: bool) -> Option<Session> {
    let url = std::env::var("SQLVANTA_TEST_REDIS_URL").ok().filter(|s| !s.is_empty())?;
    let (mut p, pw) = ConnectionProfile::from_url("redis-test", &url).expect("url");
    p.read_only = read_only;
    Some(Session::connect(p, pw.as_deref()).await.expect("connect"))
}

fn redis_of(s: &Session) -> &RedisSession {
    s.as_redis().expect("a Redis session")
}

/// Run a console line; errors are returned as text.
async fn line(r: &RedisSession, db: u32, text: &str) -> Result<String, String> {
    let mut conn = r.dedicated(db).await.map_err(|e| e.to_string())?;
    match r.console(&mut conn, &commands::split(text).unwrap()).await {
        Ok(Outcome::Reply(s)) => Ok(s),
        Ok(Outcome::Selected(n)) => Ok(format!("selected {n}")),
        Err(e) => Err(e.to_string()),
    }
}

async fn read(r: &RedisSession, key: &[u8], kind: KeyType, from: &Position, count: u64) -> Content {
    r.read(DB, key, kind, from, count, false).await.unwrap()
}

/// The keys of the tests share database 9, so they run one after another.
static LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

#[tokio::test]
async fn every_type_is_read_edited_and_paged() {
    let _one = LOCK.lock().await;
    let Some(session) = open(false).await else { return };
    let r = redis_of(&session);
    assert!(r.info.label().starts_with("Redis ") || r.info.label().starts_with("Valkey "));
    line(r, DB, "flushdb").await.unwrap();

    // Binary keys and values.
    let key = b"sv_nosql:\xff\x00bin".to_vec();
    r.create(DB, &key, &Edit::SetString(b"\x00\xfe\xff".to_vec())).await.unwrap();
    assert!(r.create(DB, &key, &Edit::SetString(vec![])).await.is_err());
    r.set_ttl(DB, &key, Some(1000)).await.unwrap();
    r.edit(DB, &key, &Edit::SetString(b"new\xff".to_vec())).await.unwrap();
    let info = r.key_info(DB, &key).await.unwrap().unwrap();
    assert_eq!(info.kind, KeyType::String);
    assert!(info.ttl.is_some_and(|t| t > 900), "the time to live is kept: {info:?}");
    assert!(info.memory.is_some_and(|m| m > 0));
    r.set_ttl(DB, &key, None).await.unwrap();
    assert_eq!(r.key_info(DB, &key).await.unwrap().unwrap().ttl, None);
    assert!(r.set_ttl(DB, &key, Some(0)).await.is_err());
    match read(r, &key, KeyType::String, &Position::default(), 1).await {
        Content::String { value, length: 4, truncated: false } => assert_eq!(value, b"new\xff"),
        other => panic!("{other:?}"),
    }

    // A large string is cut until asked for.
    let large = vec![b'x'; STRING_PREVIEW as usize + 10];
    r.create(DB, b"sv_nosql:large", &Edit::SetString(large.clone())).await.unwrap();
    match read(r, b"sv_nosql:large", KeyType::String, &Position::default(), 1).await {
        Content::String { value, length, truncated: true } => {
            assert_eq!((value.len() as u64, length), (STRING_PREVIEW, large.len() as u64))
        }
        other => panic!("{other:?}"),
    }
    match r.read(DB, b"sv_nosql:large", KeyType::String, &Position::default(), 1, true).await.unwrap() {
        Content::String { value, truncated: false, .. } => assert_eq!(value, large),
        other => panic!("{other:?}"),
    }

    // Hash.
    let h = b"sv_nosql:hash";
    let set = |field: &[u8], value: &[u8], old: Option<&[u8]>| Edit::SetField {
        old_field: old.map(<[u8]>::to_vec),
        field: field.to_vec(),
        value: value.to_vec(),
    };
    r.create(DB, h, &set(b"a", b"1", None)).await.unwrap();
    for i in 0..1000 {
        r.edit(DB, h, &set(format!("f{i}").as_bytes(), b"v", None)).await.unwrap();
    }
    r.edit(DB, h, &set(b"b\xff", b"2", Some(b"a"))).await.unwrap();
    match read(r, h, KeyType::Hash, &Position::default(), 50).await {
        Content::Hash { fields, length: 1001, cursor } => assert!(fields.len() >= 50 && cursor != 0 && fields.len() < 1001),
        other => panic!("{other:?}"),
    }
    let filtered = Position { pattern: "f29?".into(), ..Default::default() };
    match read(r, h, KeyType::Hash, &filtered, 1000).await {
        Content::Hash { fields, cursor: 0, .. } => assert_eq!(fields.len(), 10),
        other => panic!("{other:?}"),
    }
    r.edit(DB, h, &Edit::RemoveFields(vec![b"b\xff".to_vec()])).await.unwrap();

    // List: changes apply only while the element is still the one shown.
    let l = b"sv_nosql:list";
    let push = |v: &str| Edit::PushItem { value: v.into(), front: false };
    r.create(DB, l, &push("a")).await.unwrap();
    for v in ["b", "c"] {
        r.edit(DB, l, &push(v)).await.unwrap();
    }
    r.edit(DB, l, &Edit::PushItem { value: "z".into(), front: true }).await.unwrap();
    r.edit(DB, l, &Edit::SetItem { index: 1, old: "a".into(), value: "A".into() }).await.unwrap();
    assert!(r.edit(DB, l, &Edit::SetItem { index: 1, old: "a".into(), value: "x".into() }).await.is_err());
    assert!(r.edit(DB, l, &Edit::RemoveItem { index: 2, old: "c".into() }).await.is_err());
    r.edit(DB, l, &Edit::RemoveItem { index: 2, old: "b".into() }).await.unwrap();
    match read(r, l, KeyType::List, &Position { at: 1, ..Default::default() }, 10).await {
        Content::List { items, length: 3, start: 1 } => assert_eq!(items, [b"A".to_vec(), b"c".to_vec()]),
        other => panic!("{other:?}"),
    }

    // Set and sorted set.
    let s = b"sv_nosql:set";
    r.create(DB, s, &Edit::SetMember { old: None, member: b"m".to_vec() }).await.unwrap();
    r.edit(DB, s, &Edit::SetMember { old: Some(b"m".to_vec()), member: b"n\xff".to_vec() }).await.unwrap();
    match read(r, s, KeyType::Set, &Position::default(), 10).await {
        Content::Set { members, length: 1, cursor: 0 } => assert_eq!(members, [b"n\xff".to_vec()]),
        other => panic!("{other:?}"),
    }
    let z = b"sv_nosql:zset";
    let score = |m: &str, score: f64| Edit::SetScored { old: None, member: m.into(), score };
    r.create(DB, z, &score("one", 1.5)).await.unwrap();
    r.edit(DB, z, &score("inf", f64::INFINITY)).await.unwrap();
    r.edit(DB, z, &score("low", -2.0)).await.unwrap();
    assert!(r.edit(DB, z, &score("bad", f64::NAN)).await.is_err());
    r.edit(DB, z, &Edit::RemoveScored(vec![b"low".to_vec()])).await.unwrap();
    match read(r, z, KeyType::ZSet, &Position::default(), 10).await {
        Content::ZSet { members, length: 2, .. } => assert_eq!(members, [(b"one".to_vec(), 1.5), (b"inf".to_vec(), f64::INFINITY)]),
        other => panic!("{other:?}"),
    }

    // Stream, paged by id.
    let x = b"sv_nosql:stream";
    let add = |id: &str, v: &str| Edit::AddEntry { id: id.into(), fields: vec![(b"f".to_vec(), v.into())] };
    r.create(DB, x, &add("1-1", "a")).await.unwrap();
    r.edit(DB, x, &add("2-0", "b")).await.unwrap();
    r.edit(DB, x, &add("", "c")).await.unwrap();
    assert!(r.edit(DB, x, &add("1-0", "late")).await.is_err());
    let first = match read(r, x, KeyType::Stream, &Position::default(), 2).await {
        Content::Stream { entries, length: 3, more: true } => entries,
        other => panic!("{other:?}"),
    };
    assert_eq!(first[0].id, "1-1");
    let next = Position { after: first[1].id.clone(), ..Default::default() };
    match read(r, x, KeyType::Stream, &next, 2).await {
        Content::Stream { entries, more: false, .. } => assert_eq!(entries[0].fields, [(b"f".to_vec(), b"c".to_vec())]),
        other => panic!("{other:?}"),
    }
    r.edit(DB, x, &Edit::RemoveEntries(vec!["1-1".into()])).await.unwrap();

    // Rename never overwrites.
    assert!(r.rename(DB, s, z).await.is_err());
    r.rename(DB, s, b"sv_nosql:set2").await.unwrap();
    assert!(r.key_info(DB, s).await.unwrap().is_none());

    // Export and import, with every type and binary data.
    r.set_ttl(DB, z, Some(5000)).await.unwrap();
    let keys = r.keys_matching(DB, "sv_nosql:*").await.unwrap();
    assert_eq!(keys.len(), 7);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("keys.json");
    let cancel = CancelToken::new();
    assert_eq!(r.export(DB, keys.clone(), &path, &cancel, |_| {}).await.unwrap(), 7);
    let dump = |keys: Vec<Vec<u8>>| async move {
        let mut out = Vec::new();
        for k in keys {
            let info = r.key_info(DB, &k).await.unwrap().unwrap();
            let content = r.read(DB, &k, info.kind, &Position::default(), 10_000, true).await.unwrap();
            let content = match content {
                Content::Hash { mut fields, .. } => {
                    fields.sort();
                    format!("{fields:?}")
                }
                other => format!("{other:?}"),
            };
            out.push((k, content, info.ttl.is_some()));
        }
        out
    };
    let before = dump(keys.clone()).await;
    assert_eq!(r.delete(DB, &keys).await.unwrap(), 7);
    let report = r.import(DB, &path, false, &cancel, |_| {}).await.unwrap();
    assert_eq!((report.written, report.skipped), (7, 0));
    assert_eq!(dump(keys.clone()).await, before);
    let report = r.import(DB, &path, false, &cancel, |_| {}).await.unwrap();
    assert_eq!((report.written, report.skipped), (0, 7));
    assert_eq!(r.import(DB, &path, true, &cancel, |_| {}).await.unwrap().written, 7);
    assert_eq!(dump(keys).await, before);
    line(r, DB, "flushdb").await.unwrap();
}

#[tokio::test]
async fn scanning_a_hundred_thousand_keys() {
    let _one = LOCK.lock().await;
    let Some(session) = open(false).await else { return };
    let r = redis_of(&session);
    line(r, DB, "flushdb").await.unwrap();
    line(
        r,
        DB,
        "eval \"for i=1,100000 do redis.call('SET', 'sv_nosql:bulk:' .. i, i) end redis.call('HSET','sv_nosql:h','a','b') return 1\" 0",
    )
    .await
    .unwrap();
    assert_eq!(r.size(DB).await.unwrap(), 100_001);
    let (total, used) = r.databases().await.unwrap();
    assert!(total >= 10);
    assert_eq!(used.get(&DB), Some(&100_001));

    let page = r.scan(DB, 0, "", None, 500).await.unwrap();
    assert!(page.keys.len() >= 500 && page.keys.len() < 3000 && page.cursor != 0, "{}", page.keys.len());
    let mut seen = std::collections::HashSet::new();
    let mut cursor = 0;
    loop {
        let page = r.scan(DB, cursor, "", None, 5000).await.unwrap();
        seen.extend(page.keys.into_iter().map(|k| k.key));
        cursor = page.cursor;
        if cursor == 0 {
            break;
        }
    }
    assert_eq!(seen.len(), 100_001);
    let hashes = r.scan(DB, 0, "sv_nosql:*", Some(KeyType::Hash), 10).await.unwrap();
    let mut found = hashes.keys.len();
    let mut cursor = hashes.cursor;
    while cursor != 0 {
        let page = r.scan(DB, cursor, "sv_nosql:*", Some(KeyType::Hash), 10).await.unwrap();
        found += page.keys.len();
        cursor = page.cursor;
    }
    assert_eq!(found, 1);
    assert_eq!(r.delete_matching(DB, "sv_nosql:bulk:*", None).await.unwrap(), 100_000);
    assert_eq!(r.size(DB).await.unwrap(), 1);
    line(r, DB, "flushdb").await.unwrap();
}

#[tokio::test]
async fn console_read_only_acl_admin_and_pubsub() {
    let _one = LOCK.lock().await;
    let Some(session) = open(false).await else { return };
    let r = redis_of(&session);
    line(r, DB, "flushdb").await.unwrap();
    assert_eq!(line(r, DB, "set sv_nosql:c \"a\\xffb\"").await.unwrap(), "OK");
    assert_eq!(line(r, DB, "get sv_nosql:c").await.unwrap(), "\"a\\xffb\"");
    assert_eq!(line(r, DB, "select 0").await.unwrap(), "selected 0");
    assert!(line(r, DB, "nosuchcommand").await.unwrap_err().contains("ERR unknown command"));
    assert!(line(r, DB, "subscribe x").await.unwrap_err().contains("Pub/Sub"));
    assert!(r.command_names().await.iter().any(|c| c == "config get"));
    assert!(session.conn().await.is_err());

    let locked = open(true).await.unwrap();
    let ro = redis_of(&locked);
    assert!(line(ro, DB, "get sv_nosql:c").await.is_ok());
    for w in ["set sv_nosql:c 1", "flushall", "config set maxmemory 0", "eval \"return 1\" 0"] {
        assert!(line(ro, DB, w).await.unwrap_err().contains("read-only"), "{w}");
    }
    assert!(ro.delete(DB, &[b"sv_nosql:c".to_vec()]).await.is_err());
    assert!(ro.edit(DB, b"sv_nosql:c", &Edit::SetString(vec![])).await.is_err());
    assert!(ro.publish(b"sv_nosql", b"x").await.is_err());
    assert!(ro.set_ttl(DB, b"sv_nosql:c", Some(5)).await.is_err());

    // A user limited by the access control list.
    let user = "sv_nosql_reader";
    r.set_acl_user(user, "reset on ~sv_nosql:* +@read +ping +info +select", Some("throwaway-9q")).await.unwrap();
    assert!(r.acl_users().await.unwrap().iter().any(|u| u.name == user && u.rules.contains("~sv_nosql:*")));
    let mut p = session.profile().clone();
    p.username = user.into();
    p.database = DB.to_string();
    let limited = Session::connect(p.clone(), Some("throwaway-9q")).await.unwrap();
    assert_eq!(redis_of(&limited).size(DB).await.map_err(|e| e.to_string()).ok(), Some(1));
    let refused = line(redis_of(&limited), DB, "set sv_nosql:c 2").await.unwrap_err();
    assert!(refused.contains("NOPERM"), "{refused}");
    assert!(redis_of(&limited).databases().await.is_ok());
    let wrong = Session::connect(p, Some("nope-nope")).await.err().expect("refused").to_string();
    assert!(wrong.contains("Cannot connect") && !wrong.contains("nope-nope"), "{wrong}");
    r.delete_acl_user(user).await.unwrap();
    assert!(!r.acl_users().await.unwrap().iter().any(|u| u.name == user));

    let info = r.server_info().await.unwrap();
    assert!(info.iter().any(|(name, fields)| name == "Server" && !fields.is_empty()));
    line(r, DB, "config set slowlog-log-slower-than 0").await.unwrap();
    line(r, DB, "get sv_nosql:c").await.unwrap();
    line(r, DB, "config set slowlog-log-slower-than 10000").await.unwrap();
    assert!(r.slow_log().await.unwrap().iter().any(|e| e.command.contains("sv_nosql:c")));
    r.reset_slow_log().await.unwrap();

    let other = r.dedicated(DB).await.unwrap();
    let clients = r.clients().await.unwrap();
    assert!(clients.len() >= 2);
    let id = |c: &Vec<(String, String)>| c.iter().find(|f| f.0 == "id").and_then(|f| f.1.parse::<u64>().ok());
    let newest = clients.iter().filter_map(id).max().unwrap();
    r.kill_client(newest).await.unwrap();
    drop(other);

    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let patterns = vec!["sv_nosql*".to_string()];
    let listening = r.subscribe(&patterns, move |m| tx.send((m.channel, m.payload)).is_ok() && false);
    let publishing = async {
        while r.publish(b"sv_nosql_channel", b"\x00hello\xff").await.unwrap() == 0 {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    };
    let (ended, ()) = tokio::join!(listening, publishing);
    ended.unwrap();
    assert_eq!(rx.recv().await.unwrap(), (b"sv_nosql_channel".to_vec(), b"\x00hello\xff".to_vec()));
    line(r, DB, "flushdb").await.unwrap();
}

/// Through a tunnel the session keeps the server's own name for display, and
/// every connection made later must still take the tunnel.
#[tokio::test]
async fn later_connections_stay_in_the_tunnel() {
    let Some(url) = std::env::var("SQLVANTA_TEST_REDIS_URL").ok().filter(|s| !s.is_empty()) else { return };
    let (p, pw) = ConnectionProfile::from_url("redis-test", &url).expect("url");
    let mut r = RedisSession::connect(p, pw.as_deref()).await.expect("connect");
    r.profile.host = "server.invalid".into();
    assert_eq!(line(&r, 7, "PING").await.as_deref(), Ok("PONG"));
    // The answer is the server's own: it was reached.
    let gone = r.read(8, b"sv_nosql_none", KeyType::String, &Position::default(), 1, false).await.err().unwrap();
    assert!(gone.to_string().contains("no longer there"), "{gone}");
}
