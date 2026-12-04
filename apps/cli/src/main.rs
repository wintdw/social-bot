//! `social-bot`: the CLI entry point.
//!
//! The command surface is the Python package's, one subcommand per
//! `src/social_bot/cli.py` handler.
//!
//! # Exit codes
//!
//! - `0` — success (including a command that had nothing to do).
//! - `1` — an expected failure: the network, the platform, the store, or a
//!   pipeline operation refused or failed. The message is printed to stderr,
//!   without a backtrace.
//! - `2` — usage: an unknown flag or value, or a command that was asked to do
//!   something impossible (`post` with neither `--message` nor `--photo`).
//!   Clap exits `2` on its own; semantic usage errors are `CliError::Usage`.
//!
//! Global options (`--config`, `--token`) are accepted before or after the
//! subcommand. The project root is `SOCIAL_BOT_HOME` when set, else the current
//! directory; `--config` overrides `<root>/config.yaml`.

use std::fmt;
use std::path::{Path, PathBuf};

use clap::{Args, Parser, Subcommand};
use serde_json::{Value, json};
use social_bot_destinations::DestinationError;
use social_bot_destinations::base::{Account, DirectPost, RefreshResult};
use social_bot_destinations::registry;
use social_bot_domain::caption::display_title;
use social_bot_domain::config::{Config, resolve_token};
use social_bot_domain::drafts::{Draft, VideoMode};
use social_bot_domain::ideas::Topic;
use social_bot_pipeline::{Pipeline, PipelineError, ScanResult, ScheduledOutcome};
use social_bot_store::Paths;

/// Write to stdout without panicking when the reader goes away (`… | head`).
/// Rust ignores `SIGPIPE`, so the standard `println!` panics on a closed pipe.
macro_rules! println {
    () => {{
        use std::io::Write as _;
        let mut out = std::io::stdout();
        let _ = writeln!(out);
    }};
    ($($arg:tt)*) => {{
        use std::io::Write as _;
        let mut out = std::io::stdout();
        let _ = writeln!(out, $($arg)*);
    }};
}

/// The hint shown when the state directory cannot be written (a Docker uid
/// mismatch is the common cause).
const DATA_DIR_HINT: &str = "hint: the state directory must be writable by this process. The container \
runs as uid 1000 — on the host run `sudo chown -R 1000:1000 data`.";

/// A failure the CLI already knows how to report.
#[derive(Debug)]
enum CliError {
    /// The command cannot do what was asked; the caller should fix the call.
    Usage(String),
    /// The work failed for an environmental reason.
    Failure(String),
}

impl CliError {
    /// A usage error (exit `2`).
    fn usage(message: impl Into<String>) -> Self {
        Self::Usage(message.into())
    }

    /// An environmental failure (exit `1`).
    fn failure(message: impl Into<String>) -> Self {
        Self::Failure(message.into())
    }

    /// The process exit code this error asks for.
    fn exit_code(&self) -> u8 {
        match self {
            Self::Usage(_) => 2,
            Self::Failure(_) => 1,
        }
    }
}

impl fmt::Display for CliError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Usage(message) | Self::Failure(message) => formatter.write_str(message),
        }
    }
}

impl std::error::Error for CliError {}

/// Serialize one value as pretty JSON, with the command's name on failure.
///
/// A macro rather than a generic function because this crate does not depend on
/// `serde` directly: the bound is resolved from the concrete type at each call
/// site.
macro_rules! pretty {
    ($value:expr, $context:expr $(,)?) => {
        serde_json::to_string_pretty(&$value).map_err(|error| {
            CliError::failure(format!("{}: cannot encode JSON: {error}", $context))
        })
    };
}

/// A pipeline error, split into the Python CLI's usage/failure exit codes:
/// a refused operation or a bad value is a usage error, while the store, a
/// source fetch or a destination is an environmental failure.
/// A destination error, split the way the Python CLI splits `ValueError`
/// (usage) from `DestinationError` (failure): a refusal or a missing
/// configuration is the caller's to fix, while transport, API and media
/// failures are environmental.
fn destination_error(context: &str, error: &DestinationError) -> CliError {
    match error {
        DestinationError::Refused { .. }
        | DestinationError::NotConfigured { .. }
        | DestinationError::Unsupported { .. } => CliError::usage(format!("{context}: {error}")),
        DestinationError::Transport { .. }
        | DestinationError::Api { .. }
        | DestinationError::Media { .. } => CliError::failure(format!("{context}: {error}")),
    }
}

fn pipeline_error(context: &str, error: &PipelineError) -> CliError {
    match error {
        PipelineError::Store(_) => {
            CliError::failure(format!("{context}: {error}\n{DATA_DIR_HINT}"))
        }
        PipelineError::Destination(_) | PipelineError::Media(_) | PipelineError::Source(_) => {
            CliError::failure(format!("{context}: {error}"))
        }
        PipelineError::Domain(_) | PipelineError::NotFound(_) | PipelineError::Refused(_) => {
            CliError::usage(format!("{context}: {error}"))
        }
    }
}

#[derive(Debug, Parser)]
#[command(
    name = "social-bot",
    version,
    about = "social-bot: account tools, `post`, `feed`, and `blog …` pipeline"
)]
struct Cli {
    /// config.yaml path (default: the project root)
    #[arg(long, global = true, value_name = "PATH")]
    config: Option<PathBuf>,
    /// destination access token (overrides `SOCIAL_BOT_<NAME>_TOKEN`,
    /// `SOCIAL_BOT_TOKEN`, and `credentials.yaml`)
    #[arg(long, global = true, value_name = "TOKEN")]
    token: Option<String>,
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// check the token and list pages it can manage
    Whoami,
    /// list the destinations and whether each is routed/configured
    Destinations,
    /// fetch the page feed (read-only)
    Feed(FeedArgs),
    /// post a status, link, or photo to the page
    Post(PostArgs),
    /// fetch the page feed and cache it for `serve`
    Refresh,
    /// run the feed dashboard + draft review UI + scheduled refresh/scan/posting
    Serve(ServeArgs),
    /// content pipeline: scan source feeds into drafts
    Blog {
        #[command(subcommand)]
        command: BlogCommand,
    },
}

#[derive(Debug, Args)]
struct FeedArgs {
    /// override the destination's configured account id
    #[arg(long, value_name = "ID")]
    page_id: Option<String>,
    /// posts to show (default: feed.limit)
    #[arg(long)]
    limit: Option<usize>,
    /// print the feed as JSON instead of markdown
    #[arg(long)]
    json: bool,
}

#[derive(Debug, Args)]
struct PostArgs {
    /// override the destination's configured account id
    #[arg(long, value_name = "ID")]
    page_id: Option<String>,
    /// post text (required unless --photo is given)
    #[arg(long)]
    message: Option<String>,
    /// optional link attached to the post
    #[arg(long)]
    link: Option<String>,
    /// publish a photo from a public image URL; --message becomes its caption
    #[arg(long, value_name = "URL")]
    photo: Option<String>,
    /// print the request without sending it
    #[arg(long)]
    dry_run: bool,
    /// publish this post unpublished (page admins only), overriding
    /// publish.private
    #[arg(long)]
    private: bool,
}

