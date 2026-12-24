//! Bringing this Machine in line with its assignment (ADR 0002). The pass and its
//! order are here, with the Instances' part of it: ask the domain what differs,
//! execute that, and keep a running Instance alive through the restart policy in
//! [`crate::domain::keeper::restart`]. Below it is what a pass works on:
//!
//! - [`instance`]: one Instance — create, remove, and the spec stamps a restarted
//!   Keeper adopts them from;
//! - [`volume`]: the Volumes and their data;
//! - [`host_network`]: bridge, routes, NAT and the Machine ports forwarded to
//!   Instances.

mod host_network;
mod instance;
mod volume;

use super::{Assignment, DnsResponder, Keeper, PendingReplacement};
use crate::domain::keeper::instance_diff::{self, InstanceAction};
use crate::domain::keeper::restart::{RestartAction, RestartTracker};
use crate::domain::{InstancePhase, InstanceReport, ServiceSpec};
use crate::infra::image::Image;
use crate::infra::{container, network};
use anyhow::Result;
use std::time::Instant;

impl Keeper {
    /// One reconciliation pass (ADR 0002), in the order its steps need each other.
    /// A step that fails is logged and tried again in the next pass; only a DNS
    /// responder that cannot be set up at all is an error.
    pub(in crate::application::keeper) async fn reconcile(
        &mut self,
        assignment: &Assignment,
    ) -> Result<()> {
        self.apply_network(assignment);
        // The responder binds the bridge gateway, which only exists once the
        // bridge is up, and moves with it.
        self.serve_dns(assignment)?;
        self.apply_volumes(&assignment.volumes);
        match self.apply_instances(assignment).await {
            // Machine ports follow the Instances that now exist: an Instance that
            // was just created has an address and its ports open; one that was
            // removed has neither.
            Ok(()) => {
                if let Err(e) = self.apply_machine_ports(assignment) {
                    eprintln!("roddare: Machine port error on {}: {e:#}", self.machine);
                }
            }
            Err(e) => eprintln!("roddare: reconcile error on {}: {e:#}", self.machine),
        }
        Ok(())
    }

    /// Have the DNS responder answer on this Machine's current subnet.
    fn serve_dns(&mut self, assignment: &Assignment) -> Result<()> {
        if let Some(network) = &assignment.network
            && self
                .responder
                .as_ref()
                .is_none_or(|r| r.subnet_index != network.subnet_index)
        {
            self.responder = Some(DnsResponder::start(
                network.subnet_index,
                self.ipv6,
                &self.dns_entries,
            )?);
        }
        Ok(())
    }

