//! The Desired state: what the cluster is asked to maintain, the rules over it
//! that concern declarations alone (service validation, label changes, subnet
//! indices), and its persistence on disk. Questions that need the observed
//! state too live in [`super`].

use super::placement::{
    machine_satisfies, pinned_machine, port_conflict_on, validate_spec, validate_volume_name,
};
use crate::domain::{AccessKeyRecord, MachineRecord, Service, ServiceSpec, Volume};
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

/// Why a label change was refused. The application layer maps each variant
/// to an HTTP status; the domain never sees one.
#[derive(Debug)]
pub enum LabelChangeError {
    /// The Machine has not joined, so it has no labels to change.
    NotJoined,
    /// `os` and `arch` are detected from the Docker daemon and cannot be
    /// set by hand; the rejected keys are listed here.
    DetectedKeys(Vec<String>),
    /// The Desired state could not be persisted. Carries the cause.
    SaveFailed(anyhow::Error),
}

impl std::fmt::Display for LabelChangeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            LabelChangeError::NotJoined => write!(f, "Machine has not joined"),
            LabelChangeError::DetectedKeys(keys) => write!(
                f,
                "{} detected from the Docker daemon and cannot be set by hand",
                keys.join(", ")
            ),
            LabelChangeError::SaveFailed(e) => write!(f, "{e:#}"),
        }
    }
}

impl std::error::Error for LabelChangeError {}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct DesiredState {
    pub services: BTreeMap<String, Service>,
    pub machines: BTreeMap<String, MachineRecord>,
    /// Volumes declared on specific Machines. They exist on their own: a
    /// Service mounting one is what makes it a Pinned Service.
    #[serde(default)]
    pub volumes: BTreeMap<String, Volume>,
    /// Access keys: name and the SHA-256 hash of the secret (PRD 0003).
    #[serde(default)]
    pub access_keys: BTreeMap<String, AccessKeyRecord>,
}

impl DesiredState {
    /// Create a named Access key. Returns the plaintext secret once; only its
    /// SHA-256 hash is kept. Names must be unique.
    pub fn create_access_key(&mut self, name: String) -> Result<String, String> {
        if name.trim().is_empty() {
            return Err("Access key name must not be empty".to_string());
        }
        if self.access_keys.contains_key(&name) {
            return Err(format!("Access key '{name}' already exists"));
        }
        let secret = random_secret()?;
        self.access_keys.insert(
            name.clone(),
            AccessKeyRecord {
                name,
                hash: hash_access_key(&secret),
            },
        );
        Ok(secret)
    }

    /// Revoke an Access key by name. Returns whether it existed.
    pub fn revoke_access_key(&mut self, name: &str) -> bool {
        self.access_keys.remove(name).is_some()
    }

    /// The name of the Access key matching `secret`, if any.
    pub fn verify_access_key(&self, secret: &str) -> Option<&str> {
        let hash = hash_access_key(secret);
        self.access_keys
            .values()
            .find(|k| k.hash == hash)
            .map(|k| k.name.as_str())
    }

    /// A Keeper joins under its Machine name. Rejoining under an existing
    /// name is the same Machine reconnecting; labels merge, so operator-set
    /// ones survive a Keeper restart.
    pub fn join_machine(&mut self, name: String, labels: BTreeMap<String, String>) {
        let needs_index = match self.machines.get(&name) {
            Some(m) => m.subnet_index.is_none(),
            None => true,
        };
        // Computed before any mutable borrow of `machines` is live:
        // `next_free_subnet_index` reads every Machine's index.
        let index = if needs_index {
            next_free_subnet_index(&self.machines)
        } else {
            None
        };

        // The entry is created under the Machine's own name; `or_insert_with`
        // cannot see it, so the name is filled in here rather than left empty.
        let machine = self
            .machines
            .entry(name.clone())
            .or_insert_with(|| MachineRecord {
                name: String::new(),
                labels: BTreeMap::new(),
                subnet_index: None,
            });
        machine.name = name;
        for (k, v) in labels {
            machine.labels.insert(k, v);
        }
        if needs_index {
            machine.subnet_index = index;
        }
    }

