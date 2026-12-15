//! Tests for the whole `state` module: desired, observed, placement and
//! persistence are exercised together because the rules cross those lines.

#[cfg(test)]
use super::placement::{machine_satisfies, validate_spec, waiting_reason};
use super::*;
use crate::domain::{
    InstancePhase, InstanceReport, LabelConstraint, MachineRecord, RoutingPeer, Service,
    ServiceSpec,
};
use std::collections::BTreeMap;
use std::time::{Duration, SystemTime};

fn sample_state() -> DesiredState {
    let mut services = BTreeMap::new();
    services.insert(
        "web".to_string(),
        Service {
            spec: ServiceSpec {
                name: "web".into(),
                image: "nginx:alpine".into(),
                command: Some(vec!["nginx".into(), "-g".into(), "daemon off;".into()]),
                env: [("PORT".to_string(), "80".to_string())].into(),
                on: None,
                constraints: vec![LabelConstraint {
                    key: "gpu".into(),
                    value: "true".into(),
                }],
            },
            machine: Some("m1".into()),
        },
    );
    let mut machines = BTreeMap::new();
    machines.insert(
        "m1".to_string(),
        MachineRecord {
            name: "m1".into(),
            labels: [("os".to_string(), "linux".to_string())].into(),
            subnet_index: None,
        },
    );
    DesiredState { services, machines }
}

#[tokio::test]
async fn persistence_round_trip() {
    let dir = std::env::temp_dir().join(format!("roddare-state-test-{}", std::process::id()));
    tokio::fs::create_dir_all(&dir).await.unwrap();
    let path = dir.join("desired-state.json");
    let state = sample_state();

    save_atomic(&path, &state).await.unwrap();
    assert_eq!(load(&path).await.unwrap(), state);
    // No temporary file left behind.
    assert!(!dir.join(".desired-state.json.tmp").exists());
    tokio::fs::remove_dir_all(&dir).await.unwrap();
}

#[tokio::test]
async fn missing_file_is_an_empty_cluster() {
    let path = std::env::temp_dir().join("roddare-definitely-missing.json");
    let _ = tokio::fs::remove_file(&path).await;
    assert_eq!(load(&path).await.unwrap(), DesiredState::default());
}

#[test]
fn validation_rejects_bad_names_and_images() {
    let mut spec = ServiceSpec {
        name: "web-1".into(),
        image: "nginx:alpine".into(),
        command: None,
        env: BTreeMap::new(),
        on: None,
        constraints: vec![],
    };
    assert!(validate_spec(&spec).is_ok());

    for bad in ["", "-web", "a b", "web!", ".hidden"] {
        spec.name = bad.into();
        assert!(
            validate_spec(&spec).is_err(),
            "name {bad:?} should be rejected"
        );
    }
    spec.name = "ok_name-1".into();
    assert!(validate_spec(&spec).is_ok());

    spec.image = "  ".into();
    assert!(validate_spec(&spec).is_err());
}

fn machine(name: &str, labels: &[(&str, &str)]) -> MachineRecord {
    MachineRecord {
        name: name.into(),
        labels: labels
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect(),
        subnet_index: None,
    }
}

fn spec(name: &str) -> ServiceSpec {
    ServiceSpec {
        name: name.into(),
        image: "nginx:alpine".into(),
        command: None,
        env: BTreeMap::new(),
        on: None,
        constraints: vec![],
    }
}

fn state_with_machines(names: &[&str]) -> DesiredState {
    DesiredState {
        services: BTreeMap::new(),
        machines: names
            .iter()
            .map(|n| ((*n).to_string(), machine(n, &[])))
            .collect(),
    }
}

#[test]
fn two_new_services_land_on_different_machines() {
    let mut state = state_with_machines(&["m1", "m2"]);
    for name in ["a", "b"] {
        state.services.insert(
            name.into(),
            Service {
                spec: spec(name),
                machine: None,
            },
        );
    }
    place_unassigned_services(&mut state);
    assert_eq!(state.services["a"].machine.as_deref(), Some("m1"));
    assert_eq!(state.services["b"].machine.as_deref(), Some("m2"));
}

