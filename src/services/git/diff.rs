use git2::Repository;

use crate::core::{ChangeKind, ChangedFile};
use crate::services::git_error::GitError;
use crate::services::WorkingTreeDiffResult;

use super::effective_trees::EffectiveTrees;
use super::helpers::wrap_git2_error;
use super::{CommitDiffResult, MergedCommitDiffResult};

pub(super) fn load_merged_commit_file_diff(
    repo_path: &str,
    hashes: &[String],
    file_path: &str,
) -> Result<WorkingTreeDiffResult, GitError> {
    if hashes.len() < 2 {
        if let Some(hash) = hashes.first() {
            return super::working_tree_diff::load_commit_file_diff_standalone(
                repo_path, hash, file_path,
            );
        }
        return Err(GitError::Other("no commits selected".to_string()));
    }

    let repo = Repository::open(repo_path).map_err(|e| wrap_git2_error("open repo", e))?;

    // hashes[0] = newest commit, hashes[last] = oldest commit
    // Diff: oldest commit's parent tree → newest commit's tree for the specified file
    let newest_oid = parse_oid(&hashes[0])?;
    let view = EffectiveTrees::new(&repo)?;
    let repo = view.repo();
    let newest_commit = view.replacements.commit(repo, newest_oid)?;
    let newest_tree = Some(view.tree(newest_commit.tree_id())?);

    let oldest_oid = parse_oid(hashes.last().unwrap())?;
    let oldest_commit = view.replacements.commit(repo, oldest_oid)?;
    let oldest_parent_tree = view.parent_tree(&oldest_commit, 0)?;

    super::working_tree_diff::history_file_diff(
        repo,
        oldest_parent_tree.as_ref(),
        newest_tree.as_ref(),
        file_path,
    )
}

fn parse_oid(hash: &str) -> Result<git2::Oid, GitError> {
    git2::Oid::from_str(hash).map_err(|e| GitError::Other(format!("invalid commit hash: {e}")))
}

fn tree_changes<'repo>(
    repo: &'repo Repository,
    old: Option<&git2::Tree>,
    new: Option<&git2::Tree>,
) -> Result<git2::Diff<'repo>, GitError> {
    let mut opts = git2::DiffOptions::new();
    opts.include_typechange(true);
    let mut diff = repo
        .diff_tree_to_tree(old, new, Some(&mut opts))
        .map_err(|e| wrap_git2_error("compare commit trees", e))?;
    diff.find_similar(None)
        .map_err(|e| wrap_git2_error("detect renamed files", e))?;
    Ok(diff)
}

pub(super) fn history_old_path(
    repo: &Repository,
    old: Option<&git2::Tree>,
    new: Option<&git2::Tree>,
    path: &str,
) -> Result<String, GitError> {
    let native = super::paths::native(path);
    if old.is_some_and(|tree| tree.get_path(&native).is_err())
        && new.is_some_and(|tree| tree.get_path(&native).is_ok())
    {
        for delta in tree_changes(repo, old, new)?.deltas() {
            if delta.status() == git2::Delta::Renamed
                && delta.new_file().path() == Some(native.as_path())
            {
                if let Some(from) = delta.old_file().path() {
                    return Ok(super::paths::display(from));
                }
            }
        }
    }
    Ok(path.to_owned())
}

pub(super) fn load_merged_commit_diff(
    repo_path: &str,
    hashes: &[String],
) -> Result<MergedCommitDiffResult, GitError> {
    let (Some(newest_hash), Some(oldest_hash)) = (hashes.first(), hashes.last()) else {
        return Err(GitError::Other("no commits selected".to_string()));
    };

    let repo = Repository::open(repo_path).map_err(|e| wrap_git2_error("open repo", e))?;

    // Net diff: oldest commit's parent tree → newest commit's tree. Git gives us
    // the correct final status per path (e.g. add-then-delete collapses to nothing,
    // modify-then-delete shows as Deleted) and omits no-op paths automatically.
    let newest_oid = parse_oid(newest_hash)?;
    let view = EffectiveTrees::new(&repo)?;
    let repo = view.repo();
    let newest_commit = view.replacements.commit(repo, newest_oid)?;
    let newest_tree = Some(view.tree(newest_commit.tree_id())?);

    let oldest_oid = parse_oid(oldest_hash)?;
    let oldest_commit = view.replacements.commit(repo, oldest_oid)?;
    let oldest_parent_tree = view.parent_tree(&oldest_commit, 0)?;

    let mut stats = DiffStats::default();
    stats.add_diff(&tree_changes(
        repo,
        oldest_parent_tree.as_ref(),
        newest_tree.as_ref(),
    )?);
    let (modified_count, added_count, deleted_count, files) = stats.finish();

    Ok(MergedCommitDiffResult {
        hashes: hashes.to_vec(),
        modified_count,
        added_count,
        deleted_count,
        files,
    })
}

