//! Shared helpers used by the command-result dispatchers.
//!
//! These started as private methods on `RepositoryScreen`; they moved out
//! during the package-layout extraction because the command modules needed to call
//! them and `pub fn` on the screen would leak internals to the `Screen`
//! trait impl. As free functions they live beside their callers.

use iced::Task;

use crate::{
    message::Message,
    services::COMMIT_LOAD_LIMIT,
    view_model::{LoadedBranchMergeOutcome, LoadedRefs, LoadedRemoteCheckoutOutcome, LoadedRepo},
    work::git_read_work,
};

use super::super::commit_search;
use super::super::overlays::conflict_checkout;
use super::super::panels::center::CenterPanel;
use super::super::panels::diff::DirtyDiffSyncResult;
use super::super::state::{PendingFocus, RepositoryData};
use super::super::{RepositoryMessage, RepositoryScreen};

pub(in crate::screens::repository) fn load_more_commits(
    screen: &mut RepositoryScreen,
) -> Task<Message> {
    let loaded = screen.data.snapshot.commits().len();
    let additional = if screen
        .data
        .commit_search
        .as_ref()
        .is_some_and(|search| search.is_dimming_active())
    {
        loaded.max(COMMIT_LOAD_LIMIT)
    } else {
        COMMIT_LOAD_LIMIT
    };
    let next_commit_limit = loaded.saturating_add(additional);
    let repo_version = screen.panels.center.repo_version;
    let repo = screen.fleet.active().clone();
    let presenter = screen.presenter.clone();
    let tab_id = screen.tab_id;
    let repo_path = screen.fleet.active_path().display().to_string();
    Task::perform(
        git_read_work(move || {
            let _span = crate::perf::Span::new("git.full_repo_load")
                .field("tab", tab_id)
                .field("repo", &repo_path)
                .field("limit", next_commit_limit);
            repo.load_repo(next_commit_limit)
                .map(|s| presenter.project_loaded(s))
        }),
        move |result| {
            Message::tab(
                tab_id,
                RepositoryMessage::MoreCommitsLoaded {
                    repo_version,
                    result,
                },
            )
        },
    )
}

pub(in crate::screens::repository) fn load_more_commits_for_pending_focus(
    screen: &mut RepositoryScreen,
) -> Task<Message> {
    if screen.panels.center.loading_more_commits || !screen.panels.center.has_more_commits {
        if !screen.panels.center.has_more_commits {
            screen.data.pending_focus = None;
        }
        return Task::none();
    }

    screen.panels.center.loading_more_commits = true;
    load_more_commits(screen)
}

pub(in crate::screens::repository) fn try_resolve_pending_focus(
    screen: &mut RepositoryScreen,
) -> Option<Task<Message>> {
    let focus = screen.data.pending_focus.clone()?;
    let idx = match &focus {
        PendingFocus::Stash { key } => screen.data.stash_commit_index(key),
        PendingFocus::Commit { hash } => screen.data.commit_index_for_hash(hash),
    };
    if let Some(idx) = idx {
        let select_action = screen.panels.center.select_commit(
            idx,
            &mut screen.data.selection,
            &mut screen.data.branch_popout,
        );
        screen.data.pending_focus = None;
        let select_msg = screen.handle_center_action(select_action);
        let scroll_msg = screen
            .panels
            .center
            .scroll_to_commit(idx)
            .unwrap_or(Task::none());
        Some(Task::batch(vec![select_msg, scroll_msg]))
    } else if screen.panels.center.has_more_commits {
        Some(load_more_commits_for_pending_focus(screen))
    } else {
        screen.data.pending_focus = None;
        None
    }
}

pub(in crate::screens::repository) fn handle_repo_loaded(
    screen: &mut RepositoryScreen,
    loaded: LoadedRepo,
) -> Task<Message> {
    let has_more_commits = loaded.has_more_commits;
    let (prior_anchor_hash, prior_selected_hashes) = capture_selection_hashes(&screen.data);
    screen.data.replace_loaded(loaded);
    screen.panels.center.on_repo_loaded(
        screen.data.snapshot.commits(),
        has_more_commits,
        &mut screen.data.branch_popout,
    );
    // Re-anchor the selection by hash: checkout/reset/pull can shrink or
    // rewrite history, leaving the old index out of range or pointing at an
    // unrelated commit.
    restore_selection_by_hash(&mut screen.data, prior_anchor_hash, prior_selected_hashes);
    let search = commit_search::refresh_matches(screen);

    let reload_dirty_diff = sync_dirty_diff_after_reload(screen);

    let primary = try_resolve_pending_focus(screen).unwrap_or_else(Task::none);
    let load_selected = load_selected_commit_diff_task(screen);
    Task::batch(vec![primary, load_selected, reload_dirty_diff, search])
}

