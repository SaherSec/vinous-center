// SPDX-License-Identifier: GPL-3.0-only
//
// Vinous: the Security tools page and the security-edition switch (spec
// 5.4). The tools come from share/vinous/security-tools.json (built with the
// system from modules/security-envs.nix, each free tool already mapped to its
// Nix index attribute); installing one adds it to vinous.toml's `apps` like
// any Nix app (the Nix backend's Install). Unfree tools are never installed
// here: they point to their environment. Turning the edition off first shows
// share/vinous/edition-off.json (what goes, generated from the reference
// system) and asks.

use serde::Deserialize;
use std::{fs, path::Path};

use crate::{fl, operation::OperationKind};

pub const TOOLS_PATH: &str = "/run/current-system/sw/share/vinous/security-tools.json";
pub const EDITION_OFF_PATH: &str = "/run/current-system/sw/share/vinous/edition-off.json";
/// The Vinous-managed file (the Nix backend reads its `apps`).
pub const TOML_PATH: &str = "/etc/nixos/vinous.toml";

#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
pub struct Tool {
    /// The Nix index attribute (what vinous.toml lists); None when unfree.
    pub attr: Option<String>,
    pub title: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub unfree: bool,
}

/// One environment's tools, in the order the file has them.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
pub struct ToolGroup {
    pub id: String,
    pub title: String,
    pub tools: Vec<Tool>,
}

#[derive(Deserialize)]
struct ToolsFile {
    environments: Vec<ToolGroup>,
}

/// The groups of security-tools.json, as the file has them.
pub fn read_tools(path: &Path) -> Result<Vec<ToolGroup>, String> {
    let text = fs::read_to_string(path)
        .map_err(|err| format!("{} can't be read: {err}", path.display()))?;
    let file: ToolsFile = serde_json::from_str(&text)
        .map_err(|err| format!("{} doesn't parse: {err}", path.display()))?;
    Ok(file.environments)
}

/// What a tool's row offers.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ToolAction {
    Install(String),
    Remove(String),
    /// Unfree: only in this environment (its title)
    InEnvironment(String),
    /// vinous.toml can't be read: nothing is offered (the page says why)
    Blocked,
}

impl ToolAction {
    /// The text an unfree tool shows instead of a button.
    pub fn note(&self) -> Option<String> {
        match self {
            Self::InEnvironment(env) => Some(fl!("security-in-environment", env = env.as_str())),
            _ => None,
        }
    }
}

pub fn tool_action(
    tool: &Tool,
    group: &ToolGroup,
    installed: &dyn Fn(&str) -> bool,
    blocked: bool,
) -> ToolAction {
    match &tool.attr {
        Some(attr) if !tool.unfree => {
            if blocked {
                ToolAction::Blocked
            } else if installed(attr) {
                ToolAction::Remove(attr.clone())
            } else {
                ToolAction::Install(attr.clone())
            }
        }
        // unfree (or, which the build never writes, free without an
        // attribute): only in its environment
        _ => ToolAction::InEnvironment(group.title.clone()),
    }
}

/// share/vinous/edition-off.json (lib/edition-off.nix in Vinous OS).
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq)]
#[serde(default, rename_all = "camelCase")]
pub struct EditionOff {
    pub packages: Vec<String>,
    pub commands: Vec<String>,
    pub applets: Vec<String>,
    pub services: Vec<String>,
    pub user_services: Vec<String>,
    pub files: Vec<String>,
    pub librewolf: LibreWolf,
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq)]
#[serde(default)]
pub struct LibreWolf {
    pub extensions: Vec<String>,
    pub preferences: Vec<String>,
}

/// The file, or None when the system has none (or it can't be read).
pub fn read_edition_off(path: &Path) -> Option<EditionOff> {
    let text = fs::read_to_string(path).ok()?;
    match serde_json::from_str(&text) {
        Ok(off) => Some(off),
        Err(err) => {
            log::warn!("{} doesn't parse: {err}", path.display());
            None
        }
    }
}

