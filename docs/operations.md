# Operations

How to run, deploy, and debug social-bot.

## Setup

```sh
cargo build --release                          # social-bot + social-bot-serve
cp credentials.example.yaml credentials.yaml   # put the Page token in it (git-ignored)
```

Token resolution, per destination: `--token` > `SOCIAL_BOT_<NAME>_TOKEN` >
`SOCIAL_BOT_TOKEN` (global fallback) > `credentials.yaml`
(`destinations.<name>.token`). It is never in code or committed config. Config
resolution: `config.yaml` at the project root (or `--config`), with a
`credentials.yaml` next to it merged last.

## Run locally

```sh
cargo run -p social-bot-cli -- whoami                     # token + manageable pages
cargo run -p social-bot-cli -- feed --limit 5
cargo run -p social-bot-cli -- blog scan                  # queue new drafts (no token needed)
cargo run -p social-bot-cli -- blog publish --dry-run     # post the approved queue (needs a token)
cargo run -p social-bot-api                               # dashboard + review UI + schedulers
cargo run -p social-bot-cli -- post --dry-run --message "…"  # then drop --dry-run to post
```

`social-bot-serve` reads `SOCIAL_BOT_HOME` (default: the current directory) and
`SOCIAL_BOT_BIND` (default: `127.0.0.1:8083`). `social-bot serve --host … --port …`
execs the sibling binary with that bind address.

**Schedules come from the service and the config, not the CLI.** The refresh
loop runs at `07:00` and `19:00` (`DEFAULT_REFRESH_TIMES` in
`apps/api/src/state.rs`); the source scan reads `blog.scan_at` (`06:00` in
`config.yaml`); the posting loop reads `publish.post_at` /
`publish.destination_post_at` (a slot may be a fixed `HH:MM` or a window
`HH:MM-HH:MM`). The CLI accepts `--refresh-at`, `--scan-at`, `--publish-at`,
`--boot-refresh` and `--boot-scan` for parity but **warns that they are not
wired**: use `config.yaml` (or edit the defaults in `state.rs`) instead. There
is deliberately no boot publish: posting never starts on startup. A posting run
that actually sent something also refreshes the feed cache, so the new post is
on the dashboard without waiting for the next refresh.

Timed posting can be paused from the dashboard (**Pause posting**) or
`POST /publish/pause`, and resumed the same way. The pause is persisted, so a
redeploy keeps the hold; it only stops the *scheduler* — **Post approved now**
and `blog publish` still send.

## Order the post queue

The queue drains **oldest first** by default (`publish_scheduled`), but an
operator can override the order. In the service, open the **Post queue** tab
(`/queue`) and use its queue panel: it lists the approved drafts in posting
order, marks the one that goes out next (**Next to post**), and lets you reorder
any row by dragging it or using its **Top / Up / Down** buttons. **Reset order**
clears every manual position.

From the CLI:

```sh
cargo run -p social-bot-cli -- blog queue                    # the approved queue, in posting order
cargo run -p social-bot-cli -- blog move <draft-id> top      # up | down | top | bottom
cargo run -p social-bot-cli -- blog queue --reset            # back to the default oldest-first order
```

Ordering changes only *which* approved draft goes next. It never approves or
posts, and `publish.post_per_slot` / `publish.interval_days` still gate every
send.

## Deploy (Docker)

```sh
docker compose up -d --build
```

`./data` is bind-mounted (state survives rebuilds); `./config.yaml` and
`./credentials.yaml` are mounted read-only. The UI is published on the host at
**`0.0.0.0:8083`** because the reverse proxy for `social.atento.vn` runs on
another machine (192.168.1.250) and connects over the LAN; it terminates TLS
and basic auth. The service endpoints are unauthenticated, so keep 8083 off the
public internet with a host firewall or VPN — a loopback-only bind returns 502
through the proxy.
The container command is `social-bot-serve`; refresh/scan/posting times come
from the mounted `config.yaml` (refresh is fixed at `07:00`/`19:00` in this
build).

The image runs as **uid/gid 1000** (matching a typical host user), so the
bind-mounted `./data` needs no chown. Different host uid? Rebuild with
`--build-arg UID=$(id -u) --build-arg GID=$(id -g)` and
`sudo chown -R $(id -u):$(id -g) data`.

**After any code change, the running container is stale — rebuild:**
```sh
docker compose up -d --build
```
Check what's actually deployed: `curl -s http://127.0.0.1:8083/api/status`.

## Endpoints

See [content-pipeline.md](content-pipeline.md) for the full table. The ones an
operator uses most:

```sh
curl -s  https://<host>/api/status          # full pipeline snapshot
curl -s  https://<host>/health              # pipeline health: 200 clean, 503 with the issue list
curl -s  https://<host>/live                # liveness probe (never touches state)
curl -s -o /dev/null -w '%{http_code}\n' https://<host>/ready   # readiness probe
curl -X POST https://<host>/scan            # scan sources now
curl -X POST https://<host>/publish/run     # post the approved queue now (even while paused)
curl -X POST https://<host>/publish/pause   # pause the posting scheduler (persisted)
curl -X POST https://<host>/publish/resume  # resume it
```

