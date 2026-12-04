//! Preserve the on-disk bytes of paths a two-tree checkout can overwrite.
//! A required smudge filter can fail after Git has already replaced files.
use super::helpers::{command_dir, process_output_detail};
use super::process::spawn_git_command;
use crate::services::GitError;
use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

fn io_error(error: io::Error) -> GitError {
    GitError::Other(format!("preserve files for checkout: {error}"))
}

pub(super) fn with_backup(
    repo: &git2::Repository,
    old: &str,
    new: &str,
    recurse: bool,
    update: impl FnOnce() -> Result<(), GitError>,
    finish: impl FnOnce() -> Result<(), GitError>,
) -> Result<(), GitError> {
    let dir = command_dir(repo)?;
    let workdir = Path::new(&dir);
    let mut roots = BTreeMap::new();
    collect_checkout_paths(&dir, old, new, recurse, &mut roots)?;
    let index = std::env::var_os("GIT_INDEX_FILE")
        .map(|p| workdir.join(p))
        .unwrap_or_else(|| repo.path().join("index"));
    let old_index = match fs::read(&index) {
        Ok(bytes) => Some(bytes),
        Err(e) if e.kind() == io::ErrorKind::NotFound => None,
        Err(e) => return Err(io_error(e)),
    };
    with_saved_files(workdir, roots, || {
        update().and_then(|_| {
            let published = fs::File::open(&index);
            let Err(failure) = finish() else {
                return Ok(());
            };
            // Keep a handle to the index read-tree published. A different Git
            // process may stage changes while the ref transaction finishes.
            if let Err(error) = restore_index(&index, published, old_index.as_deref()) {
                let recovery = old_index
                    .as_ref()
                    .map(|bytes| -> io::Result<PathBuf> {
                        use std::io::Write;
                        let mut file = tempfile::Builder::new()
                            .prefix("checkout-index-")
                            .tempfile_in(repo.path())?;
                        file.write_all(bytes)?;
                        Ok(file.keep()?.1)
                    })
                    .transpose()
                    .map_err(io_error)?;
                return Err(GitError::Other(format!(
                    "{failure}. Could not restore index: {error}. Prior index: {}",
                    recovery.map_or_else(|| "absent".into(), |path| path.display().to_string())
                )));
            }
            Err(failure)
        })
    })
}

