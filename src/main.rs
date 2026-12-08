use std::io::BufRead;
use std::path::PathBuf;
use std::sync::Arc;
use tebektalk::store::{Role, Store};

const USAGE: &str = "usage:
  tebektalk serve [--data DIR] [--listen ADDR] [--max-upload-mb N]
                  [--tls-cert FILE --tls-key FILE [--redirect-http ADDR] | --behind-tls-proxy]
                      (without either, only a loopback --listen address is allowed)
                  [--trusted-proxies CIDRS]   (proxies whose X-Forwarded-For names the client)
                  [--stun UDP-ADDR] [--ice-servers JSON]
                  [--turn URLS [--turn-ttl SECONDS]]   (short-lived credentials signed
                      with TEBEKTALK_TURN_SECRET, coturn use-auth-secret; ttl 12 hours)
                  [--s3 https://HOST/BUCKET[/PREFIX] [--s3-region REGION]]
                      (files in an S3-compatible bucket; keys in
                       TEBEKTALK_S3_ACCESS_KEY and TEBEKTALK_S3_SECRET_KEY)
                  [--avatar-kit DIR]   (face tracking for avatars; tools/fetch-avatar-kit.sh)
                  [--inquiry-email TO --inquiry-from FROM [--inquiry-scenario FILE]
                   [--widget-origins ORIGINS]]   (SMTP server in TEBEKTALK_SMTP)
                  [--oidc-issuer URL --oidc-client-id ID --public-url URL [--oidc-label TEXT]]
                                                 (client secret in TEBEKTALK_OIDC_SECRET)
                  [--no-push | [--push-subject mailto:ADDR|URL] [--push-preview on|off]]
  tebektalk bot add NAME [--display-name TEXT] [--data DIR]
      (prints a token for the bot to use as Authorization: Bearer)
  tebektalk user add NAME [--role admin|member|guest] [--display-name TEXT] [--data DIR]
  tebektalk user passwd NAME [--data DIR]
  tebektalk version        (prints the version and the program's SHA-256)
  tebektalk backup DEST-DIR [--data DIR]    (while the server runs; DEST-DIR must not exist)
  tebektalk restore BACKUP-DIR [--data DIR] (server stopped; the current data is kept aside)
  (every command refuses to run as root unless --allow-root)
      (both read the password from standard input)
  tebektalk import slack EXPORT-DIR [--data DIR]       (the unzipped workspace export)
  tebektalk import mattermost EXPORT.jsonl [--data DIR] (mmctl export, unzipped)
      (stop the server first; imported people sign in with the company account,
       matched by verified e-mail or user name, or get a password with user passwd)";

fn die(msg: &str) -> ! {
    eprintln!("{msg}");
    std::process::exit(2)
}

fn opt(args: &[String], name: &str) -> Option<String> {
    args.iter().position(|a| a == name).map(|i| {
        args.get(i + 1)
            .cloned()
            .unwrap_or_else(|| die(&format!("{name} needs a value")))
    })
}

fn open_store(args: &[String]) -> Arc<Store> {
    let dir = data_dir(args);
    std::fs::create_dir_all(&dir).unwrap_or_else(|e| die(&format!("{}: {e}", dir.display())));
    let db = dir.join("tebektalk.db");
    let store = Store::open(&db).unwrap_or_else(|e| die(&format!("cannot open database: {e:?}")));
    lock_down(&dir, &db, args.iter().any(|a| a == "--allow-root"));
    let max = match opt(args, "--max-upload-mb") {
        Some(v) => {
            v.parse::<u64>()
                .ok()
                .filter(|n| *n > 0)
                .unwrap_or_else(|| die("--max-upload-mb: a positive number"))
                * 1024
                * 1024
        }
        None => tebektalk::files::DEFAULT_MAX_UPLOAD,
    };
    let files = match bucket(args) {
        Some(b) => tebektalk::files::Files::with_bucket(&dir.join("files"), max, b),
        None => tebektalk::files::Files::new(&dir.join("files"), max),
    }
    .unwrap_or_else(|e| die(&format!("{}: {e}", dir.join("files").display())));
    store.set_files(files);
    Arc::new(store)
}

/// `--s3 URL [--s3-region REGION]`: uploaded files go to an S3-compatible
/// bucket, with the keys in TEBEKTALK_S3_ACCESS_KEY and TEBEKTALK_S3_SECRET_KEY
/// (kept off the command line).
fn bucket(args: &[String]) -> Option<tebektalk::s3::Bucket> {
    let url = opt(args, "--s3")?;
    let region = opt(args, "--s3-region").unwrap_or_else(|| "us-east-1".into());
    let env =
        |name: &str| std::env::var(name).unwrap_or_else(|_| die(&format!("--s3: set {name}")));
    let b = tebektalk::s3::Bucket::new(
        &url,
        &region,
        &env("TEBEKTALK_S3_ACCESS_KEY"),
        &env("TEBEKTALK_S3_SECRET_KEY"),
    )
    .unwrap_or_else(|e| die(&format!("--s3: {e}")));
    Some(b)
}

/// Website inquiries: `--inquiry-email TO` turns them on (mailed to TO,
/// from `--inquiry-from ADDR`, through the SMTP server in the environment
/// variable TEBEKTALK_SMTP, e.g. `smtps://user:password@mail.example.com`;
/// kept out of the command line, which other users of the machine can see).
/// `--inquiry-scenario FILE` replaces the built-in guide, and
/// `--widget-origins "https://www.example.com …"` lists the sites that may
/// embed the widget.
type Mailer = (
    tebektalk::mail::SmtpUrl,
    String,
    String,
    Arc<tokio::sync::Notify>,
);

fn setup_inquiries(args: &[String], app: &tebektalk::server::App) -> Option<Mailer> {
    let to = opt(args, "--inquiry-email")?;
    let from = opt(args, "--inquiry-from")
        .unwrap_or_else(|| die("--inquiry-from ADDRESS is needed with --inquiry-email"));
    for a in [&to, &from] {
        if !tebektalk::inquiry::is_email(a) {
            die(&format!("{a}: not an e-mail address"));
        }
    }
    let smtp = std::env::var("TEBEKTALK_SMTP").unwrap_or_else(|_| {
        die("set TEBEKTALK_SMTP (e.g. smtps://user:password@mail.example.com) for --inquiry-email")
    });
    let smtp = tebektalk::mail::SmtpUrl::parse(&smtp)
        .unwrap_or_else(|e| die(&format!("TEBEKTALK_SMTP: {e}")));
    let scenario = match opt(args, "--inquiry-scenario") {
        Some(f) => {
            let text = std::fs::read_to_string(&f).unwrap_or_else(|e| die(&format!("{f}: {e}")));
            tebektalk::inquiry::Scenario::parse(&text).unwrap_or_else(|e| die(&format!("{f}: {e}")))
        }
        None => tebektalk::inquiry::Scenario::default_korean(),
    };
    let origins: Vec<String> = opt(args, "--widget-origins")
        .unwrap_or_default()
        .split_whitespace()
        .map(|o| {
            if !(o.starts_with("https://") || o.starts_with("http://")) || o.contains(['\'', ';']) {
                die("--widget-origins: origins like https://www.example.com, separated by spaces");
            }
            o.trim_end_matches('/').to_string()
        })
        .collect();
    let wake = Arc::new(tokio::sync::Notify::new());
    let _ = app.api.inquiry.set(tebektalk::api::Inquiry {
        scenario: Arc::new(scenario),
        widget_origins: origins,
        wake: wake.clone(),
    });
    Some((smtp, from, to, wake))
}

/// Company-account sign-in: `--oidc-issuer URL --oidc-client-id ID
/// --public-url URL [--oidc-label TEXT]`, client secret in the environment
/// variable TEBEKTALK_OIDC_SECRET.
fn setup_oidc(args: &[String], app: &tebektalk::server::App) {
    let Some(issuer) = opt(args, "--oidc-issuer") else {
        return;
    };
    let client_id = opt(args, "--oidc-client-id")
        .unwrap_or_else(|| die("--oidc-client-id is needed with --oidc-issuer"));
    let public = opt(args, "--public-url").unwrap_or_else(|| die("--public-url (this server's address, e.g. https://chat.example.com) is needed with --oidc-issuer"));
    let secret = std::env::var("TEBEKTALK_OIDC_SECRET")
        .unwrap_or_else(|_| die("set TEBEKTALK_OIDC_SECRET for --oidc-issuer"));
    tebektalk::http_client::split_url(&issuer)
        .unwrap_or_else(|e| die(&format!("--oidc-issuer: {e}")));
    let label = opt(args, "--oidc-label").unwrap_or_else(|| "회사 계정으로 로그인".into());
    let o = tebektalk::oidc::Oidc::new(tebektalk::oidc::Config {
        issuer,
        client_id,
        client_secret: secret,
        redirect_uri: format!("{}/api/oidc/callback", public.trim_end_matches('/')),
        label,
    });
    let _ = app.api.oidc.set(Arc::new(o));
}

/// Peer-to-peer file settings: `--ice-servers JSON` (RTCIceServer list, e.g.
/// a TURN server) and `--stun ADDR` (run the built-in STUN server on a UDP
/// address; browsers use it at this server's host name).
/// Web Push (browser notifications), on unless `--no-push`.
fn setup_push(
    args: &[String],
    app: &tebektalk::server::App,
    store: &Store,
) -> Option<Arc<tebektalk::webpush::Push>> {
    if args.iter().any(|a| a == "--no-push") {
        return None;
    }
    // An explicit --push-subject must be valid. Falling back to --public-url
    // only when it is https: a plain-http address (local trial, tests) is not a
    // valid VAPID subject, and must not stop the server from starting.
    let subject = match opt(args, "--push-subject") {
        Some(s) if s.starts_with("mailto:") || s.starts_with("https://") => Some(s),
        Some(_) => die("--push-subject: mailto:ADDRESS or https://URL"),
        None => opt(args, "--public-url").filter(|u| u.starts_with("https://")),
    };
    let preview = match opt(args, "--push-preview").as_deref() {
        None | Some("on") => true,
        Some("off") => false,
        Some(_) => die("--push-preview: on or off"),
    };
    // Extra push hosts: only for tests against a local stand-in service.
    let extra_hosts = std::env::var("TEBEKTALK_PUSH_TEST_HOSTS")
        .map(|v| {
            v.split(',')
                .map(|h| h.trim().to_string())
                .filter(|h| !h.is_empty())
                .collect()
        })
        .unwrap_or_default();
    let secret = store
        .vapid_secret()
        .unwrap_or_else(|e| die(&format!("VAPID key: {e:?}")));
    let vapid =
        tebektalk::webpush::Vapid::from_secret(&secret, subject).unwrap_or_else(|e| die(&e));
    let push = Arc::new(tebektalk::webpush::Push {
        vapid,
        extra_hosts,
        preview,
        retry_delays: tebektalk::webpush::RETRY_DELAYS.to_vec(),
        wake: Default::default(),
    });
    let _ = app.api.push.set(push.clone());
    Some(push)
}

fn rtc_config(args: &[String]) -> (serde_json::Value, Option<String>) {
    let ice: serde_json::Value = match opt(args, "--ice-servers") {
        Some(j) => serde_json::from_str(&j)
            .ok()
            .filter(serde_json::Value::is_array)
            .unwrap_or_else(|| die("--ice-servers: a JSON list of RTCIceServer objects")),
        None => serde_json::json!([]),
    };
    let stun = opt(args, "--stun");
    let port = stun.as_deref().map(|a| {
        a.parse::<std::net::SocketAddr>()
            .unwrap_or_else(|_| die("--stun: an address like 0.0.0.0:3478"))
            .port()
    });
    (
        serde_json::json!({
            "ice_servers": ice,
            "stun_port": port,
            "avatar_kit": opt(args, "--avatar-kit").is_some(),
        }),
        stun,
    )
}

/// The data is readable by this account only, and the program does not run
/// as root: a flaw in it then reaches only its own files, and root-owned
/// data cannot lock out the service account later.
#[cfg(unix)]
fn lock_down(dir: &std::path::Path, db: &std::path::Path, allow_root: bool) {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    let meta = std::fs::metadata(db).unwrap_or_else(|e| die(&format!("{}: {e}", db.display())));
    if meta.uid() == 0 && !allow_root {
        die(
            "refusing to run as root: use a dedicated account (or --allow-root, e.g. in a container)",
        );
    }
    let set = |p: &std::path::Path, mode: u32| {
        if p.exists()
            && let Err(e) = std::fs::set_permissions(p, std::fs::Permissions::from_mode(mode))
        {
            die(&format!("{}: {e}", p.display()));
        }
    };
    set(dir, 0o700);
    for f in ["tebektalk.db", "tebektalk.db-wal", "tebektalk.db-shm"] {
        set(&dir.join(f), 0o600);
    }
}

#[cfg(not(unix))]
fn lock_down(_: &std::path::Path, _: &std::path::Path, _: bool) {}

fn data_dir(args: &[String]) -> PathBuf {
    PathBuf::from(opt(args, "--data").unwrap_or_else(|| "tebektalk-data".into()))
}

#[cfg(unix)]
fn set_private(p: &std::path::Path) {
    use std::os::unix::fs::PermissionsExt;
    let _ = std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o700));
}

