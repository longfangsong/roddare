//! Pull an OCI image from a registry and extract it into a rootfs directory.
//!
//! The store layout follows the OCI image specification loosely: each pulled
//! image gets a directory named after its manifest digest under the store root,
//! and the extracted filesystem lives in `rootfs/` inside it. The image's
//! config blob is kept next to it as `config.blob`, and the fields roddare
//! runs with (`Env`, `Entrypoint`, `Cmd`, `User`, `WorkingDir`, `StopSignal`) are
//! parsed out of it by [`ImageConfig`]. A second pull of the same digest is a no-op.
//!
//! Publishing is atomic: layers are staged in a temporary directory beside the
//! final one and renamed into place only after every layer has extracted, so an
//! interrupted pull never leaves a half-built image that later pulls would hand
//! out as complete.
//!
//! Extraction is sequential tar-into-one-directory (no overlay filesystem yet):
//! layers are applied in order, later layers overwrite earlier ones and their
//! whiteouts delete from them, which is what an overlay's upper layer would
//! produce for a fresh container.
//! This is good enough to prove image handling works; the production version
//! will add per-layer storage and overlay mounts so images can be shared.

use anyhow::{Context, Result, bail};
use futures_util::{Stream, StreamExt as _, TryStreamExt as _, stream};
use oci_distribution::client::DEFAULT_MAX_CONCURRENT_DOWNLOAD;
use oci_distribution::manifest::OciImageManifest;
use oci_distribution::{Client, Reference, secrets::RegistryAuth};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::path::{Component, Path, PathBuf};
use std::time::Duration;

/// Name of the raw config blob kept in each image's store directory.
const CONFIG_BLOB: &str = "config.blob";

/// The PATH roddare gives an image that declares none.
pub const DEFAULT_PATH: &str = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";