fn with_saved_files(
    workdir: &Path,
    roots: BTreeMap<PathBuf, bool>,
    update: impl FnOnce() -> Result<(), GitError>,
) -> Result<(), GitError> {
    let scratch = tempfile::Builder::new()
        .prefix(".git-leviathan-checkout-")
        .tempdir_in(workdir)
        .map_err(io_error)?;
    fs::write(scratch.path().join(".gitignore"), "*\n").map_err(io_error)?;
    let mut originals = Vec::new();
    let mut copied_roots = std::collections::BTreeSet::new();
    for (path, gitlink_only) in roots {
        if path.ancestors().skip(1).any(|p| copied_roots.contains(p)) {
            continue;
        }
        copied_roots.insert(path.clone());
        let saved = scratch.path().join(originals.len().to_string());
        match fs::symlink_metadata(&path) {
            Ok(m)
                if gitlink_only
                    && m.is_dir()
                    && fs::read_dir(&path).map_err(io_error)?.next().is_some() =>
            {
                continue
            }
            Ok(_) => {
                copy_entry(&path, &saved).map_err(io_error)?;
                originals.push((path, Some(saved)));
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => originals.push((path, None)),
            Err(e) => return Err(io_error(e)),
        }
    }
    let result = update();
    super::working_tree::finish_saved_paths(workdir, scratch, originals, result)
}

pub(super) fn with_hard_reset_backup(
    repo: &git2::Repository,
    target: &str,
    update: impl FnOnce() -> Result<(), GitError>,
) -> Result<(), GitError> {
    let dir = command_dir(repo)?;
    let workdir = Path::new(&dir);
    let recurse = recurses_submodules(&dir)?;
    let mut roots = BTreeMap::new();
    if let Some(old) = repo.head().ok().and_then(|r| r.target()) {
        collect_checkout_paths(&dir, &old.to_string(), target, recurse, &mut roots)?;
    }
    // A hard reset can overwrite drafts even when both commits have the same tree.
    let dirty = spawn_git_command(
        &dir,
        &[
            "diff-index",
            "--name-only",
            "--no-renames",
            "--ignore-submodules=none",
            "-z",
            target,
            "--",
        ],
        "list reset paths",
    )?;
    let tracked = spawn_git_command(&dir, &["ls-files", "-v", "-z"], "inspect reset index")?;
    if !tracked.status.success() {
        return Err(GitError::Other(process_output_detail(&tracked)));
    }
    let dirty_paths = dirty
        .stdout
        .split(|b| *b == 0)
        .filter(|bytes| !bytes.is_empty());
    let hidden = tracked
        .stdout
        .split(|b| *b == 0)
        .filter(|bytes| {
            bytes.len() > 2
                && (!dirty.status.success() || bytes[0].is_ascii_lowercase() || bytes[0] == b'S')
        })
        .map(|bytes| &bytes[2..]);
    for bytes in dirty_paths.chain(hidden) {
        let path = checkout_root(
            workdir,
            &super::paths::native(&super::paths::from_bytes(bytes)),
        )?;
        if path.is_dir() && !path.is_symlink() && path.join(".git").exists() {
            if !recurse {
                continue;
            }
            if let Ok(child) = git2::Repository::open(&path) {
                collect_worktree_metadata(&child, true, &mut roots)?;
            }
        }
        roots.insert(path, false);
    }
    with_saved_files(workdir, roots, update)
}

pub(super) fn recurses_submodules(dir: &str) -> Result<bool, GitError> {
    let config = spawn_git_command(
        dir,
        &[
            "config",
            "--type=bool",
            "--default=false",
            "--get",
            "submodule.recurse",
        ],
        "read submodule checkout configuration",
    )?;
    if !config.status.success() {
        return Err(GitError::Other(process_output_detail(&config)));
    }
    Ok(config.stdout.starts_with(b"true"))
}

fn checkout_root(workdir: &Path, relative: &Path) -> Result<PathBuf, GitError> {
    let mut root = workdir.to_path_buf();
    for part in relative.components() {
        root.push(part);
        match fs::symlink_metadata(&root) {
            Ok(m) if m.is_dir() => (),
            Ok(_) => break,
            Err(e) if e.kind() == io::ErrorKind::NotFound => break,
            Err(e) => return Err(io_error(e)),
        }
    }
    Ok(root)
}

fn collect_worktree_metadata(
    repo: &git2::Repository,
    nested: bool,
    roots: &mut BTreeMap<PathBuf, bool>,
) -> Result<(), GitError> {
    for file in ["HEAD", "index", "config", "config.worktree", "logs/HEAD"] {
        roots.insert(repo.path().join(file), false);
    }
    if nested {
        let dir = command_dir(repo)?;
        let entries = spawn_git_command(
            &dir,
            &["ls-files", "--stage", "-z"],
            "inspect nested submodules",
        )?;
        if !entries.status.success() {
            return Err(GitError::Other(process_output_detail(&entries)));
        }
        for entry in entries
            .stdout
            .split(|b| *b == 0)
            .filter(|e| e.starts_with(b"160000 "))
        {
            let Some(tab) = entry.iter().position(|b| *b == b'\t') else {
                continue;
            };
            let relative = super::paths::native(&super::paths::from_bytes(&entry[tab + 1..]));
            let path = Path::new(&dir).join(&relative);
            if checkout_root(Path::new(&dir), &relative)? == path
                && !path.is_symlink()
                && path.join(".git").exists()
            {
                let child = git2::Repository::open(path)
                    .map_err(|e| super::helpers::wrap_git2_error("open nested submodule", e))?;
                collect_worktree_metadata(&child, true, roots)?;
            }
        }
    }
    Ok(())
}

fn collect_checkout_paths(
    dir: &str,
    old: &str,
    new: &str,
    recurse: bool,
    roots: &mut BTreeMap<PathBuf, bool>,
) -> Result<(), GitError> {
    let workdir = Path::new(dir);
    let delta = spawn_git_command(
        dir,
        &[
            "diff-tree",
            "-r",
            "--raw",
            "--no-commit-id",
            "--no-renames",
            "--no-abbrev",
            "--ignore-submodules=none",
            "-z",
            old,
            new,
            "--",
        ],
        "list checkout paths",
    )?;
    if !delta.status.success() {
        return Err(GitError::Other(process_output_detail(&delta)));
    }
    // When a parent doesn't exist yet (or is a file or symlink), the
    // checkout can replace that whole entry with a directory.

    let mut fields = delta.stdout.split(|b| *b == 0);
    while let Some(header) = fields.next().filter(|h| !h.is_empty()) {
        let path = fields
            .next()
            .filter(|p| !p.is_empty())
            .ok_or_else(|| GitError::Other("incomplete checkout path list".into()))?;
        let relative = super::paths::native(&super::paths::from_bytes(path));
        let root = checkout_root(workdir, &relative)?;
        let mut modes = header
            .strip_prefix(b":")
            .unwrap_or(header)
            .split(|b| *b == b' ');
        let old_mode = modes.next();
        let new_mode = modes.next();
        let gitlink_only = [old_mode, new_mode]
            .iter()
            .all(|m| matches!(m, Some(b"160000" | b"000000")));
        if recurse
            && [old_mode, new_mode].contains(&Some(b"160000".as_slice()))
            && root == workdir.join(&relative)
            && fs::symlink_metadata(&root).is_ok_and(|m| m.is_dir())
            && root.join(".git").exists()
        {
            let child = git2::Repository::open(&root)
                .map_err(|e| super::helpers::wrap_git2_error("open submodule for checkout", e))?;
            let changing_tip = old_mode == Some(b"160000") && new_mode == Some(b"160000");
            collect_worktree_metadata(&child, !changing_tip, roots)?;
            if changing_tip {
                let child_dir = command_dir(&child)?;
                let oid = |bytes: Option<&[u8]>| {
                    bytes
                        .and_then(|b| std::str::from_utf8(b).ok())
                        .and_then(|s| git2::Oid::from_str(s).ok())
                        .ok_or_else(|| {
                            GitError::Other("incomplete submodule checkout delta".into())
                        })
                };
                let old_child = oid(modes.next())?;
                let new_child = oid(modes.next())?;
                // An inactive module need not have the requested objects.
                // Keep its directory available for rollback and let native
                // Git decide whether that module participates in the switch.
                if child.find_commit(old_child).is_ok() && child.find_commit(new_child).is_ok() {
                    collect_checkout_paths(
                        &child_dir,
                        &old_child.to_string(),
                        &new_child.to_string(),
                        true,
                        roots,
                    )?;
                    continue;
                }
            }
        }
        roots
            .entry(root)
            .and_modify(|only| *only &= gitlink_only && !recurse)
            .or_insert(gitlink_only && !recurse);
    }
    Ok(())
}

fn restore_index(
    index: &Path,
    published: io::Result<fs::File>,
    bytes: Option<&[u8]>,
) -> io::Result<()> {
    use std::io::{Read, Write};
    let mut name = index.as_os_str().to_owned();
    name.push(".lock");
    let lock_path = PathBuf::from(name);
    let mut lock = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&lock_path)?;
    let result = (|| {
        let mut expected = Vec::new();
        published?.read_to_end(&mut expected)?;
        if fs::read(index)? != expected {
            return Err(io::Error::other("index changed during checkout"));
        }
        if let Some(bytes) = bytes {
            lock.write_all(bytes)?;
            drop(lock);
            fs::rename(&lock_path, index)
        } else {
            drop(lock);
            fs::remove_file(index)
        }
    })();
    if result.is_err() || bytes.is_none() {
        fs::remove_file(lock_path)?;
    }
    result
}

