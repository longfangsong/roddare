//! One reconciliation pass (ADR 0002): ask the domain what differs between the
//! assignment and reality, then execute those decisions — and keep a running
//! Instance alive through the restart policy in [`crate::domain::restart`].

use super::{PortForwarding, SharedKeeperState, VolumeAssignment};
use crate::domain::instance_diff::{self, InstanceAction};
use crate::domain::restart::{RestartAction, RestartTracker};
use crate::domain::{InstancePhase, InstanceReport, ServiceSpec};
use crate::infra::{container, network};
use anyhow::{Context, Result};
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::time::Instant;

pub(super) struct Keeper {
    pub(super) machine: String,
    pub(super) state_dir: PathBuf,
    /// This Machine's reported IPv4 LAN address, used to recognise peers on the
    /// same host (the two-Machine e2e cluster).
    pub(super) lan_ipv4: Option<String>,
    /// Whether this Machine has an IPv6 LAN address (ADR 0013). An IPv4-only
    /// Machine degrades cleanly: no IPv6 bridge address, routes, ports or AAAA.
    pub(super) ipv6: bool,
}

impl Keeper {
    /// One reconciliation pass (ADR 0002): ask the domain what differs between
    /// assignment and reality, then execute those decisions against runc.
    pub(super) async fn reconcile(
        &self,
        shared: &SharedKeeperState,
        trackers: &mut HashMap<String, RestartTracker>,
        applied_ports: &mut Option<PortForwarding>,
    ) -> Result<()> {
        let (assigned, machine_network) = {
            let state = shared.lock().await;
            (state.assigned.clone(), state.network.clone())
        };

        // What we observe: every Service this Machine has a record for, with
        // the spec JSON stamped when its Instance was created. The records live
        // in the state dir, so a restarted Keeper adopts existing Instances
        // instead of recreating them (ADR 0003).
        let mut observed = self.observed_specs()?;
        // An address outside this Machine's subnet routes nowhere. That is an
        // Instance made before a rebuilt Coordinator handed this Machine another
        // subnet, and only a new Instance gets a new address. An empty stamp
        // matches no declaration, so it is replaced.
        if let Some(network) = &machine_network {
            for (service, stamp) in &mut observed {
                if network::instance_is_off_subnet(service, &self.state_dir, network.subnet_index) {
                    stamp.clear();
                }
            }
        }

        // What to do (domain), then doing it.
        let actions = instance_diff::diff(&assigned, &observed);
        for (svc_name, action) in &actions {
            // One Service that fails must not keep the others from being tended.
            if let Err(e) = self.execute(svc_name, action, shared, trackers).await {
                eprintln!(
                    "roddare: cannot reconcile '{svc_name}' on {}: {e:#}",
                    self.machine
                );
            }
        }

        // Keep the logs of running and adopted Instances capped. The wrapper
        // that captures them is detached (ADR 0003), so trimming belongs to
        // the reconciliation loop rather than to the thread that started it.
        for spec in &assigned {
            if let Err(e) = crate::infra::logs::trim_service_logs(&self.state_dir, &spec.name) {
                eprintln!(
                    "roddare: could not trim logs of '{}' on {}: {e:#}",
                    spec.name, self.machine
                );
            }
        }

        // Forget Services no longer assigned: their reports, and the back-off of
        // one that never got an Instance to remove.
        let is_assigned = |name: &str| assigned.iter().any(|spec| spec.name == name);
        shared
            .lock()
            .await
            .instances
            .retain(|name, _| is_assigned(name));
        trackers.retain(|name, _| is_assigned(name));

        // Machine ports follow the Instances that now exist: an Instance that
        // was just created has an address and its ports open; one that was
        // removed has neither.
        let gateways = machine_network.map_or_else(Vec::new, |network| {
            let mut gateways = self.local_subnets(&network);
            gateways.push(network.subnet_index);
            gateways
        });
        if let Err(e) = self.apply_machine_ports(&assigned, gateways, applied_ports) {
            eprintln!("roddare: Machine port error on {}: {e:#}", self.machine);
        }
        Ok(())
    }

