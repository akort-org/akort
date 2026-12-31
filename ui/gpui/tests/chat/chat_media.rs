use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

#[path = "chat_media/composer.rs"]
mod composer;
#[path = "chat_media/decode.rs"]
mod decode;
#[path = "chat_media/files.rs"]
mod files;
#[path = "chat_media/host.rs"]
mod host;
#[path = "chat_media/overlays.rs"]
mod overlays;
#[path = "chat_media/real_daemon.rs"]
mod real_daemon;
#[path = "chat_media/rich_text.rs"]
mod rich_text;
#[path = "chat_media/sanitize.rs"]
mod sanitize;

const PNG_4X3: &[u8] = &[
    137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 0, 0, 4, 0, 0, 0, 3, 8, 2, 0,
    0, 0, 59, 150, 57, 145, 0, 0, 0, 17, 73, 68, 65, 84, 120, 156, 99, 252, 207, 128, 0, 76, 72,
    108, 84, 14, 0, 38, 118, 1, 5, 147, 94, 205, 58, 0, 0, 0, 0, 73, 69, 78, 68, 174, 66, 96, 130,
];

const SAFE_SVG: &[u8] =
    br#"<svg xmlns="http://www.w3.org/2000/svg" width="32" height="24"><rect width="32" height="24" /></svg>"#;

fn mk_png(width: u32, height: u32) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(b"\x89PNG\r\n\x1a\n");
    out.extend_from_slice(&13u32.to_be_bytes());
    out.extend_from_slice(b"IHDR");
    out.extend_from_slice(&width.to_be_bytes());
    out.extend_from_slice(&height.to_be_bytes());
    out.extend_from_slice(&[8, 2, 0, 0, 0]);
    out.extend_from_slice(&0u32.to_be_bytes());
    out
}

fn mk_vp8x(width: u32, height: u32, animated: bool) -> Vec<u8> {
    let w = width - 1;
    let h = height - 1;
    let mut out = Vec::new();
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&22u32.to_le_bytes());
    out.extend_from_slice(b"WEBP");
    out.extend_from_slice(b"VP8X");
    out.extend_from_slice(&10u32.to_le_bytes());
    out.push(if animated { 0x02 } else { 0x00 });
    out.extend_from_slice(&[0, 0, 0]);
    out.extend_from_slice(&[w as u8, (w >> 8) as u8, (w >> 16) as u8]);
    out.extend_from_slice(&[h as u8, (h >> 8) as u8, (h >> 16) as u8]);
    out
}

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(label: &str) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let n = NEXT.fetch_add(1, Ordering::SeqCst);
        let path = std::env::temp_dir().join(format!(
            "akort-chat-media-{label}-{}-{n}",
            std::process::id()
        ));
        std::fs::create_dir_all(&path).expect("create temp dir");
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}
