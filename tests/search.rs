//! Search: the two-character index against a plain substring check, and who
//! may find what.

use tebektalk::store::{Role, SearchQuery, Store, User, search_tokens};

fn ids(v: &[serde_json::Value]) -> Vec<i64> {
    v.iter().map(|m| m["id"].as_i64().unwrap()).collect()
}

/// Small deterministic generator (no extra dependency).
struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn pick<'a>(&mut self, v: &[&'a str]) -> &'a str {
        v[(self.next() % v.len() as u64) as usize]
    }
}

const NOUNS: &[&str] = &[
    "서버",
    "배포",
    "회의",
    "일정",
    "문서",
    "코드",
    "리뷰",
    "장애",
    "로그",
    "데이터베이스",
    "백업",
    "고객",
    "팀장",
    "회의실",
    "버전",
    "점심",
    "deploy",
    "Build",
    "API",
    "v2.1",
    "café",
    "Ünïcode",
    "k8s",
    "PR",
];
const TAILS: &[&str] = &["", "", "가", "는", "를", "에서", "으로", "도", "까지", "의"];
const ENDS: &[&str] = &[
    "확인했습니다.",
    "할게요!",
    "됐어요?",
    "부탁드려요",
    "ok",
    "😀",
    "(급함)",
];

fn words_of(body: &str) -> Vec<String> {
    body.split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(|w| w.chars().flat_map(char::to_lowercase).map(fold).collect())
        .collect()
}

/// The accent folding the index does, for the letters used here.
fn fold(c: char) -> char {
    match c {
        'é' => 'e',
        'ü' => 'u',
        'ï' => 'i',
        c => c,
    }
}

#[test]
fn index_agrees_with_a_substring_check() {
    let s = Store::open_in_memory().unwrap();
    let ana = s.create_user("ana", "", "x", Role::Member).unwrap();
    let ch = s.create_channel(&ana, "general", false).unwrap()["id"]
        .as_i64()
        .unwrap();
    let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
    let mut bodies: Vec<(i64, String)> = Vec::new();
    for _ in 0..1500 {
        let n = 1 + rng.next() % 6;
        let mut words: Vec<String> = (0..n)
            .map(|_| format!("{}{}", rng.pick(NOUNS), rng.pick(TAILS)))
            .collect();
        words.push(rng.pick(ENDS).to_string());
        let body = words.join(" ");
        let (m, _) = s.post_message(&ana, ch, &body, None).unwrap();
        bodies.push((m["id"].as_i64().unwrap(), body));
        // Background upkeep runs between posts, a step at a time.
        if bodies.len().is_multiple_of(40) {
            s.search_merge_step(8).unwrap();
        }
    }
    // Some edits and deletions: the index must follow them.
    for i in (0..bodies.len()).step_by(7) {
        let id = bodies[i].0;
        if i % 2 == 0 {
            let body = format!("고쳐 쓴 {}", bodies[i].1);
            s.edit_message(&ana, id, &body).unwrap();
            bodies[i].1 = body;
        } else {
            s.delete_message(&ana, id).unwrap();
            bodies[i].1.clear();
        }
    }
    // Half the queries on a partly merged index, half after upkeep is done.
    let mut steps = 0;
    let mut checked = 0;
    for round in 0..400 {
        if round == 200 {
            while s.search_merge_step(32).unwrap() {
                steps += 1;
            }
            assert!(steps > 0, "upkeep found nothing to merge");
            assert!(!s.search_merge_step(32).unwrap());
        }
        // A substring of 2-5 characters from a word of some message.
        let (_, body) = &bodies[(rng.next() % bodies.len() as u64) as usize];
        let words = words_of(body);
        let Some(w) = words.get((rng.next() % words.len().max(1) as u64) as usize) else {
            continue;
        };
        let cs: Vec<char> = w.chars().collect();
        if cs.len() < 2 {
            continue;
        }
        let len = 2 + (rng.next() as usize) % (cs.len() - 1).min(4);
        let start = (rng.next() as usize) % (cs.len() - len + 1);
        let term: String = cs[start..start + len].iter().collect();
        let folded: String = term.chars().map(fold).collect();
        let mut want: Vec<i64> = bodies
            .iter()
            .filter(|(_, b)| words_of(b).iter().any(|w| w.contains(&folded)))
            .map(|(id, _)| *id)
            .collect();
        want.reverse();
        want.truncate(100);
        let got = ids(&s.search(&ana, &term, None, None, 100).unwrap());
        assert_eq!(got, want, "term {term:?}");
        // Upper-case input finds the same.
        let upper = ids(&s
            .search(&ana, &term.to_uppercase(), None, None, 100)
            .unwrap());
        assert_eq!(upper, want, "term {:?}", term.to_uppercase());
        checked += 1;
    }
    assert!(checked > 300);
}

