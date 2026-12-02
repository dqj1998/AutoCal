use crate::config::{Config, Result, private_file};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::PathBuf;

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Regression {
    pub approval_directory: PathBuf,
}
impl Regression {
    fn grant(&self) -> Result<Value> {
        let grant: Value = serde_json::from_slice(&private_file(
            &self.approval_directory.join("approval.json"),
        )?)
        .map_err(|_| "invalid_regression_grant")?;
        if grant["protocol"] != "autocal-a9-regression-v1"
            || grant["additional_tasks"] != 1
            || grant["maximum_new_events"] != 0
            || grant["roles"] != json!(["human-context-regression"])
            || grant["model"] != crate::window::MODEL
            || grant["nonce"]
                .as_str()
                .is_none_or(|s| s.len() != 32 || !s.bytes().all(|b| b.is_ascii_hexdigit()))
        {
            return Err("invalid_single_regression_authority".into());
        }
        let original = PathBuf::from(
            grant["original_allowance_directory"]
                .as_str()
                .ok_or("missing_original_allowance")?,
        );
        if !original.is_absolute() {
            return Err("invalid_original_allowance".into());
        }
        for file in [
            "approval.json",
            "automatic.json",
            "human.json",
            "human-dispatched.json",
        ] {
            let bytes = private_file(&original.join(file))?;
            if grant["original_sha256"][file] != format!("{:x}", Sha256::digest(bytes)) {
                return Err("original_consumed_allowance_changed".into());
            }
        }
        let original: Value =
            serde_json::from_slice(&private_file(&original.join("automatic.json"))?)
                .map_err(|_| "invalid_original_automatic_intent")?;
        if original["session_id"] != grant["session_id"]
            || original["run_id"] != grant["run_id"]
            || original["project"] != grant["project"]
            || original["model"] != crate::window::MODEL
        {
            return Err("regression_original_session_mismatch".into());
        }
        Ok(grant)
    }
    pub(crate) fn validate(&self, config: &Config) -> Result<()> {
        let grant = self.grant()?;
        let window = config
            .acceptance_window
            .as_ref()
            .ok_or("regression_requires_original_scope")?;
        if !self.approval_directory.is_absolute()
            || !config.service.as_ref().is_some_and(|s| s.manual_only)
            || grant["original_allowance_directory"].as_str() != window.approval_directory.to_str()
            || grant["project"] != window.project
        {
            return Err("regression_requires_manual_only_original_scope".into());
        }
        Ok(())
    }
    pub(crate) fn manual(&self, project: &str, session: &str, text: &str) -> Result<()> {
        let grant = self.grant()?;
        if grant["project"] != project
            || grant["session_id"] != session
            || grant["prompt_sha256"] != crate::window::digest(text)
            || grant["expires_at_ms"]
                .as_i64()
                .is_none_or(|v| crate::clock::sample().map_or(true, |now| now.wall_ms >= v))
        {
            return Err("regression_exact_permit_not_available".into());
        }
        let intent: Value =
            serde_json::from_slice(&private_file(&self.approval_directory.join("human.json"))?)
                .map_err(|_| "regression_bot_intent_required")?;
        for key in ["project", "session_id", "model", "nonce", "prompt_sha256"] {
            if intent[key] != grant[key] {
                return Err("regression_bot_intent_mismatch".into());
            }
        }
        if intent["role"] != "human-context-regression" {
            return Err("regression_role_mismatch".into());
        }
        let mut file = std::fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(self.approval_directory.join("dispatched.json"))
            .map_err(|_| "regression_already_dispatched_or_unavailable")?;
        serde_json::to_writer(&mut file, &intent).map_err(|_| "regression_intent_write_failed")?;
        file.flush()
            .and_then(|_| file.sync_all())
            .map_err(|_| "regression_intent_sync_failed")?;
        std::fs::File::open(&self.approval_directory)
            .and_then(|f| f.sync_all())
            .map_err(|_| "regression_parent_sync_failed".into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn new_single_grant_preserves_old_budget_and_never_redispatches() {
        let root = tempfile::tempdir().unwrap();
        let old = root.path().join("old");
        let new = root.path().join("new");
        for dir in [&old, &new] {
            crate::supervisor::private_directory(dir).unwrap();
        }
        let mut hashes = json!({});
        for name in [
            "approval.json",
            "automatic.json",
            "human.json",
            "human-dispatched.json",
        ] {
            crate::auth::durable_json(&old.join(name),&json!({"project":"demo","session_id":"s","run_id":"r","model":crate::window::MODEL})).unwrap();
            hashes[name] = json!(format!(
                "{:x}",
                Sha256::digest(private_file(&old.join(name)).unwrap())
            ));
        }
        let grant = json!({"protocol":"autocal-a9-regression-v1","additional_tasks":1,"maximum_new_events":0,
            "roles":["human-context-regression"],"model":crate::window::MODEL,"nonce":"a".repeat(32),
            "project":"demo","session_id":"s","run_id":"r","original_allowance_directory":old,
            "original_sha256":hashes,"prompt_sha256":crate::window::digest("exact"),
            "expires_at_ms":crate::clock::sample().unwrap().wall_ms+60_000});
        crate::auth::durable_json(&new.join("approval.json"), &grant).unwrap();
        let guard = Regression {
            approval_directory: new.clone(),
        };
        assert!(guard.manual("demo", "s", "exact").is_err());
        let mut intent = grant.clone();
        intent["role"] = json!("human-context-regression");
        crate::auth::durable_json(&new.join("human.json"), &intent).unwrap();
        assert!(guard.manual("demo", "s", "wrong").is_err());
        guard.manual("demo", "s", "exact").unwrap();
        assert!(guard.clone().manual("demo", "s", "exact").is_err());
        assert!(
            guard.grant().is_ok(),
            "old spent allowance remained byte-identical"
        );
    }
}
