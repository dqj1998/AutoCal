use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};

pub(crate) type Result<T> = std::result::Result<T, String>;

pub(crate) const DIRECT_ALIAS: &str = "autocal-direct";

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Config {
    pub execution_mode: String,
    /// Primary calendar (also the legacy backup/restore and acceptance calendar).
    pub calendar_id: String,
    /// Additional product calendars scanned/executed by the same service,
    /// sharing leases, browser slots, outbox and delivery state.
    #[serde(default)]
    pub additional_calendar_ids: Vec<String>,
    pub claimant: String,
    pub state_directory: PathBuf,
    pub allowed_writers: Vec<String>,
    pub projects: BTreeMap<String, Project>,
    #[serde(default)]
    pub browser_slots: Vec<String>,
    #[serde(default)]
    pub direct: Option<Direct>,
    #[serde(default)]
    pub oauth: Option<crate::auth::Credentials>,
    #[serde(default)]
    pub service: Option<Service>,
    #[serde(default)]
    pub acceptance_window: Option<crate::window::Window>,
    #[serde(default)]
    pub handoff_regression: Option<crate::regression::Regression>,
    #[serde(default)]
    pub backup: Option<BackupConfig>,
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
    #[serde(default = "progress_seconds")]
    pub progress_seconds: u64,
}

fn poll_seconds() -> u64 {
    60
}
fn retention_days() -> u32 {
    30
}
fn progress_seconds() -> u64 {
    60
}
fn backup_interval_seconds() -> u64 {
    3600
}
fn backup_retain() -> u32 {
    30
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct BackupConfig {
    /// Absolute private directory outside the repository. Defaults to
    /// `<state_directory>/calendar-backups`.
    #[serde(default)]
    pub directory: Option<PathBuf>,
    #[serde(default = "backup_interval_seconds")]
    pub interval_seconds: u64,
    #[serde(default = "backup_retain")]
    pub retain: u32,
}

impl Config {
    pub(crate) fn backup_directory(&self) -> PathBuf {
        self.backup
            .as_ref()
            .and_then(|backup| backup.directory.clone())
            .unwrap_or_else(|| self.state_directory.join("calendar-backups"))
    }
    pub(crate) fn backup_interval_ms(&self) -> i64 {
        self.backup
            .as_ref()
            .map(|backup| backup.interval_seconds)
            .unwrap_or_else(backup_interval_seconds) as i64
            * 1000
    }
    pub(crate) fn backup_retain(&self) -> usize {
        self.backup
            .as_ref()
            .map(|backup| backup.retain)
            .unwrap_or_else(backup_retain) as usize
    }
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
    #[serde(default)]
    pub sandbox: bool,
    pub verification_version: String,
    pub verification: Vec<Verification>,
    #[serde(default)]
    pub covered_instructions: Vec<String>,
    #[serde(default = "default_budget")]
    pub run_budget_seconds: u64,
    #[serde(default)]
    pub preflight: Vec<Preflight>,
    #[serde(default)]
    pub publish: Option<Publish>,
    #[serde(default)]
    pub executor: Option<Executor>,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Direct {
    pub workspace: PathBuf,
    pub executor: Executor,
    #[serde(default = "direct_version")]
    pub verification_version: String,
    #[serde(default)]
    pub verification: Vec<Verification>,
    #[serde(default = "default_budget")]
    pub run_budget_seconds: u64,
    #[serde(default)]
    pub preflight: Vec<Preflight>,
    #[serde(default)]
    pub publish: Option<Publish>,
}

fn direct_version() -> String {
    "direct-v1".into()
}

fn default_budget() -> u64 {
    900
}

/// A command run once before a run is dispatched. It lets a project refuse to
/// start when the browser bridge or a site login is unavailable, instead of
/// letting the executor improvise.
#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Preflight {
    pub program: PathBuf,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub expected_exit: i32,
    #[serde(default)]
    pub stdout_contains: Vec<String>,
}

/// Publishing result contract. The executor writes `result_file`; AutoCal
/// re-opens every published URL in the same logged-in browser and never trusts
/// the executor's own claim of success. `result_file` is either workspace
/// relative or absolute with a `{run}` placeholder, so a run outside the
/// worktree gets its own file instead of a shared one that can go stale.
#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Publish {
    pub result_file: PathBuf,
    /// Document response status observed in the browser network log. The
    /// rendered page is the primary evidence; when the buffer no longer holds
    /// the document response, URL identity and `page_contains` still decide.
    #[serde(default = "publish_status")]
    pub expected_status: u16,
    #[serde(default)]
    pub url_contains: Vec<String>,
    #[serde(default)]
    pub page_contains: Vec<String>,
}