#[derive(Debug, Args)]
#[allow(clippy::doc_markdown, reason = "doc comments are clap help text")]
struct ServeArgs {
    /// bind address (default: 0.0.0.0)
    #[arg(long, default_value = "0.0.0.0")]
    host: String,
    /// bind port (default: 8080)
    #[arg(long, default_value_t = 8080)]
    port: u16,
    /// daily refresh times, container-local (default: 07:00 19:00)
    #[arg(
        long,
        num_args = 1..,
        default_values = ["07:00", "19:00"],
        value_name = "HH:MM"
    )]
    refresh_at: Vec<String>,
    /// refresh once shortly after startup
    #[arg(long)]
    boot_refresh: bool,
    /// daily source-scan times, container-local (default: blog.scan_at)
    #[arg(long, num_args = 1.., value_name = "HH:MM")]
    scan_at: Option<Vec<String>>,
    /// scan source feeds once shortly after startup
    #[arg(long)]
    boot_scan: bool,
    /// daily posting times for approved drafts, container-local
    /// (default: publish.post_at); a slot may be a window HH:MM-HH:MM
    #[arg(long, num_args = 1.., value_name = "HH:MM")]
    publish_at: Option<Vec<String>>,
}

#[derive(Debug, Subcommand)]
enum BlogCommand {
    /// scan source feeds and queue new drafts (never posts)
    Scan(ScanArgs),
    /// copy still-remote non-source images into the local store (never renders)
    #[command(name = "localize-images")]
    LocalizeImages(DraftFilterArgs),
    /// fill publish.mastheads.default into draft captions that lack one
    Masthead(DraftFilterArgs),
    /// union queued drafts onto publish.destinations (never removes)
    #[command(name = "backfill-destinations")]
    BackfillDestinations(DraftFilterArgs),
    /// post the approved queue now, without waiting for a scheduled slot
    Publish(PublishArgs),
    /// delete a published send on one platform and put the draft back in the
    /// queue
    Retract(RetractArgs),
    /// show the approved post queue in the order it will post
    Queue(QueueArgs),
    /// move one approved draft in the post queue (never posts)
    Move(MoveArgs),
    /// list the idea-seed systems original posts are drawn from
    Topics(JsonArgs),
    /// queue one original-post idea by hand (never posts)
    #[command(name = "add-idea")]
    AddIdea(AddIdeaArgs),
    /// attach a rendered clip to one draft; a video post is Facebook only
    #[command(name = "attach-video")]
    AttachVideo(AttachVideoArgs),
    /// remove a draft's video (never posts, never touches the caption)
    #[command(name = "detach-video")]
    DetachVideo(DraftIdArgs),
    /// publish a draft's clip as a Reel (Reels tab) or a video post (page feed)
    #[command(name = "video-mode")]
    VideoMode(VideoModeArgs),
}

#[derive(Debug, Args)]
#[allow(clippy::doc_markdown, reason = "doc comments are clap help text")]
struct ScanArgs {
    /// print the scan summary as JSON
    #[arg(long)]
    json: bool,
    /// only scan this source name (repeatable)
    #[arg(long = "source", value_name = "NAME")]
    source: Vec<String>,
    /// max new drafts per source (default: blog.max_scan)
    #[arg(long)]
    limit: Option<usize>,
}

#[derive(Debug, Args)]
struct DraftFilterArgs {
    /// only this draft id (repeatable; default: all open drafts)
    #[arg(long = "draft", value_name = "ID")]
    draft: Vec<String>,
    /// max drafts to process
    #[arg(long)]
    limit: Option<usize>,
    /// print the summary as JSON
    #[arg(long)]
    json: bool,
}

#[derive(Debug, Args)]
#[allow(clippy::doc_markdown, reason = "doc comments are clap help text")]
struct PublishArgs {
    /// max drafts to post (default: publish.post_per_slot)
    #[arg(long)]
    limit: Option<usize>,
    /// print what would post without sending anything
    #[arg(long)]
    dry_run: bool,
    /// print the summary as JSON
    #[arg(long)]
    json: bool,
}

#[derive(Debug, Args)]
struct RetractArgs {
    /// the draft id whose post to delete
    #[arg(value_name = "ID")]
    draft: String,
    /// platform to delete from (default: facebook; the only one that supports it)
    #[arg(long, default_value = "facebook")]
    destination: String,
    /// print the result as JSON
    #[arg(long)]
    json: bool,
}

#[derive(Debug, Args)]
struct QueueArgs {
    /// clear every manual position first, restoring the oldest-first order
    #[arg(long)]
    reset: bool,
    /// print the queue as JSON
    #[arg(long)]
    json: bool,
}

#[derive(Debug, Args)]
struct MoveArgs {
    /// the draft id to move
    #[arg(value_name = "ID")]
    draft: String,
    /// where to move it
    #[arg(value_parser = ["up", "down", "top", "bottom"])]
    direction: String,
}

#[derive(Debug, Args)]
struct JsonArgs {
    /// print the list as JSON
    #[arg(long)]
    json: bool,
}

#[derive(Debug, Args)]
struct AddIdeaArgs {
    /// the idea, as the post's hook or angle
    title: String,
    /// the system/theme it belongs to
    #[arg(long, default_value = "")]
    topic: String,
    /// a short outline for the caption
    #[arg(long, default_value = "")]
    excerpt: String,
    /// print the summary as JSON
    #[arg(long)]
    json: bool,
}

#[derive(Debug, Args)]
struct AttachVideoArgs {
    /// the draft id to attach the video to
    #[arg(value_name = "ID")]
    draft: String,
    /// the rendered .mp4/.webm/.mov
    #[arg(value_name = "FILE")]
    file: PathBuf,
    /// placement: 'post' (page feed video, default) or 'reel' (Reels tab)
    #[arg(long, default_value = "post", value_parser = ["post", "reel"])]
    mode: String,
    /// print the summary as JSON
    #[arg(long)]
    json: bool,
}

#[derive(Debug, Args)]
struct DraftIdArgs {
    /// the draft id
    #[arg(value_name = "ID")]
    draft: String,
    /// print the summary as JSON
    #[arg(long)]
    json: bool,
}

#[derive(Debug, Args)]
struct VideoModeArgs {
    /// the draft id whose clip to re-route
    #[arg(value_name = "ID")]
    draft: String,
    /// 'reel' (Reels tab) or 'post' (page feed video)
    #[arg(value_parser = ["post", "reel"])]
    mode: String,
    /// print the summary as JSON
    #[arg(long)]
    json: bool,
}

/// The project root: `SOCIAL_BOT_HOME` when non-empty, else the current
/// directory.
fn project_root(home: Option<&str>, current: Option<PathBuf>) -> PathBuf {
    home.filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .or(current)
        .unwrap_or_else(|| PathBuf::from("."))
}

/// The pipeline bound to the CLI's root and configuration.
struct Context {
    paths: Paths,
    config: Config,
}

impl Context {
    fn pipeline(&self) -> Pipeline {
        Pipeline::new(self.paths.clone(), self.config.clone())
    }
}