fn copy_entry(source: &Path, target: &Path) -> io::Result<()> {
    let meta = fs::symlink_metadata(source)?;
    if meta.is_symlink() {
        let link = fs::read_link(source)?;
        #[cfg(unix)]
        return std::os::unix::fs::symlink(link, target);
        #[cfg(windows)]
        {
            use std::os::windows::fs::{symlink_dir, symlink_file, FileTypeExt};
            return if meta.file_type().is_symlink_dir() {
                symlink_dir(link, target)
            } else {
                symlink_file(link, target)
            };
        }
    }
    if meta.is_dir() {
        fs::create_dir(target)?;
        for entry in fs::read_dir(source)? {
            let entry = entry?;
            copy_entry(&entry.path(), &target.join(entry.file_name()))?;
        }
        fs::set_permissions(target, meta.permissions())
    } else if meta.is_file() {
        fs::copy(source, target).map(|_| ())
    } else {
        Err(io::Error::other(format!(
            "unsupported checkout entry {}",
            source.display()
        )))
    }
}

#[cfg(all(test, unix))]
mod tests {
    use crate::services::git::{process::spawn_git_command, GitService};
    use crate::services::test_support::{
        commit_all, configure_test_signature, create_branch, init_test_repo, write_file,
    };
    use std::fs;

