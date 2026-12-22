use std::path::{Path, PathBuf};
use anyhow::{bail, Result};
use clap::ValueEnum;
use crate::config::Config;

pub mod git;
pub mod jj;

#[derive(Debug, Clone, PartialEq)]
pub enum FileKind {
    Modified,
    Added,
    Deleted,
    Renamed(String),
    Untracked,
    Conflicted,
}

impl std::fmt::Display for FileKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            FileKind::Modified => write!(f, "modified"),
            FileKind::Added => write!(f, "added"),
            FileKind::Deleted => write!(f, "deleted"),
            FileKind::Renamed(to) => write!(f, "renamed → {to}"),
            FileKind::Untracked => write!(f, "untracked"),
            FileKind::Conflicted => write!(f, "conflicted"),
        }
    }
}

#[derive(Debug, Clone)]
pub struct FileEntry {
    pub path: String,
    pub kind: FileKind,
}

#[derive(Debug, Clone, Default)]
pub struct RepoStatus {
    pub head: Option<String>,
    pub head_short_hash: Option<String>,
    pub head_summary: Option<String>,
    pub upstream: Option<String>,
    pub staged: Vec<FileEntry>,
    pub unstaged: Vec<FileEntry>,
    pub untracked: Vec<FileEntry>,
    /// Capped for display; see `unpushed_total` for the real count.
    pub unpushed: Vec<CommitInfo>,
    /// Real count, even when `unpushed` is truncated.
    pub unpushed_total: usize,
}

#[derive(Debug, Clone)]
pub struct CommitInfo {
    pub short_hash: String,
    pub summary: String,
    pub author: String,
}

#[derive(Debug, Clone)]
pub struct StashInfo {
    pub index: usize,
    pub summary: String,
}

#[derive(Debug, Clone)]
pub struct BranchInfo {
    pub name: String,
    pub is_current: bool,
}

fn unsupported<T>(backend: &str, operation: &str) -> Result<T> {
    bail!("{operation} is not supported by the {backend} backend yet")
}

