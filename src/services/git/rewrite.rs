//! Rewrite history without checking out intermediate trees. Both operations
//! preserve the tip tree, so the existing index and worktree need no update.

use std::collections::HashMap;

use git2::{ObjectType, Oid, Repository, Sort};

use super::helpers::wrap_git2_error;
use super::hooks::{self, PostHook, RewriteCommand};
use crate::services::GitError;

pub(super) struct BranchRewrite<'a> {
    repo: &'a Repository,
    branch: String,
    tip: Oid,
    replacements: super::helpers::HistoryReplacements,
}

impl<'a> BranchRewrite<'a> {
    pub fn start(repo: &'a Repository, selected: Oid) -> Result<Self, GitError> {
        if super::sequencer::operation_in_progress(repo) {
            return Err(GitError::Other(
                "finish the current Git operation before rewriting history".into(),
            ));
        }
        let head = repo.head().map_err(|e| wrap_git2_error("read HEAD", e))?;
        let branch = head.name().filter(|_| head.is_branch()).ok_or_else(|| {
            GitError::Other("rewriting history requires a checked-out branch".into())
        })?;
        let tip = head
            .peel_to_commit()
            .map_err(|e| wrap_git2_error("read branch tip", e))?;
        let replacements = super::helpers::HistoryReplacements::load(repo)?;
        let mut ancestor = tip.id();
        while ancestor != selected {
            let commit = replacements.commit(repo, ancestor)?;
            if commit.parent_count() == 0 {
                return Err(GitError::Other(
                    "selected commits must be on the current branch's first-parent chain".into(),
                ));
            }
            ancestor = commit
                .parent_id(0)
                .map_err(|e| wrap_git2_error("read first parent", e))?;
        }
        Ok(Self {
            repo,
            branch: branch.into(),
            tip: tip.id(),
            replacements,
        })
    }

