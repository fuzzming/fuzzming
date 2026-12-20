//! `LlmClientPort` implementation that hands every LLM call to an external agent through files.
//!
//! Selected with a model name starting with `agent/` (for example `--model agent/handoff`); no
//! API key is needed. For each call the client:
//!
//! 1. writes `<dir>/request-NNNN.json` (atomically: temp file, then rename) containing the system
//!    and user prompt, and
//! 2. waits for `<dir>/response-NNNN.txt` to appear and returns its text, or
//!    `<dir>/response-NNNN.error` and fails with its text.
//!
//! The responder (a coding agent following the FuzzMing skill) must write responses atomically too
//! (write `response-NNNN.txt.tmp`, then rename). Several requests can be pending at once when more
//! than one contract is being fuzzed concurrently; each has its own number.
//!
//! Stale `request-*` / `response-*` files from a previous run are removed when the client is built.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use async_trait::async_trait;
use serde_json::json;

use crate::generator::ports::outbound::LlmClientPort;
use crate::shared::models::GenerationUsage;
#[cfg(test)]
use crate::shared::models::is_agent_model;

const POLL_INTERVAL: Duration = Duration::from_millis(500);

pub struct AgentHandoffClient {
    dir: PathBuf,
    counter: AtomicU64,
    timeout: Duration,
    poll_interval: Duration,
}

impl AgentHandoffClient {
    /// `dir` is created if missing; stale request/response files in it are deleted.
    pub fn new(dir: impl Into<PathBuf>, timeout: Duration) -> Result<Self> {
        let dir = dir.into();
        std::fs::create_dir_all(&dir)
            .with_context(|| format!("cannot create agent handoff dir {}", dir.display()))?;
        for entry in std::fs::read_dir(&dir)?.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.starts_with("request-") || name.starts_with("response-") {
                let _ = std::fs::remove_file(entry.path());
            }
        }
        Ok(Self {
            dir,
            counter: AtomicU64::new(0),
            timeout,
            poll_interval: POLL_INTERVAL,
        })
    }

    #[cfg(test)]
    fn with_poll_interval(mut self, d: Duration) -> Self {
        self.poll_interval = d;
        self
    }

    fn path(&self, kind: &str, id: u64, ext: &str) -> PathBuf {
        self.dir.join(format!("{kind}-{id:04}.{ext}"))
    }

    fn write_request(&self, id: u64, system: &str, user: &str) -> Result<()> {
        let body = json!({
            "id": id,
            "instructions": "Answer as the LLM would. Reply with the raw JSON object the user \
                prompt asks for (no prose around it). Write the reply to the response file \
                named below, atomically (write response-NNNN.txt.tmp, then rename). If you \
                cannot answer, write response-NNNN.error with the reason.",
            "response_file": format!("response-{id:04}.txt"),
            "system": system,
            "user": user,
        });
        let tmp = self.path("request", id, "json.tmp");
        let final_path = self.path("request", id, "json");
        std::fs::write(&tmp, serde_json::to_vec_pretty(&body)?)?;
        std::fs::rename(&tmp, &final_path)?;
        Ok(())
    }
}

#[async_trait]
impl LlmClientPort for AgentHandoffClient {
    async fn complete(
        &self,
        system_prompt: &str,
        user_prompt: &str,
    ) -> Result<(String, Option<GenerationUsage>)> {
        let id = self.counter.fetch_add(1, Ordering::SeqCst) + 1;
        self.write_request(id, system_prompt, user_prompt)?;

        let ok_path = self.path("response", id, "txt");
        let err_path = self.path("response", id, "error");
        let started = std::time::Instant::now();

        loop {
            if ok_path.exists() {
                let text = read_stable(&ok_path)?;
                return Ok((text, None));
            }
            if err_path.exists() {
                let reason = read_stable(&err_path)?;
                bail!("agent declined request {id:04}: {}", reason.trim());
            }
            if started.elapsed() >= self.timeout {
                return Err(anyhow!(
                    "no agent response for request {id:04} within {}s (looked for {})",
                    self.timeout.as_secs(),
                    ok_path.display()
                ));
            }
            tokio::time::sleep(self.poll_interval).await;
        }
    }
}

