//! The content pipeline: scan, caption edits, human approval and publishing.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use chrono::{DateTime, Local, NaiveDate, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use social_bot_destinations::base::Publisher;
use social_bot_destinations::registry;
use social_bot_domain::caption::display_title;
use social_bot_domain::caption_lint::lint_caption;
use social_bot_domain::config::{Config, SourceConfig, parse_skip_day};
use social_bot_domain::drafts::{
    AI_DRAFT, APPROVED, Draft, EXTRACTED, State, VideoMode, now_iso, parse_when,
};
use social_bot_domain::ideas::{self, Topic};
use social_bot_domain::source::{self, Item};
use social_bot_domain::video_spec::{VideoSpec, problems as reel_limit_problems};
use social_bot_store::{Paths, audit, drafts_store, media, seen};

use crate::source_client::{self, SourceError};

/// States still being written (not approved yet).
const OPEN_STATES: &[State] = &[State::Extracted, State::AiDraft];
/// States shown on the review queue; approved drafts stay until they post.
const REVIEW_STATES: &[State] = &[State::Extracted, State::AiDraft, State::Approved];
/// The scheduler's queue: drafts a human approved, waiting for a slot.
const SCHEDULED_STATES: &[State] = &[State::Approved];
/// Every state the status snapshot counts.
const ALL_STATES: &[State] = &[
    State::Extracted,
    State::AiDraft,
    State::Approved,
    State::Posted,
    State::Rejected,
];

/// A pipeline operation failed.
#[derive(Debug, thiserror::Error)]
pub enum PipelineError {
    /// The queue, ledger or audit could not be read or written.
    #[error(transparent)]
    Store(#[from] social_bot_store::StoreError),
    /// A draft rule refused the operation.
    #[error(transparent)]
    Domain(#[from] social_bot_domain::DomainError),
    /// A destination refused or failed.
    #[error(transparent)]
    Destination(#[from] social_bot_destinations::DestinationError),
    /// A media file could not be stored or read.
    #[error(transparent)]
    Media(#[from] social_bot_store::media::MediaError),
    /// A source could not be fetched or parsed.
    #[error("{0}")]
    Source(String),
    /// The requested draft does not exist.
    #[error("no draft {0:?}")]
    NotFound(String),
    /// The operation is not valid in the current configuration or state.
    #[error("{0}")]
    Refused(String),
}

/// The result of one scan across every configured source.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScanResult {
    /// New drafts queued.
    pub queued: usize,
    /// Items already seen.
    pub seen: usize,
    /// Per-source failures.
    pub errors: Vec<serde_json::Value>,
}

/// The result of sending one draft.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PublishOutcome {
    /// One result per destination that accepted the post.
    pub results: Vec<social_bot_destinations::base::PublishResult>,
    /// Per-destination failures.
    pub errors: Vec<(String, String)>,
    /// Whether the send was unpublished.
    pub private: bool,
}

/// The result of a scheduled drain.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ScheduledOutcome {
    /// Sends accepted (one per destination, so a draft targeting two counts twice).
    pub posted: usize,
    /// Per-destination failures.
    pub errors: Vec<(String, String)>,
    /// Drafts deliberately skipped, with the reason.
    pub skipped: Vec<(String, String)>,
    /// One result per accepted send.
    pub results: Vec<social_bot_destinations::base::PublishResult>,
}

/// Editable draft fields; `None` leaves the current value alone.
#[derive(Debug, Clone, Default)]
pub struct EditRequest {
    /// The caption.
    pub caption: Option<String>,
    /// The hashtag block, as raw text or entries.
    pub hashtags: Option<String>,
    /// The CTA line.
    pub cta: Option<String>,
    /// The commentary line.
    pub commentary: Option<String>,
    /// The target destinations.
    pub destinations: Option<Vec<String>>,
    /// The image URL.
    pub image: Option<String>,
    /// The video placement.
    pub video_mode: Option<social_bot_domain::drafts::VideoMode>,
    /// The source title.
    pub title: Option<String>,
    /// Record the caption as an AI draft.
    pub mark_written: bool,
}

/// The published-state snapshot rendered by the dashboard and `/api/status`.
pub type StatusSnapshot = serde_json::Value;

/// The pipeline bound to one project root and one configuration.
#[derive(Debug, Clone)]
pub struct Pipeline {
    /// Data paths.
    pub paths: Paths,
    /// The resolved configuration.
    pub config: Config,
    /// Network and host-tool stand-ins, compiled only into tests.
    #[cfg(test)]
    seams: TestSeams,
}

impl Pipeline {
    /// Bind the pipeline to a root and config.
    #[must_use]
    pub fn new(paths: Paths, config: Config) -> Self {
        Self {
            paths,
            config,
            #[cfg(test)]
            seams: TestSeams::default(),
        }
    }

    /// The project root.
    #[must_use]
    pub fn root(&self) -> PathBuf {
        self.paths.root.clone()
    }

    // -- paths and queue I/O ----------------------------------------------

    fn queue_path(&self) -> PathBuf {
        self.paths.queue_path(&self.config)
    }

    fn seen_path(&self) -> PathBuf {
        self.paths.seen_path(&self.config)
    }

    fn published_path(&self) -> PathBuf {
        self.paths.published_path(&self.config)
    }

    fn state_path(&self) -> PathBuf {
        let review = self.paths.review_dir(&self.config);
        let parent = review
            .parent()
            .map_or_else(|| review.clone(), Path::to_path_buf);
        parent.join("state.json")
    }

    fn ideas_seen_path(&self) -> PathBuf {
        self.paths
            .ideas_dir(&self.config)
            .join(&self.config.ideas.seen_name)
    }

    fn topics_path(&self) -> PathBuf {
        self.paths.resolve(&self.config.ideas.topics_file)
    }

    fn load_drafts(&self) -> Result<Vec<Draft>, PipelineError> {
        Ok(drafts_store::load(&self.queue_path())?)
    }

    fn save_drafts(&self, drafts: &[Draft]) -> Result<(), PipelineError> {
        Ok(drafts_store::save(&self.queue_path(), drafts)?)
    }

    fn load_seen(&self) -> Result<BTreeSet<String>, PipelineError> {
        Ok(seen::load(&self.seen_path())?)
    }

    fn load_idea_seen(&self) -> BTreeSet<String> {
        seen::load(&self.ideas_seen_path()).unwrap_or_default()
    }

    fn save_idea_seen(&self, ids: &BTreeSet<String>) -> Result<(), PipelineError> {
        Ok(seen::save(&self.ideas_seen_path(), ids)?)
    }

    // -- reading the queue -------------------------------------------------

    /// Load every draft, newest first.
    ///
    /// # Errors
    /// Returns [`PipelineError`] when the queue cannot be read.
    pub fn list_drafts(&self, states: Option<&[State]>) -> Result<Vec<Draft>, PipelineError> {
        let mut drafts = self.load_drafts()?;
        if let Some(states) = states {
            drafts.retain(|draft| states.contains(&draft.state));
        }
        drafts.sort_by_key(|draft| std::cmp::Reverse(sort_key(draft)));
        Ok(drafts)
    }

    /// The poster's own ordered queue of approved drafts.
    ///
    /// # Errors
    /// Returns [`PipelineError`] when the queue cannot be read.
    pub fn scheduled_queue(&self) -> Result<Vec<Draft>, PipelineError> {
        Ok(queue_first(pending_queue(&self.load_drafts()?)))
    }

    /// One draft by id.
    ///
    /// # Errors
    /// Returns [`PipelineError`] when the queue cannot be read.
    pub fn get_draft(&self, id: &str) -> Result<Option<Draft>, PipelineError> {
        Ok(self.load_drafts()?.into_iter().find(|draft| draft.id == id))
    }

    /// Save a caption and other edits.
    ///
    /// # Errors
    /// Returns [`PipelineError`] when the draft does not exist or the save fails.
    pub fn edit_draft(&self, id: &str, request: &EditRequest) -> Result<Draft, PipelineError> {
        let mut drafts = self.load_drafts()?;
        let index = drafts
            .iter()
            .position(|draft| draft.id == id)
            .ok_or_else(|| PipelineError::NotFound(id.to_string()))?;

        if let Some(mode) = request.video_mode {
            self.apply_video_mode(&mut drafts[index], mode)?;
        }
        if let Some(destinations) = &request.destinations {
            let unknown: Vec<&str> = destinations
                .iter()
                .map(String::as_str)
                .filter(|name| !registry::names().contains(name))
                .collect();
            if !unknown.is_empty() {
                return Err(PipelineError::Refused(format!(
                    "unknown destination(s): {}",
                    unknown.join(", ")
                )));
            }
            if destinations.is_empty() {
                return Err(PipelineError::Refused(
                    "a draft must target at least one destination".to_string(),
                ));
            }
            if !drafts[index].video.is_empty() {
                let blocked: Vec<&str> = destinations
                    .iter()
                    .map(String::as_str)
                    .filter(|name| !registry::video_names().contains(name))
                    .collect();
                if !blocked.is_empty() {
                    return Err(PipelineError::Refused(format!(
                        "video drafts are Facebook-only (got {}); detach the video to target another platform",
                        blocked.join(", ")
                    )));
                }
            }
            drafts[index].destinations = unique(destinations.clone());
        }
        if let Some(caption) = &request.caption {
            drafts[index].caption.clone_from(caption);
        }
        if let Some(hashtags) = &request.hashtags {
            drafts[index].hashtags = split_hashtags(hashtags);
        }
        if let Some(cta) = &request.cta {
            drafts[index].cta.clone_from(cta);
        }
        if let Some(commentary) = &request.commentary {
            drafts[index].commentary.clone_from(commentary);
        }
        if let Some(image) = &request.image {
            drafts[index].image.clone_from(image);
        }
        if let Some(title) = &request.title {
            drafts[index].title.clone_from(title);
        }

        let wrote_caption = request
            .caption
            .as_ref()
            .is_some_and(|text| !text.trim().is_empty());
        if (wrote_caption || request.mark_written) && drafts[index].state == State::Extracted {
            drafts[index].state = State::AiDraft;
        }
        drafts[index].updated_at = now_iso(&Local::now());
        if !drafts[index].caption.is_empty() {
            let recent = self.recent_texts(&drafts, id);
            drafts[index].lint = lint_caption(&drafts[index].caption, &recent);
        }
        let saved = drafts[index].clone();
        self.save_drafts(&drafts)?;
        Ok(saved)
    }

    /// Throw a draft away.
    ///
    /// # Errors
    /// Returns [`PipelineError`] when the draft cannot be saved.
    pub fn reject_draft(&self, id: &str) -> Result<Draft, PipelineError> {
        self.mutate_one(id, |draft| {
            draft.reject(&Local::now());
            Ok(())
        })
    }

    /// Approve a written draft (queue it, or post on demand).
    ///
    /// # Errors
    /// Returns [`PipelineError`] when the draft cannot be approved or overflows a cap.
    pub fn approve_draft(&self, id: &str) -> Result<Draft, PipelineError> {
        self.mutate_one(id, |draft| {
            if let Some((name, cap, length)) = draft_overflow(draft).first() {
                let label = registry::label_for(name);
                let over = length.saturating_sub(*cap);
                return Err(PipelineError::Refused(format!(
                    "cannot approve: the posted text is {length} characters, over {label}'s {cap} limit (trim {over}, or untick {label})"
                )));
            }
            draft.approve(&Local::now())?;
            Ok(())
        })
    }

    /// Return an approved draft to `ai_draft`.
    ///
    /// # Errors
    /// Returns [`PipelineError`] when the draft cannot be un-approved.
    pub fn unapprove_draft(&self, id: &str) -> Result<Draft, PipelineError> {
        self.mutate_one(id, |draft| {
            draft.unapprove(&Local::now())?;
            Ok(())
        })
    }

    /// Post one draft now.
    ///
    /// The send's privacy is the publisher's: the Facebook adapter reads
    /// `publish.private` itself, and a destination without an unpublished mode
    /// posts publicly. `manual` marks an operator-initiated send, which the
    /// interval gate never blocks or paces. `private` is accepted for callers
    /// that already resolved the mode; it cannot override what the publisher
    /// reports.
    ///
    /// # Errors
    /// Returns [`PipelineError`] when nothing could be sent.
    pub async fn publish_draft(
        &self,
        id: &str,
        private: bool,
        manual: bool,
    ) -> Result<PublishOutcome, PipelineError> {
        self.publish_draft_to(id, private, manual, None).await
    }

    /// Post one draft now, optionally to a single destination.
    ///
    /// A `destination` targets that platform alone, so a per-platform button
    /// never sends the other one; `None` sends to every pending target.
    ///
    /// # Errors
    /// Returns [`PipelineError`] when nothing could be sent.
    pub async fn publish_draft_to(
        &self,
        id: &str,
        _private: bool,
        manual: bool,
        destination: Option<&str>,
    ) -> Result<PublishOutcome, PipelineError> {
        if !self.config.publish.enabled {
            return Err(PipelineError::Refused(
                "publishing is disabled (publish.enabled is false)".to_string(),
            ));
        }
        let mut drafts = self.load_drafts()?;
        let index = drafts
            .iter()
            .position(|draft| draft.id == id)
            .ok_or_else(|| PipelineError::NotFound(id.to_string()))?;
        if !drafts[index].state.can_publish() {
            return Err(PipelineError::Refused(format!(
                "draft {id:?} is in state {:?}; save a caption (then approve it) before publishing",
                drafts[index].state.as_str()
            )));
        }
        if drafts[index].destinations.is_empty() {
            drafts[index].destinations = if drafts[index].video.is_empty() {
                self.config.publish.destinations.clone()
            } else {
                registry::video_names()
                    .iter()
                    .map(|name| (*name).to_string())
                    .collect()
            };
        }
        let already = drafts[index].posted_destinations();
        // A named destination is the whole target list (even if the draft did
        // not route there), matching the Python `[destination] if destination`.
        let requested: Vec<String> = destination.map_or_else(
            || drafts[index].destinations.clone(),
            |name| vec![name.to_string()],
        );
        let targets: Vec<String> = requested
            .into_iter()
            .filter(|name| !already.contains(name))
            .collect();
        if !manual {
            for name in &targets {
                let remaining = self.interval_remaining(Some(name));
                if remaining > 0 {
                    let last = last_public_post_date(&self.list_published()?, Some(name));
                    let minimum = self.config.publish.interval_days;
                    let last = last.map_or_else(|| "None".to_string(), |day| day.to_string());
                    return Err(PipelineError::Refused(format!(
                        "publish interval not reached for {name} (last public post {last}, minimum {minimum} day(s), {remaining} to go); not posting"
                    )));
                }
            }
        }

        let mut outcome = PublishOutcome::default();
        let mut first_error: Option<social_bot_destinations::DestinationError> = None;
        for name in targets {
            let publisher = self.publisher_for(&name)?;
            if !drafts[index].video.is_empty() && !publisher.supports_video() {
                return Err(PipelineError::Refused(format!(
                    "{name} cannot publish a video post; video drafts are Facebook-only"
                )));
            }
            match publisher.publish(&drafts[index]).await {
                Ok(result) => {
                    let unpublished = result.private;
                    let id_for_audit = send_id();
                    let now = Local::now();
                    drafts[index].mark_posted(
                        &name,
                        &result.post_id,
                        &result.permalink,
                        unpublished,
                        Some(&id_for_audit),
                        &now,
                    );
                    let record = audit_record(&drafts[index], &name, manual);
                    audit::append(&self.published_path(), &record)?;
                    self.save_drafts(&drafts)?;
                    outcome.private = outcome.private || result.private;
                    outcome.results.push(result);
                }
                Err(error) => {
                    outcome.errors.push((name.clone(), error.to_string()));
                    if first_error.is_none() {
                        first_error = Some(error);
                    }
                }
            }
        }
        if outcome.results.is_empty() {
            if let Some(error) = first_error {
                return Err(PipelineError::Destination(error));
            }
        }
        Ok(outcome)
    }

    /// Drain approved drafts at a slot.
    ///
    /// # Errors
    /// Returns [`PipelineError`] when the queue cannot be read.
    pub async fn publish_scheduled(&self) -> Result<ScheduledOutcome, PipelineError> {
        self.publish_scheduled_for(None, None).await
    }

