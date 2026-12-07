//! Reading other chat systems' exports into `store::Import`:
//!
//! - Slack: the standard workspace export, unzipped (a directory with
//!   `users.json`, `channels.json`, optional `groups.json`, `dms.json`,
//!   `mpims.json`, and a folder of daily JSON files per conversation).
//! - Mattermost: a bulk export (`mmctl export create`), the JSONL file.
//!
//! Files attached in the old system are not in these exports; a message
//! that had some says so in its text.

use crate::store::{Import, ImportChannel, ImportMessage, ImportUser};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::path::Path;

fn read_json(path: &Path) -> Result<Value, String> {
    let text = std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
    serde_json::from_str(&text).map_err(|e| format!("{}: {e}", path.display()))
}

fn str_of<'a>(v: &'a Value, k: &str) -> &'a str {
    v[k].as_str().unwrap_or("")
}

/// Slack timestamp "1700000000.000100" → milliseconds.
fn slack_ms(ts: &str) -> Option<i64> {
    let (s, frac) = ts.split_once('.').unwrap_or((ts, "0"));
    let s: i64 = s.parse().ok()?;
    let ms: i64 = format!("{:0<3}", &frac[..frac.len().min(3)]).parse().ok()?;
    Some(s * 1000 + ms)
}

/// Slack's names for common reactions; others stay as `:name:`.
pub fn emoji(name: &str) -> String {
    let base = name.split("::").next().unwrap_or(name); // skin tones
    let e = match base {
        "+1" | "thumbsup" => "👍",
        "-1" | "thumbsdown" => "👎",
        "heart" => "❤️",
        "joy" => "😂",
        "laughing" | "satisfied" => "😆",
        "smile" => "😄",
        "slightly_smiling_face" => "🙂",
        "tada" => "🎉",
        "eyes" => "👀",
        "white_check_mark" | "heavy_check_mark" => "✅",
        "pray" => "🙏",
        "fire" => "🔥",
        "ok_hand" => "👌",
        "clap" => "👏",
        "rocket" => "🚀",
        "100" => "💯",
        "thinking_face" => "🤔",
        "raised_hands" => "🙌",
        "wave" => "👋",
        "sob" => "😭",
        "cry" => "😢",
        "muscle" => "💪",
        "star" => "⭐",
        "bulb" => "💡",
        "warning" => "⚠️",
        "x" => "❌",
        _ => return format!(":{}:", base.chars().take(60).collect::<String>()),
    };
    e.to_string()
}

/// Slack message markup → plain text with `@name` mentions.
/// `<@U1>`, `<@U1|name>` → @name; `<#C1|general>` → #general;
/// `<!channel>`, `<!here>`, `<!everyone>` → @channel, @here, @all;
/// `<https://x|label>` → label (https://x); `<https://x>` → https://x;
/// then `&lt;`, `&gt;`, `&amp;`.
pub fn slack_text(text: &str, names: &HashMap<String, String>) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(i) = rest.find('<') {
        out.push_str(&rest[..i]);
        let Some(j) = rest[i..].find('>') else {
            out.push_str(&rest[i..]);
            rest = "";
            break;
        };
        let inner = &rest[i + 1..i + j];
        if inner.contains('<') || inner.is_empty() {
            // Not markup (Slack escapes a literal `<`, but be safe).
            out.push('<');
            rest = &rest[i + 1..];
            continue;
        }
        let (target, label) = inner.split_once('|').unwrap_or((inner, ""));
        if let Some(id) = target.strip_prefix('@') {
            let n = names
                .get(id)
                .map(String::as_str)
                .filter(|n| !n.is_empty())
                .unwrap_or(if label.is_empty() { id } else { label });
            out.push('@');
            out.push_str(n);
        } else if let Some(id) = target.strip_prefix('#') {
            out.push('#');
            out.push_str(if label.is_empty() { id } else { label });
        } else if let Some(special) = target.strip_prefix('!') {
            out.push_str(match special.split('^').next().unwrap_or("") {
                "channel" => "@channel",
                "here" => "@here",
                "everyone" => "@all",
                _ => label,
            });
        } else if label.is_empty() || label == target {
            out.push_str(target);
        } else {
            out.push_str(label);
            out.push_str(" (");
            out.push_str(target);
            out.push(')');
        }
        rest = &rest[i + j + 1..];
    }
    out.push_str(rest);
    out.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&amp;", "&")
}

