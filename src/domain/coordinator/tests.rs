//! Tests for the whole `coordinator` module: desired state, observed state and
//! placement are exercised together because the rules cross those lines.

#[cfg(test)]
use super::placement::{machine_satisfies, waiting_reason};
use super::service::exit_reason;
use super::validation::validate_spec;
use super::*;
use crate::domain::{
    Forwarding, InstancePhase, InstanceReport, LabelConstraint, MachinePort, PortBind,
    PortProtocol, RoutingPeer, ServiceSpec,
};
use roddare_sdk::VolumeState;
use std::collections::{BTreeMap, BTreeSet};
use std::time::{Duration, Instant};

#[test]
fn validation_rejects_bad_names_and_images() {
    let mut spec = ServiceSpec {
        files: Vec::new(),
        devices: Vec::new(),
        cap_add: Vec::new(),
        shm_size: None,
        ulimits: BTreeMap::new(),
        mounts: Vec::new(),
        ports: Vec::new(),
        name: "web-1".into(),
        image: "nginx:alpine".into(),
        user: None,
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

    spec.image = "nginx:alpine".into();
    for good in ["SYS_ADMIN", "CAP_NET_ADMIN", "cap_sys_ptrace"] {
        spec.cap_add = vec![good.into()];
        assert!(
            validate_spec(&spec).is_ok(),
            "capability {good:?} should be accepted"
        );
    }
    for bad in ["", "CAP_", "SYS ADMIN", "CAP_NET_ADMIN!"] {
        spec.cap_add = vec![bad.into()];
        assert!(
            validate_spec(&spec).is_err(),
            "capability {bad:?} should be rejected"
        );
    }
}

#[test]
fn validation_rejects_bad_shm_sizes_and_ulimits() {
    let mut s = spec("train");
    for good in ["64m", "2g", "1048576"] {
        s.shm_size = Some(good.into());
        assert!(
            validate_spec(&s).is_ok(),
            "shm_size {good:?} should be accepted"
        );
    }
    for bad in ["", "0", "-1", "2x", "g"] {
        s.shm_size = Some(bad.into());
        assert!(
            validate_spec(&s).is_err(),
            "shm_size {bad:?} should be rejected"
        );
    }
    s.shm_size = None;

    s.ulimits.insert("memlock".into(), -1);
    s.ulimits.insert("nofile".into(), 65536);
    assert!(validate_spec(&s).is_ok());
    s.ulimits.insert("memory".into(), 1);
    assert!(validate_spec(&s).is_err());
    s.ulimits.clear();
    s.ulimits.insert("memlock".into(), -2);
    assert!(validate_spec(&s).is_err());
    s.ulimits.clear();
    s.ulimits.insert("memlock".into(), -1);
    s.ulimits.insert("RLIMIT_MEMLOCK".into(), -1);
    assert!(validate_spec(&s).is_err());
}

fn with_devices(mut spec: ServiceSpec, devices: &[&str]) -> ServiceSpec {
    spec.devices = devices.iter().map(|d| (*d).to_string()).collect();
    spec
}

#[test]
fn devices_must_be_plain_paths_under_dev_and_declared_once() {
    assert!(validate_spec(&with_devices(spec("a"), &["/dev/video0"])).is_ok());
    assert!(
        validate_spec(&with_devices(
            spec("a"),
            &["/dev/video0", "/dev/snd/controlC0"]
        ))
        .is_ok()
    );
    for bad in [
        "video0",
        "/etc/video0",
        "/dev",
        "/dev/",
        "/dev//video0",
        "/dev/./video0",
        "/dev/../video0",
        "/dev/video0/",
        "/dev/vi\0deo0",
    ] {
        let err = validate_spec(&with_devices(spec("a"), &[bad])).unwrap_err();
        assert!(err.to_string().contains("device path"), "{bad:?}: {err}");
    }
    let err = validate_spec(&with_devices(spec("a"), &["/dev/video0", "/dev/video0"])).unwrap_err();
    assert!(err.to_string().contains("declared twice"), "{err}");
}

fn machine(name: &str, labels: &[(&str, &str)]) -> MachineRecord {
    MachineRecord {
        name: name.into(),
        labels: labels
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect(),
        subnet_index: None,
        lan_ipv4: None,
        lan_ipv6: None,
    }
}

/// Every Machine the state knows, as if all had just sent a heartbeat.
fn all_live(state: &DesiredState) -> BTreeSet<String> {
    state.machines.keys().cloned().collect()
}

/// A port of a Machine that is in none of these tests, so it is in nobody's way.
fn elsewhere() -> ReservedPort {
    ReservedPort {
        machine: "elsewhere".into(),
        port: 7777,
        protocol: PortProtocol::Tcp,
    }
}

fn place(state: &mut DesiredState) {
    let live = all_live(state);
    state.place_unassigned_services(&live, &elsewhere());
}

fn declared(spec: &ServiceSpec) -> Service {
    Service::declare(spec.clone()).unwrap()
}

/// Put a Service in the state as it is, past the checks that depend on the cluster.
fn insert(state: &mut DesiredState, spec: ServiceSpec, machine: Option<&str>) {
    let mut service = declared(&spec);
    if let Some(machine) = machine {
        service.assign(machine.to_string());
    }
    state.services.insert(spec.name, service);
}

fn reason(spec: &ServiceSpec, state: &DesiredState) -> String {
    waiting_reason(&declared(spec), state, &all_live(state), &elsewhere())
}

fn spec(name: &str) -> ServiceSpec {
    ServiceSpec {
        files: Vec::new(),
        devices: Vec::new(),
        cap_add: Vec::new(),
        shm_size: None,
        ulimits: BTreeMap::new(),
        mounts: Vec::new(),
        ports: Vec::new(),
        name: name.into(),
        image: "nginx:alpine".into(),
        user: None,
        command: None,
        env: BTreeMap::new(),
        on: None,
        constraints: vec![],
    }
}

fn state_with_machines(names: &[&str]) -> DesiredState {
    DesiredState {
        services: BTreeMap::new(),
        volumes: BTreeMap::new(),
        secrets: BTreeMap::new(),
        access_keys: BTreeMap::new(),
        forwardings: BTreeMap::new(),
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
        insert(&mut state, spec(name), None);
    }
    place(&mut state);
    assert_eq!(state.services["a"].machine(), Some("m1"));
    assert_eq!(state.services["b"].machine(), Some("m2"));
}

#[test]
fn least_loaded_qualifying_machine_wins() {
    let mut state = DesiredState {
        services: BTreeMap::new(),
        volumes: BTreeMap::new(),
        secrets: BTreeMap::new(),
        access_keys: BTreeMap::new(),
        forwardings: BTreeMap::new(),
        machines: [
            ("m1".to_string(), machine("m1", &[("gpu", "false")])),
            ("m2".to_string(), machine("m2", &[("gpu", "true")])),
            ("m3".to_string(), machine("m3", &[("gpu", "true")])),
        ]
        .into(),
    };
    let gpu = ServiceSpec {
        files: Vec::new(),
        devices: Vec::new(),
        cap_add: Vec::new(),
        shm_size: None,
        ulimits: BTreeMap::new(),
        mounts: Vec::new(),
        constraints: vec![LabelConstraint {
            key: "gpu".into(),
            value: "true".into(),
        }],
        ..spec("g1")
    };
    insert(&mut state, gpu.clone(), None);
    insert(
        &mut state,
        ServiceSpec {
            files: Vec::new(),
            devices: Vec::new(),
            cap_add: Vec::new(),
            shm_size: None,
            ulimits: BTreeMap::new(),
            mounts: Vec::new(),
            ports: Vec::new(),
            constraints: gpu.constraints.clone(),
            ..spec("g2")
        },
        None,
    );
    place(&mut state);
    // m1 never qualifies; among m2 and m3 the first is emptier, then the second.
    assert_eq!(state.services["g1"].machine(), Some("m2"));
    assert_eq!(state.services["g2"].machine(), Some("m3"));
}

#[test]
fn on_constraint_pins_to_the_named_machine() {
    let mut state = state_with_machines(&["m1", "m2"]);
    let pinned = ServiceSpec {
        files: Vec::new(),
        devices: Vec::new(),
        cap_add: Vec::new(),
        shm_size: None,
        ulimits: BTreeMap::new(),
        mounts: Vec::new(),
        on: Some("m2".into()),
        ..spec("p")
    };
    insert(&mut state, pinned, None);
    place(&mut state);
    assert_eq!(state.services["p"].machine(), Some("m2"));
}

#[test]
fn existing_assignment_is_kept_even_when_another_machine_is_emptier() {
    let mut state = state_with_machines(&["m1", "m2"]);
    insert(&mut state, spec("s"), Some("m2"));
    place(&mut state);
    assert_eq!(state.services["s"].machine(), Some("m2"));
}

#[test]
fn unplaceable_service_waits_with_a_reason() {
    let mut state = state_with_machines(&["m1"]);
    let gpu = ServiceSpec {
        files: Vec::new(),
        devices: Vec::new(),
        cap_add: Vec::new(),
        shm_size: None,
        ulimits: BTreeMap::new(),
        mounts: Vec::new(),
        constraints: vec![LabelConstraint {
            key: "gpu".into(),
            value: "true".into(),
        }],
        ..spec("g")
    };
    insert(&mut state, gpu.clone(), None);
    place(&mut state);
    assert_eq!(state.services["g"].machine(), None);
    assert_eq!(reason(&gpu, &state), "no Machine with label gpu=true");

    // A suitable Machine appears: the Service is placed without resubmission.
    state
        .machines
        .insert("m2".into(), machine("m2", &[("gpu", "true")]));
    place(&mut state);
    assert_eq!(state.services["g"].machine(), Some("m2"));
}

#[test]
fn waiting_reasons_name_the_missing_machine_or_label() {
    let state = state_with_machines(&["m1"]);
    let missing_machine = ServiceSpec {
        files: Vec::new(),
        devices: Vec::new(),
        cap_add: Vec::new(),
        shm_size: None,
        ulimits: BTreeMap::new(),
        mounts: Vec::new(),
        on: Some("m9".into()),
        ..spec("x")
    };
    assert_eq!(reason(&missing_machine, &state), "no Machine named m9");

    let mut m1 = machine("m1", &[]);
    let lacks_label = ServiceSpec {
        files: Vec::new(),
        devices: Vec::new(),
        cap_add: Vec::new(),
        shm_size: None,
        ulimits: BTreeMap::new(),
        mounts: Vec::new(),
        on: Some("m1".into()),
        constraints: vec![LabelConstraint {
            key: "gpu".into(),
            value: "true".into(),
        }],
        ..spec("y")
    };
    m1.labels.clear();
    assert_eq!(
        reason(&lacks_label, &state),
        "Machine m1 does not have label gpu=true"
    );
}

#[test]
fn machine_satisfies_checks_every_constraint() {
    let m = machine("m1", &[("gpu", "true"), ("tier", "fast")]);
    let both = ServiceSpec {
        files: Vec::new(),
        devices: Vec::new(),
        cap_add: Vec::new(),
        shm_size: None,
        ulimits: BTreeMap::new(),
        mounts: Vec::new(),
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
    assert!(!machine_satisfies(&m, &declared(&both), &BTreeMap::new())); // tier mismatch
    let ok = ServiceSpec {
        files: Vec::new(),
        devices: Vec::new(),
        cap_add: Vec::new(),
        shm_size: None,
        ulimits: BTreeMap::new(),
        mounts: Vec::new(),
        on: Some("m1".into()),
        constraints: vec![LabelConstraint {
            key: "gpu".into(),
            value: "true".into(),
        }],
        ..spec("z")
    };
    assert!(machine_satisfies(&m, &declared(&ok), &BTreeMap::new()));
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
        .unwrap_err()
        .to_string();
    assert!(err.contains("os"), "{err}");
    // Nothing was applied when a key was rejected.
    assert_eq!(
        state.machines["m1"].labels.get("os").map(String::as_str),
        Some("linux")
    );

    // An unknown Machine is refused rather than panicking.
    assert!(matches!(
        state.apply_label_changes("nope", BTreeMap::new(), vec![]),
        Err(Refusal::NotFound(_))
    ));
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

    state.create_service(spec("web"), &elsewhere()).unwrap();
    place(&mut state);
    assert_eq!(state.services["web"].machine(), Some("m1"));

    let err = state
        .create_service(spec("web"), &elsewhere())
        .unwrap_err()
        .to_string();
    assert!(err.contains("already exists"));

    // An update whose constraints no longer fit clears the assignment.
    let gpu_only = ServiceSpec {
        files: Vec::new(),
        devices: Vec::new(),
        cap_add: Vec::new(),
        shm_size: None,
        ulimits: BTreeMap::new(),
        mounts: Vec::new(),
        constraints: vec![LabelConstraint {
            key: "gpu".into(),
            value: "true".into(),
        }],
        ..spec("web")
    };
    state.update_service(gpu_only, &elsewhere()).unwrap();
    assert_eq!(state.services["web"].machine(), None);
    place(&mut state);
    assert_eq!(state.services["web"].machine(), Some("m2"));

    // An update that still fits keeps the assignment.
    state.update_service(spec("web"), &elsewhere()).unwrap();
    assert_eq!(state.services["web"].machine(), Some("m2"));

    assert!(matches!(
        state.delete_service("nope"),
        Err(Refusal::NotFound(_))
    ));
    state.delete_service("web").unwrap();
}

#[test]
fn service_status_follows_desired_and_observed() {
    let mut state = state_with_machines(&["m1"]);
    state.create_service(spec("web"), &elsewhere()).unwrap();
    place(&mut state);

    // Assigned, but the Keeper has not reported on it yet.
    let mut observed = ObservedState::default();
    observed.record_heartbeat("m1".into(), vec![], None, None, Instant::now());
    assert_eq!(
        state.services["web"].status(&state, &observed, &elsewhere(), Instant::now()),
        ServiceStatus::Starting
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
            start_error: None,
            ipv4: None,
            ipv6: None,
        }],
        None,
        None,
        Instant::now(),
    );
    assert_eq!(
        state.services["web"].status(&state, &observed, &elsewhere(), Instant::now()),
        ServiceStatus::Running
    );
    assert_eq!(state.services["web"].restart_count(&observed), Some(2));

    // Unassigned: waiting with a reason (m1 exists but carries no labels).
    state.services.get_mut("web").unwrap().withdraw();
    match state.services["web"].status(&state, &observed, &elsewhere(), Instant::now()) {
        ServiceStatus::Waiting { .. } => {}
        other => panic!("expected Waiting, got {other:?}"),
    }
}

