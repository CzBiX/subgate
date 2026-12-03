# Repository Guidelines

## Project Overview
`subgate` is a Rust HTTP service that serves Clash/mihomo subscriptions. It merges a base config with an optional per-profile `{p}.yml` and rewrites provider `url`s to point at itself, so upstream URLs stay hidden.

**`DESIGN.md` is the authoritative spec, written in Chinese.** This file does not repeat it. Look things up in DESIGN.md as follows:

| Topic | DESIGN.md |
|---|---|
| `config.yml` schema, defaults, example | §1 |
| Profile validation, the `default` profile, `merge` | §2 |
| Endpoints, auth, status codes | §3 |
| Pipeline: source, YAML `<<`, resolve, merge, rewrite | §4 |
| `/provider` behavior | §5 |
| Response headers and passthrough | §6 |
| Error codes and logging rules | §7 |
| Crate choices | §8 |
| Module split | §9 |
| Test plan | §10 |

Code comments cite the spec as "design §N". Change behavior in DESIGN.md and in the code together.

## Architecture & Data Flow
```
main → Config::load(cwd/config.yml) → Loader → axum::serve(router(Arc<AppState>))
request → access_log → Config::authorize → pipeline::run → /sub: rewrite::rewrite + serialize
                                                          → /provider: lookup (Kind, name) → stream/read
```
`pipeline::run` returns `Resolved { config, base_headers, targets }`, and both endpoints share it. Implementation details not covered in DESIGN.md:
- Resolve candidates are stored as `Result<Target, String>`. A bad base url that the profile overrides therefore does not fail the request.
- On `/provider`, a remote upstream that returns **any** non-2xx status, 404 included, maps to **502** (`src/server.rs`). An upstream 404 maps to 404 only when `Loader` loads the base or profile document.

## Key Directories & Important Files
- `src/` is the library plus the binary. Each module listed in §9 is one file. The main symbols:
  - `config.rs`: `Config::parse`, `authorize`, `CONFIG_FILE`
  - `source.rs`: `Source`, `Target`, `resolve_ref`, `read_local_provider`, `Loader`, `PASSTHROUGH_HEADERS`
  - `pipeline.rs`: `run`, `expand_merge_keys`, `Kind`
  - `merge.rs`: `merge`
  - `rewrite.rs`: `rewrite`, `provider_link`
  - `server.rs`: `AppState`, `router`, `request_origin`
  - `error.rs`: `AppError`
- `tests/integration.rs` holds the end-to-end tests. There is no fixtures directory; tests write files into a `tempdir`.
- `Dockerfile` builds in `rust:1-trixie` and runs on `distroless/cc-debian13:nonroot` with `WORKDIR /app` and port 8080.

## Development Commands
```sh
cargo build --release --locked
cargo test
cargo test --test integration local_base_with_profile
cargo test config::tests
cargo clippy --all-targets   # keep at zero warnings
cargo fmt
RUST_LOG=debug cargo run     # reads ./config.yml from cwd; there are no CLI args
docker run -p 8080:8080 -v "$PWD/conf:/app" subgate   # files must be readable by uid 65532
```

## Code Conventions & Common Patterns
- **Errors:** domain errors use `thiserror` (`AppError`, `ConfigError`, `MergeError`). `anyhow` with `.context()` appears only in `main.rs`.
  - Build HTTP errors with `AppError::{bad_request, unauthorized, forbidden, not_found, internal, bad_gateway}(message, detail)`.
  - The response body is only the static `message`. URLs, paths, and other details go in `detail`, which is written to the log (5xx `error!`, otherwise `warn!`).
- **Never leak:**
  - Response bodies contain no original URL or local path.
  - `access_log` records only method, path, the requested profile (`p` or `default`, only if well-formed, auth failures included; via the `LoggedProfile` response extension), status, and elapsed time, never the query string (it carries the token).
- **Security invariants:**
  - Tokens are compared in constant time across all profiles, with no early exit.
  - Profile names are validated.
  - Local providers are canonicalized and must stay under their root.
  - Config parsing uses `deny_unknown_fields`.
  - Validation happens in `Config::parse` at startup, not at request time.
- **YAML:** always use `serde_yaml_ng` and keep key order. Do not use `Value::apply_merge()`; use `expand_merge_keys` instead.
- **State:** a single `Arc<AppState { config, loader }>`. Config is read once.
  - The `Loader` cache is `Mutex<HashMap<Url, CacheEntry>>` and stores body + passthrough headers.
  - Remote bodies on `/provider` are streamed and never cached.
- **Naming:** snake_case. Config keys are kebab-case (`rename_all`). Doc comments cite "design §N".

## Runtime/Tooling Preferences
- Edition 2024 on stable Rust, built with `--locked`. Async is tokio + axum 0.8, with `{param}` path syntax.
- `reqwest` has default features off and uses only `rustls` + `stream`. Do not pull in native-tls/OpenSSL.
- There is no rustfmt/clippy config; the defaults apply.
- CI lives in `.github/workflows/`:
  - `ci.yml` (push to `main` / PRs): `cargo fmt --check`, `cargo clippy --all-targets -D warnings`, `cargo test`. Code must stay `cargo fmt`-clean.
  - `release.yml` (tag `v*`): builds Linux gnu (x86_64/aarch64, on Ubuntu 22.04) and macOS (x86_64/aarch64) tarballs and creates a GitHub Release. The tag must equal `v` + `Cargo.toml` version, otherwise the job fails.
  - `docker.yml`: builds amd64/arm64 images on separate native runners and merges them into `ghcr.io/czbix/subgate`. `main` publishes `edge`; `vX.Y.Z` publishes `X.Y.Z`, `X.Y`, `X` and `latest`; PRs build without pushing.
- `.dockerignore` excludes `*.md`.

## Testing & QA
- **Unit tests:** each module has `#[cfg(test)] mod tests { use super::*; }`, using `#[test]` or `#[tokio::test]`.
  - Pipeline tests use a mock axum upstream with a hit counter. It checks that `merge: false` never fetches `{p}.yml` and that the TTL cache is hit.
- **Integration tests:** build the app in-process with `Config::parse` → `Loader::new` → `router`, listening on `127.0.0.1:0`.
  - The mock upstream serves `/secret/*` and `/remote/*`.
  - Helpers: `spawn`, `start`, `write`, `get_text`.
- **Assert on parsed YAML** (`serde_yaml_ng::Value`). A new path should check:
  - the status code;
  - that the body contains no original URL or path;
  - header passthrough and stripping (for example, `x-internal` must be dropped).
- **Known gaps:** no direct tests for `server.rs`, `error.rs`, or `main.rs` (shutdown); no tests for TTL expiry, concurrency, or upstream timeouts. The symlink traversal test runs on Unix only.
- `cargo test` and `cargo clippy --all-targets` must both be clean before you finish.