    /// Drain approved drafts at one destination's slot (or all, when `None`).
    ///
    /// A per-destination slot only sends to its own platform; a draft still
    /// waiting on another platform stays queued for that platform's slot.
    ///
    /// # Errors
    /// Returns [`PipelineError`] when the queue cannot be read.
    pub async fn publish_scheduled_for(
        &self,
        destination: Option<&str>,
        limit: Option<usize>,
    ) -> Result<ScheduledOutcome, PipelineError> {
        if !self.config.publish.enabled {
            return Err(PipelineError::Refused(
                "publishing is disabled (publish.enabled is false)".to_string(),
            ));
        }
        let batch = limit.unwrap_or(self.config.publish.post_per_slot).max(1);
        let mut queued = self.scheduled_queue()?;
        if let Some(name) = destination {
            queued.retain(|draft| {
                draft
                    .pending_destinations()
                    .iter()
                    .any(|pending| pending == name)
            });
        }
        let private = self.config.publish.private;
        let mut outcome = ScheduledOutcome::default();
        let mut handled = 0_usize;
        for draft in queued {
            if handled >= batch {
                break;
            }
            let pending = draft.pending_destinations();
            if !pending.is_empty()
                && pending
                    .iter()
                    .all(|destination| self.private_sent_today(&draft.id, destination))
            {
                tracing::info!(draft = %draft.id, "skipped: already posted privately today");
                handled += 1;
                continue;
            }
            match self
                .publish_draft_to(&draft.id, private, false, destination)
                .await
            {
                Ok(sent) => {
                    handled += 1;
                    outcome.posted += sent.results.len();
                    outcome.results.extend(sent.results);
                    for (destination, message) in sent.errors {
                        outcome
                            .errors
                            .push((draft.id.clone(), format!("{destination}: {message}")));
                    }
                }
                Err(PipelineError::Destination(error)) => {
                    outcome.errors.push((draft.id.clone(), error.to_string()));
                }
                Err(PipelineError::Store(error)) => return Err(PipelineError::Store(error)),
                Err(error) => {
                    tracing::info!(draft = %draft.id, reason = %error, "drain stopped");
                    outcome.skipped.push((draft.id.clone(), error.to_string()));
                    break;
                }
            }
        }
        Ok(outcome)
    }

    /// Delete a post and repair the local record.
    ///
    /// # Errors
    /// Returns [`PipelineError`] when the destination cannot delete or the save fails.
    pub async fn retract_post(&self, id: &str, destination: &str) -> Result<Draft, PipelineError> {
        let mut drafts = self.load_drafts()?;
        let index = drafts
            .iter()
            .position(|draft| draft.id == id)
            .ok_or_else(|| PipelineError::NotFound(id.to_string()))?;
        let record = drafts[index]
            .posts
            .get(destination)
            .cloned()
            .ok_or_else(|| {
                PipelineError::Refused(format!("draft {id:?} has no {destination} post to delete"))
            })?;
        if record.private {
            return Err(PipelineError::Refused(format!(
                "draft {id:?}'s {destination} post is unpublished; there is nothing public to retract"
            )));
        }
        let publisher = self.publisher_for(destination)?;
        if !publisher.supports_delete() {
            return Err(PipelineError::Refused(format!(
                "{destination} cannot delete a published post"
            )));
        }
        publisher.delete_post(&record.post_id).await?;
        drafts[index].posts.remove(destination);
        if drafts[index].state == State::Posted {
            drafts[index].state = State::Approved;
        }
        drafts[index].updated_at = now_iso(&Local::now());
        let draft = drafts[index].clone();
        self.save_drafts(&drafts)?;
        let tombstone = json!({
            "id": draft.id,
            "source": draft.source,
            "url": draft.url,
            "destination": destination,
            "post_id": record.post_id,
            "audit_id": record.audit_id.clone().unwrap_or_default(),
            "deleted": true,
            "deleted_at": now_iso(&Local::now()),
        });
        audit::append(&self.published_path(), &tombstone)?;
        Ok(draft)
    }

    /// Fetch every source and queue unseen items.
    ///
    /// # Errors
    /// Returns [`PipelineError`] when the queue or ledger cannot be written.
    pub async fn scan_sources(&self) -> Result<ScanResult, PipelineError> {
        let cutoff = scan_cutoff(&self.config, Utc::now());
        let excerpt_chars = self.config.blog.excerpt_chars;
        let max_scan = self.config.blog.max_scan.max(1);
        let enrich = self.config.blog.enrich;
        let destinations = self.config.publish.destinations.clone();

        let mut ledger = self.load_seen()?;
        let mut existing: BTreeSet<String> = self
            .load_drafts()?
            .into_iter()
            .map(|draft| draft.id)
            .collect();

        let mut added: Vec<Draft> = Vec::new();
        let mut already_seen = 0_usize;
        let mut skipped_old = 0_usize;
        let mut errors: Vec<Value> = Vec::new();

        for source_config in self.config.sources.clone() {
            let text = match self.fetch_text(&source_config.url).await {
                Ok(text) => text,
                Err(error) => {
                    errors.push(json!({"source": source_config.name, "error": error.to_string()}));
                    continue;
                }
            };
            let items = match source::parse_source(&source_config, &text, excerpt_chars) {
                Ok(items) => items,
                Err(error) => {
                    errors.push(json!({"source": source_config.name, "error": error.to_string()}));
                    continue;
                }
            };

            let mut fresh: Vec<Item> = Vec::new();
            for item in items {
                let key = format!("{}:{}", source_config.name, item.id);
                if ledger.contains(&key) || existing.contains(&item.id) {
                    already_seen += 1;
                    continue;
                }
                fresh.push(item);
            }
            if cutoff.is_some() {
                let before = fresh.len();
                fresh.retain(|item| !too_old(&item.published, cutoff));
                skipped_old += before - fresh.len();
            }
            for mut item in fresh.into_iter().take(max_scan) {
                if enrich && needs_enrich(&item) {
                    self.enrich(&source_config, &mut item, excerpt_chars, &mut errors)
                        .await;
                }
                // An index item carries no date until enrichment: check it again.
                if too_old(&item.published, cutoff) {
                    skipped_old += 1;
                    continue;
                }
                let timestamp = now_iso(&Local::now());
                let draft = Draft {
                    id: item.id.clone(),
                    source: source_config.name.clone(),
                    url: item.url,
                    title: item.title,
                    excerpt: item.excerpt,
                    image: item.image.clone(),
                    source_image: item.image,
                    published: item.published,
                    lang: source_config.lang.clone(),
                    state: State::Extracted,
                    destinations: destinations.clone(),
                    created_at: timestamp.clone(),
                    updated_at: timestamp,
                    ..Draft::default()
                };
                ledger.insert(format!("{}:{}", source_config.name, item.id));
                existing.insert(item.id);
                added.push(draft);
            }
        }

        let queued = added.len();
        let mut merged = self.load_drafts()?;
        let known: BTreeSet<String> = merged.iter().map(|draft| draft.id.clone()).collect();
        merged.extend(added.into_iter().filter(|draft| !known.contains(&draft.id)));
        self.save_drafts(&merged)?;
        let mut saved = self.load_seen()?;
        saved.extend(ledger);
        seen::save(&self.seen_path(), &saved)?;
        tracing::debug!(queued, already_seen, skipped_old, "scan finished");
        Ok(ScanResult {
            queued,
            seen: already_seen,
            errors,
        })
    }

    /// Copy still-remote images into the served store.
    ///
    /// # Errors
    /// Returns [`PipelineError`] when the queue cannot be read or written.
    pub async fn localize_images(
        &self,
        draft_ids: &[String],
        all: bool,
    ) -> Result<usize, PipelineError> {
        let drafts = self.load_drafts()?;
        let wanted: Option<BTreeSet<String>> =
            (!draft_ids.is_empty()).then(|| draft_ids.iter().cloned().collect());
        if let Some(wanted) = &wanted {
            let known: BTreeSet<String> = drafts.iter().map(|draft| draft.id.clone()).collect();
            if let Some(missing) = wanted.difference(&known).next() {
                return Err(PipelineError::NotFound(missing.clone()));
            }
        }
        let states: Option<&[State]> = if wanted.is_some() || all {
            None
        } else {
            Some(REVIEW_STATES)
        };
        let selected: Vec<Draft> = drafts
            .iter()
            .filter(|draft| {
                wanted
                    .as_ref()
                    .is_none_or(|wanted| wanted.contains(&draft.id))
            })
            .filter(|draft| states.is_none_or(|states| states.contains(&draft.state)))
            .filter(|draft| !draft.image.is_empty() && !media::is_local(&draft.image))
            .filter(|draft| image_is_generated(draft))
            .cloned()
            .collect();

        let mut localized: BTreeMap<String, String> = BTreeMap::new();
        for draft in &selected {
            match self.load_image(&draft.image).await {
                Ok(data) => match media::save(&self.paths, &self.config, &draft.id, &data) {
                    Ok(url) => {
                        localized.insert(draft.id.clone(), url);
                    }
                    Err(error) => {
                        tracing::warn!(draft = %draft.id, %error, "cannot store image");
                    }
                },
                Err(error) => {
                    tracing::warn!(draft = %draft.id, %error, "cannot download image");
                }
            }
        }
        if !localized.is_empty() {
            // Re-read before saving: the downloads are slow, and writing back
            // the queue loaded above would discard anything that landed meanwhile.
            let mut fresh = self.load_drafts()?;
            for draft in &mut fresh {
                if let Some(url) = localized.get(&draft.id) {
                    draft.image.clone_from(url);
                    draft.updated_at = now_iso(&Local::now());
                }
            }
            self.save_drafts(&fresh)?;
        }
        Ok(localized.len())
    }

    /// Put a draft's source cover back after a plate replaced it.
    ///
    /// # Errors
    /// Returns [`PipelineError`] when the draft cannot be saved.
    pub async fn restore_source_image(&self, id: &str) -> Result<Draft, PipelineError> {
        let mut drafts = self.load_drafts()?;
        let index = drafts
            .iter()
            .position(|draft| draft.id == id)
            .ok_or_else(|| PipelineError::NotFound(id.to_string()))?;
        let mut image = drafts[index].source_image.clone();
        if image.is_empty() {
            if drafts[index].url.is_empty() {
                return Err(PipelineError::Refused(
                    "nothing to restore: this draft has no source URL to read an image from"
                        .to_string(),
                ));
            }
            let draft = drafts[index].clone();
            image = self.source_page_image(&draft).await?;
            if image.is_empty() {
                return Err(PipelineError::Refused(
                    "the source post publishes no image to restore".to_string(),
                ));
            }
        }
        drafts[index].source_image.clone_from(&image);
        drafts[index].image = image;
        drafts[index].updated_at = now_iso(&Local::now());
        let draft = drafts[index].clone();
        self.save_drafts(&drafts)?;
        Ok(draft)
    }

