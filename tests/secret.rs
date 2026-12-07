//! Secret chats on the server side: who may do what, who is told, and that
//! notifications carry nothing. (Encryption itself: tests/e2ee.test.mjs;
//! browser code against the real server: tools/secret-chat-test.mjs.)

use base64::Engine;
use p256::ecdsa::signature::Signer;
use p256::elliptic_curve::sec1::ToSec1Point;
use serde_json::{Value, json};
use tebektalk::store::{Error, PushNote, Role, Store, User};

const B64: base64::engine::GeneralPurpose = base64::engine::general_purpose::STANDARD;

fn random_scalar() -> [u8; 32] {
    loop {
        let mut b = [0u8; 32];
        getrandom::fill(&mut b).unwrap();
        if p256::SecretKey::from_slice(&b).is_ok() {
            return b;
        }
    }
}

fn point() -> Vec<u8> {
    let k = p256::SecretKey::from_slice(&random_scalar()).unwrap();
    k.public_key().to_sec1_point(false).as_bytes().to_vec()
}

/// A device bundle as web/e2ee.js makes it, with prekey ids from `first`.
fn bundle(opks: std::ops::Range<i64>) -> Value {
    let sk = p256::ecdsa::SigningKey::from_slice(&random_scalar()).unwrap();
    let sk_pub = p256::PublicKey::from(sk.verifying_key())
        .to_sec1_point(false)
        .as_bytes()
        .to_vec();
    let ik = point();
    let sign = |m: &[u8]| -> String {
        let s: p256::ecdsa::Signature = sk.sign(m);
        B64.encode(s.to_bytes())
    };
    let spk = point();
    let mut spk_msg = b"tebektalk e2ee v1 signed prekey".to_vec();
    spk_msg.extend_from_slice(&1u32.to_be_bytes());
    spk_msg.extend_from_slice(&ik);
    spk_msg.extend_from_slice(&spk);
    let mut ik_msg = b"tebektalk e2ee v1 identity".to_vec();
    ik_msg.extend_from_slice(&ik);
    json!({
        "label": "test",
        "ik": B64.encode(&ik), "sk": B64.encode(&sk_pub), "ik_sig": sign(&ik_msg),
        "spk": {"id": 1, "pub": B64.encode(&spk), "sig": sign(&spk_msg)},
        "opks": opks.map(|id| json!({"id": id, "pub": B64.encode(point())})).collect::<Vec<_>>(),
    })
}

fn user(s: &Store, name: &str, role: Role) -> User {
    s.create_user(name, "", "x", role).unwrap()
}

fn kinds_for(s: &Store, u: &User, since: i64) -> Vec<(String, Value)> {
    s.events_since(u, since, 500)
        .unwrap()
        .into_iter()
        .map(|e| (e["kind"].as_str().unwrap().to_string(), e["data"].clone()))
        .collect()
}

