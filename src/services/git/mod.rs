mod autostash;
mod checkout;
mod checkout_backup;
mod cherry_pick;
mod config_edit;
mod conflict_resolution;
mod diff;
mod effective_trees;
mod fetch;
mod fetch_specs;
mod helpers;
mod hooks;
mod index_lock;
mod loader;
mod media_diff;
mod merge;
mod notice;
mod paths;
pub(super) mod process;
mod push;
mod rebase;
mod refs;
mod remote_refs;
mod remotes;
pub(crate) mod repository_env;
mod revert;
mod reword;
mod rewrite;
mod sequencer;
mod squash;
mod stashes;
mod tags;
mod working_tree;
pub mod working_tree_diff;
mod worktrees;

use git2::Repository;

use crate::services::git::working_tree_diff::WorkingTreeDiffResult;
use crate::{
    core::ChangedFile,
    services::{git_error::GitError, DirtySnapshot, RepoSnapshot},
};

pub use checkout::{ResetMode, ResetSource};
pub use conflict_resolution::{
    ConflictBlock, ConflictResolutionResult, ModifyDeleteConflict, ModifyDeleteConflictChoice,
};
pub use hooks::HookReport;
pub use media_diff::MediaDiffRequest;
pub use notice::{take_git_notice_receiver, GitNotice};
pub use process::{kill_running_fetch_processes, kill_running_git_processes};
pub use push::{PushOutcome, PushTarget};
pub use rewrite::RewriteSource;
pub use sequencer::SequencerAction;
pub use tags::RemoteTags;
pub use working_tree::DiscardSource;

pub const COMMIT_LOAD_LIMIT: usize = 500;

#[derive(Debug, Clone)]
pub enum RemoteCheckoutOutcome {
    Success(Box<RepoSnapshot>),
    LocalBranchConflict {
        branch_name: String,
        remote_ref: String,
        different_upstream: Option<String>,
    },
}

#[derive(Debug, Clone)]
pub enum BranchMergeOutcome {
    Merged(RepoSnapshot),
    Conflicted(RepoSnapshot),
}

#[derive(Debug, Clone)]
pub enum CherryPickOutcome {
    Committed(RepoSnapshot),
    Conflicted(RepoSnapshot),
}

#[derive(Debug, Clone)]
pub enum RevertOutcome {
    Committed(RepoSnapshot),
    Applied(RepoSnapshot),
    RevertConflicted(RepoSnapshot),
    StashRestoreConflicted(RepoSnapshot),
}

#[derive(Debug, Clone)]
pub enum StashApplyOutcome {
    Applied(RepoSnapshot),
    Conflicted(RepoSnapshot),
}

#[derive(Debug, Clone)]
pub struct CommitDiffResult {
    pub commit_idx: usize,
    pub hash: String,
    pub modified_count: u32,
    pub added_count: u32,
    pub deleted_count: u32,
    pub files: Vec<ChangedFile>,
}

#[derive(Debug, Clone)]
pub struct MergedCommitDiffResult {
    pub hashes: Vec<String>,
    pub modified_count: u32,
    pub added_count: u32,
    pub deleted_count: u32,
    pub files: Vec<ChangedFile>,
}

pub fn load_commit_diff(
    repo_path: &str,
    commit_idx: usize,
    hash: &str,
) -> Result<CommitDiffResult, GitError> {
    diff::load_commit_diff(repo_path, commit_idx, hash)
}

pub fn load_merged_commit_diff(
    repo_path: &str,
    hashes: &[String],
) -> Result<MergedCommitDiffResult, GitError> {
    diff::load_merged_commit_diff(repo_path, hashes)
}

pub fn load_merged_commit_file_diff(
    repo_path: &str,
    hashes: &[String],
    file_path: &str,
) -> Result<WorkingTreeDiffResult, GitError> {
    diff::load_merged_commit_file_diff(repo_path, hashes, file_path)
}

/// Resolve both sides of a media change to blob bytes / workdir paths.
pub fn load_media_diff_sources(
    repo_path: &str,
    request: &MediaDiffRequest,
) -> Result<crate::services::media::MediaDiffSources, GitError> {
    match request {
        MediaDiffRequest::Dirty {
            path,
            is_staged,
            kind,
        } => {
            let service =
                GitService::open(repo_path).map_err(|e| GitError::Other(e.to_string()))?;
            media_diff::load_dirty_media_sources(&service, path, *is_staged, *kind)
        }
        MediaDiffRequest::Commit {
            commit_hash,
            path,
            kind,
        } => {
            let service =
                GitService::open(repo_path).map_err(|e| GitError::Other(e.to_string()))?;
            media_diff::load_commit_media_sources(&service.repo, commit_hash, path, *kind)
        }
        MediaDiffRequest::Merged { hashes, path, kind } => {
            media_diff::load_merged_media_sources(repo_path, hashes, path, *kind)
        }
    }
}

impl GitService {
    pub fn load_working_tree_diff(
        &self,
        file_path: &str,
        is_staged: bool,
    ) -> Result<WorkingTreeDiffResult, GitError> {
        working_tree_diff::load_working_tree_diff(self, file_path, is_staged)
    }

    pub fn compute_dirty_file_signature(
        &self,
        file_path: &str,
        is_staged: bool,
    ) -> crate::services::DirtyDiffSignature {
        working_tree_diff::compute_dirty_signature(&self.repo, file_path, is_staged)
    }

    pub fn load_commit_file_diff(
        &self,
        commit_hash: &str,
        file_path: &str,
    ) -> Result<WorkingTreeDiffResult, GitError> {
        working_tree_diff::load_commit_file_diff(self, commit_hash, file_path)
    }

    pub fn load_conflict_resolution(
        &self,
        file_path: &str,
    ) -> Result<ConflictResolutionResult, GitError> {
        conflict_resolution::load_conflict_resolution(self, file_path)
    }
}

pub struct GitService {
    pub(crate) repo: Repository,
}

impl GitService {
    pub fn open(path: &str) -> Result<Self, git2::Error> {
        let repo = super::git_detect::open_repository(std::path::Path::new(path))?;
        Ok(Self { repo })
    }

    pub fn load_repo(&self, commit_limit: usize) -> RepoSnapshot {
        loader::load_repo(self, commit_limit)
    }

    pub fn load_dirty_snapshot(&self) -> Option<DirtySnapshot> {
        working_tree::load_dirty_snapshot(self)
    }

    pub fn can_fast_forward_to(&self, target_branch: &str) -> bool {
        loader::can_fast_forward_current_to(self, target_branch)
    }

    pub fn validate_worktree(&self, path: &std::path::Path) -> Result<(), GitError> {
        worktrees::validate_worktree(self, path)
    }

    pub fn list_worktrees(&self) -> Result<Vec<crate::core::WorktreeInfo>, GitError> {
        worktrees::list_worktrees(self)
    }

    pub fn add_worktree(
        &self,
        path: &std::path::Path,
        new_branch_name: Option<&str>,
        ref_to_checkout: &str,
    ) -> Result<(), GitError> {
        worktrees::add_worktree(self, path, new_branch_name, ref_to_checkout)
    }

    pub fn remove_worktree(&self, path: &std::path::Path) -> Result<(), GitError> {
        worktrees::remove_worktree(self, path)
    }

    pub fn load_refs_snapshot(&self, commit_limit: usize) -> crate::services::RefsSnapshot {
        loader::load_refs_snapshot(self, commit_limit)
    }

    pub(crate) fn head_hash(&self) -> Option<String> {
        loader::head_hash(self)
    }

    pub fn checkout_branch(&mut self, branch_name: &str) -> Result<(), GitError> {
        checkout::checkout_branch(self, branch_name)
    }

    pub fn checkout_remote_branch(
        &mut self,
        branch_name: &str,
    ) -> Result<RemoteCheckoutOutcome, GitError> {
        match checkout::checkout_remote_branch(self, branch_name)? {
            checkout::CheckoutRemoteBranchResult::Success => Ok(RemoteCheckoutOutcome::Success(
                Box::new(self.load_repo(COMMIT_LOAD_LIMIT)),
            )),
            checkout::CheckoutRemoteBranchResult::LocalBranchConflict {
                branch_name,
                remote_ref,
                different_upstream,
            } => Ok(RemoteCheckoutOutcome::LocalBranchConflict {
                branch_name,
                remote_ref,
                different_upstream,
            }),
        }
    }

    pub fn create_branch_from_remote_ref_and_checkout(
        &mut self,
        new_name: &str,
        remote_ref: &str,
    ) -> Result<(), GitError> {
        checkout::create_branch_from_remote_ref_and_checkout(self, new_name, remote_ref)
    }

    pub fn reset_branch_to_remote_and_checkout(
        &mut self,
        branch_name: &str,
        remote_ref: &str,
    ) -> Result<(), GitError> {
        checkout::reset_branch_to_remote_and_checkout(self, branch_name, remote_ref)
    }

    pub fn delete_branch(
        &mut self,
        branch_name: &str,
        is_remote: bool,
        force: bool,
    ) -> Result<(), GitError> {
        checkout::delete_branch(self, branch_name, is_remote, force)
    }

    pub fn delete_branch_pair(&mut self, branch: &str, remote: &str) -> Result<(), GitError> {
        checkout::delete_branch_all(self, branch, Some(remote))
    }

    pub fn delete_branch_all(&mut self, branch_name: &str) -> Result<(), GitError> {
        checkout::delete_branch_all(self, branch_name, None)
    }

    pub fn rename_branch(
        &mut self,
        old_name: &str,
        new_name: &str,
        is_remote: bool,
    ) -> Result<(), GitError> {
        checkout::rename_branch(self, old_name, new_name, is_remote)
    }

    pub fn create_branch_at_commit(
        &mut self,
        branch_name: &str,
        commit_hash: &str,
    ) -> Result<(), GitError> {
        checkout::create_branch_at_commit(self, branch_name, commit_hash)
    }

    pub fn reset_current_branch_to_commit(
        &mut self,
        commit_hash: &str,
        mode: ResetMode,
        expected: Option<&ResetSource>,
    ) -> Result<(), GitError> {
        checkout::reset_current_branch_to_commit(self, commit_hash, mode, expected)
    }

    pub fn fast_forward_branch_to_branch(
        &mut self,
        source_branch: &str,
        target_branch: &str,
    ) -> Result<(), GitError> {
        checkout::fast_forward_branch_to_branch(self, source_branch, target_branch)
    }

    pub fn merge_branch_into(
        &mut self,
        source_branch: &str,
        target_branch: &str,
    ) -> Result<BranchMergeOutcome, GitError> {
        match merge::merge_branch_into(self, source_branch, target_branch)? {
            merge::BranchMergeStatus::Merged => Ok(BranchMergeOutcome::Merged(
                self.load_repo(COMMIT_LOAD_LIMIT),
            )),
            merge::BranchMergeStatus::Conflicted => Ok(BranchMergeOutcome::Conflicted(
                self.load_repo(COMMIT_LOAD_LIMIT),
            )),
        }
    }

