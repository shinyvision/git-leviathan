use git2::{Oid, RepositoryState, Status, StatusEntry, StatusOptions, StatusShow};
#[cfg(test)]
use std::path::Path;

use crate::{
    core::{ChangeKind, ChangedFile, WorkingTreeOperation},
    services::{git_error::GitError, DirtySnapshot},
};

use super::helpers::{command_dir, process_output_detail, wrap_git2_error};
use super::process::{spawn_git_command, spawn_program};
use super::rebase;
use super::GitService;

pub(super) fn load_dirty_snapshot(service: &GitService) -> Option<DirtySnapshot> {
    let mut options = StatusOptions::new();
    options
        .show(StatusShow::IndexAndWorkdir)
        .include_untracked(true)
        .recurse_untracked_dirs(true)
        .renames_head_to_index(true)
        .renames_index_to_workdir(true);

    let statuses = service.repo.statuses(Some(&mut options)).ok()?;
    let mut conflicted_files = Vec::new();
    let mut staged_files = Vec::new();
    let mut unstaged_files = Vec::new();

    for entry in statuses.iter() {
        let status = entry.status();
        if status.is_conflicted() {
            conflicted_files.push(ChangedFile {
                path: status_path(&entry, StatusShow::IndexAndWorkdir),
                kind: ChangeKind::Modified,
            });
            continue;
        }
        if let Some(kind) = staged_change_kind(status) {
            staged_files.push(ChangedFile {
                path: status_path(&entry, StatusShow::Index),
                kind,
            });
        }
        if let Some(kind) = unstaged_change_kind(status) {
            unstaged_files.push(ChangedFile {
                path: status_path(&entry, StatusShow::Workdir),
                kind,
            });
        }
    }

    conflicted_files.sort_by(|left, right| left.path.cmp(&right.path));
    staged_files.sort_by(|left, right| left.path.cmp(&right.path));
    unstaged_files.sort_by(|left, right| left.path.cmp(&right.path));

    let snapshot = DirtySnapshot {
        operation: operation_for_repo(&service.repo),
        conflicted_files,
        staged_files,
        unstaged_files,
        parent_hashes: dirty_parent_hashes(service),
    };
    snapshot.needs_working_tree_row().then_some(snapshot)
}

pub(super) fn operation_for_repo(repo: &git2::Repository) -> WorkingTreeOperation {
    match repo.state() {
        RepositoryState::Clean if super::sequencer::in_place_pick(repo) => {
            WorkingTreeOperation::CherryPick
        }
        RepositoryState::Merge => WorkingTreeOperation::Merge,
        RepositoryState::CherryPick | RepositoryState::CherryPickSequence => {
            WorkingTreeOperation::CherryPick
        }
        RepositoryState::Revert | RepositoryState::RevertSequence => WorkingTreeOperation::Revert,
        state if rebase::in_progress(state) => WorkingTreeOperation::Rebase,
        _ => WorkingTreeOperation::None,
    }
}

fn dirty_parent_hashes(service: &GitService) -> Vec<String> {
    let mut parent_hashes = Vec::new();
    if let Some(head_oid) = service.repo.head().ok().and_then(|head| head.target()) {
        parent_hashes.push(head_oid.to_string());
    }

    if service.repo.state() == RepositoryState::Merge {
        if let Ok(merge_heads) = merge_head_oids(service) {
            for oid in merge_heads {
                let hash = oid.to_string();
                if !parent_hashes.iter().any(|existing| existing == &hash) {
                    parent_hashes.push(hash);
                }
            }
        }
    }

    parent_hashes
}