/// The lines of the dialog that asks before the edition goes off: what goes
/// (when the system has the list), then what this list can't know and what
/// stays.
pub fn edition_off_lines(off: Option<&EditionOff>) -> Vec<String> {
    let mut lines = Vec::new();
    let join = |items: &[String]| items.join(", ");
    match off {
        Some(off) => {
            lines.push(fl!("edition-off-intro"));
            for (label, items) in [
                (fl!("edition-off-commands"), &off.commands),
                (fl!("edition-off-applets"), &off.applets),
                (fl!("edition-off-services"), &off.services),
                (fl!("edition-off-user-services"), &off.user_services),
                (fl!("edition-off-packages"), &off.packages),
                (fl!("edition-off-files"), &off.files),
            ] {
                if !items.is_empty() {
                    lines.push(format!("{label}: {}", join(items)));
                }
            }
            if !off.librewolf.extensions.is_empty() || !off.librewolf.preferences.is_empty() {
                let mut items = off.librewolf.extensions.clone();
                items.extend(off.librewolf.preferences.iter().cloned());
                lines.push(fl!("edition-off-librewolf", items = join(&items)));
            }
        }
        None => lines.push(fl!("edition-off-no-list")),
    }
    lines.push(fl!("edition-off-host-nix"));
    lines.push(fl!("edition-off-stays"));
    lines
}

/// What flipping the switch does.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum EditionStep {
    Unchanged,
    /// Turning it off: show the list and ask first
    Confirm,
    Run(OperationKind),
}

pub fn edition_request(current: bool, on: bool) -> EditionStep {
    match (current, on) {
        (a, b) if a == b => EditionStep::Unchanged,
        (true, false) => EditionStep::Confirm,
        _ => EditionStep::Run(OperationKind::SetEdition(true)),
    }
}

/// The AppInfo an Install of a free tool carries (the progress view shows
/// its name); None for an unfree one.
pub fn tool_app_info(tool: &Tool) -> Option<crate::AppInfo> {
    let attr = tool.attr.as_ref().filter(|_| !tool.unfree)?;
    Some(crate::AppInfo {
        source_id: crate::backend::NIX_SOURCE_ID.to_string(),
        source_name: "Nix (system)".to_string(),
        name: attr.clone(),
        summary: tool.description.clone(),
        pkgnames: vec![attr.clone()],
        ..Default::default()
    })
}

/// After the dialog's "Turn off".
pub fn edition_confirmed() -> OperationKind {
    OperationKind::SetEdition(false)
}

/// vinous.toml's `security-edition` (a missing key is false). An error is a
/// sentence; the Nix backend's `blocked()` says the same about the file.
pub fn read_edition(path: &Path) -> Result<bool, String> {
    let text = fs::read_to_string(path)
        .map_err(|err| format!("{} can't be read: {err}", path.display()))?;
    let doc: toml::Table = text.parse().map_err(|err: toml::de::Error| {
        format!("{} doesn't parse: {}", path.display(), err.message())
    })?;
    match doc.get("security-edition") {
        None => Ok(false),
        Some(toml::Value::Boolean(on)) => Ok(*on),
        Some(_) => Err(format!(
            "{}: security-edition must be true or false",
            path.display()
        )),
    }
}

impl crate::App {
    /// The Security tools page: the edition switch, then the tools grouped
    /// by environment.
    pub fn security_page(&self) -> cosmic::Element<'_, crate::Message> {
        use crate::{Message, nav::NavPage};
        use cosmic::{cosmic_theme, iced::Length, theme, widget};

        let cosmic_theme::Spacing {
            space_m, space_s, ..
        } = theme::spacing();
        let mut column = widget::column::with_capacity(10)
            .spacing(space_m)
            .width(Length::Fill)
            .push(
                widget::container(widget::text::title2(NavPage::Security.title()))
                    .padding([0, space_s]),
            );
        let Some(data) = self.vinous.data.as_deref() else {
            return column.push(widget::text::body(fl!("loading"))).into();
        };
        let blocked = self.nix_blocked();
        let changing = self.system_change_pending();