pub(in crate::screens::repository) fn pending_reload_task_after_write(
    screen: &mut RepositoryScreen,
    task: Task<Message>,
) -> Task<Message> {
    // Clear the suppressed-watcher flag without chaining a reload. Every write
    // that touches `.git` (notably staging/unstaging, which writes
    // `.git/index`) trips the file watcher itself, so unconditionally replaying
    // a full `load_repo` here turned the cheap dirty-only stage path into a
    // full repository reload on every click — flooding the gateway lock and
    // making staging (and tab rehydrates queued behind it) crawl. The rare
    // case this guarded — an *external* change during an in-flight write whose
    // arm doesn't reload — is not worth that cost; a genuine external change
    // still surfaces on the next file-watcher event or user action.
    screen.data.operations.take_pending_watcher_reload();
    task
}

pub(in crate::screens::repository) fn sync_dirty_diff_after_reload(
    screen: &mut RepositoryScreen,
) -> Task<Message> {
    let tab_id = screen.tab_id;
    let span = crate::perf::Span::new("git.dirty_index_reload")
        .field("tab", tab_id)
        .field("repo", screen.fleet.active_path().display());
    let request = {
        let dirty_commit = screen
            .data
            .snapshot
            .commits()
            .first()
            .filter(|c| c.kind == crate::core::CommitKind::Dirty);
        screen
            .panels
            .diff
            .dirty_diff_sync_request_after_reload(dirty_commit)
    };
    let Some(request) = request else {
        span.finish_with("task_created", false);
        return Task::none();
    };
    span.finish_with("task_created", true);
    let repo = screen.fleet.active().clone();
    Task::perform(
        git_read_work(move || {
            let _span = crate::perf::Span::new("git.dirty_signature")
                .field("tab", tab_id)
                .field("path", &request.path)
                .field("staged", request.is_staged);
            Ok(DirtyDiffSyncResult {
                path: request.path.clone(),
                is_staged: request.is_staged,
                force_reload: request.force_reload,
                signature: repo.compute_dirty_file_signature(&request.path, request.is_staged),
            })
        }),
        move |result| Message::tab(tab_id, RepositoryMessage::DirtyDiffSyncChecked(result)),
    )
}

/// If the currently selected commit needs its diff loaded, produce a task
/// that loads it. Shared by full-reload and refs-reload paths so the details
/// panel does not get stuck on "Loading files…" when the selection shifts
/// onto a commit whose diff has not yet been cached.
pub(in crate::screens::repository) fn load_selected_commit_diff_task(
    screen: &mut RepositoryScreen,
) -> Task<Message> {
    let idx = screen.data.selection.selected_commit();
    if !screen.data.commit_needs_diff(idx) {
        return Task::none();
    }
    let Some(hash) = screen.data.commit_hash(idx) else {
        return Task::none();
    };
    let repo = screen.fleet.active().clone();
    let tab_id = screen.tab_id;
    let repo_path = screen.fleet.active_path().display().to_string();
    let hash_for_log = hash.clone();
    Task::perform(
        git_read_work(move || {
            let _span = crate::perf::Span::new("git.commit_diff_stats_load")
                .field("tab", tab_id)
                .field("repo", &repo_path)
                .field("commit_idx", idx)
                .field("hash", &hash_for_log);
            repo.load_commit_diff(idx, &hash)
        }),
        move |result| Message::tab(tab_id, RepositoryMessage::CommitDiffLoaded(result)),
    )
}

/// Capture the hashes of the anchor and every selected commit from the
/// current snapshot. Used as the first half of a hash-preserving reload so
/// selection can be re-located by hash after `data` is swapped.
pub(in crate::screens::repository) fn capture_selection_hashes(
    data: &RepositoryData,
) -> (Option<PendingFocus>, Vec<PendingFocus>) {
    let identity = |idx| {
        if let Some(stash) = data.stash_info_for_commit(idx) {
            Some(PendingFocus::Stash {
                key: stash.key.clone(),
            })
        } else {
            data.snapshot
                .commits()
                .get(idx)
                .map(|c| PendingFocus::Commit {
                    hash: c.hash.clone(),
                })
        }
    };
    let anchor_hash = identity(data.selection.anchor());
    let selected_hashes = data
        .selection
        .selected_indices()
        .into_iter()
        .filter_map(identity)
        .collect();
    (anchor_hash, selected_hashes)
}

