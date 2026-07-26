//! The rebase transient and the in-app todo editor (Magit's
//! git-rebase-mode). Plain rebases run in the background; interactive ones
//! open a `RebaseTodo` pane where the plan is edited with p/r/e/s/f/d and
//! M-j/M-k, then confirmed with C-c C-c. The app writes the todo itself and
//! points `GIT_SEQUENCE_EDITOR` at a `cp` of that file, so git's own
//! sequencer runs the plan; per-commit message edits still open $EDITOR via
//! the foreground editor handoff. Abort confirms first.
//!
//! The single-commit actions (modify/reword/remove, Magit's
//! magit-rebase-edit/reword/remove-commit) reuse the same plan machinery
//! without opening the editor pane: the plan is generated with the chosen
//! commit's action pre-set and handed straight to git.

use crate::app::{svec, App, Confirm, EditorRequest, PendingAction};
use crate::command::TodoCmd;
use crate::git::todo::{self, TodoAction, TodoEntry};
use crate::keymap::PaneKind;
use crate::ui::build;
use crate::ui::pane::{Pane, RebaseTodoState};
use crate::ui::section::SectionValue;
use crate::ui::transient::TransientAction;

impl App {
    /// Whether a rebase is in progress, per the latest status snapshot.
    /// Decides both the rebase menu variant and whether the in-progress
    /// actions are allowed.
    pub(super) fn rebasing(&self) -> bool {
        self.snapshot.as_ref().and_then(|s| s.state.as_deref()) == Some("rebasing")
    }

    pub(super) fn rebase_action(&mut self, action: TransientAction, args: Vec<String>) {
        // The in-progress actions operate on rebase state that must exist;
        // gate on an actual rebase because the in-progress menu is chosen
        // from the snapshot, which can lag.
        if matches!(
            action,
            TransientAction::RebaseContinue
                | TransientAction::RebaseSkip
                | TransientAction::RebaseEditTodo
                | TransientAction::RebaseAbort
        ) && !self.rebasing()
        {
            self.message = Some("no rebase in progress".into());
            return;
        }
        match action {
            TransientAction::RebaseOntoPushRemote => {
                let Some(branch) = self.current_branch() else {
                    self.message = Some("not on a branch".into());
                    return;
                };
                let Some(remote) = self.push_remote(&branch) else {
                    self.message = Some(
                        "no push-remote (set branch.<name>.pushRemote or remote.pushDefault)"
                            .into(),
                    );
                    return;
                };
                let target = format!("{remote}/{branch}");
                if args.iter().any(|f| f == "--interactive") {
                    self.open_todo_editor(target, args);
                    return;
                }
                let mut cli = svec(&["rebase"]);
                cli.extend(args);
                cli.push(target.clone());
                self.run_git_bg(format!("rebase onto {target}"), cli, None);
            }
            TransientAction::RebaseUpstream => {
                let Some(upstream) = self
                    .snapshot
                    .as_ref()
                    .and_then(|s| s.branch.upstream.clone())
                else {
                    self.message = Some("no upstream configured".into());
                    return;
                };
                // The -i switch turns any rebase into an interactive one.
                if args.iter().any(|f| f == "--interactive") {
                    self.open_todo_editor(upstream, args);
                    return;
                }
                let mut cli = svec(&["rebase"]);
                cli.extend(args);
                cli.push(upstream.clone());
                self.run_git_bg(format!("rebase onto {upstream}"), cli, None);
            }
            TransientAction::RebaseElsewhere => {
                let revs = self.list_revs_at_point();
                // The -i switch routes into the todo editor too.
                self.open_picker("Rebase onto", revs, move |app, rev| {
                    if args.iter().any(|f| f == "--interactive") {
                        app.open_todo_editor(rev, args);
                        return;
                    }
                    let mut cli = svec(&["rebase"]);
                    cli.extend(args);
                    cli.push(rev.clone());
                    app.run_git_bg(format!("rebase onto {rev}"), cli, None);
                });
            }
            TransientAction::RebaseInteractive => {
                let revs = self.list_revs_at_point();
                self.open_picker("Interactive rebase onto", revs, move |app, rev| {
                    app.open_todo_editor(rev, args)
                });
            }
            TransientAction::RebaseSubset => {
                let bases = self.list_revs_at_point();
                self.open_picker("Rebase subset onto", bases, move |app, newbase| {
                    let starts = app.list_revs_at_point();
                    let prompt = format!("Rebase from commit (inclusive) onto {newbase}");
                    app.open_picker(prompt, starts, move |app, start| {
                        // The chosen commit moves too, so both the rebased
                        // range and the todo span begin at its parent.
                        let base = format!("{start}^");
                        if args.iter().any(|f| f == "--interactive") {
                            let mut flags = args;
                            flags.push("--onto".into());
                            flags.push(newbase);
                            app.open_todo_editor(base, flags);
                            return;
                        }
                        let mut cli = svec(&["rebase"]);
                        cli.extend(args);
                        cli.push("--onto".into());
                        cli.push(newbase.clone());
                        cli.push(base);
                        app.run_git_bg(format!("rebase subset onto {newbase}"), cli, None);
                    });
                });
            }
            TransientAction::RebaseAutosquash => self.rebase_autosquash(args),
            TransientAction::RebaseEditCommit => self.pick_instant_todo(TodoAction::Edit, args),
            TransientAction::RebaseRewordCommit => {
                self.pick_instant_todo(TodoAction::Reword, args)
            }
            TransientAction::RebaseRemoveCommit => self.pick_instant_todo(TodoAction::Drop, args),
            // Continuing commits the resolved conflict, which can open
            // $EDITOR for the message; hand the terminal over.
            TransientAction::RebaseContinue => {
                self.editor_request = Some(EditorRequest::new(
                    "rebase continue",
                    svec(&["rebase", "--continue"]),
                ));
            }
            TransientAction::RebaseSkip => {
                self.run_git_bg("rebase skip".into(), svec(&["rebase", "--skip"]), None);
            }
            TransientAction::RebaseEditTodo => self.open_edit_todo(),
            TransientAction::RebaseAbort => {
                // Aborting throws away everything rebased so far plus any
                // conflict resolutions in progress; confirm like discard.
                self.confirm = Some(Confirm {
                    prompt: "Abort the rebase in progress?".into(),
                    action: PendingAction::Git {
                        desc: "abort rebase".into(),
                        args: svec(&["rebase", "--abort"]),
                        stdin: None,
                    },
                });
            }
            _ => unreachable!("not a rebase action"),
        }
    }