        // the switch: vinous.toml's security-edition
        let edition = data.edition.as_ref().ok().copied();
        let can_toggle = edition.is_some() && blocked.is_none() && !changing;
        column = column.push(
            widget::settings::section().add(
                widget::settings::item::builder(fl!("security-edition"))
                    .description(fl!("security-edition-description"))
                    .toggler_maybe(
                        // vinous.toml can't be read: what the running system has
                        edition.unwrap_or(self.vinous.edition_running()),
                        can_toggle.then_some(Message::EditionToggle),
                    ),
            ),
        );
        if let Some(blocked) = &blocked {
            column = column.push(widget::text::body(blocked.clone()));
        } else if let Err(err) = &data.edition {
            column = column.push(widget::text::body(err.as_str()));
        }
        if changing {
            column = column.push(widget::text::caption(fl!("security-edition-changing")));
        }

        let groups = match &data.tools {
            Ok(groups) => groups,
            Err(err) => {
                log::warn!("security tools: {err}");
                return column
                    .push(widget::text::body(fl!("security-tools-missing")))
                    .into();
            }
        };
        column = column.push(widget::text::body(fl!("security-tools-description")));
        let installed = |attr: &str| self.nix_installed(attr);
        for group in groups {
            let mut section = widget::settings::section().title(group.title.as_str());
            for tool in &group.tools {
                let action = tool_action(tool, group, &installed, blocked.is_some());
                let pending = tool.attr.as_deref().and_then(|attr| self.nix_pending(attr));
                let control: cosmic::Element<'_, Message> = match (&action, pending) {
                    (_, Some(text)) => widget::text::caption(text).into(),
                    (ToolAction::Install(attr), None) => widget::button::standard(fl!("install"))
                        .on_press(Message::SecurityTool(attr.clone(), true))
                        .into(),
                    (ToolAction::Remove(attr), None) => widget::button::standard(fl!("uninstall"))
                        .on_press(Message::SecurityTool(attr.clone(), false))
                        .into(),
                    (ToolAction::InEnvironment(_), None) => {
                        widget::text::caption(action.note().unwrap_or_default()).into()
                    }
                    (ToolAction::Blocked, None) => {
                        widget::space::horizontal().width(Length::Shrink).into()
                    }
                };
                let mut item = widget::settings::item::builder(tool.title.as_str());
                if !tool.description.is_empty() {
                    item = item.description(tool.description.as_str());
                }
                section = section.add(item.control(control));
            }
            column = column.push(section);
        }
        column.into()
    }
}

#[cfg(all(test, feature = "nix"))]
mod tests {
    use super::*;
    use crate::{
        backend::{
            BackendName,
            nix::tests::{OK_HELPER, SPEC_TOML, backend, read, run, tmpdir},
        },
        operation::{CancelToken, Operation},
    };