pub(super) fn load_commit_diff(
    repo_path: &str,
    commit_idx: usize,
    hash: &str,
) -> Result<CommitDiffResult, GitError> {
    let span = crate::perf::Span::new("git.commit_diff_stats_load")
        .field("repo", repo_path)
        .field("commit_idx", commit_idx)
        .field("hash", hash);
    let repo = Repository::open(repo_path).map_err(|e| wrap_git2_error("open repo", e))?;
    let oid = parse_oid(hash)?;
    let view = EffectiveTrees::new(&repo)?;
    let repo = view.repo();
    let commit = view.replacements.commit(repo, oid)?;
    let (modified_count, added_count, deleted_count, files) = diff_stats(&view, oid, &commit)?;
    span.finish_with("files", files.len());
    Ok(CommitDiffResult {
        commit_idx,
        hash: hash.to_string(),
        modified_count,
        added_count,
        deleted_count,
        files,
    })
}

fn diff_stats(
    view: &EffectiveTrees,
    oid: git2::Oid,
    commit: &git2::Commit,
) -> Result<(u32, u32, u32, Vec<ChangedFile>), GitError> {
    let repo = view.repo();
    let tree = view.tree(commit.tree_id())?;
    let parent_tree = view.parent_tree(commit, 0)?;
    let mut stats = DiffStats::default();
    stats.add_diff(&tree_changes(repo, parent_tree.as_ref(), Some(&tree))?);

    if is_current_stash_commit(repo, oid) {
        if let Some(untracked_tree) = view.parent_tree(commit, 2)? {
            if let Ok(untracked_diff) = repo.diff_tree_to_tree(None, Some(&untracked_tree), None) {
                let present: std::collections::HashSet<_> =
                    stats.files.iter().map(|f| f.path.clone()).collect();
                for delta in untracked_diff.deltas() {
                    if delta
                        .new_file()
                        .path()
                        .is_some_and(|path| !present.contains(&super::paths::display(path)))
                    {
                        stats.add_delta(delta);
                    }
                }
            }
        }
    }

    Ok(stats.finish())
}

#[derive(Default)]
struct DiffStats {
    modified_count: u32,
    added_count: u32,
    deleted_count: u32,
    files: Vec<ChangedFile>,
}

impl DiffStats {
    fn add_diff(&mut self, diff: &git2::Diff<'_>) {
        for delta in diff.deltas() {
            self.add_delta(delta);
        }
    }

    fn add_delta(&mut self, delta: git2::DiffDelta<'_>) {
        let path = delta
            .new_file()
            .path()
            .or_else(|| delta.old_file().path())
            .map(super::paths::display)
            .unwrap_or_default();

        let kind = match delta.status() {
            git2::Delta::Renamed => ChangeKind::Renamed,
            git2::Delta::Added | git2::Delta::Copied => {
                self.added_count += 1;
                ChangeKind::Added
            }
            git2::Delta::Deleted => {
                self.deleted_count += 1;
                ChangeKind::Deleted
            }
            _ => {
                self.modified_count += 1;
                ChangeKind::Modified
            }
        };
        self.files.push(ChangedFile { path, kind });
    }

    fn finish(mut self) -> (u32, u32, u32, Vec<ChangedFile>) {
        self.files.sort_by(|a, b| a.path.cmp(&b.path));
        (
            self.modified_count,
            self.added_count,
            self.deleted_count,
            self.files,
        )
    }
}

pub(super) fn is_current_stash_commit(repo: &Repository, oid: git2::Oid) -> bool {
    repo.reflog("refs/stash")
        .ok()
        .is_some_and(|reflog| reflog.iter().any(|entry| entry.id_new() == oid))
}

