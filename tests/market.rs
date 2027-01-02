use std::process::Command;

/// Runs the built `dws` binary, whose start-up runs the manual listing self-check. The binary exits non-zero
/// when that check fails, so this catches a failing check. The unit tests in `src/market.rs` check each result.
#[test]
fn dws_binary_starts_after_the_manual_listing_self_check_passes() {
    let output = Command::new(env!("CARGO_BIN_EXE_dws"))
        .output()
        .expect("the dws binary starts");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "dws exited with {}: {stderr}", output.status);
}
