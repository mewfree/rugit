use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use anyhow::{bail, Context, Result};
use git2::{Commit, DiffFormat, DiffOptions, IndexAddOption, Oid, Repository, ResetType, Status, StatusOptions};

use super::{Backend, BranchInfo, CommitInfo, FileEntry, FileKind, RepoStatus, StashInfo};

pub struct GitBackend {
    repo: Repository,
    root: PathBuf,
}

/// Fails with git's stderr when the command exited non-zero.
fn check(out: Output) -> Result<Output> {
    if !out.status.success() {
        bail!("{}", String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(out)
}

fn short_id(oid: Oid) -> String {
    format!("{oid:.7}")
}

fn commit_info(commit: &Commit) -> CommitInfo {
    CommitInfo {
        short_hash: short_id(commit.id()),
        summary: commit.summary().ok().flatten().unwrap_or("").to_string(),
        author: commit.author().name().unwrap_or("").to_string(),
    }
}

impl GitBackend {
    pub fn new(path: &Path) -> Result<Self> {
        let repo = Repository::discover(path)
            .with_context(|| format!("Could not find git repository at {}", path.display()))?;
        let root = repo
            .workdir()
            .ok_or_else(|| anyhow::anyhow!("Bare repositories are not supported"))?
            .to_path_buf();
        Ok(Self { repo, root })
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut cmd = Command::new("git");
        cmd.args(args).current_dir(&self.root);
        cmd
    }

    fn run_git(&self, args: &[&str]) -> Result<Output> {
        check(self.command(args).output()?)
    }

    /// `run_git` for commands whose output isn't needed.
    fn git(&self, args: &[&str]) -> Result<()> {
        self.run_git(args).map(drop)
    }

    /// Like `run_git`, feeding `input` on stdin.
    fn pipe_git(&self, args: &[&str], input: &str) -> Result<()> {
        let mut child = self
            .command(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        // Dropped at the end of the statement, closing stdin so git can finish.
        child.stdin.take().context("git stdin unavailable")?.write_all(input.as_bytes())?;
        check(child.wait_with_output()?)?;
        Ok(())
    }

    fn head_commit(&self) -> Option<Commit<'_>> {
        self.repo.head().ok()?.peel_to_commit().ok()
    }

    fn find_commit(&self, rev: &str) -> Result<Commit<'_>> {
        self.repo
            .revparse_single(rev)
            .and_then(|obj| obj.peel_to_commit())
            .with_context(|| format!("could not resolve commit {rev}"))
    }

    /// Non-interactively run `git rebase -i --autosquash` so a just-created
    /// `fixup!`/`squash!` commit is folded into its target. Targets the parent
    /// of `hash` so the rebase range includes the target commit itself.
    fn autosquash_rebase(&self, hash: &str) -> Result<()> {
        // If the target is the root commit it has no parent, so rebase onto
        // `--root` instead of `<hash>^`.
        let has_parent = self
            .find_commit(hash)
            .map_or(true, |c| c.parent_count() > 0);
        let base = if has_parent {
            format!("{hash}^")
        } else {
            "--root".to_string()
        };
        let out = self
            .command(&["rebase", "-i", "--autosquash", "--autostash", &base])
            // `:` exits 0 without touching the file, so the autosquash-ordered
            // todo list and the squash commit message are accepted as-is.
            .env("GIT_SEQUENCE_EDITOR", ":")
            .env("GIT_EDITOR", ":")
            .output()?;
        if let Err(e) = check(out) {
            self.abort_rebase()?;
            bail!("autosquash rebase failed (conflict?); aborted. {e}");
        }
        Ok(())
    }

    /// Don't leave the repo mid-rebase (e.g. on a conflict).
    ///
    /// Older gits (seen with 2.43) don't re-apply the autostash when the
    /// `pre-rebase` hook refuses, and `--abort` then deletes the only reference
    /// to it. Hold on to it so uncommitted work isn't lost.
    fn abort_rebase(&self) -> Result<()> {
        let autostash_path = self.repo.path().join("rebase-merge/autostash");
        let autostash = std::fs::read_to_string(autostash_path).ok();
        if self.git(&["rebase", "--abort"]).is_ok() {
            return Ok(()); // git restored the autostash itself
        }
        if let Some(stash) = autostash.as_deref().map(str::trim) {
            if self.git(&["stash", "apply", stash]).is_err() {
                self.git(&["stash", "store", "-m", "autostash", stash])
                    .with_context(|| format!("could not restore your uncommitted changes; run `git stash apply {stash}`"))?;
                bail!("rebase failed; your uncommitted changes were saved in the stash list");
            }
        }
        Ok(())
    }

    /// `git commit --fixup=reword:` rejects `-m`, and `--autosquash` only
    /// matches a subject of `amend! <full hash>`. The editor script writes
    /// that subject plus the user's message; everything after the first line
    /// becomes the rewritten message.
    fn create_reword_commit(&self, full_hash: &str, message: &str) -> Result<()> {
        use std::sync::atomic::{AtomicU64, Ordering};
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("rugit-reword-{}-{n}", std::process::id()));
        std::fs::create_dir_all(&dir)?;
        let outcome = (|| -> Result<()> {
            let msg_path = dir.join("message");
            let editor_path = dir.join("editor.sh");
            std::fs::write(
                &msg_path,
                format!("amend! {full_hash}\n\n{}\n", message.trim_end()),
            )?;
            std::fs::write(
                &editor_path,
                "#!/bin/sh\ncat \"$RUGIT_REWORD_MSG\" > \"$1\"\n",
            )?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&editor_path, std::fs::Permissions::from_mode(0o755))?;
            }
            check(
                self.command(&["commit", &format!("--fixup=reword:{full_hash}")])
                    .env("GIT_EDITOR", &editor_path)
                    .env("RUGIT_REWORD_MSG", &msg_path)
                    .output()?,
            )?;
            Ok(())
        })();
        let _ = std::fs::remove_dir_all(&dir);
        outcome
    }

    fn ensure_index_clean(&self) -> Result<()> {
        let head_tree = self.repo.head().and_then(|h| h.peel_to_tree()).ok();
        let staged = self.repo.diff_tree_to_index(head_tree.as_ref(), None, None)?;
        if staged.deltas().len() > 0 {
            bail!("cannot reword while the index has staged changes");
        }
        Ok(())
    }

    /// Staged or unstaged changes to tracked files. Untracked files don't count.
    fn has_uncommitted_changes(&self) -> Result<bool> {
        let mut opts = StatusOptions::new();
        opts.include_untracked(false).include_ignored(false);
        Ok(!self.repo.statuses(Some(&mut opts))?.is_empty())
    }

    /// Cap on unpushed commits we parse. The walk still counts them all.
    const UNPUSHED_DISPLAY_LIMIT: usize = 100;

    fn upstream_info(&self) -> (Option<String>, Vec<CommitInfo>, usize) {
        let Some(upstream) = self
            .repo
            .head()
            .ok()
            .and_then(|head| git2::Branch::wrap(head).upstream().ok())
        else {
            return (None, vec![], 0);
        };
        let name = upstream.name().ok().flatten().map(String::from);
        let (commits, total) = upstream
            .get()
            .peel_to_commit()
            .ok()
            .and_then(|c| self.unpushed_since(c.id()).ok())
            .unwrap_or_default();
        (name, commits, total)
    }

    /// Commits reachable from HEAD but not from `upstream`: the first
    /// `UNPUSHED_DISPLAY_LIMIT` of them, plus the full count.
    fn unpushed_since(&self, upstream: Oid) -> Result<(Vec<CommitInfo>, usize)> {
        let mut walk = self.repo.revwalk()?;
        walk.push_head()?;
        walk.hide(upstream)?;

        let mut commits = Vec::new();
        let mut total = 0;
        for oid in walk.map_while(Result::ok) {
            total += 1;
            if commits.len() < Self::UNPUSHED_DISPLAY_LIMIT {
                let Ok(commit) = self.repo.find_commit(oid) else { break };
                commits.push(commit_info(&commit));
            }
        }
        Ok((commits, total))
    }

    fn head_info(&self) -> (Option<String>, Option<String>, Option<String>) {
        let Ok(head) = self.repo.head() else {
            return (None, None, None);
        };
        let branch = head.shorthand().ok().map(|s| {
            if head.is_branch() { s.to_string() } else { format!("({s})") } // detached
        });
        let commit = head.peel_to_commit().ok();
        let short_hash = commit.as_ref().map(|c| short_id(c.id()));
        let summary = commit.as_ref().and_then(|c| c.summary().ok().flatten().map(String::from));
        (branch, short_hash, summary)
    }
}