#[cfg(test)]
mod tests {
    use std::{fs, path::Path};

    use super::load_commit_diff;
    use crate::{
        core::ChangeKind,
        services::{
            test_support::{commit_all, configure_test_signature, init_test_repo, write_file},
            GitService,
        },
    };

    fn kind_for(files: &[crate::core::ChangedFile], path: &str) -> Option<ChangeKind> {
        files
            .iter()
            .find(|file| file.path == path)
            .map(|file| file.kind.clone())
    }

    #[cfg(unix)]
    #[test]
    fn history_shows_one_row_per_type_change_and_uses_both_rename_paths() {
        let (temp, repo) = init_test_repo("history_file_kinds");
        write_file(&temp.path, "old", "keep this content");
        write_file(&temp.path, "type", "ordinary file");
        commit_all(&repo, "before");
        fs::rename(temp.path.join("old"), temp.path.join("new")).unwrap();
        fs::remove_file(temp.path.join("type")).unwrap();
        std::os::unix::fs::symlink("target", temp.path.join("type")).unwrap();
        let change = commit_all(&repo, "rename and replace").to_string();
        write_file(&temp.path, "later", "later");
        let later = commit_all(&repo, "later").to_string();
        let hashes = [later, change.clone()];
        let diff = load_commit_diff(temp.path_str(), 0, &change).unwrap();
        let range = super::load_merged_commit_diff(temp.path_str(), &hashes).unwrap();
        for files in [&diff.files, &range.files] {
            assert_eq!(files.iter().filter(|f| f.path == "type").count(), 1);
            assert_eq!(kind_for(files, "type"), Some(ChangeKind::Modified));
            assert_eq!(kind_for(files, "new"), Some(ChangeKind::Renamed));
            assert_eq!(kind_for(files, "old"), None);
        }
        let service = GitService::open(temp.path_str()).unwrap();
        for patch in [
            service.load_commit_file_diff(&change, "new").unwrap(),
            super::load_merged_commit_file_diff(temp.path_str(), &hashes, "new").unwrap(),
        ] {
            assert_eq!(patch.lines.len(), 1);
            assert_eq!(patch.lines[0].content, "Renamed from old");
            assert_eq!(patch.old_file_content.as_deref(), Some("keep this content"));
            assert_eq!(patch.new_file_content, patch.old_file_content);
        }
        use super::super::media_diff::{load_commit_media_sources, load_merged_media_sources};
        use crate::services::media::MediaKind;
        for sources in [
            load_commit_media_sources(&repo, &change, "new", MediaKind::Image).unwrap(),
            load_merged_media_sources(temp.path_str(), &hashes, "new", MediaKind::Image).unwrap(),
        ] {
            assert!(!sources.old.is_missing());
            assert!(!sources.new.is_missing());
        }
        repo.config()
            .unwrap()
            .set_bool("diff.renames", false)
            .unwrap();
        let diff = load_commit_diff(temp.path_str(), 0, &change).unwrap();
        assert_eq!(kind_for(&diff.files, "old"), Some(ChangeKind::Deleted));
        assert_eq!(kind_for(&diff.files, "new"), Some(ChangeKind::Added));
    }

