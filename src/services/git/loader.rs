use std::collections::HashSet;

use git2::{BranchType, Sort};

use crate::services::{CommitSnapshot, RefsSnapshot, RepoSnapshot, StashSnapshot};

use super::{
    refs::load_refs, stashes::load_stashes, working_tree::load_dirty_snapshot, GitService,
};

/// Fields shared by `RepoSnapshot` and `RefsSnapshot`, computed once so the two
/// snapshot builders cannot drift. `current_branch` is computed here (it feeds
/// `fast_forward_candidates`) even though only `RepoSnapshot` keeps it.
struct CommonSnapshot {
    commits: Vec<CommitSnapshot>,
    refs: Vec<crate::services::RepoRef>,
    dirty: Option<crate::services::DirtySnapshot>,
    stashes: Vec<crate::services::StashSnapshot>,
    current_branch: Option<String>,
    head_hash: Option<String>,
    has_more_commits: bool,
    default_remote_name: Option<String>,
    remote_names: Vec<String>,
    fast_forward_candidates: HashSet<String>,
    worktrees: Vec<crate::core::WorktreeInfo>,
    active_worktree_path: std::path::PathBuf,
}

fn load_common(service: &GitService, commit_limit: usize) -> CommonSnapshot {
    let refs = load_refs(service);
    let stashes = load_stashes(service);
    let worktrees = super::worktrees::list_worktrees(service).unwrap_or_default();
    let (commits, has_more_commits) =
        load_commits(service, &refs, &stashes, &worktrees, commit_limit);
    let current_branch = service.current_branch_name();
    let remote_names = load_remote_names(service);
    let default_remote_name = pick_default_remote(&remote_names);
    // Fast-forward candidates are computed lazily (per branch, on right-click)
    // rather than eagerly here: the eager form ran one `graph_descendant_of`
    // ancestry walk per local branch on EVERY load, dominating `load_repo`
    // (hundreds of ms on a repo with dozens of branches) and re-paying it on
    // every scroll-driven "load more commits". See `can_fast_forward_current_to`.
    let fast_forward_candidates = HashSet::new();

    let active_worktree_path = service
        .repo
        .workdir()
        .map(|p| p.canonicalize().unwrap_or_else(|_| p.to_path_buf()))
        .unwrap_or_default();

    CommonSnapshot {
        commits,
        refs,
        dirty: load_dirty_snapshot(service),
        stashes,
        current_branch,
        head_hash: head_hash(service),
        has_more_commits,
        default_remote_name,
        remote_names,
        fast_forward_candidates,
        worktrees,
        active_worktree_path,
    }
}

pub(super) fn load_repo(service: &GitService, commit_limit: usize) -> RepoSnapshot {
    let common = load_common(service, commit_limit);
    RepoSnapshot {
        commits: common.commits,
        refs: common.refs,
        dirty: common.dirty,
        stashes: common.stashes,
        repo_name: repo_name(service),
        current_branch: common.current_branch,
        head_hash: common.head_hash,
        has_more_commits: common.has_more_commits,
        default_remote_name: common.default_remote_name,
        remote_names: common.remote_names,
        fast_forward_candidates: common.fast_forward_candidates,
        worktrees: common.worktrees,
        active_worktree_path: common.active_worktree_path,
    }
}

/// Read-only local state needed to refresh the graph + sidebar refs tree after
/// a fetch. Still inspects the working tree (`dirty`) and the HEAD branch
/// (needed to compute `fast_forward_candidates`); only the repo name is
/// dropped, since a fetch cannot rename the repository.
pub(super) fn load_refs_snapshot(service: &GitService, commit_limit: usize) -> RefsSnapshot {
    let common = load_common(service, commit_limit);
    RefsSnapshot {
        commits: common.commits,
        refs: common.refs,
        dirty: common.dirty,
        stashes: common.stashes,
        head_hash: common.head_hash,
        has_more_commits: common.has_more_commits,
        default_remote_name: common.default_remote_name,
        remote_names: common.remote_names,
        fast_forward_candidates: common.fast_forward_candidates,
        worktrees: common.worktrees,
        active_worktree_path: common.active_worktree_path,
    }
}

fn load_remote_names(service: &GitService) -> Vec<String> {
    service
        .repo
        .remotes()
        .ok()
        .map(|r| r.iter().flatten().map(|s| s.to_string()).collect())
        .unwrap_or_default()
}

fn pick_default_remote(remotes: &[String]) -> Option<String> {
    remotes
        .iter()
        .find(|r| r.as_str() == "origin")
        .cloned()
        .or_else(|| remotes.first().cloned())
}

