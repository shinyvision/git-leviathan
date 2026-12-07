mod animation;
mod commands;
mod fetch_ops;
mod fetch_policy;
mod focus;
mod git_queue;
mod input;
mod key_chord;
mod subscription;
mod tabs;
mod update;
mod view;
mod workspace_ops;
mod workspaces;

use iced::{Element, Subscription, Task};
use std::sync::Arc;

use crate::core::{TabId, WorkspaceId};
use std::time::{Duration, Instant};

use crate::{
    config::AppConfig,
    message::Message,
    plugin::diagnostic::{DiagnosticSeverity, PluginDiagnostic, PluginSourceSpan},
    plugin::events::EventPayload,
    plugin::navigation::PluginNavigationEffect,
    plugin::resources::PluginId,
    plugin::tab_snapshot::{TabRegistryOp, TabSnapshotEntry, TabsSnapshot},
    plugin::ui::effects::PluginUiEffect,
    plugin::{host::RepositorySyncState, PluginHost},
    screens::no_git::TargetOs,
    screens::{BlankScreen, NoGitScreen},
    services::{
        detect_git, DefaultPresenter, GitStatus, PersistedPluginTab, Presenter, SettingsService,
    },
    toast::ToastManager,
    widgets::chrome::main_bar::{builtins as main_bar_builtins, MainBarRegistry},
    widgets::chrome::repo_region::{RepoChromeRegistry, RepoRegionRegistry},
    widgets::chrome::tab_bar_slots::{builtins as tab_bar_builtins, TabBarRegistry},
    widgets::chrome::workspace_switcher::WorkspaceSwitcherModel,
};

use fetch_policy::FetchPolicy;
use git_queue::GitOperationQueue;
use key_chord::KeyChordState;
use tabs::TabManager;
use workspace_ops::WorkspaceUi;

/// Delay between Ctrl+Tab settling on a tab and kicking off its auto-fetch.
///
/// Users often Ctrl+Tab through several tabs to land on the one they want;
/// a short debounce avoids thrashing fetches on the flyby tabs.
const FETCH_DEBOUNCE_AFTER_TAB_SWITCH: Duration = Duration::from_secs(3);

pub struct App {
    pub(super) tabs: TabManager,
    pub(super) blank_screen: BlankScreen,
    pub(super) no_git_screen: Option<NoGitScreen>,
    pub(super) toasts: ToastManager,
    pub(super) last_animation_tick: Option<Instant>,
    pub(super) fetch: FetchPolicy,
    pub(super) git_queue: GitOperationQueue,
    /// Handle to the most recent file-watcher-driven `reload_refs_task`.
    /// File-watcher events during a git op tend to arrive in bursts (e.g.
    /// every packfile write during `git fetch`); if one reload is already in
    /// flight, the next burst aborts it and starts a fresh one so only the
    /// latest snapshot ever reaches the main thread.
    pub(super) reload_refs_abort: Option<iced::task::Handle>,
    pub(super) plugin_host: PluginHost,
    pub(in crate::app) key_chord: KeyChordState,
    /// Authoritative slot registry for the main bar. Rebuilt from built-ins
    /// + current plugin contributions after plugin host mutations.
    pub(super) main_bar_registry: MainBarRegistry,
    /// Authoritative slot registry for the tab bar. Rebuilt from built-ins
    /// + current plugin contributions after plugin host mutations.
    pub(super) tab_bar_registry: TabBarRegistry,
    /// Authoritative slot registry for the repository region. Rebuilt from
    /// current plugin contributions after plugin host mutations.
    pub(super) repo_region_registry: RepoRegionRegistry,
    pub(super) repo_chrome_registry: RepoChromeRegistry,
    pub(super) slot_registry_revision: u64,
    pub(super) pending_focus_reason: Option<crate::plugin::ui::focus::FocusReason>,
    pub(super) settings: Option<SettingsService>,
    pub(super) last_persisted_tabs: Option<Vec<PersistedPluginTab>>,
    /// `(active_tab_id, source_screen_revision, identity_fingerprint)` last
    /// pushed into the plugin host's `leviathan.repository`. Lets the
    /// per-message refs clone + sync skip work when neither the active tab,
    /// its loaded snapshot, nor its repo/remote identity changed. The
    /// fingerprint covers ref-less changes (e.g. `git remote add`) that the
    /// graph revision does not hash.
    pub(super) last_synced_repo: Option<(crate::core::TabId, crate::core::RepoVersion, u64)>,
    /// `TabManager::revision()` value `process_tab_changes` last reflected.
    /// `None` until the first reflection so startup always syncs the baseline.
    pub(super) tab_changes_revision: Option<u64>,
    /// Set whenever plugin screen state or the tab set may have changed, so
    /// `persist_plugin_tabs` only re-serializes (which re-enters Lua) when
    /// there is something new to persist.
    pub(super) plugin_tabs_dirty: bool,
    /// Last `PluginHost::lua_activity()` value observed by
    /// `persist_plugin_tabs`. Plugin screen state lives in Lua and can
    /// mutate from any callback (autocmd/event, command, timer, async
    /// job) without touching `plugin_tabs_dirty`, so a change in this
    /// counter also forces a re-serialize. The `last_persisted_tabs`
    /// equality check still suppresses redundant disk writes.
    pub(super) last_lua_activity: u64,
    /// Workspace panel / tab menu state.
    pub(super) workspace_ui: WorkspaceUi,
    /// Render snapshot of the workspace switcher, rebuilt after each update.
    pub(super) workspace_switcher: WorkspaceSwitcherModel,
}

