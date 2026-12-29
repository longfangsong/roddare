//! The Desired state: what the cluster is asked to maintain, the rules over it
//! that concern declarations alone (service validation, label changes, subnet
//! indices). It serialises to the Coordinator's state file. Questions that need
//! the observed state too live in [`super::service`] and
//! [`super::addressing`].

use super::validation::{
    validate_declared_file_size, validate_dotted_name, validate_env_value, validate_name,
};
use super::{
    AccessKeyHash, AccessKeyRecord, MachineRecord, Refusal, ReservedPort, Secret, Service, Volume,
};
use crate::domain::{EnvValue, FileContent, ServiceSpec};
use roddare_sdk::{Declaration, DeclarationDiff, VolumeRequest, VolumeState};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::net::{Ipv4Addr, Ipv6Addr};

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
    /// Each Service's forwarding plan: its own Machine ports that go straight
    /// to another Service instead of through its Instance. Runtime state asked
    /// for by the Service, not part of a declaration file.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub forwardings: BTreeMap<String, Vec<crate::domain::Forwarding>>,
}

impl DesiredState {
    /// Create a named Access key. Only the hash of `secret` is kept.
    /// Names must be unique.
    pub fn create_access_key(&mut self, name: String, secret: &str) -> Result<(), Refusal> {
        validate_dotted_name("Access key", &name)?;
        if self.access_keys.contains_key(&name) {
            return Err(Refusal::Conflict(format!(
                "Access key '{name}' already exists"
            )));
        }
        self.access_keys.insert(
            name.clone(),
            AccessKeyRecord {
                name,
                hash: AccessKeyHash::of(secret),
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
        self.access_keys
            .values()
            .find(|k| k.hash.matches(secret))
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
                lan_ipv4: None,
                lan_ipv6: None,
            });
        machine.subnet_index = Some(subnet_index);
        machine.labels.extend(labels);
        Ok(())
    }

    /// Keep the LAN addresses a Machine reported for the next start; a family that is
    /// absent stays as it was. Returns whether anything changed.
    pub fn remember_lan_addresses(
        &mut self,
        machine: &str,
        lan_ipv4: Option<Ipv4Addr>,
        lan_ipv6: Option<Ipv6Addr>,
    ) -> bool {
        let Some(record) = self.machines.get_mut(machine) else {
            return false;
        };
        let known = (record.lan_ipv4, record.lan_ipv6);
        record.lan_ipv4 = lan_ipv4.or(record.lan_ipv4);
        record.lan_ipv6 = lan_ipv6.or(record.lan_ipv6);
        known != (record.lan_ipv4, record.lan_ipv6)
    }

    /// Refuse a Machine name the cluster cannot use. One it already has is let
    /// through, so that Machine can always rejoin.
    fn check_machine_name(&self, name: &str) -> Result<(), Refusal> {
        if self.machines.contains_key(name) {
            return Ok(());
        }
        validate_dotted_name("Machine", name)
    }

    /// Declare a Service. A duplicate name is rejected (story 19). The new
    /// Service starts unassigned; `place_unassigned_services` gives it a
    /// Machine if one qualifies.
    pub fn create_service(
        &mut self,
        spec: ServiceSpec,
        reserved: &ReservedPort,
    ) -> Result<(), Refusal> {
        let service = Service::declare(spec)?;
        self.check_mounted_volumes(&service)?;
        self.check_file_secret_sizes(&service)?;
        // Services find each other by DNS name, which has no case: two names
        // that differ only in case would be one name.
        if let Some(existing) = self
            .services
            .keys()
            .find(|name| name.eq_ignore_ascii_case(service.name()))
        {
            return Err(Refusal::Conflict(if existing == service.name() {
                format!("service '{existing}' already exists")
            } else {
                format!(
                    "service '{}' differs from service '{existing}' only in case",
                    service.name()
                )
            }));
        }
        self.check_pinned_ports(&service, reserved)?;
        self.services.insert(service.name().to_string(), service);
        Ok(())
    }

