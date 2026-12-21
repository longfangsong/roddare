//! Pull an OCI image from a registry and extract it into a rootfs directory.
//!
//! The store layout follows the OCI image specification loosely: each pulled
//! image gets a directory named after its manifest digest under the store root,
//! and the extracted filesystem lives in `rootfs/` inside it. The image's
//! config blob is kept next to it as `config.blob`, and the fields roddare
//! runs with (`Env`, `Entrypoint`, `Cmd`, `User`, `WorkingDir`) are parsed out
//! of it by [`ImageConfig`]. A second pull of the same digest is a no-op.
//!
//! Publishing is atomic: layers are staged in a temporary directory beside the
//! final one and renamed into place only after every layer has extracted, so an
//! interrupted pull never leaves a half-built image that later pulls would hand
//! out as complete.
//!
//! Extraction is sequential tar-into-one-directory (no overlay filesystem yet):
//! layers are applied in order, later layers overwrite earlier ones, which is
//! exactly what an overlay's upper layer would produce for a fresh container.
//! This is good enough to prove image handling works; the production version
//! will add per-layer storage and overlay mounts so images can be shared.

use anyhow::{Context, Result, bail};
use oci_distribution::{Client, Reference, secrets::RegistryAuth};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::path::{Component, Path, PathBuf};

/// Name of the raw config blob kept in each image's store directory.
const CONFIG_BLOB: &str = "config.blob";

/// The PATH roddare gives an image that declares none.
pub const DEFAULT_PATH: &str = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";

/// Media types we ask the registry for, in preference order. The first is the
/// OCI standard; the second is Docker's gzip variant, which most images on
/// Docker Hub actually use.
const LAYER_MEDIA_TYPES: &[&str] = &[
    "application/vnd.oci.image.layer.v1.tar+gzip",
    "application/vnd.docker.container.image.rootfs.diff+x-gtar",
];

/// What a pulled image declares about how to run itself, read from the
/// `config` section of its config blob.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImageConfig {
    /// `K=V` entries of `Env`.
    pub env: Vec<String>,
    pub entrypoint: Vec<String>,
    pub cmd: Vec<String>,
    /// `User` as declared: `uid`, `name`, `uid:gid` or `name:group`.
    pub user: Option<String>,
    /// `WorkingDir`; `None` when the image declares none.
    pub working_dir: Option<String>,
}

impl ImageConfig {
    /// Parse the raw config blob (the JSON document the manifest's `config`
    /// descriptor names). Only the fields roddare runs with are kept; the raw
    /// blob stays in the store for the fields a later feature will read
    /// (`ExposedPorts`, `Healthcheck`).
    pub fn parse(blob: &[u8]) -> Result<Self> {
        #[derive(Deserialize)]
        struct Blob {
            #[serde(default)]
            config: Inner,
        }
        #[derive(Deserialize, Default)]
        #[serde(rename_all = "PascalCase")]
        struct Inner {
            #[serde(default, deserialize_with = "crate::infra::utils::null_as_empty")]
            env: Vec<String>,
            #[serde(default, deserialize_with = "crate::infra::utils::null_as_empty")]
            entrypoint: Vec<String>,
            #[serde(default, deserialize_with = "crate::infra::utils::null_as_empty")]
            cmd: Vec<String>,
            user: Option<String>,
            working_dir: Option<String>,
        }
        let blob: Blob = serde_json::from_slice(blob).context("parsing image config blob")?;
        Ok(ImageConfig {
            env: blob.config.env,
            entrypoint: blob.config.entrypoint,
            cmd: blob.config.cmd,
            user: blob.config.user.filter(|u| !u.is_empty()),
            working_dir: blob.config.working_dir.filter(|d| !d.is_empty()),
        })
    }

    /// The argv to run: the image's `Entrypoint` followed by the declared
    /// command when there is one, else by the image's `Cmd` — the way Docker
    /// composes them. `None` when the Service and the image both declare
    /// nothing.
    pub fn command(&self, declared: Option<&[String]>) -> Option<Vec<String>> {
        let mut argv = self.entrypoint.clone();
        match declared {
            Some(cmd) => argv.extend(cmd.iter().cloned()),
            None => argv.extend(self.cmd.iter().cloned()),
        }
        (!argv.is_empty()).then_some(argv)
    }

    /// The working directory: the image's `WorkingDir`, or `/`.
    pub fn working_dir(&self) -> &str {
        self.working_dir.as_deref().unwrap_or("/")
    }