impl App {
    pub fn new() -> (Self, Task<Message>) {
        let presenter: Arc<dyn Presenter> = Arc::new(DefaultPresenter::new());
        let mut plugin_host = PluginHost::new();
        plugin_host.load_from_default_dirs();

        let (main_bar_registry, tab_bar_registry, repo_region_registry, repo_chrome_registry) =
            build_slot_registries(&plugin_host);
        let slot_registry_revision = plugin_host.slot_ops_revision();

        let mut app = App {
            tabs: TabManager::new(presenter),
            blank_screen: BlankScreen::new(),
            no_git_screen: None,
            toasts: ToastManager::default(),
            last_animation_tick: None,
            fetch: FetchPolicy::new(),
            git_queue: GitOperationQueue::new(),
            reload_refs_abort: None,
            plugin_host,
            key_chord: KeyChordState::new(),
            main_bar_registry,
            tab_bar_registry,
            repo_region_registry,
            repo_chrome_registry,
            slot_registry_revision,
            pending_focus_reason: None,
            settings: None,
            last_persisted_tabs: None,
            last_synced_repo: None,
            tab_changes_revision: None,
            plugin_tabs_dirty: true,
            last_lua_activity: 0,
            workspace_ui: WorkspaceUi::default(),
            workspace_switcher: WorkspaceSwitcherModel::default(),
        };

        // Test hook: GIT_LEVIATHAN_FORCE_SCREEN overrides normal startup.
        match parse_force_screen() {
            Some(ForceScreen::NoGit { status, target_os }) => {
                app.no_git_screen = Some(NoGitScreen::new(status, target_os));
                return (app, Task::none());
            }
            Some(ForceScreen::Blank) => {
                return (app, Task::none());
            }
            None => {}
        }

        let git_status = detect_git();
        if !git_status.is_available() {
            app.no_git_screen = Some(NoGitScreen::new(git_status, TargetOs::current()));
            return (app, Task::none());
        }

        app.load_initial_repos();
        // `load_initial_repos` selected the persisted most-recent repo; each
        // restored plugin tab activates itself, so remember the intended repo
        // tab and re-select it afterward instead of landing on the last
        // plugin tab.
        let intended_active = app.tabs.active_tab_id();
        app.restore_plugin_tabs();
        // A remembered plugin tab could only be resolved now.
        let intended_active = app.tabs.remembered_startup_tab().unwrap_or(intended_active);
        let selection = app.tabs.select(intended_active);
        let task = Task::batch([selection, app.tabs.load_visible_repository()]);
        app.sync_repository_to_plugins();
        app.process_tab_changes();
        app.rebuild_slot_registries();
        app.refresh_workspace_switcher();
        app.last_persisted_tabs = Some(app.collect_plugin_tabs());
        (app, task)
    }

    fn load_initial_repos(&mut self) {
        let config = AppConfig::load();
        let env_repo = config.repo_path();
        self.tabs.restore_workspaces(env_repo.is_some());

        let (repo_paths, most_recent_repo) = if let Some(path) = env_repo {
            (vec![(path.to_string(), WorkspaceId::DEFAULT)], None)
        } else {
            SettingsService::new()
                .map(|s| {
                    let repos = s
                        .load_repos_with_workspaces()
                        .unwrap_or_default()
                        .into_iter()
                        .map(|(path, workspace)| (path, WorkspaceId(workspace)))
                        .collect();
                    let most_recent = s.get_most_recent_repo().unwrap_or_default();
                    (repos, most_recent)
                })
                .unwrap_or_else(|_| (Vec::new(), None))
        };

        self.tabs.load_initial_repos(repo_paths, most_recent_repo);
    }

    fn restore_plugin_tabs(&mut self) {
        let Ok(settings) = SettingsService::new() else {
            return;
        };
        let Ok(tabs) = settings.load_plugin_tabs() else {
            return;
        };
        for tab in tabs {
            if !self
                .plugin_host
                .screen_exists(&tab.plugin_id, &tab.screen_id)
            {
                continue;
            }
            if let Some(state) = tab.state {
                let _ = self.plugin_host.deserialize_screen_state(
                    &tab.plugin_id,
                    &tab.screen_id,
                    state,
                );
            }
            if let Some(id) = self.open_plugin_screen_tab(
                tab.plugin_id,
                tab.screen_id,
                tab.bound_repo_path,
                Some(WorkspaceId(tab.workspace_id)),
            ) {
                if let Some(count) = tab.repositories_before {
                    self.tabs.restore_plugin_position(id, count);
                }
            }
        }
    }

    pub(super) fn drain_pending_navigation_effects(&mut self) -> Task<Message> {
        let effects = self.plugin_host.take_pending_navigation_effects();
        let mut tasks = Vec::new();
        for effect in effects {
            match effect {
                PluginNavigationEffect::NavigateRepository => {
                    tasks.push(self.navigate_to_repository_tab())
                }
                PluginNavigationEffect::OpenScreen {
                    plugin_id,
                    screen_id,
                } => {
                    self.open_plugin_screen_tab(plugin_id, screen_id, None, None);
                }
            }
        }
        Task::batch(tasks)
    }

    fn navigate_to_repository_tab(&mut self) -> Task<Message> {
        let bound = self
            .tabs
            .active_plugin_screen()
            .and_then(|s| s.bound_repo_path().map(ToOwned::to_owned));
        let target = bound
            .as_deref()
            .and_then(|path| self.tabs.tab_id_for_path(path))
            .or_else(|| self.tabs.first_repository_tab_id());
        if let Some(tab_id) = target {
            self.plugin_host.clear_active_screen();
            return self.tabs.select(tab_id);
        }
        Task::none()
    }

