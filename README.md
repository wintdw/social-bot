# social-bot

A Rust service that runs a **Facebook Page** through Meta's official Graph API —
and a source → caption → review → publish pipeline with a human approval step.
No browser automation, no login scraping: everything goes through official
HTTPS APIs.

Two binaries:

- **`social-bot`** — the command line (`apps/cli`).
- **`social-bot-serve`** — the operator UI (Axum) and the refresh, scan and
  posting schedulers (`apps/api`).

The workspace follows the project's Rust standard (`docs/architecture.md`):
`crates/domain` is pure, `crates/store` owns the files, `crates/destinations` is
the only platform-coupled code, `crates/web` renders HTML, `crates/pipeline`
orchestrates, and `apps/{cli,api}` are thin composition roots. There is no
database and no LLM: state is the JSON queue, ledgers, audit log and media store
under `data/`.

Deeper docs live in [`docs/`](docs/README.md): the
[architecture](docs/architecture.md), the
[content pipeline](docs/content-pipeline.md),
[operations](docs/operations.md), and
[development](docs/development.md).

## Quick start

Requires Rust 1.85+ (edition 2024). Docker is only needed for the service image.

```sh
cargo build --release            # both binaries
cargo xtask verify               # fmt + clippy -D warnings + tests + arch checks
cargo run -p social-bot-cli -- whoami
cargo run -p social-bot-api      # operator UI + schedulers on 127.0.0.1:8083
```

If the toolchain home is read-only on your host, point `CARGO_HOME` at a
writable directory (`CARGO_HOME=/tmp/cargo-home cargo xtask verify`).

## What works today

| Command | What it does |
|---|---|
| `social-bot whoami` | Check the token, list the pages it can manage (need `pages_show_list`). |
| `social-bot feed` | Fetch the page's own feed, newest first, as markdown. |
| `social-bot feed --json` | Same data as raw Graph API JSON. |
| `social-bot feed --limit 20` | Change how many posts are shown. |
| `social-bot post --message "..."` | Post a status update to the page. |
| `social-bot post --message "..." --link https://...` | Post with a link attachment. |
| `social-bot post --photo https://.../pic.jpg` | Publish a photo (the image is downloaded, then uploaded to the page). |
| `social-bot post --message "..." --photo https://.../pic.jpg` | Photo post, `--message` becomes its caption. |
| `social-bot post --dry-run` | Print exactly what would be sent, send nothing. |
| `social-bot refresh` | Fetch the feed and cache it as HTML/JSON under `feed.dir`. |
| `social-bot blog scan` | Scan the configured source feeds and queue new drafts for review (never posts). |
| `social-bot blog topics` | List the idea-seed systems original posts are drawn from (`ideas.topics_file`). |
| `social-bot blog add-idea "<title>"` | Queue one original-post idea you wrote (same caption + approval flow). |
| `social-bot blog publish` | Post the human-approved queue now (add `--dry-run` to preview). |
| `social-bot blog queue` | Show the approved post queue in the order it will post. |
| `social-bot blog move <id> up\|down\|top\|bottom` | Move one approved draft in the post queue. |
| `social-bot blog masthead` | Backfill the series masthead onto captions that have none (never replaces a chosen label). |
| `social-bot blog attach-video <id> <file> [--mode post\|reel]` | Attach a host-rendered clip to one draft (a feed video by default, or a Reel). Facebook only. |
| `social-bot blog detach-video <id>` | Remove a draft's clip; the caption and destination choice are untouched. |
| `social-bot blog video-mode <id> post\|reel` | Switch an attached clip between the page feed and the Reels tab. |
| `social-bot blog localize-images` | Migration: copy generated images that are still remote URLs into the local store (never regenerates). |
| `social-bot blog backfill-destinations` | Migration: union queued drafts onto `publish.destinations` (never removes). |
| `social-bot serve` | Exec `social-bot-serve` with a bind address (the service owns the schedulers). |

