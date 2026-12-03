// SPDX-License-Identifier: GPL-3.0-only
//
// Vinous: the system part of the Updates page (spec 5.4). "Check for
// updates" runs `vinous-update --check` through the root helper's
// `update-check` (it fetches and reads, never evaluates); "Install" runs
// `update-apply` with exactly the commit that check showed (vinous-update
// refuses if the release moved since), as an operation with progress; "Roll
// back" runs `rollback` after asking.

use crate::operation::{OperationKind, SystemUpdate};

/// Where the system update check stands.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub enum UpdateState {
    #[default]
    Idle,
    Checking,
    Checked(Result<SystemUpdate, String>),
}

impl UpdateState {
    /// The operation "Install" starts: the commit of the check shown.
    pub fn install_kind(&self) -> Option<OperationKind> {
        match self {
            Self::Checked(Ok(update)) => update.apply_kind(),
            _ => None,
        }
    }
}

/// "Roll back", after the dialog.
pub fn rollback_kind() -> OperationKind {
    OperationKind::SystemRollback
}

impl crate::App {
    /// The Vinous OS section at the top of the Updates page.
    pub fn system_updates_section(&self) -> cosmic::Element<'_, crate::Message> {
        use crate::{Message, fl};
        use cosmic::{cosmic_theme, theme, widget};

        let cosmic_theme::Spacing { space_xxs, .. } = theme::spacing();
        let changing = self.system_change_pending();
        let check = |label: String| {
            widget::button::standard(label).on_press_maybe(
                (!changing && self.vinous.update != UpdateState::Checking)
                    .then_some(Message::SystemUpdateCheck),
            )
        };
        let mut section = widget::settings::section().title(fl!("system-updates"));
        section = match &self.vinous.update {
            UpdateState::Idle => section.add(
                widget::settings::item::builder(fl!("check-for-updates"))
                    .description(fl!("system-update-check-description"))
                    .control(check(fl!("check-for-updates"))),
            ),
            UpdateState::Checking => section.add(
                widget::settings::item::builder(fl!("system-checking"))
                    .control(check(fl!("check-for-updates"))),
            ),
            UpdateState::Checked(Ok(SystemUpdate::Available {
                current,
                version,
                commit,
                notes,
            })) => {
                let short = commit.get(..12).unwrap_or(commit);
                let mut buttons = Vec::with_capacity(2);
                if !notes.is_empty() {
                    buttons.push(
                        widget::button::link(fl!("release-notes"))
                            .on_press(Message::LaunchUrl(notes.clone()))
                            .into(),
                    );
                }
                buttons.push(
                    widget::button::suggested(fl!("install"))
                        .on_press_maybe((!changing).then_some(Message::SystemUpdateInstall))
                        .into(),
                );
                section.add(
                    widget::settings::item::builder(fl!(
                        "system-update-available",
                        version = version.as_str(),
                        current = current.as_str()
                    ))
                    .description(fl!("system-update-commit", commit = short))
                    .control(widget::row::with_children(buttons).spacing(space_xxs)),
                )
            }
            UpdateState::Checked(Ok(SystemUpdate::UpToDate { current })) => section.add(
                widget::settings::item::builder(fl!(
                    "system-up-to-date",
                    current = current.as_str()
                ))
                .control(check(fl!("system-check-again"))),
            ),
            UpdateState::Checked(Err(err)) => section.add(
                widget::settings::item::builder(err.as_str())
                    .control(check(fl!("system-check-again"))),
            ),
        };
        section
            .add(
                widget::settings::item::builder(fl!("system-rollback"))
                    .description(fl!("system-rollback-description"))
                    .control(
                        widget::button::standard(fl!("system-rollback"))
                            .on_press_maybe((!changing).then_some(Message::SystemRollback)),
                    ),
            )
            .into()
    }
}

#[cfg(all(test, feature = "nix"))]
mod tests {
    use super::*;
    use crate::{
        backend::{
            Backend, BackendName,
            nix::tests::{SPEC_TOML, backend, read, run, tmpdir},
        },
        operation::{CancelToken, Operation},
    };
    use std::fs;

    const COMMIT: &str = "0123456789abcdef0123456789abcdef01234567";

