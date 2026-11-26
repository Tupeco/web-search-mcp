//! Self-hosted MCP server that makes HTTP requests, with one tool per HTTP
//! method and per-method URL allowlists.

pub mod config;
pub mod extract;
pub mod fetch;
pub mod html_text;
pub mod jq;
pub mod log;
pub mod mcp;
pub mod netguard;
pub mod oauth;
pub mod policy;
pub mod server;
pub mod tools;
