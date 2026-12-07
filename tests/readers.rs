//! Reads on a file database go through read-only connections beside the
//! writing one. They must see every commit that returned, and a stream
//! following the log through them must miss nothing.

use std::path::PathBuf;
use std::sync::Arc;
use tebektalk::store::{Role, Store};

fn tmp(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("tebektalk-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

#[test]
fn reads_see_each_commit_at_once() {
    let dir = tmp("readers-ryw");
    let s = Store::open(&dir.join("tebektalk.db")).unwrap();
    let ana = s.create_user("ana", "", "x", Role::Member).unwrap();
    assert_eq!(s.user_by_name("ana").unwrap().unwrap().id, ana.id);
    let token = s.create_session(ana.id).unwrap();
    assert_eq!(s.session_user(&token).unwrap().unwrap().id, ana.id);
    let ch = s.create_channel(&ana, "general", false).unwrap()["id"]
        .as_i64()
        .unwrap();
    for i in 0..300 {
        let (m, _) = s
            .post_message(&ana, ch, &format!("낱말{i} 안녕"), None)
            .unwrap();
        let id = m["id"].as_i64().unwrap();
        let newest = s.messages(&ana, ch, None, 1).unwrap();
        assert_eq!(newest[0]["id"].as_i64(), Some(id), "message {i}");
        if i % 25 == 0 {
            let found = s.search(&ana, &format!("낱말{i}"), None, None, 5).unwrap();
            assert_eq!(found.len(), 1, "search {i}");
            let state = s.state(&ana).unwrap();
            assert_eq!(state["seq"].as_i64(), Some(s.latest_seq()));
        }
    }
}

#[test]
fn a_stream_through_readers_misses_nothing_during_writes() {
    let dir = tmp("readers-stream");
    let s = Arc::new(Store::open(&dir.join("tebektalk.db")).unwrap());
    let ana = s.create_user("ana", "", "x", Role::Member).unwrap();
    let ch = s.create_channel(&ana, "general", false).unwrap()["id"]
        .as_i64()
        .unwrap();
    let start = s.state(&ana).unwrap()["seq"].as_i64().unwrap();
    const N: usize = 1200;
    let done = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let writers: Vec<_> = (0..3)
        .map(|w| {
            let (s, ana) = (s.clone(), ana.clone());
            std::thread::spawn(move || {
                for i in 0..N / 3 {
                    let (m, _) = s.post_message(&ana, ch, &format!("{w}-{i}"), None).unwrap();
                    if i % 4 == 0 {
                        s.react(&ana, m["id"].as_i64().unwrap(), "👍", true)
                            .unwrap();
                    }
                }
            })
        })
        .collect();
    // Several readers at once, each following the whole log.
    let readers: Vec<_> = (0..6)
        .map(|_| {
            let (s, ana, done) = (s.clone(), ana.clone(), done.clone());
            std::thread::spawn(move || {
                let mut cursor = start;
                let mut seen = Vec::new();
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
                // Until the writers are done and the cursor is at the end.
                loop {
                    let finished = done.load(std::sync::atomic::Ordering::SeqCst);
                    let (events, upto) = s.events_since_upto(&ana, cursor, 50).unwrap();
                    for e in &events {
                        seen.push(e["seq"].as_i64().unwrap());
                    }
                    assert!(upto >= cursor);
                    cursor = upto;
                    if finished && cursor >= s.latest_seq() {
                        break;
                    }
                    assert!(
                        std::time::Instant::now() < deadline,
                        "stream stuck at {cursor}"
                    );
                }
                seen
            })
        })
        .collect();
    for w in writers {
        w.join().unwrap();
    }
    done.store(true, std::sync::atomic::Ordering::SeqCst);
    let end = s.latest_seq();
    // N posts and N/4 reactions, each one event.
    assert_eq!(end - start, (N + N / 4) as i64);
    for r in readers {
        let seen = r.join().unwrap();
        assert_eq!(seen.len() as i64, end - start, "every event once");
        // Every event is visible to ana; numbers come without gaps or repeats.
        for (k, seq) in seen.iter().enumerate() {
            assert_eq!(*seq, start + 1 + k as i64, "event {k}");
        }
    }
}
