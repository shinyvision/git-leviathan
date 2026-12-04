use crate::services::git::RemoteTags;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use crate::services::{
    load_commit_diff, load_merged_commit_diff, load_merged_commit_file_diff, BranchMergeOutcome,
    CherryPickOutcome, CommitDiffResult, ConflictResolutionResult, DirtyDiffSignature,
    DirtySnapshot, GitError, GitService, MergedCommitDiffResult, ModifyDeleteConflict,
    ModifyDeleteConflictChoice, PushOutcome, RefsSnapshot, RemoteCheckoutOutcome, RepoSnapshot,
    ResetMode, RevertOutcome, StashApplyOutcome, WorkingTreeDiffResult, WorktreeInfo,
    COMMIT_LOAD_LIMIT,
};

use super::branch_ops::BranchOps;
use super::commit_ops::CommitOps;
use super::git_worktree_ops::GitWorktreeOps;
use super::read::RepoRead;
use super::remote_ops::{PushGatewayOutcome, RemoteOps};
use super::stash_ops::StashOps;
use super::tag_ops::TagOps;
use super::working_tree_ops::WorkingTreeOps;
use super::Repository;

pub type SharedRepositoryGateway = Arc<dyn Repository>;

#[derive(Debug, Clone)]
pub struct GitRepositoryGateway {
    repo_path: String,
    operation_lock: Arc<Mutex<()>>,
    /// Tag inventory for each remote's configured push destinations.
    tag_remotes: Arc<Mutex<HashMap<String, RemoteTags>>>,
}

impl GitRepositoryGateway {
    pub fn from_path(repo_path: impl Into<String>) -> SharedRepositoryGateway {
        Arc::new(Self {
            repo_path: repo_path.into(),
            operation_lock: Arc::new(Mutex::new(())),
            tag_remotes: Arc::new(Mutex::new(HashMap::new())),
        })
    }