    pub fn commit(&self, id: Oid) -> Result<git2::Commit<'a>, GitError> {
        let commit = self.replacements.commit(self.repo, id)?;
        if commit.parent_count() == 0
            && commit
                .raw_header_bytes()
                .split(|b| *b == b'\n')
                .any(|line| line.starts_with(b"parent "))
        {
            return Err(GitError::Other(
                "fetch the missing parents before rewriting a shallow boundary commit".into(),
            ));
        }
        Ok(commit)
    }

    pub fn finish(
        self,
        old: Oid,
        new: Oid,
        mut rewritten: Vec<(Oid, Oid)>,
        operation: &str,
    ) -> Result<(), GitError> {
        let config = super::process::spawn_git_command(
            &super::helpers::command_dir(self.repo)?,
            &["config", "--type=bool", "--get", "commit.gpgSign"],
            "read commit signing setting",
        )?;
        let sign = match config.status.code() {
            Some(0) => config.stdout.starts_with(b"true"),
            Some(1) => false,
            _ => {
                return Err(GitError::Other(super::helpers::process_output_detail(
                    &config,
                )))
            }
        };
        let finalize = |id| {
            if sign {
                sign_commit(self.repo, id)
            } else {
                Ok(id)
            }
        };
        let new = finalize(new)?;
        for pair in &mut rewritten {
            pair.1 = new;
        }
        let oldest = rewritten.first().map(|pair| pair.0).unwrap_or(old);
        let mut replacements = HashMap::from([(old, new)]);
        if old != self.tip {
            let order: Box<dyn Iterator<Item = Result<Oid, git2::Error>> + '_> =
                if self.replacements.is_empty() {
                    let mut walk = self
                        .repo
                        .revwalk()
                        .map_err(|e| wrap_git2_error("walk descendants", e))?;
                    walk.set_sorting(Sort::TOPOLOGICAL | Sort::REVERSE)
                        .and_then(|_| walk.push(self.tip))
                        .and_then(|_| walk.hide(old))
                        .map_err(|e| wrap_git2_error("order descendants", e))?;
                    Box::new(walk)
                } else {
                    let ids = super::helpers::native_history_order(
                        self.repo,
                        &["--topo-order", "--reverse"],
                        &[self.tip.to_string(), format!("^{old}")],
                    )?;
                    Box::new(ids.into_iter().map(Ok))
                };
            let odb = self
                .repo
                .odb()
                .map_err(|e| wrap_git2_error("open object database", e))?;
            for id in order {
                let id = id.map_err(|e| wrap_git2_error("walk descendant", e))?;
                let commit = self.commit(id)?;
                if !commit
                    .parent_ids()
                    .any(|parent| replacements.contains_key(&parent))
                {
                    continue;
                }
                let object = odb
                    .read(commit.id())
                    .map_err(|e| wrap_git2_error("read commit data", e))?;
                let bytes = replace_parents(object.data(), &replacements)?;
                let replacement = odb
                    .write(ObjectType::Commit, &bytes)
                    .map_err(|e| wrap_git2_error("write descendant", e))?;
                let replacement = finalize(replacement)?;
                replacements.insert(id, replacement);
                rewritten.push((id, replacement));
            }
        }
        let new_tip = replacements[&self.tip];
        // A merged side branch may fork halfway through a squash range.
        // Removing its fork point would change what the side commits do.
        if oldest != old {
            let check = super::process::spawn_git_command(
                &super::helpers::command_dir(self.repo)?,
                &[
                    "merge-base",
                    "--is-ancestor",
                    &oldest.to_string(),
                    &new_tip.to_string(),
                ],
                "check squash merge ancestry",
            )?;
            match check.status.code() {
                Some(1) => {},
                Some(0) => return Err(GitError::Other("cannot squash across the fork point of a merged branch; select a range on one side of the fork".into())),
                _ => return Err(GitError::Other(super::helpers::process_output_detail(&check))),
            }
        }
        let mut tx = self
            .repo
            .transaction()
            .map_err(|e| wrap_git2_error("start branch update", e))?;
        tx.lock_ref("HEAD")
            .and_then(|_| tx.lock_ref(&self.branch))
            .map_err(|e| wrap_git2_error("lock branch", e))?;
        let head = self
            .repo
            .head()
            .map_err(|e| wrap_git2_error("verify branch", e))?;
        if head.name() != Some(&self.branch)
            || head.target() != Some(self.tip)
            || self.replacements != super::helpers::HistoryReplacements::load(self.repo)?
            || super::sequencer::operation_in_progress(self.repo)
        {
            return Err(GitError::Other(
                "repository changed during history rewrite".into(),
            ));
        }
        let command = if operation == "reword" && old == self.tip {
            RewriteCommand::Amend
        } else {
            RewriteCommand::Rebase
        };
        let mappings = rewritten
            .iter()
            .filter(|(old, new)| old != new)
            .map(|(old, new)| format!("{old} {new}\n"))
            .collect::<String>();
        if !mappings.is_empty() {
            let mut notes = std::process::Command::new("git");
            notes
                .current_dir(super::helpers::command_dir(self.repo)?)
                .args(["notes", "copy"])
                .arg(format!("--for-rewrite={}", command.as_str()));
            let output = super::process::spawn_program(
                notes,
                mappings.as_bytes(),
                "copy notes to rewritten commits",
            )?;
            if !output.status.success() {
                return Err(GitError::Other(format!(
                    "copy notes to rewritten commits: {}",
                    super::helpers::process_output_detail(&output)
                )));
            }
        }
        tx.set_target(&self.branch, new_tip, None, operation)
            .and_then(|_| tx.commit())
            .map_err(|e| wrap_git2_error("update branch", e))?;
        hooks::run(self.repo, PostHook::Rewrite { command, rewritten });
        Ok(())
    }
}

