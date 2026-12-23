//! The systemd backend.

pub mod generate;
#[cfg(target_os = "linux")]
pub mod manager;

/// The oldest systemd goetia runs against. Before 254.8, and on 255.0, `journalctl --after-cursor` can skip
/// an entry, and `run` loses its marker line with it. Only the major version is checked, so 255.0 passes.
pub(crate) const SYSTEMD_FLOOR: u32 = 255;