#[test]
fn least_loaded_qualifying_machine_wins() {
    let mut state = DesiredState {
        services: BTreeMap::new(),
        machines: [
            ("m1".to_string(), machine("m1", &[("gpu", "false")])),
            ("m2".to_string(), machine("m2", &[("gpu", "true")])),
            ("m3".to_string(), machine("m3", &[("gpu", "true")])),
        ]
        .into(),
    };
    let gpu = ServiceSpec {
        constraints: vec![LabelConstraint {
            key: "gpu".into(),
            value: "true".into(),
        }],
        ..spec("g1")
    };
    state.services.insert(
        "g1".into(),
        Service {
            spec: gpu.clone(),
            machine: None,
        },
    );
    state.services.insert(
        "g2".into(),
        Service {
            spec: ServiceSpec {
                constraints: gpu.constraints.clone(),
                ..spec("g2")
            },
            machine: None,
        },
    );
    place_unassigned_services(&mut state);
    // m1 never qualifies; among m2 and m3 the first is emptier, then the second.
    assert_eq!(state.services["g1"].machine.as_deref(), Some("m2"));
    assert_eq!(state.services["g2"].machine.as_deref(), Some("m3"));
}

#[test]
fn on_constraint_pins_to_the_named_machine() {
    let mut state = state_with_machines(&["m1", "m2"]);
    let pinned = ServiceSpec {
        on: Some("m2".into()),
        ..spec("p")
    };
    state.services.insert(
        "p".into(),
        Service {
            spec: pinned,
            machine: None,
        },
    );
    place_unassigned_services(&mut state);
    assert_eq!(state.services["p"].machine.as_deref(), Some("m2"));
}

#[test]
fn existing_assignment_is_kept_even_when_another_machine_is_emptier() {
    let mut state = state_with_machines(&["m1", "m2"]);
    state.services.insert(
        "s".into(),
        Service {
            spec: spec("s"),
            machine: Some("m2".into()),
        },
    );
    place_unassigned_services(&mut state);
    assert_eq!(state.services["s"].machine.as_deref(), Some("m2"));
}

#[test]
fn unplaceable_service_waits_with_a_reason() {
    let mut state = state_with_machines(&["m1"]);
    let gpu = ServiceSpec {
        constraints: vec![LabelConstraint {
            key: "gpu".into(),
            value: "true".into(),
        }],
        ..spec("g")
    };
    state.services.insert(
        "g".into(),
        Service {
            spec: gpu.clone(),
            machine: None,
        },
    );
    place_unassigned_services(&mut state);
    assert_eq!(state.services["g"].machine, None);
    assert_eq!(
        waiting_reason(&gpu, &state.machines),
        "no Machine with label gpu=true"
    );

    // A suitable Machine appears: the Service is placed without resubmission.
    state
        .machines
        .insert("m2".into(), machine("m2", &[("gpu", "true")]));
    place_unassigned_services(&mut state);
    assert_eq!(state.services["g"].machine.as_deref(), Some("m2"));
}

#[test]
fn waiting_reasons_name_the_missing_machine_or_label() {
    let state = state_with_machines(&["m1"]);
    let missing_machine = ServiceSpec {
        on: Some("m9".into()),
        ..spec("x")
    };
    assert_eq!(
        waiting_reason(&missing_machine, &state.machines),
        "no Machine named m9"
    );

    let mut m1 = machine("m1", &[]);
    let lacks_label = ServiceSpec {
        on: Some("m1".into()),
        constraints: vec![LabelConstraint {
            key: "gpu".into(),
            value: "true".into(),
        }],
        ..spec("y")
    };
    m1.labels.clear();
    assert_eq!(
        waiting_reason(&lacks_label, &state.machines),
        "Machine m1 does not have label gpu=true"
    );
}

#[test]
fn machine_satisfies_checks_every_constraint() {
    let m = machine("m1", &[("gpu", "true"), ("tier", "fast")]);
    let both = ServiceSpec {
        on: Some("m1".into()),
        constraints: vec![
            LabelConstraint {
                key: "gpu".into(),
                value: "true".into(),
            },
            LabelConstraint {
                key: "tier".into(),
                value: "slow".into(),
            },
        ],
        ..spec("z")
    };
    assert!(!machine_satisfies(&m, &both)); // tier mismatch
    let ok = ServiceSpec {
        on: Some("m1".into()),
        constraints: vec![LabelConstraint {
            key: "gpu".into(),
            value: "true".into(),
        }],
        ..spec("z")
    };
    assert!(machine_satisfies(&m, &ok));
}

