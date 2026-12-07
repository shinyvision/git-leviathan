use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use iced::futures::SinkExt;
use iced::Subscription;
#[cfg(not(target_os = "linux"))]
use notify::Watcher;

use crate::core::TabId;

const DEBOUNCE_MS: u64 = 300;

#[cfg(target_os = "linux")]
mod linux;

fn git_watch_paths(repo: &git2::Repository) -> Vec<PathBuf> {
    let mut paths = vec![repo.path().to_path_buf()];
    if repo.is_worktree() {
        if let Ok(common) = std::fs::read_to_string(repo.path().join("commondir")) {
            if let Ok(path) = repo
                .path()
                .join(common.trim_end_matches(['\r', '\n']))
                .canonicalize()
            {
                paths.push(path);
            }
        }
    }
    paths
}

/// Reject churn from `.git/objects/` (every fetch packfile lands here,
/// producing hundreds of events that never change refs the UI renders) and
/// `.git/logs/` (reflog-only). All other paths are relevant.
fn is_relevant_event_path(path: &Path) -> bool {
    let p_str = path.to_string_lossy();
    const NOISE_PREFIXES: &[&str] = &[
        "/.git/objects/",
        "\\.git\\objects\\",
        "/.git/logs/",
        "\\.git\\logs\\",
    ];
    !NOISE_PREFIXES.iter().any(|prefix| p_str.contains(prefix))
}

pub fn watch_repo_files(tab_id: TabId, repo_path: PathBuf) -> Subscription<(TabId, PathBuf)> {
    #[derive(Hash)]
    struct Id {
        tag: &'static str,
        tab_id: TabId,
        path: PathBuf,
    }
    fn build(id: &Id) -> impl iced::futures::Stream<Item = (TabId, PathBuf)> {
        let repo_path = id.path.clone();
        let tab_id = id.tab_id;
        iced::stream::channel(1, move |sender| run(tab_id, repo_path, sender))
    }
    Subscription::run_with(
        Id {
            tag: "repo-file-watcher",
            tab_id,
            path: repo_path,
        },
        build,
    )
}

async fn run(
    tab_id: TabId,
    repo_path: PathBuf,
    mut sender: iced::futures::channel::mpsc::Sender<(TabId, PathBuf)>,
) {
    let (changed, mut changes) = tokio::sync::mpsc::channel(1);
    let rescan = Arc::new(AtomicBool::new(false));
    let setup = {
        let path = repo_path.clone();
        let rescan = rescan.clone();
        tokio::task::spawn_blocking(move || WatcherHandle::start(path, changed, rescan))
    };
    let mut watches = match setup.await {
        Ok(Ok(watches)) => watches,
        Ok(Err(e)) => {
            eprintln!("git_leviathan: could not start repository watcher: {e}");
            return;
        }
        Err(e) => {
            eprintln!("git_leviathan: repository watcher task failed: {e}");
            return;
        }
    };

    // Refresh once after registration to cover changes made while
    // the initial Git snapshot and the watch setup ran concurrently.
    loop {
        let debounce = Duration::from_millis(DEBOUNCE_MS);
        while let Ok(Some(())) = tokio::time::timeout(debounce, changes.recv()).await {}
        if rescan.swap(false, Ordering::Relaxed) {
            let Ok(updated) = tokio::task::spawn_blocking(move || {
                watches.refresh();
                watches
            })
            .await
            else {
                return;
            };
            watches = updated;
        }
        if sender.send((tab_id, repo_path.clone())).await.is_err() {
            return;
        }
        if changes.recv().await.is_none() {
            return;
        }
    }
}

/// Moves `Drop` of a `notify::RecommendedWatcher` onto a background thread.
/// The destructor joins the watcher's event-loop thread and calls
/// `inotify_rm_watch` / `FSEventStreamStop` for every registered path, which
/// can block for hundreds of milliseconds on large repos and would otherwise
/// freeze the UI during shutdown.
struct WatcherHandle {
    inner: Option<notify::RecommendedWatcher>,
    path: PathBuf,
    #[cfg(target_os = "linux")]
    directories: linux::DirectoryWatches,
    #[cfg(target_os = "linux")]
    changed: tokio::sync::mpsc::Sender<()>,
}

impl WatcherHandle {
    fn start(
        path: PathBuf,
        changed: tokio::sync::mpsc::Sender<()>,
        rescan: Arc<AtomicBool>,
    ) -> notify::Result<Self> {
        let signal = changed.clone();
        let watcher = notify::recommended_watcher(move |result: notify::Result<notify::Event>| {
            let Ok(event) = result else { return };
            let relevant = matches!(
                event.kind,
                notify::EventKind::Create(_)
                    | notify::EventKind::Modify(_)
                    | notify::EventKind::Remove(_)
            ) && event.paths.iter().any(|path| is_relevant_event_path(path));
            if relevant || event.need_rescan() {
                #[cfg(target_os = "linux")]
                if linux::watch_set_may_have_changed(&event) {
                    rescan.store(true, Ordering::Relaxed);
                }
                let _ = signal.try_send(());
            }
        })?;
        #[cfg(not(target_os = "linux"))]
        let _ = rescan;
        let mut handle = Self {
            inner: Some(watcher),
            path,
            #[cfg(target_os = "linux")]
            directories: linux::DirectoryWatches::default(),
            #[cfg(target_os = "linux")]
            changed,
        };
        handle.refresh();
        Ok(handle)
    }

    fn refresh(&mut self) {
        let watcher = self.inner.as_mut().expect("live watcher");
        let Ok(repo) = super::git_detect::open_repository(&self.path) else {
            return;
        };
        #[cfg(target_os = "linux")]
        self.directories.refresh(watcher, &repo, &self.changed);
        #[cfg(not(target_os = "linux"))]
        for path in git_watch_paths(&repo)
            .into_iter()
            .chain(repo.workdir().map(Path::to_owned))
        {
            let _ = watcher.watch(&path, notify::RecursiveMode::Recursive);
        }
    }
}

impl Drop for WatcherHandle {
    fn drop(&mut self) {
        if let Some(watcher) = self.inner.take() {
            std::thread::spawn(move || drop(watcher));
        }
    }
}
