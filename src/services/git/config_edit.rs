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
            .map_err(|e| GitError::Other(format!("lock upstream configuration: {e}")))?;
        std::fs::copy(&config, lock.path())
            .map_err(|e| GitError::Other(format!("copy upstream configuration: {e}")))?;
        Ok(Self { lock, config })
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
