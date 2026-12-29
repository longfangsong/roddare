//! Writing a certificate into a **Secret**, for any program to mount as a file.
//!
//! A Secret's value cannot be read back, so replacing a Secret of the same name
//! that someone else created would lose their value for good. The names this
//! Service created are recorded in its **Volume**; only those it replaces. One
//! it did not create is left alone and said so in the log, once.

use anyhow::{Context, Result};
use roddare_sdk::{Client, Error};
use std::collections::{BTreeSet, HashMap};
use std::sync::{Arc, Mutex};

use crate::volume::Volume;

pub struct SecretWriter {
    client: Client,
    volume: Arc<Volume>,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    /// The Secrets this Service created, and so may replace.
    owned: BTreeSet<String>,
    /// Secrets made by someone else: their value is not ours to touch.
    foreign: BTreeSet<String>,
    /// The value last written to each Secret, so an unchanged one is not sent
    /// again.
    written: HashMap<String, String>,
}

impl SecretWriter {
    pub fn new(client: Client, volume: Arc<Volume>) -> Self {
        let owned = volume.owned_secrets();
        SecretWriter {
            client,
            volume,
            state: Mutex::new(State {
                owned,
                ..State::default()
            }),
        }
    }

    /// Make `name` hold `pem`. An unchanged value is not sent again; a Secret
    /// someone else made is left alone. A failure leaves the work for the next
    /// pass.
    pub async fn write(&self, name: &str, pem: &str) -> Result<()> {
        let (owned, skip) = {
            let state = self.state.lock().unwrap();
            (
                state.owned.contains(name),
                state.foreign.contains(name)
                    || state.written.get(name).map(String::as_str) == Some(pem),
            )
        };
        if skip {
            return Ok(());
        }
        if owned {
            self.replace(name, pem).await?;
        } else if self.exists(name).await? {
            log!("Secret {name} was not created by this Service; leaving its value alone");
            self.state.lock().unwrap().foreign.insert(name.to_string());
            return Ok(());
        } else {
            self.client
                .secret_create(name, pem)
                .await
                .with_context(|| format!("creating Secret {name}"))?;
            self.volume.add_owned_secret(name)?;
            self.state.lock().unwrap().owned.insert(name.to_string());
        }
        self.state
            .lock()
            .unwrap()
            .written
            .insert(name.to_string(), pem.to_string());
        Ok(())
    }

    /// Replace the value of a Secret this Service created, creating it again if
    /// the operator removed it.
    async fn replace(&self, name: &str, pem: &str) -> Result<()> {
        match self.client.secret_update(name, pem).await {
            Ok(_) => Ok(()),
            Err(Error::Api { status: 404, .. }) => self
                .client
                .secret_create(name, pem)
                .await
                .with_context(|| format!("creating Secret {name} again"))
                .map(|_| ()),
            Err(e) => Err(e).with_context(|| format!("updating Secret {name}")),
        }
    }

    /// Whether a Secret of that name exists.
    async fn exists(&self, name: &str) -> Result<bool> {
        match self.client.secret_get(name).await {
            Ok(_) => Ok(true),
            Err(Error::Api { status: 404, .. }) => Ok(false),
            Err(e) => Err(e).with_context(|| format!("looking for Secret {name}")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::extract::{Path, State as AxumState};
    use axum::http::StatusCode;
    use axum::response::{IntoResponse, Response};
    use axum::routing::{get, post};
    use axum::{Json, Router};
    use roddare_sdk::{ErrorResponse, SecretRequest, SecretView};
    use std::collections::BTreeMap;

    /// A Coordinator that keeps Secrets and remembers every write.
    #[derive(Clone, Default)]
    struct FakeCoordinator {
        secrets: Arc<Mutex<BTreeMap<String, String>>>,
        writes: Arc<Mutex<Vec<String>>>,
    }

    impl FakeCoordinator {
        fn writes(&self) -> Vec<String> {
            self.writes.lock().unwrap().clone()
        }

        fn value(&self, name: &str) -> Option<String> {
            self.secrets.lock().unwrap().get(name).cloned()
        }
    }

    async fn create_secret(
        AxumState(c): AxumState<FakeCoordinator>,
        Json(req): Json<SecretRequest>,
    ) -> Response {
        let mut secrets = c.secrets.lock().unwrap();
        if secrets.contains_key(&req.name) {
            return (
                StatusCode::CONFLICT,
                Json(ErrorResponse {
                    error: "already exists".to_string(),
                }),
            )
                .into_response();
        }
        c.writes
            .lock()
            .unwrap()
            .push(format!("create {}", req.name));
        secrets.insert(req.name.clone(), req.value);
        view(&req.name, StatusCode::OK)
    }

    async fn get_secret(
        AxumState(c): AxumState<FakeCoordinator>,
        Path(name): Path<String>,
    ) -> Response {
        let secrets = c.secrets.lock().unwrap();
        let status = if secrets.contains_key(&name) {
            StatusCode::OK
        } else {
            StatusCode::NOT_FOUND
        };
        view(&name, status)
    }

    async fn update_secret(
        AxumState(c): AxumState<FakeCoordinator>,
        Path(name): Path<String>,
        Json(req): Json<SecretRequest>,
    ) -> Response {
        let mut secrets = c.secrets.lock().unwrap();
        if !secrets.contains_key(&name) {
            return view(&name, StatusCode::NOT_FOUND);
        }
        c.writes.lock().unwrap().push(format!("update {name}"));
        secrets.insert(name.clone(), req.value);
        view(&name, StatusCode::OK)
    }

    fn view(name: &str, status: StatusCode) -> Response {
        (
            status,
            Json(SecretView {
                name: name.to_string(),
                users: Vec::new(),
            }),
        )
            .into_response()
    }

    async fn fake_coordinator(coordinator: FakeCoordinator) -> String {
        let router = Router::<FakeCoordinator>::new()
            .route("/api/v1/secrets", post(create_secret))
            .route("/api/v1/secrets/{name}", get(get_secret).put(update_secret))
            .with_state(coordinator);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, router).await.unwrap();
        });
        format!("http://{addr}")
    }

