//! Repository queries and Git error classification.

use crate::services::git_error::GitError;
use git2::{Branch, BranchType, Commit, ErrorClass, ErrorCode, Oid, Reference, Repository};
use std::process::Output;

pub(super) fn commit_message_text<'a>(commit: &'a git2::Commit<'_>) -> std::borrow::Cow<'a, str> {
    decode_commit_text(commit, commit.message_bytes())
}

pub(super) fn decode_commit_text<'a>(
    commit: &git2::Commit<'_>,
    bytes: &'a [u8],
) -> std::borrow::Cow<'a, str> {
    if let Some(encoding) = commit
        .message_encoding()
        .and_then(|name| encoding_rs::Encoding::for_label(name.as_bytes()))
    {
        return encoding.decode_without_bom_handling(bytes).0;
    }
    String::from_utf8_lossy(bytes)
}

pub(super) fn commit_summary(commit: &git2::Commit<'_>) -> String {
    if commit.message_encoding().is_none() {
        if let Some(summary) = commit.summary() {
            return summary.to_owned();
        }
    }
    let text = commit_message_text(commit);
    let summary = text
        .trim_start()
        .lines()
        .take_while(|line| !line.trim().is_empty())
        .map(str::trim)
        .collect::<Vec<_>>()
        .join(" ");
    if summary.is_empty() {
        "(no summary)".into()
    } else {
        summary
    }
}

/// libgit2 reads the original objects. Git history can replace a commit and
/// its parents without changing any branch refs.
#[derive(Default, PartialEq)]
pub(super) struct HistoryReplacements(std::collections::HashMap<Oid, Oid>);

impl HistoryReplacements {
    pub fn load(repo: &Repository) -> Result<Self, GitError> {
        let mut map = std::collections::HashMap::new();
        if std::env::var_os("GIT_NO_REPLACE_OBJECTS").is_some()
            || repo
                .config()
                .ok()
                .and_then(|c| c.get_bool("core.useReplaceRefs").ok())
                == Some(false)
        {
            return Ok(Self(map));
        }
        let base = std::env::var("GIT_REPLACE_REF_BASE").unwrap_or_else(|_| "refs/replace/".into());
        let refs = repo
            .references_glob(&format!("{base}*"))
            .map_err(|e| wrap_git2_error("read replacement refs", e))?;
        for entry in refs {
            let entry = entry.map_err(|e| wrap_git2_error("read replacement ref", e))?;
            if let Some(old) = entry
                .name()
                .and_then(|n| n.strip_prefix(&base))
                .and_then(|n| Oid::from_str(n).ok())
            {
                let target = entry
                    .resolve()
                    .map_err(|e| wrap_git2_error("resolve replacement ref", e))?;
                if let Some(new) = target.target() {
                    map.insert(old, new);
                }
            }
        }
        Ok(Self(map))
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn commit<'a>(&self, repo: &'a Repository, mut oid: Oid) -> Result<Commit<'a>, GitError> {
        for _ in 0..=self.0.len() {
            match self.0.get(&oid) {
                Some(new) => oid = *new,
                None => return find_commit_or(repo, oid),
            }
        }
        Err(GitError::Other("cyclic commit replacement".into()))
    }

    pub fn parent_tree<'a>(
        &self,
        repo: &'a Repository,
        commit: &Commit,
        index: usize,
    ) -> Result<Option<git2::Tree<'a>>, GitError> {
        if index >= commit.parent_count() {
            return Ok(None);
        }
        let oid = commit
            .parent_id(index)
            .map_err(|e| wrap_git2_error("read parent id", e))?;
        self.commit(repo, oid)?
            .tree()
            .map(Some)
            .map_err(|e| wrap_git2_error("read parent tree", e))
    }
}

pub(super) fn head_tree(repo: &Repository) -> Result<Option<git2::Tree<'_>>, GitError> {
    let head = match repo.head() {
        Ok(head) => head,
        Err(e) if matches!(e.code(), ErrorCode::UnbornBranch | ErrorCode::NotFound) => {
            return Ok(None)
        }
        Err(e) => return Err(wrap_git2_error("read HEAD", e)),
    };
    let id = head
        .peel_to_commit()
        .map_err(|e| wrap_git2_error("resolve HEAD", e))?
        .id();
    HistoryReplacements::load(repo)?
        .commit(repo, id)?
        .tree()
        .map(Some)
        .map_err(|e| wrap_git2_error("read HEAD tree", e))
}

pub(super) fn is_ancestor(
    repo: &Repository,
    ancestor: Oid,
    descendant: Oid,
) -> Result<bool, GitError> {
    let out = super::process::spawn_git_command(
        &command_dir(repo)?,
        &[
            "merge-base",
            "--is-ancestor",
            &ancestor.to_string(),
            &descendant.to_string(),
        ],
        "compare branch histories",
    )?;
    match out.status.code() {
        Some(0) => Ok(true),
        Some(1) => Ok(false),
        _ => Err(GitError::Other(process_output_detail(&out))),
    }
}

