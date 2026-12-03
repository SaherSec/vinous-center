// SPDX-License-Identifier: GPL-3.0-only
//
// Vinous: the Environments page (spec 5.4), a GUI for `vinous-env`, shown
// when the system has the security edition (/etc/vinous/environments.json).
// Everything runs as the user, as `vinous-env` itself does (its GC roots are
// in ~/.local/state; Nix's daemon deletes dead paths for any user): no root
// helper. Clean up asks first, with what `vinous-env clean` would delete.

use serde::Deserialize;
use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

pub const ENVS_JSON: &str = "/etc/vinous/environments.json";

/// The order of the Security tools page; others after these, by name.
const ORDER: [&str; 6] = ["recon", "web", "ad", "wireless", "re", "forensics"];

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct EnvInfo {
    pub id: String,
    pub title: String,
    /// false: no network (RE), which also offers "Open with display"
    pub network: bool,
}

#[derive(Deserialize)]
struct EnvJson {
    title: String,
    #[serde(default = "yes")]
    network: bool,
}

fn yes() -> bool {
    true
}

/// The environments the system has, or an error when it has none (no
/// security edition).
pub fn read_envs(path: &Path) -> Result<Vec<EnvInfo>, String> {
    let text = fs::read_to_string(path)
        .map_err(|err| format!("{} can't be read: {err}", path.display()))?;
    let map: BTreeMap<String, EnvJson> = serde_json::from_str(&text)
        .map_err(|err| format!("{} doesn't parse: {err}", path.display()))?;
    let rank = |id: &str| ORDER.iter().position(|o| *o == id).unwrap_or(ORDER.len());
    let mut envs: Vec<EnvInfo> = map
        .into_iter()
        .map(|(id, env)| EnvInfo {
            id,
            title: env.title,
            network: env.network,
        })
        .collect();
    // stable: the BTreeMap's name order among the others
    envs.sort_by_key(|env| rank(&env.id));
    Ok(envs)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum EnvState {
    Kept,
    OnDisk,
    NotDownloaded,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct EnvStatus {
    pub info: EnvInfo,
    pub state: EnvState,
    /// as vinous-env prints it ("1.2 GiB"), empty when not downloaded
    pub size: String,
}

/// `vinous-env list`'s lines (`<id> <title> <state> <size>`, padded) for the
/// known environments; a missing line counts as not downloaded.
pub fn parse_list(envs: &[EnvInfo], output: &str) -> Vec<EnvStatus> {
    envs.iter()
        .map(|info| {
            let parsed = output.lines().find_map(|line| {
                let rest = line.strip_prefix(info.id.as_str())?;
                // the id column, then the title column
                let rest = rest
                    .strip_prefix(' ')?
                    .trim_start()
                    .strip_prefix(info.title.as_str())?
                    .trim_start();
                [
                    ("not downloaded", EnvState::NotDownloaded),
                    ("on disk", EnvState::OnDisk),
                    ("kept", EnvState::Kept),
                ]
                .into_iter()
                .find_map(|(text, state)| {
                    let size = rest.strip_prefix(text)?;
                    (size.is_empty() || size.starts_with(' '))
                        .then(|| (state, size.trim().to_string()))
                })
            });
            let (state, size) = parsed.unwrap_or((EnvState::NotDownloaded, String::new()));
            EnvStatus {
                info: info.clone(),
                state,
                size,
            }
        })
        .collect()
}

/// What Clean up would delete: None for "nothing to clean", else the
/// question vinous-env asks ("Delete 12 paths (1.2 GiB)?").
pub fn parse_clean_preview(output: &str) -> Option<String> {
    output.lines().find_map(|line| {
        let line = line.trim();
        let end = line.find('?')?;
        line.starts_with("Delete ")
            .then(|| line[..=end].to_string())
    })
}

/// The `vinous-env` command (the system's, or a test's).
#[derive(Clone, Debug)]
pub struct EnvTool {
    pub program: PathBuf,
}

impl Default for EnvTool {
    fn default() -> Self {
        Self {
            program: PathBuf::from("vinous-env"),
        }
    }
}

impl EnvTool {
    /// Runs it to its end with stdin closed: Ok(stdout) or Err(its message).
    fn run(&self, args: &[&str]) -> Result<String, String> {
        let output = Command::new(&self.program)
            .args(args)
            .stdin(Stdio::null())
            .output()
            .map_err(|err| format!("vinous-env could not start: {err}"))?;
        let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
        if output.status.success() {
            Ok(stdout)
        } else {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let message = stderr.trim();
            Err(if message.is_empty() {
                format!("vinous-env {} failed ({})", args.join(" "), output.status)
            } else {
                message.to_string()
            })
        }
    }

    pub fn list(&self, envs: &[EnvInfo]) -> Result<Vec<EnvStatus>, String> {
        Ok(parse_list(envs, &self.run(&["list"])?))
    }

    /// keep or drop: its one line ("kept re (1.2 GiB); ...").
    pub fn keep(&self, env: &str) -> Result<String, String> {
        self.run(&["keep", env]).map(|out| out.trim().to_string())
    }

    pub fn drop(&self, env: &str) -> Result<String, String> {
        self.run(&["drop", env]).map(|out| out.trim().to_string())
    }

    /// `clean` without --yes, its question unanswered (stdin closed): what
    /// it would delete, deleting nothing.
    pub fn clean_preview(&self) -> Result<Option<String>, String> {
        Ok(parse_clean_preview(&self.run(&["clean"])?))
    }

    pub fn clean(&self) -> Result<String, String> {
        self.run(&["clean", "--yes"])
            .map(|out| out.lines().last().unwrap_or_default().trim().to_string())
    }

    /// A terminal in the environment (--gui: RE with a display). Waits until
    /// the terminal closes; an error is what vinous-env said (no project for
    /// RE, offline and not kept, ...).
    pub fn open(&self, env: &str, gui: bool) -> Result<(), String> {
        let mut args = vec!["open", env];
        if gui {
            args.push("--gui");
        }
        self.run(&args).map(|_| ())
    }
}

impl crate::App {
    /// The Environments page: each environment with its state and size,
    /// Open, Keep or Drop, and Clean up for all of them.
    pub fn environments_page(&self) -> cosmic::Element<'_, crate::Message> {
        use crate::{EnvAction, Message, fl, nav::NavPage};
        use cosmic::{cosmic_theme, iced::Alignment, iced::Length, theme, widget};

        let cosmic_theme::Spacing {
            space_m,
            space_s,
            space_xxs,
            ..
        } = theme::spacing();
        let mut column = widget::column::with_capacity(6)
            .spacing(space_m)
            .width(Length::Fill)
            .push(
                widget::container(widget::text::title2(NavPage::Environments.title()))
                    .padding([0, space_s]),
            );
        if !self.vinous.edition_running() {
            return column
                .push(widget::text::body(fl!("environments-no-edition")))
                .into();
        }
        let cleaning = self.vinous.env_busy.get("");
        column = column.push(
            widget::row::with_children([
                widget::text::body(fl!("environments-description"))
                    .width(Length::Fill)
                    .into(),
                widget::button::standard(fl!("refresh"))
                    .on_press(Message::EnvList)
                    .into(),
                widget::button::standard(fl!("clean-up"))
                    .on_press_maybe(cleaning.is_none().then_some(Message::EnvClean))
                    .into(),
            ])
            .spacing(space_xxs)
            .align_y(Alignment::Center),
        );
        if let Some(text) = cleaning.or(self.vinous.env_message.as_ref()) {
            column = column.push(widget::text::caption(text.as_str()));
        }
        let statuses = match &self.vinous.env_status {
            None => return column.push(widget::text::body(fl!("loading"))).into(),
            Some(Err(err)) => return column.push(widget::text::body(err.as_str())).into(),
            Some(Ok(statuses)) => statuses,
        };
        let mut section = widget::settings::section();
        for status in statuses {
            let id = &status.info.id;
            let state = match status.state {
                EnvState::Kept => fl!("env-kept"),
                EnvState::OnDisk => fl!("env-on-disk"),
                EnvState::NotDownloaded => fl!("env-not-downloaded"),
            };
            let description = if status.size.is_empty() {
                state
            } else {
                format!("{state} · {}", status.size)
            };
            let control: cosmic::Element<'_, Message> = match self.vinous.env_busy.get(id) {
                Some(busy) => widget::text::caption(busy.as_str()).into(),
                None => {
                    let mut buttons = vec![
                        widget::button::standard(fl!("open"))
                            .on_press(Message::EnvAction(id.clone(), EnvAction::Open))
                            .into(),
                    ];
                    if !status.info.network {
                        buttons.push(
                            widget::button::standard(fl!("env-open-display"))
                                .on_press(Message::EnvAction(
                                    id.clone(),
                                    EnvAction::OpenWithDisplay,
                                ))
                                .into(),
                        );
                    }
                    buttons.push(if status.state == EnvState::Kept {
                        widget::button::standard(fl!("env-drop"))
                            .on_press(Message::EnvAction(id.clone(), EnvAction::Drop))
                            .into()
                    } else {
                        widget::button::standard(fl!("env-keep"))
                            .on_press(Message::EnvAction(id.clone(), EnvAction::Keep))
                            .into()
                    });
                    widget::row::with_children(buttons)
                        .spacing(space_xxs)
                        .into()
                }
            };
            section = section.add(
                widget::settings::item::builder(status.info.title.as_str())
                    .description(description)
                    .control(control),
            );
        }
        column.push(section).into()
    }
}

