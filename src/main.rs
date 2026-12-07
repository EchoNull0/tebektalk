use std::io::BufRead;
use std::path::PathBuf;
use std::sync::Arc;
use tebektalk::store::{Role, Store};

const USAGE: &str = "usage:
  tebektalk serve [--data DIR] [--listen ADDR] [--max-upload-mb N]
                  [--stun UDP-ADDR] [--ice-servers JSON]
  tebektalk user add NAME [--role admin|member|guest] [--display-name TEXT] [--data DIR]
      (reads the password from standard input)";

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
    let dir = PathBuf::from(opt(args, "--data").unwrap_or_else(|| "tebektalk-data".into()));
    std::fs::create_dir_all(&dir).unwrap_or_else(|e| die(&format!("{}: {e}", dir.display())));
    let store = Store::open(&dir.join("tebektalk.db"))
        .unwrap_or_else(|e| die(&format!("cannot open database: {e:?}")));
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
    let files = tebektalk::files::Files::new(&dir.join("files"), max)
        .unwrap_or_else(|e| die(&format!("{}: {e}", dir.join("files").display())));
    store.set_files(files);
    Arc::new(store)
}

/// Peer-to-peer file settings: `--ice-servers JSON` (RTCIceServer list, e.g.
/// a TURN server) and `--stun ADDR` (run the built-in STUN server on a UDP
/// address; browsers use it at this server's host name).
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
        serde_json::json!({"ice_servers": ice, "stun_port": port}),
        stun,
    )
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("serve") => {
            let store = open_store(&args);
            let (rtc, stun) = rtc_config(&args);
            store.set_rtc(rtc);
            let listen = opt(&args, "--listen").unwrap_or_else(|| "127.0.0.1:8080".into());
            let rt = tokio::runtime::Runtime::new().unwrap_or_else(|e| die(&e.to_string()));
            rt.block_on(async {
                let listener = tokio::net::TcpListener::bind(&listen)
                    .await
                    .unwrap_or_else(|e| die(&format!("{listen}: {e}")));
                eprintln!("tebektalk listening on http://{listen}");
                if let Some(addr) = stun {
                    let sock = tokio::net::UdpSocket::bind(&addr)
                        .await
                        .unwrap_or_else(|e| die(&format!("--stun {addr}: {e}")));
                    eprintln!("STUN on udp {addr}");
                    tokio::spawn(tebektalk::stun::serve(sock));
                }
                tebektalk::server::serve(listener, tebektalk::server::App::new(store)).await;
            });
        }
        Some("user") if args.get(1).map(String::as_str) == Some("add") => {
            let name = args.get(2).cloned().unwrap_or_else(|| die(USAGE));
            let role = Role::parse(&opt(&args, "--role").unwrap_or_else(|| "member".into()))
                .unwrap_or_else(|| die("--role: admin, member or guest"));
            let display = opt(&args, "--display-name").unwrap_or_default();
            let mut password = String::new();
            std::io::stdin()
                .lock()
                .read_line(&mut password)
                .unwrap_or_else(|e| die(&e.to_string()));
            let password = password.trim_end_matches(['\r', '\n']);
            if password.chars().count() < 8 {
                die("password: at least 8 characters");
            }
            let hash = tebektalk::auth::hash_password(password).unwrap_or_else(|e| die(&e));
            let store = open_store(&args);
            match store.create_user(&name, &display, &hash, role) {
                Ok(u) => println!("created user {} (id {})", u.name, u.id),
                Err(e) => die(&format!("{e:?}")),
            }
        }
        _ => die(USAGE),
    }
}
