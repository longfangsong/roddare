//! What an operator declares: Services, Volumes, and the declaration files that
//! hold them (PRD 0007).

use serde::de::value::MapAccessDeserializer;
use serde::de::{Error, IgnoredAny, MapAccess, Visitor};
use serde::ser::SerializeMap;
use serde::{Deserialize, Deserializer, Serialize};
use std::collections::BTreeMap;
use std::fmt;

/// A label equality a Machine must satisfy to run a Service.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LabelConstraint {
    pub key: String,
    pub value: String,
}

/// The transport a Machine port carries. TCP unless the operator says UDP.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PortProtocol {
    #[default]
    Tcp,
    Udp,
}

impl PortProtocol {
    pub fn as_str(&self) -> &'static str {
        match self {
            PortProtocol::Tcp => "tcp",
            PortProtocol::Udp => "udp",
        }
    }
}

/// Which of the Machine's addresses a Machine port answers on.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PortBind {
    /// Every address of the Machine: its LAN address and its loopback.
    #[default]
    Any,
    /// The Machine's loopback address only: only the Machine itself reaches it.
    Loopback,
}

/// A port on the Machine that runs the Service, forwarded to its Instance.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MachinePort {
    /// The Service's port, and the number the Machine answers on. Never 0.
    pub port: u16,
    #[serde(default)]
    pub protocol: PortProtocol,
    #[serde(default)]
    pub bind: PortBind,
}

impl MachinePort {
    /// How the operator writes it: `3425`, `3425/udp`, `127.0.0.1:3430`.
    pub fn label(&self) -> String {
        let mut out = String::new();
        if self.bind == PortBind::Loopback {
            out.push_str("127.0.0.1:");
        }
        out.push_str(&self.port.to_string());
        if self.protocol == PortProtocol::Udp {
            out.push_str("/udp");
        }
        out
    }
}

impl std::fmt::Display for MachinePort {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.label())
    }
}

/// A Volume mounted into a Container Service, at a path inside its Instance.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Mount {
    /// The Volume's name. It must already be declared.
    pub volume: String,
    /// Where it appears inside the Instance: an absolute path.
    pub path: String,
}

impl Mount {
    /// How the operator writes it: `data:/config`.
    pub fn label(&self) -> String {
        format!("{}:{}", self.volume, self.path)
    }
}

/// Where a Declared File's content comes from (PRD 0006): written inline, a
/// reference to a Secret, or the same reference resolved to its value on the
/// copy sent to the Keeper.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum FileContent {
    /// Written verbatim in the declaration.
    Inline(String),
    /// The Secret whose value is the content; kept in Desired state, API and export.
    Secret(SecretRef),
    /// The same reference with its value filled in, on the copy sent to the Keeper.
    Resolved { secret: SecretRef, content: String },
}

/// A body of content declared in a Service and mounted read-only at a path in
/// its Instance (PRD 0006). Its content is either written inline or comes from a
/// Secret; it travels with the Desired state. In declarations and exports the
/// source is written flat (`content` or `secret`); the resolved copy sent to a
/// Keeper carries `Resolved` under `content`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeclaredFile {
    /// Where it appears inside the Instance: an absolute path.
    pub path: String,
    pub content: FileContent,
}

/// The value of a `content` field: either the declaration's inline text or the
/// nested resolved copy sent to a Keeper.
enum ContentField {
    Inline(String),
    Resolved { secret: SecretRef, content: String },
}

impl<'de> Deserialize<'de> for ContentField {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct ContentVisitor;

        impl<'de> Visitor<'de> for ContentVisitor {
            type Value = ContentField;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a string or a resolved Secret reference")
            }

            fn visit_str<E: Error>(self, value: &str) -> Result<ContentField, E> {
                Ok(ContentField::Inline(value.to_string()))
            }

