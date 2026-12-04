use super::helpers::{command_dir, index_has_conflicts, process_output_detail};
use super::process::spawn_git_command;
use super::process::spawn_git_command_with_env;
use super::GitService;
use crate::services::git_error::GitError;
use git2::{Oid, Repository};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SequencerAction {
    Continue,
    Skip,
    Abort,
}

pub(super) fn resume_sequencer(
    service: &GitService,
    operation: crate::core::WorkingTreeOperation,
    action: SequencerAction,
) -> Result<(), GitError> {
    let command = operation
        .sequencer_command()
        .ok_or_else(|| GitError::Other("no sequencer operation selected".into()))?;
    if super::working_tree::operation_for_repo(&service.repo) != operation {
        return Err(GitError::Other(format!(
            "there is no {command} in progress"
        )));
    }
    let pending = pending_action(&service.repo, command);
    let option = match action {
        SequencerAction::Continue => {
            if index_has_conflicts(&service.repo) {
                return Err(GitError::Other(format!(
                    "resolve and stage the remaining conflicts before continuing the {command}"
                )));
            }
            if matches!(pending, Some(PausedAction::KeepStaged { .. })) {
                "--quit"
            } else {
                "--continue"
            }
        }
        SequencerAction::Skip | SequencerAction::Abort
            if matches!(pending, Some(PausedAction::KeepStaged { .. })) =>
        {
            if let Some(PausedAction::KeepStaged { baseline, paths }) = &pending {
                baseline.restore(service, paths)?;
            }
            "--quit"
        }
        SequencerAction::Skip => "--skip",
        SequencerAction::Abort => "--abort",
    };
    run_sequencer(
        service,
        &[command, option],
        &format!("{command} {option}"),
        action != SequencerAction::Abort,
    )?;
    finish(service, command, pending);
    Ok(())
}

pub(super) fn run_sequencer(
    service: &GitService,
    args: &[&str],
    op: &str,
    can_pause: bool,
) -> Result<(), GitError> {
    let output = spawn_git_command_with_env(
        &command_dir(&service.repo)?,
        args,
        op,
        &[("GIT_EDITOR", "true"), ("GIT_SEQUENCE_EDITOR", "true")],
    )?;
    if output.status.success()
        || (can_pause
            && super::working_tree::operation_for_repo(&service.repo).sequencer_command()
                == args.first().copied()
            && index_has_conflicts(&service.repo))
    {
        Ok(())
    } else {
        Err(GitError::Other(format!(
            "{op} failed: {}",
            process_output_detail(&output)
        )))
    }
}

const PAUSED_OPERATION: &str = "git-leviathan-paused-operation";

// The pseudoref identifies this specific single-commit operation. Include
// its modification time so a later repeat of the same pick or revert
// cannot claim a stash left behind by a sequence completed outside the app.
fn paused_operation_key(repo: &Repository, command: &str) -> Option<String> {
    let path = match command {
        "cherry-pick" if repo.state() == git2::RepositoryState::Clean => {
            repo.path().join("MERGE_MSG")
        }
        "cherry-pick" => repo.path().join("CHERRY_PICK_HEAD"),
        "revert" => repo.path().join("REVERT_HEAD"),
        _ => return None,
    };
    let time = path
        .metadata()
        .ok()?
        .modified()
        .ok()?
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?
        .as_nanos();
    Some(format!("{command} {} {time}", repo.head().ok()?.target()?))
}

#[derive(Serialize, Deserialize)]
enum PausedAction {
    RestoreStash(String),
    KeepStaged {
        baseline: InPlaceBaseline,
        paths: Vec<String>,
    },
}

#[derive(Serialize, Deserialize)]
pub(super) struct InPlaceBaseline {
    index: String,
    worktree: String,
    backup: Option<String>,
}

impl InPlaceBaseline {
    pub fn capture(service: &GitService) -> Result<Self, GitError> {
        let head = service
            .repo
            .head()
            .and_then(|h| h.peel_to_commit())
            .map_err(|e| super::helpers::wrap_git2_error("read in-place baseline", e))?;
        let mut baseline = Self {
            index: head.tree_id().to_string(),
            worktree: head.tree_id().to_string(),
            backup: None,
        };
        let output = super::autostash::stash_command(
            service,
            &["stash", "create", "Git Leviathan in-place recovery"],
        )?;
        if !output.status.success() {
            return Err(GitError::StashFailed(process_output_detail(&output)));
        }
        let hash = String::from_utf8_lossy(&output.stdout);
        if !hash.trim().is_empty() {
            let commit = service
                .repo
                .revparse_single(hash.trim())
                .and_then(|o| o.peel_to_commit())
                .map_err(|e| super::helpers::wrap_git2_error("read in-place changes", e))?;
            baseline.index = commit
                .parent(1)
                .map_err(|e| super::helpers::wrap_git2_error("save original index", e))?
                .tree_id()
                .to_string();
            baseline.worktree = commit.tree_id().to_string();
            baseline.backup = Some(commit.id().to_string());
        }
        Ok(baseline)
    }

