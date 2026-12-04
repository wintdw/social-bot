# AGENTS.md — social-bot

Guidance for agents and humans working on this project. Read before touching
code or running anything.

## What this project is

A Rust service that reads and writes a **Facebook Page through the official
Graph API** — no browser anywhere — and runs a source → caption → review →
publish pipeline. `social-bot` (CLI) validates the token, lists pages, reads the
page feed, posts status/link/photo/video content, scans source feeds into
drafts, and manages the approved post queue. `social-bot-serve` is the
long-lived operator UI (Axum) plus the refresh/scan/posting schedulers.

The Python implementation that this replaced was removed from the working tree
on 2026-12-04; it remains in git history and `docs/porting.md` records the
parity mapping and deliberate differences. Do not reintroduce a second
implementation.

**Detailed docs live in `docs/`** — read `docs/README.md` first (module map +
"where to work"), then `content-pipeline.md`, `operations.md`, `development.md`,
and `architecture.md`.

## Architecture

```
apps/
├── cli/src/main.rs     # social-bot: every CLI command; thin, calls the pipeline
└── api/                # social-bot-serve
    ├── src/lib.rs      # Axum composition root (build/router)
    ├── src/routes.rs   # HTTP pages + JSON routes
    ├── src/state.rs    # AppState, Backend/Views adapters, health/metrics
    └── src/schedule.rs # refresh/scan/posting/token loops
crates/
├── domain/src/         # pure: no I/O, no clock, no platform, no environment
│   ├── caption.rs      # masthead, hook title, post_text (link + hashtags)
│   ├── caption_lint.rs # advisory AI-tell checks (no auto-edit)
│   ├── source.rs       # sitemap / RSS / Atom / JSON-LD index parsing
│   ├── ideas.rs        # idea-topics parsing + title slug
│   ├── drafts.rs       # Draft, State, VideoMode, PostRecord, state machine
│   ├── config.rs       # Config model, defaults, validation, token resolution
│   ├── schedule.rs     # HH:MM slots, windows, due/next helpers
│   └── video_spec.rs   # Reels limits (pure rules)
├── store/src/          # config loading, JSON persistence, media files
│   ├── config.rs       # config.yaml + credentials.yaml merge
│   ├── drafts_store.rs # queue + seen ledgers, atomic writes
│   ├── audit.rs        # published.jsonl
│   ├── feed_cache.rs   # latest.{json,html}
│   ├── media.rs        # image/video store, the bytes a post uploads
│   └── seen.rs
├── destinations/src/   # the only platform-coupled code
│   ├── base.rs         # Publisher / AccountReader contracts
│   ├── registry.rs     # PUBLISHERS / READERS, publisher_for(), reader_for()
│   ├── facebook/       # api.rs (Graph client), publisher.rs, reader.rs, feed.rs
│   └── linkedin/       # publisher.rs (linkin-bot POST /post gateway), status.rs
├── web/src/            # pure HTML renderers
│   ├── ui.rs           # stylesheet, nav, layout, badge, notice, favicon
│   ├── draft_html.rs   # /review queue + draft detail
│   ├── dashboard_html.rs # /, /queue, /publish, /status
│   └── feed_html.rs    # the page-feed fragment
└── pipeline/src/       # orchestration
    ├── pipeline.rs     # scan, edits, approval, publishing, queue ordering, status
    ├── source_client.rs # urllib/reqwest source fetcher, retries
    └── browser_shot.rs # host Chromium screenshot for plates
xtask/src/main.rs       # cargo xtask verify | arch (the one gate)
```

Flow: `social_bot_store::config::load` merges `config.yaml` and
`credentials.yaml` over the domain defaults → each destination's token resolves
(`--token` > `SOCIAL_BOT_<NAME>_TOKEN` > `SOCIAL_BOT_TOKEN` > `credentials.yaml`)
→ `crates/destinations` talks to `https://graph.facebook.com/<version>/<path>` →
`crates/web` renders pages from typed data → `apps/api` serves them and runs the
schedulers. The core (pipeline, CLI, API, web) reaches a platform only through
`destinations/src/registry.rs` — no `facebook`/`linkedin` import outside
`crates/destinations`.

