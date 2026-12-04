# Architecture — social-bot

- `language: rust` (ADR 0011), edition 2024, MSRV 1.85.
- Profile: P1, one deployable (`social-bot-serve`) plus one CLI (`social-bot`)
  on a single managed host. No primary database: the data layer is the JSON
  queue, seen ledger, publish audit and media store under `data/`.
- Owner: Atento platform. Phase: production.
- Gate: `cargo xtask verify` (fmt, clippy `-D warnings`, tests, architecture
  rules).

The Python implementation this replaced was removed from the working tree on
2026-12-04. It remains in git history, and [porting.md](porting.md) records the
parity map and the deliberate differences.

## Modules

| Crate | Owns | Must not |
|---|---|---|
| `crates/domain` | captions, draft state machine, source parsing, ideas, config model, slot math, Reels rules, caption lint | do I/O, read the clock or environment, know a platform |
| `crates/store` | config file loading, queue/seen/audit persistence, media files, feed cache | know a platform or render HTML |
| `crates/destinations` | `Publisher` / `AccountReader` traits, Facebook Graph adapter, LinkedIn gateway adapter, registry | be imported by the pure crates |
| `crates/web` | pure HTML renderers and the design-system stylesheet | do I/O, import a destination package |
| `crates/pipeline` | scan, caption edits, approval, publishing, queue ordering, status | write SQL or HTML |
| `apps/api` | Axum composition root, routes, schedulers, health/metrics; binary `social-bot-serve` | contain business rules |
| `apps/cli` | the `social-bot` command surface | contain business rules |
| `xtask` | the one gate and the architecture checks | ship in a release artifact |

## Boundaries

- The dependency direction is `apps → pipeline → {store, destinations, domain}`
  and `apps → web`; `web` depends on `domain` for typed data, never on
  `destinations`.
- A platform is reached only through `crates/destinations/src/registry.rs`; no
  `facebook`/`linkedin` import exists outside that crate.
- The domain crate is pure: no filesystem, network, clock or environment. The
  gate fails the build if it gains one.
- The `data/` tree is an on-disk contract shared with the historical build:
  `queue.json`, `seen.json`, `published.jsonl`, `state.json`, `latest.json`.

## Known deviations

- No PostgreSQL/SQLx: the source system keeps its state in JSON files, and the
  port preserves that on-disk contract.
- Scheduling window minutes use an FNV-1a seed over `YYYY-MM-DD|slot` instead of
  Python's `random.Random`; the choice is stable across restarts, but not the
  same minute Python would pick for the same day.
- Client-side HTML scripts are carried as static strings; the server-rendered
  markup is the contract.
- `data/feed/latest.json` stores the typed `FeedItem` array; the reader also
  accepts the legacy raw Graph shape.
- `/health` adds a `status_failed` issue kind when the status snapshot cannot be
  read, instead of reporting an unknown state as healthy.
- **Per-destination sends are first class**: `Pipeline::publish_draft_to` and
  `publish_scheduled_for` target one platform, so a `/queue` platform button and
  a per-destination slot never send the other one.
- **CLI schedule flags are not wired.** `serve` accepts `--refresh-at`,
  `--scan-at`, `--publish-at`, `--boot-refresh` and `--boot-scan` for parity but
  warns; the service reads the scan/posting schedule from `config.yaml` and uses
  fixed refresh slots (`DEFAULT_REFRESH_TIMES`). Use the config (or edit the
  defaults in `apps/api/src/state.rs`).
- **`post --private`** overrides `publish.private` for one CLI send.
- **`audit_id`** is a timestamp plus a process counter instead of
  `uuid.uuid4().hex`; it is still unique per send and stored the same way.
- **`styleframe.html` is a snapshot.** The generated design preview was a
  developer artifact of the Python build and is no longer regenerated; the Rust
  web tests enforce the design contracts directly.
- **Host tooling** (`scripts/open-site.sh`) lives outside the workspace and is
  not part of the service contract. The former Python live-upload smoke helper
  was retired with the port; the Rust publish tests and `blog attach-video` /
  `blog publish` cover the same path.
