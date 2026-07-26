//! Shelling out to the `git` CLI. All reads use `--no-optional-locks` so that
//! refreshes never write `.git/index` (which would re-trigger the fs watcher).

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;

use super::parse;
use super::todo::{self, TodoAction, TodoEntry};
use super::types::{RebaseInfo, StatusSnapshot};

/// SHA-1 of the empty tree; lets `diff --cached` work on an unborn branch.
pub const EMPTY_TREE: &str = "4b825dc642cb6eb9a060e54bf8d69288fbee4904";

#[derive(Debug, thiserror::Error)]
pub enum GitError {
    #[error("failed to run git: {0}")]
    Spawn(#[from] std::io::Error),
    #[error("git {cmd} failed ({code}): {stderr}")]
    Failed {
        cmd: String,
        code: i32,
        stderr: String,
    },
}

#[derive(Debug, Clone)]
pub struct GitOutput {
    pub status: i32,
    pub stdout: String,
    pub stderr: String,
}

impl GitOutput {
    pub fn ok(&self) -> bool {
        self.status == 0
    }
}

/// One executed git command, kept for the `$` process-log buffer.
#[derive(Debug, Clone)]
pub struct ProcessEntry {
    pub cmd: String,
    pub status: i32,
    pub output: String,
}

#[derive(Debug, Clone)]
pub struct GitClient {
    pub repo_root: PathBuf,
    pub git_dir: PathBuf,
}

impl GitClient {
    /// Discover the repository containing `cwd`.
    pub fn discover(cwd: &Path) -> Result<Self, GitError> {
        let root = run_in(cwd, &["rev-parse", "--show-toplevel"], None)?;
        if !root.ok() {
            return Err(GitError::Failed {
                cmd: "rev-parse --show-toplevel".into(),
                code: root.status,
                stderr: root.stderr.trim().to_string(),
            });
        }
        let repo_root = PathBuf::from(root.stdout.trim_end());
        let gd = run_in(&repo_root, &["rev-parse", "--absolute-git-dir"], None)?;
        let git_dir = PathBuf::from(gd.stdout.trim_end());
        Ok(Self { repo_root, git_dir })
    }

    /// Run git; non-zero exit is reported via `GitOutput::status`, not `Err`.
    pub fn run(&self, args: &[&str]) -> Result<GitOutput, GitError> {
        run_in(&self.repo_root, args, None)
    }

    pub fn run_with_input(&self, args: &[&str], stdin: &str) -> Result<GitOutput, GitError> {
        run_in(&self.repo_root, args, Some(stdin))
    }

    /// Like `run` but turns a non-zero exit into `Err` — for reads that must succeed.
    fn read(&self, args: &[&str]) -> Result<GitOutput, GitError> {
        let out = self.run(args)?;
        if out.ok() {
            Ok(out)
        } else {
            Err(GitError::Failed {
                cmd: args.join(" "),
                code: out.status,
                stderr: out.stderr.trim().to_string(),
            })
        }
    }

