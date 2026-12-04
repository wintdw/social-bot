# Porting notes — Python → Rust

The Rust workspace was a behavioral port of the Python package
(`src/social_bot/`). The Python tree was removed from the working tree on
2026-12-04 and remains only in git history; this page is the historical parity
record. The port read the same `config.yaml`, `credentials.yaml` and `data/`
tree, so the two builds could run against the same project during the
migration.

## API mapping

| Python | Rust |
|---|---|
| `config.py` (`load_config`, `resolve_token`, `validate`) | `store::config`, `domain::config` |
| `drafts.py` (`Draft`, states, `post_text`) | `domain::drafts` |
| `caption.py` | `domain::caption` |
| `caption_lint.py` | `domain::caption_lint` |
| `source.py` | `domain::source` |
| `ideas.py` | `domain::ideas` |
| `video_spec.py` (rules) | `domain::video_spec`; `probe()` is `pipeline` (host `ffprobe`) |
| `browser_shot.py` | `pipeline::browser_shot` |
| `media.py` | `store::media` |
| queue / seen / audit / feed-cache persistence | `store::{drafts_store, seen, audit, feed_cache}` |
| `destinations/base.py`, `registry.py` | `destinations::{base, registry}` |
| `destinations/facebook/*` | `destinations::facebook::{api,publisher,reader,feed}` |
| `destinations/linkedin/*` | `destinations::linkedin::{publisher,status}` |
| `draft_pipeline.py` | `pipeline::pipeline` |
| `source_api.py` | `pipeline::source_client` |
| `ui.py`, `draft_html.py`, `dashboard_html.py`, `feed_html.py` | `web::{ui,draft_html,dashboard_html,feed_html}` |
| `web.py` | `apps/api` |
| `cli.py` | `apps/cli` |

## Test mapping

803 Rust tests, organized by the Python suite they came from.

| Crate | Tests | Python source |
|---|---:|---|
| `social-bot-domain` | 100 | `test_caption`, `test_caption_lint`, `test_ideas`, `test_source`, `test_video_spec`, `test_drafts` model |
| `social-bot-store` | 65 | `test_config`, `test_media`, persistence half of `test_drafts`, cache half of `test_refresh` |
| `social-bot-destinations` | 96 | `test_api`, `test_feed`, `test_publishers`, `test_linkedin_status`, `test_refresh`, `test_destinations` |
| `social-bot-web` | 210 | `test_ui`, `test_draft_html`, `test_dashboard_html`, `test_feed_html`, design-system contracts |
| `social-bot-pipeline` | 172 | `test_draft_pipeline` (76 unit + 93 integration) + 3 `browser_shot` |
| `social-bot-api` | 125 | `test_web`, `test_web_routes` |
| `social-bot-cli` | 35 | `test_cli` |

Beyond the ported tests, the port was differentially checked against the Python
build on the real `data/` tree:

- 26 captions for the full lint warning list, 9 `clean_text` inputs, 8 slugs,
  8 topics files and 5 video specs — identical output and order.
- The review list/detail pages and all four dashboard-family page bodies — byte
  identical, except the shared timestamp offset format (fixed) and a queue-row
  class bug the diff caught.
- `status()` counts: 225 drafts / 146 open / 8 approved, 66 published, interval
  1, and the same `next_draft`.
- The post queue: the same 8 draft ids in the same order.
- The favicon, navigation, layout and feed fragment — byte identical.

## Deliberate differences

- **No database.** The source system has no SQL; state stays in the JSON queue,
  seen ledger, audit log and media store. The port keeps those file shapes.
- **Window minutes.** A `HH:MM-HH:MM` slot picks its minute with an FNV-1a hash
  of `YYYY-MM-DD|slot` instead of Python's `random.Random`; it is still stable
  across restarts, but not the same minute as Python for a given day.
- **Diff similarity in the caption lint.** Python's `difflib.SequenceMatcher`
  ratio is replaced by an LCS-based ratio. It flags a superset of Python's
  repeated-hook/closer cases near the 0.72 threshold and never misses one.
- **Unicode width.** Python counts code points; Rust counts `char`s. They agree
  for the text this app handles.
