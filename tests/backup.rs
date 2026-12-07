//! Backups taken while the server writes, and restoring one.

use std::path::PathBuf;
use std::process::Command;
use std::sync::Arc;
use tebektalk::store::{Role, Store};

fn tmp(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("tebektalk-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    d
}

#[test]
fn a_backup_taken_during_writes_is_consistent() {
    let dir = tmp("bk-live");
    std::fs::create_dir_all(&dir).unwrap();
    let s = Arc::new(Store::open(&dir.join("tebektalk.db")).unwrap());
    let ana = s.create_user("ana", "", "x", Role::Member).unwrap();
    let ch = s.create_channel(&ana, "general", false).unwrap()["id"]
        .as_i64()
        .unwrap();
    let writer = {
        let (s, ana) = (s.clone(), ana.clone());
        std::thread::spawn(move || {
            for i in 0..1500 {
                let (m, _) = s
                    .post_message(&ana, ch, &format!("메시지 {i}"), None)
                    .unwrap();
                if i % 3 == 0 {
                    s.post(&ana, ch, m["id"].as_i64(), &format!("답글 {i}"), None, &[])
                        .unwrap();
                }
            }
        })
    };
    std::thread::sleep(std::time::Duration::from_millis(150));
    let copy = dir.join("backup.db");
    s.backup_to(&copy).unwrap();
    writer.join().unwrap();
    assert!(s.backup_to(&copy).is_err(), "never overwrites");

    let b = Store::open(&copy).unwrap();
    let c = rusqlite::Connection::open(&copy).unwrap();
    let ok: String = c
        .query_row("PRAGMA integrity_check", [], |r| r.get(0))
        .unwrap();
    assert_eq!(ok, "ok");
    let n: i64 = c
        .query_row("SELECT count(*) FROM messages", [], |r| r.get(0))
        .unwrap();
    assert!(n > 0 && n < 2000, "a snapshot from the middle: {n}");
    // Every reply's thread is there, and every message has its event.
    let orphans: i64 = c
        .query_row(
            "SELECT count(*) FROM messages m WHERE thread_root IS NOT NULL
             AND NOT EXISTS (SELECT 1 FROM messages r WHERE r.id = m.thread_root)",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(orphans, 0);
    let missing: i64 = c
        .query_row(
            "SELECT count(*) FROM messages m WHERE NOT EXISTS (SELECT 1 FROM events e WHERE e.seq = m.seq)",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(missing, 0);
    // Search works in the copy.
    let ana_b = b.user_by_name("ana").unwrap().unwrap();
    assert!(
        !b.search(&ana_b, "메시지", None, None, 5)
            .unwrap()
            .is_empty()
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn after_a_restore_every_client_starts_over() {
    let s = Store::open_in_memory().unwrap();
    let ana = s.create_user("ana", "", "x", Role::Member).unwrap();
    let ch = s.create_channel(&ana, "general", false).unwrap()["id"]
        .as_i64()
        .unwrap();
    for i in 0..5 {
        s.post_message(&ana, ch, &format!("m{i}"), None).unwrap();
    }
    let backup_seq = s.latest_seq();
    // (Clients saw later events on the server that was lost.)
    let seen_before = backup_seq + 7;
    let jump = s.after_restore().unwrap();
    assert!(jump > seen_before + 1000);
    assert_eq!(s.latest_seq(), jump);
    for since in [0, backup_seq, seen_before, jump - 1] {
        assert!(
            s.events_since(&ana, since, 10).is_err(),
            "since {since} must resync"
        );
    }
    assert_eq!(s.events_since(&ana, jump, 10).unwrap().len(), 0);
    s.post_message(&ana, ch, "after", None).unwrap();
    let ev = s.events_since(&ana, jump, 10).unwrap();
    assert_eq!(ev.len(), 1);
    assert!(ev[0]["seq"].as_i64().unwrap() > jump);
    // The messages themselves are all there.
    assert_eq!(s.messages(&ana, ch, None, 50).unwrap().len(), 6);
    // A second restore jumps again.
    assert!(s.after_restore().unwrap() > jump);
}

#[test]
fn backup_and_restore_commands() {
    let bin = env!("CARGO_BIN_EXE_tebektalk");
    let base = tmp("bk-cli");
    std::fs::create_dir_all(&base).unwrap();
    let data = base.join("data");
    let run = |args: &[&str], stdin: &str| {
        use std::io::Write;
        let mut c = Command::new(bin)
            .args(args)
            .arg("--data")
            .arg(&data)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        c.stdin.take().unwrap().write_all(stdin.as_bytes()).unwrap();
        let o = c.wait_with_output().unwrap();
        (
            o.status.success(),
            String::from_utf8_lossy(&o.stdout).to_string() + &String::from_utf8_lossy(&o.stderr),
        )
    };
    assert!(run(&["user", "add", "ana"], "password-123\n").0);
    std::fs::create_dir_all(data.join("files/ab")).unwrap();
    std::fs::write(data.join("files/ab/blob"), b"file bytes").unwrap();
    let bk = base.join("bk1");
    let (ok, out) = run(&["backup", bk.to_str().unwrap()], "");
    assert!(ok, "{out}");
    assert!(out.contains("1 files"), "{out}");
    assert!(
        !run(&["backup", bk.to_str().unwrap()], "").0,
        "refuses an existing directory"
    );
    // Later change, then restore the backup.
    assert!(run(&["user", "add", "ben"], "password-123\n").0);
    let (ok, out) = run(&["restore", bk.to_str().unwrap()], "");
    assert!(ok, "{out}");
    assert!(out.contains("before-restore"), "{out}");
    let s = Store::open(&data.join("tebektalk.db")).unwrap();
    assert!(s.user_by_name("ana").unwrap().is_some());
    assert!(
        s.user_by_name("ben").unwrap().is_none(),
        "back to the backup"
    );
    assert_eq!(
        std::fs::read(data.join("files/ab/blob")).unwrap(),
        b"file bytes"
    );
    assert!(s.latest_seq() >= tebektalk::store::RESTORE_GAP);
    // The data from before the restore is kept, not deleted.
    let aside = std::fs::read_dir(&base)
        .unwrap()
        .filter_map(|e| e.ok())
        .find(|e| {
            e.file_name()
                .to_string_lossy()
                .starts_with("data.before-restore-")
        });
    assert!(aside.is_some());
    let _ = std::fs::remove_dir_all(&base);
}
