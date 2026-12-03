// SPDX-License-Identifier: GPL-3.0-only
//
// Vinous: the Vinous pages of Vinous Center (Phase 5, spec 5.4): Security
// tools with the security-edition switch, Environments (a GUI for
// vinous-env) and the system part of Updates. The data and the decisions live
// here as plain functions (tested without a window); the views are in
// view.rs next to upstream's pages.

pub mod environments;
pub mod security;
pub mod updates;

use std::{collections::BTreeMap, path::Path};

use environments::{EnvInfo, EnvStatus};
use security::{EditionOff, ToolGroup};
use updates::UpdateState;

/// What the Vinous pages read from the system: small files, read on a
/// blocking task when Center starts and when one of the pages opens.
#[derive(Clone, Debug)]
pub struct VinousData {
    pub tools: Result<Vec<ToolGroup>, String>,
    pub edition_off: Option<EditionOff>,
    /// vinous.toml's `security-edition`
    pub edition: Result<bool, String>,
    /// the running system's environments: Ok only with the edition
    pub envs: Result<Vec<EnvInfo>, String>,
}

impl VinousData {
    pub fn load() -> Self {
        Self {
            tools: security::read_tools(Path::new(security::TOOLS_PATH)),
            edition_off: security::read_edition_off(Path::new(security::EDITION_OFF_PATH)),
            edition: security::read_edition(Path::new(security::TOML_PATH)),
            envs: environments::read_envs(Path::new(environments::ENVS_JSON)),
        }
    }
}

#[derive(Debug, Default)]
pub struct VinousState {
    pub data: Option<std::sync::Arc<VinousData>>,
    pub env_status: Option<Result<Vec<EnvStatus>, String>>,
    /// env id ("" for Clean up) -> what runs for it now
    pub env_busy: BTreeMap<String, String>,
    /// the last environment action's result or error
    pub env_message: Option<String>,
    pub update: UpdateState,
}

impl VinousState {
    /// Does the running system have the edition (its environments)?
    pub fn edition_running(&self) -> bool {
        self.data.as_ref().is_some_and(|data| data.envs.is_ok())
    }

    pub fn envs(&self) -> &[EnvInfo] {
        match self.data.as_deref() {
            Some(VinousData { envs: Ok(envs), .. }) => envs,
            _ => &[],
        }
    }
}

impl crate::App {
    /// Runs `f` on a blocking task, then its message (the UI thread never
    /// waits for a file, a process or the root helper).
    pub fn blocking(
        f: impl FnOnce() -> crate::Message + Send + 'static,
    ) -> cosmic::app::Task<crate::Message> {
        cosmic::app::Task::perform(
            async move {
                match tokio::task::spawn_blocking(f).await {
                    Ok(message) => cosmic::action::app(message),
                    Err(err) => {
                        log::error!("vinous page task failed: {err}");
                        cosmic::action::none()
                    }
                }
            },
            |x| x,
        )
    }

    pub fn vinous_load(&self) -> cosmic::app::Task<crate::Message> {
        Self::blocking(|| crate::Message::VinousLoaded(std::sync::Arc::new(VinousData::load())))
    }

    pub fn env_list(&self) -> cosmic::app::Task<crate::Message> {
        let envs = self.vinous.envs().to_vec();
        if envs.is_empty() {
            return cosmic::app::Task::none();
        }
        Self::blocking(move || {
            crate::Message::EnvListed(environments::EnvTool::default().list(&envs))
        })
    }

    /// The Environments page is in the navigation only while the running
    /// system has the edition.
    pub fn sync_environments_nav(&mut self) -> cosmic::app::Task<crate::Message> {
        use crate::nav::NavPage;
        let find = |model: &cosmic::widget::nav_bar::Model, page: NavPage| {
            model
                .iter()
                .find(|id| model.data::<NavPage>(*id) == Some(&page))
        };
        let current = find(&self.nav_model, NavPage::Environments);
        match (self.vinous.edition_running(), current) {
            (true, None) => {
                let position = find(&self.nav_model, NavPage::Installed)
                    .and_then(|id| self.nav_model.position(id))
                    .unwrap_or(self.nav_model.len() as u16);
                self.nav_model
                    .insert()
                    .icon(NavPage::Environments.icon())
                    .text(NavPage::Environments.title())
                    .data::<NavPage>(NavPage::Environments)
                    .position(position);
            }
            (false, Some(id)) => {
                let active = self.nav_model.is_active(id);
                self.nav_model.remove(id);
                if active && let Some(security) = find(&self.nav_model, NavPage::Security) {
                    self.nav_model.activate(security);
                }
            }
            _ => {}
        }
        cosmic::app::Task::none()
    }

    /// Starts a change to the whole system (edition, update, rollback)
    /// through the Nix backend, with the usual progress view.
    pub fn system_operation(&mut self, kind: crate::OperationKind) {
        if self.system_change_pending() {
            return;
        }
        self.operation(crate::Operation {
            kind,
            backend_name: crate::backend::BackendName::Nix,
            package_ids: Vec::new(),
            infos: Vec::new(),
        });
    }

    pub fn system_change_pending(&self) -> bool {
        self.pending_operations
            .values()
            .any(|(op, _)| op.kind.is_system())
    }

    /// Is this Nix attribute in vinous.toml (as Installed lists it)?
    pub fn nix_installed(&self, attr: &str) -> bool {
        self.installed.as_ref().is_some_and(|installed| {
            installed.iter().any(|(backend_name, package)| {
                *backend_name == crate::backend::BackendName::Nix && package.id.raw() == attr
            })
        })
    }

    /// "Installing…" or "Removing…" while an operation for it runs.
    pub fn nix_pending(&self, attr: &str) -> Option<String> {
        self.pending_operations.values().find_map(|(op, _)| {
            if op.backend_name != crate::backend::BackendName::Nix
                || !op.package_ids.iter().any(|id| id.raw() == attr)
            {
                return None;
            }
            Some(match op.kind {
                crate::OperationKind::Install => crate::fl!("installing"),
                _ => crate::fl!("removing"),
            })
        })
    }
}
