//! The avatar face-tracking kit: MediaPipe's face landmarker (its
//! WebAssembly runtime and model), served to browsers so that avatar mode
//! can follow the face. The tracking runs in each browser; no picture comes
//! to the server. Not built in (about 19 MB): `tools/fetch-avatar-kit.sh`
//! downloads it, and `serve --avatar-kit DIR` serves it. Without it, avatars
//! move their mouth with the voice only.

use hyper::body::Bytes;
use std::path::Path;

/// The files, by the name under `/avatar-kit/`, and their types. Nothing
/// else in the directory is served.
pub const FILES: [(&str, &str); 4] = [
    ("vision_bundle.mjs", "text/javascript; charset=utf-8"),
    ("vision_wasm_internal.js", "text/javascript; charset=utf-8"),
    // The type lets the browser compile it while it downloads.
    ("vision_wasm_internal.wasm", "application/wasm"),
    ("face_landmarker.task", "application/octet-stream"),
];

pub struct Kit {
    files: Vec<Bytes>,
}

impl Kit {
    /// Reads every file into memory once; a missing one is an error now
    /// rather than a broken avatar later.
    pub fn load(dir: &Path) -> Result<Kit, String> {
        let mut files = Vec::new();
        for (name, _) in FILES {
            let p = dir.join(name);
            let b = std::fs::read(&p).map_err(|e| {
                format!(
                    "{}: {e} (tools/fetch-avatar-kit.sh {} puts the kit there)",
                    p.display(),
                    dir.display()
                )
            })?;
            if b.is_empty() {
                return Err(format!("{}: empty", p.display()));
            }
            files.push(Bytes::from(b));
        }
        Ok(Kit { files })
    }

    /// The file for a request path, with its type.
    pub fn get(&self, path: &str) -> Option<(&'static str, Bytes)> {
        let name = path.strip_prefix("/avatar-kit/")?;
        FILES
            .iter()
            .position(|(n, _)| *n == name)
            .map(|i| (FILES[i].1, self.files[i].clone()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn serves_only_its_files() {
        let dir = std::env::temp_dir().join(format!("tebektalk-kit-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let Err(e) = Kit::load(&dir) else {
            panic!("loaded an empty kit")
        };
        assert!(e.contains("fetch-avatar-kit"));
        for (name, _) in FILES {
            std::fs::write(dir.join(name), name).unwrap();
        }
        std::fs::write(dir.join("secret.txt"), "no").unwrap();
        let kit = Kit::load(&dir).unwrap();
        let (t, b) = kit.get("/avatar-kit/vision_wasm_internal.wasm").unwrap();
        assert_eq!(t, "application/wasm");
        assert_eq!(&b[..], b"vision_wasm_internal.wasm");
        for bad in [
            "/avatar-kit/secret.txt",
            "/avatar-kit/../avatar-kit/face_landmarker.task",
            "/avatar-kit/",
            "/face_landmarker.task",
        ] {
            assert!(kit.get(bad).is_none(), "{bad}");
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