            fn visit_string<E: Error>(self, value: String) -> Result<ContentField, E> {
                Ok(ContentField::Inline(value))
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<ContentField, A::Error> {
                let mut secret: Option<SecretRef> = None;
                let mut content: Option<String> = None;
                while let Some(key) = map.next_key::<String>()? {
                    match key.as_str() {
                        "secret" => {
                            if secret.is_some() {
                                return Err(A::Error::duplicate_field("secret"));
                            }
                            secret = Some(map.next_value()?);
                        }
                        "content" => {
                            if content.is_some() {
                                return Err(A::Error::duplicate_field("content"));
                            }
                            content = Some(map.next_value()?);
                        }
                        _ => {
                            let _: IgnoredAny = map.next_value()?;
                        }
                    }
                }
                let secret = secret.ok_or_else(|| A::Error::missing_field("secret"))?;
                let content = content.ok_or_else(|| A::Error::missing_field("content"))?;
                Ok(ContentField::Resolved { secret, content })
            }
        }

        deserializer.deserialize_any(ContentVisitor)
    }
}

impl Serialize for DeclaredFile {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match &self.content {
            FileContent::Inline(_) | FileContent::Resolved { .. } => {
                let mut map = serializer.serialize_map(Some(2))?;
                map.serialize_entry("path", &self.path)?;
                map.serialize_entry("content", &self.content)?;
                map.end()
            }
            FileContent::Secret(reference) => {
                let mut map = serializer.serialize_map(Some(2))?;
                map.serialize_entry("path", &self.path)?;
                map.serialize_entry("secret", &reference.secret)?;
                map.end()
            }
        }
    }
}

impl<'de> Deserialize<'de> for DeclaredFile {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct FileVisitor;

        impl<'de> Visitor<'de> for FileVisitor {
            type Value = DeclaredFile;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a Declared File with a path and either content or secret")
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<DeclaredFile, A::Error> {
                let mut path: Option<String> = None;
                let mut content: Option<ContentField> = None;
                let mut secret: Option<String> = None;
                let mut unknown = Vec::new();
                while let Some(key) = map.next_key::<String>()? {
                    match key.as_str() {
                        "path" => {
                            if path.is_some() {
                                return Err(A::Error::duplicate_field("path"));
                            }
                            path = Some(map.next_value()?);
                        }
                        "content" => {
                            if content.is_some() {
                                return Err(A::Error::duplicate_field("content"));
                            }
                            content = Some(map.next_value()?);
                        }
                        "secret" => {
                            if secret.is_some() {
                                return Err(A::Error::duplicate_field("secret"));
                            }
                            secret = Some(map.next_value()?);
                        }
                        _ => {
                            unknown.push(key);
                            let _: IgnoredAny = map.next_value()?;
                        }
                    }
                }
                let path = path.ok_or_else(|| A::Error::missing_field("path"))?;
                let content = match (content, secret) {
                    (Some(ContentField::Inline(text)), None) => FileContent::Inline(text),
                    (Some(ContentField::Resolved { secret, content }), None) => {
                        FileContent::Resolved { secret, content }
                    }
                    (None, Some(secret)) => FileContent::Secret(SecretRef { secret }),
                    (Some(_), Some(_)) => {
                        return Err(A::Error::custom(
                            "Declared File must have either content or secret, not both",
                        ));
                    }
                    (None, None) => {
                        let unknown = if unknown.is_empty() {
                            String::new()
                        } else {
                            format!("; unknown fields: {}", unknown.join(", "))
                        };
                        return Err(A::Error::custom(format!(
                            "Declared File must have either content or secret{unknown}"
                        )));
                    }
                };
                Ok(DeclaredFile { path, content })
            }
        }

        deserializer.deserialize_map(FileVisitor)
    }
}

impl DeclaredFile {
    /// How the operator writes it: `/etc/app/config.yaml`, or
    /// `/certs/hy.pem (secret:hy-cert)` for a file from a Secret.
    pub fn label(&self) -> String {
        match &self.content {
            FileContent::Inline(_) => self.path.clone(),
            FileContent::Secret(reference)
            | FileContent::Resolved {
                secret: reference, ..
            } => {
                format!("{} (secret:{})", self.path, reference.secret)
            }
        }
    }
}

/// A reference to a **Secret** by name. Used in a Service declaration where a
/// value would otherwise be written inline, e.g. `env: { KEY: { secret: "key" } }`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SecretRef {
    pub secret: String,
}

