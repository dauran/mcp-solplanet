//! mcp-solplanet as a library: the Solplanet Cloud client and the tools built on it, without
//! the stdio transport.
//!
//! The `mcp-solplanet` binary serves these tools over MCP. Another host (an app, a test) can
//! build a [`config::Config`] itself, with the password it keeps in its own secret store,
//! and run the same tools with [`server::SolplanetServer::call`]:
//!
//! ```no_run
//! # async fn demo() -> Result<(), String> {
//! use mcp_solplanet::{client::Client, config::Config, server::SolplanetServer};
//!
//! let cfg = Config {
//!     account: Some("you@example.com".to_owned()),
//!     password: Some("…".to_owned()),
//!     ..Config::default()
//! };
//! let server = SolplanetServer::new(Client::new(cfg).map_err(|e| e.to_string())?);
//! let json = server.call("get_realtime", "{}").await?;
//! # Ok(()) }
//! ```
//!
//! [`client::Client::new`] keeps the session in memory; [`client::Client::with_store`] keeps
//! it in the host's [`session::SecretStore`] and reuses it across launches.

pub mod client;
pub mod config;
pub mod schedule;
pub mod server;
pub mod session;
pub mod util;