fn publish_status() -> u16 {
    200
}

impl Publish {
    /// Resolve the result file for one run. Absolute paths keep the `{run}`
    /// placeholder expanded; workspace-relative paths stay relative to the
    /// run's private copy so sandboxed runs never share a result file.
    pub(crate) fn result_path(&self, workspace: &Path, run: &str) -> PathBuf {
        let raw = self.result_file.to_string_lossy();
        let path = PathBuf::from(raw.replace("{run}", run));
        if path.is_absolute() {
            path
        } else {
            workspace.join(path)
        }
    }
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

fn valid_calendar_id(id: &str) -> bool {
    !id.trim().is_empty()
        && id == id.trim()
        && id != "primary"
        && id.len() <= 1024
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'@' | b'.' | b'_' | b'+' | b'-'))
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
    pub(crate) fn calendar_ids(&self) -> Vec<String> {
        let mut ids = vec![self.calendar_id.clone()];
        ids.extend(self.additional_calendar_ids.iter().cloned());
        ids
    }

    pub(crate) fn is_configured_calendar(&self, calendar_id: &str) -> bool {
        self.calendar_id == calendar_id
            || self
                .additional_calendar_ids
                .iter()
                .any(|id| id == calendar_id)
    }

    pub(crate) fn load(path: &Path) -> Result<Self> {
        let mut config: Self =
            serde_json::from_slice(&private_file(path)?).map_err(|_| "invalid_config_json")?;
        config.validate()?;
        Ok(config)
    }

    pub(crate) fn validate(&mut self) -> Result<()> {
        if self.execution_mode != "trusted-account"
            || !valid_calendar_id(&self.calendar_id)
            || self.additional_calendar_ids.len() > 15
            || self
                .additional_calendar_ids
                .iter()
                .any(|id| !valid_calendar_id(id) || *id == self.calendar_id)
            || self
                .additional_calendar_ids
                .iter()
                .collect::<std::collections::BTreeSet<_>>()
                .len()
                != self.additional_calendar_ids.len()
            || !alias(&self.claimant)
            || !self.state_directory.is_absolute()
            || self.allowed_writers.is_empty()
            || (self.projects.is_empty() && self.direct.is_none())
            || self
                .allowed_writers
                .iter()
                .any(|email| !email.contains('@') || email.trim() != email)
        {
            return Err("invalid_calendar_identity_state_or_trust_config".into());
        }
        if self.browser_slots.iter().any(|slot| {
            slot.trim().is_empty()
                || slot.len() > 120
                || slot.trim() != slot
                || slot.chars().any(|c| c.is_control())
        }) || self.browser_slots.len() > 16
            || self
                .browser_slots
                .iter()
                .collect::<std::collections::BTreeSet<_>>()
                .len()
                != self.browser_slots.len()
        {
            return Err("invalid_browser_slots".into());
        }
        for (name, project) in &mut self.projects {
            if self.direct.is_some() && name == DIRECT_ALIAS {
                continue;
            }
            if !alias(name) {
                return Err("invalid_project_or_missing_verification".into());
            }
            validate_project(project, true)?;
        }
        if let Some(direct) = self.direct.clone() {
            self.projects.remove(DIRECT_ALIAS);
            let mut project = Project {
                directory: direct.workspace,
                sandbox: true,
                verification_version: direct.verification_version,
                verification: direct.verification,
                covered_instructions: Vec::new(),
                run_budget_seconds: direct.run_budget_seconds,
                preflight: direct.preflight,
                publish: direct.publish,
                executor: Some(direct.executor),
            };
            validate_project(&mut project, false)?;
            self.projects.insert(DIRECT_ALIAS.into(), project);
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
                || !(1..=3600).contains(&service.progress_seconds)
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
        if let Some(backup) = &self.backup
            && (backup
                .directory
                .as_ref()
                .is_some_and(|path| !path.is_absolute())
                || !(1..=86_400).contains(&backup.interval_seconds)
                || !(1..=1000).contains(&backup.retain))
        {
            return Err("invalid_backup_config".into());
        }
        Ok(())
    }
}

