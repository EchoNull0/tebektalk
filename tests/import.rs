//! Importing Slack and Mattermost exports (fixtures in tests/fixtures).

use serde_json::{Value, json};
use std::path::Path;
use tebektalk::store::{Role, Store, User};

fn fixture(p: &str) -> std::path::PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(p)
}

fn user(s: &Store, name: &str) -> User {
    s.user_by_name(name)
        .unwrap()
        .unwrap_or_else(|| panic!("no user {name}"))
}

fn channel_id(s: &Store, who: &User, title: impl Fn(&Value) -> bool) -> i64 {
    let st = s.state(who).unwrap();
    st["channels"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| title(c))
        .unwrap_or_else(|| panic!("channel not found in {}", st["channels"]))["id"]
        .as_i64()
        .unwrap()
}

fn bodies(v: &[Value]) -> Vec<String> {
    v.iter()
        .map(|m| m["body"].as_str().unwrap().to_string())
        .collect()
}

#[test]
fn a_slack_export_comes_in_whole() {
    let s = Store::open_in_memory().unwrap();
    // Someone already here with an exported person's name is joined, not doubled.
    s.create_user("admin", "Admin", "x", Role::Admin).unwrap();
    let imp = tebektalk::import::slack(&fixture("slack-export")).unwrap();
    let r = s.import(&imp).unwrap();
    assert_eq!((r.users_created, r.users_matched), (3, 1), "{r:?}");
    assert_eq!(r.channels_created, 3, "{r:?}");
    assert_eq!(r.messages, 6, "the join notice is left out: {r:?}");
    assert_eq!(r.replies_without_parent, 0);

    let ana = user(&s, "ana");
    let ben = user(&s, "ben.lee");
    assert_eq!(ben.display_name, "benny");
    assert!(
        s.user_by_name("cy").unwrap().is_none() || {
            // deactivated in Slack: present but cannot sign in or be seen
            s.user_for_login("cy").unwrap().is_none()
        }
    );

    let general = channel_id(&s, &ana, |c| c["name"] == "general");
    let mut msgs = s.messages(&ana, general, None, 50).unwrap();
    msgs.reverse(); // newest first → oldest first
    let b = bodies(&msgs);
    assert_eq!(b[0], "회의록 공유합니다 @ben.lee & @channel", "{b:?}");
    assert_eq!(b[1], "예전 사람의 글");
    assert_eq!(b[2], "[files not imported: 계획.pdf]");
    assert_eq!(
        msgs[0]["created_at"], 1_699_990_001_000i64,
        "original time kept"
    );
    assert_eq!(msgs[1]["edited_at"], 1_699_990_020_000i64);
    assert_eq!(msgs[0]["reply_count"], 1);
    assert_eq!(
        msgs[0]["reactions"],
        json!([{"emoji": "👍", "users": [ben.id, user(&s, "admin").id]},
               {"emoji": ":party_parrot:", "users": [ben.id]}])
    );
    let thread = s.thread(&ana, msgs[0]["id"].as_i64().unwrap()).unwrap();
    assert_eq!(
        bodies(thread["replies"].as_array().unwrap()),
        ["확인했어요 문서 (https://docs.example/x)"]
    );

    // Mentions work as if written here; history counts as read.
    let st = s.state(&ben).unwrap();
    let g = st["channels"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["id"] == general)
        .unwrap();
    assert_eq!(
        (g["unread"].as_i64(), g["mentions"].as_i64()),
        (Some(0), Some(0)),
        "{g}"
    );

    // Private channel and the direct message keep their people.
    let plans = channel_id(&s, &ben, |c| c["name"] == "plans");
    assert_eq!(
        bodies(&s.messages(&ben, plans, None, 50).unwrap()),
        ["비공개 계획"]
    );
    assert!(
        s.messages(&user(&s, "admin"), plans, None, 50).is_err(),
        "not a member"
    );
    let dm = channel_id(&s, &ana, |c| c["kind"] == "dm");
    assert_eq!(
        bodies(&s.messages(&ben, dm, None, 50).unwrap()),
        ["둘만의 대화"]
    );

    // Search finds imported Korean text.
    let found = s.search(&ana, "회의록", None, None, 10).unwrap();
    assert_eq!(found.len(), 1);
}