    /// Replace the Service `spec` names. It stays on its Machine if that can still
    /// take it, and is placed again otherwise (story 20).
    pub fn update_service(
        &mut self,
        spec: ServiceSpec,
        reserved: &ReservedPort,
    ) -> Result<(), Refusal> {
        let mut service = Service::declare(spec)?;
        self.check_mounted_volumes(&service)?;
        self.check_file_secret_sizes(&service)?;
        let Some(current) = self.services.get(service.name()) else {
            return Err(Refusal::not_found("service", service.name()));
        };
        self.check_pinned_ports(&service, reserved)?;
        if let Some(machine) = current.machine()
            && self.can_host(machine, &service, reserved)
        {
            service.assign(machine.to_string());
        }
        let name = service.name().to_string();
        self.services.insert(name.clone(), service);
        self.prune_forwardings_of(&name);
        Ok(())
    }

    /// Remove a Service. Its Instance is removed by its Keeper at the next
    /// heartbeat, when it stops being assigned. Its Volumes are untouched
    /// (story 40). Its own forwarding plan goes with it; a plan that forwarded
    /// to it stays, and works again if a Service of that name comes back.
    pub fn delete_service(&mut self, name: &str) -> Result<(), Refusal> {
        match self.services.remove(name) {
            Some(_) => {
                self.forwardings.remove(name);
                Ok(())
            }
            None => Err(Refusal::not_found("service", name)),
        }
    }

    /// Declare a Volume on a Machine (story 38). The Machine need not have
    /// joined yet: the Volume waits for its Keeper, like a Service does for its
    /// Machine.
    ///
    /// The name of a Volume being deleted is still taken: reusing it early would
    /// leave it to chance whether the new Volume starts with the old data.
    pub fn create_volume(&mut self, name: String, machine: String) -> Result<(), Refusal> {
        validate_name("volume", &name)?;
        self.check_machine_name(&machine)?;
        if let Some(volume) = self.volumes.get(&name) {
            check_not_deleting(volume)?;
            return Err(Refusal::Conflict(format!("volume '{name}' already exists")));
        }
        self.volumes.insert(
            name.clone(),
            Volume {
                name,
                machine,
                state: VolumeState::Active,
            },
        );
        Ok(())
    }

    /// Remove a Volume (story 43). It is an explicit act, so a Volume a Service
    /// still mounts is refused: the data loss would be invisible to that
    /// Service. The Volume stays, as `Deleting`, until its Keeper confirms with
    /// [`DesiredState::confirm_volume_deletions`] that the data is gone.
    pub fn delete_volume(&mut self, name: &str) -> Result<(), Refusal> {
        let users = self.volume_users(name);
        let Some(volume) = self.volumes.get_mut(name) else {
            return Err(Refusal::not_found("volume", name));
        };
        if !users.is_empty() {
            return Err(Refusal::Conflict(format!(
                "volume '{name}' is used by Services: {}",
                users.join(", ")
            )));
        }
        volume.state = VolumeState::Deleting;
        Ok(())
    }

    /// Drop the Volumes whose data one Machine no longer has. Only those being
    /// deleted from it are dropped. Returns whether there were any.
    pub fn confirm_volume_deletions(&mut self, machine: &str, names: &[String]) -> bool {
        let before = self.volumes.len();
        self.volumes.retain(|name, volume| {
            volume.state != VolumeState::Deleting
                || volume.machine != machine
                || !names.contains(name)
        });
        self.volumes.len() != before
    }