- **XML parsing** matches local names (so a namespaced sitemap and Atom feed are
  accepted even without the namespace declaration); HTML uses HTML5 parsing
  (`scraper`) instead of `html.parser`, which repairs malformed markup slightly
  differently.
- **Feed cache shape.** `latest.json` stores the typed `FeedItem` array; the
  reader also accepts Python's raw Graph objects, so either build can read the
  other's cache. A Python reader of a Rust-written cache loses only the parsed
  `created` field.
- **API surface.** `/api/status` keeps every Python key and adds the runtime
  keys the FastAPI route adds (`generated_at`, `lifecycle`, `health`, `token`,
  `refresh`, `scan`, `post`, `linkedin`). A failed `status()` is a new
  `status_failed` issue (503) rather than a guessed "ok".
- **Per-destination sends** are now first class: `Pipeline::publish_draft_to`
  and `publish_scheduled_for` target one platform, so a `/queue` platform button
  and a per-destination slot never send the other one.
- **CLI `serve`** execs the sibling `social-bot-serve` binary. The `--refresh-at`
  / `--scan-at` / `--publish-at` flags are accepted for parity but the service
  reads the schedule from `config.yaml`; they warn when given.
- **`post --private`** is an added CLI flag that overrides `publish.private` for
  one send. Python has no per-send switch.
- **`DirectPost.published`** defaults to `false`; the CLI sets it explicitly
  (`!private`), so a direct post is public unless asked otherwise.
- **`audit_id`** is a timestamp plus a process counter instead of
  `uuid.uuid4().hex`; it is still unique per send and stored the same way.
- **`ffprobe`** runs through `std::process::Command` inside the synchronous
  `attach_video`/`set_video_mode` (the Python does the same); a missing binary
  warns and never blocks.
- **Page rendering** is a typed function in both builds. Markup, form actions,
  field names and inline scripts are preserved; the route handlers were split
  behind `Backend`/`Views` traits so they can be tested without a network.

## Not ported (host tooling, by decision)

- `styleframe.py` / `scripts/build_styleframe.py`: the generated design preview
  was a developer artifact. The stylesheet itself was ported verbatim into
  `web::ui::CSS`; `docs/design/styleframe.html` is kept as a static snapshot
  and is not regenerated.
- `scripts/open_site.py`: replaced by `scripts/open-site.sh`, a small shell
  bridge that reads the same `site:` block from `credentials.yaml` and drives
  agent-browser.
- `scripts/test_video_upload.py`: the live raw-upload smoke helper was retired
  with the port; the Rust publish tests and the `blog attach-video` /
  `blog publish` path cover the same upload behavior.
- The Python build itself was removed with the port; the parity record here and
  the git history are the reference.

## Preserved quirks

- A scan has no date window of its own: `blog.max_age_days` is applied before
  `blog.max_scan`, an undated item is kept, and a feed exposing more items than
  one batch is walked back one batch per scan.
- `publish.post_at: []` disables timed posting; the poster never approves and
  never touches `extracted`/`ai_draft`.
- A private send leaves the draft queued and does not pace `interval_days`; a
  manual send is neither gated nor counted.
- A slot only fires on its own day; a restart seeds the markers and persists
  them, so a stale slot cannot fire.
- The Graph feed requests `status_type`, never the deprecated `type`; photo
  uploads send bytes, never a URL; a Reel is one post with the composite
  `<page-id>_<post-id>`.
- `unapprove` is refused once a public post exists and drops `queue_order`.

## Verification

```bash
cargo xtask verify
```

The gate ran clean on 2026-12-04:

- `cargo fmt --all --check`
- `cargo clippy --workspace --all-targets --all-features -- -D warnings`
- `cargo test --workspace` — **803 passed, 0 failed**
- `cargo xtask arch` — no unfinished code, no `unsafe`, a pure `crates/domain`,
  no ambient clock or filesystem in the domain.

Live smoke test against the real project tree: `destinations`, `blog topics`,
`blog queue` (same order as Python), `post --dry-run`, and `social-bot-serve`
serving `/live`, `/api/status`, `/health`, `/ready`, `/`, `/review`, `/queue`,
`/status`, `/publish` and `/favicon.svg` (the 503 health status was the real
linkin-bot gateway being down, reported as `linkedin_gateway_down`).
