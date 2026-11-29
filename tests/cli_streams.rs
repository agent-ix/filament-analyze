use ix_trace_rs::trace;
use std::process::Command;

#[trace("TC-008", "FR-005-AC-8")]
#[test]
fn version_flag_prints_the_application_version() {
    let output = Command::new(env!("CARGO_BIN_EXE_filament-analyze"))
        .arg("--version")
        .output()
        .expect("run filament-analyze");

    assert_eq!(output.status.code(), Some(0));
    assert_eq!(
        output.stdout,
        format!("filament-analyze {}\n", env!("CARGO_PKG_VERSION")).into_bytes()
    );
    assert!(output.stderr.is_empty());
}

#[trace("TC-008", "FR-005-AC-1")]
#[test]
fn invalid_argv_preserves_exit_and_diagnostic_streams() {
    let output = Command::new(env!("CARGO_BIN_EXE_filament-analyze"))
        .arg("publish-report")
        .arg("--input")
        .output()
        .expect("run filament-analyze");

    assert_eq!(output.status.code(), Some(2));
    assert!(output.stdout.is_empty());
    assert_eq!(
        output.stderr,
        b"filament-analyze: usage: filament-analyze publish-report --input REPORT.json --output NEW_REPORT.json\n       filament-analyze --version\n"
    );
}