    /// The format pkgs/vinous-center-data writes (shortened).
    pub(crate) const TOOLS_JSON: &str = r#"{
 "environments": [
  {"id": "recon", "title": "Recon", "tools": [
   {"attr": "nmap", "description": "A free and open source utility for network discovery", "title": "nmap", "unfree": false},
   {"attr": "dnsutils", "description": "Domain name server", "title": "dnsutils", "unfree": false}]},
  {"id": "web", "title": "Web", "tools": [
   {"attr": null, "description": "Integrated platform for performing security testing of web applications", "title": "burpsuite", "unfree": true},
   {"attr": "sqlmap", "description": "Automatic SQL injection", "title": "sqlmap", "unfree": false}]},
  {"id": "ad", "title": "AD/Windows", "tools": [
   {"attr": "python314Packages.impacket", "description": "Network protocols", "title": "impacket", "unfree": false}]},
  {"id": "wireless", "title": "Wireless", "tools": [
   {"attr": "aircrack-ng", "description": "WiFi security auditing tools suite", "title": "aircrack-ng", "unfree": false}]},
  {"id": "re", "title": "RE/Malware", "tools": [
   {"attr": "ghidra", "description": "Software reverse engineering (SRE) suite", "title": "ghidra", "unfree": false}]},
  {"id": "forensics", "title": "Forensics", "tools": [
   {"attr": null, "description": "Memory extraction framework", "title": "volatility3", "unfree": true},
   {"attr": "sleuthkit", "description": "Forensic/IR tool", "title": "sleuthkit", "unfree": false}]}
 ]
}
"#;

    const EDITION_OFF_JSON: &str = r#"{"applets":["Burp","Target","VPN IP"],"commands":["burp-ca-install","newproject","svc-on","vinous-env"],"files":["/etc/vinous/environments.json","/etc/vinous/flake"],"librewolf":{"extensions":["foxyproxy@eric.h.jung"],"preferences":["network.proxy.allow_hijacking_localhost"]},"packages":["vinous-tools","postgresql-and-plugins"],"services":["postgresql.service","sshd.service"],"userServices":["vinous-panel-setup.service"]}"#;

    fn tools(dir: &Path) -> Vec<ToolGroup> {
        let path = dir.join("security-tools.json");
        fs::write(&path, TOOLS_JSON).unwrap();
        read_tools(&path).unwrap()
    }

    #[test]
    fn security_tools_grouped_by_environment() {
        let dir = tmpdir("security-tools");
        let groups = tools(&dir);
        let titles: Vec<&str> = groups.iter().map(|g| g.title.as_str()).collect();
        assert_eq!(
            titles,
            [
                "Recon",
                "Web",
                "AD/Windows",
                "Wireless",
                "RE/Malware",
                "Forensics"
            ]
        );
        let recon: Vec<Option<&str>> = groups[0].tools.iter().map(|t| t.attr.as_deref()).collect();
        assert_eq!(recon, [Some("nmap"), Some("dnsutils")]);
        // a free tool not in vinous.toml: Install it under its attribute;
        // one that is: Remove
        let installed = |attr: &str| attr == "sqlmap";
        assert_eq!(
            tool_action(&groups[0].tools[0], &groups[0], &installed, false),
            ToolAction::Install("nmap".into())
        );
        assert_eq!(
            tool_action(&groups[2].tools[0], &groups[2], &installed, false),
            ToolAction::Install("python314Packages.impacket".into())
        );
        assert_eq!(
            tool_action(&groups[1].tools[1], &groups[1], &installed, false),
            ToolAction::Remove("sqlmap".into())
        );
        // vinous.toml can't be read: nothing is offered
        assert_eq!(
            tool_action(&groups[0].tools[0], &groups[0], &installed, true),
            ToolAction::Blocked
        );
        // a missing or broken file is an error, not an empty page
        assert!(read_tools(&dir.join("missing.json")).is_err());
        fs::write(dir.join("broken.json"), "{").unwrap();
        assert!(read_tools(&dir.join("broken.json")).is_err());

        // Install goes the Nix backend's way: set-apps with the attribute
        // (hello: a tool the test index has)
        let hello = Tool {
            attr: Some("hello".into()),
            title: "hello".into(),
            description: String::new(),
            unfree: false,
        };
        let nix = backend(&dir, Some(SPEC_TOML), OK_HELPER);
        let ToolAction::Install(attr) = tool_action(&hello, &groups[0], &|_| false, false) else {
            panic!("no install");
        };
        let op = Operation {
            kind: OperationKind::Install,
            backend_name: BackendName::Nix,
            package_ids: vec![crate::AppId::new(&attr)],
            infos: vec![std::sync::Arc::new(tool_info(&hello))],
        };
        let (res, _) = run(&nix, &op, CancelToken::default(), |_, _| {});
        assert_eq!(res, Ok(()));
        assert_eq!(read(dir.join("action")), "set-apps\n");
        assert_eq!(
            read(dir.join("request")),
            "{\"apps\":[\"gimp\",\"inkscape\",\"hello\"]}\n"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    fn tool_info(tool: &Tool) -> crate::AppInfo {
        super::tool_app_info(tool).expect("a free tool has an AppInfo")
    }

    #[test]
    fn unfree_tool_points_to_environment() {
        let dir = tmpdir("security-unfree");
        let groups = tools(&dir);
        let burp = &groups[1].tools[0];
        assert!(burp.unfree);
        assert_eq!(burp.attr, None);
        // never Install, installed or not, blocked or not
        for installed in [false, true] {
            for blocked in [false, true] {
                let action = tool_action(burp, &groups[1], &|_| installed, blocked);
                assert_eq!(action, ToolAction::InEnvironment("Web".into()));
                let note = action.note().unwrap();
                assert!(note.contains("Web"), "{note}");
                assert!(note.contains("environment"), "{note}");
            }
        }
        let vol = &groups[5].tools[0];
        assert_eq!(
            tool_action(vol, &groups[5], &|_| false, false),
            ToolAction::InEnvironment("Forensics".into())
        );
        // and no AppInfo to install it with
        assert!(tool_app_info(burp).is_none());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn edition_off_shows_list_before_asking() {
        let dir = tmpdir("edition-off");
        // on -> off: ask first, nothing runs yet
        assert_eq!(edition_request(true, false), EditionStep::Confirm);
        // off -> on: no question
        assert_eq!(
            edition_request(false, true),
            EditionStep::Run(OperationKind::SetEdition(true))
        );
        assert_eq!(edition_request(true, true), EditionStep::Unchanged);

        // the dialog lists exactly what goes, from the system's file
        let path = dir.join("edition-off.json");
        fs::write(&path, EDITION_OFF_JSON).unwrap();
        let off = read_edition_off(&path).expect("the list");
        let text = edition_off_lines(Some(&off)).join("\n");
        for item in [
            "vinous-env",
            "svc-on",
            "VPN IP",
            "postgresql.service",
            "sshd.service",
            "vinous-panel-setup.service",
            "/etc/vinous/environments.json",
            "vinous-tools",
            "FoxyProxy",
            "host.nix",
            "~/work",
        ] {
            assert!(text.contains(item), "{item} missing from:\n{text}");
        }
        // without the file: still the host.nix and ~/work lines
        assert!(read_edition_off(&dir.join("missing.json")).is_none());
        let text = edition_off_lines(None).join("\n");
        assert!(
            text.contains("host.nix") && text.contains("~/work"),
            "{text}"
        );

        // only "Turn off" runs it: set-edition {"on":false}
        let kind = edition_confirmed();
        assert_eq!(kind, OperationKind::SetEdition(false));
        let nix = backend(&dir, Some(SPEC_TOML), OK_HELPER);
        let op = Operation {
            kind,
            backend_name: BackendName::Nix,
            package_ids: Vec::new(),
            infos: Vec::new(),
        };
        let (res, updates) = run(&nix, &op, CancelToken::default(), |_, _| {});
        assert_eq!(res, Ok(()));
        assert_eq!(read(dir.join("action")), "set-edition\n");
        assert_eq!(read(dir.join("request")), "{\"on\":false}\n");
        assert!(updates.contains(&crate::operation::OperationUpdate::Cancellable(false)));
        // the app never writes vinous.toml
        assert_eq!(read(dir.join("vinous.toml")), SPEC_TOML);

        // the switch's state comes from vinous.toml
        assert_eq!(read_edition(&dir.join("vinous.toml")), Ok(false));
        fs::write(dir.join("on.toml"), "security-edition = true\n").unwrap();
        assert_eq!(read_edition(&dir.join("on.toml")), Ok(true));
        fs::write(dir.join("none.toml"), "apps = []\n").unwrap();
        assert_eq!(read_edition(&dir.join("none.toml")), Ok(false));
        fs::write(dir.join("bad.toml"), "security-edition = \"yes\"\n").unwrap();
        assert!(read_edition(&dir.join("bad.toml")).is_err());
        fs::write(dir.join("broken.toml"), "apps = [\n").unwrap();
        assert!(read_edition(&dir.join("broken.toml")).is_err());
        let _ = fs::remove_dir_all(&dir);
    }
}
