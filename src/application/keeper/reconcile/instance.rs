//! One Instance on this Machine: creating it (image, network namespace, runc),
//! removing it, and reading the spec stamps that let a restarted Keeper adopt
//! the Instances that outlived it (ADR 0003).

use crate::application::keeper::Keeper;
use crate::domain::{DeclaredFile, FileContent, InstancePhase, ServiceSpec};
use crate::infra::image::{self, Image};
use crate::infra::{container, network};
use anyhow::{Context, Result};
use futures_util::future::join_all;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::Duration;

/// How long an Instance may take to end once it is asked to: to finish its
/// requests, or to write down what it has in memory.
const STOP_GRACE: Duration = Duration::from_secs(10);

impl Keeper {
    /// Every Service with a record in this Machine's state dir, mapped to the
    /// spec JSON stamped on its Instance. A missing stamp counts as an empty
    /// string, so the domain replaces rather than keeps
    /// ([`crate::domain::keeper::instance_diff::diff`]).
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

    /// Pull the image if needed, then create and start the Instance from it.
    pub(super) async fn create_instance(
        &mut self,
        spec: &ServiceSpec,
        subnet_index: Option<u8>,
    ) -> Result<()> {
        // Pull is a no-op when the digest is already in the store (image.rs),
        // so calling it unconditionally keeps this simple; report Pulling only
        // when extraction actually happens, which image.rs signals by taking
        // longer than the resolve-and-skip path. Simpler still: always report
        // Pulling before the call — a skipped pull is instant and the phase is
        // overwritten on the next observation.
        self.report(&spec.name, InstancePhase::Pulling, 0, None);
        let image = self.pull_image(spec).await?;
        self.start_instance(spec, &image, subnet_index)
    }

    pub(super) async fn pull_image(&self, spec: &ServiceSpec) -> Result<Image> {
        eprintln!(
            "roddare: ensuring image {} for '{}/{}'",
            spec.image, self.machine, spec.name
        );
        image::pull(&spec.image, &self.state_dir.join("images")).await
    }

    /// Wire up the Instance's network namespace, then create and start the
    /// container via runc. Stamps the spec into the state dir so the next
    /// reconciliation (or a restarted Keeper) can adopt this Instance instead of
    /// recreating it (ADR 0003).
    pub(super) fn start_instance(
        &mut self,
        spec: &ServiceSpec,
        image: &Image,
        subnet_index: Option<u8>,
    ) -> Result<()> {
        let rootfs = &image.rootfs;

        // What the image declares is the base; the declaration overrides it.
        // Secret references were resolved by the Coordinator before the
        // heartbeat, so every value reaching the Keeper is a literal.
        let args = image.config.command(spec.command.as_deref());
        let declared_env: BTreeMap<String, String> = spec
            .env
            .iter()
            .map(|(key, value)| {
                (
                    key.clone(),
                    value.as_literal().unwrap_or_default().to_string(),
                )
            })
            .collect();
        let env = image.config.env_with(&declared_env);
        let user = match spec.user.as_deref().or(image.config.user.as_deref()) {
            Some(user) => image::resolve_user(rootfs, user).with_context(|| {
                format!("resolving the user of '{}/{}'", self.machine, spec.name)
            })?,
            None => (0, 0),
        };

        // Resolve declared host devices before touching the network or starting
        // the container, so a missing or wrong device node is a clear start error.
        let devices = container::resolve_devices(&spec.devices)
            .with_context(|| format!("resolving devices of '{}/{}'", self.machine, spec.name))?;

        // Network namespace + address on this Machine's subnet. Reused across
        // restarts of the same Service (network.rs keeps allocations stable), so
        // DNS entries do not flap when an Instance is rebuilt.
        let subnet_index = subnet_index.with_context(|| {
            format!(
                "cannot wire up '{}/{}': the Coordinator has not assigned this Machine a subnet yet",
                self.machine, spec.name
            )
        })?;
        let net = network::setup_instance(&spec.name, &self.state_dir, subnet_index, self.ipv6)?;
        let netns_path = PathBuf::from("/run/netns").join(&net.netns);

        // Each Volume the Service mounts is a directory on this Machine, made
        // ready before the container is created so the mount source exists.
        let mut mounts = spec
            .mounts
            .iter()
            .map(|mount| self.prepare_volume_mount(mount, rootfs, user))
            .collect::<Result<Vec<_>>>()?;
        // Declared Files are written under the Instance's own directory and
        // mounted read-only at the path the declaration names (PRD 0006).
        for (index, file) in spec.files.iter().enumerate() {
            mounts.push(self.prepare_declared_file(&spec.name, index, file, user)?);
        }

        eprintln!(
            "roddare: creating Instance '{}' on {} ({}{})",
            spec.name,
            self.machine,
            net.ipv4,
            net.ipv6
                .as_deref()
                .map(|ipv6| format!(", {ipv6}"))
                .unwrap_or_default()
        );
        let instance_dir = self.state_dir.join("instances").join(&spec.name);
        let log_path = crate::infra::logs::rotate_instance_log(&self.state_dir, &spec.name)?;
        let exit_code_path = instance_dir.join("exit-code");
        let container_spec = container::ContainerSpec {
            service: &spec.name,
            rootfs,
            image_id: image.id()?,
            args: args.as_deref(),
            env: &env,
            user,
            cwd: image.config.working_dir(),
            netns_path: &netns_path,
            // The in-Machine DNS proxy replaces this once it exists; until then
            // the bridge gateway is a placeholder that resolves nothing.
            dns_server: &network::gateway_ipv4_for(subnet_index),
            ipv4: &net.ipv4,
            ipv6: net.ipv6.as_deref(),
            overlay_dir: &instance_dir.join("overlay"),
            mounts: &mounts,
            devices: &devices,
            cap_add: &spec.cap_add,
            shm_size: spec.shm_size.as_deref(),
            ulimits: &spec.ulimits,
            stop_signal: image.config.stop_signal.as_deref(),
        };
        container::create_and_start_logged(&container_spec, &log_path, &exit_code_path)?;

        // Stamp the spec so reconcile sees this Instance as matching next time.
        std::fs::create_dir_all(&instance_dir)
            .with_context(|| format!("creating {}", instance_dir.display()))?;
        std::fs::write(instance_dir.join("spec.json"), spec.spec_json())
            .with_context(|| format!("stamping spec in {}", instance_dir.display()))?;

        let tracker = self.trackers.entry(spec.name.clone()).or_default();
        tracker.record_created();
        self.set_start_error(&spec.name, None);
        Ok(())
    }

