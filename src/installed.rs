//! Native inventory and user-initiated uninstall handoffs.

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "windows")]
mod windows;

#[cfg(target_os = "linux")]
use linux as backend;
#[cfg(target_os = "macos")]
use macos as backend;
#[cfg(target_os = "windows")]
use windows as backend;

pub(crate) use backend::{IconSource, load_icon};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InstalledApp {
    pub id: String,
    pub name: String,
    pub version: String,
    pub publisher: String,
    pub source: String,
    pub scope: String,
    pub size_bytes: Option<u64>,
    pub action: ActionKind,
    pub review: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ActionKind {
    Uninstall,
    Manage,
    Unavailable,
}

#[derive(Default, Debug)]
pub struct Inventory {
    pub apps: Vec<InstalledApp>,
    pub icons: std::collections::HashMap<String, IconSource>,
    pub warnings: Vec<String>,
}

#[derive(Debug)]
pub enum Outcome {
    Removed(String),
    Launched(String),
    Cancelled(String),
}

pub fn inventory() -> Result<Inventory, String> {
    let mut list = backend::inventory()?;
    list.apps
        .sort_by_cached_key(|app| (app.name.to_lowercase(), app.id.clone()));
    Ok(list)
}

pub fn uninstall(app: &InstalledApp) -> Result<Outcome, String> {
    backend::uninstall(app)
}
