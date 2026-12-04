use super::helpers::{command_dir, index_has_conflicts, process_output_detail};
use super::process::spawn_git_command_with_env;
use super::GitService;
use crate::services::git_error::GitError;
use git2::Oid;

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
    if super::working_tree::operation_for_state(service.repo.state()) != operation {
        return Err(GitError::Other(format!(
            "there is no {command} in progress"
        )));
    }
    let pending = pending_action(service, command);
    let option = match action {
        SequencerAction::Continue => {
            if index_has_conflicts(&service.repo) {
                return Err(GitError::Other(format!(
                    "resolve and stage the remaining conflicts before continuing the {command}"
                )));
            }
            if matches!(pending, Some(PausedAction::KeepStaged)) {
                "--quit"
            } else {
                "--continue"
            }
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
            && super::working_tree::operation_for_state(service.repo.state()).sequencer_command()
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
fn paused_operation_key(service: &GitService, command: &str) -> Option<String> {
    let name = match command {
        "cherry-pick" => "CHERRY_PICK_HEAD",
        "revert" => "REVERT_HEAD",
        _ => return None,
    };
    let path = service.repo.path().join(name);
    let target = std::fs::read_to_string(&path).ok()?;
    let time = path
        .metadata()
        .ok()?
        .modified()
        .ok()?
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?
        .as_nanos();
    Some(format!("{command} {} {time}", target.trim()))
}

#[derive(Clone, Copy)]
pub(super) enum PausedAction {
    RestoreStash(Oid),
    KeepStaged,
}

pub(super) fn remember(
    service: &GitService,
    command: &str,
    action: PausedAction,
) -> Result<(), GitError> {
    let key = paused_operation_key(service, command)
        .ok_or_else(|| GitError::Other(format!("cannot identify paused {command}")))?;
    let value = match action {
        PausedAction::RestoreStash(stash) => stash.to_string(),
        PausedAction::KeepStaged => "keep-staged".into(),
    };
    std::fs::write(
        service.repo.path().join(PAUSED_OPERATION),
        format!("{key} {value}"),
    )
    .map_err(|e| GitError::Other(format!("save paused {command} state: {e}")))
}

pub(super) fn remember_stash(service: &GitService, command: &str, stash: Option<Oid>) {
    if let Some(stash) = stash {
        if remember(service, command, PausedAction::RestoreStash(stash)).is_err() {
            super::notice::GitNotice::StashRetained(format!(
                "Your local changes are in auto-stash {stash}. Apply it after finishing the {command}."
            )).publish();
        }
    }
}

fn pending_action(service: &GitService, command: &str) -> Option<PausedAction> {
    let key = paused_operation_key(service, command)?;
    let record = std::fs::read_to_string(service.repo.path().join(PAUSED_OPERATION)).ok()?;
    let (saved_key, value) = record.rsplit_once(' ')?;
    if saved_key != key {
        return None;
    }
    match value {
        "keep-staged" => Some(PausedAction::KeepStaged),
        _ => Oid::from_str(value).ok().map(PausedAction::RestoreStash),
    }
}

fn finish(service: &GitService, command: &str, action: Option<PausedAction>) {
    if service.repo.state() != git2::RepositoryState::Clean || action.is_none() {
        return;
    }
    let _ = std::fs::remove_file(service.repo.path().join(PAUSED_OPERATION));
    if let Some(PausedAction::RestoreStash(stash)) = action {
        // A stash popped or dropped manually from another worktree is already handled.
        if service
            .repo
            .reflog("refs/stash")
            .is_ok_and(|log| log.iter().any(|e| e.id_new() == stash))
        {
            super::autostash::restore_stash(service, Some(stash), command);
        }
    }
}