/// An environment value in a Service declaration: either a literal value or a
/// reference to a **Secret** resolved by the Coordinator at heartbeat time.
/// Serialises as a plain string for a literal and as `{ "secret": "name" }`
/// for a reference, so existing declarations stay unchanged.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(untagged)]
pub enum EnvValue {
    Literal(String),
    Secret(SecretRef),
}

/// Not derived: an untagged enum reads the value into a buffer first, which hides
/// a misspelt field from [`parse_declarations`] and says nothing useful about a
/// value that is neither.
impl<'de> Deserialize<'de> for EnvValue {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct EnvValueVisitor;

        impl<'de> Visitor<'de> for EnvValueVisitor {
            type Value = EnvValue;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a string or a reference such as { secret: name }")
            }

            fn visit_str<E: Error>(self, value: &str) -> Result<EnvValue, E> {
                Ok(EnvValue::Literal(value.to_string()))
            }

            fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<EnvValue, A::Error> {
                SecretRef::deserialize(MapAccessDeserializer::new(map)).map(EnvValue::Secret)
            }
        }

        deserializer.deserialize_any(EnvValueVisitor)
    }
}

impl EnvValue {
    /// How the operator writes it in a readable listing. A Secret is shown by
    /// name, never by value.
    pub fn label(&self) -> String {
        match self {
            EnvValue::Literal(value) => value.clone(),
            EnvValue::Secret(reference) => format!("secret:{}", reference.secret),
        }
    }

    /// The literal value, if this is not a Secret reference.
    pub fn as_literal(&self) -> Option<&str> {
        match self {
            EnvValue::Literal(value) => Some(value),
            EnvValue::Secret(_) => None,
        }
    }
}

impl From<String> for EnvValue {
    fn from(value: String) -> Self {
        EnvValue::Literal(value)
    }
}

impl From<&str> for EnvValue {
    fn from(value: &str) -> Self {
        EnvValue::Literal(value.to_string())
    }
}

/// Canonical OCI capability name: uppercase and prefixed with `CAP_`. Accepts
/// names such as `SYS_ADMIN`, `CAP_NET_ADMIN` or lowercase variants. Returns
/// `None` when the name contains characters a capability name cannot have.
pub fn canonical_capability(name: &str) -> Option<String> {
    if name.is_empty() {
        return None;
    }
    let upper = name.to_ascii_uppercase();
    let bare = upper.strip_prefix("CAP_").unwrap_or(&upper);
    if bare.is_empty() || !bare.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
        return None;
    }
    Some(format!("CAP_{bare}"))
}

/// Canonical OCI rlimit name for a Linux resource limit such as `memlock` or
/// `nofile`. Accepts the common short name (in any case) and the `RLIMIT_`
/// form, and returns the `RLIMIT_*` name OCI expects. Returns `None` for a name
/// that is not one of Linux's resource limits.
pub fn canonical_rlimit(name: &str) -> Option<String> {
    let upper = name.to_ascii_uppercase();
    let bare = upper.strip_prefix("RLIMIT_").unwrap_or(&upper);
    let canonical = match bare {
        "AS" => "RLIMIT_AS",
        "CORE" => "RLIMIT_CORE",
        "CPU" => "RLIMIT_CPU",
        "DATA" => "RLIMIT_DATA",
        "FSIZE" => "RLIMIT_FSIZE",
        "LOCKS" => "RLIMIT_LOCKS",
        "MEMLOCK" => "RLIMIT_MEMLOCK",
        "MSGQUEUE" => "RLIMIT_MSGQUEUE",
        "NICE" => "RLIMIT_NICE",
        "NOFILE" | "OFILE" => "RLIMIT_NOFILE",
        "NPROC" => "RLIMIT_NPROC",
        "RSS" => "RLIMIT_RSS",
        "RTPRIO" => "RLIMIT_RTPRIO",
        "RTTIME" => "RLIMIT_RTTIME",
        "SIGPENDING" => "RLIMIT_SIGPENDING",
        "STACK" => "RLIMIT_STACK",
        _ => return None,
    };
    Some(canonical.to_string())
}

