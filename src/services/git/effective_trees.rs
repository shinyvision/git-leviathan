//! libgit2 doesn't apply Git replacement refs. Present resolved trees to its
//! diff engine without writing temporary tree objects into the user's database.
use super::helpers::{wrap_git2_error, HistoryReplacements};
use crate::services::GitError;
use git2::{Commit, ErrorCode, ObjectType, Oid, Repository, Tree};
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};

pub(super) struct EffectiveTrees<'a> {
    original: &'a Repository,
    scratch: Option<Repository>,
    pub replacements: HistoryReplacements,
    trees: RefCell<HashMap<Oid, Oid>>,
}

impl<'a> EffectiveTrees<'a> {
    pub fn new(repo: &'a Repository) -> Result<Self, GitError> {
        let replacements = HistoryReplacements::load(repo)?;
        let scratch = if replacements.replaces_file_content(repo)? {
            let view = Repository::open(repo.workdir().unwrap_or(repo.path()))
                .map_err(|e| wrap_git2_error("open history objects", e))?;
            view.odb()
                .and_then(|odb| odb.add_new_mempack_backend(1000).map(|_| ()))
                .map_err(|e| wrap_git2_error("prepare temporary tree objects", e))?;
            Some(view)
        } else {
            None
        };
        Ok(Self {
            original: repo,
            scratch,
            replacements,
            trees: RefCell::new(HashMap::new()),
        })
    }

    pub fn repo(&self) -> &Repository {
        self.scratch.as_ref().unwrap_or(self.original)
    }

    pub fn has_content_replacements(&self) -> bool {
        self.scratch.is_some()
    }

    pub fn index_entry(&self, path: &str) -> Option<(Oid, u32)> {
        let (id, mode) = super::helpers::index_entry(self.original, path)?;
        Some((self.replacements.resolve(id).ok()?, mode))
    }

    /// Keep the logical tree ID for native restore/reset: the index must
    /// retain the original blob IDs, even if Git replaces their contents.
    pub fn head_tree_id(&self) -> Result<Option<Oid>, GitError> {
        let head = match self.original.head() {
            Ok(head) => head,
            Err(e) if matches!(e.code(), ErrorCode::UnbornBranch | ErrorCode::NotFound) => {
                return Ok(None)
            }
            Err(e) => return Err(wrap_git2_error("read HEAD", e)),
        };
        let id = head
            .peel_to_commit()
            .map_err(|e| wrap_git2_error("resolve HEAD", e))?
            .id();
        Ok(Some(self.replacements.commit(self.original, id)?.tree_id()))
    }

    pub fn head(&self) -> Result<Option<Tree<'_>>, GitError> {
        self.head_tree_id()?.map(|id| self.tree(id)).transpose()
    }

    pub fn parent_tree(&self, commit: &Commit, index: usize) -> Result<Option<Tree<'_>>, GitError> {
        if index >= commit.parent_count() {
            return Ok(None);
        }
        let id = commit
            .parent_id(index)
            .map_err(|e| wrap_git2_error("read parent id", e))?;
        let parent = self.replacements.commit(self.repo(), id)?;
        self.tree(parent.tree_id()).map(Some)
    }

    pub fn tree(&self, id: Oid) -> Result<Tree<'_>, GitError> {
        let repo = self.repo();
        let find = |id| {
            repo.find_tree(id)
                .map_err(|e| wrap_git2_error("read history tree", e))
        };
        if self.scratch.is_none() {
            return find(id);
        }
        let mut cache = self.trees.borrow_mut();
        let mut active = HashSet::new();
        let mut pending = vec![(id, false)];
        while let Some((logical, visited_children)) = pending.pop() {
            if cache.contains_key(&logical) {
                continue;
            }
            let tree = find(self.replacements.resolve(logical)?)?;
            if !visited_children {
                if !active.insert(logical) {
                    return Err(GitError::Other("cyclic replacement tree".into()));
                }
                pending.push((logical, true));
                pending.extend(
                    tree.iter()
                        .filter(|entry| entry.kind() == Some(ObjectType::Tree))
                        .map(|entry| (entry.id(), false)),
                );
                continue;
            }
            let mut builder = None;
            for entry in tree.iter() {
                let effective = match entry.kind() {
                    Some(ObjectType::Tree) => cache[&entry.id()],
                    Some(ObjectType::Blob) => self.replacements.resolve(entry.id())?,
                    _ => continue, // A gitlink identifies a commit in a different repository.
                };
                if entry.id() != effective {
                    if builder.is_none() {
                        builder = Some(
                            repo.treebuilder(Some(&tree))
                                .map_err(|e| wrap_git2_error("prepare replacement tree", e))?,
                        );
                    }
                    builder
                        .as_mut()
                        .unwrap()
                        .insert(entry.name_bytes(), effective, entry.filemode())
                        .map_err(|e| wrap_git2_error("resolve tree entry", e))?;
                }
            }
            let effective = match builder {
                Some(builder) => builder
                    .write()
                    .map_err(|e| wrap_git2_error("write in-memory tree", e))?,
                None => tree.id(),
            };
            cache.insert(logical, effective);
            active.remove(&logical);
        }
        find(cache[&id])
    }
}