#[test]
fn korean_words_are_found_inside_longer_forms() {
    let s = Store::open_in_memory().unwrap();
    let ana = s.create_user("ana", "", "x", Role::Member).unwrap();
    let ch = s.create_channel(&ana, "general", false).unwrap()["id"]
        .as_i64()
        .unwrap();
    let post = |b: &str| {
        s.post_message(&ana, ch, b, None).unwrap().0["id"]
            .as_i64()
            .unwrap()
    };
    let a = post("서버가 또 죽었어요");
    let b = post("회의실에서 서버 이야기를 했습니다");
    let c = post("팀장님께 보고드림");
    let d = post("새 버전 v2.1 배포, café 예약");
    let find = |q: &str| ids(&s.search(&ana, q, None, None, 50).unwrap());
    assert_eq!(find("서버"), [b, a]);
    assert_eq!(find("서버가"), [a]);
    assert_eq!(find("회의실"), [b]);
    assert_eq!(find("팀장"), [c]);
    assert_eq!(find("서버 회의"), [b], "every term must match");
    assert_eq!(find("v2.1"), [d]);
    assert_eq!(find("CAFÉ"), [d]);
    assert_eq!(find("cafe"), [d], "accents are folded");
    // A one-character term narrows the others' results.
    assert_eq!(find("서버 또"), [a]);
    assert!(
        s.search(&ana, "또", None, None, 50).is_err(),
        "one character alone"
    );
    assert!(s.search(&ana, "   ", None, None, 50).is_err());
    assert!(s.search(&ana, &"가".repeat(201), None, None, 50).is_err());
    // Punctuation and FTS syntax are plain text, not operators.
    assert_eq!(find("\"서버\" OR NEAR(x)"), Vec::<i64>::new());
    assert_eq!(find("서버*"), [b, a]);
    // Paging with `before`.
    assert_eq!(
        ids(&s.search(&ana, "서버", None, Some(b), 50).unwrap()),
        [a]
    );
    // Punctuation is not searched: a term of only punctuation is dropped.
    assert_eq!(find("서버 %"), find("서버"));
    assert_eq!(find("서버 _"), find("서버"));
}

#[test]
fn search_sees_only_what_the_reader_may_read() {
    let s = Store::open_in_memory().unwrap();
    let ana = s.create_user("ana", "", "x", Role::Admin).unwrap();
    let ben = s.create_user("ben", "", "x", Role::Member).unwrap();
    let gus: User = s.create_user("gus", "", "x", Role::Guest).unwrap();
    let id = |v: serde_json::Value| v["id"].as_i64().unwrap();
    let public = id(s.create_channel(&ana, "general", false).unwrap());
    let secret = id(s.create_channel(&ana, "secret", true).unwrap());
    let dm = id(s.open_dm(&ana, &[ben.id]).unwrap());
    let p = s
        .post_message(&ana, public, "예산 공개 채널", None)
        .unwrap()
        .0;
    let x = s
        .post_message(&ana, secret, "예산 비밀 채널", None)
        .unwrap()
        .0;
    let d = s
        .post_message(&ana, dm, "예산 개인 메시지", None)
        .unwrap()
        .0;
    let find = |u: &User| ids(&s.search(u, "예산", None, None, 50).unwrap());
    assert_eq!(find(&ana), [id(d.clone()), id(x.clone()), id(p.clone())]);
    assert_eq!(
        find(&ben),
        [id(d), id(p.clone())],
        "public without joining, own DM, not the private channel"
    );
    assert_eq!(
        find(&gus),
        Vec::<i64>::new(),
        "a guest sees only channels they were added to"
    );
    s.add_member(&ana, public, gus.id).unwrap();
    assert_eq!(find(&gus), [id(p.clone())]);
    // Filtering by a channel one may not read is "not found", as elsewhere.
    assert!(s.search(&ben, "예산", Some(secret), None, 50).is_err());
    assert_eq!(
        ids(&s.search(&ben, "예산", Some(public), None, 50).unwrap()),
        [id(p)]
    );
    // Leaving a private channel ends finding its messages.
    s.add_member(&ana, secret, ben.id).unwrap();
    assert_eq!(find(&ben).len(), 3);
    s.remove_member(&ben, secret, ben.id).unwrap();
    assert_eq!(find(&ben).len(), 2);
    let _ = x;
}

#[test]
fn tokens_and_query_parsing() {
    assert_eq!(search_tokens("서버가 OK, a"), ["서버", "버가", "ok", "a"]);
    assert_eq!(search_tokens("..."), Vec::<String>::new());
    let q = SearchQuery::parse("서버가 또 \"x").unwrap();
    assert_eq!(q.fts, "\"서버 버가\"");
    assert_eq!(q.short, ["또", "x"]);
}

#[test]
fn deleted_and_edited_text_leaves_the_index() {
    let dir = std::env::temp_dir().join(format!("tebektalk-search-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("t.db");
    let s = Store::open(&path).unwrap();
    let ana = s.create_user("ana", "", "x", Role::Member).unwrap();
    let ch = s.create_channel(&ana, "general", false).unwrap()["id"]
        .as_i64()
        .unwrap();
    let a = s
        .post_message(&ana, ch, "비밀번호는 hunter2", None)
        .unwrap()
        .0["id"]
        .as_i64()
        .unwrap();
    let b = s.post_message(&ana, ch, "주소는 서울시청", None).unwrap().0["id"]
        .as_i64()
        .unwrap();
    s.delete_message(&ana, a).unwrap();
    s.edit_message(&ana, b, "주소는 나중에").unwrap();
    // Looked up in the index itself, not through `search` (which also
    // skips deleted messages).
    let raw = rusqlite::Connection::open(&path).unwrap();
    let hits = |q: &str| -> i64 {
        raw.query_row(
            "SELECT count(*) FROM search WHERE search MATCH ?1",
            [q],
            |r| r.get(0),
        )
        .unwrap()
    };
    assert_eq!(hits("\"비밀\""), 0);
    assert_eq!(hits("\"hu un nt te er r2\""), 0);
    assert_eq!(hits("\"서울\""), 0);
    assert_eq!(hits("\"나중\""), 1);
    drop(s);
    let _ = std::fs::remove_dir_all(&dir);
}