    /// Autosquash the commits not on the upstream (magit-rebase-autosquash):
    /// git applies `--autosquash` to its own todo, which is accepted as
    /// generated. A `squash!` step still opens $EDITOR for the combined
    /// message, so the rebase takes the foreground handoff, like instant
    /// squash.
    fn rebase_autosquash(&mut self, args: Vec<String>) {
        let Some(upstream) = self
            .snapshot
            .as_ref()
            .and_then(|s| s.branch.upstream.clone())
        else {
            self.message = Some("no upstream configured".into());
            return;
        };
        // Rebasing onto the merge base squashes without moving the branch.
        let Some(base) = self.probe(&["merge-base", &upstream, "HEAD"]) else {
            self.message = Some(format!("no merge base with {upstream}"));
            return;
        };
        let mut cli = svec(&["rebase", "--interactive", "--autosquash"]);
        cli.extend(
            args.into_iter()
                .filter(|f| f != "--interactive" && f != "--autosquash"),
        );
        cli.push(base);
        let mut req = EditorRequest::new("autosquash", cli);
        req.envs
            .push(("GIT_SEQUENCE_EDITOR".into(), "true".into()));
        self.editor_request = Some(req);
    }

    /// m/w/k: pick the target commit, then run a rebase whose prepared todo
    /// applies `action` to just that commit
    /// (magit-rebase-edit/reword/remove-commit).
    fn pick_instant_todo(&mut self, action: TodoAction, args: Vec<String>) {
        let prompt = match action {
            TodoAction::Edit => "Modify commit",
            TodoAction::Reword => "Reword commit",
            TodoAction::Drop => "Remove commit",
            _ => unreachable!("not an instant todo action"),
        };
        let revs = self.list_revs_at_point();
        self.open_picker(prompt, revs, move |app, rev| {
            app.instant_todo_rebase(action, rev, args)
        });
    }

