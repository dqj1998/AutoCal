use crate::config::Result;
use serde_json::{Value, json};
use std::path::Path;
use std::process::Command;

fn command(repository: &Path) -> Command {
    let mut command = Command::new("/usr/bin/git");
    command
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("LC_ALL", "C")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_PAGER", "cat")
        .args([
            "--no-pager",
            "--no-optional-locks",
            "-c",
            "core.fsmonitor=false",
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "core.untrackedCache=false",
            "-C",
        ])
        .arg(repository);
    command
}

fn query(repository: &Path, args: &[&str]) -> Result<Vec<u8>> {
    let filters = command(repository)
        .args([
            "config",
            "--null",
            "--name-only",
            "--get-regexp",
            "^filter\\.",
        ])
        .output()
        .map_err(|_| "git_config_check_failed")?;
    if !matches!(filters.status.code(), Some(0 | 1)) {
        return Err("git_config_check_failed".into());
    }
    let mut cmd = command(repository);
    for key in filters
        .stdout
        .split(|byte| *byte == 0)
        .filter(|key| !key.is_empty())
    {
        let key = std::str::from_utf8(key).map_err(|_| "git_config_key_invalid")?;
        cmd.arg("-c").arg(format!(
            "{key}={}",
            if key.ends_with(".required") {
                "false"
            } else {
                ""
            }
        ));
    }
    let output = cmd.args(args).output().map_err(|_| "git_query_failed")?;
    if !output.status.success() || output.stdout.len() > 16 * 1024 * 1024 {
        return Err("git_query_failed_or_oversized".into());
    }
    Ok(output.stdout)
}

pub(crate) fn head(repository: &Path) -> Result<String> {
    let bytes = query(repository, &["rev-parse", "--verify", "HEAD"])?;
    let value = std::str::from_utf8(&bytes)
        .map_err(|_| "git_head_invalid")?
        .trim();
    if !matches!(value.len(), 40 | 64) || !value.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("git_head_invalid".into());
    }
    Ok(value.into())
}

pub(crate) fn clean(repository: &Path) -> Result<bool> {
    Ok(query(
        repository,
        &[
            "status",
            "--porcelain=v1",
            "-z",
            "--untracked-files=all",
            "--ignore-submodules=none",
        ],
    )?
    .is_empty())
}

/// Commit every non-ignored change in a dirty worktree before an automatic
/// run, so leftover task outputs do not block future scheduled execution.
/// Returns the new commit id when a commit was created.
pub(crate) fn autocommit(repository: &Path, run: &str) -> Result<Option<String>> {
    if clean(repository)? {
        return Ok(None);
    }
    for marker in [
        "MERGE_HEAD",
        "REBASE_HEAD",
        "CHERRY_PICK_HEAD",
        "BISECT_LOG",
    ] {
        let bytes = query(repository, &["rev-parse", "--git-path", marker])?;
        let path = std::str::from_utf8(&bytes)
            .map_err(|_| "dirty_worktree_autocommit_failed:state_path_invalid")?
            .trim();
        if !path.is_empty() && repository.join(path).exists() {
            return Err("dirty_worktree_autocommit_in_progress".into());
        }
    }
    query(repository, &["add", "-A"])
        .map_err(|error| format!("dirty_worktree_autocommit_failed:{error}"))?;
    let staged = query(repository, &["diff", "--cached", "--name-only"])
        .map_err(|error| format!("dirty_worktree_autocommit_failed:{error}"))?;
    if staged.is_empty() {
        return Err("dirty_worktree_autocommit_failed:nothing_staged".into());
    }
    let message = format!("AutoCal auto-commit dirty worktree before run {run}");
    query(
        repository,
        &[
            "-c",
            "user.name=AutoCal",
            "-c",
            "user.email=autocal@localhost",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "--no-verify",
            "-m",
            &message,
        ],
    )
    .map_err(|error| format!("dirty_worktree_autocommit_failed:{error}"))?;
    let after = head(repository)?;
    if !clean(repository)? {
        return Err("dirty_worktree_autocommit_failed:worktree_still_dirty".into());
    }
    Ok(Some(after))
}