#[test]
fn machine_stale_follows_the_heartbeat_age() {
    let mut observed = ObservedState::default();
    let now = Instant::now();

    // Never heard from: stale.
    assert!(observed.machine_is_stale("m1", now));

    observed.record_heartbeat("m1".into(), vec![], None, None, now);
    assert!(!observed.machine_is_stale("m1", now));
    assert_eq!(observed.heartbeat_age_secs("m1", now), Some(0));

    // Older than the threshold: stale.
    let later = now + Duration::from_secs(11);
    assert!(observed.machine_is_stale("m1", later));
    assert_eq!(observed.heartbeat_age_secs("m1", later), Some(11));
}

#[test]
fn dns_entries_use_the_instance_bridge_ip_not_the_machine_lan_ip() {
    let mut state = state_with_machines(&["m1", "m2"]);
    state.create_service(spec("web"), &elsewhere()).unwrap();
    state.create_service(spec("api"), &elsewhere()).unwrap();
    place(&mut state);

    let mut observed = ObservedState::default();
    let now = Instant::now();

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
            start_error: None,
            ipv4: Some("10.1.0.2".into()),
            ipv6: Some("fe00:1::2".into()),
        }],
        Some("192.168.1.10".parse().unwrap()),
        Some("fe00::10".parse().unwrap()),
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
            start_error: None,
            ipv4: Some("10.2.0.2".into()),
            ipv6: Some("fe00:2::2".into()),
        }],
        Some("192.168.1.11".parse().unwrap()),
        Some("fe00::11".parse().unwrap()),
        now,
    );

    let entries = dns_entries(&state, &observed);
    // Only api is running; web is still pulling.
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].name, "api");
    assert_eq!(entries[0].ipv4, "10.1.0.2");
    assert_eq!(entries[0].ipv6.as_deref(), Some("fe00:1::2"));

    // Now m2's instance starts running.
    observed.record_heartbeat(
        "m2".into(),
        vec![InstanceReport {
            service: "web".into(),
            phase: InstancePhase::Running,
            restart_count: 0,
            last_exit_code: None,
            start_error: None,
            ipv4: Some("10.2.0.2".into()),
            ipv6: Some("fe00:2::2".into()),
        }],
        Some("192.168.1.11".parse().unwrap()),
        Some("fe00::11".parse().unwrap()),
        now,
    );
    let entries = dns_entries(&state, &observed);
    assert_eq!(entries.len(), 2);
    // Sorted by name.
    assert_eq!(entries[0].name, "api");
    assert_eq!(entries[0].ipv4, "10.1.0.2");
    assert_eq!(entries[0].ipv6.as_deref(), Some("fe00:1::2"));
    assert_eq!(entries[1].name, "web");
    assert_eq!(entries[1].ipv4, "10.2.0.2");
    assert_eq!(entries[1].ipv6.as_deref(), Some("fe00:2::2"));
}

#[test]
fn dns_entries_skip_running_instances_with_no_bridge_ip_yet() {
    // A Running report whose network is not wired up yet must not produce an
    // entry: handing out a name with no address would send callers nowhere.
    let mut state = state_with_machines(&["m1"]);
    state.create_service(spec("web"), &elsewhere()).unwrap();
    place(&mut state);

    let mut observed = ObservedState::default();
    observed.record_heartbeat(
        "m1".into(),
        vec![InstanceReport {
            service: "web".into(),
            phase: InstancePhase::Running,
            restart_count: 0,
            last_exit_code: None,
            start_error: None,
            ipv4: None,
            ipv6: None,
        }],
        Some("192.168.1.10".parse().unwrap()),
        None,
        Instant::now(),
    );
    assert!(dns_entries(&state, &observed).is_empty());
}

#[test]
fn joining_machines_are_handed_distinct_subnet_indices() {
    let mut state = DesiredState::default();
    state.join_machine("m1".into(), BTreeMap::new()).unwrap();
    state.join_machine("m2".into(), BTreeMap::new()).unwrap();
    state.join_machine("m3".into(), BTreeMap::new()).unwrap();

    let indices: Vec<Option<u8>> = ["m1", "m2", "m3"]
        .iter()
        .map(|n| state.machines[*n].subnet_index)
        .collect();
    assert_eq!(indices, vec![Some(1), Some(2), Some(3)]);

    // Rejoining keeps the index: a Keeper restart must not move its Instances
    // to another subnet and invalidate every DNS entry in the cluster.
    state.join_machine("m2".into(), BTreeMap::new()).unwrap();
    assert_eq!(state.machines["m2"].subnet_index, Some(2));
}