`/live` answers as long as the process is up. `/ready` returns **503** when the
instance should take no traffic — while it is draining on shutdown, if a
scheduler task (refresh, scan, or the posting loop when timed posting is on) has
died, if a state directory is not writable, or if the pipeline health check has
an active issue (`pipeline_ok`). Point a load-balancer/healthcheck at `/live`
for restarts and `/ready` for routing.

**`/health` is the detailed pipeline check.** It answers **200** only when
nothing needs attention, and **503** with an `issues` list otherwise. The same
list feeds the dashboard's **Needs attention** panel, the `/status` **Health**
panel and `/api/status.health`. Its issue kinds are stable: `token_invalid`,
`token_check_stale`, `refresh_failed`, `refresh_stale`, `scan_failed`,
`scan_stale`, `post_failed` (the last drain recorded a per-draft error — it had
been reported as "last run ok" before Nov 2026), `linkedin_gateway_down`,
`linkedin_session_dead`, `posting_silent` (approved drafts wait while no public
post has landed for longer than `interval_days` allows), and `status_failed`
(the status snapshot could not be read).

On the deployed vhost (`https://social.atento.vn`), `/live` and `/ready` are the
only paths that skip nginx's HTTP basic auth, so an external probe can reach
them without the password; `/health`, `/api/status` and the operator pages stay
authenticated. Prometheus probes `https://social.atento.vn/ready` as part of its
`blackbox_http` job, so any active pipeline issue fails that probe and raises
the existing **HTTP probe failing** alert — no separate rule is needed. The
probe payload names the failed check (`pipeline_ok`); the messages stay on
`/health`, which is authenticated.

`/metrics` is scraped over the internal network (`midnight.local.atento.vn:8083`)
rather than through the proxy. It carries the token readout
(`social_bot_token_valid`, `social_bot_token_expires_in_days`,
`social_bot_token_checked_timestamp_seconds`) and the pipeline health families
for dashboards and ad-hoc queries:

| Metric | Meaning |
|---|---|
| `social_bot_health_ok` | 1 when no issue is active, 0 when degraded. |
| `social_bot_issue{kind=...}` | 1 when that issue is active, 0 when it is clear (every kind is always present). |
| `social_bot_run_ok{job="refresh\|scan\|post"}` | 1/0 for that scheduler's last run. |
| `social_bot_run_finished_timestamp_seconds{job=...}` | When it last finished. |
| `social_bot_post_errors` | Drafts that failed in the last posting run. |
| `social_bot_destination_ok{destination=...}` | 1 when that destination can publish. |
| `social_bot_last_public_post_timestamp_seconds` | Age of the newest public post. |

The three token Grafana alerts still read `/metrics`; pipeline issues alert
through the blackbox probe above. Unknown values are omitted, so a stopped
readout reads as NoData, never "fine".

## Lifecycle

On `SIGTERM` (e.g. `docker compose down`, a redeploy), the service marks itself
not-ready, stops accepting new publishes/scans/refreshes (503), waits up to
**330s** for an in-flight publish to finish (a video upload is the slowest
send), then cancels the refresh/scan/posting/token loops. `docker-compose.yml`
sets `stop_grace_period: 390s` so Docker does not kill the process mid-send.
The wait only happens when a post is actually in flight.

## Data layout

| Path | What |
|---|---|
| `data/feed/latest.{json,html}` | Cached page feed (written by `refresh`/the service). |
| `data/review/queue.json` | The review queue. |
| `data/review/seen.json` | Dedupe ledger (`source:slug`). |
| `data/review/images/` | Post images (source covers and drawn plates), served at `/images/`. |
| `data/review/plates/` | Hand-written HTML5 plates, screenshotted to a PNG (not served). |
| `data/review/videos/` | Attached clips, served at `/videos/`. |
| `data/ideas/` | Idea-seed topics plus their dedupe ledger. |
| `data/publish/published.jsonl` | Publish audit log. |
| `data/state.json` | Last refresh/scan run, whether posting is paused, and each destination's last-run posting slot (so a restart neither resumes a pause nor re-fires a slot that already ran). |

Ownership: the container writes as **uid 1000** by default — the same as a
typical host user — so `./data` needs no chown and the CLI run as your host user
can share it. If you rebuilt with a different `UID`, keep `./data` owned by that
same id.

## Troubleshooting

