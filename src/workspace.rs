use std::path::{Component, Path, PathBuf};
use std::process::Stdio;

pub(crate) fn copy(source: &Path, destination: &Path) -> Result<(), String> {
    if destination.exists() {
        return Err("workspace_exists".into());
    }
    crate::supervisor::private_directory(destination).map_err(|_| "workspace_root_failed")?;
    clone_path(&source.join(".git"), &destination.join(".git"))?;
    let mut files = git_list(source, &["ls-files", "-z"])?;
    files.extend(git_list(
        source,
        &["ls-files", "--others", "--exclude-standard", "-z"],
    )?);
    files.sort();
    files.dedup();
    for relative in files {
        let relative = PathBuf::from(relative);
        if relative.as_os_str().is_empty()
            || relative.is_absolute()
            || relative
                .components()
                .any(|component| matches!(component, Component::ParentDir))
        {
            continue;
        }
        let from = source.join(&relative);
        let to = destination.join(&relative);
        let Ok(metadata) = std::fs::symlink_metadata(&from) else {
            continue;
        };
        if let Some(parent) = to.parent() {
            std::fs::create_dir_all(parent).map_err(|_| "workspace_copy_failed")?;
        }
        if metadata.file_type().is_symlink() {
            let Ok(target) = std::fs::read_link(&from) else {
                continue;
            };
            if target.is_absolute()
                || target
                    .components()
                    .any(|component| matches!(component, Component::ParentDir))
            {
                continue;
            }
            std::os::unix::fs::symlink(target, &to).map_err(|_| "workspace_copy_failed")?;
        } else if metadata.is_file() {
            std::fs::copy(&from, &to).map_err(|_| "workspace_copy_failed")?;
        }
    }
    Ok(())
}

fn git_list(source: &Path, args: &[&str]) -> Result<Vec<String>, String> {
    let output = std::process::Command::new("/usr/bin/git")
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .args(["--no-optional-locks", "-c", "core.fsmonitor=false", "-C"])
        .arg(source)
        .args(args)
        .output()
        .map_err(|_| "workspace_git_failed")?;
    if !output.status.success() {
        return Err("workspace_git_failed".into());
    }
    Ok(output
        .stdout
        .split(|byte| *byte == 0)
        .filter(|value| !value.is_empty())
        .map(|value| String::from_utf8_lossy(value).into_owned())
        .collect())
}

fn clone_path(source: &Path, destination: &Path) -> Result<(), String> {
    if std::process::Command::new("/bin/cp")
        .args(["-c", "-R"])
        .arg(source)
        .arg(destination)
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
    {
        return Ok(());
    }
    if std::process::Command::new("/bin/cp")
        .arg("-R")
        .arg(source)
        .arg(destination)
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
    {
        return Ok(());
    }
    Err("workspace_copy_failed".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn git(directory: &Path, args: &[&str]) {
        let status = std::process::Command::new("/usr/bin/git")
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .args(["-C"])
            .arg(directory)
            .args([
                "-c",
                "user.email=test@example.com",
                "-c",
                "user.name=AutoCal Test",
            ])
            .args(args)
            .status()
            .unwrap();
        assert!(status.success());
    }

    #[test]
    fn copies_tracked_and_untracked_but_not_ignored_files() {
        let root = tempfile::tempdir().unwrap();
        let source = root.path().join("source");
        std::fs::create_dir(&source).unwrap();
        git(&source, &["init", "--quiet"]);
        std::fs::write(source.join(".gitignore"), "ignored.txt\n").unwrap();
        std::fs::write(source.join("tracked.txt"), "tracked").unwrap();
        git(&source, &["add", "."]);
        git(&source, &["commit", "--quiet", "-m", "initial"]);
        std::fs::write(source.join("kept.txt"), "kept").unwrap();
        std::fs::write(source.join("ignored.txt"), "secret").unwrap();
        let destination = root.path().join("destination");
        copy(&source, &destination).unwrap();
        assert_eq!(
            std::fs::read_to_string(destination.join("tracked.txt")).unwrap(),
            "tracked"
        );
        assert_eq!(
            std::fs::read_to_string(destination.join("kept.txt")).unwrap(),
            "kept"
        );
        assert!(!destination.join("ignored.txt").exists());
        assert!(destination.join(".git").is_dir());
    }
}