pub(super) fn commit_dirty_changes(
    service: &mut GitService,
    summary: &str,
    description: &str,
) -> Result<(), GitError> {
    let summary = summary.trim();
    if summary.is_empty()
        && (service.repo.state() != RepositoryState::Merge || !description.trim().is_empty())
    {
        return Err(GitError::Other(
            "commit summary cannot be empty".to_string(),
        ));
    }

    let dirty = load_dirty_snapshot(service)
        .ok_or_else(|| GitError::Other("there are no changes to commit".to_string()))?;
    if dirty.operation == WorkingTreeOperation::Rebase {
        return Err(GitError::Other(
            "use Continue Rebase to finish the current step".into(),
        ));
    }
    if !dirty.conflicted_files.is_empty() {
        return Err(GitError::Other(
            "resolve the remaining conflicts before committing".into(),
        ));
    }
    if dirty.operation != WorkingTreeOperation::Merge && dirty.staged_files.is_empty() {
        return Err(GitError::Other(
            "there are no staged changes to commit".to_string(),
        ));
    }

    let message = commit_message(summary, description);
    let args = if summary.is_empty() {
        ["commit", "--no-edit", "--cleanup=strip"]
    } else {
        ["commit", "-m", &message]
    };
    let output = spawn_git_command(&command_dir(&service.repo)?, &args, "commit")?;
    if output.status.success() {
        Ok(())
    } else {
        Err(GitError::Other(format!(
            "commit failed: {}",
            process_output_detail(&output)
        )))
    }
}

pub(super) fn stage_file(service: &mut GitService, path: &str) -> Result<(), GitError> {
    stage_files(service, &[path.to_owned()])
}

pub(super) fn stage_files(service: &GitService, paths: &[String]) -> Result<(), GitError> {
    let paths = expand_rename_sources(&service.repo, paths.to_vec(), StatusShow::Workdir)?;
    update_index_paths(service, &["add", "--all"], &paths)
}

pub(super) fn stage_all_dirty_changes(service: &mut GitService) -> Result<(), GitError> {
    let mut index = service
        .repo
        .index()
        .map_err(|e| wrap_git2_error("open repository index", e))?;
    index
        .read(true)
        .map_err(|e| wrap_git2_error("read repository index", e))?;
    if index.has_conflicts() {
        // The Stage All button belongs to the unstaged section. Only the
        // explicit resolution actions should remove unmerged index entries.
        let mut options = StatusOptions::new();
        options.include_untracked(true).recurse_untracked_dirs(true);
        let statuses = service
            .repo
            .statuses(Some(&mut options))
            .map_err(|e| wrap_git2_error("inspect unstaged files", e))?;
        let paths = statuses
            .iter()
            .filter(|entry| {
                !entry.status().is_conflicted() && unstaged_change_kind(entry.status()).is_some()
            })
            .map(|entry| status_path(&entry, StatusShow::Workdir))
            .collect::<Vec<_>>();
        return update_index_paths(service, &["add", "--all"], &paths);
    }
    let output = spawn_git_command(
        &command_dir(&service.repo)?,
        &["add", "--all"],
        "stage all changes",
    )?;
    if output.status.success() {
        Ok(())
    } else {
        Err(GitError::Other(process_output_detail(&output)))
    }
}

pub(super) fn unstage_file(service: &mut GitService, path: &str) -> Result<(), GitError> {
    unstage_files(service, &[path.to_owned()])
}

pub(super) fn unstage_files(service: &GitService, paths: &[String]) -> Result<(), GitError> {
    let paths = expand_rename_sources(&service.repo, paths.to_vec(), StatusShow::Index)?;
    update_index_paths(service, &["reset", "--quiet"], &paths)
}

// Git takes the index lock for the entire operation. Literal NUL-delimited
// paths preserve wildcard characters and newlines in multiselections.
pub(super) fn update_index_paths(
    service: &GitService,
    args: &[&str],
    paths: &[String],
) -> Result<(), GitError> {
    if paths.is_empty() {
        return Ok(());
    }
    if paths.iter().any(|p| p.is_empty() || p.contains('\0')) {
        return Err(GitError::Other("invalid file path".into()));
    }
    let mut command = std::process::Command::new("git");
    command
        .current_dir(command_dir(&service.repo)?)
        .arg("--literal-pathspecs")
        .args(args)
        .args(["--pathspec-from-file=-", "--pathspec-file-nul"]);
    let mut input = Vec::new();
    for path in paths {
        input.extend_from_slice(&super::paths::bytes(path));
        input.push(0);
    }
    let output = spawn_program(command, &input, "update index paths")?;
    if output.status.success() {
        Ok(())
    } else {
        Err(GitError::Other(process_output_detail(&output)))
    }
}

pub(super) fn unstage_all_dirty_changes(service: &mut GitService) -> Result<(), GitError> {
    let Some(dirty) = load_dirty_snapshot(service) else {
        return Ok(());
    };
    let paths = dirty
        .staged_files
        .into_iter()
        .map(|file| file.path)
        .collect::<Vec<_>>();
    unstage_files(service, &paths)
}

