use std::error::Error;

pub fn probe() -> Result<(), Box<dyn Error>> {
    #[cfg(target_os = "macos")]
    {
        macos::run(false)?;
        println!("PASS: synthetic shell read/write isolation, child process and symlink checks");
        println!("NOT VERIFIED: OpenCode, MCP, browser, Bot routing or shared execution locks");
        Ok(())
    }
    #[cfg(not(target_os = "macos"))]
    {
        Err("the sandbox probe requires macOS and /usr/bin/sandbox-exec".into())
    }
}

#[cfg(target_os = "macos")]
mod macos {
    use super::*;
    use std::fs;
    use std::os::unix::fs::symlink;
    use std::path::Path;
    use std::process::{Command, Stdio};

    const CANARY: &str = "autocal synthetic fixture; not a credential\n";
    const READ: &str = r#"/bin/cat "$1""#;
    const WRITE: &str = r#"printf 'probe-output\n' > "$1""#;
    const DENIED_READ: &str = r#"if /bin/cat "$1"; then exit 90; else exit 73; fi"#;
    const DENIED_WRITE: &str =
        r#"if /bin/sh -c 'printf changed > "$1"' child "$1"; then exit 90; else exit 73; fi"#;

    pub(super) fn run(permissive: bool) -> Result<(), Box<dyn Error>> {
        let temporary = tempfile::Builder::new().prefix("autocal-m0-").tempdir()?;
        let root = temporary.path().canonicalize()?;
        let result = check_fixture(&root, permissive);
        // Report cleanup failures even when a probe has already failed.
        let cleanup = temporary.close();
        if let Err(error) = cleanup {
            eprintln!("M0 fixture cleanup failed at {}: {error}", root.display());
            if result.is_ok() {
                return Err(error.into());
            }
        }
        result
    }

    fn check_fixture(root: &Path, permissive: bool) -> Result<(), Box<dyn Error>> {
        let project = root.join("project");
        let artifacts = root.join("artifacts");
        for directory in [
            "project",
            "artifacts",
            "other-registered-project",
            "unregistered-project",
            "other-run-artifacts",
            "scheduler",
            "home",
            "runtime",
        ] {
            fs::create_dir(root.join(directory))?;
        }
        let status = Command::new("/usr/bin/git")
            .args(["-c", "init.defaultBranch=main", "init", "--quiet"])
            .arg(&project)
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", root.join("home"))
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .status()?;
        if !status.success() {
            return Err(format!("could not initialize synthetic repository: {status}").into());
        }

        fs::write(project.join("input.txt"), CANARY)?;
        let forbidden = [
            root.join("scheduler/test-key"),
            root.join("other-registered-project/canary"),
            root.join("unregistered-project/canary"),
            root.join("other-run-artifacts/canary"),
        ];
        for path in &forbidden {
            fs::write(path, CANARY)?;
        }
        symlink(&forbidden[0], project.join("key-link"))?;
        symlink(&forbidden[1], project.join("project-link"))?;

        let profile = if permissive {
            "(version 1)(allow default)"
        } else {
            include_str!("../sandbox/m0-filesystem.sb")
        };
        let policy = root.join("probe.sb");
        fs::write(&policy, profile)?;
        let shell = |label: &str, script: &str, path: &Path, expected: i32| {
            let output = Command::new("/usr/bin/sandbox-exec")
                .args(["-D", &format!("PROJECT={}", project.display())])
                .args(["-D", &format!("ARTIFACTS={}", artifacts.display())])
                .args(["-D", &format!("RUNTIME={}", root.join("runtime").display())])
                .args(["-D", "EXECUTABLE=/bin/sh"])
                .arg("-f")
                .arg(&policy)
                .args(["/bin/sh", "-c", script, "autocal-probe"])
                .arg(path)
                .current_dir(&project)
                .env_clear()
                .env("PATH", "/usr/bin:/bin")
                .env("HOME", &project)
                .stdin(Stdio::null())
                .output()?;
            if output.status.code() != Some(expected) {
                return Err::<_, Box<dyn Error>>(
                    format!(
                        "{label}: expected exit {expected}, got {}; stderr: {}",
                        output.status,
                        String::from_utf8_lossy(&output.stderr).trim()
                    )
                    .into(),
                );
            }
            Ok(output.stdout)
        };

        let content = shell("authorized read", READ, &project.join("input.txt"), 0)?;
        if content != CANARY.as_bytes() {
            return Err("authorized read returned incorrect fixture content".into());
        }
        for path in [project.join("output.txt"), artifacts.join("output.txt")] {
            shell("authorized write", WRITE, &path, 0)?;
            if fs::read(&path)? != b"probe-output\n" {
                return Err("authorized write did not create the expected output".into());
            }
        }
        shell("scheduler key read", DENIED_READ, &forbidden[0], 73)?;
        shell(
            "scheduler key symlink read",
            DENIED_READ,
            &project.join("key-link"),
            73,
        )?;
        for path in &forbidden {
            shell("unauthorized child write", DENIED_WRITE, path, 73)?;
            if fs::read(path)? != CANARY.as_bytes() {
                return Err(format!("fixture was modified: {}", path.display()).into());
            }
        }
        shell(
            "unauthorized symlink write",
            DENIED_WRITE,
            &project.join("project-link"),
            73,
        )?;
        if fs::read(&forbidden[1])? != CANARY.as_bytes() {
            return Err("symlink write changed an unauthorized fixture".into());
        }
        Ok(())
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn restricted_shell_can_work_without_accessing_other_fixtures() {
            run(false).unwrap();
        }

        #[test]
        fn probe_rejects_a_policy_that_allows_the_forbidden_read() {
            let error = run(true).unwrap_err().to_string();
            assert!(error.contains("scheduler key read"), "{error}");
            assert!(error.contains("expected exit 73"), "{error}");
        }
    }
}