    /// Rebase from `rev`'s parent with a plan that picks everything except
    /// `rev`, which gets `action`. Reword opens $EDITOR for the message, so
    /// it takes the foreground handoff; edit and drop never prompt and run
    /// in the background with `sequence.editor` installing the plan.
    fn instant_todo_rebase(&mut self, action: TodoAction, rev: String, mut flags: Vec<String>) {
        // The rebase runs on a fixed plan, never an editable todo.
        flags.retain(|f| f != "--interactive");
        if self
            .probe(&["rev-parse", "--verify", &format!("{rev}^")])
            .is_none()
        {
            self.message = Some(format!("{rev} has no parent to rebase from"));
            return;
        }
        let base = format!("{rev}^");
        let Some(mut entries) = self.list_plan_entries(&base) else {
            return;
        };
        // `rev` may be a symbolic name; the plan identifies it by short hash.
        let Some(short) = self.probe(&["rev-parse", "--short", &rev]) else {
            self.message = Some(format!("cannot resolve {rev}"));
            return;
        };
        let Some(i) = entries.iter().position(|e| e.hash == short) else {
            self.message = Some(format!("{rev} is not an ancestor of HEAD"));
            return;
        };
        entries[i].action = action;
        let plan_path = self.git.git_dir.join("rugit-rebase-todo");
        if let Err(e) = std::fs::write(&plan_path, todo::serialize_todo(&entries)) {
            self.message = Some(format!("cannot write todo: {e}"));
            return;
        }
        let verb = match action {
            TodoAction::Edit => "edit",
            TodoAction::Reword => "reword",
            TodoAction::Drop => "remove",
            _ => unreachable!("not an instant todo action"),
        };
        let desc = format!("{verb} commit {short}");
        let seq_editor = format!("cp {}", shell_quote(&plan_path.to_string_lossy()));
        if action == TodoAction::Reword {
            let mut args = svec(&["rebase", "--interactive"]);
            args.extend(flags);
            args.push(base);
            let mut req = EditorRequest::new(desc, args);
            req.envs.push(("GIT_SEQUENCE_EDITOR".into(), seq_editor));
            self.editor_request = Some(req);
            return;
        }
        let mut args = svec(&["-c"]);
        args.push(format!("sequence.editor={seq_editor}"));
        args.extend(svec(&["rebase", "--interactive"]));
        args.extend(flags);
        args.push(base);
        self.run_git_bg(desc, args, None);
    }

    // ---- todo editor -------------------------------------------------------

    /// Start an interactive rebase: list `base..HEAD`, seed the plan with
    /// picks (applying `--autosquash` ourselves, since we, not git, write the
    /// todo), and open the editor pane.
    fn open_todo_editor(&mut self, base: String, mut flags: Vec<String>) {
        // `--interactive` is what this editor *is*; confirm adds it back.
        flags.retain(|f| f != "--interactive");
        let Some(mut entries) = self.list_plan_entries(&base) else {
            return;
        };
        // --autosquash acts on the todo, which git never generates here; the
        // remaining flags are passed through to `git rebase` at confirm.
        if let Some(i) = flags.iter().position(|f| f == "--autosquash") {
            flags.remove(i);
            entries = todo::autosquash(entries);
        }
        // A subset rebase (`--onto`) replays the span somewhere other than
        // `base`; the title names where the commits actually land.
        let onto = flags
            .iter()
            .position(|f| f == "--onto")
            .and_then(|i| flags.get(i + 1))
            .unwrap_or(&base)
            .clone();
        self.push_todo_pane(
            format!("Interactive rebase onto {onto}"),
            RebaseTodoState {
                entries,
                flags,
                base: Some(base),
            },
        );
    }

    /// The pick-everything plan for `base..HEAD`, or `None` (with a message)
    /// when the range is empty or cannot be listed. Listing the span is a
    /// fast local read, like `list_branches`.
    fn list_plan_entries(&mut self, base: &str) -> Option<Vec<TodoEntry>> {
        let range = format!("{base}..HEAD");
        let out = match self
            .git
            .run(&["log", "--reverse", "--format=%h\u{1f}%s", &range])
        {
            Ok(out) if out.ok() => out,
            Ok(out) => {
                let first = out.stderr.lines().next().unwrap_or("").to_string();
                self.message = Some(format!("rebase onto {base} failed: {first}"));
                return None;
            }
            Err(e) => {
                self.message = Some(format!("rebase onto {base} failed: {e}"));
                return None;
            }
        };
        let entries: Vec<TodoEntry> = out
            .stdout
            .lines()
            .filter_map(|l| {
                let (hash, subject) = l.split_once('\u{1f}')?;
                Some(TodoEntry {
                    action: TodoAction::Pick,
                    hash: hash.to_string(),
                    subject: subject.to_string(),
                })
            })
            .collect();
        if entries.is_empty() {
            self.message = Some(format!("no commits in {range}"));
            return None;
        }
        Some(entries)
    }

    /// Edit the remaining todo of the rebase in progress. Plans containing
    /// instructions the editor cannot represent (exec, break, ...) fall back
    /// to $EDITOR, as does a non-interactive (rebase-apply) rebase.
    fn open_edit_todo(&mut self) {
        let path = self
            .git
            .git_dir
            .join("rebase-merge")
            .join("git-rebase-todo");
        let parsed = std::fs::read_to_string(path)
            .ok()
            .and_then(|text| todo::parse_todo(&text).ok());
        match parsed {
            Some(entries) if !entries.is_empty() => self.push_todo_pane(
                "Editing the rebase in progress".into(),
                RebaseTodoState {
                    entries,
                    flags: Vec::new(),
                    base: None,
                },
            ),
            _ => {
                self.editor_request = Some(EditorRequest::new(
                    "rebase edit-todo",
                    svec(&["rebase", "--edit-todo"]),
                ));
            }
        }
    }

