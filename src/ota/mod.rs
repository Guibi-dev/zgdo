#[cfg(all(target_os = "none", zgdo_ota))]
mod client;
pub mod image;

#[cfg(all(target_os = "none", zgdo_ota))]
pub(crate) use client::{Ota, config, start_watchdog};
