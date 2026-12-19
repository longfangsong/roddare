//! The Desired state: what the cluster is asked to maintain, the rules over it
//! that concern declarations alone (service validation, label changes, subnet
//! indices), and its persistence on disk. Questions that need the observed
//! state too live in [`super`].

use super::placement::{
    machine_satisfies, missing_secret, pinned_machine, port_conflict_on, validate_secret_name,
    validate_spec, validate_stack_name, validate_volume_name,
};
use crate::domain::{
    AccessKeyRecord, EnvValue, MachineRecord, Secret, Service, ServiceSpec, Stack, Volume,
};
use anyhow::{Context, Result};
use roddare_sdk::{
    DesiredStateExport, ExportedService, ExportedVolume, StackDiff, StackView, VolumeRequest,
};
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
    /// Secrets: named values referenced from Service declarations. The value is
    /// kept by the Coordinator so Keepers can receive it, but is never returned
    /// by the API.
    #[serde(default)]
    pub secrets: BTreeMap<String, Secret>,
    /// Access keys: name and the SHA-256 hash of the secret (PRD 0003).
    #[serde(default)]
    pub access_keys: BTreeMap<String, AccessKeyRecord>,
    /// Stacks: named groups of Services and Volumes submitted together.
    #[serde(default)]
    pub stacks: BTreeMap<String, Stack>,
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
        // there may already claim — and every Secret it references exists.
        let secrets_ok = missing_secret(&spec, &self.secrets).is_none();
        let still_fits = machine.as_ref().is_none_or(|m| {
            secrets_ok
                && self
                    .machines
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
        let existed = self.services.remove(name).is_some();
        if existed {
            for stack in self.stacks.values_mut() {
                stack.services.retain(|service| service != name);
            }
        }
        existed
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
        for stack in self.stacks.values_mut() {
            stack.volumes.retain(|volume| volume != name);
        }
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

    /// Create a Secret. Duplicate names are rejected. The value is kept here
    /// but never returned by an API view.
    pub fn create_secret(&mut self, name: String, value: String) -> Result<(), String> {
        validate_secret_name(&name)?;
        if self.secrets.contains_key(&name) {
            return Err(format!("secret '{name}' already exists"));
        }
        self.secrets.insert(name.clone(), Secret { name, value });
        Ok(())
    }

    /// Replace a Secret's value. Returns whether the Secret existed.
    pub fn update_secret(&mut self, name: &str, value: String) -> bool {
        let Some(secret) = self.secrets.get_mut(name) else {
            return false;
        };
        secret.value = value;
        true
    }

    /// Remove a Secret. Services that referenced it wait until it exists again,
    /// so their assignment is cleared. Returns whether the Secret existed.
    pub fn delete_secret(&mut self, name: &str) -> bool {
        if self.secrets.remove(name).is_none() {
            return false;
        }
        for svc in self.services.values_mut() {
            if spec_references_secret(&svc.spec, name) {
                svc.machine = None;
            }
        }
        true
    }

    /// The Services that reference one Secret, in name order.
    pub fn secret_users(&self, name: &str) -> Vec<String> {
        self.services
            .values()
            .filter(|s| spec_references_secret(&s.spec, name))
            .map(|s| s.spec.name.clone())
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

    /// The full assignment for one Machine: every Service assigned to it, with
    /// Secret references resolved to their current values for the Keeper. The
    /// Desired state itself keeps the reference, never the value in views.
    pub fn services_assigned_to(&self, machine: &str) -> Vec<ServiceSpec> {
        self.assigned_to(machine)
            .filter_map(|s| self.resolve_spec(&s.spec))
            .collect()
    }

    /// A copy of `spec` with every Secret reference replaced by its value. A
    /// missing Secret means the Service cannot run yet, so `None` omits it from
    /// the heartbeat.
    fn resolve_spec(&self, spec: &ServiceSpec) -> Option<ServiceSpec> {
        let mut resolved = spec.clone();
        for value in resolved.env.values_mut() {
            if let EnvValue::Secret(reference) = value {
                *value = EnvValue::Literal(self.secrets.get(&reference.secret)?.value.clone());
            }
        }
        Some(resolved)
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

    /// The Stack a Service belongs to, if any.
    pub fn stack_of_service(&self, service: &str) -> Option<&str> {
        self.stacks
            .values()
            .find(|stack| stack.services.iter().any(|name| name == service))
            .map(|stack| stack.name.as_str())
    }

    /// The Stack a Volume belongs to, if any.
    pub fn stack_of_volume(&self, volume: &str) -> Option<&str> {
        self.stacks
            .values()
            .find(|stack| stack.volumes.iter().any(|name| name == volume))
            .map(|stack| stack.name.as_str())
    }

    /// One Stack as the API shows it.
    pub fn stack_view(&self, name: &str) -> Option<StackView> {
        let stack = self.stacks.get(name)?;
        Some(StackView {
            name: stack.name.clone(),
            services: stack.services.clone(),
            volumes: stack.volumes.clone(),
        })
    }

    /// Replace one Stack's members: create what is new, update what changed and
    /// remove what is no longer in the file. Everything outside the Stack is
    /// untouched. The whole change is applied atomically.
    pub fn apply_stack(
        &mut self,
        name: &str,
        services: Vec<ServiceSpec>,
        volumes: Vec<VolumeRequest>,
    ) -> Result<StackDiff, String> {
        validate_stack_name(name)?;

        let mut service_map: BTreeMap<String, ServiceSpec> = BTreeMap::new();
        for spec in services {
            let service_name = spec.name.clone();
            if service_map.insert(service_name.clone(), spec).is_some() {
                return Err(format!(
                    "service '{service_name}' is declared twice in stack '{name}'"
                ));
            }
        }
        let mut volume_map: BTreeMap<String, VolumeRequest> = BTreeMap::new();
        for volume in volumes {
            validate_volume_name(&volume.name)?;
            if volume.machine.trim().is_empty() {
                return Err(format!("Volume '{}' needs a Machine", volume.name));
            }
            let volume_name = volume.name.clone();
            if volume_map.insert(volume_name.clone(), volume).is_some() {
                return Err(format!(
                    "volume '{volume_name}' is declared twice in stack '{name}'"
                ));
            }
        }

        let existing = self.stacks.get(name).cloned().unwrap_or_else(|| Stack {
            name: name.to_string(),
            services: Vec::new(),
            volumes: Vec::new(),
        });

        let mut add = BTreeSet::new();
        let mut change = BTreeSet::new();
        let mut remove = BTreeSet::new();

        for (service_name, spec) in &service_map {
            if let Some(current) = self.services.get(service_name) {
                if !existing.services.iter().any(|n| n == service_name) {
                    return Err(format!(
                        "service '{service_name}' already exists outside stack '{name}'"
                    ));
                }
                if current.spec != *spec {
                    change.insert(service_name.clone());
                }
            } else {
                add.insert(service_name.clone());
            }
        }
        for old in &existing.services {
            if !service_map.contains_key(old) && self.services.contains_key(old) {
                remove.insert(old.clone());
            }
        }

        for (volume_name, volume) in &volume_map {
            if let Some(current) = self.volumes.get(volume_name) {
                if !existing.volumes.iter().any(|n| n == volume_name) {
                    return Err(format!(
                        "volume '{volume_name}' already exists outside stack '{name}'"
                    ));
                }
                if current.machine != volume.machine {
                    change.insert(volume_name.clone());
                }
            } else {
                add.insert(volume_name.clone());
            }
        }
        for old in &existing.volumes {
            if !volume_map.contains_key(old) && self.volumes.contains_key(old) {
                remove.insert(old.clone());
            }
        }

        let mut working = self.clone();
        // Remove Services that left the file first, so their ports and Volume
        // references are free before new declarations are applied.
        for old in &existing.services {
            if !service_map.contains_key(old) {
                working.delete_service(old);
            }
        }
        // Volumes exist before the Services that mount them.
        for (volume_name, volume) in &volume_map {
            if let Some(current) = working.volumes.get_mut(volume_name) {
                current.machine = volume.machine.clone();
            } else {
                working.create_volume(volume_name.clone(), volume.machine.clone())?;
            }
        }
        for (service_name, spec) in &service_map {
            if working.services.contains_key(service_name) {
                working.update_service(service_name, spec.clone())?;
            } else {
                working.create_service(spec.clone())?;
            }
        }
        // Volumes are removed after the Services that mounted them.
        for old in &existing.volumes {
            if !volume_map.contains_key(old) {
                working.delete_volume(old)?;
            }
        }
        working.stacks.insert(
            name.to_string(),
            Stack {
                name: name.to_string(),
                services: service_map.keys().cloned().collect(),
                volumes: volume_map.keys().cloned().collect(),
            },
        );
        super::place_unassigned_services(&mut working);
        *self = working;
        Ok(StackDiff {
            add: add.into_iter().collect(),
            change: change.into_iter().collect(),
            remove: remove.into_iter().collect(),
        })
    }

    /// Remove a whole Stack: its Services first, then its Volumes.
    pub fn delete_stack(&mut self, name: &str) -> Result<(), String> {
        let Some(stack) = self.stacks.get(name).cloned() else {
            return Err(format!("stack '{name}' does not exist"));
        };
        let mut working = self.clone();
        for service in &stack.services {
            working.delete_service(service);
        }
        for volume in &stack.volumes {
            if working.volumes.contains_key(volume) {
                working.delete_volume(volume)?;
            }
        }
        working.stacks.remove(name);
        *self = working;
        Ok(())
    }

    /// The whole Desired state, or one Stack's slice of it, ready to export:
    /// Secret values are omitted and only their names are listed (ADR 0010).
    pub fn export_desired_state(&self, stack: Option<&str>) -> Result<DesiredStateExport, String> {
        if let Some(name) = stack
            && !self.stacks.contains_key(name)
        {
            return Err(format!("stack '{name}' does not exist"));
        }

        let included_stacks: Vec<&Stack> = match stack {
            Some(name) => vec![&self.stacks[name]],
            None => self.stacks.values().collect(),
        };
        let member_services: BTreeSet<&str> = if stack.is_some() {
            included_stacks
                .iter()
                .flat_map(|s| s.services.iter().map(String::as_str))
                .collect()
        } else {
            BTreeSet::new()
        };
        let member_volumes: BTreeSet<&str> = if stack.is_some() {
            included_stacks
                .iter()
                .flat_map(|s| s.volumes.iter().map(String::as_str))
                .collect()
        } else {
            BTreeSet::new()
        };

        let mut services = BTreeMap::new();
        let mut referenced_secrets = BTreeSet::new();
        for (name, service) in &self.services {
            if stack.is_some() && !member_services.contains(name.as_str()) {
                continue;
            }
            for value in service.spec.env.values() {
                if let EnvValue::Secret(reference) = value {
                    referenced_secrets.insert(reference.secret.clone());
                }
            }
            services.insert(
                name.clone(),
                ExportedService {
                    spec: service.spec.clone(),
                    stack: self.stack_of_service(name).map(str::to_string),
                },
            );
        }

        let mut volumes = BTreeMap::new();
        for (name, volume) in &self.volumes {
            if stack.is_some() && !member_volumes.contains(name.as_str()) {
                continue;
            }
            volumes.insert(
                name.clone(),
                ExportedVolume {
                    name: volume.name.clone(),
                    machine: volume.machine.clone(),
                    stack: self.stack_of_volume(name).map(str::to_string),
                },
            );
        }

        let secrets = match stack {
            Some(_) => referenced_secrets
                .into_iter()
                .filter(|name| self.secrets.contains_key(name))
                .collect(),
            None => self.secrets.keys().cloned().collect(),
        };
        let stacks = included_stacks
            .iter()
            .map(|stack| {
                (
                    stack.name.clone(),
                    self.stack_view(&stack.name).expect("stack exists"),
                )
            })
            .collect();

        Ok(DesiredStateExport {
            services,
            volumes,
            secrets,
            stacks,
        })
    }
}

/// Whether a Service declaration references a Secret by name.
fn spec_references_secret(spec: &ServiceSpec, name: &str) -> bool {
    spec.env
        .values()
        .any(|value| matches!(value, EnvValue::Secret(reference) if reference.secret == name))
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