`social-bot-serve` flow: `main` builds a `Pipeline`, `social_bot_api::build`
composes the Axum router, and `schedule::spawn` starts the loops. The refresh
loop calls the configured account reader's `refresh()` at `07:00`/`19:00`
(`DEFAULT_REFRESH_TIMES` in `apps/api/src/state.rs`), the scan loop calls
`pipeline.scan_sources` at `blog.scan_at` slots, and the posting loop calls
`pipeline.publish_scheduled` at the union of `publish.post_at` /
`publish.destination_post_at` slots, following any slot that actually posted
with a feed refresh. The operator UI is five HTML pages sharing the `ui.rs`
nav: `/` (dashboard — controls, counts, scheduler state, cached feed), `/review`
(queue + detail page), `/queue` (post queue ordering + **Post approved now**),
`/publish` (audit log), and `/status`, plus the generated brand icon at
`/favicon.svg` (`/favicon.ico` redirects there). Scheduling helpers are pure so
tests need no network.

Content pipeline flow: `scan_sources` fetches each `sources[]` feed
(`source_client.rs`), parses it (`domain/src/source.rs`), and queues unseen items
as `EXTRACTED` drafts under `data/review/` (dedupe via `seen.json`); it runs on
the `blog.scan_at` schedule, on `POST /scan`, or via `blog scan`. Images need
nothing from the pipeline: a post uses its source article's own cover, or the
operator draws one — an HTML5 plate screenshotted to PNG (see **Drawn plates**
below), or, selectively, an illustration with the `anatomy` skill.

Captions are written **by the operator in Claude**. The operator pastes the
caption on `/review/{id}`; saving a non-empty caption moves the draft
`extracted -> ai_draft`, and a human approves it there, which either posts
immediately through a `destinations/` publisher adapter or — when
`publish.post_at` slots are configured — queues the draft as `APPROVED` for the
posting scheduler. **The app runs no LLM, no rewriter worker, and no retrieval
(RAG).** The scan and refresh loops never post, and the posting loop never
approves: it only posts drafts a human already approved. `publish.post_at: []`
disables timed posting entirely, leaving approval as the only publish path.

**Caption writing uses the `humanizer-vi` skill**
(`.claude/skills/humanizer-vi/SKILL.md`, project-scoped). Load it for any caption
task, to strip AI-sounding patterns before the caption is pasted on
`/review/{id}`. Loading is not enough: review every draft against the skill's
references (`formulaic-prose.md`, `preservation-rules.md`) and fix what they
catch — invented contrasts, dropped qualifiers, claims stronger than the source
— before saving it. It rewrites wording only: facts, numbers, names and the
series masthead stay unchanged, and no engagement bait is added. The operator
still reads, approves and posts.

**Idea seeds (`ideas`, not `sources[]`) are the other input.** A `sources[]`
entry is a feed to repost; an `ideas.topics_file` line is a *system*
(Elasticsearch, ClickHouse, Loki, MySQL, …) the operator writes an **original**
Atento post about. The app never fetches docs and never generates ideas: the
operator drafts an angle in Claude and queues it with `blog add-idea`, which
lands as an `EXTRACTED` draft with `source: atento-original`, no URL and no
source image — then follows the ordinary caption + human approval.

## Hard-won facts

- **Graph API v27.0** is current (released 2026-11-04); the repo pins **v26.0**
  deliberately until the v27 changelog is reviewed. Meta supports the current
  version plus two previous majors, so v26 remains supported.
  `destinations.facebook.api_version` is configurable and pinned in
  `config.yaml`.
- The token is the whole auth story. It is **never in code or committed
  config**: passed via `SOCIAL_BOT_TOKEN` (global) /
  `SOCIAL_BOT_<NAME>_TOKEN`, `--token`, or `credentials.yaml` under
  `destinations.<name>.token` (git-ignored; template
  `credentials.example.yaml`). Required permissions: `pages_read_engagement`
  (feed), `pages_manage_posts` (post), `pages_show_list` (`whoami` page list).
  It expires — OAuth errors mean "mint a fresh one".
