//! One reconciliation pass (ADR 0002): ask the domain what differs between the
//! assignment and reality, then execute those decisions — and keep a running
//! Instance alive through the restart policy in [`crate::domain::restart`].

use super::SharedKeeperState;
use crate::domain::reconcile::{self, Decision};
use crate::domain::restart::{RestartAction, RestartTracker};
use crate::domain::{InstancePhase, InstanceReport, ServiceSpec};
use crate::infra::{container, network};
use anyhow::{Context, Result};
use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::time::Instant;

pub(super) struct Keeper {
    pub(super) machine: String,
    pub(super) state_dir: PathBuf,
    /// This Machine's reported IPv4 LAN address, used to recognise peers on the
    /// same host (the two-Machine e2e cluster).
    pub(super) lan_ipv4: String,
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
        applied_ports: &mut Option<BTreeMap<String, network::PortForward>>,
    ) -> Result<()> {
        let assigned = shared.lock().await.assigned.clone();

        // What we observe: every Service this Machine has a record for, with
        // the spec JSON stamped when its Instance was created. The records live
        // in the state dir, so a restarted Keeper adopts existing Instances
        // instead of recreating them (ADR 0003) — same principle as the old
        // Docker label scan, different source of truth.
        let observed = self.observed_specs()?;

        // The decision (domain), then its execution.
        let decisions = reconcile::decide(&assigned, &observed);
        for (svc_name, decision) in &decisions {
            match decision {
                Decision::Remove => {
                    eprintln!(
                        "roddare: removing Instance of '{svc_name}' from {}",
                        self.machine
                    );
                    self.remove_instance(svc_name)?;
                    crate::infra::logs::remove_instance_logs(&self.state_dir, svc_name)?;
                    trackers.remove(svc_name);
                }
                Decision::Replace(spec) => {
                    // The Service changed: replace the Instance (story 20).
                    eprintln!(
                        "roddare: replacing Instance of '{svc_name}' on {}",
                        self.machine
                    );
                    let _ = self.remove_instance(svc_name);
                    trackers.remove(svc_name);
                    self.create_instance(spec, shared, trackers).await?;
                }
                Decision::Create(spec) => {
                    self.create_instance(spec, shared, trackers).await?;
                }
                // Keep: act on its state below.
                Decision::Keep => {
                    self.tend_running_instance(svc_name, shared, trackers)
                        .await?;
                }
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

        // Drop reports of Services no longer assigned.
        shared
            .lock()
            .await
            .instances
            .retain(|name, _| observed.contains_key(name.as_str()));

        // Machine ports follow the Instances that now exist: an Instance that
        // was just created has an address and its ports open; one that was
        // removed has neither.
        if let Err(e) = self.apply_machine_ports(&assigned, applied_ports) {
            eprintln!("roddare: Machine port error on {}: {e:#}", self.machine);
        }
        Ok(())
    }

    /// Bring this Machine's Volume directories in line with the Volumes the
    /// Coordinator declares on it: a new Volume gets an empty directory, and a
    /// Volume that is no longer declared loses its directory — removing a
    /// Volume is the explicit act that deletes its data (story 43).
    ///
    /// Only touched when the list changed, so a steady cluster does no IO.
    pub(super) async fn apply_volumes(
        &self,
        shared: &SharedKeeperState,
        applied: &mut Option<Vec<String>>,
    ) -> Result<()> {
        let desired = shared.lock().await.volumes.clone();
        if applied.as_ref() == Some(&desired) {
            return Ok(());
        }
        let store = self.state_dir.join("volumes");
        std::fs::create_dir_all(&store)
            .with_context(|| format!("creating volume store {}", store.display()))?;
        for name in &desired {
            let dir = store.join(name);
            std::fs::create_dir_all(&dir)
                .with_context(|| format!("creating Volume directory {}", dir.display()))?;
        }
        // Directories only: stray files in the store are not ours to remove.
        for entry in std::fs::read_dir(&store)
            .with_context(|| format!("reading volume store {}", store.display()))?
        {
            let entry = entry?;
            let name = entry.file_name().to_string_lossy().to_string();
            if entry.path().is_dir() && !desired.contains(&name) {
                std::fs::remove_dir_all(entry.path()).with_context(|| {
                    format!("removing Volume directory {}", entry.path().display())
                })?;
                eprintln!(
                    "roddare: removed Volume '{name}' and its data from {}",
                    self.machine
                );
            }
        }
        *applied = Some(desired);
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
        applied: &mut Option<BTreeMap<String, network::PortForward>>,
    ) -> Result<()> {
        let desired: BTreeMap<String, network::PortForward> = assigned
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
        if applied.as_ref() == Some(&desired) {
            return Ok(());
        }
        // The whole set is written in one transaction: a port that is gone is
        // closed in the same commit that opens the new one.
        network::apply_machine_ports(&desired)
            .with_context(|| format!("forwarding the Machine ports on {}", self.machine))?;
        let count: usize = desired.values().map(|(_, _, ports)| ports.len()).sum();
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
                    tracker.attempts(),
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
                let attempts = {
                    let tracker = trackers.entry(svc_name.to_string()).or_default();
                    match tracker.observe_exited(Instant::now()) {
                        RestartAction::Restart => {
                            eprintln!(
                                "roddare: restarting Instance of '{svc_name}' on {} (attempt {})",
                                self.machine,
                                tracker.attempts() + 1
                            );
                            // runc has no in-place restart of a stopped container's
                            // init process; remove and create anew. The network
                            // namespace and address are reused, so callers' DNS
                            // entries do not flap.
                            tracker.record_restart();
                            let attempts = tracker.attempts();
                            let spec = self.assigned_spec(svc_name, shared).await;
                            if let Some(spec) = spec {
                                container::remove(svc_name)?;
                                // create_instance takes &mut trackers; the
                                // entry borrow above must end first.
                                self.create_instance(&spec, shared, trackers).await?;
                            }
                            attempts
                        }
                        RestartAction::WaitingBackoff { .. } => {
                            trackers.get(svc_name).map(|t| t.attempts()).unwrap_or(0)
                        }
                        RestartAction::Stable | RestartAction::RunningUnstable => {
                            unreachable!("observe_exited never reports running actions")
                        }
                    }
                };
                self.report(
                    shared,
                    svc_name,
                    InstancePhase::Exited,
                    attempts,
                    last_exit_code,
                )
                .await;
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
        s.instances.insert(
            service.to_string(),
            InstanceReport {
                service: service.to_string(),
                phase,
                restart_count,
                last_exit_code,
                ipv4,
                ipv6,
            },
        );
    }
}