    /// Declare a Service. A duplicate name is rejected (story 19). The new
    /// Service starts unassigned; `place_unassigned_services` gives it a
    /// Machine if one qualifies.
    pub fn create_service(&mut self, spec: ServiceSpec) -> Result<(), String> {
        validate_spec(&spec, &self.volumes)?;
        if self.services.contains_key(&spec.name) {
            return Err(format!("service '{}' already exists", spec.name));
        }
        // Pinned to a Machine that already answers on one of these ports: the
        // conflict is knowable now, so it is refused rather than left to wait.
        let pinned = spec
            .on
            .clone()
            .or_else(|| pinned_machine(&spec, &self.volumes).map(|m| m.to_string()));
        if let Some(on) = &pinned
            && let Some((port, holder)) = port_conflict_on(&self.services, on, &spec, &spec.name)
        {
            return Err(format!(
                "Machine port {port} on {on} is already a Machine port of '{holder}'"
            ));
        }
        let name = spec.name.clone();
        self.services.insert(
            name,
            Service {
                spec,
                machine: None,
            },
        );
        Ok(())
    }

    /// Replace a Service's declaration. If the new constraints no longer fit
    /// the current Machine, the assignment is cleared so the Service is
    /// placed again (story 20). Returns whether the Service exists.
    pub fn update_service(&mut self, name: &str, spec: ServiceSpec) -> Result<bool, String> {
        validate_spec(&spec, &self.volumes)?;
        let Some(current) = self.services.get(name) else {
            return Ok(false);
        };
        let machine = current.machine.clone();
        // A declaration pinned to a Machine that already answers on one of
        // these ports is refused here, as on creation.
        let pinned = spec
            .on
            .clone()
            .or_else(|| pinned_machine(&spec, &self.volumes).map(|m| m.to_string()));
        if let Some(on) = &pinned
            && let Some((port, holder)) = port_conflict_on(&self.services, on, &spec, name)
        {
            return Err(format!(
                "Machine port {port} on {on} is already a Machine port of '{holder}'"
            ));
        }
        // The current assignment survives only if the Machine still fits the
        // new declaration — including its Machine ports, which another Service
        // there may already claim.
        let still_fits = machine.as_ref().is_none_or(|m| {
            self.machines
                .get(m)
                .is_some_and(|machine| machine_satisfies(machine, &spec, &self.volumes))
                && port_conflict_on(&self.services, m, &spec, name).is_none()
        });
        let svc = self.services.get_mut(name).expect("looked up just above");
        if !still_fits {
            svc.machine = None;
        }
        svc.spec = spec;
        Ok(true)
    }

    /// Remove a Service. Returns whether it existed. Its Instance is removed
    /// by its Keeper at the next heartbeat, when it stops being assigned. Its
    /// Volumes are untouched (story 40).
    pub fn delete_service(&mut self, name: &str) -> bool {
        self.services.remove(name).is_some()
    }

    /// Declare a Volume on a Machine (story 38). The Machine need not have
    /// joined yet: the Volume waits for its Keeper, like a Service does for its
    /// Machine.
    pub fn create_volume(&mut self, name: String, machine: String) -> Result<(), String> {
        validate_volume_name(&name)?;
        if self.volumes.contains_key(&name) {
            return Err(format!("volume '{name}' already exists"));
        }
        self.volumes.insert(name.clone(), Volume { name, machine });
        Ok(())
    }

    /// Remove a Volume (story 43). It is an explicit act, so a Volume a Service
    /// still mounts is refused: the data loss would be invisible to that
    /// Service. The data itself is deleted by the Volume's Keeper.
    pub fn delete_volume(&mut self, name: &str) -> Result<(), String> {
        if !self.volumes.contains_key(name) {
            return Err(format!("volume '{name}' does not exist"));
        }
        let users = self.volume_users(name);
        if !users.is_empty() {
            return Err(format!(
                "volume '{name}' is used by Services: {}",
                users.join(", ")
            ));
        }
        self.volumes.remove(name);
        Ok(())
    }

    /// The Services that mount one Volume (story 44: `volume ls` shows them).
    pub fn volume_users(&self, name: &str) -> Vec<String> {
        self.services
            .values()
            .filter(|s| s.spec.mounts.iter().any(|m| m.volume == name))
            .map(|s| s.spec.name.clone())
            .collect()
    }

    /// The Volumes declared on one Machine, by name: what its Keeper must keep
    /// directories for.
    pub fn volume_names_on(&self, machine: &str) -> Vec<String> {
        self.volumes
            .values()
            .filter(|v| v.machine == machine)
            .map(|v| v.name.clone())
            .collect()
    }

