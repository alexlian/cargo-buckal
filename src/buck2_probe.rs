//! Deciding whether Buck2 is available before a command runs.
//!
//! The probe runs the configured executable with `--help`. Only a launch that
//! fails because no such executable exists counts as Buck2 being absent, and
//! only absence may lead to the installation prompt. Anything else — a nonzero
//! exit, a signal, a permission error — means an executable is there and its
//! launch failed. Installing another Buck2 repairs none of those, so they are
//! reported with the executable, the probe argument and the captured diagnostic.
//!
//! A launcher that resolves the real binary on first use (DotSlash, for one)
//! fails in every mode the same way: it starts and exits nonzero. A missing
//! cache permission, a cold cache with no network, a digest mismatch and an
//! uninstalled launcher are all a nonzero exit, never absence.

use std::io;
use std::path::{Path, PathBuf};
use std::process::Output;

use crate::utils::find_buck2_project_root;

/// The argument the availability probe passes to the configured executable.
pub const PROBE_ARG: &str = "--help";

/// Where Buck2 can be installed by hand, named in every refusal to prompt.
pub const INSTALL_DOCS: &str = "https://buck2.build/docs/getting_started/install/";

/// What probing the configured Buck2 executable established.
#[derive(Debug, PartialEq, Eq)]
pub enum Buck2Probe {
    /// The probe exited successfully.
    Available,
    /// No executable by the configured name could be found to launch.
    Missing,
}

/// The facts the prerequisite check acts on, gathered by the caller.
#[derive(Debug)]
pub struct Buck2Setup<'a> {
    /// The configured `buck2_binary`.
    pub binary: &'a str,
    /// The config file that set `buck2_binary`, when it is not the default.
    ///
    /// Installing Buck2 places a binary on `PATH`; it cannot repair an
    /// explicitly configured executable, so absence of one is never offered
    /// installation.
    pub explicit_config: Option<&'a Path>,
    /// The directory the command runs in, used to find the project root.
    pub project_dir: &'a Path,
    /// Whether stdin is a terminal a prompt can read from.
    pub interactive: bool,
}

/// Classify the outcome of running `binary --help`.
pub fn classify(binary: &str, result: io::Result<Output>) -> io::Result<Buck2Probe> {
    match result {
        Ok(output) if output.status.success() => Ok(Buck2Probe::Available),
        Ok(output) => Err(io::Error::other(format!(
            "`{binary} {PROBE_ARG}` failed ({}), so buck2 is present but could not run. \
             Installing buck2 would not fix this.\n{}",
            output.status,
            diagnostic(&output),
        ))),
        Err(error) if error.kind() == io::ErrorKind::NotFound => match locate_executable(binary) {
            None => Ok(Buck2Probe::Missing),
            // The file exists, so `NotFound` came from what it needs to start
            // (a script interpreter or a loader), not from the executable.
            Some(path) => Err(io::Error::new(
                error.kind(),
                format!(
                    "`{binary} {PROBE_ARG}` could not be launched although {} exists \
                     (a missing interpreter or loader reports as not found): {error}",
                    path.display(),
                ),
            )),
        },
        Err(error) => Err(io::Error::new(
            error.kind(),
            format!("`{binary} {PROBE_ARG}` could not be launched: {error}"),
        )),
    }
}

/// Decide whether a command may proceed, prompting only for proven absence in
/// an interactive terminal with nothing else to point at.
///
/// `probe` runs the configured executable with [`PROBE_ARG`]; `prompt` offers
/// installation and reports whether Buck2 is available afterwards. Neither is
/// called more than once, and `prompt` is never called on a path that refuses.
pub fn ensure(
    setup: &Buck2Setup<'_>,
    probe: impl FnOnce() -> io::Result<Output>,
    prompt: impl FnOnce() -> io::Result<bool>,
) -> io::Result<()> {
    match classify(setup.binary, probe())? {
        Buck2Probe::Available => Ok(()),
        Buck2Probe::Missing => {
            refuse_prompt(setup)?;
            if prompt()? {
                Ok(())
            } else {
                Err(io::Error::other(
                    "Buck2 is required but not installed. Please install Buck2 and try again.",
                ))
            }
        }
    }
}

/// The checks that stand between proven absence and the installation prompt.
///
/// Every entry to the prompt runs these, so a caller cannot reach it from a
/// non-terminal, for an explicit configuration, or over a vendored launcher.
pub fn refuse_prompt(setup: &Buck2Setup<'_>) -> io::Result<()> {
    let binary = setup.binary;
    if let Some(config) = setup.explicit_config {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!(
                "buck2_binary = {binary:?} in {} was not found. Fix that setting, or \
                 install buck2 at that location; installing buck2 on PATH would not \
                 change which executable is used.",
                config.display(),
            ),
        ));
    }
    if let Some(launcher) = vendored_launcher(setup.project_dir) {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!(
                "`{binary}` was not found on PATH, but this project provides a buck2 \
                 launcher at {}. Put its directory on PATH, or set buck2_binary in \
                 the buckal config to it. Installing a different buck2 would bypass \
                 the project's pinned version.",
                launcher.display(),
            ),
        ));
    }
    if !setup.interactive {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!(
                "`{binary}` was not found on PATH, and stdin is not a terminal, so \
                 there is nobody to ask before installing it. Install it with \
                 `cargo buckal setup`, or by hand: {INSTALL_DOCS}"
            ),
        ));
    }
    Ok(())
}

