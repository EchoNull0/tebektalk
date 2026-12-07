//! Calls in direct messages: who may start, join and signal, and when a
//! call ends. (Media between browsers: the CI browser test.)

use serde_json::json;
use tebektalk::store::{Error, PushNote, Role, Store, User};

fn people(s: &Store, n: usize) -> Vec<User> {
    (0..n)
        .map(|i| {
            s.create_user(&format!("p{i}"), &format!("P{i}"), "x", Role::Member)
                .unwrap()
        })
        .collect()
}

fn dm(s: &Store, who: &[&User]) -> i64 {
    let others: Vec<i64> = who[1..].iter().map(|u| u.id).collect();
    s.open_dm(who[0], &others).unwrap()["id"].as_i64().unwrap()
}

#[test]
fn a_one_to_one_call_rings_is_answered_and_ends() {
    let s = Store::open_in_memory().unwrap();
    let p = people(&s, 3);
    let (a, b, outsider) = (&p[0], &p[1], &p[2]);
    let ch = dm(&s, &[a, b]);
    let general = s.create_channel(a, "general", false).unwrap()["id"]
        .as_i64()
        .unwrap();
    assert!(
        matches!(s.start_call(a, general, false), Err(Error::Invalid(_))),
        "only in DMs"
    );
    assert_eq!(
        s.start_call(outsider, ch, false).unwrap_err(),
        Error::NotFound
    );

    let since = s.latest_seq();
    let call = s.start_call(a, ch, true).unwrap();
    let id = call["id"].as_i64().unwrap();
    assert_eq!(call["active"], json!([a.id]));
    assert_eq!(call["video"], true);
    // Both people of the DM hear of it; nobody else does.
    assert_eq!(
        s.events_since(b, since, 10).unwrap()[0]["kind"],
        "call_updated"
    );
    assert!(s.events_since(outsider, since, 10).unwrap().is_empty());
    // Starting again joins the same call.
    assert_eq!(s.start_call(b, ch, false).unwrap()["id"], id);
    assert_eq!(s.join_call(b, id).unwrap()["active"], json!([a.id, b.id]));

    // Signals: only from someone in the call, only to someone of the DM.
    s.may_call_signal(a, id, b.id).unwrap();
    assert_eq!(
        s.may_call_signal(outsider, id, a.id).unwrap_err(),
        Error::Forbidden
    );
    assert_eq!(
        s.may_call_signal(a, id, outsider.id).unwrap_err(),
        Error::NotFound
    );
    assert_eq!(s.may_call_signal(a, id, a.id).unwrap_err(), Error::NotFound);

    let v = s.leave_call(a, id).unwrap();
    assert!(
        v["ended_at"].is_i64(),
        "one to one: one hangs up, it is over"
    );
    assert_eq!(v["active"], json!([]));
    assert_eq!(
        s.join_call(a, id).unwrap_err(),
        Error::Conflict("the call has ended".into())
    );
    assert!(s.may_call_signal(a, id, b.id).is_err());
}

#[test]
fn declining_a_one_to_one_call_ends_it_and_a_group_call_goes_on() {
    let s = Store::open_in_memory().unwrap();
    let p = people(&s, 6);
    let ch = dm(&s, &[&p[0], &p[1]]);
    let id = s.start_call(&p[0], ch, false).unwrap()["id"]
        .as_i64()
        .unwrap();
    let v = s.decline_call(&p[1], id).unwrap();
    assert!(v["ended_at"].is_i64());
    assert_eq!(v["declined"], json!([p[1].id]));

    let all: Vec<&User> = p.iter().collect();
    let group = dm(&s, &all);
    let id = s.start_call(&p[0], group, false).unwrap()["id"]
        .as_i64()
        .unwrap();
    assert!(
        s.decline_call(&p[1], id).unwrap()["ended_at"].is_null(),
        "others may still come"
    );
    for u in &p[2..5] {
        s.join_call(u, id).unwrap();
    }
    // At most four in a call.
    assert!(matches!(s.join_call(&p[5], id), Err(Error::Conflict(_))));
    assert_eq!(s.active_calls().unwrap().len(), 1);
    // A browser that went away is taken out by upkeep.
    s.drop_from_call(id, p[4].id).unwrap();
    s.join_call(&p[5], id).unwrap();
}

#[test]
fn the_callee_is_rung_by_notification_until_they_answer() {
    let s = Store::open_in_memory().unwrap();
    let p = people(&s, 2);
    s.add_push_sub(
        &p[1],
        "https://fcm.googleapis.com/fcm/send/x",
        "BAAA",
        "AAAA",
    )
    .ok();
    let ch = dm(&s, &[&p[0], &p[1]]);
    s.start_call(&p[0], ch, true).unwrap();
    let jobs = s.take_push_batch(10).unwrap();
    assert_eq!(jobs.len(), 1);
    match &jobs[0].note {
        PushNote::Call {
            channel_id,
            caller,
            video,
        } => {
            assert_eq!(*channel_id, ch);
            assert_eq!(caller, "P0");
            assert!(*video);
        }
        _ => panic!("a call notification"),
    }
    // Answered (or ended) before the worker gets to it: no notification.
    let id = s.start_call(&p[1], ch, true).unwrap()["id"]
        .as_i64()
        .unwrap();
    let ch2 = dm(&s, &[&p[1], &p[0]]);
    assert_eq!(ch2, ch);
    let _ = id;
    assert!(s.take_push_batch(10).unwrap().is_empty());
}

#[test]
fn turn_credentials_are_per_person_and_short_lived() {
    let s = Store::open_in_memory().unwrap();
    let p = people(&s, 2);
    // Without a relay: whatever was configured, and no expiry.
    s.set_rtc(json!({"ice_servers": [{"urls": "stun:stun.example:3478"}], "stun_port": null}));
    assert!(s.state(&p[0]).unwrap()["rtc"].get("expires").is_none());

    s.set_turn(
        tebektalk::turn::Turn::new("turn:relay.example:3478", "0123456789abcdef", 3600).unwrap(),
    );
    let before = tebektalk::util::now();
    let a = s.state(&p[0]).unwrap()["rtc"].clone();
    let b = s.rtc_for(&p[1]);
    // The fixed servers stay; the relay is added with this person's own name.
    assert_eq!(a["ice_servers"][0]["urls"], "stun:stun.example:3478");
    let (ta, tb) = (&a["ice_servers"][1], &b["ice_servers"][1]);
    let exp = a["expires"].as_i64().unwrap();
    assert!((before + 3600..=before + 3602).contains(&exp));
    assert_eq!(ta["username"], format!("{exp}:{}", p[0].id));
    assert!(
        tb["username"]
            .as_str()
            .unwrap()
            .ends_with(&format!(":{}", p[1].id))
    );
    assert_ne!(ta["credential"], tb["credential"]);
    assert_eq!(ta["urls"], json!(["turn:relay.example:3478"]));
}