#[test]
fn only_the_two_people_hear_of_a_secret_chat_and_nothing_readable_is_kept() {
    let s = Store::open_in_memory().unwrap();
    let ana = user(&s, "ana", Role::Member);
    let ben = user(&s, "ben", Role::Member);
    let eve = user(&s, "eve", Role::Admin);
    let da = s.add_secret_device(&ana, &bundle(1..3)).unwrap()["id"]
        .as_i64()
        .unwrap();
    let db = s.add_secret_device(&ben, &bundle(1..3)).unwrap()["id"]
        .as_i64()
        .unwrap();
    let start = s.latest_seq();
    let v = s.start_secret_chat(&ana, da, db).unwrap();
    let chat = v["chat"]["id"].as_i64().unwrap();
    assert_eq!(v["bundle"]["opks"].as_array().unwrap().len(), 1);
    let sent = s
        .send_secret(&ana, chat, da, &json!({"v": 1, "h": "AA==", "c": "AA=="}))
        .unwrap();

    let ben_sees = kinds_for(&s, &ben, start);
    assert_eq!(ben_sees[0].0, "secret_chat_started");
    assert_eq!(ben_sees[1].0, "secret_message");
    assert_eq!(ben_sees[1].1["id"], sent["id"]);
    assert!(
        ben_sees[1].1.get("data").is_none(),
        "the event only says something waits"
    );
    let ana_sees = kinds_for(&s, &ana, start);
    assert_eq!(
        ana_sees.len(),
        1,
        "the sender is told of the chat, not her own message"
    );
    assert!(
        kinds_for(&s, &eve, start).is_empty(),
        "not even an admin hears of it"
    );

    // Only the receiving device's owner fetches; others get nothing.
    assert_eq!(s.secret_inbox(&ben, db, 100).unwrap().len(), 1);
    assert_eq!(s.secret_inbox(&eve, db, 100).unwrap_err(), Error::NotFound);
    assert_eq!(s.secret_inbox(&ana, db, 100).unwrap_err(), Error::NotFound);
    // Sending from a device that is not one's own, or into someone else's chat.
    let de = s.add_secret_device(&eve, &bundle(1..2)).unwrap()["id"]
        .as_i64()
        .unwrap();
    assert_eq!(
        s.send_secret(&eve, chat, da, &json!({})).unwrap_err(),
        Error::NotFound
    );
    assert_eq!(
        s.send_secret(&eve, chat, de, &json!({})).unwrap_err(),
        Error::NotFound
    );
    assert!(matches!(
        s.send_secret(&ana, chat, da, &json!("text")),
        Err(Error::Invalid(_))
    ));
    let big = json!({"c": "x".repeat(tebektalk::store::MAX_CIPHERTEXT)});
    assert!(matches!(
        s.send_secret(&ana, chat, da, &big),
        Err(Error::Invalid(_))
    ));
    assert_eq!(
        s.ack_secret(&ana, db, i64::MAX).unwrap_err(),
        Error::NotFound
    );
    assert_eq!(s.ack_secret(&ben, db, i64::MAX).unwrap(), 1);
}

#[test]
fn notifications_for_secret_messages_say_nothing() {
    let s = Store::open_in_memory().unwrap();
    let ana = user(&s, "ana", Role::Member);
    let ben = user(&s, "ben", Role::Member);
    s.add_push_sub(
        &ben,
        "https://fcm.googleapis.com/fcm/send/x",
        &B64.encode(point()),
        "AAAAAAAAAAAAAAAAAAAAAA==",
    )
    .unwrap();
    let da = s.add_secret_device(&ana, &bundle(1..2)).unwrap()["id"]
        .as_i64()
        .unwrap();
    let db = s.add_secret_device(&ben, &bundle(1..2)).unwrap()["id"]
        .as_i64()
        .unwrap();
    let chat = s.start_secret_chat(&ana, da, db).unwrap()["chat"]["id"]
        .as_i64()
        .unwrap();
    s.send_secret(&ana, chat, da, &json!({"c": "zzz"})).unwrap();
    let jobs = s.take_push_batch(10).unwrap();
    assert_eq!(jobs.len(), 1);
    assert_eq!(jobs[0].user_id, ben.id);
    assert!(matches!(jobs[0].note, PushNote::Secret { chat_id } if chat_id == chat));
}