- The feed's `type` field is **deprecated** — asking for it returns
  `(#12) deprecate_post_aggregated_fields_for_attachement ... v3.3 and higher`.
  `FEED_FIELDS` requests `status_type` instead (e.g. `added_photos`,
  `mobile_status_update`); don't add `type` back. See
  `crates/destinations/src/facebook/feed.rs`.
- Feed `created_time` uses ISO-8601 with a **colon-less** offset (`+0000`);
  `parse_fb_datetime` inserts the colon before parsing. `Z` is also accepted.
  Never "fix" this by naive string slicing.
- The Atento blog (`atento.vn/blog`) is Next.js and publishes **no RSS/Atom
  feed and no WordPress API**, and its `sitemap.xml` currently omits the blog
  posts entirely. The default source is therefore type `index`: it reads the
  listing page's JSON-LD `ItemList` (structured data, not CSS scraping) and
  dedupes on the **slug** — the site's dates are inconsistent, so never
  order/dedupe by date. `sitemap` and `rss` source types exist for other feeds.
  The host is intermittently flaky (504s), hence the retry/backoff in
  `source_client.rs`.
- **A scan has no date window of its own — only `blog.max_scan`.** It queues the
  newest unseen items, so a feed exposing more entries than one scan takes
  (martinfowler's Atom is a 30-entry window against a cap of 12) is walked back
  another batch every scan: the draft count climbs daily long after the first
  run. `blog.max_age_days` (90 in `config.yaml`, `0` = off) is the window,
  applied **before** the cap so old entries can't consume the batch. A
  `published` date the scanner can't parse is kept, not dropped — an `index`
  item has none until enrichment, and an undated post can't be shown old.
- **Idea seeds are a separate input from `sources[]`.** A source is a feed to
  *repost* (URL, fetch, author credit); an idea is a *system to write about*
  (`ideas.topics_file`), and the post is **original**. Nothing is fetched and
  nothing generates ideas: the operator writes each one in Claude and queues it
  by hand with `blog add-idea`. Ideas dedupe by title slug against
  `data/ideas/seen.json`, carry no `url` and no source image, so no
  source-credit line and no "đọc đầy đủ tại comment" CTA apply.
- **The source link rides the post body, on every destination — nothing is
  commented.** `Draft::post_text` closes the caption with the link through
  `caption::link_in_post` (the standard closing "Đọc bài gốc đầy đủ tại
  comment." becomes `Bài gốc: <url>`), then appends the hashtag block, so the
  posted text is caption → link → hashtags and the link cannot go missing on its
  own. A closing line that only *asks* for a comment ("Để lại comment nhé") is
  left alone and the link line follows it. Nov 2026: linkin-bot's comment path
  broke for weeks while every post still looked sent, and Facebook's
  first-comment dance needed Graph to propagate first, so both moved the link
  into the post — do **not** reintroduce a comment step (`GraphApi::add_comment`
  and the gateway's `comment` field are gone). An idea draft has no `url`, so
  nothing is appended.
- **The post record carries only the send** (`post_id`, `permalink`,
  `posted_at`, `private`). The old first-comment outcome (`commented`/
  `comment_error`) was removed with the comment step; audit rows written before
  Nov 2026 may still carry those keys, and nothing reads them.
- **Photo posts upload the image bytes** (a multipart `source` part); they are
  never a `url` for Graph to fetch — a remote host may not serve the file to
  Graph at all. Images live locally under the served `/images/` dir
  (`media::save`), and a remote source cover is downloaded *here*
  (`media::load`) before upload. See `crates/store/src/media.rs`.
- `blog localize-images` copies a still-remote non-source image into the store
  (`media::load` → `media::save`) and repoints the draft, so `/review` shows it
  again. It never renders, and it leaves a source's own cover alone (its remote
  URL is what keeps `image_is_generated` unambiguous). Idempotent — local images
  are skipped.
- **Drawn plates are HTML5, screenshotted to PNG.** A plate is a static HTML
  page (CSS, and inline SVG where a shape needs it), written by hand for one
  post and kept in `data/review/plates/` (git-ignored, like the rest of
  `data/`). No JavaScript: the screenshot is taken as the page loads, so a
  script could be captured half-drawn. `pipeline::browser_shot::html_to_png`
  screenshots it to the PNG the draft points at (Graph only accepts raster),
  through the host's Chromium (`SOCIAL_BOT_CHROMIUM`, else the Playwright cache,
  else `chromium` on PATH). The renderer runs on the **host**, never in the
  container. A missing browser never blocks anything; the draft just keeps its
  existing image. Nothing is shared between plates: each post gets its own
  layout drawn from its own content.
- **The source image is kept as `Draft.source_image`** (written at scan, never
  written by drawing), so a replaced image can always be undone:
  `pipeline.restore_source_image` puts the post's own picture back and the
  **Restore source image** button on `/review/{id}` (`POST
  /review/{id}/restore-image`) offers it whenever `image_is_generated` is true —
  exact via `source_image`, and for a draft scanned before it was recorded, by
  recognising a locally stored path (`/images/...`). A draft with no stored
  original gets one by re-reading the source page once (as scan enrichment does)
  and keeping it. The restore never touches the caption.
- **Video is opt-in per post, and a video post is Facebook only.**
  `Draft.video` (empty on every ordinary post) holds a local `/videos/<id>.<ext>`
  file; `blog attach-video <draft-id> <file> [--mode reel|post]` copies a
  **host-rendered** clip (hyperframes composition → MP4; the project stays out
  of git) into the served `data/review/videos/`, `blog detach-video` removes it.
  The **routing invariant is Facebook-only, by construction**: `attach_video`
  sets `destinations = video_names()` (registry: publishers with
  `supports_video`; LinkedIn declares `false`), `edit_draft` refuses another
  platform, the `/review` picker offers none, `backfill_destinations` skips
  video drafts, and `publish_draft` refuses an unsupported destination instead
  of silently sending text.
- **A clip's placement is a per-post content choice: a feed video or a Reel.**
  `Draft.video_mode` is `post` (default: an ordinary video post in the page
  feed) or `reel` (the Reels tab) — Reels reach poorly on this page, so a feed
  video is the default; the operator picks per post on `/review/{id}` (the
  **Publish video as** chips), with `blog attach-video --mode post` /
  `blog video-mode <id> post`, or through `pipeline.set_video_mode`, which
  switches it right up to the send. The clip is checked against the Reels limits
  only for a Reel (`domain/src/video_spec.rs`, host `ffprobe`: 3–90s, 24–60fps,
  ≥540px short side, 9:16–16:9, h264/hevc/vp9/av1) — at attach and again when a
  draft is switched *to* a Reel, since a feed clip may be long or landscape; a
  missing ffprobe warns but never blocks. A video post has no such limits.
- **A clip's audio is rendered by the composition, not added after attach.** A
  hyperframes composition may carry an `<audio class="clip" src=…>` bed; the
  renderer muxes it into the MP4 (measured with `npx hyperframes audio <file>
  --json`: onsets, integrated LUFS, true peak). The bed itself is built on the
  host: `~/.local/bin/musicgen` renders MusicGen (`facebook/musicgen-small`,
  CPU) from a mood prompt, `--long` stitching 30 s takes; `ffmpeg` then loops it
  to the cut and lays the handful of SFX in. MusicGen needs no API key and no
  network after the first model download, so a video can be scored offline.
- **A Reel publishes through `/{page}/video_reels`; a feed video through
  `/{page}/videos`.** A Reel uses the three-step session (start → POST bytes to
  `rupload.facebook.com` → finish), because a reel-ified `/videos` upload on
  this page ignored aspect ratio, returns no `post_id`, and has no draft state.
  Finishing with `video_state=DRAFT` is the video `publish.private`;
  `PUBLISHED` otherwise. One Reel is **one post** — it shows in the feed
  (`status_type: added_video`) and the Reels tab, so never post it twice.
  Permalink is `https://www.facebook.com/reel/<video-id>/`, and `post_id` comes
  back bare, so the composite `<page-id>_<post-id>` is the feed post id (the bare
  id gives a misleading "singular statuses API is deprecated" error). A video
  post with `video_mode = post` is instead **one multipart POST** of the clip to
  `/{page}/videos` (`published=false` when private); it returns only the video
  id, so the composite `<page-id>_<video-id>` is the feed post id and the
  permalink is `https://www.facebook.com/<page-id>/videos/<video-id>/`. The
  clip's description is `Draft::post_text`, so a video post carries its source
  link the same way a photo or status post does.
- **Every caption opens with a series masthead** from `publish.mastheads`
  (config.yaml: `[Học cùng Atento]`, `[Đọc báo cùng Atento]`, `[Mỗi ngày 1 kiến
  thức mới]`) on its own line, before the hook — the recognition cue a new
  reader learns. The label is a **content judgment, not a source default**, so
  the operator picks it when writing the caption. `blog masthead` backfills
  `publish.mastheads.default` onto captions that have none and never replaces a
  chosen label. It lives in `domain/src/caption.rs`, so the review preview, the
  character count, and the posted text all agree (a human can still edit it out
  on `/review/{id}`).
- **A platform's post-body cap is part of the contract, not a surprise at
  send.** A `Publisher` declares `max_text_chars` (LinkedIn: 3000, counted on
  the posted text — caption + link + hashtags; 0 means no cap), and three things
  read it: the review page's character count shows `N / cap` and turns the pill
  red past it, `pipeline.approve_draft` **refuses approval** of a draft whose
  text overflows a selected destination (trim N, or untick the platform), and
  the LinkedIn adapter refuses the same body locally before calling the gateway.
  Regression (Dec 2026): a 3076-character Netflix caption passed review,
  Facebook posted it on the 19th, and every LinkedIn slot after that failed with
  a gateway `502 "post text is 3076 chars (LinkedIn max 3000)"` — a content
  error that looked like a retryable outage and kept `/health` at 503.
  `publish.caption_max_chars` (1800) is the softer writing budget shown as a
  warning while composing; approval is only blocked at the hard destination cap.
- **A Facebook post has no title field**, so a post's title can only be the
  caption's leading line: the **hook under the series masthead** (the masthead is
  a standing label, not a title). Every feed row and every review row is titled
  that way, falling back to the caption's own first line when there is no
  masthead, to the source's title while a draft is still unwritten, and to a
  neutral `(no text — … post)` placeholder for a bare photo — so rows read
  consistently whatever the post's provenance. Since the Graph API cannot edit
  an already-published post, consistency comes from the renderer, including for
  posts already live. That one rule lives in `domain/src/caption.rs`
  (`split_title` / `display_title` / `leading_masthead`); the masthead itself
  rides along as a pill in the row, and `/review/{id}` keeps the source's own
  title in its Source rail as provenance.
