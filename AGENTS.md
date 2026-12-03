# Repository Guidelines

## Project Overview
`subgate` is a Rust HTTP service that serves Clash/mihomo subscriptions. It merges a base config with an optional per-profile `{p}.yml` and rewrites provider `url`s to point at itself, so upstream URLs stay hidden.

**`DESIGN.md` is the authoritative spec, written in Chinese; this file does not repeat it.** Sections: config §1, profiles §2, endpoints/auth §3, pipeline §4, `/provider` §5, headers §6, errors/logging §7, crates §8, modules §9, tests §10. Code comments cite it as "design §N". Change behavior in DESIGN.md and in the code together.

## Architecture & Data Flow
```
main → Config::load(cwd/config.yml) → Loader → axum::serve(router(Arc<AppState>))
request → access_log → Config::authorize → pipeline::run → /sub: rewrite::rewrite + serialize
                                                          → /provider: lookup (Kind, name) → stream/read
```
- `pipeline::run` returns `Resolved { config, base_headers, targets }`, shared by both endpoints.
- Each module in §9 is one file under `src/`. End-to-end tests live in `tests/integration.rs`.

## Development Commands
```sh
cargo build --release --locked
cargo test
cargo test --test integration local_base_with_profile
cargo test config::tests
cargo clippy --all-targets   # keep at zero warnings
cargo fmt
RUST_LOG=debug cargo run     # reads ./config.yml from cwd; there are no CLI args
```

## Code Conventions
- **Errors:** domain errors use `thiserror` (`AppError`, `ConfigError`, `MergeError`); `anyhow` with `.context()` only in `main.rs`.
  - Build HTTP errors with `AppError::{bad_request, unauthorized, forbidden, not_found, internal, bad_gateway}(message, detail)`.
  - The response body is only the static `message`. URLs, paths, and other details go in `detail`, which is logged (5xx `error!`, otherwise `warn!`).
- **Security invariants** (§2, §3.1, §4.3, §7) must not regress. `access_log` gets the profile name via the `LoggedProfile` response extension, never from the query string.
- **YAML:** always `serde_yaml_ng`; expand `<<` with `expand_merge_keys`, never `Value::apply_merge()` (§4.2).
- **State:** a single `Arc<AppState { config, loader }>`; config is read once, validation happens in `Config::parse` at startup.
- **Naming:** snake_case. Config keys are kebab-case (`rename_all`).

## Runtime/Tooling
- Edition 2024 on stable Rust, built with `--locked`. Async is tokio + axum 0.8, with `{param}` path syntax.
- `reqwest` has default features off (`rustls` + `stream` only). Do not pull in native-tls/OpenSSL.
- CI `ci.yml` runs `cargo fmt --check`, `cargo clippy --all-targets -D warnings`, `cargo test`; all must be clean before you finish.
- Release tags must equal `v` + `Cargo.toml` version, otherwise `release.yml` fails.

## Testing
- **Unit tests:** each module has `#[cfg(test)] mod tests { use super::*; }`, using `#[test]` or `#[tokio::test]`. Pipeline tests use a mock axum upstream with a hit counter.
- **Integration tests:** build the app in-process with `Config::parse` → `Loader::new` → `router`, listening on `127.0.0.1:0`. No fixtures directory; tests write files into a `tempdir`.
  - The mock upstream serves `/secret/*` and `/remote/*`.
  - Helpers: `spawn`, `start`, `write`, `get_text`.
- **Assert on parsed YAML** (`serde_yaml_ng::Value`). A new path should check:
  - the status code;
  - that the body contains no original URL or path;
  - header passthrough and stripping (for example, `x-internal` must be dropped).