    fn open_plugin_screen_tab(
        &mut self,
        plugin_id: String,
        screen_id: String,
        restored_bound_repo_path: Option<String>,
        restored_workspace: Option<WorkspaceId>,
    ) -> Option<TabId> {
        let summary = self.plugin_host.screen_summary(&plugin_id, &screen_id)?;
        let bound_repo_path = restored_bound_repo_path.or_else(|| {
            if summary.bind_repository {
                self.tabs
                    .active_entry()
                    .and_then(|entry| entry.repo_path().map(ToOwned::to_owned))
            } else {
                None
            }
        });
        self.plugin_host.open_screen(plugin_id, screen_id);
        Some(
            self.tabs
                .open_plugin_screen(summary, bound_repo_path, restored_workspace),
        )
    }

    fn collect_plugin_tabs(&self) -> Vec<PersistedPluginTab> {
        let mut repositories_before = 0;
        self.tabs
            .tabs()
            .iter()
            .filter_map(|entry| {
                if entry.repo_path().is_some() {
                    repositories_before += 1;
                    return None;
                }
                let screen = self.tabs.plugin_screen(entry.id)?;
                Some(PersistedPluginTab {
                    plugin_id: screen.plugin_id().to_string(),
                    screen_id: screen.screen_id().to_string(),
                    title: screen.title().to_string(),
                    bound_repo_path: screen.bound_repo_path().map(ToOwned::to_owned),
                    state: self
                        .plugin_host
                        .serialize_screen_state(screen.plugin_id(), screen.screen_id()),
                    workspace_id: entry.workspace.raw(),
                    repositories_before: Some(repositories_before),
                })
            })
            .collect()
    }

    fn persist_plugin_tabs(&mut self) {
        let lua_activity = self.plugin_host.lua_activity();
        if !self.plugin_tabs_dirty && lua_activity == self.last_lua_activity {
            return;
        }
        self.plugin_tabs_dirty = false;
        self.last_lua_activity = lua_activity;

        let tabs = self.collect_plugin_tabs();
        if self.last_persisted_tabs.as_deref() == Some(tabs.as_slice()) {
            return;
        }

        if self.settings.is_none() {
            self.settings = SettingsService::new().ok();
        }
        if let Some(settings) = self.settings.as_ref() {
            if settings.save_plugin_tabs(&tabs).is_ok() {
                self.last_persisted_tabs = Some(tabs);
            }
        }
    }

    pub fn update(&mut self, message: Message) -> Task<Message> {
        let task = match message {
            Message::App(am) => self.update_app(am),
            Message::Screen(routed) => self.update_screen(routed),
            Message::Toast(tm) => self.update_toast(tm),
            Message::Plugin(pm) => self.update_plugin(pm),
        };
        let visible = self.tabs.load_visible_repository();
        self.sync_active_plugin_screen_to_host();
        self.sync_repository_to_plugins();
        self.sync_toolbar_dialog_to_plugins();
        self.process_tab_changes();
        let command_actions = self.drain_core_command_actions();
        // Commands (tab close, workspace switch) change the tab set after the
        // reflection above; the tab bar draws from this snapshot.
        self.process_tab_changes();
        let drain = self.drain_pending_tab_ops();
        let git_drain = self.drain_git_operation_queue();
        let ui_effects = self.drain_plugin_ui_effects();
        // Navigation effects can be queued by keymap bindings, InvokeCommand,
        // autocmds, and plugin timers — not just Message::Plugin — so drain
        // them here rather than only in update_plugin, or a plugin-bound
        // "open screen" key appears to do nothing until the next plugin event.
        let navigation = self.drain_pending_navigation_effects();
        self.process_tab_changes();
        self.persist_plugin_tabs();
        let snapshot = self.compute_focus_snapshot();
        let _ = self.plugin_host.sync_focus(snapshot);
        self.rebuild_slot_registries();
        self.refresh_workspace_switcher();
        self.reset_animation_clock_if_idle();
        Task::batch(vec![
            task,
            command_actions,
            drain,
            git_drain,
            ui_effects,
            navigation,
            visible,
            self.tabs.load_visible_repository(),
        ])
    }

    fn sync_toolbar_dialog_to_plugins(&mut self) {
        let snapshot = self
            .tabs
            .active_screen()
            .map(|screen| screen.toolbar_dialog_context_snapshot())
            .unwrap_or_else(crate::plugin::ui::context::ToolbarDialogContextSnapshot::none);
        let _ = self.plugin_host.sync_toolbar_dialog(snapshot);
    }

