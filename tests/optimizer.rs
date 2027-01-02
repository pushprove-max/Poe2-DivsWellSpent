use std::process::Command;

/// Runs the built `dws` binary once, so the optimizer call in `main` runs through its real caller. The
/// example has no patch rules, so the search must refuse and say so. The unit tests in `src/optimizer.rs`
/// check each result.
/// Catches: `main` no longer reaching `optimizer::enumerate`, or its refusal going unreported.
#[test]
fn dws_binary_reaches_the_optimizer_and_reports_its_refusal() {
    let output = Command::new(env!("CARGO_BIN_EXE_dws"))
        .output()
        .expect("the dws binary starts");
    let stdout = String::from_utf8(output.stdout).expect("dws prints UTF-8");
    assert!(output.status.success(), "dws exited with {}: {stdout}", output.status);
    assert!(
        stdout
            .lines()
            .any(|line| line.starts_with("Optimizer: refused: cannot decide: ")),
        "{stdout}"
    );
}
