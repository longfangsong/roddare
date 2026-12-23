//! The Desired state: what the cluster is asked to maintain, the rules over it
//! that concern declarations alone (service validation, label changes, subnet
//! indices), and its persistence on disk. Questions that need the observed
//! state too live in [`super`].

use super::placement::{machine_satisfies, missing_secret, pin_of};
use super::validation::{
    validate_access_key_name, validate_machine_name, validate_secret_name, validate_spec,
    validate_volume_name,
};
use super::{AccessKeyRecord, MachineRecord, Refusal, Secret, Service, Volume};
use crate::domain::{EnvValue, MachinePort, PortProtocol, ServiceSpec};
use crate::infra::private_file::write_private;
use anyhow::{Context, Result};
use roddare_sdk::{Declaration, DeclarationDiff, VolumeRequest};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

/// Where the Coordinator accepts operators and Keepers: one TCP port of its own
/// Machine, which no Service there may claim as a Machine port.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CoordinatorListener {
    pub machine: String,
    pub port: u16,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct DesiredState {
    pub services: BTreeMap<String, Service>,
    pub machines: BTreeMap<String, MachineRecord>,
    /// Volumes declared on specific Machines. They exist on their own: a
    /// Service mounting one is what makes it a Pinned Service.
    #[serde(default)]
    pub volumes: BTreeMap<String, Volume>,
    /// Volumes the operator removed whose data still has to be deleted, by
    /// Machine. A Keeper deletes only what is listed here, so a Coordinator
    /// that lost its state cannot make it delete data by omission (ADR 0003).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub removed_volumes: BTreeMap<String, BTreeSet<String>>,
    /// Secrets: named values referenced from Service declarations. The value is
    /// kept by the Coordinator so Keepers can receive it, but is never returned
    /// by the API.
    #[serde(default)]
    pub secrets: BTreeMap<String, Secret>,
    /// Access keys: name and the SHA-256 hash of the secret (PRD 0003).
    #[serde(default)]
    pub access_keys: BTreeMap<String, AccessKeyRecord>,
    /// Given at every start by the operator's `--listen`, so never saved.
    #[serde(skip)]
    pub coordinator_listener: Option<CoordinatorListener>,
}

impl DesiredState {
    /// Record where the Coordinator listens. A Service whose Machine port was
    /// placed there first loses its Machine: forwarding that port would cut off
    /// every Keeper.
    pub fn set_coordinator_listener(&mut self, listener: CoordinatorListener) {
        for svc in self.services.values_mut() {
            if svc.machine.as_ref() == Some(&listener.machine)
                && claims_listener(&svc.spec, &listener).is_some()
            {
                svc.machine = None;
            }
        }
        self.coordinator_listener = Some(listener);
    }

    /// Create a named Access key. Only the SHA-256 hash of `secret` is kept.
    /// Names must be unique.
    pub fn create_access_key(&mut self, name: String, secret: &str) -> Result<(), Refusal> {
        validate_access_key_name(&name).map_err(Refusal::Invalid)?;
        if self.access_keys.contains_key(&name) {
            return Err(Refusal::Conflict(format!(
                "Access key '{name}' already exists"
            )));
        }
        self.access_keys.insert(
            name.clone(),
            AccessKeyRecord {
                name,
                hash: hash_access_key(secret),
            },
        );
        Ok(())
    }