    fn drain_plugin_ui_effects(&mut self) -> Task<Message> {
        let mut tasks = Vec::new();
        for effect in self.plugin_host.take_pending_ui_effects() {
            match effect {
                PluginUiEffect::OpenRepositoryDialog(request) => {
                    let plugin_id = request.plugin_id.clone();
                    let dialog_id = request.dialog_id.clone();
                    if let Some(screen) = self.tabs.active_screen_mut() {
                        screen.open_plugin_toolbar_dialog(request);
                    } else {
                        self.record_repository_dialog_no_active_repository(&plugin_id, &dialog_id);
                    }
                }
                PluginUiEffect::CloseRepositoryDialog {
                    plugin_id,
                    dialog_id,
                } => {
                    if let Some(screen) = self.tabs.active_screen_mut() {
                        screen.close_plugin_toolbar_dialog(&plugin_id, &dialog_id);
                    } else {
                        self.record_repository_dialog_no_active_repository(&plugin_id, &dialog_id);
                    }
                }
                PluginUiEffect::FocusRepositoryDialogControl {
                    dialog_id,
                    control_id,
                } => {
                    if let Some(screen) = self.tabs.active_screen() {
                        tasks.push(screen.focus_toolbar_dialog_control(&dialog_id, &control_id));
                    } else {
                        self.record_repository_dialog_no_active_repository("<unknown>", &dialog_id);
                    }
                }
                PluginUiEffect::PressRepositoryDialogButton {
                    dialog_id,
                    button_id,
                } => {
                    if let Some(screen) = self.tabs.active_screen_mut() {
                        tasks.push(screen.press_toolbar_dialog_button(&dialog_id, &button_id));
                    } else {
                        self.record_repository_dialog_no_active_repository("<unknown>", &dialog_id);
                    }
                }
            }
        }

        tasks.extend(
            self.plugin_host
                .take_pending_ui_scrolls()
                .into_iter()
                .map(|request| {
                    iced::widget::operation::scroll_to(
                        iced::widget::Id::from(request.id),
                        iced::widget::scrollable::AbsoluteOffset {
                            x: 0.0,
                            y: request.y,
                        },
                    )
                }),
        );
        Task::batch(tasks)
    }

    fn record_repository_dialog_no_active_repository(&self, plugin_id: &str, dialog_id: &str) {
        self.plugin_host.diagnostics().record(
            PluginDiagnostic::new(
                PluginId::from(plugin_id),
                DiagnosticSeverity::Warning,
                "ui.dialog.no_active_repository",
                format!("repository dialog `{dialog_id}` requested with no active repository tab"),
            )
            .with_source(PluginSourceSpan::ApiFunction {
                name: "leviathan.ui.dialog".into(),
            })
            .with_context(serde_json::json!({ "dialog_id": dialog_id })),
        );
    }

    fn rebuild_slot_registries(&mut self) {
        let revision = self.plugin_host.slot_ops_revision();
        if self.slot_registry_revision == revision {
            return;
        }
        let (main_bar_registry, tab_bar_registry, repo_region_registry, repo_chrome_registry) =
            build_slot_registries(&self.plugin_host);
        self.main_bar_registry = main_bar_registry;
        self.tab_bar_registry = tab_bar_registry;
        self.repo_region_registry = repo_region_registry;
        self.repo_chrome_registry = repo_chrome_registry;
        self.slot_registry_revision = revision;
    }

    fn sync_active_plugin_screen_to_host(&mut self) {
        if let Some(screen) = self.tabs.active_plugin_screen() {
            if self.plugin_host.active_screen() != Some((screen.plugin_id(), screen.screen_id())) {
                self.plugin_host.open_screen(
                    screen.plugin_id().to_string(),
                    screen.screen_id().to_string(),
                );
            }
        } else if self.plugin_host.active_screen().is_some() {
            self.plugin_host.clear_active_screen();
        }
    }

    /// Push the active tab's branch refs into every plugin's
    /// `leviathan.repository` and fire `BranchChanged` when they differ
    /// from the last sync.
    ///
    /// Called at the end of every `update`. The refs clone +
    /// `RepositorySyncState` build + `host::sync_repository` are gated on
    /// `(active_tab_id, source_screen_revision)` so idle ticks and keystrokes
    /// that touched neither the active tab nor its loaded snapshot skip the
    /// per-message allocation entirely. Tab switches and repo reloads bump
    /// one of those, so correctness is preserved.
    ///
    /// The gateway and selection sync run every message: selection navigation
    /// does not bump the repo revision and both already self-short-circuit on
    /// unchanged state.
    fn sync_repository_to_plugins(&mut self) {
        let source_screen = self
            .tabs
            .visible_repository_id()
            .and_then(|id| self.tabs.screen(id));
        let active_gateway = source_screen.map(|screen| screen.active_gateway());
        let selection = source_screen
            .map(|screen| screen.selection_context_snapshot())
            .unwrap_or_else(crate::plugin::ui::context::SelectionContextSnapshot::none);
        let identity_fingerprint = source_screen
            .map(|screen| {
                use std::hash::{Hash, Hasher};
                let mut hasher = std::collections::hash_map::DefaultHasher::new();
                screen.repo_name().hash(&mut hasher);
                screen
                    .active_worktree_path()
                    .to_string_lossy()
                    .hash(&mut hasher);
                screen.current_branch().hash(&mut hasher);
                screen.head_hash().unwrap_or("").hash(&mut hasher);
                screen.default_remote_name().unwrap_or("").hash(&mut hasher);
                screen.remote_names().hash(&mut hasher);
                hasher.finish()
            })
            .unwrap_or_default();
        let repo_signature = (
            self.tabs.active_tab_id(),
            source_screen
                .map(|screen| screen.graph_revision())
                .unwrap_or_default(),
            identity_fingerprint,
        );

        // Keep the plugin host's view of the active gateway
        // in sync with the active tab. None when no repository is open;
        // plugin git reads/writes then surface "no repository open"
        // instead of silently routing to a stale gateway.
        self.plugin_host.set_repository_gateway(active_gateway);

        if self.last_synced_repo != Some(repo_signature) {
            self.last_synced_repo = Some(repo_signature);
            let (
                repo_name,
                workdir_path,
                current_branch,
                head_hash,
                default_remote,
                remote_names,
                refs,
            ) = source_screen
                .map(|screen| {
                    (
                        screen.repo_name().to_string(),
                        screen.active_worktree_path().to_string_lossy().into_owned(),
                        screen.current_branch().to_string(),
                        screen.head_hash().unwrap_or("").to_string(),
                        screen.default_remote_name().unwrap_or("").to_string(),
                        screen.remote_names().to_vec(),
                        screen.branch_refs().to_vec(),
                    )
                })
                .unwrap_or_else(|| {
                    (
                        String::new(),
                        String::new(),
                        String::new(),
                        String::new(),
                        String::new(),
                        Vec::new(),
                        Vec::new(),
                    )
                });
            self.plugin_host.sync_repository(RepositorySyncState {
                repo_name: &repo_name,
                workdir_path: &workdir_path,
                current_branch_name: &current_branch,
                head_hash: &head_hash,
                default_remote_name: &default_remote,
                remote_names: &remote_names,
                refs: &refs,
            });
        }
        self.plugin_host.sync_selection(selection);
    }