/// Parse a size such as `2g`, `512m` or a plain number of bytes into bytes.
/// Binary multiples are used (`1k` is 1024 bytes). Returns `None` for an
/// invalid or zero size, or one that overflows.
pub fn parse_size(value: &str) -> Option<u64> {
    let value = value.trim();
    if value.is_empty() {
        return None;
    }
    let split = value
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(value.len());
    let (digits, suffix) = value.split_at(split);
    if digits.is_empty() {
        return None;
    }
    let number: u64 = digits.parse().ok()?;
    if number == 0 {
        return None;
    }
    let multiplier: u64 = match suffix.to_ascii_lowercase().as_str() {
        "" | "b" => 1,
        "k" | "kb" | "kib" => 1024,
        "m" | "mb" | "mib" => 1024 * 1024,
        "g" | "gb" | "gib" => 1024 * 1024 * 1024,
        "t" | "tb" | "tib" => 1024 * 1024 * 1024 * 1024,
        _ => return None,
    };
    number.checked_mul(multiplier)
}

/// Read a size declared as either a string such as `2g` or a number of bytes.
fn deserialize_shm_size<'de, D>(deserializer: D) -> Result<Option<String>, D::Error>
where
    D: Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Size {
        Text(String),
        Signed(i64),
        Unsigned(u64),
    }
    let value = Option::<Size>::deserialize(deserializer)?;
    Ok(value.map(|value| match value {
        Size::Text(text) => text,
        Size::Signed(number) => number.to_string(),
        Size::Unsigned(number) => number.to_string(),
    }))
}

/// A Container Service as declared by the operator.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ServiceSpec {
    /// Unique across the cluster; also the container name suffix (`roddare-<name>`).
    pub name: String,
    /// Image from a public registry.
    pub image: String,
    /// Overrides the image's `Cmd`; the image's `Entrypoint` still precedes it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, EnvValue>,
    /// Overrides the image's `User`: `uid`, `name`, `uid:gid` or `name:group`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user: Option<String>,
    /// Placement constraint: only this Machine may run the Service.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub on: Option<String>,
    /// Placement constraints: label equalities the Machine must have.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub constraints: Vec<LabelConstraint>,
    /// Machine ports: ports on the Machine running the Service, forwarded to
    /// its Instance, for clients outside the cluster (PRD 0002).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ports: Vec<MachinePort>,
    /// Volumes mounted into the Instance. A Service mounting one is pinned to
    /// that Volume's Machine.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub mounts: Vec<Mount>,
    /// Declared Files: content declared inline or from a Secret, mounted
    /// read-only into the Instance (PRD 0006). Unlike a Volume, it does not pin
    /// the Service.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub files: Vec<DeclaredFile>,
    /// Host device nodes under `/dev` exposed at the same path in the Instance.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub devices: Vec<String>,
    /// Extra Linux capabilities granted to the container beyond roddare's
    /// defaults, e.g. `SYS_ADMIN` or `CAP_NET_ADMIN`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cap_add: Vec<String>,
    /// Size of the Instance's `/dev/shm` tmpfs, e.g. `2g` or `512m`. Left out
    /// for the default 64MB.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_shm_size"
    )]
    pub shm_size: Option<String>,
    /// Resource limits by Linux name (e.g. `memlock`, `nofile`), with soft and
    /// hard set to the same value. `-1` means unlimited.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub ulimits: BTreeMap<String, i64>,
}

impl ServiceSpec {
    /// Canonical JSON of this declaration alone (used by the Keeper, which only
    /// holds a `ServiceSpec`).
    pub fn spec_json(&self) -> String {
        serde_json::to_string(self).expect("ServiceSpec always serializes")
    }
}

/// A Volume to declare: its name and the Machine it lives on.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VolumeRequest {
    pub name: String,
    pub machine: String,
}

/// One object in a **Declaration file** (PRD 0007): its `kind` says what it is,
/// and the object names itself. Order inside a file is irrelevant.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
#[allow(clippy::large_enum_variant)]
pub enum Declaration {
    Service(ServiceSpec),
    Volume(VolumeRequest),
}

impl Declaration {
    /// How a diff names it: `service/web`, `volume/data`.
    pub fn label(&self) -> String {
        match self {
            Declaration::Service(spec) => format!("service/{}", spec.name),
            Declaration::Volume(volume) => format!("volume/{}", volume.name),
        }
    }
}

