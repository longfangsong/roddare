//! Why the cluster refuses an operation.

/// A refused operation, by whose move it is next. The message is for the
/// operator; the application layer maps the variant to an HTTP status, so
/// nothing has to read the message to tell the cases apart.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refusal {
    /// The request can never be honoured as written.
    Invalid(String),
    /// It names something the cluster does not have.
    NotFound(String),
    /// It contradicts what the cluster currently holds.
    Conflict(String),
}

impl Refusal {
    /// The cluster has no `kind` called `name`.
    pub fn does_not_exist(kind: &str, name: &str) -> Refusal {
        Refusal::NotFound(format!("{kind} '{name}' does not exist"))
    }

    /// No Keeper has joined under this Machine name.
    pub fn has_not_joined(machine: &str) -> Refusal {
        Refusal::NotFound(format!("Machine '{machine}' has not joined"))
    }
}

impl std::fmt::Display for Refusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Refusal::Invalid(message) | Refusal::NotFound(message) | Refusal::Conflict(message) => {
                f.write_str(message)
            }
        }
    }
}

impl std::error::Error for Refusal {}