| Symptom | Cause / fix |
|---|---|
| `permission denied` writing `…/queue.json.tmp` | `./data` not writable by the process. Container: `sudo chown -R 1000:1000 data` (or your build-arg `UID:GID`). Run the CLI as the same user that owns `./data`. |
| `blog scan` adds 0 items | Dedupe working — those slugs are in `seen.json`. Normal. To re-import: `sudo rm data/review/seen.json data/review/queue.json` (loses rewrites/approvals too). |
| Source errors (`scan_ok: false`) | The host is flaky (504s). `source_client` retries; re-run `/scan`. Use `curl …/scan` or the **Scan now** button. |
| `/api/status` 404 | Old image — rebuild (`docker compose up -d --build`). |
| OAuth error on post | The Page token expired — check `/status` (validity + expiry), mint a fresh one, update `credentials.yaml`, `whoami` to verify. |
| Approved but nothing shows on the Page | First, the posting schedule: an `approved` draft waits for the next `publish.post_at` slot. Drain it now with **Post approved now** / `POST /publish/run` / `blog publish`, or check `publish.private: true` — a private post is unpublished (page admins only) and stays in the queue. Set `private: false` to post publicly. |
| Approved drafts never post on schedule | The poster is **paused** (dashboard **Pause posting** / `POST /publish/pause`; the **Post schedule** row reads `paused` and **Next post** shows `—`), `publish.post_at` is empty (timed posting off), `publish.enabled: false`, the weekday is in that destination's `publish.destination_skip_days` (LinkedIn skips Sat/Sun — the **Post schedule** row names it, e.g. `linkedin 14:00-14:30 (skips Sat, Sun)`), or `publish.interval_days` hasn't elapsed (a `2` means it skips until two days after the last *scheduled* public post — a manual **Post now** / `/queue` send is never counted, so it can't hold the queue back). The dashboard **Next post** card and the `/status` **Post schedule** line both name the draft (`publish.next_draft`; `publish.interval_remaining` counts the days still to wait), and the **Next post** card's time is the first slot that can actually send — so `in 1 day(s)` means today's wake will be skipped, not that it posts later today. |
| Draft approved by mistake, or queued too early | **Unapprove** on `/review/{id}` (`POST /review/{id}/unapprove`) returns it to `ai_draft`: it leaves the post queue (the poster skips it) but stays on `/review` for another pass, with no caption change. It is refused once a destination has a *public* post (a send cannot be undone); a private test send still un-approves. `reject` is the other exit but throws the draft away. |
| Hashtags missing from a post | Ensure the running image is current (`docker compose up -d --build`). Hashtags are appended to the caption at publish time. |
| Draft stuck `extracted` | No caption yet. Write it in Claude, paste it on `/review/{id}`, and save: saving moves the draft to `ai_draft`, ready to approve. |
| Draft has no image | Expected unless the source post published a cover: use the source cover as-is, or draw an HTML5 plate in `data/review/plates/` and screenshot it to a PNG with `browser_shot`. |
| A plate replaced a post's own cover | **Restore source image** on `/review/{id}` puts the source post's picture back (the caption is untouched); the source image is kept on the draft from scan time, and read back from the source page if the draft predates that. |

## Security

The web endpoints are **unauthenticated**. Anyone who can reach `/review` can
read drafts, and anyone who can `POST /review/{id}/publish` can post to the
Page. The Docker service publishes 8083 on the host so the LAN reverse proxy can
reach it; the service itself is unauthenticated. Restrict 8083 with the host
firewall to the proxy/VPN before exposing the host further, and keep
`credentials.yaml` at mode `0600` — it holds the Page token.

## Guardrails recap

- The scan/refresh loops only refresh and scan, and the posting loop only posts.
  Posting only happens for drafts a human approved: the posting loop posts
  `approved` drafts at the `publish.post_at` slots (or on demand via **Post
  approved now** / `blog publish`). It never approves anything.
  `publish.post_at: []` disables timed posting.
- `publish.enabled: false` disables publishing; `publish.interval_days`
  enforces a minimum gap between *scheduled* public posts (`1` = at most one per
  day). A manual send — a draft's **Post now**, a `/queue` platform button — is
  both exempt from the gate and left out of the count, so a person can always
  post and their post never holds the poster back.
- Posting can be **paused** without changing config: **Pause posting** on the
  dashboard / `POST /publish/pause` (resume with `POST /publish/resume`). It
  stops only the scheduler — an explicit **Post approved now** / `blog publish`
  still sends, and the pause persists across restarts (it lives in
  `data/state.json`).
- `publish.private: true` sends every post **unpublished** (page admins only).
  It is a real Graph write, not a dry run — but it never goes public, it leaves
  the draft in the queue, and it doesn't count toward `interval_days`. This is
  the safe way to exercise the publish path end to end.
- A **manual** send (a draft's **Post now**, a `/queue` platform button) is the
  other kind outside `interval_days`: audited as `"manual": true`, never refused
  by the gate and never counted toward it. Unlike a private send it does consume
  the destination. The drain paths (`Post approved now` / `blog publish`) stay
  paced — they are the machine the interval exists for.
- Keep `--dry-run` working on every publish path.
