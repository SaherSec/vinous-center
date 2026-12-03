use std::{
    fmt,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use crate::{AppId, AppInfo, backend::BackendName};

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub enum OperationKind {
    Install,
    Uninstall { purge_data: bool },
    Update,
    RepositoryAdd(Vec<RepositoryAdd>),
    RepositoryRemove(Vec<RepositoryRemove>, bool),
    /// Vinous: the security edition on or off (the root helper's
    /// `set-edition`, then a rebuild)
    SetEdition(bool),
    /// Vinous: install the system update a check showed, exactly that commit
    /// (`update-apply`)
    SystemUpdate { version: String, commit: String },
    /// Vinous: back to the previous system (`rollback`)
    SystemRollback,
}

impl OperationKind {
    /// Vinous: a change to the whole system rather than to one app.
    pub fn is_system(&self) -> bool {
        matches!(
            self,
            Self::SetEdition(_) | Self::SystemUpdate { .. } | Self::SystemRollback
        )
    }

    /// Vinous: the text of a system change (None for app operations).
    fn system_text(&self, done: bool) -> Option<String> {
        //TODO: translate
        Some(match (self, done) {
            (Self::SetEdition(true), false) => "Turning the security edition on".to_string(),
            (Self::SetEdition(true), true) => "Turned the security edition on".to_string(),
            (Self::SetEdition(false), false) => "Turning the security edition off".to_string(),
            (Self::SetEdition(false), true) => "Turned the security edition off".to_string(),
            (Self::SystemUpdate { version, .. }, false) => format!("Updating Vinous OS to {version}"),
            (Self::SystemUpdate { version, .. }, true) => format!("Updated Vinous OS to {version}"),
            (Self::SystemRollback, false) => "Rolling back to the previous system".to_string(),
            (Self::SystemRollback, true) => "Rolled back to the previous system".to_string(),
            _ => return None,
        })
    }
}

/// Vinous: what `vinous-update --check` found (through the root helper's
/// `update-check`).
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum SystemUpdate {
    Available {
        current: String,
        version: String,
        commit: String,
        notes: String,
    },
    UpToDate {
        current: String,
    },
}

impl SystemUpdate {
    /// The operation that installs exactly what the check showed.
    pub fn apply_kind(&self) -> Option<OperationKind> {
        match self {
            Self::Available {
                version, commit, ..
            } => Some(OperationKind::SystemUpdate {
                version: version.clone(),
                commit: commit.clone(),
            }),
            Self::UpToDate { .. } => None,
        }
    }
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct Operation {
    pub kind: OperationKind,
    pub backend_name: BackendName,
    pub package_ids: Vec<AppId>,
    pub infos: Vec<Arc<AppInfo>>,
}

/// Vinous: what a running operation reports besides its progress, for the
/// progress view (spec 5.4 "Progress, not a freeze").
#[derive(Clone, Debug, PartialEq)]
pub enum OperationUpdate {
    /// 0 to 100
    Progress(f32),
    /// What it is doing now ("Downloading gimp-3.0.4")
    Activity(String),
    /// One line for the log (one click away)
    Log(String),
    /// Whether Cancel is offered (false once the switch has started)
    Cancellable(bool),
}

/// Vinous: asks a running operation to stop. The backend decides what that
/// means (the Nix backend writes `cancel` to the root helper's stdin, which
/// honours it only before the switch).
#[derive(Clone, Debug, Default)]
pub struct CancelToken(Arc<AtomicBool>);

impl CancelToken {
    pub fn cancel(&self) {
        self.0.store(true, Ordering::SeqCst);
    }

    pub fn is_cancelled(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct RepositoryAdd {
    pub id: String,
    pub data: Vec<u8>,
}

impl RepositoryAdd {
    fn ids(adds: &[Self]) -> Vec<String> {
        adds.iter().map(|x| x.id.clone()).collect()
    }
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct RepositoryRemove {
    pub id: String,
    pub name: String,
}

impl RepositoryRemove {
    fn ids(rms: &[Self]) -> Vec<String> {
        rms.iter().map(|x| x.id.clone()).collect()
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RepositoryRemoveError {
    pub rms: Vec<RepositoryRemove>,
    pub installed: Vec<(String, String)>,
}

impl fmt::Display for RepositoryRemoveError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "failed to remove repositories {:?} as it still has {} installed {}",
            RepositoryRemove::ids(&self.rms),
            self.installed.len(),
            if self.installed.len() == 1 {
                "item"
            } else {
                "items"
            }
        )
    }
}

impl std::error::Error for RepositoryRemoveError {}

impl Operation {
    pub fn pending_text(&self, progress: i32) -> String {
        if let Some(text) = self.kind.system_text(false) {
            return format!("{text} ({progress}%)...");
        }
        //TODO: translate
        let verb = match &self.kind {
            OperationKind::Install => "Installing",
            OperationKind::Uninstall { .. } => "Uninstalling",
            OperationKind::Update => "Updating",
            // handled by system_text above
            OperationKind::SetEdition(_)
            | OperationKind::SystemUpdate { .. }
            | OperationKind::SystemRollback => "Changing the system:",
            OperationKind::RepositoryAdd(adds) => {
                return format!(
                    "Adding repositories {:?} ({}%)",
                    RepositoryAdd::ids(adds),
                    progress
                );
            }
            OperationKind::RepositoryRemove(rms, _force) => {
                return format!(
                    "Removing repositories {:?} ({}%)",
                    RepositoryRemove::ids(rms),
                    progress
                );
            }
        };
        format!(
            "{} {} from {} ({}%)...",
            verb, self.infos[0].name, self.infos[0].source_name, progress
        )
    }

    pub fn completed_text(&self) -> String {
        if let Some(text) = self.kind.system_text(true) {
            return text;
        }
        //TODO: translate
        let verb = match &self.kind {
            OperationKind::Install => "Installed",
            OperationKind::Uninstall { .. } => "Uninstalled",
            OperationKind::Update => "Updated",
            OperationKind::SetEdition(_)
            | OperationKind::SystemUpdate { .. }
            | OperationKind::SystemRollback => "Changed the system:",
            OperationKind::RepositoryAdd(adds) => {
                return format!("Added repositories {:?}", RepositoryAdd::ids(adds));
            }
            OperationKind::RepositoryRemove(rms, _force) => {
                return format!("Removed repositories {:?}", RepositoryRemove::ids(rms));
            }
        };
        format!(
            "{} {} from {}",
            verb, self.infos[0].name, self.infos[0].source_name
        )
    }

    pub fn failed_dialog(&self, err: &str) -> (String, String) {
        if let Some(text) = self.kind.system_text(false) {
            return (format!("{text} failed"), err.to_string());
        }
        //TODO: translate
        let verb = match &self.kind {
            OperationKind::Install => "install",
            OperationKind::Uninstall { .. } => "uninstall",
            OperationKind::Update => "update",
            OperationKind::SetEdition(_)
            | OperationKind::SystemUpdate { .. }
            | OperationKind::SystemRollback => "change the system:",
            OperationKind::RepositoryAdd(adds) => {
                return (
                    "Failed to add repositories".to_string(),
                    format!(
                        "Failed to add repositories {:?}:\n{err}",
                        RepositoryAdd::ids(adds)
                    ),
                );
            }
            OperationKind::RepositoryRemove(rms, _force) => {
                return (
                    "Failed to remove repositories".to_string(),
                    format!(
                        "Failed to remove repositories {:?}:\n{err}",
                        RepositoryRemove::ids(rms)
                    ),
                );
            }
        };
        //TODO: get ids and names from all packages
        (
            format!(
                "Failed to {verb} {} from {}",
                self.infos[0].name, self.infos[0].source_name
            ),
            format!(
                "Failed to {verb} {} ({}) from {} ({}):\n{err}",
                self.infos[0].name,
                self.package_ids[0].raw(),
                self.infos[0].source_name,
                self.infos[0].source_id
            ),
        )
    }
}