    /// A fake helper for the update actions: records each action and
    /// request, answers update-check from $T/answer.
    const UPDATE_HELPER: &str = r#"
IFS= read -r req
printf '%s %s\n' "$1" "$req" >> "$T/requests"
case "$1" in
  update-check)
    echo '{"vinous":"log","line":"fetching the release"}'
    cat "$T/answer"
    ;;
  update-apply|rollback)
    echo '{"action":"start","id":1,"level":0,"parent":0,"text":"","type":104}'
    echo '{"vinous":"phase","phase":"switch"}'
    echo '{"vinous":"done","ok":true,"message":"Done."}'
    ;;
esac
"#;

    fn system_op(kind: OperationKind) -> Operation {
        Operation {
            kind,
            backend_name: BackendName::Nix,
            package_ids: Vec::new(),
            infos: Vec::new(),
        }
    }

    #[test]
    fn updates_check_then_apply_same_commit() {
        let dir = tmpdir("updates");
        let nix = backend(&dir, Some(SPEC_TOML), UPDATE_HELPER);
        fs::write(
            dir.join("answer"),
            format!(
                "{{\"vinous\":\"update\",\"current\":\"2.0\",\"version\":\"2.1\",\"commit\":\"{COMMIT}\",\"notes\":\"https://github.com/SaherSec/VinousOS/releases/tag/v2.1\"}}\n\
                 {{\"vinous\":\"done\",\"ok\":true,\"message\":\"Done.\"}}\n"
            ),
        )
        .unwrap();
        // Check: version, commit and the notes link
        let check = nix.system_update_check();
        assert_eq!(
            check,
            Ok(SystemUpdate::Available {
                current: "2.0".into(),
                version: "2.1".into(),
                commit: COMMIT.into(),
                notes: "https://github.com/SaherSec/VinousOS/releases/tag/v2.1".into(),
            })
        );
        // Install: exactly that commit
        let state = UpdateState::Checked(check);
        let kind = state.install_kind().expect("an update to install");
        assert_eq!(
            kind,
            OperationKind::SystemUpdate {
                version: "2.1".into(),
                commit: COMMIT.into()
            }
        );
        let (res, updates) = run(&nix, &system_op(kind), CancelToken::default(), |_, _| {});
        assert_eq!(res, Ok(()));
        assert!(updates.contains(&crate::operation::OperationUpdate::Cancellable(false)));
        assert_eq!(
            read(dir.join("requests")),
            format!("update-check {{}}\nupdate-apply {{\"commit\":\"{COMMIT}\"}}\n")
        );

        // up to date: nothing to install
        fs::write(
            dir.join("answer"),
            "{\"vinous\":\"up-to-date\",\"current\":\"2.1\"}\n{\"vinous\":\"done\",\"ok\":true,\"message\":\"Done.\"}\n",
        )
        .unwrap();
        let check = nix.system_update_check();
        assert_eq!(
            check,
            Ok(SystemUpdate::UpToDate {
                current: "2.1".into()
            })
        );
        assert_eq!(UpdateState::Checked(check).install_kind(), None);
        assert_eq!(UpdateState::Checking.install_kind(), None);

        // a failed check is its message, and offers nothing
        fs::write(
            dir.join("answer"),
            "{\"vinous\":\"done\",\"ok\":false,\"message\":\"Could not fetch the release.\"}\n",
        )
        .unwrap();
        let check = nix.system_update_check();
        assert_eq!(check, Err("Could not fetch the release.".to_string()));
        // done ok but no answer: not an update either
        fs::write(
            dir.join("answer"),
            "{\"vinous\":\"done\",\"ok\":true,\"message\":\"Done.\"}\n",
        )
        .unwrap();
        assert!(nix.system_update_check().is_err());

        // Roll back: the rollback action, an empty request
        fs::remove_file(dir.join("requests")).unwrap();
        let (res, _) = run(
            &nix,
            &system_op(rollback_kind()),
            CancelToken::default(),
            |_, _| {},
        );
        assert_eq!(res, Ok(()));
        assert_eq!(read(dir.join("requests")), "rollback {}\n");
        let _ = fs::remove_dir_all(&dir);
    }
}