pub(super) fn restore_index_file(
    service: &GitService,
    path: &str,
    stage: Option<&str>,
) -> Result<(), GitError> {
    let mut command = std::process::Command::new("git");
    command
        .current_dir(command_dir(&service.repo)?)
        .args(["checkout-index", "--force"]);
    command
        .args(stage)
        .arg("--")
        .arg(super::paths::native(path));
    let output = spawn_program(command, &[], "restore indexed file")?;
    if output.status.success() {
        Ok(())
    } else {
        Err(GitError::Other(process_output_detail(&output)))
    }
}

pub(super) fn discard_file(service: &mut GitService, path: &str) -> Result<(), GitError> {
    if path.is_empty() {
        return Err(GitError::Other("file path cannot be empty".to_string()));
    }

    let paths = expand_rename_sources(&service.repo, vec![path.to_string()], StatusShow::Workdir)?;
    let paths = expand_rename_sources(&service.repo, paths, StatusShow::Index)?;
    if let Some(workdir) = service.repo.workdir() {
        for source in paths.iter().filter(|source| source.as_str() != path) {
            match workdir.join(super::paths::native(source)).symlink_metadata() {
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Ok(_) => return Err(GitError::Other(format!(
                    "move '{source}' before discarding this rename; it contains a separate working-tree entry"
                ))),
                Err(e) => return Err(GitError::Other(format!("inspect '{source}': {e}"))),
            }
        }
    }
    let head = head_object(service)?;
    update_index_paths(service, &["reset", "--quiet"], &paths)?;

    let head_tree = head.as_ref().and_then(|object| object.peel_to_tree().ok());
    for path in &paths {
        let in_head = head_tree
            .as_ref()
            .and_then(|tree| tree.get_path(&super::paths::native(path)).ok())
            .is_some();

        if in_head {
            restore_index_file(service, path, None)?;
        } else if let Some(workdir) = service.repo.workdir() {
            let full = workdir.join(super::paths::native(path));
            if full.symlink_metadata().is_ok() {
                std::fs::remove_file(&full)
                    .map_err(|e| GitError::Other(format!("failed to delete '{}': {e}", path)))?;
            }
        }
    }

    Ok(())
}

fn protect_ignored_files(
    dir: &str,
    tree: &git2::Tree<'_>,
    collapse_dirs: bool,
) -> Result<(), GitError> {
    let mut args = vec![
        "ls-files",
        "--others",
        "--ignored",
        "--exclude-standard",
        "-z",
    ];
    if collapse_dirs {
        args.push("--directory");
    }
    let output = spawn_git_command(dir, &args, "check ignored files")?;
    if !output.status.success() {
        return Err(GitError::Other(process_output_detail(&output)));
    }
    for bytes in output.stdout.split(|b| *b == 0).filter(|b| !b.is_empty()) {
        let directory = bytes.ends_with(b"/");
        let name = super::paths::from_bytes(bytes.strip_suffix(b"/").unwrap_or(bytes));
        let path = super::paths::native(&name);
        for ancestor in path.ancestors().filter(|p| !p.as_os_str().is_empty()) {
            if let Ok(entry) = tree.get_path(ancestor) {
                if entry.kind() != Some(git2::ObjectType::Tree) || (!directory && ancestor == path)
                {
                    return Err(GitError::Other(format!("move ignored path '{name}' before discarding changes; restoring HEAD would overwrite it")));
                }
                if collapse_dirs && directory && ancestor == path {
                    // Expand only when an ignored directory overlaps a tree
                    // in HEAD, so unrelated ignored children remain harmless.
                    return protect_ignored_files(dir, tree, false);
                }
                break;
            }
        }
    }
    Ok(())
}

pub(super) fn discard_all_dirty_changes(service: &mut GitService) -> Result<(), GitError> {
    let repo_dir = command_dir(&service.repo)?;
    let args: &[&str] = if let Some(head) = head_object(service)? {
        let tree = head
            .peel_to_tree()
            .map_err(|e| wrap_git2_error("read discard target", e))?;
        protect_ignored_files(&repo_dir, &tree, true)?;
        &["reset", "--hard", "HEAD"]
    } else {
        &["read-tree", "--empty"]
    };
    let output = spawn_git_command(&repo_dir, args, "discard changes")?;
    if !output.status.success() {
        return Err(GitError::Other(process_output_detail(&output)));
    }
    // Ask Git which paths are still untracked after restoring the index.
    // It also knows how to preserve ignored files and nested repositories.
    let output = spawn_git_command(&repo_dir, &["clean", "-fd"], "discard untracked files")?;
    if output.status.success() {
        Ok(())
    } else {
        Err(GitError::Other(process_output_detail(&output)))
    }
}