#[test]
fn routing_peers_list_every_other_machine_that_has_reported_an_ip() {
    // Indices come from join_machine, so the Machines must go through it
    // rather than being inserted directly.
    let mut desired = DesiredState::default();
    for name in ["m1", "m2", "m3"] {
        desired.join_machine(name.into(), BTreeMap::new()).unwrap();
    }
    let mut observed = ObservedState::default();
    let now = Instant::now();
    // m3 has joined but not heartbeated: no LAN IP, so nobody can route to it.
    observed.record_heartbeat(
        "m1".into(),
        vec![],
        Some("192.168.1.10".parse().unwrap()),
        Some("fe00::10".parse().unwrap()),
        now,
    );
    observed.record_heartbeat(
        "m2".into(),
        vec![],
        Some("192.168.1.11".parse().unwrap()),
        Some("fe00::11".parse().unwrap()),
        now,
    );

    // From m1's point of view: m2 is a peer, m3 is not yet reachable.
    assert_eq!(
        routing_peers(&desired, &observed, "m1"),
        vec![RoutingPeer {
            subnet_index: 2,
            lan_ipv4: "192.168.1.11".parse().unwrap(),
            lan_ipv6: Some("fe00::11".parse().unwrap()),
        }]
    );
    // Sorted by subnet index regardless of join order.
    assert_eq!(
        routing_peers(&desired, &observed, "m3"),
        vec![
            RoutingPeer {
                subnet_index: 1,
                lan_ipv4: "192.168.1.10".parse().unwrap(),
                lan_ipv6: Some("fe00::10".parse().unwrap()),
            },
            RoutingPeer {
                subnet_index: 2,
                lan_ipv4: "192.168.1.11".parse().unwrap(),
                lan_ipv6: Some("fe00::11".parse().unwrap()),
            },
        ]
    );
}

#[test]
fn a_routing_peer_travels_with_its_addresses_as_text() {
    // Keepers and Coordinators of different versions exchange it, and a Keeper
    // reads back the assignment an older one saved.
    let json = r#"{"subnet_index":2,"lan_ipv4":"192.168.1.11","lan_ipv6":"fe00::11"}"#;
    let peer: RoutingPeer = serde_json::from_str(json).unwrap();
    assert_eq!(serde_json::to_string(&peer).unwrap(), json);
}

// ---- Machine ports (PRD 0002) ---------------------------------------------

fn port(number: u16) -> MachinePort {
    MachinePort {
        port: number,
        protocol: PortProtocol::Tcp,
        bind: PortBind::Any,
    }
}

fn with_ports(mut spec: ServiceSpec, ports: Vec<MachinePort>) -> ServiceSpec {
    spec.ports = ports;
    spec
}

#[test]
fn machine_ports_must_be_usable_and_declared_once() {
    assert!(validate_spec(&with_ports(spec("a"), vec![port(3425)])).is_ok());

    let zero = with_ports(spec("a"), vec![port(0)]);
    assert!(
        validate_spec(&zero)
            .unwrap_err()
            .to_string()
            .contains("between 1 and 65535")
    );

    let twice = with_ports(spec("a"), vec![port(3425), port(3425)]);
    assert!(
        validate_spec(&twice)
            .unwrap_err()
            .to_string()
            .contains("declared twice")
    );

    // One number, two protocols, is two Machine ports, not a duplicate.
    let both = with_ports(
        spec("a"),
        vec![
            port(3425),
            MachinePort {
                protocol: PortProtocol::Udp,
                ..port(3425)
            },
        ],
    );
    assert!(validate_spec(&both).is_ok());
}

#[test]
fn a_machine_port_keeps_a_service_off_the_machine_that_claims_it() {
    let mut state = state_with_machines(&["m1", "m2"]);
    insert(
        &mut state,
        with_ports(
            ServiceSpec {
                files: Vec::new(),
                devices: Vec::new(),
                cap_add: Vec::new(),
                shm_size: None,
                ulimits: BTreeMap::new(),
                mounts: Vec::new(),
                on: Some("m1".into()),
                ..spec("a")
            },
            vec![port(3425)],
        ),
        Some("m1"),
    );
    insert(&mut state, with_ports(spec("b"), vec![port(3425)]), None);
    place(&mut state);
    // m1 already answers on 3425/tcp, so b lands on m2 instead.
    assert_eq!(state.services["b"].machine(), Some("m2"));
}

#[test]
fn a_service_waiting_for_a_machine_port_says_which_one() {
    let mut state = state_with_machines(&["m1"]);
    insert(
        &mut state,
        with_ports(spec("a"), vec![port(3425)]),
        Some("m1"),
    );
    insert(&mut state, with_ports(spec("b"), vec![port(3425)]), None);
    place(&mut state);
    assert_eq!(state.services["b"].machine(), None);
    let reason = reason(state.services["b"].spec(), &state);
    assert!(reason.contains("3425"), "{reason}");
    assert!(reason.contains('a'), "{reason}");
}

#[test]
fn tcp_and_udp_on_one_number_do_not_conflict() {
    let mut state = state_with_machines(&["m1"]);
    insert(
        &mut state,
        with_ports(spec("a"), vec![port(3425)]),
        Some("m1"),
    );
    insert(
        &mut state,
        with_ports(
            spec("b"),
            vec![MachinePort {
                protocol: PortProtocol::Udp,
                ..port(3425)
            }],
        ),
        None,
    );
    place(&mut state);
    assert_eq!(state.services["b"].machine(), Some("m1"));
}

#[test]
fn a_pinned_machine_port_conflict_is_rejected_at_submission() {
    let mut state = state_with_machines(&["m1"]);
    insert(
        &mut state,
        with_ports(spec("a"), vec![port(3425)]),
        Some("m1"),
    );
    let pinned = with_ports(
        ServiceSpec {
            files: Vec::new(),
            devices: Vec::new(),
            cap_add: Vec::new(),
            shm_size: None,
            ulimits: BTreeMap::new(),
            mounts: Vec::new(),
            on: Some("m1".into()),
            ..spec("b")
        },
        vec![port(3425)],
    );
    let err = state
        .create_service(pinned, &elsewhere())
        .unwrap_err()
        .to_string();
    assert!(
        err.contains("3425") && err.contains("already a Machine port of 'a'"),
        "{err}"
    );

    // Nothing was inserted by the rejected submission.
    assert!(!state.services.contains_key("b"));
}

#[test]
fn updating_a_service_into_a_claimed_port_moves_it_off_that_machine() {
    let mut state = state_with_machines(&["m1", "m2"]);
    insert(
        &mut state,
        with_ports(
            ServiceSpec {
                files: Vec::new(),
                devices: Vec::new(),
                cap_add: Vec::new(),
                shm_size: None,
                ulimits: BTreeMap::new(),
                mounts: Vec::new(),
                on: Some("m1".into()),
                ..spec("a")
            },
            vec![port(3425)],
        ),
        Some("m1"),
    );
    insert(&mut state, spec("b"), Some("m1"));
    // b now claims the port a already has on m1: b's assignment is cleared and
    // placement puts it on the other Machine.
    state
        .update_service(with_ports(spec("b"), vec![port(3425)]), &elsewhere())
        .unwrap();
    assert_eq!(state.services["b"].machine(), None);
    place(&mut state);
    assert_eq!(state.services["b"].machine(), Some("m2"));
}

#[test]
fn a_machine_port_does_not_pin_its_service() {
    // A Service with a Machine port is placed by the normal rules, and moves
    // when its Machine does: declaring a port costs no failover.
    let mut state = state_with_machines(&["m1", "m2"]);
    insert(&mut state, with_ports(spec("a"), vec![port(3425)]), None);
    place(&mut state);
    assert_eq!(state.services["a"].machine(), Some("m1"));

    // Its Machine goes away: clearing the assignment is enough to place it on
    // the surviving one, port and all.
    state.services.get_mut("a").unwrap().withdraw();
    state.machines.remove("m1");
    place(&mut state);
    assert_eq!(state.services["a"].machine(), Some("m2"));
}

#[test]
fn machine_port_labels_read_as_the_operator_writes_them() {
    assert_eq!(port(3425).label(), "3425");
    assert_eq!(
        MachinePort {
            protocol: PortProtocol::Udp,
            ..port(3425)
        }
        .label(),
        "3425/udp"
    );
    assert_eq!(
        MachinePort {
            bind: PortBind::Loopback,
            ..port(3430)
        }
        .label(),
        "127.0.0.1:3430"
    );
}

// ---- Volumes and Pinned Services (stories 38-44) ----------------------------

fn with_mount(mut spec: ServiceSpec, volume: &str, path: &str) -> ServiceSpec {
    spec.mounts.push(crate::domain::Mount {
        volume: volume.into(),
        path: path.into(),
    });
    spec
}

fn state_with_volume(machines: &[&str], volume: &str, on: &str) -> DesiredState {
    let mut state = state_with_machines(machines);
    state.create_volume(volume.into(), on.into()).unwrap();
    state
}

#[test]
fn a_volume_is_declared_once_and_needs_a_usable_name() {
    let mut state = state_with_machines(&["m1"]);
    assert!(state.create_volume("data".into(), "m1".into()).is_ok());
    assert_eq!(state.volumes["data"].machine, "m1");
    assert!(
        state
            .create_volume("data".into(), "m1".into())
            .unwrap_err()
            .to_string()
            .contains("already exists")
    );
    for bad in ["", "-data", "a b", "../escape"] {
        assert!(
            state.create_volume(bad.into(), "m1".into()).is_err(),
            "volume name {bad:?} should be rejected"
        );
    }
}