/// How long a registry may stay silent before a pull is given up. There is no limit
/// on the whole pull: a large image on a slow line takes as long as it takes.
const REGISTRY_SILENCE_TIMEOUT: Duration = Duration::from_secs(30);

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
    /// `StopSignal`: how the program wants to be told to end, such as `SIGQUIT`.
    pub stop_signal: Option<String>,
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
            stop_signal: Option<String>,
        }
        let blob: Blob = serde_json::from_slice(blob).context("parsing image config blob")?;
        Ok(ImageConfig {
            env: blob.config.env,
            entrypoint: blob.config.entrypoint,
            cmd: blob.config.cmd,
            user: blob.config.user.filter(|u| !u.is_empty()),
            working_dir: blob.config.working_dir.filter(|d| !d.is_empty()),
            stop_signal: blob.config.stop_signal.filter(|s| !s.is_empty()),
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

impl Image {
    /// Which image this is: the name of its store directory, which comes from the
    /// digest. A tag such as `latest` may name another one later.
    pub fn id(&self) -> Result<&str> {
        self.rootfs
            .parent()
            .and_then(|dir| dir.file_name()?.to_str())
            .with_context(|| format!("no image directory in {}", self.rootfs.display()))
    }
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
        // reuse the cached image when it still points at the same digest. It has
        // to be the platform's: the manifest list has a digest of its own, which
        // never names a store directory.
        match answer(client.pull_image_manifest(&reference, &RegistryAuth::Anonymous)).await {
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

    let manifest = fetch_manifest(&client, &reference)
        .await
        .with_context(|| format!("pulling image '{image_ref}'"))?;

    // The digest the registry reported for the manifest we actually got. This
    // is what names the store directory, so a tag that moves to a new manifest
    // lands in a fresh directory instead of corrupting an old one.
    let dir = image_dir(store_dir, &manifest.digest);
    // Layers are staged in a temporary directory beside the final one and only
    // renamed into place once every layer has extracted successfully — the same
    // write-then-rename discipline `private_file` uses for the Desired state. An
    // interrupted pull therefore leaves at most an incomplete staging directory,
    // which `find_for_reference` never returns; it is cleared when this image is
    // pulled again.
    let tmp = staging_dir(&dir);
    if tmp.exists() {
        std::fs::remove_dir_all(&tmp)
            .with_context(|| format!("clearing stale staging directory {}", tmp.display()))?;
    }
    crate::infra::utils::create_private_dir(store_dir)?;
    std::fs::create_dir_all(tmp.join("rootfs"))
        .with_context(|| format!("creating store directory {}", dir.display()))?;
    let mut staging = StagingCleanup::new(tmp.clone());
    // Keep the raw config blob in the store, and parse the fields roddare runs
    // with out of it. The blob is also what a later feature reads `EXPOSE` and
    // `HEALTHCHECK` from without a re-pull. It is written into the staging
    // directory, so it is published together with the rootfs.
    std::fs::write(tmp.join(CONFIG_BLOB), &manifest.config)
        .with_context(|| format!("writing config blob in {}", tmp.display()))?;
    let config = ImageConfig::parse(manifest.config.as_bytes())
        .with_context(|| format!("reading the config of '{image_ref}'"))?;

    // Stream every layer to a file in the staging directory while hashing it,
    // so a large image does not have to fit in memory all at once.
    let layers_dir = tmp.join("layers");
    let downloaded = download_layers(&client, &reference, &manifest.manifest, &layers_dir)
        .await
        .with_context(|| format!("pulling image '{image_ref}'"))?;

    // Verify every layer before unpacking anything, in the order in which they
    // are unpacked: the rootfs is only right when a later layer overwrites an
    // earlier one.
    let digests: Vec<&str> = manifest
        .manifest
        .layers
        .iter()
        .map(|d| d.digest.as_str())
        .collect();
    let layers = layer_files_in_manifest_order(&digests, &downloaded)
        .with_context(|| format!("verifying the layers of '{image_ref}'"))?;

    for (i, layer) in layers.iter().enumerate() {
        eprintln!(
            "roddare: extracting layer {}/{} of '{image_ref}'",
            i + 1,
            layers.len()
        );
        extract_layer_file(layer, &tmp.join("rootfs"))
            .with_context(|| format!("extracting layer {}/{}", i + 1, layers.len()))?;
    }
    // The compressed layers are only needed while extracting; leaving them in
    // the staging directory would publish them with the image and waste disk.
    std::fs::remove_dir_all(&layers_dir)
        .with_context(|| format!("removing layer files in {}", layers_dir.display()))?;

    // If this digest was already published while we were downloading — a
    // concurrent pull, or two tags sharing one manifest — keep the existing
    // rootfs (its contents are byte-identical for the same digest), point its
    // marker at this reference, and discard our staging copy. A final directory
    // without a marker is garbage from an interrupted run; replace it outright.
    if dir.join("roddare.reference").exists() {
        std::fs::remove_dir_all(&tmp)
            .with_context(|| format!("discarding staging directory {}", tmp.display()))?;
        staging.disarm();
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
    staging.disarm();

    Ok(Image {
        rootfs: dir.join("rootfs"),
        config,
    })
}

/// An image's manifest and config as the registry sent them, not verified yet.
struct Manifest {
    manifest: OciImageManifest,
    /// The digest of this platform's manifest.
    digest: String,
    config: String,
}

/// One compressed layer streamed to a temporary file while it was received.
struct DownloadedLayer {
    /// The digest of the file's bytes, in `algo:hex` form.
    digest: String,
    path: PathBuf,
}

/// Fetch an image's manifest and config. The client's own `pull` does the same
/// but waits for ever on a registry that stops sending.
async fn fetch_manifest(client: &Client, reference: &Reference) -> Result<Manifest> {
    let (manifest, digest, config) =
        answer(client.pull_manifest_and_config(reference, &RegistryAuth::Anonymous)).await?;
    if manifest.layers.is_empty() {
        bail!("the image has no layers");
    }
    if let Some(layer) = manifest
        .layers
        .iter()
        .find(|layer| !LAYER_MEDIA_TYPES.contains(&layer.media_type.as_str()))
    {
        bail!("unsupported layer media type '{}'", layer.media_type);
    }
    Ok(Manifest {
        manifest,
        digest,
        config,
    })
}

/// Stream every layer of `manifest` to its own file under `layers_dir`,
/// hashing it on the way. The files are returned in the manifest's order; the
/// digest check happens when they are matched up with the manifest.
async fn download_layers(
    client: &Client,
    reference: &Reference,
    manifest: &OciImageManifest,
    layers_dir: &Path,
) -> Result<Vec<DownloadedLayer>> {
    std::fs::create_dir_all(layers_dir)
        .with_context(|| format!("creating layer directory {}", layers_dir.display()))?;
    stream::iter(manifest.layers.iter().enumerate())
        .map(|(index, layer)| async move {
            let blob = answer(client.pull_blob_stream(reference, layer)).await?;
            let path = layers_dir.join(format!("{index}.layer"));
            let digest = receive_to_file(blob, &path).await?;
            Ok::<_, anyhow::Error>(DownloadedLayer { digest, path })
        })
        .boxed()
        .buffered(DEFAULT_MAX_CONCURRENT_DOWNLOAD)
        .try_collect()
        .await
}

/// Read one blob to its end, for as long as the registry keeps sending.
#[cfg(test)]
async fn receive<B: AsRef<[u8]>>(blob: impl Stream<Item = std::io::Result<B>>) -> Result<Vec<u8>> {
    let mut blob = std::pin::pin!(blob);
    let mut data = Vec::new();
    while let Some(chunk) = answer(async { blob.next().await.transpose() }).await? {
        data.extend_from_slice(chunk.as_ref());
    }
    Ok(data)
}

/// Read one blob to its end into `path`, hashing as it goes, for as long as the
/// registry keeps sending. Returns the digest of the bytes written.
async fn receive_to_file<B: AsRef<[u8]>>(
    blob: impl Stream<Item = std::io::Result<B>>,
    path: &Path,
) -> Result<String> {
    use std::io::Write as _;

    let mut blob = std::pin::pin!(blob);
    let file = std::fs::File::create(path)
        .with_context(|| format!("creating layer file {}", path.display()))?;
    let mut file = std::io::BufWriter::new(file);
    let mut hasher = Sha256::new();
    while let Some(chunk) = answer(async { blob.next().await.transpose() }).await? {
        let chunk = chunk.as_ref();
        hasher.update(chunk);
        file.write_all(chunk)
            .with_context(|| format!("writing layer file {}", path.display()))?;
    }
    file.flush()
        .with_context(|| format!("writing layer file {}", path.display()))?;
    Ok(format!("sha256:{}", hex::encode(hasher.finalize())))
}

/// Wait for one thing the registry owes us, unless it has gone silent.
async fn answer<T, E>(owed: impl Future<Output = Result<T, E>>) -> Result<T>
where
    E: std::error::Error + Send + Sync + 'static,
{
    match tokio::time::timeout(REGISTRY_SILENCE_TIMEOUT, owed).await {
        Ok(answer) => Ok(answer?),
        Err(_) => bail!(
            "the registry sent nothing for {} seconds",
            REGISTRY_SILENCE_TIMEOUT.as_secs()
        ),
    }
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
    let Ok(text) = resolve_in_rootfs(rootfs, &Path::new("etc").join(file))
        .and_then(|path| Ok(std::fs::read_to_string(path)?))
    else {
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
///
/// Once `latest` has moved, the old image and the new one both name it. The marker
/// written last is the one that counts.
fn find_for_reference(store_dir: &Path, image_ref: &str) -> Option<PathBuf> {
    let entries = std::fs::read_dir(store_dir).ok()?;
    let mut newest = None;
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
        let marker = dir.join("roddare.reference");
        if std::fs::read_to_string(&marker).is_ok_and(|name| name.trim() == image_ref) {
            let written = marker.metadata().and_then(|m| m.modified()).ok();
            newest = newest.max(Some((written, dir)));
        }
    }
    newest.map(|(_, dir)| dir)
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
/// renamed into place. Mirrors the `.name.tmp` convention `private_file` uses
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

/// Remove a staging directory on failure, so an aborted pull does not leave
/// temporary layer files behind. Disarmed once the directory is published.
struct StagingCleanup {
    path: PathBuf,
    armed: bool,
}

impl StagingCleanup {
    fn new(path: PathBuf) -> Self {
        Self { path, armed: true }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for StagingCleanup {
    fn drop(&mut self) {
        if self.armed {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }
}

/// The received layers in the order the manifest lists them, each matched to its
/// descriptor by the hash of its bytes. A digest no received layer hashes to is
/// an error: that layer is corrupt or missing.
#[cfg(test)]
fn layers_in_manifest_order<'a>(digests: &[&str], layers: &[&'a [u8]]) -> Result<Vec<&'a [u8]>> {
    let by_digest: BTreeMap<String, &'a [u8]> = layers
        .iter()
        .map(|data| (hex::encode(Sha256::digest(data)), *data))
        .collect();
    digests
        .iter()
        .map(|digest| {
            let (algo, expected) = digest.split_once(':').context("layer digest missing ':'")?;
            if algo != "sha256" {
                bail!("unsupported layer digest algorithm '{algo}'");
            }
            by_digest
                .get(expected)
                .copied()
                .with_context(|| format!("no received layer matches the manifest digest {digest}"))
        })
        .collect()
}

/// The downloaded layer files in the order the manifest lists them, each
/// matched to its descriptor by the digest of its bytes. A digest no downloaded
/// layer hashes to is an error: that layer is corrupt or missing.
fn layer_files_in_manifest_order<'a>(
    digests: &[&str],
    layers: &'a [DownloadedLayer],
) -> Result<Vec<&'a Path>> {
    let by_digest: BTreeMap<&str, &Path> = layers
        .iter()
        .map(|layer| (layer.digest.as_str(), layer.path.as_path()))
        .collect();
    digests
        .iter()
        .map(|digest| {
            let (algo, _) = digest.split_once(':').context("layer digest missing ':'")?;
            if algo != "sha256" {
                bail!("unsupported layer digest algorithm '{algo}'");
            }
            by_digest
                .get(digest)
                .copied()
                .with_context(|| format!("no received layer matches the manifest digest {digest}"))
        })
        .collect()
}

/// What a layer entry's file name starts with when the entry deletes something
/// from the layers below instead of adding to them.
const WHITEOUT_PREFIX: &str = ".wh.";
/// The whiteout that empties its directory of everything the layers below put in.
const OPAQUE_WHITEOUT: &str = ".wh..wh..opq";

/// Apply one gzipped tar layer to `target`, in place.
///
/// Files keep their owner, their full mode and their capabilities: an image that
/// runs as its own user relies on owning its directories. Only root can hand a
/// file to someone else, so anyone else's pull leaves the files theirs.
#[cfg(test)]
fn extract_layer(data: &[u8], target: &Path) -> Result<()> {
    apply_whiteouts(data, target)?;
    unpack_layer(flate2::read::GzDecoder::new(data), target)
}

/// Apply one gzipped tar layer from a file to `target`, in place. The file is
/// read twice, once for whiteouts and once for entries, so the compressed layer
/// never has to sit in memory.
fn extract_layer_file(path: &Path, target: &Path) -> Result<()> {
    apply_whiteouts_from(open_layer_file(path)?, target)?;
    unpack_layer(open_layer_file(path)?, target)
}

fn open_layer_file(
    path: &Path,
) -> Result<flate2::read::GzDecoder<std::io::BufReader<std::fs::File>>> {
    let file = std::fs::File::open(path)
        .with_context(|| format!("opening layer file {}", path.display()))?;
    Ok(flate2::read::GzDecoder::new(std::io::BufReader::new(file)))
}

/// Unpack one decompressed tar layer into `target`, after its whiteouts have
/// already been applied.
fn unpack_layer<R: std::io::Read>(reader: R, target: &Path) -> Result<()> {
    // SAFETY: geteuid has no preconditions and cannot fail.
    let is_root = unsafe { libc::geteuid() } == 0;
    let mut archive = tar::Archive::new(reader);
    archive.set_preserve_permissions(true);
    archive.set_preserve_ownerships(is_root);

    for entry in archive.entries()? {
        let mut entry = entry?;
        let path = entry.path()?.to_path_buf();

        // Refuse absolute paths, parent traversal, and drive-letter-style
        // components.
        let safe_path = sanitize_entry_path(&path)?;
        // An entry naming the archive root itself (`.` or `./`, which real
        // layers carry): the rootfs directory is already there, so there is
        // nothing to unpack.
        if safe_path.as_os_str().is_empty() || whiteout_name(&safe_path).is_some() {
            continue;
        }
        let dest = entry_location(target, &safe_path)?;
        if let Some(parent) = dest.parent() {
            std::fs::create_dir_all(parent)?;
        }

        // Hard links point at another path *inside the same layer*. `unpack`
        // resolves them against the filesystem, which fails when the target has
        // not been extracted yet or lives outside what we control; creating the
        // link ourselves keeps the semantics explicit and the failure local.
        let entry_type = entry.header().entry_type();
        // An entry replaces whatever has its name, except that a directory is
        // merged into a directory. A symlink is replaced, not followed: unpacking
        // a directory over it would change the mode of whatever it names on the
        // host.
        if let Ok(existing) = std::fs::symlink_metadata(&dest)
            && !(existing.is_dir() && entry_type.is_dir())
        {
            remove_any(&dest)?;
        }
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
                    let link_source = entry_location(target, &link_source)?;
                    std::fs::hard_link(&link_source, &dest).with_context(|| {
                        format!(
                            "creating hard link {} -> {}",
                            dest.display(),
                            link_source.display()
                        )
                    })?;
                }
                _ => {
                    // Symlinks are kept verbatim (they may legitimately point at
                    // absolute paths like /etc/alternatives); `entry_location`
                    // resolves them inside the rootfs when a later entry goes
                    // through one.
                    std::os::unix::fs::symlink(&link_target, &dest)
                        .with_context(|| format!("creating symlink {}", dest.display()))?;
                    if is_root {
                        let (uid, gid) = (entry.header().uid()?, entry.header().gid()?);
                        std::os::unix::fs::lchown(
                            &dest,
                            Some(uid.try_into()?),
                            Some(gid.try_into()?),
                        )
                        .with_context(|| format!("changing the owner of {}", dest.display()))?;
                    }
                }
            }
        } else {
            let capability = if is_root {
                file_capability(&mut entry)?
            } else {
                None
            };
            entry.unpack(&dest)?;
            if let Some(capability) = capability {
                xattr::set(&dest, CAPABILITY_XATTR, &capability)
                    .with_context(|| format!("setting capabilities on {}", dest.display()))?;
            }
        }
    }

    Ok(())
}

/// The extended attribute that holds a file's capabilities. The only one taken
/// from a layer: others, such as overlayfs's own, would change how the host treats
/// the files.
const CAPABILITY_XATTR: &str = "security.capability";

/// The capabilities a layer entry gives its file, as the raw attribute value.
fn file_capability<R: std::io::Read>(entry: &mut tar::Entry<'_, R>) -> Result<Option<Vec<u8>>> {
    let Some(extensions) = entry.pax_extensions()? else {
        return Ok(None);
    };
    for extension in extensions {
        let extension = extension?;
        if extension.key_bytes().strip_prefix(b"SCHILY.xattr.") == Some(CAPABILITY_XATTR.as_bytes())
        {
            return Ok(Some(extension.value_bytes().to_vec()));
        }
    }
    Ok(None)
}

/// The file name of a whiteout entry, `None` for an entry that adds something.
fn whiteout_name(path: &Path) -> Option<&str> {
    path.file_name()?
        .to_str()
        .filter(|name| name.starts_with(WHITEOUT_PREFIX))
}

/// Delete from `target` everything the layer's whiteouts name.
#[cfg(test)]
fn apply_whiteouts(data: &[u8], target: &Path) -> Result<()> {
    apply_whiteouts_from(flate2::read::GzDecoder::new(data), target)
}

/// Delete from `target` everything the whiteouts in a tar stream name.
fn apply_whiteouts_from<R: std::io::Read>(reader: R, target: &Path) -> Result<()> {
    let mut archive = tar::Archive::new(reader);
    for entry in archive.entries()? {
        let path = sanitize_entry_path(&entry?.path()?)?;
        let Some(name) = whiteout_name(&path) else {
            continue;
        };
        if name == OPAQUE_WHITEOUT {
            let dir = resolve_in_rootfs(target, path.parent().unwrap_or(Path::new("")))?;
            // Nothing to hide when the layers below have no such directory.
            let Ok(children) = std::fs::read_dir(&dir) else {
                continue;
            };
            for child in children {
                remove_any(&child?.path())?;
            }
            continue;
        }
        let hidden = &name[WHITEOUT_PREFIX.len()..];
        // Any other `.wh..wh.` name is a builder's own bookkeeping.
        if hidden.starts_with(WHITEOUT_PREFIX) {
            continue;
        }
        // `.wh...` would name the parent directory, and so reach out of the rootfs.
        if matches!(hidden, "" | "." | "..") {
            bail!("refusing whiteout with unsafe name: {}", path.display());
        }
        let dest = entry_location(target, &path.with_file_name(hidden))?;
        if dest.symlink_metadata().is_ok() {
            remove_any(&dest)?;
        }
    }
    Ok(())
}

/// Remove a file, a symlink itself, or a directory with everything in it.
fn remove_any(path: &Path) -> Result<()> {
    let is_dir = path.symlink_metadata().is_ok_and(|m| m.is_dir());
    if is_dir {
        std::fs::remove_dir_all(path)
    } else {
        std::fs::remove_file(path)
    }
    .with_context(|| format!("removing {}", path.display()))
}

/// Where a sanitized, non-empty entry path lives on the host: its parent
/// resolved inside the rootfs, its last component kept as it is, because an
/// entry replaces a symlink of its own name rather than following it.
fn entry_location(rootfs: &Path, path: &Path) -> Result<PathBuf> {
    let name = path.file_name().context("entry path has no file name")?;
    let parent = path.parent().unwrap_or(Path::new(""));
    Ok(resolve_in_rootfs(rootfs, parent)?.join(name))
}

/// Resolve `path` the way a process whose root is `rootfs` would: an absolute
/// symlink target starts again at the rootfs and `..` stops there. Joining the
/// path and letting the host resolve it would follow an image's symlink out of
/// the rootfs, as root. Components that do not exist are kept as written.
///
/// Only for a rootfs nothing else is writing to: the answer is a path, so a
/// symlink swapped in afterwards would be followed.
pub fn resolve_in_rootfs(rootfs: &Path, path: &Path) -> Result<PathBuf> {
    /// The kernel's own limit on symlinks followed in one lookup.
    const MAX_SYMLINKS: usize = 40;

    let parts = |p: &Path| -> Vec<std::ffi::OsString> {
        p.components()
            .rev()
            .filter_map(|c| match c {
                Component::Normal(_) | Component::ParentDir => Some(c.as_os_str().to_owned()),
                _ => None,
            })
            .collect()
    };
    // Still to walk, next component last.
    let mut pending = parts(path);
    let mut inside = PathBuf::new();
    let mut followed = 0;
    while let Some(part) = pending.pop() {
        if part == ".." {
            inside.pop();
            continue;
        }
        let next = inside.join(&part);
        match std::fs::read_link(rootfs.join(&next)) {
            Ok(link) => {
                followed += 1;
                if followed > MAX_SYMLINKS {
                    bail!("too many symlinks resolving {}", path.display());
                }
                if link.is_absolute() {
                    inside = PathBuf::new();
                }
                pending.extend(parts(&link));
            }
            // Not a symlink, or not there.
            Err(_) => inside = next,
        }
    }
    Ok(rootfs.join(inside))
}

/// Validate a tar entry path and return it relative to the rootfs.
///
/// Rejects absolute paths, `..` components, and anything that is not plain
/// UTF-8/ASCII-safe enough to join onto the target. An entry that collapses to
/// nothing (`.`, `./`) is the archive root and comes back empty; the caller
/// skips it, since the rootfs directory already exists.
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

    #[tokio::test(start_paused = true)]
    async fn a_registry_that_never_answers_is_given_up() {
        // Connections are accepted by the kernel; nothing ever reads them.
        let silent = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let image = format!("{}/none:1", silent.local_addr().unwrap());
        let error = pull(&image, Path::new("/nonexistent")).await.err().unwrap();
        assert!(format!("{error:#}").contains("sent nothing"), "{error:#}");
    }

    #[tokio::test(start_paused = true)]
    async fn a_layer_may_take_long_but_not_stop() {
        let chunks = |last_delay| {
            stream::iter([REGISTRY_SILENCE_TIMEOUT / 2; 10])
                .chain(stream::iter([last_delay]))
                .then(|delay| async move {
                    tokio::time::sleep(delay).await;
                    Ok(b"x")
                })
        };
        let slow = receive(chunks(Duration::ZERO)).await.unwrap();
        assert_eq!(slow, b"xxxxxxxxxxx");
        assert!(receive(chunks(REGISTRY_SILENCE_TIMEOUT * 2)).await.is_err());
    }

    #[tokio::test]
    async fn a_layer_streams_to_a_file_with_its_digest() {
        let dir = temp_store("stream-layer");
        let path = dir.join("layer.blob");
        let chunks =
            stream::iter([b"abc".as_slice(), b"def".as_slice()].map(Ok::<_, std::io::Error>));
        let digest = receive_to_file(chunks, &path).await.unwrap();
        assert_eq!(digest, sha256(b"abcdef"));
        assert_eq!(std::fs::read(&path).unwrap(), b"abcdef");
        std::fs::remove_dir_all(&dir).unwrap();
    }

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
    fn an_unknown_layer_digest_algorithm_is_rejected() {
        let err = layers_in_manifest_order(&["sha512:abc"], &[b"x"]).unwrap_err();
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

    /// One gzipped tar layer made of `(path, kind, content)` entries; for a link
    /// the content is its target.
    fn layer(entries: &[(&str, tar::EntryType, &str)]) -> Vec<u8> {
        let gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        let mut builder = tar::Builder::new(gz);
        for (path, kind, content) in entries {
            let mut header = tar::Header::new_gnu();
            header.set_entry_type(*kind);
            header.set_mode(if kind.is_dir() { 0o755 } else { 0o644 });
            if kind.is_symlink() || kind.is_hard_link() {
                header.set_size(0);
                builder.append_link(&mut header, path, content).unwrap();
            } else {
                header.set_size(content.len() as u64);
                builder
                    .append_data(&mut header, path, content.as_bytes())
                    .unwrap();
            }
        }
        builder.into_inner().unwrap().finish().unwrap()
    }

    fn sha256(data: &[u8]) -> String {
        format!("sha256:{}", hex::encode(Sha256::digest(data)))
    }

    #[test]
    fn layers_follow_the_manifest_whatever_order_they_arrived_in() {
        // Same length on purpose: size cannot tell these layers apart.
        let (base, top) = (b"base".as_slice(), b"top!".as_slice());
        let digests = [sha256(base), sha256(top), sha256(base)];
        let digests: Vec<&str> = digests.iter().map(String::as_str).collect();
        assert_eq!(
            layers_in_manifest_order(&digests, &[top, base, base]).unwrap(),
            vec![base, top, base]
        );
    }

    #[test]
    fn a_layer_the_manifest_does_not_describe_fails_the_pull() {
        let digest = sha256(b"expected");
        let err = layers_in_manifest_order(&[&digest], &[b"tampered"]).unwrap_err();
        assert!(err.to_string().contains(&digest), "{err}");
    }

    #[test]
    fn extraction_never_leaves_the_rootfs_through_a_symlink() {
        use tar::EntryType::{Directory, Link, Regular, Symlink};
        let base = temp_store("extract-symlink");
        let (rootfs, host) = (base.join("rootfs"), base.join("host"));
        std::fs::create_dir_all(&rootfs).unwrap();
        std::fs::create_dir_all(&host).unwrap();
        std::fs::write(host.join("secret"), "host").unwrap();
        let host_path = host.to_str().unwrap();

        let links = layer(&[
            ("absolute", Symlink, host_path),
            ("relative", Symlink, "../host"),
            ("dir", Symlink, host_path),
        ]);
        extract_layer(&links, &rootfs).unwrap();
        let writes = layer(&[
            ("absolute/one", Regular, "image"),
            ("relative/two", Regular, "image"),
            // A directory entry replaces the symlink instead of following it.
            ("dir", Directory, ""),
            ("dir/three", Regular, "image"),
        ]);
        extract_layer(&writes, &rootfs).unwrap();
        // A hard link source is resolved inside the rootfs too, where there is
        // no such file.
        let link = layer(&[("stolen", Link, "absolute/secret")]);
        assert!(extract_layer(&link, &rootfs).is_err());

        let names: Vec<_> = std::fs::read_dir(&host)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(names, ["secret"]);
        // The writes landed where the container sees them.
        let inside = rootfs.join(host_path.trim_start_matches('/')).join("one");
        assert_eq!(std::fs::read(inside).unwrap(), b"image");
        assert_eq!(std::fs::read(rootfs.join("host/two")).unwrap(), b"image");
        assert_eq!(std::fs::read(rootfs.join("dir/three")).unwrap(), b"image");
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn whiteouts_delete_from_the_layers_below_and_nothing_else() {
        use tar::EntryType::{Directory, Regular, Symlink};
        let base = temp_store("whiteout");
        let (rootfs, host) = (base.join("rootfs"), base.join("host"));
        std::fs::create_dir_all(&rootfs).unwrap();
        std::fs::create_dir_all(&host).unwrap();
        std::fs::write(host.join("file"), "host").unwrap();
        let below = layer(&[
            ("etc/", Directory, ""),
            ("etc/old", Regular, "x"),
            ("etc/kept", Regular, "x"),
            ("cache/", Directory, ""),
            ("cache/lower", Regular, "x"),
            ("dir/", Directory, ""),
            ("dir/inner", Regular, "x"),
            ("out", Symlink, host.to_str().unwrap()),
        ]);
        extract_layer(&below, &rootfs).unwrap();
        let above = layer(&[
            // Entries that come before the whiteout of their directory stay.
            ("cache/upper", Regular, "x"),
            ("cache/.wh..wh..opq", Regular, ""),
            ("etc/.wh.old", Regular, ""),
            ("etc/.wh.never-there", Regular, ""),
            (".wh.dir", Regular, ""),
            ("dir", Regular, "now a file"),
            (".wh..wh.plnk", Regular, ""),
            (".wh.out", Regular, ""),
        ]);
        extract_layer(&above, &rootfs).unwrap();

        let list = |dir: &str| {
            let mut names: Vec<String> = std::fs::read_dir(rootfs.join(dir))
                .unwrap()
                .map(|e| e.unwrap().file_name().into_string().unwrap())
                .collect();
            names.sort();
            names
        };
        assert_eq!(list(""), ["cache", "dir", "etc"]);
        assert_eq!(list("etc"), ["kept"]);
        assert_eq!(list("cache"), ["upper"]);
        assert!(rootfs.join("dir").is_file());
        // Removing the symlink left what it named alone.
        assert!(host.join("file").exists());
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn a_whiteout_cannot_name_its_parent_directory() {
        let base = temp_store("whiteout-escape");
        let rootfs = base.join("rootfs");
        std::fs::create_dir_all(&rootfs).unwrap();
        for name in [".wh...", ".wh..", ".wh."] {
            let bad = layer(&[(name, tar::EntryType::Regular, "")]);
            assert!(extract_layer(&bad, &rootfs).is_err(), "{name}");
        }
        assert!(rootfs.exists());
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn extract_layer_file_unpacks_a_gzipped_layer() {
        let base = temp_store("extract-file");
        let rootfs = base.join("rootfs");
        std::fs::create_dir_all(&rootfs).unwrap();
        let gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        let mut builder = tar::Builder::new(gz);
        let mut header = tar::Header::new_gnu();
        header.set_size(2);
        header.set_mode(0o644);
        header.set_uid(0);
        header.set_gid(0);
        builder
            .append_data(&mut header, "etc/probe", b"hi".as_slice())
            .unwrap();
        let data = builder.into_inner().unwrap().finish().unwrap();
        let path = base.join("layer.blob");
        std::fs::write(&path, data).unwrap();
        extract_layer_file(&path, &rootfs).unwrap();
        assert_eq!(std::fs::read(rootfs.join("etc/probe")).unwrap(), b"hi");
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn a_file_keeps_its_setuid_bit() {
        use std::os::unix::fs::PermissionsExt as _;
        let rootfs = temp_store("setuid");
        let gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        let mut builder = tar::Builder::new(gz);
        let mut header = tar::Header::new_gnu();
        header.set_mode(0o4755);
        header.set_size(1);
        builder
            .append_data(&mut header, "su", b"x".as_slice())
            .unwrap();
        let data = builder.into_inner().unwrap().finish().unwrap();
        extract_layer(&data, &rootfs).unwrap();
        let mode = rootfs.join("su").metadata().unwrap().permissions().mode();
        assert_eq!(mode & 0o7777, 0o4755);
        std::fs::remove_dir_all(&rootfs).unwrap();
    }

    #[test]
    fn a_symlink_loop_is_an_error() {
        let rootfs = temp_store("symlink-loop");
        std::os::unix::fs::symlink("b", rootfs.join("a")).unwrap();
        std::os::unix::fs::symlink("a", rootfs.join("b")).unwrap();
        assert!(resolve_in_rootfs(&rootfs, Path::new("a/file")).is_err());
        std::fs::remove_dir_all(&rootfs).unwrap();
    }

    #[test]
    fn staging_dir_is_a_dot_prefixed_sibling() {
        assert_eq!(
            staging_dir(Path::new("/store/sha256-abcdef123456")),
            Path::new("/store/.sha256-abcdef123456.tmp")
        );
    }

    #[test]
    fn an_unpublished_staging_directory_is_removed_on_drop() {
        let dir = temp_store("cleanup");
        let path = dir.join("staging");
        std::fs::create_dir_all(&path).unwrap();
        drop(StagingCleanup::new(path.clone()));
        assert!(!path.exists());
        std::fs::remove_dir_all(&dir).unwrap();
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
    fn find_for_reference_prefers_the_image_a_moved_tag_named_last() {
        let store = std::env::temp_dir().join(format!("roddare-moved-tag-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&store);
        let now = std::time::SystemTime::now();
        for (name, age) in [("sha256-a", 20), ("sha256-b", 10), ("sha256-c", 30)] {
            let dir = store.join(name);
            std::fs::create_dir_all(dir.join("rootfs")).unwrap();
            std::fs::write(dir.join("roddare.reference"), "alpine:latest").unwrap();
            std::fs::File::options()
                .write(true)
                .open(dir.join("roddare.reference"))
                .unwrap()
                .set_modified(now - Duration::from_secs(age))
                .unwrap();
        }
        assert_eq!(
            find_for_reference(&store, "alpine:latest"),
            Some(store.join("sha256-b"))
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

    #[test]
    fn a_stop_signal_is_read_and_an_empty_one_is_none() {
        let signal = |blob: &str| ImageConfig::parse(blob.as_bytes()).unwrap().stop_signal;
        assert_eq!(
            signal(r#"{"config":{"StopSignal":"SIGQUIT"}}"#).as_deref(),
            Some("SIGQUIT")
        );
        assert_eq!(signal(r#"{"config":{"StopSignal":""}}"#), None);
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
