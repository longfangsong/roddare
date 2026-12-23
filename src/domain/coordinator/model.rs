//! What the Desired state holds: a record of everything an operator declared and
//! every Machine that joined. Only the Coordinator knows these; a Keeper sees
//! the [`ServiceSpec`]s it is assigned.

use crate::domain::ServiceSpec;
use roddare_sdk::VolumeState;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;

/// What is kept of an Access key's secret: enough to recognise it, not to learn
/// it. Plain SHA-256 will do because the secret is 32 random bytes, which nobody
/// can guess; a password chosen by a person would need a slow hash.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct AccessKeyHash(String);

impl AccessKeyHash {
    pub fn of(secret: &str) -> AccessKeyHash {
        AccessKeyHash(hex::encode(Sha256::digest(secret.as_bytes())))
    }

    pub fn matches(&self, secret: &str) -> bool {
        *self == AccessKeyHash::of(secret)
    }
}

/// An Access key as stored in the Desired state. The secret itself is shown once
/// at creation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccessKeyRecord {
    pub name: String,
    pub hash: AccessKeyHash,
}

/// A named body of data on one Machine's local disk, existing independently of
/// whatever uses it.
///
/// A Service that mounts it is a **Pinned Service**: it only ever runs on this
/// Volume's Machine, and the data outlives the Service.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Volume {
    pub name: String,
    /// The Machine whose disk holds the data.
    pub machine: String,
    #[serde(default)]
    pub state: VolumeState,
}

/// A sensitive value managed apart from Service declarations and referenced by
/// name. The value is stored by the Coordinator so it can reach Keepers, but is
/// never returned by an API endpoint.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Secret {
    pub name: String,
    pub value: String,
}

/// Without the value, so that printing the Desired state cannot leak it.
impl std::fmt::Debug for Secret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Secret")
            .field("name", &self.name)
            .finish_non_exhaustive()
    }
}

/// A Service in the Desired state: its declaration plus where it is assigned.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Service {
    pub spec: ServiceSpec,
    /// The Machine this Service is assigned to; `None` while it waits to be placed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub machine: Option<String>,
}

/// A Machine in the Desired state.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MachineRecord {
    pub name: String,
    /// Detected labels (`os`, `arch`) plus operator-set ones.
    pub labels: BTreeMap<String, String>,
    /// The Machine's slice of the cluster subnet space: its Instances live on
    /// `10.<subnet_index>.0/24` (ADR 0006). Assigned by the Coordinator when
    /// the Machine joins and kept for its lifetime, so a rejoining Keeper gets
    /// the same addresses back. `None` only before the first join completes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subnet_index: Option<u8>,
}