    /// Give Instances the chance to end by themselves, all at the same time. One
    /// that does not is killed when it is removed.
    pub(super) async fn stop_instances(&self, svc_names: impl IntoIterator<Item = &str>) {
        let stops = svc_names.into_iter().map(|svc_name| async move {
            match container::stop(svc_name, STOP_GRACE).await {
                Ok(true) => {}
                Ok(false) => eprintln!(
                    "roddare: Instance of '{svc_name}' on {} did not stop within {}s; killing it",
                    self.machine,
                    STOP_GRACE.as_secs()
                ),
                Err(e) => eprintln!(
                    "roddare: could not ask Instance of '{svc_name}' on {} to stop: {e:#}",
                    self.machine
                ),
            }
        });
        join_all(stops).await;
    }

    /// Remove one Instance: its container, which is killed if it still runs
    /// ([`Keeper::stop_instances`] comes first), its bundle, and its network
    /// namespace + allocation. The image store is untouched (shared), and so
    /// are the Volumes it mounted: their data outlives the Instance (story 40).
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

    /// Write one Declared File's content under the Instance's directory and
    /// return the read-only bind mount that puts it where the declaration says.
    /// The file lives in the Instance's directory, so removing the Instance
    /// removes it; a changed content replaces the Instance and rewrites it.
    fn prepare_declared_file(
        &self,
        svc_name: &str,
        index: usize,
        file: &DeclaredFile,
        user: (u32, u32),
    ) -> Result<container::BindMount> {
        let dir = self
            .state_dir
            .join("instances")
            .join(svc_name)
            .join("files");
        std::fs::create_dir_all(&dir)
            .with_context(|| format!("creating Declared File directory {}", dir.display()))?;
        let source = dir.join(index.to_string());
        let (content, private) = match &file.content {
            FileContent::Inline(content) => (content.as_str(), false),
            FileContent::Resolved { content, .. } => (content.as_str(), true),
            FileContent::Secret(_) => anyhow::bail!("Declared File {} was not resolved", file.path),
        };
        std::fs::write(&source, content)
            .with_context(|| format!("writing Declared File {}", source.display()))?;
        // A file whose content came from a Secret is readable only by the user
        // the Instance runs as, not by everyone who can see the usual mode.
        if private {
            use std::os::unix::fs::{PermissionsExt as _, chown};
            chown(&source, Some(user.0), Some(user.1)).with_context(|| {
                format!(
                    "handing Declared File {} to {}:{}",
                    source.display(),
                    user.0,
                    user.1
                )
            })?;
            std::fs::set_permissions(&source, std::fs::Permissions::from_mode(0o600))
                .with_context(|| format!("setting permissions on {}", source.display()))?;
        }
        Ok(container::BindMount {
            source,
            destination: file.path.clone(),
            read_only: true,
        })
    }
}