    #[test]
    fn recursive_checkout_preserves_submodule_state_on_filter_failure_and_updates_on_retry() {
        let (temp, repo) = init_test_repo("recursive_checkout");
        let (source, child) = init_test_repo("recursive_child");
        configure_test_signature(&repo);
        let old = child.head().unwrap().target().unwrap().to_string();
        write_file(&source.path, "tracked.txt", "updated child");
        let new = commit_all(&child, "update child").to_string();
        let git = |dir: &str, args: &[&str]| {
            let out = spawn_git_command(dir, args, "recursive checkout fixture").unwrap();
            assert!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
        };
        let dir = temp.path_str();
        let module = temp.path.join("child");
        let sub = module.to_str().unwrap();
        git(
            dir,
            &[
                "-c",
                "protocol.file.allow=always",
                "submodule",
                "add",
                source.path_str(),
                "child",
            ],
        );
        git(sub, &["checkout", "--detach", &old]);
        write_file(&temp.path, ".gitattributes", "z-file filter=fail\n");
        git(dir, &["add", "."]);
        git(dir, &["commit", "-m", "old child"]);
        let main = repo.head().unwrap().shorthand().unwrap().to_owned();
        git(dir, &["switch", "-c", "upgrade"]);
        git(sub, &["checkout", "--detach", &new]);
        write_file(&temp.path, "z-file", "new parent file");
        git(dir, &["add", "."]);
        git(dir, &["commit", "-m", "update child"]);
        git(dir, &["config", "submodule.recurse", "true"]);
        git(dir, &["switch", &main]);
        git(sub, &["switch", "-c", "my-child"]);
        git(dir, &["config", "filter.fail.required", "true"]);
        git(dir, &["config", "filter.fail.clean", "cat"]);
        git(dir, &["config", "filter.fail.smudge", "false"]);
        let mut service = GitService::open(dir).unwrap();
        assert!(service.checkout_branch("upgrade").is_err());
        let child = git2::Repository::open(&module).unwrap();
        assert_eq!(child.head().unwrap().shorthand(), Some("my-child"));
        assert_eq!(fs::read(module.join("tracked.txt")).unwrap(), b"base\n");
        git(dir, &["config", "filter.fail.smudge", "cat"]);
        service.checkout_branch("upgrade").unwrap();
        assert_eq!(child.head().unwrap().target().unwrap().to_string(), new);
        assert!(!service.workdir_has_changes().unwrap());
        let target = service.head_hash().unwrap();
        service.checkout_branch(&main).unwrap();
        write_file(&temp.path, "tracked.txt", "uncommitted draft");
        git(dir, &["config", "filter.fail.smudge", "false"]);
        assert!(service
            .reset_current_branch_to_commit(&target, crate::services::ResetMode::Hard, None)
            .is_err());
        assert_eq!(
            fs::read(temp.path.join("tracked.txt")).unwrap(),
            b"uncommitted draft"
        );
        assert_eq!(child.head().unwrap().target().unwrap().to_string(), old);
    }

    #[test]
    fn checkout_and_safe_branch_deletion_follow_replacement_refs() {
        let (temp, repo) = init_test_repo("checkout_replaced_branch");
        configure_test_signature(&repo);
        let source_branch = repo.head().unwrap().shorthand().unwrap().to_string();
        let base = repo.head().unwrap().target().unwrap();
        let topic = commit_all(&repo, "topic with original tree");
        create_branch(&repo, "topic");
        write_file(&temp.path, "new.txt", "replacement tree");
        let replacement = commit_all(&repo, "replacement tree");
        repo.reset(
            &repo.find_object(base, None).unwrap(),
            git2::ResetType::Hard,
            None,
        )
        .unwrap();
        // Make the replacement an independent root, so its effective history is disjoint.
        let tree = repo.find_commit(replacement).unwrap().tree().unwrap();
        let sig = repo.signature().unwrap();
        let root = repo
            .commit(None, &sig, &sig, "replacement root", &tree, &[])
            .unwrap();
        repo.reference(
            &format!("refs/replace/{topic}"),
            root,
            false,
            "replace ancestry",
        )
        .unwrap();
        let mut service = GitService::open(temp.path_str()).unwrap();
        service.checkout_branch("topic").unwrap();
        assert_eq!(
            fs::read(temp.path.join("new.txt")).unwrap(),
            b"replacement tree"
        );
        let status =
            spawn_git_command(temp.path_str(), &["status", "--porcelain"], "status").unwrap();
        assert!(status.status.success() && status.stdout.is_empty());
        assert!(service.delete_branch(&source_branch, false, false).is_err());
        assert_eq!(
            repo.refname_to_id(&format!("refs/heads/{source_branch}"))
                .unwrap(),
            base
        );
    }

