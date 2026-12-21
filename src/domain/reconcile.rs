//! The Keeper's reconciliation rules (ADR 0002): which Instances to create,
//! replace or remove as the Coordinator's assignment diverges from what runs
//! on a Machine. Pure domain logic — no Docker, no HTTP. When an exited
//! Instance should come back is [`super::restart`]'s rule; this module only
//! decides what differs between assignment and reality.

use crate::domain::ServiceSpec;
use std::collections::{BTreeMap, HashMap, HashSet};

/// What reconciliation decided about one Service on this Machine.
#[derive(Debug, PartialEq)]
pub enum Decision {
    /// The observed Instance matches its assignment: leave it be. Whatever
    /// state it is in, the restart policy (or Docker) handles it.
    Keep,
    /// No longer assigned: remove the Instance.
    Remove,
    /// The observed Instance was built from a different spec: remove it and
    /// create anew from this one.
    Replace(ServiceSpec),
    /// Assigned but no Instance observed: create and start it from this spec.
    Create(ServiceSpec),
}

/// Decide what to do with every Service assigned to, or running on, this
/// Machine.
///
/// `observed` maps each Service name to the spec JSON stamped on its container
/// when it was created. Containers that are not the Keeper's to touch (no
/// service label, another Machine's) must be filtered out by the caller
/// before this point; a container whose spec stamp is missing counts as
/// observed with an empty string, so it never matches and gets replaced.
pub fn decide(
    assigned: &[ServiceSpec],
    observed: &BTreeMap<String, String>,
) -> HashMap<String, Decision> {
    let mut decisions = HashMap::new();
    for spec in assigned {
        let decision = match observed.get(&spec.name) {
            None => Decision::Create(spec.clone()),
            Some(stamped) if stamped != &spec.spec_json() => Decision::Replace(spec.clone()),
            Some(_) => Decision::Keep,
        };
        decisions.insert(spec.name.clone(), decision);
    }
    let assigned_names: HashSet<&str> = assigned.iter().map(|s| s.name.as_str()).collect();
    for name in observed.keys() {
        if !assigned_names.contains(name.as_str()) {
            decisions.insert(name.clone(), Decision::Remove);
        }
    }
    decisions
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    fn spec(name: &str, image: &str) -> ServiceSpec {
        ServiceSpec {
            ports: Vec::new(),
            mounts: Vec::new(),
            files: Vec::new(),
            cap_add: Vec::new(),
            name: name.to_string(),
            image: image.to_string(),
            user: None,
            command: None,
            env: BTreeMap::new(),
            on: None,
            constraints: Vec::new(),
        }
    }

    #[test]
    fn matching_instance_is_kept() {
        let s = spec("web", "nginx");
        let observed = BTreeMap::from([(s.name.clone(), s.spec_json())]);
        let decisions = decide(&[s], &observed);
        assert_eq!(decisions.get("web"), Some(&Decision::Keep));
    }

    #[test]
    fn changed_spec_is_replaced_with_the_new_one() {
        let old = spec("web", "nginx:1");
        let new = spec("web", "nginx:2");
        let observed = BTreeMap::from([(old.name.clone(), old.spec_json())]);
        let decisions = decide(std::slice::from_ref(&new), &observed);
        assert_eq!(decisions.get("web"), Some(&Decision::Replace(new)));
    }

    #[test]
    fn missing_spec_stamp_is_replaced() {
        // A container without the spec label (empty stamp) never matches.
        let s = spec("web", "nginx");
        let observed = BTreeMap::from([(s.name.clone(), String::new())]);
        let decisions = decide(std::slice::from_ref(&s), &observed);
        assert_eq!(decisions.get("web"), Some(&Decision::Replace(s)));
    }

    #[test]
    fn assigned_without_instance_is_created() {
        let s = spec("web", "nginx");
        let decisions = decide(std::slice::from_ref(&s), &BTreeMap::new());
        assert_eq!(decisions.get("web"), Some(&Decision::Create(s)));
    }

    #[test]
    fn unassigned_instance_is_removed() {
        let observed = BTreeMap::from([("ghost".to_string(), "{}".to_string())]);
        let decisions = decide(&[], &observed);
        assert_eq!(decisions.get("ghost"), Some(&Decision::Remove));
    }

    #[test]
    fn mixed_assignment_produces_one_decision_per_service() {
        let keep = spec("keep", "nginx");
        let replace_new = spec("replace", "nginx:2");
        let create = spec("create", "redis");
        let observed = BTreeMap::from([
            (keep.name.clone(), keep.spec_json()),
            (
                "replace".to_string(),
                spec("replace", "nginx:1").spec_json(),
            ),
            ("ghost".to_string(), "{}".to_string()),
        ]);
        let decisions = decide(
            &[keep.clone(), replace_new.clone(), create.clone()],
            &observed,
        );
        assert_eq!(decisions.len(), 4);
        assert_eq!(decisions.get("keep"), Some(&Decision::Keep));
        assert_eq!(
            decisions.get("replace"),
            Some(&Decision::Replace(replace_new))
        );
        assert_eq!(decisions.get("create"), Some(&Decision::Create(create)));
        assert_eq!(decisions.get("ghost"), Some(&Decision::Remove));
    }

    #[test]
    fn empty_cluster_decides_nothing() {
        assert!(decide(&[], &BTreeMap::new()).is_empty());
    }
}