#[test]
fn a_volume_can_be_declared_on_a_machine_that_has_not_joined_yet() {
    let mut state = state_with_machines(&["m1"]);
    // The Volume waits for its Machine, like a Service waits for its Machine.
    assert!(state.create_volume("data".into(), "m9".into()).is_ok());
    assert_eq!(state.volumes["data"].machine, "m9");
}

#[test]
fn a_service_using_a_volume_runs_only_on_that_volumes_machine() {
    let mut state = state_with_volume(&["m1", "m2"], "data", "m2");
    state
        .create_service(with_mount(spec("web"), "data", "/config"), &elsewhere())
        .unwrap();
    place(&mut state);
    // m1 is emptier, but the data is on m2 and never moves.
    assert_eq!(state.services["web"].machine(), Some("m2"));
}

#[test]
fn a_service_waiting_for_its_volumes_machine_says_so() {
    let mut state = state_with_volume(&["m1"], "data", "m3");
    state
        .create_service(with_mount(spec("web"), "data", "/config"), &elsewhere())
        .unwrap();
    place(&mut state);
    assert_eq!(state.services["web"].machine(), None);
    let reason = reason(state.services["web"].spec(), &state);
    assert!(
        reason.contains("no Machine named m3") && reason.contains("data"),
        "unexpected reason: {reason}"
    );
}

#[test]
fn a_service_must_mount_a_declared_volume_at_a_usable_path() {
    let mut state = state_with_volume(&["m1"], "data", "m1");
    // Not declared: refused at submission, not left waiting.
    let err = state
        .create_service(with_mount(spec("a"), "nope", "/config"), &elsewhere())
        .unwrap_err()
        .to_string();
    assert!(err.contains("no Volume named 'nope'"), "{err}");

    for bad in [
        "config",
        "/",
        "//",
        "/a/../proc",
        "//proc",
        "/a/./b",
        "/proc",
        "/dev/null",
        "/sys/fs",
        "/etc/hosts",
        "/etc",
        "/etc/",
    ] {
        let err = state
            .create_service(with_mount(spec("a"), "data", bad), &elsewhere())
            .unwrap_err()
            .to_string();
        assert!(err.contains("mount path"), "path {bad:?} gave: {err}");
    }
    assert!(state.services.is_empty());

    // One Volume mounted twice in one Service is one mount written twice.
    let twice = with_mount(with_mount(spec("a"), "data", "/one"), "data", "/two");
    assert!(
        state
            .create_service(twice, &elsewhere())
            .unwrap_err()
            .to_string()
            .contains("mounted twice")
    );
}

#[test]
fn a_volume_never_hides_one_declared_before_it() {
    let mut state = state_with_volume(&["m1"], "outer", "m1");
    state.create_volume("inner".into(), "m1".into()).unwrap();
    let mounts = |a: &str, b: &str| with_mount(with_mount(spec("a"), "outer", a), "inner", b);
    for (first, second) in [
        ("/data", "/data"),
        ("/data", "/data/"),
        ("/data/", "/data"),
        ("/data/sub", "/data"),
    ] {
        let err = validate_spec(&mounts(first, second))
            .unwrap_err()
            .to_string();
        assert!(err.contains("would hide Volume 'outer'"), "{err}");
    }
    for (first, second) in [("/data", "/data/sub"), ("/data", "/data2"), ("/a/", "/b")] {
        validate_spec(&mounts(first, second)).unwrap();
    }
}

#[test]
fn a_service_name_leaves_room_in_the_host_name() {
    validate_spec(&spec(&"x".repeat(56))).unwrap();
    assert!(validate_spec(&spec(&"x".repeat(57))).is_err());
}

#[test]
fn environment_variables_are_ones_a_process_can_have() {
    let with_env = |key: &str, value: &str| {
        let mut spec = spec("a");
        spec.env.insert(key.into(), EnvValue::Literal(value.into()));
        spec
    };
    validate_spec(&with_env("A", "b=c d")).unwrap();
    for (key, value) in [("", "v"), ("A=B", "v"), ("A\0", "v"), ("A", "v\0")] {
        let refusal = validate_spec(&with_env(key, value));
        assert!(refusal.is_err(), "{key:?}={value:?}");
    }

    let mut state = DesiredState::default();
    let err = state
        .create_secret("key".into(), "hunter2\0".into())
        .unwrap_err()
        .to_string();
    assert!(!err.contains("hunter2"), "{err}");
    state.create_secret("key".into(), "v".into()).unwrap();
    assert!(state.update_secret("key", "v\0".into()).is_err());
}

#[test]
fn a_service_cannot_reach_two_machines_data_or_contradict_its_volume() {
    let mut state = state_with_volume(&["m1", "m2"], "data", "m1");
    state.create_volume("other".into(), "m2".into()).unwrap();

    // Data never moves, so one Instance cannot mount two Machines' Volumes.
    let two_machines = with_mount(with_mount(spec("a"), "data", "/one"), "other", "/two");
    let err = state
        .create_service(two_machines, &elsewhere())
        .unwrap_err()
        .to_string();
    assert!(err.contains("different Machines"), "{err}");

    // A declaration pinned elsewhere can never be placed: refused now.
    let contradicting = ServiceSpec {
        files: Vec::new(),
        devices: Vec::new(),
        cap_add: Vec::new(),
        shm_size: None,
        ulimits: BTreeMap::new(),
        on: Some("m2".into()),
        ..with_mount(spec("b"), "data", "/config")
    };
    let err = state
        .create_service(contradicting, &elsewhere())
        .unwrap_err()
        .to_string();
    assert!(err.contains("Volume 'data' is on m1"), "{err}");
}

#[test]
fn deleting_a_volume_in_use_is_refused_and_names_its_users() {
    let mut state = state_with_volume(&["m1"], "data", "m1");
    state
        .create_service(with_mount(spec("web"), "data", "/config"), &elsewhere())
        .unwrap();
    let err = state.delete_volume("data").unwrap_err().to_string();
    assert!(err.contains("used by Services: web"), "{err}");
    assert!(state.volumes.contains_key("data"));

    // Removing the Service leaves the data (story 40): the Volume stays, and
    // can then be deleted on its own.
    state.delete_service("web").unwrap();
    assert_eq!(state.volumes["data"].state, VolumeState::Active);
    state.delete_volume("data").unwrap();
    assert_eq!(state.volumes["data"].state, VolumeState::Deleting);
    assert!(matches!(
        state.delete_volume("nope"),
        Err(Refusal::NotFound(_))
    ));
}

#[test]
fn a_volume_shows_which_services_use_it_and_which_machine_holds_it() {
    let mut state = state_with_volume(&["m1"], "data", "m1");
    state
        .create_service(with_mount(spec("web"), "data", "/config"), &elsewhere())
        .unwrap();
    assert_eq!(state.volume_users("data"), vec!["web".to_string()]);
    assert_eq!(
        state.volume_names_on("m1", VolumeState::Active),
        vec!["data".to_string()]
    );
    assert!(state.volume_names_on("m2", VolumeState::Active).is_empty());
}

#[test]
fn an_access_key_in_a_state_file_is_the_hex_sha_256_of_its_secret() {
    // The SHA-256 test vector for "abc". Hashing or writing it differently would
    // lock out every key already handed out.
    let saved = r#"{"name":"laptop","hash":"ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"}"#;
    let key: AccessKeyRecord = serde_json::from_str(saved).unwrap();
    assert!(key.hash.matches("abc"));
    assert!(!key.hash.matches("abd"));
    assert_eq!(serde_json::to_string(&key).unwrap(), saved);
}

#[test]
fn access_keys_are_hashed_and_revocable() {
    let mut state = DesiredState::default();
    let key = "the key's secret";
    state.create_access_key("laptop".into(), key).unwrap();
    assert_eq!(state.verify_access_key(key), Some("laptop"));
    assert!(state.create_access_key("laptop".into(), "x").is_err());
    state.revoke_access_key("laptop").unwrap();
    assert_eq!(state.verify_access_key(key), None);
}

#[test]
fn coordinator_is_a_reserved_service_name() {
    let mut state = DesiredState::default();
    let spec = ServiceSpec {
        files: Vec::new(),
        devices: Vec::new(),
        cap_add: Vec::new(),
        shm_size: None,
        ulimits: BTreeMap::new(),
        name: "coordinator".into(),
        image: "alpine".into(),
        command: None,
        env: BTreeMap::new(),
        user: None,
        on: None,
        constraints: Vec::new(),
        ports: Vec::new(),
        mounts: Vec::new(),
    };
    assert!(state.create_service(spec, &elsewhere()).is_err());
}

// ---- Declared Files (PRD 0006) ---------------------------------------------

fn with_file(mut spec: ServiceSpec, path: &str, content: &str) -> ServiceSpec {
    spec.files.push(crate::domain::DeclaredFile {
        path: path.into(),
        content: crate::domain::FileContent::Inline(content.into()),
    });
    spec
}

