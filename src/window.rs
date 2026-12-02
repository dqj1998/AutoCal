//! Opt-in live acceptance fence. This does not grant authorization or reset an allowance.
use crate::config::{Config, Result, private_file};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::PathBuf;

pub(crate) const MODEL: &str = "openrouter/deepseek/deepseek-v4.1-flash-1017";

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Window {
    pub approval_directory: PathBuf,
    pub nonce: String,
    pub event_ids: Vec<String>,
    pub execution_event: String,
    pub project: String,
}

pub(crate) fn digest(text: &str) -> String {
    format!("{:x}", Sha256::digest(text.as_bytes()))
}

impl Window {
    fn approval(&self) -> Result<Value> {
        let value: Value = serde_json::from_slice(&private_file(
            &self.approval_directory.join("approval.json"),
        )?)
        .map_err(|_| "acceptance_approval_invalid")?;
        if value["protocol"] != "autocal-a9-bounded-v1"
            || value["additional_tasks"] != 2
            || value["maximum_new_events"] != 2
            || value["model"] != MODEL
            || value["nonce"] != self.nonce
            || value["event_ids"] != json!(self.event_ids)
            || value["execution_event"] != self.execution_event
            || value["project"] != self.project
            || value["roles"] != json!(["automatic", "human-continuation"])
            || value["instruction_sha256"]
                .as_str()
                .is_none_or(|s| s.len() != 64)
            || value["human_prompt_sha256"]
                .as_str()
                .is_none_or(|s| s.len() != 64)
        {
            return Err("acceptance_approval_scope_mismatch".into());
        }
        Ok(value)
    }

    pub(crate) fn validate(&self, config: &Config) -> Result<()> {
        if !self.approval_directory.is_absolute()
            || self.event_ids.len() != 2
            || self.event_ids[0] == self.event_ids[1]
            || !self.event_ids.contains(&self.execution_event)
            || self.nonce.len() != 32
            || !self.nonce.bytes().all(|b| b.is_ascii_hexdigit())
            || config.projects.len() != 1
            || !config.projects.contains_key(&self.project)
        {
            return Err("invalid_acceptance_fence".into());
        }
        let approval = self.approval()?;
        let project = &config.projects[&self.project];
        let executor = project
            .executor
            .as_ref()
            .ok_or("acceptance_executor_required")?;
        if approval["calendar_id"] != config.calendar_id
            || approval["project_directory"].as_str() != project.directory.to_str()
            || format!("{}/{}", executor.model.provider, executor.model.id) != MODEL
        {
            return Err("acceptance_calendar_repository_or_model_mismatch".into());
        }
        Ok(())
    }

    fn live(&self) -> Result<Value> {
        let approval = self.approval()?;
        let now = crate::clock::sample()
            .map_err(|_| "acceptance_clock_unavailable")?
            .wall_ms;
        if approval["expires_at_ms"]
            .as_i64()
            .is_none_or(|expiry| now >= expiry)
        {
            return Err("acceptance_window_expired_no_submission".into());
        }
        Ok(approval)
    }

    pub(crate) fn instruction_allowed(&self, id: &str, text: &str) -> Result<()> {
        let approval = self.live()?;
        if id != self.execution_event || approval["instruction_sha256"] != digest(text) {
            return Err("acceptance_automatic_instruction_not_approved".into());
        }
        Ok(())
    }

    fn reserve(&self, file: &str, intent: &Value) -> Result<()> {
        let path = self.approval_directory.join(file);
        let mut output = std::fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(path)
            .map_err(|_| "acceptance_slot_already_reserved_or_unavailable")?;
        serde_json::to_writer(&mut output, intent).map_err(|_| "acceptance_intent_write_failed")?;
        output
            .flush()
            .and_then(|_| output.sync_all())
            .map_err(|_| "acceptance_intent_sync_failed")?;
        std::fs::File::open(&self.approval_directory)
            .and_then(|f| f.sync_all())
            .map_err(|_| "acceptance_parent_sync_failed".into())
    }