#[cfg(not(unix))]
fn set_private(_: &std::path::Path) {}

/// Copies a directory tree (regular files only); returns the file count.
fn copy_tree(from: &std::path::Path, to: &std::path::Path) -> std::io::Result<usize> {
    if !from.is_dir() {
        return Ok(0);
    }
    std::fs::create_dir_all(to)?;
    let mut n = 0;
    for e in std::fs::read_dir(from)? {
        let e = e?;
        let t = e.file_type()?;
        let dest = to.join(e.file_name());
        if t.is_dir() {
            n += copy_tree(&e.path(), &dest)?;
        } else if t.is_file() {
            std::fs::copy(e.path(), &dest)?;
            n += 1;
        }
    }
    Ok(n)
}

/// Version and the SHA-256 of the running program, to compare with the
/// published release checksums.
fn identity() -> String {
    use sha2::Digest;
    let hash = std::env::current_exe()
        .and_then(std::fs::read)
        .map(|b| {
            sha2::Sha256::digest(&b)
                .iter()
                .map(|x| format!("{x:02x}"))
                .collect::<String>()
        })
        .unwrap_or_else(|e| format!("unknown ({e})"));
    format!(
        "tebektalk {} (binary sha256 {hash})",
        env!("CARGO_PKG_VERSION")
    )
}