#[test]
fn a_declared_file_needs_an_absolute_path_and_travels_with_the_service() {
    let mut state = state_with_machines(&["m1"]);
    state
        .create_service(
            with_file(spec("web"), "/etc/app/config.yaml", "a: 1\n"),
            &elsewhere(),
        )
        .unwrap();
    assert_eq!(
        state.services["web"].spec().files[0].content,
        crate::domain::FileContent::Inline("a: 1\n".into())
    );

    for bad in ["etc/app.yaml", "/", "/etc/app/", "/etc/../x", "/etc/./x"] {
        let err = state
            .create_service(with_file(spec("bad"), bad, "x"), &elsewhere())
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("Declared File path"),
            "{bad:?} should be rejected: {err}"
        );
    }
    // roddare mounts these itself.
    for reserved in ["/etc/hosts", "/etc/resolv.conf", "/proc/self/status"] {
        assert!(
            state
                .create_service(with_file(spec("res"), reserved, "x"), &elsewhere())
                .is_err(),
            "{reserved:?} should be rejected"
        );
    }
}

#[test]
fn declared_files_must_not_overlap_each_other_or_a_volume() {
    let mut state = state_with_volume(&["m1"], "data", "m1");
    let twice = with_file(
        with_file(spec("web"), "/etc/app/config.yaml", "a"),
        "/etc/app/config.yaml",
        "b",
    );
    assert!(
        state
            .create_service(twice, &elsewhere())
            .unwrap_err()
            .to_string()
            .contains("overlaps another Declared File")
    );

    // One path the parent of the other: the mount order would be a guess.
    let nested = with_file(
        with_file(spec("web"), "/etc/app", "a"),
        "/etc/app/config.yaml",
        "b",
    );
    assert!(state.create_service(nested, &elsewhere()).is_err());

    // A Declared File inside a Volume, and the other way round.
    let inside = with_file(
        with_mount(spec("web"), "data", "/config"),
        "/config/app.yaml",
        "a",
    );
    let err = state
        .create_service(inside, &elsewhere())
        .unwrap_err()
        .to_string();
    assert!(err.contains("overlaps Volume 'data'"), "{err}");

    // Siblings that only share a name prefix do not overlap.
    let siblings = with_file(
        with_file(spec("web"), "/etc/app/config.yaml", "a"),
        "/etc/apps/config.yaml",
        "b",
    );
    assert!(state.create_service(siblings, &elsewhere()).is_ok());
}

#[test]
fn a_declared_file_does_not_pin_the_service() {
    let mut state = state_with_machines(&["m1", "m2"]);
    state
        .create_service(
            with_file(spec("web"), "/etc/app/config.yaml", "a"),
            &elsewhere(),
        )
        .unwrap();
    place(&mut state);
    assert!(state.volumes.is_empty());
    assert!(state.services["web"].machine().is_some());
    // Not pinned: the Machine it landed on is not a constraint of the spec.
    assert!(machine_satisfies(
        &machine("m2", &[]),
        &state.services["web"],
        &state.volumes
    ));
}

#[test]
fn a_declared_file_beyond_the_size_limit_is_rejected() {
    let mut state = state_with_machines(&["m1"]);
    let big = "x".repeat(super::validation::MAX_DECLARED_FILE_BYTES + 1);
    let err = state
        .create_service(
            with_file(spec("web"), "/etc/app/big.txt", &big),
            &elsewhere(),
        )
        .unwrap_err()
        .to_string();
    assert!(err.contains("too large"), "{err}");
    let at_limit = "x".repeat(super::validation::MAX_DECLARED_FILE_BYTES);
    assert!(
        state
            .create_service(
                with_file(spec("web"), "/etc/app/at.txt", &at_limit),
                &elsewhere()
            )
            .is_ok()
    );
}

fn with_file_secret(mut spec: ServiceSpec, path: &str, secret: &str) -> ServiceSpec {
    spec.files.push(crate::domain::DeclaredFile {
        path: path.into(),
        content: crate::domain::FileContent::Secret(crate::domain::SecretRef {
            secret: secret.into(),
        }),
    });
    spec
}

#[test]
fn a_declared_file_must_have_exactly_one_content_or_secret() {
    let missing = b"kind: service\nname: web\nimage: alpine\nfiles:\n  - path: /etc/app/a\n";
    let err = roddare_sdk::parse_declarations(missing)
        .unwrap_err()
        .to_string();
    assert!(err.contains("either content or secret"), "{err}");

    let both = b"kind: service\nname: web\nimage: alpine\nfiles:\n  - path: /etc/app/a\n    content: x\n    secret: key\n";
    let err = roddare_sdk::parse_declarations(both)
        .unwrap_err()
        .to_string();
    assert!(err.contains("not both"), "{err}");

    let mut state = state_with_machines(&["m1"]);
    let invalid = with_file_secret(spec("web"), "/etc/app/a", "bad name");
    let err = state
        .create_service(invalid, &elsewhere())
        .unwrap_err()
        .to_string();
    assert!(err.contains("invalid secret name"), "{err}");
}

#[test]
fn a_declared_file_from_a_secret_resolves_only_for_keepers() {
    let mut state = state_with_machines(&["m1"]);
    state
        .create_secret("hy-cert".into(), "cert-one".into())
        .unwrap();
    state
        .create_service(
            with_file_secret(spec("hysteria"), "/certs/hy.pem", "hy-cert"),
            &elsewhere(),
        )
        .unwrap();
    place(&mut state);

    // Desired state keeps the reference, never the value.
    let file = &state.services["hysteria"].spec().files[0];
    assert_eq!(
        file.content,
        crate::domain::FileContent::Secret(crate::domain::SecretRef {
            secret: "hy-cert".into(),
        })
    );
    assert_eq!(state.secret_users("hy-cert"), vec!["hysteria"]);

    let assigned = &state.services_assigned_to("m1")[0];
    assert_eq!(
        assigned.files[0].content,
        crate::domain::FileContent::Resolved {
            secret: crate::domain::SecretRef {
                secret: "hy-cert".into(),
            },
            content: "cert-one".into(),
        }
    );
    // The resolved spec crosses the wire to the Keeper and back.
    let wire = serde_json::to_string(assigned).unwrap();
    assert_eq!(
        serde_json::from_str::<ServiceSpec>(&wire).unwrap(),
        *assigned
    );
    let before = assigned.spec_json();

    // Writing the same value leaves the resolved spec unchanged.
    state.update_secret("hy-cert", "cert-one".into()).unwrap();
    assert_eq!(state.services_assigned_to("m1")[0].spec_json(), before);

    // Replacing the value changes the resolved spec, restarting the Instance.
    state.update_secret("hy-cert", "cert-two".into()).unwrap();
    let after = &state.services_assigned_to("m1")[0];
    assert_ne!(after.spec_json(), before);
    assert_eq!(
        after.files[0].content,
        crate::domain::FileContent::Resolved {
            secret: crate::domain::SecretRef {
                secret: "hy-cert".into(),
            },
            content: "cert-two".into(),
        }
    );

    // The API view and export show the reference, never the value.
    let view = serde_json::to_string(&state.services["hysteria"].spec()).unwrap();
    assert!(view.contains("\"secret\":\"hy-cert\""), "{view}");
    assert!(!view.contains("cert-two"), "{view}");
    let exported = roddare_sdk::render_declarations(&state.export_declarations()).unwrap();
    assert!(exported.contains("secret: hy-cert"), "{exported}");
    assert!(!exported.contains("cert-two"), "{exported}");
}

#[test]
fn a_service_waiting_for_a_file_secret_starts_when_it_exists() {
    let mut state = state_with_machines(&["m1"]);
    state
        .create_service(
            with_file_secret(spec("hysteria"), "/certs/hy.pem", "hy-cert"),
            &elsewhere(),
        )
        .unwrap();
    place(&mut state);
    assert_eq!(state.services["hysteria"].machine(), None);
    assert_eq!(
        reason(state.services["hysteria"].spec(), &state),
        "no Secret named 'hy-cert'"
    );

    state
        .create_secret("hy-cert".into(), "cert".into())
        .unwrap();
    place(&mut state);
    assert_eq!(state.services["hysteria"].machine(), Some("m1"));

    state.delete_secret("hy-cert").unwrap();
    assert_eq!(state.services["hysteria"].machine(), None);
    assert_eq!(
        reason(state.services["hysteria"].spec(), &state),
        "no Secret named 'hy-cert'"
    );
}

#[test]
fn a_file_secret_beyond_the_size_limit_is_rejected_at_both_entry_points() {
    let limit = super::validation::MAX_DECLARED_FILE_BYTES;
    let big = "x".repeat(limit + 1);

    // The Secret is written after the Service declaration.
    let mut state = state_with_machines(&["m1"]);
    state
        .create_service(
            with_file_secret(spec("hysteria"), "/certs/hy.pem", "hy-cert"),
            &elsewhere(),
        )
        .unwrap();
    let err = state
        .create_secret("hy-cert".into(), big.clone())
        .unwrap_err()
        .to_string();
    assert!(err.contains("too large"), "{err}");
    state
        .create_secret("hy-cert".into(), "x".repeat(limit))
        .unwrap();
    assert!(
        state
            .update_secret("hy-cert", big.clone())
            .unwrap_err()
            .to_string()
            .contains("too large")
    );

    // A Secret already too large (for example from an older state) is refused
    // when the Service is declared.
    let mut state = state_with_machines(&["m1"]);
    state.secrets.insert(
        "hy-cert".into(),
        crate::domain::coordinator::Secret {
            name: "hy-cert".into(),
            value: big,
        },
    );
    let err = state
        .create_service(
            with_file_secret(spec("hysteria"), "/certs/hy.pem", "hy-cert"),
            &elsewhere(),
        )
        .unwrap_err()
        .to_string();
    assert!(err.contains("too large"), "{err}");
}

