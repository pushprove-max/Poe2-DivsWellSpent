use std::process::Command;

/// Runs the built `dws` binary once, so the artwork check in `main` runs through its real caller.
/// Catches: the example helmet no longer resolving to its verified base artwork, which panics the binary.
#[test]
fn dws_binary_runs_the_artwork_check_and_exits_zero() {
    let output = Command::new(env!("CARGO_BIN_EXE_dws"))
        .output()
        .expect("the dws binary starts");
    assert!(
        output.status.success(),
        "dws exited with {}: {}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
}