    pub(crate) fn automatic(
        &self,
        id: &str,
        run: &str,
        session: &str,
        instruction: &str,
    ) -> Result<()> {
        self.instruction_allowed(id, instruction)?;
        self.reserve("automatic.json",&json!({
            "role":"automatic","model":MODEL,"nonce":self.nonce,"event_id":id,"run_id":run,
            "session_id":session,"project":self.project,"instruction_sha256":digest(instruction),
            "intent_at_ms":crate::clock::sample().map_err(|_|"acceptance_clock_unavailable")?.wall_ms,
            "delivery":"unknown_until_evidence"
        }))
    }

    pub(crate) fn manual(&self, project: &str, session: &str, text: &str) -> Result<()> {
        let approval = self.live()?;
        if project != self.project || approval["human_prompt_sha256"] != digest(text) {
            return Err("acceptance_human_instruction_not_approved".into());
        }
        for (file, role) in [
            ("automatic.json", "automatic"),
            ("human.json", "human-continuation"),
        ] {
            let intent: Value =
                serde_json::from_slice(&private_file(&self.approval_directory.join(file))?)
                    .map_err(|_| "acceptance_role_intent_invalid")?;
            if intent["role"] != role
                || intent["session_id"] != session
                || intent["project"] != project
                || intent["model"] != MODEL
                || intent["nonce"] != self.nonce
            {
                return Err("acceptance_original_session_or_role_mismatch".into());
            }
            if role == "human-continuation" && intent["prompt_sha256"] != digest(text) {
                return Err("acceptance_human_prompt_mismatch".into());
            }
        }
        self.reserve("human-dispatched.json",&json!({
            "role":"human-continuation","session_id":session,"project":project,"nonce":self.nonce,
            "model":MODEL,"prompt_sha256":digest(text),"delivery":"unknown_until_evidence"
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn each_role_is_single_use_across_restart_and_exactly_scoped() {
        let root = tempfile::tempdir().unwrap();
        let directory = root.path().join("allowance");
        crate::supervisor::private_directory(&directory).unwrap();
        let window = Window {
            approval_directory: directory.clone(),
            nonce: "a".repeat(32),
            event_ids: vec!["one".into(), "two".into()],
            execution_event: "one".into(),
            project: "demo".into(),
        };
        crate::auth::durable_json(
            &directory.join("approval.json"),
            &json!({
                "protocol":"autocal-a9-bounded-v1","additional_tasks":2,"maximum_new_events":2,
                "roles":["automatic","human-continuation"],"model":MODEL,"nonce":window.nonce,
                "event_ids":window.event_ids,"execution_event":"one","project":"demo",
                "instruction_sha256":digest("approved"),"human_prompt_sha256":digest("followup"),
                "expires_at_ms":crate::clock::sample().unwrap().wall_ms+60_000
            }),
        )
        .unwrap();
        assert!(window.automatic("two", "r", "s", "approved").is_err());
        assert!(window.automatic("one", "r", "s", "different").is_err());
        window.automatic("one", "r", "s", "approved").unwrap();
        assert!(
            window
                .clone()
                .automatic("one", "r2", "s2", "approved")
                .is_err()
        );
        assert!(
            window.manual("demo", "s", "followup").is_err(),
            "Bot durable human reservation is mandatory"
        );
        crate::auth::durable_json(
            &directory.join("human.json"),
            &json!({
                "role":"human-continuation","session_id":"s","project":"demo","model":MODEL,
                "nonce":window.nonce,"prompt_sha256":digest("followup")
            }),
        )
        .unwrap();
        assert!(window.manual("demo", "other", "followup").is_err());
        assert!(window.manual("demo", "s", "different").is_err());
        window.manual("demo", "s", "followup").unwrap();
        assert!(window.clone().manual("demo", "s", "followup").is_err());
    }
}