fn files_note(m: &Value) -> String {
    let names: Vec<&str> = m["files"]
        .as_array()
        .map(|a| {
            a.iter()
                .map(|f| f["name"].as_str().unwrap_or("file"))
                .collect()
        })
        .unwrap_or_default();
    if names.is_empty() {
        String::new()
    } else {
        format!("[files not imported: {}]", names.join(", "))
    }
}

/// Reads an unzipped Slack export directory.
pub fn slack(dir: &Path) -> Result<Import, String> {
    let mut imp = Import::default();
    let users = read_json(&dir.join("users.json"))?;
    let mut names: HashMap<String, String> = HashMap::new();
    for u in users.as_array().ok_or("users.json: a list")? {
        let id = str_of(u, "id").to_string();
        let p = &u["profile"];
        let display = [
            str_of(p, "display_name"),
            str_of(p, "real_name"),
            str_of(u, "real_name"),
            str_of(u, "name"),
        ]
        .into_iter()
        .find(|s| !s.trim().is_empty())
        .unwrap_or("")
        .to_string();
        names.insert(id.clone(), crate::store::account_name(str_of(u, "name")));
        imp.users.push(ImportUser {
            key: id,
            name: str_of(u, "name").to_string(),
            display_name: display,
            email: p["email"].as_str().map(str::to_string),
            deleted: u["deleted"].as_bool().unwrap_or(false),
        });
    }
    // (file, private, direct, folder from name or id)
    for (file, private, direct) in [
        ("channels.json", false, false),
        ("groups.json", true, false),
        ("mpims.json", true, true),
        ("dms.json", true, true),
    ] {
        let path = dir.join(file);
        if !path.exists() {
            continue;
        }
        for ch in read_json(&path)?
            .as_array()
            .ok_or(format!("{file}: a list"))?
        {
            let id = str_of(ch, "id").to_string();
            let name = str_of(ch, "name").to_string();
            let members: Vec<String> = ch["members"]
                .as_array()
                .map(|a| {
                    a.iter()
                        .filter_map(|m| m.as_str().map(str::to_string))
                        .collect()
                })
                .unwrap_or_default();
            // Conversation folders are named after channels; DMs after ids.
            let folder = [name.as_str(), id.as_str()]
                .into_iter()
                .filter(|n| !n.is_empty() && !n.contains(['/', '\\']) && *n != "." && *n != "..")
                .map(|n| dir.join(n))
                .find(|p| p.is_dir());
            if let Some(folder) = folder {
                read_slack_days(&folder, &id, &names, &mut imp)?;
            }
            imp.channels.push(ImportChannel {
                key: id,
                name,
                private,
                direct,
                members,
            });
        }
    }
    Ok(imp)
}

