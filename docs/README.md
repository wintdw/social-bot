# social-bot docs

Operator and contributor documentation. Start here, then follow the link for
your task.

- **[architecture.md](architecture.md)** — crate map, boundaries, and the
  deliberate deviations from the original Python build.
- **[content-pipeline.md](content-pipeline.md)** — the source → caption → review
  → publish workflow, its state machine, endpoints, and how to extend it.
- **[operations.md](operations.md)** — running, deploying, schedules, data
  layout, troubleshooting.
- **[development.md](development.md)** — setup, gate, conventions, and how to
  add a command / config key / source / destination / UI component.
- **[porting.md](porting.md)** — the Python → Rust parity map and the deliberate
  behavior differences (historical; the Python tree is no longer in the
  working tree).
- **[design/design-system.md](design/design-system.md)** — the operator UI's
  tokens, components, and rules; read before changing markup or the stylesheet.
  `design/styleframe.html` is a snapshot of the UI from before the Rust port.
- **[voices/](voices/)** — reference briefs for the register of a post: one file
  per voice (`technical` / `essay` / `announcement` / `funny` / `natural`), each
  a brief and a set of verbatim human samples. The app does not read them; use
  them when you write in Claude.
- **[image-styles/](image-styles/)** — how a post's image may be drawn:
  `diagram.md` (the HTML5 explainer plate) and `illustration.md` (a crafted
  `anatomy` isometric figure, used selectively).

`AGENTS.md` (repo root) is the short brief; these docs are the detail.

## Where to work

| You want to… | Work in |
|---|---|
| Add or change a CLI command / flag | `apps/cli/src/main.rs` |
| Change `whoami` / `feed` / `refresh` (account utilities) | the `AccountReader` trait in `crates/destinations/src/base.rs`, the platform implementation (`crates/destinations/src/facebook/reader.rs`), and `apps/cli`; tests beside those modules |
| Change the direct `post` command (raw status/link/photo) | `Publisher::direct_post` / `describe_direct` in `crates/destinations/src/base.rs` and `crates/destinations/src/facebook/publisher.rs`, plus `apps/cli` |
| Add a config key (default + validation) | `crates/domain/src/config.rs` (model, defaults, validation), `crates/store/src/config.rs` (file loading), `config.yaml` |
| Add a source type / feed parser | `crates/domain/src/source.rs` (parse + `parse_source`), `crates/pipeline/src/pipeline.rs:scan_sources`, `crates/pipeline/src/source_client.rs` |
| Change how original posts are seeded (the idea themes) | `crates/domain/src/ideas.rs` (parse/slug) + `pipeline.rs` (`queue_ideas`) + `apps/cli` (`blog add-idea` / `blog topics`) + the `ideas` block in `config.yaml` |
| Change how a source is fetched (HTTP/retries) | `crates/pipeline/src/source_client.rs` |
| Change the Draft model, states, or persistence | `crates/domain/src/drafts.rs`, `crates/store/src/drafts_store.rs` |
| Change scan / caption / publish orchestration | `crates/pipeline/src/pipeline.rs` |
| Change the post queue order (manual ordering) | the **Post queue** tab's queue panel in `crates/web/src/dashboard_html.rs` (`render_queue`, `queue_panel`, `queue_row`) + `pipeline.rs` (`queue_key`, `set_queue_order`, `move_in_queue`) + `Draft::queue_order` in `drafts.rs` |
| Change the AI-tell checks shown on /review (advisory lint) | `crates/domain/src/caption_lint.rs` |
| Change the screenshot step for a plate | `crates/pipeline/src/browser_shot.rs`. Plates themselves are HTML5 files in `data/review/plates/` (not in git) |
| Attach / validate / publish a video (Reel or feed video) | `crates/pipeline/src/pipeline.rs` (`attach_video` / `set_video_mode` / `detach_video`, the Facebook-only routing guard), `crates/domain/src/video_spec.rs` (Reels limits via host `ffprobe`), `crates/store/src/media.rs` (the `/videos/` store), `crates/destinations/src/facebook/api.rs` (`create_video_post`, `start_reel_upload` / `upload_reel` / `finish_reel`) |
| Draw a post's illustration with the `anatomy` skill | `docs/image-styles/illustration.md` (operator/agent-drawn; the PNG lands in the served `/images/` store) |
| Add a social destination (LinkedIn, …) | a new module under `crates/destinations/src/`, registered in `crates/destinations/src/registry.rs` |
| Change one platform's publishing / transport / feed | `crates/destinations/src/<name>/` (facebook: `api.rs`, `publisher.rs`, `reader.rs`, `feed.rs`) |
| Change the review UI (HTML) | `crates/web/src/draft_html.rs` |
| Change the dashboard / published / status pages | `crates/web/src/dashboard_html.rs` |
| Change the shared nav, layout, or stylesheet | `crates/web/src/ui.rs`, then `docs/design/design-system.md` |
| Change the design contracts | the `mod tests` in `crates/web/src/ui.rs` |
| Change web routes / JSON API / schedule loops | `apps/api/src/routes.rs`, `apps/api/src/state.rs`, `apps/api/src/schedule.rs` |
| Change the page-feed dashboard | `crates/destinations/src/facebook/feed.rs`, `crates/web/src/feed_html.rs`, `reader.rs` |
| Change how a caption's row title is derived (the hook under the masthead) | `crates/domain/src/caption.rs` |
| Change Graph API calls | `crates/destinations/src/facebook/api.rs` |
| Change the deploy image / container | `Dockerfile`, `docker-compose.yml` |
| Update the guide agents read first | `AGENTS.md` |

## Design spine (read before editing)

1. **The domain is pure.** `crates/domain` never does I/O, never reads the
   clock or the environment, and never names a platform. Parsing and model code
   (`caption`, `source`, `drafts`, `config`, `schedule`, `video_spec`,
   `caption_lint`) is unit-testable with no sockets. `cargo xtask arch` enforces
   this.
2. **Platform logic is isolated.** Everything that talks to a platform lives in
   `crates/destinations`; the core (pipeline, CLI, API, web) reaches it only
   through `registry.rs` and the `AccountReader` / `Publisher` traits. Adding
   LinkedIn means a new module, not edits to the pipeline; account utilities
   (`whoami`, `feed`, `refresh`, direct `post`) use the same seam.
3. **Orchestration is thin and explicit.** `crates/pipeline` wires pure code +
   I/O together, and `crates/store` is the only place that reads/writes the
   `data/` files. `crates/web` renders typed data and does no I/O.
4. **Nothing posts without a human approval.** The service scheduler refreshes
   the feed and scans sources into drafts; its posting loop (`publish.post_at`)
   only ever posts drafts a person already approved on `/review/{id}`. It never
   approves or touches `extracted`/`ai_draft` drafts. `publish.post_at: []`
   disables timed posting entirely.
5. **No database and no model calls.** State is the JSON queue, seen ledger,
   audit log and media store under `data/`. HTTP uses `reqwest`; XML uses
   `quick-xml`; HTML parsing uses `scraper`. There is no LLM or retrieval
   dependency: captions are written by hand in Claude.
6. **The operator UI is one system.** `crates/web/src/ui.rs` owns the
   stylesheet, the nav, and the `layout`/`badge`/`notice_html` primitives; page
   modules return fragments only. The tokens, components, and rules are in
   [design/design-system.md](design/design-system.md), enforced by the
   design-system tests in `ui.rs`.