    #[cfg(test)]
    pub(super) fn from_repo_path(repo_path: impl Into<String>) -> Self {
        Self {
            repo_path: repo_path.into(),
            operation_lock: Arc::new(Mutex::new(())),
            tag_remotes: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    pub(super) fn refresh_tag_remotes_cache(&self, service: &GitService) {
        let remotes = service.list_remotes();
        if let Ok(mut cache) = self.tag_remotes.lock() {
            cache.retain(|name, _| remotes.contains(name));
        }
        for remote in remotes {
            self.refresh_tag_remote_cache(service, &remote);
        }
    }

    pub(super) fn refresh_tag_remote_cache(&self, service: &GitService, remote_name: &str) {
        match service.list_remote_tags(remote_name) {
            Ok(tags) => {
                if let Ok(mut cache) = self.tag_remotes.lock() {
                    cache.insert(remote_name.to_owned(), tags);
                }
            }
            Err(e) => eprintln!("git_leviathan: ls-remote --tags {remote_name} failed: {e}"),
        }
    }

    fn set_tag_remote(&self, tag: &str, remote: &str, tip: Option<git2::Oid>) {
        if let Ok(mut cache) = self.tag_remotes.lock() {
            let tags = cache.entry(remote.to_owned()).or_default();
            if let Some(tip) = tip {
                tags.present.insert(tag.to_owned());
                tags.common_tips.insert(tag.to_owned(), tip);
            } else {
                tags.present.remove(tag);
                tags.common_tips.remove(tag);
            }
        }
    }

    fn tag_remotes_snapshot(&self, tag: &str, local_tip: Option<git2::Oid>) -> Vec<String> {
        let Ok(cache) = self.tag_remotes.lock() else {
            return Vec::new();
        };
        let mut names: Vec<_> = cache
            .iter()
            .filter(|(_, tags)| {
                if let Some(tip) = local_tip {
                    tags.common_tips.get(tag) == Some(&tip)
                } else {
                    tags.present.contains(tag)
                }
            })
            .map(|(name, _)| name.clone())
            .collect();
        names.sort();
        names
    }

    pub(super) fn with_service<T>(
        &self,
        f: impl FnOnce(&mut GitService) -> Result<T, GitError>,
    ) -> Result<T, GitError> {
        let _guard = self
            .operation_lock
            .lock()
            .map_err(|_| GitError::Other("repository operation lock poisoned".to_string()))?;
        self.with_service_unlocked(f)
    }

    /// Opens a `GitService` without acquiring the operation lock.
    ///
    /// Used by read-only callers (diff loading), which git2 serves safely
    /// concurrently, and by the network fetch, which is serialized by git's
    /// own locks and must never make local writes wait on a remote.
    pub(super) fn with_service_unlocked<T>(
        &self,
        f: impl FnOnce(&mut GitService) -> Result<T, GitError>,
    ) -> Result<T, GitError> {
        let mut service =
            GitService::open(&self.repo_path).map_err(|e| GitError::Other(e.to_string()))?;
        f(&mut service)
    }

    fn write_then_load_dirty(
        &self,
        write: impl FnOnce(&mut GitService) -> Result<(), GitError>,
    ) -> Result<Option<DirtySnapshot>, GitError> {
        self.with_service(write)?;
        self.with_service_unlocked(|service| Ok(service.load_dirty_snapshot()))
    }

    /// Fold a low-level `PushOutcome` into a `PushGatewayOutcome`, loading the
    /// post-push repository snapshot for the success arm. Runs inside an active
    /// `with_service` closure on the already-borrowed service.
    fn map_push_outcome(
        service: &mut GitService,
        outcome: PushOutcome,
    ) -> Result<PushGatewayOutcome, GitError> {
        Ok(match outcome {
            PushOutcome::Pushed => {
                PushGatewayOutcome::Pushed(Box::new(service.load_repo(COMMIT_LOAD_LIMIT)))
            }
            PushOutcome::NeedsUpstream {
                branch_name,
                remote_name,
            } => PushGatewayOutcome::NeedsUpstream {
                branch_name,
                remote_name,
            },
            PushOutcome::BehindRemote(target) => PushGatewayOutcome::BehindRemote(target),
        })
    }
}

impl RepoRead for GitRepositoryGateway {
    fn load_repo(&self, commit_limit: usize) -> Result<RepoSnapshot, GitError> {
        self.with_service(|service| Ok(service.load_repo(commit_limit)))
    }

    fn load_refs_snapshot(&self, commit_limit: usize) -> Result<RefsSnapshot, GitError> {
        self.with_service(|service| Ok(service.load_refs_snapshot(commit_limit)))
    }

    fn head_hash(&self) -> Result<Option<String>, GitError> {
        self.with_service(|service| Ok(service.head_hash()))
    }

    fn current_branch_name(&self) -> Result<Option<String>, GitError> {
        self.with_service(|service| Ok(service.current_branch_name()))
    }

    fn load_commit_diff(
        &self,
        commit_idx: usize,
        hash: &str,
    ) -> Result<CommitDiffResult, GitError> {
        load_commit_diff(&self.repo_path, commit_idx, hash)
            .map_err(|e| GitError::Other(e.to_string()))
    }

    fn load_merged_commit_diff(
        &self,
        hashes: Vec<String>,
    ) -> Result<MergedCommitDiffResult, GitError> {
        load_merged_commit_diff(&self.repo_path, &hashes)
            .map_err(|e| GitError::Other(e.to_string()))
    }

    fn load_working_tree_diff(
        &self,
        file_path: &str,
        is_staged: bool,
    ) -> Result<WorkingTreeDiffResult, GitError> {
        self.with_service_unlocked(|service| service.load_working_tree_diff(file_path, is_staged))
    }

    fn load_commit_file_diff(
        &self,
        commit_hash: &str,
        file_path: &str,
    ) -> Result<WorkingTreeDiffResult, GitError> {
        self.with_service_unlocked(|service| service.load_commit_file_diff(commit_hash, file_path))
    }

    fn load_merged_commit_file_diff(
        &self,
        hashes: &[String],
        file_path: &str,
    ) -> Result<WorkingTreeDiffResult, GitError> {
        load_merged_commit_file_diff(&self.repo_path, hashes, file_path)
    }

    fn load_conflict_resolution(
        &self,
        file_path: &str,
    ) -> Result<ConflictResolutionResult, GitError> {
        self.with_service_unlocked(|service| service.load_conflict_resolution(file_path))
    }

    fn load_media_diff_sources(
        &self,
        request: &crate::services::MediaDiffRequest,
    ) -> Result<crate::services::media::MediaDiffSources, GitError> {
        crate::services::load_media_diff_sources(&self.repo_path, request)
    }

    fn load_modify_delete_conflict(
        &self,
        file_path: &str,
    ) -> Result<Option<ModifyDeleteConflict>, GitError> {
        self.with_service_unlocked(|service| service.load_modify_delete_conflict(file_path))
    }

    fn compute_dirty_file_signature(&self, file_path: &str, is_staged: bool) -> DirtyDiffSignature {
        self.with_service_unlocked(|service| {
            Ok(service.compute_dirty_file_signature(file_path, is_staged))
        })
        .unwrap_or_default()
    }

    fn can_fast_forward_to(&self, target_branch: &str) -> bool {
        self.with_service_unlocked(|service| Ok(service.can_fast_forward_to(target_branch)))
            .unwrap_or(false)
    }
}

impl BranchOps for GitRepositoryGateway {
    fn checkout_branch(&self, branch_name: &str) -> Result<RepoSnapshot, GitError> {
        self.with_service(|service| {
            service.checkout_branch(branch_name)?;
            Ok(service.load_repo(COMMIT_LOAD_LIMIT))
        })
    }

    fn checkout_remote_branch(&self, branch_name: &str) -> Result<RemoteCheckoutOutcome, GitError> {
        self.with_service(|service| service.checkout_remote_branch(branch_name))
    }

    fn create_branch_from_remote(
        &self,
        new_name: &str,
        remote_ref: &str,
    ) -> Result<RepoSnapshot, GitError> {
        self.with_service(|service| {
            service.create_branch_from_remote_ref_and_checkout(new_name, remote_ref)?;
            Ok(service.load_repo(COMMIT_LOAD_LIMIT))
        })
    }

    fn reset_branch_to_remote(
        &self,
        branch_name: &str,
        remote_ref: &str,
    ) -> Result<RepoSnapshot, GitError> {
        self.with_service(|service| {
            service.reset_branch_to_remote_and_checkout(branch_name, remote_ref)?;
            Ok(service.load_repo(COMMIT_LOAD_LIMIT))
        })
    }

    fn delete_branch(
        &self,
        branch_name: &str,
        is_remote: bool,
        force: bool,
    ) -> Result<RepoSnapshot, GitError> {
        self.with_service(|service| {
            service.delete_branch(branch_name, is_remote, force)?;
            Ok(service.load_repo(COMMIT_LOAD_LIMIT))
        })
    }

    fn delete_branch_pair(&self, branch: &str, remote: &str) -> Result<RepoSnapshot, GitError> {
        self.with_service(|service| {
            service.delete_branch_pair(branch, remote)?;
            Ok(service.load_repo(COMMIT_LOAD_LIMIT))
        })
    }

    fn delete_branch_all(&self, branch_name: &str) -> Result<RepoSnapshot, GitError> {
        self.with_service(|service| {
            service.delete_branch_all(branch_name)?;
            Ok(service.load_repo(COMMIT_LOAD_LIMIT))
        })
    }

    fn rename_branch(
        &self,
        old_name: &str,
        new_name: &str,
        is_remote: bool,
    ) -> Result<RepoSnapshot, GitError> {
        self.with_service(|service| {
            service.rename_branch(old_name, new_name, is_remote)?;
            Ok(service.load_repo(COMMIT_LOAD_LIMIT))
        })
    }

    fn create_branch_at_commit(
        &self,
        branch_name: &str,
        commit_hash: &str,
    ) -> Result<RepoSnapshot, GitError> {
        self.with_service(|service| {
            service.create_branch_at_commit(branch_name, commit_hash)?;
            Ok(service.load_repo(COMMIT_LOAD_LIMIT))
        })
    }

    fn merge_branch_into(
        &self,
        source_branch: &str,
        target_branch: &str,
    ) -> Result<BranchMergeOutcome, GitError> {
        self.with_service(|service| service.merge_branch_into(source_branch, target_branch))
    }

    fn fast_forward_branch_to_branch(
        &self,
        source_branch: &str,
        target_branch: &str,
    ) -> Result<RepoSnapshot, GitError> {
        self.with_service(|service| {
            service.fast_forward_branch_to_branch(source_branch, target_branch)?;
            Ok(service.load_repo(COMMIT_LOAD_LIMIT))
        })
    }

    fn abort_merge(&self) -> Result<RepoSnapshot, GitError> {
        self.with_service(|service| {
            service.abort_merge()?;
            Ok(service.load_repo(COMMIT_LOAD_LIMIT))
        })
    }

    fn resume_sequencer(
        &self,
        operation: crate::core::WorkingTreeOperation,
        action: crate::services::git::SequencerAction,
    ) -> Result<RepoSnapshot, GitError> {
        self.with_service(|service| {
            service.resume_sequencer(operation, action)?;
            Ok(service.load_repo(COMMIT_LOAD_LIMIT))
        })
    }

    fn rebase_current_onto(
        &self,
        source_branch: &str,
        target_ref: &str,
    ) -> Result<RepoSnapshot, GitError> {
        self.with_service(|service| {
            service.rebase_current_onto(source_branch, target_ref)?;
            Ok(service.load_repo(COMMIT_LOAD_LIMIT))
        })
    }
}

impl WorkingTreeOps for GitRepositoryGateway {
    fn stage_file(&self, path: &str) -> Result<RepoSnapshot, GitError> {
        self.with_service(|service| {
            service.stage_file(path)?;
            Ok(service.load_repo(COMMIT_LOAD_LIMIT))
        })
    }

    fn stage_all_dirty_changes(&self) -> Result<RepoSnapshot, GitError> {
        self.with_service(|service| {
            service.stage_all_dirty_changes()?;
            Ok(service.load_repo(COMMIT_LOAD_LIMIT))
        })
    }

    fn unstage_file(&self, path: &str) -> Result<RepoSnapshot, GitError> {
        self.with_service(|service| {
            service.unstage_file(path)?;
            Ok(service.load_repo(COMMIT_LOAD_LIMIT))
        })
    }

    fn unstage_all_dirty_changes(&self) -> Result<RepoSnapshot, GitError> {
        self.with_service(|service| {
            service.unstage_all_dirty_changes()?;
            Ok(service.load_repo(COMMIT_LOAD_LIMIT))
        })
    }

    fn stage_file_and_load_dirty(&self, path: &str) -> Result<Option<DirtySnapshot>, GitError> {
        self.write_then_load_dirty(|service| service.stage_file(path))
    }

    fn stage_files_and_load_dirty(
        &self,
        paths: &[String],
    ) -> Result<Option<DirtySnapshot>, GitError> {
        self.write_then_load_dirty(|service| service.stage_files(paths))
    }

    fn stage_all_dirty_changes_and_load_dirty(&self) -> Result<Option<DirtySnapshot>, GitError> {
        self.write_then_load_dirty(|service| service.stage_all_dirty_changes())
    }

    fn unstage_file_and_load_dirty(&self, path: &str) -> Result<Option<DirtySnapshot>, GitError> {
        self.write_then_load_dirty(|service| service.unstage_file(path))
    }

    fn unstage_files_and_load_dirty(
        &self,
        paths: &[String],
    ) -> Result<Option<DirtySnapshot>, GitError> {
        self.write_then_load_dirty(|service| service.unstage_files(paths))
    }

    fn unstage_all_dirty_changes_and_load_dirty(&self) -> Result<Option<DirtySnapshot>, GitError> {
        self.write_then_load_dirty(|service| service.unstage_all_dirty_changes())
    }

    fn mark_conflict_resolved(&self, path: &str) -> Result<RepoSnapshot, GitError> {
        self.with_service(|service| {
            service.mark_conflict_resolved(path)?;
            Ok(service.load_repo(COMMIT_LOAD_LIMIT))
        })
    }

    fn mark_all_conflicts_resolved(&self) -> Result<RepoSnapshot, GitError> {
        self.with_service(|service| {
            service.mark_all_conflicts_resolved()?;
            Ok(service.load_repo(COMMIT_LOAD_LIMIT))
        })
    }

    fn resolve_modify_delete_conflict(
        &self,
        path: &str,
        choice: ModifyDeleteConflictChoice,
    ) -> Result<RepoSnapshot, GitError> {
        self.with_service(|service| {
            service.resolve_modify_delete_conflict(path, choice)?;
            Ok(service.load_repo(COMMIT_LOAD_LIMIT))
        })
    }

    fn discard_file(&self, path: &str) -> Result<RepoSnapshot, GitError> {
        self.with_service(|service| {
            service.discard_file(path)?;
            Ok(service.load_repo(COMMIT_LOAD_LIMIT))
        })
    }

    fn discard_files(&self, paths: &[String]) -> Result<RepoSnapshot, GitError> {
        self.with_service(|service| {
            service.discard_files(paths)?;
            Ok(service.load_repo(COMMIT_LOAD_LIMIT))
        })
    }

    fn discard_all_dirty_changes(&self) -> Result<RepoSnapshot, GitError> {
        self.with_service(|service| {
            service.discard_all_dirty_changes()?;
            Ok(service.load_repo(COMMIT_LOAD_LIMIT))
        })
    }

    fn commit_dirty_changes(
        &self,
        summary: &str,
        description: &str,
    ) -> Result<RepoSnapshot, GitError> {
        self.with_service(|service| {
            service.commit_dirty_changes(summary, description)?;
            Ok(service.load_repo(COMMIT_LOAD_LIMIT))
        })
    }

    fn save_conflict_resolution(
        &self,
        file_path: &str,
        content: &str,
        source_hash: [u8; 32],
    ) -> Result<RepoSnapshot, GitError> {
        self.with_service(|service| {
            service.save_conflict_resolution(file_path, content, source_hash)?;
            Ok(service.load_repo(COMMIT_LOAD_LIMIT))
        })
    }
}

impl GitWorktreeOps for GitRepositoryGateway {
    fn validate_worktree(&self, path: &std::path::Path) -> Result<(), GitError> {
        self.with_service_unlocked(|service| service.validate_worktree(path))
    }

    fn list_worktrees(&self) -> Result<Vec<WorktreeInfo>, GitError> {
        self.with_service(|service| service.list_worktrees())
    }

    fn add_worktree(
        &self,
        path: std::path::PathBuf,
        new_branch_name: Option<String>,
        ref_to_checkout: String,
    ) -> Result<RepoSnapshot, GitError> {
        self.with_service(|service| {
            service.add_worktree(&path, new_branch_name.as_deref(), &ref_to_checkout)?;
            Ok(service.load_repo(COMMIT_LOAD_LIMIT))
        })
    }

    fn remove_worktree(&self, path: std::path::PathBuf) -> Result<RepoSnapshot, GitError> {
        self.with_service(|service| {
            service.remove_worktree(&path)?;
            Ok(service.load_repo(COMMIT_LOAD_LIMIT))
        })
    }
}

impl CommitOps for GitRepositoryGateway {
    fn reset_current_branch_to_commit(
        &self,
        commit_hash: &str,
        mode: ResetMode,
        expected: Option<&crate::services::ResetSource>,
    ) -> Result<RepoSnapshot, GitError> {
        self.with_service(|service| {
            service.reset_current_branch_to_commit(commit_hash, mode, expected)?;
            Ok(service.load_repo(COMMIT_LOAD_LIMIT))
        })
    }

    fn squash_commits(&self, hashes: Vec<String>) -> Result<RepoSnapshot, GitError> {
        self.with_service(|service| {
            service.squash_commits(hashes)?;
            Ok(service.load_repo(COMMIT_LOAD_LIMIT))
        })
    }

    fn cherry_pick_commit(
        &self,
        commit_hash: String,
        immediate_commit: bool,
    ) -> Result<CherryPickOutcome, GitError> {
        self.with_service(|service| service.cherry_pick_commit(&commit_hash, immediate_commit))
    }

    fn revert_commit(
        &self,
        commit_hash: String,
        immediate_commit: bool,
    ) -> Result<RevertOutcome, GitError> {
        self.with_service(|service| service.revert_commit(&commit_hash, immediate_commit))
    }

    fn reword_commit(&self, hash: String, new_message: String) -> Result<RepoSnapshot, GitError> {
        self.with_service(|service| {
            service.reword_commit(&hash, &new_message)?;
            Ok(service.load_repo(COMMIT_LOAD_LIMIT))
        })
    }
}

impl RemoteOps for GitRepositoryGateway {
    fn fetch_remotes(&self) -> Result<(), GitError> {
        // The whole fetch pipeline (network fetch + `git ls-remote --tags`
        // cache refresh) runs outside the writer lock: `git fetch` is a
        // subprocess serialized by git's own ref locks and touches state
        // disjoint from local writes (`refs/remotes/*` vs `.git/index`).
        // Held under the lock in the past, an unreachable remote made every
        // local operation wait out FETCH_TIMEOUT.
        self.with_service_unlocked(|service| {
            service.fetch_all_refs()?;
            self.refresh_tag_remotes_cache(service);
            Ok(())
        })
    }

    fn fetch_remote(&self, remote_name: &str) -> Result<(), GitError> {
        // No writer lock, same as `fetch_remotes`. The tag cache is refreshed
        // for only the requested remote after the fetch completes.
        self.with_service_unlocked(|service| {
            service.fetch_remote_refs(remote_name)?;
            self.refresh_tag_remote_cache(service, remote_name);
            Ok(())
        })
    }

    fn push_current_branch(&self) -> Result<PushGatewayOutcome, GitError> {
        self.with_service(|service| {
            let outcome = service.push_current_branch()?;
            Self::map_push_outcome(service, outcome)
        })
    }

    fn push_ref_to_remote(
        &self,
        remote_name: &str,
        ref_name: &str,
    ) -> Result<PushGatewayOutcome, GitError> {
        self.with_service(|service| {
            let outcome = service.push_ref_to_remote(remote_name, ref_name)?;
            Self::map_push_outcome(service, outcome)
        })
    }

    fn current_branch_push_remote(&self) -> Result<String, GitError> {
        self.with_service(|service| service.current_branch_push_remote())
    }

    fn push_and_set_upstream(
        &self,
        target: &crate::services::git::PushTarget,
    ) -> Result<PushGatewayOutcome, GitError> {
        self.with_service(|service| {
            let outcome = service.push_and_set_upstream(target)?;
            Self::map_push_outcome(service, outcome)
        })
    }

    fn force_push_current_branch(
        &self,
        target: &crate::services::git::PushTarget,
    ) -> Result<PushGatewayOutcome, GitError> {
        self.with_service(|service| {
            let outcome = service.force_push_current_branch(target)?;
            Self::map_push_outcome(service, outcome)
        })
    }

    fn pull_current_branch(
        &self,
        target: Option<&crate::services::git::PushTarget>,
    ) -> Result<RepoSnapshot, GitError> {
        self.with_service(|service| {
            service.pull_current_branch(target)?;
            Ok(service.load_repo(COMMIT_LOAD_LIMIT))
        })
    }

    fn add_remote(
        &self,
        name: &str,
        pull_url: &str,
        push_url: &str,
    ) -> Result<RepoSnapshot, GitError> {
        self.with_service(|service| {
            service.add_remote(name, pull_url, push_url)?;
            Ok(service.load_repo(COMMIT_LOAD_LIMIT))
        })
    }
}

impl StashOps for GitRepositoryGateway {
    fn create_stash(&self, message: Option<&str>) -> Result<RepoSnapshot, GitError> {
        self.with_service(|service| {
            service.create_stash(message)?;
            Ok(service.load_repo(COMMIT_LOAD_LIMIT))
        })
    }

    fn apply_stash(&self, key: &str) -> Result<StashApplyOutcome, GitError> {
        self.with_service(|service| service.apply_stash(key))
    }

    fn pop_stash(&self, key: &str) -> Result<StashApplyOutcome, GitError> {
        self.with_service(|service| service.pop_stash(key))
    }

    fn drop_stash(&self, key: &str) -> Result<RepoSnapshot, GitError> {
        self.with_service(|service| {
            service.drop_stash(key)?;
            Ok(service.load_repo(COMMIT_LOAD_LIMIT))
        })
    }
}

impl TagOps for GitRepositoryGateway {
    fn create_tag(&self, tag_name: &str, target_hash: &str) -> Result<RepoSnapshot, GitError> {
        self.with_service(|service| {
            service.create_tag(tag_name, target_hash)?;
            Ok(service.load_repo(COMMIT_LOAD_LIMIT))
        })
    }

    fn delete_tag(&self, tag_name: &str, remotes: &[String]) -> Result<RepoSnapshot, GitError> {
        self.with_service(|service| {
            service.delete_tag(tag_name, remotes)?;
            for remote in remotes {
                self.set_tag_remote(tag_name, remote, None);
            }
            Ok(service.load_repo(COMMIT_LOAD_LIMIT))
        })
    }

    fn push_tag(&self, remote_name: &str, tag_name: &str) -> Result<RepoSnapshot, GitError> {
        let this = self.clone();
        let remote = remote_name.to_string();
        let tag = tag_name.to_string();
        self.with_service(move |service| {
            let pushed = service.push_tag(&remote, &tag)?;
            this.set_tag_remote(&tag, &remote, Some(pushed));
            Ok(service.load_repo(COMMIT_LOAD_LIMIT))
        })
    }

    fn tag_remotes_for(&self, tag_name: &str) -> Vec<String> {
        self.tag_remotes_snapshot(tag_name, None)
    }

    fn fully_pushed_tag_remotes(&self, tag_name: &str) -> Vec<String> {
        self.with_service_unlocked(|service| {
            let tip = service.tag_object_id(tag_name)?;
            Ok(self.tag_remotes_snapshot(tag_name, Some(tip)))
        })
        .unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::super::{BranchOps, RemoteOps, RepoRead};
    use super::GitRepositoryGateway;
    use crate::services::{
        test_support::{
            add_remote, create_branch, init_bare_test_repo, init_test_repo, push_refspec,
        },
        GitService,
    };
    use git2::{BranchType, Repository as Git2Repository};
    use std::{
        sync::{
            atomic::{AtomicBool, Ordering},
            Arc,
        },
        thread,
        time::Duration,
    };

    fn has_remote_branch(repo: &Git2Repository, branch_name: &str) -> bool {
        repo.find_branch(branch_name, BranchType::Remote).is_ok()
    }

    fn remove_remote_branch(repo: &Git2Repository, branch_name: &str) {
        let full_ref = format!("refs/remotes/{branch_name}");
        if let Ok(mut reference) = repo.find_reference(&full_ref) {
            reference
                .delete()
                .expect("failed to remove setup remote-tracking ref");
        }
    }

    #[test]
    fn cached_tags_compare_raw_objects_and_failed_delete_can_retry() {
        use super::super::TagOps;
        let (temp, repo) = init_test_repo("tag_objects");
        let (server_path, server) = init_bare_test_repo("tag_objects_server");
        add_remote(&repo, "origin", server_path.path_str());
        let target = repo.head().unwrap().peel(git2::ObjectType::Commit).unwrap();
        let author = git2::Signature::now("Test", "test@example.invalid").unwrap();
        repo.tag("release", &target, &author, "first", false)
            .unwrap();
        let gateway = GitRepositoryGateway::from_repo_path(temp.path_str());
        gateway.push_tag("origin", "release").unwrap();
        assert_eq!(gateway.fully_pushed_tag_remotes("release"), ["origin"]);
        repo.config()
            .unwrap()
            .set_bool("push.followTags", true)
            .unwrap();
        repo.tag("draft", &target, &author, "unpublished", false)
            .unwrap();
        repo.tag("release", &target, &author, "second", true)
            .unwrap();
        assert_eq!(gateway.tag_remotes_for("release"), ["origin"]);
        assert!(gateway.fully_pushed_tag_remotes("release").is_empty());
        assert!(gateway.push_tag("origin", "release").is_err());
        assert!(server.find_reference("refs/tags/draft").is_err());
        let lock = server.path().join("refs/tags/release.lock");
        std::fs::write(&lock, b"busy").unwrap();
        let remotes = gateway.tag_remotes_for("release");
        assert!(gateway.delete_tag("release", &remotes).is_err());
        assert!(repo.find_reference("refs/tags/release").is_ok());
        assert!(server.find_reference("refs/tags/release").is_ok());
        std::fs::remove_file(lock).unwrap();
        gateway.delete_tag("release", &remotes).unwrap();
        assert!(repo.find_reference("refs/tags/release").is_err());
        assert!(server.find_reference("refs/tags/release").is_err());
        assert!(gateway.tag_remotes_for("release").is_empty());
    }

    #[test]
    fn gateway_blocks_concurrent_operations_until_active_call_finishes() {
        let (temp_repo, _repo) = init_test_repo("serializes_ops");
        let gateway = GitRepositoryGateway::from_repo_path(temp_repo.path_str());
        let initial_branch = gateway
            .load_repo(10)
            .expect("initial load should succeed")
            .current_branch;

        let guard = gateway
            .operation_lock
            .lock()
            .expect("operation lock should be acquirable");

        let started = Arc::new(AtomicBool::new(false));
        let finished = Arc::new(AtomicBool::new(false));
        let worker_gateway = gateway.clone();
        let worker_started = started.clone();
        let worker_finished = finished.clone();

        let handle = thread::spawn(move || {
            worker_started.store(true, Ordering::SeqCst);
            let snapshot = worker_gateway
                .load_repo(10)
                .expect("load_repo should succeed once the lock is released");
            assert_eq!(snapshot.current_branch, initial_branch);
            worker_finished.store(true, Ordering::SeqCst);
        });

        thread::sleep(Duration::from_millis(50));

        assert!(started.load(Ordering::SeqCst));
        assert!(
            !finished.load(Ordering::SeqCst),
            "concurrent readers should wait until the active repository call completes"
        );

        drop(guard);
        handle.join().expect("worker thread should finish");
        assert!(finished.load(Ordering::SeqCst));
    }

    #[test]
    fn gateway_checkout_returns_post_checkout_snapshot() {
        let (temp_repo, repo) = init_test_repo("checkout_snapshot");
        let head_commit = repo
            .head()
            .expect("repo should have head")
            .peel_to_commit()
            .expect("head should point to a commit");
        repo.branch("feature", &head_commit, false)
            .expect("failed to create branch");

        let gateway = GitRepositoryGateway::from_repo_path(temp_repo.path_str());
        let snapshot = gateway
            .checkout_branch("feature")
            .expect("checkout should succeed");

        assert_eq!(snapshot.current_branch.as_deref(), Some("feature"));
        let service = GitService::open(temp_repo.path_str()).expect("failed to reopen service");
        assert_eq!(
            service.load_repo(10).current_branch.as_deref(),
            Some("feature")
        );
    }

    #[test]
    fn gateway_fetch_does_not_take_the_operation_lock() {
        let (temp_repo, repo) = init_test_repo("fetch_unlocked");
        let (origin_temp, _origin_repo) = init_bare_test_repo("fetch_unlocked_origin");
        add_remote(
            &repo,
            "origin",
            &format!("file://{}", origin_temp.path_str()),
        );

        let gateway = GitRepositoryGateway::from_repo_path(temp_repo.path_str());
        let guard = gateway
            .operation_lock
            .lock()
            .expect("operation lock should be acquirable");

        let finished = Arc::new(AtomicBool::new(false));
        let worker_gateway = gateway.clone();
        let worker_finished = finished.clone();
        let handle = thread::spawn(move || {
            worker_gateway
                .fetch_remotes()
                .expect("fetch should succeed without the operation lock");
            worker_finished.store(true, Ordering::SeqCst);
        });

        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while !finished.load(Ordering::SeqCst) && std::time::Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
        assert!(
            finished.load(Ordering::SeqCst),
            "fetch must complete while another operation holds the write lock"
        );

        drop(guard);
        handle.join().expect("worker thread should finish");
    }

    #[test]
    fn gateway_fetch_remote_fetches_only_requested_remote() {
        let (temp_repo, repo) = init_test_repo("gateway_fetch_one_remote");
        let (origin_temp, _origin_repo) = init_bare_test_repo("gateway_fetch_one_origin");
        let (backup_temp, _backup_repo) = init_bare_test_repo("gateway_fetch_one_backup");

        add_remote(
            &repo,
            "origin",
            &format!("file://{}", origin_temp.path_str()),
        );
        add_remote(
            &repo,
            "backup",
            &format!("file://{}", backup_temp.path_str()),
        );

        create_branch(&repo, "origin-only");
        push_refspec(
            &repo,
            "origin",
            "refs/heads/origin-only:refs/heads/origin-only",
        );
        create_branch(&repo, "backup-only");
        push_refspec(
            &repo,
            "backup",
            "refs/heads/backup-only:refs/heads/backup-only",
        );
        remove_remote_branch(&repo, "origin/origin-only");
        remove_remote_branch(&repo, "backup/backup-only");

        let gateway = GitRepositoryGateway::from_repo_path(temp_repo.path_str());
        gateway
            .fetch_remote("backup")
            .expect("gateway should fetch selected remote");

        let repo = Git2Repository::open(temp_repo.path_str()).expect("failed to reopen repo");
        assert!(!has_remote_branch(&repo, "origin/origin-only"));
        assert!(has_remote_branch(&repo, "backup/backup-only"));
    }

    /// Compile-time check: a function that takes `&impl BranchOps` must not be
    /// able to call non-BranchOps methods. This is the ISP payoff — the
    /// branch-ops dialogs depend on this trait only.
    fn branch_ops_compile_check<G: BranchOps>(g: &G) {
        let _ = g.abort_merge();
        // The following would fail to compile:
        //   let _ = g.create_stash(); // <- StashOps, not in scope
    }

    #[test]
    fn branch_ops_trait_surface_stays_narrow() {
        let (temp_repo, _repo) = init_test_repo("branch_ops_trait_surface");
        let gateway = GitRepositoryGateway::from_repo_path(temp_repo.path_str());
        branch_ops_compile_check(&gateway);
    }

    #[test]
    fn gateway_list_worktrees_returns_primary() {
        use crate::services::gateway::git_worktree_ops::GitWorktreeOps;
        use crate::services::test_support::init_test_repo;
        let (temp, _repo) = init_test_repo("gateway_list_worktrees");
        let gw = GitRepositoryGateway::from_repo_path(temp.path_str());
        let worktrees = gw.list_worktrees().expect("gateway list");
        assert_eq!(worktrees.len(), 1);
        assert!(worktrees[0].is_primary);
    }
}