fn load_context(cli: &Cli) -> Result<Context, CliError> {
    let root = project_root(
        std::env::var("SOCIAL_BOT_HOME").ok().as_deref(),
        std::env::current_dir().ok(),
    );
    let paths = Paths::new(root);
    let config = social_bot_store::config::load(&paths, cli.config.as_deref())
        .map_err(|error| CliError::failure(format!("config: {error}")))?;
    Ok(Context { paths, config })
}

/// The effective token for a destination: `--token` > `SOCIAL_BOT_<NAME>_TOKEN`
/// > `SOCIAL_BOT_TOKEN` > `credentials.yaml`.
fn resolve_cli_token<F>(name: &str, config: &Config, explicit: Option<&str>, env: F) -> String
where
    F: Fn(&str) -> Option<String>,
{
    resolve_token(name, config, explicit, env)
}

/// The resolved token, or `None` when the destination has none configured.
fn token_for(name: &str, context: &Context, explicit: Option<&str>) -> Option<String> {
    let token = resolve_cli_token(name, &context.config, explicit, |key| {
        std::env::var(key).ok()
    });
    if token.is_empty() { None } else { Some(token) }
}

fn note(message: &str) {
    eprintln!("note: {message}");
}

fn print_lines(lines: &[String]) {
    for line in lines {
        println!("{line}");
    }
}

async fn run(cli: &Cli) -> Result<u8, CliError> {
    match &cli.command {
        Command::Whoami => cmd_whoami(cli).await,
        Command::Destinations => cmd_destinations(cli),
        Command::Feed(args) => cmd_feed(cli, args).await,
        Command::Post(args) => cmd_post(cli, args).await,
        Command::Refresh => cmd_refresh(cli).await,
        Command::Serve(args) => cmd_serve(cli, args),
        Command::Blog { command } => run_blog(cli, command).await,
    }
}

async fn run_blog(cli: &Cli, command: &BlogCommand) -> Result<u8, CliError> {
    match command {
        BlogCommand::Scan(args) => cmd_blog_scan(cli, args).await,
        BlogCommand::LocalizeImages(args) => cmd_blog_localize(cli, args).await,
        BlogCommand::Masthead(args) => cmd_blog_masthead(cli, args),
        BlogCommand::BackfillDestinations(args) => cmd_blog_backfill_destinations(cli, args),
        BlogCommand::Publish(args) => cmd_blog_publish(cli, args).await,
        BlogCommand::Retract(args) => cmd_blog_retract(cli, args).await,
        BlogCommand::Queue(args) => cmd_blog_queue(cli, args),
        BlogCommand::Move(args) => cmd_blog_move(cli, args),
        BlogCommand::Topics(args) => cmd_blog_topics(cli, args),
        BlogCommand::AddIdea(args) => cmd_blog_add_idea(cli, args),
        BlogCommand::AttachVideo(args) => cmd_blog_attach_video(cli, args),
        BlogCommand::DetachVideo(args) => cmd_blog_detach_video(cli, args),
        BlogCommand::VideoMode(args) => cmd_blog_video_mode(cli, args),
    }
}

// ---------------------------------------------------------------------------
// Account utilities and `post`
// ---------------------------------------------------------------------------

fn whoami_lines(identity: &Value, pages: &[Account], reader: &str) -> Vec<String> {
    let name = identity.get("name").and_then(Value::as_str).unwrap_or("?");
    let id = identity.get("id").and_then(Value::as_str).unwrap_or("?");
    let mut lines = vec![format!("Token owner: {name} (id {id})")];
    if pages.is_empty() {
        lines.push("  No pages this token can manage (need pages_show_list permission).".into());
        return lines;
    }
    lines.push("Pages:".into());
    for page in pages {
        let page_name = if page.name.is_empty() {
            "?"
        } else {
            &page.name
        };
        let page_id = if page.id.is_empty() { "?" } else { &page.id };
        lines.push(format!("  - {page_name} (id {page_id})"));
    }
    lines.push(format!(
        "Set destinations.{reader}.account_id in config.yaml to one of these ids."
    ));
    lines
}

async fn cmd_whoami(cli: &Cli) -> Result<u8, CliError> {
    let context = load_context(cli)?;
    let token = token_for("facebook", &context, cli.token.as_deref());
    let reader = registry::first_reader(&context.paths, &context.config, token.as_deref())
        .ok_or_else(|| CliError::usage("whoami: no destination can read an account"))?;
    let identity = reader
        .identity()
        .await
        .map_err(|error| destination_error("whoami", &error))?;
    let pages = reader
        .accounts()
        .await
        .map_err(|error| destination_error("whoami", &error))?;
    print_lines(&whoami_lines(&identity, &pages, reader.name()));
    Ok(0)
}

fn destination_line(name: &str, label: &str, configured: bool, routed: &[String]) -> String {
    let label = if label.is_empty() { name } else { label };
    let state = if configured {
        "configured"
    } else {
        "not configured"
    };
    let route = if routed.iter().any(|candidate| candidate == name) {
        "routed"
    } else {
        "not routed"
    };
    format!("{name}: {label} — {state}, {route}")
}

fn cmd_destinations(cli: &Cli) -> Result<u8, CliError> {
    let context = load_context(cli)?;
    for name in registry::names() {
        let token = token_for(name, &context, cli.token.as_deref());
        let publisher =
            registry::publisher_for(name, &context.paths, &context.config, token.as_deref())
                .map_err(|error| CliError::failure(format!("destinations: {error}")))?;
        println!(
            "{}",
            destination_line(
                name,
                publisher.label(),
                publisher.configured(),
                &context.config.publish.destinations,
            )
        );
    }
    Ok(0)
}

/// `--limit` (0 is falsy, like Python) or the configured default.
fn feed_limit(requested: Option<usize>, configured: usize) -> usize {
    requested.filter(|limit| *limit > 0).unwrap_or(configured)
}

async fn cmd_feed(cli: &Cli, args: &FeedArgs) -> Result<u8, CliError> {
    let context = load_context(cli)?;
    let limit = feed_limit(args.limit, context.config.feed.limit);
    let token = token_for("facebook", &context, cli.token.as_deref());
    let reader = registry::first_reader(&context.paths, &context.config, token.as_deref())
        .ok_or_else(|| CliError::usage("feed: no destination can read a feed"))?;
    let account_id = args.page_id.as_deref().unwrap_or("");
    if args.json {
        let items = reader
            .fetch_feed(limit, account_id)
            .await
            .map_err(|error| destination_error("feed", &error))?;
        println!("{}", pretty!(&items, "feed")?);
    } else {
        let markdown = reader
            .feed_markdown(limit, account_id)
            .await
            .map_err(|error| destination_error("feed", &error))?;
        println!("{markdown}");
    }
    Ok(0)
}

fn validate_post(args: &PostArgs) -> Result<(), CliError> {
    let message = args.message.as_deref().unwrap_or("");
    let photo = args.photo.as_deref().unwrap_or("");
    let link = args.link.as_deref().unwrap_or("");
    if message.is_empty() && photo.is_empty() {
        return Err(CliError::usage("post: provide --message and/or --photo"));
    }
    if !photo.is_empty() && !link.is_empty() {
        return Err(CliError::usage(
            "post: --link cannot be combined with --photo",
        ));
    }
    Ok(())
}

