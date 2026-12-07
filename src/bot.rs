//! The inquiry bot: answers website visitors from a fixed scenario (no AI,
//! no outside service), and steps aside once a person is asked for or
//! joins the conversation.
//!
//! A scenario is JSON:
//!
//! ```json
//! {"title": "Tebektalk 문의", "notice": "…shown before starting…",
//!  "greeting": "…", "fallback": "…",
//!  "options": [{"keys": ["1", "가격"], "reply": "…"}],
//!  "handoff": {"keys": ["0", "상담원"], "reply": "…"}}
//! ```
//!
//! A message matches an option if, trimmed and lower-cased, it equals one of
//! its keys, or contains a key of two or more characters.

use crate::store::{Store, User};
use serde_json::Value;
use std::sync::Arc;

pub const BOT_NAME: &str = "inquiry-bot";

#[derive(Debug, Clone, PartialEq)]
pub struct Choice {
    pub keys: Vec<String>,
    pub reply: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Scenario {
    pub title: String,
    pub notice: String,
    pub greeting: String,
    pub fallback: String,
    pub options: Vec<Choice>,
    pub handoff: Choice,
}

#[derive(Debug, PartialEq)]
pub enum Action {
    Reply(String),
    Handoff(String),
}

fn choice(v: &Value) -> Option<Choice> {
    let keys = v["keys"]
        .as_array()?
        .iter()
        .filter_map(Value::as_str)
        .map(|k| k.trim().to_lowercase())
        .filter(|k| !k.is_empty())
        .collect::<Vec<_>>();
    let reply = v["reply"].as_str()?.to_string();
    (!keys.is_empty() && !reply.trim().is_empty()).then_some(Choice { keys, reply })
}

impl Scenario {
    pub fn parse(json: &str) -> Result<Scenario, String> {
        let v: Value = serde_json::from_str(json).map_err(|e| format!("not JSON: {e}"))?;
        let text = |k: &str| -> Result<String, String> {
            v[k].as_str()
                .filter(|s| !s.trim().is_empty())
                .map(str::to_string)
                .ok_or_else(|| format!("{k}: text required"))
        };
        let options = v["options"]
            .as_array()
            .ok_or("options: a list")?
            .iter()
            .map(|o| choice(o).ok_or_else(|| format!("options: each needs keys and reply: {o}")))
            .collect::<Result<Vec<_>, _>>()?;
        Ok(Scenario {
            title: text("title")?,
            notice: v["notice"].as_str().unwrap_or("").to_string(),
            greeting: text("greeting")?,
            fallback: text("fallback")?,
            options,
            handoff: choice(&v["handoff"]).ok_or("handoff: keys and reply required")?,
        })
    }

    /// A starting scenario about this product, in Korean.
    pub fn default_korean() -> Scenario {
        Scenario::parse(include_str!("../web/inquiry-scenario.json")).expect("built-in scenario")
    }

    pub fn respond(&self, text: &str) -> Action {
        let t = text.trim().to_lowercase();
        let hit = |c: &Choice| {
            c.keys
                .iter()
                .any(|k| t == *k || (k.chars().count() >= 2 && t.contains(k.as_str())))
        };
        if hit(&self.handoff) {
            return Action::Handoff(self.handoff.reply.clone());
        }
        match self.options.iter().find(|c| hit(c)) {
            Some(c) => Action::Reply(c.reply.clone()),
            None => Action::Reply(self.fallback.clone()),
        }
    }
}

/// The bot's account, created on first use.
pub fn bot_user(store: &Store) -> Result<User, String> {
    if let Some(u) = store.user_by_name(BOT_NAME).map_err(|e| format!("{e:?}"))? {
        return Ok(u);
    }
    store
        .create_user(BOT_NAME, "안내봇", "", crate::store::Role::Member)
        .map_err(|e| format!("{e:?}"))
}

/// Follows the event log as the bot and answers in inquiry channels.
pub async fn run(store: Arc<Store>, bot: User, scenario: Arc<Scenario>) {
    let mut rx = store.subscribe();
    let mut cursor = store.latest_seq();
    let bot = Arc::new(bot);
    loop {
        if rx.changed().await.is_err() {
            return;
        }
        loop {
            let (s, b, sc) = (store.clone(), bot.clone(), scenario.clone());
            let r = tokio::task::spawn_blocking(move || step(&s, &b, &sc, cursor)).await;
            match r {
                Ok(Some((next, more))) => {
                    cursor = next;
                    if !more {
                        break;
                    }
                }
                // Positions lost (events pruned): carry on from the newest.
                Ok(None) => {
                    cursor = store.latest_seq();
                    break;
                }
                Err(_) => break,
            }
        }
    }
}

/// Handles the events after `cursor`; returns the new cursor and whether a
/// full batch was read (more may follow).
pub fn step(store: &Store, bot: &User, sc: &Scenario, cursor: i64) -> Option<(i64, bool)> {
    const BATCH: usize = 200;
    let events = store.events_since(bot, cursor, BATCH).ok()?;
    let mut last = cursor;
    for ev in &events {
        last = ev["seq"].as_i64().unwrap_or(last);
        let Some(ch) = ev["channel_id"].as_i64() else {
            continue;
        };
        let Ok(Some((visitor, handed_off))) = store.inquiry(ch) else {
            continue;
        };
        match ev["kind"].as_str() {
            Some("channel_created") => {
                let _ = store.post(bot, ch, None, &sc.greeting, None, &[]);
            }
            Some("message_posted") if !handed_off => {
                let author = ev["data"]["user_id"].as_i64().unwrap_or(0);
                if author == bot.id || ev["data"]["thread_root"].is_i64() {
                    continue;
                }
                if author != visitor {
                    // A person answered: the bot steps aside.
                    let _ = store.hand_off(ch);
                    continue;
                }
                match sc.respond(ev["data"]["body"].as_str().unwrap_or("")) {
                    Action::Reply(t) => {
                        let _ = store.post(bot, ch, None, &t, None, &[]);
                    }
                    Action::Handoff(t) => {
                        let _ = store.hand_off(ch);
                        let _ = store.post(bot, ch, None, &format!("{t}\n@channel"), None, &[]);
                    }
                }
            }
            _ => {}
        }
    }
    Some((last, events.len() == BATCH))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scenario_matching() {
        let sc = Scenario::default_korean();
        assert!(matches!(sc.respond(" 1 "), Action::Reply(_)));
        assert_eq!(sc.respond("1"), sc.respond("가격이 궁금해요"));
        assert!(matches!(
            sc.respond("상담원 연결해 주세요"),
            Action::Handoff(_)
        ));
        assert_eq!(sc.respond("asdf"), Action::Reply(sc.fallback.clone()));
        assert!(Scenario::parse("{}").is_err());
        assert!(Scenario::parse(r#"{"title":"t","greeting":"g","fallback":"f","options":[],"handoff":{"keys":[],"reply":"r"}}"#).is_err());
    }
}
