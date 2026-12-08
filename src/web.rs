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
const TYPING_JS: &str = include_str!("../web/typing.js");
const MANIFEST: &str = include_str!("../web/manifest.webmanifest");

/// App and notification icons (drawn by tools/make-icons.py).
pub fn icon(path: &str) -> Option<&'static [u8]> {
    Some(match path {
        "/icons/icon-192.png" => include_bytes!("../web/icons/icon-192.png"),
        "/icons/icon-512.png" => include_bytes!("../web/icons/icon-512.png"),
        "/icons/maskable-512.png" => include_bytes!("../web/icons/maskable-512.png"),
        "/icons/badge-96.png" => include_bytes!("../web/icons/badge-96.png"),
        // iOS asks for this path itself when the page names none.
        "/apple-touch-icon.png" | "/icons/apple-touch-icon.png" => {
            include_bytes!("../web/icons/apple-touch-icon.png")
        }
        _ => return None,
    })
}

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
        "/typing.js" => (TYPING_JS, "text/javascript; charset=utf-8", "no-cache"),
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

/// A compiled-in text file, prepared once: its validator and, when it
/// shrinks, a gzip copy.
pub struct Prepared {
    /// Strong validator of the plain bytes; the gzip copy adds `-gz`.
    tag: String,
    gzip: Option<Vec<u8>>,
}

/// Same path, same bytes (they are compiled in), so the work is done once.
fn prepared(path: &str, body: &str) -> std::sync::Arc<Prepared> {
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex, OnceLock};
    static CACHE: OnceLock<Mutex<HashMap<String, Arc<Prepared>>>> = OnceLock::new();
    let cache = CACHE.get_or_init(Default::default);
    if let Some(p) = cache.lock().unwrap_or_else(|e| e.into_inner()).get(path) {
        return p.clone();
    }
    use sha2::Digest;
    let h = sha2::Sha256::digest(body.as_bytes());
    let tag: String = h[..12].iter().map(|b| format!("{b:02x}")).collect();
    let gz = gzip(body.as_bytes());
    let p = Arc::new(Prepared {
        tag,
        // Small files and ones that do not shrink go as they are.
        gzip: (body.len() >= 1024 && gz.len() < body.len()).then_some(gz),
    });
    cache
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(path.to_string(), p.clone());
    p
}

/// RFC 1952 member: header, raw deflate, CRC-32 and length.
fn gzip(data: &[u8]) -> Vec<u8> {
    // No name, no time (the same bytes every run), unknown OS.
    let mut out = vec![0x1f, 0x8b, 8, 0, 0, 0, 0, 0, 0, 255];
    out.extend(miniz_oxide::deflate::compress_to_vec(data, 9));
    out.extend(crc32fast::hash(data).to_le_bytes());
    out.extend((data.len() as u32).to_le_bytes());
    out
}

/// Whether the client takes gzip (`Accept-Encoding`, `q=0` refuses).
fn accepts_gzip(accept: Option<&str>) -> bool {
    let Some(accept) = accept else { return false };
    let mut star = None;
    for item in accept.split(',') {
        let mut parts = item.split(';');
        let coding = parts.next().unwrap_or("").trim().to_ascii_lowercase();
        let q = parts
            .filter_map(|p| p.trim().strip_prefix("q=").or(p.trim().strip_prefix("Q=")))
            .filter_map(|v| v.trim().parse::<f32>().ok())
            .next()
            .unwrap_or(1.0);
        match coding.as_str() {
            "gzip" | "x-gzip" => return q > 0.0,
            "*" => star = Some(q > 0.0),
            _ => {}
        }
    }
    star.unwrap_or(false)
}

/// Whether `If-None-Match` names this file (weak comparison: either copy).
fn not_modified(if_none_match: Option<&str>, tag: &str) -> bool {
    let Some(v) = if_none_match else { return false };
    v.split(',').any(|t| {
        let t = t.trim();
        let t = t.strip_prefix("W/").unwrap_or(t);
        t == "*" || t == format!("\"{tag}\"") || t == format!("\"{tag}-gz\"")
    })
}