pub(super) fn native_history_order(
    repo: &Repository,
    options: &[&str],
    roots: &[String],
) -> Result<Vec<Oid>, GitError> {
    if roots.is_empty() {
        return Ok(Vec::new());
    }
    let mut git = std::process::Command::new("git");
    git.current_dir(command_dir(repo)?)
        .arg("rev-list")
        .args(options)
        .arg("--stdin");
    let output =
        super::process::spawn_program(git, roots.join("\n").as_bytes(), "walk replaced history")?;
    if !output.status.success() {
        return Err(GitError::Other(process_output_detail(&output)));
    }
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .map(|hash| Oid::from_str(hash).map_err(|e| wrap_git2_error("read commit id", e)))
        .collect()
}

/// Classify a `git2::Error` into the narrowest `GitError` variant from its
/// class+code. `op` is a short imperative label (e.g. "rename branch") that
/// flows into "<op> failed: <reason>" messages.
pub(super) fn wrap_git2_error(op: &str, err: git2::Error) -> GitError {
    let reason = err.message().to_string();
    match (err.class(), err.code()) {
        (ErrorClass::Net, _) => GitError::NetworkFailure {
            op: op.to_string(),
            reason,
        },
        (ErrorClass::Http, ErrorCode::Auth) | (ErrorClass::Ssh, ErrorCode::Auth) => {
            GitError::AuthFailed {
                op: op.to_string(),
                reason,
            }
        }
        (ErrorClass::Tree, _) => GitError::TreeAccessFailed {
            op: op.to_string(),
            reason,
        },
        (ErrorClass::Odb, _) => GitError::CorruptObject {
            op: op.to_string(),
            reason,
        },
        _ => GitError::Other(format!("{op} failed: {reason}")),
    }
}

/// Keep CLI commands inside the opened repository, including for bare remotes.
pub(super) fn command_dir(repo: &Repository) -> Result<String, GitError> {
    let dir = repo.workdir().unwrap_or_else(|| repo.path());
    dir.to_str()
        .map(str::to_owned)
        .ok_or_else(|| GitError::Other(format!("repository path is not UTF-8: {}", dir.display())))
}

pub(super) fn git_files(
    repo: &Repository,
    args: &[&str],
    paths: &[&str],
) -> Result<Output, GitError> {
    let mut command = std::process::Command::new("git");
    command
        .current_dir(command_dir(repo)?)
        .arg("--literal-pathspecs")
        .args(args)
        .arg("--");
    for path in paths {
        command.arg(super::paths::native(path));
    }
    super::process::capture_program(command, args[0], None)
}

pub(super) enum FilterDirection {
    ToIndex,
    ToWorktree,
}

/// Convert bytes using Git's attributes for this path, without writing blobs
/// to the repository or updating its index.
pub(super) fn convert_file_content(
    repo: &Repository,
    path: &str,
    content: &[u8],
    direction: FilterDirection,
) -> Result<Vec<u8>, GitError> {
    let dir = command_dir(repo)?;
    let objects = tempfile::tempdir().map_err(|e| GitError::Other(e.to_string()))?;
    let command = || {
        let mut git = std::process::Command::new("git");
        git.current_dir(&dir)
            .env("GIT_OBJECT_DIRECTORY", objects.path());
        git
    };
    let mut path_option = std::ffi::OsString::from("--path=");
    path_option.push(super::paths::native(path));
    let mut hash = command();
    hash.args(["hash-object", "-w", "--stdin"]);
    if matches!(direction, FilterDirection::ToIndex) {
        hash.arg(&path_option);
    }
    let output = super::process::spawn_program(hash, content, "convert file content")?;
    if !output.status.success() {
        return Err(GitError::Other(process_output_detail(&output)));
    }
    let mut cat = command();
    cat.arg("cat-file");
    match direction {
        FilterDirection::ToIndex => cat.arg("blob"),
        FilterDirection::ToWorktree => cat.arg("--filters").arg(path_option),
    };
    cat.arg(String::from_utf8_lossy(&output.stdout).trim());
    let output = super::process::capture_program(cat, "read converted file", None)?;
    if !output.status.success() {
        return Err(GitError::Other(process_output_detail(&output)));
    }
    Ok(output.stdout)
}

pub(super) fn requires_native_diff(repo: &Repository) -> bool {
    if repo.index().and_then(|mut i| i.read(false)).is_err() {
        return true;
    }

    git2::Config::open(&repo.path().join("config.worktree"))
        .ok()
        .and_then(|c| c.get_bool("core.sparseCheckout").ok())
        .or_else(|| {
            repo.config()
                .ok()
                .and_then(|c| c.get_bool("core.sparseCheckout").ok())
        })
        .unwrap_or(false)
}

