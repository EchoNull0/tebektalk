//! The web client: static files compiled into the binary.

use crate::api::Response;

const INDEX: &str = include_str!("../web/index.html");
const APP_JS: &str = include_str!("../web/app.js");
const APP_CSS: &str = include_str!("../web/app.css");
const SW_JS: &str = include_str!("../web/sw.js");
const E2EE_JS: &str = include_str!("../web/e2ee.js");
const SECRET_JS: &str = include_str!("../web/secret.js");
const ADMIN_JS: &str = include_str!("../web/admin.js");
const CALL_JS: &str = include_str!("../web/call.js");
const AVATAR_JS: &str = include_str!("../web/avatar.js");
const CAPTIONS_JS: &str = include_str!("../web/captions.js");
const VOICE_JS: &str = include_str!("../web/voice.js");
const THUMB_JS: &str = include_str!("../web/thumb.js");
const MANIFEST: &str = include_str!("../web/manifest.webmanifest");

/// No inline scripts or styles anywhere, so the policy can be strict: an
/// injected `<script>` or `onerror=` in a message would not run even if
/// rendering had a bug.
const CSP: &str = "default-src 'self'; script-src 'self'; style-src 'self'; img-src 'self' data:; \
connect-src 'self'; object-src 'none'; base-uri 'none'; form-action 'self'; frame-ancestors 'none'";

/// The same, but WebAssembly may be compiled: only when the server has the
/// avatar face-tracking kit. (`'wasm-unsafe-eval'` allows WebAssembly, not
/// JavaScript `eval`.)
const CSP_WASM: &str = "default-src 'self'; script-src 'self' 'wasm-unsafe-eval'; style-src 'self'; \
img-src 'self' data:; connect-src 'self'; object-src 'none'; base-uri 'none'; form-action 'self'; \
frame-ancestors 'none'";

const WIDGET_HTML: &str = include_str!("../web/widget.html");
const WIDGET_JS: &str = include_str!("../web/widget.js");
const WIDGET_CSS: &str = include_str!("../web/widget.css");
const EMBED_JS: &str = include_str!("../web/embed.js");

/// The website inquiry widget: `/embed.js` for the host page, which opens
/// `/widget` in a frame. Only when inquiries are enabled, and the frame only
/// on the listed sites.
pub fn widget_asset(path: &str, origins: Option<&[String]>) -> Option<Response> {
    let origins = origins?;
    let (body, ctype) = match path {
        "/widget" => (WIDGET_HTML, "text/html; charset=utf-8"),
        "/widget.js" => (WIDGET_JS, "text/javascript; charset=utf-8"),
        "/widget.css" => (WIDGET_CSS, "text/css; charset=utf-8"),
        "/embed.js" => (EMBED_JS, "text/javascript; charset=utf-8"),
        _ => return None,
    };
    let ancestors = if origins.is_empty() {
        "'none'".to_string()
    } else {
        origins.join(" ")
    };
    let csp = format!(
        "default-src 'self'; script-src 'self'; style-src 'self'; img-src 'self' data:; \
         connect-src 'self'; object-src 'none'; base-uri 'none'; form-action 'self'; \
         frame-ancestors {ancestors}"
    );
    let mut headers = vec![
        ("content-type".into(), ctype.into()),
        ("cache-control".into(), "no-cache".into()),
        ("content-security-policy".into(), csp),
        ("x-content-type-options".into(), "nosniff".into()),
        ("referrer-policy".into(), "no-referrer".into()),
    ];
    if path == "/embed.js" {
        // Loaded by other sites' pages.
        headers.push(("cross-origin-resource-policy".into(), "cross-origin".into()));
    }
    Some(Response {
        status: 200,
        headers,
        body: body.into(),
    })
}

/// `wasm`: the avatar face-tracking kit is served, so pages may run it.
pub fn asset(path: &str, wasm: bool) -> Option<Response> {
    let (body, ctype, cache) = match path {
        "/" | "/index.html" => (INDEX, "text/html; charset=utf-8", "no-cache"),
        "/app.js" => (APP_JS, "text/javascript; charset=utf-8", "no-cache"),
        "/app.css" => (APP_CSS, "text/css; charset=utf-8", "no-cache"),
        // Secret chats: the encryption and its screens.
        "/e2ee.js" => (E2EE_JS, "text/javascript; charset=utf-8", "no-cache"),
        "/secret.js" => (SECRET_JS, "text/javascript; charset=utf-8", "no-cache"),
        "/admin.js" => (ADMIN_JS, "text/javascript; charset=utf-8", "no-cache"),
        "/call.js" => (CALL_JS, "text/javascript; charset=utf-8", "no-cache"),
        "/avatar.js" => (AVATAR_JS, "text/javascript; charset=utf-8", "no-cache"),
        "/captions.js" => (CAPTIONS_JS, "text/javascript; charset=utf-8", "no-cache"),
        "/voice.js" => (VOICE_JS, "text/javascript; charset=utf-8", "no-cache"),
        "/thumb.js" => (THUMB_JS, "text/javascript; charset=utf-8", "no-cache"),
        // Service worker for notifications; at the root so its scope is the
        // whole site.
        "/sw.js" => (SW_JS, "text/javascript; charset=utf-8", "no-cache"),
        // Lets phones add the chat to the home screen as an app (iOS sends
        // notifications only to such apps).
        "/manifest.webmanifest" => (MANIFEST, "application/manifest+json", "no-cache"),
        _ => return None,
    };
    Some(Response {
        status: 200,
        headers: vec![
            ("content-type".into(), ctype.into()),
            ("cache-control".into(), cache.into()),
            (
                "content-security-policy".into(),
                if wasm { CSP_WASM } else { CSP }.into(),
            ),
            ("x-content-type-options".into(), "nosniff".into()),
            ("referrer-policy".into(), "no-referrer".into()),
            ("x-frame-options".into(), "DENY".into()),
            // No other window keeps a handle to this one; no powerful
            // features the client does not use.
            ("cross-origin-opener-policy".into(), "same-origin".into()),
            (
                "permissions-policy".into(),
                "camera=(self), microphone=(self), geolocation=(), payment=(), usb=(), serial=(), bluetooth=()".into(),
            ),
        ],
        body: body.into(),
    })
}

#[cfg(test)]
mod tests {
    #[test]
    fn webassembly_only_with_the_avatar_kit() {
        let csp = |wasm| {
            let r = super::asset("/", wasm).unwrap();
            r.headers
                .into_iter()
                .find(|(k, _)| k == "content-security-policy")
                .unwrap()
                .1
        };
        assert!(!csp(false).contains("wasm"));
        assert!(csp(true).contains("script-src 'self' 'wasm-unsafe-eval';"));
        assert!(!csp(true).contains(" 'unsafe-eval'"));
    }
}