/// Second half of a hash-preserving reload: re-anchor selection onto the
/// new commit list by looking up prior hashes. Falls back to HEAD when no
/// prior hash survives — covers force-pushes, branch switches, and the
/// external-WIP-commit case where the prior Dirty anchor had hash `""` that
/// no longer matches anything in the snapshot.
pub(in crate::screens::repository) fn restore_selection_by_hash(
    data: &mut RepositoryData,
    prior_anchor_hash: Option<PendingFocus>,
    prior_selected_hashes: Vec<PendingFocus>,
) {
    let (new_anchor, new_indices): (Option<usize>, Vec<usize>) = {
        let new_commits = data.snapshot.commits();
        let index = |target: &PendingFocus| match target {
            PendingFocus::Stash { key } => data.stash_commit_index(key),
            PendingFocus::Commit { hash } => new_commits.iter().position(|c| &c.hash == hash),
        };
        let new_indices = prior_selected_hashes.iter().filter_map(index).collect();
        let new_anchor = prior_anchor_hash.as_ref().and_then(index);
        (new_anchor, new_indices)
    };

    match (new_anchor, new_indices.is_empty()) {
        (Some(anchor), false) => {
            let mut indices = new_indices;
            if !indices.contains(&anchor) {
                indices.push(anchor);
            }
            data.selection.replace_with_set(anchor, &indices);
        }
        (None, false) => {
            let anchor = new_indices[0];
            data.selection.replace_with_set(anchor, &new_indices);
        }
        (None, true)
            if prior_anchor_hash.is_none()
                && data
                    .snapshot
                    .commits()
                    .first()
                    .is_some_and(|c| c.operation != crate::core::WorkingTreeOperation::None) =>
        {
            data.selection.replace_with_single(0);
        }
        _ => {
            let head_idx = data
                .snapshot
                .head_hash()
                .and_then(|head| data.snapshot.commits().iter().position(|c| c.hash == head))
                .unwrap_or(0);
            data.selection.replace_with_single(head_idx);
        }
    }
}

pub(in crate::screens::repository) fn handle_remote_checkout(
    screen: &mut RepositoryScreen,
    outcome: LoadedRemoteCheckoutOutcome,
) -> Task<Message> {
    match outcome {
        LoadedRemoteCheckoutOutcome::Success(_) => {
            screen.data.pending_focus = None;
            screen.reload_task()
        }
        LoadedRemoteCheckoutOutcome::LocalBranchConflict {
            branch_name,
            remote_ref,
            different_upstream,
        } => {
            screen
                .overlay_manager
                .open_toolbar_dialog(conflict_checkout::dialog(conflict_checkout::State {
                    branch_name,
                    remote_ref,
                    different_upstream,
                    new_branch_input: String::new(),
                }));
            Task::none()
        }
    }
}

/// Focus the operation controls when a merge, pull or rebase pauses for input.
pub(super) fn handle_integration_result(
    screen: &mut RepositoryScreen,
    loaded: LoadedRepo,
) -> Task<Message> {
    let paused = loaded
        .projection
        .commits
        .first()
        .is_some_and(|commit| commit.operation != crate::core::WorkingTreeOperation::None);
    let task = handle_repo_loaded(screen, loaded);
    if paused {
        screen.data.selection.replace_with_single(0);
    }
    task
}

pub(in crate::screens::repository) fn handle_branch_merge_outcome(
    screen: &mut RepositoryScreen,
    source: String,
    target: String,
    outcome: LoadedBranchMergeOutcome,
) -> Task<Message> {
    match outcome {
        LoadedBranchMergeOutcome::Merged(loaded) => handle_repo_loaded(screen, loaded),
        LoadedBranchMergeOutcome::Conflicted(loaded) => {
            screen.panels.detail.set_commit_message_from_merge(
                source.strip_prefix("refs/remotes/").unwrap_or(&source),
                &target,
            );
            handle_integration_result(screen, loaded)
        }
    }
}

/// Apply a post-fetch refs reload. Deliberately a free function so its
/// parameter list enumerates the only state the fetch path may touch.
/// `overlay_panel`, `commit_details_panel`, `diff_panel`, and their children
/// cannot be referenced from here — the architectural guarantee is enforced
/// by the function signature.
pub(in crate::screens::repository) fn apply_fetched_refs(
    data: &mut RepositoryData,
    panel: &mut CenterPanel,
    refs: LoadedRefs,
) {
    let (prior_anchor_hash, prior_selected_hashes) = capture_selection_hashes(data);
    let has_more = refs.has_more_commits;

    data.apply_refs_update(refs);
    panel.on_refs_updated(data.snapshot.commits(), has_more, &mut data.branch_popout);

    restore_selection_by_hash(data, prior_anchor_hash, prior_selected_hashes);
}
