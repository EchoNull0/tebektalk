//! The event log and positions survive a restart of the process.

use tebektalk::store::{Role, Store};

#[test]
fn seq_continues_and_resume_works_after_reopen() {
    let dir = std::env::temp_dir().join(format!("tebektalk-restart-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("t.db");
    let (ana, ch, before) = {
        let s = Store::open(&path).unwrap();
        let ana = s.create_user("ana", "", "x", Role::Member).unwrap();
        let ch = s.create_channel(&ana, "general", false).unwrap()["id"]
            .as_i64()
            .unwrap();
        s.post_message(&ana, ch, "one", Some("n1")).unwrap();
        (ana, ch, s.latest_seq())
    };
    let s = Store::open(&path).unwrap();
    assert_eq!(s.latest_seq(), before);
    // The nonce is remembered across the restart.
    let (_, created) = s.post_message(&ana, ch, "one", Some("n1")).unwrap();
    assert!(!created);
    let (m, _) = s.post_message(&ana, ch, "two", None).unwrap();
    assert!(m["seq"].as_i64().unwrap() > before);
    let ev = s.events_since(&ana, before, 10).unwrap();
    assert_eq!(ev.len(), 1);
    assert_eq!(ev[0]["data"]["body"], "two");
    // Pruning everything keeps the high-water mark: no seq is ever reused.
    let top = s.latest_seq();
    s.prune_events(top).unwrap();
    drop(s);
    let s = Store::open(&path).unwrap();
    assert_eq!(s.latest_seq(), top);
    let (m, _) = s.post_message(&ana, ch, "three", None).unwrap();
    assert_eq!(m["seq"].as_i64().unwrap(), top + 1);
    let _ = std::fs::remove_dir_all(&dir);
}
