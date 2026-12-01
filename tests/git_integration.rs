//! End-to-end tests of the git layer against a real `git` binary in a temp
//! repository: snapshot reading and hunk/line staging via generated patches.

use std::fs;
use std::path::Path;
use std::process::Command;

use rugit::git::client::GitClient;
use rugit::git::patch::{hunk_patch, line_patch, LineOp};
use rugit::git::todo::{self, TodoAction, TodoEntry};

fn sh(dir: &Path, args: &[&str]) {
    let out = Command::new("git")
        .args(args)
        .current_dir(dir)
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .expect("spawn git");
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn init_repo(dir: &Path) -> GitClient {
    sh(dir, &["init", "-q", "-b", "main"]);
    sh(dir, &["config", "user.name", "test"]);
    sh(dir, &["config", "user.email", "test@example.com"]);
    sh(dir, &["config", "commit.gpgsign", "false"]);
    GitClient::discover(dir).expect("discover repo")
}

#[test]
fn snapshot_of_fresh_repo_with_staged_file() {
    let tmp = tempfile::tempdir().unwrap();
    let git = init_repo(tmp.path());
    fs::write(tmp.path().join("a.txt"), "hello\n").unwrap();
    sh(tmp.path(), &["add", "a.txt"]);

    // Unborn branch: `diff --cached` must fall back to the empty tree.
    let snap = git.read_snapshot().unwrap();
    assert!(snap.branch.oid.is_none());
    assert_eq!(snap.staged.len(), 1);
    assert!(snap.staged[0].is_new);
    assert_eq!(snap.staged[0].path, "a.txt");
    assert!(snap.recent.is_empty());
}

#[test]
fn snapshot_untracked_and_unstaged() {
    let tmp = tempfile::tempdir().unwrap();
    let git = init_repo(tmp.path());
    fs::write(tmp.path().join("a.txt"), "one\ntwo\nthree\n").unwrap();
    sh(tmp.path(), &["add", "a.txt"]);
    sh(tmp.path(), &["commit", "-q", "-m", "init"]);

    fs::write(tmp.path().join("a.txt"), "one\nTWO\nthree\n").unwrap();
    fs::write(tmp.path().join("new.txt"), "x\n").unwrap();

    let snap = git.read_snapshot().unwrap();
    assert_eq!(snap.branch.head.as_deref(), Some("main"));
    assert_eq!(snap.untracked, vec!["new.txt"]);
    assert_eq!(snap.unstaged.len(), 1);
    assert_eq!(snap.unstaged[0].hunks.len(), 1);
    assert_eq!(snap.recent.len(), 1);
    assert!(snap.staged.is_empty());
}

#[test]
fn stage_and_unstage_whole_hunk_roundtrip() {
    let tmp = tempfile::tempdir().unwrap();
    let git = init_repo(tmp.path());
    fs::write(tmp.path().join("a.txt"), "one\ntwo\nthree\n").unwrap();
    sh(tmp.path(), &["add", "."]);
    sh(tmp.path(), &["commit", "-q", "-m", "init"]);
    fs::write(tmp.path().join("a.txt"), "one\nTWO\nthree\n").unwrap();

    let snap = git.read_snapshot().unwrap();
    let fd = &snap.unstaged[0];
    let patch = hunk_patch(fd, &fd.hunks[0]);
    let out = git
        .run_with_input(
            &["apply", "--cached", "--recount", "--whitespace=nowarn"],
            &patch,
        )
        .unwrap();
    assert!(out.ok(), "apply failed: {}", out.stderr);

    let snap = git.read_snapshot().unwrap();
    assert!(snap.unstaged.is_empty());
    assert_eq!(snap.staged.len(), 1);

    // Reverse-apply the staged hunk to unstage it again.
    let fd = &snap.staged[0];
    let patch = hunk_patch(fd, &fd.hunks[0]);
    let out = git
        .run_with_input(
            &[
                "apply",
                "-R",
                "--cached",
                "--recount",
                "--whitespace=nowarn",
            ],
            &patch,
        )
        .unwrap();
    assert!(out.ok(), "reverse apply failed: {}", out.stderr);
    let snap = git.read_snapshot().unwrap();
    assert!(snap.staged.is_empty());
    assert_eq!(snap.unstaged.len(), 1);
}

#[test]
fn conflicted_rebase_is_reported_as_rebasing() {
    let tmp = tempfile::tempdir().unwrap();
    let git = init_repo(tmp.path());
    fs::write(tmp.path().join("a.txt"), "base\n").unwrap();
    sh(tmp.path(), &["add", "a.txt"]);
    sh(tmp.path(), &["commit", "-q", "-m", "base"]);

    // Divergent edits of the same line on two branches.
    sh(tmp.path(), &["checkout", "-q", "-b", "topic"]);
    fs::write(tmp.path().join("a.txt"), "topic\n").unwrap();
    sh(tmp.path(), &["commit", "-q", "-am", "topic change"]);
    sh(tmp.path(), &["checkout", "-q", "main"]);
    fs::write(tmp.path().join("a.txt"), "main\n").unwrap();
    sh(tmp.path(), &["commit", "-q", "-am", "main change"]);
    sh(tmp.path(), &["checkout", "-q", "topic"]);

    // The rebase stops on the conflict (non-zero exit, so don't use `sh`).
    let out = git.run(&["rebase", "main"]).unwrap();
    assert!(!out.ok(), "rebase unexpectedly succeeded");

    let snap = git.read_snapshot().unwrap();
    assert_eq!(snap.state.as_deref(), Some("rebasing"));
    assert_eq!(snap.unmerged, vec!["a.txt"]);

    let out = git.run(&["rebase", "--abort"]).unwrap();
    assert!(out.ok(), "rebase --abort failed: {}", out.stderr);
    let snap = git.read_snapshot().unwrap();
    assert_eq!(snap.state, None);
}

/// The status buffer's rebase progress (Magit's rebase-sequence section):
/// a conflicted stop shows the pending picks, the stopped commit, and the
/// base, newest first.
#[test]
fn rebase_progress_lists_pending_stop_and_onto() {
    use rugit::git::types::SeqKind;

    let tmp = tempfile::tempdir().unwrap();
    let git = init_repo(tmp.path());
    fs::write(tmp.path().join("a.txt"), "base\n").unwrap();
    sh(tmp.path(), &["add", "a.txt"]);
    sh(tmp.path(), &["commit", "-q", "-m", "base"]);

    // Topic: a conflicting commit, then a clean one that stays pending.
    sh(tmp.path(), &["checkout", "-q", "-b", "topic"]);
    fs::write(tmp.path().join("a.txt"), "topic\n").unwrap();
    sh(tmp.path(), &["commit", "-q", "-am", "conflicting change"]);
    fs::write(tmp.path().join("b.txt"), "extra\n").unwrap();
    sh(tmp.path(), &["add", "b.txt"]);
    sh(tmp.path(), &["commit", "-q", "-m", "clean change"]);
    sh(tmp.path(), &["checkout", "-q", "main"]);
    fs::write(tmp.path().join("a.txt"), "main\n").unwrap();
    sh(tmp.path(), &["commit", "-q", "-am", "main change"]);
    sh(tmp.path(), &["checkout", "-q", "topic"]);

    let out = git.run(&["rebase", "main"]).unwrap();
    assert!(!out.ok(), "rebase unexpectedly succeeded");

    let snap = git.read_snapshot().unwrap();
    let r = snap.rebase.as_ref().expect("rebase progress");
    assert_eq!(r.head_name, "topic");
    assert_eq!(r.onto_name, "main");
    let rows: Vec<(SeqKind, &str, &str)> = r
        .steps
        .iter()
        .map(|s| (s.kind, s.word.as_str(), s.subject.as_str()))
        .collect();
    assert_eq!(
        rows,
        vec![
            (SeqKind::Pending, "pick", "clean change"),
            (SeqKind::Stop, "stop", "conflicting change"),
            (SeqKind::Onto, "onto", "main change"),
        ]
    );

    sh(tmp.path(), &["rebase", "--abort"]);
    let snap = git.read_snapshot().unwrap();
    assert!(snap.rebase.is_none());
}

/// The pipeline behind the in-app todo editor's confirm: seed picks from
/// `git log --reverse`, autosquash, serialize, and let git's sequencer run
/// the plan through `GIT_SEQUENCE_EDITOR` (a `cp` of the prepared file).
#[test]
fn prepared_todo_drives_interactive_rebase_via_sequence_editor() {
    let tmp = tempfile::tempdir().unwrap();
    let git = init_repo(tmp.path());
    for (file, content, msg) in [
        ("base.txt", "base\n", "base"),
        ("a.txt", "one\n", "add a"),
        ("b.txt", "two\n", "add b"),
        ("a.txt", "one fixed\n", "fixup! add a"),
    ] {
        fs::write(tmp.path().join(file), content).unwrap();
        sh(tmp.path(), &["add", "."]);
        sh(tmp.path(), &["commit", "-q", "-m", msg]);
    }

    // Seed the plan the way `open_todo_editor` does, oldest first.
    let log = git
        .run(&["log", "--reverse", "--format=%h\u{1f}%s", "HEAD~3..HEAD"])
        .unwrap();
    let entries: Vec<TodoEntry> = log
        .stdout
        .lines()
        .map(|l| {
            let (hash, subject) = l.split_once('\u{1f}').unwrap();
            TodoEntry {
                action: TodoAction::Pick,
                hash: hash.into(),
                subject: subject.into(),
            }
        })
        .collect();
    let plan = todo::serialize_todo(&todo::autosquash(entries));
    let plan_path = tmp.path().join("plan");
    fs::write(&plan_path, plan).unwrap();

    let status = Command::new("git")
        .args(["rebase", "--interactive", "HEAD~3"])
        .env(
            "GIT_SEQUENCE_EDITOR",
            format!("cp '{}'", plan_path.display()),
        )
        .env("GIT_EDITOR", "true")
        .env("GIT_TERMINAL_PROMPT", "0")
        .current_dir(tmp.path())
        .status()
        .expect("spawn git rebase");
    assert!(status.success(), "interactive rebase failed");

    // The fixup melted into "add a": three commits became two, the fix kept.
    let snap = git.read_snapshot().unwrap();
    assert_eq!(snap.state, None);
    let subjects: Vec<&str> = snap.recent.iter().map(|c| c.subject.as_str()).collect();
    assert_eq!(subjects, vec!["add b", "add a", "base"]);
    assert_eq!(
        fs::read_to_string(tmp.path().join("a.txt")).unwrap(),
        "one fixed\n"
    );
}

/// The command sequence behind instant fixup (commit menu `F`): a `--fixup`
/// commit, then a headless `rebase --interactive --autosquash` whose todo is
/// accepted as generated via `sequence.editor=true`. Must never stop for an
/// editor, since the app runs it in the background.
#[test]
fn instant_fixup_folds_staged_changes_into_target() {
    let tmp = tempfile::tempdir().unwrap();
    let git = init_repo(tmp.path());
    for (file, content, msg) in [
        ("base.txt", "base\n", "base"),
        ("a.txt", "one\n", "add a"),
        ("b.txt", "two\n", "add b"),
    ] {
        fs::write(tmp.path().join(file), content).unwrap();
        sh(tmp.path(), &["add", "."]);
        sh(tmp.path(), &["commit", "-q", "-m", msg]);
    }

    // Stage a fix for "add a", two commits back.
    fs::write(tmp.path().join("a.txt"), "one fixed\n").unwrap();
    sh(tmp.path(), &["add", "a.txt"]);
    let target = git.run(&["rev-parse", "HEAD~1"]).unwrap();
    let target = target.stdout.trim();

    let out = git.run(&["commit", &format!("--fixup={target}")]).unwrap();
    assert!(out.ok(), "fixup commit failed: {}", out.stderr);
    let out = git
        .run(&[
            "-c",
            "sequence.editor=true",
            "rebase",
            "--interactive",
            "--autosquash",
            "--autostash",
            &format!("{target}^"),
        ])
        .unwrap();
    assert!(out.ok(), "instant rebase failed: {}", out.stderr);

    // The fixup melted into "add a": still three commits, the fix kept.
    let snap = git.read_snapshot().unwrap();
    assert_eq!(snap.state, None);
    let subjects: Vec<&str> = snap.recent.iter().map(|c| c.subject.as_str()).collect();
    assert_eq!(subjects, vec!["add b", "add a", "base"]);
    assert_eq!(
        fs::read_to_string(tmp.path().join("a.txt")).unwrap(),
        "one fixed\n"
    );
}

/// Three commits on main for the single-commit rebase tests: base, "add a",
/// "add b". Returns the client.
fn three_commit_repo(dir: &Path) -> GitClient {
    let git = init_repo(dir);
    for (file, content, msg) in [
        ("base.txt", "base\n", "base"),
        ("a.txt", "one\n", "add a"),
        ("b.txt", "two\n", "add b"),
    ] {
        fs::write(dir.join(file), content).unwrap();
        sh(dir, &["add", "."]);
        sh(dir, &["commit", "-q", "-m", msg]);
    }
    git
}

/// The pick-everything plan for `base..HEAD`, with `action` applied to the
/// entry whose hash matches `target` — what `instant_todo_rebase` prepares
/// for the rebase menu's modify/reword/remove actions.
fn single_action_plan(git: &GitClient, base: &str, target: &str, action: TodoAction) -> String {
    let out = git
        .run(&[
            "log",
            "--reverse",
            "--format=%h\u{1f}%s",
            &format!("{base}..HEAD"),
        ])
        .unwrap();
    let short = git.run(&["rev-parse", "--short", target]).unwrap();
    let short = short.stdout.trim();
    let entries: Vec<TodoEntry> = out
        .stdout
        .lines()
        .map(|l| {
            let (hash, subject) = l.split_once('\u{1f}').unwrap();
            TodoEntry {
                action: if hash == short {
                    action
                } else {
                    TodoAction::Pick
                },
                hash: hash.to_string(),
                subject: subject.to_string(),
            }
        })
        .collect();
    todo::serialize_todo(&entries)
}

/// The command behind the rebase menu's "remove a commit" (`r k`): a
/// background `rebase --interactive` whose todo is the prepared plan with
/// the victim dropped, installed via `sequence.editor=cp`. Must never stop
/// for an editor.
#[test]
fn prepared_drop_plan_removes_a_commit_headlessly() {
    let tmp = tempfile::tempdir().unwrap();
    let git = three_commit_repo(tmp.path());

    let plan = single_action_plan(&git, "HEAD~2", "HEAD~1", TodoAction::Drop);
    let plan_path = tmp.path().join("plan");
    fs::write(&plan_path, plan).unwrap();

    let out = git
        .run(&[
            "-c",
            &format!("sequence.editor=cp '{}'", plan_path.display()),
            "rebase",
            "--interactive",
            "--autostash",
            "HEAD~2",
        ])
        .unwrap();
    assert!(out.ok(), "drop rebase failed: {}", out.stderr);

    let snap = git.read_snapshot().unwrap();
    assert_eq!(snap.state, None);
    let subjects: Vec<&str> = snap.recent.iter().map(|c| c.subject.as_str()).collect();
    assert_eq!(subjects, vec!["add b", "base"]);
    assert!(!tmp.path().join("a.txt").exists());
}

/// The command behind "modify a commit" (`r m`): the same prepared-plan
/// rebase with the target set to `edit`, which stops there for amending
/// without ever opening an editor.
#[test]
fn prepared_edit_plan_stops_at_the_commit_for_amending() {
    let tmp = tempfile::tempdir().unwrap();
    let git = three_commit_repo(tmp.path());

    let plan = single_action_plan(&git, "HEAD~2", "HEAD~1", TodoAction::Edit);
    let plan_path = tmp.path().join("plan");
    fs::write(&plan_path, plan).unwrap();

    let out = git
        .run(&[
            "-c",
            &format!("sequence.editor=cp '{}'", plan_path.display()),
            "rebase",
            "--interactive",
            "HEAD~2",
        ])
        .unwrap();
    assert!(
        out.ok(),
        "edit rebase failed to stop cleanly: {}",
        out.stderr
    );

    // Stopped at "add a" with the rebase still in progress.
    let snap = git.read_snapshot().unwrap();
    assert_eq!(snap.state.as_deref(), Some("rebasing"));
    let head = git.run(&["log", "-1", "--format=%s"]).unwrap();
    assert_eq!(head.stdout.trim(), "add a");

    let out = git.run(&["rebase", "--continue"]).unwrap();
    assert!(out.ok(), "rebase --continue failed: {}", out.stderr);
    assert_eq!(git.read_snapshot().unwrap().state, None);
}

/// The command behind "reword a commit" (`r w`, Magit's instant reword):
/// the prepared plan sets the target to `reword`, `GIT_SEQUENCE_EDITOR`
/// installs it, and only the message editor opens — the rebase finishes by
/// itself.
#[test]
fn prepared_reword_plan_rewords_a_commit_in_one_step() {
    let tmp = tempfile::tempdir().unwrap();
    let git = three_commit_repo(tmp.path());

    let plan = single_action_plan(&git, "HEAD~2", "HEAD~1", TodoAction::Reword);
    let plan_path = tmp.path().join("plan");
    fs::write(&plan_path, plan).unwrap();

    let status = Command::new("git")
        .args(["rebase", "--interactive", "HEAD~2"])
        .env(
            "GIT_SEQUENCE_EDITOR",
            format!("cp '{}'", plan_path.display()),
        )
        // Stand-in for the user's $EDITOR: replace the message outright.
        .env("GIT_EDITOR", r#"sh -c 'printf "add a reworded\n" >"$1"' x"#)
        .env("GIT_TERMINAL_PROMPT", "0")
        .current_dir(tmp.path())
        .status()
        .expect("spawn git rebase");
    assert!(status.success(), "reword rebase failed");

    let snap = git.read_snapshot().unwrap();
    assert_eq!(snap.state, None);
    let subjects: Vec<&str> = snap.recent.iter().map(|c| c.subject.as_str()).collect();
    assert_eq!(subjects, vec!["add b", "add a reworded", "base"]);
    // Only the message changed.
    assert_eq!(
        fs::read_to_string(tmp.path().join("a.txt")).unwrap(),
        "one\n"
    );
}

/// The command behind "rebase a subset" (`r s`): `--onto` moves only the
/// span from the chosen commit (inclusive) to HEAD.
#[test]
fn subset_rebase_moves_only_the_chosen_span() {
    let tmp = tempfile::tempdir().unwrap();
    let git = three_commit_repo(tmp.path());
    // A side branch to land the subset on.
    sh(tmp.path(), &["branch", "target", "HEAD~2"]);

    // Move just "add b" (HEAD, inclusive) onto target: --onto target HEAD^.
    let out = git
        .run(&["rebase", "--autostash", "--onto", "target", "HEAD~1"])
        .unwrap();
    assert!(out.ok(), "subset rebase failed: {}", out.stderr);

    let snap = git.read_snapshot().unwrap();
    let subjects: Vec<&str> = snap.recent.iter().map(|c| c.subject.as_str()).collect();
    assert_eq!(subjects, vec!["add b", "base"]);
}

#[test]
fn stage_single_line_from_hunk() {
    let tmp = tempfile::tempdir().unwrap();
    let git = init_repo(tmp.path());
    fs::write(tmp.path().join("a.txt"), "one\ntwo\n").unwrap();
    sh(tmp.path(), &["add", "."]);
    sh(tmp.path(), &["commit", "-q", "-m", "init"]);
    // Two added lines in one hunk; stage only the first.
    fs::write(tmp.path().join("a.txt"), "one\nalpha\nbeta\ntwo\n").unwrap();

    let snap = git.read_snapshot().unwrap();
    let fd = &snap.unstaged[0];
    let hunk = &fd.hunks[0];
    let alpha_idx = hunk
        .lines
        .iter()
        .position(|l| l == "+alpha")
        .expect("+alpha line present");
    let patch = line_patch(fd, hunk, alpha_idx, LineOp::Stage).unwrap();
    let out = git
        .run_with_input(
            &["apply", "--cached", "--recount", "--whitespace=nowarn"],
            &patch,
        )
        .unwrap();
    assert!(out.ok(), "apply failed: {}\npatch:\n{patch}", out.stderr);

    let snap = git.read_snapshot().unwrap();
    // "alpha" staged; "beta" still unstaged.
    let staged_lines: Vec<_> = snap.staged[0].hunks[0].lines.clone();
    assert!(staged_lines.contains(&"+alpha".to_string()));
    assert!(!staged_lines.iter().any(|l| l == "+beta"));
    let unstaged_lines: Vec<_> = snap.unstaged[0].hunks[0].lines.clone();
    assert!(unstaged_lines.contains(&"+beta".to_string()));
}
