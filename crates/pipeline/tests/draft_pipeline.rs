//! The pipeline's queue-level behavior, ported from
//! `tests/test_draft_pipeline.py`: listing, edits, approval, ordering, the
//! publish audit and status. Publishing itself (which needs a destination) is
//! covered by the crate's unit tests.

#![expect(
    clippy::assert_is_empty,
    reason = "an emptiness assertion reads clearer than an empty literal"
)]
#![expect(
    clippy::needless_pass_by_value,
    reason = "test helpers take owned fixtures"
)]

use std::path::Path;

use serde_json::json;
use social_bot_domain::config::{Config, Mastheads, SkipDayInput};
use social_bot_domain::drafts::{Draft, State};
use social_bot_domain::ideas::Topic;
use social_bot_pipeline::{EditRequest, Pipeline, PipelineError};
use social_bot_store::{Paths, audit, drafts_store, seen};

const HOC: &str = "[Học cùng Atento]";
const DOC_BAO: &str = "[Đọc báo cùng Atento]";
const MOI_NGAY: &str = "[Mỗi ngày 1 kiến thức mới]";
const DRAFT_URL: &str = "https://atento.vn/blog/post-one";

// -- helpers --------------------------------------------------------------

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
    config
}

fn pipeline(root: &Path) -> Pipeline {
    Pipeline::new(Paths::new(root), test_config(root))
}

fn seed(pipeline: &Pipeline, drafts: Vec<Draft>) {
    if let Err(error) = drafts_store::save(&pipeline.paths.queue_path(&pipeline.config), &drafts) {
        panic!("cannot seed the queue: {error}");
    }
}