/// Whether the current branch can strictly fast-forward to `target_branch`
/// (i.e. the current tip is a proper ancestor of the target's tip). Computed
/// on demand for a single branch when its right-click menu opens — one
/// `graph_descendant_of` walk — instead of eagerly for every branch on load.
pub(super) fn can_fast_forward_current_to(service: &GitService, target_branch: &str) -> bool {
    let Some(current) = service.current_branch_name() else {
        return false;
    };
    if current == target_branch {
        return false;
    }
    let tip = |name: &str| {
        service
            .repo
            .find_branch(name, BranchType::Local)
            .ok()
            .and_then(|b| b.get().target())
    };
    let (Some(current_oid), Some(target_oid)) = (tip(&current), tip(target_branch)) else {
        return false;
    };
    current_oid != target_oid
        && super::helpers::is_ancestor(&service.repo, current_oid, target_oid).unwrap_or(false)
}

fn load_commits(
    service: &GitService,
    refs: &[crate::services::RepoRef],
    stashes: &[StashSnapshot],
    worktrees: &[crate::core::WorktreeInfo],
    commit_limit: usize,
) -> (Vec<CommitSnapshot>, bool) {
    let mut roots: Vec<_> = refs
        .iter()
        .map(|r| r.target_hash.clone())
        .chain(stashes.iter().map(|s| s.parent_hash.clone()))
        .chain(worktrees.iter().map(|w| w.head_hash.clone()))
        .filter(|s| git2::Oid::from_str(s).is_ok())
        .collect();
    if let Some(head) = head_hash(service) {
        roots.push(head);
    }
    let replacements = super::helpers::HistoryReplacements::load(&service.repo).unwrap_or_default();
    let order: Box<dyn Iterator<Item = git2::Oid> + '_> = if replacements.is_empty() {
        let Ok(mut walk) = service.repo.revwalk() else {
            return (vec![], false);
        };
        let _ = walk.set_sorting(Sort::TOPOLOGICAL | Sort::TIME);
        for id in &roots {
            if let Ok(oid) = git2::Oid::from_str(id) {
                let _ = walk.push(oid);
            }
        }
        Box::new(walk.filter_map(Result::ok))
    } else {
        let count = format!("--max-count={}", commit_limit.saturating_add(1));
        let Ok(ids) =
            super::helpers::native_history_order(&service.repo, &["--topo-order", &count], &roots)
        else {
            return (vec![], false);
        };
        Box::new(ids.into_iter())
    };
    let mut commits = Vec::with_capacity(commit_limit);
    let mut has_more_commits = false;

    for oid in order {
        let commit = match replacements.commit(&service.repo, oid) {
            Ok(commit) => commit,
            Err(_) => continue,
        };

        if commits.len() == commit_limit {
            has_more_commits = true;
            break;
        }

        let author = commit.author();
        commits.push(CommitSnapshot {
            hash: oid.to_string(),
            message: super::helpers::commit_message_text(&commit)
                .trim_end()
                .to_owned(),
            author_name: super::helpers::decode_commit_text(&commit, author.name_bytes())
                .into_owned(),
            authored_at: author.when().seconds(),
            authored_offset_minutes: author.when().offset_minutes(),
            parent_hashes: (0..commit.parent_count())
                .filter_map(|idx| commit.parent_id(idx).ok())
                .map(|parent_oid| parent_oid.to_string())
                .collect(),
        });
    }

    (commits, has_more_commits)
}

fn repo_name(service: &GitService) -> String {
    service
        .repo
        .workdir()
        .or_else(|| service.repo.path().parent())
        .and_then(|path| path.file_name())
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "unknown".to_string())
}

pub(super) fn head_hash(service: &GitService) -> Option<String> {
    service
        .repo
        .head()
        .ok()
        .and_then(|head| head.peel_to_commit().ok())
        .map(|commit| commit.id().to_string())
}

#[cfg(test)]
mod tests {
    use super::{load_refs_snapshot, load_repo, pick_default_remote};
    use crate::services::{git::GitService, test_support};

    #[test]
    fn pick_default_remote_returns_none_when_empty() {
        assert_eq!(pick_default_remote(&[]), None);
    }

    #[test]
    fn pick_default_remote_returns_only_remote_when_single() {
        let remotes = vec!["upstream".to_string()];
        assert_eq!(pick_default_remote(&remotes), Some("upstream".to_string()));
    }

    #[test]
    fn pick_default_remote_prefers_origin_over_first() {
        let remotes = vec![
            "upstream".to_string(),
            "origin".to_string(),
            "fork".to_string(),
        ];
        assert_eq!(pick_default_remote(&remotes), Some("origin".to_string()));
    }

    #[test]
    fn pick_default_remote_returns_first_when_no_origin() {
        let remotes = vec!["upstream".to_string(), "fork".to_string()];
        assert_eq!(pick_default_remote(&remotes), Some("upstream".to_string()));
    }