pub(super) fn mark_conflict_resolved(service: &mut GitService, path: &str) -> Result<(), GitError> {
    update_index_paths(service, &["add", "--all"], &[path.to_owned()])
}

pub(super) fn mark_all_conflicts_resolved(service: &mut GitService) -> Result<(), GitError> {
    let mut index = service
        .repo
        .index()
        .map_err(|e| wrap_git2_error("open repository index", e))?;
    index
        .read(true)
        .map_err(|e| wrap_git2_error("read repository index", e))?;
    let conflicts = index
        .conflicts()
        .map_err(|e| wrap_git2_error("read index conflicts", e))?;
    let mut paths = Vec::new();
    for conflict in conflicts {
        let conflict = conflict.map_err(|e| wrap_git2_error("read index conflict", e))?;
        for entry in [conflict.our, conflict.their, conflict.ancestor]
            .into_iter()
            .flatten()
        {
            paths.push(super::paths::from_bytes(&entry.path));
        }
    }
    paths.sort_unstable();
    paths.dedup();
    update_index_paths(service, &["add", "--all"], &paths)
}

pub(super) fn dirty_diff_old_path(
    repo: &git2::Repository,
    path: &str,
    staged: bool,
) -> Result<String, GitError> {
    let source_exists = if staged {
        repo.head()
            .ok()
            .and_then(|h| h.peel_to_tree().ok())
            .is_some_and(|tree| tree.get_path(&super::paths::native(path)).is_ok())
    } else {
        repo.index()
            .is_ok_and(|idx| idx.get_path(&super::paths::native(path), 0).is_some())
    };
    if source_exists {
        return Ok(path.to_owned());
    }
    let side = if staged {
        StatusShow::Index
    } else {
        StatusShow::Workdir
    };
    let paths = expand_rename_sources(repo, vec![path.to_owned()], side)?;
    Ok(paths
        .into_iter()
        .last()
        .expect("destination is always present"))
}

fn expand_rename_sources(
    repo: &git2::Repository,
    mut paths: Vec<String>,
    side: StatusShow,
) -> Result<Vec<String>, GitError> {
    if paths.is_empty() {
        return Ok(paths);
    }
    let mut options = StatusOptions::new();
    options
        .show(side)
        .include_untracked(true)
        .recurse_untracked_dirs(true)
        .renames_head_to_index(true)
        .renames_index_to_workdir(true);
    let statuses = repo
        .statuses(Some(&mut options))
        .map_err(|e| wrap_git2_error("inspect renames", e))?;
    for entry in statuses.iter() {
        let Some(delta) = status_delta(&entry, side) else {
            continue;
        };
        let (Some(old), Some(new)) = (delta.old_file().path(), delta.new_file().path()) else {
            continue;
        };
        if old == new {
            continue;
        }
        let old = super::paths::display(old);
        let new = super::paths::display(new);
        if paths.contains(&new) && !paths.contains(&old) {
            paths.push(old);
        }
    }
    Ok(paths)
}

fn head_object(service: &GitService) -> Result<Option<git2::Object<'_>>, GitError> {
    match service.repo.revparse_single("HEAD") {
        Ok(object) => Ok(Some(object)),
        Err(err)
            if matches!(
                err.code(),
                git2::ErrorCode::UnbornBranch | git2::ErrorCode::NotFound
            ) =>
        {
            Ok(None)
        }
        Err(err) => Err(wrap_git2_error("read HEAD", err)),
    }
}

fn staged_change_kind(status: Status) -> Option<ChangeKind> {
    if status.is_index_renamed() {
        Some(ChangeKind::Renamed)
    } else if status.is_index_new() {
        Some(ChangeKind::Added)
    } else if status.is_index_deleted() {
        Some(ChangeKind::Deleted)
    } else if status.is_index_modified() || status.is_index_typechange() {
        Some(ChangeKind::Modified)
    } else {
        None
    }
}