    #[test]
    fn ref_update_failure_restores_the_original_index_and_checkout() {
        let (temp, repo) = init_test_repo("checkout_ref_rollback");
        configure_test_signature(&repo);
        let source = repo.head().unwrap().target().unwrap().to_string();
        write_file(&temp.path, "tracked.txt", "target contents");
        let target = commit_all(&repo, "target").to_string();
        repo.reset(
            &repo
                .find_object(git2::Oid::from_str(&source).unwrap(), None)
                .unwrap(),
            git2::ResetType::Hard,
            None,
        )
        .unwrap();
        write_file(&temp.path, "draft.txt", "staged before checkout");
        let mut index = repo.index().unwrap();
        index.add_path(std::path::Path::new("draft.txt")).unwrap();
        index.write().unwrap();
        let original = fs::read(repo.path().join("index")).unwrap();
        let result = super::with_backup(
            &repo,
            &source,
            &target,
            false,
            || {
                let out = spawn_git_command(
                    temp.path_str(),
                    &["read-tree", "-m", "-u", &source, &target],
                    "checkout",
                )?;
                assert!(out.status.success());
                assert_eq!(
                    fs::read(temp.path.join("tracked.txt")).unwrap(),
                    b"target contents"
                );
                Ok(())
            },
            || Err(super::GitError::Other("ref transaction failed".into())),
        );
        assert!(result
            .unwrap_err()
            .to_string()
            .contains("ref transaction failed"));
        assert_eq!(fs::read(repo.path().join("index")).unwrap(), original);
        assert_eq!(fs::read(temp.path.join("tracked.txt")).unwrap(), b"base\n");
        assert_eq!(
            fs::read(temp.path.join("draft.txt")).unwrap(),
            b"staged before checkout"
        );
    }

    #[test]
    fn checkout_filter_failure_restores_raw_files_directories_and_index() {
        let (temp, repo) = init_test_repo("checkout_filter_rollback");
        configure_test_signature(&repo);
        let git = |args: &[&str]| {
            let out = spawn_git_command(temp.path_str(), args, args[0]).unwrap();
            assert!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
            out.stdout
        };
        write_file(&temp.path, ".gitattributes", "z filter=test\n");
        write_file(&temp.path, "a", "source file\n");
        write_file(&temp.path, "z", "original z\n");
        let original = commit_all(&repo, "source");
        let source_branch = repo.head().unwrap().shorthand().unwrap().to_string();
        create_branch(&repo, "topic");
        git(&["switch", "topic"]);
        fs::remove_file(temp.path.join("a")).unwrap();
        write_file(&temp.path, "a/child", "replaced file");
        write_file(&temp.path, "added/subdir/child", "new child");
        write_file(&temp.path, "z", "new z");
        git(&["add", "-A"]);
        git(&["commit", "-qm", "target"]);
        git(&["switch", &source_branch]);
        git(&["config", "filter.test.smudge", "false"]);
        git(&["config", "filter.test.required", "true"]);
        git(&["config", "filter.test.clean", "cat"]);
        let tree_before = git(&["write-tree"]);
        let mut service = GitService::open(temp.path_str()).unwrap();
        assert!(service
            .checkout_branch("topic")
            .unwrap_err()
            .to_string()
            .contains("smudge"));
        assert_eq!(repo.head().unwrap().target(), Some(original));
        assert_eq!(git(&["write-tree"]), tree_before);
        assert!(git(&["status", "--porcelain"]).is_empty());
        assert_eq!(fs::read(temp.path.join("a")).unwrap(), b"source file\n");
        assert_eq!(fs::read(temp.path.join("z")).unwrap(), b"original z\n");
        assert!(!temp.path.join("added").exists());
    }
}
