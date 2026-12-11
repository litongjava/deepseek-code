//! `dcl applet` runs one bundled coreutil/findutils utility without a session.

use std::io::Write;
use std::process::{Command, Output, Stdio};

fn run_with_stdin(args: &[&str], stdin: &[u8]) -> Output {
    let mut child = Command::new(env!("CARGO_BIN_EXE_dcl"))
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(stdin).unwrap();
    child.wait_with_output().unwrap()
}

#[test]
fn applet_runs_a_bundled_utility_with_real_stdio() {
    let output = run_with_stdin(&["applet", "head", "-n", "1"], b"first line\nsecond line\n");
    assert!(
        output.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&output.stdout), "first line\n");
}

#[test]
fn applet_is_listed_in_help() {
    let help = Command::new(env!("CARGO_BIN_EXE_dcl"))
        .arg("--help")
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(help.status.success());
    assert!(
        String::from_utf8_lossy(&help.stdout).contains("applet"),
        "{}",
        String::from_utf8_lossy(&help.stdout)
    );
}

#[test]
fn applet_also_runs_after_global_options() {
    let data = tempfile::tempdir().unwrap();
    let output = run_with_stdin(
        &[
            "--data-dir",
            data.path().to_str().unwrap(),
            "applet",
            "head",
            "-n",
            "1",
        ],
        b"first line\nsecond line\n",
    );
    assert!(
        output.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&output.stdout), "first line\n");
}

#[test]
fn applet_rejects_an_unknown_utility() {
    let output = run_with_stdin(&["applet", "not-a-real-utility"], b"");
    assert_eq!(output.status.code(), Some(127));
    assert!(String::from_utf8_lossy(&output.stderr).contains("unknown bundled utility"));
}

fn assert_missing_file(output: Output, code: i32, utilities: &[&str]) {
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert_eq!(output.status.code(), Some(code), "{stderr}");
    assert!(output.stdout.is_empty());
    let lines: Vec<_> = stderr.lines().collect();
    assert_eq!(lines.len(), utilities.len(), "{stderr}");
    for (line, name) in lines.iter().zip(utilities) {
        assert!(line.starts_with(&format!("{name}: ")), "{stderr}");
        assert!(line.contains("nonexistent"), "{stderr}");
    }
}

#[test]
fn brush_builtins_name_each_failing_utility() {
    let dir = tempfile::tempdir().unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_dcl"))
        .current_dir(dir.path())
        .args([
            "brush",
            "-c",
            "builtin ls nonexistent; builtin cat nonexistent",
        ])
        .output()
        .unwrap();
    assert_missing_file(output, 1, &["ls", "cat"]);
}

#[test]
fn applet_errors_name_the_invoked_utility() {
    let dir = tempfile::tempdir().unwrap();
    for (name, code) in [("ls", 2), ("cat", 1), ("dir", 2)] {
        let output = Command::new(env!("CARGO_BIN_EXE_dcl"))
            .current_dir(dir.path())
            .args(["applet", name, "nonexistent"])
            .output()
            .unwrap();
        assert_missing_file(output, code, &[name]);
    }
}

#[test]
fn ls_warnings_that_read_process_argv0_also_name_ls() {
    let dir = tempfile::tempdir().unwrap();
    for args in [["brush", "-c", "builtin ls ."], ["applet", "ls", "."]] {
        let output = Command::new(env!("CARGO_BIN_EXE_dcl"))
            .current_dir(dir.path())
            .env("QUOTING_STYLE", "not-a-quoting-style")
            .args(args)
            .output()
            .unwrap();
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert!(output.status.success(), "{stderr}");
        assert!(
            stderr.starts_with("ls: ") && stderr.contains("QUOTING_STYLE"),
            "{stderr}"
        );
    }
}