fn counts(bytes: &[u8]) -> Value {
    let mut files = 0u64;
    let mut added = 0u64;
    let mut removed = 0u64;
    let mut binary = 0u64;
    for line in bytes
        .split(|byte| *byte == b'\n')
        .filter(|line| !line.is_empty())
    {
        let columns: Vec<_> = line.splitn(3, |byte| *byte == b'\t').collect();
        if columns.len() == 3 {
            files += 1;
            match (
                std::str::from_utf8(columns[0])
                    .ok()
                    .and_then(|s| s.parse::<u64>().ok()),
                std::str::from_utf8(columns[1])
                    .ok()
                    .and_then(|s| s.parse::<u64>().ok()),
            ) {
                (Some(a), Some(r)) => {
                    added += a;
                    removed += r;
                }
                _ => binary += 1,
            }
        }
    }
    json!({"files":files,"added":added,"removed":removed,"binary":binary})
}

pub(crate) fn statistics(repository: &Path, before: &str) -> Result<Value> {
    if !matches!(before.len(), 40 | 64) || !before.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("git_before_head_invalid".into());
    }
    let after = head(repository)?;
    let committed = query(
        repository,
        &[
            "diff",
            "--no-ext-diff",
            "--no-textconv",
            "--no-renames",
            "--numstat",
            before,
            &after,
            "--",
        ],
    )?;
    let worktree = query(
        repository,
        &[
            "diff",
            "--no-ext-diff",
            "--no-textconv",
            "--no-renames",
            "--numstat",
            "HEAD",
            "--",
        ],
    )?;
    let untracked = query(
        repository,
        &["ls-files", "--others", "--exclude-standard", "-z"],
    )?;
    Ok(json!({
        "before":before, "after":after, "committed":counts(&committed), "worktree":counts(&worktree),
        "untracked":untracked.iter().filter(|byte| **byte == 0).count(),
        "attribution":"unconfirmed_external_terminal_edits_cannot_be_excluded"
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn statistics_disable_external_diff_textconv_and_filters() {
        let root = tempfile::tempdir().unwrap();
        let git = |args: &[&str]| {
            assert!(command(root.path()).args(args).status().unwrap().success());
        };
        git(&["init", "--quiet"]);
        git(&["config", "user.email", "fixture@example.com"]);
        git(&["config", "user.name", "Fixture"]);
        std::fs::write(root.path().join("a"), "one\n").unwrap();
        git(&["add", "a"]);
        git(&["commit", "--quiet", "-m", "fixture"]);
        let before = head(root.path()).unwrap();
        assert!(clean(root.path()).unwrap());
        std::fs::write(
            root.path().join(".gitattributes"),
            "* diff=evil filter=evil\n",
        )
        .unwrap();
        git(&["config", "diff.external", "touch SHOULD_NOT_EXIST"]);
        git(&["config", "diff.evil.textconv", "touch SHOULD_NOT_EXIST"]);
        git(&["config", "filter.evil.clean", "touch SHOULD_NOT_EXIST"]);
        git(&["config", "filter.evil.process", "touch SHOULD_NOT_EXIST"]);
        std::fs::write(root.path().join("a"), "two\n").unwrap();
        assert!(!clean(root.path()).unwrap());
        let stats = statistics(root.path(), &before).unwrap();
        assert_eq!(stats["worktree"]["files"], 1);
        assert!(!root.path().join("SHOULD_NOT_EXIST").exists());
    }

    #[test]
    fn autocommit_commits_leftovers_without_configured_identity() {
        let root = tempfile::tempdir().unwrap();
        let git = |args: &[&str]| {
            assert!(command(root.path()).args(args).status().unwrap().success());
        };
        git(&["init", "--quiet"]);
        git(&["config", "user.email", "fixture@example.com"]);
        git(&["config", "user.name", "Fixture"]);
        std::fs::write(root.path().join("tracked"), "one\n").unwrap();
        git(&["add", "tracked"]);
        git(&["commit", "--quiet", "-m", "fixture"]);
        git(&["config", "--unset", "user.email"]);
        git(&["config", "--unset", "user.name"]);
        let before = head(root.path()).unwrap();
        assert_eq!(autocommit(root.path(), "run-1").unwrap(), None);
        std::fs::write(root.path().join("leftover"), "preserve").unwrap();
        std::fs::write(root.path().join("tracked"), "two\n").unwrap();
        let after = autocommit(root.path(), "run-1").unwrap().unwrap();
        assert_ne!(after, before);
        assert_eq!(head(root.path()).unwrap(), after);
        assert!(clean(root.path()).unwrap());
        assert_eq!(
            std::fs::read_to_string(root.path().join("leftover")).unwrap(),
            "preserve"
        );
        let log = query(root.path(), &["log", "-1", "--pretty=%s"]).unwrap();
        assert_eq!(
            String::from_utf8(log).unwrap().trim(),
            "AutoCal auto-commit dirty worktree before run run-1"
        );
    }
}
