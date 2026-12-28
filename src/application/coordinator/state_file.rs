//! The state file: the Desired state on the Coordinator's disk (ADR 0003).

use crate::domain::coordinator::DesiredState;
use crate::infra::private_file::write_private;
use anyhow::{Context, Result};
use std::path::Path;

/// Load the state file; a missing file means an empty cluster. A corrupt file
/// is an error rather than a silent reset: losing the Desired state is only
/// ever an explicit act.
pub(super) async fn load(path: &Path) -> Result<DesiredState> {
    match tokio::fs::read(path).await {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .with_context(|| format!("state file {} is corrupt", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(DesiredState::default()),
        Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
    }
}

/// Write the state file whole, readable by its owner only: it holds the Secrets.
pub(super) async fn save(path: &Path, state: &DesiredState) -> Result<()> {
    let json = serde_json::to_string_pretty(state)?;
    let path = path.to_path_buf();
    tokio::task::spawn_blocking(move || {
        write_private(&path, json.as_bytes()).with_context(|| format!("writing {}", path.display()))
    })
    .await?
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::coordinator::{MachineRecord, Service};
    use crate::domain::{LabelConstraint, ServiceSpec};
    use roddare_sdk::VolumeState;
    use std::collections::BTreeMap;

    /// Only placement assigns a Machine; reading one from a file is the other way
    /// to a Service that has one.
    fn assigned_to_m1(spec: ServiceSpec) -> Service {
        serde_json::from_value(serde_json::json!({ "spec": spec, "machine": "m1" })).unwrap()
    }

    fn sample_state() -> DesiredState {
        let mut services = BTreeMap::new();
        services.insert(
            "web".to_string(),
            assigned_to_m1(ServiceSpec {
                files: Vec::new(),
                devices: Vec::new(),
                cap_add: Vec::new(),
                shm_size: None,
                ulimits: BTreeMap::new(),
                mounts: Vec::new(),
                ports: Vec::new(),
                name: "web".into(),
                image: "nginx:alpine".into(),
                user: None,
                command: Some(vec!["nginx".into(), "-g".into(), "daemon off;".into()]),
                env: [("PORT".to_string(), "80".into())].into(),
                on: None,
                constraints: vec![LabelConstraint {
                    key: "gpu".into(),
                    value: "true".into(),
                }],
            }),
        );
        let mut machines = BTreeMap::new();
        machines.insert(
            "m1".to_string(),
            MachineRecord {
                name: "m1".into(),
                labels: [("os".to_string(), "linux".to_string())].into(),
                subnet_index: None,
                lan_ipv4: Some("192.168.1.10".parse().unwrap()),
                lan_ipv6: None,
            },
        );
        DesiredState {
            services,
            machines,
            volumes: BTreeMap::new(),
            secrets: BTreeMap::new(),
            access_keys: BTreeMap::new(),
            forwardings: BTreeMap::new(),
        }
    }

    #[tokio::test]
    async fn persistence_round_trip() {
        let dir = std::env::temp_dir().join(format!("roddare-state-test-{}", std::process::id()));
        tokio::fs::create_dir_all(&dir).await.unwrap();
        let path = dir.join("desired-state.json");
        let state = sample_state();

        save(&path, &state).await.unwrap();
        assert_eq!(load(&path).await.unwrap(), state);
        // No temporary file left behind.
        assert!(!dir.join(".desired-state.json.tmp").exists());
        tokio::fs::remove_dir_all(&dir).await.unwrap();
    }

    #[tokio::test]
    async fn missing_file_is_an_empty_cluster() {
        let path = std::env::temp_dir().join("roddare-definitely-missing.json");
        let _ = tokio::fs::remove_file(&path).await;
        assert_eq!(load(&path).await.unwrap(), DesiredState::default());
    }

    #[tokio::test]
    async fn a_corrupt_file_is_an_error_and_not_an_empty_cluster() {
        let path =
            std::env::temp_dir().join(format!("roddare-corrupt-state-{}", std::process::id()));
        tokio::fs::write(&path, "{").await.unwrap();
        let error = load(&path).await.unwrap_err().to_string();
        assert!(error.contains("is corrupt"), "{error}");
        tokio::fs::remove_file(&path).await.unwrap();
    }

    #[tokio::test]
    async fn a_volume_saved_without_a_state_is_active() {
        let path =
            std::env::temp_dir().join(format!("roddare-volume-state-{}", std::process::id()));
        // `removed_volumes` is no field of the Desired state: it is ignored, and
        // the data it names stays on disk.
        let saved = r#"{"services":{},"machines":{},
            "volumes":{"data":{"name":"data","machine":"m1"}},
            "removed_volumes":{"m1":["old"]}}"#;
        tokio::fs::write(&path, saved).await.unwrap();
        let state = load(&path).await.unwrap();
        assert_eq!(state.volumes["data"].state, VolumeState::Active);
        assert_eq!(state.volumes.len(), 1);
        tokio::fs::remove_file(&path).await.unwrap();
    }
}