- Feed error bodies are JSON `{"error": {code, message, type, ...}}`;
  `ApiError::from_payload` decodes them, including non-JSON/HTTP-only failures.
- Page post ids come back as `"<page_id>_<post_id>"`; the underscore form is
  the public permalink (`https://www.facebook.com/<page_id>_<post_id>`).
- Unpublished posts: `published=false` works on both `POST /{page}/feed` and
  `POST /{page}/photos` (verified live — the object exists for admins but is
  absent from the public `/feed` and `/photos` edges). An unpublished *photo*
  upload returns only the photo `id`, no `post_id`, because no feed story is
  created — so `permalink` is legitimately empty; don't treat that as an error.
  `publish.private: true` turns this on globally for testing the pipeline.
- **Timed posting posts only what a human approved.** `publish.post_at` is a
  list of container-local `HH:MM` slots (or window `HH:MM-HH:MM` entries — the
  scheduler then fires once that day at a random time inside the window, seeded
  by date+slot so it stays stable across restarts); `social-bot-serve` runs a
  posting loop (`pipeline.publish_scheduled`) that, at each slot, posts in-state
  `approved` drafts in **queue order** (see the next bullet), up to
  `publish.post_per_slot` per slot, and only if `publish.interval_days` (a
  minimum gap between *scheduled* public posts, 0 = off) has elapsed. It never
  approves, or touches `extracted`/`ai_draft` drafts. `publish.post_at: []`
  (the built-in default) disables the loop; the same drain is available on
  demand via `POST /publish/run` and `blog publish` — those two are still the
  *machine* draining the queue, so they obey the interval and count toward it.
  Because a private send deliberately leaves the draft in the queue,
  `publish_scheduled` also skips a draft already sent privately that day
  (otherwise it would re-post every slot).