impl Backend for GitBackend {
    fn repo_root(&self) -> &Path {
        &self.root
    }

    fn kind_name(&self) -> &'static str {
        "git"
    }

    fn reopen(&self) -> Result<Box<dyn Backend + Send>> {
        Ok(Box::new(Self::new(&self.root)?))
    }

    fn status(&self) -> Result<RepoStatus> {
        let mut opts = StatusOptions::new();
        opts.include_untracked(true)
            .recurse_untracked_dirs(true)
            .renames_head_to_index(true)
            .renames_index_to_workdir(true);

        let statuses = self.repo.statuses(Some(&mut opts))?;

        let mut staged = Vec::new();
        let mut unstaged = Vec::new();
        let mut untracked = Vec::new();

        for entry in statuses.iter() {
            let path = entry.path().unwrap_or("");
            let s = entry.status();
            let file = |kind| FileEntry { path: path.to_string(), kind };
            let renamed = |delta: Option<git2::DiffDelta>| {
                FileKind::Renamed(
                    delta
                        .and_then(|d| d.new_file().path().map(|p| p.to_string_lossy().into_owned()))
                        .unwrap_or_default(),
                )
            };

            if s.contains(Status::INDEX_NEW) {
                staged.push(file(FileKind::Added));
            } else if s.contains(Status::INDEX_MODIFIED) {
                staged.push(file(FileKind::Modified));
            } else if s.contains(Status::INDEX_DELETED) {
                staged.push(file(FileKind::Deleted));
            } else if s.contains(Status::INDEX_RENAMED) {
                staged.push(file(renamed(entry.head_to_index())));
            }

            if s.contains(Status::WT_MODIFIED) {
                unstaged.push(file(FileKind::Modified));
            } else if s.contains(Status::WT_DELETED) {
                unstaged.push(file(FileKind::Deleted));
            } else if s.contains(Status::WT_RENAMED) {
                unstaged.push(file(renamed(entry.index_to_workdir())));
            } else if s.contains(Status::WT_NEW) {
                untracked.push(file(FileKind::Untracked));
            }

            if s.contains(Status::CONFLICTED) {
                unstaged.push(file(FileKind::Conflicted));
            }
        }

        let (head, head_short_hash, head_summary) = self.head_info();
        let (upstream, unpushed, unpushed_total) = self.upstream_info();

        Ok(RepoStatus {
            head,
            head_short_hash,
            head_summary,
            upstream,
            staged,
            unstaged,
            untracked,
            unpushed,
            unpushed_total,
        })
    }

    fn diff_file(&self, path: &str, staged: bool) -> Result<String> {
        let mut diff_opts = DiffOptions::new();
        // `path` is a file name, not a glob: `[id].tsx` must not match `i.tsx`.
        diff_opts.pathspec(path).disable_pathspec_match(true);

        let diff = if staged {
            let head_tree = self.head_commit().and_then(|c| c.tree().ok());
            self.repo.diff_tree_to_index(head_tree.as_ref(), None, Some(&mut diff_opts))?
        } else {
            self.repo.diff_index_to_workdir(None, Some(&mut diff_opts))?
        };

        let mut output = String::new();
        diff.print(DiffFormat::Patch, |_delta, _hunk, line| {
            if let origin @ ('+' | '-' | ' ') = line.origin() {
                output.push(origin);
            }
            output.push_str(std::str::from_utf8(line.content()).unwrap_or(""));
            true
        })?;

        Ok(output)
    }

    fn stage_file(&self, path: &str) -> Result<()> {
        self.stage_files(&[path.to_string()])
    }

    /// One index read/write for all paths, vs one per path in a `stage_file` loop.
    fn stage_files(&self, paths: &[String]) -> Result<()> {
        let mut index = self.repo.index()?;
        for path in paths {
            // Not `exists`, which follows symlinks and misses dangling ones.
            if self.root.join(path).symlink_metadata().is_ok() {
                index.add_path(Path::new(path))?;
            } else {
                index.remove_path(Path::new(path))?;
            }
        }
        index.write()?;
        Ok(())
    }

    fn unstage_file(&self, path: &str) -> Result<()> {
        if let Some(head) = self.head_commit() {
            self.repo.reset_default(Some(head.as_object()), [path])?;
            return Ok(());
        }
        // No HEAD (initial repo): just remove from index
        let mut index = self.repo.index()?;
        index.remove_path(Path::new(path))?;
        index.write()?;
        Ok(())
    }

    fn discard_file(&self, path: &str) -> Result<()> {
        self.git(&["--literal-pathspecs", "restore", "--", path])
    }

    fn stage_all(&self) -> Result<()> {
        let mut index = self.repo.index()?;
        index.add_all(["*"], IndexAddOption::DEFAULT, None)?;
        index.write()?;
        Ok(())
    }

    fn unstage_all(&self) -> Result<()> {
        if let Some(head) = self.head_commit() {
            self.repo.reset(head.as_object(), ResetType::Mixed, None)?;
            return Ok(());
        }
        // No HEAD: clear the index
        let mut index = self.repo.index()?;
        index.clear()?;
        index.write()?;
        Ok(())
    }

    fn commit(&self, message: &str) -> Result<()> {
        self.git(&["commit", "-m", message])
    }

    fn amend(&self, message: &str) -> Result<()> {
        self.git(&["commit", "--amend", "-m", message])
    }

    fn head_commit_message(&self) -> Result<String> {
        Ok(self.repo.head()?.peel_to_commit()?.message().unwrap_or("").to_string())
    }

    fn commit_message(&self, hash: &str) -> Result<String> {
        Ok(self.find_commit(hash)?.message().unwrap_or("").to_string())
    }

    fn reword_commit(&self, hash: &str, message: &str) -> Result<()> {
        if message.trim().is_empty() {
            bail!("empty commit message");
        }
        // --autostash applies with `stash apply`, which does not restore the
        // index, so a staged change would come back unstaged.
        self.ensure_index_clean()?;
        let full = self.find_commit(hash)?.id().to_string();
        let head_before = self
            .head_commit()
            .context("reword needs an existing HEAD commit")?
            .id()
            .to_string();

        self.create_reword_commit(&full, message)?;
        if let Err(e) = self.autosquash_rebase(&full) {
            if let Err(reset_err) = self.run_git(&["reset", "--soft", &head_before]) {
                bail!("{e} (also failed to drop the amend! commit: {reset_err})");
            }
            return Err(e);
        }
        Ok(())
    }

    fn push(&self) -> Result<()> {
        let Err(e) = self.run_git(&["push"]) else { return Ok(()) };
        let msg = e.to_string();
        if !(msg.contains("no upstream branch") || msg.contains("has no upstream")) {
            return Err(e);
        }
        // No upstream configured — push with --set-upstream to origin
        let branch = self
            .repo
            .head()
            .ok()
            .and_then(|h| h.shorthand().ok().map(String::from))
            .context("Could not determine current branch")?;
        self.git(&["push", "--set-upstream", "origin", &branch])
    }

    fn push_force_lease(&self) -> Result<()> {
        self.git(&["push", "--force-with-lease"])
    }

    fn pull(&self) -> Result<()> {
        self.git(&["pull"])
    }

    fn log(&self, limit: usize) -> Result<Vec<CommitInfo>> {
        let mut walk = self.repo.revwalk()?;
        walk.push_head().ok(); // ok if no commits yet
        // Leave the sorting unset: it already is git's own newest-first order, read
        // lazily. Asking for `Sort::TIME` loads the whole history up front, and
        // can list a parent above its child when both have the same timestamp.
        walk.take(limit)
            .map(|oid| Ok(commit_info(&self.repo.find_commit(oid?)?)))
            .collect()
    }

    fn apply_patch(&self, patch: &str, reverse: bool) -> Result<()> {
        let args: &[&str] = if reverse {
            &["apply", "--cached", "--reverse"]
        } else {
            &["apply", "--cached"]
        };
        self.pipe_git(args, patch)
    }

    fn discard_patch(&self, patch: &str) -> Result<()> {
        self.pipe_git(&["apply", "--reverse"], patch)
    }

    fn discard_staged_patch(&self, patch: &str) -> Result<()> {
        self.pipe_git(&["apply", "--index", "--reverse"], patch)
    }

    fn discard_all_unstaged(&self) -> Result<()> {
        self.git(&["restore", "."])
    }

    fn discard_staged_file(&self, path: &str) -> Result<()> {
        self.git(&["--literal-pathspecs", "restore", "--staged", "--worktree", "--", path])
    }

    fn discard_all_staged(&self) -> Result<()> {
        self.git(&["restore", "--staged", "--worktree", "."])
    }

    fn fixup_commit(&self, hash: &str) -> Result<()> {
        self.run_git(&["commit", &format!("--fixup={hash}")])?;
        self.autosquash_rebase(hash)
    }

    fn squash_commit(&self, hash: &str) -> Result<()> {
        self.run_git(&["commit", &format!("--squash={hash}")])?;
        self.autosquash_rebase(hash)
    }

    fn drop_commit(&self, hash: &str) -> Result<()> {
        // No --autostash: re-applying uncommitted changes after the drop can
        // conflict, and git reports that as success. Make the user stash first.
        if self.has_uncommitted_changes()? {
            bail!("cannot drop a commit with uncommitted changes; commit or stash them first (z z)");
        }
        let commit = self.find_commit(hash)?;
        if commit.parent_count() == 0 {
            bail!("cannot drop the root commit");
        }
        let full = commit.id().to_string();
        let parent = format!("{full}^");
        if let Err(e) = self.run_git(&["rebase", "--onto", &parent, &full]) {
            self.abort_rebase()?;
            bail!("rebase failed (conflict?); aborted. {e}");
        }
        Ok(())
    }

    fn show_commit(&self, hash: &str) -> Result<String> {
        let out = self.run_git(&["show", "--stat", "-p", "--color=never", hash])?;
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    }

    fn stash(&self) -> Result<()> {
        self.git(&["stash", "push"])
    }

    fn stash_pop(&self, index: usize) -> Result<()> {
        self.git(&["stash", "pop", &format!("stash@{{{index}}}")])
    }

    fn stash_apply(&self, index: usize) -> Result<()> {
        self.git(&["stash", "apply", &format!("stash@{{{index}}}")])
    }

    fn stash_drop(&self, index: usize) -> Result<()> {
        self.git(&["stash", "drop", &format!("stash@{{{index}}}")])
    }

    /// Reads `refs/stash`'s reflog; `git stash list` would fork on every refresh.
    /// Summaries omit the `stash@{N}: ` prefix; callers add it.
    fn stash_list(&self) -> Result<Vec<StashInfo>> {
        // No stash ref is the common case, not an error.
        let Ok(reflog) = self.repo.reflog("refs/stash") else {
            return Ok(Vec::new());
        };
        Ok(reflog
            .iter()
            .enumerate()
            .map(|(index, entry)| StashInfo {
                index,
                summary: entry.message().ok().flatten().unwrap_or("").to_string(),
            })
            .collect())
    }

    fn list_branches(&self) -> Result<Vec<BranchInfo>> {
        let head_name = self.repo.head().ok()
            .and_then(|h| h.shorthand().ok().map(String::from))
            .unwrap_or_default();
        let mut result = Vec::new();
        for branch in self.repo.branches(Some(git2::BranchType::Local))? {
            let (branch, _) = branch?;
            if let Some(name) = branch.name()? {
                result.push(BranchInfo {
                    name: name.to_string(),
                    is_current: name == head_name,
                });
            }
        }
        result.sort_by(|a, b| b.is_current.cmp(&a.is_current).then(a.name.cmp(&b.name)));
        Ok(result)
    }

    fn checkout_branch(&self, name: &str) -> Result<()> {
        self.git(&["switch", name])
    }

    fn create_branch(&self, name: &str) -> Result<()> {
        self.git(&["switch", "-c", name])
    }

    fn delete_branch(&self, name: &str) -> Result<()> {
        self.git(&["branch", "-d", name])
    }

    fn rename_branch(&self, old: &str, new: &str) -> Result<()> {
        self.git(&["branch", "-m", old, new])
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::GitBackend;
    use crate::backend::Backend;
    use std::fs;
    use std::path::PathBuf;
    use std::process::Command;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};

    static N: AtomicU64 = AtomicU64::new(0);

    pub(crate) struct TestRepo {
        pub(crate) path: PathBuf,
    }

    impl Drop for TestRepo {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    impl TestRepo {
        pub(crate) fn new() -> Self {
            Self::init(&["init", "-q"])
        }

        pub(crate) fn new_sha256() -> Self {
            Self::init(&["init", "--object-format=sha256", "-q"])
        }

        fn init(init_args: &[&str]) -> Self {
            let n = N.fetch_add(1, Ordering::Relaxed);
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let path = std::env::temp_dir().join(format!("rugit-test-{nanos}-{n}"));
            fs::create_dir_all(&path).unwrap();
            let repo = Self { path };
            repo.git(init_args);
            repo.git(&["config", "user.email", "t@t"]);
            repo.git(&["config", "user.name", "t"]);
            repo.git(&["config", "commit.gpgsign", "false"]);
            let hooks = repo.path.join(".git/hooks");
            fs::create_dir_all(&hooks).unwrap();
            repo.git(&["config", "core.hooksPath", hooks.to_str().unwrap()]);
            repo
        }

        pub(crate) fn git(&self, args: &[&str]) -> std::process::Output {
            let out = Command::new("git")
                .args(args)
                .current_dir(&self.path)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "git {} failed: {}",
                args.join(" "),
                String::from_utf8_lossy(&out.stderr)
            );
            out
        }

        pub(crate) fn commit(&self, path: &str, body: &str, message: &str) {
            fs::write(self.path.join(path), body).unwrap();
            self.git(&["add", path]);
            self.git(&["commit", "-qm", message]);
        }

        pub(crate) fn backend(&self) -> GitBackend {
            GitBackend::new(&self.path).unwrap()
        }

        pub(crate) fn stdout(&self, args: &[&str]) -> String {
            String::from_utf8(self.git(args).stdout).unwrap()
        }

        fn log_subjects(&self) -> Vec<String> {
            self.stdout(&["log", "--format=%s"])
                .lines()
                .map(str::to_string)
                .collect()
        }

        fn head(&self) -> String {
            self.stdout(&["rev-parse", "HEAD"]).trim().to_string()
        }
    }

    #[test]
    fn reword_replaces_message_and_replays_later_commits() {
        let repo = TestRepo::new();
        repo.commit("a", "a\n", "first subject");
        fs::write(repo.path.join("b"), "b\n").unwrap();
        repo.git(&["add", "b"]);
        repo.git(&[
            "commit",
            "-qm",
            "second subject",
            "--author=Other <o@example>",
        ]);
        repo.commit("c", "c\n", "third");
        let first = repo.stdout(&["rev-parse", "HEAD~2"]);
        let target = repo.stdout(&["rev-parse", "--short", "HEAD~1"]);

        repo.backend()
            .reword_commit(target.trim(), "rewritten subject\n\nrewritten body")
            .unwrap();

        assert_eq!(
            repo.log_subjects(),
            vec!["third", "rewritten subject", "first subject"]
        );
        assert_eq!(repo.stdout(&["rev-parse", "HEAD~2"]).trim(), first.trim());
        assert_eq!(
            repo.stdout(&["log", "-1", "--format=%B", "HEAD~1"]).trim(),
            "rewritten subject\n\nrewritten body"
        );
        assert_eq!(
            repo.stdout(&["log", "-1", "--format=%an <%ae>", "HEAD~1"]).trim(),
            "Other <o@example>"
        );
    }

    #[test]
    fn reword_root_commit() {
        let repo = TestRepo::new();
        repo.commit("a", "a\n", "root subject");
        repo.commit("b", "b\n", "child");
        let root = repo.stdout(&["rev-parse", "--short", "HEAD~1"]);

        repo.backend()
            .reword_commit(root.trim(), "renamed root")
            .unwrap();

        assert_eq!(repo.log_subjects(), vec!["child", "renamed root"]);
    }

    #[test]
    fn reword_refuses_staged_changes() {
        let repo = TestRepo::new();
        repo.commit("a", "a\n", "first");
        repo.commit("b", "b\n", "second");
        fs::write(repo.path.join("a"), "changed\n").unwrap();
        repo.git(&["add", "a"]);
        let head = repo.head();

        let err = repo
            .backend()
            .reword_commit("HEAD~1", "nope")
            .unwrap_err()
            .to_string();

        assert!(err.contains("staged"), "{err}");
        assert_eq!(repo.head(), head);
        assert_eq!(repo.log_subjects(), vec!["second", "first"]);
        assert_eq!(repo.stdout(&["diff", "--cached", "--name-only"]).trim(), "a");
    }

    #[test]
    fn reword_keeps_unstaged_work() {
        let repo = TestRepo::new();
        repo.commit("a", "a\n", "first");
        repo.commit("b", "b\n", "second");
        fs::write(repo.path.join("a"), "dirty\n").unwrap();

        repo.backend()
            .reword_commit("HEAD", "new subject")
            .unwrap();

        assert_eq!(repo.log_subjects(), vec!["new subject", "first"]);
        // Leading space: the edit is unstaged, not staged. trim() would hide that.
        assert_eq!(repo.stdout(&["status", "--porcelain"]).trim_end(), " M a");
        assert_eq!(fs::read_to_string(repo.path.join("a")).unwrap(), "dirty\n");
    }

    #[test]
    fn failed_rebase_drops_amend_commit() {
        let repo = TestRepo::new();
        repo.commit("a", "a\n", "first");
        repo.commit("b", "b\n", "second");
        repo.commit("c", "c\n", "third");
        fs::write(repo.path.join("a"), "dirty\n").unwrap();
        let hook = repo.path.join(".git/hooks/pre-rebase");
        fs::write(&hook, "#!/bin/sh\nexit 1\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();
        }
        let head = repo.head();

        let err = repo
            .backend()
            .reword_commit("HEAD~1", "nope")
            .unwrap_err()
            .to_string();

        assert!(
            err.contains("rebase") || err.contains("hook") || err.contains("refused"),
            "{err}"
        );
        assert_eq!(repo.head(), head);
        assert_eq!(repo.log_subjects(), vec!["third", "second", "first"]);
        assert_eq!(fs::read_to_string(repo.path.join("a")).unwrap(), "dirty\n");
        assert_eq!(repo.stdout(&["status", "--porcelain"]).trim_end(), " M a");
        assert!(repo.stdout(&["stash", "list"]).trim().is_empty());
    }

    #[test]
    fn drop_removes_commit_and_replays_later_ones() {
        let repo = TestRepo::new();
        repo.commit("a", "a\n", "first");
        repo.commit("b", "b\n", "second");
        repo.commit("c", "c\n", "third");
        fs::write(repo.path.join("untracked"), "u\n").unwrap();

        repo.backend().drop_commit("HEAD~1").unwrap();

        assert_eq!(repo.log_subjects(), vec!["third", "first"]);
        assert!(!repo.path.join("b").exists());
        assert_eq!(repo.stdout(&["status", "--porcelain"]).trim_end(), "?? untracked");
    }

    #[test]
    fn drop_head_commit() {
        let repo = TestRepo::new();
        repo.commit("a", "a\n", "first");
        repo.commit("b", "b\n", "second");

        repo.backend().drop_commit("HEAD").unwrap();

        assert_eq!(repo.log_subjects(), vec!["first"]);
        assert!(!repo.path.join("b").exists());
    }

    #[test]
    fn drop_refuses_root_commit() {
        let repo = TestRepo::new();
        repo.commit("a", "a\n", "first");
        repo.commit("b", "b\n", "second");
        let backend = repo.backend();

        let err = backend.drop_commit("HEAD~1").unwrap_err().to_string();
        assert!(err.contains("root"), "{err}");
        assert_eq!(repo.log_subjects(), vec!["second", "first"]);
    }

    #[test]
    fn drop_aborts_on_conflict() {
        let repo = TestRepo::new();
        repo.commit("f", "1\n", "base");
        repo.commit("f", "2\n", "change");
        repo.commit("f", "3\n", "depends on change");
        let head = repo.head();

        let err = repo.backend().drop_commit("HEAD~1").unwrap_err().to_string();

        assert!(err.contains("aborted"), "{err}");
        assert_eq!(repo.head(), head);
        assert!(repo.stdout(&["status", "--porcelain"]).trim().is_empty());
    }

    #[test]
    fn drop_refuses_uncommitted_changes() {
        let repo = TestRepo::new();
        repo.commit("f", "1\n", "base");
        repo.commit("f", "2\n", "change");
        repo.commit("g", "g\n", "other");
        let head = repo.head();
        let backend = repo.backend();

        fs::write(repo.path.join("f"), "dirty\n").unwrap();
        let err = backend.drop_commit("HEAD~1").unwrap_err().to_string();
        assert!(err.contains("uncommitted"), "{err}");
        assert_eq!(repo.head(), head);
        assert_eq!(repo.stdout(&["status", "--porcelain"]).trim_end(), " M f");

        repo.git(&["add", "f"]);
        let err = backend.drop_commit("HEAD~1").unwrap_err().to_string();
        assert!(err.contains("uncommitted"), "{err}");
        assert_eq!(repo.head(), head);
        assert_eq!(repo.stdout(&["status", "--porcelain"]).trim_end(), "M  f");
    }

    /// A rebase gives the commits it replays the same timestamp.
    #[test]
    fn log_lists_commits_of_the_same_second_in_order() {
        let repo = TestRepo::new();
        let subjects: Vec<String> = (0..8).map(|i| format!("commit {i}")).collect();
        for subject in &subjects {
            fs::write(repo.path.join("f"), subject).unwrap();
            repo.git(&["add", "f"]);
            let out = Command::new("git")
                .args(["commit", "-qm", subject])
                .env("GIT_COMMITTER_DATE", "2026-01-01T00:00:00Z")
                .current_dir(&repo.path)
                .output()
                .unwrap();
            assert!(out.status.success());
        }
        let log = repo.backend().log(10).unwrap();
        assert!(log.iter().map(|c| &c.summary).eq(subjects.iter().rev()), "{log:?}");

        // The unpushed list walks separately.
        let root = repo.stdout(&["rev-list", "--max-parents=0", "HEAD"]);
        let root = git2::Oid::from_str_ext(root.trim(), git2::ObjectFormat::Sha1).unwrap();
        let (unpushed, total) = repo.backend().unpushed_since(root).unwrap();
        assert_eq!(total, 7);
        assert!(unpushed.iter().map(|c| &c.summary).eq(subjects[1..].iter().rev()), "{unpushed:?}");
    }

    #[test]
    fn stages_and_unstages_a_single_line() {
        use std::collections::HashSet;
        let repo = TestRepo::new();
        repo.commit("f", "a\nb\n", "base");
        fs::write(repo.path.join("f"), "a\nB\nc\n").unwrap();
        let backend = repo.backend();

        // Unstaged hunk body: " a", "-b", "+B", "+c". Stage only "+c".
        let diff = backend.diff_file("f", false).unwrap();
        let only_c: HashSet<usize> = [3].into();
        let patch = crate::diff::lines_patch(&diff, 0, &only_c, false).unwrap();
        backend.apply_patch(&patch, false).unwrap();
        assert_eq!(repo.stdout(&["show", ":f"]), "a\nb\nc\n");

        // Staged hunk body: " a", " b", "+c". Unstage it again.
        let staged = backend.diff_file("f", true).unwrap();
        let added: HashSet<usize> = [2].into();
        let patch = crate::diff::lines_patch(&staged, 0, &added, true).unwrap();
        backend.apply_patch(&patch, true).unwrap();
        assert_eq!(repo.stdout(&["show", ":f"]), "a\nb\n");
        assert_eq!(fs::read_to_string(repo.path.join("f")).unwrap(), "a\nB\nc\n");
    }

    #[test]
    fn sha256_repo_status_diff_stage_unstage_log_and_gc() {
        use std::collections::HashSet;

        let repo = TestRepo::new_sha256();
        let backend = repo.backend();

        // Unborn HEAD: status, stage/unstage, log, stash_list all work.
        assert!(backend.log(10).unwrap().is_empty());
        assert!(backend.stash_list().unwrap().is_empty());
        fs::write(repo.path.join("f"), "a\nb\n").unwrap();
        let status = backend.status().unwrap();
        assert_eq!(status.untracked.len(), 1);
        assert_eq!(status.untracked[0].path, "f");

        backend.stage_file("f").unwrap();
        assert_eq!(backend.status().unwrap().staged.len(), 1);
        backend.unstage_file("f").unwrap();
        assert!(backend.status().unwrap().staged.is_empty());

        backend.stage_all().unwrap();
        assert_eq!(backend.status().unwrap().staged.len(), 1);
        backend.unstage_all().unwrap();
        assert!(backend.status().unwrap().staged.is_empty());

        backend.stage_file("f").unwrap();
        backend.commit("first").unwrap();
        assert_eq!(repo.head().len(), 64, "expected SHA-256 object ID");

        let status = backend.status().unwrap();
        assert_eq!(
            status.head_short_hash.as_deref(),
            Some(&repo.head()[..7]),
        );
        assert_eq!(status.head_summary.as_deref(), Some("first"));

        // Line-level staging/unstaging + diff_file on SHA-256.
        fs::write(repo.path.join("f"), "a\nB\nc\n").unwrap();
        let diff = backend.diff_file("f", false).unwrap();
        let only_c: HashSet<usize> = [3].into();
        let patch = crate::diff::lines_patch(&diff, 0, &only_c, false).unwrap();
        backend.apply_patch(&patch, false).unwrap();
        assert_eq!(repo.stdout(&["show", ":f"]), "a\nb\nc\n");

        let staged = backend.diff_file("f", true).unwrap();
        let added: HashSet<usize> = [2].into();
        let patch = crate::diff::lines_patch(&staged, 0, &added, true).unwrap();
        backend.apply_patch(&patch, true).unwrap();
        assert_eq!(repo.stdout(&["show", ":f"]), "a\nb\n");

        // Stage, commit, amend, log, show_commit.
        backend.stage_file("f").unwrap();
        backend.commit("second").unwrap();
        backend.amend("second amended").unwrap();
        assert_eq!(backend.head_commit_message().unwrap().trim(), "second amended");

        // Pack objects and refs via `git gc` and verify libgit2 reads packed SHA-256.
        repo.git(&["gc", "-q"]);
        let log = backend.log(10).unwrap();
        assert_eq!(log.len(), 2);
        let head_entry = log.iter().find(|c| c.summary == "second amended").unwrap();
        let first_entry = log.iter().find(|c| c.summary == "first").unwrap();
        assert_eq!(head_entry.short_hash, &repo.head()[..7]);
        assert_eq!(backend.commit_message(&first_entry.short_hash).unwrap().trim(), "first");
        assert!(backend.show_commit(&head_entry.short_hash).unwrap().contains("second amended"));

        // Reopen works (used by async push/pull worker thread).
        let reopened = backend.reopen().unwrap();
        assert_eq!(reopened.log(10).unwrap().len(), 2);

        // Repository integrity passes git fsck after libgit2 writes.
        repo.git(&["fsck", "--full"]);
    }

    #[test]
    fn sha256_repo_branches_stashes_history_and_upstream() {
        let repo = TestRepo::new_sha256();
        repo.commit("a", "a\n", "first");
        repo.commit("b", "b\n", "second");
        repo.commit("c", "c\n", "third");
        let backend = repo.backend();

        // History rewrites using 7-char SHA-256 short hashes.
        let log = backend.log(10).unwrap();
        let second = log.iter().find(|c| c.summary == "second").unwrap();
        backend.reword_commit(&second.short_hash, "second reworded").unwrap();
        assert_eq!(repo.log_subjects(), vec!["third", "second reworded", "first"]);

        let log = backend.log(10).unwrap();
        let reworded = log.iter().find(|c| c.summary == "second reworded").unwrap();
        backend.drop_commit(&reworded.short_hash).unwrap();
        assert_eq!(repo.log_subjects(), vec!["third", "first"]);

        // Stash push / list (via libgit2 reflog) / pop.
        fs::write(repo.path.join("a"), "wip\n").unwrap();
        backend.stash().unwrap();
        let stashes = backend.stash_list().unwrap();
        assert_eq!(stashes.len(), 1);
        backend.stash_pop(0).unwrap();
        assert!(backend.stash_list().unwrap().is_empty());
        assert_eq!(fs::read_to_string(repo.path.join("a")).unwrap(), "wip\n");
        backend.discard_file("a").unwrap();

        // Branches.
        let initial_branch = backend.status().unwrap().head.unwrap();
        backend.create_branch("feat").unwrap();
        backend.rename_branch("feat", "feature").unwrap();
        let branches = backend.list_branches().unwrap();
        assert!(branches.iter().any(|b| b.name == "feature" && b.is_current));
        backend.checkout_branch(&initial_branch).unwrap();
        backend.delete_branch("feature").unwrap();

        // Upstream + unpushed commits via a bare SHA-256 remote.
        let remote = TestRepo::init(&["init", "--bare", "--object-format=sha256", "-q"]);
        repo.git(&["remote", "add", "origin", remote.path.to_str().unwrap()]);
        backend.push().unwrap();
        repo.commit("d", "d\n", "unpushed one");
        repo.commit("e", "e\n", "unpushed two");

        let status = backend.status().unwrap();
        assert_eq!(status.upstream.as_deref(), Some(format!("origin/{initial_branch}").as_str()));
        assert_eq!(status.unpushed_total, 2);
        assert_eq!(status.unpushed.len(), 2);
        assert!(status.unpushed.iter().any(|c| c.summary == "unpushed one"));
        assert!(status.unpushed.iter().any(|c| c.summary == "unpushed two"));

        repo.git(&["fsck", "--full"]);
    }
}