fn read_slack_days(
    folder: &Path,
    channel: &str,
    names: &HashMap<String, String>,
    imp: &mut Import,
) -> Result<(), String> {
    let mut days: Vec<_> = std::fs::read_dir(folder)
        .map_err(|e| format!("{}: {e}", folder.display()))?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.extension().is_some_and(|x| x == "json"))
        .collect();
    days.sort();
    for day in days {
        let msgs = read_json(&day)?;
        for m in msgs.as_array().into_iter().flatten() {
            if m["type"] != "message" {
                continue;
            }
            // Joins, topic changes and the like are not conversation.
            let sub = str_of(m, "subtype");
            if !matches!(
                sub,
                "" | "thread_broadcast" | "file_share" | "me_message" | "bot_message"
            ) {
                continue;
            }
            let user = match m["user"].as_str() {
                Some(u) => u.to_string(),
                None => continue, // bots without a user
            };
            let ts = str_of(m, "ts");
            let Some(at) = slack_ms(ts) else { continue };
            let mut text = slack_text(str_of(m, "text"), names);
            let note = files_note(m);
            if !note.is_empty() {
                if !text.is_empty() {
                    text.push('\n');
                }
                text.push_str(&note);
            }
            let thread = m["thread_ts"]
                .as_str()
                .filter(|t| *t != ts)
                .map(|t| format!("{channel}/{t}"));
            let reactions = m["reactions"]
                .as_array()
                .map(|a| {
                    a.iter()
                        .map(|r| {
                            let who = r["users"]
                                .as_array()
                                .map(|u| {
                                    u.iter()
                                        .filter_map(|x| x.as_str().map(str::to_string))
                                        .collect()
                                })
                                .unwrap_or_default();
                            (emoji(str_of(r, "name")), who)
                        })
                        .collect()
                })
                .unwrap_or_default();
            imp.messages.push(ImportMessage {
                key: format!("{channel}/{ts}"),
                channel: channel.to_string(),
                user,
                at_ms: at,
                text,
                thread,
                edited_ms: m["edited"]["ts"].as_str().and_then(slack_ms),
                reactions,
            });
        }
    }
    Ok(())
}