    pub fn abort_merge(&mut self) -> Result<(), GitError> {
        merge::abort_merge(self)
    }

    pub fn rebase_current_onto(
        &mut self,
        source_branch: &str,
        target_ref: &str,
    ) -> Result<(), GitError> {
        rebase::rebase_current_onto(self, source_branch, target_ref)
    }

    pub fn resume_sequencer(
        &mut self,
        operation: crate::core::WorkingTreeOperation,
        action: SequencerAction,
    ) -> Result<(), GitError> {
        sequencer::resume_sequencer(self, operation, action)
    }

    pub fn stage_file(&mut self, path: &str) -> Result<(), GitError> {
        working_tree::stage_file(self, path)
    }

    pub fn stage_files(&mut self, paths: &[String]) -> Result<(), GitError> {
        working_tree::stage_files(self, paths)
    }

    pub fn stage_all_dirty_changes(&mut self) -> Result<(), GitError> {
        working_tree::stage_all_dirty_changes(self)
    }

    pub fn unstage_file(&mut self, path: &str) -> Result<(), GitError> {
        working_tree::unstage_file(self, path)
    }

    pub fn unstage_files(&mut self, paths: &[String]) -> Result<(), GitError> {
        working_tree::unstage_files(self, paths)
    }

    pub fn unstage_all_dirty_changes(&mut self) -> Result<(), GitError> {
        working_tree::unstage_all_dirty_changes(self)
    }

    pub fn mark_conflict_resolved(&mut self, path: &str) -> Result<(), GitError> {
        working_tree::mark_conflict_resolved(self, path)
    }

    pub fn load_modify_delete_conflict(
        &self,
        path: &str,
    ) -> Result<Option<ModifyDeleteConflict>, GitError> {
        conflict_resolution::load_modify_delete_conflict(self, path)
    }

    pub fn resolve_modify_delete_conflict(
        &mut self,
        path: &str,
        choice: ModifyDeleteConflictChoice,
    ) -> Result<(), GitError> {
        conflict_resolution::resolve_modify_delete_conflict(self, path, choice)
    }

    pub fn discard_reviewed(
        &mut self,
        paths: Option<&[String]>,
        source: &DiscardSource,
    ) -> Result<(), GitError> {
        working_tree::discard_reviewed(self, paths, source)
    }

    #[cfg(test)]
    pub fn discard_file(&mut self, path: &str) -> Result<(), GitError> {
        working_tree::discard_file(self, path)
    }

    #[cfg(test)]
    pub fn discard_files(&mut self, paths: &[String]) -> Result<(), GitError> {
        working_tree::discard_files(self, paths)
    }

    #[cfg(test)]
    pub fn discard_all_dirty_changes(&mut self) -> Result<(), GitError> {
        working_tree::discard_all_dirty_changes(self)
    }

    pub fn mark_all_conflicts_resolved(&mut self) -> Result<(), GitError> {
        working_tree::mark_all_conflicts_resolved(self)
    }

    pub fn save_conflict_resolution(
        &mut self,
        file_path: &str,
        content: &str,
        source_hash: [u8; 32],
    ) -> Result<(), GitError> {
        conflict_resolution::save_conflict_resolution(self, file_path, content, source_hash)
    }

    pub fn commit_dirty_changes(
        &mut self,
        summary: &str,
        description: &str,
    ) -> Result<(), GitError> {
        working_tree::commit_dirty_changes(self, summary, description)
    }

    pub fn fetch_all_refs(&mut self) -> Result<(), GitError> {
        fetch::fetch_all_refs(self)
    }

    pub fn fetch_remote_refs(&mut self, remote_name: &str) -> Result<(), GitError> {
        fetch::fetch_remote_refs(self, remote_name)
    }

    pub fn push_current_branch(&mut self) -> Result<PushOutcome, GitError> {
        push::push_current_branch(self)
    }

    pub fn push_ref_to_remote(
        &mut self,
        remote_name: &str,
        ref_name: &str,
    ) -> Result<PushOutcome, GitError> {
        push::push_ref_to_remote(self, remote_name, ref_name)
    }

    pub fn current_branch_push_remote(&mut self) -> Result<String, GitError> {
        push::current_branch_push_remote(self)
    }

    pub fn push_and_set_upstream(&mut self, target: &PushTarget) -> Result<PushOutcome, GitError> {
        push::push_and_set_upstream(self, target)
    }

    pub fn force_push_current_branch(
        &mut self,
        target: &PushTarget,
    ) -> Result<PushOutcome, GitError> {
        push::force_push_current_branch(self, target)
    }

    pub fn pull_current_branch(&mut self, target: Option<&PushTarget>) -> Result<(), GitError> {
        push::pull_current_branch(self, target)
    }

    pub fn add_remote(
        &mut self,
        name: &str,
        pull_url: &str,
        push_url: &str,
    ) -> Result<(), GitError> {
        remotes::add_remote(self, name, pull_url, push_url)
    }

    pub fn create_stash(&mut self, message: Option<&str>) -> Result<(), GitError> {
        stashes::create_stash(self, message)
    }

    pub fn apply_stash(&mut self, key: &str) -> Result<StashApplyOutcome, GitError> {
        let status = stashes::apply_stash(self, key)?;
        let snapshot = self.load_repo(COMMIT_LOAD_LIMIT);
        Ok(match status {
            stashes::StashApplyStatus::Applied => StashApplyOutcome::Applied(snapshot),
            stashes::StashApplyStatus::Conflicted => StashApplyOutcome::Conflicted(snapshot),
        })
    }

    pub fn pop_stash(&mut self, key: &str) -> Result<StashApplyOutcome, GitError> {
        let status = stashes::pop_stash(self, key)?;
        let snapshot = self.load_repo(COMMIT_LOAD_LIMIT);
        Ok(match status {
            stashes::StashApplyStatus::Applied => StashApplyOutcome::Applied(snapshot),
            stashes::StashApplyStatus::Conflicted => StashApplyOutcome::Conflicted(snapshot),
        })
    }

    pub fn drop_stash(&mut self, key: &str) -> Result<(), GitError> {
        stashes::drop_stash(self, key)
    }

    pub(crate) fn current_branch_name(&self) -> Option<String> {
        checkout::current_branch_name(self)
    }

    pub fn squash_commits(
        &mut self,
        hashes: Vec<String>,
        source: &RewriteSource,
    ) -> Result<(), GitError> {
        squash::squash_commits(self, hashes, source)
    }

    pub fn cherry_pick_commit(
        &mut self,
        commit_hash: &str,
        immediate_commit: bool,
    ) -> Result<CherryPickOutcome, GitError> {
        let status = cherry_pick::cherry_pick_commit(self, commit_hash, immediate_commit)?;
        let snapshot = self.load_repo(COMMIT_LOAD_LIMIT);
        Ok(match status {
            cherry_pick::CherryPickStatus::Committed => CherryPickOutcome::Committed(snapshot),
            cherry_pick::CherryPickStatus::Conflicted => CherryPickOutcome::Conflicted(snapshot),
        })
    }

    pub fn revert_commit(
        &mut self,
        commit_hash: &str,
        immediate_commit: bool,
    ) -> Result<RevertOutcome, GitError> {
        let status = revert::revert_commit(self, commit_hash, immediate_commit)?;
        let snapshot = self.load_repo(COMMIT_LOAD_LIMIT);
        Ok(match status {
            revert::RevertStatus::Committed => RevertOutcome::Committed(snapshot),
            revert::RevertStatus::Applied => RevertOutcome::Applied(snapshot),
            revert::RevertStatus::RevertConflicted => RevertOutcome::RevertConflicted(snapshot),
            revert::RevertStatus::StashRestoreConflicted => {
                RevertOutcome::StashRestoreConflicted(snapshot)
            }
        })
    }

    pub fn reword_commit(
        &mut self,
        hash: &str,
        new_message: &str,
        source: &RewriteSource,
    ) -> Result<(), GitError> {
        reword::reword_commit(self, hash, new_message, source)
    }

    pub fn create_tag(&mut self, tag_name: &str, target_hash: &str) -> Result<(), GitError> {
        tags::create_tag(self, tag_name, target_hash)
    }

    pub fn delete_tag(&mut self, tag_name: &str, remotes: &[String]) -> Result<(), GitError> {
        tags::delete_tag(self, tag_name, remotes)
    }

    pub fn tag_object_id(&self, tag_name: &str) -> Result<git2::Oid, GitError> {
        self.repo
            .refname_to_id(&format!("refs/tags/{tag_name}"))
            .map_err(|e| helpers::wrap_git2_error("read local tag", e))
    }

    pub fn push_tag(&mut self, remote_name: &str, tag_name: &str) -> Result<git2::Oid, GitError> {
        tags::push_tag(self, remote_name, tag_name)
    }

    pub fn list_remote_tags(&self, remote_name: &str) -> Result<RemoteTags, GitError> {
        tags::list_remote_tags(self, remote_name)
    }

    pub fn list_remotes(&self) -> Vec<String> {
        self.repo
            .remotes()
            .ok()
            .map(|r| r.iter().flatten().map(|s| s.to_string()).collect())
            .unwrap_or_default()
    }

    #[cfg(test)]
    fn rewrite_source(&self) -> RewriteSource {
        RewriteSource {
            worktree: self
                .repo
                .workdir()
                .unwrap_or_else(|| self.repo.path())
                .canonicalize()
                .unwrap(),
            branch: self.current_branch_name().unwrap_or_default(),
            head: self.head_hash(),
        }
    }

