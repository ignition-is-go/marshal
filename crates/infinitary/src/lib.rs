//! The Infinitary first mate as a Marshal session.
//!
//! `marshal-infinitary run` holds one Marshal session and turns each live
//! direct message or `@mention` into an `infinitary-axi say`; `mcp` is the
//! stdio MCP server the first mate uses to answer. The client side is
//! Marshal's own Rust: `marshal-entities` for the wire types and `myko` for
//! the connection.

pub mod axi;
pub mod cli;
pub mod config;
pub mod envelope;
pub mod install;
pub mod ledger;
pub mod limiter;
pub mod link;
pub mod mcp;
pub mod service;
pub mod statusfile;

#[cfg(test)]
mod testkit;

/// Wall-clock milliseconds since the Unix epoch.
pub fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}