    pub(super) fn fetch_all_remotes_payload() -> EventPayload {
        let mut payload = EventPayload::new();
        payload.insert("remote".into(), serde_json::Value::String(String::new()));
        payload.insert("scope".into(), serde_json::Value::String("all".into()));
        payload
    }

    pub(super) fn tab_payload(entry: &TabSnapshotEntry) -> EventPayload {
        let mut payload = EventPayload::new();
        payload.insert(
            "tab_id".into(),
            serde_json::Value::Number(serde_json::Number::from(entry.id.raw())),
        );
        payload.insert("path".into(), serde_json::Value::String(entry.path.clone()));
        payload
    }

    pub(super) fn tab_moved_payload(count: usize) -> EventPayload {
        let mut payload = EventPayload::new();
        payload.insert(
            "count".into(),
            serde_json::Value::Number(serde_json::Number::from(count as u64)),
        );
        payload
    }

    /// Snapshot of the tabs the tab bar shows: the active workspace's.
    fn snapshot_tabs(&self) -> TabsSnapshot {
        let entries: Vec<TabSnapshotEntry> = self
            .tabs
            .visible_tabs()
            .map(|t| TabSnapshotEntry {
                id: t.id,
                path: t.path_key().to_string(),
                name: t.name.clone(),
            })
            .collect();
        let active_id = if self.tabs.is_empty() {
            None
        } else {
            Some(self.tabs.active_tab_id())
        };
        let active_path =
            active_id.and_then(|id| entries.iter().find(|t| t.id == id).map(|t| t.path.clone()));
        TabsSnapshot {
            tabs: entries,
            active_id,
            active_path,
            workspace_id: self.tabs.active_workspace().raw(),
        }
    }

    /// Diff the current tab list against the last reflected snapshot.
    /// On any change: push the new snapshot to every plugin's
    /// `leviathan.tab_registry`, then fire each matching lifecycle event
    /// at most once. Sync runs first so autocmd handlers reading the
    /// global see the fresh state.
    pub(super) fn process_tab_changes(&mut self) {
        let revision = self.tabs.revision();
        if self.tab_changes_revision == Some(revision) {
            return;
        }
        self.tab_changes_revision = Some(revision);
        self.tabs.persist_active_tab_if_needed();
        self.plugin_tabs_dirty = true;

        let current = self.snapshot_tabs();
        let Some(change) = self.plugin_host.sync_tab_registry(&current) else {
            return;
        };
        if let Some(entry) = change.added_entry.as_ref() {
            self.plugin_host
                .fire_event_typed("TabAdded", Self::tab_payload(entry));
        }
        if let Some(entry) = change.removed_entry.as_ref() {
            self.plugin_host
                .fire_event_typed("TabRemoved", Self::tab_payload(entry));
        }
        if change.reordered {
            self.plugin_host
                .fire_event_typed("TabMoved", Self::tab_moved_payload(change.count));
        }
        if let Some(entry) = change.selected_entry.as_ref() {
            self.plugin_host
                .fire_event_typed("TabSelected", Self::tab_payload(entry));
        }
    }

    /// Apply queued `tab_registry.{add,remove,select}` ops Lua pushed
    /// during the just-finished update. Each pass may itself trigger
    /// further events (whose autocmds may queue more ops); cap the loop
    /// to keep a misbehaving plugin from spinning forever.
    pub(super) fn drain_pending_tab_ops(&mut self) -> Task<Message> {
        const MAX_ITERATIONS: usize = 8;
        let mut tasks: Vec<Task<Message>> = Vec::new();
        let mut iterations = 0;
        for _ in 0..MAX_ITERATIONS {
            let ops = self.plugin_host.take_pending_tab_ops();
            if ops.is_empty() {
                break;
            }
            iterations += 1;
            for op in ops {
                if let Some(t) = self.apply_tab_registry_op(op) {
                    tasks.push(t);
                }
            }
            tasks.push(self.tabs.load_visible_repository());
            self.sync_repository_to_plugins();
            self.process_tab_changes();
        }
        if iterations == MAX_ITERATIONS {
            eprintln!(
                "git_leviathan: drain_pending_tab_ops hit cap of {MAX_ITERATIONS} iterations; deferring remaining ops"
            );
        }
        Task::batch(tasks)
    }