#[test]
fn keys_are_checked_and_prekeys_given_once() {
    let s = Store::open_in_memory().unwrap();
    let ana = user(&s, "ana", Role::Member);
    let ben = user(&s, "ben", Role::Member);
    let gus = user(&s, "gus", Role::Guest);
    // Signatures must verify.
    let mut bad = bundle(1..2);
    bad["ik"] = json!(B64.encode(point()));
    assert!(matches!(
        s.add_secret_device(&ana, &bad),
        Err(Error::Invalid(_))
    ));
    let mut bad = bundle(1..2);
    bad["spk"]["id"] = json!(2);
    assert!(matches!(
        s.add_secret_device(&ana, &bad),
        Err(Error::Invalid(_))
    ));
    let mut bad = bundle(1..2);
    bad["opks"][0]["pub"] = json!("bm90IGEga2V5");
    assert!(matches!(
        s.add_secret_device(&ana, &bad),
        Err(Error::Invalid(_))
    ));
    // Guests have no secret chats.
    assert_eq!(
        s.add_secret_device(&gus, &bundle(1..2)).unwrap_err(),
        Error::Forbidden
    );

    let da = s.add_secret_device(&ana, &bundle(1..2)).unwrap()["id"]
        .as_i64()
        .unwrap();
    let db = s.add_secret_device(&ben, &bundle(1..3)).unwrap()["id"]
        .as_i64()
        .unwrap();
    let ids: Vec<Value> = (0..3)
        .map(|_| s.start_secret_chat(&ana, da, db).unwrap()["bundle"]["opks"].clone())
        .collect();
    assert_eq!(ids[0][0]["id"], 1);
    assert_eq!(ids[1][0]["id"], 2);
    assert_eq!(ids[2], json!([]), "none left: the signed prekey alone");
    // A prekey id is never accepted twice, even after it was used.
    let again = json!({"opks": [{"id": 1, "pub": B64.encode(point())}]});
    assert!(matches!(
        s.refill_secret_device(&ben, db, &again),
        Err(Error::Conflict(_))
    ));
    let more = json!({"opks": [{"id": 3, "pub": B64.encode(point())}]});
    assert_eq!(
        s.refill_secret_device(&ben, db, &more).unwrap()["prekeys"],
        1
    );
    assert_eq!(
        s.refill_secret_device(&ana, db, &more).unwrap_err(),
        Error::NotFound
    );
    // A new chat between the same devices ends the old ones.
    let open = s.secret_state(&ana).unwrap()["chats"]
        .as_array()
        .unwrap()
        .len();
    assert_eq!(open, 1);
    // No chat with oneself, a guest, or a removed device.
    let da2 = s.add_secret_device(&ana, &bundle(1..2)).unwrap()["id"]
        .as_i64()
        .unwrap();
    assert!(matches!(
        s.start_secret_chat(&ana, da, da2),
        Err(Error::Invalid(_))
    ));
    assert_eq!(
        s.start_secret_chat(&gus, da, db).unwrap_err(),
        Error::Forbidden
    );
    s.remove_secret_device(&ben, db).unwrap();
    assert_eq!(
        s.start_secret_chat(&ana, da, db).unwrap_err(),
        Error::NotFound
    );
    assert_eq!(
        s.secret_state(&ana).unwrap()["chats"],
        json!([]),
        "its chats ended"
    );
    assert!(s.secret_devices_of(&ana, ben.id).unwrap().is_empty());
}

#[test]
fn a_new_device_beyond_ten_replaces_the_one_used_longest_ago() {
    let s = Store::open_in_memory().unwrap();
    let ana = user(&s, "ana", Role::Member);
    let ben = user(&s, "ben", Role::Member);
    let ids: Vec<i64> = (0..tebektalk::store::MAX_DEVICES)
        .map(|_| {
            s.add_secret_device(&ana, &bundle(1..1)).unwrap()["id"]
                .as_i64()
                .unwrap()
        })
        .collect();
    // All were seen in the same second: the lowest id goes first. Make the
    // first one recently used, so the second is the oldest.
    std::thread::sleep(std::time::Duration::from_millis(1100));
    s.secret_inbox(&ana, ids[0], 1).unwrap();
    let devices = s.secret_devices_of(&ben, ana.id).unwrap();
    assert_eq!(devices[0]["id"], ids[0], "most recently used first");
    let db = s.add_secret_device(&ben, &bundle(1..2)).unwrap()["id"]
        .as_i64()
        .unwrap();
    let chat = s.start_secret_chat(&ben, db, ids[1]).unwrap()["chat"]["id"]
        .as_i64()
        .unwrap();
    let new = s.add_secret_device(&ana, &bundle(1..1)).unwrap()["id"]
        .as_i64()
        .unwrap();
    let left: Vec<i64> = s
        .secret_devices_of(&ben, ana.id)
        .unwrap()
        .iter()
        .map(|d| d["id"].as_i64().unwrap())
        .collect();
    assert_eq!(left.len() as i64, tebektalk::store::MAX_DEVICES);
    assert!(left.contains(&new) && left.contains(&ids[0]) && !left.contains(&ids[1]));
    assert_eq!(
        s.send_secret(&ben, chat, db, &json!({"c": "x"}))
            .unwrap_err(),
        Error::Conflict("this secret chat has ended".to_string()),
        "the replaced device's chats ended"
    );
}