fn validate_project(project: &mut Project, require_verification: bool) -> Result<()> {
    if !project.directory.is_absolute() || project.verification_version.trim().is_empty() {
        return Err("invalid_project_or_missing_verification".into());
    }
    if require_verification && project.verification.is_empty() && project.publish.is_none() {
        return Err("invalid_project_or_missing_verification".into());
    }
    if !(60..=86_400).contains(&project.run_budget_seconds) {
        return Err("invalid_run_budget".into());
    }
    for preflight in &project.preflight {
        if !preflight.program.is_absolute()
            || !preflight.program.is_file()
            || fs::metadata(&preflight.program)
                .map_err(|_| "preflight_program_unavailable")?
                .permissions()
                .mode()
                & 0o111
                == 0
            || !(0..=255).contains(&preflight.expected_exit)
            || preflight
                .args
                .iter()
                .chain(preflight.stdout_contains.iter())
                .any(|arg| arg.contains('\0'))
        {
            return Err("invalid_preflight_command".into());
        }
    }
    if let Some(publish) = &project.publish {
        // `{run}` is a deployment-controlled placeholder, never executor input.
        let resolved = publish
            .result_file
            .to_string_lossy()
            .replace("{run}", "run");
        let path = std::path::Path::new(&resolved);
        let relative = path.is_relative()
            && !path.as_os_str().is_empty()
            && path
                .components()
                .all(|part| matches!(part, std::path::Component::Normal(_)));
        let absolute = path.is_absolute()
            && path.components().all(|part| {
                matches!(
                    part,
                    std::path::Component::RootDir | std::path::Component::Normal(_)
                )
            })
            && path.file_name().is_some();
        if !(relative || absolute)
            || !(200..=299).contains(&publish.expected_status)
            || publish
                .url_contains
                .iter()
                .chain(publish.page_contains.iter())
                .any(|text| text.is_empty() || text.contains('\0'))
        {
            return Err("invalid_publish_contract".into());
        }
    }
    project.directory = project
        .directory
        .canonicalize()
        .map_err(|_| "project_unavailable")?;
    let git =
        fs::symlink_metadata(project.directory.join(".git")).map_err(|_| "git_root_required")?;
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
    Ok(())
}

