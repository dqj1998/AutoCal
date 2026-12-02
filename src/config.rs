use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};

pub(crate) type Result<T> = std::result::Result<T, String>;

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Config {
    pub execution_mode: String,
    pub calendar_id: String,
    pub claimant: String,
    pub state_directory: PathBuf,
    pub allowed_writers: Vec<String>,
    pub projects: BTreeMap<String, Project>,
    #[serde(default)]
    pub oauth: Option<crate::auth::Credentials>,
    #[serde(default)]
    pub service: Option<Service>,
    #[serde(default)]
    pub acceptance_window: Option<crate::window::Window>,
    #[serde(default)]
    pub handoff_regression: Option<crate::regression::Regression>,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Service {
    #[serde(default)]
    pub manual_only: bool,
    pub listen: std::net::SocketAddr,
    pub token: String,
    pub telegram: Option<Telegram>,
    #[serde(default = "poll_seconds")]
    pub scan_seconds: u64,
    #[serde(default = "retention_days")]
    pub retention_days: u32,
}

fn poll_seconds() -> u64 {
    60
}
fn retention_days() -> u32 {
    30
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Telegram {
    pub token_file: PathBuf,
    pub recipient: String,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Executor {
    pub url: String,
    pub password: String,
    pub supervisor: crate::supervisor::Config,
    pub model: Model,
    pub permissions: Vec<serde_json::Value>,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Model {
    #[serde(rename = "providerID")]
    pub provider: String,
    pub id: String,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Project {
    pub directory: PathBuf,
    pub verification_version: String,
    pub verification: Vec<Verification>,
    #[serde(default)]
    pub covered_instructions: Vec<String>,
    #[serde(default)]
    pub executor: Option<Executor>,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Verification {
    pub program: PathBuf,
    pub args: Vec<String>,
    pub directory: PathBuf,
    pub expected_exit: i32,
    pub artifacts: Vec<ArtifactRequirement>,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ArtifactRequirement {
    pub kind: String,
    pub minimum: u32,
}

pub(crate) fn private_file(path: &Path) -> Result<Vec<u8>> {
    let uid = rustix::process::getuid();
    if uid.is_root() || uid != rustix::process::geteuid() {
        return Err("nonroot_unchanged_uid_required".into());
    }
    let metadata = fs::symlink_metadata(path).map_err(|_| "private_file_unavailable")?;
    if !metadata.is_file()
        || metadata.uid() != uid.as_raw()
        || metadata.permissions().mode() & 0o077 != 0
        || metadata.len() > 65_536
    {
        return Err("owned_private_regular_file_required".into());
    }
    fs::read(path).map_err(|_| "private_file_read_failed".into())
}

impl Config {
    pub(crate) fn load(path: &Path) -> Result<Self> {
        let mut config: Self =
            serde_json::from_slice(&private_file(path)?).map_err(|_| "invalid_config_json")?;
        config.validate()?;
        Ok(config)
    }

    pub(crate) fn validate(&mut self) -> Result<()> {
        if self.execution_mode != "trusted-account"
            || self.calendar_id.trim().is_empty()
            || self.calendar_id == "primary"
            || self.calendar_id.len() > 1024
            || !alias(&self.claimant)
            || !self.state_directory.is_absolute()
            || self.allowed_writers.is_empty()
            || self.projects.is_empty()
            || self
                .allowed_writers
                .iter()
                .any(|email| !email.contains('@') || email.trim() != email)
        {
            return Err("invalid_calendar_identity_state_or_trust_config".into());
        }
        for (name, project) in &mut self.projects {
            if !alias(name)
                || !project.directory.is_absolute()
                || project.verification_version.trim().is_empty()
                || project.verification.is_empty()
            {
                return Err("invalid_project_or_missing_verification".into());
            }
            project.directory = project
                .directory
                .canonicalize()
                .map_err(|_| "project_unavailable")?;
            let git = fs::symlink_metadata(project.directory.join(".git"))
                .map_err(|_| "git_root_required")?;
            if !git.is_dir() {
                return Err("gitdir_pointers_or_worktrees_unsupported".into());
            }
            let root = std::process::Command::new("/usr/bin/git")
                .env_clear()
                .env("PATH", "/usr/bin:/bin")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .args(["--no-optional-locks", "-c", "core.fsmonitor=false", "-C"])
                .arg(&project.directory)
                .args(["rev-parse", "--show-toplevel"])
                .output()
                .map_err(|_| "git_root_check_failed")?;
            if !root.status.success()
                || Path::new(
                    std::str::from_utf8(&root.stdout)
                        .map_err(|_| "invalid_git_root")?
                        .trim(),
                )
                .canonicalize()
                .map_err(|_| "git_root_unavailable")?
                    != project.directory
            {
                return Err("registered_directory_must_be_git_root".into());
            }
            for check in &mut project.verification {
                if !check.program.is_absolute()
                    || !check.program.is_file()
                    || fs::metadata(&check.program)
                        .map_err(|_| "verification_program_unavailable")?
                        .permissions()
                        .mode()
                        & 0o111
                        == 0
                    || !check.directory.is_absolute()
                    || !(0..=255).contains(&check.expected_exit)
                    || check.args.iter().any(|arg| arg.contains('\0'))
                    || check
                        .artifacts
                        .iter()
                        .any(|item| item.kind != "png" || item.minimum == 0)
                {
                    return Err("invalid_verification_command_or_artifacts".into());
                }
                check.directory = check
                    .directory
                    .canonicalize()
                    .map_err(|_| "verification_directory_unavailable")?;
                if !check.directory.starts_with(&project.directory) {
                    return Err("verification_directory_outside_repository".into());
                }
            }
        }
        if let Some(oauth) = &self.oauth
            && (!oauth.client_file.is_absolute() || !oauth.token_file.is_absolute())
        {
            return Err("oauth_paths_must_be_absolute".into());
        }
        if let Some(service) = &self.service {
            if !service.listen.ip().is_loopback()
                || service.token.len() < 32
                || !service.token.bytes().all(|b| (0x21..=0x7e).contains(&b))
                || !(1..=3600).contains(&service.scan_seconds)
                || service.retention_days == 0
                || service.telegram.as_ref().is_some_and(|t| {
                    let digits = t.recipient.strip_prefix('-').unwrap_or(&t.recipient);
                    !t.token_file.is_absolute()
                        || digits.is_empty()
                        || !digits.bytes().all(|b| b.is_ascii_digit())
                })
            {
                return Err("invalid_service_config".into());
            }
            for project in self.projects.values() {
                let executor = project
                    .executor
                    .as_ref()
                    .ok_or("service_executor_required")?;
                if executor.model.provider.is_empty()
                    || executor.model.id.is_empty()
                    || executor.permissions.is_empty()
                    || !executor.permissions.iter().any(|rule| {
                        rule["action"] == "*" && rule["resource"] == "*" && rule["effect"] == "deny"
                    })
                    || executor
                        .permissions
                        .iter()
                        .any(|rule| !matches!(rule["effect"].as_str(), Some("allow" | "deny")))
                {
                    return Err("explicit_model_and_default_deny_permissions_required".into());
                }
            }
        }
        if let Some(window) = &self.acceptance_window {
            window.validate(self)?;
        }
        if let Some(regression) = &self.handoff_regression {
            regression.validate(self)?;
        }
        Ok(())
    }
}

fn alias(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 64
        && value.as_bytes()[0].is_ascii_alphanumeric()
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
}