    /// Refuse a declaration whose Volumes no Instance could have: one that does not
    /// exist or is being deleted, or ones on another Machine than the rest of the
    /// declaration asks for. Data never moves, so waiting would not help.
    fn check_mounted_volumes(&self, service: &Service) -> Result<(), Refusal> {
        let spec = service.spec();
        let mut first: Option<&Volume> = None;
        for mount in &spec.mounts {
            let Some(volume) = self.volumes.get(&mount.volume) else {
                return Err(Refusal::Invalid(format!(
                    "no Volume named '{}'",
                    mount.volume
                )));
            };
            check_not_deleting(volume)?;
            let first = first.get_or_insert(volume);
            if first.machine != volume.machine {
                return Err(Refusal::Invalid(format!(
                    "Volumes '{}' and '{}' are on different Machines ({} and {})",
                    first.name, volume.name, first.machine, volume.machine
                )));
            }
        }
        match (&spec.on, first) {
            (Some(on), Some(volume)) if *on != volume.machine => Err(Refusal::Invalid(format!(
                "declared on {on}, but Volume '{}' is on {}",
                volume.name, volume.machine
            ))),
            _ => Ok(()),
        }
    }

    /// The Services that mount one Volume (story 44: `volume ls` shows them).
    pub fn volume_users(&self, name: &str) -> Vec<String> {
        self.services
            .values()
            .filter(|s| s.mounts(name))
            .map(|s| s.name().to_string())
            .collect()
    }

    /// The Volumes on one Machine in one state, by name: its Keeper keeps a
    /// directory for each `Active` one and deletes the data of each `Deleting`
    /// one. Only what is named here is ever deleted, so a Coordinator that lost
    /// its state cannot make a Keeper delete data by omission (ADR 0003).
    pub fn volume_names_on(&self, machine: &str, state: VolumeState) -> Vec<String> {
        self.volumes
            .values()
            .filter(|v| v.machine == machine && v.state == state)
            .map(|v| v.name.clone())
            .collect()
    }

    /// Create a Secret. Duplicate names are rejected. The value is kept here
    /// but never returned by an API view.
    pub fn create_secret(&mut self, name: String, value: String) -> Result<(), Refusal> {
        validate_name("secret", &name)?;
        validate_env_value(&format!("secret '{name}'"), &value)?;
        if self.secrets.contains_key(&name) {
            return Err(Refusal::Conflict(format!("secret '{name}' already exists")));
        }
        self.check_secret_file_size(&name, &value)?;
        self.secrets.insert(name.clone(), Secret { name, value });
        Ok(())
    }

    /// Replace a Secret's value.
    pub fn update_secret(&mut self, name: &str, value: String) -> Result<(), Refusal> {
        validate_env_value(&format!("secret '{name}'"), &value)?;
        if !self.secrets.contains_key(name) {
            return Err(Refusal::not_found("secret", name));
        }
        self.check_secret_file_size(name, &value)?;
        self.secrets.get_mut(name).expect("checked above").value = value;
        Ok(())
    }

    /// A Service's files that come from a Secret must fit the Declared File
    /// size limit too, including when the Secret already exists.
    fn check_file_secret_sizes(&self, service: &Service) -> Result<(), Refusal> {
        for file in &service.spec().files {
            let FileContent::Secret(reference) = &file.content else {
                continue;
            };
            if let Some(secret) = self.secrets.get(&reference.secret) {
                validate_declared_file_size(&file.path, secret.value.len())?;
            }
        }
        Ok(())
    }

    /// A Secret written or replaced after the Service declaration must still fit
    /// every Declared File that references it.
    fn check_secret_file_size(&self, name: &str, value: &str) -> Result<(), Refusal> {
        let mut referenced = false;
        for service in self.services.values() {
            for file in &service.spec().files {
                if let FileContent::Secret(reference) = &file.content
                    && reference.secret == name
                {
                    referenced = true;
                    validate_declared_file_size(&file.path, value.len())?;
                }
            }
        }
        if !referenced && value.len() > super::validation::MAX_DECLARED_FILE_BYTES {
            return Err(Refusal::Invalid(format!(
                "Secret '{name}' is too large for a Declared File ({} bytes; the limit is {})",
                value.len(),
                super::validation::MAX_DECLARED_FILE_BYTES
            )));
        }
        Ok(())
    }