- **A slot only fires on its own day — never a stale one.** The posting loop
  sleeps until the **union** of every destination's slots (`post_times`), then
  asks which are due. A destination's slot is due only if its occurrence is
  *today* (`state::due_slot`; `current_slot` is the refresh/scan variant and
  does fall back to yesterday) **and** it differs from that destination's marker
  in `state["post_slot"]`. The loop **seeds those markers at startup**
  (`{name: due_slot(slots)}`) and they are **persisted in `data/state.json`**
  (`post.slot`, written after every post run), so a restart can neither re-fire
  a slot that already ran today nor fire a slot that passed before it started.
  Regression (Oct 2026): a 14:25 LinkedIn wake also fired **Facebook**, logging
  `scheduled 2026-10-13 20:12 facebook` — Facebook's *previous-day* slot,
  because `current_slot` returned the most recent occurrence from any day and
  the empty `post_slot` map let it through. Never replace `due_slot` with
  `current_slot` in the poster loop, and never drop the startup seeding.
- **The interval paces the machine, never a person.** `publish.interval_days`
  is about the unattended poster, so a **manual** send — a draft's **Post now**
  on `/review/{id}`, or a platform button on `/queue`; the routes call
  `publish_draft(..., manual: true)` — is outside it in both directions: it is
  never refused by the gate and it never paces the gap (its audit record carries
  `"manual": true`, which `last_public_post_date` skips exactly like
  `"private": true`). A hand-made post used to block the whole queue for the
  rest of the interval day, which read as "the bot refuses my own post". The
  drain (`publish_scheduled`) leaves `manual` false, so only it is paced.