fn alias(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 64
        && value.as_bytes()[0].is_ascii_alphanumeric()
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn direct_workspace_is_registered_without_a_project_entry() {
        let root = tempfile::tempdir().unwrap();
        let workspace = root.path().join("direct");
        fs::create_dir(&workspace).unwrap();
        assert!(
            std::process::Command::new("/usr/bin/git")
                .args(["init", "--quiet"])
                .arg(&workspace)
                .status()
                .unwrap()
                .success()
        );
        let mut config = Config {
            execution_mode: "trusted-account".into(),
            calendar_id: "calendar@example.com".into(),
            additional_calendar_ids: vec![],
            claimant: "test".into(),
            state_directory: root.path().join("state"),
            allowed_writers: vec!["owner@example.com".into()],
            projects: BTreeMap::new(),
            browser_slots: vec![],
            direct: Some(Direct {
                workspace,
                executor: Executor {
                    url: "http://127.0.0.1:49200".into(),
                    password: "test".into(),
                    supervisor: crate::supervisor::Config {
                        executable: "/usr/bin/true".into(),
                        runtime_directory: root.path().join("runtime"),
                        mcp_servers: vec![],
                    },
                    model: Model {
                        provider: "test".into(),
                        id: "test".into(),
                    },
                    permissions: vec![],
                },
                verification_version: "direct-v1".into(),
                verification: vec![],
                run_budget_seconds: 900,
                preflight: vec![],
                publish: None,
            }),
            oauth: None,
            service: None,
            acceptance_window: None,
            handoff_regression: None,
            backup: None,
        };
        config.validate().unwrap();
        assert!(config.projects.contains_key(DIRECT_ALIAS));
        config.validate().unwrap();
    }

    fn direct_config(root: &std::path::Path, result_file: &str) -> Config {
        let workspace = root.join("direct");
        fs::create_dir(&workspace).unwrap();
        assert!(
            std::process::Command::new("/usr/bin/git")
                .args(["init", "--quiet"])
                .arg(&workspace)
                .status()
                .unwrap()
                .success()
        );
        Config {
            execution_mode: "trusted-account".into(),
            calendar_id: "calendar@example.com".into(),
            additional_calendar_ids: vec![],
            claimant: "test".into(),
            state_directory: root.join("state"),
            allowed_writers: vec!["owner@example.com".into()],
            projects: BTreeMap::new(),
            browser_slots: vec![],
            direct: Some(Direct {
                workspace,
                executor: Executor {
                    url: "http://127.0.0.1:49200".into(),
                    password: "test".into(),
                    supervisor: crate::supervisor::Config {
                        executable: "/usr/bin/true".into(),
                        runtime_directory: root.join("runtime"),
                        mcp_servers: vec![],
                    },
                    model: Model {
                        provider: "test".into(),
                        id: "test".into(),
                    },
                    permissions: vec![],
                },
                verification_version: "direct-v1".into(),
                verification: vec![],
                run_budget_seconds: 900,
                preflight: vec![],
                publish: Some(Publish {
                    result_file: result_file.into(),
                    expected_status: 200,
                    url_contains: vec![],
                    page_contains: vec![],
                }),
            }),
            oauth: None,
            service: None,
            acceptance_window: None,
            handoff_regression: None,
            backup: None,
        }
    }

    #[test]
    fn publish_result_file_accepts_workspace_relative_and_absolute_templates() {
        for (name, result_file) in [
            ("relative", "publish-result.json"),
            (
                "absolute",
                "/Users/example/HDD/autocal-results/{run}/autocal-result.json",
            ),
        ] {
            let root = tempfile::tempdir().unwrap();
            let mut config = direct_config(root.path(), result_file);
            config
                .validate()
                .unwrap_or_else(|error| panic!("{name}: {error}"));
            let publish = config.direct.as_ref().unwrap().publish.as_ref().unwrap();
            let resolved = publish.result_path(std::path::Path::new("/w"), "run1");
            let expected = if result_file.starts_with('/') {
                "/Users/example/HDD/autocal-results/run1/autocal-result.json".to_string()
            } else {
                format!("/w/{result_file}")
            };
            assert_eq!(resolved.display().to_string(), expected, "{name}");
        }
    }

    #[test]
    fn publish_result_file_rejects_parent_components_and_bare_root() {
        for result_file in ["../autocal-result.json", "/", "/Users/../tmp/a.json"] {
            let root = tempfile::tempdir().unwrap();
            let mut config = direct_config(root.path(), result_file);
            assert_eq!(
                config.validate().err().map(|error| error.to_string()),
                Some("invalid_publish_contract".into()),
                "{result_file}"
            );
        }
    }
}
