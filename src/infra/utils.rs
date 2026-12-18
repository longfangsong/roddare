//! Small helpers shared across infra modules.

use serde::Deserialize;

/// Deserialize a field that may be absent or explicitly `null` into a list;
/// Docker Hub image configs commonly carry `"Entrypoint": null` / `"Cmd": null`.
pub fn null_as_empty<'de, D>(deserializer: D) -> std::result::Result<Vec<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(Option::<Vec<String>>::deserialize(deserializer)?.unwrap_or_default())
}