    /// True when the draft's image is not the source's own cover.
    #[expect(
        clippy::unused_self,
        reason = "kept as a Pipeline method: the published interface"
    )]
    #[must_use]
    pub fn image_is_generated(&self, draft: &Draft) -> bool {
        image_is_generated(draft)
    }

    /// Set the manual queue order from a full or partial id list.
    ///
    /// # Errors
    /// Returns [`PipelineError`] when the queue cannot be saved.
    pub fn set_queue_order(&self, ids: &[String]) -> Result<Vec<Draft>, PipelineError> {
        let queue = self.scheduled_queue()?;
        let by_id: BTreeMap<&str, &Draft> = queue
            .iter()
            .map(|draft| (draft.id.as_str(), draft))
            .collect();
        let wanted: Vec<&str> = ids.iter().map(String::as_str).collect();
        let distinct: BTreeSet<&str> = wanted.iter().copied().collect();
        if distinct.len() != wanted.len() {
            return Err(PipelineError::Refused(
                "duplicate draft ids in the new order".to_string(),
            ));
        }
        let unknown: Vec<&str> = wanted
            .iter()
            .copied()
            .filter(|id| !by_id.contains_key(id))
            .collect();
        if !unknown.is_empty() {
            return Err(PipelineError::Refused(format!(
                "not in the post queue: {}",
                unknown.join(", ")
            )));
        }

        let wanted_set = distinct;
        let positions: Vec<usize> = queue
            .iter()
            .enumerate()
            .filter(|(_, draft)| wanted_set.contains(draft.id.as_str()))
            .map(|(index, _)| index)
            .collect();
        let mut reordered: Vec<&Draft> = queue.iter().collect();
        for (slot, id) in positions.into_iter().zip(wanted) {
            reordered[slot] = by_id[id];
        }
        let ranks: BTreeMap<String, i64> = reordered
            .iter()
            .enumerate()
            .map(|(index, draft)| {
                let rank = i64::try_from(index).map_or(i64::MAX, |value| value.saturating_add(1));
                (draft.id.clone(), rank)
            })
            .collect();

        let mut drafts = self.load_drafts()?;
        for draft in &mut drafts {
            if let Some(rank) = ranks.get(&draft.id) {
                draft.queue_order = *rank;
            }
        }
        self.save_drafts(&drafts)?;
        let ranked: Vec<Draft> = drafts
            .into_iter()
            .filter(|draft| ranks.contains_key(&draft.id))
            .collect();
        Ok(queue_first(ranked))
    }

    /// Move one approved draft up or down the queue.
    ///
    /// # Errors
    /// Returns [`PipelineError`] when the queue cannot be saved.
    pub fn move_in_queue(&self, id: &str, direction: &str) -> Result<Vec<Draft>, PipelineError> {
        let queue = self.scheduled_queue()?;
        let mut ids: Vec<String> = queue.iter().map(|draft| draft.id.clone()).collect();
        let index = ids
            .iter()
            .position(|candidate| candidate == id)
            .ok_or_else(|| {
                PipelineError::Refused(format!("draft {id:?} is not in the post queue"))
            })?;
        match direction {
            "up" if index > 0 => ids.swap(index - 1, index),
            "down" if index + 1 < ids.len() => ids.swap(index, index + 1),
            "top" => {
                let moved = ids.remove(index);
                ids.insert(0, moved);
            }
            "bottom" => {
                let moved = ids.remove(index);
                ids.push(moved);
            }
            "up" | "down" => {}
            other => {
                return Err(PipelineError::Refused(format!(
                    "unknown direction {other:?}"
                )));
            }
        }
        self.set_queue_order(&ids)
    }

    /// Clear every manual queue position.
    ///
    /// # Errors
    /// Returns [`PipelineError`] when the queue cannot be saved.
    pub fn reset_queue_order(&self) -> Result<usize, PipelineError> {
        let mut drafts = self.load_drafts()?;
        let mut cleared = 0_usize;
        for draft in &mut drafts {
            if draft.queue_order != 0 {
                draft.queue_order = 0;
                cleared += 1;
            }
        }
        if cleared > 0 {
            self.save_drafts(&drafts)?;
        }
        Ok(cleared)
    }

    /// Attach a host-rendered clip to a draft.
    ///
    /// The targets are forced to the destinations that accept video, and a Reel
    /// is checked against Meta's limits first. A missing `ffprobe` warns but
    /// never blocks.
    ///
    /// # Errors
    /// Returns [`PipelineError`] when the clip cannot be stored or validated.
    pub fn attach_video(
        &self,
        id: &str,
        file: &Path,
        mode: VideoMode,
    ) -> Result<Draft, PipelineError> {
        let data = std::fs::read(file).map_err(|error| {
            PipelineError::Refused(format!("cannot read {}: {error}", file.display()))
        })?;
        if data.is_empty() {
            return Err(PipelineError::Refused(format!(
                "{} is empty",
                file.display()
            )));
        }
        let name = file
            .file_name()
            .map_or_else(String::new, |name| name.to_string_lossy().into_owned());
        let spec = match self.probe_video(file) {
            Ok(spec) => Some(spec),
            Err(ProbeError::Missing) => {
                tracing::warn!("ffprobe not found — the Reels limits were not checked");
                None
            }
            Err(ProbeError::Unreadable(message)) => {
                return Err(PipelineError::Refused(format!("{name}: {message}")));
            }
        };
        if mode == VideoMode::Reel {
            if let Some(spec) = spec {
                let problems = reel_limit_problems(&spec);
                if !problems.is_empty() {
                    return Err(PipelineError::Refused(format!(
                        "{name} will not publish as a Reel: {}",
                        problems.join("; ")
                    )));
                }
            }
        }

        let mut drafts = self.load_drafts()?;
        let index = drafts
            .iter()
            .position(|draft| draft.id == id)
            .ok_or_else(|| PipelineError::NotFound(id.to_string()))?;
        if !drafts[index].posted_destinations().is_empty() {
            return Err(PipelineError::Refused(format!(
                "draft {id:?} has already been posted; its video cannot change"
            )));
        }
        let previous = drafts[index].video.clone();
        let url = media::save_video(&self.paths, &self.config, &drafts[index].id, &data)?;
        drafts[index].video = url;
        drafts[index].video_mode = mode;
        if !previous.is_empty() && previous != drafts[index].video {
            if let Some(old) = media::video_path_for(&self.paths, &self.config, &previous) {
                let _ = std::fs::remove_file(old);
            }
        }
        drafts[index].destinations = registry::video_names()
            .iter()
            .map(|name| (*name).to_string())
            .collect();
        drafts[index].updated_at = now_iso(&Local::now());
        let draft = drafts[index].clone();
        self.save_drafts(&drafts)?;
        Ok(draft)
    }

    /// Remove a draft's clip.
    ///
    /// # Errors
    /// Returns [`PipelineError`] when the draft cannot be saved.
    pub fn detach_video(&self, id: &str) -> Result<Draft, PipelineError> {
        let mut drafts = self.load_drafts()?;
        let index = drafts
            .iter()
            .position(|draft| draft.id == id)
            .ok_or_else(|| PipelineError::NotFound(id.to_string()))?;
        if drafts[index].video.is_empty() {
            return Err(PipelineError::Refused(format!("draft {id:?} has no video")));
        }
        if let Some(path) = media::video_path_for(&self.paths, &self.config, &drafts[index].video) {
            let _ = std::fs::remove_file(path);
        }
        drafts[index].video = String::new();
        drafts[index].updated_at = now_iso(&Local::now());
        let draft = drafts[index].clone();
        self.save_drafts(&drafts)?;
        Ok(draft)
    }

    /// Switch a clip between a feed video and a Reel.
    ///
    /// # Errors
    /// Returns [`PipelineError`] when the clip misses the Reels limits.
    pub fn set_video_mode(&self, id: &str, mode: VideoMode) -> Result<Draft, PipelineError> {
        self.mutate_one(id, |draft| {
            self.apply_video_mode(draft, mode)?;
            draft.updated_at = now_iso(&Local::now());
            Ok(())
        })
    }

    /// The masthead labels the operator may choose.
    #[must_use]
    pub fn masthead_choices(&self) -> Vec<String> {
        self.config
            .publish
            .mastheads
            .choices
            .iter()
            .map(|choice| choice.trim().to_string())
            .filter(|choice| !choice.is_empty())
            .collect()
    }

    /// The label `blog masthead` backfills.
    #[must_use]
    pub fn default_masthead(&self) -> String {
        self.config.publish.mastheads.default.trim().to_string()
    }

    /// Backfill the default masthead onto captions that have none.
    ///
    /// # Errors
    /// Returns [`PipelineError`] when the queue cannot be saved.
    pub fn apply_masthead(
        &self,
        ids: &[String],
        label: Option<&str>,
    ) -> Result<usize, PipelineError> {
        let fallback = label
            .map(str::trim)
            .filter(|label| !label.is_empty())
            .map_or_else(|| self.default_masthead(), str::to_string);
        if fallback.is_empty() {
            return Err(PipelineError::Refused(
                "no default masthead: set publish.mastheads.default in config.yaml".to_string(),
            ));
        }
        let mut known = vec![fallback.clone()];
        for choice in self.masthead_choices() {
            if !known.contains(&choice) {
                known.push(choice);
            }
        }
        let mut drafts = self.load_drafts()?;
        let wanted: Option<BTreeSet<&str>> =
            (!ids.is_empty()).then(|| ids.iter().map(String::as_str).collect());
        if let Some(wanted) = &wanted {
            let missing = wanted
                .iter()
                .find(|id| !drafts.iter().any(|draft| draft.id == **id));
            if let Some(missing) = missing {
                return Err(PipelineError::NotFound((*missing).to_string()));
            }
        }
        let mut updated = 0_usize;
        for draft in &mut drafts {
            if wanted
                .as_ref()
                .is_some_and(|wanted| !wanted.contains(draft.id.as_str()))
            {
                continue;
            }
            if !OPEN_STATES.contains(&draft.state) || draft.caption.is_empty() {
                continue;
            }
            if starts_with_known(&draft.caption, &known) {
                continue;
            }
            draft.caption = format!("{fallback}\n\n{}", draft.caption);
            draft.updated_at = now_iso(&Local::now());
            updated += 1;
        }
        if updated > 0 {
            self.save_drafts(&drafts)?;
        }
        Ok(updated)
    }

    /// Union each draft's destinations onto the configured set.
    ///
    /// # Errors
    /// Returns [`PipelineError`] when the queue cannot be saved.
    pub fn backfill_destinations(&self) -> Result<usize, PipelineError> {
        let configured = unique(self.config.publish.destinations.clone());
        let unknown: Vec<&str> = configured
            .iter()
            .map(String::as_str)
            .filter(|name| !registry::names().contains(name))
            .collect();
        if !unknown.is_empty() {
            return Err(PipelineError::Refused(format!(
                "unknown destination(s): {}",
                unknown.join(", ")
            )));
        }
        if configured.is_empty() {
            return Err(PipelineError::Refused(
                "no destinations: set publish.destinations in config.yaml".to_string(),
            ));
        }
        let mut drafts = self.load_drafts()?;
        let mut updated = 0_usize;
        for draft in &mut drafts {
            // A video draft is Facebook only; the backfill must never union
            // LinkedIn onto it.
            if !draft.video.is_empty() {
                continue;
            }
            let merged = if draft.destinations.is_empty() {
                configured.clone()
            } else {
                unique(
                    draft
                        .destinations
                        .iter()
                        .chain(configured.iter())
                        .cloned()
                        .collect(),
                )
            };
            if merged == draft.destinations {
                continue;
            }
            draft.destinations = merged;
            draft.updated_at = now_iso(&Local::now());
            updated += 1;
        }
        if updated > 0 {
            self.save_drafts(&drafts)?;
        }
        Ok(updated)
    }

    /// The idea themes in the topics file.
    ///
    /// # Errors
    /// Returns [`PipelineError`] when the file cannot be read.
    pub fn load_topics(&self) -> Result<Vec<Topic>, PipelineError> {
        let path = self.topics_path();
        let text = match std::fs::read_to_string(&path) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => String::new(),
            Err(error) => {
                return Err(PipelineError::Store(social_bot_store::StoreError::io(
                    path, error,
                )));
            }
        };
        Ok(ideas::parse_topics(&text))
    }

    /// Queue operator-written ideas as extracted drafts.
    ///
    /// # Errors
    /// Returns [`PipelineError`] when the ledger or queue cannot be saved.
    pub fn queue_ideas(&self, ideas: &[Topic]) -> Result<ScanResult, PipelineError> {
        // `Topic` carries only a name and a docs URL; the Python idea dict also
        // had a topic and an excerpt. The name is the idea's title.
        let wanted: Vec<(String, String, String)> = ideas
            .iter()
            .map(|topic| (topic.name.clone(), String::new(), String::new()))
            .collect();
        let (added, skipped) = self.queue_idea_titles(&wanted)?;
        Ok(ScanResult {
            queued: added,
            seen: skipped,
            errors: Vec::new(),
        })
    }

    /// Queue one original idea by title.
    ///
    /// # Errors
    /// Returns [`PipelineError`] when the draft cannot be saved.
    pub fn add_idea(&self, title: &str, topic: &str) -> Result<Draft, PipelineError> {
        let wanted = [(title.to_string(), topic.to_string(), String::new())];
        let slug = ideas::slugify(&collapse(title), 80);
        if slug.is_empty() {
            return Err(PipelineError::Refused("no title".to_string()));
        }
        let (added, skipped) = self.queue_idea_titles(&wanted)?;
        if added > 0 {
            if let Some(draft) = self.get_draft(&slug)? {
                return Ok(draft);
            }
        }
        Err(PipelineError::Refused(
            if skipped > 0 {
                "already queued"
            } else {
                "no title"
            }
            .to_string(),
        ))
    }

    /// The publish audit records, oldest first.
    ///
    /// # Errors
    /// Returns [`PipelineError`] when the log cannot be read.
    pub fn list_published(&self) -> Result<Vec<serde_json::Value>, PipelineError> {
        Ok(audit::read_all(&self.published_path())?)
    }

    /// The per-destination slot map (shared slots unless overridden).
    #[must_use]
    pub fn post_schedule(&self) -> BTreeMap<String, Vec<String>> {
        let publish = &self.config.publish;
        let shared = publish.post_at.clone();
        let mut names = unique(publish.destinations.clone());
        for name in publish.destination_post_at.keys() {
            if !names.contains(name) {
                names.push(name.clone());
            }
        }
        names
            .into_iter()
            .map(|name| {
                let slots = publish
                    .destination_post_at
                    .get(&name)
                    .cloned()
                    .unwrap_or_else(|| shared.clone());
                (name, slots)
            })
            .collect()
    }

    /// The per-destination skipped weekdays.
    ///
    /// # Errors
    /// Returns [`PipelineError`] when a configured weekday is invalid.
    pub fn destination_skip_days(&self) -> Result<BTreeMap<String, Vec<u8>>, PipelineError> {
        let mut result: BTreeMap<String, Vec<u8>> = BTreeMap::new();
        for (name, days) in &self.config.publish.destination_skip_days {
            let field = format!("publish.destination_skip_days.{name}");
            let mut parsed: Vec<u8> = Vec::new();
            for day in days {
                let weekday = parse_skip_day(day, &field)?;
                if !parsed.contains(&weekday) {
                    parsed.push(weekday);
                }
            }
            parsed.sort_unstable();
            result.insert(name.clone(), parsed);
        }
        Ok(result)
    }

    /// Days until the interval gate lifts for a destination.
    #[must_use]
    pub fn interval_remaining(&self, destination: Option<&str>) -> i64 {
        let minimum = self.config.publish.interval_days;
        if minimum <= 0 {
            return 0;
        }
        let records = self.list_published().unwrap_or_else(|error| {
            tracing::warn!(%error, "cannot read the publish audit");
            Vec::new()
        });
        let Some(last) = last_public_post_date(&records, destination) else {
            return 0;
        };
        let elapsed = (Local::now().date_naive() - last).num_days();
        (minimum - elapsed).max(0)
    }

    /// Destinations whose posted text overflows their cap.
    #[expect(
        clippy::unused_self,
        reason = "kept as a Pipeline method: the published interface"
    )]
    #[must_use]
    pub fn text_overflow(&self, draft: &Draft) -> Vec<(String, usize, usize)> {
        draft_overflow(draft)
    }

    /// The dashboard and `/api/status` snapshot.
    ///
    /// # Errors
    /// Returns [`PipelineError`] when the queue or audit cannot be read.
    pub fn status(&self) -> Result<StatusSnapshot, PipelineError> {
        let drafts = self.load_drafts()?;
        let mut by_state: BTreeMap<String, usize> = BTreeMap::new();
        for state in ALL_STATES {
            by_state.insert(state.as_str().to_string(), 0);
        }
        for draft in &drafts {
            *by_state
                .entry(draft.state.as_str().to_string())
                .or_insert(0) += 1;
        }
        let published = self.list_published()?;
        let recent: Vec<Value> = published
            .iter()
            .rev()
            .filter(|record| !truthy(record.get("deleted")))
            .take(5)
            .cloned()
            .collect();
        let upcoming = next_scheduled(&drafts);
        let last_post_at = published
            .last()
            .and_then(|record| record.get("posted_at"))
            .cloned()
            .unwrap_or(Value::Null);
        let last_public_post_at = published
            .iter()
            .rev()
            .find(|record| {
                !truthy(record.get("private"))
                    && record
                        .get("posted_at")
                        .is_some_and(|posted| truthy(Some(posted)))
            })
            .and_then(|record| record.get("posted_at"))
            .cloned()
            .unwrap_or(Value::Null);
        let open = by_state.get(EXTRACTED).copied().unwrap_or(0)
            + by_state.get(AI_DRAFT).copied().unwrap_or(0)
            + by_state.get(APPROVED).copied().unwrap_or(0);
        let next_draft = next_draft_json(upcoming);
        let schedule = self.post_schedule();
        let remaining = schedule
            .keys()
            .map(|name| self.interval_remaining(Some(name)))
            .max()
            .unwrap_or(0);
        let skip_days: BTreeMap<String, Vec<u8>> = self.destination_skip_days()?;
        let topics = self.load_topics().unwrap_or_else(|error| {
            tracing::warn!(%error, "cannot read the idea topics");
            Vec::new()
        });
        let sources = sources_json(&self.config);
        Ok(json!({
            "sources": sources,
            "drafts": {
                "total": drafts.len(),
                "open": open,
                "by_state": by_state,
            },
            "seen": self.load_seen()?.len(),
            "published": {
                "total": published.len(),
                "private": published.iter().filter(|record| truthy(record.get("private"))).count(),
                "recent": recent,
                "last_post_at": last_post_at,
                "last_public_post_at": last_public_post_at,
            },
            "publish": {
                "enabled": self.config.publish.enabled,
                "private": self.config.publish.private,
                "destinations": self.config.publish.destinations,
                "destination_state": registry::describe_all(&self.paths, &self.config),
                "post_at": self.config.publish.post_at,
                "destination_post_at": schedule,
                "destination_skip_days": skip_days,
                "post_per_slot": self.config.publish.post_per_slot,
                "interval_days": self.config.publish.interval_days,
                "interval_remaining": remaining,
                "approved": by_state.get(APPROVED).copied().unwrap_or(0),
                "next_draft": next_draft,
            },
            "ideas": {
                "source": ideas_source_name(&self.config),
                "topics": topics.len(),
            },
            "images": {
                "with_image": drafts.iter().filter(|draft| !draft.image.is_empty()).count(),
            },
        }))
    }

    /// Save the runtime scheduler state.
    ///
    /// # Errors
    /// Returns [`PipelineError`] when the state file cannot be written.
    pub fn write_runtime_state(&self, state: &serde_json::Value) -> Result<(), PipelineError> {
        let payload = serde_json::to_string_pretty(state).map_err(|error| {
            PipelineError::Store(social_bot_store::StoreError::Encode {
                what: "runtime state",
                message: error.to_string(),
            })
        })?;
        Ok(social_bot_store::write_atomic(
            &self.state_path(),
            payload.as_bytes(),
        )?)
    }

    /// Read the runtime scheduler state.
    ///
    /// # Errors
    /// Returns [`PipelineError`] when the state file exists but cannot be read.
    pub fn read_runtime_state(&self) -> Result<serde_json::Value, PipelineError> {
        let path = self.state_path();
        match std::fs::read_to_string(&path) {
            Ok(text) => Ok(match serde_json::from_str(&text) {
                Ok(Value::Object(map)) => Value::Object(map),
                _ => json!({}),
            }),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(json!({})),
            Err(error) => Err(PipelineError::Store(social_bot_store::StoreError::io(
                path, error,
            ))),
        }
    }

    /// Fetch and parse one source document (exposed for tests and the CLI).
    ///
    /// # Errors
    /// Returns [`PipelineError`] when the source cannot be fetched or parsed.
    pub async fn fetch_items(&self, source: &SourceConfig) -> Result<Vec<Item>, PipelineError> {
        let text = self
            .fetch_text(&source.url)
            .await
            .map_err(|error| PipelineError::Source(error.to_string()))?;
        source::parse_source(source, &text, self.config.blog.excerpt_chars)
            .map_err(|error| PipelineError::Source(error.to_string()))
    }

    // -- internals ---------------------------------------------------------

    fn mutate_one<F>(&self, id: &str, mutate: F) -> Result<Draft, PipelineError>
    where
        F: FnOnce(&mut Draft) -> Result<(), PipelineError>,
    {
        let mut drafts = self.load_drafts()?;
        let draft = drafts
            .iter_mut()
            .find(|draft| draft.id == id)
            .ok_or_else(|| PipelineError::NotFound(id.to_string()))?;
        mutate(draft)?;
        let saved = draft.clone();
        self.save_drafts(&drafts)?;
        Ok(saved)
    }

    fn apply_video_mode(&self, draft: &mut Draft, mode: VideoMode) -> Result<(), PipelineError> {
        if draft.video.is_empty() {
            return Err(PipelineError::Refused(
                "no video attached, so there is no placement to choose".to_string(),
            ));
        }
        if mode == VideoMode::Reel {
            let problems = self.reel_problems(&draft.video);
            if !problems.is_empty() {
                return Err(PipelineError::Refused(format!(
                    "this clip will not publish as a Reel: {} — keep it a video post, or re-render it",
                    problems.join("; ")
                )));
            }
        }
        draft.video_mode = mode;
        Ok(())
    }

    fn reel_problems(&self, video_url: &str) -> Vec<String> {
        let Some(path) = media::video_path_for(&self.paths, &self.config, video_url) else {
            return Vec::new();
        };
        match self.probe_video(&path) {
            Ok(spec) => reel_limit_problems(&spec),
            Err(ProbeError::Missing) => Vec::new(),
            Err(ProbeError::Unreadable(message)) => vec![message],
        }
    }

    #[cfg_attr(
        not(test),
        expect(clippy::unused_self, reason = "the test seam lives on the pipeline")
    )]
    fn probe_video(&self, path: &Path) -> Result<VideoSpec, ProbeError> {
        #[cfg(test)]
        if let Some(stub) = &self.seams.probe {
            return stub.clone();
        }
        probe_video_file(path)
    }

    fn publisher_for(
        &self,
        name: &str,
    ) -> Result<std::sync::Arc<dyn Publisher>, social_bot_destinations::DestinationError> {
        #[cfg(test)]
        if let Some(publisher) = self.seams.publishers.get(name) {
            return Ok(std::sync::Arc::clone(publisher));
        }
        registry::publisher_for(name, &self.paths, &self.config, None)
    }

    fn recent_texts(&self, drafts: &[Draft], exclude_id: &str) -> Vec<String> {
        let cap = self.config.publish.recent_captions;
        if cap == 0 {
            return Vec::new();
        }
        let mut written: Vec<&Draft> = drafts
            .iter()
            .filter(|draft| !draft.caption.is_empty() && draft.id != exclude_id)
            .collect();
        written.sort_by_key(|draft| std::cmp::Reverse(recent_key(draft)));
        written
            .into_iter()
            .take(cap)
            .map(|draft| draft.caption.clone())
            .collect()
    }

    fn private_sent_today(&self, id: &str, destination: &str) -> bool {
        let today = Local::now().date_naive().to_string();
        let records = self.list_published().unwrap_or_default();
        records.iter().any(|record| {
            truthy(record.get("private"))
                && record.get("id").and_then(Value::as_str) == Some(id)
                && record.get("destination").and_then(Value::as_str) == Some(destination)
                && record
                    .get("posted_at")
                    .and_then(Value::as_str)
                    .is_some_and(|posted| posted.starts_with(&today))
        })
    }

    async fn source_page_image(&self, draft: &Draft) -> Result<String, PipelineError> {
        let page = self.fetch_text(&draft.url).await.map_err(|error| {
            PipelineError::Refused(format!("could not read the source page: {error}"))
        })?;
        let item = source::parse_blog_posting(
            &page,
            &draft.url,
            &draft.source,
            self.config.blog.excerpt_chars,
        );
        Ok(item.image)
    }

    async fn fetch_text(&self, url: &str) -> Result<String, SourceError> {
        #[cfg(test)]
        if let Some(stub) = &self.seams.fetch {
            return stub.get(url);
        }
        source_client::fetch(&self.config, url).await
    }

    async fn load_image(&self, url: &str) -> Result<Vec<u8>, String> {
        #[cfg(test)]
        if let Some(stub) = &self.seams.media {
            return stub.clone();
        }
        media::load(
            &self.paths,
            &self.config,
            url,
            Duration::from_secs_f64(media::DOWNLOAD_TIMEOUT_SECONDS),
        )
        .await
        .map(|loaded| loaded.bytes)
        .map_err(|error| error.to_string())
    }

    async fn enrich(
        &self,
        source_config: &SourceConfig,
        item: &mut Item,
        excerpt_chars: usize,
        errors: &mut Vec<Value>,
    ) {
        let page = match self.fetch_text(&item.url).await {
            Ok(page) => page,
            Err(error) => {
                errors.push(json!({
                    "source": source_config.name,
                    "error": format!("enrich {}: {error}", item.url),
                }));
                return;
            }
        };
        let enriched =
            source::parse_blog_posting(&page, &item.url, &source_config.name, excerpt_chars);
        if !enriched.title.is_empty() {
            item.title = enriched.title;
        }
        if !enriched.excerpt.is_empty() {
            item.excerpt = enriched.excerpt;
        }
        if !enriched.image.is_empty() {
            item.image = enriched.image;
        }
        if item.published.is_empty() {
            item.published = enriched.published;
        }
        if !enriched.url.is_empty() {
            item.url = enriched.url;
        }
    }

    fn queue_idea_titles(
        &self,
        ideas: &[(String, String, String)],
    ) -> Result<(usize, usize), PipelineError> {
        let source = ideas_source_name(&self.config);
        let destinations = self.config.publish.destinations.clone();
        let mut ledger = self.load_idea_seen();
        let mut known: BTreeSet<String> = self
            .load_drafts()?
            .into_iter()
            .map(|draft| draft.id)
            .collect();
        let mut added: Vec<Draft> = Vec::new();
        let mut skipped = 0_usize;
        for idea in ideas {
            let title = collapse(&idea.0);
            let slug = ideas::slugify(&title, 80);
            if title.is_empty() || slug.is_empty() {
                skipped += 1;
                continue;
            }
            if ledger.contains(&slug) || known.contains(&slug) {
                skipped += 1;
                continue;
            }
            let draft = build_idea_draft(idea, &slug, &source, &destinations);
            ledger.insert(slug.clone());
            known.insert(slug);
            added.push(draft);
        }
        // Re-read before saving: the queue may have changed while this ran.
        let queued = added.len();
        let mut merged = self.load_drafts()?;
        let present: BTreeSet<String> = merged.iter().map(|draft| draft.id.clone()).collect();
        merged.extend(
            added
                .into_iter()
                .filter(|draft| !present.contains(&draft.id)),
        );
        self.save_drafts(&merged)?;
        let mut saved = self.load_idea_seen();
        saved.extend(ledger);
        self.save_idea_seen(&saved)?;
        Ok((queued, skipped))
    }
}