    /// Remove a Secret. Services that referenced it wait until it exists again,
    /// so their assignment is cleared.
    pub fn delete_secret(&mut self, name: &str) -> Result<(), Refusal> {
        if self.secrets.remove(name).is_none() {
            return Err(Refusal::not_found("secret", name));
        }
        for service in self.services.values_mut() {
            if service.references_secret(name) {
                service.withdraw();
            }
        }
        Ok(())
    }

    /// The Services that reference one Secret, in name order.
    pub fn secret_users(&self, name: &str) -> Vec<String> {
        self.services
            .values()
            .filter(|s| s.references_secret(name))
            .map(|s| s.name().to_string())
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
            .filter_map(|s| self.resolve_spec(s.spec()))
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
        for file in &mut resolved.files {
            let FileContent::Secret(reference) = &file.content else {
                continue;
            };
            let content = self.secrets.get(&reference.secret)?.value.clone();
            file.content = FileContent::Resolved {
                secret: reference.clone(),
                content,
            };
        }
        Some(resolved)
    }

    /// The names of the Services assigned to one Machine.
    pub fn service_names_assigned_to(&self, machine: &str) -> Vec<String> {
        self.assigned_to(machine)
            .map(|s| s.name().to_string())
            .collect()
    }

    /// Services assigned to one Machine, in name order.
    fn assigned_to<'a>(&'a self, machine: &'a str) -> impl Iterator<Item = &'a Service> + 'a {
        self.services
            .values()
            .filter(move |s| s.is_assigned_to(machine))
    }

    /// Submit a declaration file (PRD 0007, ADR 0011): create what is new and
    /// replace what the file declares, as a whole. Nothing the file does not
    /// name is touched and nothing is removed. Returns what was added and
    /// changed, by kind and name.
    pub fn apply_declarations(
        &mut self,
        declarations: Vec<Declaration>,
        reserved: &ReservedPort,
    ) -> Result<DeclarationDiff, Refusal> {
        let (volumes, services) = split_declarations(declarations).map_err(Refusal::Invalid)?;
        let mut working = self.clone();
        let mut add = BTreeSet::new();
        let mut change = BTreeSet::new();

        // Volumes before Services, so a Service may mount one the file declares.
        for volume in &volumes {
            match working.volumes.get(&volume.name) {
                Some(current) if current.machine == volume.machine => {
                    check_not_deleting(current)?;
                }
                Some(current) => {
                    check_not_deleting(current)?;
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
                Some(current) if current.spec() == service => {}
                Some(_) => {
                    working.update_service(service.clone(), reserved)?;
                    change.insert(Declaration::Service(service.clone()).label());
                }
                None => {
                    working.create_service(service.clone(), reserved)?;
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
    /// every Volume that is not being deleted, in name order. A Secret appears only as the references
    /// inside Services, never as a declaration (ADR 0010).
    pub fn export_declarations(&self) -> Vec<Declaration> {
        let mut declarations: Vec<Declaration> = self
            .services
            .values()
            .map(|service| Declaration::Service(service.spec().clone()))
            .collect();
        let volumes = self
            .volumes
            .values()
            .filter(|volume| volume.state == VolumeState::Active);
        declarations.extend(volumes.map(|volume| {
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

/// Refuse to use a Volume that is being deleted, or its name.
fn check_not_deleting(volume: &Volume) -> Result<(), Refusal> {
    match volume.state {
        VolumeState::Active => Ok(()),
        VolumeState::Deleting => Err(Refusal::Conflict(format!(
            "volume '{}' is being deleted; its data on {} is not gone yet",
            volume.name, volume.machine
        ))),
    }
}

/// The lowest subnet index (1–254) no Machine holds yet, or `None` when the
/// space is exhausted. Index 0 is skipped: `10.0.0.0/24` would read as a network
/// address rather than a usable one.
fn next_free_subnet_index(machines: &BTreeMap<String, MachineRecord>) -> Option<u8> {
    let taken: BTreeSet<u8> = machines.values().filter_map(|m| m.subnet_index).collect();
    (1..=254u8).find(|i| !taken.contains(i))
}
