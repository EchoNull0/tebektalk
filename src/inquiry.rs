//! Website inquiries: a guide shown in a widget on the company website, which
//! answers common questions and collects an inquiry, mailed to the company.
//! No staff take part in the widget, and nothing stays on this server once
//! the inquiry is mailed.
//!
//! The guide is JSON (see `web/inquiry-scenario.json`): a greeting, menu
//! options with fixed answers, and the fields of the inquiry form, asked one
//! at a time. The widget runs it; the server checks what comes back.

use serde_json::{Value, json};

#[derive(Debug, Clone, PartialEq)]
pub struct Field {
    pub key: String,
    pub label: String,
    pub required: bool,
    pub max: usize,
    /// "text", or "contact" (an e-mail address or a phone number).
    pub kind: String,
}

#[derive(Debug, Clone)]
pub struct Scenario {
    /// Sent to the widget as is.
    pub json: Value,
    pub title: String,
    pub fields: Vec<Field>,
}

impl Scenario {
    pub fn parse(text: &str) -> Result<Scenario, String> {
        let v: Value = serde_json::from_str(text).map_err(|e| format!("not JSON: {e}"))?;
        for k in ["title", "greeting", "fallback", "done"] {
            if v[k].as_str().is_none_or(|s| s.trim().is_empty()) {
                return Err(format!("{k}: text required"));
            }
        }
        let opts = v["options"].as_array().ok_or("options: a list")?;
        for o in opts {
            let ok = o["label"].is_string()
                && o["keys"]
                    .as_array()
                    .is_some_and(|k| k.iter().all(Value::is_string))
                && (o["reply"].is_string() || o["action"] == "inquiry");
            if !ok {
                return Err(format!(
                    "options: each needs label, keys and reply (or action \"inquiry\"): {o}"
                ));
            }
        }
        let mut fields = Vec::new();
        for f in v["fields"].as_array().ok_or("fields: a list")? {
            let key = f["key"].as_str().ok_or("fields: key")?.to_string();
            if key.is_empty() || !key.bytes().all(|b| b.is_ascii_lowercase() || b == b'_') {
                return Err(format!("fields: key {key:?}: a-z and _ only"));
            }
            if f["ask"].as_str().is_none() {
                return Err(format!("fields: {key}: ask required"));
            }
            let kind = f["kind"].as_str().unwrap_or("text").to_string();
            if kind != "text" && kind != "contact" {
                return Err(format!("fields: {key}: kind is text or contact"));
            }
            fields.push(Field {
                label: f["label"].as_str().unwrap_or(&key).to_string(),
                required: f["required"].as_bool().unwrap_or(false),
                max: f["max"].as_u64().unwrap_or(500).clamp(1, 5000) as usize,
                kind,
                key,
            });
        }
        if fields.is_empty() {
            return Err("fields: at least one".into());
        }
        Ok(Scenario {
            title: v["title"].as_str().unwrap_or_default().to_string(),
            json: v,
            fields,
        })
    }

    pub fn default_korean() -> Scenario {
        Scenario::parse(include_str!("../web/inquiry-scenario.json")).expect("built-in scenario")
    }

    /// The submitted form, checked against the fields: only known keys,
    /// required ones present, lengths within limits, contacts plausible.
    /// Returns the values in field order (label, value).
    pub fn check(&self, form: &Value) -> Result<Vec<(String, String)>, String> {
        let obj = form.as_object().ok_or("fields: an object")?;
        if let Some(k) = obj
            .keys()
            .find(|k| !self.fields.iter().any(|f| &f.key == *k))
        {
            return Err(format!("unknown field {k}"));
        }
        let mut out = Vec::new();
        for f in &self.fields {
            let v = obj.get(&f.key).and_then(Value::as_str).unwrap_or("").trim();
            if v.is_empty() {
                if f.required {
                    return Err(format!("{}: required", f.label));
                }
                continue;
            }
            if v.chars().count() > f.max {
                return Err(format!("{}: at most {} characters", f.label, f.max));
            }
            if f.kind == "contact" && !is_email(v) && !is_phone(v) {
                return Err(format!("{}: an e-mail address or a phone number", f.label));
            }
            out.push((f.label.clone(), v.to_string()));
        }
        Ok(out)
    }
}

pub fn is_email(s: &str) -> bool {
    let Some((local, domain)) = s.split_once('@') else {
        return false;
    };
    s.len() <= 254
        && !local.is_empty()
        && domain.contains('.')
        && !domain.starts_with('.')
        && !domain.ends_with('.')
        && s.chars()
            .all(|c| c.is_ascii_graphic() && !"<>()[]\\,;:\"".contains(c) || c == '@')
        && s.matches('@').count() == 1
}

fn is_phone(s: &str) -> bool {
    let digits = s.chars().filter(char::is_ascii_digit).count();
    (8..=15).contains(&digits)
        && s.chars()
            .all(|c| c.is_ascii_digit() || " +-().".contains(c))
}

/// What is mailed: the fields, plus when it came in.
pub fn to_mail_data(title: &str, values: &[(String, String)], at: i64) -> Value {
    json!({"title": title, "fields": values.iter().map(|(l, v)| json!([l, v])).collect::<Vec<_>>(), "at": at})
}