Every command takes `--token` (the global override); `feed` and `post` also
take `--page-id` to override the destination's configured account id. The
service refreshes the cached feed and scans source feeds on a schedule, and
posts approved drafts at the `publish.post_at` slots. It **never approves
anything**: a draft must first be approved on `/review` ("Approve & schedule",
or "Post now" to send immediately). `publish.post_at: []` disables timed
posting, leaving approval as the only publish path, and `publish.interval_days`
enforces a minimum gap between *scheduled* public posts (e.g. `2` = one post
every other day); a manual send — a draft's **Post now**, a Post queue platform
button — is exempt from it and doesn't count toward it, so a hand-made post
never blocks the queue.

Photos are published by **uploading the image** (`POST /{page}/photos`, a
multipart `source` part) — the bytes are read from the local image store, or
downloaded first when the draft still points at a remote URL. Graph is never
asked to fetch the image itself: the image generator no longer serves its URLs
anonymously, so a URL photo post fails. `pages_manage_posts` covers it. `--link`
and `--photo` are mutually exclusive.

## Setup

1. **Create a Meta app** at developers.facebook.com (type: Business) and add
   the product *Facebook Login for Business* or open the Graph API Explorer.
2. **Get a Page access token** with these permissions:
   `pages_read_engagement`, `pages_manage_posts`, `pages_show_list`.
   The Graph API Explorer → *Get Page Access Token* is the quickest route;
   the token is scoped to a page you administer.
3. Put the token in `credentials.yaml` — it is git-ignored, so the secret never
   lands in the repo. Copy the template and fill it in:
   ```sh
   cp credentials.example.yaml credentials.yaml
   # edit credentials.yaml:  destinations:
   #                           facebook:
   #                             token: "EAA..."
   ```
   Alternatively export `SOCIAL_BOT_TOKEN='EAA...'` (or the destination-specific
   `SOCIAL_BOT_FACEBOOK_TOKEN`) — the environment overrides the file (handy for
   CI and Docker).
4. Find your page id, then put it in `config.yaml`:
   ```sh
   cargo run -p social-bot-cli -- whoami        # lists "Name (id 123456...) "
   cargo run -p social-bot-cli -- destinations  # which platforms are routed/configured
   # config.yaml:  destinations.facebook.account_id: "123456"
   ```

Local run:

```sh
cargo run -p social-bot-cli -- whoami
cargo run -p social-bot-cli -- feed --limit 5
cargo run -p social-bot-cli -- post --dry-run --message "Hello world"
cargo run -p social-bot-cli -- post --message "Hello world"   # write
cargo run -p social-bot-cli -- post --dry-run --message "Caption" --photo https://example.com/pic.jpg
cargo run -p social-bot-api                                   # dashboard + schedulers
```

`social-bot-serve` reads `SOCIAL_BOT_HOME` (default: the current directory) and
`SOCIAL_BOT_BIND` (default: `127.0.0.1:8083`). `social-bot serve --host … --port …`
execs the sibling binary with that bind address; the schedule flags are accepted
for parity but not wired: the scan and posting schedules come from
`config.yaml`, and refresh uses fixed `07:00`/`19:00` defaults (see
[operations](docs/operations.md)).

## Configuration (config.yaml)

```yaml
destinations:
  facebook:
    base_url: https://graph.facebook.com # override for tests/proxies
    api_version: v26.0                   # pin the version; bump deliberately
    timeout_seconds: 30.0
    account_id: ""                       # the Page id, set from `whoami`
  linkedin:                              # posts via linkin-bot's POST /post gateway
    base_url: http://host.docker.internal:8082
    timeout_seconds: 30.0
    visibility: PUBLIC                   # PUBLIC | CONNECTIONS
feed:
  limit: 10                              # default posts shown by `feed`
  dir: data/feed                         # cache written by `refresh`, served by `serve`
```

`destinations` holds one connection block per platform; `publish.destinations`
selects which of them a new draft is routed to. `social-bot destinations` prints
each one's routed/configured state.

The tokens are secrets and live in `credentials.yaml` (git-ignored), never in
`config.yaml`:

```yaml
destinations:
  facebook:
    token: "EAA..."                      # or export SOCIAL_BOT_TOKEN
  linkedin:
    token: ""                            # not used — the gateway holds the token
```

Resolution order, per destination: `--token` > `SOCIAL_BOT_<NAME>_TOKEN` >
`SOCIAL_BOT_TOKEN` (global fallback) > `credentials.yaml`. A `credentials.yaml`
is read from next to whichever `config.yaml` is in use, so
`--config /path/to/config.yaml` looks for `/path/to/credentials.yaml`.

Meta supports a rolling window of Graph API versions (current and two
previous majors), so `destinations.facebook.api_version` should be bumped
consciously rather than left to rot. **v27.0** is current (released
2026-11-04); this repo stays on **v26.0** until the v27 changelog is reviewed —
both are inside the support window.

## Run with Docker (service mode)

The default deployment is a long-lived container: one operator UI published on
the host at **`0.0.0.0:8083`**, fronted by the TLS + basic-auth reverse proxy
for `social.atento.vn` (that proxy runs on another host and reaches this machine
over the LAN — a loopback bind breaks it). The service itself is
unauthenticated, so keep 8083 off the public internet with a firewall/VPN.
Built-in refresh/scan **and posting** schedules run inside the container — **no
host cron**. The scan loop only queues drafts; the posting loop only posts
drafts a human approved on `/review` (it never approves).
`publish.post_at: []` disables timed posting.

```sh
docker compose up -d --build          # build + start
open http://localhost:8083/           # dashboard: controls + feed + counts
curl localhost:8083/health            # state as JSON
curl -X POST localhost:8083/refresh   # refresh now
open http://localhost:8083/review     # review + approve drafts
docker compose logs -f                # follow refresh/scan runs
```

| Page | What it shows |
|---|---|
| `GET /` | **Dashboard** — refresh/scan controls, open-draft and published counts, scheduler state, the next post (time + which draft), and the cached feed. |
| `GET /review` | **Review queue** — open drafts, newest first (with a **Scan sources now** button). Paged (`?page=`, `?per_page=`, default 20). |
| `GET /review/{id}` | One draft: editable caption + hashtags, Save / Post now / Reject, Approve & schedule when `publish.post_at` is set (and **Unapprove** on a draft already approved), **Restore source image** when a plate replaced the source cover, and **Publish video as** for an attached clip. |
| `GET /queue` | **Post queue** — the approved drafts in the order they will post, the one going out next marked, with drag / Top-Up-Down reorder controls and a **Post approved now** button. |
| `GET /publish` | **Published** — the audit log (public and private sends, with permalinks). |
| `GET /status` | **Status** — sources, drafts by state, publish settings (min interval, days remaining, next up), and scheduler runs. |
| `GET /health` | JSON: pipeline health (200 clean, **503** with an `issues` list), plus last refresh/scan/post results, schedules, next runs, open drafts, lifecycle. |
| `GET /live` | Liveness probe — always `{"status": "alive"}` while the process runs. |
| `GET /ready` | Readiness probe — 200 when serving and the pipeline is healthy, 503 while draining, when a scheduler died, or when the health check has an issue (the blackbox probe path). |
| `GET /videos/{name}` | A locally stored draft clip (Range requests supported, so the review player can seek). |
| `GET /api/status` | JSON snapshot — sources, drafts by state, seen, published, schedules, lifecycle, and the next scheduled post. |
| `POST /refresh` | `{"started": true}`, or `409` if a refresh is already running. |
| `POST /scan` | Scan the sources now; new drafts appear at `/review`. |
| `POST /publish/run` | Post the approved queue now, without waiting for a slot. |
| `POST /publish/pause` / `POST /publish/resume` | Pause or resume the unattended poster (persisted; manual sends still work). |
| `POST /queue/order` / `/queue/reset` / `/queue/{id}/move` | Reorder the approved queue (JSON drag, reset, or one move); never approves or posts. |
| `POST /queue/{id}/publish` | Send one approved draft now to one platform (a manual send). |
| `POST /review/{id}/save` | Save the compose edits (caption, hashtags); never posts. |
| `POST /review/{id}/publish` | Publish on approval (form field `dry_run=1` to preview only; `approve=1` queues the draft for the next slot instead). |
| `POST /review/{id}/unapprove` | Pull an approved draft back out of the queue (back to `ai_draft`); never posts. |
| `POST /review/{id}/reject` | Mark the draft rejected. |
| `POST /review/{id}/restore-image` | Put the source post's own image back, replacing a drawn plate. |

