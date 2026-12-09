//! Native Windows Installer custom-action DLL for Litematic Preview.
//!
//! Performs reversible per-user Explorer shell registration directly inside
//! Windows Installer without spawning PowerShell or flashing a console window,
//! streams progress updates via `MsiProcessMessage`, and populates the in-MSI
//! installation log dialog.

pub mod l10n;
pub mod log;
pub mod reg;

#[cfg(windows)]
mod win;

#[cfg(windows)]
pub use win::{
    CommitShell, DetectVcRuntime, DiscardRegisterRollback, DiscardUnregisterRollback,
    LoadInstallLog, RegisterShell, RollbackRegisterShell, RollbackUnregisterShell,
    SelectUiLanguage, UnregisterShell,
};
