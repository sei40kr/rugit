//! The commit transient: plain commit and amend hand the terminal to
//! $EDITOR; extend runs headless. Fixup/squash create a marker commit for a
//! picked target; the instant variants fold it in with an autosquash rebase
//! right away (magit-commit-instant-fixup/-squash).

use crate::app::{svec, App, EditorRequest};
use crate::git::client::{display_cmd, ProcessEntry};
use crate::ui::transient::TransientAction;

/// How a `fixup!`/`squash!` commit melds into its target once a rebase
/// reaches it — the two meld todo actions (`TodoAction::Fixup`/`Squash`):
/// fixup keeps only the target's message, squash combines both.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MeldKind {
    Fixup,
    Squash,
}

impl MeldKind {
    /// The `--fixup`/`--squash` option name, also used in descriptions.
    fn as_str(self) -> &'static str {
        match self {
            MeldKind::Fixup => "fixup",
            MeldKind::Squash => "squash",
        }
    }
}

impl App {
    pub(super) fn commit_action(&mut self, action: TransientAction, mut args: Vec<String>) {
        match action {
            TransientAction::Commit => {
                let mut a = svec(&["commit"]);
                a.append(&mut args);
                self.editor_request = Some(EditorRequest::new("commit", a));
            }
            TransientAction::CommitAmend => {
                let mut a = svec(&["commit", "--amend"]);
                a.append(&mut args);
                self.editor_request = Some(EditorRequest::new("amend", a));
            }
            TransientAction::CommitExtend => {
                let mut a = svec(&["commit", "--amend", "--no-edit"]);
                a.append(&mut args);
                self.run_git_bg("extend commit".into(), a, None);
            }
            TransientAction::CommitFixup => {
                self.autosquash_marker_commit(MeldKind::Fixup, false, args)
            }
            TransientAction::CommitInstantFixup => {
                self.autosquash_marker_commit(MeldKind::Fixup, true, args)
            }
            TransientAction::CommitSquash => {
                self.autosquash_marker_commit(MeldKind::Squash, false, args)
            }
            TransientAction::CommitInstantSquash => {
                self.autosquash_marker_commit(MeldKind::Squash, true, args)
            }
            _ => unreachable!("not a commit action"),
        }
    }

    /// Fixup/squash commits and their instant variants: pick the target
    /// commit, create the `fixup!`/`squash!` marker commit, and for the
    /// instant variants immediately rebase it into the target.
    fn autosquash_marker_commit(&mut self, kind: MeldKind, instant: bool, args: Vec<String>) {
        // Refuse before the picker: with nothing to commit, the marker
        // commit (and half of an instant rebase) would only fail later.
        let staged = self.snapshot.as_ref().is_some_and(|s| !s.staged.is_empty());
        if !staged && !args.iter().any(|f| f == "--all") {
            self.message = Some("nothing staged".into());
            return;
        }
        let prompt = match (kind, instant) {
            (MeldKind::Fixup, false) => "Fixup commit",
            (MeldKind::Fixup, true) => "Instant fixup commit",
            (MeldKind::Squash, false) => "Squash commit",
            (MeldKind::Squash, true) => "Instant squash commit",
        };
        let revs = self.list_revs_at_point();
        self.open_picker(prompt, revs, move |app, rev| {
            let mut commit = svec(&["commit"]);
            commit.push(format!("--{}={rev}", kind.as_str()));
            // A plain `--squash` stops in $EDITOR for the extra message;
            // like Magit, both squash variants commit immediately.
            if kind == MeldKind::Squash {
                commit.push("--no-edit".into());
            }
            commit.extend(args);
            if instant {
                app.instant_rebase(kind, commit, rev);
            } else {
                app.run_git_bg(format!("{} onto {rev}", kind.as_str()), commit, None);
            }
        });
    }

    /// The instant half: create the marker commit, then fold it into `rev`
    /// with an autosquash rebase whose todo is accepted as generated
    /// (`sequence.editor=true`), so it never stops to be edited.
    fn instant_rebase(&mut self, kind: MeldKind, commit: Vec<String>, rev: String) {
        // A root commit has no parent to rebase onto.
        let onto = match self.probe(&["rev-parse", "--verify", &format!("{rev}^")]) {
            Some(_) => format!("{rev}^"),
            None => "--root".into(),
        };
        let desc = format!("instant {} onto {rev}", kind.as_str());
        if kind == MeldKind::Fixup {
            // A fixup never stops for a message either, so commit and
            // rebase both run in the background.
            let mut rebase = svec(&[
                "-c",
                "sequence.editor=true",
                "rebase",
                "--interactive",
                "--autosquash",
                "--autostash",
            ]);
            rebase.push(onto);
            self.run_git_seq_bg(desc, vec![commit, rebase]);
            return;
        }
        // The rebase's squash step opens $EDITOR to combine the two
        // messages, so the commit runs synchronously here and the rebase
        // takes the foreground editor handoff.
        let arg_refs: Vec<&str> = commit.iter().map(String::as_str).collect();
        let (status, output) = match self.git.run(&arg_refs) {
            Ok(out) => (out.status, format!("{}{}", out.stdout, out.stderr)),
            Err(e) => (-1, e.to_string()),
        };
        self.push_process_entry(ProcessEntry {
            cmd: display_cmd(&commit),
            status,
            output: output.clone(),
        });
        self.refresh_process_log_pane();
        if status != 0 {
            let first = output.lines().next().unwrap_or("").to_string();
            self.message = Some(format!("{desc} failed: {first}"));
            return;
        }
        let mut rebase = svec(&["rebase", "--interactive", "--autosquash", "--autostash"]);
        rebase.push(onto);
        let mut req = EditorRequest::new(desc, rebase);
        req.envs.push(("GIT_SEQUENCE_EDITOR".into(), "true".into()));
        self.editor_request = Some(req);
    }
}