All five pages share the same top navigation, so you can move between them
without editing URLs; `/drafts` redirects to `/review` for old bookmarks.

Refreshes fire at `07:00` and `19:00`, the source scan at `06:00`
(`blog.scan_at`), and approved drafts post in the `19:30-21:00` window
(`publish.post_at` in `config.yaml`) — all **container-local** (compose sets
`TZ=Asia/Ho_Chi_Minh`). A slot may be a fixed `HH:MM` or a window `HH:MM-HH:MM`:
inside a window the scheduler fires once that day at a random time (stable per
day, so restarts don't double-post). `publish.interval_days: 2` then skips the
following day's slot, pacing the page to one post every two days. Edit the
schedules in `config.yaml` (the refresh slots are fixed at `07:00`/`19:00` in
this build). Runs are single-flight (scheduled and manual runs never overlap)
and each slot fires at most once. Nothing posts at startup.

State lives on the host: `./data` (the feed cache) survives rebuilds, and
`./config.yaml` + `./credentials.yaml` are bind-mounted read-only. The image
runs as **uid/gid 1000** by default (matching a typical host user), so the
bind-mounted `./data` needs no chown. Different host uid? Rebuild with
`--build-arg UID=$(id -u) --build-arg GID=$(id -g)` and
`sudo chown -R $(id -u):$(id -g) data`.

## Run with Docker (one-shot CLI)

The same image runs any CLI command with `docker compose run`. The service
runs `social-bot-serve` as PID 1 so `SIGTERM` drains an in-flight post, so name
the CLI binary explicitly for one-shot commands:

```sh
docker compose run --rm --entrypoint social-bot social-bot whoami
docker compose run --rm --entrypoint social-bot social-bot feed --limit 5
docker compose run --rm --entrypoint social-bot social-bot post --dry-run --message "Hi!"
docker compose run --rm --entrypoint social-bot social-bot post --message "Hi!"     # real, public post
docker compose run --rm --entrypoint social-bot social-bot post --photo https://example.com/pic.jpg
```

`config.yaml` and `credentials.yaml` are mounted read-only, so the token never
enters the image and `destinations.facebook.account_id` edits need no rebuild.
`SOCIAL_BOT_TOKEN` overrides the mounted credentials file when set.

## Content pipeline (source feeds → human-approved posts)

Beyond the page feed, the service hosts a draft review workflow. Nothing is ever
auto-posted: every caption is one you write and approve — immediately ("Post now")
or via the posting schedule ("Approve & schedule"). An approval stays reversible
(**Unapprove** on `/review/{id}`) until the post actually goes out, so a draft
queued by mistake can be pulled back.

```
source feeds ── blog scan ──▶ drafts (extracted)
                                  │  write the caption in Claude,
                                  │  paste it on GET /review/{id} and save
                                   ▼  drafts (ai_draft)
                            GET /review/{id}  ── Post now  ──▶ Facebook Page
                                   │                                (destinations in config)
                                   └─ Approve & schedule ──▶ approved ──post_at slot / blog publish──▶
```

Scan for new items (also runs on the service schedule):

```sh
cargo run -p social-bot-cli -- blog scan              # queue new drafts from every source
cargo run -p social-bot-cli -- blog scan --json       # machine-readable summary
cargo run -p social-bot-cli -- blog scan --source atento-blog --limit 5
```

Sources live under `sources:` in `config.yaml`; each is `type: index | sitemap |
rss` (`index` reads a listing page's JSON-LD `ItemList` — Atento's blog publishes
no feed and its sitemap omits posts). New items are enriched from their post
page (title/excerpt/featured image) before landing in the queue, and that image
is kept on the draft as the post's own: a generated image only ever fills a
draft that has none, and **Restore source image** on `/review/{id}` puts the
original back (re-reading the source page if it was never kept). A generated
image is stored locally (`data/review/images/<id>.jpg`) and served back at
`/images/<id>.<ext>`, so the review page shows it *and* the post uploads those
bytes instead of asking Facebook to fetch a remote URL. Drafts with a
still-remote non-source image keep it until you run
`social-bot blog localize-images`, which copies those images into the store
(no rendering).

**Video is opt-in per post, and Facebook only.** Render a clip on the host
(a hyperframes composition), then attach it to one draft:

```sh
cargo run -p social-bot-cli -- blog attach-video <draft-id> clip.mp4            # feed video (default)
cargo run -p social-bot-cli -- blog attach-video <draft-id> clip.mp4 --mode reel
cargo run -p social-bot-cli -- blog video-mode <draft-id> reel                 # switch later
cargo run -p social-bot-cli -- blog detach-video <draft-id>                    # remove it
```

A feed video is an ordinary `/{page}/videos` post; a Reel uses
`/{page}/video_reels` and is checked against Meta's Reels limits (3–90s,
24–60fps, ≥540px short side, 9:16–16:9) with host `ffprobe` before it is
accepted. A missing `ffprobe` only warns. The placement is also switchable on
`/review/{id}` (**Publish video as**), saved with the caption. Attaching a clip
narrows the draft to Facebook by construction — LinkedIn has no video path.
Files live in `data/review/videos/` and are served at `/videos/<name>`.

