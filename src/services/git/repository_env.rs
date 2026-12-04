//! Environment variables that pin Git to one repository.
//!
//! A launcher, a hook, or a Git alias run with `--git-dir` can export these
//! into Leviathan's environment. Every process Leviathan starts is meant for
//! the repository or folder the user picked, but with `GIT_DIR` inherited,
//! `git` run inside one repository reads and writes another. Anything that
//! starts a process which may run Git for a chosen folder drops them.

use std::process::Command;

/// Variables that choose which repository, worktree, index or object store
/// Git uses, whatever folder it runs in.
pub(crate) const LOCATION_VARS: [&str; 13] = [
    "GIT_DIR",
    "GIT_COMMON_DIR",
    "GIT_WORK_TREE",
    "GIT_IMPLICIT_WORK_TREE",
    "GIT_INDEX_FILE",
    "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_QUARANTINE_PATH",
    "GIT_SHALLOW_FILE",
    "GIT_GRAFT_FILE",
    "GIT_NAMESPACE",
    "GIT_PREFIX",
    "GIT_CONFIG",
];

/// Stop `command` inheriting [`LOCATION_VARS`] from Leviathan's own
/// environment. A value the caller set on `command` itself, such as a private
/// preview index, is kept.
pub(crate) fn clear_inherited_location(command: &mut Command) {
    for key in LOCATION_VARS {
        if !command.get_envs().any(|(name, _)| name == key) {
            command.env_remove(key);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsStr;

    #[test]
    fn drops_inherited_location_and_keeps_values_set_on_the_command() {
        let mut command = Command::new("git");
        command.env("GIT_INDEX_FILE", "/tmp/preview-index");

        clear_inherited_location(&mut command);

        let envs: Vec<_> = command.get_envs().collect();
        for key in LOCATION_VARS {
            let expected = (key == "GIT_INDEX_FILE").then(|| OsStr::new("/tmp/preview-index"));
            let actual = envs
                .iter()
                .find(|(name, _)| *name == key)
                .map(|(_, value)| *value);
            assert_eq!(actual, Some(expected), "{key}");
        }
    }
}
