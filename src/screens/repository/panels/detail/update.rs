//! Detail panel action handler. Migrated out of `RepositoryScreen` as part of
//! the package-layout extraction.

use iced::{clipboard, Point, Task};

use crate::{
    core::CommitKind,
    message::Message,
    services::GitError,
    toast::ToastData,
    work::{git_read_work, git_write_work, timer_work},
};

use super::super::super::{
    overlays::{discard, modify_delete_conflict},
    panel_messages::DetailAction,
    state::{FocusedPanel, OperationKind, PendingFocus},
    RepositoryMessage,
};
use super::super::center::CenterPanel;
use super::super::diff::{update_diff, DiffPanel};
use super::super::sidebar::try_resolve_pending_focus;
use super::super::ScreenCtx;
use super::state::{DetailFileNavigation, DirtyFileSelectionMode, DirtyFileStatus};
use super::{dirty_commit_message_text, split_commit_message, DetailPanel};

pub(in crate::screens::repository) fn update(
    panel: &mut DetailPanel,
    action: DetailAction,
    ctx: &mut ScreenCtx<'_>,
    repository_panel: &mut CenterPanel,
    diff_panel: &mut DiffPanel,
) -> Task<Message> {
    if action_focuses_detail(&action) {
        ctx.input.focused_panel = FocusedPanel::Detail;
    }

    match action {
        DetailAction::NavigateFileUp => panel.select_file(
            DetailFileNavigation::Previous,
            ctx.data,
            &ctx.data.selection,
            ctx.merged_diff.result(),
        ),
        DetailAction::NavigateFileDown => panel.select_file(
            DetailFileNavigation::Next,
            ctx.data,
            &ctx.data.selection,
            ctx.merged_diff.result(),
        ),
        DetailAction::NavigateFileFirst => panel.select_file(
            DetailFileNavigation::First,
            ctx.data,
            &ctx.data.selection,
            ctx.merged_diff.result(),
        ),
        DetailAction::NavigateFileLast => panel.select_file(
            DetailFileNavigation::Last,
            ctx.data,
            &ctx.data.selection,
            ctx.merged_diff.result(),
        ),
        DetailAction::ExtendFileSelectionUp => extend_file_selection(
            panel,
            DetailFileNavigation::Previous,
            ctx,
            repository_panel,
            diff_panel,
        ),
        DetailAction::ExtendFileSelectionDown => extend_file_selection(
            panel,
            DetailFileNavigation::Next,
            ctx,
            repository_panel,
            diff_panel,
        ),
        DetailAction::ExtendFileSelectionFirst => extend_file_selection(
            panel,
            DetailFileNavigation::First,
            ctx,
            repository_panel,
            diff_panel,
        ),
        DetailAction::ExtendFileSelectionLast => extend_file_selection(
            panel,
            DetailFileNavigation::Last,
            ctx,
            repository_panel,
            diff_panel,
        ),
        DetailAction::OpenSelectedFile => {
            let Some(action) = panel.open_selected_file_action(
                ctx.data,
                &ctx.data.selection,
                ctx.merged_diff.result(),
            ) else {
                return Task::none();
            };
            update(panel, action, ctx, repository_panel, diff_panel)
        }
        DetailAction::DirtyFileClicked { path, is_staged } => {
            let mode = dirty_selection_mode(ctx.input.modifiers);
            panel.select_dirty_file_from_click(
                path.clone(),
                is_staged,
                ctx.data,
                &ctx.data.selection,
                mode,
            );
            if mode != DirtyFileSelectionMode::Replace {
                if diff_panel.is_active() {
                    diff_panel.close();
                    return repository_panel.restore_center_list_scroll();
                }
                return Task::none();
            }
            open_dirty_file(path, is_staged, ctx, repository_panel, diff_panel)
        }
        DetailAction::DirtyFileOpened { path, is_staged } => {
            open_dirty_file(path, is_staged, ctx, repository_panel, diff_panel)
        }
        DetailAction::DirtyConflictProbed {
            path,
            is_staged,
            selected_idx,
            result,
        } => open_dirty_conflict_resolved(
            path,
            is_staged,
            selected_idx,
            result,
            ctx,
            repository_panel,
            diff_panel,
        ),
        DetailAction::DirtyFileRightClicked(path) => {
            if ctx.overlay_manager.is_conflict_checkout_dialog_open()
                || ctx.overlay_manager.is_delete_branch_dialog_open()
                || ctx.overlay_manager.is_rename_branch_dialog_open()
                || ctx.overlay_manager.is_create_branch_dialog_open()
            {
                ctx.overlay_manager.close();
            }
            let position = ctx.input.last_pointer_position.unwrap_or(Point::ORIGIN);
            ctx.data
                .branch_popout
                .open_dirty_file_context_menu(path, position);
            Task::none()
        }
        DetailAction::StageFile(path) => {
            let Some(operation_id) = ctx
                .data
                .operations
                .begin_write_kind(OperationKind::StageFile)
            else {
                return Task::none();
            };
            panel.prepare_dirty_reselection_after_write(
                operation_id,
                std::slice::from_ref(&path),
                DirtyFileStatus::Unstaged,
                ctx.data,
                &ctx.data.selection,
            );
            let repo = ctx.repository.clone();
            let presenter = ctx.presenter.clone();
            let tab_id = ctx.tab_id;
            let repo_path = ctx.fleet.active_path().display().to_string();
            let path_for_log = path.clone();
            Task::perform(
                git_write_work(move || {
                    let _span = crate::perf::Span::new("git.stage")
                        .field("tab", tab_id)
                        .field("repo", &repo_path)
                        .field("path", &path_for_log);
                    repo.stage_file_and_load_dirty(&path)
                        .map(|s| presenter.project_dirty_index(s))
                }),
                move |result| {
                    Message::tab(
                        tab_id,
                        RepositoryMessage::DirtyIndexReloaded {
                            operation_id,
                            result,
                        },
                    )
                },
            )
        }
        DetailAction::StageAll => {
            let Some(operation_id) = ctx
                .data
                .operations
                .begin_write_kind(OperationKind::StageAll)
            else {
                return Task::none();
            };
            let repo = ctx.repository.clone();
            let presenter = ctx.presenter.clone();
            let tab_id = ctx.tab_id;
            let repo_path = ctx.fleet.active_path().display().to_string();
            Task::perform(
                git_write_work(move || {
                    let _span = crate::perf::Span::new("git.stage")
                        .field("tab", tab_id)
                        .field("repo", &repo_path)
                        .field("path", "*");
                    repo.stage_all_dirty_changes_and_load_dirty()
                        .map(|s| presenter.project_dirty_index(s))
                }),
                move |result| {
                    Message::tab(
                        tab_id,
                        RepositoryMessage::DirtyIndexReloaded {
                            operation_id,
                            result,
                        },
                    )
                },
            )
        }
        DetailAction::StageSelectedFiles => {
            let paths = panel.selected_dirty_paths_for_status(
                ctx.data,
                &ctx.data.selection,
                DirtyFileStatus::Unstaged,
            );
            if paths.is_empty() {
                return Task::none();
            }
            let Some(operation_id) = ctx
                .data
                .operations
                .begin_write_kind(OperationKind::StageFile)
            else {
                return Task::none();
            };
            panel.prepare_dirty_reselection_after_write(
                operation_id,
                &paths,
                DirtyFileStatus::Unstaged,
                ctx.data,
                &ctx.data.selection,
            );
            let repo = ctx.repository.clone();
            let presenter = ctx.presenter.clone();
            let tab_id = ctx.tab_id;
            let repo_path = ctx.fleet.active_path().display().to_string();
            let count = paths.len();
            Task::perform(
                git_write_work(move || {
                    let _span = crate::perf::Span::new("git.stage")
                        .field("tab", tab_id)
                        .field("repo", &repo_path)
                        .field("path_count", count);
                    repo.stage_files_and_load_dirty(&paths)
                        .map(|s| presenter.project_dirty_index(s))
                }),
                move |result| {
                    Message::tab(
                        tab_id,
                        RepositoryMessage::DirtyIndexReloaded {
                            operation_id,
                            result,
                        },
                    )
                },
            )
        }
        DetailAction::UnstageFile(path) => {
            let Some(operation_id) = ctx
                .data
                .operations
                .begin_write_kind(OperationKind::UnstageFile)
            else {
                return Task::none();
            };
            panel.prepare_dirty_reselection_after_write(
                operation_id,
                std::slice::from_ref(&path),
                DirtyFileStatus::Staged,
                ctx.data,
                &ctx.data.selection,
            );
            let repo = ctx.repository.clone();
            let presenter = ctx.presenter.clone();
            let tab_id = ctx.tab_id;
            let repo_path = ctx.fleet.active_path().display().to_string();
            let path_for_log = path.clone();
            Task::perform(
                git_write_work(move || {
                    let _span = crate::perf::Span::new("git.unstage")
                        .field("tab", tab_id)
                        .field("repo", &repo_path)
                        .field("path", &path_for_log);
                    repo.unstage_file_and_load_dirty(&path)
                        .map(|s| presenter.project_dirty_index(s))
                }),
                move |result| {
                    Message::tab(
                        tab_id,
                        RepositoryMessage::DirtyIndexReloaded {
                            operation_id,
                            result,
                        },
                    )
                },
            )
        }
        DetailAction::UnstageAll => {
            let Some(operation_id) = ctx
                .data
                .operations
                .begin_write_kind(OperationKind::UnstageAll)
            else {
                return Task::none();
            };
            let repo = ctx.repository.clone();
            let presenter = ctx.presenter.clone();
            let tab_id = ctx.tab_id;
            let repo_path = ctx.fleet.active_path().display().to_string();
            Task::perform(
                git_write_work(move || {
                    let _span = crate::perf::Span::new("git.unstage")
                        .field("tab", tab_id)
                        .field("repo", &repo_path)
                        .field("path", "*");
                    repo.unstage_all_dirty_changes_and_load_dirty()
                        .map(|s| presenter.project_dirty_index(s))
                }),
                move |result| {
                    Message::tab(
                        tab_id,
                        RepositoryMessage::DirtyIndexReloaded {
                            operation_id,
                            result,
                        },
                    )
                },
            )
        }
        DetailAction::UnstageSelectedFiles => {
            let paths = panel.selected_dirty_paths_for_status(
                ctx.data,
                &ctx.data.selection,
                DirtyFileStatus::Staged,
            );
            if paths.is_empty() {
                return Task::none();
            }
            let Some(operation_id) = ctx
                .data
                .operations
                .begin_write_kind(OperationKind::UnstageFile)
            else {
                return Task::none();
            };
            panel.prepare_dirty_reselection_after_write(
                operation_id,
                &paths,
                DirtyFileStatus::Staged,
                ctx.data,
                &ctx.data.selection,
            );
            let repo = ctx.repository.clone();
            let presenter = ctx.presenter.clone();
            let tab_id = ctx.tab_id;
            let repo_path = ctx.fleet.active_path().display().to_string();
            let count = paths.len();
            Task::perform(
                git_write_work(move || {
                    let _span = crate::perf::Span::new("git.unstage")
                        .field("tab", tab_id)
                        .field("repo", &repo_path)
                        .field("path_count", count);
                    repo.unstage_files_and_load_dirty(&paths)
                        .map(|s| presenter.project_dirty_index(s))
                }),
                move |result| {
                    Message::tab(
                        tab_id,
                        RepositoryMessage::DirtyIndexReloaded {
                            operation_id,
                            result,
                        },
                    )
                },
            )
        }
        DetailAction::MarkConflictResolved(path) => {
            let Some(operation_id) = ctx
                .data
                .operations
                .begin_write_kind(OperationKind::ResolveConflict)
            else {
                return Task::none();
            };
            let repo = ctx.repository.clone();
            let presenter = ctx.presenter.clone();
            let tab_id = ctx.tab_id;
            Task::perform(
                git_write_work(move || {
                    repo.mark_conflict_resolved(&path)
                        .map(|s| presenter.project_loaded(s))
                }),
                move |result| {
                    Message::tab(
                        tab_id,
                        RepositoryMessage::DirtyIndexChanged {
                            operation_id: Some(operation_id),
                            result,
                        },
                    )
                },
            )
        }
        DetailAction::MarkAllConflictsResolved => {
            let Some(operation_id) = ctx
                .data
                .operations
                .begin_write_kind(OperationKind::ResolveConflict)
            else {
                return Task::none();
            };
            let repo = ctx.repository.clone();
            let presenter = ctx.presenter.clone();
            let tab_id = ctx.tab_id;
            Task::perform(
                git_write_work(move || {
                    repo.mark_all_conflicts_resolved()
                        .map(|s| presenter.project_loaded(s))
                }),
                move |result| {
                    Message::tab(
                        tab_id,
                        RepositoryMessage::DirtyIndexChanged {
                            operation_id: Some(operation_id),
                            result,
                        },
                    )
                },
            )
        }
        DetailAction::DiscardAllRequested => {
            if ctx.data.operations.is_writing() {
                return Task::none();
            }
            open_discard_dialog(ctx, discard::Target::All)
        }
        DetailAction::DiscardSelectedFilesRequested => {
            if ctx.data.operations.is_writing() {
                return Task::none();
            }
            let paths = panel.selected_dirty_paths_for_discard(ctx.data, &ctx.data.selection);
            let count = panel.selected_dirty_count(ctx.data, &ctx.data.selection);
            if paths.is_empty() || count == 0 {
                return Task::none();
            }
            open_discard_dialog(ctx, discard::Target::Files { paths, count })
        }
        DetailAction::DiscardFileRequested(path) => {
            if ctx.data.operations.is_writing() {
                return Task::none();
            }
            open_discard_dialog(ctx, discard::Target::File(path))
        }
        DetailAction::CommitConfirmed => {
            let message = dirty_commit_message_text(&panel.dirty_commit_message);
            let use_merge_message = message.is_empty()
                && ctx.data.snapshot.commits().first().is_some_and(|commit| {
                    commit.operation == crate::core::WorkingTreeOperation::Merge
                });
            let (summary, description) = split_commit_message(&message);
            if summary.is_empty() && !use_merge_message {
                return Task::none();
            }
            let Some(operation_id) = ctx.data.operations.begin_write_kind(OperationKind::Commit)
            else {
                return Task::none();
            };
            let repo = ctx.repository.clone();
            let presenter = ctx.presenter.clone();
            let tab_id = ctx.tab_id;
            let repo_path = ctx.fleet.active_path().display().to_string();
            Task::perform(
                git_write_work(move || {
                    let _span = crate::perf::Span::new("git.commit")
                        .field("tab", tab_id)
                        .field("repo", &repo_path)
                        .field("summary_len", summary.len())
                        .field("description_len", description.len());
                    repo.commit_dirty_changes(&summary, &description)
                        .map(|s| presenter.project_loaded(s))
                }),
                move |result| {
                    Message::tab(
                        tab_id,
                        RepositoryMessage::DirtyCommitCreated {
                            operation_id,
                            result,
                        },
                    )
                },
            )
        }
        DetailAction::ResumeSequencer(operation, action) => {
            let Some(operation_id) = ctx.data.operations.begin_write() else {
                return Task::none();
            };
            let repo = ctx.repository.clone();
            let presenter = ctx.presenter.clone();
            let tab_id = ctx.tab_id;
            Task::perform(
                git_write_work(move || {
                    repo.resume_sequencer(operation, action)
                        .map(|s| presenter.project_loaded(s))
                }),
                move |result| {
                    Message::tab(
                        tab_id,
                        RepositoryMessage::WriteRepoLoaded {
                            operation_id,
                            result,
                        },
                    )
                },
            )
        }
        DetailAction::AbortMergeConfirmed => {
            let Some(operation_id) = ctx
                .data
                .operations
                .begin_write_kind(OperationKind::AbortMerge)
            else {
                return Task::none();
            };
            let repo = ctx.repository.clone();
            let presenter = ctx.presenter.clone();
            let tab_id = ctx.tab_id;
            Task::perform(
                git_write_work(move || repo.abort_merge().map(|s| presenter.project_loaded(s))),
                move |result| {
                    Message::tab(
                        tab_id,
                        RepositoryMessage::DirtyMergeAborted {
                            operation_id,
                            result,
                        },
                    )
                },
            )
        }
        DetailAction::CommitFileClicked { commit_idx, path } => {
            panel.select_commit_file(commit_idx, path.clone());
            if diff_panel.is_active() {
                let already_shown = diff_panel
                    .commit_file_diff
                    .as_ref()
                    .is_some_and(|d| d.commit_idx == commit_idx && d.file_path == path);
                if already_shown {
                    diff_panel.close();
                    return repository_panel.restore_center_list_scroll();
                }
            }
            let Some(commit) = ctx.data.snapshot.commits().get(commit_idx) else {
                return Task::none();
            };
            let commit_files = ctx
                .data
                .cache
                .state(commit_idx)
                .map(|d| d.files.as_slice())
                .unwrap_or_default();

            let selected_idx = commit_files
                .iter()
                .enumerate()
                .find(|(_, f)| f.path == path)
                .map(|(i, _)| i)
                .unwrap_or(0);

            let commit_hash = commit.hash.clone();
            ctx.data.commit_search = None;
            let follow_up =
                diff_panel.open_commit_file(commit_idx, commit_hash, path, selected_idx);
            update_diff(diff_panel, follow_up, ctx)
        }
        DetailAction::CloseDirtyFileDiff => {
            diff_panel.close();
            repository_panel.restore_center_list_scroll()
        }
        DetailAction::MergedFileClicked { path } => {
            panel.select_merged_file(path.clone());
            if diff_panel.is_active() {
                let already_shown = diff_panel
                    .merged_file_diff
                    .as_ref()
                    .is_some_and(|d| d.file_path == path);
                if already_shown {
                    diff_panel.close();
                    return repository_panel.restore_center_list_scroll();
                }
            }
            let Some(merged) = ctx.merged_diff.result() else {
                return Task::none();
            };
            let selected_idx = merged
                .files
                .iter()
                .enumerate()
                .find(|(_, f)| f.path == path)
                .map(|(i, _)| i)
                .unwrap_or(0);

            let hashes = merged.hashes.clone();
            ctx.data.commit_search = None;
            let follow_up = diff_panel.open_merged_file(hashes, path, selected_idx);
            update_diff(diff_panel, follow_up, ctx)
        }
        DetailAction::FileListScrolled { kind, viewport } => {
            panel.set_file_list_viewport(kind, viewport);
            Task::none()
        }
        DetailAction::CommitMessageAction(action) => {
            panel.dirty_commit_message.perform(action);
            Task::none()
        }
        DetailAction::RewordStarted {
            hash,
            original_message,
        } => {
            let source = ctx.rewrite_source();
            panel.start_reword(hash.clone(), original_message, source.clone());
            let tab_id = ctx.tab_id;
            Task::perform(
                git_read_work(move || {
                    let count = source.descendant_count(&hash);
                    Ok(DetailAction::RewordPreviewLoaded {
                        source,
                        hash,
                        count,
                    })
                }),
                move |result| {
                    Message::tab(
                        tab_id,
                        RepositoryMessage::Detail(result.unwrap_or(DetailAction::None)),
                    )
                },
            )
        }
        DetailAction::RewordPreviewLoaded {
            source,
            hash,
            count,
        } => {
            panel.set_reword_preview(&source, &hash, count);
            Task::none()
        }
        DetailAction::RewordCanceled => {
            panel.cancel_reword();
            Task::none()
        }
        DetailAction::RewordMessageAction(action) => {
            panel.perform_reword_action(action);
            Task::none()
        }
        DetailAction::RewordConfirmed => {
            let Some((hash, message, source)) = panel.reword_active() else {
                return Task::none();
            };
            if message.is_empty() {
                return Task::none();
            }
            let Some(operation_id) = ctx.data.operations.begin_write() else {
                return Task::none();
            };
            let hash = hash.to_string();
            let source = source.clone();
            let repo = ctx.repository.clone();
            let presenter = ctx.presenter.clone();
            let tab_id = ctx.tab_id;
            Task::perform(
                git_write_work(move || {
                    repo.reword_commit(hash, message, &source)
                        .map(|s| presenter.project_loaded(s))
                }),
                move |result| {
                    Message::tab(
                        tab_id,
                        RepositoryMessage::RewordCompleted {
                            operation_id: Some(operation_id),
                            result,
                        },
                    )
                },
            )
        }
        DetailAction::CopyCommitShaRequested(hash) => {
            panel.set_copied_sha_flash();
            let tab_id = ctx.tab_id;
            let clipboard_task = clipboard::write::<Message>(hash);
            let delay = std::time::Duration::from_millis(1000);
            let clear_task = Task::perform(timer_work(delay), move |_| {
                Message::tab(
                    tab_id,
                    RepositoryMessage::Detail(DetailAction::ClearCopyShaFlash),
                )
            });
            Task::batch(vec![clipboard_task, clear_task])
        }
        DetailAction::ClearCopyShaFlash => {
            panel.clear_copied_sha_flash();
            Task::none()
        }
        DetailAction::ParentCommitPressed(hash) => {
            ctx.data.pending_focus = Some(PendingFocus::Commit { hash });
            try_resolve_pending_focus(ctx, repository_panel).unwrap_or(Task::none())
        }
        DetailAction::None => Task::none(),
    }
}

