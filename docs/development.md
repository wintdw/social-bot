# Development

Conventions and recipes for changing the code. See
[README.md](README.md) for the module map and design spine, and
[architecture.md](architecture.md) for the crate boundaries.

## Setup and the gate

Requires Rust 1.85+ (edition 2024). The workspace is the repository root.

```sh
cargo build                    # debug binaries in target/debug
cargo xtask verify             # fmt + clippy -D warnings + tests + arch rules
cargo test --workspace         # tests only
cargo clippy --workspace --all-targets --all-features -- -D warnings
cargo fmt --all                # format in place (--check to verify)
```

`cargo xtask verify` (`xtask/src/main.rs`) is the one gate. Besides fmt, clippy
and the test suite, `arch` fails on `todo!`/`unimplemented!`, on `unsafe`
(outside the gate itself), on I/O, clock or environment in `crates/domain`, and
on a forbidden dependency in the domain crate.

If the toolchain home is read-only on your host, point `CARGO_HOME` at a
writable directory:

```sh
CARGO_HOME=/tmp/cargo-home cargo xtask verify
```

## Tests

Tests live beside the code (`#[cfg(test)] mod tests`) or under a crate's
`tests/` directory; every ported behavior keeps a test named after the Python
test it replaced (see [porting.md](porting.md)). They never touch the network.

- Pure parsing gets fixture strings (XML/HTML/JSON) in `crates/domain`.
- I/O is stubbed behind the `Publisher` / `AccountReader` traits and the
  `Pipeline` seams; tests pass fake clients instead of opening sockets.
- Stateful code uses `tempfile` for a scratch project tree, then points the
  store's `Paths` at it.
- Schedule helpers (`crates/domain/src/schedule.rs`,
  `apps/api/src/schedule.rs`) are pure and tested with fixed timestamps.
- The Axum routes are tested through the `Backend` / `Views` traits, so no live
  server is needed.

## Style

- No comments unless the logic isn't self-evident; match the surrounding style.
- Keep crates as boundaries: `domain` stays pure, `store` owns files,
  `destinations` owns platforms, `web` owns markup, `pipeline` owns
  orchestration, `apps/*` only compose.
- Closed error enums at library boundaries (`thiserror`), lowercase messages
  with no trailing period; `anyhow` only in binaries.
- No `unwrap`/`expect` outside tests and `main`; no `unsafe` (the workspace
  lints forbid both).
- Add config defaults and validation in `crates/domain/src/config.rs` and
  document new keys in `config.yaml` with a comment. The file loader lives in
  `crates/store/src/config.rs`.
- `cargo fmt` is the style source of truth. Land formatting changes as their own
  pass, not mixed into a feature diff.

## UI and the design system

The operator UI is one system, not per-page styling. `crates/web/src/ui.rs`
owns the stylesheet, the nav, and the `layout`/`badge`/`notice_html` primitives;
page modules return fragments only and hand them to `layout()`. Read
[design/design-system.md](design/design-system.md) before changing any markup.

- Never put CSS in a page module or an inline `style="…"` in markup — add a
  class to `ui::CSS` and reuse the existing tokens.
- Compose from the shared components (`.panel`, `.stack`, `.cols`, `.cmdbar`,
  `.btn`, `.badge`, `.pill`, `.qrow`, `.stepper`, …).
- Keep the semantics: the accent is reserved for the primary action and the
  focused stage, state is carried by colour **and** a dot **and** a label, and
  every control stays at least 44px tall.

## Recipe: change the UI

1. Change `ui::CSS`, `ui.rs`'s primitives, or the relevant page renderer.
2. Run `cargo test -p social-bot-web` — the design tests live in `ui.rs` and
   fail on an unstyled class, an undefined token, a malformed fragment, or a
   forbidden inline style.
3. If you add a component, cover it in the tests as well as in the page.

`docs/design/styleframe.html` is a snapshot generated before the Rust port; it
is not regenerated. The Rust renderers and their tests are the source of truth.

## Recipe: add a CLI command

1. Add a `clap` subcommand in `apps/cli/src/main.rs` (`#[derive(Subcommand)]`)
   and dispatch it from `main`.
2. Keep it thin: parse flags, call the `Pipeline` (or a destination), print the
   result. Put the logic in the relevant crate, not the CLI.
3. Map failures to exit codes (`CliError`): usage/config → 2, transport/API/
   source/write failure → 1.