// -- pure helpers ---------------------------------------------------------

/// The newest-first sort key: the item's own date, then the queue time.
fn sort_key(draft: &Draft) -> (DateTime<Utc>, DateTime<Utc>) {
    let queued = parse_when(&draft.created_at)
        .or_else(|| parse_when(&draft.updated_at))
        .unwrap_or_default();
    (parse_when(&draft.published).unwrap_or(queued), queued)
}

/// The sort key for recently written captions.
fn recent_key(draft: &Draft) -> DateTime<Utc> {
    parse_when(&draft.updated_at)
        .or_else(|| parse_when(&draft.created_at))
        .unwrap_or_default()
}

/// Posting order: manually-ranked drafts first, then the default FIFO.
fn queue_key(draft: &Draft) -> (u8, i64, DateTime<Utc>, DateTime<Utc>) {
    let (published, queued) = sort_key(draft);
    let rank = draft.rank();
    if rank > 0 {
        (0, rank, published, queued)
    } else {
        (1, 0, published, queued)
    }
}

fn queue_first(mut drafts: Vec<Draft>) -> Vec<Draft> {
    drafts.sort_by_key(queue_key);
    drafts
}

fn pending_queue(drafts: &[Draft]) -> Vec<Draft> {
    drafts
        .iter()
        .filter(|draft| SCHEDULED_STATES.contains(&draft.state))
        .filter(|draft| !draft.pending_destinations().is_empty())
        .cloned()
        .collect()
}

fn next_scheduled(drafts: &[Draft]) -> Option<Draft> {
    queue_first(pending_queue(drafts)).into_iter().next()
}

/// The `publish.next_draft` the dashboard shows (null when nothing is queued).
fn next_draft_json(draft: Option<Draft>) -> Value {
    draft.map_or(Value::Null, |draft| {
        json!({
            "id": draft.id,
            "title": display_title(&draft.caption, &draft.title),
            "source": draft.source,
            "has_image": !draft.image.is_empty(),
        })
    })
}

/// The configured sources as the status snapshot renders them.
fn sources_json(config: &Config) -> Vec<Value> {
    config
        .sources
        .iter()
        .map(|source| {
            json!({
                "name": source.name,
                "type": source.kind.as_str(),
                "url": source.url,
                "lang": source.lang,
            })
        })
        .collect()
}

fn split_hashtags(text: &str) -> Vec<String> {
    text.replace([',', '\n'], " ")
        .split_whitespace()
        .map(str::to_string)
        .collect()
}

/// Python truthiness for a decoded JSON value.
fn truthy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => false,
        Some(Value::Bool(flag)) => *flag,
        Some(Value::Number(number)) => number.as_f64().is_some_and(|value| value != 0.0),
        Some(Value::String(text)) => !text.is_empty(),
        Some(Value::Array(items)) => !items.is_empty(),
        Some(Value::Object(map)) => !map.is_empty(),
    }
}

fn unique(values: Vec<String>) -> Vec<String> {
    let mut result: Vec<String> = Vec::new();
    for value in values {
        if !result.contains(&value) {
            result.push(value);
        }
    }
    result
}

fn image_is_generated(draft: &Draft) -> bool {
    let url = draft.image.trim();
    if url.is_empty() {
        return false;
    }
    if !draft.source_image.is_empty() {
        return url != draft.source_image;
    }
    media::is_local(url)
}

fn draft_overflow(draft: &Draft) -> Vec<(String, usize, usize)> {
    let length = draft.post_text().chars().count();
    draft
        .destinations
        .iter()
        .filter_map(|name| {
            let cap = registry::text_limit(name);
            (cap > 0 && length > cap).then(|| (name.clone(), cap, length))
        })
        .collect()
}

/// The oldest publish date a scan may queue, or `None` when uncapped.
fn scan_cutoff(config: &Config, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
    let days = config.blog.max_age_days;
    if days <= 0 {
        return None;
    }
    Some(now - chrono::Duration::days(days))
}

/// True when an item's own date is before the cutoff; undated items are kept.
fn too_old(published: &str, cutoff: Option<DateTime<Utc>>) -> bool {
    let Some(cutoff) = cutoff else {
        return false;
    };
    parse_when(published).is_some_and(|when| when < cutoff)
}

fn needs_enrich(item: &Item) -> bool {
    item.title.is_empty() || item.excerpt.is_empty() || item.image.is_empty()
}

/// The masthead the caption already opens with, if it is one of `known`.
fn starts_with_known(caption: &str, known: &[String]) -> bool {
    let text = caption.trim_start();
    known.iter().any(|label| text.starts_with(label.as_str()))
}

fn ideas_source_name(config: &Config) -> String {
    let raw = config.ideas.source_name.trim();
    if raw.is_empty() {
        "atento-original".to_string()
    } else {
        raw.to_string()
    }
}

/// Collapse whitespace to single spaces, as an idea title is normalized.
fn collapse(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn build_idea_draft(
    idea: &(String, String, String),
    slug: &str,
    source: &str,
    destinations: &[String],
) -> Draft {
    let timestamp = now_iso(&Local::now());
    Draft {
        id: slug.to_string(),
        source: source.to_string(),
        url: String::new(),
        title: collapse(&idea.0),
        topic: idea.1.trim().to_string(),
        excerpt: idea.2.trim().to_string(),
        lang: "vi".to_string(),
        state: State::Extracted,
        destinations: destinations.to_vec(),
        created_at: timestamp.clone(),
        updated_at: timestamp,
        ..Draft::default()
    }
}

/// The publish-log record for one destination, built from the draft's record.
fn audit_record(draft: &Draft, destination: &str, manual: bool) -> Value {
    let record = draft.posts.get(destination).cloned().unwrap_or_default();
    let mut audit = serde_json::Map::new();
    audit.insert("id".to_string(), json!(draft.id));
    audit.insert("source".to_string(), json!(draft.source));
    audit.insert("url".to_string(), json!(draft.url));
    audit.insert("destination".to_string(), json!(destination));
    audit.insert("post_id".to_string(), json!(record.post_id));
    audit.insert("permalink".to_string(), json!(record.permalink));
    audit.insert("posted_at".to_string(), json!(record.posted_at));
    if let Some(audit_id) = record.audit_id.filter(|id| !id.is_empty()) {
        audit.insert("audit_id".to_string(), json!(audit_id));
    }
    if record.private {
        audit.insert("private".to_string(), json!(true));
    }
    if manual {
        audit.insert("manual".to_string(), json!(true));
    }
    Value::Object(audit)
}

/// A send id for the audit log (`uuid.uuid4().hex` in Python).
fn send_id() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_nanos());
    let sequence = COUNTER.fetch_add(1, Ordering::Relaxed);
    format!("{nanos:x}{sequence:04x}")
}

/// Retired sends, read from the audit log's tombstones.
struct DeletedSends {
    audit_ids: BTreeSet<String>,
    legacy: Vec<(String, String, String, DateTime<Utc>)>,
}

fn deleted_sends(records: &[Value]) -> DeletedSends {
    let mut audit_ids = BTreeSet::new();
    let mut legacy = Vec::new();
    for record in records {
        if !truthy(record.get("deleted")) {
            continue;
        }
        let audit_id = record
            .get("audit_id")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if !audit_id.is_empty() {
            audit_ids.insert(audit_id.to_string());
            continue;
        }
        let Some(deleted_at) = record
            .get("deleted_at")
            .and_then(Value::as_str)
            .and_then(parse_when)
        else {
            continue;
        };
        legacy.push((
            record
                .get("id")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            record
                .get("destination")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            record
                .get("post_id")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            deleted_at,
        ));
    }
    DeletedSends { audit_ids, legacy }
}

/// The local date of the most recent *pacing* post, or `None`.
fn last_public_post_date(records: &[Value], destination: Option<&str>) -> Option<NaiveDate> {
    let deleted = deleted_sends(records);
    let mut latest: Option<NaiveDate> = None;
    for record in records {
        if truthy(record.get("deleted"))
            || truthy(record.get("private"))
            || truthy(record.get("manual"))
        {
            continue;
        }
        let recorded = record.get("destination").and_then(Value::as_str);
        if let Some(wanted) = destination {
            if let Some(recorded) = recorded {
                if recorded != wanted {
                    continue;
                }
            }
        }
        let audit_id = record
            .get("audit_id")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if audit_id.is_empty() {
            let sent_at = record
                .get("posted_at")
                .and_then(Value::as_str)
                .and_then(parse_when);
            if let Some(sent_at) = sent_at {
                let retired = deleted
                    .legacy
                    .iter()
                    .any(|(id, dest, post_id, deleted_at)| {
                        record.get("id").and_then(Value::as_str) == Some(id.as_str())
                            && record.get("destination").and_then(Value::as_str)
                                == Some(dest.as_str())
                            && record.get("post_id").and_then(Value::as_str)
                                == Some(post_id.as_str())
                            && sent_at <= *deleted_at
                    });
                if retired {
                    continue;
                }
            }
        } else if deleted.audit_ids.contains(audit_id) {
            continue;
        }
        let posted = record
            .get("posted_at")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let day = posted
            .get(..10)
            .and_then(|prefix| NaiveDate::parse_from_str(prefix, "%Y-%m-%d").ok());
        if let Some(day) = day {
            if latest.is_none_or(|current| day > current) {
                latest = Some(day);
            }
        }
    }
    latest
}

// -- ffprobe on the host --------------------------------------------------

/// Why a clip could not be probed: the tool is missing, or it could not read it.
#[derive(Debug, Clone, PartialEq, Eq)]
enum ProbeError {
    /// No `ffprobe` on PATH: the limits cannot be checked (never a refusal).
    Missing,
    /// `ffprobe` ran but the file is unreadable or is not a video.
    Unreadable(String),
}

/// The `ffprobe` binary, or `None` when it is not installed.
///
/// `ffprobe` runs on the **host**, beside the renderer, never in the container.
fn find_ffprobe() -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|directory| directory.join("ffprobe"))
        .find(|candidate| candidate.is_file())
}

/// Probe a file's video stream with the host `ffprobe`.
fn probe_video_file(path: &Path) -> Result<VideoSpec, ProbeError> {
    let binary = find_ffprobe().ok_or(ProbeError::Missing)?;
    let output = std::process::Command::new(binary)
        .args([
            "-v",
            "error",
            "-print_format",
            "json",
            "-show_streams",
            "-show_format",
        ])
        .arg(path)
        .stdin(std::process::Stdio::null())
        .output()
        .map_err(|error| ProbeError::Unreadable(format!("ffprobe failed: {error}")))?;
    if !output.status.success() {
        let detail = String::from_utf8_lossy(&output.stderr).trim().to_string();
        return Err(ProbeError::Unreadable(if detail.is_empty() {
            "ffprobe could not read the file".to_string()
        } else {
            detail
        }));
    }
    let payload: Value = serde_json::from_slice(&output.stdout)
        .map_err(|error| ProbeError::Unreadable(format!("ffprobe returned non-JSON: {error}")))?;
    let stream = payload
        .get("streams")
        .and_then(Value::as_array)
        .and_then(|streams| {
            streams
                .iter()
                .find(|stream| stream.get("codec_type").and_then(Value::as_str) == Some("video"))
        })
        .ok_or_else(|| ProbeError::Unreadable("no video stream in the file".to_string()))?;
    let duration = float_field(stream, "duration")
        .filter(|value| *value != 0.0)
        .or_else(|| {
            payload
                .get("format")
                .and_then(|format| float_field(format, "duration"))
        })
        .unwrap_or(0.0);
    let fps = stream
        .get("avg_frame_rate")
        .and_then(Value::as_str)
        .filter(|rate| !rate.is_empty())
        .or_else(|| stream.get("r_frame_rate").and_then(Value::as_str))
        .map_or(0.0, parse_fps);
    Ok(VideoSpec {
        width: stream.get("width").and_then(Value::as_u64).unwrap_or(0) as u32,
        height: stream.get("height").and_then(Value::as_u64).unwrap_or(0) as u32,
        duration,
        fps,
        codec: stream
            .get("codec_name")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
    })
}

