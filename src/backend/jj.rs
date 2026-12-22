use std::path::{Path, PathBuf};
use anyhow::{bail, Result};

use super::{Backend, CommitInfo, FileEntry, FileKind, RepoStatus};

pub struct JjBackend {
    root: PathBuf,
}

impl JjBackend {
    pub fn new(path: &Path) -> Result<Self> {
        match super::find_jj_root(path) {
            Some(root) => Ok(Self { root }),
            None => bail!("No .jj directory found from {}", path.display()),
        }
    }

    fn run_jj(&self, args: &[&str]) -> Result<String> {
        let output = std::process::Command::new("jj")
            .args(args)
            .current_dir(&self.root)
            .output()?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            bail!("jj {} failed: {}", args.join(" "), stderr);
        }
        Ok(String::from_utf8_lossy(&output.stdout).into_owned())
    }
}

// Everything else is unimplemented; see the jj task in project.org.
impl Backend for JjBackend {
    fn reopen(&self) -> Result<Box<dyn Backend + Send>> {
        Ok(Box::new(Self::new(&self.root)?))
    }

    fn repo_root(&self) -> &Path {
        &self.root
    }

    fn kind_name(&self) -> &'static str {
        "jj"
    }

    fn status(&self) -> Result<RepoStatus> {
        let output = self.run_jj(&["status", "--no-pager"])?;
        let mut unstaged = Vec::new();
        let mut staged = Vec::new();

        for line in output.lines() {
            let Some((code, path)) = line.split_once(' ') else { continue };
            let (list, kind) = match code {
                "M" => (&mut unstaged, FileKind::Modified),
                "A" => (&mut staged, FileKind::Added),
                "D" => (&mut unstaged, FileKind::Deleted),
                _ => continue,
            };
            list.push(FileEntry { path: path.trim().to_string(), kind });
        }

        Ok(RepoStatus { staged, unstaged, ..Default::default() })
    }

    fn diff_file(&self, path: &str, _staged: bool) -> Result<String> {
        self.run_jj(&["diff", "--no-pager", path])
    }

    fn push(&self) -> Result<()> {
        self.run_jj(&["git", "push"])?;
        Ok(())
    }

    fn pull(&self) -> Result<()> {
        self.run_jj(&["git", "fetch"])?;
        Ok(())
    }

    fn drop_commit(&self, hash: &str) -> Result<()> {
        self.run_jj(&["abandon", hash])?;
        Ok(())
    }

    fn show_commit(&self, hash: &str) -> Result<String> {
        self.run_jj(&["show", "--no-pager", hash])
    }

    fn log(&self, limit: usize) -> Result<Vec<CommitInfo>> {
        // Not `separate`, which skips empty fields such as a missing description.
        let template = r#"change_id.short() ++ "\x1f" ++ description.first_line() ++ "\x1f" ++ author.name() ++ "\n""#;
        let output = self.run_jj(&[
            "log",
            "--no-graph",
            "--no-pager",
            "--template",
            template,
            "-n",
            &limit.to_string(),
        ])?;
        Ok(output.lines().filter_map(parse_log_line).collect())
    }
}

fn parse_log_line(line: &str) -> Option<CommitInfo> {
    let mut fields = line.splitn(3, '\x1f').map(String::from);
    Some(CommitInfo {
        short_hash: fields.next()?,
        summary: fields.next()?,
        author: fields.next()?,
    })
}

#[cfg(test)]
mod tests {
    use super::parse_log_line;

    #[test]
    fn keeps_commits_without_a_description() {
        let commit = parse_log_line("qpvuntsm\x1f\x1fDana").unwrap();
        assert_eq!((commit.summary.as_str(), commit.author.as_str()), ("", "Dana"));
        assert!(parse_log_line("not a commit").is_none());
    }
}
