#![cfg(unix)]
use serde_json::{Value, json};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::process::Command;

#[test]
fn package_is_staged_not_loaded_and_delivery_retry_cannot_reexecute_or_unlock() {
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
    let state = root.path().join("state");
    let config_file = root.path().join("config.json");
    let config = json!({
        "execution_mode":"trusted-account","calendar_id":"fixture@example.com","claimant":"fixture",
        "state_directory":state,"allowed_writers":["owner@example.com"],
        "oauth":{"client_file":root.path().join("unconfigured-client"),"token_file":root.path().join("unconfigured-token")},
        "service":{"listen":"127.0.0.1:12345","token":"synthetic-private-gateway-token-123456"},
        "projects":{"demo":{"directory":repository,"verification_version":"v1",
            "verification":[{"program":"/usr/bin/true","args":[],"directory":repository,"expected_exit":0,"artifacts":[]}],
            "executor":{"url":"http://127.0.0.1:12346","password":"synthetic-only","model":{"providerID":"fixture","id":"fixture"},
                "permissions":[{"action":"*","resource":"*","effect":"deny"}],
                "supervisor":{"executable":"/usr/bin/true","runtime_directory":root.path().join("runtime")}}
        }}
    });
    fs::write(&config_file, config.to_string()).unwrap();
    fs::set_permissions(&config_file, fs::Permissions::from_mode(0o600)).unwrap();
    let invoke = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_autocal"))
            .args(args)
            .arg("--config")
            .arg(&config_file)
            .output()
            .unwrap()
    };
    assert!(invoke(&["runs", "list"]).status.success());
    let package = root.path().join("package");
    let staged = invoke(&["install", package.to_str().unwrap()]);
    assert!(
        staged.status.success(),
        "{}",
        String::from_utf8_lossy(&staged.stderr)
    );
    let staged: Value = serde_json::from_slice(&staged.stdout).unwrap();
    assert_eq!(staged["installed_or_loaded"], false);
    let plist = fs::read_to_string(package.join("com.autocal.scheduler.plist")).unwrap();
    assert!(plist.contains("serve"));
    assert!(!plist.contains("synthetic-private-gateway-token"));
    assert!(
        Command::new(package.join("autocal"))
            .arg("--version")
            .output()
            .unwrap()
            .status
            .success()
    );
    assert!(
        !invoke(&["install", package.to_str().unwrap()])
            .status
            .success(),
        "must not overwrite an existing package"
    );
    let db = rusqlite::Connection::open(state.join("gate.sqlite")).unwrap();
    db.execute("INSERT INTO delivery_outbox(run_id,channel,part,phase,payload) VALUES('run','telegram',0,'UNKNOWN','{}')",[]).unwrap();
    assert!(
        !invoke(&[
            "outbox",
            "retry",
            "run",
            "--channel",
            "telegram",
            "--part",
            "0",
            "--operator",
            "fixture",
            "--reason",
            "checked"
        ])
        .status
        .success()
    );
    assert!(
        invoke(&[
            "outbox",
            "retry",
            "run",
            "--channel",
            "telegram",
            "--part",
            "0",
            "--operator",
            "fixture",
            "--reason",
            "checked",
            "--confirm-run",
            "run",
            "--accept-duplicate-risk",
            "run"
        ])
        .status
        .success()
    );
    assert_eq!(
        db.query_row("SELECT phase FROM delivery_outbox", [], |r| r
            .get::<_, String>(0))
            .unwrap(),
        "PENDING"
    );
    assert_eq!(
        db.query_row("SELECT count(*) FROM coordinator_runs", [], |r| r
            .get::<_, i64>(0))
            .unwrap(),
        0
    );
    db.execute(
        "INSERT INTO repository_leases(repository,owner,token) VALUES('fixture','unknown','token')",
        [],
    )
    .unwrap();
    assert!(
        !invoke(&[
            "runs",
            "resolve",
            "run",
            "--operator",
            "fixture",
            "--reason",
            "checked",
            "--evidence",
            "operator assertion",
            "--confirm-run",
            "run",
            "--confirm-stopped",
            "run"
        ])
        .status
        .success()
    );
    assert!(
        !invoke(&[
            "clock",
            "resolve",
            "--operator",
            "fixture",
            "--reason",
            "checked",
            "--evidence",
            "clock fixed",
            "--confirm-idle",
            "all-owned-executors-stopped",
            "--confirm-reanchor",
            "clock"
        ])
        .status
        .success()
    );
    assert_eq!(
        db.query_row("SELECT count(*) FROM repository_leases", [], |r| r
            .get::<_, i64>(0))
            .unwrap(),
        1
    );
}
