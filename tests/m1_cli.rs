#![cfg(unix)]
use serde_json::{Value, json};
use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::process::Command;

#[test]
fn offline_cli_persists_claims_without_execution_and_rejects_live_state_reuse() {
    let root = tempfile::tempdir().unwrap();
    let repository = root.path().join("repo");
    fs::create_dir(&repository).unwrap();
    assert!(
        Command::new("/usr/bin/git")
            .args(["init", "--quiet"])
            .arg(&repository)
            .status()
            .unwrap()
            .success()
    );
    let alias = root.path().join("alias");
    symlink(&repository, &alias).unwrap();
    let config_file = root.path().join("config.json");
    let config = json!({
        "execution_mode": "trusted-account",
        "calendar_id": "tasks@example.com", "claimant": "local-test",
        "state_directory": root.path().join("state"), "allowed_writers": ["owner@example.com"],
        "projects": {
            "demo": {
                "directory": alias, "verification_version": "v1",
                "verification": [{
                    "program": "/usr/bin/touch",
                    "args": [repository.join("MUST_NOT_EXECUTE")],
                    "directory": repository, "expected_exit": 0, "artifacts": []
                }]
            }
        }
    });
    fs::write(&config_file, config.to_string()).unwrap();
    fs::set_permissions(&config_file, fs::Permissions::from_mode(0o600)).unwrap();
    let fixture = root.path().join("events.json");
    fs::write(
        &fixture,
        json!({
            "access": [{"role":"owner","scope":{"type":"user","value":"owner@example.com"}}],
            "events": [{
                "id":"instance-1", "etag":"\"v1\"", "status":"confirmed",
                "summary":"[demo] Verify", "description":"Run trusted checks",
                "start":{"dateTime":"2027-01-15T08:00:00Z"},
                "organizer":{"email":"tasks@example.com","self":true},
                "creator":{"email":"owner@example.com"}
            }]
        })
        .to_string(),
    )
    .unwrap();
    let invoke = |command: &str, extra: &[&std::ffi::OsStr]| {
        Command::new(env!("CARGO_BIN_EXE_autocal"))
            .args(["m1", command])
            .arg(&config_file)
            .args(extra)
            .output()
            .unwrap()
    };
    assert!(invoke("check", &[]).status.success());
    let extra = [fixture.as_os_str(), std::ffi::OsStr::new("1800000000000")];
    let first = invoke("simulate", &extra);
    assert!(
        first.status.success(),
        "{}",
        String::from_utf8_lossy(&first.stderr)
    );
    let first: Value = serde_json::from_slice(&first.stdout).unwrap();
    assert_eq!(first["events"][0]["phase"], "CLAIMED");
    let second = invoke("simulate", &extra);
    assert!(second.status.success());
    let second: Value = serde_json::from_slice(&second.stdout).unwrap();
    assert_eq!(first["events"][0]["run_id"], second["events"][0]["run_id"]);
    assert!(!repository.join("MUST_NOT_EXECUTE").exists());
    let live = invoke(
        "scan-claim",
        &[
            std::ffi::OsStr::new("--calendar-access-approved"),
            std::ffi::OsStr::new("nonexistent-token"),
        ],
    );
    assert!(!live.status.success());
    assert!(String::from_utf8_lossy(&live.stderr).contains("separate_state"));
    let lock = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(root.path().join("state/supervisor.lock"))
        .unwrap();
    lock.try_lock().unwrap();
    assert!(!invoke("simulate", &extra).status.success());
    drop(lock);
    fs::set_permissions(&config_file, fs::Permissions::from_mode(0o644)).unwrap();
    assert!(!invoke("check", &[]).status.success());
}