    /// Ask the domain what differs between the assigned Services and the Instances
    /// here, then execute those decisions against runc.
    async fn apply_instances(&mut self, assignment: &Assignment) -> Result<()> {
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
        // Those that go are stopped together, or each would add to the time the
        // others are not tended.
        let leaving = actions
            .iter()
            .filter(|(_, action)| **action == InstanceAction::Remove)
            .map(|(svc_name, _)| svc_name.as_str());
        self.stop_instances(leaving).await;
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
        self.replacements.retain(|name, _| is_assigned(name));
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
                self.replace_instance(spec, subnet_index).await?;
            }
            InstanceAction::Create(spec) => self.create_new_instance(spec, subnet_index).await,
            InstanceAction::Keep(spec) => {
                // The operator took back a change whose image could not be pulled.
                if self.replacements.remove(svc_name).is_some() {
                    self.set_start_error(svc_name, None);
                }
                self.tend_running_instance(spec, subnet_index).await?;
            }
        }
        Ok(())
    }

    /// Replace an Instance with one made from `spec`. One that serves its callers
    /// is only removed when the new image is here, so that a slow registry does not
    /// interrupt the Service and a broken one does not stop it.
    async fn replace_instance(
        &mut self,
        spec: &ServiceSpec,
        subnet_index: Option<u8>,
    ) -> Result<()> {
        let svc_name = spec.name.as_str();
        // Nobody reaches an Instance that is not on this Machine's subnet.
        let off_subnet = subnet_index.is_some_and(|subnet_index| {
            network::instance_is_off_subnet(svc_name, &self.state_dir, subnet_index)
        });
        let serves =
            !off_subnet && container::state(svc_name)? == container::ContainerState::Running;
        let mut image = None;
        if serves {
            // Its name resolves only while it is reported as running.
            let restarts = self.trackers.get(svc_name).map_or(0, |t| t.restarts());
            self.report(svc_name, InstancePhase::Running, restarts, None);
            image = self.pull_replacement(spec).await;
            if image.is_none() {
                return Ok(());
            }
        }

        eprintln!(
            "roddare: replacing Instance of '{svc_name}' on {}",
            self.machine
        );
        self.stop_instances([svc_name]).await;
        // Nothing new starts while the old Instance may still be running; its
        // record stays, so the next pass tries again.
        self.remove_instance(svc_name)?;
        self.trackers.remove(svc_name);
        self.replacements.remove(svc_name);
        match image {
            Some(image) => {
                if let Err(e) = self.start_instance(spec, &image, subnet_index) {
                    self.give_up_creating(spec, e);
                }
            }
            None => self.create_new_instance(spec, subnet_index).await,
        }
        Ok(())
    }

    /// Pull the image a running Instance is to be replaced with, unless an earlier
    /// failure for the same declaration is still backing off. A failure is reported
    /// to the operator, next to an Instance that still runs.
    async fn pull_replacement(&mut self, spec: &ServiceSpec) -> Option<Image> {
        let is_new = |pending: &PendingReplacement| pending.spec != *spec;
        if self.replacements.get(&spec.name).is_none_or(is_new) {
            let pending = PendingReplacement {
                spec: spec.clone(),
                attempts: RestartTracker::default(),
            };
            self.replacements.insert(spec.name.clone(), pending);
        }
        if self.replacements[&spec.name]
            .attempts
            .is_backing_off(Instant::now())
        {
            return None;
        }
        let error = match self.pull_image(spec).await {
            Ok(image) => return Some(image),
            Err(e) => e,
        };
        let delay = self
            .replacements
            .get_mut(&spec.name)?
            .attempts
            .record_create_failed(Instant::now());
        eprintln!(
            "roddare: cannot replace Instance of '{}' on {}, keeping the previous one: {error:#}; next attempt in {}s",
            spec.name,
            self.machine,
            delay.as_secs()
        );
        self.set_start_error(
            &spec.name,
            Some(format!(
                "the changed declaration, so the previous Instance keeps running: {error:#}"
            )),
        );
        None
    }

    /// Create the Instance of a Service that has none, unless an earlier failure
    /// is still backing off. A failure is reported to the operator and retried
    /// with the same back-off as a restart (ADR 0002).
    async fn create_new_instance(&mut self, spec: &ServiceSpec, subnet_index: Option<u8>) {
        let tracker = self.trackers.entry(spec.name.clone()).or_default();
        if tracker.is_backing_off(Instant::now()) {
            return;
        }
        if let Err(e) = self.create_instance(spec, subnet_index).await {
            self.give_up_creating(spec, e);
        }
    }

    /// Report an Instance that could not be created, and back off.
    fn give_up_creating(&mut self, spec: &ServiceSpec, e: anyhow::Error) {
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
                // when to rebuild either way; removing a container that is
                // not there is no error.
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
            Default::default(),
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
            keeper.reconcile(&assignment).await.unwrap();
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
        keeper.reconcile(&Assignment::default()).await.unwrap();
        assert!(keeper.trackers.is_empty());
        assert!(keeper.reports.lock().unwrap().instances.is_empty());
        std::fs::remove_dir_all(&state_dir).ok();
    }
}
