#[cfg(unix)]
#[test]
fn independent_clients_cannot_overlap_or_unlock_after_owner_crash() {
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_autocal"))
        .args(["m0", "gate"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "gate probe failed:\n{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}
