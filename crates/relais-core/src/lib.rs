//! Core of Relais: accounts, per-account profiles, shared configuration,
//! usage readings and conversation index.
//!
//! Relais never reads, copies, refreshes or stores a credential. Every sign-in
//! and every token refresh is done by Anthropic's own apps; Relais only decides
//! which per-account profile is active.

pub mod alerts;
pub mod artifacts;
pub mod claude;
pub mod error;
pub mod folders;
pub mod fsutil;
pub mod history;
pub mod integration;
pub mod layout;
pub mod logins;
pub mod registry;
pub mod resets;
pub mod service;
pub mod sessions;
pub mod usage;

pub use error::{Error, Result};
pub use layout::Layout;
