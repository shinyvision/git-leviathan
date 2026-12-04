use std::path::Path;

use sha2::{Digest, Sha256};

use super::{working_tree, GitService};
use crate::services::git_error::GitError;

#[derive(Debug, Clone)]
pub struct ConflictResolutionResult {
    pub file_path: String,
    pub ours_label: String,
    pub theirs_label: String,
    pub blocks: Vec<ConflictBlock>,
    pub has_trailing_newline: bool,
    pub source_hash: [u8; 32],
}

#[derive(Debug, Clone)]
pub enum ConflictBlock {
    Context(Vec<String>),
    Conflict(ConflictHunk),
}

#[derive(Debug, Clone)]
pub struct ConflictHunk {
    pub index: usize,
    pub ours_label: String,
    pub theirs_label: String,
    pub ours_lines: Vec<String>,
    pub theirs_lines: Vec<String>,
    pub original_lines: Vec<String>,
    pub ours_unterminated: bool,
    pub theirs_unterminated: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModifyDeleteConflict {
    pub file_path: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModifyDeleteConflictChoice {
    KeepModified,
    DeleteFile,
    KeepBase,
}

pub(super) fn load_conflict_resolution(
    service: &GitService,
    file_path: &str,
) -> Result<ConflictResolutionResult, GitError> {
    let workdir = service
        .repo
        .workdir()
        .ok_or_else(|| GitError::Other("repository has no working directory".to_string()))?;
    let full_path = workdir.join(super::paths::native(file_path));
    ensure_regular_file(&full_path)?;
    let bytes = std::fs::read(&full_path)
        .map_err(|e| GitError::Other(format!("read '{file_path}': {e}")))?;
    let (marker_size, encoding) = conflict_attributes(service, file_path)?;
    let source_hash = conflict_source_hash(&bytes, encoding.as_deref());
    let canonical = if encoding.is_some() {
        super::helpers::convert_file_content(
            &service.repo,
            file_path,
            &bytes,
            super::helpers::FilterDirection::ToIndex,
        )?
    } else {
        bytes
    };
    let content = std::str::from_utf8(&canonical)
        .map_err(|e| GitError::Other(format!("invalid text in '{file_path}': {e}")))?;
    if content.contains('\0') {
        return Err(GitError::Other(format!("'{file_path}' contains binary data. Resolve it in the worktree, then mark it resolved.")));
    }
    let mut result = parse_conflict_content(file_path, content, marker_size, source_hash)?;
    if let Some(ConflictBlock::Conflict(last)) = result.blocks.last_mut() {
        // Git inserts a newline before the marker even when the original
        // blob had none. At EOF only the index can distinguish those cases.
        if let Some(conflict) = index_conflict_for_path(service, file_path)? {
            let unterminated = |entry: Option<git2::Oid>| {
                entry
                    .and_then(|e| service.repo.find_blob(e).ok())
                    .is_some_and(|blob| {
                        !blob.content().is_empty() && !blob.content().ends_with(b"\n")
                    })
            };
            last.ours_unterminated = unterminated(conflict.our);
            last.theirs_unterminated = unterminated(conflict.their);
        }
    }
    Ok(result)
}

fn conflict_attributes(
    service: &GitService,
    path: &str,
) -> Result<(usize, Option<Vec<u8>>), GitError> {
    let attrs = super::helpers::git_files(
        &service.repo,
        &[
            "check-attr",
            "-z",
            "conflict-marker-size",
            "working-tree-encoding",
        ],
        &[path],
    )?;
    if !attrs.status.success() {
        return Err(GitError::Other(super::helpers::process_output_detail(
            &attrs,
        )));
    }
    let mut values = attrs.stdout.split(|b| *b == 0).skip(2).step_by(3);
    let marker_size = values
        .next()
        .and_then(|v| std::str::from_utf8(v).ok()?.parse::<usize>().ok())
        .filter(|n| *n > 0)
        .unwrap_or(7);
    let encoding = values
        .next()
        .filter(|v| !matches!(*v, b"unspecified" | b"unset"))
        .map(<[u8]>::to_vec);
    Ok((marker_size, encoding))
}

fn conflict_source_hash(bytes: &[u8], encoding: Option<&[u8]>) -> [u8; 32] {
    let mut hash = Sha256::new();
    if let Some(encoding) = encoding {
        hash.update(encoding);
        hash.update([0]);
    }
    hash.update(bytes);
    hash.finalize().into()
}

pub(super) fn load_modify_delete_conflict(
    service: &GitService,
    file_path: &str,
) -> Result<Option<ModifyDeleteConflict>, GitError> {
    let Some(conflict) = index_conflict_for_path(service, file_path)? else {
        return Ok(None);
    };
    if !is_modify_delete_conflict(&conflict) {
        return Ok(None);
    }
    Ok(Some(ModifyDeleteConflict {
        file_path: file_path.to_string(),
    }))
}

pub(super) fn resolve_modify_delete_conflict(
    service: &mut GitService,
    file_path: &str,
    choice: ModifyDeleteConflictChoice,
) -> Result<(), GitError> {
    let conflict = index_conflict_for_path(service, file_path)?
        .ok_or_else(|| GitError::Other(format!("'{file_path}' is not conflicted")))?;
    if !is_modify_delete_conflict(&conflict) {
        return Err(GitError::Other(format!(
            "'{file_path}' is not a modify/delete conflict"
        )));
    }

    let workdir = service
        .repo
        .workdir()
        .ok_or_else(|| GitError::Other("repository has no working tree".into()))?;
    working_tree::with_saved_paths(
        workdir,
        &[super::paths::native(file_path)],
        |_| false,
        || {
            let stage = match choice {
                ModifyDeleteConflictChoice::DeleteFile => None,
                ModifyDeleteConflictChoice::KeepBase => Some("--stage=1"),
                _ if conflict.our.is_some() => Some("--stage=2"),
                _ => Some("--stage=3"),
            };
            if let Some(stage) = stage {
                // Let Git restore the entry type, executable bit and checkout filters.
                working_tree::restore_index_file(service, file_path, stage)?;
            }
            working_tree::update_index_paths(service, &["add", "--all"], &[file_path.to_owned()])
        },
    )
}

pub(super) fn save_conflict_resolution(
    service: &mut GitService,
    file_path: &str,
    content: &str,
    source_hash: [u8; 32],
) -> Result<(), GitError> {
    let workdir = service
        .repo
        .workdir()
        .ok_or_else(|| GitError::Other("repository has no working directory".to_string()))?;
    let full_path = workdir.join(super::paths::native(file_path));
    if index_conflict_for_path(service, file_path)?.is_none() {
        return Err(GitError::Other(format!(
            "'{file_path}' is no longer conflicted"
        )));
    }
    ensure_regular_file(&full_path)?;
    let current = std::fs::read(&full_path)
        .map_err(|e| GitError::Other(format!("read '{file_path}': {e}")))?;
    let (_, encoding) = conflict_attributes(service, file_path)?;
    if conflict_source_hash(&current, encoding.as_deref()) != source_hash {
        return Err(GitError::Other(format!("'{file_path}' changed since the resolver opened. Reopen it to review the current contents.")));
    }

    let output = if encoding.is_some() {
        super::helpers::convert_file_content(
            &service.repo,
            file_path,
            content.as_bytes(),
            super::helpers::FilterDirection::ToWorktree,
        )?
    } else {
        content.as_bytes().to_owned()
    };
    let permissions = std::fs::symlink_metadata(&full_path)
        .map_err(|e| GitError::Other(format!("inspect '{file_path}': {e}")))?
        .permissions();
    working_tree::with_saved_paths(
        workdir,
        &[super::paths::native(file_path)],
        |_| false,
        || {
            std::fs::write(&full_path, output)
                .and_then(|_| std::fs::set_permissions(&full_path, permissions))
                .map_err(|e| GitError::Other(format!("write resolved file '{file_path}': {e}")))?;
            working_tree::mark_conflict_resolved(service, file_path)
        },
    )
}

struct IndexConflict {
    ancestor: Option<git2::Oid>,
    our: Option<git2::Oid>,
    their: Option<git2::Oid>,
}

fn index_conflict_for_path(
    service: &GitService,
    file_path: &str,
) -> Result<Option<IndexConflict>, GitError> {
    let [_, ancestor, our, their] =
        super::helpers::index_stages(&service.repo, file_path)?.map(|e| e.map(|(id, _)| id));
    Ok(
        (ancestor.is_some() || our.is_some() || their.is_some()).then_some(IndexConflict {
            ancestor,
            our,
            their,
        }),
    )
}

fn is_modify_delete_conflict(conflict: &IndexConflict) -> bool {
    conflict.ancestor.is_some()
        && ((conflict.our.is_some() && conflict.their.is_none())
            || (conflict.our.is_none() && conflict.their.is_some()))
}

fn ensure_regular_file(path: &Path) -> Result<(), GitError> {
    let metadata = path
        .symlink_metadata()
        .map_err(|e| GitError::Other(format!("inspect '{}': {e}", path.display())))?;
    if metadata.is_file() {
        Ok(())
    } else {
        Err(GitError::Other(format!(
            "'{}' cannot be resolved as text. Resolve it in the worktree, then mark it resolved.",
            path.display()
        )))
    }
}

fn parse_conflict_content(
    file_path: &str,
    content: &str,
    marker_size: usize,
    source_hash: [u8; 32],
) -> Result<ConflictResolutionResult, GitError> {
    // Keep CR bytes in the stored lines so choosing a hunk preserves mixed
    // line endings. Marker recognition and display can ignore the CR.
    let lines: Vec<_> = content.split_terminator('\n').map(str::to_owned).collect();
    let mut blocks = Vec::new();
    let mut hunk_index = 0;
    let mut ours_label = None;
    let mut theirs_label = None;
    let mut context_start = 0;
    let malformed = || {
        GitError::Other(format!("Incomplete conflict markers in '{file_path}'. Resolve the file in the worktree, then mark it resolved."))
    };
    let mut pos = 0;
    while pos < lines.len() {
        let Some(ours) = marker_label(&lines[pos], b'<', marker_size) else {
            pos += 1;
            continue;
        };
        if context_start < pos {
            blocks.push(ConflictBlock::Context(lines[context_start..pos].to_vec()));
        }
        let start = pos;
        pos += 1;
        while pos < lines.len()
            && marker_label(&lines[pos], b'|', marker_size).is_none()
            && !is_separator(&lines[pos], marker_size)
        {
            pos += 1;
        }
        let ours_lines = lines[start + 1..pos].to_vec();
        while pos < lines.len() && !is_separator(&lines[pos], marker_size) {
            pos += 1;
        }
        if pos == lines.len() {
            return Err(malformed());
        }
        let separator = pos;
        pos += 1;
        while pos < lines.len() && marker_label(&lines[pos], b'>', marker_size).is_none() {
            pos += 1;
        }
        let theirs = lines
            .get(pos)
            .and_then(|line| marker_label(line, b'>', marker_size))
            .ok_or_else(malformed)?;
        let ours = if ours.is_empty() { "A" } else { ours };
        let theirs = if theirs.is_empty() { "B" } else { theirs };
        ours_label.get_or_insert_with(|| ours.to_owned());
        theirs_label.get_or_insert_with(|| theirs.to_owned());
        blocks.push(ConflictBlock::Conflict(ConflictHunk {
            index: hunk_index,
            ours_label: ours.to_owned(),
            theirs_label: theirs.to_owned(),
            ours_lines,
            theirs_lines: lines[separator + 1..pos].to_vec(),
            original_lines: lines[start..=pos].to_vec(),
            ours_unterminated: false,
            theirs_unterminated: false,
        }));
        hunk_index += 1;
        pos += 1;
        context_start = pos;
    }
    if context_start < lines.len() {
        blocks.push(ConflictBlock::Context(lines[context_start..].to_vec()));
    }
    Ok(ConflictResolutionResult {
        file_path: file_path.to_owned(),
        ours_label: ours_label.unwrap_or_else(|| "A".into()),
        theirs_label: theirs_label.unwrap_or_else(|| "B".into()),
        blocks,
        has_trailing_newline: content.ends_with('\n'),
        source_hash,
    })
}

fn marker_label(line: &str, byte: u8, size: usize) -> Option<&str> {
    let line = line.strip_suffix('\r').unwrap_or(line);
    let prefix = line.as_bytes().get(..size)?;
    if !prefix.iter().all(|&b| b == byte) {
        return None;
    }
    let tail = &line[size..];
    if tail.is_empty() || tail.starts_with(char::is_whitespace) {
        Some(tail.trim())
    } else {
        None
    }
}

fn is_separator(line: &str, size: usize) -> bool {
    marker_label(line, b'=', size) == Some("")
}

#[cfg(test)]
mod tests {
    use super::{parse_conflict_content, ConflictBlock};

    #[test]
    fn resolving_utf16_conflict_preserves_worktree_encoding_and_stages_utf8() {
        use crate::services::git::{process::spawn_git_command, GitService};
        use crate::services::test_support::{configure_test_signature, init_test_repo, write_file};
        let (temp, repo) = init_test_repo("resolve_encoded_conflict");
        configure_test_signature(&repo);
        let local = repo.head().unwrap().shorthand().unwrap().to_owned();
        let path = temp.path.join("notes.txt");
        let encode = |s: &str| {
            s.encode_utf16()
                .flat_map(u16::to_le_bytes)
                .collect::<Vec<_>>()
        };
        let mut service = GitService::open(temp.path_str()).unwrap();
        write_file(
            &temp.path,
            ".gitattributes",
            "notes.txt text working-tree-encoding=UTF-16LE\n",
        );
        std::fs::write(&path, encode("base\n")).unwrap();
        service.stage_all_dirty_changes().unwrap();
        service.commit_dirty_changes("encoded file", "").unwrap();
        let run = |cmd: &[&str]| {
            assert!(spawn_git_command(temp.path_str(), cmd, "setup")
                .unwrap()
                .status
                .success())
        };
        run(&["switch", "-c", "incoming"]);
        std::fs::write(&path, encode("incoming\n")).unwrap();
        run(&["commit", "-qam", "incoming"]);
        run(&["switch", &local]);
        std::fs::write(&path, encode("local\n")).unwrap();
        run(&["commit", "-qam", "local"]);
        write_file(&temp.path, "stash-only", "separate draft");
        service.create_stash(Some("untracked draft")).unwrap();
        let stash = repo.refname_to_id("refs/stash").unwrap();
        assert!(
            !spawn_git_command(temp.path_str(), &["merge", "incoming"], "prepare conflict")
                .unwrap()
                .status
                .success()
        );
        let view = service.load_conflict_resolution("notes.txt").unwrap();
        assert!(view
            .blocks
            .iter()
            .any(|b| matches!(b, ConflictBlock::Conflict(_))));
        let original = std::fs::read(&path).unwrap();
        assert!(service.apply_stash(&stash.to_string()).is_err());
        assert_eq!(repo.refname_to_id("refs/stash").unwrap(), stash);
        assert!(!temp.path.join("stash-only").exists());
        let index_lock = repo.path().join("index.lock");
        std::fs::write(&index_lock, "").unwrap();
        assert!(service
            .save_conflict_resolution("notes.txt", "résolu\n", view.source_hash)
            .is_err());
        assert_eq!(std::fs::read(&path).unwrap(), original);
        assert_eq!(
            service
                .load_conflict_resolution("notes.txt")
                .unwrap()
                .source_hash,
            view.source_hash
        );
        std::fs::remove_file(index_lock).unwrap();
        service
            .save_conflict_resolution("notes.txt", "résolu\n", view.source_hash)
            .unwrap();
        assert_eq!(std::fs::read(path).unwrap(), encode("résolu\n"));
        let index = spawn_git_command(
            temp.path_str(),
            &["show", ":notes.txt"],
            "read staged resolution",
        )
        .unwrap();
        assert_eq!(index.stdout, "résolu\n".as_bytes());
    }

    #[test]
    fn parses_custom_width_diff3_markers_and_retains_mixed_line_endings() {
        let input = "header\n<<<< HEAD\r\n======= literal\r\n|||| base\r\nold\r\n====\r\nnew\r\n>>>> topic\r\ntail";
        let parsed = parse_conflict_content("file.txt", input, 4, [0; 32]).unwrap();
        assert!(!parsed.has_trailing_newline);
        let ConflictBlock::Conflict(hunk) = &parsed.blocks[1] else {
            panic!("expected conflict");
        };
        assert_eq!(hunk.ours_lines, ["======= literal\r"]);
        assert_eq!(hunk.theirs_lines, ["new\r"]);
        assert_eq!(hunk.ours_label, "HEAD");
        assert_eq!(hunk.theirs_label, "topic");
        assert!(parse_conflict_content("file.txt", "<<<<<<< HEAD\ncontent", 7, [0; 32]).is_err());
    }

    #[test]
    fn parse_conflict_content_splits_context_and_hunks() {
        let parsed = parse_conflict_content(
            "tracked.txt",
            "top\n<<<<<<< HEAD\nours\n=======\ntheirs\n>>>>>>> refs/heads/feature\nbottom\n",
            7,
            [0; 32],
        )
        .unwrap();

        assert_eq!(parsed.file_path, "tracked.txt");
        assert_eq!(parsed.ours_label, "HEAD");
        assert_eq!(parsed.theirs_label, "refs/heads/feature");
        assert!(parsed.has_trailing_newline);
        assert_eq!(parsed.blocks.len(), 3);

        let ConflictBlock::Conflict(hunk) = &parsed.blocks[1] else {
            panic!("middle block should be a conflict");
        };
        assert_eq!(hunk.index, 0);
        assert_eq!(hunk.ours_lines, vec!["ours"]);
        assert_eq!(hunk.theirs_lines, vec!["theirs"]);
        assert_eq!(hunk.original_lines.len(), 5);
    }
}
