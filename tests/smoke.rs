use std::process::Command;

/// Runs the built `dws` binary once and checks its visible output.
/// Catches: `dws` failing to start, panicking on its startup checks, or printing a different sample selection.
#[test]
fn dws_binary_prints_sample_selection_and_exits_zero() {
    let output = Command::new(env!("CARGO_BIN_EXE_dws"))
        .output()
        .expect("the dws binary starts");
    let stdout = String::from_utf8(output.stdout).expect("dws prints UTF-8");
    assert!(output.status.success(), "dws exited with {}: {stdout}", output.status);
    let lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(
        lines.first().copied(),
        Some("Example selection (sample data, not your characters)"),
        "{stdout}"
    );
    assert!(lines.contains(&"Realm: Local"), "{stdout}");
}
