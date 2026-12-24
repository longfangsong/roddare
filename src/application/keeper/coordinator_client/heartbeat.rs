//! One heartbeat: say what this Machine is doing, take in the answer.

use super::{CoordinatorClient, Inbox};
use crate::application::keeper::SharedReports;
use crate::application::protocol::{HeartbeatRequest, HeartbeatResponse};

impl CoordinatorClient {
    /// Send one heartbeat and take in the answer. A failure is only logged: the
    /// next heartbeat says everything again.
    pub(in crate::application::keeper) async fn heartbeat(
        &self,
        reports: &SharedReports,
        inbox: &mut Inbox,
    ) {
        let cfg = &self.cfg;
        let (instances, deleted_volumes) = {
            let reports = reports.lock().unwrap();
            (
                reports.instances.values().cloned().collect(),
                reports.deleted_volumes.clone(),
            )
        };
        let body = HeartbeatRequest {
            labels: self.detected.clone(),
            instances,
            deleted_volumes,
            lan_ipv4: self.lan_ipv4,
            lan_ipv6: self.lan_ipv6,
        };
        let url = format!(
            "{}/api/v1/machines/{}/heartbeat",
            cfg.coordinator, cfg.machine
        );
        let mut resp = self.http.post(&url).json(&body).send().await;
        if let Ok(r) = &resp
            && r.status() == reqwest::StatusCode::UNAUTHORIZED
            && let Some(key) = &cfg.access_key
        {
            // A Machine whose LAN address changed looks external; re-authenticate
            // with its Access key, which also lets the Coordinator learn the new
            // address from the heartbeat body (ADR 0008).
            resp = self
                .http
                .post(&url)
                .bearer_auth(key)
                .json(&body)
                .send()
                .await;
        }
        match resp {
            Ok(resp) if resp.status() == reqwest::StatusCode::NOT_FOUND => {
                // The Coordinator lost its state; re-join as the same Machine.
                if let Err(e) = self.join().await {
                    eprintln!("roddare: could not re-join {}: {e:#}", cfg.coordinator);
                }
            }
            Ok(resp) if resp.status().is_success() => {
                match resp.json::<HeartbeatResponse>().await {
                    Ok(mut assignment) => {
                        inbox.keep_unreported(&mut assignment);
                        if let Err(e) = inbox.save(&cfg.state_dir, &assignment) {
                            eprintln!("roddare: could not save the assignment: {e:#}");
                        }
                        inbox.accept(assignment);
                    }
                    Err(e) => eprintln!("roddare: bad heartbeat response: {e}"),
                }
            }
            Ok(resp) => eprintln!("roddare: heartbeat rejected: HTTP {}", resp.status()),
            Err(e) => eprintln!(
                "roddare: Coordinator unreachable ({e}); Instances on {} keep running",
                cfg.machine
            ),
        }
    }
}