/// What submitting a declaration file would add and change, by kind and name.
/// `apply` removes nothing, so there is no removal column.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeclarationDiff {
    #[serde(default)]
    pub add: Vec<String>,
    #[serde(default)]
    pub change: Vec<String>,
}

/// Read a declaration file: one YAML document per object. JSON is a subset of
/// YAML, so the same reader takes both. Empty documents are skipped.
///
/// A field that means nothing is refused, because a declaration is complete: a
/// misspelt `mounts` would otherwise run the Service without its data. Only files
/// are read this strictly. The same types also travel between the Coordinator and
/// Keepers of different versions, where a field one side does not know is normal.
pub fn parse_declarations(body: &[u8]) -> Result<Vec<Declaration>, String> {
    let mut declarations = Vec::new();
    for document in serde_yaml::Deserializer::from_slice(body) {
        let value = serde_yaml::Value::deserialize(document)
            .map_err(|e| format!("invalid declaration file: {e}"))?;
        if value.is_null() {
            continue;
        }
        let declaration = Declaration::deserialize(&value).map_err(|e| {
            let unknown = unknown_file_fields(&value);
            if unknown.is_empty() {
                format!("invalid declaration: {e}")
            } else {
                format!(
                    "invalid declaration: {e}; unknown fields: {}",
                    unknown.join(", ")
                )
            }
        })?;
        let unknown = unknown_fields(&declaration, value);
        if !unknown.is_empty() {
            return Err(format!(
                "invalid declaration: {} has unknown fields: {}",
                declaration.label(),
                unknown.join(", ")
            ));
        }
        declarations.push(declaration);
    }
    Ok(declarations)
}

/// Unknown fields inside a Service's `files` when the declaration could not be
/// read, so a misspelt `secret` is still named in the error.
fn unknown_file_fields(value: &serde_yaml::Value) -> Vec<String> {
    let Some(files) = value.get("files").and_then(|files| files.as_sequence()) else {
        return Vec::new();
    };
    let mut unknown = Vec::new();
    for (index, file) in files.iter().enumerate() {
        let Some(fields) = file.as_mapping() else {
            continue;
        };
        for key in fields.keys().filter_map(|key| key.as_str()) {
            if !matches!(key, "path" | "content" | "secret") {
                unknown.push(format!("files.{index}.{key}"));
            }
        }
    }
    unknown
}

/// The paths of the fields in `value` that `declaration`, which was read from it,
/// did not take.
fn unknown_fields(declaration: &Declaration, mut value: serde_yaml::Value) -> Vec<String> {
    // `kind` chose the type and is not a field of it.
    if let Some(fields) = value.as_mapping_mut() {
        fields.remove("kind");
    }
    let mut unknown = Vec::new();
    let mut note = |path: serde_ignored::Path| unknown.push(path.to_string());
    let read = match declaration {
        Declaration::Service(_) => {
            serde_ignored::deserialize::<_, _, ServiceSpec>(value, &mut note).map(drop)
        }
        Declaration::Volume(_) => {
            serde_ignored::deserialize::<_, _, VolumeRequest>(value, &mut note).map(drop)
        }
    };
    debug_assert!(read.is_ok(), "the declaration was read from this value");
    unknown
}