/// Encryption on the way: built-in TLS (`--tls-cert`/`--tls-key`), or a TLS
/// proxy in front (`--behind-tls-proxy`). Without either, the server listens
/// only on loopback, so a forgotten setting never serves plain HTTP to the
/// network.
fn tls_options(args: &[String], listen: &str) -> Option<(PathBuf, PathBuf)> {
    let cert = opt(args, "--tls-cert");
    let key = opt(args, "--tls-key");
    let proxy = args.iter().any(|a| a == "--behind-tls-proxy");
    let files = match (cert, key) {
        (Some(c), Some(k)) => Some((PathBuf::from(c), PathBuf::from(k))),
        (None, None) => None,
        _ => die("--tls-cert and --tls-key go together"),
    };
    if files.is_some() && proxy {
        die("--tls-cert and --behind-tls-proxy: choose one");
    }
    if files.is_none() && opt(args, "--redirect-http").is_some() {
        die("--redirect-http needs --tls-cert and --tls-key");
    }
    if files.is_none() && !proxy && !is_loopback(listen) {
        die(&format!(
            "--listen {listen} is reachable from the network: give --tls-cert and --tls-key, \
             or --behind-tls-proxy if a TLS proxy in front handles encryption"
        ));
    }
    if files.is_some() || proxy {
        tebektalk::api::SECURE_COOKIES.store(true, std::sync::atomic::Ordering::Relaxed);
    }
    files
}

