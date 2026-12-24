//! One reconciliation pass (ADR 0002): ask the domain what differs between the
//! assignment and reality, then execute those decisions — and keep a running
//! Instance alive through the restart policy in [`crate::domain::keeper::restart`].

mod host_network;
mod instance;

use super::{Assignment, Keeper, VolumeAssignment};
use crate::domain::keeper::instance_diff::{self, InstanceAction};
use crate::domain::keeper::restart::RestartAction;
use crate::domain::{InstancePhase, InstanceReport, ServiceSpec};
use crate::infra::{container, network};
use anyhow::{Context, Result};
use std::path::Path;
use std::time::Instant;

impl Keeper {
    /// One reconciliation pass (ADR 0002): ask the domain what differs between
    /// assignment and reality, then execute those decisions against runc.
    pub(in crate::application::keeper) async fn reconcile(&mut self, assignment: &Assignment) {
        if let Err(e) = self.close_the_gap(assignment).await {
            eprintln!("roddare: reconcile error on {}: {e:#}", self.machine);
        }
    }

    async fn close_the_gap(&mut self, assignment: &Assignment) -> Result<()> {
        let assigned = &assignment.services;
        let subnet_index = assignment.network.as_ref().map(|n| n.subnet_index);

        // What we observe: every Service this Machine has a record for, with
        // the spec JSON stamped when its Instance was created. The records live
        // in the state dir, so a restarted Keeper adopts existing Instances
        // instead of recreating them (ADR 0003).
        let mut observed = self.observed_specs()?;
        // An address outside this Machine's subnet routes nowhere. That is an
        // Instance made before a rebuilt Coordinator handed this Machine another
        // subnet, and only a new Instance gets a new address. An empty stamp
        // matches no declaration, so it is replaced.
        if let Some(subnet_index) = subnet_index {
            for (service, stamp) in &mut observed {
                if network::instance_is_off_subnet(service, &self.state_dir, subnet_index) {
                    stamp.clear();
                }
            }
        }

        // What to do (domain), then doing it.
        let actions = instance_diff::diff(assigned, &observed);
        for (svc_name, action) in &actions {
            // One Service that fails must not keep the others from being tended.
            if let Err(e) = self.execute(svc_name, action, subnet_index).await {
                eprintln!(
                    "roddare: cannot reconcile '{svc_name}' on {}: {e:#}",
                    self.machine
                );
            }
        }

        // Keep the logs of running and adopted Instances capped. The wrapper
        // that captures them is detached (ADR 0003), so trimming belongs to
        // the reconciliation loop rather than to the thread that started it.
        for spec in assigned {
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
        self.reports
            .lock()
            .unwrap()
            .instances
            .retain(|name, _| is_assigned(name));
        self.trackers.retain(|name, _| is_assigned(name));

        // Machine ports follow the Instances that now exist: an Instance that
        // was just created has an address and its ports open; one that was
        // removed has neither.
        if let Err(e) = self.apply_machine_ports(assignment) {
            eprintln!("roddare: Machine port error on {}: {e:#}", self.machine);
        }
        Ok(())
    }

    /// Carry out the action for one Service.
    async fn execute(
        &mut self,
        svc_name: &str,
        action: &InstanceAction,
        subnet_index: Option<u8>,
    ) -> Result<()> {
        match action {
            InstanceAction::Remove => {
                eprintln!(
                    "roddare: removing Instance of '{svc_name}' from {}",
                    self.machine
                );
                self.remove_instance(svc_name)?;
                crate::infra::logs::remove_instance_logs(&self.state_dir, svc_name)?;
                self.trackers.remove(svc_name);
            }
            InstanceAction::Replace(spec) => {
                // The Service changed: replace the Instance (story 20).
                eprintln!(
                    "roddare: replacing Instance of '{svc_name}' on {}",
                    self.machine
                );
                // Nothing new starts while the old Instance may still be running;
                // its record stays, so the next pass tries again.
                self.remove_instance(svc_name)?;
                self.trackers.remove(svc_name);
                self.create_new_instance(spec, subnet_index).await;
            }
            InstanceAction::Create(spec) => self.create_new_instance(spec, subnet_index).await,
            InstanceAction::Keep(spec) => {
                self.tend_running_instance(spec, subnet_index).await?;
            }
        }
        Ok(())
    }

    /// Create the Instance of a Service that has none, unless an earlier failure
    /// is still backing off. A failure is reported to the operator and retried
    /// with the same back-off as a restart (ADR 0002).
    async fn create_new_instance(&mut self, spec: &ServiceSpec, subnet_index: Option<u8>) {
        let tracker = self.trackers.entry(spec.name.clone()).or_default();
        if tracker.is_backing_off(Instant::now()) {
            return;
        }
        let Err(e) = self.create_instance(spec, subnet_index).await else {
            return;
        };
        let delay = self
            .trackers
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
        self.report(&spec.name, InstancePhase::Exited, 0, None);
        self.set_start_error(&spec.name, Some(format!("{e:#}")));
    }

    /// Bring this Machine's Volume directories in line with what the Coordinator
    /// says, and record which removals are done so the next heartbeat confirms
    /// them.
    ///
    /// Only touched when that changed, so a steady cluster does no IO.
    pub(in crate::application::keeper) fn apply_volumes(&mut self, volumes: &VolumeAssignment) {
        if self.applied.volumes.as_ref() == Some(volumes) {
            return;
        }
        let store = self.state_dir.join("volumes");
        if let Err(e) = sync_volume_dirs(&store, &volumes.declared, &volumes.removed) {
            eprintln!("roddare: volume error on {}: {e:#}", self.machine);
            return;
        }
        self.reports.lock().unwrap().deleted_volumes = volumes.removed.clone();
        self.applied.volumes = Some(volumes.clone());
    }

    /// Report and tend one Instance that matches its assignment: restart it if
    /// the back-off allows (domain: [`RestartTracker`]), otherwise leave runc to
    /// it. State comes from `runc list`, so this works across Keeper restarts.
    ///
    /// `spec` is the one the Instance was made from. A newer one may have arrived
    /// since this pass began; restarting from that would put it on the old
    /// writable layer and stamp it as done, so it waits for the next pass.
    async fn tend_running_instance(
        &mut self,
        spec: &ServiceSpec,
        subnet_index: Option<u8>,
    ) -> Result<()> {
        let svc_name = spec.name.as_str();
        match container::state(svc_name)? {
            container::ContainerState::Running => {
                let tracker = self.trackers.entry(svc_name.to_string()).or_default();
                if tracker.observe_running(Instant::now()) {
                    eprintln!(
                        "roddare: Instance of '{svc_name}' on {} running stably; back-off reset",
                        self.machine
                    );
                }
                let restarts = tracker.restarts();
                self.report(svc_name, InstancePhase::Running, restarts, None);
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
                    let tracker = self.trackers.entry(svc_name.to_string()).or_default();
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
                            container::remove(svc_name)?;
                            start_error = self
                                .create_instance(spec, subnet_index)
                                .await
                                .err()
                                .map(|e| format!("{e:#}"));
                            restarts
                        }
                        RestartAction::Wait { .. } => tracker.restarts(),
                    }
                };
                self.report(svc_name, InstancePhase::Exited, restarts, last_exit_code);
                if let Some(e) = start_error {
                    eprintln!(
                        "roddare: could not restart Instance of '{svc_name}' on {}: {e}",
                        self.machine
                    );
                    self.set_start_error(svc_name, Some(e));
                }
            }
        }
        Ok(())
    }

    /// Record what one Instance is doing, for the next heartbeat. The bridge IP
    /// is looked up rather than passed in: it lives in the network allocation
    /// file, which is the same source `setup_instance` draws from, so a report
    /// can never disagree with the address actually wired up (ADR 0006).
    fn report(
        &self,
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
        let mut reports = self.reports.lock().unwrap();
        let previous = reports.instances.get(service);
        // The last exit code stays visible while the restarted Instance runs,
        // so `service show` can still explain why it restarted.
        let last_exit_code = last_exit_code.or_else(|| previous.and_then(|r| r.last_exit_code));
        // A start error stays until an Instance is created.
        let start_error = previous.and_then(|r| r.start_error.clone());
        reports.instances.insert(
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

    /// Record why one Service's Instance could not start, or that it has.
    fn set_start_error(&self, service: &str, error: Option<String>) {
        if let Some(report) = self.reports.lock().unwrap().instances.get_mut(service) {
            report.start_error = error;
        }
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
    use super::super::{PortForwarding, SharedReports};
    use super::*;

    #[tokio::test]
    async fn a_service_that_cannot_start_is_reported_and_does_not_stop_the_others() {
        let state_dir = std::env::temp_dir().join(format!("roddare-pass-{}", std::process::id()));
        let mut keeper = Keeper::new(
            "m1".to_string(),
            state_dir.clone(),
            None,
            false,
            SharedReports::default(),
        );
        // Nothing is forwarded already, so the pass leaves the firewall alone.
        keeper.applied.ports = Some(PortForwarding::default());
        // Not image references at all, so nothing is fetched.
        let names = ["unit-test-bad-a", "unit-test-bad-b"];
        let assignment = Assignment {
            services: names
                .iter()
                .map(|name| {
                    serde_json::from_value(
                        serde_json::json!({"name": name, "image": "NOT AN IMAGE"}),
                    )
                    .unwrap()
                })
                .collect(),
            ..Default::default()
        };
        for _ in 0..2 {
            keeper.reconcile(&assignment).await;
            let reports = keeper.reports.lock().unwrap();
            for name in names {
                let report = &reports.instances[name];
                assert_eq!(report.phase, InstancePhase::Exited);
                assert!(report.start_error.is_some(), "{report:?}");
                // The second pass is inside the back-off and tried nothing.
                assert!(keeper.trackers[name].is_backing_off(Instant::now()));
            }
        }
        // Removed and declared again, a Service starts without the old back-off.
        keeper.reconcile(&Assignment::default()).await;
        assert!(keeper.trackers.is_empty());
        assert!(keeper.reports.lock().unwrap().instances.is_empty());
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
