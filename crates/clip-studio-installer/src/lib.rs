//! Native Windows installer for NoiseToggle Clip Studio.
//!
//! The crate is self-contained: the Clip Studio repository has no shared
//! platform crate, so the few Win32 helpers the installer needs live in
//! [`platform`]. Logic that can be tested without touching the machine is kept
//! in [`bundle`], [`plan`], [`cli`], [`media`] and [`registry`]; [`setup`]
//! wires it together against an injected [`setup::Paths`].

#[cfg(windows)]
pub mod bundle;
#[cfg(windows)]
pub mod cli;
#[cfg(all(windows, feature = "e2e-sandbox"))]
pub mod e2e;
#[cfg(windows)]
pub mod media;
#[cfg(windows)]
pub mod plan;
#[cfg(windows)]
pub mod platform;
#[cfg(windows)]
pub mod registry;
#[cfg(windows)]
pub mod setup;
#[cfg(windows)]
pub mod uninstall_registration;