    pub(super) fn apply_tab_registry_op(&mut self, op: TabRegistryOp) -> Option<Task<Message>> {
        match op {
            TabRegistryOp::Add(path) => {
                Some(self.open_repo_from_path(std::path::PathBuf::from(path)))
            }
            TabRegistryOp::Remove(path) => {
                if let Some(id) = self.tabs.tab_id_for_path(&path) {
                    if let Some(screen) = self.tabs.plugin_screen(id) {
                        if !screen.can_close(&self.plugin_host) {
                            return None;
                        }
                    }
                    return Some(self.tabs.close_tab(id));
                }
                None
            }
            TabRegistryOp::Select(path) => self
                .tabs
                .tab_id_for_path(&path)
                .map(|id| self.tabs.select(id)),
            TabRegistryOp::Reorder(paths) => {
                let ids: Vec<_> = paths
                    .iter()
                    .filter_map(|p| self.tabs.tab_id_for_path(p))
                    .collect();
                if !ids.is_empty() {
                    self.tabs.reorder(ids);
                }
                None
            }
        }
    }

    pub fn view(&self) -> Element<'_, Message> {
        if std::env::var("GLV_VIEW_MS").is_ok() {
            let t = std::time::Instant::now();
            let el = view::render(self);
            eprintln!("view_ms={:.2}", t.elapsed().as_secs_f64() * 1000.0);
            return el;
        }
        view::render(self)
    }

    pub fn theme(&self) -> iced::Theme {
        crate::style::iced_theme()
    }

    pub fn subscription(&self) -> Subscription<Message> {
        subscription::build(self)
    }
}

/// Test-only startup override. Controlled by `GIT_LEVIATHAN_FORCE_SCREEN`.
enum ForceScreen {
    NoGit {
        status: GitStatus,
        target_os: TargetOs,
    },
    Blank,
}

fn parse_force_screen() -> Option<ForceScreen> {
    let raw = std::env::var("GIT_LEVIATHAN_FORCE_SCREEN").ok()?;
    let value = raw.trim().to_ascii_lowercase();
    match value.as_str() {
        "" => None,
        "blank" => Some(ForceScreen::Blank),
        "no-git-linux" => Some(ForceScreen::NoGit {
            status: GitStatus::NotFound,
            target_os: TargetOs::Linux,
        }),
        "no-git-macos" => Some(ForceScreen::NoGit {
            status: GitStatus::NotFound,
            target_os: TargetOs::MacOs,
        }),
        "no-git-windows" => Some(ForceScreen::NoGit {
            status: GitStatus::NotFound,
            target_os: TargetOs::Windows,
        }),
        "no-git-macos-clt" => Some(ForceScreen::NoGit {
            status: GitStatus::MacOsCommandLineToolsMissing,
            target_os: TargetOs::MacOs,
        }),
        other => {
            eprintln!(
                "git_leviathan: unknown GIT_LEVIATHAN_FORCE_SCREEN value {:?} — ignoring. \
                 Valid: blank, no-git-linux, no-git-macos, no-git-windows, no-git-macos-clt",
                other
            );
            None
        }
    }
}

fn build_slot_registries(
    plugin_host: &PluginHost,
) -> (
    MainBarRegistry,
    TabBarRegistry,
    RepoRegionRegistry,
    RepoChromeRegistry,
) {
    let mut main_bar_registry = MainBarRegistry::new();
    main_bar_builtins::register_all(&mut main_bar_registry);
    plugin_host.apply_main_bar_slots(&mut main_bar_registry);

    let mut tab_bar_registry = TabBarRegistry::new();
    tab_bar_builtins::register_all(&mut tab_bar_registry);
    plugin_host.apply_tab_bar_slots(&mut tab_bar_registry);

    let mut repo_region_registry = RepoRegionRegistry::new();
    plugin_host.apply_repo_region_slots(&mut repo_region_registry);

    let mut repo_chrome_registry = RepoChromeRegistry::new();
    plugin_host.apply_repo_chrome_slots(&mut repo_chrome_registry);

    (
        main_bar_registry,
        tab_bar_registry,
        repo_region_registry,
        repo_chrome_registry,
    )
}