/// The two dry-run lines: the endpoint and the exact fields.
fn dry_run_lines(detail: &Value, private: bool) -> Result<Vec<String>, CliError> {
    let endpoint = detail.get("endpoint").and_then(Value::as_str).unwrap_or("");
    let params = detail.get("params").cloned().unwrap_or(Value::Null);
    let label = if private { " (unpublished)" } else { "" };
    Ok(vec![
        format!("dry-run: would POST to /{endpoint}{label}"),
        pretty!(&params, "post")?,
    ])
}

/// The real-send lines: the post id and, for a page post, its permalink.
fn posted_lines(response: &Value, private: bool) -> Vec<String> {
    let post_id = response
        .get("post_id")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .or_else(|| response.get("id").and_then(Value::as_str))
        .unwrap_or("");
    let mut lines = vec![format!(
        "Posted{}. id: {post_id}",
        if private {
            " privately (unpublished)"
        } else {
            ""
        }
    )];
    // Page post ids are "<page>_<post>"; the underscore form is the permalink.
    if post_id.contains('_') {
        lines.push(format!("Permalink: https://www.facebook.com/{post_id}"));
    }
    lines
}

async fn cmd_post(cli: &Cli, args: &PostArgs) -> Result<u8, CliError> {
    let context = load_context(cli)?;
    validate_post(args)?;
    let token = token_for("facebook", &context, cli.token.as_deref());
    let publisher = registry::direct_publisher(&context.paths, &context.config, token.as_deref())
        .ok_or_else(|| CliError::usage("post: no destination can post directly"))?;
    let private = args.private || context.config.publish.private;
    let request = DirectPost {
        caption: args.message.clone().unwrap_or_default(),
        link: args.link.clone().unwrap_or_default(),
        photo: args.photo.clone().unwrap_or_default(),
        published: !private,
        account_id: args.page_id.clone().unwrap_or_default(),
    };
    let detail = publisher
        .describe_direct(&request)
        .await
        .map_err(|error| destination_error("post", &error))?;
    if args.dry_run {
        print_lines(&dry_run_lines(&detail, private)?);
        return Ok(0);
    }
    let response = publisher
        .direct_post(&request)
        .await
        .map_err(|error| destination_error("post", &error))?;
    print_lines(&posted_lines(&response, private));
    Ok(0)
}

fn refresh_summary(result: &RefreshResult) -> String {
    format!("Cached {} post(s) -> {}", result.count, result.html_path)
}

async fn cmd_refresh(cli: &Cli) -> Result<u8, CliError> {
    let context = load_context(cli)?;
    let token = token_for("facebook", &context, cli.token.as_deref());
    let reader = registry::first_reader(&context.paths, &context.config, token.as_deref())
        .ok_or_else(|| CliError::usage("refresh: no destination can read a feed"))?;
    let result = reader
        .refresh()
        .await
        .map_err(|error| destination_error("refresh", &error))?;
    println!("{}", refresh_summary(&result));
    Ok(0)
}

// ---------------------------------------------------------------------------
// `blog …`
// ---------------------------------------------------------------------------

fn scan_exit_code(result: &ScanResult) -> u8 {
    u8::from(!result.errors.is_empty())
}

fn scan_error_line(error: &Value) -> String {
    let source = error.get("source").and_then(Value::as_str).unwrap_or("?");
    let message = error.get("error").and_then(Value::as_str).unwrap_or("?");
    format!("  ! {source}: {message}")
}

async fn cmd_blog_scan(cli: &Cli, args: &ScanArgs) -> Result<u8, CliError> {
    let mut context = load_context(cli)?;
    if !args.source.is_empty() {
        context
            .config
            .sources
            .retain(|source| args.source.iter().any(|name| name == &source.name));
    }
    if let Some(limit) = args.limit.filter(|limit| *limit > 0) {
        context.config.blog.max_scan = limit;
    }
    let result = context
        .pipeline()
        .scan_sources()
        .await
        .map_err(|error| pipeline_error("blog scan", &error))?;
    if args.json {
        println!("{}", pretty!(&result, "blog scan")?);
    } else {
        println!(
            "Queued {} new draft(s); {} already seen.",
            result.queued, result.seen
        );
    }
    for error in &result.errors {
        eprintln!("{}", scan_error_line(error));
    }
    Ok(scan_exit_code(&result))
}

async fn cmd_blog_localize(cli: &Cli, args: &DraftFilterArgs) -> Result<u8, CliError> {
    let context = load_context(cli)?;
    if args.limit.is_some() {
        note(
            "blog localize-images: --limit is not supported by the pipeline API; every candidate is processed",
        );
    }
    let all = args.draft.is_empty();
    let localized = context
        .pipeline()
        .localize_images(&args.draft, all)
        .await
        .map_err(|error| pipeline_error("blog localize-images", &error))?;
    if args.json {
        println!(
            "{}",
            pretty!(&json!({ "localized": localized }), "blog localize-images")?
        );
    } else {
        println!("Moved {localized} image(s) into the local store.");
    }
    Ok(0)
}

fn cmd_blog_masthead(cli: &Cli, args: &DraftFilterArgs) -> Result<u8, CliError> {
    let context = load_context(cli)?;
    if args.limit.is_some() {
        note(
            "blog masthead: --limit is not supported by the pipeline API; every open draft is checked",
        );
    }
    let pipeline = context.pipeline();
    let updated = pipeline
        .apply_masthead(&args.draft, None)
        .map_err(|error| pipeline_error("blog masthead", &error))?;
    let masthead = pipeline.default_masthead();
    if args.json {
        println!(
            "{}",
            pretty!(
                &json!({ "updated": updated, "masthead": masthead }),
                "blog masthead"
            )?
        );
    } else {
        println!("Filled masthead on {updated} draft(s): {masthead:?}");
    }
    Ok(0)
}

fn cmd_blog_backfill_destinations(cli: &Cli, args: &DraftFilterArgs) -> Result<u8, CliError> {
    let context = load_context(cli)?;
    if !args.draft.is_empty() || args.limit.is_some() {
        note(
            "blog backfill-destinations: --draft/--limit are not supported by the pipeline API; every draft is checked",
        );
    }
    let updated = context
        .pipeline()
        .backfill_destinations()
        .map_err(|error| pipeline_error("blog backfill-destinations", &error))?;
    let destinations = registry::enabled_names(&context.config);
    if args.json {
        println!(
            "{}",
            pretty!(
                &json!({ "updated": updated, "destinations": destinations }),
                "blog backfill-destinations"
            )?
        );
    } else {
        println!(
            "Backfilled {updated} draft(s) onto {}.",
            destinations.join(", ")
        );
    }
    Ok(0)
}

fn scheduled_exit_code(outcome: &ScheduledOutcome) -> u8 {
    u8::from(!outcome.errors.is_empty())
}

fn scheduled_report(outcome: &ScheduledOutcome) -> Value {
    let errors: Vec<Value> = outcome
        .errors
        .iter()
        .map(|(id, error)| json!({ "id": id, "error": error }))
        .collect();
    let skipped: Vec<Value> = outcome
        .skipped
        .iter()
        .map(|(id, reason)| json!({ "id": id, "reason": reason }))
        .collect();
    json!({
        "posted": outcome.posted,
        "errors": errors,
        "skipped": skipped,
        "results": outcome.results,
    })
}