    /// Add or remove operator-set labels on a Machine. `os` and `arch` are
    /// detected from the Docker daemon and cannot be set by hand. Returns
    /// whether the Machine exists.
    pub fn apply_label_changes(
        &mut self,
        name: &str,
        add: BTreeMap<String, String>,
        remove: Vec<String>,
    ) -> Result<bool, LabelChangeError> {
        let mut rejected = Vec::new();
        for key in add.keys().chain(remove.iter()) {
            if key == "os" || key == "arch" {
                rejected.push(key.clone());
            }
        }
        if !rejected.is_empty() {
            return Err(LabelChangeError::DetectedKeys(rejected));
        }
        let Some(machine) = self.machines.get_mut(name) else {
            return Ok(false);
        };
        for (k, v) in add {
            machine.labels.insert(k, v);
        }
        for k in remove {
            machine.labels.remove(&k);
        }
        Ok(true)
    }

    /// Merge the labels a Keeper detects (`os`, `arch`) into its Machine.
    /// Operator-set labels are not sent by Keepers, so they survive. Returns
    /// whether the Machine exists.
    pub fn merge_detected_labels(&mut self, name: &str, labels: BTreeMap<String, String>) -> bool {
        let Some(machine) = self.machines.get_mut(name) else {
            return false;
        };
        for (k, v) in labels {
            machine.labels.insert(k, v);
        }
        true
    }

    /// The full assignment for one Machine: every Service assigned to it.
    pub fn services_assigned_to(&self, machine: &str) -> Vec<ServiceSpec> {
        self.assigned_to(machine).map(|s| s.spec.clone()).collect()
    }

    /// The names of the Services assigned to one Machine.
    pub fn service_names_assigned_to(&self, machine: &str) -> Vec<String> {
        self.assigned_to(machine)
            .map(|s| s.spec.name.clone())
            .collect()
    }

    /// Services assigned to one Machine, in name order. Assignment is
    /// `Service.machine`, not the operator's `--on` constraint: a constraint
    /// narrows placement, this is where placement landed.
    fn assigned_to<'a>(&'a self, machine: &'a str) -> impl Iterator<Item = &'a Service> + 'a {
        self.services
            .values()
            .filter(move |s| s.machine.as_deref() == Some(machine))
    }
}

/// The lowest subnet index (1–254) no Machine holds yet, or `None` when the
/// space is exhausted. Index 0 is skipped: `10.0.0.0/24` would read as a network
/// address rather than a usable one.
fn next_free_subnet_index(machines: &BTreeMap<String, MachineRecord>) -> Option<u8> {
    let taken: BTreeSet<u8> = machines.values().filter_map(|m| m.subnet_index).collect();
    (1..=254u8).find(|i| !taken.contains(i))
}

/// Load the state file; a missing file means an empty cluster. A corrupt file
/// is an error rather than a silent reset: losing the Desired state is only
/// ever an explicit act.
pub async fn load(path: &Path) -> Result<DesiredState> {
    match tokio::fs::read(path).await {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .with_context(|| format!("state file {} is corrupt", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(DesiredState::default()),
        Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
    }
}

/// Write atomically: temporary file in the same directory, then rename.
pub async fn save_atomic(path: &Path, state: &DesiredState) -> Result<()> {
    let json = serde_json::to_string_pretty(state)?;
    let mut tmp = path.to_path_buf();
    let name = format!(
        ".{}.tmp",
        path.file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("roddare-state")
    );
    tmp.set_file_name(name);
    tokio::fs::write(&tmp, json).await?;
    tokio::fs::rename(&tmp, path).await?;
    Ok(())
}

/// SHA-256 of an Access key secret, as lowercase hex.
pub fn hash_access_key(secret: &str) -> String {
    use sha2::{Digest, Sha256};
    hex::encode(Sha256::digest(secret.as_bytes()))
}

/// A random Access key secret: 32 bytes from the OS, as lowercase hex.
fn random_secret() -> Result<String, String> {
    use std::io::Read;
    let mut bytes = [0u8; 32];
    std::fs::File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut bytes))
        .map_err(|e| format!("reading /dev/urandom: {e}"))?;
    Ok(hex::encode(bytes))
}