/// After an installation, decide whether the configured executable now runs.
///
/// `Ok(false)` means it is still absent (the installed copy is not on the
/// lookup path yet); a failed launch keeps its diagnostic as the error.
pub fn verify_after_install(binary: &str, probe: io::Result<Output>) -> io::Result<bool> {
    match classify(binary, probe)? {
        Buck2Probe::Available => Ok(true),
        Buck2Probe::Missing => Ok(false),
    }
}

/// A `buck2` launcher at the root of the project enclosing `dir`, if any.
///
/// Consulted only after absence is proven; it changes the message, it never
/// runs the launcher.
pub fn vendored_launcher(dir: &Path) -> Option<PathBuf> {
    let root = find_buck2_project_root(dir)?;
    ["buck2", "buck2.exe"]
        .into_iter()
        .map(|name| root.join(name))
        .find(|candidate| candidate.is_file())
}

/// The file the platform would launch for `binary`, searched on `PATH` for a
/// bare name, the way `std::process::Command` resolves it.
pub fn locate_executable(binary: &str) -> Option<PathBuf> {
    let path = Path::new(binary);
    if path.components().count() > 1 || path.is_absolute() {
        return launch_candidates(path).into_iter().find(|c| c.is_file());
    }
    let search = std::env::var_os("PATH")?;
    std::env::split_paths(&search)
        .flat_map(|dir| launch_candidates(&dir.join(binary)))
        .find(|candidate| candidate.is_file())
}

fn launch_candidates(path: &Path) -> Vec<PathBuf> {
    // Windows appends `.exe` to a name with no extension and launches nothing
    // else under that name.
    if cfg!(windows) && path.extension().is_none() {
        vec![path.with_extension("exe")]
    } else {
        vec![path.to_path_buf()]
    }
}

