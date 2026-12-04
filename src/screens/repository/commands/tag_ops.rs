use iced::Task;

use crate::{message::Message, services::GitError, toast::ToastData, view_model::LoadedRepo};

use super::super::state::OperationId;
use super::super::RepositoryScreen;

pub(super) fn on_tag_created(
    screen: &mut RepositoryScreen,
    operation_id: Option<OperationId>,
    tag_name: String,
    result: Result<LoadedRepo, GitError>,
) -> Task<Message> {
    if operation_id.is_some_and(|id| !screen.finish_git_write(id)) {
        return Task::none();
    }
    match result {
        Ok(loaded) => {
            if screen.overlay_manager.is_create_tag_dialog_open() {
                screen.overlay_manager.close();
            }
            let task = super::helpers::handle_repo_loaded(screen, loaded);
            super::helpers::pending_reload_task_after_write(screen, task)
        }
        Err(e) => {
            eprintln!("git_leviathan: create tag failed: {}", e);
            super::helpers::pending_reload_task_after_write(
                screen,
                Task::done(Message::show_toast(ToastData::error(
                    format!("Create Tag Failed: {}", tag_name),
                    e.to_string(),
                ))),
            )
        }
    }
}

pub(super) fn on_tag_deleted(
    screen: &mut RepositoryScreen,
    operation_id: Option<OperationId>,
    tag_name: String,
    result: Result<LoadedRepo, GitError>,
) -> Task<Message> {
    if operation_id.is_some_and(|id| !screen.finish_git_write(id)) {
        return Task::none();
    }
    match result {
        Ok(loaded) => {
            if screen.overlay_manager.is_delete_tag_dialog_open() {
                screen.overlay_manager.close();
            }
            let reload_task = super::helpers::handle_repo_loaded(screen, loaded);
            super::helpers::pending_reload_task_after_write(screen, reload_task)
        }
        Err(e) => {
            eprintln!("git_leviathan: delete tag failed: {}", e);
            super::helpers::pending_reload_task_after_write(
                screen,
                Task::done(Message::show_toast(ToastData::error(
                    format!("Delete Tag Failed: {}", tag_name),
                    e.to_string(),
                ))),
            )
        }
    }
}

pub(super) fn on_tag_pushed(
    screen: &mut RepositoryScreen,
    operation_id: OperationId,
    tag_name: String,
    remote_name: String,
    result: Result<LoadedRepo, GitError>,
) -> Task<Message> {
    if !screen.finish_git_write(operation_id) {
        return Task::none();
    }
    let task = match result {
        Ok(loaded) => {
            let toast = Task::done(Message::show_toast(ToastData::success(
                format!("Tag pushed: {}", tag_name),
                format!("pushed to {}", remote_name),
            )));
            let reload = super::helpers::handle_repo_loaded(screen, loaded);
            Task::batch(vec![reload, toast])
        }
        Err(e) => {
            eprintln!("git_leviathan: push tag failed: {}", e);
            Task::done(Message::show_toast(ToastData::error(
                format!("Push Tag Failed: {}", tag_name),
                e.to_string(),
            )))
        }
    };
    super::helpers::pending_reload_task_after_write(screen, task)
}
