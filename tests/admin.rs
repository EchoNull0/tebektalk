//! Administration: roles, turning people off, passwords, the audit log.

use serde_json::json;
use tebektalk::store::{Error, Role, Store};

fn setup() -> (
    Store,
    tebektalk::store::User,
    tebektalk::store::User,
    tebektalk::store::User,
) {
    let s = Store::open_in_memory().unwrap();
    let h = tebektalk::auth::hash_password("password-123").unwrap();
    let boss = s.create_user("boss", "Boss", &h, Role::Admin).unwrap();
    let ana = s.create_user("ana", "Ana", &h, Role::Member).unwrap();
    let ben = s.create_user("ben", "Ben", &h, Role::Member).unwrap();
    (s, boss, ana, ben)
}

#[test]
fn only_admins_administer_and_one_admin_always_remains() {
    let (s, boss, ana, ben) = setup();
    assert_eq!(s.admin_users(&ana).unwrap_err(), Error::Forbidden);
    assert_eq!(
        s.admin_update_user(&ana, ben.id, None, Some(true))
            .unwrap_err(),
        Error::Forbidden
    );
    assert_eq!(s.audit_log(&ana, None, 10).unwrap_err(), Error::Forbidden);
    let all = s.admin_users(&boss).unwrap();
    assert_eq!(all.len(), 3);
    assert_eq!(all[0]["name"], "ana");
    assert_eq!(all[0]["password"], true);
    // Not oneself.
    assert!(matches!(
        s.admin_update_user(&boss, boss.id, Some(Role::Member), None),
        Err(Error::Invalid(_))
    ));
    // Ana becomes admin and may then turn boss off: she remains. (An admin
    // can never act on themselves, so an active admin always remains.)
    s.admin_update_user(&boss, ana.id, Some(Role::Admin), None)
        .unwrap();
    let ana = s.user(ana.id).unwrap();
    s.admin_update_user(&ana, boss.id, None, Some(true))
        .unwrap();
    assert!(s.user_for_login("boss").unwrap().is_none());
    // A member made of an admin loses the powers at once.
    s.admin_update_user(&ana, ben.id, Some(Role::Admin), None)
        .unwrap();
    s.admin_update_user(&ana, ben.id, Some(Role::Member), None)
        .unwrap();
    assert_eq!(
        s.admin_users(&s.user(ben.id).unwrap()).unwrap_err(),
        Error::Forbidden
    );
}

#[test]
fn turning_someone_off_signs_them_out_at_once_and_is_logged() {
    let (s, boss, ana, _) = setup();
    let token = s.create_session(ana.id).unwrap();
    assert!(s.session_user(&token).unwrap().is_some());
    let since = s.latest_seq();
    let v = s
        .admin_update_user(&boss, ana.id, None, Some(true))
        .unwrap();
    assert_eq!(v["disabled"], true);
    assert!(s.session_user(&token).unwrap().is_none());
    assert!(s.user_for_login("ana").unwrap().is_none());
    // Everyone learns of it (no private fields in the event).
    let ev = s.events_since(&boss, since, 10).unwrap();
    assert_eq!(ev[0]["kind"], "user_updated");
    assert_eq!(
        ev[0]["data"],
        json!({"id": ana.id, "name": "ana", "display_name": "Ana", "role": "member", "disabled": true})
    );
    s.admin_update_user(&boss, ana.id, None, Some(false))
        .unwrap();
    assert!(s.user_for_login("ana").unwrap().is_some());
    let log = s.audit_log(&boss, None, 10).unwrap();
    assert_eq!(log.len(), 2);
    assert_eq!(log[0]["action"], "user_updated");
    assert_eq!(log[0]["actor_name"], "boss");
    assert_eq!(log[0]["target_name"], "ana");
    assert_eq!(log[0]["detail"]["disabled"], json!([true, false]));
    assert_eq!(log[1]["detail"]["disabled"], json!([false, true]));
    // Paging.
    assert_eq!(
        s.audit_log(&boss, log[0]["id"].as_i64(), 10).unwrap().len(),
        1
    );
}

#[test]
fn passwords_set_by_an_admin_and_changed_by_oneself() {
    let (s, boss, ana, _) = setup();
    let t1 = s.create_session(ana.id).unwrap();
    let h = tebektalk::auth::hash_password("new-password-1").unwrap();
    s.admin_set_password(&boss, ana.id, &h).unwrap();
    assert!(
        s.session_user(&t1).unwrap().is_none(),
        "signed out everywhere"
    );
    let (_, stored) = s.user_for_login("ana").unwrap().unwrap();
    assert!(tebektalk::auth::verify_password(
        "new-password-1",
        Some(&stored)
    ));
    assert_eq!(
        s.admin_set_password(&ana, boss.id, &h).unwrap_err(),
        Error::Forbidden
    );
    // Bots have no password to set.
    let bot = s.create_user("robot", "", "", Role::Member).unwrap();
    assert_eq!(
        s.admin_set_password(&boss, bot.id, &h).unwrap_err(),
        Error::NotFound
    );

    // Own change: this session stays, the others end.
    let keep = s.create_session(ana.id).unwrap();
    let other = s.create_session(ana.id).unwrap();
    let h2 = tebektalk::auth::hash_password("third-password").unwrap();
    s.change_own_password(&ana, &h2, &keep).unwrap();
    assert!(s.session_user(&keep).unwrap().is_some());
    assert!(s.session_user(&other).unwrap().is_none());
    assert!(s.password_hash_of(&ana).unwrap().is_some());
    // A company account has no password of its own.
    let co = s
        .oidc_user(
            "https://id.example",
            &json!({"sub": "1", "preferred_username": "co"}),
        )
        .unwrap();
    assert!(s.password_hash_of(&co).unwrap().is_none());
}
