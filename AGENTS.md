# AGENTS.md — CodexBar

## Search online

Always use web search to support your statements. Good sources are:

GitHub (Issues, PR's Releases, Changelogs)
Reddit
Microsoft Developer Documentation
Social Media.

## Repository automation

Keep the normal CI workflow and the required Codex review integration; Copilot does not review in this org.
Do not install autonomous issue processing, scheduled audit, or PR promotion
workflows without an explicit maintainer request.

Main requires the CI checks in [the versioned ruleset](.github/rulesets/main.json).
Approving reviews are not required. The merge owner must verify a clean Codex
review of the exact current head and resolve every review conversation through
[the merge policy](docs/merge-policy.md), including conditional Package checks,
before a guarded merge. Codex review is enforced by this process, not a GitHub
approval or status requirement. Never bypass the ruleset or admin enforcement.

## Quality Gates

The Rust app (`crates/`) is the product. All changes must pass these gates before merge. The pre-commit hook runs 1, 2
and 4; the `rust` CI job runs 1 to 4 on Windows, macOS and Ubuntu:

1. **Format** — `cargo fmt --all --check` clean
2. **Lint** — `cargo clippy --workspace --all-targets --locked -- -D warnings` clean
3. **Production binary** — `cargo check -p codexbar-app --bin codexbar --locked` clean. Lint and tests build with
   gpui-kit's `test-support` feature; this builds the binary as it ships, without it.
4. **Tests** — `cargo test --workspace --locked` all green

The other required checks in [the ruleset](.github/rulesets/main.json) run only in CI:

- **`rust-metrics`** — Rust coverage and per-function CRAP must not regress against the base revision
  ([docs/RUST_TEST_METRICS.md](docs/RUST_TEST_METRICS.md)).
- **`rust-mutations`** — mutation qualification of the domain, provider and persistence assertions
  ([docs/RUST_MUTATION_TESTING.md](docs/RUST_MUTATION_TESTING.md)).
- **`security-scan`** — secret and Miasma scans plus a locked Rust advisory scan
  ([docs/RUST_DEPENDENCY_SECURITY.md](docs/RUST_DEPENDENCY_SECURITY.md)).
- **`build`** — Markdown lint (`npm run lint:md`), the npm audit, and the CI workflow and Copilot Metrics script tests.

There is no single local command for every gate.

## Project Structure

```text
Cargo.toml                # Workspace; members are crates/*
crates/
  codexbar-core/          # Models, metrics, alerts, layout, formatting
  codexbar-providers/     # One module per provider, HTTP and OAuth helpers; tests/ holds integration tests
  codexbar-store/         # Settings, credentials, snapshots, usage history
  codexbar-app/           # GPUI dashboard and tray host (binary `codexbar`)
  codexbar-metrics/       # Build-time tooling for the rust-metrics gate; never shipped
scripts/                  # CI, security, metrics and maintenance scripts; their tests are in scripts/tests/
```

## Rust Conventions

- Edition 2024; `rust-toolchain.toml` selects stable with rustfmt and clippy
- Lints come from `[workspace.lints]` in the root `Cargo.toml`; each crate opts in with `[lints] workspace = true`
- Keep Clippy clean with `-D warnings`; fix the cause rather than suppressing the lint
- Add shared dependencies to `[workspace.dependencies]` in the root `Cargo.toml`

## Testing

- Unit tests sit beside the code in `#[cfg(test)] mod tests`; cross-module provider tests go in
  `crates/codexbar-providers/tests/`
- Name tests in snake_case after the behavior they prove (`codex_results_keep_their_id_and_metric_keys`)
- Cover both success and failure paths for providers, with recorded responses under the crate's `fixtures/`
- UI tests are headless: real views in in-process GPUI test windows (`crates/codexbar-app/src/ui_tests.rs`). Never
  open desktop windows, send OS input or change focus in a test
- Tests must not read the real user profile, credentials or environment; give each test its own temporary folder

## Git

- Conventional commits: `feat:`, `fix:`, `refactor:`, `test:`, `docs:`
- One logical change per commit
- No merge conflict markers committed
