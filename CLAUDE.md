# mcp-solplanet

Local stdio MCP server (Rust, rmcp) for the undocumented Solplanet Cloud API.

- Docs, comments and commit messages in English. Conventional Commits (`feat:`, `fix:`, `docs:`, `refactor:`, `test:`, `ci:`, `chore:`).
- Keep it light: single-threaded Tokio runtime, no background tasks, no new heavy dependencies.
- Tool outputs: compact JSON, normalised units (W, kWh, %), no internal keys (`portkey`, tokens).
- API knowledge lives in `docs/solplanet-api.md`: update it when an endpoint is verified (🔍 → ✅).
- Write tools stay behind `SOLPLANET_ALLOW_WRITE`, default to `dry_run`, validate inputs and read back after writing.
- Never log or return the password or the token; reqwest errors go through `without_url()`.
- The crate is a library (`lib.rs`) and a binary: `main.rs` only holds the CLI and the stdio transport. The library never reads the environment on its own (`Config::from_env` is the binary's). A new tool also goes in `SolplanetServer::call`.
- Before committing: `cargo fmt`, `cargo clippy --all-targets -- -D warnings`, `cargo test`.
- Commits are authored by Arnaud Jeulin <arnaud@dauran.com>, with no `Co-authored-by` or `Claude-Session` trailer.
- The repo is public: no data from the reference installation (ids, serials, readings). Fixtures and doc examples use made-up values.