#[cfg(all(test, feature = "nix"))]
mod tests {
    use super::*;
    use crate::backend::nix::tests::tmpdir;
    use std::os::unix::fs::PermissionsExt;

    const ENVS: &str = r#"{"ad":{"network":true,"out":"/nix/store/a-vinous-env-ad","title":"AD/Windows"},"forensics":{"network":true,"out":"/nix/store/f-vinous-env-forensics","title":"Forensics"},"re":{"network":false,"out":"/nix/store/r-vinous-env-re","title":"RE/Malware"},"recon":{"network":true,"out":"/nix/store/c-vinous-env-recon","title":"Recon"},"web":{"network":true,"out":"/nix/store/w-vinous-env-web","title":"Web"},"wireless":{"network":true,"out":"/nix/store/x-vinous-env-wireless","title":"Wireless"}}"#;

    /// `vinous-env list` as it prints (printf '%-10s %-12s %-15s %s').
    const LIST: &str = "ad         AD/Windows   not downloaded\n\
forensics  Forensics    on disk         2.1 GiB\n\
re         RE/Malware   kept            3.4 GiB\n\
recon      Recon        not downloaded\n\
web        Web          on disk         880.5 MiB\n";

    fn fake_env(dir: &Path) -> EnvTool {
        let program = dir.join("vinous-env");
        fs::write(
            &program,
            format!(
                "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}/calls'\ncase \"$1\" in\n  list) cat '{}/list' ;;\n  keep) echo \"kept $2 (1.0 GiB); it stays on disk and opens offline\" ;;\n  drop) echo \"dropped $2; its files stay until 'vinous-env clean'\" ;;\n  clean) if [ \"$2\" = --yes ]; then echo 'deleting 3 paths (1.5 GiB)'; else printf 'Delete 3 paths (1.5 GiB)? [y/N] '; echo; fi ;;\n  open) echo \"vinous-env: re needs an active project (newproject <name>)\" >&2; exit 1 ;;\nesac\n",
                dir.display(),
                dir.display()
            ),
        )
        .unwrap();
        fs::set_permissions(&program, fs::Permissions::from_mode(0o755)).unwrap();
        EnvTool { program }
    }