    /// Carry out the action for one Service.
    async fn execute(
        &self,
        svc_name: &str,
        action: &InstanceAction,
        shared: &SharedKeeperState,
        trackers: &mut HashMap<String, RestartTracker>,
    ) -> Result<()> {
        match action {
            InstanceAction::Remove => {
                eprintln!(
                    "roddare: removing Instance of '{svc_name}' from {}",
                    self.machine
                );
                self.remove_instance(svc_name)?;
                crate::infra::logs::remove_instance_logs(&self.state_dir, svc_name)?;
                trackers.remove(svc_name);
            }
            InstanceAction::Replace(spec) => {
                // The Service changed: replace the Instance (story 20).
                eprintln!(
                    "roddare: replacing Instance of '{svc_name}' on {}",
                    self.machine
                );
                let _ = self.remove_instance(svc_name);
                trackers.remove(svc_name);
                self.create_new_instance(spec, shared, trackers).await;
            }
            InstanceAction::Create(spec) => self.create_new_instance(spec, shared, trackers).await,
            InstanceAction::Keep => {
                self.tend_running_instance(svc_name, shared, trackers)
                    .await?;
            }
        }
        Ok(())
    }

    /// Create the Instance of a Service that has none, unless an earlier failure
    /// is still backing off. A failure is reported to the operator and retried
    /// with the same back-off as a restart (ADR 0002).
    async fn create_new_instance(
        &self,
        spec: &ServiceSpec,
        shared: &SharedKeeperState,
        trackers: &mut HashMap<String, RestartTracker>,
    ) {
        let tracker = trackers.entry(spec.name.clone()).or_default();
        if tracker.is_backing_off(Instant::now()) {
            return;
        }
        let Err(e) = self.create_instance(spec, shared, trackers).await else {
            return;
        };
        let delay = trackers
            .entry(spec.name.clone())
            .or_default()
            .record_create_failed(Instant::now());
        eprintln!(
            "roddare: could not create Instance of '{}' on {}: {e:#}; next attempt in {}s",
            spec.name,
            self.machine,
            delay.as_secs()
        );
        // Leave nothing half-made: without a spec stamp it would read as an
        // Instance to replace, which starts over without the back-off.
        if let Err(e) = self.remove_instance(&spec.name) {
            eprintln!(
                "roddare: could not clean up Instance of '{}' on {}: {e:#}",
                spec.name, self.machine
            );
        }
        self.report(shared, &spec.name, InstancePhase::Exited, 0, None)
            .await;
        set_start_error(shared, &spec.name, Some(format!("{e:#}"))).await;
    }

    /// Bring this Machine's Volume directories in line with what the Coordinator
    /// says, and record which removals are done so the next heartbeat confirms
    /// them.
    ///
    /// Only touched when that changed, so a steady cluster does no IO.
    pub(super) async fn apply_volumes(
        &self,
        shared: &SharedKeeperState,
        applied: &mut Option<VolumeAssignment>,
    ) -> Result<()> {
        let volumes = shared.lock().await.volumes.clone();
        if applied.as_ref() == Some(&volumes) {
            return Ok(());
        }
        sync_volume_dirs(
            &self.state_dir.join("volumes"),
            &volumes.declared,
            &volumes.removed,
        )?;
        shared.lock().await.deleted_volumes = volumes.removed.clone();
        *applied = Some(volumes);
        Ok(())
    }

    /// Bring the Machine's Machine-port forwarding in line with the assignment.
    ///
    /// Only a Service that declares Machine ports *and* has an address (its
    /// Instance's network exists) is forwarded: while an image is pulling, or
    /// after its Instance is removed, nothing answers on the Machine — which is
    /// what makes a closed port read as connection refused rather than as a
    /// black hole (PRD 0002).
    fn apply_machine_ports(
        &self,
        assigned: &[ServiceSpec],
        gateways: Vec<u8>,
        applied: &mut Option<PortForwarding>,
    ) -> Result<()> {
        let services: BTreeMap<String, network::PortForward> = assigned
            .iter()
            .filter(|spec| !spec.ports.is_empty())
            .filter_map(|spec| {
                let allocation = network::instance_addresses(&spec.name, &self.state_dir)?;
                Some((
                    spec.name.clone(),
                    (allocation.ipv4, allocation.ipv6, spec.ports.clone()),
                ))
            })
            .collect();
        let desired = PortForwarding { services, gateways };
        if applied.as_ref() == Some(&desired) {
            return Ok(());
        }
        // The whole set is written in one transaction: a port that is gone is
        // closed in the same commit that opens the new one.
        network::apply_machine_ports(&desired.services, &desired.gateways)
            .with_context(|| format!("forwarding the Machine ports on {}", self.machine))?;
        let count: usize = desired
            .services
            .values()
            .map(|(_, _, ports)| ports.len())
            .sum();
        if count > 0 {
            eprintln!(
                "roddare: {} Machine port(s) forwarded on {}",
                count, self.machine
            );
        }
        *applied = Some(desired);
        Ok(())
    }