async fn cmd_blog_publish(cli: &Cli, args: &PublishArgs) -> Result<u8, CliError> {
    let context = load_context(cli)?;
    let pipeline = context.pipeline();
    if args.dry_run {
        if args.limit.is_some() {
            note("blog publish: --limit is not supported by the pipeline API");
        }
        note("blog publish: dry run lists the queue; the interval gate is not evaluated");
        let queue = pipeline
            .scheduled_queue()
            .map_err(|error| pipeline_error("blog publish", &error))?;
        if args.json {
            let rows: Vec<Value> = queue
                .iter()
                .map(|draft| json!({ "id": draft.id, "title": draft_title(draft) }))
                .collect();
            println!(
                "{}",
                pretty!(&json!({ "would_post": rows }), "blog publish")?
            );
        } else {
            println!("Would post {} draft(s).", queue.len());
            for draft in &queue {
                println!("  - {}: {}", draft.id, draft_title(draft));
            }
        }
        return Ok(0);
    }
    let outcome = pipeline
        .publish_scheduled_for(None, args.limit)
        .await
        .map_err(|error| pipeline_error("blog publish", &error))?;
    if args.json {
        println!("{}", pretty!(&scheduled_report(&outcome), "blog publish")?);
    } else {
        println!(
            "Posted {} draft(s); {} error(s).",
            outcome.posted,
            outcome.errors.len()
        );
        for result in &outcome.results {
            let link = if result.permalink.is_empty() {
                &result.post_id
            } else {
                &result.permalink
            };
            println!("  - {}: {link}", result.destination);
        }
    }
    for (id, error) in &outcome.errors {
        eprintln!("  ! {id}: {error}");
    }
    Ok(scheduled_exit_code(&outcome))
}

async fn cmd_blog_retract(cli: &Cli, args: &RetractArgs) -> Result<u8, CliError> {
    let context = load_context(cli)?;
    let draft = context
        .pipeline()
        .retract_post(&args.draft, &args.destination)
        .await
        .map_err(|error| match error {
            PipelineError::Destination(error) => {
                CliError::failure(format!("blog retract: the platform refused: {error}"))
            }
            other => pipeline_error("blog retract", &other),
        })?;
    if args.json {
        println!("{}", pretty!(&draft, "blog retract")?);
    } else {
        let pending = draft.pending_destinations().join(", ");
        println!(
            "Deleted the {} post; {} is back in the queue (destinations: {pending}).",
            args.destination, draft.id
        );
    }
    Ok(0)
}

/// A queue row's title: the caption's hook, falling back to the source title
/// (or the id).
fn draft_title(draft: &Draft) -> String {
    let fallback = if draft.title.is_empty() {
        &draft.id
    } else {
        &draft.title
    };
    display_title(&draft.caption, fallback)
}

fn queue_rows(queue: &[Draft]) -> Vec<Value> {
    queue
        .iter()
        .map(|draft| json!({ "id": draft.id, "title": draft_title(draft) }))
        .collect()
}

fn cmd_blog_queue(cli: &Cli, args: &QueueArgs) -> Result<u8, CliError> {
    let context = load_context(cli)?;
    let pipeline = context.pipeline();
    if args.reset {
        let cleared = pipeline
            .reset_queue_order()
            .map_err(|error| pipeline_error("blog queue", &error))?;
        if !args.json {
            println!("Cleared the manual order on {cleared} draft(s).");
        }
    }
    let queue = pipeline
        .scheduled_queue()
        .map_err(|error| pipeline_error("blog queue", &error))?;
    if args.json {
        println!("{}", pretty!(&queue_rows(&queue), "blog queue")?);
        return Ok(0);
    }
    if queue.is_empty() {
        println!("The post queue is empty — nothing approved to post.");
        return Ok(0);
    }
    println!("{} approved draft(s), in posting order:", queue.len());
    for (index, draft) in queue.iter().enumerate() {
        println!("  {}. {}\n     {}", index + 1, draft_title(draft), draft.id);
    }
    Ok(0)
}

fn move_position(queue: &[Draft], id: &str) -> usize {
    queue
        .iter()
        .position(|draft| draft.id == id)
        .map_or(0, |index| index + 1)
}

fn cmd_blog_move(cli: &Cli, args: &MoveArgs) -> Result<u8, CliError> {
    let context = load_context(cli)?;
    let queue = context
        .pipeline()
        .move_in_queue(&args.draft, &args.direction)
        .map_err(|error| pipeline_error("blog move", &error))?;
    println!(
        "Moved {} to position {} of {}.",
        args.draft,
        move_position(&queue, &args.draft),
        queue.len()
    );
    Ok(0)
}

fn topic_rows(topics: &[Topic]) -> Value {
    Value::Array(
        topics
            .iter()
            .map(|topic| json!({ "name": topic.name, "url": topic.url }))
            .collect(),
    )
}

fn cmd_blog_topics(cli: &Cli, args: &JsonArgs) -> Result<u8, CliError> {
    let context = load_context(cli)?;
    let topics = context
        .pipeline()
        .load_topics()
        .map_err(|error| pipeline_error("blog topics", &error))?;
    if args.json {
        println!("{}", pretty!(&topic_rows(&topics), "blog topics")?);
        return Ok(0);
    }
    if topics.is_empty() {
        let path = context.paths.resolve(&context.config.ideas.topics_file);
        println!(
            "No idea topics configured. Add systems to {}.",
            path.display()
        );
        return Ok(0);
    }
    println!("{} idea seed(s):", topics.len());
    for topic in &topics {
        let suffix = if topic.url.is_empty() {
            String::new()
        } else {
            format!("  ({})", topic.url)
        };
        println!("  - {}{suffix}", topic.name);
    }
    Ok(0)
}

fn cmd_blog_add_idea(cli: &Cli, args: &AddIdeaArgs) -> Result<u8, CliError> {
    let context = load_context(cli)?;
    if !args.excerpt.is_empty() {
        note(
            "blog add-idea: --excerpt is not supported by the pipeline API; the outline is not stored",
        );
    }
    let draft = context
        .pipeline()
        .add_idea(&args.title, &args.topic)
        .map_err(|error| pipeline_error("blog add-idea", &error))?;
    if args.json {
        println!("{}", pretty!(&draft, "blog add-idea")?);
    } else {
        println!("Queued idea {:?}: {}", draft.id, args.title);
    }
    Ok(0)
}

fn video_mode(text: &str) -> Result<VideoMode, CliError> {
    text.parse::<VideoMode>()
        .map_err(|error| CliError::usage(format!("unknown video mode: {error}")))
}

fn cmd_blog_attach_video(cli: &Cli, args: &AttachVideoArgs) -> Result<u8, CliError> {
    let context = load_context(cli)?;
    let mode = video_mode(&args.mode)?;
    let draft = context
        .pipeline()
        .attach_video(&args.draft, Path::new(&args.file), mode)
        .map_err(|error| pipeline_error("blog attach-video", &error))?;
    if args.json {
        println!("{}", pretty!(&draft, "blog attach-video")?);
    } else {
        println!(
            "Attached {} to {} as a {}, Facebook only.",
            draft.video,
            draft.id,
            draft.video_mode.label()
        );
    }
    Ok(0)
}

