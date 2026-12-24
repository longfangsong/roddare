//! One Instance on this Machine: creating it (image, network namespace, runc),
//! removing it, and reading the spec stamps that let a restarted Keeper adopt
//! the Instances that outlived it (ADR 0003).

use super::SharedKeeperState;
use super::reconcile::{Keeper, set_start_error};
use crate::domain::keeper::restart::RestartTracker;
use crate::domain::{DeclaredFile, InstancePhase, Mount, ServiceSpec};
use crate::infra::{container, image, network};
use anyhow::{Context, Result, bail};
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::process::Command;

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
            mounts.push(self.prepare_declared_file(&spec.name, index, file)?);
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
            cap_add: &spec.cap_add,
        };
        container::create_and_start_logged(&container_spec, &log_path, &exit_code_path)?;

        // Stamp the spec so reconcile sees this Instance as matching next time.
        std::fs::create_dir_all(&instance_dir)
            .with_context(|| format!("creating {}", instance_dir.display()))?;
        std::fs::write(instance_dir.join("spec.json"), spec.spec_json())
            .with_context(|| format!("stamping spec in {}", instance_dir.display()))?;

        let tracker = trackers.entry(spec.name.clone()).or_default();
        tracker.record_created();
        set_start_error(shared, &spec.name, None).await;
        Ok(())
    }

    /// Remove one Instance: its container, its bundle, and its network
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

    /// Make one Volume ready to be mounted into a new Instance: its directory
    /// exists, and before its first mount it is initialised
    /// ([`initialise_volume`]).
    ///
    /// An empty directory has not been initialised. Neither has one whose marker
    /// is still there: an earlier attempt failed or was cut short, and what it
    /// left behind is not a Volume's data yet.
    fn prepare_volume_mount(
        &self,
        mount: &Mount,
        rootfs: &Path,
        user: (u32, u32),
    ) -> Result<container::BindMount> {
        let dir = self.state_dir.join("volumes").join(&mount.volume);
        std::fs::create_dir_all(&dir)
            .with_context(|| format!("creating Volume directory {}", dir.display()))?;
        let empty = std::fs::read_dir(&dir)
            .with_context(|| format!("reading Volume directory {}", dir.display()))?
            .next()
            .is_none();
        // Beside the store, not in it: everything in there is a Volume.
        let markers = self.state_dir.join("volumes-initialising");
        let marker = markers.join(&mount.volume);
        if empty || marker.exists() {
            std::fs::create_dir_all(&markers)
                .and_then(|()| std::fs::write(&marker, ""))
                .with_context(|| format!("creating {}", marker.display()))?;
            initialise_volume(mount, &dir, rootfs, user)?;
            std::fs::remove_file(&marker)
                .with_context(|| format!("removing {}", marker.display()))?;
        }
        Ok(container::BindMount {
            source: dir,
            destination: mount.path.clone(),
            read_only: false,
        })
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
    ) -> Result<container::BindMount> {
        let dir = self
            .state_dir
            .join("instances")
            .join(svc_name)
            .join("files");
        std::fs::create_dir_all(&dir)
            .with_context(|| format!("creating Declared File directory {}", dir.display()))?;
        let source = dir.join(index.to_string());
        std::fs::write(&source, &file.content)
            .with_context(|| format!("writing Declared File {}", source.display()))?;
        Ok(container::BindMount {
            source,
            destination: file.path.clone(),
            read_only: true,
        })
    }
}

/// Initialise a Volume the way Docker initialises a named volume: with the image's
/// content at the mount path when the image has any, and handed to the user the
/// Instance runs as so it can write there. Done in place and safe to repeat; the
/// directory itself is never swapped for another, because an Instance sharing the
/// Volume may already have it mounted.
fn initialise_volume(mount: &Mount, dir: &Path, rootfs: &Path, user: (u32, u32)) -> Result<()> {
    // The image's content at the mount path is what a fresh Volume starts with: a
    // Service that ships default files at that path expects them, and after this
    // first mount the data is the Volume's, not the image's.
    let source = image::resolve_in_rootfs(rootfs, Path::new(&mount.path))?;
    if source.is_dir() {
        let status = Command::new("cp")
            .arg("-a")
            .arg(format!("{}/.", source.display()))
            .arg(dir)
            .status()
            .context("spawning cp")?;
        if !status.success() {
            bail!(
                "copying {} into Volume '{}' failed",
                source.display(),
                mount.volume
            );
        }
    }
    // Everything in the Volume belongs to the user the Instance runs as: the
    // image's own `/config` is root-owned, and an image like magpie writes into
    // `/config/cache` and `/config/home` it did not create itself.
    let status = Command::new("chown")
        .arg("-R")
        .arg(format!("{}:{}", user.0, user.1))
        .arg(dir)
        .status()
        .context("spawning chown")?;
    if !status.success() {
        bail!(
            "handing Volume '{}' to {}:{} failed",
            mount.volume,
            user.0,
            user.1
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::MetadataExt as _;

    #[test]
    fn a_volume_whose_initialisation_failed_is_initialised_again() {
        let state_dir =
            std::env::temp_dir().join(format!("roddare-volume-init-{}", std::process::id()));
        let rootfs = state_dir.join("rootfs");
        std::fs::create_dir_all(rootfs.join("config")).unwrap();
        std::fs::write(rootfs.join("config/a"), "default a").unwrap();
        std::fs::write(rootfs.join("config/b"), "default b").unwrap();
        let owner = state_dir.metadata().unwrap();
        let user = (owner.uid(), owner.gid());
        let keeper = Keeper {
            machine: "m1".to_string(),
            state_dir: state_dir.clone(),
            lan_ipv4: None,
            ipv6: false,
        };
        let mount = Mount {
            volume: "data".to_string(),
            path: "/config".to_string(),
        };
        let volume = state_dir.join("volumes/data");
        let marker = state_dir.join("volumes-initialising/data");

        // What an interrupted attempt leaves: its marker and a part of the content.
        // A directory in the way of a file makes the next attempt fail as well.
        std::fs::create_dir_all(volume.join("b/in-the-way")).unwrap();
        std::fs::create_dir_all(marker.parent().unwrap()).unwrap();
        std::fs::write(&marker, "").unwrap();
        assert!(keeper.prepare_volume_mount(&mount, &rootfs, user).is_err());
        assert!(marker.exists());

        std::fs::remove_dir_all(volume.join("b")).unwrap();
        keeper.prepare_volume_mount(&mount, &rootfs, user).unwrap();
        assert_eq!(std::fs::read(volume.join("a")).unwrap(), b"default a");
        assert_eq!(std::fs::read(volume.join("b")).unwrap(), b"default b");
        assert!(!marker.exists());

        // From here on the data is the Volume's: mounting it again changes nothing.
        std::fs::write(volume.join("a"), "changed").unwrap();
        std::fs::remove_file(volume.join("b")).unwrap();
        keeper.prepare_volume_mount(&mount, &rootfs, user).unwrap();
        assert_eq!(std::fs::read(volume.join("a")).unwrap(), b"changed");
        assert!(!volume.join("b").exists());
        std::fs::remove_dir_all(&state_dir).unwrap();
    }
}