    #[test]
    fn snapshots_include_all_remote_names_in_repo_order() {
        let (temp_repo, repo) = test_support::init_test_repo("load_repo_remote_names");
        test_support::add_remote(&repo, "upstream", "https://example.invalid/upstream.git");
        test_support::add_remote(&repo, "origin", "https://example.invalid/origin.git");
        test_support::add_remote(&repo, "fork", "https://example.invalid/fork.git");

        let service = GitService::open(temp_repo.path_str()).expect("open service");
        // Keep libgit2's repository order; selecting the default remote must
        // not move "origin" to the front of the exposed list.
        let expected = vec![
            "fork".to_string(),
            "origin".to_string(),
            "upstream".to_string(),
        ];

        let repo_snapshot = load_repo(&service, 10);
        assert_eq!(repo_snapshot.remote_names, expected);
        assert_eq!(
            repo_snapshot.default_remote_name,
            Some("origin".to_string())
        );

        let refs_snapshot = load_refs_snapshot(&service, 10);
        assert_eq!(refs_snapshot.remote_names, expected);
        assert_eq!(
            refs_snapshot.default_remote_name,
            Some("origin".to_string())
        );
    }
    #[test]
    fn detached_linked_worktree_tip_is_part_of_the_graph() {
        let (temp, _) = test_support::init_test_repo("detached_worktree_graph");
        let parent = tempfile::tempdir().unwrap();
        let path = parent.path().join("detached");
        let output = super::super::process::spawn_git_command(
            temp.path_str(),
            &["worktree", "add", "--detach", path.to_str().unwrap()],
            "create detached worktree",
        )
        .unwrap();
        assert!(output.status.success());
        let detached = git2::Repository::open(&path).unwrap();
        test_support::write_file(&path, "detached.txt", "only here");
        let tip = test_support::commit_all(&detached, "detached change").to_string();
        let service = GitService::open(temp.path_str()).unwrap();
        let snapshot = service.load_repo(10);
        assert!(!snapshot.has_more_commits);
        assert!(snapshot.commits.iter().any(|c| c.hash == tip));
    }

    #[test]
    fn unborn_branch_has_its_name_and_no_line_to_other_history() {
        let (temp, repo) = test_support::init_test_repo("unborn_graph");
        repo.set_head("refs/heads/docs").unwrap();
        let mut service = GitService::open(temp.path_str()).unwrap();
        let loaded = crate::services::presenter::projection::project_loaded(service.load_repo(10));
        assert_eq!(loaded.projection.current_branch, "docs");
        assert!(loaded.projection.head_hash.is_none());
        let dirty = &loaded.projection.graph_rows[0];
        assert!(dirty.dotted_lower.is_empty());
        assert!(dirty.dotted_connectors.is_empty());
        assert!(loaded.projection.graph_rows[1].dotted_upper.is_empty());
        test_support::configure_test_signature(&repo);
        service.commit_dirty_changes("new root", "").unwrap();
        assert_eq!(
            repo.head()
                .unwrap()
                .peel_to_commit()
                .unwrap()
                .parent_count(),
            0
        );
    }

    #[test]
    fn stash_remains_selectable_and_can_be_applied_after_rewording_its_base() {
        let (temp, repo) = test_support::init_test_repo("orphaned_stash_base");
        test_support::configure_test_signature(&repo);
        let mut service = GitService::open(temp.path_str()).unwrap();
        let base = repo.head().unwrap().target().unwrap().to_string();
        test_support::write_file(&temp.path, "tracked.txt", "saved draft");
        service.create_stash(Some("saved draft")).unwrap();
        let stash = repo.refname_to_id("refs/stash").unwrap().to_string();
        service
            .reword_commit(&base, "new root message", &service.rewrite_source())
            .unwrap();
        assert!(service.load_repo(1).has_more_commits);
        let loaded = crate::services::presenter::projection::project_loaded(service.load_repo(10));
        assert!(!loaded.has_more_commits);
        let row = loaded
            .projection
            .commits
            .iter()
            .find(|c| c.hash == stash)
            .unwrap();
        assert_eq!(row.kind, crate::core::CommitKind::Stash);
        service.apply_stash(&row.hash).unwrap();
        assert_eq!(
            std::fs::read(temp.path.join("tracked.txt")).unwrap(),
            b"saved draft"
        );
    }

    #[test]
    fn history_decodes_the_declared_message_encoding() {
        let (temp, repo) = test_support::init_test_repo("encoded_message");
        let base = repo.head().unwrap().peel_to_commit().unwrap();
        let mut raw = format!("tree {}\nparent {}\nauthor Test <t@example.invalid> 1000000000 +0000\ncommitter Test <t@example.invalid> 1000000000 +0000\nencoding ISO-8859-1\n\n",base.tree_id(),base.id()).into_bytes();
        raw.extend_from_slice(b"R\xe9parer le d\xe9p\xf4t\n");
        let oid = repo
            .odb()
            .unwrap()
            .write(git2::ObjectType::Commit, &raw)
            .unwrap();
        repo.head()
            .unwrap()
            .set_target(oid, "encoded commit")
            .unwrap();
        let service = GitService::open(temp.path_str()).unwrap();
        assert_eq!(
            service
                .load_repo(10)
                .commits
                .iter()
                .find(|c| c.hash == oid.to_string())
                .unwrap()
                .message,
            "Réparer le dépôt"
        );
    }
}
