use crate::services::{GitError, RepoSnapshot};

use super::read::RepoRead;

/// Tag create/delete/push and the tag→remotes cache lookup.
pub trait TagOps: RepoRead {
    fn create_tag(&self, tag_name: &str, target_hash: &str) -> Result<RepoSnapshot, GitError>;
    fn delete_tag(&self, tag_name: &str, remotes: &[String]) -> Result<RepoSnapshot, GitError>;
    fn push_tag(&self, remote_name: &str, tag_name: &str) -> Result<RepoSnapshot, GitError>;
    /// Remotes whose destinations all hold the current local tag object.
    fn fully_pushed_tag_remotes(&self, tag_name: &str) -> Vec<String>;
    /// Remotes where at least one push destination holds the tag.
    fn tag_remotes_for(&self, tag_name: &str) -> Vec<String>;
}