fn float_field(value: &Value, key: &str) -> Option<f64> {
    let field = value.get(key)?;
    if let Some(number) = field.as_f64() {
        return Some(number);
    }
    field.as_str().and_then(|text| text.parse::<f64>().ok())
}

fn parse_fps(value: &str) -> f64 {
    if let Some((numerator, denominator)) = value.split_once('/') {
        let numerator = numerator.parse::<f64>().unwrap_or(0.0);
        let denominator = denominator.parse::<f64>().unwrap_or(0.0);
        return if denominator == 0.0 {
            0.0
        } else {
            numerator / denominator
        };
    }
    value.parse::<f64>().unwrap_or(0.0)
}

/// Test-only stand-ins for the network, the media download and `ffprobe`.
#[cfg(test)]
#[derive(Clone, Default)]
struct TestSeams {
    publishers: BTreeMap<String, std::sync::Arc<dyn Publisher>>,
    fetch: Option<FetchStub>,
    probe: Option<Result<VideoSpec, ProbeError>>,
    media: Option<Result<Vec<u8>, String>>,
}

#[cfg(test)]
impl std::fmt::Debug for TestSeams {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("TestSeams")
            .field("publishers", &self.publishers.keys().collect::<Vec<_>>())
            .field("fetch", &self.fetch)
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
#[derive(Debug, Clone, Default)]
struct FetchStub {
    docs: BTreeMap<String, String>,
    fail: BTreeSet<String>,
    default_doc: Option<String>,
}

#[cfg(test)]
impl FetchStub {
    fn get(&self, url: &str) -> Result<String, SourceError> {
        if self.fail.contains(url) {
            return Err(SourceError::Request {
                url: url.to_string(),
                message: format!("boom {url}"),
            });
        }
        Ok(self
            .docs
            .get(url)
            .cloned()
            .or_else(|| self.default_doc.clone())
            .unwrap_or_default())
    }
}

#[cfg(test)]
mod tests {
    #![expect(
        clippy::assert_is_empty,
        reason = "an emptiness assertion reads clearer than an empty literal"
    )]
    #![expect(
        clippy::needless_pass_by_value,
        reason = "test helpers take owned fixtures"
    )]
    #![expect(
        clippy::struct_excessive_bools,
        reason = "the fake's switches are independent"
    )]

    use std::future::Future;
    use std::pin::Pin;
    use std::sync::{Arc, Mutex, MutexGuard};
    use std::task::{Context, Poll, Waker};

    use social_bot_destinations::DestinationError;
    use social_bot_destinations::base::{DirectPost, PublishResult};
    use social_bot_domain::config::{SourceConfig, SourceType};
    use social_bot_store::drafts_store;

    use super::*;

    const SOURCE_URL: &str = "https://atento.vn/sitemap.xml";
    const SITEMAP: &str = "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<urlset xmlns=\"http://www.sitemaps.org/schemas/sitemap/0.9\">\n<url><loc>https://atento.vn/blog/post-one</loc><lastmod>2026-08-18T10:00:00Z</lastmod></url>\n<url><loc>https://atento.vn/blog/post-two</loc><lastmod>2026-08-17T10:00:00Z</lastmod></url>\n</urlset>";
    const POST_HTML: &str = "<html><head>\
        <meta property=\"og:image\" content=\"https://img/og.jpg\">\
        <script type=\"application/ld+json\">\
        {\"@type\":\"BlogPosting\",\"headline\":\"Post headline\",\"description\":\"A summary\",\
        \"image\":\"https://img/cover.jpg\",\"datePublished\":\"2026-08-18T10:00:00Z\"}\
        </script></head></html>";
    const GOOD_SPEC: (u32, u32, f64, f64, &str) = (1080, 1920, 6.0, 30.0, "h264");
    const IMAGE_BYTES: &[u8] = b"\xff\xd8\xff";

    // -- helpers ----------------------------------------------------------

    fn block_on<F: Future>(future: F) -> F::Output {
        let waker = Waker::noop();
        let mut context = Context::from_waker(waker);
        let mut future = std::pin::pin!(future);
        loop {
            match future.as_mut().poll(&mut context) {
                Poll::Ready(value) => return value,
                Poll::Pending => std::thread::yield_now(),
            }
        }
    }

    fn some<T>(value: Option<T>, what: &str) -> T {
        match value {
            Some(value) => value,
            None => panic!("{what}"),
        }
    }

    fn ok<T, E: std::fmt::Debug>(value: Result<T, E>, what: &str) -> T {
        match value {
            Ok(value) => value,
            Err(error) => panic!("{what}: {error:?}"),
        }
    }

    fn temp_root() -> tempfile::TempDir {
        match tempfile::tempdir() {
            Ok(directory) => directory,
            Err(error) => panic!("cannot create a temp dir: {error}"),
        }
    }

    fn test_config(root: &Path) -> Config {
        let mut config = Config::default();
        config.review.dir = root.join("review").display().to_string();
        config.publish.dir = root.join("publish").display().to_string();
        config.ideas.dir = root.join("ideas").display().to_string();
        config.ideas.topics_file = root.join("ideas/topics.md").display().to_string();
        config.destinations.facebook.account_id = "123".to_string();
        config.sources = vec![SourceConfig {
            name: "atento-blog".to_string(),
            kind: SourceType::Sitemap,
            url: SOURCE_URL.to_string(),
            path_prefix: "/blog/".to_string(),
            lang: "vi".to_string(),
        }];
        config
    }

    fn pipeline(root: &Path) -> Pipeline {
        Pipeline::new(Paths::new(root), test_config(root))
    }

    fn seed(pipeline: &Pipeline, drafts: Vec<Draft>) {
        if let Err(error) = drafts_store::save(&pipeline.queue_path(), &drafts) {
            panic!("cannot seed the queue: {error}");
        }
    }

    fn draft(id: &str) -> Draft {
        Draft {
            id: id.to_string(),
            source: "atento-blog".to_string(),
            url: "https://atento.vn/blog/post-one".to_string(),
            title: "Title".to_string(),
            destinations: vec!["facebook".to_string()],
            ..Draft::default()
        }
    }

    fn written(id: &str) -> Draft {
        let mut draft = draft(id);
        draft.caption = "Hello".to_string();
        draft.state = State::AiDraft;
        draft
    }

    fn ids(drafts: &[Draft]) -> Vec<String> {
        drafts.iter().map(|draft| draft.id.clone()).collect()
    }

    fn scan_stub(docs: &[(&str, &str)], fail: &[&str]) -> FetchStub {
        FetchStub {
            docs: docs
                .iter()
                .map(|(url, body)| ((*url).to_string(), (*body).to_string()))
                .collect(),
            fail: fail.iter().map(|url| (*url).to_string()).collect(),
            default_doc: Some(POST_HTML.to_string()),
        }
    }

    fn append_public(pipeline: &Pipeline, days_ago: i64, extra: Value) {
        let day = (Local::now().date_naive() - chrono::Duration::days(days_ago)).to_string();
        let mut record = json!({
            "id": "older",
            "destination": "facebook",
            "posted_at": format!("{day}T10:00:00+00:00"),
        });
        if let Some(map) = record.as_object_mut() {
            if let Value::Object(extra) = extra {
                for (key, value) in extra {
                    map.insert(key, value);
                }
            }
        }
        if let Err(error) = audit::append(&pipeline.published_path(), &record) {
            panic!("cannot append the audit record: {error}");
        }
    }

    // -- a stubbed destination publisher ----------------------------------

    #[derive(Debug, Default)]
    struct FakeCalls {
        published: Vec<String>,
        deleted: Vec<String>,
        destinations_at_publish: Vec<Vec<String>>,
    }

    #[derive(Debug, Clone)]
    struct FakePublisher {
        name: &'static str,
        private: bool,
        video: bool,
        deletable: bool,
        fail: bool,
        delete_fails: bool,
        calls: Arc<Mutex<FakeCalls>>,
    }

    impl FakePublisher {
        fn new(name: &'static str) -> Self {
            Self {
                name,
                private: false,
                video: false,
                deletable: false,
                fail: false,
                delete_fails: false,
                calls: Arc::new(Mutex::new(FakeCalls::default())),
            }
        }

        fn private(name: &'static str) -> Self {
            Self {
                private: true,
                ..Self::new(name)
            }
        }

        fn deleting(name: &'static str) -> Self {
            Self {
                deletable: true,
                ..Self::new(name)
            }
        }

        fn failing(name: &'static str) -> Self {
            Self {
                fail: true,
                ..Self::new(name)
            }
        }

        fn with_video(name: &'static str, video: bool) -> Self {
            Self {
                video,
                ..Self::new(name)
            }
        }

        fn calls(&self) -> MutexGuard<'_, FakeCalls> {
            match self.calls.lock() {
                Ok(guard) => guard,
                Err(poison) => panic!("calls lock poisoned: {poison}"),
            }
        }
    }

    impl Publisher for FakePublisher {
        fn name(&self) -> &'static str {
            self.name
        }

        fn label(&self) -> &'static str {
            "Fake"
        }

        fn supports_video(&self) -> bool {
            self.video
        }

        fn supports_delete(&self) -> bool {
            self.deletable
        }

        fn configured(&self) -> bool {
            true
        }

        fn describe(&self, draft: &Draft) -> String {
            if draft.image.is_empty() {
                "POST /123/feed".to_string()
            } else {
                "POST /123/photos".to_string()
            }
        }

        fn publish<'life0, 'life1, 'async_trait>(
            &'life0 self,
            draft: &'life1 Draft,
        ) -> Pin<
            Box<dyn Future<Output = Result<PublishResult, DestinationError>> + Send + 'async_trait>,
        >
        where
            'life0: 'async_trait,
            'life1: 'async_trait,
            Self: 'async_trait,
        {
            let result = if self.fail {
                Err(DestinationError::refused("fake", "nope"))
            } else {
                let mut calls = self.calls();
                calls.published.push(draft.id.clone());
                calls
                    .destinations_at_publish
                    .push(draft.destinations.clone());
                Ok(PublishResult {
                    destination: self.name.to_string(),
                    post_id: format!("{}_9", self.name),
                    permalink: format!("https://x/{}_9", self.name),
                    private: self.private,
                })
            };
            Box::pin(std::future::ready(result))
        }

        fn delete_post<'life0, 'life1, 'async_trait>(
            &'life0 self,
            post_id: &'life1 str,
        ) -> Pin<Box<dyn Future<Output = Result<(), DestinationError>> + Send + 'async_trait>>
        where
            'life0: 'async_trait,
            'life1: 'async_trait,
            Self: 'async_trait,
        {
            self.calls().deleted.push(post_id.to_string());
            let result = if self.delete_fails {
                Err(DestinationError::refused("fake", "graph said no"))
            } else {
                Ok(())
            };
            Box::pin(std::future::ready(result))
        }

        fn describe_direct<'life0, 'life1, 'async_trait>(
            &'life0 self,
            _request: &'life1 DirectPost,
        ) -> Pin<
            Box<
                dyn Future<Output = Result<serde_json::Value, DestinationError>>
                    + Send
                    + 'async_trait,
            >,
        >
        where
            'life0: 'async_trait,
            'life1: 'async_trait,
            Self: 'async_trait,
        {
            Box::pin(std::future::ready(Ok(json!({}))))
        }

        fn direct_post<'life0, 'life1, 'async_trait>(
            &'life0 self,
            _request: &'life1 DirectPost,
        ) -> Pin<
            Box<
                dyn Future<Output = Result<serde_json::Value, DestinationError>>
                    + Send
                    + 'async_trait,
            >,
        >
        where
            'life0: 'async_trait,
            'life1: 'async_trait,
            Self: 'async_trait,
        {
            Box::pin(std::future::ready(Err(DestinationError::refused(
                "fake",
                "unsupported",
            ))))
        }
    }

    fn stub(pipeline: &mut Pipeline, publisher: FakePublisher) {
        pipeline
            .seams
            .publishers
            .insert(publisher.name.to_string(), Arc::new(publisher));
    }

    // -- scan -------------------------------------------------------------

    #[test]
    fn adds_new_drafts_then_dedupes() {
        let root = temp_root();
        let mut pipeline = pipeline(root.path());
        pipeline.seams.fetch = Some(scan_stub(&[(SOURCE_URL, SITEMAP)], &[]));

        let first = ok(block_on(pipeline.scan_sources()), "first scan");
        assert_eq!(first.queued, 2);
        assert_eq!(
            ids(&ok(pipeline.list_drafts(None), "drafts")),
            vec!["post-one", "post-two"]
        );
        let draft = some(ok(pipeline.get_draft("post-one"), "get"), "post-one");
        assert_eq!(draft.state, State::Extracted);
        assert_eq!(draft.title, "Post headline");
        assert_eq!(draft.image, "https://img/cover.jpg");

        let second = ok(block_on(pipeline.scan_sources()), "second scan");
        assert_eq!(second.queued, 0);
        assert_eq!(ok(pipeline.list_drafts(None), "drafts").len(), 2);
    }

    #[test]
    fn enrichment_failure_keeps_bare_item() {
        let root = temp_root();
        let mut pipeline = pipeline(root.path());
        let xml = "<urlset xmlns=\"http://www.sitemaps.org/schemas/sitemap/0.9\">\
            <url><loc>https://atento.vn/blog/flaky</loc></url></urlset>";
        pipeline.seams.fetch = Some(scan_stub(
            &[(SOURCE_URL, xml)],
            &["https://atento.vn/blog/flaky"],
        ));

        let result = ok(block_on(pipeline.scan_sources()), "scan");
        assert_eq!(result.queued, 1);
        assert_eq!(
            some(ok(pipeline.get_draft("flaky"), "get"), "flaky").title,
            ""
        );
        let message = result.errors[0]["error"].as_str().unwrap_or_default();
        assert!(message.starts_with("enrich"), "{message}");
    }

    #[test]
    fn limit_caps_per_source() {
        let root = temp_root();
        let mut pipeline = pipeline(root.path());
        pipeline.config.blog.max_scan = 1;
        pipeline.seams.fetch = Some(scan_stub(&[(SOURCE_URL, SITEMAP)], &[]));
        assert_eq!(ok(block_on(pipeline.scan_sources()), "scan").queued, 1);
    }

    #[test]
    fn index_source() {
        let root = temp_root();
        let mut pipeline = pipeline(root.path());
        let index_url = "https://atento.vn/blog";
        pipeline.config.sources[0] = SourceConfig {
            name: "atento-blog".to_string(),
            kind: SourceType::Index,
            url: index_url.to_string(),
            path_prefix: "/blog/".to_string(),
            lang: "vi".to_string(),
        };
        let index_html = "<html><head><script type=\"application/ld+json\">\
            {\"@type\":\"CollectionPage\",\"mainEntity\":{\"@type\":\"ItemList\",\
            \"itemListElement\":[{\"@type\":\"ListItem\",\"name\":\"Listing title\",\
            \"url\":\"https://atento.vn/blog/post-one\"}]}}</script></head></html>";
        pipeline.seams.fetch = Some(scan_stub(&[(index_url, index_html)], &[]));

        let result = ok(block_on(pipeline.scan_sources()), "scan");
        assert_eq!(
            ids(&ok(pipeline.list_drafts(None), "drafts")),
            vec!["post-one"]
        );
        assert_eq!(result.queued, 1);
        let draft = some(ok(pipeline.get_draft("post-one"), "get"), "post-one");
        // The post page's headline wins over the listing, and its image is kept.
        assert_eq!(draft.title, "Post headline");
        assert_eq!(draft.image, "https://img/cover.jpg");
    }

    #[test]
    fn source_failure_is_recorded_not_raised() {
        let root = temp_root();
        let mut pipeline = pipeline(root.path());
        pipeline.seams.fetch = Some(scan_stub(&[], &[SOURCE_URL]));
        let result = ok(block_on(pipeline.scan_sources()), "scan");
        assert_eq!(result.queued, 0);
        assert_eq!(result.errors[0]["source"].as_str(), Some("atento-blog"));
    }

    #[test]
    fn missing_lastmod_orders_last() {
        let root = temp_root();
        let mut pipeline = pipeline(root.path());
        let xml = "<urlset xmlns=\"http://www.sitemaps.org/schemas/sitemap/0.9\">\
            <url><loc>https://atento.vn/blog/no-date</loc></url>\
            <url><loc>https://atento.vn/blog/dated</loc><lastmod>2026-08-18T00:00:00Z</lastmod></url>\
            </urlset>";
        pipeline.seams.fetch = Some(scan_stub(&[(SOURCE_URL, xml)], &[]));
        ok(block_on(pipeline.scan_sources()), "scan");
        // The parser/queue order, not the display sort: undated items last.
        let stored = ok(drafts_store::load(&pipeline.queue_path()), "queue");
        assert_eq!(ids(&stored), vec!["dated", "no-date"]);
    }

    #[test]
    fn scan_keeps_the_source_cover_as_the_original() {
        let root = temp_root();
        let mut pipeline = pipeline(root.path());
        pipeline.seams.fetch = Some(scan_stub(&[(SOURCE_URL, SITEMAP)], &[]));
        ok(block_on(pipeline.scan_sources()), "scan");
        let draft = some(ok(pipeline.get_draft("post-one"), "get"), "post-one");
        assert_eq!(draft.image, "https://img/cover.jpg");
        assert_eq!(draft.source_image, "https://img/cover.jpg");
    }

    // -- scan window ------------------------------------------------------

    fn iso_days_ago(days: i64) -> String {
        (Local::now() - chrono::Duration::days(days)).to_rfc3339()
    }

    fn sitemap(entries: &[(&str, Option<&str>)]) -> String {
        use std::fmt::Write as _;

        let mut rows = String::new();
        for (slug, lastmod) in entries {
            let _ = write!(rows, "<url><loc>https://atento.vn/blog/{slug}</loc>");
            if let Some(lastmod) = lastmod {
                let _ = write!(rows, "<lastmod>{lastmod}</lastmod>");
            }
            rows.push_str("</url>");
        }
        format!("<urlset xmlns=\"http://www.sitemaps.org/schemas/sitemap/0.9\">{rows}</urlset>")
    }

    #[test]
    fn max_age_drops_items_older_than_the_window() {
        let root = temp_root();
        let mut pipeline = pipeline(root.path());
        pipeline.config.blog.max_age_days = 30;
        let recent = iso_days_ago(5);
        let ancient = iso_days_ago(120);
        let xml = sitemap(&[("recent", Some(&recent)), ("ancient", Some(&ancient))]);
        pipeline.seams.fetch = Some(scan_stub(&[(SOURCE_URL, &xml)], &[]));

        let result = ok(block_on(pipeline.scan_sources()), "scan");
        assert_eq!(
            ids(&ok(pipeline.list_drafts(None), "drafts")),
            vec!["recent"]
        );
        assert_eq!(result.queued, 1);
        assert!(ok(pipeline.get_draft("ancient"), "get").is_none());
    }

    #[test]
    fn max_age_zero_disables_the_window() {
        let root = temp_root();
        let mut pipeline = pipeline(root.path());
        pipeline.config.blog.max_age_days = 0;
        let ancient = iso_days_ago(5000);
        let xml = sitemap(&[("ancient", Some(&ancient))]);
        pipeline.seams.fetch = Some(scan_stub(&[(SOURCE_URL, &xml)], &[]));
        assert_eq!(ok(block_on(pipeline.scan_sources()), "scan").queued, 1);
    }

    #[test]
    fn undated_items_are_kept() {
        let root = temp_root();
        let mut pipeline = pipeline(root.path());
        pipeline.config.blog.max_age_days = 30;
        pipeline.config.blog.enrich = false;
        let xml = sitemap(&[("no-date", None)]);
        pipeline.seams.fetch = Some(scan_stub(&[(SOURCE_URL, &xml)], &[]));
        assert_eq!(ok(block_on(pipeline.scan_sources()), "scan").queued, 1);
    }

    #[test]
    fn an_index_item_is_dropped_once_enrichment_dates_it() {
        let root = temp_root();
        let mut pipeline = pipeline(root.path());
        pipeline.config.blog.max_age_days = 30;
        let index_url = "https://atento.vn/blog";
        pipeline.config.sources[0] = SourceConfig {
            name: "atento-blog".to_string(),
            kind: SourceType::Index,
            url: index_url.to_string(),
            path_prefix: "/blog/".to_string(),
            lang: "vi".to_string(),
        };
        let index_html = "<html><head><script type=\"application/ld+json\">\
            {\"@type\":\"CollectionPage\",\"mainEntity\":{\"@type\":\"ItemList\",\
            \"itemListElement\":[{\"@type\":\"ListItem\",\"name\":\"Old post\",\
            \"url\":\"https://atento.vn/blog/old-post\"}]}}</script></head></html>";
        let published = iso_days_ago(200);
        let post_html = format!(
            "<html><head><script type=\"application/ld+json\">\
             {{\"@type\":\"BlogPosting\",\"headline\":\"Old post\",\"datePublished\":\"{published}\"}}\
             </script></head></html>"
        );
        pipeline.seams.fetch = Some(FetchStub {
            docs: [
                (index_url.to_string(), index_html.to_string()),
                ("https://atento.vn/blog/old-post".to_string(), post_html),
            ]
            .into_iter()
            .collect(),
            fail: BTreeSet::new(),
            default_doc: Some(POST_HTML.to_string()),
        });

        let result = ok(block_on(pipeline.scan_sources()), "scan");
        assert_eq!(result.queued, 0);
        assert!(ok(pipeline.get_draft("old-post"), "get").is_none());
    }

    #[test]
    fn old_items_do_not_consume_the_cap() {
        let root = temp_root();
        let mut pipeline = pipeline(root.path());
        pipeline.config.blog.max_age_days = 30;
        pipeline.config.blog.max_scan = 1;
        let rss_url = "https://example.com/feed";
        pipeline.config.sources[0] = SourceConfig {
            name: "blog".to_string(),
            kind: SourceType::Rss,
            url: rss_url.to_string(),
            path_prefix: String::new(),
            lang: "en".to_string(),
        };
        let ancient = (Local::now() - chrono::Duration::days(400)).to_rfc2822();
        let fresh = (Local::now() - chrono::Duration::days(1)).to_rfc2822();
        let rss = format!(
            "<rss version=\"2.0\"><channel>\
             <item><title>Ancient</title><link>https://example.com/ancient</link>\
             <pubDate>{ancient}</pubDate></item>\
             <item><title>Fresh</title><link>https://example.com/fresh</link>\
             <pubDate>{fresh}</pubDate></item>\
             </channel></rss>"
        );
        pipeline.seams.fetch = Some(scan_stub(&[(rss_url, &rss)], &[]));

        ok(block_on(pipeline.scan_sources()), "scan");
        assert_eq!(
            ids(&ok(pipeline.list_drafts(None), "drafts")),
            vec!["fresh"]
        );
    }

    // -- restore the source image -----------------------------------------

    fn saved(pipeline: &Pipeline, id: &str, fields: &[(&str, &str)]) {
        let mut draft = some(ok(pipeline.get_draft(id), "get"), "draft");
        for (name, value) in fields {
            match *name {
                "source_image" => draft.source_image = (*value).to_string(),
                "image" => draft.image = (*value).to_string(),
                "url" => draft.url = (*value).to_string(),
                other => panic!("unknown field {other}"),
            }
        }
        seed(pipeline, vec![draft]);
    }

    #[test]
    fn restores_the_stored_source_image() {
        let root = temp_root();
        let mut pipeline = pipeline(root.path());
        seed(&pipeline, vec![written("post-one")]);
        saved(
            &pipeline,
            "post-one",
            &[
                ("source_image", "https://blog/cover.jpg"),
                ("image", "https://gen/one.jpg"),
            ],
        );
        pipeline.seams.fetch = Some(scan_stub(&[], &["https://atento.vn/blog/post-one"]));

        ok(
            block_on(pipeline.restore_source_image("post-one")),
            "restore",
        );
        assert_eq!(
            some(ok(pipeline.get_draft("post-one"), "get"), "post").image,
            "https://blog/cover.jpg"
        );
    }

    #[test]
    fn restoring_leaves_the_caption_untouched() {
        let root = temp_root();
        let pipeline = pipeline(root.path());
        let mut draft = written("post-one");
        draft.caption = "Giữ nguyên caption".to_string();
        seed(&pipeline, vec![draft]);
        saved(
            &pipeline,
            "post-one",
            &[
                ("source_image", "https://blog/cover.jpg"),
                ("image", "https://gen/one.jpg"),
            ],
        );
        ok(
            block_on(pipeline.restore_source_image("post-one")),
            "restore",
        );
        assert_eq!(
            some(ok(pipeline.get_draft("post-one"), "get"), "post").caption,
            "Giữ nguyên caption"
        );
    }

    #[test]
    fn recovers_the_source_image_from_the_page() {
        let root = temp_root();
        let mut pipeline = pipeline(root.path());
        seed(&pipeline, vec![written("post-one")]);
        saved(&pipeline, "post-one", &[("image", "https://gen/one.jpg")]);
        pipeline.seams.fetch = Some(scan_stub(&[], &[]));

        let draft = ok(
            block_on(pipeline.restore_source_image("post-one")),
            "restore",
        );
        assert_eq!(draft.image, "https://img/cover.jpg");
        assert_eq!(draft.source_image, "https://img/cover.jpg");
    }

    #[test]
    fn a_recovered_image_is_reused_without_fetching_again() {
        let root = temp_root();
        let mut pipeline = pipeline(root.path());
        seed(&pipeline, vec![written("post-one")]);
        saved(&pipeline, "post-one", &[("image", "https://gen/one.jpg")]);
        pipeline.seams.fetch = Some(scan_stub(&[], &[]));
        ok(
            block_on(pipeline.restore_source_image("post-one")),
            "first restore",
        );

        saved(&pipeline, "post-one", &[("image", "https://gen/two.jpg")]);
        pipeline.seams.fetch = Some(scan_stub(&[], &["https://atento.vn/blog/post-one"]));
        ok(
            block_on(pipeline.restore_source_image("post-one")),
            "second restore",
        );
        assert_eq!(
            some(ok(pipeline.get_draft("post-one"), "get"), "post").image,
            "https://img/cover.jpg"
        );
    }

    #[test]
    fn restore_unknown_draft_raises() {
        let root = temp_root();
        let pipeline = pipeline(root.path());
        assert!(matches!(
            block_on(pipeline.restore_source_image("nope")),
            Err(PipelineError::NotFound(_))
        ));
    }

    #[test]
    fn restore_without_a_source_url_raises() {
        let root = temp_root();
        let pipeline = pipeline(root.path());
        seed(&pipeline, vec![written("post-one")]);
        saved(&pipeline, "post-one", &[("url", "")]);
        match block_on(pipeline.restore_source_image("post-one")) {
            Err(PipelineError::Refused(message)) => {
                assert!(message.contains("no source URL"), "{message}");
            }
            other => panic!("want a refusal, got {other:?}"),
        }
    }

    #[test]
    fn restore_from_a_page_without_an_image_raises() {
        let root = temp_root();
        let mut pipeline = pipeline(root.path());
        seed(&pipeline, vec![written("post-one")]);
        saved(&pipeline, "post-one", &[("image", "https://gen/one.jpg")]);
        pipeline.seams.fetch = Some(FetchStub {
            docs: [(
                "https://atento.vn/blog/post-one".to_string(),
                "<html><body>hi</body></html>".to_string(),
            )]
            .into_iter()
            .collect(),
            fail: BTreeSet::new(),
            default_doc: None,
        });
        match block_on(pipeline.restore_source_image("post-one")) {
            Err(PipelineError::Refused(message)) => {
                assert!(message.contains("publishes no image"), "{message}");
            }
            other => panic!("want a refusal, got {other:?}"),
        }
    }

    #[test]
    fn restore_from_an_unreachable_page_raises() {
        let root = temp_root();
        let mut pipeline = pipeline(root.path());
        seed(&pipeline, vec![written("post-one")]);
        saved(&pipeline, "post-one", &[("image", "https://gen/one.jpg")]);
        pipeline.seams.fetch = Some(scan_stub(&[], &["https://atento.vn/blog/post-one"]));
        match block_on(pipeline.restore_source_image("post-one")) {
            Err(PipelineError::Refused(message)) => {
                assert!(
                    message.contains("could not read the source page"),
                    "{message}"
                );
            }
            other => panic!("want a refusal, got {other:?}"),
        }
    }

    // -- localize images --------------------------------------------------

    #[test]
    fn localize_moves_a_remote_non_source_image_into_the_store() {
        let root = temp_root();
        let mut pipeline = pipeline(root.path());
        seed(&pipeline, vec![written("post-one")]);
        saved(
            &pipeline,
            "post-one",
            &[
                ("image", "https://cdn.example/legacy-image.jpg"),
                ("source_image", "https://blog/cover.jpg"),
            ],
        );
        pipeline.seams.media = Some(Ok(IMAGE_BYTES.to_vec()));

        assert_eq!(
            ok(block_on(pipeline.localize_images(&[], true)), "localize"),
            1
        );
        assert_eq!(
            some(ok(pipeline.get_draft("post-one"), "get"), "post").image,
            "/images/post-one.jpg"
        );
    }

    #[test]
    fn localize_leaves_a_local_image_alone() {
        let root = temp_root();
        let mut pipeline = pipeline(root.path());
        seed(&pipeline, vec![written("post-one")]);
        saved(&pipeline, "post-one", &[("image", "/images/post-one.jpg")]);
        pipeline.seams.media = Some(Err("must not download".to_string()));
        assert_eq!(
            ok(block_on(pipeline.localize_images(&[], true)), "localize"),
            0
        );
    }

    #[test]
    fn localize_leaves_the_sources_own_cover_remote() {
        let root = temp_root();
        let mut pipeline = pipeline(root.path());
        seed(&pipeline, vec![written("post-one")]);
        let cover = "https://substackcdn.com/x.jpg";
        saved(
            &pipeline,
            "post-one",
            &[("image", cover), ("source_image", cover)],
        );
        pipeline.seams.media = Some(Err("must not download".to_string()));
        assert_eq!(
            ok(block_on(pipeline.localize_images(&[], true)), "localize"),
            0
        );
        assert_eq!(
            some(ok(pipeline.get_draft("post-one"), "get"), "post").image,
            cover
        );
    }

    #[test]
    fn a_download_failure_is_recorded_not_raised() {
        let root = temp_root();
        let mut pipeline = pipeline(root.path());
        seed(&pipeline, vec![written("post-one")]);
        saved(
            &pipeline,
            "post-one",
            &[
                ("image", "https://cdn.example/legacy-image.jpg"),
                ("source_image", "https://blog/cover.jpg"),
            ],
        );
        pipeline.seams.media = Some(Err("gone".to_string()));
        assert_eq!(
            ok(block_on(pipeline.localize_images(&[], true)), "localize"),
            0
        );
    }

    #[test]
    fn localize_unknown_draft_id_raises() {
        let root = temp_root();
        let pipeline = pipeline(root.path());
        assert!(matches!(
            block_on(pipeline.localize_images(&["nope".to_string()], false)),
            Err(PipelineError::NotFound(_))
        ));
    }

    // -- publishing -------------------------------------------------------

    #[test]
    fn publish_marks_posted_and_audits() {
        let root = temp_root();
        let mut pipeline = pipeline(root.path());
        seed(&pipeline, vec![written("post-one")]);
        let fake = FakePublisher::new("facebook");
        stub(&mut pipeline, fake.clone());

        let outcome = ok(
            block_on(pipeline.publish_draft("post-one", false, false)),
            "publish",
        );
        assert_eq!(fake.calls().published, vec!["post-one".to_string()]);
        assert_eq!(outcome.results[0].post_id, "facebook_9");
        assert_eq!(
            some(ok(pipeline.get_draft("post-one"), "get"), "post").state,
            State::Posted
        );
        let audit = ok(pipeline.list_published(), "audit");
        assert_eq!(audit[0]["post_id"].as_str(), Some("facebook_9"));
    }

    #[test]
    fn each_destination_posts_independently() {
        // A rerun fills only the gaps: a destination already posted is skipped.
        let root = temp_root();
        let mut pipeline = pipeline(root.path());
        let mut draft = written("post-one");
        draft.destinations = vec!["facebook".to_string(), "linkedin".to_string()];
        draft.record_post("facebook", "fb_1", "", false, None, &Local::now());
        seed(&pipeline, vec![draft]);
        let facebook = FakePublisher::new("facebook");
        let linkedin = FakePublisher::new("linkedin");
        stub(&mut pipeline, facebook.clone());
        stub(&mut pipeline, linkedin.clone());

        let outcome = ok(
            block_on(pipeline.publish_draft("post-one", false, false)),
            "publish",
        );
        assert_eq!(outcome.results.len(), 1);
        assert!(facebook.calls().published.is_empty());
        assert_eq!(linkedin.calls().published, vec!["post-one".to_string()]);
        assert_eq!(
            some(ok(pipeline.get_draft("post-one"), "get"), "post").state,
            State::Posted
        );
    }

    #[test]
    fn a_named_destination_posts_only_that_platform() {
        let root = temp_root();
        let mut pipeline = pipeline(root.path());
        let mut draft = written("post-one");
        draft.destinations = vec!["facebook".to_string(), "linkedin".to_string()];
        seed(&pipeline, vec![draft]);
        let facebook = FakePublisher::new("facebook");
        let linkedin = FakePublisher::new("linkedin");
        stub(&mut pipeline, facebook.clone());
        stub(&mut pipeline, linkedin.clone());

        let outcome = ok(
            block_on(pipeline.publish_draft_to("post-one", false, true, Some("facebook"))),
            "publish facebook",
        );
        assert_eq!(outcome.results.len(), 1);
        assert_eq!(facebook.calls().published, vec!["post-one".to_string()]);
        assert!(linkedin.calls().published.is_empty());
        let saved = some(ok(pipeline.get_draft("post-one"), "get"), "post");
        assert_eq!(saved.pending_destinations(), vec!["linkedin".to_string()]);
        assert_eq!(saved.state, State::AiDraft);
    }

    #[test]
    fn a_scheduled_destination_drain_leaves_the_other_platform_queued() {
        let root = temp_root();
        let mut pipeline = pipeline(root.path());
        let mut first = written("post-one");
        first.state = State::Approved;
        first.destinations = vec!["facebook".to_string(), "linkedin".to_string()];
        let mut second = written("post-two");
        second.state = State::Approved;
        second.destinations = vec!["facebook".to_string(), "linkedin".to_string()];
        seed(&pipeline, vec![first, second]);
        let facebook = FakePublisher::new("facebook");
        let linkedin = FakePublisher::new("linkedin");
        stub(&mut pipeline, facebook.clone());
        stub(&mut pipeline, linkedin.clone());

        let outcome = ok(
            block_on(pipeline.publish_scheduled_for(Some("linkedin"), Some(1))),
            "linkedin drain",
        );
        assert_eq!(outcome.posted, 1);
        assert_eq!(linkedin.calls().published, vec!["post-one".to_string()]);
        assert!(facebook.calls().published.is_empty());
        assert_eq!(
            some(ok(pipeline.get_draft("post-one"), "get"), "post").pending_destinations(),
            vec!["facebook".to_string()]
        );
        assert_eq!(
            some(ok(pipeline.get_draft("post-two"), "get"), "post").pending_destinations(),
            vec!["facebook".to_string(), "linkedin".to_string()]
        );
    }

    #[test]
    fn cannot_publish_from_extracted() {
        let root = temp_root();
        let mut pipeline = pipeline(root.path());
        seed(&pipeline, vec![draft("post-one")]);
        let fake = FakePublisher::new("facebook");
        stub(&mut pipeline, fake);
        assert!(block_on(pipeline.publish_draft("post-one", false, false)).is_err());
    }

    #[test]
    fn disabled_publishing_raises() {
        let root = temp_root();
        let mut pipeline = pipeline(root.path());
        pipeline.config.publish.enabled = false;
        seed(&pipeline, vec![written("post-one")]);
        assert!(matches!(
            block_on(pipeline.publish_draft("post-one", false, false)),
            Err(PipelineError::Refused(_))
        ));
    }

    #[test]
    fn interval_days_blocks_a_post_too_soon() {
        let root = temp_root();
        let mut pipeline = pipeline(root.path());
        pipeline.config.publish.interval_days = 2;
        seed(&pipeline, vec![written("post-one")]);
        append_public(&pipeline, 0, json!({}));
        let fake = FakePublisher::new("facebook");
        stub(&mut pipeline, fake.clone());

        match block_on(pipeline.publish_draft("post-one", false, false)) {
            Err(PipelineError::Refused(message)) => assert!(message.contains("interval")),
            other => panic!("want an interval refusal, got {other:?}"),
        }
        assert!(fake.calls().published.is_empty());
    }

    #[test]
    fn interval_days_allows_a_post_after_the_gap() {
        let root = temp_root();
        let mut pipeline = pipeline(root.path());
        pipeline.config.publish.interval_days = 2;
        seed(&pipeline, vec![written("post-one")]);
        append_public(&pipeline, 2, json!({}));
        let fake = FakePublisher::new("facebook");
        stub(&mut pipeline, fake.clone());
        ok(
            block_on(pipeline.publish_draft("post-one", false, false)),
            "publish",
        );
        assert_eq!(fake.calls().published, vec!["post-one".to_string()]);
    }

    #[test]
    fn interval_days_ignores_private_and_manual_sends() {
        let root = temp_root();
        let mut pipeline = pipeline(root.path());
        pipeline.config.publish.interval_days = 2;
        seed(&pipeline, vec![written("post-one")]);
        append_public(&pipeline, 0, json!({"id": "private", "private": true}));
        append_public(&pipeline, 0, json!({"id": "hand-made", "manual": true}));
        let fake = FakePublisher::new("facebook");
        stub(&mut pipeline, fake.clone());
        ok(
            block_on(pipeline.publish_draft("post-one", false, false)),
            "publish",
        );
        assert_eq!(fake.calls().published, vec!["post-one".to_string()]);
    }

    #[test]
    fn a_manual_send_is_never_gated_by_the_interval() {
        let root = temp_root();
        let mut pipeline = pipeline(root.path());
        pipeline.config.publish.interval_days = 2;
        seed(&pipeline, vec![written("post-one")]);
        append_public(&pipeline, 0, json!({}));
        let fake = FakePublisher::new("facebook");
        stub(&mut pipeline, fake.clone());
        ok(
            block_on(pipeline.publish_draft("post-one", false, true)),
            "publish",
        );
        assert_eq!(fake.calls().published, vec!["post-one".to_string()]);
    }

    #[test]
    fn manual_sends_are_audited_and_never_pace_the_interval() {
        let root = temp_root();
        let mut pipeline = pipeline(root.path());
        pipeline.config.publish.interval_days = 1;
        seed(&pipeline, vec![written("post-one")]);
        let fake = FakePublisher::new("facebook");
        stub(&mut pipeline, fake);
        ok(
            block_on(pipeline.publish_draft("post-one", false, true)),
            "publish",
        );
        let audit = ok(pipeline.list_published(), "audit");
        assert_eq!(audit[0]["manual"], json!(true));
        assert_eq!(pipeline.interval_remaining(None), 0);
    }

    #[test]
    fn a_private_send_keeps_the_draft_and_audits() {
        let root = temp_root();
        let mut pipeline = pipeline(root.path());
        seed(&pipeline, vec![written("post-one")]);
        let fake = FakePublisher::private("facebook");
        stub(&mut pipeline, fake.clone());

        let outcome = ok(
            block_on(pipeline.publish_draft("post-one", false, false)),
            "publish",
        );
        assert!(outcome.private);
        assert_eq!(outcome.results[0].post_id, "facebook_9");
        assert_eq!(fake.calls().published, vec!["post-one".to_string()]);
        // The draft stays reviewable so it can be posted publicly later.
        assert_eq!(
            some(ok(pipeline.get_draft("post-one"), "get"), "post").state,
            State::AiDraft
        );
        let audit = ok(pipeline.list_published(), "audit");
        assert_eq!(audit[0]["private"], json!(true));
        assert_eq!(audit[0]["post_id"].as_str(), Some("facebook_9"));
    }

    #[test]
    fn a_public_publisher_completes_the_draft_even_when_private_is_requested() {
        // LinkedIn has no unpublished mode: the send is public, so the draft
        // must complete and the audit must not call it private.
        let root = temp_root();
        let mut pipeline = pipeline(root.path());
        seed(&pipeline, vec![written("post-one")]);
        stub(&mut pipeline, FakePublisher::new("linkedin"));
        let mut draft = some(ok(pipeline.get_draft("post-one"), "get"), "post");
        draft.destinations = vec!["linkedin".to_string()];
        seed(&pipeline, vec![draft]);

        let outcome = ok(
            block_on(pipeline.publish_draft("post-one", true, false)),
            "publish",
        );
        assert!(!outcome.private);
        assert_eq!(
            some(ok(pipeline.get_draft("post-one"), "get"), "post").state,
            State::Posted
        );
        let audit = ok(pipeline.list_published(), "audit");
        assert!(audit[0].get("private").is_none());
    }

    #[test]
    fn private_sends_are_not_gated_by_the_interval() {
        let root = temp_root();
        let mut pipeline = pipeline(root.path());
        pipeline.config.publish.interval_days = 2;
        seed(&pipeline, vec![written("post-one")]);
        let fake = FakePublisher::private("facebook");
        stub(&mut pipeline, fake.clone());
        ok(
            block_on(pipeline.publish_draft("post-one", false, false)),
            "first",
        );
        ok(
            block_on(pipeline.publish_draft("post-one", false, false)),
            "second",
        );
        assert_eq!(fake.calls().published.len(), 2);
    }

    #[test]
    fn status_reports_private_mode_and_recent_posted() {
        let root = temp_root();
        let mut pipeline = pipeline(root.path());
        pipeline.config.publish.private = true;
        seed(&pipeline, vec![written("post-one")]);
        let fake = FakePublisher::private("facebook");
        stub(&mut pipeline, fake);
        ok(
            block_on(pipeline.publish_draft("post-one", false, false)),
            "publish",
        );

        let snapshot = ok(pipeline.status(), "status");
        assert_eq!(snapshot["publish"]["private"], json!(true));
        assert_eq!(snapshot["published"]["private"], json!(1));
        assert_eq!(snapshot["drafts"]["open"], json!(1));
        assert_eq!(
            snapshot["published"]["recent"][0]["post_id"].as_str(),
            Some("facebook_9")
        );
    }

    #[test]
    fn a_posted_draft_is_counted_as_posted_in_status() {
        let root = temp_root();
        let mut pipeline = pipeline(root.path());
        seed(&pipeline, vec![written("post-one")]);
        let fake = FakePublisher::new("facebook");
        stub(&mut pipeline, fake);
        ok(
            block_on(pipeline.publish_draft("post-one", false, false)),
            "publish",
        );

        let snapshot = ok(pipeline.status(), "status");
        assert_eq!(snapshot["published"]["total"], json!(1));
        assert_eq!(
            snapshot["published"]["recent"][0]["post_id"].as_str(),
            Some("facebook_9")
        );
        assert_eq!(snapshot["drafts"]["by_state"]["posted"], json!(1));
        assert_eq!(snapshot["drafts"]["open"], json!(0));
    }

    // -- the scheduled drain ----------------------------------------------

    fn approved(id: &str, day: u32) -> Draft {
        let mut draft = draft(id);
        draft.state = State::Approved;
        draft.caption = "c".to_string();
        draft.created_at = format!("2026-09-{day:02}T00:00:00+00:00");
        draft
    }

    #[test]
    fn posts_only_approved_oldest_first() {
        let root = temp_root();
        let mut pipeline = pipeline(root.path());
        seed(
            &pipeline,
            vec![approved("new", 10), approved("old", 1), {
                let mut ai = draft("ai");
                ai.state = State::AiDraft;
                ai.caption = "c".to_string();
                ai
            }],
        );
        let fake = FakePublisher::new("facebook");
        stub(&mut pipeline, fake.clone());

        let outcome = ok(block_on(pipeline.publish_scheduled()), "drain");
        assert_eq!(outcome.posted, 1);
        assert_eq!(fake.calls().published, vec!["old".to_string()]);
        assert_eq!(
            some(ok(pipeline.get_draft("old"), "get"), "old").state,
            State::Posted
        );
        // Never auto-approves.
        assert_eq!(
            some(ok(pipeline.get_draft("ai"), "get"), "ai").state,
            State::AiDraft
        );
    }

    #[test]
    fn next_scheduled_matches_what_the_poster_sends() {
        let root = temp_root();
        let mut pipeline = pipeline(root.path());
        seed(&pipeline, vec![approved("new", 10), approved("old", 1)]);
        let drafts = ok(pipeline.load_drafts(), "load");
        let upcoming = some(next_scheduled(&drafts), "next");
        assert_eq!(upcoming.id, "old");
        stub(&mut pipeline, FakePublisher::new("facebook"));
        let outcome = ok(block_on(pipeline.publish_scheduled()), "drain");
        assert_eq!(outcome.results[0].post_id, "facebook_9");
    }

    #[test]
    fn post_per_slot_caps_the_batch() {
        let root = temp_root();
        let mut pipeline = pipeline(root.path());
        pipeline.config.publish.post_per_slot = 2;
        seed(
            &pipeline,
            vec![approved("d1", 1), approved("d2", 2), approved("d3", 3)],
        );
        let fake = FakePublisher::new("facebook");
        stub(&mut pipeline, fake.clone());
        let outcome = ok(block_on(pipeline.publish_scheduled()), "drain");
        assert_eq!(outcome.posted, 2);
        assert_eq!(
            fake.calls().published,
            vec!["d1".to_string(), "d2".to_string()]
        );
    }

    #[test]
    fn stops_at_the_interval_gate() {
        let root = temp_root();
        let mut pipeline = pipeline(root.path());
        pipeline.config.publish.interval_days = 1;
        pipeline.config.publish.post_per_slot = 5;
        seed(&pipeline, vec![approved("a", 1)]);
        stub(&mut pipeline, FakePublisher::new("facebook"));
        ok(block_on(pipeline.publish_scheduled()), "first drain");

        seed(&pipeline, vec![approved("b", 2)]);
        let outcome = ok(block_on(pipeline.publish_scheduled()), "second drain");
        assert_eq!(outcome.posted, 0);
        assert!(outcome.errors.is_empty());
        assert_eq!(
            some(ok(pipeline.get_draft("b"), "get"), "b").state,
            State::Approved
        );
    }

    #[test]
    fn a_private_send_is_not_repeated_today() {
        let root = temp_root();
        let mut pipeline = pipeline(root.path());
        pipeline.config.publish.post_per_slot = 5;
        seed(&pipeline, vec![approved("a", 1)]);
        let fake = FakePublisher::private("facebook");
        stub(&mut pipeline, fake.clone());

        let first = ok(block_on(pipeline.publish_scheduled()), "first");
        assert_eq!(first.posted, 1);
        let second = ok(block_on(pipeline.publish_scheduled()), "second");
        assert_eq!(second.posted, 0);
        assert_eq!(fake.calls().published.len(), 1);
        assert_eq!(
            some(ok(pipeline.get_draft("a"), "get"), "a").state,
            State::Approved
        );
    }

    #[test]
    fn a_publisher_error_is_recorded_not_raised() {
        let root = temp_root();
        let mut pipeline = pipeline(root.path());
        pipeline.config.publish.post_per_slot = 5;
        seed(&pipeline, vec![approved("a", 1), approved("b", 2)]);
        stub(&mut pipeline, FakePublisher::failing("facebook"));

        let outcome = ok(block_on(pipeline.publish_scheduled()), "drain");
        assert_eq!(outcome.posted, 0);
        let ids: Vec<&str> = outcome.errors.iter().map(|(id, _)| id.as_str()).collect();
        assert_eq!(ids, vec!["a", "b"]);
    }

    #[test]
    fn a_scheduled_drain_on_a_disabled_pipeline_raises() {
        let root = temp_root();
        let mut pipeline = pipeline(root.path());
        pipeline.config.publish.enabled = false;
        seed(&pipeline, vec![approved("a", 1)]);
        assert!(block_on(pipeline.publish_scheduled()).is_err());
    }

    // -- retract ----------------------------------------------------------

    fn posted(pipeline: &mut Pipeline, publisher: FakePublisher) -> FakePublisher {
        seed(pipeline, vec![written("post-one")]);
        pipeline.config.publish.interval_days = 1;
        stub(pipeline, publisher.clone());
        ok(pipeline.approve_draft("post-one"), "approve");
        ok(
            block_on(pipeline.publish_draft("post-one", false, false)),
            "publish",
        );
        publisher
    }

    #[test]
    fn retract_deletes_the_post_and_puts_the_draft_back() {
        let root = temp_root();
        let mut pipeline = pipeline(root.path());
        let fake = posted(&mut pipeline, FakePublisher::deleting("facebook"));
        assert_eq!(
            some(ok(pipeline.get_draft("post-one"), "get"), "post").state,
            State::Posted
        );
        assert_eq!(pipeline.interval_remaining(Some("facebook")), 1);

        let draft = ok(
            block_on(pipeline.retract_post("post-one", "facebook")),
            "retract",
        );
        assert_eq!(fake.calls().deleted, vec!["facebook_9".to_string()]);
        assert_eq!(draft.state, State::Approved);
        assert!(!draft.posts.contains_key("facebook"));
        assert_eq!(draft.caption, "Hello");
        assert_eq!(
            ids(&ok(pipeline.scheduled_queue(), "queue")),
            vec!["post-one"]
        );
    }

    #[test]
    fn the_deleted_send_stops_pacing_the_interval() {
        let root = temp_root();
        let mut pipeline = pipeline(root.path());
        posted(&mut pipeline, FakePublisher::deleting("facebook"));
        assert_eq!(pipeline.interval_remaining(Some("facebook")), 1);
        ok(
            block_on(pipeline.retract_post("post-one", "facebook")),
            "retract",
        );
        assert_eq!(pipeline.interval_remaining(Some("facebook")), 0);
        let records = ok(pipeline.list_published(), "audit");
        assert_ne!(records[0]["deleted"], json!(true));
        assert_eq!(
            records.last().map(|r| r["deleted"].clone()),
            Some(json!(true))
        );
        assert_eq!(
            records[0]["audit_id"],
            records
                .last()
                .map(|r| r["audit_id"].clone())
                .unwrap_or_default()
        );
    }

    #[test]
    fn a_later_repost_counts_again() {
        let root = temp_root();
        let mut pipeline = pipeline(root.path());
        posted(&mut pipeline, FakePublisher::deleting("facebook"));
        ok(
            block_on(pipeline.retract_post("post-one", "facebook")),
            "retract",
        );
        assert_eq!(pipeline.interval_remaining(Some("facebook")), 0);
        ok(
            block_on(pipeline.publish_draft("post-one", false, false)),
            "repost",
        );
        assert_eq!(pipeline.interval_remaining(Some("facebook")), 1);
    }

    #[test]
    fn a_destination_that_cannot_delete_is_refused() {
        let root = temp_root();
        let mut pipeline = pipeline(root.path());
        posted(&mut pipeline, FakePublisher::new("facebook"));
        match block_on(pipeline.retract_post("post-one", "facebook")) {
            Err(PipelineError::Refused(message)) => assert!(message.contains("cannot delete")),
            other => panic!("want a refusal, got {other:?}"),
        }
        assert_eq!(
            some(ok(pipeline.get_draft("post-one"), "get"), "post").state,
            State::Posted
        );
    }

    #[test]
    fn a_draft_without_that_post_is_refused() {
        let root = temp_root();
        let pipeline = pipeline(root.path());
        seed(&pipeline, vec![written("post-one")]);
        match block_on(pipeline.retract_post("post-one", "facebook")) {
            Err(PipelineError::Refused(message)) => {
                assert!(message.contains("no facebook post"), "{message}");
            }
            other => panic!("want a refusal, got {other:?}"),
        }
    }

    #[test]
    fn a_platform_refusal_leaves_the_records_intact() {
        let root = temp_root();
        let mut pipeline = pipeline(root.path());
        let mut publisher = FakePublisher::deleting("facebook");
        publisher.delete_fails = true;
        posted(&mut pipeline, publisher);
        assert!(matches!(
            block_on(pipeline.retract_post("post-one", "facebook")),
            Err(PipelineError::Destination(_))
        ));
        let draft = some(ok(pipeline.get_draft("post-one"), "get"), "post");
        assert_eq!(draft.state, State::Posted);
        assert_eq!(draft.posts["facebook"].post_id, "facebook_9");
    }

    // -- video attach -----------------------------------------------------

    fn clip(root: &Path, name: &str, bytes: &[u8]) -> PathBuf {
        let path = root.join(name);
        if let Err(error) = std::fs::write(&path, bytes) {
            panic!("cannot write {}: {error}", path.display());
        }
        path
    }

    fn good_spec() -> VideoSpec {
        let (width, height, duration, fps, codec) = GOOD_SPEC;
        VideoSpec::new(width, height, duration, fps, codec)
    }

    #[test]
    fn attach_stores_the_clip_and_routes_facebook_only() {
        let root = temp_root();
        let mut pipeline = pipeline(root.path());
        seed(&pipeline, vec![written("post-one")]);
        pipeline.seams.probe = Some(Ok(good_spec()));
        let file = clip(root.path(), "clip.mp4", b"\x00\x00\x00\x18ftypisom");

        let draft = ok(
            pipeline.attach_video("post-one", &file, VideoMode::Post),
            "attach",
        );
        assert_eq!(draft.video, "/videos/post-one.mp4");
        assert_eq!(draft.destinations, vec!["facebook".to_string()]);
        let stored = media::video_path_for(&pipeline.paths, &pipeline.config, &draft.video);
        assert!(stored.is_some_and(|path| path.is_file()));
    }

    #[test]
    fn attach_refuses_a_clip_that_cannot_be_a_reel() {
        let root = temp_root();
        let mut pipeline = pipeline(root.path());
        seed(&pipeline, vec![written("post-one")]);
        pipeline.seams.probe = Some(Ok(VideoSpec::new(1080, 1920, 1.0, 30.0, "h264")));
        let file = clip(root.path(), "clip.mp4", b"\x00\x00\x00\x18ftypisom");

        match pipeline.attach_video("post-one", &file, VideoMode::Reel) {
            Err(PipelineError::Refused(message)) => {
                assert!(message.contains("will not publish as a Reel"), "{message}");
            }
            other => panic!("want a refusal, got {other:?}"),
        }
        assert_eq!(
            some(ok(pipeline.get_draft("post-one"), "get"), "post").video,
            ""
        );
    }

    #[test]
    fn attach_defaults_to_a_feed_video_and_takes_a_long_clip() {
        let root = temp_root();
        let mut pipeline = pipeline(root.path());
        seed(&pipeline, vec![written("post-one")]);
        pipeline.seams.probe = Some(Ok(VideoSpec::new(1920, 1080, 600.0, 30.0, "h264")));
        let file = clip(root.path(), "clip.mp4", b"\x00\x00\x00\x18ftypisom");

        let draft = ok(
            pipeline.attach_video("post-one", &file, VideoMode::Post),
            "attach",
        );
        assert_eq!(draft.video_mode, VideoMode::Post);
    }

    #[test]
    fn reel_mode_takes_a_clip_inside_the_reels_limits() {
        let root = temp_root();
        let mut pipeline = pipeline(root.path());
        seed(&pipeline, vec![written("post-one")]);
        pipeline.seams.probe = Some(Ok(good_spec()));
        let file = clip(root.path(), "clip.mp4", b"\x00\x00\x00\x18ftypisom");
        let draft = ok(
            pipeline.attach_video("post-one", &file, VideoMode::Reel),
            "attach",
        );
        assert_eq!(draft.video_mode, VideoMode::Reel);
    }

    #[test]
    fn a_missing_ffprobe_warns_but_still_attaches() {
        let root = temp_root();
        let mut pipeline = pipeline(root.path());
        seed(&pipeline, vec![written("post-one")]);
        pipeline.seams.probe = Some(Err(ProbeError::Missing));
        let file = clip(root.path(), "clip.mp4", b"\x00\x00\x00\x18ftypisom");
        let draft = ok(
            pipeline.attach_video("post-one", &file, VideoMode::Post),
            "attach",
        );
        assert_eq!(draft.video, "/videos/post-one.mp4");
    }

    #[test]
    fn an_unreadable_file_is_refused() {
        let root = temp_root();
        let pipeline = pipeline(root.path());
        seed(&pipeline, vec![written("post-one")]);
        match pipeline.attach_video(
            "post-one",
            &root.path().join("missing.mp4"),
            VideoMode::Post,
        ) {
            Err(PipelineError::Refused(message)) => assert!(message.contains("cannot read")),
            other => panic!("want a refusal, got {other:?}"),
        }
    }

    #[test]
    fn attach_replaces_a_previous_clip_of_another_type() {
        let root = temp_root();
        let mut pipeline = pipeline(root.path());
        seed(&pipeline, vec![written("post-one")]);
        pipeline.seams.probe = Some(Ok(good_spec()));
        let mp4 = clip(root.path(), "clip.mp4", b"\x00\x00\x00\x18ftypisom");
        ok(
            pipeline.attach_video("post-one", &mp4, VideoMode::Post),
            "first attach",
        );
        let webm = clip(root.path(), "clip.webm", b"\x1a\x45\xdf\xa3____");
        let draft = ok(
            pipeline.attach_video("post-one", &webm, VideoMode::Post),
            "second attach",
        );
        assert_eq!(draft.video, "/videos/post-one.webm");
        let videos = media::videos_dir(&pipeline.paths, &pipeline.config);
        assert!(!videos.join("post-one.mp4").exists());
        assert!(videos.join("post-one.webm").is_file());
    }

    #[test]
    fn attach_refuses_a_posted_draft() {
        let root = temp_root();
        let mut pipeline = pipeline(root.path());
        let mut draft = written("post-one");
        draft.state = State::Posted;
        draft.record_post("facebook", "1_2", "", false, None, &Local::now());
        seed(&pipeline, vec![draft]);
        pipeline.seams.probe = Some(Ok(good_spec()));
        let file = clip(root.path(), "clip.mp4", b"\x00\x00\x00\x18ftypisom");
        match pipeline.attach_video("post-one", &file, VideoMode::Post) {
            Err(PipelineError::Refused(message)) => {
                assert!(message.contains("already been posted"), "{message}");
            }
            other => panic!("want a refusal, got {other:?}"),
        }
    }

    #[test]
    fn detach_removes_the_file_and_keeps_the_targets() {
        let root = temp_root();
        let mut pipeline = pipeline(root.path());
        seed(&pipeline, vec![written("post-one")]);
        pipeline.seams.probe = Some(Ok(good_spec()));
        let file = clip(root.path(), "clip.mp4", b"\x00\x00\x00\x18ftypisom");
        ok(
            pipeline.attach_video("post-one", &file, VideoMode::Post),
            "attach",
        );

        let draft = ok(pipeline.detach_video("post-one"), "detach");
        assert_eq!(draft.destinations, vec!["facebook".to_string()]);
        let videos = media::videos_dir(&pipeline.paths, &pipeline.config);
        assert!(!videos.join("post-one.mp4").exists());
        assert_eq!(
            some(ok(pipeline.get_draft("post-one"), "get"), "post").video,
            ""
        );
    }

    #[test]
    fn detach_refuses_a_draft_without_a_video() {
        let root = temp_root();
        let pipeline = pipeline(root.path());
        seed(&pipeline, vec![written("post-one")]);
        match pipeline.detach_video("post-one") {
            Err(PipelineError::Refused(message)) => assert!(message.contains("has no video")),
            other => panic!("want a refusal, got {other:?}"),
        }
    }

    // -- video placement --------------------------------------------------

    fn video_draft(pipeline: &Pipeline, mode: VideoMode) {
        let mut draft = written("post-one");
        draft.video = "/videos/post-one.mp4".to_string();
        draft.video_mode = mode;
        seed(pipeline, vec![draft]);
        let videos = media::videos_dir(&pipeline.paths, &pipeline.config);
        if let Err(error) = std::fs::create_dir_all(&videos) {
            panic!("cannot create the video dir: {error}");
        }
        if let Err(error) = std::fs::write(videos.join("post-one.mp4"), b"\x00\x00\x00\x18ftypisom")
        {
            panic!("cannot write the clip: {error}");
        }
    }

    #[test]
    fn switch_to_a_feed_video_and_back() {
        let root = temp_root();
        let mut pipeline = pipeline(root.path());
        video_draft(&pipeline, VideoMode::Reel);
        pipeline.seams.probe = Some(Ok(good_spec()));
        assert_eq!(
            ok(pipeline.set_video_mode("post-one", VideoMode::Post), "post").video_mode,
            VideoMode::Post
        );
        assert_eq!(
            ok(pipeline.set_video_mode("post-one", VideoMode::Reel), "reel").video_mode,
            VideoMode::Reel
        );
    }

    #[test]
    fn switching_to_a_reel_rechecks_the_clip() {
        let root = temp_root();
        let mut pipeline = pipeline(root.path());
        video_draft(&pipeline, VideoMode::Post);
        pipeline.seams.probe = Some(Ok(VideoSpec::new(1920, 1080, 600.0, 30.0, "h264")));
        match pipeline.set_video_mode("post-one", VideoMode::Reel) {
            Err(PipelineError::Refused(message)) => {
                assert!(message.contains("will not publish as a Reel"), "{message}");
            }
            other => panic!("want a refusal, got {other:?}"),
        }
        assert_eq!(
            some(ok(pipeline.get_draft("post-one"), "get"), "post").video_mode,
            VideoMode::Post
        );
    }

    #[test]
    fn a_missing_ffprobe_never_blocks_the_switch() {
        let root = temp_root();
        let mut pipeline = pipeline(root.path());
        video_draft(&pipeline, VideoMode::Post);
        pipeline.seams.probe = Some(Err(ProbeError::Missing));
        assert_eq!(
            ok(pipeline.set_video_mode("post-one", VideoMode::Reel), "reel").video_mode,
            VideoMode::Reel
        );
    }

    #[test]
    fn a_draft_without_a_video_has_no_placement() {
        let root = temp_root();
        let pipeline = pipeline(root.path());
        seed(&pipeline, vec![written("post-one")]);
        match pipeline.set_video_mode("post-one", VideoMode::Reel) {
            Err(PipelineError::Refused(message)) => {
                assert!(message.contains("no video attached"), "{message}");
            }
            other => panic!("want a refusal, got {other:?}"),
        }
    }

    #[test]
    fn edit_draft_saves_the_placement_with_the_caption() {
        let root = temp_root();
        let mut pipeline = pipeline(root.path());
        video_draft(&pipeline, VideoMode::Reel);
        pipeline.seams.probe = Some(Ok(good_spec()));
        let request = EditRequest {
            caption: Some("Hello".to_string()),
            video_mode: Some(VideoMode::Post),
            ..EditRequest::default()
        };
        let draft = ok(pipeline.edit_draft("post-one", &request), "edit");
        assert_eq!(draft.video_mode, VideoMode::Post);
    }

    // -- video routing ----------------------------------------------------

    fn video_only(pipeline: &Pipeline, fields: &[(&str, &str)]) {
        let mut draft = written("post-one");
        draft.video = "/videos/post-one.mp4".to_string();
        for (name, value) in fields {
            match *name {
                "destinations" => {
                    draft.destinations = value
                        .split(',')
                        .filter(|v| !v.is_empty())
                        .map(str::to_string)
                        .collect();
                }
                other => panic!("unknown field {other}"),
            }
        }
        seed(pipeline, vec![draft]);
    }

    #[test]
    fn edit_draft_refuses_linkedin_on_a_video() {
        let root = temp_root();
        let pipeline = pipeline(root.path());
        video_only(&pipeline, &[]);
        let request = EditRequest {
            destinations: Some(vec!["facebook".to_string(), "linkedin".to_string()]),
            ..EditRequest::default()
        };
        match pipeline.edit_draft("post-one", &request) {
            Err(PipelineError::Refused(message)) => {
                assert!(message.contains("Facebook-only"), "{message}");
            }
            other => panic!("want a refusal, got {other:?}"),
        }
    }

    #[test]
    fn edit_draft_allows_facebook_on_a_video() {
        let root = temp_root();
        let pipeline = pipeline(root.path());
        video_only(&pipeline, &[]);
        let request = EditRequest {
            destinations: Some(vec!["facebook".to_string()]),
            ..EditRequest::default()
        };
        let draft = ok(pipeline.edit_draft("post-one", &request), "edit");
        assert_eq!(draft.destinations, vec!["facebook".to_string()]);
    }

    #[test]
    fn backfill_never_adds_linkedin_to_a_video() {
        let root = temp_root();
        let pipeline = pipeline(root.path());
        video_only(&pipeline, &[("destinations", "facebook")]);
        assert_eq!(ok(pipeline.backfill_destinations(), "backfill"), 0);
        assert_eq!(
            some(ok(pipeline.get_draft("post-one"), "get"), "post").destinations,
            vec!["facebook".to_string()]
        );
    }

    #[test]
    fn publish_refuses_a_destination_without_video_support() {
        let root = temp_root();
        let mut pipeline = pipeline(root.path());
        video_only(&pipeline, &[("destinations", "linkedin")]);
        stub(&mut pipeline, FakePublisher::with_video("linkedin", false));
        match block_on(pipeline.publish_draft("post-one", false, false)) {
            Err(PipelineError::Refused(message)) => {
                assert!(message.contains("Facebook-only"), "{message}");
            }
            other => panic!("want a refusal, got {other:?}"),
        }
    }

    #[test]
    fn a_video_without_targets_adopts_facebook_not_the_config() {
        let root = temp_root();
        let mut pipeline = pipeline(root.path());
        video_only(&pipeline, &[("destinations", "")]);
        let fake = FakePublisher::with_video("facebook", true);
        stub(&mut pipeline, fake.clone());
        ok(
            block_on(pipeline.publish_draft("post-one", false, false)),
            "publish",
        );
        assert_eq!(
            fake.calls().destinations_at_publish[0],
            vec!["facebook".to_string()]
        );
    }
}
