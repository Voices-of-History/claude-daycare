//! The runner's own command, written the way the owner should type it in a
//! hint ("run `… update`").
//!
//! The installer puts the program in `~/.local/bin` and does not change PATH,
//! so a bare `daycare-runner` in a hint often fails with "command not found".
//! A hint names the bare command only when that name on PATH really is this
//! program; otherwise it names this program's own path.

use crate::paths::shell_quote;
use std::ffi::OsStr;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};

/// The program's installed name.
pub const NAME: &str = "daycare-runner";

/// How to type this runner in a hint: `daycare-runner` when that name on PATH
/// resolves to the running program; otherwise the running program's path,
/// with the home folder written as `~`; `daycare-runner` if the path cannot
/// be read or no longer names a program.
pub fn runner() -> String {
    let exe = std::env::current_exe().ok();
    let path = std::env::var_os("PATH");
    let home = std::env::var_os("HOME").map(PathBuf::from);
    runner_for(exe.as_deref(), path.as_deref(), home.as_deref())
}

/// The running program's path, when it is one a person or a script can run:
/// absolute, and still there. On Linux, a binary replaced while it runs (an
/// update) reads back as `… (deleted)`, which is not a path to anything.
pub fn running_program() -> Option<PathBuf> {
    std::env::current_exe()
        .ok()
        .filter(|exe| runnable_path(exe))
}

fn runnable_path(exe: &Path) -> bool {
    exe.is_absolute() && !exe.to_string_lossy().ends_with(" (deleted)") && exe.is_file()
}

/// [`runner`] with its inputs passed in, so each case can be tested.
pub fn runner_for(exe: Option<&Path>, path: Option<&OsStr>, home: Option<&Path>) -> String {
    let Some(exe) = exe.filter(|exe| runnable_path(exe)) else {
        return NAME.to_string();
    };
    if name_on_path_is(exe, path) {
        return NAME.to_string();
    }
    display_path(exe, home)
}

/// Whether the shell, given this PATH, would run `exe` for the bare name.
/// Only the first executable match counts, as in the shell.
fn name_on_path_is(exe: &Path, path: Option<&OsStr>) -> bool {
    let Some(path) = path else {
        return false;
    };
    let found = std::env::split_paths(path)
        .filter(|dir| dir.is_absolute())
        .map(|dir| dir.join(NAME))
        .find(|candidate| {
            std::fs::metadata(candidate)
                .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
        });
    match (found, std::fs::metadata(exe)) {
        (Some(candidate), Ok(running)) => std::fs::metadata(candidate)
            .is_ok_and(|meta| meta.dev() == running.dev() && meta.ino() == running.ino()),
        _ => false,
    }
}

/// `exe` as a person can paste it: `~/…` under the home folder, and quoted
/// where the shell would otherwise split or expand it.
fn display_path(exe: &Path, home: Option<&Path>) -> String {
    let under_home = home
        .filter(|home| home.is_absolute() && home.parent().is_some())
        .and_then(|home| exe.strip_prefix(home).ok())
        .filter(|rest| !rest.as_os_str().is_empty());
    match under_home {
        Some(rest) => format!("~/{}", quoted(&rest.to_string_lossy())),
        None => quoted(&exe.to_string_lossy()),
    }
}

