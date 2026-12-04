use git2::{Oid, RepositoryState, StatusShow};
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
    match read_dirty_snapshot(service) {
        Ok(dirty) => dirty,
        Err(error) => Some(DirtySnapshot {
            status_error: Some(error.to_string()),
            operation: operation_for_repo(&service.repo),
            conflicted_files: vec![],
            staged_files: vec![],
            unstaged_files: vec![],
            parent_hashes: dirty_parent_hashes(service),
        }),
    }
}

fn read_dirty_snapshot(service: &GitService) -> Result<Option<DirtySnapshot>, GitError> {
    if service.repo.is_bare() {
        return Ok(None);
    }
    let mut conflicted_files = Vec::new();
    let mut staged_files = Vec::new();
    let mut unstaged_files = Vec::new();
    for entry in native_status(&service.repo, true)? {
        if entry.conflicted() {
            conflicted_files.push(ChangedFile {
                path: entry.path,
                kind: ChangeKind::Modified,
            });
        } else {
            if let Some(kind) = entry.kind(true) {
                staged_files.push(ChangedFile {
                    path: entry.path.clone(),
                    kind,
                });
            }
            if let Some(kind) = entry.kind(false) {
                unstaged_files.push(ChangedFile {
                    path: entry.path,
                    kind,
                });
            }
        }
    }
    conflicted_files.sort_by(|left, right| left.path.cmp(&right.path));
    staged_files.sort_by(|left, right| left.path.cmp(&right.path));
    unstaged_files.sort_by(|left, right| left.path.cmp(&right.path));

    let snapshot = DirtySnapshot {
        status_error: None,
        operation: operation_for_repo(&service.repo),
        conflicted_files,
        staged_files,
        unstaged_files,
        parent_hashes: dirty_parent_hashes(service),
    };
    Ok(snapshot.needs_working_tree_row().then_some(snapshot))
}

struct StatusRecord {
    xy: [u8; 2],
    path: String,
    from: Option<String>,
}

impl StatusRecord {
    fn conflicted(&self) -> bool {
        self.xy.contains(&b'U') || self.xy == *b"AA" || self.xy == *b"DD"
    }

    fn kind(&self, staged: bool) -> Option<ChangeKind> {
        if self.xy == *b"??" {
            return (!staged).then_some(ChangeKind::Added);
        }
        match self.xy[if staged { 0 } else { 1 }] {
            b'A' | b'C' => Some(ChangeKind::Added),
            b'D' => Some(ChangeKind::Deleted),
            b'R' => Some(ChangeKind::Renamed),
            b'M' | b'T' => Some(ChangeKind::Modified),
            _ => None,
        }
    }
}

fn native_status(repo: &git2::Repository, renames: bool) -> Result<Vec<StatusRecord>, GitError> {
    let output = spawn_git_command(
        &command_dir(repo)?,
        &[
            "--no-optional-locks",
            "status",
            "--porcelain=v1",
            "-z",
            "--untracked-files=all",
            if renames { "--renames" } else { "--no-renames" },
        ],
        "read file status",
    )?;
    if !output.status.success() {
        return Err(GitError::Other(process_output_detail(&output)));
    }
    let mut records = Vec::new();
    let mut fields = output.stdout.split(|b| *b == 0);
    while let Some(row) = fields.next().filter(|row| row.len() >= 4) {
        let xy = [row[0], row[1]];
        let from = if xy.iter().any(|c| matches!(c, b'R' | b'C')) {
            fields.next().map(super::paths::from_bytes)
        } else {
            None
        };
        records.push(StatusRecord {
            xy,
            path: super::paths::from_bytes(&row[3..]),
            from,
        });
    }
    if renames {
        pair_unstaged_renames(repo, &mut records);
    }
    Ok(records)
}

/// Git status lists an unstaged move as a deletion and an untracked file.
/// Pair only changes that Git also identifies as a rename in a private index.
fn pair_unstaged_renames(repo: &git2::Repository, records: &mut [StatusRecord]) {
    use std::collections::HashMap;
    if !records
        .iter()
        .any(|r| r.kind(false) == Some(ChangeKind::Deleted))
    {
        return;
    }
    let mut deleted = HashMap::new();
    let mut added = HashMap::new();
    for (i, row) in records.iter().enumerate() {
        if row.xy == *b"??" {
            added.insert(row.path.clone(), i);
        }
        if row.kind(false) == Some(ChangeKind::Deleted) {
            deleted.insert(row.path.clone(), i);
        }
    }
    if added.is_empty() {
        return;
    }
    let additions = added.keys().cloned().collect::<Vec<_>>();
    let Ok(pairs) = unstaged_renames(repo, &additions) else {
        return;
    };
    for (old, new) in pairs {
        if let (Some(&i), Some(&j)) = (deleted.get(&old), added.get(&new)) {
            records[i].xy[1] = b' ';
            records[j].xy = *b" R";
            records[j].from = Some(old);
        }
    }
}

fn unstaged_renames(
    repo: &git2::Repository,
    additions: &[String],
) -> Result<Vec<(String, String)>, GitError> {
    let dir = command_dir(repo)?;
    let scratch = tempfile::tempdir().map_err(|e| GitError::Other(e.to_string()))?;
    let index = scratch.path().join("index");
    std::fs::copy(repo.path().join("index"), &index).map_err(|e| GitError::Other(e.to_string()))?;
    let mut options = std::ffi::OsString::from("core.hooksPath=");
    options.push(repo.path().join("HEAD"));
    let mut add = std::process::Command::new("git");
    add.current_dir(&dir)
        .env("GIT_INDEX_FILE", &index)
        .arg("-c")
        .arg(options)
        .args([
            "-c",
            "core.splitIndex=false",
            "--literal-pathspecs",
            "add",
            "--intent-to-add",
            "--pathspec-from-file=-",
            "--pathspec-file-nul",
        ]);
    let output = spawn_program(add, &path_input(additions)?, "prepare rename comparison")?;
    if !output.status.success() {
        return Err(GitError::Other(process_output_detail(&output)));
    }
    let mut diff = std::process::Command::new("git");
    diff.current_dir(dir).env("GIT_INDEX_FILE", &index).args([
        "diff",
        "--name-status",
        "-z",
        "--find-renames",
        "--diff-filter=R",
    ]);
    let output = super::process::capture_program(diff, "compare rename candidates", None)?;
    if !output.status.success() {
        return Err(GitError::Other(process_output_detail(&output)));
    }
    let mut fields = output.stdout.split(|b| *b == 0);
    let mut pairs = Vec::new();
    while let (Some(kind), Some(old), Some(new)) = (fields.next(), fields.next(), fields.next()) {
        if kind.starts_with(b"R") {
            pairs.push((super::paths::from_bytes(old), super::paths::from_bytes(new)));
        }
    }
    Ok(pairs)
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

    let dirty = read_dirty_snapshot(service)?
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
    let mut paths = expand_rename_sources(&service.repo, paths.to_vec(), StatusShow::Workdir)?;
    let dir = service
        .repo
        .workdir()
        .ok_or_else(|| GitError::Other("repository has no working tree".into()))?;
    if paths.is_empty() {
        return Ok(());
    }
    if overlaps_other_rows(&service.repo, &paths, false)? {
        // Remove individually selected deletions first. Without --replace,
        // update-index rejects additions that would evict other index paths.
        paths.sort_by_key(|name| {
            dir.join(super::paths::native(name))
                .symlink_metadata()
                .is_ok_and(|m| !m.is_dir())
        });
        if any_ignored_path(dir, &paths)? {
            return Err(GitError::Other("selection includes an ignored file".into()));
        }
        let mut command = std::process::Command::new("git");
        command
            .current_dir(dir)
            .args(["update-index", "--add", "--remove", "-z", "--stdin"]);
        return run_index_paths(command, &paths);
    }
    update_index_paths(service, &["add", "--all"], &paths)
}