fn draft(id: &str) -> Draft {
    Draft {
        id: id.to_string(),
        source: "atento-blog".to_string(),
        url: DRAFT_URL.to_string(),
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

fn state_of(pipeline: &Pipeline, id: &str) -> State {
    some(ok(pipeline.get_draft(id), "get"), "the draft was queued").state
}

fn set_mastheads(config: &mut Config, default: &str) {
    config.publish.mastheads = Mastheads {
        choices: vec![HOC.to_string(), DOC_BAO.to_string(), MOI_NGAY.to_string()],
        default: default.to_string(),
    };
}

fn edit_caption(pipeline: &Pipeline, id: &str, caption: &str) -> Draft {
    let request = EditRequest {
        caption: Some(caption.to_string()),
        ..EditRequest::default()
    };
    ok(pipeline.edit_draft(id, &request), "edit")
}

fn append_audit(pipeline: &Pipeline, record: serde_json::Value) {
    if let Err(error) = audit::append(&pipeline.paths.published_path(&pipeline.config), &record) {
        panic!("cannot append the audit record: {error}");
    }
}

fn today() -> String {
    chrono::Local::now().date_naive().to_string()
}

// -- listing --------------------------------------------------------------

#[test]
fn list_drafts_is_newest_first() {
    let root = temp_root();
    let pipeline = pipeline(root.path());
    seed(
        &pipeline,
        vec![
            Draft {
                created_at: "2026-09-01T07:00:00+00:00".into(),
                ..draft("old")
            },
            Draft {
                created_at: "2026-09-10T07:00:00+00:00".into(),
                ..draft("new")
            },
            Draft {
                created_at: "2026-09-05T07:00:00+00:00".into(),
                ..draft("mid")
            },
        ],
    );
    let open = [State::Extracted, State::AiDraft];
    assert_eq!(
        ids(&ok(pipeline.list_drafts(Some(&open)), "drafts")),
        vec!["new", "mid", "old"]
    );
}

#[test]
fn sorts_by_source_date_not_queue_time() {
    let root = temp_root();
    let pipeline = pipeline(root.path());
    seed(
        &pipeline,
        vec![
            Draft {
                published: "2026-08-01T00:00:00Z".into(),
                created_at: "2026-09-11T15:20:10+00:00".into(),
                ..draft("old-post")
            },
            Draft {
                published: "2026-09-10T00:00:00Z".into(),
                created_at: "2026-09-11T15:20:00+00:00".into(),
                ..draft("new-post")
            },
        ],
    );
    let open = [State::Extracted, State::AiDraft];
    assert_eq!(
        ids(&ok(pipeline.list_drafts(Some(&open)), "drafts")),
        vec!["new-post", "old-post"]
    );
}

#[test]
fn rfc822_source_dates_sort_correctly() {
    let root = temp_root();
    let pipeline = pipeline(root.path());
    seed(
        &pipeline,
        vec![
            Draft {
                published: "Sun, 16 Aug 2026 00:00:00 GMT".into(),
                ..draft("aug")
            },
            Draft {
                published: "Tue, 08 Sep 2026 00:00:00 GMT".into(),
                ..draft("sep")
            },
        ],
    );
    let open = [State::Extracted, State::AiDraft];
    assert_eq!(
        ids(&ok(pipeline.list_drafts(Some(&open)), "drafts")),
        vec!["sep", "aug"]
    );
}

#[test]
fn unparseable_date_falls_back_to_queue_time() {
    let root = temp_root();
    let pipeline = pipeline(root.path());
    seed(
        &pipeline,
        vec![
            Draft {
                published: "last Tuesday".into(),
                created_at: "2026-09-10T12:00:00+00:00".into(),
                ..draft("bad-date")
            },
            Draft {
                published: "2026-09-01T00:00:00Z".into(),
                ..draft("dated")
            },
        ],
    );
    let open = [State::Extracted, State::AiDraft];
    assert_eq!(
        ids(&ok(pipeline.list_drafts(Some(&open)), "drafts")),
        vec!["bad-date", "dated"]
    );
}

#[test]
fn updated_at_is_the_fallback_sort_key() {
    let root = temp_root();
    let pipeline = pipeline(root.path());
    seed(
        &pipeline,
        vec![
            Draft {
                updated_at: "2026-09-02T00:00:00+00:00".into(),
                ..draft("a")
            },
            Draft {
                updated_at: "2026-09-03T00:00:00+00:00".into(),
                ..draft("b")
            },
        ],
    );
    let open = [State::Extracted, State::AiDraft];
    assert_eq!(
        ids(&ok(pipeline.list_drafts(Some(&open)), "drafts")),
        vec!["b", "a"]
    );
}

#[test]
fn state_filter_still_applies() {
    let root = temp_root();
    let pipeline = pipeline(root.path());
    seed(
        &pipeline,
        vec![
            Draft {
                created_at: "2026-09-02T00:00:00+00:00".into(),
                ..draft("e")
            },
            Draft {
                created_at: "2026-09-03T00:00:00+00:00".into(),
                state: State::Posted,
                ..draft("p")
            },
        ],
    );
    let open = [State::Extracted, State::AiDraft];
    assert_eq!(
        ids(&ok(pipeline.list_drafts(Some(&open)), "drafts")),
        vec!["e"]
    );
}

// -- edits ----------------------------------------------------------------

#[test]
fn edit_splits_hashtags() {
    let root = temp_root();
    let pipeline = pipeline(root.path());
    seed(&pipeline, vec![draft("post-one")]);
    edit_caption(&pipeline, "post-one", "c");
    let request = EditRequest {
        caption: Some("edited".to_string()),
        hashtags: Some("#a, #b".to_string()),
        ..EditRequest::default()
    };
    let draft = ok(pipeline.edit_draft("post-one", &request), "edit");
    assert_eq!(draft.caption, "edited");
    assert_eq!(draft.hashtags, vec!["#a".to_string(), "#b".to_string()]);
}

#[test]
fn edit_sets_the_destinations() {
    let root = temp_root();
    let pipeline = pipeline(root.path());
    seed(&pipeline, vec![draft("post-one")]);
    let request = EditRequest {
        destinations: Some(vec!["linkedin".to_string()]),
        ..EditRequest::default()
    };
    assert_eq!(
        ok(pipeline.edit_draft("post-one", &request), "edit").destinations,
        vec!["linkedin".to_string()]
    );
}

#[test]
fn edit_replaces_destinations_without_duplicates() {
    let root = temp_root();
    let pipeline = pipeline(root.path());
    seed(&pipeline, vec![draft("post-one")]);
    let request = EditRequest {
        destinations: Some(vec![
            "facebook".to_string(),
            "linkedin".to_string(),
            "facebook".to_string(),
        ]),
        ..EditRequest::default()
    };
    assert_eq!(
        ok(pipeline.edit_draft("post-one", &request), "edit").destinations,
        vec!["facebook".to_string(), "linkedin".to_string()]
    );
}

#[test]
fn edit_leaves_destinations_when_omitted() {
    let root = temp_root();
    let pipeline = pipeline(root.path());
    seed(&pipeline, vec![draft("post-one")]);
    assert_eq!(
        edit_caption(&pipeline, "post-one", "edited").destinations,
        vec!["facebook"]
    );
}

#[test]
fn edit_refuses_an_unknown_destination() {
    let root = temp_root();
    let pipeline = pipeline(root.path());
    seed(&pipeline, vec![draft("post-one")]);
    let request = EditRequest {
        destinations: Some(vec!["mastodon".to_string()]),
        ..EditRequest::default()
    };
    assert!(pipeline.edit_draft("post-one", &request).is_err());
}

#[test]
fn edit_refuses_an_empty_destination_list() {
    let root = temp_root();
    let pipeline = pipeline(root.path());
    seed(&pipeline, vec![draft("post-one")]);
    let request = EditRequest {
        destinations: Some(Vec::new()),
        ..EditRequest::default()
    };
    assert!(pipeline.edit_draft("post-one", &request).is_err());
}

#[test]
fn saving_a_caption_moves_an_extracted_draft_to_ai_draft() {
    let root = temp_root();
    let pipeline = pipeline(root.path());
    seed(&pipeline, vec![draft("post-one")]);
    assert_eq!(
        edit_caption(&pipeline, "post-one", "Một bài viết.").state,
        State::AiDraft
    );
    assert_eq!(state_of(&pipeline, "post-one"), State::AiDraft);
}

#[test]
fn an_empty_caption_keeps_the_draft_extracted() {
    let root = temp_root();
    let pipeline = pipeline(root.path());
    seed(&pipeline, vec![draft("post-one")]);
    assert_eq!(
        edit_caption(&pipeline, "post-one", "   ").state,
        State::Extracted
    );
}

#[test]
fn a_written_caption_can_be_approved() {
    let root = temp_root();
    let pipeline = pipeline(root.path());
    seed(&pipeline, vec![draft("post-one")]);
    edit_caption(&pipeline, "post-one", "Một bài viết.");
    assert_eq!(
        ok(pipeline.approve_draft("post-one"), "approve").state,
        State::Approved
    );
}

#[test]
fn an_extracted_draft_cannot_be_approved_without_a_caption() {
    let root = temp_root();
    let pipeline = pipeline(root.path());
    seed(&pipeline, vec![draft("post-one")]);
    assert!(pipeline.approve_draft("post-one").is_err());
}

#[test]
fn reject() {
    let root = temp_root();
    let pipeline = pipeline(root.path());
    seed(&pipeline, vec![draft("post-one")]);
    assert_eq!(
        ok(pipeline.reject_draft("post-one"), "reject").state,
        State::Rejected
    );
}

#[test]
fn unknown_draft_raises() {
    let root = temp_root();
    let pipeline = pipeline(root.path());
    assert!(
        pipeline
            .edit_draft(
                "nope",
                &EditRequest {
                    caption: Some("x".into()),
                    ..EditRequest::default()
                }
            )
            .is_err()
    );
}

// -- caption lint ---------------------------------------------------------

#[test]
fn stores_lint_on_the_draft() {
    let root = temp_root();
    let pipeline = pipeline(root.path());
    seed(&pipeline, vec![draft("post-one")]);
    let draft = edit_caption(&pipeline, "post-one", "Đây là một cuộc cách mạng.");
    let codes: Vec<&str> = draft
        .lint
        .iter()
        .map(|warning| warning.code.as_str())
        .collect();
    assert_eq!(codes, vec!["hype"]);
    // The warnings round-trip through the queue, so /review/{id} can show them.
    assert!(
        !some(ok(pipeline.get_draft("post-one"), "get"), "draft")
            .lint
            .is_empty()
    );
}

#[test]
fn clean_caption_has_no_warnings() {
    let root = temp_root();
    let pipeline = pipeline(root.path());
    seed(&pipeline, vec![draft("post-one")]);
    let draft = edit_caption(
        &pipeline,
        "post-one",
        "Cuộc họp vừa bắt đầu.\n\nMột câu dài hơn hẳn ở đây để nhịp không đều chút nào.",
    );
    assert!(draft.lint.is_empty());
}

#[test]
fn flags_a_repeated_hook_against_recent_captions() {
    let root = temp_root();
    let pipeline = pipeline(root.path());
    let mut prior = draft("prior");
    prior.state = State::AiDraft;
    prior.caption = "Cuộc họp vừa bắt đầu.\n\nThân bài khác hẳn.".to_string();
    prior.updated_at = "2026-09-09T00:00:00+00:00".to_string();
    seed(&pipeline, vec![prior, draft("post-one")]);

    let draft = edit_caption(
        &pipeline,
        "post-one",
        "Cuộc họp vừa bắt đầu.\n\nMột thân bài hoàn toàn mới.",
    );
    let codes: Vec<&str> = draft
        .lint
        .iter()
        .map(|warning| warning.code.as_str())
        .collect();
    assert!(codes.contains(&"repeated-hook"), "{codes:?}");
}

#[test]
fn edit_re_lints_the_caption() {
    let root = temp_root();
    let pipeline = pipeline(root.path());
    seed(&pipeline, vec![draft("post-one")]);
    edit_caption(
        &pipeline,
        "post-one",
        "Một câu sạch.\n\nThêm một dòng khác hẳn độ dài.",
    );
    let draft = edit_caption(&pipeline, "post-one", "Đây là một cuộc cách mạng.");
    let codes: Vec<&str> = draft
        .lint
        .iter()
        .map(|warning| warning.code.as_str())
        .collect();
    assert_eq!(codes, vec!["hype"]);
}

// -- masthead backfill ----------------------------------------------------

#[test]
fn masthead_fills_the_default_when_missing() {
    let root = temp_root();
    let mut config = test_config(root.path());
    set_mastheads(&mut config, DOC_BAO);
    let pipeline = Pipeline::new(Paths::new(root.path()), config);
    let mut own = draft("own");
    own.state = State::AiDraft;
    own.caption = "Bài của Atento".to_string();
    let mut ext = draft("ext");
    ext.state = State::AiDraft;
    ext.caption = "Bài ngoài".to_string();
    seed(&pipeline, vec![own, ext]);

    assert_eq!(ok(pipeline.apply_masthead(&[], None), "masthead"), 2);
    assert_eq!(
        some(ok(pipeline.get_draft("own"), "get"), "own").caption,
        format!("{DOC_BAO}\n\nBài của Atento")
    );
    assert_eq!(
        some(ok(pipeline.get_draft("ext"), "get"), "ext").caption,
        format!("{DOC_BAO}\n\nBài ngoài")
    );
}

#[test]
fn masthead_never_replaces_a_chosen_label() {
    let root = temp_root();
    let mut config = test_config(root.path());
    set_mastheads(&mut config, DOC_BAO);
    let pipeline = Pipeline::new(Paths::new(root.path()), config);
    let mut ext = draft("ext");
    ext.state = State::AiDraft;
    ext.caption = format!("{HOC}\n\nBài đáng học");
    seed(&pipeline, vec![ext]);

    assert_eq!(ok(pipeline.apply_masthead(&[], None), "masthead"), 0);
    assert_eq!(
        some(ok(pipeline.get_draft("ext"), "get"), "ext").caption,
        format!("{HOC}\n\nBài đáng học")
    );
}

#[test]
fn masthead_is_idempotent() {
    let root = temp_root();
    let mut config = test_config(root.path());
    set_mastheads(&mut config, DOC_BAO);
    let pipeline = Pipeline::new(Paths::new(root.path()), config);
    let mut ext = draft("ext");
    ext.state = State::AiDraft;
    ext.caption = "Hello".to_string();
    seed(&pipeline, vec![ext]);

    assert_eq!(ok(pipeline.apply_masthead(&[], None), "first"), 1);
    assert_eq!(ok(pipeline.apply_masthead(&[], None), "second"), 0);
    assert_eq!(
        some(ok(pipeline.get_draft("ext"), "get"), "ext").caption,
        format!("{DOC_BAO}\n\nHello")
    );
}

#[test]
fn masthead_never_touches_the_image() {
    let root = temp_root();
    let mut config = test_config(root.path());
    set_mastheads(&mut config, DOC_BAO);
    let pipeline = Pipeline::new(Paths::new(root.path()), config);
    let mut ext = draft("ext");
    ext.state = State::AiDraft;
    ext.caption = "Hello".to_string();
    ext.image = "https://img/a.jpg".to_string();
    seed(&pipeline, vec![ext]);

    ok(pipeline.apply_masthead(&[], None), "masthead");
    assert_eq!(
        some(ok(pipeline.get_draft("ext"), "get"), "ext").image,
        "https://img/a.jpg"
    );
}

#[test]
fn masthead_skips_captionless_and_closed_drafts() {
    let root = temp_root();
    let mut config = test_config(root.path());
    set_mastheads(&mut config, DOC_BAO);
    let pipeline = Pipeline::new(Paths::new(root.path()), config);
    let mut none = draft("none");
    none.state = State::AiDraft;
    let mut posted = draft("posted");
    posted.state = State::Posted;
    posted.caption = "Old".to_string();
    let mut ok_draft = draft("ok");
    ok_draft.state = State::AiDraft;
    ok_draft.caption = "Hello".to_string();
    seed(&pipeline, vec![none, posted, ok_draft]);

    ok(pipeline.apply_masthead(&[], None), "masthead");
    assert_eq!(
        some(ok(pipeline.get_draft("posted"), "get"), "posted").caption,
        "Old"
    );
    assert!(
        some(ok(pipeline.get_draft("none"), "get"), "none")
            .caption
            .is_empty()
    );
    assert_eq!(
        some(ok(pipeline.get_draft("ok"), "get"), "ok").caption,
        format!("{DOC_BAO}\n\nHello")
    );
}

#[test]
fn masthead_only_touches_the_selected_drafts() {
    let root = temp_root();
    let mut config = test_config(root.path());
    set_mastheads(&mut config, DOC_BAO);
    let pipeline = Pipeline::new(Paths::new(root.path()), config);
    let mut a = draft("a");
    a.state = State::AiDraft;
    a.caption = "A".to_string();
    let mut b = draft("b");
    b.state = State::AiDraft;
    b.caption = "B".to_string();
    seed(&pipeline, vec![a, b]);

    assert_eq!(
        ok(
            pipeline.apply_masthead(&["b".to_string()], None),
            "masthead"
        ),
        1
    );
    assert_eq!(some(ok(pipeline.get_draft("a"), "get"), "a").caption, "A");
    assert_eq!(
        some(ok(pipeline.get_draft("b"), "get"), "b").caption,
        format!("{DOC_BAO}\n\nB")
    );
}

#[test]
fn masthead_unknown_draft_raises() {
    let root = temp_root();
    let mut config = test_config(root.path());
    set_mastheads(&mut config, DOC_BAO);
    let pipeline = Pipeline::new(Paths::new(root.path()), config);
    let mut a = draft("a");
    a.state = State::AiDraft;
    a.caption = "A".to_string();
    seed(&pipeline, vec![a]);
    assert!(matches!(
        pipeline.apply_masthead(&["nope".to_string()], None),
        Err(PipelineError::NotFound(_))
    ));
}

#[test]
fn masthead_unconfigured_raises() {
    let root = temp_root();
    let pipeline = pipeline(root.path());
    let mut a = draft("a");
    a.state = State::AiDraft;
    a.caption = "A".to_string();
    seed(&pipeline, vec![a]);
    match pipeline.apply_masthead(&[], None) {
        Err(PipelineError::Refused(message)) => assert!(message.contains("no default masthead")),
        other => panic!("want a refusal, got {other:?}"),
    }
}

// -- destination backfill -------------------------------------------------

fn backfill_config(root: &Path) -> Pipeline {
    let mut config = test_config(root);
    config.publish.destinations = vec!["facebook".to_string(), "linkedin".to_string()];
    Pipeline::new(Paths::new(root), config)
}

#[test]
fn backfill_unions_a_facebook_only_draft_onto_both() {
    let root = temp_root();
    let pipeline = backfill_config(root.path());
    seed(&pipeline, vec![written("a")]);
    assert_eq!(ok(pipeline.backfill_destinations(), "backfill"), 1);
    assert_eq!(
        some(ok(pipeline.get_draft("a"), "get"), "a").destinations,
        vec!["facebook".to_string(), "linkedin".to_string()]
    );
}

#[test]
fn backfill_leaves_a_fully_routed_draft_alone() {
    let root = temp_root();
    let pipeline = backfill_config(root.path());
    let mut a = written("a");
    a.destinations = vec!["facebook".to_string(), "linkedin".to_string()];
    seed(&pipeline, vec![a]);
    assert_eq!(ok(pipeline.backfill_destinations(), "backfill"), 0);
}

#[test]
fn backfill_fills_an_empty_target_with_the_configured_set() {
    let root = temp_root();
    let pipeline = backfill_config(root.path());
    let mut a = written("a");
    a.destinations = Vec::new();
    seed(&pipeline, vec![a]);
    assert_eq!(ok(pipeline.backfill_destinations(), "backfill"), 1);
    assert_eq!(
        some(ok(pipeline.get_draft("a"), "get"), "a").destinations,
        vec!["facebook".to_string(), "linkedin".to_string()]
    );
}

#[test]
fn backfill_is_idempotent() {
    let root = temp_root();
    let pipeline = backfill_config(root.path());
    seed(&pipeline, vec![written("a")]);
    assert_eq!(ok(pipeline.backfill_destinations(), "backfill"), 1);
    assert_eq!(ok(pipeline.backfill_destinations(), "backfill"), 0);
}

#[test]
fn backfill_never_touches_caption_image_or_state() {
    let root = temp_root();
    let pipeline = backfill_config(root.path());
    let mut a = written("a");
    a.state = State::Approved;
    a.caption = "Hi".to_string();
    a.image = "https://img/a.jpg".to_string();
    seed(&pipeline, vec![a]);
    ok(pipeline.backfill_destinations(), "backfill");
    let draft = some(ok(pipeline.get_draft("a"), "get"), "a");
    assert_eq!(draft.caption, "Hi");
    assert_eq!(draft.image, "https://img/a.jpg");
    assert_eq!(draft.state, State::Approved);
}

#[test]
fn backfill_unknown_destination_raises() {
    let root = temp_root();
    let mut config = test_config(root.path());
    config.publish.destinations = vec!["mastodon".to_string()];
    let pipeline = Pipeline::new(Paths::new(root.path()), config);
    seed(&pipeline, vec![written("a")]);
    assert!(pipeline.backfill_destinations().is_err());
}

// -- the post queue -------------------------------------------------------

fn approved(id: &str, day: u32) -> Draft {
    let mut draft = draft(id);
    draft.state = State::Approved;
    draft.caption = "c".to_string();
    draft.created_at = format!("2026-09-{day:02}T00:00:00+00:00");
    draft
}

fn queue_ids(pipeline: &Pipeline) -> Vec<String> {
    ids(&ok(pipeline.scheduled_queue(), "queue"))
}

#[test]
fn unranked_queue_is_unchanged_oldest_first() {
    let root = temp_root();
    let pipeline = pipeline(root.path());
    seed(&pipeline, vec![approved("b", 5), approved("a", 1)]);
    assert_eq!(queue_ids(&pipeline), vec!["a", "b"]);
}

#[test]
fn a_ranked_draft_moves_ahead_of_the_fifo_tail() {
    let root = temp_root();
    let pipeline = pipeline(root.path());
    let mut b = approved("b", 5);
    b.queue_order = 1;
    seed(&pipeline, vec![approved("a", 1), b]);
    assert_eq!(queue_ids(&pipeline), vec!["b", "a"]);
}

#[test]
fn ranks_order_the_ranked_block() {
    let root = temp_root();
    let pipeline = pipeline(root.path());
    let mut a = approved("a", 1);
    a.queue_order = 2;
    let mut b = approved("b", 5);
    b.queue_order = 1;
    seed(&pipeline, vec![a, b, approved("c", 9)]);
    assert_eq!(queue_ids(&pipeline), vec!["b", "a", "c"]);
}

#[test]
fn a_later_approved_unranked_draft_sorts_last() {
    let root = temp_root();
    let pipeline = pipeline(root.path());
    let mut a = approved("a", 5);
    a.queue_order = 1;
    let mut b = approved("b", 6);
    b.queue_order = 2;
    seed(&pipeline, vec![a, b, approved("c", 1)]);
    assert_eq!(queue_ids(&pipeline), vec!["a", "b", "c"]);
}

#[test]
fn non_queued_drafts_are_ignored() {
    let root = temp_root();
    let pipeline = pipeline(root.path());
    let mut a = approved("a", 1);
    a.queue_order = 2;
    let mut b = approved("b", 5);
    b.queue_order = 1;
    let mut ai = draft("ai");
    ai.state = State::AiDraft;
    ai.caption = "c".to_string();
    let mut posted = draft("posted");
    posted.state = State::Posted;
    seed(&pipeline, vec![a, b, ai, posted]);
    assert_eq!(queue_ids(&pipeline), vec!["b", "a"]);
}

#[test]
fn move_up_swaps_with_the_neighbour() {
    let root = temp_root();
    let pipeline = pipeline(root.path());
    seed(
        &pipeline,
        vec![approved("a", 1), approved("b", 2), approved("c", 3)],
    );
    ok(pipeline.move_in_queue("c", "up"), "move");
    assert_eq!(queue_ids(&pipeline), vec!["a", "c", "b"]);
}

#[test]
fn move_down_swaps_with_the_neighbour() {
    let root = temp_root();
    let pipeline = pipeline(root.path());
    seed(
        &pipeline,
        vec![approved("a", 1), approved("b", 2), approved("c", 3)],
    );
    ok(pipeline.move_in_queue("a", "down"), "move");
    assert_eq!(queue_ids(&pipeline), vec!["b", "a", "c"]);
}

#[test]
fn move_to_top_and_bottom() {
    let root = temp_root();
    let pipeline = pipeline(root.path());
    seed(
        &pipeline,
        vec![approved("a", 1), approved("b", 2), approved("c", 3)],
    );
    ok(pipeline.move_in_queue("c", "top"), "top");
    assert_eq!(queue_ids(&pipeline), vec!["c", "a", "b"]);
    ok(pipeline.move_in_queue("c", "bottom"), "bottom");
    assert_eq!(queue_ids(&pipeline), vec!["a", "b", "c"]);
}

#[test]
fn move_at_the_ends_is_a_noop() {
    let root = temp_root();
    let pipeline = pipeline(root.path());
    seed(&pipeline, vec![approved("a", 1), approved("b", 2)]);
    ok(pipeline.move_in_queue("a", "up"), "up");
    ok(pipeline.move_in_queue("b", "down"), "down");
    assert_eq!(queue_ids(&pipeline), vec!["a", "b"]);
}

#[test]
fn move_unknown_direction_raises() {
    let root = temp_root();
    let pipeline = pipeline(root.path());
    seed(&pipeline, vec![approved("a", 1)]);
    assert!(pipeline.move_in_queue("a", "sideways").is_err());
}

#[test]
fn move_rejects_a_draft_outside_the_queue() {
    let root = temp_root();
    let pipeline = pipeline(root.path());
    let mut ai = draft("ai");
    ai.state = State::AiDraft;
    ai.caption = "c".to_string();
    seed(&pipeline, vec![approved("a", 1), ai]);
    match pipeline.move_in_queue("ai", "up") {
        Err(PipelineError::Refused(message)) => {
            assert!(message.contains("not in the post queue"), "{message}");
        }
        other => panic!("want a refusal, got {other:?}"),
    }
}

#[test]
fn move_normalizes_the_ranks() {
    let root = temp_root();
    let pipeline = pipeline(root.path());
    seed(
        &pipeline,
        vec![approved("a", 1), approved("b", 2), approved("c", 3)],
    );
    ok(pipeline.move_in_queue("c", "top"), "move");
    let stored = ok(
        drafts_store::load(&pipeline.paths.queue_path(&pipeline.config)),
        "load",
    );
    let ranks: Vec<(String, i64)> = stored
        .iter()
        .map(|draft| (draft.id.clone(), draft.queue_order))
        .collect();
    assert_eq!(
        ranks,
        vec![
            ("a".to_string(), 2),
            ("b".to_string(), 3),
            ("c".to_string(), 1)
        ]
    );
}

#[test]
fn set_queue_order_takes_a_subset() {
    let root = temp_root();
    let pipeline = pipeline(root.path());
    seed(
        &pipeline,
        vec![
            approved("a", 1),
            approved("b", 2),
            approved("c", 3),
            approved("d", 4),
        ],
    );
    ok(
        pipeline.set_queue_order(&["d".to_string(), "b".to_string()]),
        "order",
    );
    assert_eq!(queue_ids(&pipeline), vec!["a", "d", "c", "b"]);
}

#[test]
fn set_queue_order_rejects_unknown_and_duplicate_ids() {
    let root = temp_root();
    let pipeline = pipeline(root.path());
    seed(&pipeline, vec![approved("a", 1), approved("b", 2)]);
    match pipeline.set_queue_order(&["a".to_string(), "nope".to_string()]) {
        Err(PipelineError::Refused(message)) => {
            assert!(message.contains("not in the post queue"), "{message}");
        }
        other => panic!("want a refusal, got {other:?}"),
    }
    match pipeline.set_queue_order(&["a".to_string(), "a".to_string()]) {
        Err(PipelineError::Refused(message)) => assert!(message.contains("duplicate"), "{message}"),
        other => panic!("want a refusal, got {other:?}"),
    }
}

#[test]
fn reset_queue_order_restores_the_default() {
    let root = temp_root();
    let pipeline = pipeline(root.path());
    let mut a = approved("a", 1);
    a.queue_order = 2;
    let mut b = approved("b", 5);
    b.queue_order = 1;
    seed(&pipeline, vec![a, b]);
    assert_eq!(queue_ids(&pipeline), vec!["b", "a"]);
    assert_eq!(ok(pipeline.reset_queue_order(), "reset"), 2);
    assert_eq!(queue_ids(&pipeline), vec!["a", "b"]);
    assert_eq!(ok(pipeline.reset_queue_order(), "reset again"), 0);
}

// -- approval -------------------------------------------------------------

#[test]
fn approve_queues_without_posting() {
    let root = temp_root();
    let pipeline = pipeline(root.path());
    seed(&pipeline, vec![written("post-one")]);
    assert_eq!(
        ok(pipeline.approve_draft("post-one"), "approve").state,
        State::Approved
    );
    assert!(!pipeline.paths.published_path(&pipeline.config).exists());
}

#[test]
fn approve_unknown_draft_raises() {
    let root = temp_root();
    let pipeline = pipeline(root.path());
    assert!(pipeline.approve_draft("nope").is_err());
}

#[test]
fn approve_refuses_a_body_over_a_destination_cap() {
    let root = temp_root();
    let pipeline = pipeline(root.path());
    let mut draft = written("post-one");
    draft.caption = "x".repeat(2990);
    draft.destinations = vec!["facebook".to_string(), "linkedin".to_string()];
    seed(&pipeline, vec![draft]);
    let length = some(ok(pipeline.get_draft("post-one"), "get"), "draft")
        .post_text()
        .chars()
        .count();
    let over = length - 3000;
    assert!(over > 0);

    match pipeline.approve_draft("post-one") {
        Err(PipelineError::Refused(message)) => {
            assert!(
                message.contains(&format!("trim {over}, or untick LinkedIn")),
                "{message}"
            );
        }
        other => panic!("want a refusal, got {other:?}"),
    }
    assert_eq!(state_of(&pipeline, "post-one"), State::AiDraft);
}

#[test]
fn approve_allows_the_same_body_once_linkedin_is_unticked() {
    let root = temp_root();
    let pipeline = pipeline(root.path());
    let mut draft = written("post-one");
    draft.caption = "x".repeat(2990);
    draft.destinations = vec!["facebook".to_string(), "linkedin".to_string()];
    seed(&pipeline, vec![draft]);
    assert!(pipeline.approve_draft("post-one").is_err());
    let request = EditRequest {
        destinations: Some(vec!["facebook".to_string()]),
        ..EditRequest::default()
    };
    ok(pipeline.edit_draft("post-one", &request), "edit");
    assert_eq!(
        ok(pipeline.approve_draft("post-one"), "approve").state,
        State::Approved
    );
}

#[test]
fn approve_allows_a_body_at_the_cap() {
    let root = temp_root();
    let pipeline = pipeline(root.path());
    let mut draft = written("post-one");
    let suffix = format!("\n\nBài gốc: {DRAFT_URL}");
    draft.caption = "x".repeat(3000 - suffix.chars().count());
    draft.destinations = vec!["linkedin".to_string()];
    seed(&pipeline, vec![draft]);
    assert_eq!(
        some(ok(pipeline.get_draft("post-one"), "get"), "draft")
            .post_text()
            .chars()
            .count(),
        3000
    );
    assert_eq!(
        ok(pipeline.approve_draft("post-one"), "approve").state,
        State::Approved
    );
}

#[test]
fn overflow_names_each_destination_in_routing_order() {
    let root = temp_root();
    let pipeline = pipeline(root.path());
    let mut draft = written("post-one");
    draft.caption = "x".repeat(4000);
    draft.destinations = vec!["linkedin".to_string()];
    let overflow = pipeline.text_overflow(&draft);
    assert_eq!(overflow.len(), 1);
    assert_eq!(overflow[0].0, "linkedin");
    assert_eq!(overflow[0].1, 3000);
    assert_eq!(overflow[0].2, draft.post_text().chars().count());
}

// -- unapprove ------------------------------------------------------------

#[test]
fn unapprove_returns_the_draft_to_ai_draft() {
    let root = temp_root();
    let pipeline = pipeline(root.path());
    seed(&pipeline, vec![written("post-one")]);
    ok(pipeline.approve_draft("post-one"), "approve");
    assert!(!queue_ids(&pipeline).is_empty());
    assert_eq!(
        ok(pipeline.unapprove_draft("post-one"), "unapprove").state,
        State::AiDraft
    );
    assert!(queue_ids(&pipeline).is_empty());
}

#[test]
fn unapprove_leaves_the_draft_on_the_review_queue() {
    let root = temp_root();
    let pipeline = pipeline(root.path());
    seed(&pipeline, vec![written("post-one")]);
    ok(pipeline.approve_draft("post-one"), "approve");
    ok(pipeline.unapprove_draft("post-one"), "unapprove");
    let review = [State::Extracted, State::AiDraft, State::Approved];
    assert_eq!(
        ids(&ok(pipeline.list_drafts(Some(&review)), "drafts")),
        vec!["post-one"]
    );
}

#[test]
fn unapprove_never_posts() {
    let root = temp_root();
    let pipeline = pipeline(root.path());
    seed(&pipeline, vec![written("post-one")]);
    ok(pipeline.approve_draft("post-one"), "approve");
    ok(pipeline.unapprove_draft("post-one"), "unapprove");
    assert!(!pipeline.paths.published_path(&pipeline.config).exists());
}

#[test]
fn unapprove_unknown_draft_raises() {
    let root = temp_root();
    let pipeline = pipeline(root.path());
    assert!(pipeline.unapprove_draft("nope").is_err());
}

#[test]
fn unapprove_a_draft_that_is_not_approved_raises() {
    let root = temp_root();
    let pipeline = pipeline(root.path());
    seed(&pipeline, vec![written("post-one")]);
    assert!(pipeline.unapprove_draft("post-one").is_err());
}

#[test]
fn unapprove_refuses_once_a_public_post_exists() {
    let root = temp_root();
    let pipeline = pipeline(root.path());
    let mut draft = written("post-one");
    draft.state = State::Approved;
    draft.record_post("facebook", "1_2", "", false, None, &chrono::Local::now());
    seed(&pipeline, vec![draft]);
    assert!(pipeline.unapprove_draft("post-one").is_err());
}

#[test]
fn unapprove_drops_the_manual_rank() {
    let root = temp_root();
    let pipeline = pipeline(root.path());
    seed(&pipeline, vec![approved("a", 1), approved("b", 5)]);
    ok(
        pipeline.set_queue_order(&["b".to_string(), "a".to_string()]),
        "order",
    );
    assert_eq!(queue_ids(&pipeline), vec!["b", "a"]);
    assert_eq!(
        ok(pipeline.unapprove_draft("b"), "unapprove").queue_order,
        0
    );
    assert_eq!(queue_ids(&pipeline), vec!["a"]);
}

// -- the interval gate ----------------------------------------------------

#[test]
fn interval_paces_each_destination_separately() {
    let root = temp_root();
    let mut config = test_config(root.path());
    config.publish.interval_days = 1;
    let pipeline = Pipeline::new(Paths::new(root.path()), config);
    append_audit(
        &pipeline,
        json!({"id": "older", "destination": "facebook", "posted_at": format!("{}T10:00:00+00:00", today())}),
    );
    assert_eq!(pipeline.interval_remaining(Some("facebook")), 1);
    assert_eq!(pipeline.interval_remaining(Some("linkedin")), 0);
}

#[test]
fn interval_ignores_private_and_manual_sends() {
    let root = temp_root();
    let mut config = test_config(root.path());
    config.publish.interval_days = 2;
    let pipeline = Pipeline::new(Paths::new(root.path()), config);
    append_audit(
        &pipeline,
        json!({"id": "a", "posted_at": format!("{}T10:00:00+00:00", today()), "private": true}),
    );
    append_audit(
        &pipeline,
        json!({"id": "b", "posted_at": format!("{}T10:00:00+00:00", today()), "manual": true}),
    );
    assert_eq!(pipeline.interval_remaining(None), 0);
}

#[test]
fn a_deleted_send_stops_pacing_the_interval() {
    let root = temp_root();
    let mut config = test_config(root.path());
    config.publish.interval_days = 1;
    let pipeline = Pipeline::new(Paths::new(root.path()), config);
    append_audit(
        &pipeline,
        json!({
            "id": "older",
            "destination": "facebook",
            "post_id": "123_9",
            "audit_id": "send-1",
            "posted_at": format!("{}T10:00:00+00:00", today()),
        }),
    );
    assert_eq!(pipeline.interval_remaining(Some("facebook")), 1);
    append_audit(
        &pipeline,
        json!({"id": "older", "destination": "facebook", "post_id": "123_9", "audit_id": "send-1", "deleted": true, "deleted_at": format!("{}T11:00:00+00:00", today())}),
    );
    assert_eq!(pipeline.interval_remaining(Some("facebook")), 0);
}

#[test]
fn a_legacy_tombstone_retires_the_exact_send() {
    let root = temp_root();
    let mut config = test_config(root.path());
    config.publish.interval_days = 1;
    let pipeline = Pipeline::new(Paths::new(root.path()), config);
    append_audit(
        &pipeline,
        json!({
            "id": "older",
            "destination": "facebook",
            "post_id": "123_9",
            "posted_at": format!("{}T10:00:00+00:00", today()),
        }),
    );
    assert_eq!(pipeline.interval_remaining(Some("facebook")), 1);
    append_audit(
        &pipeline,
        json!({"id": "older", "destination": "facebook", "post_id": "123_9", "deleted": true, "deleted_at": format!("{}T11:00:00+00:00", today())}),
    );
    assert_eq!(pipeline.interval_remaining(Some("facebook")), 0);
}

// -- schedule -------------------------------------------------------------

#[test]
fn an_override_wins_over_the_shared_slots() {
    let root = temp_root();
    let mut config = test_config(root.path());
    config.publish.destinations = vec!["facebook".to_string(), "linkedin".to_string()];
    config.publish.post_at = vec!["20:00-20:30".to_string()];
    config
        .publish
        .destination_post_at
        .insert("linkedin".to_string(), vec!["14:00-14:30".to_string()]);
    let pipeline = Pipeline::new(Paths::new(root.path()), config);

    let schedule = pipeline.post_schedule();
    assert_eq!(schedule["facebook"], vec!["20:00-20:30".to_string()]);
    assert_eq!(schedule["linkedin"], vec!["14:00-14:30".to_string()]);
}

#[test]
fn a_destination_only_in_the_overrides_is_included() {
    let root = temp_root();
    let mut config = test_config(root.path());
    config.publish.destinations = vec!["facebook".to_string()];
    config
        .publish
        .destination_post_at
        .insert("linkedin".to_string(), vec!["14:00".to_string()]);
    let pipeline = Pipeline::new(Paths::new(root.path()), config);
    assert_eq!(
        pipeline.post_schedule()["linkedin"],
        vec!["14:00".to_string()]
    );
}

#[test]
fn skip_days_parse_names_and_numbers() {
    let root = temp_root();
    let mut config = test_config(root.path());
    config.publish.destination_skip_days.insert(
        "linkedin".to_string(),
        vec![
            SkipDayInput::Name("Sat".to_string()),
            SkipDayInput::Name("Sunday".to_string()),
            SkipDayInput::Number(0),
        ],
    );
    let pipeline = Pipeline::new(Paths::new(root.path()), config);
    assert_eq!(
        ok(pipeline.destination_skip_days(), "skip days")["linkedin"],
        vec![0, 5, 6]
    );
}

#[test]
fn skip_days_are_empty_without_configuration() {
    let root = temp_root();
    let pipeline = pipeline(root.path());
    assert!(ok(pipeline.destination_skip_days(), "skip days").is_empty());
}

#[test]
fn an_invalid_weekday_is_refused() {
    let root = temp_root();
    let mut config = test_config(root.path());
    config.publish.destination_skip_days.insert(
        "linkedin".to_string(),
        vec![SkipDayInput::Name("funday".to_string())],
    );
    let pipeline = Pipeline::new(Paths::new(root.path()), config);
    assert!(pipeline.destination_skip_days().is_err());
}

// -- images ---------------------------------------------------------------

#[test]
fn a_local_file_is_generated_and_a_remote_url_is_not() {
    let root = temp_root();
    let pipeline = pipeline(root.path());
    assert!(pipeline.image_is_generated(&Draft {
        image: "/images/p.png".into(),
        ..Draft::default()
    }));
    assert!(!pipeline.image_is_generated(&Draft {
        image: "https://substackcdn.com/image/fetch/x.jpg".into(),
        ..Draft::default()
    }));
    assert!(!pipeline.image_is_generated(&Draft::default()));
}

#[test]
fn a_recorded_source_image_decides() {
    let root = temp_root();
    let pipeline = pipeline(root.path());
    let kept = Draft {
        image: "https://blog/cover.jpg".into(),
        source_image: "https://blog/cover.jpg".into(),
        ..Draft::default()
    };
    let replaced = Draft {
        image: "/images/p.png".into(),
        source_image: "https://blog/cover.jpg".into(),
        ..Draft::default()
    };
    assert!(!pipeline.image_is_generated(&kept));
    assert!(pipeline.image_is_generated(&replaced));
}

#[test]
fn localize_leaves_a_local_image_alone() {
    let root = temp_root();
    let pipeline = pipeline(root.path());
    let mut draft = written("post-one");
    draft.image = "/images/post-one.jpg".to_string();
    seed(&pipeline, vec![draft]);
    assert_eq!(ok(pipeline_localize(&pipeline, true), "localize"), 0);
}

#[test]
fn localize_leaves_the_sources_own_cover_remote() {
    let root = temp_root();
    let pipeline = pipeline(root.path());
    let mut draft = written("post-one");
    let cover = "https://substackcdn.com/x.jpg";
    draft.image = cover.to_string();
    draft.source_image = cover.to_string();
    seed(&pipeline, vec![draft]);
    assert_eq!(ok(pipeline_localize(&pipeline, true), "localize"), 0);
    assert_eq!(
        some(ok(pipeline.get_draft("post-one"), "get"), "post").image,
        cover
    );
}

#[test]
fn localize_unknown_draft_id_raises() {
    let root = temp_root();
    let pipeline = pipeline(root.path());
    assert!(matches!(
        pipeline_localize_ids(&pipeline, &["nope".to_string()]),
        Err(PipelineError::NotFound(_))
    ));
}

fn pipeline_localize(pipeline: &Pipeline, all: bool) -> Result<usize, PipelineError> {
    block_on(pipeline.localize_images(&[], all))
}

fn pipeline_localize_ids(pipeline: &Pipeline, ids: &[String]) -> Result<usize, PipelineError> {
    block_on(pipeline.localize_images(ids, false))
}

fn block_on<F: std::future::Future>(future: F) -> F::Output {
    use std::task::{Context, Poll, Waker};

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

// -- status ---------------------------------------------------------------

#[test]
fn status_counts_drafts_and_sources() {
    let root = temp_root();
    let pipeline = pipeline(root.path());
    seed(&pipeline, vec![draft("a"), draft("b")]);
    if let Err(error) = seen::save(
        &pipeline.paths.seen_path(&pipeline.config),
        &["atento-blog:a".to_string(), "atento-blog:b".to_string()]
            .into_iter()
            .collect(),
    ) {
        panic!("cannot seed the seen ledger: {error}");
    }

    let snapshot = ok(pipeline.status(), "status");
    assert_eq!(snapshot["seen"], json!(2));
    assert_eq!(snapshot["drafts"]["total"], json!(2));
    assert_eq!(snapshot["drafts"]["open"], json!(2));
    assert_eq!(snapshot["drafts"]["by_state"]["extracted"], json!(2));
    assert_eq!(snapshot["sources"][0]["name"].as_str(), Some("atento-blog"));
    assert_eq!(
        snapshot["publish"]["destinations"],
        json!(["facebook", "linkedin"])
    );
}

#[test]
fn status_next_draft_is_the_oldest_approved_and_labelled_by_its_hook() {
    let root = temp_root();
    let pipeline = pipeline(root.path());
    seed(
        &pipeline,
        vec![
            Draft {
                state: State::Approved,
                title: "Newest".into(),
                caption: format!("{HOC}\n\nBài mới"),
                published: "2026-09-10T00:00:00+00:00".into(),
                ..draft("new")
            },
            Draft {
                state: State::Approved,
                title: "Oldest".into(),
                caption: format!("{HOC}\n\nBài cũ"),
                published: "2026-09-01T00:00:00+00:00".into(),
                ..draft("old")
            },
            Draft {
                state: State::AiDraft,
                title: "Not approved".into(),
                ..draft("drafting")
            },
        ],
    );

    let publish = ok(pipeline.status(), "status")["publish"].clone();
    assert_eq!(publish["approved"], json!(2));
    assert_eq!(publish["next_draft"]["id"].as_str(), Some("old"));
    assert_eq!(publish["next_draft"]["title"].as_str(), Some("Bài cũ"));
    assert_eq!(publish["next_draft"]["has_image"], json!(false));
}

#[test]
fn status_next_draft_is_null_without_approvals() {
    let root = temp_root();
    let pipeline = pipeline(root.path());
    seed(&pipeline, vec![written("drafting")]);
    let publish = ok(pipeline.status(), "status")["publish"].clone();
    assert_eq!(publish["approved"], json!(0));
    assert!(publish["next_draft"].is_null());
}

#[test]
fn status_next_draft_reports_an_existing_image() {
    let root = temp_root();
    let pipeline = pipeline(root.path());
    let mut a = approved("a", 1);
    a.image = "https://img/cover.jpg".to_string();
    seed(&pipeline, vec![a]);
    let publish = ok(pipeline.status(), "status")["publish"].clone();
    assert_eq!(publish["next_draft"]["has_image"], json!(true));
}

// -- runtime state --------------------------------------------------------

#[test]
fn runtime_state_round_trips_and_an_absent_file_is_empty() {
    let root = temp_root();
    let pipeline = pipeline(root.path());
    assert_eq!(ok(pipeline.read_runtime_state(), "read"), json!({}));
    let state = json!({"post": {"slot": {"facebook": "2026-12-04 14:00"}}, "ok": true});
    ok(pipeline.write_runtime_state(&state), "write");
    assert_eq!(ok(pipeline.read_runtime_state(), "read"), state);
    assert!(pipeline.paths.resolve("state.json").is_file());
}

// -- idea seeds -----------------------------------------------------------

fn set_ideas(config: &mut Config, root: &Path, topics: &[&str]) {
    let path = root.join("ideas/topics.md");
    if let Some(parent) = path.parent() {
        if let Err(error) = std::fs::create_dir_all(parent) {
            panic!("cannot create the ideas dir: {error}");
        }
    }
    if let Err(error) = std::fs::write(&path, format!("{}\n", topics.join("\n"))) {
        panic!("cannot write the topics file: {error}");
    }
    config.ideas.topics_file = path.display().to_string();
    config.ideas.dir = root.join("ideas").display().to_string();
}

#[test]
fn topics_are_read_from_the_file() {
    let root = temp_root();
    let mut config = test_config(root.path());
    set_ideas(&mut config, root.path(), &["Loki architecture | https://x"]);
    let pipeline = Pipeline::new(Paths::new(root.path()), config);
    let topics = ok(pipeline.load_topics(), "topics");
    assert_eq!(topics.len(), 1);
    assert_eq!(topics[0].name, "Loki architecture");
    assert_eq!(topics[0].url, "https://x");
}

#[test]
fn a_missing_topics_file_is_empty() {
    let root = temp_root();
    let pipeline = pipeline(root.path());
    assert!(ok(pipeline.load_topics(), "topics").is_empty());
}

#[test]
fn queue_ideas_creates_original_drafts() {
    let root = temp_root();
    let mut config = test_config(root.path());
    set_ideas(
        &mut config,
        root.path(),
        &["ClickHouse architecture", "MySQL internals"],
    );
    let pipeline = Pipeline::new(Paths::new(root.path()), config);

    let result = ok(
        pipeline.queue_ideas(&[Topic {
            name: "Vì sao ClickHouse chọn MergeTree?".to_string(),
            url: String::new(),
        }]),
        "queue",
    );
    assert_eq!(result.queued, 1);
    let draft = some(
        ok(
            pipeline.get_draft("vi-sao-clickhouse-chon-mergetree"),
            "get",
        ),
        "the idea draft",
    );
    assert_eq!(draft.source, "atento-original");
    assert_eq!(draft.url, "");
    assert_eq!(draft.state, State::Extracted);
    assert_eq!(
        draft.destinations,
        vec!["facebook".to_string(), "linkedin".to_string()]
    );
    assert_eq!(draft.lang, "vi");
}

#[test]
fn queue_ideas_dedupes_by_slug() {
    let root = temp_root();
    let mut config = test_config(root.path());
    set_ideas(&mut config, root.path(), &["MySQL internals"]);
    let pipeline = Pipeline::new(Paths::new(root.path()), config);
    let idea = Topic {
        name: "B+ tree trong MySQL".to_string(),
        url: String::new(),
    };
    assert_eq!(
        ok(pipeline.queue_ideas(std::slice::from_ref(&idea)), "first").queued,
        1
    );
    let again = ok(pipeline.queue_ideas(&[idea]), "second");
    assert_eq!(again.queued, 0);
    assert_eq!(again.seen, 1);
    assert!(ok(pipeline.get_draft("b-tree-trong-mysql"), "get").is_some());
}

#[test]
fn queue_ideas_dedupes_against_a_scanned_draft() {
    let root = temp_root();
    let mut config = test_config(root.path());
    set_ideas(&mut config, root.path(), &["MySQL internals"]);
    let pipeline = Pipeline::new(Paths::new(root.path()), config);
    seed(&pipeline, vec![draft("b-tree-trong-mysql")]);
    let result = ok(
        pipeline.queue_ideas(&[Topic {
            name: "B+ tree trong MySQL".to_string(),
            url: String::new(),
        }]),
        "queue",
    );
    assert_eq!(result.queued, 0);
    assert_eq!(result.seen, 1);
}

#[test]
fn queue_ideas_rejects_empty_titles() {
    let root = temp_root();
    let mut config = test_config(root.path());
    set_ideas(&mut config, root.path(), &["MySQL internals"]);
    let pipeline = Pipeline::new(Paths::new(root.path()), config);
    let result = ok(
        pipeline.queue_ideas(&[
            Topic {
                name: "   ".to_string(),
                url: String::new(),
            },
            Topic {
                name: String::new(),
                url: "https://x".to_string(),
            },
        ]),
        "queue",
    );
    assert_eq!(result.queued, 0);
    assert_eq!(result.seen, 2);
}

#[test]
fn add_idea_queues_one_original_post_and_refuses_a_repeat() {
    let root = temp_root();
    let pipeline = pipeline(root.path());
    let draft = ok(
        pipeline.add_idea("Vì sao ClickHouse chọn MergeTree?", "ClickHouse"),
        "add",
    );
    assert_eq!(draft.id, "vi-sao-clickhouse-chon-mergetree");
    assert_eq!(draft.topic, "ClickHouse");
    assert_eq!(draft.state, State::Extracted);
    assert!(matches!(
        pipeline.add_idea("Vì sao ClickHouse chọn MergeTree?", "ClickHouse"),
        Err(PipelineError::Refused(_))
    ));
}

// -- restore a stored source image ---------------------------------------

#[test]
fn restore_puts_the_stored_source_image_back() {
    let root = temp_root();
    let pipeline = pipeline(root.path());
    let mut draft = written("post-one");
    draft.source_image = "https://blog/cover.jpg".to_string();
    draft.image = "https://gen/one.jpg".to_string();
    seed(&pipeline, vec![draft]);
    let draft = ok(
        block_on(pipeline.restore_source_image("post-one")),
        "restore",
    );
    assert_eq!(draft.image, "https://blog/cover.jpg");
    assert_eq!(draft.caption, "Hello");
    assert_eq!(
        some(ok(pipeline.get_draft("post-one"), "get"), "post").image,
        "https://blog/cover.jpg"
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
    let mut draft = written("post-one");
    draft.url = String::new();
    seed(&pipeline, vec![draft]);
    match block_on(pipeline.restore_source_image("post-one")) {
        Err(PipelineError::Refused(message)) => {
            assert!(message.contains("no source URL"), "{message}");
        }
        other => panic!("want a refusal, got {other:?}"),
    }
}
