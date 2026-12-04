use ix_trace_rs::trace;
use std::process::Command;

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
        b"filament-analyze: usage: filament-analyze publish-report --input REPORT.json --output NEW_REPORT.json\n"
    );
}

#[trace("TC-007", "FR-005-AC-9")]
#[test]
fn version_flags_print_the_build_version_to_stdout() {
    let expected = format!("{}\n", env!("FILAMENT_BUILD_VERSION"));
    for flag in ["--version", "-V"] {
        let output = Command::new(env!("CARGO_BIN_EXE_filament-analyze"))
            .arg(flag)
            .output()
            .expect("run filament-analyze");

        assert_eq!(output.status.code(), Some(0), "{flag}");
        assert_eq!(output.stdout, expected.as_bytes(), "{flag}");
        assert!(output.stderr.is_empty(), "{flag}");
    }
}

#[trace("TC-007", "FR-005-AC-9")]
#[test]
fn version_flags_with_extra_arguments_are_usage_errors() {
    for args in [["--version", "extra"], ["-V", "--version"]] {
        let output = Command::new(env!("CARGO_BIN_EXE_filament-analyze"))
            .args(args)
            .output()
            .expect("run filament-analyze");

        assert_eq!(output.status.code(), Some(2), "{args:?}");
        assert!(output.stdout.is_empty(), "{args:?}");
        assert!(
            String::from_utf8_lossy(&output.stderr).contains("usage: filament-analyze"),
            "{args:?}"
        );
    }
}