fn unstaged_change_kind(status: Status) -> Option<ChangeKind> {
    if status.is_wt_renamed() {
        Some(ChangeKind::Renamed)
    } else if status.is_wt_new() {
        Some(ChangeKind::Added)
    } else if status.is_wt_deleted() {
        Some(ChangeKind::Deleted)
    } else if status.is_wt_modified() || status.is_wt_typechange() || status.is_conflicted() {
        Some(ChangeKind::Modified)
    } else {
        None
    }
}

fn status_delta<'a>(entry: &'a StatusEntry<'_>, side: StatusShow) -> Option<git2::DiffDelta<'a>> {
    match side {
        StatusShow::Index => entry.head_to_index(),
        StatusShow::Workdir => entry.index_to_workdir(),
        StatusShow::IndexAndWorkdir => entry.index_to_workdir().or_else(|| entry.head_to_index()),
    }
}

fn status_path(entry: &StatusEntry<'_>, side: StatusShow) -> String {
    status_delta(entry, side)
        .and_then(|delta| {
            delta
                .new_file()
                .path()
                .or_else(|| delta.old_file().path())
                .map(super::paths::display)
        })
        .or_else(|| entry.path().map(ToString::to_string))
        .unwrap_or_default()
}

fn commit_message(summary: &str, description: &str) -> String {
    let description = description.trim();
    if description.is_empty() {
        summary.to_string()
    } else {
        format!("{}\n\n{}", summary, description)
    }
}

