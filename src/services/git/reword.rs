use super::helpers::wrap_git2_error;
use super::rewrite::BranchRewrite;
use super::GitService;
use crate::services::GitError;

pub(super) fn reword_commit(
    service: &mut GitService,
    hash: &str,
    message: &str,
) -> Result<(), GitError> {
    let oid = git2::Oid::from_str(hash).map_err(|e| wrap_git2_error("parse commit id", e))?;
    let repo = &service.repo;
    let rewrite = BranchRewrite::start(repo, oid)?;
    let commit = rewrite.commit(oid)?;
    // The replacement message is UTF-8. Git applies its encoding header to
    // identity fields too, so transcode identities originally stored with it.
    let encoding = commit
        .message_encoding()
        .and_then(|label| encoding_rs::Encoding::for_label(label.as_bytes()))
        .unwrap_or(encoding_rs::UTF_8);
    let utf8_identity = |sig: git2::Signature<'_>| {
        let decode = |bytes| {
            encoding
                .decode_without_bom_handling_and_without_replacement(bytes)
                .ok_or_else(|| {
                    GitError::Other("cannot losslessly decode the original commit identity".into())
                })
        };
        let name = decode(sig.name_bytes())?;
        let email = decode(sig.email_bytes())?;
        git2::Signature::new(&name, &email, &sig.when())
            .map_err(|e| wrap_git2_error("encode rewritten commit identity", e))
    };
    let author = utf8_identity(commit.author())?;
    let committer = match repo.signature() {
        Ok(sig) => sig,
        Err(_) => utf8_identity(commit.committer())?,
    };
    let replacement = commit
        .amend(
            None,
            Some(&author),
            Some(&committer),
            Some("UTF-8"),
            Some(message),
            None,
        )
        .map_err(|e| wrap_git2_error("rewrite commit message", e))?;
    // libgit2's amend rebuilds only the standard headers. Keep the original
    // extra headers (including signed merge tags) and their continuation lines.
    // A commit signature covers the old message and must be replaced or dropped.
    let mut extra = Vec::new();
    let mut keep = false;
    for line in commit
        .raw_header_bytes()
        .split(|b| *b == b'\n')
        .take_while(|line| !line.is_empty())
    {
        if !line.starts_with(b" ") {
            let name = line.split(|b| *b == b' ').next().unwrap_or_default();
            keep = !matches!(
                name,
                b"tree"
                    | b"parent"
                    | b"author"
                    | b"committer"
                    | b"encoding"
                    | b"gpgsig"
                    | b"gpgsig-sha256"
            );
        }
        if keep {
            extra.extend_from_slice(line);
            extra.push(b'\n');
        }
    }
    let replacement = if extra.is_empty() {
        replacement
    } else {
        let odb = repo
            .odb()
            .map_err(|e| wrap_git2_error("open rewritten commit", e))?;
        let amended = odb
            .read(replacement)
            .map_err(|e| wrap_git2_error("read rewritten commit", e))?;
        let bytes = amended.data();
        let boundary =
            bytes.windows(2).position(|w| w == b"\n\n").ok_or_else(|| {
                GitError::Other("rewritten commit has no header terminator".into())
            })? + 1;
        let combined = [&bytes[..boundary], &extra, &bytes[boundary..]].concat();
        odb.write(git2::ObjectType::Commit, &combined)
            .map_err(|e| wrap_git2_error("preserve commit headers", e))?
    };
    rewrite.finish(oid, replacement, vec![(oid, replacement)], "reword")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::test_support::{
        commit_all, configure_test_signature, init_test_repo, write_file,
    };

    #[test]
    fn reword_preserves_author_identity_when_converting_message_encoding() {
        let (temp, repo) = init_test_repo("reword_encoded_identity");
        let tree = repo.head().unwrap().peel_to_commit().unwrap().tree_id();
        let mut bytes = format!("tree {tree}\nauthor ").into_bytes();
        bytes.extend_from_slice(b"Fr\xe9d\xe9ric <a@example.invalid> 1700000000 +0230\ncommitter Audit <a@example.invalid> 1700000000 +0000\nencoding ISO-8859-1\n\nR\xe9paration\n");
        let oid = repo
            .odb()
            .unwrap()
            .write(git2::ObjectType::Commit, &bytes)
            .unwrap();
        repo.head()
            .unwrap()
            .set_target(oid, "encoded fixture")
            .unwrap();
        let mut service = GitService::open(temp.path_str()).unwrap();
        let row = service.load_repo(10).commits.remove(0);
        assert_eq!(row.author_name, "Frédéric");
        assert_eq!(row.message, "Réparation");
        service.reword_commit(&oid.to_string(), "更新").unwrap();
        let commit = repo.head().unwrap().peel_to_commit().unwrap();
        assert_eq!(commit.author().name(), Some("Frédéric"));
        assert_eq!(commit.author().when().offset_minutes(), 150);
        assert_eq!(commit.message(), Some("更新"));
    }

    #[test]
    fn rewriting_shallow_boundary_keeps_the_original_parent_link() {
        let (temp, repo) = init_test_repo("reword_shallow_boundary");
        let parent = repo.head().unwrap().target().unwrap();
        let tip = commit_all(&repo, "shallow tip");
        std::fs::write(repo.path().join("shallow"), format!("{tip}\n")).unwrap();
        let mut service = GitService::open(temp.path_str()).unwrap();
        let error = service.reword_commit(&tip.to_string(), "new").unwrap_err();
        assert!(error.to_string().contains("missing parents"));
        assert_eq!(repo.head().unwrap().target(), Some(tip));
        std::fs::remove_file(repo.path().join("shallow")).unwrap();
        let mut service = GitService::open(temp.path_str()).unwrap();
        service.reword_commit(&tip.to_string(), "new").unwrap();
        assert_eq!(
            repo.head()
                .unwrap()
                .peel_to_commit()
                .unwrap()
                .parent_id(0)
                .unwrap(),
            parent
        );
    }

    #[test]
    fn reword_and_file_previews_use_the_replacement_history() {
        let (temp, repo) = init_test_repo("reword_replaced_commit");
        configure_test_signature(&repo);
        let original = repo.head().unwrap().target().unwrap();
        write_file(&temp.path, "replacement.txt", "replacement version\n");
        let tree_source = commit_all(&repo, "temporary tree");
        let tree = repo.find_commit(tree_source).unwrap().tree().unwrap();
        let sig = repo.signature().unwrap();
        let replacement = repo
            .commit(None, &sig, &sig, "replacement subject", &tree, &[])
            .unwrap();
        repo.head()
            .unwrap()
            .set_target(original, "fixture")
            .unwrap();
        repo.reference(
            &format!("refs/replace/{original}"),
            replacement,
            false,
            "replace commit",
        )
        .unwrap();
        let mut service = GitService::open(temp.path_str()).unwrap();
        let row = service.load_repo(10).commits.remove(0);
        assert_eq!(row.hash, original.to_string());
        assert_eq!(row.message, "replacement subject");
        let preview = service
            .load_commit_file_diff(&row.hash, "replacement.txt")
            .unwrap();
        assert_eq!(
            preview.new_file_content.as_deref(),
            Some("replacement version\n")
        );
        let changes = super::super::diff::load_commit_diff(temp.path_str(), 0, &row.hash).unwrap();
        assert!(changes
            .files
            .iter()
            .any(|file| file.path == "replacement.txt"));
        write_file(&temp.path, "replacement.txt", "staged edit");
        service.stage_file("replacement.txt").unwrap();
        service.discard_files(&["replacement.txt".into()]).unwrap();
        assert_eq!(
            std::fs::read(temp.path.join("replacement.txt")).unwrap(),
            b"replacement version\n"
        );
        service.reword_commit(&row.hash, "changed subject").unwrap();
        assert_eq!(
            repo.head().unwrap().peel_to_commit().unwrap().tree_id(),
            tree.id()
        );
    }
}