/// Delegate signing to Git so the configured GPG, X.509 or SSH signer is
/// used. All objects are prepared before the branch is updated.
fn sign_commit(repo: &Repository, id: Oid) -> Result<Oid, GitError> {
    let commit = repo
        .find_commit(id)
        .map_err(|e| wrap_git2_error("read commit to sign", e))?;
    let header = commit.raw_header_bytes();
    if header
        .split(|b| *b == b'\n')
        .filter(|line| !line.is_empty())
        .any(|line| {
            ![
                b"tree ".as_slice(),
                b"parent ",
                b"author ",
                b"committer ",
                b"encoding ",
            ]
            .iter()
            .any(|key| line.starts_with(key))
        })
    {
        return Err(GitError::Other(
            "cannot re-sign a commit with additional headers without losing its metadata".into(),
        ));
    }
    let mut git = std::process::Command::new("git");
    git.current_dir(super::helpers::command_dir(repo)?)
        .arg("-c")
        .arg(format!(
            "i18n.commitEncoding={}",
            commit.message_encoding().unwrap_or("UTF-8")
        ))
        .args(["commit-tree", "-S", &commit.tree_id().to_string()]);
    for parent in commit.parent_ids() {
        git.arg("-p").arg(parent.to_string());
    }
    for (role, person) in [
        ("AUTHOR", commit.author()),
        ("COMMITTER", commit.committer()),
    ] {
        let when = person.when();
        let minutes = when.offset_minutes().unsigned_abs();
        let date = format!(
            "@{} {}{:02}{:02}",
            when.seconds(),
            when.sign(),
            minutes / 60,
            minutes % 60
        );
        #[cfg(unix)]
        let identity = |bytes: &[u8]| -> std::ffi::OsString {
            std::os::unix::ffi::OsStringExt::from_vec(bytes.to_vec())
        };
        #[cfg(not(unix))]
        let identity =
            |bytes: &[u8]| std::ffi::OsString::from(String::from_utf8_lossy(bytes).as_ref());
        git.env(format!("GIT_{role}_NAME"), identity(person.name_bytes()))
            .env(format!("GIT_{role}_EMAIL"), identity(person.email_bytes()))
            .env(format!("GIT_{role}_DATE"), date);
    }
    let output =
        super::process::spawn_program(git, commit.message_bytes(), "sign rewritten commit")?;
    if !output.status.success() {
        return Err(GitError::Other(format!(
            "sign rewritten commit: {}",
            super::helpers::process_output_detail(&output)
        )));
    }
    Oid::from_str(String::from_utf8_lossy(&output.stdout).trim())
        .map_err(|e| wrap_git2_error("read signed commit id", e))
}

// Operate on the header only. Messages and identities may use a legacy encoding.
// Commit signatures cover the original parents and cannot be carried forward.
fn replace_parents(data: &[u8], replacements: &HashMap<Oid, Oid>) -> Result<Vec<u8>, GitError> {
    let end = data
        .windows(2)
        .position(|w| w == b"\n\n")
        .ok_or_else(|| GitError::Other("commit has no header terminator".into()))?;
    let mut result = Vec::with_capacity(data.len());
    let mut skip = false;
    for line in data[..end].split(|b| *b == b'\n') {
        if !line.starts_with(b" ") {
            skip = line.starts_with(b"gpgsig ") || line.starts_with(b"gpgsig-sha256 ");
            if let Some(tag_target) = line.strip_prefix(b"mergetag object ") {
                // A merge tag is only valid for a parent still named by the tag.
                skip = Oid::from_str(std::str::from_utf8(tag_target).unwrap_or_default())
                    .is_ok_and(|id| replacements.contains_key(&id));
            }
        }
        if skip {
            continue;
        }
        if let Some(parent) = line.strip_prefix(b"parent ") {
            let id = Oid::from_str(std::str::from_utf8(parent).unwrap_or_default())
                .map_err(|e| wrap_git2_error("read parent id", e))?;
            if let Some(new_parent) = replacements.get(&id) {
                result.extend_from_slice(format!("parent {new_parent}\n").as_bytes());
                continue;
            }
        }
        result.extend_from_slice(line);
        result.push(b'\n');
    }
    result.extend_from_slice(&data[end + 1..]);
    Ok(result)
}

#[cfg(test)]
mod tests {
    use crate::services::git::GitService;
    use crate::services::test_support::{
        checkout_branch_for_setup, commit_all, configure_test_signature, create_branch,
        init_test_repo, write_file,
    };

    #[test]
    fn reword_preserves_multiline_extra_headers_and_removes_the_old_commit_signature() {
        let (temp, repo) = init_test_repo("rewrite_metadata");
        configure_test_signature(&repo);
        let head = repo.head().unwrap().target().unwrap();
        let odb = repo.odb().unwrap();
        let object = odb.read(head).unwrap();
        let mut bytes = object.data().to_vec();
        let boundary = bytes.windows(2).position(|w| w == b"\n\n").unwrap() + 1;
        bytes.splice(
            boundary..boundary,
            b"review-metadata stored\n second line\ngpgsig stale signature\n old continuation\n"
                .iter()
                .copied(),
        );
        let signed = odb.write(git2::ObjectType::Commit, &bytes).unwrap();
        repo.head()
            .unwrap()
            .set_target(signed, "test original")
            .unwrap();
        let mut service = GitService::open(temp.path_str()).unwrap();
        service
            .reword_commit(&signed.to_string(), "new message")
            .unwrap();
        let new = repo.head().unwrap().peel_to_commit().unwrap();
        let header = new.raw_header().unwrap();
        assert!(header.contains("review-metadata stored\n second line"));
        assert!(!header.contains("gpgsig"));
        assert_eq!(new.message(), Some("new message"));
    }