#[test]
fn a_mattermost_export_comes_in_whole() {
    let s = Store::open_in_memory().unwrap();
    let imp = tebektalk::import::mattermost(&fixture("mattermost.jsonl")).unwrap();
    let r = s.import(&imp).unwrap();
    assert_eq!(r.users_created, 3, "{r:?}");
    assert_eq!(r.messages, 5, "{r:?}");
    let mina = user(&s, "mina");
    let joon = user(&s, "joon");
    assert_eq!(mina.display_name, "Mina Park");
    assert_eq!(joon.display_name, "Joon");
    // Same channel name in two teams: kept apart.
    let dev = channel_id(&s, &mina, |c| c["name"] == "dev-town-square");
    let sales = channel_id(&s, &mina, |c| c["name"] == "sales-town-square");
    assert_ne!(dev, sales);
    let msgs = s.messages(&joon, dev, None, 50).unwrap();
    assert_eq!(bodies(&msgs), ["배포 일정 공유 @joon"]);
    assert_eq!(
        msgs[0]["reactions"],
        json!([{"emoji": "👍", "users": [joon.id]}])
    );
    let thread = s.thread(&joon, msgs[0]["id"].as_i64().unwrap()).unwrap();
    assert_eq!(bodies(thread["replies"].as_array().unwrap()), ["좋아요"]);
    let private = channel_id(&s, &joon, |c| c["name"] == "secret-project");
    assert_eq!(
        s.state(&joon).unwrap()["channels"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["id"] == private)
            .unwrap()["kind"],
        "private"
    );
    assert!(s.messages(&joon, private, None, 50).unwrap()[0]["edited_at"].is_i64());
    let dm = channel_id(&s, &joon, |c| c["kind"] == "dm");
    assert_eq!(
        bodies(&s.messages(&mina, dm, None, 50).unwrap()),
        ["개인 메시지"]
    );
    assert!(
        s.user_for_login("gone").unwrap().is_none(),
        "deactivated stays out"
    );
}

#[test]
fn imported_people_are_claimed_by_their_company_sign_in() {
    let s = Store::open_in_memory().unwrap();
    s.import(&tebektalk::import::slack(&fixture("slack-export")).unwrap())
        .unwrap();
    let iss = "https://id.example.com";
    let ana = user(&s, "ana");
    // An unverified e-mail does not claim anyone; a new account is made.
    let other = s
        .oidc_user(iss, &json!({"sub": "x1", "email": "ana@example.com", "email_verified": false, "preferred_username": "anna"}))
        .unwrap();
    assert_ne!(other.id, ana.id);
    // A verified e-mail does (case does not matter).
    let got = s
        .oidc_user(iss, &json!({"sub": "s-ana", "email": "ANA@example.com", "email_verified": true, "preferred_username": "akim"}))
        .unwrap();
    assert_eq!(got.id, ana.id);
    // Claimed once: the same person again comes through the link; nobody
    // else can claim ana now.
    assert_eq!(
        s.oidc_user(iss, &json!({"sub": "s-ana"})).unwrap().id,
        ana.id
    );
    let third = s
        .oidc_user(iss, &json!({"sub": "s-3", "preferred_username": "ana"}))
        .unwrap();
    assert_ne!(third.id, ana.id);
    // By user name, when no e-mail matches.
    let ben = user(&s, "ben.lee");
    let got = s
        .oidc_user(
            iss,
            &json!({"sub": "s-ben", "preferred_username": "Ben.Lee"}),
        )
        .unwrap();
    assert_eq!(got.id, ben.id);
    // A deactivated person is not claimed.
    let cy = s
        .oidc_user(iss, &json!({"sub": "s-cy", "preferred_username": "cy"}))
        .unwrap();
    assert_ne!(cy.name, "cy");
    // A password set by an admin also ends the claim.
    let admin = s.create_user("boss", "", "x", Role::Admin).unwrap();
    let _ = admin;
    let hash = tebektalk::auth::hash_password("password-123").unwrap();
    s.import(&tebektalk::import::mattermost(&fixture("mattermost.jsonl")).unwrap())
        .unwrap();
    s.set_password("mina", &hash).unwrap();
    let (u, h) = s.user_for_login("mina").unwrap().unwrap();
    assert!(tebektalk::auth::verify_password("password-123", Some(&h)));
    let not_mina = s
        .oidc_user(
            iss,
            &json!({"sub": "s-m", "email": "mina@example.com", "email_verified": true}),
        )
        .unwrap();
    assert_ne!(not_mina.id, u.id);
}

#[test]
fn people_without_a_password_cannot_sign_in_with_one() {
    let s = Store::open_in_memory().unwrap();
    s.import(&tebektalk::import::slack(&fixture("slack-export")).unwrap())
        .unwrap();
    let (_, h) = s.user_for_login("ana").unwrap().unwrap();
    assert!(!tebektalk::auth::verify_password("", Some(&h)));
    assert!(!tebektalk::auth::verify_password("anything", Some(&h)));
}
