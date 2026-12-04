//! Stage related repository configuration edits under Git's local config lock.
use crate::services::GitError;

pub(super) struct LocalConfigEdit {
    lock: tempfile::NamedTempFile,
    config: std::path::PathBuf,
}

impl LocalConfigEdit {
    pub fn begin(repo: &git2::Repository) -> Result<Self, GitError> {
        let config = super::hooks::common_dir(repo)
            .join("config")
            .canonicalize()
            .map_err(|e| GitError::Other(format!("locate repository config: {e}")))?;
        let mut name = config
            .file_name()
            .ok_or_else(|| GitError::Other("missing config filename".into()))?
            .to_owned();
        name.push(".lock");
        let lock = tempfile::Builder::new()
            .prefix(&name)
            .rand_bytes(0)
            .tempfile_in(config.parent().expect("config has a filename"))
            .map_err(|e| GitError::Other(format!("lock repository configuration: {e}")))?;
        std::fs::copy(&config, lock.path())
            .map_err(|e| GitError::Other(format!("copy repository configuration: {e}")))?;
        Ok(Self { lock, config })
    }

    pub fn change_branch_section(
        &self,
        repo: &git2::Repository,
        old: &str,
        new: Option<&str>,
    ) -> Result<(), GitError> {
        let run = |args: &[&str]| {
            let mut command = std::process::Command::new("git");
            command
                .current_dir(super::helpers::command_dir(repo)?)
                .args(["config", "--no-includes", "--file"])
                .arg(self.path())
                .args(args);
            super::process::capture_program(command, "prepare branch configuration", None)
        };
        let keys = run(&["--name-only", "--null", "--list"])?;
        if !keys.status.success() {
            return Err(GitError::Other(super::helpers::process_output_detail(
                &keys,
            )));
        }
        let section = format!("branch.{old}");
        if !keys.stdout.split(|b| *b == 0).any(|key| {
            key.iter()
                .rposition(|b| *b == b'.')
                .is_some_and(|dot| &key[..dot] == section.as_bytes())
        }) {
            return Ok(());
        }
        let output = match new {
            Some(name) => run(&["--rename-section", &section, &format!("branch.{name}")])?,
            None => run(&["--remove-section", &section])?,
        };
        if !output.status.success() {
            return Err(GitError::Other(super::helpers::process_output_detail(
                &output,
            )));
        }
        Ok(())
    }

    pub fn path(&self) -> &std::path::Path {
        self.lock.path()
    }

    pub fn publish(self) -> Result<(), GitError> {
        self.lock.persist(self.config).map(|_| ()).map_err(|e| {
            GitError::Other(format!("could not publish repository configuration: {e}"))
        })
    }
}