    fn push_todo_pane(&mut self, title: String, state: RebaseTodoState) {
        let root = build::build_rebase_todo(&self.theme, &title, &state.entries);
        let mut pane = Pane::new(PaneKind::RebaseTodo, title, root);
        pane.todo = Some(state);
        self.panes.push(pane);
    }

    /// Route a `TodoCmd` (only bound in the rebase-todo buffer). Called
    /// from `App::dispatch`, hence the wider visibility than the transient
    /// handlers above.
    pub(in crate::app) fn todo_command(&mut self, cmd: TodoCmd) {
        match cmd {
            TodoCmd::Pick => self.todo_set_action(TodoAction::Pick),
            TodoCmd::Reword => self.todo_set_action(TodoAction::Reword),
            TodoCmd::Edit => self.todo_set_action(TodoAction::Edit),
            TodoCmd::Squash => self.todo_set_action(TodoAction::Squash),
            TodoCmd::Fixup => self.todo_set_action(TodoAction::Fixup),
            TodoCmd::Drop => self.todo_set_action(TodoAction::Drop),
            TodoCmd::MoveUp => self.todo_move(-1),
            TodoCmd::MoveDown => self.todo_move(1),
            TodoCmd::Confirm => self.todo_confirm(),
            TodoCmd::Abort => {
                self.panes.pop();
                self.message = Some("rebase todo discarded".into());
            }
        }
    }

    /// Index into the plan of the entry under the cursor.
    fn todo_index_at_point(&self) -> Option<usize> {
        let pane = self.panes.last()?;
        let hash = match pane.value_at_cursor() {
            SectionValue::Commit { hash } => hash,
            _ => return None,
        };
        pane.todo
            .as_ref()?
            .entries
            .iter()
            .position(|e| e.hash == hash)
    }

    fn todo_set_action(&mut self, action: TodoAction) {
        let Some(i) = self.todo_index_at_point() else {
            self.message = Some("not on a commit".into());
            return;
        };
        // Melding into the previous commit needs a previous commit.
        if matches!(action, TodoAction::Squash | TodoAction::Fixup) && i == 0 {
            self.message = Some("cannot meld into the commit before the rebase".into());
            return;
        }
        if let Some(state) = self.panes.last_mut().and_then(|p| p.todo.as_mut()) {
            state.entries[i].action = action;
        }
        self.rebuild_todo_pane();
        // Move on to the next line, like git-rebase-mode.
        self.pane_mut(|p| p.move_cursor(1));
    }

    fn todo_move(&mut self, delta: isize) {
        let Some(i) = self.todo_index_at_point() else {
            self.message = Some("not on a commit".into());
            return;
        };
        let Some(state) = self.panes.last_mut().and_then(|p| p.todo.as_mut()) else {
            return;
        };
        let Some(j) = i
            .checked_add_signed(delta)
            .filter(|j| *j < state.entries.len())
        else {
            return;
        };
        state.entries.swap(i, j);
        // The cursor follows the moved commit via section identity.
        self.rebuild_todo_pane();
    }

    fn rebuild_todo_pane(&mut self) {
        let Some(pane) = self.panes.last_mut() else {
            return;
        };
        let Some(state) = pane.todo.as_ref() else {
            return;
        };
        let root = build::build_rebase_todo(&self.theme, &pane.title, &state.entries);
        pane.replace_tree(root);
    }

    /// C-c C-c: write the plan where `GIT_SEQUENCE_EDITOR` (a `cp` of it)
    /// will install it as the todo, then run git in the foreground so any
    /// reword/squash message prompts can open $EDITOR.
    fn todo_confirm(&mut self) {
        let Some(state) = self.panes.last().and_then(|p| p.todo.clone()) else {
            return;
        };
        if state.entries.iter().all(|e| e.action == TodoAction::Drop) {
            self.message = Some("every commit is dropped — C-c C-k to abort instead".into());
            return;
        }
        let plan_path = self.git.git_dir.join("rugit-rebase-todo");
        if let Err(e) = std::fs::write(&plan_path, todo::serialize_todo(&state.entries)) {
            self.message = Some(format!("cannot write todo: {e}"));
            return;
        }
        let (desc, args) = match &state.base {
            Some(base) => {
                let mut args = svec(&["rebase", "--interactive"]);
                args.extend(state.flags.clone());
                args.push(base.clone());
                (format!("interactive rebase onto {base}"), args)
            }
            None => (
                "rebase edit-todo".to_string(),
                svec(&["rebase", "--edit-todo"]),
            ),
        };
        let mut req = EditorRequest::new(desc, args);
        req.envs.push((
            "GIT_SEQUENCE_EDITOR".into(),
            format!("cp {}", shell_quote(&plan_path.to_string_lossy())),
        ));
        self.editor_request = Some(req);
        self.panes.pop();
    }
}

/// Quote for the POSIX shell git runs `GIT_SEQUENCE_EDITOR` with.
fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}
