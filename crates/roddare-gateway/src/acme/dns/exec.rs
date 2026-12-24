//! The generic `exec` DNS provider: operator commands receive the record
//! values in environment variables.

use crate::acme::dns::{BoxFuture, DnsHooks};
use crate::config::ExecHooks;
use anyhow::{Context, Result, bail};
use std::time::Duration;

/// How long one command may run. Certificates are handled one after another, so
/// a command that hangs would keep every other one from being renewed.
const COMMAND_TIMEOUT: Duration = Duration::from_secs(300);

async fn run_command(command: &[String], envs: &[(&str, &str)], timeout: Duration) -> Result<()> {
    let Some((program, args)) = command.split_first() else {
        bail!("empty DNS provider command");
    };
    let mut cmd = tokio::process::Command::new(program);
    cmd.args(args).kill_on_drop(true);
    for (key, value) in envs {
        cmd.env(key, value);
    }
    let output = tokio::time::timeout(timeout, cmd.output())
        .await
        .with_context(|| {
            format!(
                "DNS provider command {program} did not finish within {}s",
                timeout.as_secs()
            )
        })?
        .with_context(|| format!("spawning DNS provider command {program}"))?;
    if !output.status.success() {
        bail!(
            "DNS provider command {program} exited with {}: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(())
}

async fn run_txt_command(
    command: &[String],
    domain: &str,
    record_name: &str,
    value: &str,
    action: &str,
) -> Result<()> {
    run_command(
        command,
        &[
            ("RODDARE_DNS_DOMAIN", domain),
            ("RODDARE_DNS_RECORD_NAME", record_name),
            ("RODDARE_DNS_RECORD_VALUE", value),
        ],
        COMMAND_TIMEOUT,
    )
    .await
    .with_context(|| format!("exec DNS provider {action}"))
}

impl DnsHooks for ExecHooks {
    fn present_txt<'a>(
        &'a self,
        domain: &'a str,
        record_name: &'a str,
        value: &'a str,
    ) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            run_txt_command(&self.present, domain, record_name, value, "present").await
        })
    }

    fn cleanup_txt<'a>(
        &'a self,
        domain: &'a str,
        record_name: &'a str,
        value: &'a str,
    ) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            run_txt_command(&self.cleanup, domain, record_name, value, "cleanup").await
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[tokio::test]
    async fn a_command_that_hangs_is_given_up() {
        let command = ["/bin/sleep".to_string(), "60".to_string()];
        let started = std::time::Instant::now();
        let error = run_command(&command, &[], Duration::from_millis(50))
            .await
            .unwrap_err();
        assert!(error.to_string().contains("did not finish"), "{error:#}");
        assert!(started.elapsed() < Duration::from_secs(10));
    }

    #[tokio::test]
    async fn exec_provider_passes_the_documented_environment() {
        let path = std::env::temp_dir().join(format!(
            "roddare-gateway-dns-test-{}.txt",
            std::process::id()
        ));
        let script = format!(
            "printf '%s|%s|%s' \"$RODDARE_DNS_DOMAIN\" \"$RODDARE_DNS_RECORD_NAME\" \"$RODDARE_DNS_RECORD_VALUE\" > {}",
            path.display()
        );
        let hooks: Arc<dyn DnsHooks> = Arc::new(ExecHooks {
            present: vec!["/bin/sh".into(), "-c".into(), script],
            cleanup: vec!["/bin/true".into()],
        });
        hooks
            .present_txt(
                "web.example.com",
                "_acme-challenge.web.example.com",
                "value",
            )
            .await
            .unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert_eq!(
            text,
            "web.example.com|_acme-challenge.web.example.com|value"
        );
        let _ = std::fs::remove_file(path);
    }
}
