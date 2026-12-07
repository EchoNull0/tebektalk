use std::io::BufRead;
use std::path::PathBuf;
use std::sync::Arc;
use tebektalk::store::{Role, Store};

const USAGE: &str = "usage:
  tebektalk serve [--data DIR] [--listen ADDR] [--max-upload-mb N]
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

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("serve") => {
            let store = open_store(&args);
            let listen = opt(&args, "--listen").unwrap_or_else(|| "127.0.0.1:8080".into());
            let rt = tokio::runtime::Runtime::new().unwrap_or_else(|e| die(&e.to_string()));
            rt.block_on(async {
                let listener = tokio::net::TcpListener::bind(&listen)
                    .await
                    .unwrap_or_else(|e| die(&format!("{listen}: {e}")));
                eprintln!("tebektalk listening on http://{listen}");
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