fn any_ignored_path(dir: &Path, paths: &[String]) -> Result<bool, GitError> {
    // check-ignore rejects --literal-pathspecs. A dot prefix prevents a
    // leading colon from introducing pathspec magic, including on stdin.
    let mut input = Vec::new();
    for path in paths {
        input.extend_from_slice(b"./");
        input.extend_from_slice(&super::paths::bytes(path));
        input.push(0);
    }
    let mut check = std::process::Command::new("git");
    check
        .current_dir(dir)
        .args(["check-ignore", "-z", "--stdin"]);
    let output = spawn_program(check, &input, "inspect ignored paths")?;
    match output.status.code() {
        Some(0) => Ok(true),
        Some(1) => Ok(false),
        _ => Err(GitError::Other(process_output_detail(&output))),
    }
}

/// A literal Git pathspec still matches descendants of the selected path.
fn overlaps_other_rows(
    repo: &git2::Repository,
    names: &[String],
    staged: bool,
) -> Result<bool, GitError> {
    use std::collections::HashSet;
    let selected: HashSet<_> = names
        .iter()
        .map(|name| super::paths::native(name))
        .collect();
    let parents: HashSet<_> = selected
        .iter()
        .flat_map(|path| path.ancestors().skip(1))
        .collect();
    for row in native_status(repo, false)? {
        if row.kind(staged).is_none() && !row.conflicted() {
            continue;
        }
        let path = super::paths::native(&row.path);
        let related = parents.contains(path.as_path())
            || path.ancestors().skip(1).any(|p| selected.contains(p));
        if related {
            if staged && !selected.contains(&path) {
                return Err(GitError::Other(format!(
                    "select '{}' together with its file/directory replacement to unstage it",
                    row.path
                )));
            }
            if !staged {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

pub(super) fn stage_all_dirty_changes(service: &mut GitService) -> Result<(), GitError> {
    if super::helpers::index_has_conflicts(&service.repo) {
        // Only explicit resolution actions may remove unmerged entries.
        let dirty = read_dirty_snapshot(service)?
            .ok_or_else(|| GitError::Other("could not inspect unstaged files".into()))?;
        let paths = dirty
            .unstaged_files
            .into_iter()
            .map(|file| file.path)
            .collect::<Vec<_>>();
        return stage_files(service, &paths);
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
    overlaps_other_rows(&service.repo, &paths, true)?;
    update_index_paths(service, &["reset", "--quiet"], &paths)
}

// Git takes the index lock for the entire operation. Literal NUL-delimited
// paths preserve wildcard characters and newlines in multiselections.
pub(super) fn update_index_paths(
    service: &GitService,
    args: &[&str],
    paths: &[String],
) -> Result<(), GitError> {
    update_index_paths_at(service, args, paths, None)
}

fn update_index_paths_at(
    service: &GitService,
    args: &[&str],
    paths: &[String],
    index: Option<&Path>,
) -> Result<(), GitError> {
    if paths.is_empty() {
        return Ok(());
    }
    let mut command = std::process::Command::new("git");
    command
        .current_dir(command_dir(&service.repo)?)
        .arg("--literal-pathspecs")
        .args(args)
        .args(["--pathspec-from-file=-", "--pathspec-file-nul"]);
    if let Some(index) = index {
        command.env("GIT_INDEX_FILE", index);
    }
    run_index_paths(command, paths)
}

fn run_index_paths(command: std::process::Command, paths: &[String]) -> Result<(), GitError> {
    let output = spawn_program(command, &path_input(paths)?, "update index paths")?;
    if output.status.success() {
        Ok(())
    } else {
        Err(GitError::Other(process_output_detail(&output)))
    }
}

fn path_input(paths: &[String]) -> Result<Vec<u8>, GitError> {
    if paths.iter().any(|p| p.is_empty() || p.contains('\0')) {
        return Err(GitError::Other("invalid file path".into()));
    }
    let mut input = Vec::new();
    for path in paths {
        input.extend_from_slice(&super::paths::bytes(path));
        input.push(0);
    }
    Ok(input)
}

pub(super) fn unstage_all_dirty_changes(service: &mut GitService) -> Result<(), GitError> {
    // Reading the cached diff needs no working-tree clean filters. Unstage
    // both sides of renames and preserve any unmerged entries.
    let output = spawn_git_command(
        &command_dir(&service.repo)?,
        &[
            "diff",
            "--cached",
            "--name-only",
            "--no-renames",
            "--diff-filter=ACDMRT",
            "-z",
        ],
        "read staged paths",
    )?;
    if !output.status.success() {
        return Err(GitError::Other(process_output_detail(&output)));
    }
    let paths = output
        .stdout
        .split(|b| *b == 0)
        .filter(|p| !p.is_empty())
        .map(super::paths::from_bytes)
        .collect::<Vec<_>>();
    update_index_paths(service, &["reset", "--quiet", "--no-refresh"], &paths)
}

pub(super) fn restore_index_file(
    service: &GitService,
    path: &str,
    stage: &str,
) -> Result<(), GitError> {
    let mut command = std::process::Command::new("git");
    command
        .current_dir(command_dir(&service.repo)?)
        .args(["checkout-index", "--force"]);
    command.arg(stage).arg("--").arg(super::paths::native(path));
    let output = spawn_program(command, &[], "restore indexed file")?;
    if output.status.success() {
        Ok(())
    } else {
        Err(GitError::Other(process_output_detail(&output)))
    }
}

#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
pub struct DiscardSource {
    pub worktree: String,
    pub branch: String,
    pub head: Option<String>,
    pub shown_paths: std::collections::BTreeSet<String>,
}

impl DiscardSource {
    fn verify_checkout(&self, service: &GitService) -> Result<(), GitError> {
        let dir = service.repo.workdir().and_then(|p| p.canonicalize().ok());
        if dir.as_deref() != Some(Path::new(&self.worktree))
            || service.current_branch_name().as_deref().unwrap_or("HEAD") != self.branch
            || service.head_hash() != self.head
        {
            return Err(GitError::StaleDiscard);
        }
        Ok(())
    }
}

pub(super) fn discard_reviewed(
    service: &GitService,
    selected: Option<&[String]>,
    source: &DiscardSource,
) -> Result<(), GitError> {
    let index = super::index_lock::LockedIndex::begin(&service.repo)?;
    source.verify_checkout(service)?;
    let rows = native_status(&service.repo, true)?;
    let paths: std::collections::BTreeSet<_> = rows
        .iter()
        .filter(|r| r.conflicted() || r.kind(true).is_some() || r.kind(false).is_some())
        .map(|r| r.path.clone())
        .collect();
    let stale = match selected {
        Some(names) => names
            .iter()
            .any(|name| !source.shown_paths.contains(name) || !paths.contains(name)),
        None => paths != source.shown_paths,
    };
    if stale {
        return Err(GitError::StaleDiscard);
    }
    match selected {
        Some(names) => discard_selected(service, names, Some((index, source))),
        None => discard_changes(service, rows, true, Some((index, source))),
    }
}

type ReviewedDiscard<'a> = Option<(super::index_lock::LockedIndex, &'a DiscardSource)>;

fn publish_discard(service: &GitService, reviewed: ReviewedDiscard<'_>) -> Result<(), GitError> {
    if let Some((index, source)) = reviewed {
        source.verify_checkout(service)?;
        index.publish()?;
    }
    Ok(())
}

#[cfg(test)]
pub(super) fn discard_file(service: &mut GitService, path: &str) -> Result<(), GitError> {
    discard_files(service, &[path.to_owned()])
}

#[cfg(test)]
pub(super) fn discard_files(service: &GitService, selected: &[String]) -> Result<(), GitError> {
    discard_selected(service, selected, None)
}

fn discard_selected(
    service: &GitService,
    selected: &[String],
    reviewed: ReviewedDiscard<'_>,
) -> Result<(), GitError> {
    if selected.is_empty() {
        return Ok(());
    }
    if selected.iter().any(String::is_empty) {
        return Err(GitError::Other("file path cannot be empty".to_string()));
    }
    let mut paths = selected.to_vec();
    paths.sort_unstable();
    paths.dedup();
    let paths = expand_rename_sources(&service.repo, paths, StatusShow::Workdir)?;
    let paths = expand_rename_sources(&service.repo, paths, StatusShow::Index)?;
    if let Some(workdir) = service.repo.workdir() {
        for source in paths.iter().filter(|source| !selected.contains(source)) {
            match workdir.join(super::paths::native(source)).symlink_metadata() {
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Ok(_) => return Err(GitError::Other(format!(
                    "move '{source}' before discarding this rename; it contains a separate working-tree entry"
                ))),
                Err(e) => return Err(GitError::Other(format!("inspect '{source}': {e}"))),
            }
        }
    }
    let view = super::effective_trees::EffectiveTrees::new(&service.repo)?;
    let logical_tree = view.head_tree_id()?;
    let head_tree = logical_tree.map(|id| view.tree(id)).transpose()?;
    if let Some(workdir) = service.repo.workdir() {
        for name in &paths {
            let path = super::paths::native(name);
            let mut parent = path.parent();
            while let Some(relative) = parent.filter(|p| !p.as_os_str().is_empty()) {
                if workdir
                    .join(relative)
                    .symlink_metadata()
                    .is_ok_and(|m| !m.is_dir())
                {
                    return Err(GitError::Other(format!(
                        "move '{}' before restoring '{name}'; it is a separate file",
                        super::paths::display(relative)
                    )));
                }
                parent = relative.parent();
            }
            if workdir
                .join(&path)
                .symlink_metadata()
                .is_ok_and(|m| m.is_dir())
            {
                return Err(GitError::Other(format!(
                    "move directory '{name}' before discarding this file"
                )));
            }
            if workdir.join(&path).symlink_metadata().is_ok()
                && any_ignored_path(workdir, std::slice::from_ref(name))?
            {
                return Err(GitError::Other(format!(
                    "move ignored file '{name}' before restoring it"
                )));
            }
        }
    }
    overlaps_other_rows(&service.repo, &paths, true)?;
    let workdir = service
        .repo
        .workdir()
        .ok_or_else(|| GitError::Other("repository has no working tree".into()))?;
    let tree_id = match logical_tree {
        Some(id) => id,
        None => service
            .repo
            .treebuilder(None)
            .and_then(|b| b.write())
            .map_err(|e| wrap_git2_error("prepare empty tree", e))?,
    }
    .to_string();
    let restore = paths
        .iter()
        .filter(|name| {
            head_tree
                .as_ref()
                .is_some_and(|tree| tree.get_path(&super::paths::native(name)).is_ok())
        })
        .cloned()
        .collect::<Vec<_>>();

    let files = paths
        .iter()
        .map(|name| super::paths::native(name))
        .collect::<Vec<_>>();
    with_saved_paths(
        workdir,
        &files,
        |_| false,
        || {
            let index = reviewed.as_ref().map(|(lock, _)| lock.path());
            update_index_paths_at(
                service,
                &[
                    "restore",
                    "--worktree",
                    "--no-recurse-submodules",
                    "--source",
                    &tree_id,
                ],
                &restore,
                index,
            )?;
            update_index_paths_at(service, &["reset", "--quiet", &tree_id], &paths, index)?;
            publish_discard(service, reviewed)
        },
    )
}

/// Git unlinks destinations before running checkout filters. Save the original
/// entries until every checkout and index update has succeeded.
pub(super) fn with_saved_paths(
    workdir: &Path,
    paths: &[std::path::PathBuf],
    allow_directory: impl Fn(&Path) -> bool,
    operation: impl FnOnce() -> Result<(), GitError>,
) -> Result<(), GitError> {
    let scratch = tempfile::Builder::new()
        .prefix(".git-leviathan-discard-")
        .tempdir_in(workdir)
        .map_err(|e| GitError::Other(format!("prepare discard: {e}")))?;
    // Index-change hooks and other Git clients can inspect status while a
    // checkout runs. Recovery copies must never appear as changes to stage.
    std::fs::write(scratch.path().join(".gitignore"), b"*\n")
        .map_err(|e| GitError::Other(format!("protect recovery files: {e}")))?;
    let mut originals = Vec::new();
    let result = (|| {
        for (i, relative) in paths.iter().enumerate() {
            for parent in relative
                .ancestors()
                .skip(1)
                .filter(|p| !p.as_os_str().is_empty())
            {
                if workdir
                    .join(parent)
                    .symlink_metadata()
                    .is_ok_and(|m| !m.is_dir())
                {
                    return Err(GitError::Other(format!(
                        "move '{}' before restoring '{}'",
                        parent.display(),
                        relative.display()
                    )));
                }
            }
            let path = workdir.join(relative);
            let saved = scratch.path().join(i.to_string());
            let backup = match std::fs::rename(&path, &saved) {
                Ok(()) => Some(saved),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
                Err(e) => {
                    return Err(GitError::Other(format!(
                        "back up '{}': {e}",
                        path.display()
                    )))
                }
            };
            let unexpected_dir = backup.as_ref().is_some_and(|p| {
                p.symlink_metadata().is_ok_and(|m| m.is_dir()) && !allow_directory(relative)
            });
            originals.push((path, backup));
            if unexpected_dir {
                return Err(GitError::Other(format!(
                    "move directory '{}' before discarding this file",
                    relative.display()
                )));
            }
        }
        operation()
    })();
    finish_saved_paths(workdir, scratch, originals, result)
}

/// Publish the operation or put the saved filesystem entries back without
/// passing their bytes through Git's checkout filters a second time.
pub(super) fn finish_saved_paths(
    workdir: &Path,
    scratch: tempfile::TempDir,
    originals: Vec<(std::path::PathBuf, Option<std::path::PathBuf>)>,
    result: Result<(), GitError>,
) -> Result<(), GitError> {
    if let Err(failure) = result {
        let mut errors = Vec::new();
        for (i, (path, backup)) in originals.into_iter().enumerate().rev() {
            // Moving aside a partially checked out directory also handles a
            // file-to-directory replacement without traversing it.
            let partial = scratch.path().join(format!("partial-{i}"));
            if let Err(e) = std::fs::rename(&path, partial) {
                if e.kind() != std::io::ErrorKind::NotFound {
                    errors.push(format!("clear '{}': {e}", path.display()));
                    continue;
                }
            }
            if let Some(backup) = backup {
                let restored = std::fs::create_dir_all(path.parent().unwrap_or(workdir))
                    .and_then(|_| std::fs::rename(&backup, &path));
                if let Err(e) = restored {
                    errors.push(format!(
                        "restore '{}' from '{}': {e}",
                        path.display(),
                        backup.display()
                    ));
                }
            }
        }
        if !errors.is_empty() {
            let kept = scratch.keep();
            return Err(GitError::Other(format!(
                "{failure}. Recovery files in '{}'. {}",
                kept.display(),
                errors.join(". ")
            )));
        }
        return Err(failure);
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
                    return Err(GitError::Other(format!("move ignored path '{name}' before restoring HEAD; the operation would overwrite it")));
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

/// A hard reset or stash can remove an obstructing directory before Git
/// clean gets a chance to protect its ignored files and nested repositories.
pub(super) fn protect_checkout_obstructions(service: &GitService) -> Result<(), GitError> {
    let view = super::effective_trees::EffectiveTrees::new(&service.repo)?;
    let tree = view.head()?;
    let dir = command_dir(&service.repo)?;
    if let Some(tree) = tree.as_ref() {
        protect_ignored_files(&dir, tree, true)?;
    }
    let mut inspected = std::collections::HashSet::new();
    for row in native_status(&service.repo, false)? {
        let path = super::paths::native(row.path.trim_end_matches('/'));
        for relative in path.ancestors().filter(|p| !p.as_os_str().is_empty()) {
            if !inspected.insert(relative.to_owned()) {
                continue;
            }
            let kind = tree
                .as_ref()
                .and_then(|t| t.get_path(relative).ok())
                .and_then(|e| e.kind());
            if kind == Some(git2::ObjectType::Commit) {
                continue;
            }
            let full = std::path::Path::new(&dir).join(relative);
            if !full.symlink_metadata().is_ok_and(|m| m.is_dir()) {
                continue;
            }
            // A directory that replaces a tracked file will be removed
            // recursively, so a repository deeper inside it is also at risk.
            let mut queue = vec![full];
            while let Some(folder) = queue.pop() {
                if (kind.is_some() && folder.join(".git").symlink_metadata().is_ok())
                    || (folder.join("HEAD").is_file()
                        && folder.join("objects").is_dir()
                        && git2::Repository::open_bare(&folder).is_ok())
                {
                    return Err(GitError::Other(format!(
                        "move the nested Git repository at '{}' before restoring this working tree",
                        folder.display()
                    )));
                }
                if kind == Some(git2::ObjectType::Blob) {
                    let entries = std::fs::read_dir(&folder).map_err(|e| {
                        GitError::Other(format!("inspect '{}': {e}", folder.display()))
                    })?;
                    for child in entries {
                        let child = child.map_err(|e| GitError::Other(e.to_string()))?;
                        if child
                            .file_type()
                            .map_err(|e| GitError::Other(e.to_string()))?
                            .is_dir()
                        {
                            queue.push(child.path());
                        }
                    }
                }
            }
        }
    }
    Ok(())
}

#[cfg(test)]
pub(super) fn discard_all_dirty_changes(service: &mut GitService) -> Result<(), GitError> {
    discard_changes(service, native_status(&service.repo, false)?, true, None)
}

pub(super) fn discard_tracked_changes(service: &GitService) -> Result<(), GitError> {
    discard_changes(service, native_status(&service.repo, false)?, false, None)
}

fn discard_changes(
    service: &GitService,
    records: Vec<StatusRecord>,
    include_untracked: bool,
    reviewed: ReviewedDiscard<'_>,
) -> Result<(), GitError> {
    let repo_dir = command_dir(&service.repo)?;
    protect_checkout_obstructions(service)?;
    let workdir = Path::new(&repo_dir);
    let view = super::effective_trees::EffectiveTrees::new(&service.repo)?;
    let tree = view.head()?;
    let mut paths: Vec<_> = records
        .into_iter()
        .filter(|row| include_untracked || row.xy != *b"??")
        .flat_map(|r| std::iter::once(r.path).chain(r.from.filter(|_| r.xy.contains(&b'R'))))
        .map(|path| super::paths::native(path.trim_end_matches('/')))
        .collect();
    // Only check out files actually reported by Git. A whole-tree hard
    // reset can erase local edits hidden by assume-unchanged or skip-worktree.
    let mut restore = Vec::new();
    paths.sort();
    paths.dedup();
    let mut roots = std::collections::BTreeSet::new();
    for path in paths {
        let kind = tree
            .as_ref()
            .and_then(|t| t.get_path(&path).ok())
            .and_then(|e| e.kind());
        let directory = workdir
            .join(&path)
            .symlink_metadata()
            .is_ok_and(|m| m.is_dir());
        if kind == Some(git2::ObjectType::Blob)
            || (kind == Some(git2::ObjectType::Commit) && !directory)
        {
            restore.push(super::paths::display(&path));
        }
        // A replaced parent covers its descendants. Never follow a worktree
        // symlink, including when a tracked descendant is reported deleted.
        if path.ancestors().skip(1).any(|p| {
            roots.contains(p)
                || workdir
                    .join(p)
                    .symlink_metadata()
                    .is_ok_and(|m| !m.is_dir())
        }) {
            continue;
        }
        if directory && kind != Some(git2::ObjectType::Blob) {
            continue;
        }
        roots.insert(path);
    }
    let paths = roots.into_iter().collect::<Vec<_>>();
    with_saved_paths(
        workdir,
        &paths,
        |p| {
            tree.as_ref()
                .and_then(|t| t.get_path(p).ok())
                .is_some_and(|e| e.kind() == Some(git2::ObjectType::Blob))
        },
        || {
            let index = reviewed.as_ref().map(|(lock, _)| lock.path());
            let args: &[&str] = if tree.is_some() {
                update_index_paths_at(
                    service,
                    &[
                        "restore",
                        "--worktree",
                        "--source=HEAD",
                        "--no-recurse-submodules",
                    ],
                    &restore,
                    index,
                )?;
                &[
                    "reset",
                    "--mixed",
                    "--no-refresh",
                    "--no-recurse-submodules",
                    "HEAD",
                ]
            } else {
                &["read-tree", "--empty"]
            };
            if let Some((_, source)) = &reviewed {
                source.verify_checkout(service)?;
            }
            let mut command = std::process::Command::new("git");
            command.current_dir(&repo_dir).args(args);
            if let Some(index) = index {
                command.env("GIT_INDEX_FILE", index);
            }
            let output = super::process::capture_program(command, "discard changes", None)?;
            if output.status.success() {
                publish_discard(service, reviewed)
            } else {
                Err(GitError::Other(process_output_detail(&output)))
            }
        },
    )?;
    // Only prune directories emptied by discarding these files. Re-reading
    // ignore rules after resetting .gitignore could delete unrelated drafts.
    for path in paths.iter().rev() {
        for parent in path
            .ancestors()
            .skip(1)
            .filter(|p| !p.as_os_str().is_empty())
        {
            if std::fs::remove_dir(workdir.join(parent)).is_err() {
                break;
            }
        }
    }
    Ok(())
}

pub(super) fn mark_conflict_resolved(service: &GitService, path: &str) -> Result<(), GitError> {
    stage_resolutions(service, &[path.to_owned()])
}

fn stage_resolutions(service: &GitService, paths: &[String]) -> Result<(), GitError> {
    let dir = service
        .repo
        .workdir()
        .ok_or_else(|| GitError::Other("repository has no working tree".into()))?;
    let mut deletions = Vec::new();
    let mut files = Vec::new();
    for path in paths {
        let directory = dir
            .join(super::paths::native(path))
            .symlink_metadata()
            .is_ok_and(|m| m.is_dir());
        if directory
            && !super::helpers::index_stages(&service.repo, path)?
                .iter()
                .flatten()
                .any(|(_, mode)| *mode == 0o160000)
        {
            // The conflicted file was deleted. Children of this directory
            // are separate changes and may contain private, untracked work.
            deletions.push(path.clone());
        } else {
            files.push(path.clone());
        }
    }
    stage_files(service, &files)?;
    if !deletions.is_empty() {
        let mut git = std::process::Command::new("git");
        git.current_dir(dir)
            .args(["update-index", "--force-remove", "-z", "--stdin"]);
        run_index_paths(git, &deletions)?;
    }
    Ok(())
}

pub(super) fn mark_all_conflicts_resolved(service: &mut GitService) -> Result<(), GitError> {
    let mut paths = Vec::new();
    let output = super::helpers::git_files(&service.repo, &["ls-files", "--unmerged", "-z"], &[])?;
    if !output.status.success() {
        return Err(GitError::Other(process_output_detail(&output)));
    }
    for entry in output.stdout.split(|b| *b == 0) {
        if let Some(tab) = entry.iter().position(|b| *b == b'\t') {
            paths.push(super::paths::from_bytes(&entry[tab + 1..]));
        }
    }
    paths.sort_unstable();
    paths.dedup();
    stage_resolutions(service, &paths)
}

pub(super) fn dirty_diff_old_path(
    repo: &git2::Repository,
    path: &str,
    staged: bool,
) -> Result<String, GitError> {
    let source_exists = if staged {
        super::effective_trees::EffectiveTrees::new(repo)?
            .head()?
            .is_some_and(|tree| tree.get_path(&super::paths::native(path)).is_ok())
    } else {
        super::helpers::index_entry(repo, path).is_some()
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
    for entry in native_status(repo, true)? {
        if entry.kind(matches!(side, StatusShow::Index)) == Some(ChangeKind::Renamed)
            && paths.contains(&entry.path)
        {
            if let Some(old) = entry.from.filter(|old| !paths.contains(old)) {
                paths.push(old);
            }
        }
    }
    Ok(paths)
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
    fn discard_confirmation_binds_to_reviewed_worktree_branch_tip_and_paths() {
        let (temp, repo) = init_test_repo("reviewed_discard");
        let mut service = GitService::open(temp.path_str()).unwrap();
        let initial = service.current_branch_name().unwrap();
        let selected = vec!["tracked.txt".to_owned()];
        write_file(&temp.path, "tracked.txt", "initial draft");
        let mut source = DiscardSource {
            worktree: temp
                .path
                .canonicalize()
                .unwrap()
                .to_string_lossy()
                .into_owned(),
            branch: initial,
            head: service.head_hash(),
            shown_paths: selected.iter().cloned().collect(),
        };
        let switched = spawn_git_command(
            temp.path_str(),
            &["switch", "-c", "release"],
            "switch fixture",
        )
        .unwrap();
        assert!(switched.status.success());
        write_file(&temp.path, "tracked.txt", "staged release draft");
        service.stage_file("tracked.txt").unwrap();
        write_file(&temp.path, "tracked.txt", "unstaged release draft");
        write_file(&temp.path, "new", "only copy");
        for paths in [None, Some(selected.as_slice())] {
            assert_eq!(
                service.discard_reviewed(paths, &source),
                Err(GitError::StaleDiscard)
            );
        }
        assert_eq!(
            std::fs::read(temp.path.join("tracked.txt")).unwrap(),
            b"unstaged release draft"
        );
        assert_eq!(std::fs::read(temp.path.join("new")).unwrap(), b"only copy");
        let staged =
            spawn_git_command(temp.path_str(), &["show", ":tracked.txt"], "verify index").unwrap();
        assert_eq!(staged.stdout, b"staged release draft");
        source.branch = "release".into();
        assert_eq!(
            service.discard_reviewed(None, &source),
            Err(GitError::StaleDiscard)
        );
        service.discard_reviewed(Some(&selected), &source).unwrap();
        assert!(temp.path.join("new").is_file());
        let next = spawn_git_command(
            temp.path_str(),
            &[
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.invalid",
                "commit",
                "--allow-empty",
                "-m",
                "new tip",
            ],
            "advance branch",
        )
        .unwrap();
        assert!(next.status.success());
        source.shown_paths = ["new".to_owned()].into_iter().collect();
        assert_eq!(
            service.discard_reviewed(None, &source),
            Err(GitError::StaleDiscard)
        );
        source.head = service.head_hash();
        let peer = tempfile::tempdir().unwrap();
        let path = peer.path().join("detached");
        let mut add = std::process::Command::new("git");
        assert!(add
            .current_dir(&temp.path)
            .args(["worktree", "add", "--detach", "--"])
            .arg(&path)
            .status()
            .unwrap()
            .success());
        let mut other = GitService::open(path.to_str().unwrap()).unwrap();
        let original = source.worktree.clone();
        source.branch = "HEAD".into();
        write_file(&path, "new", "detached draft");
        assert_eq!(
            other.discard_reviewed(None, &source),
            Err(GitError::StaleDiscard)
        );
        source.worktree = path.canonicalize().unwrap().to_string_lossy().into_owned();
        other.discard_reviewed(None, &source).unwrap();
        source.worktree = original;
        source.branch = "release".into();
        service.discard_reviewed(None, &source).unwrap();
        assert!(!temp.path.join("new").exists());
        assert_eq!(repo.statuses(None).unwrap().len(), 0);
        std::fs::rename(temp.path.join("tracked.txt"), temp.path.join("moved")).unwrap();
        source.shown_paths = ["moved".to_owned()].into_iter().collect();
        service.discard_reviewed(None, &source).unwrap();
        assert!(temp.path.join("tracked.txt").exists());
        assert!(!temp.path.join("moved").exists());
    }

    #[cfg(unix)]
    #[test]
    fn required_filter_status_failure_remains_visible_and_unstage_all_reads_the_index() {
        let (temp, repo) = init_test_repo("status_unavailable");
        let mut service = GitService::open(temp.path_str()).unwrap();
        write_file(&temp.path, ".gitattributes", "tracked.txt filter=demo\n");
        commit_all(&repo, "configure filter");
        write_file(&temp.path, "other", "unrelated staged change");
        service.stage_file("other").unwrap();
        let mut config = repo.config().unwrap();
        config.set_str("filter.demo.clean", "false").unwrap();
        config.set_bool("filter.demo.required", true).unwrap();
        write_file(&temp.path, "tracked.txt", "edit\n");
        let dirty = service.load_repo(10).dirty.unwrap();
        assert!(dirty.status_error.unwrap().contains("clean filter"));
        assert!(service
            .commit_dirty_changes("draft", "")
            .unwrap_err()
            .to_string()
            .contains("clean filter"));
        let cached = || {
            let out = spawn_git_command(
                temp.path_str(),
                &["diff", "--cached", "--name-only"],
                "read staging",
            )
            .unwrap();
            assert!(out.status.success());
            out.stdout
        };
        // Git may recheck racy-clean entries when it writes the index.
        // Its refusal must reach the caller with the staged change intact.
        match service.unstage_all_dirty_changes() {
            Ok(()) => assert!(cached().is_empty()),
            Err(e) => {
                assert!(e.to_string().contains("clean filter"));
                assert_eq!(cached(), b"other\n");
            }
        }
        config.set_str("filter.demo.clean", "cat").unwrap();
        service.unstage_all_dirty_changes().unwrap();
        assert!(cached().is_empty());
        let dirty = service.load_repo(10).dirty.unwrap();
        assert!(dirty.status_error.is_none());
        assert_eq!(dirty.unstaged_files.len(), 2);
    }

    #[cfg(unix)]
    #[test]
    fn bulk_discard_protects_hidden_edits_and_retries_file_to_submodule_restoration() {
        let (temp, repo) = init_test_repo("discard_hidden_and_gitlink");
        let mut service = GitService::open(temp.path_str()).unwrap();
        let git = |args: &[&str]| {
            let out = spawn_git_command(temp.path_str(), args, "fixture").unwrap();
            assert!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
        };
        write_file(&temp.path, "hidden", "base");
        write_file(&temp.path, ".gitattributes", "tracked.txt filter=demo\n");
        let id = commit_all(&repo, "configure fixture");
        git(&[
            "update-index",
            "--add",
            "--cacheinfo",
            &format!("160000,{id},a-module"),
        ]);
        crate::services::test_support::configure_test_signature(&repo);
        git(&["commit", "-qm", "add gitlink"]);
        git(&["update-index", "--assume-unchanged", "hidden"]);
        let mut config = repo.config().unwrap();
        config.set_str("filter.demo.clean", "cat").unwrap();
        config.set_str("filter.demo.smudge", "false").unwrap();
        config.set_bool("filter.demo.required", true).unwrap();
        write_file(&temp.path, "hidden", "hidden draft");
        write_file(&temp.path, "a-module", "replacement draft");
        write_file(&temp.path, "tracked.txt", "visible edit");
        assert!(service.discard_all_dirty_changes().is_err());
        assert_eq!(
            std::fs::read(temp.path.join("hidden")).unwrap(),
            b"hidden draft"
        );
        assert_eq!(
            std::fs::read(temp.path.join("a-module")).unwrap(),
            b"replacement draft"
        );
        assert_eq!(
            std::fs::read(temp.path.join("tracked.txt")).unwrap(),
            b"visible edit"
        );
        config.set_str("filter.demo.smudge", "cat").unwrap();
        service.discard_all_dirty_changes().unwrap();
        assert_eq!(
            std::fs::read(temp.path.join("hidden")).unwrap(),
            b"hidden draft"
        );
        assert!(temp.path.join("a-module").is_dir());
        assert!(service.load_dirty_snapshot().is_none());
    }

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

    #[cfg(unix)]
    #[test]
    fn failed_discards_restore_both_drafts_and_untracked_files() {
        let (temp, repo) = init_test_repo("failed_checkout");
        let mut service = GitService::open(temp.path_str()).unwrap();
        write_file(&temp.path, ".gitattributes", "tracked.txt filter=demo\n");
        commit_all(&repo, "filter tracked file");
        let mut config = repo.config().unwrap();
        config.set_str("filter.demo.clean", "cat").unwrap();
        config.set_str("filter.demo.smudge", "false").unwrap();
        config.set_bool("filter.demo.required", true).unwrap();
        write_file(&temp.path, "tracked.txt", "staged draft");
        service.stage_file("tracked.txt").unwrap();
        write_file(&temp.path, "tracked.txt", "working draft");
        write_file(&temp.path, "a-note", "untracked draft");
        let gateway = crate::services::GitRepositoryGateway::from_path(temp.path_str());
        let selected = ["a-note".to_owned(), "tracked.txt".to_owned()];
        let assert_drafts_retained = |result: Result<(), GitError>| {
            assert!(result.unwrap_err().to_string().contains("smudge"));
            assert_eq!(
                std::fs::read(temp.path.join("tracked.txt")).unwrap(),
                b"working draft"
            );
            assert_eq!(
                std::fs::read(temp.path.join("a-note")).unwrap(),
                b"untracked draft"
            );
            let index =
                spawn_git_command(temp.path_str(), &["show", ":tracked.txt"], "inspect index")
                    .unwrap();
            assert!(index.status.success());
            assert_eq!(index.stdout, b"staged draft");
        };
        assert_drafts_retained(service.discard_file("tracked.txt"));
        assert_drafts_retained(service.discard_all_dirty_changes());
        let source = DiscardSource {
            worktree: service
                .repo
                .workdir()
                .unwrap()
                .canonicalize()
                .unwrap()
                .to_string_lossy()
                .into_owned(),
            branch: service.current_branch_name().unwrap(),
            head: service.head_hash(),
            shown_paths: selected.iter().cloned().collect(),
        };
        assert_drafts_retained(
            gateway
                .discard_reviewed(Some(&selected), &source)
                .map(|_| ()),
        );
        config.set_str("filter.demo.smudge", "cat").unwrap();
        service.discard_all_dirty_changes().unwrap();
        assert_eq!(
            std::fs::read(temp.path.join("tracked.txt")).unwrap(),
            b"base\n"
        );
        assert!(!temp.path.join("a-note").exists());
    }

    #[test]
    fn discard_does_not_reinterpret_removed_ignore_rules() {
        let (temp, _) = init_test_repo("discard_ignore_rules");
        let mut service = GitService::open(temp.path_str()).unwrap();
        write_file(&temp.path, ".gitignore", "kept/draft\n");
        write_file(&temp.path, "kept/draft", "ignored at confirmation");
        write_file(&temp.path, "kept/other", "untracked at confirmation");
        service.discard_all_dirty_changes().unwrap();
        assert_eq!(
            std::fs::read(temp.path.join("kept/draft")).unwrap(),
            b"ignored at confirmation"
        );
        assert!(!temp.path.join("kept/other").exists());
        assert!(!temp.path.join(".gitignore").exists());
    }

    #[test]
    fn discard_preserves_an_independent_bare_repository_with_or_without_outer_history() {
        for has_head in [false, true] {
            let temp = tempfile::tempdir().unwrap();
            let outer = git2::Repository::init(temp.path()).unwrap();
            if has_head {
                write_file(temp.path(), "outer", "outer history");
                commit_all(&outer, "outer history");
            }
            let bare = temp.path().join("scratch/independent.git");
            let nested = git2::Repository::init_bare(&bare).unwrap();
            let tree = nested.treebuilder(None).unwrap().write().unwrap();
            let sig = git2::Signature::now("Fixture", "fixture@example.invalid").unwrap();
            let id = nested
                .commit(
                    Some("HEAD"),
                    &sig,
                    &sig,
                    "unique history",
                    &nested.find_tree(tree).unwrap(),
                    &[],
                )
                .unwrap();
            let mut service = GitService::open(temp.path().to_str().unwrap()).unwrap();
            assert!(service.discard_all_dirty_changes().is_err());
            if has_head {
                assert!(service.create_stash(None).is_err());
            }
            assert_eq!(
                git2::Repository::open_bare(&bare)
                    .unwrap()
                    .refname_to_id("HEAD")
                    .unwrap(),
                id
            );
        }
    }

    #[test]
    fn resolving_a_deleted_file_does_not_stage_a_replacement_directory() {
        for all in [false, true] {
            let (temp, repo) = init_test_repo("resolve_replacement_dir");
            let branch = repo.head().unwrap().shorthand().unwrap().to_string();
            crate::services::test_support::configure_test_signature(&repo);
            let mut service = GitService::open(temp.path_str()).unwrap();
            for args in [vec!["switch", "-c", "side"], vec!["switch", &branch]] {
                assert!(spawn_git_command(temp.path_str(), &args, "switch branch")
                    .unwrap()
                    .status
                    .success());
                write_file(&temp.path, "tracked.txt", args.last().unwrap());
                commit_all(&repo, "edit");
            }
            assert!(
                !spawn_git_command(temp.path_str(), &["merge", "side"], "make conflict")
                    .unwrap()
                    .status
                    .success()
            );
            std::fs::remove_file(temp.path.join("tracked.txt")).unwrap();
            write_file(&temp.path, "tracked.txt/private", "draft");
            if all {
                service.mark_all_conflicts_resolved().unwrap();
            } else {
                service.mark_conflict_resolved("tracked.txt").unwrap();
            }
            let dirty = service.load_dirty_snapshot().unwrap();
            assert!(dirty.conflicted_files.is_empty());
            assert_eq!(dirty.staged_files.len(), 1);
            assert_eq!(dirty.staged_files[0].path, "tracked.txt");
            assert_eq!(dirty.staged_files[0].kind, ChangeKind::Deleted);
            assert_eq!(dirty.unstaged_files.len(), 1);
            assert_eq!(dirty.unstaged_files[0].path, "tracked.txt/private");
        }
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
    fn file_directory_replacements_respect_the_selected_rows() {
        let (temp, repo) = init_test_repo("replacement_rows");
        write_file(&temp.path, "guide", "original file");
        commit_all(&repo, "add guide");
        let mut service = GitService::open(temp.path_str()).unwrap();
        std::fs::remove_file(temp.path.join("guide")).unwrap();
        for name in ["guide/ready", "guide/later"] {
            write_file(&temp.path, name, name);
        }
        stage_file(&mut service, "guide").unwrap();
        let dirty = load_dirty_snapshot(&service).unwrap();
        assert_eq!(dirty.staged_files.len(), 1);
        assert_eq!(dirty.unstaged_files.len(), 2);
        assert!(discard_file(&mut service, "guide").is_err());
        assert_eq!(
            std::fs::read(temp.path.join("guide/later")).unwrap(),
            b"guide/later"
        );
        stage_all_dirty_changes(&mut service).unwrap();
        assert!(unstage_file(&mut service, "guide").is_err());
        assert_eq!(load_dirty_snapshot(&service).unwrap().staged_files.len(), 3);
        crate::services::test_support::configure_test_signature(&repo);
        service.commit_dirty_changes("replace file", "").unwrap();
        std::fs::remove_dir_all(temp.path.join("guide")).unwrap();
        write_file(&temp.path, "guide", "separate replacement");
        assert!(stage_file(&mut service, "guide").is_err());
        assert!(load_dirty_snapshot(&service)
            .unwrap()
            .staged_files
            .is_empty());
        stage_file(&mut service, "guide/ready").unwrap();
        assert!(discard_file(&mut service, "guide/ready").is_err());
        assert_eq!(
            std::fs::read(temp.path.join("guide")).unwrap(),
            b"separate replacement"
        );
        stage_files(&service, &["guide".into(), "guide/later".into()]).unwrap();
        assert!(load_dirty_snapshot(&service)
            .unwrap()
            .unstaged_files
            .is_empty());
    }

    #[test]
    fn stash_and_discard_preserve_a_nested_repository_replacing_a_tracked_file() {
        let (temp, repo) = init_test_repo("nested_replacement");
        let branch = repo.head().unwrap().shorthand().unwrap().to_owned();
        crate::services::test_support::create_branch(&repo, "same");
        write_file(&temp.path, "another", "different tree");
        commit_all(&repo, "another tree");
        let mut service = GitService::open(temp.path_str()).unwrap();
        service.checkout_branch("same").unwrap();
        let other = repo.head().unwrap().peel_to_commit().unwrap();
        repo.branch("same-again", &other, false).unwrap();
        let nested = temp.path.join("tracked.txt");
        std::fs::remove_file(&nested).unwrap();
        let inner = git2::Repository::init(&nested).unwrap();
        write_file(&nested, "only-here", "nested history");
        let id = commit_all(&inner, "nested work");
        write_file(&nested, "draft", "unsaved");
        assert!(service.create_stash(None).is_err());
        assert!(discard_all_dirty_changes(&mut service).is_err());
        assert!(service.checkout_branch(&branch).is_err());
        assert_eq!(repo.head().unwrap().shorthand(), Some("same"));
        service.checkout_branch("same-again").unwrap();
        assert_eq!(repo.head().unwrap().shorthand(), Some("same-again"));
        assert_eq!(
            git2::Repository::open(&nested)
                .unwrap()
                .head()
                .unwrap()
                .target(),
            Some(id)
        );
        assert_eq!(std::fs::read(nested.join("draft")).unwrap(), b"unsaved");
        assert!(repo.find_reference("refs/stash").is_err());
    }

    #[cfg(unix)]
    #[test]
    fn symlink_diff_highlights_the_changed_target_name() {
        let (temp, repo) = init_test_repo("symlink_target_diff");
        let link = temp.path.join("link");
        std::os::unix::fs::symlink("old-target", &link).unwrap();
        commit_all(&repo, "add link");
        write_file(&temp.path, "new-target", "unrelated file contents");
        std::fs::remove_file(&link).unwrap();
        std::os::unix::fs::symlink("new-target", &link).unwrap();
        let service = GitService::open(temp.path_str()).unwrap();
        let diff = service.load_working_tree_diff("link", false).unwrap();
        assert_eq!(diff.old_file_content.as_deref(), Some("old-target"));
        assert_eq!(diff.new_file_content.as_deref(), Some("new-target"));
    }

    #[cfg(unix)]
    #[test]
    fn pathspec_magic_in_a_filename_is_literal_for_discard_and_stage() {
        let (temp, repo) = init_test_repo("colon_filename");
        let name = ":(todo).txt";
        write_file(&temp.path, name, "original");
        commit_all(&repo, "literal filename");
        let mut service = GitService::open(temp.path_str()).unwrap();
        write_file(&temp.path, name, "draft");
        service.discard_file(name).unwrap();
        assert_eq!(std::fs::read(temp.path.join(name)).unwrap(), b"original");
        std::fs::remove_file(temp.path.join(name)).unwrap();
        write_file(&temp.path, ":(todo).txt/child", "separate draft");
        service.stage_file(name).unwrap();
        let dirty = service.load_dirty_snapshot().unwrap();
        assert_eq!(dirty.staged_files[0].path, name);
        assert_eq!(dirty.unstaged_files[0].path, ":(todo).txt/child");
    }

    #[test]
    fn ignored_replacement_survives_single_discard() {
        let (temp, _) = init_test_repo("ignored_single_discard");
        let mut service = GitService::open(temp.path_str()).unwrap();
        let output = spawn_git_command(
            temp.path_str(),
            &["rm", "--cached", "tracked.txt"],
            "prepare",
        )
        .unwrap();
        assert!(output.status.success());
        write_file(&temp.path, ".git/info/exclude", "tracked.txt\n");
        write_file(&temp.path, "tracked.txt", "private draft");
        assert!(discard_file(&mut service, "tracked.txt").is_err());
        assert_eq!(
            std::fs::read(temp.path.join("tracked.txt")).unwrap(),
            b"private draft"
        );
        assert_eq!(load_dirty_snapshot(&service).unwrap().staged_files.len(), 1);
    }

    #[test]
    fn split_index_keeps_unstaged_renames_and_stages_only_the_selection() {
        let (temp, _) = init_test_repo("split_index_actions");
        let service = GitService::open(temp.path_str()).unwrap();
        for args in [
            vec!["config", "core.splitIndex", "true"],
            vec!["update-index", "--split-index"],
        ] {
            assert!(
                spawn_git_command(temp.path_str(), &args, "enable split index")
                    .unwrap()
                    .status
                    .success()
            );
        }
        std::fs::rename(temp.path.join("tracked.txt"), temp.path.join("moved")).unwrap();
        write_file(&temp.path, "separate", "separate draft");
        let dirty = load_dirty_snapshot(&service).unwrap();
        assert_eq!(dirty.unstaged_files.len(), 2);
        assert!(dirty
            .unstaged_files
            .iter()
            .any(|file| file.path == "moved" && file.kind == ChangeKind::Renamed));
        let diff = service.load_working_tree_diff("moved", false).unwrap();
        assert_eq!(diff.old_file_content, diff.new_file_content);
        assert_eq!(diff.lines[0].content, "Renamed from tracked.txt");
        stage_files(&service, &["moved".to_owned()]).unwrap();
        let dirty = load_dirty_snapshot(&service).unwrap();
        assert_eq!(dirty.staged_files.len(), 1);
        assert_eq!(dirty.unstaged_files[0].path, "separate");
    }

    #[test]
    fn sparse_worktree_round_trip_matches_git_with_either_index_format() {
        for index_mode in ["--sparse-index", "--no-sparse-index"] {
            let (temp, repo) = init_test_repo("sparse_roundtrip");
            write_file(&temp.path, "kept/file", "old\n");
            write_file(&temp.path, "hidden/file", "excluded\n");
            commit_all(&repo, "nested");
            for args in [
                vec!["sparse-checkout", "init", "--cone", index_mode],
                vec!["sparse-checkout", "set", "kept"],
            ] {
                assert!(
                    spawn_git_command(temp.path_str(), &args, "prepare sparse checkout")
                        .unwrap()
                        .status
                        .success()
                );
            }
            let mut service = GitService::open(temp.path_str()).unwrap();
            assert!(load_dirty_snapshot(&service).is_none());
            write_file(&temp.path, "kept/file", "new\n");
            write_file(&temp.path, "kept/new", "addition\n");
            assert_eq!(
                load_dirty_snapshot(&service).unwrap().unstaged_files.len(),
                2
            );
            let d = service.load_working_tree_diff("kept/new", false).unwrap();
            assert!(d.lines.iter().any(|l| l.content == "addition"));
            let d = service.load_working_tree_diff("kept/file", false).unwrap();
            assert!(d.lines.iter().any(|l| l.content == "old"));
            stage_all_dirty_changes(&mut service).unwrap();
            let d = service.load_working_tree_diff("kept/file", true).unwrap();
            assert_eq!(d.new_file_content.as_deref(), Some("new\n"));
            assert!(d.lines.iter().any(|l| l.content == "new"));
            assert_eq!(load_dirty_snapshot(&service).unwrap().staged_files.len(), 2);
            unstage_file(&mut service, "kept/file").unwrap();
            discard_file(&mut service, "kept/file").unwrap();
            assert_eq!(
                std::fs::read(temp.path.join("kept/file")).unwrap(),
                b"old\n"
            );
            assert!(!temp.path.join("hidden/file").exists());
        }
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
        let replacement = temp.path.join("editor-save");
        std::fs::write(&replacement, &original).unwrap();
        std::fs::rename(replacement, &path).unwrap();
        assert!(load_dirty_snapshot(&service).is_none());
        let split = spawn_git_command(
            temp.path_str(),
            &["update-index", "--split-index"],
            "enable split index",
        )
        .unwrap();
        assert!(split.status.success());
        std::fs::write(&path, utf16("updated\n")).unwrap();
        let diff = service
            .load_working_tree_diff("draft.utf16", false)
            .unwrap();
        assert_eq!(diff.old_file_content.as_deref(), Some("original\n"));
        assert_eq!(diff.new_file_content.as_deref(), Some("updated\n"));
        assert!(diff.lines.iter().any(|l| l.content == "updated"));
        let worktrees = tempfile::tempdir().unwrap();
        let linked = worktrees.path().join("encoded");
        service
            .add_worktree(&linked, Some("encoded"), "HEAD")
            .unwrap();
        assert_eq!(std::fs::read(linked.join("draft.utf16")).unwrap(), original);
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