fn cmd_blog_detach_video(cli: &Cli, args: &DraftIdArgs) -> Result<u8, CliError> {
    let context = load_context(cli)?;
    let draft = context
        .pipeline()
        .detach_video(&args.draft)
        .map_err(|error| pipeline_error("blog detach-video", &error))?;
    if args.json {
        println!("{}", pretty!(&draft, "blog detach-video")?);
    } else {
        println!(
            "Removed the video from {}; targets stay {}.",
            draft.id,
            draft.destinations.join(", ")
        );
    }
    Ok(0)
}

fn cmd_blog_video_mode(cli: &Cli, args: &VideoModeArgs) -> Result<u8, CliError> {
    let context = load_context(cli)?;
    let mode = video_mode(&args.mode)?;
    let draft = context
        .pipeline()
        .set_video_mode(&args.draft, mode)
        .map_err(|error| pipeline_error("blog video-mode", &error))?;
    if args.json {
        println!(
            "{}",
            pretty!(
                &json!({ "id": draft.id, "video_mode": draft.video_mode }),
                "blog video-mode"
            )?
        );
    } else {
        println!(
            "{} will publish as a {}, Facebook only.",
            draft.id,
            draft.video_mode.label()
        );
    }
    Ok(0)
}

// ---------------------------------------------------------------------------
// `serve`
// ---------------------------------------------------------------------------

/// The operator service binary: the sibling of this executable, else `PATH`.
fn server_binary() -> PathBuf {
    if let Ok(current) = std::env::current_exe() {
        if let Some(directory) = current.parent() {
            let sibling = directory.join("social-bot-serve");
            if sibling.exists() {
                return sibling;
            }
        }
    }
    PathBuf::from("social-bot-serve")
}

/// `serve` starts the operator service. The service is its own binary in this
/// workspace (`social-bot-serve`, `apps/api`), so this command execs it with the
/// CLI's bind address and root rather than duplicating the Axum composition
/// root here.
fn cmd_serve(cli: &Cli, args: &ServeArgs) -> Result<u8, CliError> {
    let _ = load_context(cli)?;
    let binary = server_binary();
    let mut command = std::process::Command::new(&binary);
    command.env("SOCIAL_BOT_BIND", format!("{}:{}", args.host, args.port));
    if let Some(config) = cli.config.as_deref() {
        let root = config
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        command.env("SOCIAL_BOT_HOME", root);
    }
    let default_refresh = args.refresh_at.len() == 2
        && args.refresh_at.first().is_some_and(|slot| slot == "07:00")
        && args.refresh_at.get(1).is_some_and(|slot| slot == "19:00");
    if !default_refresh
        || args.boot_refresh
        || args.boot_scan
        || args.scan_at.is_some()
        || args.publish_at.is_some()
    {
        note(
            "serve: the operator service owns the scheduler; --refresh-at/--boot-refresh/--scan-at/--boot-scan/--publish-at are accepted but not wired to it yet",
        );
    }
    let status = command.status().map_err(|error| {
        CliError::failure(format!("serve: cannot start {}: {error}", binary.display()))
    })?;
    Ok(status
        .code()
        .and_then(|code| u8::try_from(code).ok())
        .unwrap_or(1))
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();
    match run(&cli).await {
        Ok(0) => Ok(()),
        Ok(code) => std::process::exit(i32::from(code)),
        Err(error) => {
            eprintln!("{error}");
            std::process::exit(i32::from(error.exit_code()));
        }
    }
}

#[cfg(test)]
#[allow(
    clippy::expect_used,
    clippy::unwrap_used,
    reason = "tests assert by panicking"
)]
mod tests {
    use super::*;
    use serde_json::json;
    use social_bot_domain::feed::FeedItem;

    const PHOTO: &str = "https://example.com/a.jpg";

    fn parse(argv: &[&str]) -> Cli {
        Cli::try_parse_from(argv).expect("test arguments parse")
    }

    fn post_args(argv: &[&str]) -> PostArgs {
        match parse(argv).command {
            Command::Post(post) => post,
            other => panic!("expected post, got {other:?}"),
        }
    }

    // -- post argument parsing (tests/test_cli.py TestPostArgs) --------------

    #[test]
    fn post_photo_alone_is_accepted() {
        let args = post_args(&["social-bot", "post", "--photo", PHOTO]);
        assert_eq!(args.message, None);
        assert_eq!(args.photo.as_deref(), Some(PHOTO));
    }

    #[test]
    fn post_message_plus_photo() {
        let args = post_args(&["social-bot", "post", "--message", "hi", "--photo", PHOTO]);
        assert_eq!(args.message.as_deref(), Some("hi"));
        assert_eq!(args.photo.as_deref(), Some(PHOTO));
    }

    // -- post validation (TestPostValidation) --------------------------------

    #[test]
    fn post_neither_message_nor_photo_is_usage_error() {
        let args = post_args(&["social-bot", "post"]);
        let error = validate_post(&args).expect_err("empty post is refused");
        assert!(matches!(error, CliError::Usage(_)));
        assert_eq!(error.to_string(), "post: provide --message and/or --photo");
        assert_eq!(error.exit_code(), 2);
    }

    #[test]
    fn post_photo_with_link_is_rejected() {
        let args = post_args(&[
            "social-bot",
            "post",
            "--photo",
            PHOTO,
            "--link",
            "https://x.test",
        ]);
        let error = validate_post(&args).expect_err("photo + link is refused");
        assert_eq!(
            error.to_string(),
            "post: --link cannot be combined with --photo"
        );
        assert_eq!(error.exit_code(), 2);
    }

    // -- post execution output (TestPostExecution / TestPostPrivateMode) -----

    #[test]
    fn photo_dry_run_targets_photos_endpoint() {
        let detail = json!({
            "endpoint": "123/photos",
            "params": { "url": PHOTO, "caption": "hi" },
        });
        let lines = dry_run_lines(&detail, false).expect("dry run renders");
        assert_eq!(lines[0], "dry-run: would POST to /123/photos");
        let params: Value = serde_json::from_str(&lines[1]).expect("params are JSON");
        assert_eq!(params, json!({ "url": PHOTO, "caption": "hi" }));
    }

    #[test]
    fn dry_run_marks_the_post_unpublished() {
        let detail = json!({
            "endpoint": "123/photos",
            "params": { "url": PHOTO, "caption": "hi", "published": "false" },
        });
        let lines = dry_run_lines(&detail, true).expect("dry run renders");
        assert_eq!(lines[0], "dry-run: would POST to /123/photos (unpublished)");
        let params: Value = serde_json::from_str(&lines[1]).expect("params are JSON");
        assert_eq!(params["published"], "false");
    }

    #[test]
    fn status_post_still_targets_feed() {
        let detail = json!({ "endpoint": "123/feed", "params": { "message": "hi" } });
        let lines = dry_run_lines(&detail, false).expect("dry run renders");
        assert_eq!(lines[0], "dry-run: would POST to /123/feed");
        assert_eq!(
            serde_json::from_str::<Value>(&lines[1]).expect("params are JSON"),
            json!({ "message": "hi" })
        );
    }