    /// Read everything the status buffer needs. Runs on a worker thread.
    ///
    /// The five reads are independent, and on a large repo `status` and
    /// `diff` each stat the whole worktree — running them serially adds
    /// their latencies, so they run on scoped threads instead.
    pub fn read_snapshot(&self) -> Result<StatusSnapshot, GitError> {
        let (status, unstaged, staged, log, stashes) = std::thread::scope(|s| {
            let status = s.spawn(|| self.read(&["status", "--porcelain=v2", "--branch", "-z"]));
            let unstaged = s.spawn(|| self.read(&["diff", "--no-color", "--no-ext-diff"]));
            let staged = s.spawn(|| self.run(&["diff", "--no-color", "--no-ext-diff", "--cached"]));
            let log = s.spawn(|| self.run(&["log", "-n", "10", "--format=%h\u{1f}%D\u{1f}%s"]));
            let stashes = s.spawn(|| self.run(&["stash", "list", "--format=%gd\u{1f}%s"]));
            (
                status.join().unwrap(),
                unstaged.join().unwrap(),
                staged.join().unwrap(),
                log.join().unwrap(),
                stashes.join().unwrap(),
            )
        });
        let st = parse::parse_status_v2(&status?.stdout);
        let unstaged = Arc::new(parse::parse_diff(&unstaged?.stdout));

        // `--cached` needs HEAD; on an unborn branch it fails, so retry
        // against the empty tree (such repos are tiny — serial is fine).
        let staged = staged?;
        let staged = Arc::new(if staged.ok() {
            parse::parse_diff(&staged.stdout)
        } else {
            let out = self.read(&[
                "diff",
                "--no-color",
                "--no-ext-diff",
                "--cached",
                EMPTY_TREE,
            ])?;
            parse::parse_diff(&out.stdout)
        });

        // `log` also fails on an unborn branch: no commits, no head summary.
        // The head summary is the first log row, replacing a separate `log -1`.
        let (head_summary, recent) = match log? {
            out if out.ok() => {
                let recent = parse::parse_log_entries(&out.stdout);
                let head = recent.first().map(|e| format!("{} {}", e.hash, e.subject));
                (head, recent)
            }
            _ => (None, Vec::new()),
        };

        let stashes = stashes?.stdout;

        Ok(StatusSnapshot {
            branch: st.branch,
            head_summary,
            state: self.repo_state(),
            rebase: self.read_rebase(),
            untracked: st.untracked,
            unmerged: st.unmerged,
            unstaged,
            staged,
            stashes: parse::parse_stash_list(&stashes),
            recent,
        })
    }

    /// Progress of the rebase in progress (`None` when not rebasing):
    /// sequencer files plus a few small git reads. The file reads never
    /// take locks, and the git reads only ever run mid-rebase.
    fn read_rebase(&self) -> Option<RebaseInfo> {
        let (dir, interactive) = if self.git_dir.join("rebase-merge").exists() {
            ("rebase-merge", true)
        } else if self.git_dir.join("rebase-apply").exists() {
            ("rebase-apply", false)
        } else {
            return None;
        };
        let seq = self.git_dir.join(dir);
        let line = |name: &str| -> Option<String> {
            let text = std::fs::read_to_string(seq.join(name)).ok()?;
            let first = text.lines().next().unwrap_or("").trim().to_string();
            (!first.is_empty()).then_some(first)
        };
        // `onto` is missing for a plain `git am`; no section then.
        let onto = line("onto")?;
        let head_name = line("head-name")
            .map(|n| n.strip_prefix("refs/heads/").unwrap_or(&n).to_string())
            .unwrap_or_else(|| "(detached)".into());

        // Short hash + subject of a single commit; `None` if unresolvable.
        let lookup = |rev: &str| -> Option<(String, String)> {
            let out = self.run(&["log", "-1", "--format=%h\u{1f}%s", rev]).ok()?;
            out.ok()
                .then(|| parse::parse_hash_subject(&out.stdout).into_iter().next())
                .flatten()
        };
        let onto_commit = lookup(&onto)?;
        let stop = if interactive {
            line("stopped-sha")
        } else {
            line("original-commit")
        }
        .and_then(|sha| lookup(&sha));

        // The sequencer's files carry full ids; display wants short ones.
        let mut pending = if interactive {
            std::fs::read_to_string(seq.join("git-rebase-todo"))
                .map(|t| todo::parse_todo_display(&t))
                .unwrap_or_default()
        } else {
            self.apply_backend_pending(&seq, stop.as_ref().map(|(h, _)| h.as_str()))
        };
        self.abbreviate_todo(&mut pending);

        let done = match self.run(&["log", "--format=%h\u{1f}%s", &format!("{onto}..HEAD")]) {
            Ok(out) if out.ok() => parse::parse_hash_subject(&out.stdout),
            _ => Vec::new(),
        };

        // Name the base like Magit does ("onto main"), falling back to its
        // short hash when no branch points there.
        let onto_name = match self.run(&[
            "name-rev",
            "--name-only",
            "--no-undefined",
            "--refs=refs/heads/*",
            &onto,
        ]) {
            Ok(out) if out.ok() && !out.stdout.trim().is_empty() => {
                out.stdout.trim().to_string()
            }
            _ => onto_commit.0.clone(),
        };

        Some(RebaseInfo {
            head_name,
            onto_name,
            steps: parse::assemble_rebase_steps(
                &pending,
                stop.as_ref().map(|(h, s)| (h.as_str(), s.as_str())),
                &done,
                (&onto_commit.0, &onto_commit.1),
            ),
        })
    }