fn quoted(text: &str) -> String {
    let plain = text
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || "/._-+@%,:=".contains(c));
    if plain {
        text.to_string()
    } else {
        shell_quote(text)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsString;

    fn fixture() -> (PathBuf, PathBuf) {
        let root = crate::testdir::unique_dir("hints");
        let bin = root.join(".local/bin");
        std::fs::create_dir_all(&bin).unwrap();
        let exe = bin.join(NAME);
        crate::testdir::write_executable(&exe, "#!/bin/sh\nexit 0\n");
        (root, exe)
    }

    fn joined(dirs: &[&Path]) -> OsString {
        std::env::join_paths(dirs).unwrap()
    }

    #[test]
    fn the_bare_name_when_path_finds_this_program() {
        let (root, exe) = fixture();
        let bin = exe.parent().unwrap();
        let path = joined(&[Path::new("/nowhere"), bin]);
        assert_eq!(runner_for(Some(&exe), Some(&path), Some(&root)), NAME);
        std::fs::remove_dir_all(root).ok();
    }

    #[test]
    fn the_home_relative_path_when_path_does_not_find_it() {
        let (root, exe) = fixture();
        let path = joined(&[Path::new("/nowhere")]);
        assert_eq!(
            runner_for(Some(&exe), Some(&path), Some(&root)),
            "~/.local/bin/daycare-runner"
        );
        // No PATH at all, and a home folder it is not under.
        let elsewhere = root.join("elsewhere");
        assert_eq!(
            runner_for(Some(&exe), None, Some(&elsewhere)),
            exe.display().to_string()
        );
        std::fs::remove_dir_all(root).ok();
    }

    #[test]
    fn another_program_of_the_same_name_earlier_on_path_is_not_this_one() {
        let (root, exe) = fixture();
        let other = root.join("other");
        std::fs::create_dir_all(&other).unwrap();
        crate::testdir::write_executable(&other.join(NAME), "#!/bin/sh\nexit 0\n");
        let path = joined(&[&other, exe.parent().unwrap()]);
        assert_eq!(
            runner_for(Some(&exe), Some(&path), Some(&root)),
            "~/.local/bin/daycare-runner"
        );
        std::fs::remove_dir_all(root).ok();
    }

    #[test]
    fn the_bare_name_when_the_path_cannot_be_read() {
        assert_eq!(runner_for(None, None, None), NAME);
        let path = joined(&[Path::new("/nowhere")]);
        assert_eq!(
            runner_for(None, Some(&path), Some(Path::new("/home/x"))),
            NAME
        );
    }

    #[test]
    fn a_path_with_a_space_is_quoted_after_the_tilde() {
        let root = crate::testdir::unique_dir("hints-space");
        let exe = root.join("My Tools").join(NAME);
        std::fs::create_dir_all(exe.parent().unwrap()).unwrap();
        crate::testdir::write_executable(&exe, "#!/bin/sh\nexit 0\n");
        assert_eq!(
            runner_for(Some(&exe), None, Some(&root)),
            "~/'My Tools/daycare-runner'"
        );
        let quote = root.join("it's").join(NAME);
        std::fs::create_dir_all(quote.parent().unwrap()).unwrap();
        crate::testdir::write_executable(&quote, "#!/bin/sh\nexit 0\n");
        assert_eq!(
            runner_for(Some(&quote), None, None),
            shell_quote(&quote.to_string_lossy())
        );
        std::fs::remove_dir_all(root).ok();
    }

    /// A path that names nothing (Linux's `… (deleted)` after an update
    /// replaced the binary, or a file that is gone) is no use in a hint: the
    /// bare name is.
    #[test]
    fn the_bare_name_when_the_running_program_is_gone() {
        let (root, exe) = fixture();
        let deleted = PathBuf::from(format!("{} (deleted)", exe.display()));
        let gone = root.join("gone").join(NAME);
        for path in [None, Some(joined(&[Path::new("/nowhere")]))] {
            assert_eq!(
                runner_for(Some(&deleted), path.as_deref(), Some(&root)),
                NAME
            );
            assert_eq!(runner_for(Some(&gone), path.as_deref(), Some(&root)), NAME);
        }
        // A real file is still named by its path.
        assert_eq!(
            runner_for(Some(&exe), None, Some(&root)),
            "~/.local/bin/daycare-runner"
        );
        // Even if a file with the " (deleted)" name exists, it is not this
        // program.
        crate::testdir::write_executable(&deleted, "#!/bin/sh\nexit 0\n");
        assert_eq!(runner_for(Some(&deleted), None, Some(&root)), NAME);
        std::fs::remove_dir_all(root).ok();
    }
}