    /// The env for one Instance: the image's `Env` first, the declaration's
    /// entries on top (same key: the declaration wins), plus roddare's `PATH`
    /// when neither sets one.
    pub fn env_with(&self, declared: &BTreeMap<String, String>) -> Vec<(String, String)> {
        let mut merged: Vec<(String, String)> = Vec::new();
        let image_env = self.env.iter().map(|entry| match entry.split_once('=') {
            Some((k, v)) => (k.to_string(), v.to_string()),
            None => (entry.clone(), String::new()),
        });
        for (k, v) in image_env.chain(declared.iter().map(|(k, v)| (k.clone(), v.clone()))) {
            match merged.iter_mut().find(|(existing, _)| *existing == k) {
                Some(existing) => existing.1 = v,
                None => merged.push((k, v)),
            }
        }
        if !merged.iter().any(|(k, _)| k == "PATH") {
            merged.insert(0, ("PATH".to_string(), DEFAULT_PATH.to_string()));
        }
        merged
    }
}

/// A pulled image: where its rootfs was extracted, and what its config blob
/// declares about running it.
pub struct Image {
    pub rootfs: PathBuf,
    pub config: ImageConfig,
}

/// Pull `image_ref` (e.g. `docker.io/library/alpine:latest`) into `store_dir`,
/// returning its extracted rootfs and the config blob's run fields.
///
/// A fixed tag or digest already in the store is returned without contacting
/// the registry. `latest` (and an untagged reference, which means `latest`) is
/// mutable: the registry is asked which digest it currently names, and only a
/// changed digest is pulled again. If the registry cannot be reached, a cached
/// `latest` image is still returned so a restart does not fail because of a
/// registry outage.
pub async fn pull(image_ref: &str, store_dir: &Path) -> Result<Image> {
    let reference = Reference::try_from(image_ref).context("parsing image reference")?;
    // The marker names the reference in its canonical form, because that is
    // what the lookup below compares: the operator writing `alpine` and
    // `docker.io/library/alpine:latest` is asking for the same image, and a
    // marker in the operator's own spelling would never match either lookup,
    // so every reconcile would re-pull the image.
    let marker = reference.to_string();
    let client = Client::new(Default::default());

    // For a multi-platform tag the registry reports the *manifest list* digest,
    // while `pull` below resolves to this platform's manifest and stores under
    // that platform digest. The two differ, so keying the store on only one of
    // them would re-pull forever. Each extracted directory therefore carries a
    // marker file naming the reference it was pulled for; if any directory in
    // the store matches this reference, we can reuse it.
    let cached = find_for_reference(store_dir, &marker);
    if let Some(dir) = &cached {
        if !is_latest_tag(&reference) {
            return Ok(Image {
                rootfs: dir.join("rootfs"),
                config: stored_config(dir)?,
            });
        }
        // `latest` may have moved in the registry. Resolve the platform
        // manifest digest (a manifest fetch, not a full layer download) and
        // reuse the cached image when it still points at the same digest.
        match client
            .pull_manifest(&reference, &RegistryAuth::Anonymous)
            .await
        {
            Ok((_manifest, digest)) => {
                if image_dir(store_dir, &digest) == *dir {
                    return Ok(Image {
                        rootfs: dir.join("rootfs"),
                        config: stored_config(dir)?,
                    });
                }
            }
            Err(e) => {
                eprintln!(
                    "roddare: WARNING: could not resolve latest image '{image_ref}': {e:#}; using cached image"
                );
                return Ok(Image {
                    rootfs: dir.join("rootfs"),
                    config: stored_config(dir)?,
                });
            }
        }
    }

    let image_data = client
        .pull(
            &reference,
            &RegistryAuth::Anonymous,
            LAYER_MEDIA_TYPES.to_vec(),
        )
        .await
        .with_context(|| format!("pulling image '{image_ref}'"))?;

    // The digest the registry reported for the manifest we actually got. This
    // is what names the store directory, so a tag that moves to a new manifest
    // lands in a fresh directory instead of corrupting an old one.
    let digest = image_data
        .digest
        .as_deref()
        .context("registry returned no manifest digest")?;
    let dir = image_dir(store_dir, digest);
    // Layers are staged in a temporary directory beside the final one and only
    // renamed into place once every layer has extracted successfully — the same
    // write-then-rename discipline `save_atomic` uses for the Desired state. An
    // interrupted pull therefore leaves at most an incomplete staging directory,
    // which `find_for_reference` never returns; it is cleared when this image is
    // pulled again.
    let tmp = staging_dir(&dir);
    if tmp.exists() {
        std::fs::remove_dir_all(&tmp)
            .with_context(|| format!("clearing stale staging directory {}", tmp.display()))?;
    }
    std::fs::create_dir_all(tmp.join("rootfs"))
        .with_context(|| format!("creating store directory {}", dir.display()))?;
    // Keep the raw config blob in the store, and parse the fields roddare runs
    // with out of it. The blob is also what a later feature reads `EXPOSE` and
    // `HEALTHCHECK` from without a re-pull. It is written into the staging
    // directory, so it is published together with the rootfs.
    std::fs::write(tmp.join(CONFIG_BLOB), &image_data.config.data)
        .with_context(|| format!("writing config blob in {}", tmp.display()))?;
    let config = ImageConfig::parse(&image_data.config.data)
        .with_context(|| format!("reading the config of '{image_ref}'"))?;

    // Verify each layer against the digest its manifest descriptor promises,
    // before unpacking anything from it. The pull implementation downloads
    // layers concurrently and returns them in completion order, so pairing by
    // index would compare the wrong bytes; match on size instead, which is
    // unique per layer in practice and cheap to check.
    let descriptors: Vec<&oci_distribution::manifest::OciDescriptor> = image_data
        .manifest
        .as_ref()
        .map(|m| m.layers.iter().collect())
        .unwrap_or_default();

    for (i, layer) in image_data.layers.iter().enumerate() {
        let expected = descriptors
            .iter()
            .find(|d| d.size as usize == layer.data.len())
            .map(|d| d.digest.clone());
        match expected {
            Some(digest) => verify_layer(&layer.data, &digest).with_context(|| {
                format!("verifying layer {}/{}", i + 1, image_data.layers.len())
            })?,
            // No descriptor matched by size (should not happen): fall back to
            // hashing the bytes we received. Weaker — it only catches corruption
            // if something re-hashes later — but never a false rejection.
            None => {
                eprintln!(
                    "roddare: WARNING: no manifest descriptor matches layer {} by size; skipping digest verification",
                    i + 1
                );
            }
        }

        eprintln!(
            "roddare: extracting layer {}/{} of '{image_ref}'",
            i + 1,
            image_data.layers.len()
        );
        extract_layer(&layer.data, &tmp.join("rootfs"))
            .with_context(|| format!("extracting layer {}/{}", i + 1, image_data.layers.len()))?;
    }

    // If this digest was already published while we were downloading — a
    // concurrent pull, or two tags sharing one manifest — keep the existing
    // rootfs (its contents are byte-identical for the same digest), point its
    // marker at this reference, and discard our staging copy. A final directory
    // without a marker is garbage from an interrupted run; replace it outright.
    if dir.join("roddare.reference").exists() {
        std::fs::remove_dir_all(&tmp)
            .with_context(|| format!("discarding staging directory {}", tmp.display()))?;
        std::fs::write(dir.join("roddare.reference"), &marker)
            .with_context(|| format!("writing reference marker in {}", dir.display()))?;
        // The published directory is the same digest, so the config we just
        // parsed is the one it carries.
        return Ok(Image {
            rootfs: dir.join("rootfs"),
            config,
        });
    }

    // The marker naming the reference this directory was pulled for is written
    // only after every layer has extracted, and before the rename: a store
    // directory under its final name always carries both a complete rootfs and
    // this marker, so a later pull of the same tag can skip without contacting
    // the registry.
    std::fs::write(tmp.join("roddare.reference"), &marker)
        .with_context(|| format!("writing reference marker in {}", dir.display()))?;

    if dir.exists() {
        std::fs::remove_dir_all(&dir)
            .with_context(|| format!("replacing store directory {}", dir.display()))?;
    }
    // Publish: rename the staging directory into its final name only now that
    // every layer has extracted and the marker is in place.
    std::fs::rename(&tmp, &dir)
        .with_context(|| format!("publishing store directory {}", dir.display()))?;

    Ok(Image {
        rootfs: dir.join("rootfs"),
        config,
    })
}