/// An `App` with no tabs, no plugins and no settings DB access (tests).
#[cfg(test)]
pub(super) fn test_app() -> App {
    use crate::plugin::diagnostic::{DiagnosticStore, NullSink};

    let mut plugin_host = PluginHost::new();
    plugin_host.set_diagnostic_store(DiagnosticStore::with_sink(std::sync::Arc::new(NullSink)));
    let (main_bar_registry, tab_bar_registry, repo_region_registry, repo_chrome_registry) =
        build_slot_registries(&plugin_host);
    App {
        tabs: TabManager::new(std::sync::Arc::new(DefaultPresenter::new())).without_persistence(),
        blank_screen: BlankScreen::new(),
        no_git_screen: None,
        toasts: ToastManager::default(),
        last_animation_tick: None,
        fetch: FetchPolicy::new(),
        git_queue: GitOperationQueue::new(),
        reload_refs_abort: None,
        plugin_host,
        key_chord: KeyChordState::new(),
        main_bar_registry,
        tab_bar_registry,
        repo_region_registry,
        repo_chrome_registry,
        slot_registry_revision: 0,
        pending_focus_reason: None,
        settings: None,
        last_persisted_tabs: None,
        last_synced_repo: None,
        tab_changes_revision: None,
        plugin_tabs_dirty: true,
        last_lua_activity: 0,
        workspace_ui: WorkspaceUi::default(),
        workspace_switcher: WorkspaceSwitcherModel::default(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{plugin::tests::harness::MockHost, services::test_support};

    fn empty_test_app() -> App {
        super::test_app()
    }

    fn dialog_request(
        plugin_id: &str,
        dialog_id: &str,
    ) -> crate::plugin::ui::dialog::DialogRequest {
        crate::plugin::ui::dialog::DialogRequest {
            plugin_id: plugin_id.into(),
            dialog_id: dialog_id.into(),
            text: "Continue?".into(),
            title: Some("Confirm".into()),
            data: Vec::new(),
            controls: Vec::new(),
            buttons: vec![crate::plugin::ui::dialog::DialogButtonRequest {
                id: "ok".into(),
                text: "OK".into(),
                style: "primary".into(),
                keys: vec!["enter".into()],
                closes_dialog: true,
                enabled: true,
            }],
            dismissible: true,
            autofocus: None,
        }
    }

    fn app_with_repository() -> (test_support::TempRepo, App) {
        let (repo_dir, _repo) = test_support::init_test_repo("plugin_dialog_bridge");
        let mut app = empty_test_app();
        app.tabs.load_initial_repos(
            vec![(
                repo_dir.path.to_string_lossy().into_owned(),
                WorkspaceId::DEFAULT,
            )],
            None,
        );
        let _ = app.tabs.load_visible_repository();
        (repo_dir, app)
    }

    #[test]
    fn draining_repository_dialog_request_opens_active_repository_dialog() {
        let (_repo_dir, mut app) = app_with_repository();

        app.plugin_host
            .queue_repository_dialog_request(dialog_request("plugin.one", "confirm"));
        let _ = app.drain_plugin_ui_effects();

        assert!(app
            .tabs
            .active_screen()
            .expect("active repository screen")
            .plugin_toolbar_dialog_matches("plugin.one", "confirm"));
    }

    #[test]
    fn repository_dialog_request_without_active_repository_records_diagnostic() {
        let mut app = empty_test_app();

        app.plugin_host
            .queue_repository_dialog_request(dialog_request("plugin.one", "confirm"));
        let _ = app.drain_plugin_ui_effects();

        let diagnostics = app
            .plugin_host
            .diagnostics()
            .by_code("ui.dialog.no_active_repository");
        assert_eq!(diagnostics.len(), 1);
        assert_eq!(diagnostics[0].plugin_id.as_str(), "plugin.one");
    }

    #[test]
    fn repository_dialog_close_respects_plugin_and_dialog_ownership() {
        let (_repo_dir, mut app) = app_with_repository();

        app.plugin_host
            .queue_repository_dialog_request(dialog_request("plugin.one", "confirm"));
        let _ = app.drain_plugin_ui_effects();
        app.plugin_host
            .queue_repository_dialog_close("plugin.two", "confirm");
        let _ = app.drain_plugin_ui_effects();
        assert!(app
            .tabs
            .active_screen()
            .expect("active repository screen")
            .plugin_toolbar_dialog_matches("plugin.one", "confirm"));

        app.plugin_host
            .queue_repository_dialog_close("plugin.one", "other");
        let _ = app.drain_plugin_ui_effects();
        assert!(app
            .tabs
            .active_screen()
            .expect("active repository screen")
            .plugin_toolbar_dialog_matches("plugin.one", "confirm"));

        app.plugin_host
            .queue_repository_dialog_close("plugin.one", "confirm");
        let _ = app.drain_plugin_ui_effects();
        assert!(!app
            .tabs
            .active_screen()
            .expect("active repository screen")
            .plugin_toolbar_dialog_matches("plugin.one", "confirm"));
    }

    #[test]
    fn top_level_plugin_message_invokes_repository_dialog_button_callback() {
        let mut app = empty_test_app();
        let tmp = tempfile::tempdir().expect("tmp");
        let dir = tmp.path().join("dialog_message");
        std::fs::create_dir_all(&dir).expect("plugin dir");
        std::fs::write(
            dir.join("plugin.toml"),
            r#"
id = "dialog_message"
name = "Dialog Message"
version = "0.1.0"
api_version = "1.0"
capabilities = ["ui:overlay"]

[runtime]
strict_globals = false
"#,
        )
        .expect("manifest");
        std::fs::write(
            dir.join("init.lua"),
            r#"
leviathan.ui.dialog({
    id = "confirm",
    text = "Continue?",
    buttons = {
        {
            id = "ok",
            text = "OK",
            style = "green",
            on_click = function(button_id) _G.clicked_button = button_id end,
        },
    },
})
"#,
        )
        .expect("init");
        app.plugin_host.trust_local_plugin_root(tmp.path());
        app.plugin_host.load_plugin(&dir).expect("load plugin");
        assert!(app
            .plugin_host
            .has_dialog_callback("dialog_message", "confirm", "ok"));

        let _ = app.update_plugin(
            crate::plugin::PluginMessage::RepositoryDialogButtonPressed {
                plugin_id: "dialog_message".into(),
                dialog_id: "confirm".into(),
                button_id: "ok".into(),
            },
        );

        assert_eq!(
            app.plugin_host
                .plugin_global_string("dialog_message", "clicked_button")
                .as_deref(),
            Some("ok")
        );
    }

    const MANIFEST: &str = r#"
id = "slots"
name = "Slots"
version = "0.1.0"
api_version = "1.0"
capabilities = [
  "ui:region:main_bar",
  "ui:region:tab_bar",
  "ui:region:repository",
]
"#;

    const INIT: &str = r#"
leviathan.ui.slot.add{
    region = "main_bar",
    section = "left",
    id = "plugin.slots.main",
    priority = 5,
    widget = { kind = "text", value = "main" },
}

leviathan.ui.slot.add{
    region = "tab_bar",
    section = "left",
    id = "plugin.slots.tab",
    priority = 5,
    widget = { kind = "text", value = "tab" },
}

leviathan.ui.slot.add{
    region = "repository",
    pane = "sidebar",
    section = "top",
    id = "plugin.slots.repo",
    priority = 5,
    widget = { kind = "text", value = "repo" },
}
"#;

    #[test]
    fn rebuilding_slot_registries_reflects_plugin_disable_and_enable() {
        let mut host = MockHost::new();
        host.load_inline("slots", MANIFEST, INIT)
            .expect("load slots plugin");
        let load_revision = host.host().slot_ops_revision();
        assert!(load_revision > 0);

        let (main, tabs, repo, _chrome) = build_slot_registries(host.host());
        assert!(main.contains_display_id("builtin.repo_info"));
        assert!(tabs.contains_display_id("builtin.plus_button"));
        assert!(main.contains_display_id("plugin.slots.main"));
        assert!(tabs.contains_display_id("plugin.slots.tab"));
        assert!(repo.contains_display_id("plugin.slots.repo"));

        assert!(host.host_mut().disable_plugin("slots"));
        let disable_revision = host.host().slot_ops_revision();
        assert!(disable_revision > load_revision);

        let (main, tabs, repo, _chrome) = build_slot_registries(host.host());
        assert!(main.contains_display_id("builtin.repo_info"));
        assert!(tabs.contains_display_id("builtin.plus_button"));
        assert!(!main.contains_display_id("plugin.slots.main"));
        assert!(!tabs.contains_display_id("plugin.slots.tab"));
        assert!(!repo.contains_display_id("plugin.slots.repo"));

        let reloaded = host
            .host_mut()
            .enable_plugin("slots")
            .expect("enable slots plugin");
        assert!(reloaded);
        assert!(host.host().slot_ops_revision() > disable_revision);

        let (main, tabs, repo, _chrome) = build_slot_registries(host.host());
        assert!(main.contains_display_id("plugin.slots.main"));
        assert!(tabs.contains_display_id("plugin.slots.tab"));
        assert!(repo.contains_display_id("plugin.slots.repo"));
    }

    #[test]
    fn app_rebuilds_slot_registries_only_when_slot_ops_revision_changes() {
        use crate::plugin::diagnostic::{DiagnosticStore, NullSink};

        const REMOVE_MISSING_INIT: &str = r#"
leviathan.ui.slot.add{
    region = "main_bar",
    section = "left",
    id = "present.slot",
    priority = 10,
    widget = { kind = "text", value = "present" },
}
leviathan.ui.slot.remove{
    region = "main_bar",
    section = "left",
    id = "missing.slot",
}
"#;

        let tmp = tempfile::tempdir().expect("tmp");
        let dir = tmp.path().join("missing_remove");
        std::fs::create_dir_all(&dir).expect("plugin dir");
        std::fs::write(
            dir.join("plugin.toml"),
            r#"
id = "missing_remove"
name = "Missing Remove"
version = "0.1.0"
api_version = "1.0"
capabilities = ["ui:region:main_bar"]
	"#,
        )
        .expect("manifest");
        std::fs::write(dir.join("init.lua"), REMOVE_MISSING_INIT).expect("init");

        let mut plugin_host = PluginHost::new();
        plugin_host.set_diagnostic_store(DiagnosticStore::with_sink(std::sync::Arc::new(NullSink)));
        plugin_host.trust_local_plugin_root(tmp.path());
        plugin_host
            .load_plugin(&dir)
            .expect("load missing-remove plugin");

        let (main_bar_registry, tab_bar_registry, repo_region_registry, repo_chrome_registry) =
            build_slot_registries(&plugin_host);
        let slot_registry_revision = plugin_host.slot_ops_revision();
        let initial_missing_count = plugin_host
            .diagnostics()
            .entries()
            .iter()
            .filter(|diag| diag.code == "schema.slot_remove_missing")
            .count();
        assert_eq!(initial_missing_count, 1);

        let mut app = App {
            tabs: TabManager::new(std::sync::Arc::new(DefaultPresenter::new()))
                .without_persistence(),
            blank_screen: BlankScreen::new(),
            no_git_screen: None,
            toasts: ToastManager::default(),
            last_animation_tick: None,
            fetch: FetchPolicy::new(),
            git_queue: GitOperationQueue::new(),
            reload_refs_abort: None,
            plugin_host,
            key_chord: KeyChordState::new(),
            main_bar_registry,
            tab_bar_registry,
            repo_region_registry,
            repo_chrome_registry,
            slot_registry_revision,
            pending_focus_reason: None,
            settings: None,
            last_persisted_tabs: None,
            last_synced_repo: None,
            tab_changes_revision: None,
            plugin_tabs_dirty: true,
            last_lua_activity: 0,
            workspace_ui: WorkspaceUi::default(),
            workspace_switcher: WorkspaceSwitcherModel::default(),
        };

        app.rebuild_slot_registries();
        app.rebuild_slot_registries();
        let missing_count_after_noop_rebuilds = app
            .plugin_host
            .diagnostics()
            .entries()
            .iter()
            .filter(|diag| diag.code == "schema.slot_remove_missing")
            .count();
        assert_eq!(missing_count_after_noop_rebuilds, initial_missing_count);

        assert!(app.plugin_host.disable_plugin("missing_remove"));
        let disabled_revision = app.plugin_host.slot_ops_revision();
        assert_ne!(app.slot_registry_revision, disabled_revision);
        app.rebuild_slot_registries();
        assert_eq!(app.slot_registry_revision, disabled_revision);
    }
}
