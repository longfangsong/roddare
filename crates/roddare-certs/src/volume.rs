//! What the certificate Service keeps in its **Volume**: the certificates, and
//! the record of the **Secrets** it created and of the hosts the API was asked
//! for. The ACME account lives here too, but only `acme` reads and writes it.
//!
//! The record is what makes a restart harmless: the names in it are the ones
//! this Service may replace, and a host asked for before is renewed again
//! without being asked for.

use crate::certs::PemPair;
use crate::private_file::{make_private, write_private};
use anyhow::{Context, Result};
use sanitise_file_name::{Options, sanitise_with_options};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

const STATE_FILE: &str = "state.json";

/// The record kept beside the certificates.
#[derive(Debug, Default, Serialize, Deserialize)]
struct State {
    /// The Secrets this Service created, and so may replace.
    #[serde(default)]
    owned_secrets: BTreeSet<String>,
    /// When each host the API was asked for was last asked for, in seconds
    /// since the Unix epoch.
    #[serde(default)]
    requested_hosts: BTreeMap<String, u64>,
}

pub struct Volume {
    dir: PathBuf,
    state: Mutex<State>,
}

impl Volume {
    pub fn open(dir: PathBuf) -> Result<Self> {
        std::fs::create_dir_all(&dir)
            .with_context(|| format!("creating the Volume directory {}", dir.display()))?;
        let state = match std::fs::read_to_string(dir.join(STATE_FILE)) {
            Ok(text) => serde_json::from_str(&text)
                .with_context(|| format!("reading {}", dir.join(STATE_FILE).display()))?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => State::default(),
            Err(e) => {
                return Err(e)
                    .with_context(|| format!("reading {}", dir.join(STATE_FILE).display()));
            }
        };
        Ok(Volume {
            dir,
            state: Mutex::new(state),
        })
    }

    #[cfg(test)]
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Persist a freshly issued certificate, replacing the one before it.
    pub fn save_cert(&self, host: &str, pair: &PemPair) -> Result<()> {
        let (cert_path, key_path) = cert_file_paths(&self.dir, host);
        write_private(&cert_path, pair.cert.as_bytes())
            .with_context(|| format!("writing {}", cert_path.display()))?;
        write_private(&key_path, pair.key.as_bytes())
            .with_context(|| format!("writing {}", key_path.display()))
    }

    /// The stored certificate for `host`, whatever its age.
    pub fn load_cert(&self, host: &str) -> Option<PemPair> {
        let (cert_path, key_path) = cert_file_paths(&self.dir, host);
        let cert = std::fs::read_to_string(cert_path).ok()?;
        let key = std::fs::read_to_string(&key_path).ok()?;
        if let Err(e) = make_private(&key_path) {
            log!("other users may read {}: {e}", key_path.display());
        }
        Some(PemPair { cert, key })
    }

    /// The Secrets this Service created.
    pub fn owned_secrets(&self) -> BTreeSet<String> {
        self.state.lock().unwrap().owned_secrets.clone()
    }

    /// Take note that this Service created `name`, so that it may replace it
    /// from now on.
    pub fn add_owned_secret(&self, name: &str) -> Result<()> {
        let mut state = self.state.lock().unwrap();
        if !state.owned_secrets.insert(name.to_string()) {
            return Ok(());
        }
        self.save(&state)
    }

    /// Every host the API was asked for, with the time it was last asked for.
    pub fn requested_hosts(&self) -> BTreeMap<String, u64> {
        self.state.lock().unwrap().requested_hosts.clone()
    }

    /// Note that a caller asked the API for `host`'s certificate.
    pub fn record_request(&self, host: &str, at: u64) -> Result<()> {
        let mut state = self.state.lock().unwrap();
        let previous = state.requested_hosts.insert(host.to_string(), at);
        if previous.is_some_and(|previous| at.saturating_sub(previous) < RECORD_INTERVAL_SECS) {
            return Ok(());
        }
        self.save(&state)
    }

    fn save(&self, state: &State) -> Result<()> {
        let path = self.dir.join(STATE_FILE);
        let json = serde_json::to_string_pretty(state)?;
        write_private(&path, json.as_bytes()).with_context(|| format!("writing {}", path.display()))
    }
}

/// How much a repeat request may move the record before it is written again:
/// the API is asked often, and the record only needs to be right to the day.
const RECORD_INTERVAL_SECS: u64 = 3600;

fn cert_file_paths(dir: &Path, host: &str) -> (PathBuf, PathBuf) {
    // Keep a leading underscore: a wildcard `*.example.com` must not collide
    // with the plain `example.com` certificate.
    let options = Options {
        extension_cleverness: false,
        trim_more_punctuation: false,
        ..Options::DEFAULT
    };
    let safe = sanitise_with_options(host, &options);
    (
        dir.join(format!("{safe}.crt")),
        dir.join(format!("{safe}.key")),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const LOCALHOST: &str = include_str!("../tests/fixtures/localhost.crt");
    const LOCALHOST_KEY: &str = include_str!("../tests/fixtures/localhost.key");

    fn temp_volume(name: &str) -> Volume {
        let dir = std::env::temp_dir().join(format!("roddare-certs-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        Volume::open(dir).unwrap()
    }

    fn pair() -> PemPair {
        PemPair {
            cert: LOCALHOST.to_string(),
            key: LOCALHOST_KEY.to_string(),
        }
    }

    #[test]
    fn cert_file_paths_are_stable_for_wildcards() {
        let (cert, key) = cert_file_paths(Path::new("/certs"), "*.example.com");
        assert!(cert.ends_with("_.example.com.crt"));
        assert!(key.ends_with("_.example.com.key"));
        let (plain, _) = cert_file_paths(Path::new("/certs"), "example.com");
        assert!(plain.ends_with("example.com.crt"));
        assert_ne!(cert, plain);
    }

    #[test]
    fn a_stored_certificate_is_read_back_and_its_key_is_private() {
        use std::os::unix::fs::PermissionsExt as _;
        let volume = temp_volume("store");
        assert!(volume.load_cert("localhost").is_none());
        volume.save_cert("localhost", &pair()).unwrap();
        let loaded = volume.load_cert("localhost").unwrap();
        assert_eq!(loaded.cert, LOCALHOST);
        let (_, key) = cert_file_paths(volume.dir(), "localhost");
        assert_eq!(key.metadata().unwrap().permissions().mode() & 0o777, 0o600);
        std::fs::remove_dir_all(volume.dir()).unwrap();
    }

    #[test]
    fn the_secrets_it_created_outlive_a_restart() {
        let volume = temp_volume("owned");
        volume.add_owned_secret("hy-cert").unwrap();
        volume.add_owned_secret("hy-cert").unwrap();
        let dir = volume.dir().to_path_buf();
        let reopened = Volume::open(dir.clone()).unwrap();
        assert_eq!(
            reopened.owned_secrets(),
            BTreeSet::from(["hy-cert".to_string()])
        );
        assert!(reopened.requested_hosts().is_empty());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_host_the_api_was_asked_for_is_remembered_across_a_restart() {
        let volume = temp_volume("requested");
        volume.record_request("hy.example.com", 1_000).unwrap();
        let dir = volume.dir().to_path_buf();
        let reopened = Volume::open(dir.clone()).unwrap();
        assert_eq!(
            reopened.requested_hosts(),
            BTreeMap::from([("hy.example.com".to_string(), 1_000)])
        );
        std::fs::remove_dir_all(dir).unwrap();
    }
}