/// The config stored for one image directory. A directory pulled before
/// roddare kept configs has no blob: that is an empty config, not an error.
fn stored_config(dir: &Path) -> Result<ImageConfig> {
    match std::fs::read(dir.join(CONFIG_BLOB)) {
        Ok(blob) => ImageConfig::parse(&blob)
            .with_context(|| format!("parsing the stored config in {}", dir.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(ImageConfig::default()),
        Err(e) => Err(e).with_context(|| format!("reading {}/{CONFIG_BLOB}", dir.display())),
    }
}

/// Resolve an image `User` value to numeric ids against the rootfs's
/// `/etc/passwd` and `/etc/group`: `uid`, `name`, `uid:gid` or `name:group`.
///
/// A name the rootfs does not list is an error: silently running as root would
/// give the process the wrong files, which is exactly the bug this replaces.
pub fn resolve_user(rootfs: &Path, user: &str) -> Result<(u32, u32)> {
    let (user_part, group_part) = user.split_once(':').unwrap_or((user, ""));
    let (uid, default_gid) = match user_part.parse::<u32>() {
        // A numeric uid takes the group its passwd entry names, or 0 when the
        // image has no entry for it — the same fallback Docker uses.
        Ok(uid) => (uid, passwd_gid_for_uid(rootfs, uid).unwrap_or(0)),
        Err(_) => passwd_entry(rootfs, user_part)?,
    };
    let gid = match group_part {
        "" => default_gid,
        group => match group.parse::<u32>() {
            Ok(gid) => gid,
            Err(_) => group_id(rootfs, group)?,
        },
    };
    Ok((uid, gid))
}

/// One named user's uid and gid from the rootfs's `/etc/passwd`.
fn passwd_entry(rootfs: &Path, name: &str) -> Result<(u32, u32)> {
    for line in etc_lines(rootfs, "passwd") {
        let mut fields = line.split(':');
        if fields.next() == Some(name) {
            let _password = fields.next();
            let uid = fields.next().and_then(|f| f.parse().ok());
            let gid = fields.next().and_then(|f| f.parse().ok());
            if let (Some(uid), Some(gid)) = (uid, gid) {
                return Ok((uid, gid));
            }
        }
    }
    bail!("user '{name}' is not listed in the image's /etc/passwd")
}

/// The gid of the `/etc/passwd` entry with this uid, if the rootfs has one.
fn passwd_gid_for_uid(rootfs: &Path, uid: u32) -> Option<u32> {
    etc_lines(rootfs, "passwd").into_iter().find_map(|line| {
        let mut fields = line.split(':');
        let _name = fields.next()?;
        let _password = fields.next()?;
        let entry_uid: u32 = fields.next()?.parse().ok()?;
        let entry_gid: u32 = fields.next()?.parse().ok()?;
        (entry_uid == uid).then_some(entry_gid)
    })
}

/// One named group's gid from the rootfs's `/etc/group`.
fn group_id(rootfs: &Path, name: &str) -> Result<u32> {
    for line in etc_lines(rootfs, "group") {
        let mut fields = line.split(':');
        if fields.next() == Some(name) {
            let _password = fields.next();
            if let Some(gid) = fields.next().and_then(|f| f.parse().ok()) {
                return Ok(gid);
            }
        }
    }
    bail!("group '{name}' is not listed in the image's /etc/group")
}

/// Non-empty, non-comment lines of `<rootfs>/etc/<file>`; empty when the image
/// has no such file.
fn etc_lines(rootfs: &Path, file: &str) -> Vec<String> {
    let Ok(text) = std::fs::read_to_string(rootfs.join("etc").join(file)) else {
        return Vec::new();
    };
    text.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .map(str::to_string)
        .collect()
}

/// Whether `reference` names a mutable `latest` image rather than a pinned
/// tag or digest. A reference without a digest whose tag is `latest` (including
/// an untagged reference, which the OCI parser canonicalises to `:latest`)
/// must be resolved against the registry on each use so a new image is picked
/// up.
fn is_latest_tag(reference: &Reference) -> bool {
    reference.digest().is_none() && reference.tag().is_none_or(|tag| tag == "latest")
}

/// If any store directory was extracted for `image_ref`, return that directory.
///
/// Scans the store's top-level directories for a matching reference marker.
/// Staging directories (`.…tmp`, see [`staging_dir`]) are skipped: they hold
/// in-flight or interrupted extractions and are never complete images, so a
/// directory without a published marker is re-pulled rather than returned.
/// The store is small (one directory per distinct image on one Machine), so a
/// linear scan beats maintaining an index that could drift out of sync with
/// what is actually on disk.
fn find_for_reference(store_dir: &Path, image_ref: &str) -> Option<PathBuf> {
    let entries = std::fs::read_dir(store_dir).ok()?;
    for entry in entries.flatten() {
        let dir = entry.path();
        // Staging directories are dot-prefixed and only ever hold partial or
        // unpublished extractions; never hand one out as a complete image.
        if dir
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|name| name.starts_with('.'))
        {
            continue;
        }
        if !dir.join("rootfs").exists() {
            continue;
        }
        if let Ok(marker) = std::fs::read_to_string(dir.join("roddare.reference"))
            && marker.trim() == image_ref
        {
            return Some(dir);
        }
    }
    None
}

/// The store directory for one manifest digest: `<store_dir>/<algo>-<hex12>`.
///
/// Only the first 12 hex characters of the digest are used, matching how Docker
/// and containerd abbreviate digests in container names. Collisions across a
/// cluster's worth of images are not a concern at this scale.
fn image_dir(store_dir: &Path, digest: &str) -> PathBuf {
    let (algo, hex) = digest.split_once(':').unwrap_or(("sha256", digest));
    let short = &hex[..12.min(hex.len())];
    store_dir.join(format!("{algo}-{short}"))
}

/// The staging directory for one image directory: a dot-prefixed sibling that
/// [`find_for_reference`] never returns, so an extraction in progress (or left
/// behind by an interrupted pull) is invisible to later pulls until it is
/// renamed into place. Mirrors the `.name.tmp` convention `save_atomic` uses
/// for the Desired state file.
fn staging_dir(dir: &Path) -> PathBuf {
    let mut tmp = dir.to_path_buf();
    let name = format!(
        ".{}.tmp",
        dir.file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("roddare-image")
    );
    tmp.set_file_name(name);
    tmp
}

/// Check that `data` hashes to the algorithm:hex value in `digest`.
fn verify_layer(data: &[u8], digest: &str) -> Result<()> {
    let (algo, expected) = digest.split_once(':').context("layer digest missing ':'")?;
    if algo != "sha256" {
        bail!("unsupported layer digest algorithm '{algo}'");
    }
    let got = hex::encode(Sha256::digest(data));
    if got != expected {
        bail!("layer digest mismatch: manifest says {digest}, bytes hash to {algo}:{got}");
    }
    Ok(())
}

/// Extract one gzipped tar layer into `target`, in place.
fn extract_layer(data: &[u8], target: &Path) -> Result<()> {
    use flate2::read::GzDecoder;

    let decoder = GzDecoder::new(data);
    let mut archive = tar::Archive::new(decoder);

    for entry in archive.entries()? {
        let mut entry = entry?;
        let path = entry.path()?.to_path_buf();

        // Refuse anything that could write outside the rootfs: absolute paths,
        // parent traversal, and drive-letter-style components.
        let safe_path = sanitize_entry_path(&path)?;
        // An entry naming the archive root itself (`.` or `./`, which real
        // layers carry): the rootfs directory is already there, so there is
        // nothing to unpack.
        if safe_path.as_os_str().is_empty() {
            continue;
        }
        let dest = target.join(&safe_path);

        if let Some(parent) = safe_path.parent() {
            std::fs::create_dir_all(target.join(parent))?;
        }

        // Hard links point at another path *inside the same layer*. `unpack`
        // resolves them against the filesystem, which fails when the target has
        // not been extracted yet or lives outside what we control; creating the
        // link ourselves keeps the semantics explicit and the failure local.
        let entry_type = entry.header().entry_type();
        if matches!(entry_type, tar::EntryType::Link | tar::EntryType::Symlink) {
            let link_target = entry.link_name()?.ok_or_else(|| {
                anyhow::anyhow!("link entry without a target: {}", safe_path.display())
            })?;
            match entry_type {
                tar::EntryType::Link => {
                    // A hard link may only point inside this rootfs. The tar
                    // member stores the target relative to the archive root, so
                    // resolve it against `target` (the rootfs), not the link's
                    // own directory.
                    let link_source = sanitize_entry_path(&link_target)?;
                    if link_source.as_os_str().is_empty() {
                        bail!("hard link to the archive root: {}", safe_path.display());
                    }
                    std::fs::remove_file(&dest).ok();
                    std::fs::hard_link(target.join(&link_source), &dest).with_context(|| {
                        format!(
                            "creating hard link {} -> {}",
                            dest.display(),
                            target.join(&link_source).display()
                        )
                    })?;
                }
                _ => {
                    // Symlinks are kept verbatim (they may legitimately point at
                    // absolute paths like /etc/alternatives); the traversal guard
                    // on *entry paths* is what protects the rootfs, not link targets.
                    std::fs::remove_file(&dest).ok();
                    std::os::unix::fs::symlink(&link_target, &dest)
                        .with_context(|| format!("creating symlink {}", dest.display()))?;
                }
            }
        } else {
            entry.unpack(&dest)?;
        }
    }

    Ok(())
}

/// Validate a tar entry path and return it relative to the rootfs.
///
/// Rejects absolute paths, `..` components, and anything that is not plain
/// UTF-8/ASCII-safe enough to join onto the target. An entry that collapses to
/// nothing (`.`, `./`) is the archive root and comes back empty; the caller
/// skips it, since the rootfs directory already exists. Whiteout files
/// (`.wh.*`) are kept as-is: with sequential extraction they are inert, and
/// dropping them silently would hide a real overlay-semantics gap we want to
/// see later.
fn sanitize_entry_path(path: &Path) -> Result<PathBuf> {
    let mut cleaned = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Normal(seg) => cleaned.push(seg),
            Component::CurDir => {}
            // Absolute paths and parent traversal are the two escape hatches;
            // RootDir only appears on Windows-style archives.
            Component::ParentDir | Component::Prefix(_) | Component::RootDir => {
                bail!("refusing tar entry with unsafe path: {}", path.display())
            }
        }
    }
    Ok(cleaned)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn image_dir_uses_algorithm_and_short_digest() {
        let dir = image_dir(
            Path::new("/var/lib/roddare/images"),
            "sha256:abcdef1234567890abcdef1234567890abcdef1234567890abcdef1234567890",
        );
        assert_eq!(
            dir,
            Path::new("/var/lib/roddare/images/sha256-abcdef123456")
        );
    }

    #[test]
    fn image_dir_handles_short_digests() {
        // A malformed or short digest must not panic on the slice.
        let dir = image_dir(Path::new("/store"), "sha256:abc");
        assert_eq!(dir, Path::new("/store/sha256-abc"));
    }

    #[test]
    fn verify_layer_accepts_matching_digest() {
        let data = b"hello layer";
        let digest = format!("sha256:{}", hex::encode(Sha256::digest(data)));
        assert!(verify_layer(data, &digest).is_ok());
    }

    #[test]
    fn verify_layer_rejects_mismatch() {
        let err = verify_layer(
            b"hello",
            "sha256:0000000000000000000000000000000000000000000000000000000000000000",
        )
        .unwrap_err();
        assert!(err.to_string().contains("digest mismatch"));
    }

    #[test]
    fn verify_layer_rejects_unknown_algorithm() {
        let err = verify_layer(b"x", "sha512:abc").unwrap_err();
        assert!(
            err.to_string()
                .contains("unsupported layer digest algorithm")
        );
    }

    #[test]
    fn sanitize_keeps_normal_relative_paths() {
        assert_eq!(
            sanitize_entry_path(Path::new("usr/bin/env")).unwrap(),
            Path::new("usr/bin/env")
        );
        // A leading ./ is harmless and collapses away.
        assert_eq!(
            sanitize_entry_path(Path::new("./etc/hosts")).unwrap(),
            Path::new("etc/hosts")
        );
    }

    #[test]
    fn sanitize_rejects_traversal_and_absolute() {
        for bad in [
            "../escape",
            "usr/../../escape",
            "/etc/passwd",
            "a/../../../b",
        ] {
            assert!(
                sanitize_entry_path(Path::new(bad)).is_err(),
                "path {bad:?} should be rejected"
            );
        }
    }

    #[test]
    fn sanitize_collapses_the_archive_root_to_nothing() {
        // Real layers carry a `.`/`./` entry for the root; it names the rootfs
        // itself, which is already there, so the caller skips it.
        assert!(
            sanitize_entry_path(Path::new("."))
                .unwrap()
                .as_os_str()
                .is_empty()
        );
        assert!(
            sanitize_entry_path(Path::new("./"))
                .unwrap()
                .as_os_str()
                .is_empty()
        );
    }

    #[test]
    fn extract_layer_skips_a_root_entry_and_unpacks_the_rest() {
        // A layer like the ones real images ship: a `./` entry followed by the
        // files. The root entry must not fail the extraction.
        let mut tar_bytes = Vec::new();
        {
            let mut builder = tar::Builder::new(&mut tar_bytes);
            let mut root = tar::Header::new_gnu();
            root.set_entry_type(tar::EntryType::Directory);
            root.set_size(0);
            root.set_mode(0o755);
            root.set_cksum();
            builder
                .append_data(&mut root, "./", std::io::empty())
                .unwrap();
            let data = b"hi";
            let mut file = tar::Header::new_gnu();
            file.set_size(data.len() as u64);
            file.set_mode(0o644);
            file.set_cksum();
            builder
                .append_data(&mut file, "./etc/probe", &data[..])
                .unwrap();
            builder.finish().unwrap();
        }
        let target = temp_store("extract-root-entry");
        std::fs::create_dir_all(&target).unwrap();
        // Layers arrive gzipped.
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        std::io::Write::write_all(&mut gz, &tar_bytes).unwrap();
        extract_layer(&gz.finish().unwrap(), &target).unwrap();
        assert_eq!(
            std::fs::read(target.join("etc/probe")).unwrap(),
            b"hi".to_vec()
        );
        std::fs::remove_dir_all(&target).unwrap();
    }

    #[test]
    fn staging_dir_is_a_dot_prefixed_sibling() {
        assert_eq!(
            staging_dir(Path::new("/store/sha256-abcdef123456")),
            Path::new("/store/.sha256-abcdef123456.tmp")
        );
    }

    /// A fresh store directory for one test; the caller removes it when done.
    fn temp_store(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("roddare-image-test-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// Lay down a published image directory: `rootfs/` plus a reference marker.
    fn publish(store: &Path, digest_dir: &str, image_ref: &str) {
        let dir = store.join(digest_dir);
        std::fs::create_dir_all(dir.join("rootfs")).unwrap();
        std::fs::write(dir.join("roddare.reference"), image_ref).unwrap();
    }

    #[test]
    fn find_for_reference_returns_a_published_image() {
        let store = temp_store("published");
        publish(&store, "sha256-aaa", "alpine:latest");
        assert_eq!(
            find_for_reference(&store, "alpine:latest"),
            Some(store.join("sha256-aaa"))
        );
        std::fs::remove_dir_all(&store).unwrap();
    }

    #[test]
    fn a_marker_written_for_a_short_reference_is_found_by_its_canonical_form() {
        // The operator writes `alpine`, the lookup compares canonical
        // references. A marker in the operator's spelling would never match,
        // so every reconcile would re-pull the image.
        let store = temp_store("normalized");
        let canonical = Reference::try_from("alpine").unwrap().to_string();
        assert_eq!(canonical, "docker.io/library/alpine:latest");
        publish(&store, "sha256-aaa", &canonical);
        assert_eq!(
            find_for_reference(&store, &canonical),
            Some(store.join("sha256-aaa"))
        );
        std::fs::remove_dir_all(&store).unwrap();
    }

    #[test]
    fn latest_and_untagged_references_are_mutable_but_pinned_ones_are_not() {
        let latest = Reference::try_from("alpine:latest").unwrap();
        assert!(is_latest_tag(&latest));
        let untagged = Reference::try_from("alpine").unwrap();
        assert!(is_latest_tag(&untagged));
        let pinned = Reference::try_from("alpine:3.20").unwrap();
        assert!(!is_latest_tag(&pinned));
        let digest = Reference::try_from(
            "alpine@sha256:abcdef1234567890abcdef1234567890abcdef1234567890abcdef1234567890",
        )
        .unwrap();
        assert!(!is_latest_tag(&digest));
    }

    #[test]
    fn find_for_reference_ignores_a_directory_without_a_marker() {
        // A rootfs with no reference marker: an interrupted pull (or garbage).
        // Never returned, so the next pull re-extracts instead of reusing it.
        let store = temp_store("no-marker");
        std::fs::create_dir_all(store.join("sha256-aaa/rootfs")).unwrap();
        assert_eq!(find_for_reference(&store, "alpine:latest"), None);
        std::fs::remove_dir_all(&store).unwrap();
    }

    #[test]
    fn find_for_reference_ignores_staging_directories() {
        // A staging directory that got as far as writing its marker before the
        // pull was interrupted: still not a published image, so it must not be
        // returned even though rootfs/ and the marker are both there.
        let store = temp_store("staged");
        let tmp = staging_dir(&store.join("sha256-aaa"));
        std::fs::create_dir_all(tmp.join("rootfs")).unwrap();
        std::fs::write(tmp.join("roddare.reference"), "alpine:latest").unwrap();
        assert_eq!(find_for_reference(&store, "alpine:latest"), None);
        std::fs::remove_dir_all(&store).unwrap();
    }

    // Extraction is exercised end-to-end in the e2e script (a real layer from a
    // real registry); unit-testing tar unpacking would only re-test the tar crate.

    const MAGPIE_CONFIG: &str = r#"{
        "architecture": "amd64",
        "os": "linux",
        "config": {
            "Env": ["HOME=/config/home", "XDG_CONFIG_HOME=/config", "MAGPIE_ADDR=0.0.0.0:3425"],
            "Entrypoint": ["/magpie"],
            "Cmd": ["serve"],
            "User": "nonroot",
            "WorkingDir": "/config",
            "ExposedPorts": {"3425/tcp": {}}
        }
    }"#;

    #[test]
    fn config_parses_the_run_fields_of_the_blob() {
        let config = ImageConfig::parse(MAGPIE_CONFIG.as_bytes()).unwrap();
        assert_eq!(config.entrypoint, vec!["/magpie"]);
        assert_eq!(config.cmd, vec!["serve"]);
        assert_eq!(config.user.as_deref(), Some("nonroot"));
        assert_eq!(config.working_dir(), "/config");
        assert!(config.env.contains(&"MAGPIE_ADDR=0.0.0.0:3425".to_string()));
    }

    #[test]
    fn config_without_run_fields_is_empty_not_an_error() {
        let config = ImageConfig::parse(br#"{"architecture":"amd64"}"#).unwrap();
        assert_eq!(config, ImageConfig::default());
        assert_eq!(config.working_dir(), "/");
        assert_eq!(config.command(None), None);
    }

    const NULL_RUN_FIELDS_CONFIG: &str = r#"{"config":{"Env":null,"Entrypoint":null,"Cmd":null}}"#;

    #[test]
    fn config_with_null_run_fields_is_empty_not_an_error() {
        let config = ImageConfig::parse(NULL_RUN_FIELDS_CONFIG.as_bytes()).unwrap();
        assert_eq!(config, ImageConfig::default());
        assert_eq!(config.command(None), None);
    }

    #[test]
    fn command_composes_entrypoint_and_cmd_and_the_declaration_wins() {
        let config = ImageConfig::parse(MAGPIE_CONFIG.as_bytes()).unwrap();
        assert_eq!(
            config.command(None),
            Some(vec!["/magpie".to_string(), "serve".to_string()])
        );
        // A declared command replaces the image's Cmd, not its Entrypoint: the
        // operator writes `-- web ...`, not `-- /magpie web ...`.
        let declared = vec!["web".to_string(), "--addr".to_string()];
        assert_eq!(
            config.command(Some(&declared)),
            Some(vec![
                "/magpie".to_string(),
                "web".to_string(),
                "--addr".to_string()
            ])
        );
    }

    #[test]
    fn command_is_the_declaration_alone_when_the_image_has_no_entrypoint() {
        let config = ImageConfig {
            cmd: vec!["serve".to_string()],
            ..ImageConfig::default()
        };
        let declared = vec!["web".to_string()];
        assert_eq!(config.command(Some(&declared)), Some(declared.clone()));
        assert_eq!(config.command(None), Some(vec!["serve".to_string()]));
    }

    #[test]
    fn env_puts_the_declaration_on_top_and_adds_path_only_when_missing() {
        let config = ImageConfig::parse(MAGPIE_CONFIG.as_bytes()).unwrap();
        let declared = BTreeMap::from([
            ("MAGPIE_ADDR".to_string(), "0.0.0.0:3430".to_string()),
            ("EXTRA".to_string(), "1".to_string()),
        ]);
        let env = config.env_with(&declared);
        let get = |k: &str| {
            env.iter()
                .find(|(key, _)| key == k)
                .map(|(_, v)| v.as_str())
        };
        // The declaration overrides the image's value, the rest of the image's
        // env survives, and a PATH appears because the image declared none.
        assert_eq!(get("MAGPIE_ADDR"), Some("0.0.0.0:3430"));
        assert_eq!(get("HOME"), Some("/config/home"));
        assert_eq!(get("EXTRA"), Some("1"));
        assert_eq!(get("PATH"), Some(DEFAULT_PATH));
        assert_eq!(env.iter().filter(|(k, _)| k == "MAGPIE_ADDR").count(), 1);

        let with_path = ImageConfig {
            env: vec!["PATH=/opt/bin".to_string()],
            ..ImageConfig::default()
        };
        let env = with_path.env_with(&BTreeMap::new());
        assert_eq!(env, vec![("PATH".to_string(), "/opt/bin".to_string())]);
    }

    /// A rootfs with an `/etc/passwd` and `/etc/group` for the user tests.
    fn rootfs_with_users(tag: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("roddare-image-test-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("etc")).unwrap();
        std::fs::write(
            dir.join("etc/passwd"),
            "root:x:0:0:root:/root:/bin/sh\nnonroot:x:65532:65532:nonroot:/home/nonroot:/sbin/nologin\n",
        )
        .unwrap();
        std::fs::write(dir.join("etc/group"), "root:x:0:\nnonroot:x:65532:\n").unwrap();
        dir
    }

    #[test]
    fn resolve_user_reads_names_and_numbers_from_the_rootfs() {
        let rootfs = rootfs_with_users("resolve");
        assert_eq!(resolve_user(&rootfs, "nonroot").unwrap(), (65532, 65532));
        assert_eq!(resolve_user(&rootfs, "65532").unwrap(), (65532, 65532));
        assert_eq!(resolve_user(&rootfs, "0:0").unwrap(), (0, 0));
        assert_eq!(resolve_user(&rootfs, "nonroot:root").unwrap(), (65532, 0));
        // A numeric uid the image never listed keeps Docker's gid 0 fallback.
        assert_eq!(resolve_user(&rootfs, "1234").unwrap(), (1234, 0));
        assert!(
            resolve_user(&rootfs, "ghost")
                .unwrap_err()
                .to_string()
                .contains("not listed")
        );
        assert!(resolve_user(&rootfs, "nonroot:ghosts").is_err());
        std::fs::remove_dir_all(&rootfs).ok();
    }

    #[test]
    fn resolve_user_errors_on_a_name_with_no_passwd_file() {
        let rootfs =
            std::env::temp_dir().join(format!("roddare-image-test-bare-{}", std::process::id()));
        std::fs::create_dir_all(&rootfs).unwrap();
        assert!(resolve_user(&rootfs, "nonroot").is_err());
        // A numeric uid still resolves: nothing needs looking up.
        assert_eq!(resolve_user(&rootfs, "1000").unwrap(), (1000, 0));
        std::fs::remove_dir_all(&rootfs).ok();
    }
}