fn open_discard_dialog(ctx: &mut ScreenCtx<'_>, target: discard::Target) -> Task<Message> {
    let snapshot = &ctx.data.snapshot;
    let Some(row) = snapshot
        .commits()
        .first()
        .filter(|row| row.kind == CommitKind::Dirty)
    else {
        return Task::none();
    };
    let source = crate::services::DiscardSource {
        worktree: ctx.fleet.active_path().to_string_lossy().into_owned(),
        branch: snapshot.current_branch().to_owned(),
        head: snapshot.head_hash().map(str::to_owned),
        shown_paths: row
            .staged_files
            .iter()
            .chain(&row.unstaged_files)
            .chain(&row.conflicted_files)
            .map(|file| file.path.clone())
            .collect(),
    };
    ctx.data.branch_popout.close_context_menu();
    ctx.overlay_manager
        .open_toolbar_dialog(discard::dialog(discard::State { target, source }));
    Task::none()
}

fn action_focuses_detail(action: &DetailAction) -> bool {
    matches!(
        action,
        DetailAction::DirtyFileClicked { .. }
            | DetailAction::DirtyFileOpened { .. }
            | DetailAction::DirtyFileRightClicked(_)
            | DetailAction::StageFile(_)
            | DetailAction::StageAll
            | DetailAction::StageSelectedFiles
            | DetailAction::UnstageFile(_)
            | DetailAction::UnstageAll
            | DetailAction::UnstageSelectedFiles
            | DetailAction::MarkConflictResolved(_)
            | DetailAction::MarkAllConflictsResolved
            | DetailAction::DiscardAllRequested
            | DetailAction::DiscardSelectedFilesRequested
            | DetailAction::DiscardFileRequested(_)
            | DetailAction::CommitConfirmed
            | DetailAction::ResumeSequencer(..)
            | DetailAction::AbortMergeConfirmed
            | DetailAction::CommitFileClicked { .. }
            | DetailAction::MergedFileClicked { .. }
            | DetailAction::CloseDirtyFileDiff
            | DetailAction::CommitMessageAction(_)
            | DetailAction::RewordStarted { .. }
            | DetailAction::RewordCanceled
            | DetailAction::RewordConfirmed
            | DetailAction::RewordMessageAction(_)
            | DetailAction::ParentCommitPressed(_)
    )
}