fn merge_head_oids(service: &GitService) -> Result<Vec<Oid>, GitError> {
    let path = service.repo.path().join("MERGE_HEAD");
    let contents = std::fs::read_to_string(&path)
        .map_err(|e| GitError::Other(format!("failed to read MERGE_HEAD: {e}")))?;
    contents
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(|line| {
            Oid::from_str(line)
                .map_err(|e| GitError::Other(format!("invalid MERGE_HEAD oid '{line}': {e}")))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::test_support::{commit_all, init_test_repo, write_file};

    #[test]
    fn renames_show_the_actual_index_and_worktree_paths_and_stage_both_sides() {
        let (temp, repo) = init_test_repo("rename_twice");
        let mut service = GitService::open(temp.path_str()).unwrap();
        std::fs::rename(temp.path.join("tracked.txt"), temp.path.join("middle.txt")).unwrap();
        stage_file(&mut service, "middle.txt").unwrap();
        std::fs::rename(temp.path.join("middle.txt"), temp.path.join("final.txt")).unwrap();
        let changes = load_dirty_snapshot(&service).unwrap();
        assert_eq!(changes.staged_files.len(), 1);
        assert_eq!(changes.staged_files[0].path, "middle.txt");
        assert_eq!(changes.unstaged_files.len(), 1);
        assert_eq!(changes.unstaged_files[0].path, "final.txt");
        for (path, staged, old, kind) in [
            (
                "middle.txt",
                true,
                "tracked.txt",
                &changes.staged_files[0].kind,
            ),
            (
                "final.txt",
                false,
                "middle.txt",
                &changes.unstaged_files[0].kind,
            ),
        ] {
            assert_eq!(kind, &ChangeKind::Renamed);
            let diff = service.load_working_tree_diff(path, staged).unwrap();
            assert_eq!(diff.old_file_content.as_deref(), Some("base\n"));
            assert_eq!(diff.new_file_content, diff.old_file_content);
            assert_eq!(diff.lines.len(), 1);
            assert_eq!(diff.lines[0].content, format!("Renamed from {old}"));
        }
        stage_file(&mut service, "final.txt").unwrap();
        let index = git2::Repository::open(repo.path())
            .unwrap()
            .index()
            .unwrap();
        assert_eq!(index.len(), 1);
        assert!(index.get_path(Path::new("final.txt"), 0).is_some());
    }

    #[test]
    fn discard_of_a_rename_preserves_a_recreated_source() {
        let (temp, _) = init_test_repo("discard_rename_source");
        let mut service = GitService::open(temp.path_str()).unwrap();
        std::fs::rename(temp.path.join("tracked.txt"), temp.path.join("new.txt")).unwrap();
        stage_file(&mut service, "new.txt").unwrap();
        write_file(&temp.path, "tracked.txt", "separate draft");
        assert!(discard_file(&mut service, "new.txt").is_err());
        assert_eq!(
            std::fs::read(temp.path.join("tracked.txt")).unwrap(),
            b"separate draft"
        );
        assert_eq!(std::fs::read(temp.path.join("new.txt")).unwrap(), b"base\n");
        assert_eq!(
            load_dirty_snapshot(&service).unwrap().staged_files[0].kind,
            ChangeKind::Renamed
        );
    }

    #[test]
    fn discard_all_restores_git_checkout_encoding() {
        let (temp, repo) = init_test_repo("discard_encoded");
        crate::services::test_support::configure_test_signature(&repo);
        let mut service = GitService::open(temp.path_str()).unwrap();
        write_file(
            &temp.path,
            ".gitattributes",
            "*.utf16 text working-tree-encoding=UTF-16\n",
        );
        let path = temp.path.join("draft.utf16");
        let utf16 = |s: &str| {
            [0xfeff]
                .into_iter()
                .chain(s.encode_utf16())
                .flat_map(u16::to_le_bytes)
                .collect::<Vec<_>>()
        };
        let original = utf16("original\n");
        std::fs::write(&path, &original).unwrap();
        service.stage_all_dirty_changes().unwrap();
        service.commit_dirty_changes("encoded file", "").unwrap();
        std::fs::write(&path, utf16("updated\n")).unwrap();
        discard_all_dirty_changes(&mut service).unwrap();
        assert_eq!(std::fs::read(path).unwrap(), original);
    }

    #[test]
    fn discarding_a_literal_filename_preserves_other_staged_and_worktree_edits() {
        let (temp, repo) = init_test_repo("discard_literal");
        for path in ["item[1].txt", "item1.txt"] {
            write_file(&temp.path, path, "original");
        }
        commit_all(&repo, "add files");
        let mut service = GitService::open(temp.path_str()).unwrap();
        for path in ["item[1].txt", "item1.txt"] {
            write_file(&temp.path, path, "staged");
        }
        stage_all_dirty_changes(&mut service).unwrap();
        write_file(&temp.path, "item1.txt", "working");
        discard_file(&mut service, "item[1].txt").unwrap();
        assert_eq!(
            std::fs::read(temp.path.join("item[1].txt")).unwrap(),
            b"original"
        );
        assert_eq!(
            std::fs::read(temp.path.join("item1.txt")).unwrap(),
            b"working"
        );
        let mut index = repo.index().unwrap();
        index.read(true).unwrap();
        let entry = index.get_path(Path::new("item1.txt"), 0).unwrap();
        assert_eq!(repo.find_blob(entry.id).unwrap().content(), b"staged");
    }

    #[test]
    fn discard_all_keeps_ignored_files_inside_a_tracked_path() {
        let (temp, repo) = init_test_repo("ignored_obstruction");
        write_file(&temp.path, ".gitignore", "*.cache\n");
        commit_all(&repo, "ignore cache");
        std::fs::remove_file(temp.path.join("tracked.txt")).unwrap();
        write_file(&temp.path, "tracked.txt/local.cache", "local data");
        let mut service = GitService::open(temp.path_str()).unwrap();
        assert!(discard_all_dirty_changes(&mut service).is_err());
        assert_eq!(
            std::fs::read(temp.path.join("tracked.txt/local.cache")).unwrap(),
            b"local data"
        );
    }

    #[test]
    fn discard_all_restores_recreated_file_and_preserves_ignored_files() {
        let (temp, repo) = init_test_repo("discard_recreated");
        write_file(&temp.path, ".gitignore", "ignored\n");
        commit_all(&repo, "ignore generated file");
        let mut service = GitService::open(temp.path_str()).unwrap();
        std::fs::remove_file(temp.path.join("tracked.txt")).unwrap();
        stage_file(&mut service, "tracked.txt").unwrap();
        write_file(&temp.path, "tracked.txt", "replacement");
        write_file(&temp.path, "ignored", "keep");
        write_file(&temp.path, "untracked", "discard");
        discard_all_dirty_changes(&mut service).unwrap();
        assert_eq!(
            std::fs::read(temp.path.join("tracked.txt")).unwrap(),
            b"base\n"
        );
        assert_eq!(std::fs::read(temp.path.join("ignored")).unwrap(), b"keep");
        assert!(!temp.path.join("untracked").exists());
        assert!(load_dirty_snapshot(&service).is_none());
    }

    #[test]
    fn unborn_branch_can_unstage_and_discard_files_before_the_first_commit() {
        let temp = tempfile::tempdir().unwrap();
        let repo = git2::Repository::init(temp.path()).unwrap();
        std::fs::write(repo.path().join("info/exclude"), "ignored\n").unwrap();
        let mut service = GitService::open(temp.path().to_str().unwrap()).unwrap();
        for path in ["ignored", "first", "second"] {
            write_file(temp.path(), path, "file");
        }
        stage_all_dirty_changes(&mut service).unwrap();
        unstage_file(&mut service, "first").unwrap();
        assert_eq!(
            load_dirty_snapshot(&service).unwrap().staged_files[0].path,
            "second"
        );
        discard_all_dirty_changes(&mut service).unwrap();
        assert_eq!(std::fs::read(temp.path().join("ignored")).unwrap(), b"file");
        assert!(!temp.path().join("first").exists());
        assert!(!temp.path().join("second").exists());
        assert!(repo.index().unwrap().is_empty());
        assert!(repo.head().is_err());
    }

    /// Unstaging a staged rename must clear both the new path (the delta's
    /// visible path) and the old path's staged deletion; otherwise "unstage
    /// all" leaves the original file staged-deleted.
    #[test]
    fn unstage_all_clears_both_sides_of_a_staged_rename() {
        let (temp, repo) = init_test_repo("unstage_rename");
        write_file(&temp.path, "old_name.txt", "some content here\n");
        commit_all(&repo, "add old_name.txt");

        // Rename old_name.txt -> new_name.txt and stage both the deletion and
        // the addition so git records it as a rename.
        std::fs::rename(
            temp.path.join("old_name.txt"),
            temp.path.join("new_name.txt"),
        )
        .expect("rename file");

        let mut service = GitService::open(temp.path_str()).expect("open service");
        stage_all_dirty_changes(&mut service).expect("stage rename");

        // Sanity: the index now has a staged deletion of old_name.txt.
        let before = load_dirty_snapshot(&service).expect("dirty after staging");
        assert!(
            !before.staged_files.is_empty(),
            "rename should produce staged changes"
        );

        unstage_all_dirty_changes(&mut service).expect("unstage all");

        // Nothing should remain staged: both old and new paths are back to
        // the working tree.
        let after = load_dirty_snapshot(&service).expect("dirty after unstage");
        assert!(
            after.staged_files.is_empty(),
            "no staged changes should remain after unstage all, got: {:?}",
            after.staged_files
        );
    }
    #[cfg(unix)]
    #[test]
    fn discard_addresses_byte_filenames_independently_of_utf8_lookalikes() {
        use std::{ffi::OsStr, os::unix::ffi::OsStrExt};
        let (temp, repo) = init_test_repo("raw_filename");
        let byte_path = temp.path.join(OsStr::from_bytes(b"draft-\xff.txt"));
        let unicode_path = temp.path.join("draft-�.txt");
        std::fs::write(&byte_path, b"base A").unwrap();
        std::fs::write(&unicode_path, b"base B").unwrap();
        commit_all(&repo, "two distinct names");
        let mut service = GitService::open(temp.path_str()).unwrap();
        std::fs::write(&byte_path, b"edit A").unwrap();
        std::fs::write(&unicode_path, b"edit B").unwrap();
        service.stage_file("draft-�.txt").unwrap();
        let before = service.load_dirty_snapshot().unwrap();
        let selected = &before.unstaged_files[0].path;
        assert_ne!(selected, &before.staged_files[0].path);
        let diff = service.load_working_tree_diff(selected, false).unwrap();
        assert_eq!(diff.new_file_content.as_deref(), Some("edit A"));
        service.discard_file(selected).unwrap();
        assert_eq!(std::fs::read(&byte_path).unwrap(), b"base A");
        assert_eq!(std::fs::read(&unicode_path).unwrap(), b"edit B");
        let after = service.load_dirty_snapshot().unwrap();
        assert!(after.unstaged_files.is_empty());
        assert_eq!(after.staged_files[0].path, "draft-�.txt");
    }
}