    /// Report and tend one Instance that matches its assignment: restart it if
    /// the back-off allows (domain: [`RestartTracker`]), otherwise leave runc to
    /// it. State comes from `runc list`, so this works across Keeper restarts.
    async fn tend_running_instance(
        &self,
        svc_name: &str,
        shared: &SharedKeeperState,
        trackers: &mut HashMap<String, RestartTracker>,
    ) -> Result<()> {
        match container::state(svc_name)? {
            container::ContainerState::Running => {
                let tracker = trackers.entry(svc_name.to_string()).or_default();
                let action = tracker.observe_running(Instant::now());
                if action == RestartAction::Stable {
                    eprintln!(
                        "roddare: Instance of '{svc_name}' on {} running stably; back-off reset",
                        self.machine
                    );
                }
                self.report(
                    shared,
                    svc_name,
                    InstancePhase::Running,
                    tracker.restarts(),
                    None,
                )
                .await;
            }
            container::ContainerState::Exited | container::ContainerState::Missing => {
                // Both are "nothing is running": exited on its own, or runc has
                // no trace of it at all (its /run records wiped by a reboot, or
                // a crash between create and stamp). The restart policy decides
                // when to rebuild either way; `remove` is best-effort, so it is
                // also the clean-up for a Missing container.
                let exit_code_path = self
                    .state_dir
                    .join("instances")
                    .join(svc_name)
                    .join("exit-code");
                let last_exit_code = container::read_exit_code(&exit_code_path);
                let mut start_error = None;
                let restarts = {
                    let tracker = trackers.entry(svc_name.to_string()).or_default();
                    match tracker.observe_exited(Instant::now()) {
                        RestartAction::Restart => {
                            eprintln!(
                                "roddare: restarting Instance of '{svc_name}' on {} (attempt {})",
                                self.machine,
                                tracker.restarts() + 1
                            );
                            // runc has no in-place restart of a stopped container's
                            // init process; remove and create anew. The network
                            // namespace and address are reused, so callers' DNS
                            // entries do not flap.
                            tracker.record_restart();
                            let restarts = tracker.restarts();
                            let spec = self.assigned_spec(svc_name, shared).await;
                            if let Some(spec) = spec {
                                container::remove(svc_name)?;
                                // create_instance takes &mut trackers; the
                                // entry borrow above must end first.
                                start_error = self
                                    .create_instance(&spec, shared, trackers)
                                    .await
                                    .err()
                                    .map(|e| format!("{e:#}"));
                            }
                            restarts
                        }
                        RestartAction::WaitingBackoff { .. } => {
                            trackers.get(svc_name).map(|t| t.restarts()).unwrap_or(0)
                        }
                        RestartAction::Stable | RestartAction::Running => {
                            unreachable!("observe_exited never reports running actions")
                        }
                    }
                };
                self.report(
                    shared,
                    svc_name,
                    InstancePhase::Exited,
                    restarts,
                    last_exit_code,
                )
                .await;
                if let Some(e) = start_error {
                    eprintln!(
                        "roddare: could not restart Instance of '{svc_name}' on {}: {e}",
                        self.machine
                    );
                    set_start_error(shared, svc_name, Some(e)).await;
                }
            }
        }
        Ok(())
    }

    /// The assigned spec for one Service, if the last heartbeat still assigns it.
    async fn assigned_spec(
        &self,
        svc_name: &str,
        shared: &SharedKeeperState,
    ) -> Option<ServiceSpec> {
        shared
            .lock()
            .await
            .assigned
            .iter()
            .find(|s| s.name == svc_name)
            .cloned()
    }

    /// Record what one Instance is doing, for the next heartbeat. The bridge IP
    /// is looked up rather than passed in: it lives in the network allocation
    /// file, which is the same source `setup_instance` draws from, so a report
    /// can never disagree with the address actually wired up (ADR 0006).
    pub(super) async fn report(
        &self,
        shared: &SharedKeeperState,
        service: &str,
        phase: InstancePhase,
        restart_count: u32,
        last_exit_code: Option<i64>,
    ) {
        let allocation = network::instance_addresses(service, &self.state_dir);
        let (ipv4, ipv6) = match allocation {
            Some(a) => (Some(a.ipv4), a.ipv6),
            None => (None, None),
        };
        let mut s = shared.lock().await;
        // The last exit code stays visible while the restarted Instance runs,
        // so `service show` can still explain why it restarted.
        let last_exit_code =
            last_exit_code.or_else(|| s.instances.get(service).and_then(|r| r.last_exit_code));
        // A start error stays until an Instance is created.
        let start_error = s.instances.get(service).and_then(|r| r.start_error.clone());
        s.instances.insert(
            service.to_string(),
            InstanceReport {
                service: service.to_string(),
                phase,
                restart_count,
                last_exit_code,
                start_error,
                ipv4,
                ipv6,
            },
        );
    }
}