/// Operations with a default body are optional: a backend that doesn't implement
/// one reports it as unsupported.
pub trait Backend {
    fn repo_root(&self) -> &Path;
    fn kind_name(&self) -> &'static str;
    /// A fresh handle on the same repository that can move to a worker thread
    /// (e.g. for a slow push/pull) while this one keeps serving the UI.
    fn reopen(&self) -> Result<Box<dyn Backend + Send>>;
    fn status(&self) -> Result<RepoStatus>;
    fn diff_file(&self, path: &str, staged: bool) -> Result<String>;
    fn stage_file(&self, _path: &str) -> Result<()> {
        unsupported(self.kind_name(), "staging")
    }
    /// Override to avoid rewriting the whole index once per path.
    fn stage_files(&self, paths: &[String]) -> Result<()> {
        for path in paths {
            self.stage_file(path)?;
        }
        Ok(())
    }
    fn unstage_file(&self, _path: &str) -> Result<()> {
        unsupported(self.kind_name(), "staging")
    }
    fn discard_file(&self, _path: &str) -> Result<()> {
        unsupported(self.kind_name(), "discard")
    }
    fn stage_all(&self) -> Result<()> {
        unsupported(self.kind_name(), "staging")
    }
    fn unstage_all(&self) -> Result<()> {
        unsupported(self.kind_name(), "staging")
    }
    fn commit(&self, _message: &str) -> Result<()> {
        unsupported(self.kind_name(), "commit")
    }
    fn amend(&self, _message: &str) -> Result<()> {
        unsupported(self.kind_name(), "amend")
    }
    fn head_commit_message(&self) -> Result<String> {
        unsupported(self.kind_name(), "amend")
    }
    /// Full message of `hash`, including the body.
    fn commit_message(&self, _hash: &str) -> Result<String> {
        unsupported(self.kind_name(), "reword")
    }
    /// Replace the message of `hash` and replay later commits onto it.
    fn reword_commit(&self, _hash: &str, _message: &str) -> Result<()> {
        unsupported(self.kind_name(), "reword")
    }
    fn log(&self, limit: usize) -> Result<Vec<CommitInfo>>;
    fn push(&self) -> Result<()>;
    fn push_force_lease(&self) -> Result<()> {
        unsupported(self.kind_name(), "force-push")
    }
    fn pull(&self) -> Result<()>;
    fn show_commit(&self, hash: &str) -> Result<String>;
    fn apply_patch(&self, _patch: &str, _reverse: bool) -> Result<()> {
        unsupported(self.kind_name(), "hunk staging")
    }
    fn discard_patch(&self, _patch: &str) -> Result<()> {
        unsupported(self.kind_name(), "discard")
    }
    fn discard_staged_patch(&self, _patch: &str) -> Result<()> {
        unsupported(self.kind_name(), "discard")
    }
    fn discard_all_unstaged(&self) -> Result<()> {
        unsupported(self.kind_name(), "discard")
    }
    fn discard_staged_file(&self, _path: &str) -> Result<()> {
        unsupported(self.kind_name(), "discard")
    }
    fn discard_all_staged(&self) -> Result<()> {
        unsupported(self.kind_name(), "discard")
    }
    fn fixup_commit(&self, _hash: &str) -> Result<()> {
        unsupported(self.kind_name(), "fixup")
    }
    fn squash_commit(&self, _hash: &str) -> Result<()> {
        unsupported(self.kind_name(), "squash")
    }
    /// Remove `hash` from history and replay the commits after it.
    fn drop_commit(&self, _hash: &str) -> Result<()> {
        unsupported(self.kind_name(), "removing commits")
    }
    fn stash(&self) -> Result<()> {
        unsupported(self.kind_name(), "stash")
    }
    fn stash_pop(&self, _index: usize) -> Result<()> {
        unsupported(self.kind_name(), "stash")
    }
    fn stash_apply(&self, _index: usize) -> Result<()> {
        unsupported(self.kind_name(), "stash")
    }
    fn stash_drop(&self, _index: usize) -> Result<()> {
        unsupported(self.kind_name(), "stash")
    }
    fn stash_list(&self) -> Result<Vec<StashInfo>> {
        unsupported(self.kind_name(), "stash")
    }
    fn list_branches(&self) -> Result<Vec<BranchInfo>> {
        unsupported(self.kind_name(), "branch management")
    }
    fn checkout_branch(&self, _name: &str) -> Result<()> {
        unsupported(self.kind_name(), "branch management")
    }
    fn create_branch(&self, _name: &str) -> Result<()> {
        unsupported(self.kind_name(), "branch management")
    }
    fn delete_branch(&self, _name: &str) -> Result<()> {
        unsupported(self.kind_name(), "branch management")
    }
    fn rename_branch(&self, _old: &str, _new: &str) -> Result<()> {
        unsupported(self.kind_name(), "branch management")
    }
}

#[derive(Debug, Clone, PartialEq, ValueEnum)]
pub enum BackendKind {
    Git,
    Jj,
}

/// The nearest ancestor of `start` (inclusive) holding a `.jj` directory.
pub fn find_jj_root(start: &Path) -> Option<PathBuf> {
    // Resolved first: a relative path like `.` has no ancestors to search.
    let start = start.canonicalize().ok()?;
    start.ancestors().find(|dir| dir.join(".jj").is_dir()).map(Path::to_path_buf)
}

pub fn detect_backend(
    path: &str,
    forced: Option<BackendKind>,
    config: &Config,
) -> Result<Box<dyn Backend>> {
    let path = Path::new(path);

    // CLI arg wins, then config, then auto-detect (prefer jj if a .jj dir exists)
    let kind = forced
        .or_else(|| BackendKind::from_str(config.backend.as_deref()?, true).ok())
        .unwrap_or_else(|| match find_jj_root(path) {
            Some(_) => BackendKind::Jj,
            None => BackendKind::Git,
        });

    Ok(match kind {
        BackendKind::Jj => Box::new(jj::JjBackend::new(path)?),
        BackendKind::Git => Box::new(git::GitBackend::new(path)?),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_the_jj_root_from_a_subdirectory() {
        let root = std::env::temp_dir().join(format!("rugit-jj-{}", std::process::id()));
        std::fs::create_dir_all(root.join(".jj")).unwrap();
        std::fs::create_dir_all(root.join("a/b")).unwrap();
        let found = find_jj_root(&root.join("a/b/.."));
        let expected = root.canonicalize().unwrap();
        std::fs::remove_dir_all(&root).unwrap();
        assert_eq!(found, Some(expected));
    }
}
