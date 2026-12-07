//! Databases made by earlier public versions (tests/fixtures/db-vN.sqlite,
//! made with tools/make-old-db.py) open in this one with nothing lost.

use serde_json::Value;
use std::path::PathBuf;
use tebektalk::store::{SCHEMA_VERSION, Store};

fn open_copy(fixture: &str) -> (Store, PathBuf) {
    let src = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(fixture);
    let dir = std::env::temp_dir().join(format!("tebektalk-up-{fixture}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let db = dir.join("tebektalk.db");
    std::fs::copy(src, &db).unwrap();
    (Store::open(&db).unwrap(), dir)
}

fn version(dir: &std::path::Path) -> i64 {
    let c = rusqlite::Connection::open(dir.join("tebektalk.db")).unwrap();
    c.query_row(
        "SELECT value FROM meta WHERE key = 'schema_version'",
        [],
        |r| r.get::<_, String>(0),
    )
    .unwrap()
    .parse()
    .unwrap()
}

fn bodies(v: &[Value]) -> Vec<String> {
    v.iter()
        .map(|m| m["body"].as_str().unwrap().to_string())
        .collect()
}

fn common(s: &Store, dir: &std::path::Path) {
    assert_eq!(version(dir), SCHEMA_VERSION);
    // Passwords still work.
    let (ana, hash) = s.user_for_login("ana").unwrap().unwrap();
    assert!(tebektalk::auth::verify_password(
        "password-123",
        Some(&hash)
    ));
    let ben = s.user_by_name("ben").unwrap().unwrap();
    assert_eq!(ana.display_name, "Ana Kim");
    let st = s.state(&ben).unwrap();
    let chans = st["channels"].as_array().unwrap();
    let general = chans.iter().find(|c| c["name"] == "general").unwrap()["id"]
        .as_i64()
        .unwrap();
    let all = bodies(&s.messages(&ben, general, None, 50).unwrap());
    assert!(
        all.contains(&"회의록 공유합니다 @ben".to_string()),
        "{all:?}"
    );
    assert!(all.contains(&"확인했어요".to_string()));
    // Private channel: ana only.
    let plans = s.state(&ana).unwrap()["channels"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["name"] == "plans")
        .unwrap()["id"]
        .as_i64()
        .unwrap();
    assert_eq!(
        bodies(&s.messages(&ana, plans, None, 50).unwrap()),
        ["비공개 계획"]
    );
    assert!(s.messages(&ben, plans, None, 50).is_err());
    let dm = chans.iter().find(|c| c["kind"] == "dm").unwrap()["id"]
        .as_i64()
        .unwrap();
    assert_eq!(
        bodies(&s.messages(&ben, dm, None, 50).unwrap()),
        ["둘만의 대화"]
    );
    // Old messages are searchable, new ones can be written and streamed.
    assert_eq!(s.search(&ben, "회의록", None, None, 10).unwrap().len(), 1);
    let since = s.latest_seq();
    s.post_message(&ben, general, "업그레이드 뒤 글", None)
        .unwrap();
    assert_eq!(s.events_since(&ben, since, 10).unwrap().len(), 1);
    assert_eq!(
        s.search(&ana, "업그레이드", None, None, 10).unwrap().len(),
        1
    );
}

#[test]
fn a_v1_database_opens_with_nothing_lost() {
    let (s, dir) = open_copy("db-v1.sqlite");
    common(&s, &dir);
    drop(s);
    // Opening again changes nothing.
    let s = Store::open(&dir.join("tebektalk.db")).unwrap();
    assert_eq!(version(&dir), SCHEMA_VERSION);
    drop(s);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_v9_database_opens_with_nothing_lost() {
    let (s, dir) = open_copy("db-v9.sqlite");
    let ben = s.user_by_name("ben").unwrap().unwrap();
    let st = s.state(&ben).unwrap();
    let g = st["channels"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["name"] == "general")
        .unwrap()
        .clone();
    let msgs = s
        .messages(&ben, g["id"].as_i64().unwrap(), None, 50)
        .unwrap();
    let first = msgs
        .iter()
        .find(|m| m["body"] == "회의록 공유합니다 @ben")
        .unwrap();
    assert_eq!(first["reply_count"], 1);
    assert_eq!(first["reactions"][0]["emoji"], "👍");
    let t = s.thread(&ben, first["id"].as_i64().unwrap()).unwrap();
    assert_eq!(bodies(t["replies"].as_array().unwrap()), ["스레드 답글"]);
    let edited = msgs.iter().find(|m| m["body"] == "고친 뒤").unwrap();
    assert!(edited["edited_at"].is_i64());
    // Ben's read position survived (his own reply moved it there).
    assert_eq!(g["last_read"], t["replies"][0]["id"]);
    common(&s, &dir);
    let _ = std::fs::remove_dir_all(&dir);
}
