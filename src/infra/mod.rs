//! The infra layer: the mechanisms that make **Container Services** run on a
//! **Machine** without an external daemon (ADR 0005).
//!
//! Submodules:
//! - [`image`]: pull OCI images from a registry and extract them into a local
//!   rootfs directory.
//! - [`network`]: bridge, netns, veth, routes and NAT for Instances.
//! - [`machine_facts`]: the Machine's CPU architecture and LAN addresses.
//! - [`container`]: runc lifecycle.
//! - [`logs`]: per-Instance log capture and rotation.
//! - [`dns`]: the in-Machine responder for `*.roddare` names.
//! - [`private_file`]: files only their owner may read.
//! - [`access_key_file`]: the Access key file a local command line reads.
//! - [`random`]: tokens nobody can guess.
//!
//! This layer holds *mechanism*, not *policy*. It answers "how do I get this
//! image onto disk / how do I wire up a veth pair / how do I exec runc", never
//! "should this Service be restarted" — those decisions live in `domain/` and
//! are orchestrated by `application/`. The dependency direction is one-way:
//! `application` calls into `infra`; `infra` knows nothing about the cluster's
//! rules.
//!
//! Like the application layer, this talks to the outside world (a registry over
//! HTTPS, the filesystem, the network stack); unlike the domain layer, none of
//! its code encodes a business rule. Each mechanism has a single implementation,
//! so its callers use it directly, with no port/adapter traits; one can be
//! extracted when a second implementation appears.

pub mod access_key_file;
pub mod container;
pub mod dns;
pub mod image;
pub mod logs;
pub mod machine_facts;
pub mod network;
pub mod private_file;
pub mod random;
pub mod tls;
pub mod utils;