    #[test]
    fn history_rewrites_copy_configured_notes_for_the_replaced_commits() {
        let (temp, repo) = init_test_repo("configured_rewrite_notes");
        configure_test_signature(&repo);
        let mut service = GitService::open(temp.path_str()).unwrap();
        let note_ref = "refs/notes/validation";
        repo.config()
            .unwrap()
            .set_str("notes.rewriteRef", note_ref)
            .unwrap();
        let mut commits = vec![repo.head().unwrap().target().unwrap()];
        for name in ["second", "third"] {
            write_file(&temp.path, name, name);
            commits.push(commit_all(&repo, name));
        }
        let sig = repo.signature().unwrap();
        for (i, id) in commits.iter().enumerate() {
            repo.note(&sig, &sig, Some(note_ref), *id, &format!("note {i}"), false)
                .unwrap();
        }
        service
            .reword_commit(&commits[1].to_string(), "updated")
            .unwrap();
        let tip = repo.head().unwrap().peel_to_commit().unwrap();
        let new_parent = tip.parent_id(0).unwrap();
        assert_eq!(
            repo.find_note(Some(note_ref), tip.id()).unwrap().message(),
            Some("note 2")
        );
        assert_eq!(
            repo.find_note(Some(note_ref), new_parent)
                .unwrap()
                .message(),
            Some("note 1")
        );
        service
            .squash_commits(vec![tip.id().to_string(), new_parent.to_string()])
            .unwrap();
        let combined = repo
            .find_note(Some(note_ref), repo.head().unwrap().target().unwrap())
            .unwrap();
        assert!(combined.message().unwrap().contains("note 1"));
        assert!(combined.message().unwrap().contains("note 2"));
    }

    #[test]
    fn signing_failure_keeps_the_entire_branch_at_its_original_tip() {
        let (temp, repo) = init_test_repo("rewrite_sign_failure");
        configure_test_signature(&repo);
        let root = repo.head().unwrap().target().unwrap();
        write_file(&temp.path, "later", "later change");
        let later = commit_all(&repo, "later");
        let mut config = repo.config().unwrap();
        config.set_bool("commit.gpgSign", true).unwrap();
        config.set_str("gpg.format", "ssh").unwrap();
        config
            .set_str(
                "user.signingKey",
                temp.path.join("missing-key").to_str().unwrap(),
            )
            .unwrap();
        let mut service = GitService::open(temp.path_str()).unwrap();
        let error = service
            .reword_commit(&root.to_string(), "updated")
            .unwrap_err();
        assert!(error.to_string().contains("sign rewritten commit"));
        assert_eq!(repo.head().unwrap().target(), Some(later));
    }