/// A compiled-in text response as sent: 304 when the client already has
/// it, gzip when it takes that. Headers of `r` are kept.
pub fn finish(
    path: &str,
    r: Response,
    accept_encoding: Option<&str>,
    if_none_match: Option<&str>,
) -> (u16, Vec<(String, String)>, Vec<u8>) {
    let p = prepared(path, &r.body);
    let mut headers = r.headers;
    let gz = p.gzip.as_ref().filter(|_| accepts_gzip(accept_encoding));
    let tag = match gz {
        Some(_) => format!("\"{}-gz\"", p.tag),
        None => format!("\"{}\"", p.tag),
    };
    headers.push(("etag".into(), tag));
    if p.gzip.is_some() {
        headers.push(("vary".into(), "Accept-Encoding".into()));
    }
    if not_modified(if_none_match, &p.tag) {
        headers.retain(|(k, _)| k != "content-type");
        return (304, headers, Vec::new());
    }
    match gz {
        Some(g) => {
            headers.push(("content-encoding".into(), "gzip".into()));
            (r.status, headers, g.clone())
        }
        None => (r.status, headers, r.body.into_bytes()),
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn gzip_round_trips_and_is_smaller() {
        let r = super::asset("/app.js", false).unwrap();
        let body = r.body.clone();
        let (status, headers, bytes) = super::finish("/app.js", r, Some("gzip, deflate, br"), None);
        assert_eq!(status, 200);
        let h = |k: &str| headers.iter().find(|(n, _)| n == k).map(|(_, v)| v.clone());
        assert_eq!(h("content-encoding").as_deref(), Some("gzip"));
        assert_eq!(h("vary").as_deref(), Some("Accept-Encoding"));
        assert!(
            bytes.len() * 2 < body.len(),
            "{} of {}",
            bytes.len(),
            body.len()
        );
        assert_eq!(&bytes[..3], &[0x1f, 0x8b, 8]);
        let n = bytes.len();
        let plain = miniz_oxide::inflate::decompress_to_vec(&bytes[10..n - 8]).unwrap();
        assert_eq!(plain, body.as_bytes());
        assert_eq!(
            bytes[n - 8..n - 4],
            crc32fast::hash(body.as_bytes()).to_le_bytes()
        );
        assert_eq!(bytes[n - 4..], (body.len() as u32).to_le_bytes());
    }

    #[test]
    fn accept_encoding_and_if_none_match() {
        use super::{accepts_gzip as a, not_modified as nm};
        assert!(a(Some("gzip")));
        assert!(a(Some("deflate, GZIP;q=0.5")));
        assert!(a(Some("br;q=1.0, *;q=0.1")));
        assert!(!a(None));
        assert!(!a(Some("identity")));
        assert!(!a(Some("br")));
        assert!(!a(Some("gzip;q=0")));
        assert!(!a(Some("gzip; q=0.0, *")));
        assert!(!a(Some("*;q=0")));
        assert!(nm(Some("\"abc\""), "abc"));
        assert!(nm(Some("\"x\", W/\"abc-gz\""), "abc"));
        assert!(nm(Some("*"), "abc"));
        assert!(!nm(Some("\"abcd\""), "abc"));
        assert!(!nm(Some("abc"), "abc"));
        assert!(!nm(None, "abc"));
    }

    #[test]
    fn icons_are_pngs_of_the_named_size() {
        for (path, size) in [
            ("/icons/icon-192.png", 192),
            ("/icons/icon-512.png", 512),
            ("/icons/maskable-512.png", 512),
            ("/icons/badge-96.png", 96),
            ("/apple-touch-icon.png", 180),
        ] {
            let b = super::icon(path).unwrap();
            assert_eq!(&b[..8], b"\x89PNG\r\n\x1a\n", "{path}");
            let w = u32::from_be_bytes(b[16..20].try_into().unwrap());
            let h = u32::from_be_bytes(b[20..24].try_into().unwrap());
            assert_eq!((w, h), (size, size), "{path}");
        }
        assert!(super::icon("/icons/../Cargo.toml").is_none());
        // Every icon the manifest and service worker name is served.
        for line in super::MANIFEST.lines().chain(super::SW_JS.lines()) {
            if let Some(i) = line.find("\"/icons/") {
                let rest = &line[i + 1..];
                let path = &rest[..rest.find('"').unwrap()];
                assert!(super::icon(path).is_some(), "{path}");
            }
        }
    }

    #[test]
    fn every_script_and_style_the_page_names_is_served() {
        let mut n = 0;
        let attrs = ["src=\"", "href=\""]
            .iter()
            .flat_map(|a| super::INDEX.split(a).skip(1));
        for part in attrs.filter_map(|p| p.split('"').next()) {
            if part.ends_with(".js") || part.ends_with(".css") {
                assert!(super::asset(part, false).is_some(), "{part} not served");
                n += 1;
            }
        }
        assert!(n >= 11, "found only {n}");
    }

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