#[test]
fn label_changes_apply_and_reject_detected_labels() {
    let mut state = state_with_machines(&["m1"]);
    state
        .machines
        .get_mut("m1")
        .unwrap()
        .labels
        .insert("os".into(), "linux".into());

    state
        .apply_label_changes(
            "m1",
            [("gpu".to_string(), "true".to_string())].into(),
            vec!["old".to_string()],
        )
        .unwrap();
    let m = &state.machines["m1"];
    assert_eq!(m.labels.get("gpu").map(String::as_str), Some("true"));

    let err = state
        .apply_label_changes("m1", [("os".to_string(), "mac".to_string())].into(), vec![])
        .unwrap_err();
    assert!(matches!(err, LabelChangeError::DetectedKeys(ref keys) if keys == &["os"]));
    // Nothing was applied when a key was rejected.
    assert_eq!(
        state.machines["m1"].labels.get("os").map(String::as_str),
        Some("linux")
    );

    // An unknown Machine reports "does not exist" rather than panicking.
    assert!(
        !state
            .apply_label_changes("nope", BTreeMap::new(), vec![])
            .unwrap()
    );
}

#[test]
fn create_rejects_duplicates_and_update_clears_bad_assignment() {
    let mut state = state_with_machines(&["m1", "m2"]);
    state
        .machines
        .get_mut("m2")
        .unwrap()
        .labels
        .insert("gpu".into(), "true".into());

    state.create_service(spec("web")).unwrap();
    place_unassigned_services(&mut state);
    assert_eq!(state.services["web"].machine.as_deref(), Some("m1"));

    let err = state.create_service(spec("web")).unwrap_err();
    assert!(err.contains("already exists"));

    // An update whose constraints no longer fit clears the assignment.
    let gpu_only = ServiceSpec {
        constraints: vec![LabelConstraint {
            key: "gpu".into(),
            value: "true".into(),
        }],
        ..spec("web")
    };
    assert!(state.update_service("web", gpu_only).unwrap());
    assert_eq!(state.services["web"].machine, None);
    place_unassigned_services(&mut state);
    assert_eq!(state.services["web"].machine.as_deref(), Some("m2"));

    // An update that still fits keeps the assignment.
    assert!(state.update_service("web", spec("web")).unwrap());
    assert_eq!(state.services["web"].machine.as_deref(), Some("m2"));

    assert!(!state.delete_service("nope"));
    assert!(state.delete_service("web"));
}

#[test]
fn service_status_follows_desired_and_observed() {
    let mut state = state_with_machines(&["m1"]);
    state.create_service(spec("web")).unwrap();
    place_unassigned_services(&mut state);

    // Assigned, but the Keeper has not reported yet.
    let observed = ObservedState::default();
    assert_eq!(
        service_status(&state, &observed, "web"),
        Some(ServiceStatus::Starting)
    );

    // The Keeper reports a phase.
    let mut observed = ObservedState::default();
    observed.record_heartbeat(
        "m1".into(),
        vec![InstanceReport {
            service: "web".into(),
            phase: InstancePhase::Running,
            restart_count: 2,
            last_exit_code: None,
            ip: None,
        }],
        None,
        SystemTime::now(),
    );
    assert_eq!(
        service_status(&state, &observed, "web"),
        Some(ServiceStatus::Running)
    );
    assert_eq!(restart_count(&state, &observed, "web"), Some(2));

    // Unassigned: waiting with a reason (m1 exists but carries no labels).
    state.services.get_mut("web").unwrap().machine = None;
    match service_status(&state, &observed, "web") {
        Some(ServiceStatus::Waiting { .. }) => {}
        other => panic!("expected Waiting, got {other:?}"),
    }
}

#[test]
fn machine_stale_follows_the_heartbeat_age() {
    let mut observed = ObservedState::default();
    let now = SystemTime::now();

    // Never heard from: stale.
    assert!(observed.machine_is_stale("m1", now));

    observed.record_heartbeat("m1".into(), vec![], None, now);
    assert!(!observed.machine_is_stale("m1", now));
    assert_eq!(observed.heartbeat_age_secs("m1", now), Some(0));

    // Older than the threshold: stale.
    let old = now - Duration::from_secs(11);
    observed.record_heartbeat("m1".into(), vec![], None, old);
    assert!(observed.machine_is_stale("m1", now));
    assert_eq!(observed.heartbeat_age_secs("m1", now), Some(11));
}