/// Write declarations as a declaration file: one YAML document per object.
pub fn render_declarations(declarations: &[Declaration]) -> Result<String, String> {
    let mut file = String::new();
    for declaration in declarations {
        if !file.is_empty() {
            file.push_str("---\n");
        }
        file.push_str(
            &serde_yaml::to_string(declaration)
                .map_err(|e| format!("writing declarations: {e}"))?,
        );
    }
    Ok(file)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_declaration_file_round_trips_and_skips_empty_documents() {
        let file = b"kind: volume\nname: data\nmachine: m1\n---\n\n---\nkind: service\nname: web\nimage: nginx:alpine\n";
        let declarations = parse_declarations(file).unwrap();
        assert_eq!(declarations.len(), 2);
        assert_eq!(declarations[0].label(), "volume/data");
        assert_eq!(declarations[1].label(), "service/web");

        let rendered = render_declarations(&declarations).unwrap();
        assert!(rendered.contains("kind: volume"), "{rendered}");
        assert!(rendered.contains("---"), "{rendered}");
        assert_eq!(
            parse_declarations(rendered.as_bytes()).unwrap(),
            declarations
        );
    }

    #[test]
    fn json_is_a_declaration_file_too() {
        let file = br#"{"kind":"service","name":"web","image":"nginx:alpine"}"#;
        let declarations = parse_declarations(file).unwrap();
        assert_eq!(declarations.len(), 1);
        assert_eq!(declarations[0].label(), "service/web");
    }

    #[test]
    fn an_empty_file_declares_nothing_and_an_unknown_kind_is_refused() {
        assert!(parse_declarations(b"").unwrap().is_empty());
        let err = parse_declarations(b"kind: task\nname: backup\n").unwrap_err();
        assert!(err.contains("task"), "{err}");
    }

    #[test]
    fn a_field_that_means_nothing_is_refused_and_named() {
        let file = b"kind: service\nname: db\nimage: postgres\nmount:\n  - volume: data\n";
        let err = parse_declarations(file).unwrap_err();
        assert!(err.contains("service/db") && err.contains("mount"), "{err}");

        let nested =
            b"kind: service\nname: db\nimage: postgres\nports:\n  - port: 80\n    protocl: udp\n";
        let err = parse_declarations(nested).unwrap_err();
        assert!(err.contains("ports.0.protocl"), "{err}");

        let beside_secret =
            b"kind: service\nname: db\nimage: postgres\nenv:\n  PASSWORD: {secret: pw, key: a}\n";
        let err = parse_declarations(beside_secret).unwrap_err();
        assert!(err.contains("env.PASSWORD.key"), "{err}");

        let volume = b"kind: volume\nname: data\nmachine: m1\nsize: 1\n";
        assert!(parse_declarations(volume).unwrap_err().contains("size"));
    }

    #[test]
    fn an_env_value_that_is_neither_a_string_nor_a_secret_is_refused() {
        for (value, reason) in [("80", "a string or a reference"), ("{scret: pw}", "secret")] {
            let file = format!("kind: service\nname: db\nimage: postgres\nenv: {{A: {value}}}\n");
            let err = parse_declarations(file.as_bytes()).unwrap_err();
            assert!(err.contains(reason), "{err}");
        }
    }

    #[test]
    fn sizes_parse_to_bytes_and_accept_common_units() {
        assert_eq!(parse_size("64m"), Some(64 * 1024 * 1024));
        assert_eq!(parse_size("2g"), Some(2 * 1024 * 1024 * 1024));
        assert_eq!(parse_size("512MB"), Some(512 * 1024 * 1024));
        assert_eq!(parse_size("1048576"), Some(1048576));
        for bad in ["", "0", "-1", "2x", "g", "1.5g", "999999999999999999999g"] {
            assert_eq!(parse_size(bad), None, "{bad}");
        }
    }

    #[test]
    fn rlimit_names_are_canonicalised_and_checked() {
        for (name, canonical) in [
            ("memlock", "RLIMIT_MEMLOCK"),
            ("NOFILE", "RLIMIT_NOFILE"),
            ("RLIMIT_NPROC", "RLIMIT_NPROC"),
            ("RLIMIT_OFILE", "RLIMIT_NOFILE"),
        ] {
            assert_eq!(canonical_rlimit(name).as_deref(), Some(canonical));
        }
        for bad in ["", "memory", "RLIMIT_BOGUS"] {
            assert_eq!(canonical_rlimit(bad), None, "{bad}");
        }
    }

    #[test]
    fn shm_size_may_be_a_number_of_bytes_too() {
        let file = br#"{"kind":"service","name":"train","image":"pytorch","shm_size":1048576,"ulimits":{"memlock":-1}}"#;
        let declarations = parse_declarations(file).unwrap();
        let Declaration::Service(spec) = &declarations[0] else {
            panic!("expected service");
        };
        assert_eq!(spec.shm_size.as_deref(), Some("1048576"));
        assert_eq!(spec.ulimits.get("memlock"), Some(&-1));
    }

    #[test]
    fn devices_are_optional_and_round_trip() {
        let without: ServiceSpec =
            serde_json::from_str(r#"{"name":"web","image":"nginx:alpine"}"#).unwrap();
        assert!(without.devices.is_empty());
        let json = serde_json::to_string(&without).unwrap();
        assert!(!json.contains("devices"), "{json}");

        let file = b"kind: service\nname: web\nimage: nginx:alpine\ndevices:\n  - /dev/video0\n";
        let declarations = parse_declarations(file).unwrap();
        let Declaration::Service(spec) = &declarations[0] else {
            panic!("expected a Service");
        };
        assert_eq!(spec.devices, vec!["/dev/video0"]);
        let rendered = render_declarations(&declarations).unwrap();
        assert!(rendered.contains("devices:"), "{rendered}");
    }

    #[test]
    fn declared_file_content_serializes_flat_and_resolved_round_trips() {
        let secret = DeclaredFile {
            path: "/certs/hy.pem".into(),
            content: FileContent::Secret(SecretRef {
                secret: "hy-cert".into(),
            }),
        };
        let json = serde_json::to_value(&secret).unwrap();
        assert_eq!(json["secret"], "hy-cert", "{json}");
        assert!(json.get("content").is_none(), "{json}");

        let resolved = DeclaredFile {
            path: "/certs/hy.pem".into(),
            content: FileContent::Resolved {
                secret: SecretRef {
                    secret: "hy-cert".into(),
                },
                content: "pem".into(),
            },
        };
        let json = serde_json::to_value(&resolved).unwrap();
        assert_eq!(json["content"]["secret"]["secret"], "hy-cert", "{json}");
        assert_eq!(json["content"]["content"], "pem", "{json}");
        assert_eq!(
            serde_json::from_value::<DeclaredFile>(json).unwrap(),
            resolved
        );
        assert_eq!(
            serde_json::from_value::<FileContent>(serde_json::json!({"secret": "hy-cert"}))
                .unwrap(),
            FileContent::Secret(SecretRef {
                secret: "hy-cert".into(),
            })
        );
    }

    #[test]
    fn a_declared_file_can_reference_a_secret_and_unknown_fields_are_named() {
        let file = b"kind: service\nname: hysteria\nimage: tobyxdd/hysteria\nfiles:\n  - path: /certs/hy.pem\n    secret: hy-cert\n";
        let declarations = parse_declarations(file).unwrap();
        let Declaration::Service(spec) = &declarations[0] else {
            panic!("expected a Service");
        };
        assert_eq!(spec.files[0].path, "/certs/hy.pem");
        assert_eq!(
            spec.files[0].content,
            FileContent::Secret(SecretRef {
                secret: "hy-cert".into(),
            })
        );

        let misspelt = b"kind: service\nname: hysteria\nimage: tobyxdd/hysteria\nfiles:\n  - path: /certs/hy.pem\n    content: x\n    scret: hy-cert\n";
        let err = parse_declarations(misspelt).unwrap_err();
        assert!(err.contains("files.0.scret"), "{err}");

        let only_misspelt = b"kind: service\nname: hysteria\nimage: tobyxdd/hysteria\nfiles:\n  - path: /certs/hy.pem\n    scret: hy-cert\n";
        let err = parse_declarations(only_misspelt).unwrap_err();
        assert!(err.contains("files.0.scret"), "{err}");
    }

    #[test]
    fn every_field_a_service_can_have_is_a_known_one() {
        let file = b"kind: service
name: db
image: postgres
command: [postgres]
env: {MODE: fast, PASSWORD: {secret: db-password}}
user: postgres
on: m1
constraints: [{key: disk, value: ssd}]
ports: [{port: 5432, protocol: tcp, bind: loopback}]
mounts: [{volume: data, path: /data}]
files: [{path: /etc/db.conf, content: x}, {path: /etc/db.pem, secret: db-cert}]
devices: [/dev/video0, /dev/snd/controlC0]
cap_add: [SYS_NICE]
shm_size: 2g
ulimits: {memlock: -1, nofile: 65536}
";
        let declarations = parse_declarations(file).unwrap();
        let exported = render_declarations(&declarations).unwrap();
        assert_eq!(
            parse_declarations(exported.as_bytes()).unwrap(),
            declarations
        );
    }
}
