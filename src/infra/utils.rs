//! Small helpers shared across infra modules.

use anyhow::{Context, Result};
use serde::Deserialize;
use std::path::Path;

/// Create a directory, and any missing parent, that only its owner may enter.
///
/// For whatever holds a container's files. They keep their setuid bits, and a
/// user of the Machine who could reach one would run it as root on the host; and
/// they may hold secrets while being readable to the user the container runs as.
pub fn create_private_dir(dir: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::create_dir_all(dir)
        .and_then(|()| std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700)))
        .with_context(|| format!("creating private directory {}", dir.display()))
}

/// Deserialize a field that may be absent or explicitly `null` into a list;
/// Docker Hub image configs commonly carry `"Entrypoint": null` / `"Cmd": null`.
pub fn null_as_empty<'de, D>(deserializer: D) -> std::result::Result<Vec<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(Option::<Vec<String>>::deserialize(deserializer)?.unwrap_or_default())
}