/// Reads a Mattermost bulk export (JSONL). Channels of several teams with
/// the same name are kept apart as `team-channel`.
pub fn mattermost(path: &Path) -> Result<Import, String> {
    let text = std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let lines: Vec<Value> = text
        .lines()
        .enumerate()
        .filter(|(_, l)| !l.trim().is_empty())
        .map(|(i, l)| serde_json::from_str(l).map_err(|e| format!("line {}: {e}", i + 1)))
        .collect::<Result<_, _>>()?;
    let mut imp = Import::default();
    // Channel names used in more than one team.
    let mut seen: HashMap<String, HashSet<String>> = HashMap::new();
    for l in &lines {
        if l["type"] == "channel" {
            let c = &l["channel"];
            seen.entry(str_of(c, "name").to_string())
                .or_default()
                .insert(str_of(c, "team").to_string());
        }
    }
    let chan_key = |team: &str, name: &str| format!("{team}/{name}");
    let chan_name = |team: &str, name: &str| {
        if seen.get(name).is_some_and(|t| t.len() > 1) {
            format!("{team}-{name}")
        } else {
            name.to_string()
        }
    };
    let mut members: HashMap<String, Vec<String>> = HashMap::new();
    let mut n = 0usize;
    let mut next_key = || {
        n += 1;
        format!("mm{n}")
    };
    let reactions_of = |p: &Value| -> Vec<(String, Vec<String>)> {
        let mut by: Vec<(String, Vec<String>)> = Vec::new();
        for r in p["reactions"].as_array().into_iter().flatten() {
            let e = emoji(str_of(r, "emoji_name"));
            let u = str_of(r, "user").to_string();
            match by.iter_mut().find(|(x, _)| *x == e) {
                Some((_, us)) => us.push(u),
                None => by.push((e, vec![u])),
            }
        }
        by
    };
    let mut posts: Vec<(String, &Value)> = Vec::new(); // (channel key, post)
    for l in &lines {
        match l["type"].as_str().unwrap_or("") {
            "user" => {
                let u = &l["user"];
                let username = str_of(u, "username").to_string();
                let full = format!("{} {}", str_of(u, "first_name"), str_of(u, "last_name"));
                let display = [
                    str_of(u, "nickname").to_string(),
                    full.trim().to_string(),
                    username.clone(),
                ]
                .into_iter()
                .find(|s| !s.trim().is_empty())
                .unwrap_or_default();
                for t in u["teams"].as_array().into_iter().flatten() {
                    for c in t["channels"].as_array().into_iter().flatten() {
                        members
                            .entry(chan_key(str_of(t, "name"), str_of(c, "name")))
                            .or_default()
                            .push(username.clone());
                    }
                }
                imp.users.push(ImportUser {
                    key: username.clone(),
                    name: username,
                    display_name: display,
                    email: u["email"].as_str().map(str::to_string),
                    deleted: u["delete_at"].as_i64().is_some_and(|d| d > 0),
                });
            }
            "channel" => {
                let c = &l["channel"];
                let (team, name) = (str_of(c, "team"), str_of(c, "name"));
                imp.channels.push(ImportChannel {
                    key: chan_key(team, name),
                    name: chan_name(team, name),
                    private: c["type"] == "P",
                    direct: false,
                    members: Vec::new(),
                });
            }
            "direct_channel" => {
                let ms: Vec<String> = l["direct_channel"]["members"]
                    .as_array()
                    .map(|a| {
                        a.iter()
                            .filter_map(|m| m.as_str().map(str::to_string))
                            .collect()
                    })
                    .unwrap_or_default();
                let mut sorted = ms.clone();
                sorted.sort();
                imp.channels.push(ImportChannel {
                    key: format!("dm/{}", sorted.join(",")),
                    name: String::new(),
                    private: true,
                    direct: true,
                    members: ms,
                });
            }
            "post" => {
                let p = &l["post"];
                posts.push((chan_key(str_of(p, "team"), str_of(p, "channel")), p));
            }
            "direct_post" => {
                let p = &l["direct_post"];
                let mut ms: Vec<String> = p["channel_members"]
                    .as_array()
                    .map(|a| {
                        a.iter()
                            .filter_map(|m| m.as_str().map(str::to_string))
                            .collect()
                    })
                    .unwrap_or_default();
                ms.sort();
                posts.push((format!("dm/{}", ms.join(",")), p));
            }
            _ => {}
        }
    }
    for ch in &mut imp.channels {
        if let Some(m) = members.remove(&ch.key) {
            ch.members = m;
        }
    }
    for (channel, p) in posts {
        let root = next_key();
        imp.messages.push(ImportMessage {
            key: root.clone(),
            channel: channel.clone(),
            user: str_of(p, "user").to_string(),
            at_ms: p["create_at"].as_i64().unwrap_or(0),
            text: str_of(p, "message").to_string(),
            thread: None,
            edited_ms: p["edit_at"].as_i64().filter(|e| *e > 0),
            reactions: reactions_of(p),
        });
        for r in p["replies"].as_array().into_iter().flatten() {
            imp.messages.push(ImportMessage {
                key: next_key(),
                channel: channel.clone(),
                user: str_of(r, "user").to_string(),
                at_ms: r["create_at"].as_i64().unwrap_or(0),
                text: str_of(r, "message").to_string(),
                thread: Some(root.clone()),
                edited_ms: r["edit_at"].as_i64().filter(|e| *e > 0),
                reactions: reactions_of(r),
            });
        }
    }
    Ok(imp)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slack_markup_becomes_plain_text() {
        let names = HashMap::from([("U1".to_string(), "ana".to_string())]);
        assert_eq!(
            slack_text(
                "hi <@U1>, see <#C9|general> &amp; <https://x.example/a|the doc> <!here> <https://y.example>",
                &names
            ),
            "hi @ana, see #general & the doc (https://x.example/a) @here https://y.example"
        );
        assert_eq!(slack_text("a < b and <@U2|bob>", &names), "a < b and @bob");
        assert_eq!(slack_text("&lt;tag&gt; <@U7>", &names), "<tag> @U7");
    }

    #[test]
    fn slack_timestamps_and_emoji() {
        assert_eq!(slack_ms("1700000000.000100"), Some(1_700_000_000_000));
        assert_eq!(slack_ms("1700000000.123456"), Some(1_700_000_000_123));
        assert_eq!(emoji("+1::skin-tone-2"), "👍");
        assert_eq!(emoji("party_parrot"), ":party_parrot:");
    }
}
