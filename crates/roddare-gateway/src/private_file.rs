//! Files that hold a secret, such as a private key: only their owner may read
//! them.

use std::io::{Result, Write as _};
use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};
use std::path::Path;

const MODE: u32 = 0o600;

/// Write a file whole, by renaming a temporary one from the same directory into
/// place. A crash or power cut leaves the old content or the new, never a part of
/// it, and at no moment can another user open the new one.
pub fn write_private(path: &Path, content: &[u8]) -> Result<()> {
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let tmp = path.with_file_name(format!(".{name}.tmp"));
    // The mode only applies to a file this creates.
    std::fs::remove_file(&tmp).ok();
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(MODE)
        .open(&tmp)?;
    file.write_all(content)?;
    // On disk before the rename is, or a power cut could leave an empty file.
    file.sync_all()?;
    std::fs::rename(&tmp, path)
}

/// Take a file that is already there away from other users.
pub fn make_private(path: &Path) -> Result<()> {
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(MODE))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::Permissions;

    #[test]
    fn a_private_file_replaces_one_others_could_read() {
        let path = std::env::temp_dir().join(format!(
            "roddare-gateway-private-file-test-{}",
            std::process::id()
        ));
        let mode = || path.metadata().unwrap().permissions().mode() & 0o777;
        let open_up = || std::fs::set_permissions(&path, Permissions::from_mode(0o644));
        std::fs::write(&path, "old and longer").unwrap();
        open_up().unwrap();

        write_private(&path, b"new").unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"new");
        assert_eq!(mode(), 0o600);

        open_up().unwrap();
        make_private(&path).unwrap();
        assert_eq!(mode(), 0o600);
        std::fs::remove_file(&path).unwrap();
    }
}