fn read_stable(path: &Path) -> Result<String> {
    std::fs::read_to_string(path).with_context(|| format!("cannot read {}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recognises_agent_models() {
        assert!(is_agent_model("agent/handoff"));
        assert!(!is_agent_model("openai/gpt-4o"));
        assert!(!is_agent_model("agentless/x"));
    }

    #[tokio::test]
    async fn returns_the_response_file_text() {
        let dir = tempfile::tempdir().unwrap();
        let client = AgentHandoffClient::new(dir.path(), Duration::from_secs(10))
            .unwrap()
            .with_poll_interval(Duration::from_millis(20));

        let d = dir.path().to_path_buf();
        let responder = tokio::spawn(async move {
            let req = d.join("request-0001.json");
            for _ in 0..200 {
                if req.exists() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            let v: serde_json::Value =
                serde_json::from_str(&std::fs::read_to_string(&req).unwrap()).unwrap();
            assert_eq!(v["system"], "sys");
            assert_eq!(v["user"], "usr");
            std::fs::write(d.join("response-0001.txt.tmp"), "{\"ok\":true}").unwrap();
            std::fs::rename(d.join("response-0001.txt.tmp"), d.join("response-0001.txt")).unwrap();
        });

        let (text, usage) = client.complete("sys", "usr").await.unwrap();
        responder.await.unwrap();
        assert_eq!(text, "{\"ok\":true}");
        assert!(usage.is_none());
    }

    #[tokio::test]
    async fn error_file_fails_the_call() {
        let dir = tempfile::tempdir().unwrap();
        let client = AgentHandoffClient::new(dir.path(), Duration::from_secs(10))
            .unwrap()
            .with_poll_interval(Duration::from_millis(20));
        std::fs::write(dir.path().join("response-0001.error"), "cannot do it").unwrap();
        // Stale files are removed at construction, so write it after `new`.
        let err = client.complete("s", "u").await.unwrap_err().to_string();
        assert!(err.contains("cannot do it"), "{err}");
    }

    #[tokio::test]
    async fn times_out_without_a_response() {
        let dir = tempfile::tempdir().unwrap();
        let client = AgentHandoffClient::new(dir.path(), Duration::from_millis(100))
            .unwrap()
            .with_poll_interval(Duration::from_millis(20));
        let err = client.complete("s", "u").await.unwrap_err().to_string();
        assert!(err.contains("no agent response"), "{err}");
    }

    #[tokio::test]
    async fn concurrent_requests_get_distinct_numbers() {
        let dir = tempfile::tempdir().unwrap();
        let client = std::sync::Arc::new(
            AgentHandoffClient::new(dir.path(), Duration::from_secs(10))
                .unwrap()
                .with_poll_interval(Duration::from_millis(20)),
        );
        let (a, b) = (client.clone(), client.clone());
        let ta = tokio::spawn(async move { a.complete("s", "A").await.unwrap().0 });
        let tb = tokio::spawn(async move { b.complete("s", "B").await.unwrap().0 });
        for id in ["0001", "0002"] {
            let req = dir.path().join(format!("request-{id}.json"));
            for _ in 0..200 {
                if req.exists() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            let v: serde_json::Value =
                serde_json::from_str(&std::fs::read_to_string(&req).unwrap()).unwrap();
            let user = v["user"].as_str().unwrap().to_string();
            std::fs::write(dir.path().join(format!("response-{id}.txt")), format!("re:{user}"))
                .unwrap();
        }
        let mut got = vec![ta.await.unwrap(), tb.await.unwrap()];
        got.sort();
        assert_eq!(got, vec!["re:A", "re:B"]);
    }
}