- **Approval is reversible until the send goes out.** `Draft::unapprove` /
  `pipeline.unapprove_draft` / `POST /review/{id}/unapprove` (the
  **Unapprove** button on `/review/{id}`) return an `approved` draft to
  `ai_draft`, so `scheduled_queue` no longer lists it and the poster skips it,
  while it stays on `/review` for another pass. It is a bare state change —
  never posts, never touches the caption — and it drops the draft's manual
  `queue_order`, so a later re-approval lands at the end of the queue. It is
  refused once any destination has a *public* post (a send cannot be undone); a
  private send still un-approves. This is the escape hatch for a draft approved
  by mistake or queued too early — the alternative, `reject`, throws the draft
  away.
- **The "next up" shown to operators must be the draft that actually posts.**
  `pipeline.scheduled_queue` (posting order) is the one ordering the poster
  drains; `status()` derives `publish.next_draft` from the same rule (and
  `publish.approved` / `publish.interval_remaining`). The dashboard **Next post**
  card, the `/status` **Post schedule** line, and `GET /api/status` all render
  that, so don't re-derive "next" anywhere else.
- **Posting order is `queue_key`, not a plain FIFO.** A draft with a manual
  `Draft.queue_order` (≥ 1) sorts first, ranked ascending; drafts with none
  (`0`) keep the default oldest-source-first order and follow the ranked block —
  so with nothing ranked it is exactly the old FIFO, and this is the *only*
  ordering the poster uses. Operators set it on the **Post queue** tab's queue
  panel (drag a row, or its Top / Up / Down buttons) or via `blog queue` /
  `blog move`. `set_queue_order` renumbers the whole queue `1..N`; a subset is
  accepted (a drag leaves the rows it did not touch put); `reset_queue_order`
  clears it. Reordering is **approved-only**, never approves/posts, and
  `publish.post_per_slot` / `interval_days` still gate sends — order changes
  *which* draft goes next, never *whether* a slot fires. Don't add a second
  ordering rule, and don't put ordering controls back on `/review`;
  `list_drafts`/`sort_drafts` are display-only.
