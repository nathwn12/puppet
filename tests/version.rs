#[test]
fn version_flag_reports_version_and_full_commit() {
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_puppet"))
        .arg("--version")
        .output()
        .expect("puppet.exe --version must run");
    assert!(out.status.success(), "exit status: {:?}", out.status);

    let stdout = String::from_utf8_lossy(&out.stdout);
    let line = stdout.trim_end();
    let head = format!("puppet {} (", env!("CARGO_PKG_VERSION"));
    let stamp = line
        .strip_prefix(&head)
        .and_then(|s| s.strip_suffix(')'))
        .unwrap_or_else(|| panic!("unexpected --version output: {line:?}"));

    let sha = stamp.strip_suffix("-dirty").unwrap_or(stamp);
    assert_eq!(sha.len(), 40, "expected a full commit sha, got {sha:?}");
    assert!(
        sha.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)),
        "expected a lowercase hex commit sha, got {sha:?}"
    );
}

#[test]
fn help_flags_print_usage_to_stdout_and_exit_zero() {
    for flag in ["--help", "-h"] {
        let out = std::process::Command::new(env!("CARGO_BIN_EXE_puppet"))
            .arg(flag)
            .output()
            .expect("puppet.exe --help must run");
        assert!(
            out.status.success(),
            "{flag}: exit status: {:?}",
            out.status
        );
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            stdout.contains("Usage: puppet"),
            "{flag}: expected usage on stdout, got {stdout:?}"
        );
        assert!(
            stdout.contains("--version"),
            "{flag}: usage should list --version, got {stdout:?}"
        );
    }
}

#[test]
fn unknown_args_exit_two_with_usage_on_stderr() {
    for flag in ["--bogus", "--doctor"] {
        let out = std::process::Command::new(env!("CARGO_BIN_EXE_puppet"))
            .arg(flag)
            .output()
            .expect("puppet.exe with unknown arg must run");
        assert_eq!(
            out.status.code(),
            Some(2),
            "{flag}: exit status: {:?}",
            out.status
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("Usage: puppet"),
            "{flag}: expected usage on stderr, got {stderr:?}"
        );
        assert!(
            out.stdout.is_empty(),
            "{flag}: stdout must be empty, got {:?}",
            String::from_utf8_lossy(&out.stdout)
        );
    }
}

#[test]
fn version_with_extra_args_exits_two_with_usage_on_stderr() {
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_puppet"))
        .args(["--version", "extra"])
        .output()
        .expect("puppet.exe --version extra must run");
    assert_eq!(out.status.code(), Some(2), "exit status: {:?}", out.status);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("Usage: puppet"),
        "expected usage on stderr, got {stderr:?}"
    );
    assert!(
        out.stdout.is_empty(),
        "stdout must be empty, got {:?}",
        String::from_utf8_lossy(&out.stdout)
    );
}