#[test]
fn dns_entries_use_the_instance_bridge_ip_not_the_machine_lan_ip() {
    let mut state = state_with_machines(&["m1", "m2"]);
    state.create_service(spec("web")).unwrap();
    state.create_service(spec("api")).unwrap();
    place_unassigned_services(&mut state);

    let mut observed = ObservedState::default();
    let now = SystemTime::now();

    // m1 reports its LAN IP and a running instance with a bridge IP. The
    // entry must carry the bridge IP: the LAN IP is where peers route *to*
    // the Machine, not where a container listens (ADR 0006).
    observed.record_heartbeat(
        "m1".into(),
        vec![InstanceReport {
            service: "api".into(),
            phase: InstancePhase::Running,
            restart_count: 0,
            last_exit_code: None,
            ip: Some("10.1.0.2".into()),
        }],
        Some("192.168.1.10".into()),
        now,
    );
    // m2's instance is not running yet.
    observed.record_heartbeat(
        "m2".into(),
        vec![InstanceReport {
            service: "web".into(),
            phase: InstancePhase::Pulling,
            restart_count: 0,
            last_exit_code: None,
            ip: Some("10.2.0.2".into()),
        }],
        Some("192.168.1.11".into()),
        now,
    );

    let entries = dns_entries(&state, &observed);
    // Only api is running; web is still pulling.
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].name, "api");
    assert_eq!(entries[0].ip, "10.1.0.2");

    // Now m2's instance starts running.
    observed.record_heartbeat(
        "m2".into(),
        vec![InstanceReport {
            service: "web".into(),
            phase: InstancePhase::Running,
            restart_count: 0,
            last_exit_code: None,
            ip: Some("10.2.0.2".into()),
        }],
        Some("192.168.1.11".into()),
        now,
    );
    let entries = dns_entries(&state, &observed);
    assert_eq!(entries.len(), 2);
    // Sorted by name.
    assert_eq!(entries[0].name, "api");
    assert_eq!(entries[0].ip, "10.1.0.2");
    assert_eq!(entries[1].name, "web");
    assert_eq!(entries[1].ip, "10.2.0.2");
}

#[test]
fn dns_entries_skip_running_instances_with_no_bridge_ip_yet() {
    // A Running report whose network is not wired up yet must not produce an
    // entry: handing out a name with no address would send callers nowhere.
    let mut state = state_with_machines(&["m1"]);
    state.create_service(spec("web")).unwrap();
    place_unassigned_services(&mut state);

    let mut observed = ObservedState::default();
    observed.record_heartbeat(
        "m1".into(),
        vec![InstanceReport {
            service: "web".into(),
            phase: InstancePhase::Running,
            restart_count: 0,
            last_exit_code: None,
            ip: None,
        }],
        Some("192.168.1.10".into()),
        SystemTime::now(),
    );
    assert!(dns_entries(&state, &observed).is_empty());
}

#[test]
fn joining_machines_are_handed_distinct_subnet_indices() {
    let mut state = DesiredState::default();
    state.join_machine("m1".into(), BTreeMap::new());
    state.join_machine("m2".into(), BTreeMap::new());
    state.join_machine("m3".into(), BTreeMap::new());

    let indices: Vec<Option<u8>> = ["m1", "m2", "m3"]
        .iter()
        .map(|n| state.machines[*n].subnet_index)
        .collect();
    assert_eq!(indices, vec![Some(1), Some(2), Some(3)]);

    // Rejoining keeps the index: a Keeper restart must not move its Instances
    // to another subnet and invalidate every DNS entry in the cluster.
    state.join_machine("m2".into(), BTreeMap::new());
    assert_eq!(state.machines["m2"].subnet_index, Some(2));
}

#[test]
fn routing_peers_list_every_other_machine_that_has_reported_an_ip() {
    // Indices come from join_machine, so the Machines must go through it
    // rather than being inserted directly.
    let mut desired = DesiredState::default();
    for name in ["m1", "m2", "m3"] {
        desired.join_machine(name.into(), BTreeMap::new());
    }
    let mut observed = ObservedState::default();
    let now = SystemTime::now();
    // m3 has joined but not heartbeated: no LAN IP, so nobody can route to it.
    observed.record_heartbeat("m1".into(), vec![], Some("192.168.1.10".into()), now);
    observed.record_heartbeat("m2".into(), vec![], Some("192.168.1.11".into()), now);

    // From m1's point of view: m2 is a peer, m3 is not yet reachable.
    assert_eq!(
        routing_peers(&desired, &observed, "m1"),
        vec![RoutingPeer {
            subnet_index: 2,
            lan_ip: "192.168.1.11".into(),
        }]
    );
    // Sorted by subnet index regardless of join order.
    assert_eq!(
        routing_peers(&desired, &observed, "m3"),
        vec![
            RoutingPeer {
                subnet_index: 1,
                lan_ip: "192.168.1.10".into(),
            },
            RoutingPeer {
                subnet_index: 2,
                lan_ip: "192.168.1.11".into(),
            },
        ]
    );
}