    #[test]
    fn reword_preserves_merge_tree_both_parents_and_staged_changes() {
        let (temp, repo) = init_test_repo("rewrite_merge");
        configure_test_signature(&repo);
        let branch = repo.head().unwrap().shorthand().unwrap().to_owned();
        let base = repo.head().unwrap().peel_to_commit().unwrap();
        create_branch(&repo, "topic");
        write_file(&temp.path, "main", "main work");
        let main = commit_all(&repo, "main");
        checkout_branch_for_setup(&repo, "topic");
        write_file(&temp.path, "topic", "topic work");
        let topic = commit_all(&repo, "topic");
        checkout_branch_for_setup(&repo, &branch);
        write_file(&temp.path, "topic", "topic work");
        write_file(&temp.path, "integrated", "merge resolution");
        let mut index = repo.index().unwrap();
        index.add_all(["*"], Default::default(), None).unwrap();
        index.write().unwrap();
        let tree = repo.find_tree(index.write_tree().unwrap()).unwrap();
        let sig = repo.signature().unwrap();
        repo.commit(
            Some("HEAD"),
            &sig,
            &sig,
            "merge",
            &tree,
            &[
                &repo.find_commit(main).unwrap(),
                &repo.find_commit(topic).unwrap(),
            ],
        )
        .unwrap();
        let mut service = GitService::open(temp.path_str()).unwrap();
        write_file(&temp.path, "main", "staged text");
        service.stage_file("main").unwrap();
        write_file(&temp.path, "main", "unstaged text");

        service
            .reword_commit(&base.id().to_string(), "updated")
            .unwrap();
        let head = repo.head().unwrap();
        assert_eq!(head.shorthand(), Some(branch.as_str()));
        let tip = head.peel_to_commit().unwrap();
        assert_eq!(tip.tree_id(), tree.id());
        assert_eq!(tip.parent_count(), 2);
        let updated = tip.parent(0).unwrap().parent(0).unwrap();
        assert_eq!(updated.message(), Some("updated"));
        assert_eq!(tip.parent(1).unwrap().parent_id(0).unwrap(), updated.id());
        assert_eq!(
            repo.find_branch("topic", git2::BranchType::Local)
                .unwrap()
                .get()
                .target(),
            Some(topic)
        );
        assert_eq!(
            std::fs::read(temp.path.join("main")).unwrap(),
            b"unstaged text"
        );
        let mut disk_index = repo.index().unwrap();
        disk_index.read(true).unwrap();
        let staged = disk_index
            .get_path(std::path::Path::new("main"), 0)
            .unwrap();
        assert_eq!(repo.find_blob(staged.id).unwrap().content(), b"staged text");
    }

    #[test]
    fn squash_preserves_descendants_and_rejects_another_branch() {
        let (temp, repo) = init_test_repo("squash_range");
        configure_test_signature(&repo);
        let branch = repo.head().unwrap().shorthand().unwrap().to_owned();
        create_branch(&repo, "topic");
        checkout_branch_for_setup(&repo, "topic");
        write_file(&temp.path, "a", "first");
        let first = commit_all(&repo, "first");
        write_file(&temp.path, "b", "second");
        let second = commit_all(&repo, "second");
        write_file(&temp.path, "c", "later");
        let later = commit_all(&repo, "later");
        let mut service = GitService::open(temp.path_str()).unwrap();
        let range = vec![second.to_string(), first.to_string()];
        checkout_branch_for_setup(&repo, &branch);
        let before = repo.head().unwrap().target();
        assert!(service.squash_commits(range.clone()).is_err());
        assert_eq!(repo.head().unwrap().target(), before);
        checkout_branch_for_setup(&repo, "topic");
        service.squash_commits(range).unwrap();
        let tip = repo.head().unwrap().peel_to_commit().unwrap();
        assert_eq!(tip.tree_id(), repo.find_commit(later).unwrap().tree_id());
        assert_eq!(tip.message(), Some("later"));
        assert_eq!(
            tip.parent(0).unwrap().parent_id(0).unwrap(),
            before.unwrap()
        );
        assert_eq!(std::fs::read(temp.path.join("c")).unwrap(), b"later");
    }
    #[test]
    fn squash_preserves_the_fork_point_of_a_merged_topic() {
        let (temp, repo) = init_test_repo("audit_squash_reach");
        configure_test_signature(&repo);
        let main = repo.head().unwrap().shorthand().unwrap().to_owned();
        write_file(&temp.path, "a", "a");
        let a = commit_all(&repo, "A to squash");
        create_branch(&repo, "side");
        write_file(&temp.path, "b", "b");
        let b = commit_all(&repo, "B to squash");
        checkout_branch_for_setup(&repo, "side");
        write_file(&temp.path, "side", "side");
        commit_all(&repo, "side off A");
        checkout_branch_for_setup(&repo, &main);
        let merge = std::process::Command::new("git")
            .current_dir(&temp.path)
            .args(["merge", "--no-ff", "--no-edit", "side"])
            .output()
            .unwrap();
        assert!(
            merge.status.success(),
            "{}",
            String::from_utf8_lossy(&merge.stderr)
        );
        let mut service = GitService::open(temp.path_str()).unwrap();
        let before = repo.head().unwrap().target();
        let err = service
            .squash_commits(vec![b.to_string(), a.to_string()])
            .unwrap_err();
        assert!(err.to_string().contains("fork point"));
        assert_eq!(repo.head().unwrap().target(), before);
    }
}