- **The post queue lives on its own tab, `/queue` (nav: Post queue, after
  Review queue).** It renders `pipeline.scheduled_queue` — the poster's own list
  — so row #1 is exactly the draft that posts next, and it is marked **Next to
  post**. The reorder routes are `POST /queue/order` (drag, JSON),
  `/queue/reset`, and `/queue/{id}/move`; a move redirects back to
  `/queue#post-queue`. `/review/{id}` shows no queue panel and `/review` has no
  queue-order sort — `/queue` is the only place the order is set.
- **A scheduled wake is not a post.** The posting loop wakes at every
  `publish.post_at` slot, but the interval gate makes it skip the ones before the
  gap elapses — so the next *wake* is usually **not** the next *post*. The post
  runtime's `next` is the wake; its `next_post` (`next_post_at`) is the first
  slot that can actually send. The dashboard **Next post** card and `/review`
  render `next_post`; the **Post schedule** row keeps the raw wake. Never show a
  wake as if it were a post time.
- **The service is one binary with no optional extras.** `social-bot-serve`
  serves the UI and schedules on plain HTTP; there is no `[server]` extra to
  install. Docker publishes **`0.0.0.0:8083`** because the TLS/basic-auth
  reverse proxy for `social.atento.vn` runs on another host and reaches this
  machine over the LAN; a loopback bind returns 502 through that proxy. Keep
  8083 firewalled to the proxy/VPN — it is unauthenticated. Sibling bots use
  8080/8081/8082.
- **A scheduler run that returns is not a success, and "last run ok" is a
  health claim.** `post_ok` is `not errors`, and the same issue list feeds
  `health_view` in `apps/api/src/state.rs`: `/health` answers **503** with
  `issues`, `/metrics` exports `social_bot_health_ok` and
  `social_bot_issue{kind=...}`, and the dashboard **Needs attention** /
  `/status` **Health** panels render it. The issue kinds are a monitoring
  contract (the blackbox probe and the dashboards consume them):
  `token_invalid`, `token_check_stale`, `refresh_failed`, `refresh_stale`,
  `scan_failed`, `scan_stale`, `post_failed`, `linkedin_gateway_down`,
  `linkedin_session_dead`, `posting_silent`, and `status_failed` (the status
  snapshot could not be read — never guess "ok"). `/ready` is the path
  Prometheus's blackbox `http_2xx` probe watches, so it carries `pipeline_ok`
  too: any active issue answers 503 and raises the existing **HTTP probe
  failing** alert (no separate Grafana rule). `/live` stays a pure liveness
  probe. The last post outcome is persisted in `data/state.json` so a deploy
  cannot clear a failure.

## Guardrails (do not silently weaken)

- **Official API only.** Do not add browser/login automation or HTML scraping
  of facebook.com to reach personal accounts, groups, or other people's data —
  it violates Meta ToS and defeats the point of this project.
- `post` never sends anything without either an explicit `--dry-run` pass or
  real content (`--message` and/or `--photo`). Keep `--dry-run` available and
  documented.
- `publish.private: true` (config.yaml) makes every approval a **real but
  unpublished** Graph post (`published=false`) — visible to page admins only.
  It is not a dry run. Private sends are audited with `"private": true`, leave
  the draft in the review queue, and are excluded from `publish.interval_days`;
  only a *public* send records a `posts[<destination>]` entry, and the draft
  turns `posted` only once **every** target has one. Flip it to `false` to post
  publicly. A **manual** send (a draft's **Post now**, a `/queue` platform
  button) is the other kind outside the interval — audited with
  `"manual": true` and neither gated nor counted by it — but unlike a private
  send it *does* consume the destination, exactly like a scheduled one.
