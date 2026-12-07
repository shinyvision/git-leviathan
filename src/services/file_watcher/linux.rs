//! inotify needs one watch per directory. Prune ignored subtrees before
//! descending and register each remaining directory non-recursively.
use notify::event::{CreateKind, ModifyKind, RemoveKind, RenameMode};
use notify::{Event, EventKind, RecursiveMode, Watcher};
use std::collections::HashSet;
use std::ffi::OsStr;
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use tokio::sync::mpsc;

pub(super) fn watch_set_may_have_changed(event: &Event) -> bool {
    event.need_rescan()
        || matches!(
            event.kind,
            EventKind::Create(CreateKind::Folder) | EventKind::Remove(RemoveKind::Folder)
        )
        || (matches!(
            event.kind,
            EventKind::Modify(ModifyKind::Name(
                RenameMode::To | RenameMode::Both | RenameMode::Any
            ))
        ) && event.paths.last().is_some_and(|path| path.is_dir()))
        || event.paths.iter().any(|p| {
            matches!(
                p.file_name().map(OsStr::as_bytes),
                Some(b".gitignore" | b".git" | b"commondir" | b"index" | b"config")
            ) || p.ends_with("info/exclude")
        })
}

#[derive(Default)]
pub(super) struct DirectoryWatches {
    watched: HashSet<PathBuf>,
}

impl DirectoryWatches {
    pub(super) fn refresh(
        &mut self,
        watcher: &mut notify::RecommendedWatcher,
        repo: &git2::Repository,
        changes: &mpsc::Sender<()>,
    ) {
        let git_dirs = super::git_watch_paths(repo);
        let workdir = repo.workdir();
        let index = repo.index().ok();
        let mut pending = git_dirs.clone();
        pending.extend(workdir.map(Path::to_owned));
        let mut previous = std::mem::take(&mut self.watched);
        while let Some(dir) = pending.pop() {
            if changes.is_closed() {
                return;
            }
            if self.watched.contains(&dir) {
                continue;
            }
            // The kernel drops watches on deletion and notify removes them
            // on move-out. Rebind even an identical path: a directory can
            // move away and back before the debounce timer fires.
            if watcher.watch(&dir, RecursiveMode::NonRecursive).is_err() {
                continue;
            }
            previous.remove(&dir);
            self.watched.insert(dir.clone());

            let Ok(entries) = fs::read_dir(&dir) else {
                continue;
            };
            for entry in entries.flatten() {
                if !entry.file_type().is_ok_and(|t| t.is_dir()) {
                    continue;
                }
                let path = entry.path();
                if git_dirs.iter().any(|root| path.starts_with(root)) {
                    if git_dirs.contains(&dir)
                        && matches!(entry.file_name().as_bytes(), b"objects" | b"logs")
                    {
                        continue;
                    }
                } else if let Some(relative) = workdir.and_then(|root| path.strip_prefix(root).ok())
                {
                    if entry.file_name() == ".git"
                        || ignored_directory(repo, index.as_ref(), relative)
                    {
                        continue;
                    }
                }
                pending.push(path);
            }
        }
        for path in &previous {
            let _ = watcher.unwatch(path);
        }
    }
}

fn ignored_directory(repo: &git2::Repository, index: Option<&git2::Index>, path: &Path) -> bool {
    if !repo.is_path_ignored(path).unwrap_or(false) {
        return false;
    }
    // Git still tracks files force-added beneath an ignored directory.
    let mut prefix = path.as_os_str().as_bytes().to_vec();
    prefix.push(b'/');
    index.is_some_and(|index| {
        index.find_prefix(prefix).is_err() && index.get_path(path, 0).is_none()
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn watches_git_visible_directories_and_updates_coverage_after_changes() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let repo = git2::Repository::init(root).unwrap();
        for dir in [
            "build/keep",
            "build/generated/large",
            "src/empty",
            "src/cache/out",
        ] {
            fs::create_dir_all(root.join(dir)).unwrap();
        }
        fs::write(root.join(".gitignore"), "/build/\n").unwrap();
        fs::write(root.join("src/.gitignore"), "cache/\n").unwrap();
        fs::write(root.join("build/keep/tracked"), "").unwrap();
        let mut index = repo.index().unwrap();
        index.add_path(Path::new("build/keep/tracked")).unwrap();
        index.write().unwrap();
        std::os::unix::fs::symlink(root, root.join("src/cycle")).unwrap();
        let (events, rx) = std::sync::mpsc::channel();
        let mut watcher = notify::recommended_watcher(move |event| {
            events.send(event).ok();
        })
        .unwrap();
        let (changes, _receiver) = mpsc::channel(1);
        let mut dirs = DirectoryWatches::default();
        dirs.refresh(&mut watcher, &repo, &changes);
        for dir in ["src/empty", "build/keep", ".git/refs/heads"] {
            assert!(dirs.watched.contains(&root.join(dir)), "{dir}");
        }
        for dir in [
            "build/generated",
            "src/cache",
            "src/cycle",
            ".git/logs",
            ".git/objects",
        ] {
            assert!(!dirs.watched.contains(&root.join(dir)), "{dir}");
        }

        fs::rename(root.join("src/empty"), root.join("src/moved")).unwrap();
        fs::create_dir(root.join("src/empty")).unwrap();
        fs::remove_file(root.join("src/.gitignore")).unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        loop {
            let event = rx
                .recv_timeout(deadline.saturating_duration_since(std::time::Instant::now()))
                .unwrap()
                .unwrap();
            if event.paths.iter().any(|p| p.starts_with(root.join("src")))
                && watch_set_may_have_changed(&event)
            {
                break;
            }
        }
        dirs.refresh(&mut watcher, &repo, &changes);
        assert!(dirs.watched.contains(&root.join("src/cache/out")));

        for dir in ["src/moved", "src/empty", "src/cache/out", "build/keep"] {
            let path = root.join(dir).join("test");
            fs::write(&path, "changed").unwrap();
            let deadline = std::time::Instant::now() + Duration::from_secs(3);
            loop {
                let event = rx
                    .recv_timeout(deadline.saturating_duration_since(std::time::Instant::now()))
                    .unwrap()
                    .unwrap();
                if event.paths.contains(&path) {
                    break;
                }
            }
        }
    }
}