    #[test]
    fn photo_post_prints_the_permalink() {
        let lines = posted_lines(&json!({ "post_id": "123_456" }), false);
        assert_eq!(lines[0], "Posted. id: 123_456");
        assert_eq!(lines[1], "Permalink: https://www.facebook.com/123_456");
    }

    #[test]
    fn private_post_says_unpublished() {
        let lines = posted_lines(&json!({ "id": "photo-1" }), true);
        assert_eq!(lines, vec!["Posted privately (unpublished). id: photo-1"]);
    }

    // -- whoami / feed / refresh output (TestAccountUtilities) ---------------

    #[test]
    fn whoami_lists_pages() {
        let lines = whoami_lines(
            &json!({ "id": "1", "name": "Me" }),
            &[Account {
                id: "2".into(),
                name: "Page".into(),
            }],
            "facebook",
        );
        let output = lines.join("\n");
        assert!(output.contains("Page (id 2)"));
        assert!(output.contains("destinations.facebook.account_id"));
    }

    #[test]
    fn whoami_without_pages_explains_the_permission() {
        let lines = whoami_lines(&json!({ "id": "1", "name": "Me" }), &[], "facebook");
        assert_eq!(lines.len(), 2);
        assert!(lines[1].contains("pages_show_list"));
    }

    #[test]
    fn feed_limit_prefers_the_flag_then_the_config() {
        assert_eq!(feed_limit(Some(3), 5), 3);
        assert_eq!(feed_limit(None, 5), 5);
        // Python's `args.limit or feed.limit`: 0 is falsy.
        assert_eq!(feed_limit(Some(0), 5), 5);
    }

    #[test]
    fn feed_json_reads_items_as_json() {
        let items = vec![FeedItem {
            id: "1".into(),
            ..FeedItem::default()
        }];
        let rendered = pretty!(&items, "feed").expect("feed items encode");
        let decoded: Value = serde_json::from_str(&rendered).expect("valid JSON");
        assert_eq!(decoded[0]["id"], "1");
    }

    #[test]
    fn refresh_reports_the_cache_path() {
        let result = RefreshResult {
            count: 2,
            json_path: "/tmp/feed/latest.json".into(),
            html_path: "/tmp/feed/latest.html".into(),
        };
        assert_eq!(
            refresh_summary(&result),
            "Cached 2 post(s) -> /tmp/feed/latest.html"
        );
    }

    // -- destination listing -------------------------------------------------

    #[test]
    fn destinations_line_carries_state_and_routing() {
        let routed = vec!["facebook".to_string(), "linkedin".to_string()];
        assert_eq!(
            destination_line("facebook", "Facebook", true, &routed),
            "facebook: Facebook — configured, routed"
        );
        assert_eq!(
            destination_line("facebook", "", false, &[]),
            "facebook: facebook — not configured, not routed"
        );
    }

    // -- token precedence wiring --------------------------------------------

    #[test]
    fn cli_token_is_passed_as_the_explicit_token() {
        let mut config = Config::default();
        config.destinations.facebook.token = "config".into();
        let env = |key: &str| match key {
            "SOCIAL_BOT_TOKEN" => Some("global".into()),
            "SOCIAL_BOT_FACEBOOK_TOKEN" => Some("specific".into()),
            _ => None,
        };
        assert_eq!(
            resolve_cli_token("facebook", &config, Some("cli"), env),
            "cli"
        );
    }

    #[test]
    fn specific_env_beats_the_global_token() {
        let config = Config::default();
        let env = |key: &str| match key {
            "SOCIAL_BOT_TOKEN" => Some("global".into()),
            "SOCIAL_BOT_FACEBOOK_TOKEN" => Some("specific".into()),
            _ => None,
        };
        assert_eq!(
            resolve_cli_token("facebook", &config, None, env),
            "specific"
        );
    }

    #[test]
    fn global_token_flag_parses_before_and_after_the_subcommand() {
        let before = parse(&["social-bot", "--token", "t", "whoami"]);
        assert_eq!(before.token.as_deref(), Some("t"));
        let after = parse(&["social-bot", "whoami", "--token", "t"]);
        assert_eq!(after.token.as_deref(), Some("t"));
    }

    #[test]
    fn config_flag_is_accepted_globally() {
        let cli = parse(&["social-bot", "feed", "--config", "/etc/social/config.yaml"]);
        assert_eq!(
            cli.config.as_deref(),
            Some(Path::new("/etc/social/config.yaml"))
        );
    }

    #[test]
    fn project_root_prefers_social_bot_home() {
        assert_eq!(
            project_root(Some("/app"), Some(PathBuf::from("/work"))),
            PathBuf::from("/app")
        );
        assert_eq!(
            project_root(None, Some(PathBuf::from("/work"))),
            PathBuf::from("/work")
        );
        assert_eq!(
            project_root(Some(""), Some(PathBuf::from("/work"))),
            PathBuf::from("/work")
        );
    }

    // -- blog scan / publish output -----------------------------------------

    #[test]
    fn scan_without_errors_exits_zero() {
        let result = ScanResult {
            queued: 1,
            seen: 0,
            errors: Vec::new(),
        };
        assert_eq!(scan_exit_code(&result), 0);
        assert_eq!(
            scan_error_line(&json!({ "source": "atento-blog", "error": "boom" })),
            "  ! atento-blog: boom"
        );
    }

    #[test]
    fn scan_source_error_exits_one() {
        let result = ScanResult {
            queued: 0,
            seen: 0,
            errors: vec![json!({ "source": "atento-blog", "error": "boom" })],
        };
        assert_eq!(scan_exit_code(&result), 1);
    }

    #[test]
    fn scheduled_outcome_exits_one_on_an_error() {
        let clean = ScheduledOutcome::default();
        assert_eq!(scheduled_exit_code(&clean), 0);
        let failed = ScheduledOutcome {
            errors: vec![("a".into(), "boom".into())],
            ..ScheduledOutcome::default()
        };
        assert_eq!(scheduled_exit_code(&failed), 1);
        assert_eq!(scheduled_report(&failed)["errors"][0]["error"], "boom");
    }

    // -- queue helpers -------------------------------------------------------

    fn draft(id: &str, caption: &str, title: &str) -> Draft {
        Draft {
            id: id.into(),
            caption: caption.into(),
            title: title.into(),
            ..Draft::default()
        }
    }

    #[test]
    fn queue_titles_come_from_the_hook_not_the_source_title() {
        let queued = draft("post-one", "[Học cùng Atento]\nHook line", "Source title");
        assert_eq!(draft_title(&queued), "Hook line");
        let unwritten = draft("post-two", "", "Source title");
        assert_eq!(draft_title(&unwritten), "Source title");
        let bare = draft("post-three", "", "");
        assert_eq!(draft_title(&bare), "post-three");
    }

    #[test]
    fn queue_rows_expose_id_and_title() {
        let rows = queue_rows(&[draft("post-one", "Hook", "Source")]);
        assert_eq!(rows, vec![json!({ "id": "post-one", "title": "Hook" })]);
    }

    #[test]
    fn move_position_reports_one_based_positions() {
        let queue = vec![draft("a", "", ""), draft("b", "", "")];
        assert_eq!(move_position(&queue, "b"), 2);
        assert_eq!(move_position(&queue, "missing"), 0);
    }