    #[cfg(test)]
    fn workdir_has_changes(&self) -> Result<bool, GitError> {
        checkout::workdir_has_changes(self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::test_support::{
        add_remote, checkout_branch_for_setup, commit_all, configure_test_signature, create_branch,
        create_remote_tracking_branch, fetch_remote, init_bare_test_repo, init_test_repo,
        push_refspec, rerun_test_in_own_process, stash_names, write_file,
    };
    use std::{fs, path::Path};

    fn service_with_modify_delete_conflict(
        prefix: &str,
    ) -> (crate::services::test_support::TempRepo, GitService) {
        let (temp_repo, repo) = init_test_repo(prefix);
        configure_test_signature(&repo);

        create_branch(&repo, "delete-file");
        create_branch(&repo, "modify-file");

        checkout_branch_for_setup(&repo, "modify-file");
        write_file(&temp_repo.path, "tracked.txt", "modified\n");
        commit_all(&repo, "modify tracked file");

        checkout_branch_for_setup(&repo, "delete-file");
        commit_deleted_file(&repo, &temp_repo.path, "tracked.txt", "delete tracked file");

        let mut service = GitService::open(temp_repo.path_str()).expect("failed to open service");
        let outcome = service
            .merge_branch_into("delete-file", "modify-file")
            .expect("merge should report modify/delete conflict");
        assert!(matches!(outcome, BranchMergeOutcome::Conflicted(_)));

        (temp_repo, service)
    }

    fn commit_deleted_file(
        repo: &git2::Repository,
        repo_path: &Path,
        relative_path: &str,
        message: &str,
    ) {
        let full_path = repo_path.join(relative_path);
        fs::remove_file(&full_path).expect("failed to delete test file");

        let mut index = repo.index().expect("failed to open index");
        index
            .remove_path(Path::new(relative_path))
            .expect("failed to stage test deletion");
        index.write().expect("failed to write index");

        let tree_id = index.write_tree().expect("failed to write tree");
        let tree = repo.find_tree(tree_id).expect("failed to find tree");
        let signature = git2::Signature::now("Git Leviathan Test", "test@example.invalid")
            .expect("failed to create test signature");
        let parent = repo
            .head()
            .expect("repo should have head")
            .peel_to_commit()
            .expect("head should point to a commit");
        repo.commit(
            Some("HEAD"),
            &signature,
            &signature,
            message,
            &tree,
            &[&parent],
        )
        .expect("failed to commit test deletion");
    }

    fn create_duplicate_remote_main_refs(
        repo: &git2::Repository,
        repo_path: &Path,
    ) -> (git2::Oid, git2::Oid) {
        let original_branch = repo
            .head()
            .expect("repo should have head")
            .shorthand()
            .expect("head branch should be utf-8")
            .to_string();
        let origin_oid = repo
            .head()
            .expect("repo should have head")
            .target()
            .expect("head should point to a commit");

        create_remote_tracking_branch(repo, "origin/main");

        create_branch(repo, "fork-source");
        checkout_branch_for_setup(repo, "fork-source");
        write_file(repo_path, "tracked.txt", "fork remote\n");
        let fork_oid = commit_all(repo, "fork remote main");
        repo.reference("refs/remotes/fork/main", fork_oid, true, "set fork main")
            .expect("failed to create fork remote ref");

        checkout_branch_for_setup(repo, &original_branch);

        (origin_oid, fork_oid)
    }

    fn assert_no_index_conflicts(service: &GitService) {
        let mut index = service.repo.index().expect("failed to open index");
        index.read(true).expect("failed to refresh index");
        assert!(!index.has_conflicts());
    }

    #[test]
    fn branch_actions_keep_legal_unicode_whitespace_in_names() {
        let (temp, repo) = init_test_repo("unicode_ref_names");
        let current = repo.head().unwrap().shorthand().unwrap().to_owned();
        let plain = "topic";
        let selected = "topic\u{a0}";
        create_branch(&repo, plain);
        write_file(&temp.path, "tracked.txt", "selected tip\n");
        let id = commit_all(&repo, "selected tip");
        let mut service = GitService::open(temp.path_str()).unwrap();
        service
            .create_branch_at_commit(selected, &id.to_string())
            .unwrap();
        service.checkout_branch(selected).unwrap();
        assert_eq!(service.current_branch_name().as_deref(), Some(selected));
        assert_eq!(repo.head().unwrap().target(), Some(id));
        service.checkout_branch(&current).unwrap();
        service.delete_branch(selected, false, false).unwrap();
        assert!(repo.find_branch(plain, git2::BranchType::Local).is_ok());
        assert!(repo.find_branch(selected, git2::BranchType::Local).is_err());
    }

    #[test]
    fn staging_uses_selected_repository_despite_inherited_git_paths() {
        const CHILD_REPO: &str = "LEVIATHAN_TEST_SELECTED_GIT_REPO";
        if let Ok(path) = std::env::var(CHILD_REPO) {
            let mut service = GitService::open(&path).unwrap();
            let status = service.load_dirty_snapshot().unwrap();
            assert_eq!(status.unstaged_files.len(), 1);
            assert_eq!(status.unstaged_files[0].path, "selected.txt");
            let index = index_lock::LockedIndex::begin(&service.repo).unwrap();
            assert_eq!(index.path().parent(), Some(service.repo.path()));
            drop(index);
            service.stage_all_dirty_changes().unwrap();
            return;
        }

        let (selected, selected_repo) = init_test_repo("selected_tab");
        let (other, other_repo) = init_test_repo("launcher_repo");
        write_file(&selected.path, "selected.txt", "selected draft");
        write_file(&other.path, "other.txt", "launcher draft");
        let other_index = other_repo.path().join("index");
        let before = fs::read(&other_index).unwrap();
        // Isolate environment changes from concurrently running tests.
        rerun_test_in_own_process([
            (CHILD_REPO, selected.path.as_os_str()),
            ("GIT_DIR", other_repo.path().as_os_str()),
            ("GIT_WORK_TREE", other.path.as_os_str()),
            ("GIT_INDEX_FILE", other_index.as_os_str()),
        ]);
        let mut index = selected_repo.index().unwrap();
        index.read(true).unwrap();
        assert!(index.get_path(Path::new("selected.txt"), 0).is_some());
        assert_eq!(fs::read(other_index).unwrap(), before);
    }

    #[test]
    fn delete_branch_removes_local_branch_ref() {
        let (temp_repo, repo) = init_test_repo("delete_local_branch");
        create_branch(&repo, "feature/delete-me");

        let mut service = GitService::open(temp_repo.path_str()).expect("failed to open service");
        service
            .delete_branch("feature/delete-me", false, true)
            .expect("delete should succeed");

        assert!(repo
            .find_branch("feature/delete-me", git2::BranchType::Local)
            .is_err());
    }

    #[test]
    fn busy_config_preserves_branch_and_description_across_rename_and_delete() {
        let (temp, repo) = init_test_repo("busy_branch_config");
        create_branch(&repo, "topic");
        repo.config()
            .unwrap()
            .set_str("branch.topic.description", "my draft")
            .unwrap();
        let lock = repo.path().join("config.lock");
        std::fs::write(&lock, b"busy").unwrap();
        let mut service = GitService::open(temp.path_str()).unwrap();
        assert!(service.rename_branch("topic", "renamed", false).is_err());
        assert!(service.delete_branch("topic", false, true).is_err());
        assert!(repo.find_reference("refs/heads/topic").is_ok());
        assert!(repo.find_reference("refs/heads/renamed").is_err());
        std::fs::remove_file(lock).unwrap();
        service.rename_branch("topic", "renamed", false).unwrap();
        let config = repo.config().unwrap();
        assert_eq!(
            config.get_string("branch.renamed.description").unwrap(),
            "my draft"
        );
        assert!(config.get_string("branch.topic.description").is_err());
        service.delete_branch("renamed", false, false).unwrap();
        assert!(repo
            .config()
            .unwrap()
            .get_string("branch.renamed.description")
            .is_err());
    }

    #[test]
    fn delete_branch_without_force_refuses_unmerged_local_branch() {
        use crate::services::test_support::{commit_all, write_file};
        let (temp_repo, repo) = init_test_repo("delete_unmerged_branch");
        let default_branch = repo
            .head()
            .expect("repo should have head")
            .shorthand()
            .expect("head should be utf-8")
            .to_string();
        // Create a branch with a commit that is NOT reachable from HEAD.
        create_branch(&repo, "feature/unmerged");
        checkout_branch_for_setup(&repo, "feature/unmerged");
        write_file(&temp_repo.path, "unmerged.txt", "unmerged work\n");
        commit_all(&repo, "unmerged commit");
        // Switch back off the branch so it isn't HEAD.
        checkout_branch_for_setup(&repo, &default_branch);

        let mut service = GitService::open(temp_repo.path_str()).expect("failed to open service");
        let err = service
            .delete_branch("feature/unmerged", false, false)
            .expect_err("non-force delete of an unmerged branch should fail");
        assert!(
            err.to_string().contains("not fully merged"),
            "error should explain the branch is unmerged: {err}"
        );
        assert!(
            repo.find_branch("feature/unmerged", git2::BranchType::Local)
                .is_ok(),
            "branch must survive a refused non-force delete"
        );

        // Force delete removes it.
        service
            .delete_branch("feature/unmerged", false, true)
            .expect("force delete should succeed");
        assert!(repo
            .find_branch("feature/unmerged", git2::BranchType::Local)
            .is_err());
    }

    #[test]
    fn delete_branch_rejects_checked_out_local_branch() {
        let (temp_repo, repo) = init_test_repo("delete_current_branch");
        create_branch(&repo, "feature/current");
        checkout_branch_for_setup(&repo, "feature/current");

        let mut service = GitService::open(temp_repo.path_str()).expect("failed to open service");
        let err = service
            .delete_branch("feature/current", false, true)
            .expect_err("current branch delete should fail");

        assert!(err.is_cant_delete_head());
        assert!(repo
            .find_branch("feature/current", git2::BranchType::Local)
            .is_ok());
    }

    #[test]
    fn delete_branch_removes_remote_tracking_branch_ref() {
        let (temp_repo, repo) = init_test_repo("delete_remote_branch");
        create_remote_tracking_branch(&repo, "origin/feature/remote-only");

        let mut service = GitService::open(temp_repo.path_str()).expect("failed to open service");
        service
            .delete_branch("feature/remote-only", true, true)
            .expect("delete should succeed");

        assert!(repo
            .find_branch("origin/feature/remote-only", git2::BranchType::Remote)
            .is_err());
    }

    #[test]
    fn delete_branch_exact_remote_ref_does_not_prefer_origin_duplicate() {
        let (temp_repo, repo) = init_test_repo("delete_exact_duplicate_remote");
        let (origin_oid, _) = create_duplicate_remote_main_refs(&repo, &temp_repo.path);

        let mut service = GitService::open(temp_repo.path_str()).expect("failed to open service");
        service
            .delete_branch("fork/main", true, true)
            .expect("delete should target exact fork ref");

        let repo = Repository::open(temp_repo.path_str()).expect("failed to reopen repo");
        assert_eq!(
            repo.find_reference("refs/remotes/origin/main")
                .expect("origin/main should remain")
                .target(),
            Some(origin_oid)
        );
        assert!(repo
            .find_branch("fork/main", git2::BranchType::Remote)
            .is_err());
    }

    #[test]
    fn delete_branch_removes_remote_branch_from_configured_remote() {
        let (temp_repo, repo) = init_test_repo("delete_remote_branch_push");
        let (remote_temp, _remote_repo) = init_bare_test_repo("delete_remote_branch_push_origin");
        let remote_url = format!("file://{}", remote_temp.path_str());
        let current_branch = repo
            .head()
            .expect("repo should have head")
            .shorthand()
            .expect("head branch should be utf-8")
            .to_string();

        add_remote(&repo, "origin", &remote_url);

        create_branch(&repo, "feature/remote-only");
        checkout_branch_for_setup(&repo, "feature/remote-only");
        write_file(&temp_repo.path, "tracked.txt", "remote-only branch\n");
        commit_all(&repo, "remote-only branch");
        push_refspec(
            &repo,
            "origin",
            "refs/heads/feature/remote-only:refs/heads/feature/remote-only",
        );

        checkout_branch_for_setup(&repo, &current_branch);
        repo.find_branch("feature/remote-only", git2::BranchType::Local)
            .expect("local feature branch should exist")
            .delete()
            .expect("failed to delete local feature branch during setup");
        fetch_remote(&repo, "origin");

        let mut service = GitService::open(temp_repo.path_str()).expect("failed to open service");
        service
            .delete_branch("feature/remote-only", true, true)
            .expect("remote delete should succeed");

        let repo = Repository::open(temp_repo.path_str()).expect("failed to reopen repo");
        assert!(repo
            .find_branch("origin/feature/remote-only", git2::BranchType::Remote)
            .is_err());

        let remote_repo =
            Repository::open_bare(remote_temp.path_str()).expect("failed to reopen bare remote");
        assert!(remote_repo
            .find_reference("refs/heads/feature/remote-only")
            .is_err());
    }

    #[test]
    fn renaming_a_narrowly_fetched_branch_keeps_its_tracking_ref_and_fetch_configuration() {
        for alias in ["review", "pinned"] {
            let (temp, repo) = init_test_repo("narrow_fetch_rename");
            let (remote, bare) = init_bare_test_repo("narrow_fetch_bare");
            add_remote(&repo, "origin", remote.path_str());
            let mut config = repo.config().unwrap();
            let tracking = format!("refs/remotes/origin/{alias}");
            config
                .set_str(
                    "remote.origin.fetch",
                    &format!("+refs/heads/review:{tracking}"),
                )
                .unwrap();
            let other = "+refs/heads/more:refs/remotes/origin/more";
            let git = |args: &[&str]| {
                let out =
                    super::process::spawn_git_command(temp.path_str(), args, "fixture").unwrap();
                assert!(
                    out.status.success(),
                    "{}",
                    String::from_utf8_lossy(&out.stderr)
                );
                String::from_utf8(out.stdout).unwrap().trim_end().to_owned()
            };
            git(&["config", "--add", "remote.origin.fetch", other]);
            push_refspec(&repo, "origin", "HEAD:refs/heads/review");
            push_refspec(&repo, "origin", "HEAD:refs/heads/more");
            git(&["fetch", "origin"]);
            git(&["branch", "--set-upstream-to", &format!("origin/{alias}")]);
            let mut service = GitService::open(temp.path_str()).unwrap();
            let lock = repo.path().join(format!(
                "refs/remotes/origin/{}.lock",
                if alias == "review" {
                    "new-review"
                } else {
                    alias
                }
            ));
            std::fs::write(&lock, b"busy").unwrap();
            assert!(service
                .rename_branch(&tracking, "new-review", true)
                .is_err());
            assert!(bare.find_reference("refs/heads/review").is_ok());
            assert!(repo.find_reference(&tracking).is_ok());
            std::fs::remove_file(lock).unwrap();
            service
                .rename_branch(&tracking, "new-review", true)
                .unwrap();
            let dst = if alias == "review" {
                "refs/remotes/origin/new-review"
            } else {
                &tracking
            };
            assert_eq!(
                git(&["config", "--get-all", "remote.origin.fetch"]),
                format!("+refs/heads/new-review:{dst}\n{other}")
            );
            assert_eq!(
                git(&["rev-parse", "--symbolic-full-name", "@{upstream}"]),
                dst
            );
            assert!(bare.find_reference("refs/heads/review").is_err());
            assert!(bare.find_reference("refs/heads/new-review").is_ok());
            git(&["fetch", "origin"]);
            git(&["pull", "--ff-only"]);
            let current = git(&["branch", "--show-current"]);
            git(&["branch", "--track", "also-tracks", dst]);
            let linked = tempfile::tempdir().unwrap();
            let other = linked.path().join("other");
            git(&["worktree", "add", other.to_str().unwrap(), "also-tracks"]);
            service.checkout_remote_branch(dst).unwrap();
            assert_eq!(git(&["branch", "--show-current"]), current);
        }
    }

    #[test]
    fn deleting_a_custom_tracking_ref_deletes_only_its_mapped_remote_branch() {
        let (temp, repo) = init_test_repo("mapped_remote_delete");
        let (remote, bare) = init_bare_test_repo("mapped_remote_bare");
        add_remote(&repo, "origin", remote.path_str());
        repo.config()
            .unwrap()
            .set_str(
                "remote.origin.fetch",
                "+refs/heads/review/*:refs/remotes/origin/*",
            )
            .unwrap();
        push_refspec(&repo, "origin", "HEAD:refs/heads/topic");
        push_refspec(&repo, "origin", "HEAD:refs/heads/review/topic");
        fetch_remote(&repo, "origin");
        let mut service = GitService::open(temp.path_str()).unwrap();
        service
            .delete_branch("refs/remotes/origin/topic", true, true)
            .unwrap();
        assert!(bare.find_reference("refs/heads/review/topic").is_err());
        assert!(bare.find_reference("refs/heads/topic").is_ok());
        assert!(repo.find_reference("refs/remotes/origin/topic").is_err());
    }

    #[test]
    fn combined_delete_uses_the_selected_remote_and_leaves_other_heads_intact() {
        let (temp, repo) = init_test_repo("selected_branch_pair");
        let (origin, bare) = init_bare_test_repo("selected_branch_server");
        add_remote(&repo, "origin", origin.path_str());
        create_branch(&repo, "review");
        for dest in ["review", "topic"] {
            push_refspec(&repo, "origin", &format!("HEAD:refs/heads/{dest}"));
        }
        fetch_remote(&repo, "origin");
        let mut service = GitService::open(temp.path_str()).unwrap();
        service
            .delete_branch_pair("review", "origin/topic")
            .unwrap();
        assert!(bare.find_reference("refs/heads/review").is_ok());
        assert!(bare.find_reference("refs/heads/topic").is_err());
        assert!(repo.find_reference("refs/heads/review").is_err());
    }

    #[test]
    fn remote_head_suffix_checks_out_and_records_the_previous_branch() {
        let (temp, repo) = init_test_repo("head_suffix");
        let previous = repo.head().unwrap().shorthand().unwrap().to_owned();
        let (origin, _) = init_bare_test_repo("head_suffix_remote");
        add_remote(&repo, "origin", origin.path_str());
        push_refspec(&repo, "origin", "HEAD:refs/heads/department/HEAD");
        fetch_remote(&repo, "origin");
        repo.reference_symbolic(
            "refs/remotes/origin/HEAD",
            "refs/remotes/origin/department/HEAD",
            true,
            "remote default",
        )
        .unwrap();
        let mut service = GitService::open(temp.path_str()).unwrap();
        let refs = service.load_repo(20).refs;
        assert!(refs.iter().any(|r| r.name == "department/HEAD"));
        assert!(!refs.iter().any(|r| r.name == "HEAD"));
        service
            .checkout_remote_branch("refs/remotes/origin/department/HEAD")
            .unwrap();
        assert_eq!(repo.head().unwrap().shorthand(), Some("department/HEAD"));
        let output =
            super::process::spawn_git_command(temp.path_str(), &["switch", "-"], "switch back")
                .unwrap();
        assert!(output.status.success());
        assert_eq!(repo.head().unwrap().shorthand(), Some(previous.as_str()));
    }

    #[test]
    fn remote_rename_checks_both_servers_before_changing_either() {
        let (temp, repo) = init_test_repo("rename_both_servers");
        let (first_path, first) = init_bare_test_repo("rename_first_server");
        let (second_path, second) = init_bare_test_repo("rename_second_server");
        add_remote(&repo, "origin", first_path.path_str());
        add_remote(&repo, "second", second_path.path_str());
        push_refspec(&repo, "origin", "HEAD:refs/heads/topic");
        let base = first.refname_to_id("refs/heads/topic").unwrap();
        write_file(&temp.path, "tracked.txt", "advance second");
        let advanced = commit_all(&repo, "new second tip");
        push_refspec(&repo, "second", "HEAD:refs/heads/topic");
        for path in [first_path.path_str(), second_path.path_str()] {
            let out = super::process::spawn_git_command(
                temp.path_str(),
                &["config", "--add", "remote.origin.pushurl", path],
                "set push URL",
            )
            .unwrap();
            assert!(out.status.success());
        }
        let mut service = GitService::open(temp.path_str()).unwrap();
        assert!(service
            .rename_branch("refs/remotes/origin/topic", "renamed", true)
            .is_err());
        assert_eq!(first.refname_to_id("refs/heads/topic").unwrap(), base);
        assert_eq!(second.refname_to_id("refs/heads/topic").unwrap(), advanced);
        assert_eq!(
            repo.refname_to_id("refs/remotes/origin/topic").unwrap(),
            base
        );
        second
            .reference("refs/heads/topic", base, true, "align destinations")
            .unwrap();
        service
            .rename_branch("refs/remotes/origin/topic", "renamed", true)
            .unwrap();
        assert_eq!(
            repo.refname_to_id("refs/remotes/origin/renamed").unwrap(),
            base
        );
        for server in [&first, &second] {
            assert!(server.find_reference("refs/heads/topic").is_err());
            assert_eq!(server.refname_to_id("refs/heads/renamed").unwrap(), base);
        }
        second
            .config()
            .unwrap()
            .set_bool("receive.denyDeletes", true)
            .unwrap();
        assert!(service.delete_branch("origin/renamed", true, true).is_err());
        assert_eq!(
            repo.refname_to_id("refs/remotes/origin/renamed").unwrap(),
            base
        );
        for server in [&first, &second] {
            assert_eq!(server.refname_to_id("refs/heads/renamed").unwrap(), base);
        }
        second
            .config()
            .unwrap()
            .set_bool("receive.denyDeletes", false)
            .unwrap();
        service.delete_branch("origin/renamed", true, true).unwrap();
        for server in [first, second] {
            assert!(server.find_reference("refs/heads/renamed").is_err());
        }
    }

    #[test]
    fn negative_fetch_rules_preserve_tracking_and_exclude_private_branches() {
        let (temp, repo) = init_test_repo("fetch_exclusion");
        let (server_path, server) = init_bare_test_repo("fetch_exclusion_server");
        add_remote(&repo, "origin", server_path.path_str());
        push_refspec(&repo, "origin", "HEAD:refs/heads/review");
        let tip = server.refname_to_id("refs/heads/review").unwrap();
        for name in ["refs/heads/public", "refs/heads/private/draft"] {
            server.reference(name, tip, false, "server update").unwrap();
        }
        let local = repo.head().unwrap().shorthand().unwrap().to_owned();
        repo.find_branch(&local, git2::BranchType::Local)
            .unwrap()
            .set_upstream(Some("origin/review"))
            .unwrap();
        let added = process::spawn_git_command(
            temp.path_str(),
            &[
                "config",
                "--add",
                "remote.origin.fetch",
                "^refs/heads/private/*",
            ],
            "set exclusion",
        )
        .unwrap();
        assert!(added.status.success());
        let mut service = GitService::open(temp.path_str()).unwrap();
        service.fetch_remote_refs("origin").unwrap();
        assert!(repo
            .find_reference("refs/remotes/origin/private/draft")
            .is_err());
        assert_eq!(
            repo.refname_to_id("refs/remotes/origin/public").unwrap(),
            tip
        );
        assert_eq!(
            service
                .load_repo(20)
                .refs
                .iter()
                .find(|r| r.is_current)
                .unwrap()
                .upstream_ref
                .as_deref(),
            Some("origin/review")
        );
        assert!(service
            .rename_branch("origin/review", "private/renamed", true)
            .is_err());
        service
            .rename_branch("origin/review", "renamed", true)
            .unwrap();
        assert_eq!(
            repo.refname_to_id("refs/remotes/origin/renamed").unwrap(),
            tip
        );
        assert_eq!(
            repo.config()
                .unwrap()
                .get_string(&format!("branch.{local}.merge"))
                .unwrap(),
            "refs/heads/renamed"
        );
        assert!(server.find_reference("refs/heads/review").is_err());
        assert!(server.find_reference("refs/heads/private/draft").is_ok());
    }

    #[test]
    fn tag_inventory_uses_all_push_destinations_and_preserves_tag_names() {
        let (temp, repo) = init_test_repo("tag_push_urls");
        let (origin, _) = init_bare_test_repo("tag_fetch_server");
        let (a, _) = init_bare_test_repo("tag_push_a");
        let (b, _) = init_bare_test_repo("tag_push_b");
        add_remote(&repo, "origin", origin.path_str());
        let mut service = GitService::open(temp.path_str()).unwrap();
        let tip = repo.head().unwrap().target().unwrap().to_string();
        for tag in ["v1", "refs/tags/v1"] {
            service.create_tag(tag, &tip).unwrap();
        }
        service.push_tag("origin", "v1").unwrap();
        repo.remote_set_pushurl("origin", Some(a.path_str()))
            .unwrap();
        assert!(service
            .list_remote_tags("origin")
            .unwrap()
            .present
            .is_empty());
        service.push_tag("origin", "refs/tags/v1").unwrap();
        let output = super::process::spawn_git_command(
            temp.path_str(),
            &["config", "--add", "remote.origin.pushurl", b.path_str()],
            "add second push URL",
        )
        .unwrap();
        assert!(output.status.success());
        let tags = service.list_remote_tags("origin").unwrap();
        assert!(tags.present.contains("refs/tags/v1"));
        assert!(tags.common_tips.is_empty());
        service.push_tag("origin", "refs/tags/v1").unwrap();
        assert!(service
            .list_remote_tags("origin")
            .unwrap()
            .common_tips
            .contains_key("refs/tags/v1"));
        let nested = service
            .load_repo(20)
            .refs
            .into_iter()
            .find(|r| r.name == "refs/tags/v1")
            .unwrap();
        service.delete_tag(&nested.name, &[]).unwrap();
        assert!(repo.find_reference("refs/tags/v1").is_ok());
        assert!(repo.find_reference("refs/tags/refs/tags/v1").is_err());
    }

    #[test]
    fn delete_branch_all_removes_local_and_remote_branch_from_configured_remote() {
        let (temp_repo, repo) = init_test_repo("delete_branch_all_push");
        let (remote_temp, _remote_repo) = init_bare_test_repo("delete_branch_all_push_origin");
        let remote_url = format!("file://{}", remote_temp.path_str());

        add_remote(&repo, "origin", &remote_url);
        create_branch(&repo, "feature/shared");
        push_refspec(
            &repo,
            "origin",
            "refs/heads/feature/shared:refs/heads/feature/shared",
        );
        fetch_remote(&repo, "origin");

        let mut service = GitService::open(temp_repo.path_str()).expect("failed to open service");
        service
            .delete_branch_all("feature/shared")
            .expect("delete all should succeed");

        let repo = Repository::open(temp_repo.path_str()).expect("failed to reopen repo");
        assert!(repo
            .find_branch("feature/shared", git2::BranchType::Local)
            .is_err());
        assert!(repo
            .find_branch("origin/feature/shared", git2::BranchType::Remote)
            .is_err());

        let remote_repo =
            Repository::open_bare(remote_temp.path_str()).expect("failed to reopen bare remote");
        assert!(remote_repo
            .find_reference("refs/heads/feature/shared")
            .is_err());
    }

    #[test]
    fn checkout_branch_restores_stashed_changes_when_pop_succeeds() {
        let (temp_repo, repo) = init_test_repo("checkout_clean");
        create_branch(&repo, "feature");
        write_file(&temp_repo.path, "tracked.txt", "work in progress\n");

        let mut service = GitService::open(temp_repo.path_str()).expect("failed to open service");
        service
            .checkout_branch("feature")
            .expect("checkout with clean stash apply should succeed");

        assert_eq!(service.current_branch_name().as_deref(), Some("feature"));
        assert_eq!(
            fs::read_to_string(temp_repo.path.join("tracked.txt"))
                .expect("failed to read tracked file"),
            "work in progress\n"
        );

        let mut repo = Repository::open(temp_repo.path_str()).expect("failed to reopen repo");
        assert!(stash_names(&mut repo).is_empty());
    }

    #[test]
    fn checkout_branch_keeps_stash_when_pop_conflicts() {
        let (temp_repo, repo) = init_test_repo("checkout_conflict");
        let old_branch = repo
            .head()
            .expect("repo should have head")
            .shorthand()
            .expect("head branch should be utf-8")
            .to_string();

        create_branch(&repo, "feature");

        // Multi-line file where both branches modify the same middle line to
        // different values. git2's line-level merge cannot resolve this and will
        // return GIT_EAPPLYFAIL, so we can verify the cleanup path.
        checkout_branch_for_setup(&repo, "feature");
        write_file(&temp_repo.path, "tracked.txt", "context\nalpha\nmore\n");
        commit_all(&repo, "feature change");

        checkout_branch_for_setup(&repo, &old_branch);
        write_file(&temp_repo.path, "tracked.txt", "context\nbeta\nmore\n");
        commit_all(&repo, "main change");
        // User WIP: same middle line, third distinct value → guaranteed conflict
        write_file(&temp_repo.path, "tracked.txt", "context\ngamma\nmore\n");

        let mut service = GitService::open(temp_repo.path_str()).expect("failed to open service");
        service
            .checkout_branch("feature")
            .expect("checkout should still succeed when stash pop conflicts");

        assert_eq!(service.current_branch_name().as_deref(), Some("feature"));

        let mut repo = Repository::open(temp_repo.path_str()).expect("failed to reopen repo");
        let stash_names = stash_names(&mut repo);
        assert_eq!(stash_names.len(), 1);
        assert!(
            stash_names[0].starts_with(&format!("On {}: Git Leviathan auto-stash", old_branch)),
            "auto-stash should carry a descriptive message, got: {}",
            stash_names[0]
        );

        // After a failed stash pop the working tree must be clean — no conflict
        // markers or A/B diff mixed in. restore_stash force-checks out HEAD after
        // a failed pop to restore the target branch's committed state.
        assert!(
            !service
                .workdir_has_changes()
                .expect("failed to inspect status"),
            "failed stash pop must not leave the working tree dirty"
        );
        assert_eq!(
            fs::read_to_string(temp_repo.path.join("tracked.txt"))
                .expect("failed to read tracked file"),
            "context\nalpha\nmore\n",
            "tracked.txt should be the feature branch's committed version, not conflict-marked"
        );
    }

    #[test]
    fn checkout_branch_keeps_worktree_clean_when_switching_clean_branches() {
        let (temp_repo, repo) = init_test_repo("checkout_no_wip");
        let old_branch = repo
            .head()
            .expect("repo should have head")
            .shorthand()
            .expect("head branch should be utf-8")
            .to_string();

        create_branch(&repo, "feature");
        checkout_branch_for_setup(&repo, "feature");
        write_file(&temp_repo.path, "tracked.txt", "feature committed\n");
        commit_all(&repo, "feature change");

        checkout_branch_for_setup(&repo, &old_branch);
        let mut service = GitService::open(temp_repo.path_str()).expect("failed to open service");
        service
            .checkout_branch("feature")
            .expect("clean checkout should succeed");

        assert_eq!(service.current_branch_name().as_deref(), Some("feature"));
        assert_eq!(
            fs::read_to_string(temp_repo.path.join("tracked.txt"))
                .expect("failed to read tracked file"),
            "feature committed\n"
        );
        assert!(
            !service
                .workdir_has_changes()
                .expect("failed to inspect status"),
            "switching branches with a clean worktree should not create unstaged changes"
        );
    }

    #[test]
    fn checkout_remote_branch_fast_forwards_current_branch_and_keeps_worktree_clean() {
        let (temp_repo, repo) = init_test_repo("checkout_remote_fast_forward");
        let current_branch = repo
            .head()
            .expect("repo should have head")
            .shorthand()
            .expect("head branch should be utf-8")
            .to_string();
        let remote_ref_name = format!("origin/{}", current_branch);

        create_remote_tracking_branch(&repo, &remote_ref_name);
        create_branch(&repo, "remote-source");
        checkout_branch_for_setup(&repo, "remote-source");
        write_file(&temp_repo.path, "tracked.txt", "remote committed\n");
        let remote_oid = commit_all(&repo, "remote change");
        repo.reference(
            &format!("refs/remotes/{}", remote_ref_name),
            remote_oid,
            true,
            "advance remote branch",
        )
        .expect("failed to advance remote tracking ref");

        checkout_branch_for_setup(&repo, &current_branch);

        let mut service = GitService::open(temp_repo.path_str()).expect("failed to open service");
        let outcome = service
            .checkout_remote_branch(&current_branch)
            .expect("remote checkout should succeed");

        assert!(matches!(outcome, RemoteCheckoutOutcome::Success(_)));
        assert_eq!(
            service.current_branch_name().as_deref(),
            Some(current_branch.as_str())
        );
        assert_eq!(
            fs::read_to_string(temp_repo.path.join("tracked.txt"))
                .expect("failed to read tracked file"),
            "remote committed\n"
        );
        assert!(
            !service
                .workdir_has_changes()
                .expect("failed to inspect status"),
            "fast-forward checkout should leave the worktree clean"
        );
    }

    #[test]
    fn checkout_remote_branch_exact_ref_uses_fork_when_short_name_duplicates() {
        let (temp_repo, repo) = init_test_repo("checkout_exact_duplicate_remote");
        let (_, fork_oid) = create_duplicate_remote_main_refs(&repo, &temp_repo.path);
        let (fork_remote_temp, _fork_remote_repo) =
            init_bare_test_repo("checkout_exact_duplicate_remote_fork");
        add_remote(
            &repo,
            "fork",
            &format!("file://{}", fork_remote_temp.path_str()),
        );

        let mut service = GitService::open(temp_repo.path_str()).expect("failed to open service");
        let outcome = service
            .checkout_remote_branch("fork/main")
            .expect("remote checkout should target exact fork ref");

        assert!(matches!(outcome, RemoteCheckoutOutcome::Success(_)));
        assert_eq!(service.current_branch_name().as_deref(), Some("main"));
        assert_eq!(
            service.repo.head().expect("repo should have head").target(),
            Some(fork_oid)
        );
        assert_eq!(
            fs::read_to_string(temp_repo.path.join("tracked.txt"))
                .expect("failed to read tracked file"),
            "fork remote\n"
        );
    }

    #[test]
    fn checkout_of_another_remotes_same_named_branch_requires_a_choice() {
        let (temp, repo) = init_test_repo("fork_checkout_keeps_upstream");
        let renamed = super::process::spawn_git_command(
            temp.path_str(),
            &["branch", "-M", "main"],
            "set fixture branch",
        )
        .unwrap();
        assert!(renamed.status.success());
        let (upstream, bare) = init_bare_test_repo("fork_checkout_upstream");
        let (fork, _) = init_bare_test_repo("fork_checkout_fork");
        let (base, fork_tip) = create_duplicate_remote_main_refs(&repo, &temp.path);
        add_remote(&repo, "origin", upstream.path_str());
        add_remote(&repo, "fork", fork.path_str());
        push_refspec(&repo, "origin", "refs/heads/main:refs/heads/main");
        repo.find_branch("main", git2::BranchType::Local)
            .unwrap()
            .set_upstream(Some("origin/main"))
            .unwrap();
        let mut service = GitService::open(temp.path_str()).unwrap();
        for tip in [base, fork_tip] {
            repo.reference("refs/remotes/fork/main", tip, true, "fork tip")
                .unwrap();
            let outcome = service
                .checkout_remote_branch("refs/remotes/fork/main")
                .unwrap();
            assert!(
                matches!(outcome,RemoteCheckoutOutcome::LocalBranchConflict { different_upstream: Some(up), .. } if up=="origin/main")
            );
            assert_eq!(repo.refname_to_id("refs/heads/main").unwrap(), base);
        }
        service
            .create_branch_from_remote_ref_and_checkout("fork-review", "refs/remotes/fork/main")
            .unwrap();
        let branch = repo
            .find_branch("fork-review", git2::BranchType::Local)
            .unwrap();
        assert_eq!(
            branch.upstream().unwrap().name().unwrap(),
            Some("fork/main")
        );
        assert_eq!(branch.get().target(), Some(fork_tip));
        assert_eq!(bare.refname_to_id("refs/heads/main").unwrap(), base);
    }

    #[test]
    fn checkout_remote_branch_short_name_duplicate_requires_exact_ref() {
        let (temp_repo, repo) = init_test_repo("checkout_ambiguous_duplicate_remote");
        create_duplicate_remote_main_refs(&repo, &temp_repo.path);

        let mut service = GitService::open(temp_repo.path_str()).expect("failed to open service");
        let err = service
            .checkout_remote_branch("main")
            .expect_err("ambiguous remote short name should fail");

        assert!(err.to_string().contains("use an exact remote ref"));
    }

    #[test]
    fn create_branch_from_remote_exact_ref_uses_fork_when_short_name_duplicates() {
        let (temp_repo, repo) = init_test_repo("create_from_exact_duplicate_remote");
        let (_, fork_oid) = create_duplicate_remote_main_refs(&repo, &temp_repo.path);
        let (fork_remote_temp, _fork_remote_repo) =
            init_bare_test_repo("create_from_exact_duplicate_remote_fork");
        add_remote(
            &repo,
            "fork",
            &format!("file://{}", fork_remote_temp.path_str()),
        );

        let mut service = GitService::open(temp_repo.path_str()).expect("failed to open service");
        service
            .create_branch_from_remote_ref_and_checkout("from-fork", "fork/main")
            .expect("create from remote should target exact fork ref");

        assert_eq!(service.current_branch_name().as_deref(), Some("from-fork"));
        assert_eq!(
            service.repo.head().expect("repo should have head").target(),
            Some(fork_oid)
        );
        let branch = service
            .repo
            .find_branch("from-fork", git2::BranchType::Local)
            .expect("from-fork branch should exist");
        assert_eq!(
            branch
                .upstream()
                .expect("from-fork should track fork/main")
                .name()
                .expect("upstream name should be readable"),
            Some("fork/main")
        );
    }

    #[test]
    fn reset_branch_to_remote_exact_ref_uses_fork_when_short_name_duplicates() {
        let (temp_repo, repo) = init_test_repo("reset_to_exact_duplicate_remote");
        let (_, fork_oid) = create_duplicate_remote_main_refs(&repo, &temp_repo.path);
        create_branch(&repo, "target");

        let mut service = GitService::open(temp_repo.path_str()).expect("failed to open service");
        service
            .reset_branch_to_remote_and_checkout("target", "fork/main")
            .expect("reset should target exact fork ref");

        assert_eq!(service.current_branch_name().as_deref(), Some("target"));
        assert_eq!(
            service.repo.head().expect("repo should have head").target(),
            Some(fork_oid)
        );
        assert_eq!(
            fs::read_to_string(temp_repo.path.join("tracked.txt"))
                .expect("failed to read tracked file"),
            "fork remote\n"
        );
    }

    #[test]
    fn rename_branch_exact_remote_ref_keeps_original_remote_when_short_name_duplicates() {
        let (temp_repo, repo) = init_test_repo("rename_exact_duplicate_remote");
        let (origin_oid, fork_oid) = create_duplicate_remote_main_refs(&repo, &temp_repo.path);

        let (fork, bare) = init_bare_test_repo("rename_destination");
        bare.set_head("refs/heads/default").unwrap();
        add_remote(&repo, "fork", fork.path_str());
        push_refspec(&repo, "fork", "refs/heads/fork-source:refs/heads/main");
        repo.find_branch("fork-source", git2::BranchType::Local)
            .unwrap()
            .set_upstream(Some("fork/main"))
            .unwrap();
        let mut service = GitService::open(temp_repo.path_str()).expect("failed to open service");
        // A destination that already contains different work must survive a failed rename.
        bare.reference(
            "refs/heads/taken",
            origin_oid,
            false,
            "existing destination",
        )
        .unwrap();
        assert!(service.rename_branch("fork/main", "taken", true).is_err());
        assert_eq!(
            bare.find_reference("refs/heads/main").unwrap().target(),
            Some(fork_oid)
        );
        assert_eq!(
            bare.find_reference("refs/heads/taken").unwrap().target(),
            Some(origin_oid)
        );
        bare.reference("refs/heads/same-tip", fork_oid, false, "same revision")
            .unwrap();
        assert!(service
            .rename_branch("fork/main", "same-tip", true)
            .is_err());
        assert_eq!(bare.refname_to_id("refs/heads/main").unwrap(), fork_oid);
        assert_eq!(bare.refname_to_id("refs/heads/same-tip").unwrap(), fork_oid);
        service
            .rename_branch("fork/main", "renamed", true)
            .expect("rename should target exact fork ref");

        assert!(bare.find_reference("refs/heads/main").is_err());
        assert_eq!(
            bare.find_reference("refs/heads/renamed").unwrap().target(),
            Some(fork_oid)
        );
        assert_eq!(
            repo.config()
                .unwrap()
                .get_string("branch.fork-source.merge")
                .unwrap(),
            "refs/heads/renamed"
        );

        let repo = Repository::open(temp_repo.path_str()).expect("failed to reopen repo");
        assert_eq!(
            repo.find_reference("refs/remotes/origin/main")
                .expect("origin/main should remain")
                .target(),
            Some(origin_oid)
        );
        assert!(repo
            .find_branch("fork/main", git2::BranchType::Remote)
            .is_err());
        assert_eq!(
            repo.find_reference("refs/remotes/fork/renamed")
                .expect("fork/renamed should exist")
                .target(),
            Some(fork_oid)
        );
    }

    #[test]
    fn merge_branch_into_checks_out_target_and_creates_merge_commit() {
        let (temp_repo, repo) = init_test_repo("merge_branch_clean");
        configure_test_signature(&repo);

        create_branch(&repo, "develop");
        create_branch(&repo, "feature/add-foo");

        checkout_branch_for_setup(&repo, "feature/add-foo");
        write_file(&temp_repo.path, "foo.txt", "foo\n");
        commit_all(&repo, "add foo");

        checkout_branch_for_setup(&repo, "develop");
        write_file(&temp_repo.path, "develop.txt", "develop\n");
        commit_all(&repo, "develop work");

        checkout_branch_for_setup(&repo, "feature/add-foo");

        let mut service = GitService::open(temp_repo.path_str()).expect("failed to open service");
        let outcome = service
            .merge_branch_into("develop", "feature/add-foo")
            .expect("merge should succeed");

        assert!(matches!(outcome, BranchMergeOutcome::Merged(_)));
        assert_eq!(
            service.current_branch_name().as_deref(),
            Some("feature/add-foo")
        );

        let head = service
            .repo
            .head()
            .expect("repo should have head")
            .peel_to_commit()
            .expect("head should point to a commit");
        assert_eq!(
            head.summary(),
            Some("Merge branch 'develop' into feature/add-foo")
        );
        assert_eq!(head.parent_count(), 2);
    }

    #[test]
    fn merge_branch_into_leaves_conflicts_on_checked_out_branch() {
        let (temp_repo, repo) = init_test_repo("merge_branch_conflict");
        configure_test_signature(&repo);

        create_branch(&repo, "develop");
        create_branch(&repo, "feature/add-foo");

        checkout_branch_for_setup(&repo, "feature/add-foo");
        write_file(&temp_repo.path, "tracked.txt", "feature\n");
        commit_all(&repo, "feature edits tracked");

        checkout_branch_for_setup(&repo, "develop");
        write_file(&temp_repo.path, "tracked.txt", "develop\n");
        commit_all(&repo, "develop edits tracked");

        checkout_branch_for_setup(&repo, "feature/add-foo");

        let mut service = GitService::open(temp_repo.path_str()).expect("failed to open service");
        let outcome = service
            .merge_branch_into("develop", "feature/add-foo")
            .expect("merge should report conflict as an outcome");

        assert!(matches!(outcome, BranchMergeOutcome::Conflicted(_)));
        assert_eq!(
            service.current_branch_name().as_deref(),
            Some("feature/add-foo")
        );
        assert_eq!(service.repo.state(), git2::RepositoryState::Merge);

        let dirty = service
            .load_repo(10)
            .dirty
            .expect("conflicted merge should be dirty");
        assert_eq!(dirty.conflicted_files.len(), 1);
        assert_eq!(dirty.conflicted_files[0].path, "tracked.txt");
        let head_hash = service
            .repo
            .head()
            .expect("repo should have head")
            .target()
            .expect("head should point to an oid")
            .to_string();
        let merge_head = fs::read_to_string(service.repo.path().join("MERGE_HEAD"))
            .expect("merge head should exist")
            .trim()
            .to_string();
        assert_eq!(dirty.parent_hashes[0], head_hash);
        assert!(dirty.parent_hashes.iter().any(|hash| hash == &merge_head));
        let resolution = service
            .load_conflict_resolution("tracked.txt")
            .expect("conflict resolution should load");
        assert!(service
            .load_modify_delete_conflict("tracked.txt")
            .expect("modify/delete inspection should succeed")
            .is_none());
        assert_eq!(resolution.blocks.len(), 1);
        assert_eq!(resolution.ours_label, "HEAD");
        assert!(resolution.theirs_label.contains("develop"));

        service
            .save_conflict_resolution("tracked.txt", "resolved\n", resolution.source_hash)
            .expect("saving resolution should stage the file");

        let dirty = service
            .load_repo(10)
            .dirty
            .expect("resolved merge should still have staged changes");
        assert!(dirty.conflicted_files.is_empty());
        assert!(dirty
            .staged_files
            .iter()
            .any(|file| file.path == "tracked.txt"));

        service
            .commit_dirty_changes("Merge branch 'develop' into feature/add-foo", "")
            .expect("resolved merge commit should succeed");
        assert_eq!(service.repo.state(), git2::RepositoryState::Clean);

        let head = service
            .repo
            .head()
            .expect("repo should have head")
            .peel_to_commit()
            .expect("head should point to a commit");
        assert_eq!(head.parent_count(), 2);
    }

    #[test]
    fn load_modify_delete_conflict_detects_modified_deleted_file() {
        let (_temp_repo, service) = service_with_modify_delete_conflict("modify_delete_detect");

        let conflict = service
            .load_modify_delete_conflict("tracked.txt")
            .expect("modify/delete inspection should succeed")
            .expect("tracked.txt should be a modify/delete conflict");

        assert_eq!(conflict.file_path, "tracked.txt");
        assert!(service
            .load_modify_delete_conflict("missing.txt")
            .expect("missing path inspection should succeed")
            .is_none());
    }

    #[test]
    fn resolve_modify_delete_conflict_can_keep_modified_version() {
        let (temp_repo, mut service) =
            service_with_modify_delete_conflict("modify_delete_keep_modified");

        service
            .resolve_modify_delete_conflict("tracked.txt", ModifyDeleteConflictChoice::KeepModified)
            .expect("keep modified should resolve conflict");

        assert_no_index_conflicts(&service);
        assert_eq!(
            fs::read_to_string(temp_repo.path.join("tracked.txt")).expect("file should exist"),
            "modified\n"
        );
    }

    #[test]
    fn resolve_modify_delete_conflict_can_delete_file() {
        let (temp_repo, mut service) =
            service_with_modify_delete_conflict("modify_delete_delete_file");

        service
            .resolve_modify_delete_conflict("tracked.txt", ModifyDeleteConflictChoice::DeleteFile)
            .expect("delete should resolve conflict");

        assert_no_index_conflicts(&service);
        assert!(!temp_repo.path.join("tracked.txt").exists());
    }

    #[test]
    fn resolve_modify_delete_conflict_can_keep_base_version() {
        let (temp_repo, mut service) =
            service_with_modify_delete_conflict("modify_delete_keep_base");

        let split = process::spawn_git_command(
            temp_repo.path_str(),
            &["update-index", "--split-index"],
            "enable split index",
        )
        .unwrap();
        assert!(split.status.success());
        assert!(service
            .load_modify_delete_conflict("tracked.txt")
            .unwrap()
            .is_some());
        service
            .resolve_modify_delete_conflict("tracked.txt", ModifyDeleteConflictChoice::KeepBase)
            .expect("keep base should resolve conflict");

        let unmerged = process::spawn_git_command(
            temp_repo.path_str(),
            &["ls-files", "-u"],
            "check resolved index",
        )
        .unwrap();
        assert!(unmerged.status.success() && unmerged.stdout.is_empty());
        assert_eq!(
            fs::read_to_string(temp_repo.path.join("tracked.txt")).expect("file should exist"),
            "base\n"
        );
    }

    #[test]
    fn abort_merge_cleans_conflicted_merge_state() {
        let (temp_repo, repo) = init_test_repo("abort_merge_conflict");
        configure_test_signature(&repo);

        create_branch(&repo, "develop");
        create_branch(&repo, "feature/add-foo");

        checkout_branch_for_setup(&repo, "feature/add-foo");
        write_file(&temp_repo.path, "tracked.txt", "feature\n");
        commit_all(&repo, "feature edits tracked");

        checkout_branch_for_setup(&repo, "develop");
        write_file(&temp_repo.path, "tracked.txt", "develop\n");
        commit_all(&repo, "develop edits tracked");

        checkout_branch_for_setup(&repo, "feature/add-foo");

        let mut service = GitService::open(temp_repo.path_str()).expect("failed to open service");
        let outcome = service
            .merge_branch_into("develop", "feature/add-foo")
            .expect("merge should report conflict as an outcome");
        assert!(matches!(outcome, BranchMergeOutcome::Conflicted(_)));
        assert_eq!(service.repo.state(), git2::RepositoryState::Merge);

        service.abort_merge().expect("abort merge should succeed");

        assert_eq!(service.repo.state(), git2::RepositoryState::Clean);
        assert!(
            service.load_repo(10).dirty.is_none(),
            "aborted merge should leave no dirty snapshot"
        );
        assert_eq!(
            service.current_branch_name().as_deref(),
            Some("feature/add-foo")
        );
        assert_eq!(
            fs::read_to_string(temp_repo.path.join("tracked.txt"))
                .expect("failed to read tracked file"),
            "feature\n"
        );
    }

    #[test]
    fn load_repo_reports_when_more_commits_exist_beyond_limit() {
        let (temp_repo, repo) = init_test_repo("load_repo_paged");
        write_file(&temp_repo.path, "tracked.txt", "second\n");
        commit_all(&repo, "second");
        write_file(&temp_repo.path, "tracked.txt", "third\n");
        commit_all(&repo, "third");

        let service = GitService::open(temp_repo.path_str()).expect("failed to open service");

        let partial = service.load_repo(2);
        assert_eq!(partial.commits.len(), 2);
        assert!(partial.has_more_commits);

        let full = service.load_repo(10);
        assert_eq!(full.commits.len(), 3);
        assert!(!full.has_more_commits);
    }

    #[test]
    fn load_repo_reports_staged_and_unstaged_dirty_files() {
        let (temp_repo, repo) = init_test_repo("load_repo_dirty");
        write_file(&temp_repo.path, "staged.txt", "staged\n");
        let mut index = repo.index().expect("failed to open index");
        index
            .add_path(Path::new("staged.txt"))
            .expect("failed to stage file");
        index.write().expect("failed to write index");

        write_file(&temp_repo.path, "tracked.txt", "modified\n");
        write_file(&temp_repo.path, "untracked.txt", "untracked\n");

        let service = GitService::open(temp_repo.path_str()).expect("failed to open service");
        let snapshot = service.load_repo(10);
        let dirty = snapshot.dirty.expect("dirty snapshot should be present");

        assert_eq!(dirty.staged_files.len(), 1);
        assert_eq!(dirty.staged_files[0].path, "staged.txt");
        assert!(dirty
            .unstaged_files
            .iter()
            .any(|file| file.path == "tracked.txt"));
        assert!(dirty
            .unstaged_files
            .iter()
            .any(|file| file.path == "untracked.txt"));
    }

    #[test]
    fn stage_file_moves_only_the_selected_dirty_file_into_the_index() {
        let (temp_repo, _repo) = init_test_repo("stage_file");
        write_file(&temp_repo.path, "selected.txt", "selected\n");
        write_file(&temp_repo.path, "kept.txt", "kept\n");

        let mut service = GitService::open(temp_repo.path_str()).expect("failed to open service");
        service
            .stage_file("selected.txt")
            .expect("staging one file should succeed");

        let snapshot = service.load_repo(10);
        let dirty = snapshot.dirty.expect("dirty snapshot should be present");

        assert!(dirty
            .staged_files
            .iter()
            .any(|file| file.path == "selected.txt"));
        assert!(dirty
            .unstaged_files
            .iter()
            .any(|file| file.path == "kept.txt"));
        assert!(!dirty
            .unstaged_files
            .iter()
            .any(|file| file.path == "selected.txt"));
    }

    #[test]
    fn stage_files_moves_only_selected_dirty_files_into_the_index() {
        let (temp_repo, _repo) = init_test_repo("stage_files");
        write_file(&temp_repo.path, "one.txt", "one\n");
        write_file(&temp_repo.path, "two.txt", "two\n");
        write_file(&temp_repo.path, "kept.txt", "kept\n");

        let mut service = GitService::open(temp_repo.path_str()).expect("failed to open service");
        service
            .stage_files(&["one.txt".to_string(), "two.txt".to_string()])
            .expect("staging selected files should succeed");

        let snapshot = service.load_repo(10);
        let dirty = snapshot.dirty.expect("dirty snapshot should be present");

        assert!(dirty.staged_files.iter().any(|file| file.path == "one.txt"));
        assert!(dirty.staged_files.iter().any(|file| file.path == "two.txt"));
        assert!(dirty
            .unstaged_files
            .iter()
            .any(|file| file.path == "kept.txt"));
    }

    #[test]
    fn stage_all_dirty_changes_moves_every_dirty_file_into_the_index() {
        let (temp_repo, _repo) = init_test_repo("stage_all_dirty");
        write_file(&temp_repo.path, "tracked.txt", "modified\n");
        write_file(&temp_repo.path, "untracked.txt", "new\n");

        let mut service = GitService::open(temp_repo.path_str()).expect("failed to open service");
        service
            .stage_all_dirty_changes()
            .expect("staging all changes should succeed");

        let snapshot = service.load_repo(10);
        let dirty = snapshot.dirty.expect("dirty snapshot should be present");

        assert!(dirty.unstaged_files.is_empty());
        assert!(dirty
            .staged_files
            .iter()
            .any(|file| file.path == "tracked.txt"));
        assert!(dirty
            .staged_files
            .iter()
            .any(|file| file.path == "untracked.txt"));
    }

    #[test]
    fn unstage_file_moves_only_the_selected_staged_file_out_of_the_index() {
        let (temp_repo, _repo) = init_test_repo("unstage_file");
        write_file(&temp_repo.path, "selected.txt", "selected\n");
        write_file(&temp_repo.path, "kept.txt", "kept\n");

        let mut service = GitService::open(temp_repo.path_str()).expect("failed to open service");
        service
            .stage_all_dirty_changes()
            .expect("staging all changes should succeed");
        service
            .unstage_file("selected.txt")
            .expect("unstaging one file should succeed");

        let snapshot = service.load_repo(10);
        let dirty = snapshot.dirty.expect("dirty snapshot should be present");

        assert!(dirty
            .staged_files
            .iter()
            .any(|file| file.path == "kept.txt"));
        assert!(!dirty
            .staged_files
            .iter()
            .any(|file| file.path == "selected.txt"));
        assert!(dirty
            .unstaged_files
            .iter()
            .any(|file| file.path == "selected.txt"));
    }

    #[test]
    fn unstage_files_moves_only_selected_staged_files_out_of_the_index() {
        let (temp_repo, _repo) = init_test_repo("unstage_files");
        write_file(&temp_repo.path, "one.txt", "one\n");
        write_file(&temp_repo.path, "two.txt", "two\n");
        write_file(&temp_repo.path, "kept.txt", "kept\n");

        let mut service = GitService::open(temp_repo.path_str()).expect("failed to open service");
        service
            .stage_all_dirty_changes()
            .expect("staging all changes should succeed");
        service
            .unstage_files(&["one.txt".to_string(), "two.txt".to_string()])
            .expect("unstaging selected files should succeed");

        let snapshot = service.load_repo(10);
        let dirty = snapshot.dirty.expect("dirty snapshot should be present");

        assert!(dirty
            .staged_files
            .iter()
            .any(|file| file.path == "kept.txt"));
        assert!(!dirty.staged_files.iter().any(|file| file.path == "one.txt"));
        assert!(!dirty.staged_files.iter().any(|file| file.path == "two.txt"));
        assert!(dirty
            .unstaged_files
            .iter()
            .any(|file| file.path == "one.txt"));
        assert!(dirty
            .unstaged_files
            .iter()
            .any(|file| file.path == "two.txt"));
    }

    #[test]
    fn unstage_all_dirty_changes_moves_every_staged_file_out_of_the_index() {
        let (temp_repo, _repo) = init_test_repo("unstage_all_dirty");
        write_file(&temp_repo.path, "tracked.txt", "modified\n");
        write_file(&temp_repo.path, "untracked.txt", "new\n");

        let mut service = GitService::open(temp_repo.path_str()).expect("failed to open service");
        service
            .stage_all_dirty_changes()
            .expect("staging all changes should succeed");
        service
            .unstage_all_dirty_changes()
            .expect("unstaging all changes should succeed");

        let snapshot = service.load_repo(10);
        let dirty = snapshot.dirty.expect("dirty snapshot should be present");

        assert!(dirty.staged_files.is_empty());
        assert!(dirty
            .unstaged_files
            .iter()
            .any(|file| file.path == "tracked.txt"));
        assert!(dirty
            .unstaged_files
            .iter()
            .any(|file| file.path == "untracked.txt"));
    }

    #[test]
    fn commit_dirty_changes_requires_staged_files() {
        let (temp_repo, repo) = init_test_repo("commit_dirty_requires_staged");
        configure_test_signature(&repo);
        write_file(&temp_repo.path, "tracked.txt", "modified\n");

        let mut service = GitService::open(temp_repo.path_str()).expect("failed to open service");
        let err = service
            .commit_dirty_changes("commit dirty", "details")
            .expect_err("commit should require staged files");

        assert_eq!(
            err.to_string(),
            "there are no staged changes to commit".to_string()
        );
    }

    #[test]
    fn commit_dirty_changes_commits_only_staged_changes() {
        let (temp_repo, repo) = init_test_repo("commit_dirty");
        configure_test_signature(&repo);
        write_file(&temp_repo.path, "staged.txt", "staged\n");
        write_file(&temp_repo.path, "untracked.txt", "untracked\n");
        write_file(&temp_repo.path, "tracked.txt", "modified\n");

        let mut service = GitService::open(temp_repo.path_str()).expect("failed to open service");
        service
            .stage_file("staged.txt")
            .expect("staging one file should succeed");
        service
            .commit_dirty_changes("commit dirty", "details")
            .expect("commit should succeed");

        let head = service
            .repo
            .head()
            .expect("repo should have head")
            .peel_to_commit()
            .expect("head should point to a commit");
        assert_eq!(head.summary(), Some("commit dirty"));
        assert_eq!(head.body(), Some("details"));
        let tree = head.tree().expect("head should have a tree");
        assert!(tree.get_path(Path::new("staged.txt")).is_ok());
        assert!(tree.get_path(Path::new("untracked.txt")).is_err());

        let dirty = service
            .load_repo(10)
            .dirty
            .expect("unstaged changes should remain after committing staged files");
        assert!(dirty.staged_files.is_empty());
        assert!(dirty
            .unstaged_files
            .iter()
            .any(|file| file.path == "tracked.txt"));
        assert!(dirty
            .unstaged_files
            .iter()
            .any(|file| file.path == "untracked.txt"));
    }
    #[test]
    fn reset_keeps_the_shown_branch_and_tip_through_dispatch() {
        let (temp, repo) = init_test_repo("bound_reset");
        let mut service = GitService::open(temp.path_str()).unwrap();
        let base = repo.head().unwrap().target().unwrap().to_string();
        let current = service.current_branch_name().unwrap();
        let source = ResetSource {
            branch: current.clone(),
            head: Some(base.clone()),
        };
        create_branch(&repo, "release");
        service.checkout_branch("release").unwrap();
        write_file(&temp.path, "tracked.txt", "release draft");
        for mode in [ResetMode::Hard, ResetMode::Mixed, ResetMode::Soft] {
            assert!(service
                .reset_current_branch_to_commit(&base, mode, Some(&source))
                .is_err());
        }
        assert_eq!(
            fs::read(temp.path.join("tracked.txt")).unwrap(),
            b"release draft"
        );
        service.checkout_branch(&current).unwrap();
        let newer = commit_all(&repo, "new work on the same branch").to_string();
        assert!(service
            .reset_current_branch_to_commit(&base, ResetMode::Hard, Some(&source))
            .is_err());
        let shown = ResetSource {
            branch: current,
            head: Some(newer),
        };
        let lock = repo.path().join("HEAD.lock");
        fs::write(&lock, "busy").unwrap();
        write_file(&temp.path, "tracked.txt", "main draft");
        assert!(service
            .reset_current_branch_to_commit(&base, ResetMode::Hard, Some(&shown))
            .is_err());
        assert_eq!(
            fs::read(temp.path.join("tracked.txt")).unwrap(),
            b"main draft"
        );
        fs::remove_file(lock).unwrap();
        service
            .reset_current_branch_to_commit(&base, ResetMode::Hard, Some(&shown))
            .unwrap();
        assert_eq!(fs::read(temp.path.join("tracked.txt")).unwrap(), b"base\n");
    }

    #[test]
    fn resetting_other_branch_preserves_index_and_working_tree() {
        let (temp, repo) = init_test_repo("audit_remote_reset");
        configure_test_signature(&repo);
        let main = repo.head().unwrap().shorthand().unwrap().to_owned();
        create_remote_tracking_branch(&repo, "origin/topic");
        create_branch(&repo, "topic");
        checkout_branch_for_setup(&repo, "topic");
        write_file(&temp.path, "topic-only", "topic\n");
        commit_all(&repo, "topic ahead of remote");
        checkout_branch_for_setup(&repo, &main);
        let mut service = GitService::open(temp.path_str()).unwrap();
        write_file(&temp.path, "tracked.txt", "uncommitted staged draft\n");
        service.stage_file("tracked.txt").unwrap();
        write_file(&temp.path, "tracked.txt", "uncommitted working draft\n");
        assert!(matches!(
            service.checkout_remote_branch("origin/topic").unwrap(),
            RemoteCheckoutOutcome::LocalBranchConflict { .. }
        ));
        service
            .reset_branch_to_remote_and_checkout("topic", "origin/topic")
            .unwrap();
        let data = fs::read_to_string(temp.path.join("tracked.txt")).unwrap();
        let index = git2::Repository::open(temp.path_str())
            .unwrap()
            .index()
            .unwrap();
        let indexed = index.get_path(Path::new("tracked.txt"), 0).unwrap();
        assert_eq!(data, "uncommitted working draft\n");
        assert_eq!(
            repo.find_blob(indexed.id).unwrap().content(),
            b"uncommitted staged draft\n"
        );
        assert!(stashes::load_stashes(&service).is_empty());
    }
    #[test]
    fn fast_forward_with_a_locked_destination_preserves_the_original_index_and_tree() {
        let (temp, repo) = init_test_repo("ff_locked");
        let branch = repo.head().unwrap().shorthand().unwrap().to_owned();
        create_branch(&repo, "topic");
        checkout_branch_for_setup(&repo, "topic");
        write_file(&temp.path, "tracked.txt", "topic");
        commit_all(&repo, "topic");
        checkout_branch_for_setup(&repo, &branch);
        let mut service = GitService::open(temp.path_str()).unwrap();
        let before = repo.head().unwrap().target();
        let mut writer = repo.transaction().unwrap();
        writer.lock_ref(&format!("refs/heads/{branch}")).unwrap();
        assert!(service
            .fast_forward_branch_to_branch(&branch, "topic")
            .is_err());
        assert_eq!(repo.head().unwrap().target(), before);
        assert!(service.load_dirty_snapshot().is_none());
        assert_eq!(fs::read(temp.path.join("tracked.txt")).unwrap(), b"base\n");
    }

    #[test]
    fn switching_branches_respects_checkout_encoding_and_sparse_exclusions() {
        let (temp, repo) = init_test_repo("checkout_git_filters");
        configure_test_signature(&repo);
        let git = |args: &[&str]| {
            let result = std::process::Command::new("git")
                .current_dir(&temp.path)
                .args(args)
                .output()
                .unwrap();
            assert!(
                result.status.success(),
                "{}",
                String::from_utf8_lossy(&result.stderr)
            );
            result.stdout
        };
        let branch = repo.head().unwrap().shorthand().unwrap().to_owned();
        git(&["switch", "-c", "topic"]);
        write_file(
            &temp.path,
            ".gitattributes",
            "include/*.utf16 text working-tree-encoding=UTF-16\n",
        );
        write_file(&temp.path, "omit/file", "excluded");
        fs::create_dir(temp.path.join("include")).unwrap();
        let original: Vec<u8> = [0xfeff]
            .into_iter()
            .chain("hello\n".encode_utf16())
            .flat_map(u16::to_le_bytes)
            .collect();
        fs::write(temp.path.join("include/file.utf16"), &original).unwrap();
        git(&["add", "-A"]);
        git(&["commit", "-qm", "topic"]);
        git(&["switch", &branch]);
        git(&["sparse-checkout", "set", "include"]);
        let mut service = GitService::open(temp.path_str()).unwrap();
        service.checkout_branch("topic").unwrap();
        assert_eq!(
            fs::read(temp.path.join("include/file.utf16")).unwrap(),
            original
        );
        assert!(!temp.path.join("omit/file").exists());
        assert_eq!(git(&["ls-files", "-t", "omit/file"]), b"S omit/file\n");
        assert!(git(&["status", "--porcelain"]).is_empty());
    }

    #[test]
    fn slash_named_remote_preserves_its_owner_and_actual_branch_name() {
        let (temp, repo) = init_test_repo("nested_remote_name");
        let remote = init_bare_test_repo("nested_remote_server").0;
        add_remote(&repo, "team/upstream", remote.path_str());
        push_refspec(&repo, "team/upstream", "HEAD:refs/heads/feature");
        fetch_remote(&repo, "team/upstream");
        let mut service = GitService::open(temp.path_str()).unwrap();
        let refs = service.load_repo(10).refs;
        assert!(refs
            .iter()
            .any(|r| r.name == "feature" && r.remote_name.as_deref() == Some("team/upstream")));
        service
            .checkout_remote_branch("team/upstream/feature")
            .unwrap();
        assert_eq!(service.current_branch_name().as_deref(), Some("feature"));
    }
}
