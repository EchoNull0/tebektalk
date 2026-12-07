//! Short reads while long ones run: how long a history page and a post take
//! while other threads keep taking backups and searching a big database.
//!
//! usage: cargo run --release --example contend -- DB [seconds]
//!   DB       an existing database with history (e.g. one `load` left behind)
//!
//! Without separate read connections every one of these waits for the whole
//! backup or search in front of it.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use tebektalk::store::Store;

fn report(name: &str, mut v: Vec<f64>) {
    v.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let at = |p: f64| v[((v.len() - 1) as f64 * p) as usize];
    println!(
        "{name}: p50 {:.1} ms, p99 {:.1} ms, max {:.1} ms (n={})",
        at(0.5),
        at(0.99),
        v[v.len() - 1],
        v.len()
    );
}

fn main() {
    let db = std::env::args().nth(1).expect("DB");
    let secs: u64 = std::env::args()
        .nth(2)
        .map(|s| s.parse().expect("seconds"))
        .unwrap_or(10);
    let s = Arc::new(Store::open(std::path::Path::new(&db)).expect("open"));
    let ana = s.user(1).expect("user 1");
    let ch = s.state(&ana).unwrap()["channels"][0]["id"]
        .as_i64()
        .unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let dir = std::env::temp_dir().join(format!("tebektalk-contend-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let mut long = Vec::new();
    {
        let (s, stop, dir) = (s.clone(), stop.clone(), dir.clone());
        long.push(std::thread::spawn(move || {
            let mut n = 0;
            while !stop.load(Ordering::Relaxed) {
                let f = dir.join(format!("b{n}.db"));
                s.backup_to(&f).unwrap();
                std::fs::remove_file(&f).unwrap();
                n += 1;
            }
            println!("backups: {n}");
        }));
    }
    {
        let (s, stop, ana) = (s.clone(), stop.clone(), ana.clone());
        long.push(std::thread::spawn(move || {
            let mut n = 0;
            while !stop.load(Ordering::Relaxed) {
                s.search(&ana, "회의", None, None, 100).unwrap();
                n += 1;
            }
            println!("searches: {n}");
        }));
    }
    let (mut page, mut post) = (Vec::new(), Vec::new());
    let end = Instant::now() + Duration::from_secs(secs);
    while Instant::now() < end {
        let t = Instant::now();
        s.messages(&ana, ch, None, 50).unwrap();
        page.push(t.elapsed().as_secs_f64() * 1000.0);
        let t = Instant::now();
        s.post_message(&ana, ch, "contend", None).unwrap();
        post.push(t.elapsed().as_secs_f64() * 1000.0);
        std::thread::sleep(Duration::from_millis(20));
    }
    stop.store(true, Ordering::Relaxed);
    for t in long {
        t.join().unwrap();
    }
    let _ = std::fs::remove_dir_all(&dir);
    report("history page", page);
    report("post", post);
}
