//! One Instance on this Machine: creating it (image, network namespace, runc),
//! removing it, and reading the spec stamps that let a restarted Keeper adopt
//! the Instances that outlived it (ADR 0003).

use super::SharedKeeperState;
use super::reconcile::Keeper;
use crate::domain::restart::RestartTracker;
use crate::domain::{InstancePhase, ServiceSpec};
use crate::infra::{container, network};
use anyhow::{Context, Result};
use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;

impl Keeper {
    /// Every Service with a record in this Machine's state dir, mapped to the
    /// spec JSON stamped on its Instance. A missing stamp counts as an empty
    /// string, so the domain replaces rather than keeps (reconcile.rs docs).
    pub(super) fn observed_specs(&self) -> Result<BTreeMap<String, String>> {
        let mut observed = BTreeMap::new();
        let dir = self.state_dir.join("instances");
        let entries = match std::fs::read_dir(&dir) {
            Ok(e) => e,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(observed),
            Err(e) => return Err(e).with_context(|| format!("reading {}", dir.display())),
        };
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            // Only directories named as Services count; skip stray files.
            if !entry.path().is_dir() {
                continue;
            }
            let stamp = std::fs::read_to_string(entry.path().join("spec.json")).unwrap_or_default();
            observed.insert(name, stamp);
        }
        Ok(observed)
    }

    /// Pull the image if needed, wire up the Instance's network namespace,
    /// then create and start the container via runc. Stamps the spec into the
    /// state dir so the next reconciliation (or a restarted Keeper) can adopt
    /// this Instance instead of recreating it (ADR 0003).
    pub(super) async fn create_instance(
        &self,
        spec: &ServiceSpec,
        shared: &SharedKeeperState,
        trackers: &mut HashMap<String, RestartTracker>,
    ) -> Result<()> {
        let store = self.state_dir.join("images");

        // Pull is a no-op when the digest is already in the store (image.rs),
        // so calling it unconditionally keeps this simple; report Pulling only
        // when extraction actually happens, which image.rs signals by taking
        // longer than the resolve-and-skip path. Simpler still: always report
        // Pulling before the call — a skipped pull is instant and the phase is
        // overwritten on the next observation.
        self.report(shared, &spec.name, InstancePhase::Pulling, 0, None)
            .await;
        eprintln!(
            "roddare: ensuring image {} for '{}/{}'",
            spec.image, self.machine, spec.name
        );
        let image = crate::infra::image::pull(&spec.image, &store).await?;
        let rootfs = &image.rootfs;

        // What the image declares is the base; the declaration overrides it.
        let args = image.config.command(spec.command.as_deref());
        let env = image.config.env_with(&spec.env);
        let user = match spec.user.as_deref().or(image.config.user.as_deref()) {
            Some(user) => crate::infra::image::resolve_user(rootfs, user).with_context(|| {
                format!("resolving the user of '{}/{}'", self.machine, spec.name)
            })?,
            None => (0, 0),
        };

        // Network namespace + address on this Machine's subnet. Reused across
        // restarts of the same Service (network.rs keeps allocations stable), so
        // DNS entries do not flap when an Instance is rebuilt.
        let subnet_index = self.subnet_index(shared).await.with_context(|| {
            format!(
                "cannot wire up '{}/{}': the Coordinator has not assigned this Machine a subnet yet",
                self.machine, spec.name
            )
        })?;
        let net = network::setup_instance(&spec.name, &self.state_dir, subnet_index)?;
        let netns_path = PathBuf::from("/run/netns").join(&net.netns);

        eprintln!(
            "roddare: creating Instance '{}' on {} ({})",
            spec.name, self.machine, net.ip
        );
        let instance_dir = self.state_dir.join("instances").join(&spec.name);
        let container_spec = container::ContainerSpec {
            service: &spec.name,
            rootfs,
            args: args.as_deref(),
            env: &env,
            user,
            cwd: image.config.working_dir(),
            netns_path: &netns_path,
            // The in-Machine DNS proxy replaces this once it exists; until then
            // the bridge gateway is a placeholder that resolves nothing.
            dns_server: &network::gateway_for(subnet_index),
            ip: &net.ip,
            overlay_dir: &instance_dir.join("overlay"),
        };
        container::create_and_start(&container_spec)?;

        // Stamp the spec so reconcile sees this Instance as matching next time.
        std::fs::create_dir_all(&instance_dir)
            .with_context(|| format!("creating {}", instance_dir.display()))?;
        std::fs::write(instance_dir.join("spec.json"), spec.spec_json())
            .with_context(|| format!("stamping spec in {}", instance_dir.display()))?;

        let tracker = trackers.entry(spec.name.clone()).or_default();
        tracker.record_created();
        Ok(())
    }

    /// Remove one Instance: its container, its bundle, and its network
    /// namespace + allocation. The image store is untouched (shared).
    pub(super) fn remove_instance(&self, svc_name: &str) -> Result<()> {
        container::remove(svc_name)?;
        network::teardown_instance(svc_name, &self.state_dir)?;
        let instance_dir = self.state_dir.join("instances").join(svc_name);
        if instance_dir.exists() {
            std::fs::remove_dir_all(&instance_dir)
                .with_context(|| format!("removing {}", instance_dir.display()))?;
        }
        Ok(())
    }
}
