//! Outer: a personal software forge for AI agents.
//!
//! The library holds the platform's modules; `src/main.rs` is the `outer`
//! binary that boots them.

pub mod access;
pub mod accounts;
pub mod age;
pub mod alerts;
pub mod apps;
pub mod auth;
pub mod billing;
pub mod brand;
pub mod browser;
pub mod cloudflare;
pub mod collaborators;
pub mod config;
pub mod cookies;
pub mod cron;
pub mod d1_backup;
pub mod db;
pub mod deploy;
pub mod examples;
pub mod fleet;
pub mod git;
pub mod handoff;
pub mod http;
pub mod inactivity;
pub mod limits;
pub mod look_tokens;
pub mod mcp;
pub mod moderation;
pub mod notify;
pub mod observe;
pub mod ops;
pub mod ops_alerts;
pub mod platform;
pub mod preview;
pub mod secrets;
pub mod seed;
pub mod store;
pub mod templates;