    fn temp_volume(name: &str) -> Arc<Volume> {
        let dir = std::env::temp_dir().join(format!("roddare-certs-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        Arc::new(Volume::open(dir).unwrap())
    }

    #[tokio::test]
    async fn a_secret_it_creates_is_its_to_replace() {
        let coordinator = FakeCoordinator::default();
        let url = fake_coordinator(coordinator.clone()).await;
        let volume = temp_volume("create");
        let writer = SecretWriter::new(Client::at(&url), volume.clone());

        writer.write("hy-cert", "first").await.unwrap();
        assert_eq!(coordinator.value("hy-cert").as_deref(), Some("first"));
        assert_eq!(volume.owned_secrets(), BTreeSet::from(["hy-cert".into()]));

        // The same value is not sent again.
        writer.write("hy-cert", "first").await.unwrap();
        assert_eq!(coordinator.writes(), ["create hy-cert"]);

        // A renewed certificate replaces it.
        writer.write("hy-cert", "second").await.unwrap();
        assert_eq!(coordinator.value("hy-cert").as_deref(), Some("second"));
        assert_eq!(coordinator.writes(), ["create hy-cert", "update hy-cert"]);
        std::fs::remove_dir_all(volume.dir()).unwrap();
    }

    #[tokio::test]
    async fn a_secret_made_by_someone_else_is_left_alone() {
        let coordinator = FakeCoordinator::default();
        coordinator
            .secrets
            .lock()
            .unwrap()
            .insert("hy-cert".to_string(), "theirs".to_string());
        let url = fake_coordinator(coordinator.clone()).await;
        let volume = temp_volume("foreign");
        let writer = SecretWriter::new(Client::at(&url), volume.clone());

        writer.write("hy-cert", "ours").await.unwrap();
        assert_eq!(coordinator.value("hy-cert").as_deref(), Some("theirs"));
        assert!(coordinator.writes().is_empty());
        assert!(volume.owned_secrets().is_empty());
        std::fs::remove_dir_all(volume.dir()).unwrap();
    }

    #[tokio::test]
    async fn a_write_that_failed_is_made_again_later() {
        let coordinator = FakeCoordinator::default();
        let url = fake_coordinator(coordinator.clone()).await;
        let volume = temp_volume("retry");
        // A Coordinator that is not there yet.
        let unreachable = SecretWriter::new(Client::at("127.0.0.1:1"), volume.clone());
        assert!(unreachable.write("hy-cert", "pem").await.is_err());

        let writer = SecretWriter::new(Client::at(&url), volume.clone());
        writer.write("hy-cert", "pem").await.unwrap();
        assert_eq!(coordinator.value("hy-cert").as_deref(), Some("pem"));
        std::fs::remove_dir_all(volume.dir()).unwrap();
    }

    #[tokio::test]
    async fn a_secret_the_operator_removed_is_created_again() {
        let coordinator = FakeCoordinator::default();
        let url = fake_coordinator(coordinator.clone()).await;
        let volume = temp_volume("recreate");
        let writer = SecretWriter::new(Client::at(&url), volume.clone());
        writer.write("hy-cert", "first").await.unwrap();

        coordinator.secrets.lock().unwrap().remove("hy-cert");
        writer.write("hy-cert", "second").await.unwrap();
        assert_eq!(coordinator.value("hy-cert").as_deref(), Some("second"));
        std::fs::remove_dir_all(volume.dir()).unwrap();
    }
}
