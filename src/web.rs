//! The web client: static files compiled into the binary.

use crate::api::Response;

const INDEX: &str = include_str!("../web/index.html");
const APP_JS: &str = include_str!("../web/app.js");
const APP_CSS: &str = include_str!("../web/app.css");

/// No inline scripts or styles anywhere, so the policy can be strict: an
/// injected `<script>` or `onerror=` in a message would not run even if
/// rendering had a bug.
const CSP: &str = "default-src 'self'; script-src 'self'; style-src 'self'; img-src 'self' data:; \
connect-src 'self'; object-src 'none'; base-uri 'none'; form-action 'self'; frame-ancestors 'none'";

pub fn asset(path: &str) -> Option<Response> {
    let (body, ctype, cache) = match path {
        "/" | "/index.html" => (INDEX, "text/html; charset=utf-8", "no-cache"),
        "/app.js" => (APP_JS, "text/javascript; charset=utf-8", "no-cache"),
        "/app.css" => (APP_CSS, "text/css; charset=utf-8", "no-cache"),
        _ => return None,
    };
    Some(Response {
        status: 200,
        headers: vec![
            ("content-type".into(), ctype.into()),
            ("cache-control".into(), cache.into()),
            ("content-security-policy".into(), CSP.into()),
            ("x-content-type-options".into(), "nosniff".into()),
            ("referrer-policy".into(), "no-referrer".into()),
            ("x-frame-options".into(), "DENY".into()),
        ],
        body: body.into(),
    })
}