/// The probe's own words: stderr, else stdout, else a note that it said nothing.
fn diagnostic(output: &Output) -> String {
    for stream in [&output.stderr, &output.stdout] {
        let text = String::from_utf8_lossy(stream);
        let text = text.trim();
        if !text.is_empty() {
            return text.to_string();
        }
    }
    "(the probe printed nothing)".to_string()
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::fs;

    use tempfile::TempDir;

    use super::*;

    #[cfg(unix)]
    fn exit_status(code: i32) -> std::process::ExitStatus {
        use std::os::unix::process::ExitStatusExt;
        std::process::ExitStatus::from_raw(code << 8)
    }

    #[cfg(windows)]
    fn exit_status(code: i32) -> std::process::ExitStatus {
        use std::os::windows::process::ExitStatusExt;
        std::process::ExitStatus::from_raw(code as u32)
    }

    fn output(code: i32, stdout: &str, stderr: &str) -> io::Result<Output> {
        Ok(Output {
            status: exit_status(code),
            stdout: stdout.as_bytes().to_vec(),
            stderr: stderr.as_bytes().to_vec(),
        })
    }

    fn not_found() -> io::Result<Output> {
        Err(io::Error::new(io::ErrorKind::NotFound, "program not found"))
    }

    const ABSENT: &str = "buck2-probe-test-no-such-executable";

    /// A project directory with no `.buckconfig` above it.
    fn bare_dir() -> TempDir {
        let dir = TempDir::new().unwrap();
        assert!(find_buck2_project_root(dir.path()).is_none());
        dir
    }

    fn setup<'a>(dir: &'a Path, interactive: bool) -> Buck2Setup<'a> {
        Buck2Setup {
            binary: ABSENT,
            explicit_config: None,
            project_dir: dir,
            interactive,
        }
    }

    /// Run `ensure`, returning its result and how often the prompt ran.
    fn run(
        setup: &Buck2Setup<'_>,
        probe: io::Result<Output>,
        prompt_answer: bool,
    ) -> (io::Result<()>, u32) {
        let prompts = Cell::new(0);
        let result = ensure(
            setup,
            || probe,
            || {
                prompts.set(prompts.get() + 1);
                Ok(prompt_answer)
            },
        );
        (result, prompts.get())
    }

    #[test]
    fn successful_probe_continues_without_prompting() {
        let dir = bare_dir();
        let (result, prompts) = run(&setup(dir.path(), true), output(0, "usage", ""), true);
        assert!(result.is_ok());
        assert_eq!(prompts, 0);
    }

    #[test]
    fn nonzero_exit_reports_status_and_diagnostic_without_prompting() {
        let dir = bare_dir();
        let stderr = "dotslash error: failed to execute cached buck2\n\
                      caused by: Access is denied. (os error 5)";
        let (result, prompts) = run(&setup(dir.path(), true), output(1, "", stderr), true);
        let message = result.unwrap_err().to_string();
        assert_eq!(prompts, 0);
        assert!(
            message.contains("Access is denied. (os error 5)"),
            "{message}"
        );
        assert!(message.contains(&format!("`{ABSENT} --help`")), "{message}");
        assert!(message.contains("exit"), "{message}");
        assert!(!message.contains("not installed"), "{message}");
    }

    #[test]
    fn stdout_only_failure_keeps_its_diagnostic() {
        let message = classify(ABSENT, output(127, "env: dotslash: No such file", ""))
            .unwrap_err()
            .to_string();
        assert!(message.contains("env: dotslash: No such file"), "{message}");
    }

    #[test]
    fn silent_failure_says_so() {
        let message = classify(ABSENT, output(1, "", "")).unwrap_err().to_string();
        assert!(message.contains("printed nothing"), "{message}");
    }

    #[test]
    fn permission_denied_spawn_keeps_its_io_error() {
        let dir = bare_dir();
        let denied = Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "Access is denied.",
        ));
        let (result, prompts) = run(&setup(dir.path(), true), denied, true);
        let error = result.unwrap_err();
        assert_eq!(prompts, 0);
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
        assert!(error.to_string().contains("Access is denied."), "{error}");
        assert!(error.to_string().contains(ABSENT), "{error}");
    }

    #[test]
    fn not_found_for_an_existing_file_is_a_failed_launch() {
        let dir = TempDir::new().unwrap();
        let file = dir
            .path()
            .join(if cfg!(windows) { "buck2.exe" } else { "buck2" });
        fs::write(&file, "#!/nonexistent/interpreter\n").unwrap();
        let binary = dir.path().join("buck2");
        let error = classify(binary.to_str().unwrap(), not_found()).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::NotFound);
        assert!(
            error.to_string().contains("interpreter or loader"),
            "{error}"
        );
    }

    #[test]
    fn missing_executable_without_a_terminal_refuses_with_instructions() {
        let dir = bare_dir();
        let (result, prompts) = run(&setup(dir.path(), false), not_found(), true);
        let message = result.unwrap_err().to_string();
        assert_eq!(prompts, 0);
        assert!(message.contains("not a terminal"), "{message}");
        assert!(message.contains("cargo buckal setup"), "{message}");
        assert!(message.contains(INSTALL_DOCS), "{message}");
    }

    #[test]
    fn missing_executable_in_a_terminal_offers_installation() {
        let dir = bare_dir();
        let (result, prompts) = run(&setup(dir.path(), true), not_found(), true);
        assert!(result.is_ok());
        assert_eq!(prompts, 1);

        let (declined, prompts) = run(&setup(dir.path(), true), not_found(), false);
        assert!(declined.unwrap_err().to_string().contains("not installed"));
        assert_eq!(prompts, 1);
    }

    #[test]
    fn missing_explicit_configuration_names_it_and_never_prompts() {
        let dir = bare_dir();
        let config = dir.path().join("config.toml");
        let explicit = Buck2Setup {
            explicit_config: Some(&config),
            ..setup(dir.path(), true)
        };
        let (result, prompts) = run(&explicit, not_found(), true);
        let message = result.unwrap_err().to_string();
        assert_eq!(prompts, 0);
        assert!(message.contains(&config.display().to_string()), "{message}");
        assert!(message.contains(&format!("{ABSENT:?}")), "{message}");
    }

    #[test]
    fn vendored_launcher_is_named_instead_of_installing() {
        let project = TempDir::new().unwrap();
        fs::write(project.path().join(".buckconfig"), "").unwrap();
        let launcher = project.path().join("buck2");
        fs::write(&launcher, "#!/usr/bin/env dotslash\n").unwrap();
        let nested = project.path().join("src").join("pkg");
        fs::create_dir_all(&nested).unwrap();

        // Interactive: the launcher wins over the prompt.
        let (result, prompts) = run(&setup(&nested, true), not_found(), true);
        let message = result.unwrap_err().to_string();
        assert_eq!(prompts, 0);
        assert!(
            message.contains(&launcher.display().to_string()),
            "{message}"
        );

        // Without a terminal the launcher is still what the message names.
        let (result, prompts) = run(&setup(&nested, false), not_found(), true);
        let message = result.unwrap_err().to_string();
        assert_eq!(prompts, 0);
        assert!(
            message.contains(&launcher.display().to_string()),
            "{message}"
        );
        assert!(!message.contains("not a terminal"), "{message}");

        // Positive control: without the launcher the same absence prompts.
        fs::remove_file(&launcher).unwrap();
        let (result, prompts) = run(&setup(&nested, true), not_found(), true);
        assert!(result.is_ok());
        assert_eq!(prompts, 1);
    }

    #[test]
    fn post_install_verification_keeps_the_classification() {
        assert!(verify_after_install(ABSENT, output(0, "", "")).unwrap());
        assert!(!verify_after_install(ABSENT, not_found()).unwrap());
        let message = verify_after_install(ABSENT, output(1, "", "digest mismatch"))
            .unwrap_err()
            .to_string();
        assert!(message.contains("digest mismatch"), "{message}");
    }
}