#[test]
fn changing_a_declared_file_replaces_the_instance() {
    // The Keeper replaces an Instance whose spec changed, and the spec carries
    // the Declared File's content, so new content reaches the Instance with the
    // restart (PRD 0006).
    let mut state = state_with_machines(&["m1"]);
    state
        .create_service(
            with_file(spec("web"), "/etc/app/config.yaml", "a: 1\n"),
            &elsewhere(),
        )
        .unwrap();
    let before = state.services["web"].spec().spec_json();
    let changed = with_file(spec("web"), "/etc/app/config.yaml", "a: 2\n");
    state.update_service(changed, &elsewhere()).unwrap();
    assert_ne!(state.services["web"].spec().spec_json(), before);
}

// ---- Secrets (issue #41) ----------------------------------------------------

#[test]
fn secrets_are_referenced_by_name_and_resolved_only_for_keepers() {
    use crate::domain::{EnvValue, SecretRef};

    let mut state = state_with_machines(&["m1"]);
    state
        .create_secret("dynu-api-key".into(), "old-key".into())
        .unwrap();
    let referenced = ServiceSpec {
        env: [(
            "DYNU_API_KEY".to_string(),
            EnvValue::Secret(SecretRef {
                secret: "dynu-api-key".into(),
            }),
        )]
        .into(),
        ..spec("gateway")
    };
    state
        .create_service(referenced.clone(), &elsewhere())
        .unwrap();
    place(&mut state);
    assert_eq!(state.services["gateway"].machine(), Some("m1"));
    assert_eq!(state.secret_users("dynu-api-key"), vec!["gateway"]);
    // The Desired state keeps the reference, never the resolved value.
    assert_eq!(
        state.services["gateway"].spec().env["DYNU_API_KEY"],
        EnvValue::Secret(SecretRef {
            secret: "dynu-api-key".into(),
        })
    );

    let before = state.services_assigned_to("m1")[0].spec_json();
    let assigned = &state.services_assigned_to("m1")[0];
    assert_eq!(
        assigned.env["DYNU_API_KEY"],
        EnvValue::Literal("old-key".into())
    );

    // Replacing the Secret changes the resolved spec the Keeper receives, so
    // reconcile replaces the Instance and only the referencing Service.
    state
        .update_secret("dynu-api-key", "new-key".into())
        .unwrap();
    let after = state.services_assigned_to("m1")[0].spec_json();
    assert_ne!(after, before);
    assert_eq!(
        state.services_assigned_to("m1")[0].env["DYNU_API_KEY"],
        EnvValue::Literal("new-key".into())
    );

    // The API shape of a reference and of a literal both round-trip.
    let json = serde_json::to_string(&referenced).unwrap();
    assert!(json.contains("\"DYNU_API_KEY\":{\"secret\":\"dynu-api-key\"}"));
    let back: ServiceSpec = serde_json::from_str(&json).unwrap();
    assert_eq!(back, referenced);
    let literal: ServiceSpec =
        serde_json::from_str(r#"{"name":"web","image":"alpine","env":{"A":"1"}}"#).unwrap();
    assert_eq!(literal.env["A"], EnvValue::Literal("1".into()));
}

#[test]
fn a_service_referencing_a_missing_secret_waits_until_it_exists() {
    use crate::domain::{EnvValue, SecretRef};

    let mut state = state_with_machines(&["m1"]);
    let spec = ServiceSpec {
        env: [(
            "KEY".to_string(),
            EnvValue::Secret(SecretRef {
                secret: "missing".into(),
            }),
        )]
        .into(),
        ..spec("web")
    };
    state.create_service(spec, &elsewhere()).unwrap();
    place(&mut state);
    assert_eq!(state.services["web"].machine(), None);
    assert_eq!(
        reason(state.services["web"].spec(), &state),
        "no Secret named 'missing'"
    );

    // Creating the Secret lets the waiting Service be placed.
    state
        .create_secret("missing".into(), "value".into())
        .unwrap();
    place(&mut state);
    assert_eq!(state.services["web"].machine(), Some("m1"));

    // Removing it sends the Service back to waiting with the same reason.
    state.delete_secret("missing").unwrap();
    assert_eq!(state.services["web"].machine(), None);
    assert_eq!(
        reason(state.services["web"].spec(), &state),
        "no Secret named 'missing'"
    );
}

#[test]
fn secrets_have_unique_usable_names_and_a_value_to_replace() {
    let mut state = DesiredState::default();
    assert!(state.create_secret("key".into(), "v".into()).is_ok());
    assert!(
        state
            .create_secret("key".into(), "other".into())
            .unwrap_err()
            .to_string()
            .contains("already exists")
    );
    for bad in ["", "-key", "a b", "../escape"] {
        assert!(
            state.create_secret(bad.into(), "v".into()).is_err(),
            "secret name {bad:?} should be rejected"
        );
    }
    state.update_secret("key", "v2".into()).unwrap();
    assert!(matches!(
        state.update_secret("nope", "v".into()),
        Err(Refusal::NotFound(_))
    ));
    assert_eq!(state.secrets["key"].value, "v2");
}

// ---- Declaration files (PRD 0007, ADR 0011) ----

use crate::domain::{EnvValue, SecretRef};
use roddare_sdk::{Declaration, VolumeRequest};

fn service_declaration(name: &str) -> Declaration {
    Declaration::Service(spec(name))
}

fn volume_declaration(name: &str, machine: &str) -> Declaration {
    Declaration::Volume(VolumeRequest {
        name: name.into(),
        machine: machine.into(),
    })
}

fn mounted(name: &str, volume: &str) -> ServiceSpec {
    let mut spec = spec(name);
    spec.mounts.push(crate::domain::Mount {
        volume: volume.into(),
        path: "/data".into(),
    });
    spec
}

#[test]
fn apply_creates_and_replaces_and_never_removes() {
    let mut state = state_with_machines(&["m1"]);
    state.create_service(spec("outside"), &elsewhere()).unwrap();

    let diff = state
        .apply_declarations(
            vec![volume_declaration("data", "m1"), service_declaration("web")],
            &elsewhere(),
        )
        .unwrap();
    assert_eq!(diff.add, vec!["service/web", "volume/data"]);
    assert!(diff.change.is_empty());
    place(&mut state);
    assert_eq!(state.services["web"].machine(), Some("m1"));

    // A declaration is complete: a field the file leaves out is dropped.
    let mut web = spec("web");
    web.ports = vec![MachinePort {
        port: 8080,
        protocol: PortProtocol::Tcp,
        bind: PortBind::Any,
    }];
    let diff = state
        .apply_declarations(vec![Declaration::Service(web)], &elsewhere())
        .unwrap();
    assert_eq!(diff.change, vec!["service/web"]);
    assert_eq!(state.services["web"].spec().ports.len(), 1);
    let diff = state
        .apply_declarations(vec![service_declaration("web")], &elsewhere())
        .unwrap();
    assert_eq!(diff.change, vec!["service/web"]);
    assert!(state.services["web"].spec().ports.is_empty());

    // What the file does not name is untouched, and nothing is removed.
    assert!(state.services.contains_key("outside"));
    assert!(state.volumes.contains_key("data"));
    assert_eq!(state.services["web"].machine(), Some("m1"));
}

#[test]
fn a_volume_being_deleted_keeps_its_name_until_its_machine_confirms() {
    let mut state = state_with_volume(&["m1", "m2"], "data", "m1");
    state.delete_volume("data").unwrap();
    assert_eq!(state.volume_names_on("m1", VolumeState::Deleting), ["data"]);
    assert!(state.volume_names_on("m1", VolumeState::Active).is_empty());
    assert!(state.export_declarations().is_empty());
    // Removing it again is no news.
    state.delete_volume("data").unwrap();

    // Neither the Volume nor its name can be used, on any Machine.
    let mounting = with_mount(spec("web"), "data", "/data");
    state.create_service(spec("web"), &elsewhere()).unwrap();
    let again = |machine| vec![volume_declaration("data", machine)];
    for refusal in [
        state.create_volume("data".into(), "m1".into()),
        state.create_volume("data".into(), "m2".into()),
        state.update_service(mounting.clone(), &elsewhere()),
        state
            .apply_declarations(again("m1"), &elsewhere())
            .map(|_| ()),
        state
            .apply_declarations(again("m2"), &elsewhere())
            .map(|_| ()),
    ] {
        let Err(Refusal::Conflict(message)) = refusal else {
            panic!("{refusal:?}");
        };
        assert!(message.contains("is being deleted"), "{message}");
    }

    // Only its own Machine can say that the data is gone.
    let data = ["data".to_string()];
    assert!(!state.confirm_volume_deletions("m2", &data));
    assert!(state.confirm_volume_deletions("m1", &data));
    assert!(state.volumes.is_empty());

    // The name is free again, and an old confirmation does not touch the new one.
    state.create_volume("data".into(), "m1".into()).unwrap();
    assert!(!state.confirm_volume_deletions("m1", &data));
    state.update_service(mounting, &elsewhere()).unwrap();
}

#[test]
fn a_file_cannot_move_a_volume_to_another_machine() {
    let mut state = state_with_machines(&["m1", "m2"]);
    state
        .apply_declarations(
            vec![
                volume_declaration("data", "m1"),
                Declaration::Service(mounted("db", "data")),
            ],
            &elsewhere(),
        )
        .unwrap();
    let before = state.clone();

    let err = state
        .apply_declarations(
            vec![service_declaration("web"), volume_declaration("data", "m2")],
            &elsewhere(),
        )
        .unwrap_err()
        .to_string();
    assert!(
        err.contains("'data'") && err.contains("m1") && err.contains("m2"),
        "{err}"
    );
    assert_eq!(state, before);
}

#[test]
fn a_rejected_object_leaves_the_state_as_it_was() {
    let mut state = state_with_machines(&["m1"]);
    state.create_service(spec("outside"), &elsewhere()).unwrap();
    let before = state.clone();

    // 'web' mounts a Volume neither the file nor the cluster declares.
    let err = state
        .apply_declarations(
            vec![
                service_declaration("api"),
                Declaration::Service(mounted("web", "missing")),
            ],
            &elsewhere(),
        )
        .unwrap_err()
        .to_string();
    assert!(err.contains("missing"), "{err}");
    assert_eq!(state, before);

    // A name declared twice for one kind is rejected; kinds are separate
    // namespaces, so a Volume and a Service may share a name.
    let err = state
        .apply_declarations(
            vec![service_declaration("api"), service_declaration("api")],
            &elsewhere(),
        )
        .unwrap_err()
        .to_string();
    assert!(err.contains("twice"), "{err}");
    state
        .apply_declarations(
            vec![volume_declaration("api", "m1"), service_declaration("api")],
            &elsewhere(),
        )
        .unwrap();
    assert!(state.services.contains_key("api"));
    assert!(state.volumes.contains_key("api"));
}

#[test]
fn order_in_the_file_does_not_matter() {
    let mut state = state_with_machines(&["m1"]);
    // The Service comes before the Volume it mounts.
    state
        .apply_declarations(
            vec![
                Declaration::Service(mounted("web", "data")),
                volume_declaration("data", "m1"),
            ],
            &elsewhere(),
        )
        .unwrap();
    place(&mut state);
    assert_eq!(state.services["web"].machine(), Some("m1"));
}

#[test]
fn delete_removes_what_the_file_names_and_refuses_a_volume_still_in_use() {
    let mut state = state_with_machines(&["m1"]);
    state
        .apply_declarations(
            vec![
                Declaration::Service(mounted("web", "data")),
                volume_declaration("data", "m1"),
            ],
            &elsewhere(),
        )
        .unwrap();

    // A name the cluster no longer has is ignored.
    state
        .delete_declarations(vec![service_declaration("gone")])
        .unwrap();

    // A Service outside the file mounts the Volume: refused, nothing removed.
    state
        .create_service(mounted("other", "data"), &elsewhere())
        .unwrap();
    let before = state.clone();
    let err = state
        .delete_declarations(vec![
            service_declaration("web"),
            volume_declaration("data", "m1"),
        ])
        .unwrap_err()
        .to_string();
    assert!(err.contains("other"), "{err}");
    assert_eq!(state, before);

    // The file's own Services and the Volume they mount go together.
    state
        .delete_declarations(vec![service_declaration("other")])
        .unwrap();
    state
        .delete_declarations(vec![
            service_declaration("web"),
            volume_declaration("data", "m1"),
        ])
        .unwrap();
    assert!(state.services.is_empty());
    assert_eq!(state.volumes["data"].state, VolumeState::Deleting);
}

#[test]
fn export_round_trips_into_an_empty_cluster_and_carries_no_secret_value() {
    let mut state = state_with_machines(&["m1"]);
    state
        .create_secret("password".into(), "hunter2".into())
        .unwrap();
    let mut web = spec("web");
    web.env.insert(
        "PW".into(),
        EnvValue::Secret(SecretRef {
            secret: "password".into(),
        }),
    );
    state
        .apply_declarations(
            vec![Declaration::Service(web), volume_declaration("data", "m1")],
            &elsewhere(),
        )
        .unwrap();

    let file = roddare_sdk::render_declarations(&state.export_declarations()).unwrap();
    assert!(!file.contains("hunter2"), "{file}");
    assert!(file.contains("secret: password"), "{file}");

    let mut rebuilt = state_with_machines(&["m1"]);
    rebuilt
        .create_secret("password".into(), "hunter2".into())
        .unwrap();
    rebuilt
        .apply_declarations(
            roddare_sdk::parse_declarations(file.as_bytes()).unwrap(),
            &elsewhere(),
        )
        .unwrap();
    assert_eq!(rebuilt.services, state.services);
    assert_eq!(rebuilt.volumes, state.volumes);
}

#[test]
fn exit_reasons_are_readable_for_codes_and_signals() {
    assert_eq!(exit_reason(42), "exited with code 42");
    assert_eq!(exit_reason(137), "killed by signal 9 (SIGKILL)");
    assert_eq!(exit_reason(143), "killed by signal 15 (SIGTERM)");
    assert_eq!(exit_reason(200), "exited with code 200");
}

// ---- Stale Machines, Linux Machines, and what is claimed on a Machine --------

#[test]
fn a_stale_machine_gets_no_new_service_and_its_own_read_as_unknown() {
    let old = Instant::now();
    let now = old + Duration::from_secs(60);
    let mut state = state_with_machines(&["m1", "m2"]);
    let mut observed = ObservedState::default();
    observed.record_heartbeat("m1".into(), vec![], None, None, old);
    observed.record_heartbeat("m2".into(), vec![], None, None, now);
    let live = observed.live_machines(now);

    for name in ["a", "b"] {
        state.create_service(spec(name), &elsewhere()).unwrap();
    }
    assert!(state.place_unassigned_services(&live, &elsewhere()));
    assert_eq!(state.services["a"].machine(), Some("m2"));
    assert_eq!(state.services["b"].machine(), Some("m2"));

    let mut pinned = spec("pinned");
    pinned.on = Some("m1".into());
    state.create_service(pinned, &elsewhere()).unwrap();
    assert!(!state.place_unassigned_services(&live, &elsewhere()));
    assert_eq!(
        state.services["pinned"].status(&state, &observed, &elsewhere(), now),
        ServiceStatus::Waiting {
            reason: "no heartbeat from m1".into()
        }
    );

    // A Service that already lives there stays, but nothing vouches for it.
    state.services.get_mut("a").unwrap().assign("m1".into());
    assert!(!state.place_unassigned_services(&live, &elsewhere()));
    assert_eq!(
        state.services["a"].status(&state, &observed, &elsewhere(), now),
        ServiceStatus::Unknown
    );
}

#[test]
fn a_container_is_only_placed_on_linux() {
    let mut state = state_with_machines(&[]);
    let mac = machine("mac", &[("os", "macos")]);
    state.machines.insert("mac".into(), mac);
    state.create_service(spec("web"), &elsewhere()).unwrap();
    place(&mut state);
    assert_eq!(state.services["web"].machine(), None);
    assert_eq!(
        reason(&spec("web"), &state),
        "no Linux Machine to run the container on"
    );

    let linux = machine("pi", &[("os", "linux")]);
    state.machines.insert("pi".into(), linux);
    place(&mut state);
    assert_eq!(state.services["web"].machine(), Some("pi"));
}

#[test]
fn service_names_that_differ_only_in_case_are_one_dns_name() {
    let mut state = state_with_machines(&["m1"]);
    state.create_service(spec("Web"), &elsewhere()).unwrap();
    let err = state.create_service(spec("web"), &elsewhere()).unwrap_err();
    assert!(matches!(err, Refusal::Conflict(_)), "{err}");
}

#[test]
fn two_services_pinned_to_one_machine_port_are_refused_before_either_is_placed() {
    // m9 has not joined, so nothing is assigned to it yet.
    let mut state = state_with_machines(&["m1"]);
    let pinned = |name: &str| {
        let mut spec = with_ports(spec(name), vec![port(3425)]);
        spec.on = Some("m9".into());
        spec
    };
    state.create_service(pinned("a"), &elsewhere()).unwrap();
    let err = state.create_service(pinned("b"), &elsewhere()).unwrap_err();
    assert!(matches!(err, Refusal::Conflict(_)), "{err}");
    // Neither the holder itself nor a Service free to go elsewhere is in the way.
    state.update_service(pinned("a"), &elsewhere()).unwrap();
    let free = with_ports(spec("c"), vec![port(3425)]);
    state.create_service(free, &elsewhere()).unwrap();

    // A Volume pins just the same.
    state.create_volume("data".into(), "m9".into()).unwrap();
    let mounted = with_mount(with_ports(spec("d"), vec![port(3425)]), "data", "/data");
    assert!(state.create_service(mounted, &elsewhere()).is_err());
}

#[test]
fn a_service_free_to_go_elsewhere_leaves_the_port_of_a_waiting_pinned_one() {
    let mut state = state_with_machines(&["m1", "m2"]);
    let secret = EnvValue::Secret(SecretRef {
        secret: "key".into(),
    });
    let mut pinned = with_ports(spec("pinned"), vec![port(3425)]);
    pinned.on = Some("m1".into());
    pinned.env.insert("KEY".into(), secret);
    state.create_service(pinned, &elsewhere()).unwrap();
    let free = with_ports(spec("free"), vec![port(3425)]);
    state.create_service(free, &elsewhere()).unwrap();
    place(&mut state);
    assert_eq!(state.services["pinned"].machine(), None);
    assert_eq!(state.services["free"].machine(), Some("m2"));

    state.create_secret("key".into(), "value".into()).unwrap();
    place(&mut state);
    assert_eq!(state.services["pinned"].machine(), Some("m1"));
}

#[test]
fn a_waiting_reason_names_what_is_in_the_way_on_every_machine() {
    let mut state = state_with_machines(&["m1", "m2", "m3"]);
    let mut holder = with_ports(spec("holder"), vec![port(3425)]);
    holder.on = Some("m1".into());
    state.create_service(holder, &elsewhere()).unwrap();
    place(&mut state);
    let web = with_ports(spec("web"), vec![port(3425)]);
    let live = BTreeSet::from(["m1".to_string()]);
    let reason = waiting_reason(&declared(&web), &state, &live, &elsewhere());
    assert!(
        reason.contains("on m1 is already a Machine port of 'holder'"),
        "{reason}"
    );
    assert!(reason.ends_with("; no heartbeat from m2, m3"), "{reason}");
}

#[test]
fn no_service_takes_a_reserved_port() {
    let mut state = state_with_machines(&["m1", "m2"]);
    let reserved = ReservedPort {
        machine: "m1".into(),
        port: 7777,
        protocol: PortProtocol::Tcp,
    };
    // Placed while another port was reserved.
    state
        .create_service(with_ports(spec("web"), vec![port(7777)]), &elsewhere())
        .unwrap();
    place(&mut state);
    assert_eq!(state.services["web"].machine(), Some("m1"));
    state.withdraw_from_reserved_port(&reserved);
    let live = all_live(&state);
    state.place_unassigned_services(&live, &reserved);
    assert_eq!(state.services["web"].machine(), Some("m2"));

    let mut pinned = with_ports(spec("pinned"), vec![port(7777)]);
    pinned.on = Some("m1".into());
    let err = state.create_service(pinned.clone(), &reserved).unwrap_err();
    assert!(matches!(err, Refusal::Conflict(_)), "{err}");
    pinned.ports[0].protocol = PortProtocol::Udp;
    state.create_service(pinned, &reserved).unwrap();
}

#[test]
fn only_what_was_never_reported_is_called_unreported() {
    let mut state = state_with_machines(&["m1", "m2"]);
    for (index, name) in ["m1", "m2"].iter().enumerate() {
        state.machines.get_mut(*name).unwrap().subnet_index = Some(index as u8 + 1);
        state
            .create_service(spec(&format!("on-{name}")), &elsewhere())
            .unwrap();
    }
    place(&mut state);
    let mut observed = ObservedState::default();
    let lan = Some("192.168.1.1".parse().unwrap());
    observed.record_heartbeat("m1".into(), vec![], lan, None, Instant::now());

    assert_eq!(unreported_services(&state, &observed), ["on-m2"]);
    assert_eq!(unreported_subnets(&state, &observed, "m1"), [2]);
    assert!(unreported_subnets(&state, &observed, "m2").is_empty());
}

#[test]
fn machine_and_access_key_names_fit_in_a_url_path() {
    let mut state = DesiredState::default();
    for good in ["m1", "node-1.lan", "Build_2"] {
        state.join_machine(good.into(), BTreeMap::new()).unwrap();
        state.create_access_key(good.into(), "secret").unwrap();
    }
    for bad in ["", " ", "a/b", "..", ".hidden", "a?b", "a b"] {
        let refusals = [
            state.join_machine(bad.into(), BTreeMap::new()),
            state.create_access_key(bad.into(), "secret"),
            state.create_volume("data".into(), bad.into()),
        ];
        for refusal in refusals {
            assert!(matches!(refusal, Err(Refusal::Invalid(_))), "{bad:?}");
        }
    }
    assert_eq!(state.machines.len(), 3);
    assert_eq!(state.access_keys.len(), 3);
    assert!(state.volumes.is_empty());
}

#[test]
fn a_machine_the_cluster_already_has_rejoins_whatever_its_name() {
    let mut state = state_with_machines(&["my machine"]);
    state
        .join_machine("my machine".into(), BTreeMap::new())
        .unwrap();
    assert_eq!(state.machines["my machine"].subnet_index, Some(1));
}

#[test]
fn a_machine_that_no_subnet_is_left_for_is_refused() {
    let mut state = DesiredState::default();
    for n in 1..=254 {
        state
            .join_machine(format!("m{n}"), BTreeMap::new())
            .unwrap();
    }
    let refusal = state.join_machine("one-too-many".into(), BTreeMap::new());
    assert!(matches!(refusal, Err(Refusal::Conflict(_))), "{refusal:?}");
    assert!(!state.machines.contains_key("one-too-many"));
    // The ones that have a subnet still rejoin, and keep it.
    state.join_machine("m7".into(), BTreeMap::new()).unwrap();
    assert_eq!(state.machines["m7"].subnet_index, Some(7));
}

#[test]
fn printing_the_desired_state_does_not_show_a_secret() {
    let mut state = DesiredState::default();
    state.create_secret("key".into(), "hunter2".into()).unwrap();
    let printed = format!("{state:?}");
    assert!(printed.contains("key"), "{printed}");
    assert!(!printed.contains("hunter2"), "{printed}");
}

#[test]
fn a_lan_address_is_kept_until_a_usable_one_replaces_it() {
    let mut observed = ObservedState::default();
    let ipv4 = |a: &str| Some(a.parse().unwrap());
    observed.record_lan_addresses("m1".into(), ipv4("192.168.1.10"), None);
    // Neither silence nor an address no peer could reach is news.
    observed.record_lan_addresses("m1".into(), None, None);
    observed.record_lan_addresses("m1".into(), ipv4("127.0.0.1"), None);
    assert_eq!(observed.lan_ipv4_of("m1"), ipv4("192.168.1.10"));
    observed.record_lan_addresses("m1".into(), ipv4("192.168.1.20"), None);
    assert_eq!(observed.lan_ipv4_of("m1"), ipv4("192.168.1.20"));
}

#[test]
fn a_service_forwards_only_its_own_machine_ports_to_existing_services() {
    let mut state = state_with_machines(&["m1", "m2"]);
    insert(
        &mut state,
        with_ports(spec("gateway"), vec![port(15432)]),
        Some("m1"),
    );
    insert(&mut state, spec("db"), Some("m2"));
    place(&mut state);

    let forward = |to_service: &str| Forwarding {
        port: 15432,
        protocol: PortProtocol::Tcp,
        to_service: to_service.to_string(),
        to_port: 5432,
    };
    state
        .set_forwarding("gateway", vec![forward("db")])
        .unwrap();
    assert_eq!(state.forwardings["gateway"], vec![forward("db")]);
    assert_eq!(
        state.forwardings_assigned_to("m1")["gateway"],
        vec![forward("db")]
    );
    assert!(state.forwardings_assigned_to("m2").is_empty());

    // A port the Service did not declare cannot be forwarded.
    let mut wrong_port = forward("db");
    wrong_port.port = 9999;
    let refusal = state
        .set_forwarding("gateway", vec![wrong_port])
        .unwrap_err();
    assert!(matches!(refusal, Refusal::Invalid(_)), "{refusal:?}");
    // Nor can the same port be listed twice, or a target that does not exist.
    let refusal = state
        .set_forwarding("gateway", vec![forward("db"), forward("db")])
        .unwrap_err();
    assert!(matches!(refusal, Refusal::Invalid(_)), "{refusal:?}");
    let refusal = state
        .set_forwarding("gateway", vec![forward("missing")])
        .unwrap_err();
    assert!(matches!(refusal, Refusal::Invalid(_)), "{refusal:?}");

    // Clearing removes it; an empty plan is the same as clearing.
    state.set_forwarding("gateway", vec![]).unwrap();
    assert!(!state.forwardings.contains_key("gateway"));
    state
        .set_forwarding("gateway", vec![forward("db")])
        .unwrap();
    state.clear_forwarding("gateway").unwrap();
    assert!(!state.forwardings.contains_key("gateway"));
    assert!(matches!(
        state.clear_forwarding("missing"),
        Err(Refusal::NotFound(_))
    ));
}

#[test]
fn changing_or_removing_a_service_prunes_forwarding_plans() {
    let mut state = state_with_machines(&["m1", "m2"]);
    insert(
        &mut state,
        with_ports(spec("gateway"), vec![port(15432), port(15433)]),
        Some("m1"),
    );
    insert(&mut state, spec("db"), Some("m2"));
    place(&mut state);
    let forward = |port: u16| Forwarding {
        port,
        protocol: PortProtocol::Tcp,
        to_service: "db".into(),
        to_port: 5432,
    };
    state
        .set_forwarding("gateway", vec![forward(15432), forward(15433)])
        .unwrap();

    // Dropping a port from the declaration drops its forwarding entry.
    state
        .update_service(with_ports(spec("gateway"), vec![port(15432)]), &elsewhere())
        .unwrap();
    assert_eq!(state.forwardings["gateway"], vec![forward(15432)]);

    // A target that goes away keeps the plan; a Service of that name can come
    // back, and until then the port falls back to the Service's own Instance.
    state.delete_service("db").unwrap();
    assert_eq!(state.forwardings["gateway"], vec![forward(15432)]);
    state.delete_service("gateway").unwrap();
    assert!(!state.forwardings.contains_key("gateway"));
}

#[test]
fn an_instance_is_found_by_its_reported_address() {
    let mut observed = ObservedState::default();
    observed.record_heartbeat(
        "m1".into(),
        vec![InstanceReport {
            service: "gateway".into(),
            phase: InstancePhase::Running,
            restart_count: 0,
            last_exit_code: None,
            start_error: None,
            ipv4: Some("10.1.0.2".into()),
            ipv6: Some("fe00:1::2".into()),
        }],
        None,
        None,
        Instant::now(),
    );
    assert_eq!(
        observed.service_at("10.1.0.2".parse().unwrap()),
        Some("gateway")
    );
    assert_eq!(
        observed.service_at("fe00:1::2".parse().unwrap()),
        Some("gateway")
    );
    assert_eq!(observed.service_at("10.1.0.3".parse().unwrap()), None);
}