**Original posts, not just reposts.** Besides `sources:` (feeds to repost),
`ideas:` lists **systems** in a plain file — `data/ideas/topics.md`, one per line
(Elasticsearch, ClickHouse, Loki, MySQL, …), optionally `| <docs url>`. Write an
angle on one of them in Claude, then queue it:

```sh
cargo run -p social-bot-cli -- blog add-idea "Vì sao ClickHouse chọn MergeTree?" --topic "ClickHouse architecture"
```

It lands as an `extracted` draft with `source: atento-original` and no URL, then
follows the ordinary caption + approval flow. The app never fetches or generates
ideas, and `social-bot blog topics` lists the themes.

**Writing captions.** You write each caption in Claude. Paste the caption and
hashtags on `/review/{id}` and save: saving moves the draft to `ai_draft`, ready
to approve. The app makes no model calls and keeps no retrieval index.

State lives under `data/review/`: `queue.json` (the queue) and `seen.json`
(dedupe); the publish audit is `data/publish/published.jsonl`. Set
`publish.enabled: false` for a global kill-switch, `publish.interval_days` for a
minimum gap between *scheduled* public posts (`1` = at most one per day; a manual
**Post now** / `/queue` send is exempt from it and doesn't count toward it), and
`publish.post_at` to the daily slots at which approved drafts post (a slot is
`HH:MM`, or a window `HH:MM-HH:MM`; `[]` disables timed posting). Drain the
approved queue on demand with `blog publish` or `POST /publish/run`.

The queue posts **oldest first** by default, but you can override the order on
the **Post queue** tab (`/queue`): its queue panel lists the approved drafts in
posting order, with the one that goes out next marked, and you reorder by
dragging a row or using its Top / Up / Down buttons. `blog queue` lists the order
and `blog move <id> <direction>` reorders from the CLI. Ordering only changes
*which* approved draft goes next — it never approves or posts.

**Private mode (testing).** `publish.private: true` makes every approval an
**unpublished** post — a real Graph call (`published=false`) that only page
admins can see. Use it to exercise the whole pipeline without going public:
private sends leave the draft in the queue (so you can post it publicly later)
and are recorded in `published.jsonl` with `"private": true`, and they don't
count toward `publish.interval_days`. Set it back to `false` to post publicly.
This is not a dry run — it does create a post object, just an unpublished one.

**Posting by hand.** A draft's **Post now** (and a per-platform button on
`/queue`) is a manual send: it always goes out, and it is recorded with
`"manual": true` and left out of `publish.interval_days` — so posting by hand
never blocks the timer-driven poster, and the interval never refuses you.