fn is_loopback(listen: &str) -> bool {
    match listen.parse::<std::net::SocketAddr>() {
        Ok(a) => a.ip().is_loopback(),
        Err(_) => listen
            .rsplit_once(':')
            .is_some_and(|(host, _)| host.eq_ignore_ascii_case("localhost")),
    }
}

/// A password from standard input (one line), at least 8 characters.
fn read_password() -> String {
    let mut password = String::new();
    std::io::stdin()
        .lock()
        .read_line(&mut password)
        .unwrap_or_else(|e| die(&e.to_string()));
    let password = password.trim_end_matches(['\r', '\n']).to_string();
    if password.chars().count() < 8 {
        die("password: at least 8 characters");
    }
    password
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("serve") => {
            let store = open_store(&args);
            let (rtc, stun) = rtc_config(&args);
            store.set_rtc(rtc);
            if let Some(urls) = opt(&args, "--turn") {
                let secret = std::env::var("TEBEKTALK_TURN_SECRET").unwrap_or_else(|_| {
                    die("--turn: put the relay's shared secret in TEBEKTALK_TURN_SECRET")
                });
                let ttl = opt(&args, "--turn-ttl")
                    .map(|t| t.parse().unwrap_or_else(|_| die("--turn-ttl: seconds")))
                    .unwrap_or(tebektalk::turn::DEFAULT_TTL);
                store.set_turn(
                    tebektalk::turn::Turn::new(&urls, &secret, ttl).unwrap_or_else(|e| die(&e)),
                );
            }
            let listen = opt(&args, "--listen").unwrap_or_else(|| "127.0.0.1:8080".into());
            let tls_files = tls_options(&args, &listen);
            let app = tebektalk::server::App::new(store.clone());
            if let Some(dir) = opt(&args, "--avatar-kit") {
                let kit = tebektalk::avatar_kit::Kit::load(std::path::Path::new(&dir))
                    .unwrap_or_else(|e| die(&format!("--avatar-kit: {e}")));
                let _ = app.avatar_kit.set(kit);
            }
            if let Some(list) = opt(&args, "--trusted-proxies") {
                let t = tebektalk::proxy::TrustedProxies::parse(&list)
                    .unwrap_or_else(|e| die(&format!("--trusted-proxies: {e}")));
                let _ = app.trusted_proxies.set(t);
            }
            let mailer = setup_inquiries(&args, &app);
            setup_oidc(&args, &app);
            let push = setup_push(&args, &app, &store);
            let rt = tokio::runtime::Runtime::new().unwrap_or_else(|e| die(&e.to_string()));
            rt.block_on(async {
                if let Some(b) = store.files().and_then(|f| f.bucket()) {
                    b.check()
                        .await
                        .unwrap_or_else(|e| die(&format!("--s3 {}: {e}", b.display())));
                    println!("files go to {}", b.display());
                    let local = std::fs::read_dir(data_dir(&args).join("files"))
                        .map(|rd| rd.flatten().filter(|e| e.file_name() != "tmp").count())
                        .unwrap_or(0);
                    if local > 0 {
                        eprintln!(
                            "warning: files stored on disk before --s3 are not served; copy \
                             DATA/files/*/* to the same ab/KEY names under the bucket prefix"
                        );
                    }
                }
                let listener = tokio::net::TcpListener::bind(&listen)
                    .await
                    .unwrap_or_else(|e| die(&format!("{listen}: {e}")));
                let tls = tls_files.map(|(cert, key)| {
                    tebektalk::tls::acceptor(cert, key)
                        .unwrap_or_else(|e| die(&format!("TLS: {e}")))
                });
                let scheme = if tls.is_some() { "https" } else { "http" };
                eprintln!("{}", identity());
                eprintln!("tebektalk listening on {scheme}://{listen}");
                if let Some(addr) = opt(&args, "--redirect-http") {
                    let l = tokio::net::TcpListener::bind(&addr)
                        .await
                        .unwrap_or_else(|e| die(&format!("--redirect-http {addr}: {e}")));
                    let port = listener.local_addr().map(|a| a.port()).unwrap_or(443);
                    eprintln!("redirecting http://{addr} to https");
                    tokio::spawn(tebektalk::server::redirect_to_https(l, port));
                }
                if let Some(addr) = stun {
                    let sock = tokio::net::UdpSocket::bind(&addr)
                        .await
                        .unwrap_or_else(|e| die(&format!("--stun {addr}: {e}")));
                    eprintln!("STUN on udp {addr}");
                    tokio::spawn(tebektalk::stun::serve(sock));
                }
                if let Some((smtp, from, to, wake)) = mailer {
                    tokio::spawn(tebektalk::mail::run_inquiries(
                        store.clone(),
                        smtp,
                        from,
                        to,
                        wake,
                    ));
                }
                if let Some(p) = push {
                    tokio::spawn(tebektalk::webpush::run(
                        store.clone(),
                        app.api.hub.clone(),
                        p,
                    ));
                }
                match tls {
                    Some(t) => tebektalk::server::serve_tls(listener, app, t).await,
                    None => tebektalk::server::serve(listener, app).await,
                }
            });
        }
        Some("user") if args.get(1).map(String::as_str) == Some("add") => {
            let name = args.get(2).cloned().unwrap_or_else(|| die(USAGE));
            let role = Role::parse(&opt(&args, "--role").unwrap_or_else(|| "member".into()))
                .unwrap_or_else(|| die("--role: admin, member or guest"));
            let display = opt(&args, "--display-name").unwrap_or_default();
            let password = read_password();
            let hash = tebektalk::auth::hash_password(&password).unwrap_or_else(|e| die(&e));
            let store = open_store(&args);
            match store.create_user(&name, &display, &hash, role) {
                Ok(u) => println!("created user {} (id {})", u.name, u.id),
                Err(e) => die(&format!("{e:?}")),
            }
        }
        Some("version") => println!("{}", identity()),
        Some("backup") => {
            let dest = args.get(1).map(PathBuf::from).unwrap_or_else(|| die(USAGE));
            if dest.exists() {
                die(&format!(
                    "{}: exists already; give a new directory",
                    dest.display()
                ));
            }
            let store = open_store(&args);
            let data = data_dir(&args);
            std::fs::create_dir_all(&dest)
                .unwrap_or_else(|e| die(&format!("{}: {e}", dest.display())));
            set_private(&dest);
            // The database first (a consistent snapshot), then the files: a
            // file deleted meanwhile is simply missing; none it names is.
            store
                .backup_to(&dest.join("tebektalk.db"))
                .unwrap_or_else(|e| die(&format!("backup failed: {e:?}")));
            let n = copy_tree(&data.join("files"), &dest.join("files"))
                .unwrap_or_else(|e| die(&format!("copying files: {e}")));
            println!("backed up the database and {n} files to {}", dest.display());
        }
        Some("restore") => {
            let src = args.get(1).map(PathBuf::from).unwrap_or_else(|| die(USAGE));
            if !src.join("tebektalk.db").is_file() {
                die(&format!("{}: no tebektalk.db in it", src.display()));
            }
            let data = data_dir(&args);
            if data.exists() {
                // Nothing is deleted: the current data moves aside.
                let aside = data.with_file_name(format!(
                    "{}.before-restore-{}",
                    data.file_name().and_then(|n| n.to_str()).unwrap_or("data"),
                    tebektalk::util::now()
                ));
                std::fs::rename(&data, &aside)
                    .unwrap_or_else(|e| die(&format!("moving {} aside: {e}", data.display())));
                println!("the current data is now in {}", aside.display());
            }
            std::fs::create_dir_all(&data)
                .unwrap_or_else(|e| die(&format!("{}: {e}", data.display())));
            std::fs::copy(src.join("tebektalk.db"), data.join("tebektalk.db"))
                .unwrap_or_else(|e| die(&format!("copying the database: {e}")));
            let n = copy_tree(&src.join("files"), &data.join("files"))
                .unwrap_or_else(|e| die(&format!("copying files: {e}")));
            let store = open_store(&args);
            let jump = store
                .after_restore()
                .unwrap_or_else(|e| die(&format!("{e:?}")));
            println!(
                "restored the database and {n} files; connected clients will reload (events now start after {jump})"
            );
        }
        Some("user") if args.get(1).map(String::as_str) == Some("passwd") => {
            let name = args.get(2).cloned().unwrap_or_else(|| die(USAGE));
            let password = read_password();
            let hash = tebektalk::auth::hash_password(&password).unwrap_or_else(|e| die(&e));
            let store = open_store(&args);
            match store.set_password(&name, &hash) {
                Ok(u) => println!("password set for {} (id {})", u.name, u.id),
                Err(e) => die(&format!("{name}: {e:?}")),
            }
        }
        Some("import") => {
            let what = args.get(1).map(String::as_str);
            let src = args.get(2).map(PathBuf::from).unwrap_or_else(|| die(USAGE));
            let imp = match what {
                Some("slack") => tebektalk::import::slack(&src),
                Some("mattermost") => tebektalk::import::mattermost(&src),
                _ => die(USAGE),
            }
            .unwrap_or_else(|e| die(&format!("cannot read the export: {e}")));
            eprintln!(
                "read {} people, {} conversations, {} messages",
                imp.users.len(),
                imp.channels.len(),
                imp.messages.len()
            );
            let store = open_store(&args);
            let r = store
                .import(&imp)
                .unwrap_or_else(|e| die(&format!("import failed, nothing written: {e:?}")));
            // Merge the new search index now, so the first searches are fast.
            while store.search_merge_step(1024).unwrap_or(false) {}
            println!(
                "people: {} new, {} already here; conversations: {} new, {} already here; \
                 messages: {}; replies whose thread was missing (kept as messages): {}; skipped: {}",
                r.users_created,
                r.users_matched,
                r.channels_created,
                r.channels_matched,
                r.messages,
                r.replies_without_parent,
                r.skipped
            );
        }
        Some("bot") if args.get(1).map(String::as_str) == Some("add") => {
            let name = args.get(2).cloned().unwrap_or_else(|| die(USAGE));
            let display = opt(&args, "--display-name").unwrap_or_default();
            let store = open_store(&args);
            let user = store
                .create_user(&name, &display, "", Role::Member)
                .unwrap_or_else(|e| die(&format!("{e:?}")));
            // Ten years: a bot token is revoked by disabling the bot.
            let token = store
                .create_session_for(user.id, 10 * 365 * 86400)
                .unwrap_or_else(|e| die(&format!("{e:?}")));
            println!("created bot {} (id {})", user.name, user.id);
            println!("token: {token}");
        }
        _ => die(USAGE),
    }
}