    // -- topics / video modes -----------------------------------------------

    #[test]
    fn topic_rows_carry_name_and_url() {
        let topics = vec![
            Topic {
                name: "Elasticsearch".into(),
                url: "https://es.test".into(),
            },
            Topic {
                name: "MySQL".into(),
                url: String::new(),
            },
        ];
        assert_eq!(
            topic_rows(&topics),
            json!([
                { "name": "Elasticsearch", "url": "https://es.test" },
                { "name": "MySQL", "url": "" },
            ])
        );
    }

    #[test]
    fn video_mode_accepts_post_and_reel() {
        assert_eq!(video_mode("post").expect("post mode"), VideoMode::Post);
        assert_eq!(video_mode("reel").expect("reel mode"), VideoMode::Reel);
        let error = video_mode("short").expect_err("unknown mode is refused");
        assert_eq!(error.exit_code(), 2);
    }

    // -- exit codes and pipeline error mapping ------------------------------

    #[test]
    fn usage_and_failure_map_to_two_and_one() {
        assert_eq!(CliError::usage("x").exit_code(), 2);
        assert_eq!(CliError::failure("x").exit_code(), 1);
    }

    #[test]
    fn destination_refusals_are_usage_errors() {
        let refused = DestinationError::refused("facebook", "no page id");
        assert_eq!(destination_error("post", &refused).exit_code(), 2);
        let transport = DestinationError::transport("facebook", "boom");
        assert_eq!(destination_error("post", &transport).exit_code(), 1);
    }

    #[test]
    fn pipeline_errors_keep_the_python_exit_codes() {
        assert_eq!(
            pipeline_error("blog move", &PipelineError::Refused("no".into())).exit_code(),
            2
        );
        assert_eq!(
            pipeline_error("blog move", &PipelineError::NotFound("a".into())).exit_code(),
            2
        );
        assert_eq!(
            pipeline_error(
                "blog publish",
                &PipelineError::Destination(DestinationError::refused("facebook", "boom"))
            )
            .exit_code(),
            1
        );
    }

    // -- the exact command surface ------------------------------------------

    #[test]
    #[expect(
        clippy::too_many_lines,
        reason = "one table of the whole command surface"
    )]
    fn every_command_parses() {
        let cases: &[&[&str]] = &[
            &["social-bot", "whoami"],
            &["social-bot", "destinations"],
            &["social-bot", "feed"],
            &[
                "social-bot",
                "feed",
                "--limit",
                "3",
                "--page-id",
                "9",
                "--json",
            ],
            &["social-bot", "post", "--message", "hi", "--dry-run"],
            &["social-bot", "post", "--photo", PHOTO, "--link", "x"],
            &["social-bot", "post", "--message", "hi", "--private"],
            &["social-bot", "post", "--message", "hi", "--page-id", "9"],
            &[
                "social-bot",
                "post",
                "--message",
                "hi",
                "--dry-run",
                "--private",
            ],
            &["social-bot", "refresh"],
            &["social-bot", "serve"],
            &[
                "social-bot",
                "serve",
                "--host",
                "127.0.0.1",
                "--port",
                "8083",
                "--refresh-at",
                "07:00",
                "19:00",
                "--boot-refresh",
                "--scan-at",
                "06:00",
                "18:00",
                "--boot-scan",
                "--publish-at",
                "09:00",
                "21:00",
            ],
            &["social-bot", "blog", "scan"],
            &[
                "social-bot",
                "blog",
                "scan",
                "--json",
                "--source",
                "a",
                "--source",
                "b",
                "--limit",
                "3",
            ],
            &["social-bot", "blog", "localize-images"],
            &[
                "social-bot",
                "blog",
                "localize-images",
                "--draft",
                "a",
                "--limit",
                "2",
                "--json",
            ],
            &["social-bot", "blog", "masthead"],
            &[
                "social-bot",
                "blog",
                "masthead",
                "--draft",
                "a",
                "--limit",
                "2",
                "--json",
            ],
            &["social-bot", "blog", "backfill-destinations"],
            &[
                "social-bot",
                "blog",
                "backfill-destinations",
                "--draft",
                "a",
                "--limit",
                "2",
                "--json",
            ],
            &["social-bot", "blog", "publish"],
            &[
                "social-bot",
                "blog",
                "publish",
                "--limit",
                "2",
                "--dry-run",
                "--json",
            ],
            &["social-bot", "blog", "retract", "post-one"],
            &[
                "social-bot",
                "blog",
                "retract",
                "post-one",
                "--destination",
                "facebook",
                "--json",
            ],
            &["social-bot", "blog", "queue"],
            &["social-bot", "blog", "queue", "--reset", "--json"],
            &["social-bot", "blog", "move", "post-one", "up"],
            &["social-bot", "blog", "move", "post-one", "down"],
            &["social-bot", "blog", "move", "post-one", "top"],
            &["social-bot", "blog", "move", "post-one", "bottom"],
            &["social-bot", "blog", "topics", "--json"],
            &[
                "social-bot",
                "blog",
                "add-idea",
                "Some idea",
                "--topic",
                "MySQL",
            ],
            &[
                "social-bot",
                "blog",
                "add-idea",
                "Some idea",
                "--excerpt",
                "outline",
                "--json",
            ],
            &["social-bot", "blog", "attach-video", "post-one", "clip.mp4"],
            &[
                "social-bot",
                "blog",
                "attach-video",
                "post-one",
                "clip.mp4",
                "--mode",
                "reel",
                "--json",
            ],
            &["social-bot", "blog", "detach-video", "post-one", "--json"],
            &["social-bot", "blog", "video-mode", "post-one", "post"],
            &[
                "social-bot",
                "blog",
                "video-mode",
                "post-one",
                "reel",
                "--json",
            ],
        ];
        for argv in cases {
            assert!(
                Cli::try_parse_from(argv.iter().copied()).is_ok(),
                "{argv:?}"
            );
        }
    }

    #[test]
    fn scan_flags_parse() {
        match parse(&[
            "social-bot",
            "blog",
            "scan",
            "--json",
            "--source",
            "a",
            "--source",
            "b",
            "--limit",
            "3",
        ])
        .command
        {
            Command::Blog {
                command: BlogCommand::Scan(args),
            } => {
                assert!(args.json);
                assert_eq!(args.source, vec!["a", "b"]);
                assert_eq!(args.limit, Some(3));
            }
            other => panic!("expected blog scan, got {other:?}"),
        }
    }

    #[test]
    fn serve_defaults_match_the_python_cli() {
        match parse(&["social-bot", "serve"]).command {
            Command::Serve(args) => {
                assert_eq!(args.host, "0.0.0.0");
                assert_eq!(args.port, 8080);
                assert_eq!(args.refresh_at, vec!["07:00", "19:00"]);
                assert!(!args.boot_refresh);
                assert_eq!(args.scan_at, None);
                assert_eq!(args.publish_at, None);
            }
            other => panic!("expected serve, got {other:?}"),
        }
    }

    #[test]
    fn a_command_is_required() {
        assert!(Cli::try_parse_from(["social-bot"]).is_err());
    }
}
