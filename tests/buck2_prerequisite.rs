//! The Buck2 prerequisite check, run through the real binary with closed stdin.
//!
//! Each run is bounded: a check that reached an interactive prompt would block
//! on its input, and the bound turns that into a failure instead of a hang.

use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

use tempfile::TempDir;

const BOUND: Duration = Duration::from_secs(60);
const PROMPT_TEXT: &str = "How would you like to install Buck2?";

/// Run `cargo buckal clean` (whose first step is the prerequisite check) with
/// `home` as `HOME`, so the buckal config is the one written there.
fn run_clean(home: &Path, cwd: &Path, path: Option<OsString>) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_cargo-buckal"));
    command
        .args(["buckal", "clean"])
        .current_dir(cwd)
        .env("HOME", home)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(path) = path {
        command.env("PATH", path);
    }
    let mut child = command.spawn().expect("spawn cargo-buckal");
    let started = Instant::now();
    while child.try_wait().expect("poll cargo-buckal").is_none() {
        if started.elapsed() > BOUND {
            let _ = child.kill();
            panic!("cargo-buckal did not exit within {BOUND:?}; it is waiting on input");
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    child
        .wait_with_output()
        .expect("collect cargo-buckal output")
}

fn write_config(home: &Path, buck2_binary: &Path) {
    let dir = home.join(".config").join("buckal");
    fs::create_dir_all(&dir).unwrap();
    // A TOML literal string keeps Windows backslashes as written.
    let body = format!("buck2_binary = '{}'\n", buck2_binary.display());
    fs::write(dir.join("config.toml"), body).unwrap();
}

/// The real compiler's directory, which holds no buck2: a `PATH` of just this
/// keeps the rustc prerequisite satisfied and leaves buck2 genuinely absent.
fn rustc_only_path() -> OsString {
    let sysroot = Command::new("rustc")
        .args(["--print", "sysroot"])
        .output()
        .expect("run rustc --print sysroot");
    assert!(sysroot.status.success());
    let bin = PathBuf::from(String::from_utf8(sysroot.stdout).unwrap().trim()).join("bin");
    let name = if cfg!(windows) { "buck2.exe" } else { "buck2" };
    assert!(!bin.join(name).exists(), "{} holds a buck2", bin.display());
    bin.into_os_string()
}

#[cfg(unix)]
fn failing_shim(dir: &Path, stderr: &str) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let shim = dir.join("buck2-shim");
    fs::write(&shim, format!("#!/bin/sh\necho '{stderr}' >&2\nexit 1\n")).unwrap();
    fs::set_permissions(&shim, fs::Permissions::from_mode(0o755)).unwrap();
    shim
}

#[cfg(windows)]
fn failing_shim(dir: &Path, stderr: &str) -> PathBuf {
    let shim = dir.join("buck2-shim.cmd");
    fs::write(
        &shim,
        format!("@echo off\r\necho {stderr} 1>&2\r\nexit /b 1\r\n"),
    )
    .unwrap();
    shim
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

#[test]
fn absent_buck2_without_a_terminal_exits_with_instructions() {
    let home = TempDir::new().unwrap();
    let work = TempDir::new().unwrap();

    let output = run_clean(home.path(), work.path(), Some(rustc_only_path()));

    let stderr = stderr(&output);
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(!output.status.success());
    assert!(stderr.contains("not a terminal"), "{stderr}");
    assert!(stderr.contains("cargo buckal setup"), "{stderr}");
    assert!(!stdout.contains(PROMPT_TEXT) && !stderr.contains(PROMPT_TEXT));
}

#[test]
fn failing_launcher_reports_its_diagnostic_instead_of_absence() {
    let home = TempDir::new().unwrap();
    let work = TempDir::new().unwrap();
    let diagnostic = "dotslash error: Access is denied. (os error 5)";
    write_config(home.path(), &failing_shim(home.path(), diagnostic));

    let output = run_clean(home.path(), work.path(), None);

    let stderr = stderr(&output);
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(!output.status.success());
    assert!(stderr.contains(diagnostic), "{stderr}");
    assert!(stderr.contains("--help"), "{stderr}");
    assert!(!stderr.contains("not installed"), "{stderr}");
    assert!(!stdout.contains("not installed or not found"), "{stdout}");
}

#[test]
fn missing_configured_executable_names_the_configuration() {
    let home = TempDir::new().unwrap();
    let work = TempDir::new().unwrap();
    let configured = home.path().join("no-such-dir").join("buck2");
    write_config(home.path(), &configured);

    let output = run_clean(home.path(), work.path(), None);

    let stderr = stderr(&output);
    assert!(!output.status.success());
    assert!(stderr.contains("config.toml"), "{stderr}");
    assert!(stderr.contains("buck2_binary"), "{stderr}");
    assert!(!stderr.contains(PROMPT_TEXT), "{stderr}");
}