    /// Revoke an Access key by name.
    pub fn revoke_access_key(&mut self, name: &str) -> Result<(), Refusal> {
        match self.access_keys.remove(name) {
            Some(_) => Ok(()),
            None => Err(Refusal::not_found("Access key", name)),
        }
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
    /// ones survive a Keeper restart. A Machine that no subnet is left for is
    /// refused: no Instance could run on it.
    pub fn join_machine(
        &mut self,
        name: String,
        labels: BTreeMap<String, String>,
    ) -> Result<(), Refusal> {
        self.check_machine_name(&name)?;
        let subnet_index = self
            .machines
            .get(&name)
            .and_then(|m| m.subnet_index)
            .or_else(|| next_free_subnet_index(&self.machines))
            .ok_or_else(|| Refusal::Conflict(format!("no subnet is left for Machine '{name}'")))?;
        let machine = self
            .machines
            .entry(name.clone())
            .or_insert_with(|| MachineRecord {
                name,
                labels: BTreeMap::new(),
                subnet_index: None,
            });
        machine.subnet_index = Some(subnet_index);
        machine.labels.extend(labels);
        Ok(())
    }

    /// Refuse a Machine name the cluster cannot use. One it already has is let
    /// through, so that Machine can always rejoin.
    fn check_machine_name(&self, name: &str) -> Result<(), Refusal> {
        if self.machines.contains_key(name) {
            return Ok(());
        }
        validate_machine_name(name).map_err(Refusal::Invalid)
    }

    /// Declare a Service. A duplicate name is rejected (story 19). The new
    /// Service starts unassigned; `place_unassigned_services` gives it a
    /// Machine if one qualifies.
    pub fn create_service(&mut self, spec: ServiceSpec) -> Result<(), Refusal> {
        validate_spec(&spec, &self.volumes).map_err(Refusal::Invalid)?;
        // Services find each other by DNS name, which has no case: two names
        // that differ only in case would be one name.
        if let Some(existing) = self
            .services
            .keys()
            .find(|name| name.eq_ignore_ascii_case(&spec.name))
        {
            return Err(Refusal::Conflict(if *existing == spec.name {
                format!("service '{existing}' already exists")
            } else {
                format!(
                    "service '{}' differs from service '{existing}' only in case",
                    spec.name
                )
            }));
        }
        self.check_pinned_ports(&spec)?;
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

    /// Replace the declaration of the Service `spec` names. If its Machine can
    /// no longer take it, the assignment is cleared so the Service is placed
    /// again (story 20).
    pub fn update_service(&mut self, spec: ServiceSpec) -> Result<(), Refusal> {
        validate_spec(&spec, &self.volumes).map_err(Refusal::Invalid)?;
        let Some(current) = self.services.get(&spec.name) else {
            return Err(Refusal::not_found("service", &spec.name));
        };
        self.check_pinned_ports(&spec)?;
        let still_fits = current
            .machine
            .as_deref()
            .is_some_and(|machine| self.can_host(machine, &spec));
        let svc = self
            .services
            .get_mut(&spec.name)
            .expect("looked up just above");
        if !still_fits {
            svc.machine = None;
        }
        svc.spec = spec;
        Ok(())
    }

    /// Refuse a declaration pinned to a Machine where one of its Machine ports is
    /// spoken for. That is knowable at submission, so it is refused rather than
    /// left to wait. A Service pinned there claims its ports even while it has
    /// no Machine: the two can never run together.
    fn check_pinned_ports(&self, spec: &ServiceSpec) -> Result<(), Refusal> {
        let Some(machine) = pin_of(spec, &self.volumes) else {
            return Ok(());
        };
        let conflict = self.port_conflict_with(machine, spec, |other| {
            other.machine.as_deref() == Some(machine)
                || pin_of(&other.spec, &self.volumes) == Some(machine)
        });
        match conflict {
            Some(conflict) => Err(Refusal::Conflict(conflict)),
            None => Ok(()),
        }
    }

    /// Whether `machine` can take the Service `spec` declares: every Secret it
    /// references exists, the Machine meets its requirements, and its Machine
    /// ports are free there. Whether the Machine is live is not asked: a Service
    /// stays on a stale one. [`super::placement::waiting_reason`] explains a no.
    pub(super) fn can_host(&self, machine: &str, spec: &ServiceSpec) -> bool {
        missing_secret(spec, &self.secrets).is_none()
            && self
                .machines
                .get(machine)
                .is_some_and(|m| machine_satisfies(m, spec, &self.volumes))
            && self.port_conflict(machine, spec).is_none()
    }

    /// What keeps `spec`'s Machine ports off `machine` right now, if anything.
    ///
    /// A Machine port is claimed by its port number and protocol, per Machine:
    /// the same number may be published on two different Machines, and TCP and
    /// UDP on one number do not collide (PRD 0002).
    pub(super) fn port_conflict(&self, machine: &str, spec: &ServiceSpec) -> Option<String> {
        self.port_conflict_with(machine, spec, |other| {
            other.machine.as_deref() == Some(machine)
        })
    }

    fn port_conflict_with(
        &self,
        machine: &str,
        spec: &ServiceSpec,
        claims: impl Fn(&Service) -> bool,
    ) -> Option<String> {
        if let Some(listener) = &self.coordinator_listener
            && listener.machine == machine
            && let Some(port) = claims_listener(spec, listener)
        {
            return Some(format!(
                "Machine port {port} on {machine} is where the Coordinator listens"
            ));
        }
        spec.ports.iter().find_map(|port| {
            let (holder, _) = self.services.iter().find(|(name, other)| {
                **name != spec.name
                    && claims(other)
                    && other
                        .spec
                        .ports
                        .iter()
                        .any(|p| p.port == port.port && p.protocol == port.protocol)
            })?;
            Some(format!(
                "Machine port {port} on {machine} is already a Machine port of '{holder}'"
            ))
        })
    }

    /// Remove a Service. Its Instance is removed by its Keeper at the next
    /// heartbeat, when it stops being assigned. Its Volumes are untouched
    /// (story 40).
    pub fn delete_service(&mut self, name: &str) -> Result<(), Refusal> {
        match self.services.remove(name) {
            Some(_) => Ok(()),
            None => Err(Refusal::not_found("service", name)),
        }
    }

    /// Declare a Volume on a Machine (story 38). The Machine need not have
    /// joined yet: the Volume waits for its Keeper, like a Service does for its
    /// Machine.
    ///
    /// Declaring a removed Volume again on the same Machine cancels a deletion
    /// its Keeper has not confirmed: deleting afterwards could take data the
    /// new Volume's Services have written.
    pub fn create_volume(&mut self, name: String, machine: String) -> Result<(), Refusal> {
        validate_volume_name(&name).map_err(Refusal::Invalid)?;
        self.check_machine_name(&machine)?;
        if self.volumes.contains_key(&name) {
            return Err(Refusal::Conflict(format!("volume '{name}' already exists")));
        }
        self.forget_volume_removals(&machine, std::slice::from_ref(&name));
        self.volumes.insert(name.clone(), Volume { name, machine });
        Ok(())
    }

    /// Remove a Volume (story 43). It is an explicit act, so a Volume a Service
    /// still mounts is refused: the data loss would be invisible to that
    /// Service. The data itself is deleted by the Volume's Keeper.
    pub fn delete_volume(&mut self, name: &str) -> Result<(), Refusal> {
        let Some(volume) = self.volumes.get(name) else {
            return Err(Refusal::not_found("volume", name));
        };
        let machine = volume.machine.clone();
        let users = self.volume_users(name);
        if !users.is_empty() {
            return Err(Refusal::Conflict(format!(
                "volume '{name}' is used by Services: {}",
                users.join(", ")
            )));
        }
        self.volumes.remove(name);
        self.removed_volumes
            .entry(machine)
            .or_default()
            .insert(name.to_string());
        Ok(())
    }

    /// The removed Volumes whose data one Machine still has to delete.
    pub fn removed_volumes_on(&self, machine: &str) -> Vec<String> {
        self.removed_volumes
            .get(machine)
            .map(|names| names.iter().cloned().collect())
            .unwrap_or_default()
    }

    /// Stop asking one Machine to delete these Volumes' data. Returns whether
    /// any deletion was outstanding.
    pub fn forget_volume_removals(&mut self, machine: &str, names: &[String]) -> bool {
        let Some(outstanding) = self.removed_volumes.get_mut(machine) else {
            return false;
        };
        let before = outstanding.len();
        outstanding.retain(|name| !names.contains(name));
        let changed = outstanding.len() != before;
        if outstanding.is_empty() {
            self.removed_volumes.remove(machine);
        }
        changed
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
    pub fn create_secret(&mut self, name: String, value: String) -> Result<(), Refusal> {
        validate_secret_name(&name).map_err(Refusal::Invalid)?;
        if self.secrets.contains_key(&name) {
            return Err(Refusal::Conflict(format!("secret '{name}' already exists")));
        }
        self.secrets.insert(name.clone(), Secret { name, value });
        Ok(())
    }

    /// Replace a Secret's value.
    pub fn update_secret(&mut self, name: &str, value: String) -> Result<(), Refusal> {
        let Some(secret) = self.secrets.get_mut(name) else {
            return Err(Refusal::not_found("secret", name));
        };
        secret.value = value;
        Ok(())
    }

    /// Remove a Secret. Services that referenced it wait until it exists again,
    /// so their assignment is cleared.
    pub fn delete_secret(&mut self, name: &str) -> Result<(), Refusal> {
        if self.secrets.remove(name).is_none() {
            return Err(Refusal::not_found("secret", name));
        }
        for svc in self.services.values_mut() {
            if spec_references_secret(&svc.spec, name) {
                svc.machine = None;
            }
        }
        Ok(())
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
    /// detected by the Machine's Keeper and cannot be set by hand.
    pub fn apply_label_changes(
        &mut self,
        name: &str,
        add: BTreeMap<String, String>,
        remove: Vec<String>,
    ) -> Result<(), Refusal> {
        let mut rejected = Vec::new();
        for key in add.keys().chain(remove.iter()) {
            if key == "os" || key == "arch" {
                rejected.push(key.clone());
            }
        }
        if !rejected.is_empty() {
            return Err(Refusal::Invalid(format!(
                "labels detected by the Keeper cannot be set by hand: {}",
                rejected.join(", ")
            )));
        }
        let Some(machine) = self.machines.get_mut(name) else {
            return Err(Refusal::machine_not_joined(name));
        };
        for (k, v) in add {
            machine.labels.insert(k, v);
        }
        for k in remove {
            machine.labels.remove(&k);
        }
        Ok(())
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

    /// Submit a declaration file (PRD 0007, ADR 0011): create what is new and
    /// replace what the file declares, as a whole. Nothing the file does not
    /// name is touched and nothing is removed. Returns what was added and
    /// changed, by kind and name.
    pub fn apply_declarations(
        &mut self,
        declarations: Vec<Declaration>,
    ) -> Result<DeclarationDiff, Refusal> {
        let (volumes, services) = split_declarations(declarations).map_err(Refusal::Invalid)?;
        let mut working = self.clone();
        let mut add = BTreeSet::new();
        let mut change = BTreeSet::new();

        // Volumes before Services, so a Service may mount one the file declares.
        for volume in &volumes {
            match working.volumes.get(&volume.name) {
                Some(current) if current.machine == volume.machine => {}
                Some(current) => {
                    return Err(Refusal::Conflict(format!(
                        "volume '{}' is on {} and its data does not move; delete it before declaring it on {}",
                        volume.name, current.machine, volume.machine
                    )));
                }
                None => {
                    working.create_volume(volume.name.clone(), volume.machine.clone())?;
                    add.insert(Declaration::Volume(volume.clone()).label());
                }
            }
        }
        for service in &services {
            match working.services.get(&service.name) {
                Some(current) if current.spec == *service => {}
                Some(_) => {
                    working.update_service(service.clone())?;
                    change.insert(Declaration::Service(service.clone()).label());
                }
                None => {
                    working.create_service(service.clone())?;
                    add.insert(Declaration::Service(service.clone()).label());
                }
            }
        }
        *self = working;
        Ok(DeclarationDiff {
            add: add.into_iter().collect(),
            change: change.into_iter().collect(),
        })
    }

    /// Remove what a declaration file names (PRD 0007, ADR 0011), as a whole:
    /// Services first, then Volumes. A name the cluster no longer has is
    /// ignored; a Volume something outside the file still mounts is refused.
    pub fn delete_declarations(&mut self, declarations: Vec<Declaration>) -> Result<(), Refusal> {
        let (volumes, services) = split_declarations(declarations).map_err(Refusal::Invalid)?;
        let mut working = self.clone();
        for service in &services {
            if working.services.contains_key(&service.name) {
                working.delete_service(&service.name)?;
            }
        }
        for volume in &volumes {
            if working.volumes.contains_key(&volume.name) {
                working.delete_volume(&volume.name)?;
            }
        }
        *self = working;
        Ok(())
    }

    /// The whole Desired state as declaration-file objects: every Service and
    /// every Volume, in name order. A Secret appears only as the references
    /// inside Services, never as a declaration (ADR 0010).
    pub fn export_declarations(&self) -> Vec<Declaration> {
        let mut declarations: Vec<Declaration> = self
            .services
            .values()
            .map(|service| Declaration::Service(service.spec.clone()))
            .collect();
        declarations.extend(self.volumes.values().map(|volume| {
            Declaration::Volume(VolumeRequest {
                name: volume.name.clone(),
                machine: volume.machine.clone(),
            })
        }));
        declarations
    }
}

/// Split a declaration file into its Volumes and its Services, rejecting a
/// name declared twice for the same kind. Kinds are separate namespaces, so a
/// Volume and a Service may share a name.
fn split_declarations(
    declarations: Vec<Declaration>,
) -> Result<(Vec<VolumeRequest>, Vec<ServiceSpec>), String> {
    let mut volumes: Vec<VolumeRequest> = Vec::new();
    let mut services: Vec<ServiceSpec> = Vec::new();
    for declaration in declarations {
        match declaration {
            Declaration::Volume(volume) => {
                if volumes.iter().any(|v| v.name == volume.name) {
                    return Err(format!(
                        "volume '{}' is declared twice in the file",
                        volume.name
                    ));
                }
                volumes.push(volume);
            }
            Declaration::Service(service) => {
                if services.iter().any(|s| s.name == service.name) {
                    return Err(format!(
                        "service '{}' is declared twice in the file",
                        service.name
                    ));
                }
                services.push(service);
            }
        }
    }
    Ok((volumes, services))
}

/// Whether a Service declaration references a Secret by name.
fn spec_references_secret(spec: &ServiceSpec, name: &str) -> bool {
    spec.env
        .values()
        .any(|value| matches!(value, EnvValue::Secret(reference) if reference.secret == name))
}

/// The Machine port of `spec` that is the Coordinator's own port, if any.
fn claims_listener<'a>(
    spec: &'a ServiceSpec,
    listener: &CoordinatorListener,
) -> Option<&'a MachinePort> {
    spec.ports
        .iter()
        .find(|p| p.port == listener.port && p.protocol == PortProtocol::Tcp)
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

/// Write the state file whole, readable by its owner only: it holds the Secrets.
pub async fn save_atomic(path: &Path, state: &DesiredState) -> Result<()> {
    let json = serde_json::to_string_pretty(state)?;
    let path = path.to_path_buf();
    tokio::task::spawn_blocking(move || {
        write_private(&path, json.as_bytes()).with_context(|| format!("writing {}", path.display()))
    })
    .await?
}

/// SHA-256 of an Access key secret, as lowercase hex.
pub fn hash_access_key(secret: &str) -> String {
    use sha2::{Digest, Sha256};
    hex::encode(Sha256::digest(secret.as_bytes()))
}

/// A random Access key secret: 32 bytes from the OS, as lowercase hex.
pub fn random_secret() -> Result<String, String> {
    use std::io::Read;
    let mut bytes = [0u8; 32];
    std::fs::File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut bytes))
        .map_err(|e| format!("reading /dev/urandom: {e}"))?;
    Ok(hex::encode(bytes))
}