    pub fn pause(self, service: &GitService, command: &str) -> Result<(), GitError> {
        // Only undo paths actually changed by this operation. Unrelated
        // edits made before or during conflict resolution belong to the user.
        let output = spawn_git_command(
            &command_dir(&service.repo)?,
            &[
                "diff",
                "--cached",
                "--no-renames",
                "--name-only",
                "-z",
                &self.index,
                "--",
            ],
            "identify in-place changes",
        )?;
        if !output.status.success() {
            return Err(GitError::Other(process_output_detail(&output)));
        }
        let paths = output
            .stdout
            .split(|b| *b == 0)
            .filter(|s| !s.is_empty())
            .map(super::paths::from_bytes)
            .collect();
        if let Some(backup) = &self.backup {
            let output = super::autostash::stash_command(
                service,
                &[
                    "stash",
                    "store",
                    "-m",
                    &format!("Git Leviathan in-place {command} recovery"),
                    backup,
                ],
            )?;
            if !output.status.success() {
                return Err(GitError::StashFailed(process_output_detail(&output)));
            }
        }
        remember(
            service,
            command,
            PausedAction::KeepStaged {
                baseline: self,
                paths,
            },
        )
    }

    fn restore(&self, service: &GitService, paths: &[String]) -> Result<(), GitError> {
        let tree = service
            .repo
            .find_tree(
                Oid::from_str(&self.worktree)
                    .map_err(|e| super::helpers::wrap_git2_error("parse original tree", e))?,
            )
            .map_err(|e| super::helpers::wrap_git2_error("open original tree", e))?;
        let mut index = service
            .repo
            .index()
            .map_err(|e| super::helpers::wrap_git2_error("open index", e))?;
        index
            .read(true)
            .map_err(|e| super::helpers::wrap_git2_error("refresh index", e))?;
        let present: Vec<_> = paths
            .iter()
            .filter(|name| {
                let path = super::paths::native(name);
                tree.get_path(&path).is_ok()
                    || (0..=3).any(|stage| index.get_path(&path, stage).is_some())
            })
            .cloned()
            .collect();
        super::working_tree::update_index_paths(
            service,
            &[
                "restore",
                "--staged",
                "--worktree",
                &format!("--source={}", self.worktree),
            ],
            &present,
        )?;
        super::working_tree::update_index_paths(service, &["reset", "--quiet", &self.index], paths)
    }
}

fn remember(service: &GitService, command: &str, action: PausedAction) -> Result<(), GitError> {
    let key = paused_operation_key(&service.repo, command)
        .ok_or_else(|| GitError::Other(format!("cannot identify paused {command}")))?;
    let bytes = serde_json::to_vec(&(key, action))
        .map_err(|e| GitError::Other(format!("encode paused {command}: {e}")))?;
    std::fs::write(service.repo.path().join(PAUSED_OPERATION), bytes)
        .map_err(|e| GitError::Other(format!("save paused {command}: {e}")))
}

pub(super) fn remember_stash(service: &GitService, command: &str, stash: Option<Oid>) {
    if let Some(stash) = stash {
        if remember(
            service,
            command,
            PausedAction::RestoreStash(stash.to_string()),
        )
        .is_err()
        {
            super::notice::GitNotice::StashRetained(format!("Your local changes are in auto-stash {stash}. Apply it after finishing the {command}.")).publish();
        }
    }
}

pub(super) fn operation_in_progress(repo: &Repository) -> bool {
    repo.state() != git2::RepositoryState::Clean || in_place_pick(repo)
}

pub(super) fn in_place_pick(repo: &Repository) -> bool {
    matches!(
        pending_action(repo, "cherry-pick"),
        Some(PausedAction::KeepStaged { .. })
    )
}

fn pending_action(repo: &Repository, command: &str) -> Option<PausedAction> {
    let key = paused_operation_key(repo, command)?;
    let record = std::fs::read(repo.path().join(PAUSED_OPERATION)).ok()?;
    let (saved_key, action): (String, PausedAction) = serde_json::from_slice(&record).ok()?;
    (key == saved_key).then_some(action)
}

fn finish(service: &GitService, command: &str, action: Option<PausedAction>) {
    if service.repo.state() != git2::RepositoryState::Clean {
        return;
    }
    let Some(action) = action else {
        return;
    };
    let _ = std::fs::remove_file(service.repo.path().join(PAUSED_OPERATION));
    match action {
        PausedAction::RestoreStash(hash) => {
            let Ok(stash) = Oid::from_str(&hash) else {
                return;
            };
            if service
                .repo
                .reflog("refs/stash")
                .is_ok_and(|log| log.iter().any(|e| e.id_new() == stash))
            {
                super::autostash::restore_stash(service, Some(stash), command);
            }
        }
        PausedAction::KeepStaged { baseline, .. } => {
            if let Some(hash) = baseline.backup {
                if let Err(e) = super::stashes::drop_stash(service, &hash) {
                    eprintln!(
                        "git_leviathan: could not remove in-place recovery stash {hash}: {e}"
                    );
                }
            }
        }
    }
}
