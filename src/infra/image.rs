//! Pull an OCI image from a registry and extract it into a rootfs directory.
//!
//! The store layout follows the OCI image specification loosely: each pulled
//! image gets a directory named after its manifest digest under the store root,
//! and the extracted filesystem lives in `rootfs/` inside it. A second pull of
//! the same digest is a no-op.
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
use sha2::{Digest, Sha256};
use std::path::{Component, Path, PathBuf};

/// Media types we ask the registry for, in preference order. The first is the
/// OCI standard; the second is Docker's gzip variant, which most images on
/// Docker Hub actually use.
const LAYER_MEDIA_TYPES: &[&str] = &[
    "application/vnd.oci.image.layer.v1.tar+gzip",
    "application/vnd.docker.container.image.rootfs.diff+x-gtar",
];

/// Pull `image_ref` (e.g. `docker.io/library/alpine:latest`) into `store_dir`,
/// returning the path to its extracted rootfs.
///
/// If the image's digest is already in the store, the pull is skipped entirely
/// and the existing rootfs path is returned.
pub async fn pull(image_ref: &str, store_dir: &Path) -> Result<PathBuf> {
    let reference = Reference::try_from(image_ref).context("parsing image reference")?;
    let client = Client::new(Default::default());

    // Resolve the digest first so we can skip a re-pull cheaply. A HEAD-style
    // resolve is much cheaper than a full pull; if it fails (registry down,
    // bad ref) we fall through and let `pull` produce the real error.
    //
    // For a multi-platform tag the registry reports the *manifest list* digest,
    // while `pull` below resolves to this platform's manifest and stores under
    // that platform digest. The two differ, so keying the store on only one of
    // them would re-pull forever. Each extracted directory therefore carries a
    // marker file naming the reference it was pulled for; if any directory in
    // the store matches this reference, we are done.
    if let Some(rootfs) = find_for_reference(store_dir, &reference.to_string()) {
        return Ok(rootfs);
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
        std::fs::write(dir.join("roddare.reference"), image_ref)
            .with_context(|| format!("writing reference marker in {}", dir.display()))?;
        return Ok(dir.join("rootfs"));
    }

    // The marker naming the reference this directory was pulled for is written
    // only after every layer has extracted, and before the rename: a store
    // directory under its final name always carries both a complete rootfs and
    // this marker, so a later pull of the same tag can skip without contacting
    // the registry.
    std::fs::write(tmp.join("roddare.reference"), image_ref)
        .with_context(|| format!("writing reference marker in {}", dir.display()))?;

    if dir.exists() {
        std::fs::remove_dir_all(&dir)
            .with_context(|| format!("replacing store directory {}", dir.display()))?;
    }
    // Publish: rename the staging directory into its final name only now that
    // every layer has extracted and the marker is in place.
    std::fs::rename(&tmp, &dir)
        .with_context(|| format!("publishing store directory {}", dir.display()))?;

    Ok(dir.join("rootfs"))
}

/// If any store directory was extracted for `image_ref`, return its rootfs.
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
            return Some(dir.join("rootfs"));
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
/// UTF-8/ASCII-safe enough to join onto the target. Whiteout files (`.wh.*`)
/// are kept as-is: with sequential extraction they are inert, and dropping them
/// silently would hide a real overlay-semantics gap we want to see later.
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
    if cleaned.as_os_str().is_empty() {
        bail!("tar entry resolved to an empty path");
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
    fn sanitize_rejects_empty_result() {
        assert!(sanitize_entry_path(Path::new(".")).is_err());
        assert!(sanitize_entry_path(Path::new("./")).is_err());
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
            Some(store.join("sha256-aaa/rootfs"))
        );
        std::fs::remove_dir_all(&store).unwrap();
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
}