    #[test]
    fn nested_tree_and_blob_replacements_match_git_for_history_and_reset() {
        use super::super::{media_diff::load_commit_media_sources, process::spawn_git_command};
        use crate::services::media::MediaKind;
        let (temp, repo) = init_test_repo("replaced_tree_and_blob");
        write_file(&temp.path, "nested/original", "original");
        let commit = commit_all(&repo, "add subtree");
        let git = |args: &[&str]| {
            let out = spawn_git_command(temp.path_str(), args, "fixture").unwrap();
            assert!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
            String::from_utf8(out.stdout).unwrap().trim_end().to_owned()
        };
        let original_tree = git(&["rev-parse", "HEAD:nested"]);
        let logical_blob = repo.blob(b"logical blob").unwrap();
        let physical_blob = repo.blob(b"replacement contents").unwrap();
        let mut builder = repo.treebuilder(None).unwrap();
        builder.insert("added", logical_blob, 0o100644).unwrap();
        let replaced_tree = builder.write().unwrap();
        git(&["replace", &original_tree, &replaced_tree.to_string()]);
        git(&[
            "replace",
            &logical_blob.to_string(),
            &physical_blob.to_string(),
        ]);
        git(&["reset", "--hard", "HEAD"]);
        let file = "nested/added";
        let expected = git(&["show", "HEAD:nested/added"]);
        let before = git(&["count-objects", "-v"]);
        let mut service = GitService::open(temp.path_str()).unwrap();
        let hash = commit.to_string();
        let diff = load_commit_diff(temp.path_str(), 0, &hash).unwrap();
        assert_eq!(kind_for(&diff.files, file), Some(ChangeKind::Added));
        let patch = service.load_commit_file_diff(&hash, file).unwrap();
        assert_eq!(patch.new_file_content.as_deref(), Some(expected.as_str()));
        let media = load_commit_media_sources(&repo, &hash, file, MediaKind::Image).unwrap();
        assert_eq!(&*media.new.read_bytes().unwrap(), expected.as_bytes());
        assert_eq!(git(&["count-objects", "-v"]), before);
        write_file(&temp.path, file, "edited");
        service.discard_file(file).unwrap();
        assert_eq!(fs::read_to_string(temp.path.join(file)).unwrap(), expected);
        assert_eq!(
            git(&["rev-parse", ":nested/added"]),
            logical_blob.to_string()
        );
    }

    #[test]
    fn stash_replacement_is_listed_once_with_its_net_change() {
        let (temp, repo) = init_test_repo("stash_replacement_diff");
        configure_test_signature(&repo);
        let mut index = repo.index().unwrap();
        index.remove_path(Path::new("tracked.txt")).unwrap();
        index.write().unwrap();
        write_file(&temp.path, "tracked.txt", "replacement");
        let mut service = GitService::open(temp.path_str()).unwrap();
        service.create_stash(None).unwrap();
        let id = repo.refname_to_id("refs/stash").unwrap().to_string();
        let diff = load_commit_diff(temp.path_str(), 0, &id).unwrap();
        assert_eq!(diff.files.len(), 1);
        assert_eq!(
            kind_for(&diff.files, "tracked.txt"),
            Some(ChangeKind::Modified)
        );
        assert_eq!(
            (diff.modified_count, diff.added_count, diff.deleted_count),
            (1, 0, 0)
        );
    }

    #[test]
    fn stash_diff_includes_tracked_and_untracked_file_kinds() {
        let (temp_repo, repo) = init_test_repo("stash_diff_file_kinds");
        configure_test_signature(&repo);
        write_file(&temp_repo.path, "deleted.txt", "delete me\n");
        commit_all(&repo, "add deleted fixture");

        write_file(&temp_repo.path, "tracked.txt", "changed\n");
        fs::remove_file(temp_repo.path.join("deleted.txt")).expect("failed to delete fixture");
        write_file(&temp_repo.path, "staged_added.txt", "staged\n");
        write_file(&temp_repo.path, "untracked.txt", "untracked\n");
        let mut index = repo.index().expect("failed to open index");
        index
            .add_path(Path::new("staged_added.txt"))
            .expect("failed to stage added file");
        index.write().expect("failed to write index");

        let mut service = GitService::open(temp_repo.path_str()).expect("failed to open service");
        service.create_stash(None).expect("failed to create stash");
        let stash = service
            .load_repo(super::super::COMMIT_LOAD_LIMIT)
            .stashes
            .into_iter()
            .next()
            .expect("stash should exist");

        let result =
            load_commit_diff(temp_repo.path_str(), 0, &stash.hash).expect("stash diff loads");

        assert_eq!(result.modified_count, 1);
        assert_eq!(result.added_count, 2);
        assert_eq!(result.deleted_count, 1);
        assert_eq!(
            kind_for(&result.files, "tracked.txt"),
            Some(ChangeKind::Modified)
        );
        assert_eq!(
            kind_for(&result.files, "deleted.txt"),
            Some(ChangeKind::Deleted)
        );
        assert_eq!(
            kind_for(&result.files, "staged_added.txt"),
            Some(ChangeKind::Added)
        );
        assert_eq!(
            kind_for(&result.files, "untracked.txt"),
            Some(ChangeKind::Added)
        );
    }
}
