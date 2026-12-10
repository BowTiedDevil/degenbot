//! The one atomic-file-write helper the evm2 stores share: a temporary
//! sibling, a flushed write, and a rename, so a concurrent reader observes the
//! old record or the new one and never a partial one.
//!
//! Two stores persist records this way (`aot_store`, `hook_slots`); the
//! helper lives here, outside both, so neither has to restate the idiom or
//! carry a comment claiming they cannot share it.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

/// Write `bytes` to `path` through a temporary sibling and a rename.
///
/// # Errors
///
/// Returns the create/write/sync/rename failure. The temporary sibling is
/// removed first, so a failed write leaves no debris behind.
pub(crate) fn write_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let tmp = temporary_sibling(path);
    let write = || -> std::io::Result<()> {
        let mut file = fs::File::create(&tmp)?;
        file.write_all(bytes)?;
        file.sync_all()
    };
    if let Err(error) = write() {
        let _ = fs::remove_file(&tmp);
        return Err(error);
    }
    fs::rename(&tmp, path).inspect_err(|_| {
        let _ = fs::remove_file(&tmp);
    })
}

/// A private, unique sibling path for the atomic write.
fn temporary_sibling(path: &Path) -> PathBuf {
    static SEQUENCE: AtomicU64 = AtomicU64::new(0);
    let sequence = SEQUENCE.fetch_add(1, Ordering::Relaxed);
    let name = path
        .file_name()
        .map_or_else(String::new, |name| name.to_string_lossy().into_owned());
    path.with_file_name(format!(".{name}.tmp-{}-{sequence}", std::process::id()))
}