    #[test]
    fn environments_list_states_and_actions() {
        let dir = tmpdir("envs");
        fs::write(dir.join("environments.json"), ENVS).unwrap();
        let envs = read_envs(&dir.join("environments.json")).unwrap();
        let ids: Vec<&str> = envs.iter().map(|e| e.id.as_str()).collect();
        assert_eq!(ids, ["recon", "web", "ad", "wireless", "re", "forensics"]);
        assert!(!envs[4].network && envs[0].network);
        // no edition, no file: an error, not an empty list
        assert!(read_envs(&dir.join("missing.json")).is_err());

        fs::write(dir.join("list"), LIST).unwrap();
        let tool = fake_env(&dir);
        let list = tool.list(&envs).unwrap();
        let states: Vec<(&str, EnvState, &str)> = list
            .iter()
            .map(|s| (s.info.id.as_str(), s.state, s.size.as_str()))
            .collect();
        assert_eq!(
            states,
            [
                ("recon", EnvState::NotDownloaded, ""),
                ("web", EnvState::OnDisk, "880.5 MiB"),
                ("ad", EnvState::NotDownloaded, ""),
                // no line for it: not downloaded
                ("wireless", EnvState::NotDownloaded, ""),
                ("re", EnvState::Kept, "3.4 GiB"),
                ("forensics", EnvState::OnDisk, "2.1 GiB"),
            ]
        );
        assert!(tool.keep("re").unwrap().starts_with("kept re"));
        assert!(tool.drop("re").unwrap().starts_with("dropped re"));
        // Clean up asks first: the preview deletes nothing
        assert_eq!(
            tool.clean_preview().unwrap().as_deref(),
            Some("Delete 3 paths (1.5 GiB)?")
        );
        assert_eq!(parse_clean_preview("nothing to clean\n"), None);
        assert_eq!(tool.clean().unwrap(), "deleting 3 paths (1.5 GiB)");
        // RE with a display; its error is what vinous-env said
        let err = tool.open("re", true).unwrap_err();
        assert!(err.contains("active project"), "{err}");
        assert_eq!(
            fs::read_to_string(dir.join("calls")).unwrap(),
            "list\nkeep re\ndrop re\nclean\nclean --yes\nopen re --gui\n"
        );
        let _ = fs::remove_dir_all(&dir);
    }
}