/// Record why one Service's Instance could not start, or that it has.
pub(super) async fn set_start_error(
    shared: &SharedKeeperState,
    service: &str,
    error: Option<String>,
) {
    if let Some(report) = shared.lock().await.instances.get_mut(service) {
        report.start_error = error;
    }
}

/// Give every declared Volume a directory in `store` and delete the data of
/// every removed one — removing a Volume is the explicit act that deletes its
/// data (story 43).
///
/// A directory that is neither is left alone. A Coordinator rebuilt from
/// nothing (ADR 0003) does not know a Volume until the operator declares it
/// again, so "not declared" must not mean "removed".
fn sync_volume_dirs(store: &Path, declared: &[String], removed: &[String]) -> Result<()> {
    std::fs::create_dir_all(store)
        .with_context(|| format!("creating volume store {}", store.display()))?;
    for name in declared {
        let dir = store.join(name);
        std::fs::create_dir_all(&dir)
            .with_context(|| format!("creating Volume directory {}", dir.display()))?;
    }
    for name in removed {
        let dir = store.join(name);
        match std::fs::remove_dir_all(&dir) {
            Ok(()) => eprintln!("roddare: removed Volume '{name}' and its data"),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                return Err(e)
                    .with_context(|| format!("removing Volume directory {}", dir.display()));
            }
        }
    }
    for entry in std::fs::read_dir(store)
        .with_context(|| format!("reading volume store {}", store.display()))?
    {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().to_string();
        if entry.path().is_dir() && !declared.contains(&name) {
            eprintln!(
                "roddare: WARNING: {} belongs to no declared Volume; keeping its data",
                entry.path().display()
            );
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_service_that_cannot_start_is_reported_and_does_not_stop_the_others() {
        let state_dir = std::env::temp_dir().join(format!("roddare-pass-{}", std::process::id()));
        let keeper = Keeper {
            machine: "m1".to_string(),
            state_dir: state_dir.clone(),
            lan_ipv4: None,
            ipv6: false,
        };
        let shared = SharedKeeperState::default();
        // Not image references at all, so nothing is fetched.
        let names = ["unit-test-bad-a", "unit-test-bad-b"];
        shared.lock().await.assigned = names
            .iter()
            .map(|name| {
                serde_json::from_value(serde_json::json!({"name": name, "image": "NOT AN IMAGE"}))
                    .unwrap()
            })
            .collect();
        let mut trackers = HashMap::new();
        for _ in 0..2 {
            // Nothing is forwarded already, so the pass leaves the firewall alone.
            keeper
                .reconcile(&shared, &mut trackers, &mut Some(PortForwarding::default()))
                .await
                .unwrap();
            let state = shared.lock().await;
            for name in names {
                let report = &state.instances[name];
                assert_eq!(report.phase, InstancePhase::Exited);
                assert!(report.start_error.is_some(), "{report:?}");
                // The second pass is inside the back-off and tried nothing.
                assert!(trackers[name].is_backing_off(Instant::now()));
            }
        }
        // Removed and declared again, a Service starts without the old back-off.
        shared.lock().await.assigned.clear();
        keeper
            .reconcile(&shared, &mut trackers, &mut Some(PortForwarding::default()))
            .await
            .unwrap();
        assert!(trackers.is_empty());
        assert!(shared.lock().await.instances.is_empty());
        std::fs::remove_dir_all(&state_dir).ok();
    }

    #[test]
    fn only_an_explicitly_removed_volume_loses_its_data() {
        let store = std::env::temp_dir().join(format!("roddare-volumes-{}", std::process::id()));
        for name in ["kept", "removed", "unknown"] {
            std::fs::create_dir_all(store.join(name)).unwrap();
            std::fs::write(store.join(name).join("data"), name).unwrap();
        }
        let names = |list: &[&str]| list.iter().map(|n| n.to_string()).collect::<Vec<_>>();

        let removed = names(&["removed", "never-existed"]);
        sync_volume_dirs(&store, &names(&["kept", "new"]), &removed).unwrap();

        assert!(store.join("new").is_dir());
        assert!(store.join("kept/data").exists());
        assert!(!store.join("removed").exists());
        // A rebuilt Coordinator does not know this Volume yet: the operator may
        // still be declaring it again, so its data stays.
        assert!(store.join("unknown/data").exists());
        std::fs::remove_dir_all(&store).unwrap();
    }
}