pub(super) fn index_entry(repo: &Repository, path: &str) -> Option<(Oid, u32)> {
    if let Ok(mut index) = repo.index() {
        // Native Git can replace the index while this repository stays open.
        if index.read(false).is_ok() {
            return index
                .get_path(&super::paths::native(path), 0)
                .map(|e| (e.id, e.mode));
        }
    }
    index_stages(repo, path).ok()?[0]
}

pub(super) fn index_stages(
    repo: &Repository,
    path: &str,
) -> Result<[Option<(Oid, u32)>; 4], GitError> {
    let output = git_files(repo, &["ls-files", "--stage", "-z"], &[path])?;
    if !output.status.success() {
        return Err(GitError::Other(process_output_detail(&output)));
    }
    let mut stages = [None; 4];
    for row in output.stdout.split(|b| *b == 0).filter(|r| !r.is_empty()) {
        let invalid = || GitError::Other("invalid Git index entry".into());
        let tab = row.iter().position(|b| *b == b'\t').ok_or_else(invalid)?;
        if &row[tab + 1..] != super::paths::bytes(path).as_ref() {
            continue;
        }
        let mut fields = std::str::from_utf8(&row[..tab])
            .map_err(|_| invalid())?
            .split(' ');
        let mode =
            u32::from_str_radix(fields.next().ok_or_else(invalid)?, 8).map_err(|_| invalid())?;
        let id = Oid::from_str(fields.next().ok_or_else(invalid)?).map_err(|_| invalid())?;
        let stage: usize = fields
            .next()
            .ok_or_else(invalid)?
            .parse()
            .map_err(|_| invalid())?;
        *stages.get_mut(stage).ok_or_else(invalid)? = Some((id, mode));
    }
    Ok(stages)
}

/// Whether the repository index currently records merge conflicts. Errors
/// reading the index are treated as "no conflicts".
pub(super) fn index_has_conflicts(repo: &Repository) -> bool {
    if let Ok(mut index) = repo.index() {
        if index.read(false).is_ok() {
            return index.has_conflicts();
        }
    }
    git_files(repo, &["ls-files", "--unmerged", "-z"], &[])
        .is_ok_and(|out| out.status.success() && !out.stdout.is_empty())
}

/// Whether a git subprocess's stdout/stderr mention a merge conflict.
pub(super) fn output_mentions_conflict(output: &Output) -> bool {
    String::from_utf8_lossy(&output.stdout).contains("CONFLICT")
        || String::from_utf8_lossy(&output.stderr).contains("CONFLICT")
}

/// Best-effort failure detail from a git subprocess: trimmed stderr, else
/// trimmed stdout, else the exit status.
pub(super) fn process_output_detail(output: &Output) -> String {
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
    if !stderr.is_empty() {
        return stderr;
    }
    let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if !stdout.is_empty() {
        return stdout;
    }
    format!("git exited with status {}", output.status)
}

/// Maps git2's "not-found" to a structured variant; other classes pass
/// through `wrap_git2_error`.
pub(super) fn find_branch_or<'repo>(
    repo: &'repo Repository,
    name: &str,
    branch_type: BranchType,
) -> Result<Branch<'repo>, GitError> {
    match repo.find_branch(name, branch_type) {
        Ok(branch) => Ok(branch),
        Err(e) if e.code() == ErrorCode::NotFound => match branch_type {
            BranchType::Local => Err(GitError::BranchNotFound(name.to_string())),
            BranchType::Remote => Err(GitError::RemoteBranchNotFound(name.to_string())),
        },
        Err(e) => Err(wrap_git2_error(&format!("find branch '{name}'"), e)),
    }
}

pub(super) fn find_commit_or(repo: &Repository, oid: Oid) -> Result<Commit<'_>, GitError> {
    match repo.find_commit(oid) {
        Ok(commit) => Ok(commit),
        Err(e) if e.code() == ErrorCode::NotFound => Err(GitError::CommitNotFound(oid.to_string())),
        Err(e) => Err(wrap_git2_error(&format!("find commit {oid}"), e)),
    }
}

/// Missing refs come back as `ReferenceBroken` ("ref that should be there
/// but isn't").
pub(super) fn find_reference_or<'repo>(
    repo: &'repo Repository,
    full_ref: &str,
) -> Result<Reference<'repo>, GitError> {
    match repo.find_reference(full_ref) {
        Ok(reference) => Ok(reference),
        Err(e) if e.code() == ErrorCode::NotFound => {
            Err(GitError::ReferenceBroken(full_ref.to_string()))
        }
        Err(e) => Err(wrap_git2_error(&format!("find reference '{full_ref}'"), e)),
    }
}
