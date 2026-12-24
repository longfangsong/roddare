//! The Volumes on this Machine: a directory for each declared one, filled from the
//! image before its first mount, and deleted when the operator removes the Volume.
//! Their data outlives the Instances that mount them.

use crate::application::keeper::{Keeper, VolumeAssignment};
use crate::domain::Mount;
use crate::infra::{container, image};
use anyhow::{Context, Result, bail};
use std::path::Path;
use std::process::Command;

impl Keeper {
    /// Bring this Machine's Volume directories in line with what the Coordinator
    /// says, and record which removals are done so the next heartbeat confirms
    /// them.
    ///
    /// Only touched when that changed, so a steady cluster does no IO.
    pub(super) fn apply_volumes(&mut self, volumes: &VolumeAssignment) {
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

    /// Make one Volume ready to be mounted into a new Instance: its directory
    /// exists, and before its first mount it is initialised
    /// ([`initialise_volume`]).
    ///
    /// An empty directory has not been initialised. Neither has one whose marker
    /// is still there: an earlier attempt failed or was cut short, and what it
    /// left behind is not a Volume's data yet.
    pub(super) fn prepare_volume_mount(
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
        let keeper = Keeper::new(
            "m1".to_string(),
            state_dir.clone(),
            None,
            false,
            Default::default(),
            Default::default(),
        );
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
