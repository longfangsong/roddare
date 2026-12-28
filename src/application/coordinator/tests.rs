use super::*;
use crate::application::protocol::{CoordinatorMessage, ExecOutputStream, KeeperMessage};
use roddare_sdk::{Forwarding, ForwardingPlan, PortProtocol, parse_declarations};
use std::net::SocketAddr;

/// A Machine that has joined and sent a heartbeat, so it takes Services.
async fn join_live(app: &CoordinatorAppService, machine: &str) {
    app.join(machine.to_string(), BTreeMap::new(), None, None)
        .await
        .unwrap();
    let reply = app
        .handle_heartbeat(machine.into(), BTreeMap::new(), vec![], None, None, vec![])
        .await;
    assert!(reply.unwrap().is_some());
}

/// A running HTTP server for `app` and an authenticated client of it.
async fn serve(app: &CoordinatorAppServiceRef) -> roddare_sdk::Client {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let make = router(app.clone()).into_make_service_with_connect_info::<SocketAddr>();
    tokio::spawn(async move { axum::serve(listener, make).await });
    roddare_sdk::Client::at(&format!("http://{addr}"))
        .access_key(app.issue_local_keeper_key().unwrap())
}

fn service(name: &str, port: Option<u16>) -> ServiceSpec {
    let ports = port.map_or(String::new(), |p| format!(r#","ports":[{{"port":{p}}}]"#));
    serde_json::from_str(&format!(r#"{{"name":"{name}","image":"nginx"{ports}}}"#)).unwrap()
}

#[tokio::test]
async fn the_status_code_says_whose_mistake_it_is() {
    let path = std::env::temp_dir().join(format!(
        "roddare-coord-status-test-{}.json",
        std::process::id()
    ));
    let app = Arc::new(CoordinatorAppService::new(
        path.clone(),
        DesiredState::default(),
        "m1".to_string(),
        7777,
    ));
    join_live(&app, "m1").await;
    let client = serve(&app).await;
    fn status<T: std::fmt::Debug>(result: Result<T, roddare_sdk::Error>) -> u16 {
        match result.unwrap_err() {
            roddare_sdk::Error::Api { status, .. } => status,
            e => panic!("{e}"),
        }
    }

    // An invalid name that contains the wording of another error.
    let invalid = service("does not exist", None);
    assert_eq!(status(client.service_create(&invalid).await), 400);
    let web = service("web", None);
    assert_eq!(status(client.service_update("web", &web).await), 404);
    assert_eq!(status(client.service_delete("web").await), 404);
    assert_eq!(status(client.service_get("web").await), 404);
    client.service_create(&web).await.unwrap();
    assert_eq!(status(client.service_create(&web).await), 409);

    let mut holder = service("holder", Some(80));
    holder.on = Some("m1".to_string());
    client.service_create(&holder).await.unwrap();
    let mut conflicting = service("web", Some(80));
    conflicting.on = Some("m1".to_string());
    assert_eq!(
        status(client.service_update("web", &conflicting).await),
        409
    );
    assert_eq!(status(client.volume_delete("nope").await), 404);
    assert_eq!(status(client.secret_get("nope").await), 404);
    assert_eq!(status(client.key_revoke("nope").await), 404);
    std::fs::remove_file(&path).unwrap();
}

#[tokio::test]
async fn a_freed_machine_port_goes_to_the_service_waiting_for_it() {
    let path = std::env::temp_dir().join(format!(
        "roddare-coord-freed-port-test-{}.json",
        std::process::id()
    ));
    let app = CoordinatorAppService::new(
        path.clone(),
        DesiredState::default(),
        "m1".to_string(),
        7777,
    );
    join_live(&app, "m1").await;
    app.create_service(service("first", Some(80)))
        .await
        .unwrap();
    let second = app.create_service(service("second", Some(80))).await;
    assert_eq!(second.unwrap().machine, None);
    app.delete_service("first".to_string()).await.unwrap();
    let second = app.get_service("second".to_string()).await.unwrap();
    assert_eq!(second.machine.as_deref(), Some("m1"));
    std::fs::remove_file(&path).unwrap();
}

#[tokio::test]
async fn a_change_that_cannot_be_saved_did_not_happen() {
    let path = std::env::temp_dir().join("roddare-no-such-directory/state.json");
    let app = CoordinatorAppService::new(path, DesiredState::default(), "m1".to_string(), 7777);
    assert!(app.create_service(service("web", None)).await.is_err());
    assert!(app.list_services().await.is_empty());
}

#[tokio::test]
async fn a_service_waits_until_its_machine_is_heard_from() {
    let path = std::env::temp_dir().join(format!(
        "roddare-coord-first-heartbeat-test-{}.json",
        std::process::id()
    ));
    let app = CoordinatorAppService::new(
        path.clone(),
        DesiredState::default(),
        "m1".to_string(),
        7777,
    );
    app.join("m1".to_string(), BTreeMap::new(), None, None)
        .await
        .unwrap();
    let view = app.create_service(service("web", None)).await.unwrap();
    assert_eq!(view.machine, None);
    let reply = app
        .handle_heartbeat("m1".into(), BTreeMap::new(), vec![], None, None, vec![])
        .await;
    assert_eq!(reply.unwrap().unwrap().services[0].name, "web");
    let saved = state_file::load(&path).await.unwrap();
    assert_eq!(saved.services["web"].machine(), Some("m1"));
    std::fs::remove_file(&path).unwrap();
}

#[tokio::test]
async fn a_heartbeat_that_cannot_be_saved_places_nothing_and_the_next_one_retries() {
    let dir = std::env::temp_dir().join(format!(
        "roddare-coord-unsaved-heartbeat-test-{}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("state.json");
    let app = CoordinatorAppService::new(
        path.clone(),
        DesiredState::default(),
        "m1".to_string(),
        7777,
    );
    app.join("m1".to_string(), BTreeMap::new(), None, None)
        .await
        .unwrap();
    app.create_service(service("web", None)).await.unwrap();
    let heartbeat =
        || app.handle_heartbeat("m1".into(), BTreeMap::new(), vec![], None, None, vec![]);

    std::fs::remove_dir_all(&dir).unwrap();
    assert!(heartbeat().await.is_err());
    let view = app.get_service("web".to_string()).await.unwrap();
    assert_eq!(view.machine, None);

    std::fs::create_dir_all(&dir).unwrap();
    let reply = heartbeat().await.unwrap().unwrap();
    assert_eq!(reply.services[0].name, "web");
    let saved = state_file::load(&path).await.unwrap();
    assert_eq!(saved.services["web"].machine(), Some("m1"));
    std::fs::remove_dir_all(&dir).unwrap();
}

#[tokio::test]
async fn in_cluster_sources_include_subnets_and_joined_lan_addresses() {
    let path = std::env::temp_dir().join(format!("roddare-coord-test-{}.json", std::process::id()));
    let desired = DesiredState::default();
    let app = CoordinatorAppService::new(path, desired, "m1".to_string(), 7777);
    app.join("m1".to_string(), BTreeMap::new(), None, None)
        .await
        .unwrap();
    app.join(
        "m2".to_string(),
        BTreeMap::new(),
        Some("192.168.139.108".parse().unwrap()),
        Some("2001:db8::10".parse().unwrap()),
    )
    .await
    .unwrap();
    assert!(app.is_in_cluster_source("10.1.0.5".parse().unwrap()).await);
    assert!(app.is_in_cluster_source("10.2.0.5".parse().unwrap()).await);
    assert!(
        app.is_in_cluster_source("192.168.139.108".parse().unwrap())
            .await
    );
    // IPv6 cluster subnets and reported IPv6 LAN addresses are in-cluster too.
    assert!(app.is_in_cluster_source("fe00:1::5".parse().unwrap()).await);
    assert!(
        app.is_in_cluster_source("fe00:2::10".parse().unwrap())
            .await
    );
    assert!(
        app.is_in_cluster_source("2001:db8::10".parse().unwrap())
            .await
    );
    assert!(!app.is_in_cluster_source("fe00:3::5".parse().unwrap()).await);
    assert!(!app.is_in_cluster_source("fe00::10".parse().unwrap()).await);
    assert!(!app.is_in_cluster_source("127.0.0.1".parse().unwrap()).await);
    assert!(
        !app.is_in_cluster_source("192.168.139.50".parse().unwrap())
            .await
    );
}

#[tokio::test]
async fn only_a_machines_own_subnet_is_in_cluster() {
    let path = std::env::temp_dir().join(format!(
        "roddare-coord-subnet-test-{}.json",
        std::process::id()
    ));
    let app = CoordinatorAppService::new(path, DesiredState::default(), "m1".to_string(), 7777);
    for n in 1..=10 {
        app.join(format!("m{n}"), BTreeMap::new(), None, None)
            .await
            .unwrap();
    }
    let trusted = async |addr: &str| app.is_in_cluster_source(addr.parse().unwrap()).await;
    assert!(trusted("10.10.0.2").await);
    assert!(trusted("fe00:10::2").await);
    // The rest of 10.1.0.0/16 and fe00:1::/32 may be the operator's own LAN.
    assert!(!trusted("10.1.5.2").await);
    assert!(!trusted("fe00:1:0:5::2").await);
    // The hextet 0xa is not Machine 10, and 0x16 is nobody.
    assert!(!trusted("fe00:a::2").await);
    assert!(!trusted("fe00:16::2").await);
}

#[tokio::test]
async fn the_local_keeper_key_works_without_any_access_key_and_is_never_saved() {
    let path = std::env::temp_dir().join(format!(
        "roddare-coord-local-key-test-{}.json",
        std::process::id()
    ));
    let app = CoordinatorAppService::new(
        path.clone(),
        DesiredState::default(),
        "m1".to_string(),
        7777,
    );
    let key = app.issue_local_keeper_key().unwrap();
    assert!(app.verify_access_key(&key).await);
    assert!(!app.verify_access_key("something else").await);
    app.join("m1".to_string(), BTreeMap::new(), None, None)
        .await
        .unwrap();
    let saved = state_file::load(&path).await.unwrap();
    assert!(saved.access_keys.is_empty());
    std::fs::remove_file(&path).unwrap();
}

#[tokio::test]
async fn a_reported_loopback_or_link_local_address_is_not_trusted() {
    let path = std::env::temp_dir().join(format!(
        "roddare-coord-loopback-test-{}.json",
        std::process::id()
    ));
    let app = CoordinatorAppService::new(path, DesiredState::default(), "m1".to_string(), 7777);
    for (ipv4, ipv6) in [("127.0.0.1", "::1"), ("169.254.1.1", "fe80::1")] {
        let (v4, v6) = (Some(ipv4.parse().unwrap()), Some(ipv6.parse().unwrap()));
        app.join("m1".to_string(), BTreeMap::new(), v4, v6)
            .await
            .unwrap();
        app.handle_heartbeat("m1".into(), BTreeMap::new(), vec![], v4, v6, vec![])
            .await
            .unwrap();
        assert!(!app.is_in_cluster_source(ipv4.parse().unwrap()).await);
        assert!(!app.is_in_cluster_source(ipv6.parse().unwrap()).await);
    }
}

#[tokio::test]
async fn a_restarted_coordinator_knows_its_machines_by_their_last_lan_address() {
    let path = std::env::temp_dir().join(format!(
        "roddare-coord-remembered-lan-test-{}.json",
        std::process::id()
    ));
    let start = |desired| CoordinatorAppService::new(path.clone(), desired, "m1".into(), 7777);
    let beat = async |app: &CoordinatorAppService, ipv4: &str| {
        let lan = Some(ipv4.parse().unwrap());
        app.handle_heartbeat("m2".into(), BTreeMap::new(), vec![], lan, None, vec![])
            .await
            .unwrap()
            .unwrap();
    };
    let (old, new) = ("192.168.1.10", "192.168.1.20");
    let app = start(DesiredState::default());
    app.join("m2".into(), BTreeMap::new(), None, None)
        .await
        .unwrap();
    beat(&app, old).await;

    // Whether or not the key it joined with is still valid.
    let app = start(state_file::load(&path).await.unwrap());
    assert!(app.is_in_cluster_source(old.parse().unwrap()).await);

    // Once it reports from elsewhere, the old address is anyone's.
    beat(&app, new).await;
    for app in [app, start(state_file::load(&path).await.unwrap())] {
        assert!(app.is_in_cluster_source(new.parse().unwrap()).await);
        assert!(!app.is_in_cluster_source(old.parse().unwrap()).await);
    }
    std::fs::remove_file(&path).unwrap();
}

#[tokio::test]
async fn exec_requests_use_the_keeper_stream_and_stream_their_output() {
    use base64::Engine as _;

    let path = std::env::temp_dir().join(format!(
        "roddare-coord-exec-test-{}.json",
        std::process::id()
    ));
    let desired = DesiredState::default();
    let app = Arc::new(CoordinatorAppService::new(
        path,
        desired,
        "m1".to_string(),
        7777,
    ));
    join_live(&app, "m1").await;
    let spec = ServiceSpec {
        name: "web".to_string(),
        image: "nginx:alpine".to_string(),
        command: None,
        env: BTreeMap::new(),
        user: None,
        on: Some("m1".to_string()),
        constraints: Vec::new(),
        ports: Vec::new(),
        mounts: Vec::new(),
        files: Vec::new(),
        devices: Vec::new(),
        cap_add: Vec::new(),
        shm_size: None,
        ulimits: BTreeMap::new(),
    };
    app.create_service(spec).await.unwrap();

    let (stream_tx, mut stream_rx) = tokio::sync::mpsc::unbounded_channel();
    app.streams.register("m1".to_string(), stream_tx).await;

    let exec_app = app.clone();
    let waiter = tokio::spawn(async move {
        exec_app
            .exec_service(
                "web".to_string(),
                vec!["echo".to_string(), "hi".to_string()],
            )
            .await
            .unwrap()
    });

    let request = stream_rx.recv().await.expect("exec start on stream");
    let CoordinatorMessage::ExecStart {
        id,
        service,
        command,
        tty,
        interactive,
    } = request
    else {
        panic!("expected ExecStart, got {request:?}");
    };
    assert_eq!(service, "web");
    assert_eq!(command, vec!["echo", "hi"]);
    assert!(!tty);
    assert!(!interactive);

    app.streams
        .handle(
            "m1",
            KeeperMessage::ExecOutput {
                id,
                stream: ExecOutputStream::Stdout,
                data: base64::engine::general_purpose::STANDARD.encode(b"hi\n"),
            },
        )
        .await;
    app.streams
        .handle("m1", KeeperMessage::ExecFinished { id, exit_code: 0 })
        .await;
    let result = waiter.await.unwrap();
    assert_eq!(result.exit_code, 0);
    assert_eq!(result.stdout, "hi\n");
    assert!(result.stderr.is_empty());
}

#[tokio::test]
async fn log_requests_use_the_keeper_stream_and_tail_lines() {
    let path = std::env::temp_dir().join(format!(
        "roddare-coord-logs-test-{}.json",
        std::process::id()
    ));
    let app = Arc::new(CoordinatorAppService::new(
        path,
        DesiredState::default(),
        "m1".to_string(),
        7777,
    ));
    join_live(&app, "m1").await;
    let spec = ServiceSpec {
        name: "web".to_string(),
        image: "nginx:alpine".to_string(),
        command: None,
        env: BTreeMap::new(),
        user: None,
        on: Some("m1".to_string()),
        constraints: Vec::new(),
        ports: Vec::new(),
        mounts: Vec::new(),
        files: Vec::new(),
        devices: Vec::new(),
        cap_add: Vec::new(),
        shm_size: None,
        ulimits: BTreeMap::new(),
    };
    app.create_service(spec).await.unwrap();

    let (stream_tx, mut stream_rx) = tokio::sync::mpsc::unbounded_channel();
    app.streams.register("m1".to_string(), stream_tx).await;

    let logs_app = app.clone();
    let waiter = tokio::spawn(async move {
        logs_app
            .logs_service("web".to_string(), true, Some(2))
            .await
            .unwrap()
    });
    let request = stream_rx.recv().await.expect("logs request on stream");
    let CoordinatorMessage::LogsRequest {
        id,
        service,
        previous,
    } = request
    else {
        panic!("expected LogsRequest, got {request:?}");
    };
    assert_eq!(service, "web");
    assert!(previous);
    app.streams
        .handle(
            "m1",
            KeeperMessage::LogsResult {
                id,
                logs: "one\ntwo\nthree\n".to_string(),
            },
        )
        .await;
    assert_eq!(waiter.await.unwrap(), "two\nthree\n");
}

#[tokio::test]
async fn exec_stream_round_trips_stdin_output_tty_and_exit_code() {
    use base64::Engine as _;
    use roddare_sdk::{Client, ExecStreamKind};
    use std::time::Duration;

    let path = std::env::temp_dir().join(format!(
        "roddare-coord-exec-stream-test-{}.json",
        std::process::id()
    ));
    let app = Arc::new(CoordinatorAppService::new(
        path,
        DesiredState::default(),
        "m1".to_string(),
        7777,
    ));
    join_live(&app, "m1").await;
    let spec = ServiceSpec {
        name: "web".to_string(),
        image: "nginx:alpine".to_string(),
        command: None,
        env: BTreeMap::new(),
        user: None,
        on: Some("m1".to_string()),
        constraints: Vec::new(),
        ports: Vec::new(),
        mounts: Vec::new(),
        files: Vec::new(),
        devices: Vec::new(),
        cap_add: Vec::new(),
        shm_size: None,
        ulimits: BTreeMap::new(),
    };
    app.create_service(spec).await.unwrap();

    let (stream_tx, mut stream_rx) = tokio::sync::mpsc::unbounded_channel();
    app.streams.register("m1".to_string(), stream_tx).await;
    let keeper_app = app.clone();
    let keeper = tokio::spawn(async move {
        let request = stream_rx.recv().await.expect("ExecStart");
        let CoordinatorMessage::ExecStart {
            id,
            service,
            command,
            tty,
            interactive,
        } = request
        else {
            panic!("expected ExecStart, got {request:?}");
        };
        assert_eq!(service, "web");
        assert_eq!(command, vec!["cat"]);
        assert!(tty);
        assert!(interactive);
        let mut stdin = Vec::new();
        loop {
            match stream_rx.recv().await.expect("stdin or close") {
                CoordinatorMessage::ExecStdin { id: got, data } => {
                    assert_eq!(got, id);
                    stdin.extend(
                        base64::engine::general_purpose::STANDARD
                            .decode(data.as_bytes())
                            .unwrap(),
                    );
                }
                CoordinatorMessage::ExecCloseStdin { id: got } => {
                    assert_eq!(got, id);
                    break;
                }
                other => panic!("unexpected message {other:?}"),
            }
        }
        assert_eq!(stdin, b"hello\n");
        keeper_app
            .streams
            .handle(
                "m1",
                KeeperMessage::ExecOutput {
                    id,
                    stream: ExecOutputStream::Stdout,
                    data: base64::engine::general_purpose::STANDARD.encode(b"out"),
                },
            )
            .await;
        keeper_app
            .streams
            .handle("m1", KeeperMessage::ExecFinished { id, exit_code: 7 })
            .await;
    });

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server_app = app.clone();
    let server = tokio::spawn(async move {
        let make = router(server_app).into_make_service_with_connect_info::<std::net::SocketAddr>();
        let _ = axum::serve(listener, make).await;
    });

    let client =
        Client::at(&format!("http://{addr}")).access_key(app.issue_local_keeper_key().unwrap());
    let (stdin_tx, stdin_rx) = tokio::sync::mpsc::unbounded_channel();
    stdin_tx.send(b"hello\n".to_vec()).unwrap();
    drop(stdin_tx);
    let mut output = Vec::new();
    let exit_code = tokio::time::timeout(
        Duration::from_secs(5),
        client.service_exec_stream("web", &["cat".to_string()], true, stdin_rx, |kind, data| {
            if kind == ExecStreamKind::Stdout {
                output.extend(data);
            }
        }),
    )
    .await
    .expect("exec stream timed out")
    .unwrap();
    assert_eq!(exit_code, 7);
    assert_eq!(output, b"out");
    keeper.await.unwrap();
    server.abort();
}

#[tokio::test]
async fn heartbeat_dns_entries_include_the_reserved_coordinator_name() {
    let path = std::env::temp_dir().join(format!(
        "roddare-coord-dns-test-{}.json",
        std::process::id()
    ));
    let desired = DesiredState::default();
    let app = CoordinatorAppService::new(path, desired, "m1".to_string(), 7777);
    app.join("m1".to_string(), BTreeMap::new(), None, None)
        .await
        .unwrap();
    let reply = app
        .handle_heartbeat(
            "m1".to_string(),
            BTreeMap::new(),
            Vec::new(),
            None,
            Some("fe00::1".parse().unwrap()),
            Vec::new(),
        )
        .await
        .unwrap()
        .unwrap();
    let entry = reply
        .dns_entries
        .iter()
        .find(|e| e.name == COORDINATOR_NAME)
        .expect("coordinator entry");
    assert_eq!(entry.ipv4, "10.1.0.1");
    assert_eq!(entry.ipv6.as_deref(), Some("fe00:1::1"));
}

#[tokio::test]
async fn a_removed_volume_is_handed_to_its_keeper_until_it_confirms() {
    let path = std::env::temp_dir().join(format!(
        "roddare-coord-removed-volume-test-{}.json",
        std::process::id()
    ));
    let app = CoordinatorAppService::new(
        path.clone(),
        DesiredState::default(),
        "m1".to_string(),
        7777,
    );
    app.join("m1".to_string(), BTreeMap::new(), None, None)
        .await
        .unwrap();
    app.create_volume("data".to_string(), "m1".to_string())
        .await
        .unwrap();
    app.delete_volume("data".to_string()).await.unwrap();

    // The removal survives a Coordinator restart: it is on disk.
    let app = CoordinatorAppService::new(
        path.clone(),
        state_file::load(&path).await.unwrap(),
        "m1".to_string(),
        7777,
    );
    let heartbeat = async |deleted: Vec<String>| {
        app.handle_heartbeat("m1".into(), BTreeMap::new(), vec![], None, None, deleted)
            .await
            .unwrap()
            .unwrap()
    };
    for _ in 0..2 {
        let reply = heartbeat(vec![]).await;
        assert!(reply.volumes.is_empty());
        assert_eq!(reply.removed_volumes, ["data"]);
        assert_eq!(app.list_volumes().await[0].state, VolumeState::Deleting);
    }
    let reply = heartbeat(vec!["data".into()]).await;
    assert!(reply.removed_volumes.is_empty());
    assert!(app.list_volumes().await.is_empty());
    let saved = state_file::load(&path).await.unwrap();
    assert!(saved.volumes.is_empty());
    std::fs::remove_file(&path).unwrap();
}

#[tokio::test]
async fn a_declaration_file_previews_applies_exports_and_deletes() {
    let path = std::env::temp_dir().join(format!(
        "roddare-coord-declarations-test-{}.json",
        std::process::id()
    ));
    let app = CoordinatorAppService::new(path, DesiredState::default(), "m1".to_string(), 7777);
    app.join("m1".to_string(), BTreeMap::new(), None, None)
        .await
        .unwrap();

    let file = b"kind: volume\nname: data\nmachine: m1\n---\nkind: service\nname: web\nimage: nginx:alpine\n";
    let declarations = parse_declarations(file).unwrap();

    // A dry run says what would be added and changes nothing.
    let preview = app
        .apply_declarations(declarations.clone(), true)
        .await
        .unwrap();
    assert_eq!(preview.add, vec!["service/web", "volume/data"]);
    assert!(app.list_services().await.is_empty());

    let applied = app
        .apply_declarations(declarations.clone(), false)
        .await
        .unwrap();
    assert_eq!(applied, preview);

    // The export is the same kind of file and carries both objects.
    let exported = app.export_desired_state().await.unwrap();
    let mut labels: Vec<String> = parse_declarations(exported.as_bytes())
        .unwrap()
        .iter()
        .map(|d| d.label())
        .collect();
    labels.sort();
    assert_eq!(labels, vec!["service/web", "volume/data"], "{exported}");

    app.delete_declarations(declarations).await.unwrap();
    assert!(app.list_services().await.is_empty());
    assert_eq!(app.list_volumes().await[0].state, VolumeState::Deleting);
}

#[tokio::test]
async fn a_closed_stream_fails_what_waits_for_it_unless_a_newer_one_took_over() {
    let streams = KeeperStreams::default();
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let old = streams.register("m1".to_string(), tx).await;
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let new = streams.register("m1".to_string(), tx).await;
    let command = vec!["true".to_string()];
    let (id, mut events) = streams
        .start_exec("m1", "web", command, false, false)
        .await
        .unwrap();

    // Neither the replaced stream's end nor another Machine ends the request.
    streams.unregister("m1", old).await;
    let finished = KeeperMessage::ExecFinished { id, exit_code: 0 };
    streams.handle("m2", finished).await;
    assert!(events.try_recv().is_err());

    streams.unregister("m1", new).await;
    let event = events.recv().await;
    assert!(matches!(event, Some(ExecEvent::Failed { .. })));
    assert!(streams.send_exec_stdin(id, vec![]).await.is_err());
}

#[tokio::test]
async fn a_service_hands_its_machine_ports_to_another_service_through_the_api() {
    let path = std::env::temp_dir().join(format!(
        "roddare-coord-forwarding-test-{}.json",
        std::process::id()
    ));
    let app = Arc::new(CoordinatorAppService::new(
        path.clone(),
        DesiredState::default(),
        "m1".to_string(),
        7777,
    ));
    join_live(&app, "m1").await;
    let client = serve(&app).await;
    client
        .service_create(&service("gateway", Some(15432)))
        .await
        .unwrap();
    client.service_create(&service("db", None)).await.unwrap();
    let plan = ForwardingPlan {
        forwards: vec![Forwarding {
            port: 15432,
            protocol: PortProtocol::Tcp,
            to_service: "db".into(),
            to_port: 5432,
        }],
    };
    client
        .service_set_forwarding("gateway", &plan)
        .await
        .unwrap();
    let reply = app
        .handle_heartbeat("m1".into(), BTreeMap::new(), vec![], None, None, vec![])
        .await
        .unwrap()
        .unwrap();
    assert_eq!(reply.forwardings["gateway"], plan.forwards);
    assert_eq!(app.service_at("10.1.0.2".parse().unwrap()).await, None);

    // A port the Service does not declare is refused with a 400.
    let mut bad = plan.clone();
    bad.forwards[0].port = 9999;
    let error = client
        .service_set_forwarding("gateway", &bad)
        .await
        .unwrap_err();
    assert!(
        matches!(error, roddare_sdk::Error::Api { status: 400, .. }),
        "{error}"
    );

    client.service_clear_forwarding("gateway").await.unwrap();
    let reply = app
        .handle_heartbeat("m1".into(), BTreeMap::new(), vec![], None, None, vec![])
        .await
        .unwrap()
        .unwrap();
    assert!(reply.forwardings.is_empty());
    std::fs::remove_file(&path).unwrap();
}