- API posts must stay within Facebook platform policies (no engagement bait,
  spam, inauthentic behavior). The content pipeline keeps its human review
  step: `scan_sources` only queues drafts, a caption is only written by hand,
  and nothing publishes except what a human approved on `/review/{id}` — either
  immediately ("Post now") or by queueing it for a scheduled slot ("Approve &
  schedule"). The posting scheduler may only post drafts already in state
  `approved`; never wire an approval or an `ai_draft` into it.
- Source scanning fetches only the configured official feeds (sitemap / RSS) —
  no HTML scraping. Stay within each site's robots.txt and rate limits; fetch
  politely (timeouts + bounded retries).
- **Idea seeds never fetch and never post.** The `ideas` block lists *systems*
  (not feeds). `blog add-idea` queues the operator's own idea as an `EXTRACTED`
  draft; the app never scrapes the systems' docs. Like a scan, an idea only
  ever reaches `EXTRACTED`, and only a human approval moves it on.

## UI design system (do not weaken)

The operator UI is one system. Read `docs/design/design-system.md` before
changing any markup or the stylesheet.

- All styling lives in `crates/web/src/ui.rs` (`CSS` plus the `layout` /
  `nav_html` / `badge` / `notice_html` / `favicon_svg` primitives). Page modules
  (`draft_html.rs`, `dashboard_html.rs`, `feed_html.rs`) render **fragments
  only**: no `<style>`, no `style="…"` attribute, no colour or size literals.
  Add a class to `CSS` instead of styling a page.
- Compose from the shared components and tokens (`.panel`, `.stack`, `.cols`,
  `.cmdbar`, `.btn`, `.badge`, `.pill`, `.qrow`, `.stepper`, `.dot`, …). Never
  invent a class without adding its rule to `CSS`.
- Keep the semantics: the accent is reserved for the primary action and the
  focused stage; state is carried by colour **and** a dot **and** a label; every
  control stays at least 44px tall; every page returns through `layout()`.
- The favicon is generated, not drawn by hand: `ui::favicon_svg` renders the
  nav's brand mark (accent tile + letter) and reads `--accent` / `--accent-fg`
  straight from the stylesheet — light and dark — so the tab icon can never
  drift from the tokens. `layout()` links it at `/favicon.svg`; `apps/api`
  serves it (and redirects `/favicon.ico` there). Never hard-code the icon's
  colours.
- After any UI change, run `cargo test -p social-bot-web` (the design-system
  contracts live in `crates/web/src/ui.rs`). They fail on an undefined token, a
  class with no rule, a badge state with no colour, or malformed markup — never
  weaken, skip, or delete those tests.
- `docs/design/styleframe.html` is a **snapshot** of the UI generated before the
  Rust port. It is kept as a visual reference and is not regenerated; the Rust
  renderers and tests are the source of truth.

## Testing

```sh
cargo test --workspace                                    # unit + integration, no network
cargo clippy --workspace --all-targets --all-features -- -D warnings
cargo fmt --all                                           # --check to verify
cargo xtask verify                                        # fmt + clippy + tests + arch
```

Tests cover config defaults/deep-merge/validation, token precedence, Graph
URL/error-payload handling, feed timestamp parsing, markdown + HTML rendering,
the refresh cache writer, source parsing (sitemap/RSS/Atom/JSON-LD index), the
draft model/persistence (incl. per-destination post records and the legacy-field
migration), the destination registry + publisher adapters, the scan/caption/
publish pipeline (stubbed clients), the scheduled drain (`publish_scheduled`,
`approve_draft`), the Chromium screenshot (`browser_shot`), the operator pages
(`ui` / `draft_html` / `dashboard_html`), and the design-system contracts
(undefined tokens, unstyled classes, badge coverage). Live calls are manual:
`whoami` first, then `feed --limit 3`, then `blog scan` (queues drafts, no token
needed), then `post --dry-run` before the first real post.

The deployed UI (`https://social.atento.vn/`, reverse proxy on 192.168.1.250 →
this host's LAN address at :8083) sits behind HTTP basic auth at the proxy. To poke it with agent-browser, run
`scripts/open-site.sh [url]`: it reads `site.user` / `site.password` from the
git-ignored `credentials.yaml` and hands them to agent-browser with
`set credentials` before navigating. (agent-browser's auth vault is form-based:
`auth login` waits for a login form and fails an HTTP challenge, so
`set credentials` is the supported path.) The binaries are baked into the Docker
image and only `data/`, `config.yaml`, `docs/` and `credentials.yaml` are
bind-mounted, so a code change needs `docker compose up -d --build` to appear
there.
