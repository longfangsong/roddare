//! How the Instances on a Machine differ from what the Coordinator assigned to
//! it, and so which ones its Keeper creates, replaces or removes. Pure domain
//! logic — no runc, no HTTP: `application/keeper/reconcile/` observes the
//! Instances and carries the actions out. When an exited Instance should come
//! back is [`super::restart`]'s rule.

use crate::domain::ServiceSpec;
use std::collections::{BTreeMap, HashMap, HashSet};

/// What to do about one Service on this Machine.
#[derive(Debug, PartialEq)]
pub enum InstanceAction {
    /// The observed Instance matches this spec: leave it be. Whether it is
    /// running is the restart policy's concern, and this is the spec to restart
    /// it from: a newer one calls for [`InstanceAction::Replace`].
    Keep(ServiceSpec),
    /// No longer assigned: remove the Instance.
    Remove,
    /// The observed Instance was built from a different spec: remove it and
    /// create anew from this one.
    Replace(ServiceSpec),
    /// Assigned but no Instance observed: create and start it from this spec.
    Create(ServiceSpec),
}

/// Compare the Services assigned to this Machine with its Instances: one action
/// for every Service that is assigned to it or has an Instance on it.
///
/// `observed` maps each Service name to the spec JSON stamped on its Instance
/// when it was created. An Instance whose stamp is missing counts as observed
/// with an empty string, so it never matches and gets replaced.
pub fn diff(
    assigned: &[ServiceSpec],
    observed: &BTreeMap<String, String>,
) -> HashMap<String, InstanceAction> {
    let mut actions = HashMap::new();
    for spec in assigned {
        let action = match observed.get(&spec.name) {
            None => InstanceAction::Create(spec.clone()),
            Some(stamped) if stamped != &spec.spec_json() => InstanceAction::Replace(spec.clone()),
            Some(_) => InstanceAction::Keep(spec.clone()),
        };
        actions.insert(spec.name.clone(), action);
    }
    let assigned_names: HashSet<&str> = assigned.iter().map(|s| s.name.as_str()).collect();
    for name in observed.keys() {
        if !assigned_names.contains(name.as_str()) {
            actions.insert(name.clone(), InstanceAction::Remove);
        }
    }
    actions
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
            devices: Vec::new(),
            cap_add: Vec::new(),
            shm_size: None,
            ulimits: BTreeMap::new(),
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
        let actions = diff(std::slice::from_ref(&s), &observed);
        assert_eq!(actions.get("web"), Some(&InstanceAction::Keep(s)));
    }

    #[test]
    fn changed_spec_is_replaced_with_the_new_one() {
        let old = spec("web", "nginx:1");
        let new = spec("web", "nginx:2");
        let observed = BTreeMap::from([(old.name.clone(), old.spec_json())]);
        let actions = diff(std::slice::from_ref(&new), &observed);
        assert_eq!(actions.get("web"), Some(&InstanceAction::Replace(new)));
    }

    #[test]
    fn missing_spec_stamp_is_replaced() {
        // An Instance without a stamp (an empty string) never matches.
        let s = spec("web", "nginx");
        let observed = BTreeMap::from([(s.name.clone(), String::new())]);
        let actions = diff(std::slice::from_ref(&s), &observed);
        assert_eq!(actions.get("web"), Some(&InstanceAction::Replace(s)));
    }

    #[test]
    fn assigned_without_instance_is_created() {
        let s = spec("web", "nginx");
        let actions = diff(std::slice::from_ref(&s), &BTreeMap::new());
        assert_eq!(actions.get("web"), Some(&InstanceAction::Create(s)));
    }

    #[test]
    fn unassigned_instance_is_removed() {
        let observed = BTreeMap::from([("ghost".to_string(), "{}".to_string())]);
        let actions = diff(&[], &observed);
        assert_eq!(actions.get("ghost"), Some(&InstanceAction::Remove));
    }

    #[test]
    fn mixed_assignment_produces_one_action_per_service() {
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
        let actions = diff(
            &[keep.clone(), replace_new.clone(), create.clone()],
            &observed,
        );
        assert_eq!(actions.len(), 4);
        assert_eq!(actions.get("keep"), Some(&InstanceAction::Keep(keep)));
        assert_eq!(
            actions.get("replace"),
            Some(&InstanceAction::Replace(replace_new))
        );
        assert_eq!(actions.get("create"), Some(&InstanceAction::Create(create)));
        assert_eq!(actions.get("ghost"), Some(&InstanceAction::Remove));
    }

    #[test]
    fn an_empty_machine_needs_no_action() {
        assert!(diff(&[], &BTreeMap::new()).is_empty());
    }
}