The page and endpoint table above is the canonical list; the pipeline-specific
routes (`/scan`, `/publish/run`, `/review/{id}/…`, `/queue/…`) are the ones a
review workflow uses day to day. In `/api/status`, `publish.next_draft` names
the oldest approved draft the poster will send next, `publish.approved` counts
the queue, and `publish.interval_remaining` is the days still to wait.

**Destinations** are pluggable: each platform is a module under
`crates/destinations/src/` and is registered in `destinations/src/registry.rs`.
`facebook` posts straight to the Graph API. `linkedin` posts through
**linkin-bot** (a sibling service that owns the LinkedIn OAuth token) via its
`POST /post` gateway — the caption and, when the draft has one, the image (sent
as base64) — so set `destinations.linkedin.base_url` to that gateway (internal
network, e.g. `http://host.docker.internal:8082`). The source link rides the
**post body** on every destination: `Draft::post_text` closes the caption with
`Bài gốc: <url>` and then the hashtags, so neither platform needs a comment.

`publish.destinations` is only the routing default for **new** drafts. The review
page owns the rest: a destination picker sets one draft's targets, and the action
bar carries **one Post button per pending platform** — so Facebook and LinkedIn
are separate sends, and a post can go to one, the other, or both (in any order).

## Tests

```sh
cargo test --workspace          # unit + integration, no network
cargo clippy --workspace --all-targets --all-features -- -D warnings
cargo fmt --all                 # format in place (--check to verify)
cargo xtask verify              # the gate: fmt + clippy + tests + arch rules
```

`xtask` also enforces the architecture rules: no `todo!`/`unimplemented!`, no
`unsafe`, a pure `crates/domain` (no I/O, clock or environment), and the crate
graph. Tests never touch the network; destination I/O is stubbed behind the
`Publisher` / `AccountReader` traits, and stateful tests use temp directories.

## Notes / hard-won facts (verified Nov 2026)

- Graph API **v27.0** is the current version (released Nov 4, 2026); this repo
  pins **v26.0** until the v27 changelog is reviewed. Both are supported (Meta
  keeps the current version plus two previous majors).
  `GET /{page}/feed` and `POST /{page}/feed` behave as documented at
  developers.facebook.com.
- Feed timestamps come back as ISO-8601 with a colon-less offset (`+0000`);
  `crates/destinations/src/facebook/feed.rs` normalizes that before parsing.
- The feed's `type` field is deprecated on modern Graph versions (error `#12`);
  the client requests `status_type` instead.
- Status posts on pages are immediate. There is no editing/deleting command
  yet — deleted posts stay deleted, so use `--dry-run` first.
- Photo posts go through `POST /{page}/photos` as a **multipart upload** (the
  `source` part holds the bytes); the token needs `pages_manage_posts`. The
  response returns the photo id in `id` and the feed post id in `post_id` — the
  permalink comes from `post_id`.
- Page tokens expire; when a call fails with an OAuth error, mint a fresh one
  in the Explorer and re-export it. `whoami` is the fastest sanity check.
- Unpublished ("private") posts use `published=false` on both `POST
  /{page}/feed` and `POST /{page}/photos`, and are visible to page admins
  only (verified: absent from the public `/feed` and `/photos` edges). The
  photos response for an unpublished upload returns only the photo `id` — no
  `post_id` — because no feed story is created, so there is no public
  permalink.
- Be a good citizen: Facebook platform policies apply to API posts too — no
  engagement bait, spam, or inauthentic content. Posting through the official
  API on pages you administer is the compliant way to run this bot.

`docs/design/styleframe.html` is a snapshot of the operator UI generated before
the Rust port. The Rust gate tests the design contracts directly; the snapshot is
not regenerated.
