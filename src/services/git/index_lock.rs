//! Hold Git's real index lock while native commands update a private index.
use super::{
    helpers::{command_dir, process_output_detail},
    process::capture_program,
};
use crate::services::GitError;
use std::path::{Path, PathBuf};

pub(super) struct LockedIndex {
    index: PathBuf,
    lock: tempfile::NamedTempFile,
}

impl LockedIndex {
    pub fn begin(repo: &git2::Repository) -> Result<Self, GitError> {
        let dir = command_dir(repo)?;
        let index = std::env::var_os("GIT_INDEX_FILE")
            .map(|p| Path::new(&dir).join(p))
            .unwrap_or_else(|| repo.path().join("index"));
        let mut filename = index
            .file_name()
            .ok_or_else(|| GitError::Other("invalid Git index path".into()))?
            .to_owned();
        filename.push(".lock");
        let lock = tempfile::Builder::new()
            .prefix(&filename)
            .rand_bytes(0)
            .tempfile_in(index.parent().expect("index has filename"))
            .map_err(|e| GitError::Other(format!("lock index: {e}")))?;
        match std::fs::copy(&index, lock.path()) {
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                let mut cmd = std::process::Command::new("git");
                let mut hooks = std::ffi::OsString::from("core.hooksPath=");
                hooks.push(lock.path());
                cmd.current_dir(&dir)
                    .env("GIT_INDEX_FILE", lock.path())
                    .arg("-c")
                    .arg(hooks)
                    .args(["read-tree", "--empty"]);
                let out = capture_program(cmd, "initialize empty index", None)?;
                if !out.status.success() {
                    return Err(GitError::Other(process_output_detail(&out)));
                }
            }
            Err(e) => return Err(GitError::Other(format!("copy index: {e}"))),
        }
        Ok(Self { index, lock })
    }

    pub fn path(&self) -> &Path {
        self.lock.path()
    }

    pub fn publish(self) -> Result<(), GitError> {
        self.lock
            .persist(&self.index)
            .map(|_| ())
            .map_err(|e| GitError::Other(format!("publish Git index: {e}")))
    }
}