fn dirty_selection_mode(modifiers: iced::keyboard::Modifiers) -> DirtyFileSelectionMode {
    if modifiers.shift() {
        DirtyFileSelectionMode::Range
    } else if modifiers.control() {
        DirtyFileSelectionMode::Toggle
    } else {
        DirtyFileSelectionMode::Replace
    }
}

fn extend_file_selection(
    panel: &mut DetailPanel,
    navigation: DetailFileNavigation,
    ctx: &mut ScreenCtx<'_>,
    repository_panel: &mut CenterPanel,
    diff_panel: &mut DiffPanel,
) -> Task<Message> {
    let task = panel.extend_file_selection(
        navigation,
        ctx.data,
        &ctx.data.selection,
        ctx.merged_diff.result(),
    );

    if panel.selected_dirty_count(ctx.data, &ctx.data.selection) > 1 && diff_panel.is_active() {
        diff_panel.close();
        return Task::batch([task, repository_panel.restore_center_list_scroll()]);
    }

    task
}

fn open_dirty_file(
    path: String,
    is_staged: bool,
    ctx: &mut ScreenCtx<'_>,
    repository_panel: &mut CenterPanel,
    diff_panel: &mut DiffPanel,
) -> Task<Message> {
    if diff_panel.is_active() {
        let already_shown = diff_panel
            .dirty_file_diff
            .as_ref()
            .is_some_and(|d| d.file_path == path && d.is_staged == is_staged)
            || diff_panel
                .conflict_file_resolution
                .as_ref()
                .is_some_and(|d| d.file_path == path);
        if already_shown {
            diff_panel.close();
            return repository_panel.restore_center_list_scroll();
        }
    }
    let Some(dirty_commit) = ctx.data.snapshot.commits().first() else {
        return Task::none();
    };
    if dirty_commit.kind != CommitKind::Dirty {
        return Task::none();
    }

    let all_files = dirty_commit
        .conflicted_files
        .iter()
        .chain(dirty_commit.unstaged_files.iter())
        .chain(dirty_commit.staged_files.iter());
    let selected_idx = all_files
        .enumerate()
        .find(|(_, f)| f.path == path)
        .map(|(i, _)| i)
        .unwrap_or(0);

    let is_conflicted = dirty_commit
        .conflicted_files
        .iter()
        .any(|file| file.path == path);

    if is_conflicted {
        let repo = ctx.repository.clone();
        let tab_id = ctx.tab_id;
        let probe_path = path.clone();
        return Task::perform(
            git_read_work(move || {
                repo.load_modify_delete_conflict(&probe_path)
                    .map(|c| c.is_some())
            }),
            move |result| {
                Message::tab(
                    tab_id,
                    RepositoryMessage::Detail(DetailAction::DirtyConflictProbed {
                        path: path.clone(),
                        is_staged,
                        selected_idx,
                        result,
                    }),
                )
            },
        );
    }

    ctx.data.commit_search = None;
    let follow_up = diff_panel.open_dirty_file_view(path, is_staged, selected_idx, is_conflicted);
    update_diff(diff_panel, follow_up, ctx)
}

fn open_dirty_conflict_resolved(
    path: String,
    is_staged: bool,
    selected_idx: usize,
    result: Result<bool, GitError>,
    ctx: &mut ScreenCtx<'_>,
    repository_panel: &mut CenterPanel,
    diff_panel: &mut DiffPanel,
) -> Task<Message> {
    match result {
        Ok(true) => {
            ctx.data.commit_search = None;
            diff_panel.close();
            ctx.overlay_manager
                .open_toolbar_dialog(modify_delete_conflict::dialog(
                    modify_delete_conflict::State { path },
                ));
            repository_panel.restore_center_list_scroll()
        }
        Ok(false) => {
            ctx.data.commit_search = None;
            let follow_up = diff_panel.open_dirty_file_view(path, is_staged, selected_idx, true);
            update_diff(diff_panel, follow_up, ctx)
        }
        Err(e) => {
            eprintln!("git_leviathan: conflict inspection failed: {}", e);
            Task::done(Message::show_toast(ToastData::error(
                "Open Conflict Failed",
                e.to_string(),
            )))
        }
    }
}