    /// Pending commits of an am-backend rebase (`--apply`): the mailbox
    /// patch files numbered `next..=last`, minus the one being applied.
    fn apply_backend_pending(&self, seq: &Path, stop: Option<&str>) -> Vec<TodoEntry> {
        let num = |name: &str| -> Option<u32> {
            std::fs::read_to_string(seq.join(name))
                .ok()?
                .trim()
                .parse()
                .ok()
        };
        let (Some(next), Some(last)) = (num("next"), num("last")) else {
            return Vec::new();
        };
        (next..=last)
            .filter_map(|i| {
                let text = std::fs::read_to_string(seq.join(format!("{i:04}"))).ok()?;
                let (hash, subject) = parse::parse_mail_patch(&text)?;
                if stop.is_some_and(|s| hash.starts_with(s) || s.starts_with(&hash)) {
                    return None;
                }
                Some(TodoEntry {
                    action: TodoAction::Pick,
                    hash,
                    subject,
                })
            })
            .collect()
    }

    /// Replace pending entries' ids and subjects via one batched no-walk
    /// log, abbreviating the full ids the sequencer's files carry. Entries
    /// are kept verbatim when any id fails to resolve.
    fn abbreviate_todo(&self, entries: &mut [TodoEntry]) {
        if entries.is_empty() {
            return;
        }
        let mut args = vec!["log", "--no-walk=unsorted", "--format=%h\u{1f}%s"];
        args.extend(entries.iter().map(|e| e.hash.as_str()));
        let Ok(out) = self.run(&args) else {
            return;
        };
        let short = parse::parse_hash_subject(&out.stdout);
        if out.ok() && short.len() == entries.len() {
            for (e, (hash, subject)) in entries.iter_mut().zip(short) {
                e.hash = hash;
                e.subject = subject;
            }
        }
    }

    /// In-progress operation, detected from marker files in the git dir.
    fn repo_state(&self) -> Option<String> {
        let gd = &self.git_dir;
        if gd.join("rebase-merge").exists() || gd.join("rebase-apply").exists() {
            Some("rebasing".into())
        } else if gd.join("MERGE_HEAD").exists() {
            Some("merging".into())
        } else if gd.join("CHERRY_PICK_HEAD").exists() {
            Some("cherry-picking".into())
        } else if gd.join("REVERT_HEAD").exists() {
            Some("reverting".into())
        } else if gd.join("BISECT_LOG").exists() {
            Some("bisecting".into())
        } else {
            None
        }
    }
}

fn run_in(dir: &Path, args: &[&str], stdin: Option<&str>) -> Result<GitOutput, GitError> {
    let mut cmd = Command::new("git");
    cmd.arg("--no-pager")
        .arg("--no-optional-locks")
        .args(args)
        .current_dir(dir)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("LC_ALL", "C")
        .stdin(if stdin.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd.spawn()?;
    if let Some(input) = stdin {
        // The child may exit without draining stdin; a write error then is fine.
        if let Some(mut pipe) = child.stdin.take() {
            let _ = pipe.write_all(input.as_bytes());
        }
    }
    let out = child.wait_with_output()?;
    Ok(GitOutput {
        status: out.status.code().unwrap_or(-1),
        stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
    })
}

/// Human-readable command line for messages and the process log.
pub fn display_cmd(args: &[String]) -> String {
    let mut s = String::from("git");
    for a in args {
        s.push(' ');
        if a.contains(' ') {
            s.push('\'');
            s.push_str(a);
            s.push('\'');
        } else {
            s.push_str(a);
        }
    }
    s
}
