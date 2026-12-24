//! Loads the library art kept on this computer: pictures chosen in Aurora
//!
//! There is deliberately no general `file://` image loader, because web pages,
//! chat and profiles can name any picture address. This one only opens files
//! that Aurora itself found and passed to [`uri`].

use egui::load::{Bytes, BytesLoadResult, BytesLoader, BytesPoll, LoadError};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};

const MAX_BYTES: u64 = 32 << 20;

static KNOWN: LazyLock<Mutex<HashMap<String, PathBuf>>> = LazyLock::new(Default::default);

/// The address to draw a local picture with. Never call this with a path that
/// came from the network.
pub fn uri(path: &Path) -> String {
    let uri = format!("file://{}", path.display().to_string().replace('\\', "/"));
    KNOWN.lock().unwrap().insert(uri.clone(), path.to_path_buf());
    uri
}

pub fn install(ctx: &egui::Context) {
    ctx.add_bytes_loader(Arc::new(LocalArt));
}

struct LocalArt;

impl BytesLoader for LocalArt {
    fn id(&self) -> &str {
        egui::generate_loader_id!(LocalArt)
    }

    fn load(&self, _: &egui::Context, uri: &str) -> BytesLoadResult {
        let Some(path) = KNOWN.lock().unwrap().get(uri).cloned() else {
            return Err(LoadError::NotSupported);
        };
        // "HTTP 4…" tells the widgets to show the fallback art without retrying.
        match std::fs::metadata(&path) {
            Ok(m) if m.is_file() && m.len() <= MAX_BYTES => {}
            Ok(_) => return Err(LoadError::Loading("HTTP 413 picture too large".into())),
            Err(e) => return Err(LoadError::Loading(format!("HTTP 404 {e}"))),
        }
        let bytes = std::fs::read(&path).map_err(|e| LoadError::Loading(format!("HTTP 404 {e}")))?;
        Ok(BytesPoll::Ready { size: None, bytes: Bytes::from(bytes), mime: None })
    }

    // Nothing is kept: egui holds on to the decoded picture.
    fn forget(&self, _: &str) {}
    fn forget_all(&self) {}
    fn byte_size(&self) -> usize {
        0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_known_files_load() {
        let dir = std::env::temp_dir().join(format!("aurora-local-art-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (known, other) = (dir.join("1p.png"), dir.join("2p.png"));
        std::fs::write(&known, b"known").unwrap();
        std::fs::write(&other, b"other").unwrap();
        let ctx = egui::Context::default();
        install(&ctx);

        let known_uri = uri(&known);
        assert!(matches!(ctx.try_load_bytes(&known_uri), Ok(BytesPoll::Ready { bytes, .. }) if &bytes[..] == b"known"));
        let other_uri = known_uri.replace("1p.png", "2p.png");
        for refused in [other_uri.as_str(), "file:///etc/passwd", "file://attacker/share/a.png"] {
            assert!(matches!(ctx.try_load_bytes(refused), Err(LoadError::NoMatchingBytesLoader)), "{refused} was opened");
        }

        std::fs::remove_file(&known).unwrap();
        assert!(matches!(ctx.try_load_bytes(&known_uri), Err(LoadError::Loading(e)) if e.starts_with("HTTP 4")));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