4. Add parser/usage tests in the existing `mod tests` in `main.rs`.

## Recipe: add a config key

1. Add it to the model and defaults in `crates/domain/src/config.rs`, with a
   validation branch if it can be malformed.
2. Add the example to `config.yaml` with a comment. The loader and the
   credentials merge are in `crates/store/src/config.rs`.
3. Cover both the default and the rejection in the config tests.

## Recipe: add a source type

1. Write a `parse_<type>(...) -> Vec<Item>` in `crates/domain/src/source.rs`
   (pure; strip tags through the shared clean-text helper).
2. Dispatch it in `parse_source` and allow the type in config validation.
3. Fetching is unchanged — `crates/pipeline/src/source_client.rs` returns text.
4. Test it in `source.rs` with a fixture string.

## Recipe: add a destination

Everything platform-specific lives in one module; the core never changes.

1. Create `crates/destinations/src/<name>/` with a `Publisher` implementation
   (`base.rs`): set `name`, `label`, `max_text_chars`, `supports_video`,
   implement `describe(draft)` and `publish(draft) -> PublishResult`, and
   override `validate_config` / `configured` if it has its own config schema.
   A platform that can also read its account feed implements `AccountReader`
   (`account`, `fetch_feed`, and — when it can — `identity`, `accounts`,
   `feed_markdown`, `refresh`, `cached_feed`, `feed_section`). A platform that
   supports the CLI `post` utility sets `supports_direct` and implements
   `direct_post` / `describe_direct`.
2. Register it in `crates/destinations/src/registry.rs` (`PUBLISHERS`; add a
   `READERS` entry too if it can read an account feed).
3. Add its defaults block in `crates/domain/src/config.rs` and the
   `credentials.example.yaml` entry. Routing is `publish.destinations` in
   `config.yaml`; validation accepts any registered name automatically.
4. Test the field mapping in the destination module with a fake transport;
   cover registry/config behavior too.
5. `linkedin/publisher.rs` shows the delegate shape: it holds no token and
   calls linkin-bot's `POST /post` gateway (text + optional image as base64)
   instead of the platform API. A destination that talks to the platform
   directly needs its own OAuth (LinkedIn: `w_member_social` for a profile,
   partner approval for a company page, and `POST
   https://api.linkedin.com/rest/posts`).

## Recipe: add a route or a scheduled loop

1. Add the handler in `apps/api/src/routes.rs`, the data it needs through
   `AppState` (`apps/api/src/state.rs`), and render through `crates/web`.
   Mirror `/refresh` for fire-and-forget jobs (409 when busy) and
   `/scan`/`/publish/run` for the browser-vs-JSON response pattern.
2. A new scheduled loop belongs in `apps/api/src/schedule.rs` beside the
   refresh/scanner/posting/token loops, keyed on a pure `HH:MM` helper plus the
   persisted slot marker. The poster uses `due_slot` (today only) plus the
   per-destination marker, so a wake for one destination never fires another's
   slot — even yesterday's.
3. Keep the pure slot math in `crates/domain/src/schedule.rs` and test it with
   fixed times; the loop only sleeps, calls, and records.

## Exit codes

`0` success · `1` network/Graph/source/write failure · `2` usage/config error.
Each command returns the code; `main` never lets an exception traceback escape.

## Live checks before shipping

1. `cargo xtask verify`.
2. `cargo run -p social-bot-cli -- blog scan` (or `curl -X POST …/scan`) →
   drafts appear.
3. `curl -s …/api/status` → counts look right.
4. `cargo run -p social-bot-api` → `/review/{id}` renders; **Save** persists
   edits, and the Preview panel shows the exact text that would post.
5. `publish.private: true` makes the real approve an **unpublished** post, so
   you can exercise the whole publish path (Graph call, audit, redirect) without
   going public.
6. Timed posting: approve a draft (**Approve & schedule**), then either wait for
   a `publish.post_at` slot or hit `POST /publish/run` / `blog publish`. Confirm
   exactly one audit record and the expected state (`posted` publicly; the draft
   stays `approved` after a private send, and a second run the same day skips
   it). **Unapprove** on the same page pulls a queued draft back out (it returns
   to `ai_draft`), so one approved by mistake can be recovered before the slot.
7. Only then a real public approve — and only deliberately.

The deployed container runs the binaries baked into the image; after a code
change rebuild it with `docker compose up -d --build`.
