//! The conflict transient: every action needs a conflicted path, so the
//! file at point supplies it and anything else opens a picker over the
//! unmerged paths first. Keeping one side (`--ours`/`--theirs`) rewrites the
//! file and stages it in one go — that is what "resolve" means here — while
//! restoring the markers confirms first, since it discards the resolution.

use crate::git::types::DiffArea;
use crate::ui::section::SectionValue;
use crate::ui::transient::TransientAction;

use crate::app::{svec, App, Confirm, EditorRequest, PendingAction};

impl App {
    pub(super) fn conflict_action(&mut self, action: TransientAction) {
        if let Some(path) = self.unmerged_path_at_point() {
            self.resolve_conflict(action, path);
            return;
        }
        let paths = self.unmerged_paths();
        self.open_strict_picker("Resolve", paths, "no conflicted files", move |app, path| {
            app.resolve_conflict(action, path)
        });
    }

    /// The conflicted path under the cursor, if the cursor is on one.
    fn unmerged_path_at_point(&self) -> Option<String> {
        match self.panes.last()?.value_at_cursor() {
            SectionValue::File {
                area: DiffArea::Unmerged,
                path,
            }
            | SectionValue::Hunk {
                area: DiffArea::Unmerged,
                path,
                ..
            } => Some(path),
            _ => None,
        }
    }

    fn resolve_conflict(&mut self, action: TransientAction, path: String) {
        match action {
            TransientAction::ConflictStage => self.stage_resolved(vec![path]),
            // `checkout --ours/--theirs` leaves the path unmerged in the
            // index, so the follow-up `add` is what completes the resolution.
            TransientAction::ConflictOurs | TransientAction::ConflictTheirs => {
                let (flag, side) = if action == TransientAction::ConflictOurs {
                    ("--ours", "our")
                } else {
                    ("--theirs", "their")
                };
                self.run_git_seq_bg(
                    format!("keep {side} version of {path}"),
                    vec![
                        svec(&["checkout", flag, "--", &path]),
                        svec(&["add", "--", &path]),
                    ],
                );
            }
            TransientAction::ConflictMergetool => {
                // Mergetool is interactive: it needs the real terminal, the
                // same way $EDITOR does.
                self.editor_request = Some(EditorRequest::new(
                    format!("mergetool {path}"),
                    svec(&["mergetool", "--", &path]),
                ));
            }
            TransientAction::ConflictRestore => {
                self.confirm = Some(Confirm {
                    prompt: format!("Discard conflict resolution of {path}?"),
                    action: PendingAction::Git {
                        desc: format!("restore conflict in {path}"),
                        args: svec(&["checkout", "--merge", "--", &path]),
                        stdin: None,
                    },
                });
            }
            _ => unreachable!("not a conflict action"),
        }
    }
}
