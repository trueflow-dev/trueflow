use crate::block::BlockKind;
use crate::config::load as load_config;
use crate::context::TrueflowContext;
use crate::feedback_export::{
    DeclarationFeedbackSource, FeedbackBlockView, FeedbackCursorReadGuard,
    FeedbackCursorUpdateGuard, FeedbackEntry, FeedbackEntryKind, FeedbackQuery,
    FeedbackSinceFilter, RepoFeedbackContextResolver, collect_feedback_entries,
    feedback_since_filter_for_cursor, resolve_allowed_revisions, resolve_declaration_feedback,
    resolve_since_filter,
};
use crate::feedback_since::{FeedbackSinceExpr, ResolvedFeedbackSince as ParsedFeedbackSince};
use crate::github::{
    GhGitHubClient, GitHubClient, GitHubCommentSide, GitHubDeliveryMarker, GitHubInlineComment,
    GitHubPullRequestDeliverySnapshot, GitHubReviewDraft, PostedPullRequestReview,
    PreparedPullRequestReview, PullRequestMetadata, PullRequestRef, PullRequestReviewState,
    ResolvedPullRequestRef, materialize_pending_review_delivery_body,
    materialize_review_thread_delivery_body, parse_trueflow_delivery_marker,
    prepare_pull_request_review,
};
#[cfg(test)]
use crate::github_delivery::{GITHUB_DELIVERY_LEDGER_FILE, GITHUB_DELIVERY_LEDGER_LOCK_FILE};
use crate::github_delivery::{
    GitHubDeliveryBodyRecord, GitHubDeliveryComment, GitHubDeliveryCommentReceipt,
    GitHubDeliveryIntent, GitHubDeliveryIntentStatus, GitHubDeliveryLedger,
    GitHubDeliveryLedgerSession, GitHubDeliveryLedgerStore, GitHubDeliveryOperation,
    GitHubDeliveryOperationId, GitHubDeliveryPendingReview, GitHubDeliveryPendingReviewReceipt,
    GitHubDeliveryTerminalReason,
};
use crate::store::{
    BlockState, CommentAnchor, CommitId, DeclarationCommentAnchor, DiffCommentAnchor, FileStore,
    Record, RepoRef, ReviewDatabase, ReviewStore, SourceCommentAnchor,
};
use crate::targets::{
    ResolvedTargets, ReviewContentSource, ReviewPathSelection, ReviewTarget,
    extract_pull_request_target, resolve_targets_with, workdir_prefix_from_git_root,
};
use crate::vcs;
use anyhow::{Context, Result, anyhow};
use clap::ValueEnum;
use gix::object::tree::EntryKind;
use std::borrow::Cow;
use std::collections::HashSet;
use std::io::Write as _;
use std::path::Path;
use std::process::Command;

const TRUEFLOW_PENDING_REVIEW_MARKER: &str = "<!-- trueflow:pending-review -->";

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum FeedbackFormat {
    Xml,
    Json,
}

#[derive(Debug, Clone, Copy)]
pub struct FeedbackParams<'a> {
    pub format: FeedbackFormat,
    pub since: Option<&'a FeedbackSinceExpr>,
    pub pr: Option<&'a PullRequestRef>,
    pub dry_run: bool,
    pub open: bool,
    pub submit: bool,
    pub targets: &'a [ReviewTarget],
    pub include_approved: bool,
    pub only: &'a [BlockKind],
    pub exclude: &'a [BlockKind],
}

#[derive(Debug, Clone, Copy)]
pub struct FeedbackCollectionParams<'a> {
    pub since: Option<&'a FeedbackSinceExpr>,
    pub targets: &'a [ReviewTarget],
    pub include_approved: bool,
    pub only: &'a [BlockKind],
    pub exclude: &'a [BlockKind],
}

#[derive(Debug, Clone, Copy)]
struct FeedbackRecordFilterParams<'a> {
    since: Option<&'a FeedbackSinceExpr>,
    include_approved: bool,
    only: &'a [BlockKind],
    exclude: &'a [BlockKind],
}

#[cfg(test)]
impl FeedbackRecordFilterParams<'_> {
    fn unfiltered() -> Self {
        Self {
            since: None,
            include_approved: true,
            only: &[],
            exclude: &[],
        }
    }
}

struct FeedbackCommandResult {
    entries: Vec<FeedbackEntry>,
    cursor_update: Option<FeedbackCursorUpdate>,
}

struct FeedbackCursorUpdate {
    guard: FeedbackCursorUpdateGuard,
    database: ReviewDatabase,
    exported_record_ids: HashSet<String>,
}

struct PullRequestFeedbackSnapshot {
    database: ReviewDatabase,
    since_filter: FeedbackSinceFilter,
    _cursor_guard: Option<FeedbackCursorReadGuard>,
}

pub fn run(context: &TrueflowContext, params: FeedbackParams<'_>) -> Result<()> {
    let FeedbackParams {
        format,
        since,
        pr,
        dry_run,
        open,
        submit,
        targets,
        include_approved,
        only,
        exclude,
    } = params;
    let store_overrides = context.store_overrides();

    if let Some(pr) = pr {
        return run_pull_request_feedback(
            &store_overrides,
            pr,
            FeedbackRecordFilterParams {
                since,
                include_approved,
                only,
                exclude,
            },
            dry_run,
            open,
            submit,
        );
    }

    let result = collect_local_feedback_with_overrides(
        FeedbackCollectionParams {
            since,
            targets,
            include_approved,
            only,
            exclude,
        },
        &store_overrides,
    )?;
    render_feedback(format, &result.entries)?;
    write_feedback_cursor_update(result.cursor_update)?;

    Ok(())
}

pub fn collect_feedback_json_values(
    params: FeedbackCollectionParams<'_>,
) -> Result<Vec<serde_json::Value>> {
    let result =
        collect_local_feedback_with_overrides(params, &crate::store::StoreOverrides::default())?;
    let values = feedback_entries_to_json_values(&result.entries);
    write_feedback_cursor_update(result.cursor_update)?;
    Ok(values)
}

fn collect_local_feedback_with_overrides(
    params: FeedbackCollectionParams<'_>,
    store_overrides: &crate::store::StoreOverrides,
) -> Result<FeedbackCommandResult> {
    let FeedbackCollectionParams {
        since,
        targets,
        include_approved,
        only,
        exclude,
    } = params;

    validate_feedback_command_args(targets, None)?;
    let config = load_config()?;
    let filters = config.feedback.filters.resolve_filters(only, exclude);
    let scan_options = config.scan.resolve_options();
    let effective_since = since.unwrap_or(&config.feedback.default_since);
    let resolved_targets = resolve_local_feedback_targets(targets)?;
    let store = crate::store::FileStore::open_with_overrides(store_overrides)?;
    let since_mode = effective_since.resolve()?;
    let cursor_update_guard = match since_mode {
        ParsedFeedbackSince::Last => Some(FeedbackCursorUpdateGuard::acquire_for_store(&store)?),
        ParsedFeedbackSince::All | ParsedFeedbackSince::Timestamp(_) => None,
    };
    let database = store.load_database()?;
    let since_filter = match cursor_update_guard.as_ref() {
        Some(guard) => feedback_since_filter_for_cursor(guard.cursor(), database.records())?,
        None => resolve_since_filter(&store, since_mode)?,
    };
    let explicit_selection = resolved_targets.explicit_selection();
    let changed_selection = feedback_changed_selection(targets, &resolved_targets);
    let allowed_revisions = resolve_allowed_revisions(&resolved_targets.diff_selection)?;
    let query = FeedbackQuery {
        filters,
        explicit_selection,
        changed_selection,
        allowed_revisions,
        include_approved,
    };
    let workdir_prefix = workdir_prefix_from_git_root();
    let mut resolver = RepoFeedbackContextResolver::new(
        &resolved_targets.content_source,
        &scan_options,
        workdir_prefix.as_deref(),
    )?;
    let entries =
        collect_feedback_entries(database.records(), &since_filter, &query, &mut resolver)?;

    let cursor_update = cursor_update_guard.map(|guard| FeedbackCursorUpdate {
        guard,
        database,
        exported_record_ids: exported_feedback_record_ids(&entries),
    });

    Ok(FeedbackCommandResult {
        entries,
        cursor_update,
    })
}

fn exported_feedback_record_ids(entries: &[FeedbackEntry]) -> HashSet<String> {
    entries
        .iter()
        .flat_map(|entry| entry.reviews.iter())
        .map(|record| record.id.clone())
        .collect()
}

fn write_feedback_cursor_update(update: Option<FeedbackCursorUpdate>) -> Result<()> {
    if let Some(FeedbackCursorUpdate {
        guard,
        database,
        exported_record_ids,
    }) = update
    {
        guard.commit(database.records(), &exported_record_ids)?;
    }
    Ok(())
}

fn validate_feedback_command_args(
    targets: &[ReviewTarget],
    pr: Option<&PullRequestRef>,
) -> Result<()> {
    if pr.is_some() {
        return Ok(());
    }

    if let Some(_pull_request) = extract_pull_request_target(targets)? {
        return Err(anyhow!(
            "Pull request targets are not supported by `feedback --target`; use `feedback --pr ...` instead"
        ));
    }

    Ok(())
}

fn resolve_local_feedback_targets(targets: &[ReviewTarget]) -> Result<ResolvedTargets> {
    resolve_local_feedback_targets_with(
        targets,
        |revision| vcs::resolve_commit_id_from_workdir(revision.as_str()),
        |left, right| {
            vcs::merge_base_in_repo(&vcs::repo_from_workdir()?, left.as_str(), right.as_str())
        },
        vcs::dirty_files_from_workdir,
        || vcs::resolved_main_diff(&vcs::repo_from_workdir()?),
    )
}

fn resolve_local_feedback_targets_with<ResolveFn, MergeBaseFn, DirtyFn, MainFn>(
    targets: &[ReviewTarget],
    resolve_revision: ResolveFn,
    merge_base: MergeBaseFn,
    dirty_files: DirtyFn,
    main_diff_files: MainFn,
) -> Result<ResolvedTargets>
where
    ResolveFn: Fn(&crate::targets::RevisionExpr) -> Result<CommitId>,
    MergeBaseFn: Fn(&CommitId, &CommitId) -> Result<CommitId>,
    DirtyFn: Fn() -> Result<HashSet<crate::repo_path::RepoPath>>,
    MainFn: Fn() -> Result<(
        crate::targets::CommitRange,
        HashSet<crate::vcs::ChangedPath>,
    )>,
{
    resolve_targets_with(
        targets,
        resolve_revision,
        merge_base,
        dirty_files,
        main_diff_files,
        |_revision| Ok(HashSet::new()),
        |_start, _end| Ok(HashSet::new()),
    )
}

fn feedback_changed_selection(
    targets: &[ReviewTarget],
    resolved_targets: &ResolvedTargets,
) -> Option<ReviewPathSelection> {
    targets
        .iter()
        .any(|target| matches!(target, ReviewTarget::DirtyWorktree | ReviewTarget::MainDiff))
        .then(|| resolved_targets.changed_selection())
        .flatten()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PullRequestFeedbackPlan {
    pub draft: GitHubReviewDraft,
    pub staged_record_ids: Vec<String>,
    staged_comments: Vec<StagedPullRequestComment>,
    general_declaration_feedback: Vec<GeneralDeclarationFeedback>,
    skipped: Vec<SkippedPullRequestRecord>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct StagedPullRequestComment {
    record_id: String,
    comment: GitHubInlineComment,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct SkippedPullRequestRecord {
    record_id: String,
    reason: PullRequestFeedbackSkipReason,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct GeneralDeclarationFeedback {
    record_id: String,
    path: crate::repo_path::RepoPath,
    semantic_key: String,
    note: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PullRequestFeedbackSkipReason {
    MissingCommentAnchor,
    MissingPullRequestCommit,
    InvalidSourceAnchorRange,
    RangeDeletedByLaterCommit,
    AmbiguousLineTranslation,
    NotPresentInPrHeadDiff,
    MixedDiffRowsUnsupported,
    PathRemappingUnsupported,
    DeclarationAnchorUnsupported,
}

impl std::fmt::Display for PullRequestFeedbackSkipReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let message = match self {
            Self::MissingCommentAnchor => "missing comment anchor",
            Self::MissingPullRequestCommit => {
                "anchor revision is not in the pull request commit set"
            }
            Self::InvalidSourceAnchorRange => {
                "source anchor range is outside the anchored source file"
            }
            Self::RangeDeletedByLaterCommit => "anchored range was deleted by a later commit",
            Self::AmbiguousLineTranslation => {
                "anchored range could not be translated unambiguously"
            }
            Self::NotPresentInPrHeadDiff => {
                "anchored range is not present on the pull request head diff"
            }
            Self::MixedDiffRowsUnsupported => {
                "diff anchor rows cannot be represented on a single GitHub diff side"
            }
            Self::PathRemappingUnsupported => {
                "anchor path moved across the pull request in an unsupported or ambiguous way"
            }
            Self::DeclarationAnchorUnsupported => "declaration comment delivery is not supported",
        };
        f.write_str(message)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct PullRequestFeedbackOutcome {
    plan: PullRequestFeedbackPlan,
    delivery: Option<PullRequestFeedbackDelivery>,
    review_url: Option<String>,
    submission: Option<PullRequestFeedbackSubmission>,
}

#[derive(Debug, Clone, Copy)]
struct PullRequestFeedbackRunOptions<'a> {
    filters: FeedbackRecordFilterParams<'a>,
    dry_run: bool,
    open: bool,
    submit: bool,
}

#[cfg(test)]
impl PullRequestFeedbackRunOptions<'_> {
    fn unfiltered(dry_run: bool, open: bool, submit: bool) -> Self {
        Self {
            filters: FeedbackRecordFilterParams::unfiltered(),
            dry_run,
            open,
            submit,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum PullRequestFeedbackDelivery {
    CreatePendingReview,
    AppendToPendingReview { review: PostedPullRequestReview },
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum PullRequestFeedbackSubmission {
    NoPendingReview,
    Target { review: PostedPullRequestReview },
    Submitted { review: PostedPullRequestReview },
}

fn run_pull_request_feedback(
    store_overrides: &crate::store::StoreOverrides,
    pr: &PullRequestRef,
    filters: FeedbackRecordFilterParams<'_>,
    dry_run: bool,
    open: bool,
    submit: bool,
) -> Result<()> {
    let repo_root = vcs::git_root_from_workdir()?
        .ok_or_else(|| anyhow!("git repository required for pull request feedback"))?;
    let client = GhGitHubClient;
    let prepared = prepare_pull_request_review(&repo_root, pr, &client)?;
    let outcome = run_prepared_pull_request_feedback_with_overrides(
        &repo_root,
        store_overrides,
        &prepared,
        &client,
        PullRequestFeedbackRunOptions {
            filters,
            dry_run,
            open,
            submit,
        },
        open_url_in_browser,
    )?;
    print_pull_request_feedback_outcome(&prepared.metadata.pr, &outcome, dry_run);
    Ok(())
}

#[cfg(test)]
fn run_prepared_pull_request_feedback<C, O>(
    repo_root: &Path,
    prepared: &PreparedPullRequestReview,
    client: &C,
    dry_run: bool,
    open: bool,
    submit: bool,
    open_url: O,
) -> Result<PullRequestFeedbackOutcome>
where
    C: GitHubClient,
    O: FnMut(&str) -> Result<()>,
{
    run_prepared_pull_request_feedback_with_filters(
        repo_root,
        prepared,
        client,
        PullRequestFeedbackRunOptions::unfiltered(dry_run, open, submit),
        open_url,
    )
}

#[cfg(test)]
fn run_prepared_pull_request_feedback_with_filters<C, O>(
    repo_root: &Path,
    prepared: &PreparedPullRequestReview,
    client: &C,
    options: PullRequestFeedbackRunOptions<'_>,
    open_url: O,
) -> Result<PullRequestFeedbackOutcome>
where
    C: GitHubClient,
    O: FnMut(&str) -> Result<()>,
{
    run_prepared_pull_request_feedback_with_overrides(
        repo_root,
        &crate::store::StoreOverrides::default(),
        prepared,
        client,
        options,
        open_url,
    )
}

fn run_prepared_pull_request_feedback_with_overrides<C, O>(
    repo_root: &Path,
    store_overrides: &crate::store::StoreOverrides,
    prepared: &PreparedPullRequestReview,
    client: &C,
    options: PullRequestFeedbackRunOptions<'_>,
    mut open_url: O,
) -> Result<PullRequestFeedbackOutcome>
where
    C: GitHubClient,
    O: FnMut(&str) -> Result<()>,
{
    let repo = gix::discover(repo_root)?;
    let store = FileStore::for_root_with_overrides(repo_root, store_overrides)?;
    let ledger_store = GitHubDeliveryLedgerStore::for_directory(store.trueflow_dir());
    let mut ledger_session = ledger_store.lock()?;
    let mut delivery_snapshot = client.pull_request_delivery_snapshot(&prepared.metadata.pr)?;
    ensure_delivery_snapshot_matches_metadata(&delivery_snapshot, &prepared.metadata)?;

    if !options.dry_run {
        reconcile_active_delivery_operations(
            &mut ledger_session,
            &prepared.metadata,
            &delivery_snapshot,
        )?;
        reconcile_pending_delivery_reviews(
            &mut ledger_session,
            &prepared.metadata.pr,
            &delivery_snapshot,
        )?;
        delivery_snapshot = resume_prepared_delivery_operations(
            &mut ledger_session,
            &prepared.metadata,
            delivery_snapshot,
            client,
        )?;
    }

    if options.submit {
        return run_prepared_pull_request_feedback_submission(
            &mut ledger_session,
            &prepared.metadata,
            &delivery_snapshot,
            client,
            options.dry_run,
            options.open,
            open_url,
        );
    }

    let config = load_config()?;
    let effective_since = options
        .filters
        .since
        .unwrap_or(&config.feedback.default_since);
    let records = {
        let snapshot =
            load_pull_request_feedback_snapshot_with(&store, effective_since.resolve()?, || {
                store.load_database()
            })?;
        filter_pull_request_feedback_records(
            &config,
            repo_root,
            &prepared.metadata,
            snapshot.database.records(),
            &snapshot.since_filter,
            options.filters,
        )?
    };
    let excluded_ids = ledger_session
        .ledger()
        .excluded_record_ids_for_head(&prepared.metadata.pr, &prepared.metadata.head_sha);
    let plan =
        build_pull_request_feedback_plan(&repo, &prepared.metadata, &records, &excluded_ids)?;

    let delivery = if plan.staged_record_ids.is_empty() {
        None
    } else {
        Some(select_pull_request_feedback_delivery(
            ledger_session.ledger(),
            &prepared.metadata,
            &delivery_snapshot,
        )?)
    };

    if options.dry_run || plan.staged_record_ids.is_empty() {
        return Ok(PullRequestFeedbackOutcome {
            plan,
            delivery,
            review_url: None,
            submission: None,
        });
    }

    let review_url = match delivery
        .clone()
        .unwrap_or(PullRequestFeedbackDelivery::CreatePendingReview)
    {
        PullRequestFeedbackDelivery::CreatePendingReview => {
            deliver_pending_review_create(&mut ledger_session, &prepared.metadata, &plan, client)?
        }
        PullRequestFeedbackDelivery::AppendToPendingReview { review } => {
            deliver_pending_review_appends(
                &mut ledger_session,
                &prepared.metadata,
                &plan,
                &review,
                client,
            )?
        }
    };

    if options.open
        && let Err(error) = open_url(&review_url)
    {
        eprintln!("warning: failed to open pending review URL {review_url}: {error:#}");
    }

    Ok(PullRequestFeedbackOutcome {
        plan,
        delivery,
        review_url: Some(review_url),
        submission: None,
    })
}

fn ensure_delivery_snapshot_matches_metadata(
    snapshot: &GitHubPullRequestDeliverySnapshot,
    metadata: &PullRequestMetadata,
) -> Result<()> {
    if snapshot.pr != metadata.pr {
        return Err(anyhow!(
            "GitHub delivery snapshot was returned for {}, expected {}",
            snapshot.pr,
            metadata.pr
        ));
    }
    if snapshot.head_sha != metadata.head_sha {
        return Err(anyhow!(
            "GitHub delivery snapshot head {} does not match local pull request head {}; refusing delivery",
            snapshot.head_sha,
            metadata.head_sha
        ));
    }
    Ok(())
}

fn reconcile_active_delivery_operations(
    session: &mut GitHubDeliveryLedgerSession,
    metadata: &PullRequestMetadata,
    snapshot: &GitHubPullRequestDeliverySnapshot,
) -> Result<()> {
    let active_operations = session
        .ledger()
        .active_operations_for(&metadata.pr)
        .cloned()
        .collect::<Vec<_>>();

    for operation in active_operations {
        match operation.status {
            GitHubDeliveryIntentStatus::Prepared
                if operation.intent.head_sha() != &metadata.head_sha =>
            {
                session.ledger_mut().cancel_prepared(&operation.id)?;
                session.save()?;
            }
            GitHubDeliveryIntentStatus::Prepared => {}
            GitHubDeliveryIntentStatus::InFlight => {
                reconcile_in_flight_delivery_operation(session, metadata, snapshot, &operation)?;
                session.save()?;
            }
        }
    }

    Ok(())
}

fn resume_prepared_delivery_operations<C>(
    session: &mut GitHubDeliveryLedgerSession,
    metadata: &PullRequestMetadata,
    mut snapshot: GitHubPullRequestDeliverySnapshot,
    client: &C,
) -> Result<GitHubPullRequestDeliverySnapshot>
where
    C: GitHubClient,
{
    let operations = session
        .ledger()
        .active_operations_for(&metadata.pr)
        .filter(|operation| {
            operation.status == GitHubDeliveryIntentStatus::Prepared
                && operation.intent.head_sha() == &metadata.head_sha
        })
        .cloned()
        .collect::<Vec<_>>();

    for operation in operations {
        let may_dispatch = match &operation.intent {
            GitHubDeliveryIntent::CreatePendingReview { .. }
            | GitHubDeliveryIntent::CreatePendingReviewWithGeneralFeedback { .. } => {
                let may_create =
                    find_trueflow_pending_review(session.ledger(), metadata, &snapshot)?.is_none();
                if may_create {
                    ensure_viewer_has_no_pending_review(&snapshot)?;
                }
                may_create
            }
            GitHubDeliveryIntent::AppendReviewThread {
                review_id,
                review_node_id,
                ..
            }
            | GitHubDeliveryIntent::AppendReviewBody {
                review_id,
                review_node_id,
                ..
            } => find_trueflow_pending_review(session.ledger(), metadata, &snapshot)?.is_some_and(
                |review| {
                    review.id == *review_id && review.node_id.as_deref() == Some(review_node_id)
                },
            ),
        };
        if !may_dispatch {
            session.ledger_mut().cancel_prepared(&operation.id)?;
            session.save()?;
            continue;
        }
        dispatch_prepared_delivery_operation(session, metadata, &operation, client)?;
        snapshot = client.pull_request_delivery_snapshot(&metadata.pr)?;
        ensure_delivery_snapshot_matches_metadata(&snapshot, metadata)?;
    }
    Ok(snapshot)
}

fn dispatch_prepared_delivery_operation<C>(
    session: &mut GitHubDeliveryLedgerSession,
    metadata: &PullRequestMetadata,
    operation: &GitHubDeliveryOperation,
    client: &C,
) -> Result<String>
where
    C: GitHubClient,
{
    session
        .ledger_mut()
        .transition_to_in_flight(&operation.id)?;
    session.save()?;

    let review_url = match &operation.intent {
        GitHubDeliveryIntent::CreatePendingReview {
            review_body,
            comments,
            ..
        }
        | GitHubDeliveryIntent::CreatePendingReviewWithGeneralFeedback {
            review_body,
            comments,
            ..
        } => {
            let draft = GitHubReviewDraft {
                body: review_body.clone(),
                comments: comments
                    .iter()
                    .map(|comment| comment.comment.clone())
                    .collect(),
            };
            let review = client.create_pending_pull_request_review(
                &metadata.pr,
                &metadata.head_sha,
                &draft,
            )?;
            let review_node_id = review
                .node_id
                .clone()
                .filter(|node_id| !node_id.trim().is_empty())
                .ok_or_else(|| {
                    anyhow!(
                        "GitHub created pending review {} without a GraphQL node ID; leaving delivery InFlight",
                        review.id
                    )
                })?;
            session.ledger_mut().accept_create(
                &operation.id,
                GitHubDeliveryPendingReviewReceipt {
                    review_id: review.id,
                    review_node_id,
                    html_url: review.html_url.clone(),
                    comments: delivery_record_receipts(&operation.intent),
                },
            )?;
            review.html_url
        }
        GitHubDeliveryIntent::AppendReviewThread {
            review_id,
            review_node_id,
            review_url,
            comment,
            ..
        } => {
            let review = PostedPullRequestReview {
                id: *review_id,
                html_url: review_url.clone(),
                state: PullRequestReviewState::Pending,
                body: String::new(),
                node_id: Some(review_node_id.clone()),
            };
            let receipt = client.add_comment_to_pending_pull_request_review(
                &metadata.pr,
                &review,
                &comment.comment,
                &operation.id.to_string(),
            )?;
            if receipt.operation_id != operation.id.to_string() {
                return Err(anyhow!(
                    "GitHub returned review thread receipt for operation {}, expected {}; leaving delivery InFlight",
                    receipt.operation_id,
                    operation.id
                ));
            }
            session.ledger_mut().accept_append(
                &operation.id,
                GitHubDeliveryCommentReceipt {
                    record_id: comment.record_id.clone(),
                    operation_id: operation.id,
                    thread_node_id: Some(receipt.thread_id),
                    comment_node_id: None,
                },
            )?;
            review.html_url
        }
        GitHubDeliveryIntent::AppendReviewBody {
            review_id,
            review_url,
            body,
            records,
            ..
        } => {
            client.update_pending_pull_request_review_body(&metadata.pr, *review_id, body)?;
            session.ledger_mut().accept_append_body(
                &operation.id,
                records
                    .iter()
                    .map(|record| GitHubDeliveryCommentReceipt {
                        record_id: record.record_id.clone(),
                        operation_id: record.operation_id,
                        thread_node_id: None,
                        comment_node_id: None,
                    })
                    .collect(),
            )?;
            review_url.clone()
        }
    };
    session.save()?;
    Ok(review_url)
}

fn delivery_record_receipts(intent: &GitHubDeliveryIntent) -> Vec<GitHubDeliveryCommentReceipt> {
    intent
        .comments()
        .iter()
        .map(|comment| GitHubDeliveryCommentReceipt {
            record_id: comment.record_id.clone(),
            operation_id: comment.operation_id,
            thread_node_id: None,
            comment_node_id: None,
        })
        .chain(
            intent
                .body_records()
                .iter()
                .map(|record| GitHubDeliveryCommentReceipt {
                    record_id: record.record_id.clone(),
                    operation_id: record.operation_id,
                    thread_node_id: None,
                    comment_node_id: None,
                }),
        )
        .collect()
}

fn reconcile_in_flight_delivery_operation(
    session: &mut GitHubDeliveryLedgerSession,
    metadata: &PullRequestMetadata,
    snapshot: &GitHubPullRequestDeliverySnapshot,
    operation: &GitHubDeliveryOperation,
) -> Result<()> {
    match &operation.intent {
        GitHubDeliveryIntent::CreatePendingReview {
            head_sha, comments, ..
        }
        | GitHubDeliveryIntent::CreatePendingReviewWithGeneralFeedback {
            head_sha, comments, ..
        } => {
            let operation_id = operation.id.to_string();
            let matching_reviews = snapshot
                .reviews
                .iter()
                .filter(|review| {
                    (review.state == PullRequestReviewState::Pending || review.state.is_terminal())
                        && review.viewer_did_author
                        && review.head_sha.as_ref() == Some(head_sha)
                        && matches!(
                            parse_trueflow_delivery_marker(&review.body),
                            Ok(Some(GitHubDeliveryMarker::CreatePendingReview {
                                operation_id: marker_operation_id,
                                head_sha: marker_head_sha,
                            })) if marker_operation_id == operation_id && marker_head_sha == *head_sha
                        )
                })
                .collect::<Vec<_>>();
            if matching_reviews.len() != 1 {
                return Err(unreconciled_in_flight_error(operation));
            }
            let review = matching_reviews[0];
            let Some(review_id) = review.database_id.filter(|id| *id != 0) else {
                return Err(unreconciled_in_flight_error(operation));
            };

            let mut receipts = comments
                .iter()
                .map(|comment| {
                    remote_comment_receipt(snapshot, &review.node_id, comment)?
                        .ok_or_else(|| unreconciled_in_flight_error(operation))
                })
                .collect::<Result<Vec<_>>>()?;
            receipts.extend(operation.intent.body_records().iter().map(|record| {
                GitHubDeliveryCommentReceipt {
                    record_id: record.record_id.clone(),
                    operation_id: record.operation_id,
                    thread_node_id: None,
                    comment_node_id: None,
                }
            }));
            session.ledger_mut().accept_create(
                &operation.id,
                GitHubDeliveryPendingReviewReceipt {
                    review_id,
                    review_node_id: review.node_id.clone(),
                    html_url: review.html_url.clone(),
                    comments: receipts,
                },
            )?;
            if review.state.is_terminal() {
                session.ledger_mut().tombstone_pending_review(
                    &metadata.pr,
                    review_id,
                    GitHubDeliveryTerminalReason::Submitted,
                )?;
            }
            Ok(())
        }
        GitHubDeliveryIntent::AppendReviewThread {
            head_sha,
            review_id,
            review_node_id,
            comment,
            ..
        } => {
            let Some(review) = snapshot.reviews.iter().find(|review| {
                review.node_id == *review_node_id
                    && review.database_id == Some(*review_id)
                    && (review.state == PullRequestReviewState::Pending
                        || review.state.is_terminal())
                    && review.viewer_did_author
                    && review.head_sha.as_ref() == Some(head_sha)
            }) else {
                return Err(unreconciled_in_flight_error(operation));
            };
            let receipt = remote_comment_receipt(snapshot, review_node_id, comment)?
                .ok_or_else(|| unreconciled_in_flight_error(operation))?;
            session.ledger_mut().accept_append(&operation.id, receipt)?;
            if review.state.is_terminal() {
                session.ledger_mut().tombstone_pending_review(
                    &metadata.pr,
                    *review_id,
                    GitHubDeliveryTerminalReason::Submitted,
                )?;
            }
            Ok(())
        }
        GitHubDeliveryIntent::AppendReviewBody {
            head_sha,
            review_id,
            review_node_id,
            body,
            records,
            ..
        } => {
            let Some(review) = snapshot.reviews.iter().find(|review| {
                review.node_id == *review_node_id
                    && review.database_id == Some(*review_id)
                    && (review.state == PullRequestReviewState::Pending
                        || review.state.is_terminal())
                    && review.viewer_did_author
                    && review.head_sha.as_ref() == Some(head_sha)
                    && review.body == *body
            }) else {
                return Err(unreconciled_in_flight_error(operation));
            };
            session.ledger_mut().accept_append_body(
                &operation.id,
                records
                    .iter()
                    .map(|record| GitHubDeliveryCommentReceipt {
                        record_id: record.record_id.clone(),
                        operation_id: record.operation_id,
                        thread_node_id: None,
                        comment_node_id: None,
                    })
                    .collect(),
            )?;
            if review.state.is_terminal() {
                session.ledger_mut().tombstone_pending_review(
                    &metadata.pr,
                    *review_id,
                    GitHubDeliveryTerminalReason::Submitted,
                )?;
            }
            Ok(())
        }
    }
}

fn remote_comment_receipt(
    snapshot: &GitHubPullRequestDeliverySnapshot,
    review_node_id: &str,
    expected: &GitHubDeliveryComment,
) -> Result<Option<GitHubDeliveryCommentReceipt>> {
    let expected_operation_id = expected.operation_id.to_string();
    let mut receipts = Vec::new();

    for thread in &snapshot.threads {
        if thread.review_node_id.as_deref() != Some(review_node_id)
            || thread.path != expected.comment.path.as_str()
            || thread.line != Some(expected.comment.line)
            || thread.side != Some(expected.comment.side)
            || thread.start_line != expected.comment.start_line
            || thread.start_side != expected.comment.start_side
        {
            continue;
        }

        for comment in &thread.comments {
            let marker = parse_trueflow_delivery_marker(&comment.body)?;
            let Some(GitHubDeliveryMarker::ReviewThread { operation_id }) = marker else {
                continue;
            };
            if operation_id != expected_operation_id {
                continue;
            }
            if comment.reply_to_node_id.is_some()
                || !comment.viewer_did_author
                || comment.review_node_id.as_deref() != Some(review_node_id)
                || comment.body != expected.comment.body
            {
                return Err(anyhow!(
                    "GitHub delivery operation {} has a conflicting remote thread acknowledgement",
                    expected.operation_id
                ));
            }
            receipts.push(GitHubDeliveryCommentReceipt {
                record_id: expected.record_id.clone(),
                operation_id: expected.operation_id,
                thread_node_id: Some(thread.node_id.clone()),
                comment_node_id: Some(comment.node_id.clone()),
            });
        }
    }

    match receipts.len() {
        0 => Ok(None),
        1 => Ok(receipts.pop()),
        count => Err(anyhow!(
            "GitHub delivery operation {} has {count} matching remote thread acknowledgements",
            expected.operation_id
        )),
    }
}

fn unreconciled_in_flight_error(operation: &GitHubDeliveryOperation) -> anyhow::Error {
    anyhow!(
        "delivery operation {} remains InFlight and the GitHub snapshot does not contain one exact trueflow-owned acknowledgement; refusing new delivery mutations",
        operation.id
    )
}

fn reconcile_pending_delivery_reviews(
    session: &mut GitHubDeliveryLedgerSession,
    pr: &ResolvedPullRequestRef,
    snapshot: &GitHubPullRequestDeliverySnapshot,
) -> Result<()> {
    let pending_review_ids = session
        .ledger()
        .pending_reviews()
        .iter()
        .filter(|review| review.pr == *pr)
        .map(|review| review.review_id)
        .collect::<Vec<_>>();

    for review_id in pending_review_ids {
        let remote_review = snapshot
            .reviews
            .iter()
            .find(|review| review.database_id == Some(review_id));
        let reason = match remote_review {
            None => Some(GitHubDeliveryTerminalReason::Missing),
            Some(review) if review.state.is_terminal() => {
                Some(GitHubDeliveryTerminalReason::Submitted)
            }
            Some(_) => None,
        };
        if let Some(reason) = reason {
            session
                .ledger_mut()
                .tombstone_pending_review(pr, review_id, reason)?;
            session.save()?;
        }
    }
    Ok(())
}

fn deliver_pending_review_create<C>(
    session: &mut GitHubDeliveryLedgerSession,
    metadata: &PullRequestMetadata,
    plan: &PullRequestFeedbackPlan,
    client: &C,
) -> Result<String>
where
    C: GitHubClient,
{
    let operation_id = GitHubDeliveryOperationId::new();
    let comments = plan
        .staged_comments
        .iter()
        .map(materialize_delivery_comment)
        .collect::<Result<Vec<_>>>()?;
    let general_records = plan
        .general_declaration_feedback
        .iter()
        .map(|feedback| GitHubDeliveryBodyRecord {
            record_id: feedback.record_id.clone(),
            operation_id: GitHubDeliveryOperationId::new(),
        })
        .collect::<Vec<_>>();
    let review_body = materialize_pending_review_delivery_body(
        &plan.draft.body,
        &operation_id.to_string(),
        &metadata.head_sha,
    )?;
    let intent = if general_records.is_empty() {
        GitHubDeliveryIntent::CreatePendingReview {
            pr: metadata.pr.clone(),
            head_sha: metadata.head_sha.clone(),
            review_body,
            comments,
        }
    } else {
        GitHubDeliveryIntent::CreatePendingReviewWithGeneralFeedback {
            pr: metadata.pr.clone(),
            head_sha: metadata.head_sha.clone(),
            review_body,
            comments,
            general_records,
        }
    };
    let operation = GitHubDeliveryOperation::prepared(operation_id, intent);

    session.ledger_mut().prepare(operation.clone())?;
    session.save()?;
    dispatch_prepared_delivery_operation(session, metadata, &operation, client)
}

fn deliver_pending_review_appends<C>(
    session: &mut GitHubDeliveryLedgerSession,
    metadata: &PullRequestMetadata,
    plan: &PullRequestFeedbackPlan,
    review: &PostedPullRequestReview,
    client: &C,
) -> Result<String>
where
    C: GitHubClient,
{
    let pending = session
        .ledger()
        .pending_reviews()
        .iter()
        .find(|pending| {
            pending.pr == metadata.pr
                && pending.head_sha == metadata.head_sha
                && pending.review_id == review.id
        })
        .cloned()
        .ok_or_else(|| {
            anyhow!(
                "pending review {} is not backed by a durable v2 delivery receipt",
                review.id
            )
        })?;

    if let Some(general_body) =
        build_general_declaration_feedback_body(&plan.general_declaration_feedback)
    {
        let body = format!("{}\n\n{general_body}", review.body.trim_end());
        if body == review.body {
            return Err(anyhow!(
                "general feedback did not change pending review {}; refusing a no-op receipt",
                review.id
            ));
        }
        let operation_id = GitHubDeliveryOperationId::new();
        let records = plan
            .general_declaration_feedback
            .iter()
            .map(|feedback| GitHubDeliveryBodyRecord {
                record_id: feedback.record_id.clone(),
                operation_id: GitHubDeliveryOperationId::new(),
            })
            .collect();
        let operation = GitHubDeliveryOperation::prepared(
            operation_id,
            GitHubDeliveryIntent::AppendReviewBody {
                pr: metadata.pr.clone(),
                head_sha: metadata.head_sha.clone(),
                review_id: pending.review_id,
                review_node_id: pending.review_node_id.clone(),
                review_url: pending.html_url.clone(),
                body,
                records,
            },
        );
        session.ledger_mut().prepare(operation.clone())?;
        session.save()?;
        dispatch_prepared_delivery_operation(session, metadata, &operation, client)?;
    }

    for staged in &plan.staged_comments {
        let operation_id = GitHubDeliveryOperationId::new();
        let comment = materialize_delivery_comment_with_id(staged, operation_id)?;
        let operation = GitHubDeliveryOperation::prepared(
            operation_id,
            GitHubDeliveryIntent::AppendReviewThread {
                pr: metadata.pr.clone(),
                head_sha: metadata.head_sha.clone(),
                review_id: pending.review_id,
                review_node_id: pending.review_node_id.clone(),
                review_url: pending.html_url.clone(),
                comment,
            },
        );
        session.ledger_mut().prepare(operation.clone())?;
        session.save()?;
        dispatch_prepared_delivery_operation(session, metadata, &operation, client)?;
    }
    Ok(review.html_url.clone())
}

fn materialize_delivery_comment(
    staged: &StagedPullRequestComment,
) -> Result<GitHubDeliveryComment> {
    materialize_delivery_comment_with_id(staged, GitHubDeliveryOperationId::new())
}

fn materialize_delivery_comment_with_id(
    staged: &StagedPullRequestComment,
    operation_id: GitHubDeliveryOperationId,
) -> Result<GitHubDeliveryComment> {
    let mut comment = staged.comment.clone();
    comment.body =
        materialize_review_thread_delivery_body(&comment.body, &operation_id.to_string())?;
    Ok(GitHubDeliveryComment {
        record_id: staged.record_id.clone(),
        operation_id,
        comment,
    })
}

fn run_prepared_pull_request_feedback_submission<C, O>(
    session: &mut GitHubDeliveryLedgerSession,
    metadata: &PullRequestMetadata,
    snapshot: &GitHubPullRequestDeliverySnapshot,
    client: &C,
    dry_run: bool,
    open: bool,
    mut open_url: O,
) -> Result<PullRequestFeedbackOutcome>
where
    C: GitHubClient,
    O: FnMut(&str) -> Result<()>,
{
    let pr = &metadata.pr;
    let Some(review) = find_trueflow_pending_review(session.ledger(), metadata, snapshot)? else {
        return Ok(PullRequestFeedbackOutcome {
            plan: empty_pull_request_feedback_plan(),
            delivery: None,
            review_url: None,
            submission: Some(PullRequestFeedbackSubmission::NoPendingReview),
        });
    };

    if dry_run {
        return Ok(PullRequestFeedbackOutcome {
            plan: empty_pull_request_feedback_plan(),
            delivery: None,
            review_url: None,
            submission: Some(PullRequestFeedbackSubmission::Target { review }),
        });
    }

    let submitted = client.submit_pending_pull_request_review(pr, review.id)?;
    ensure_submitted_pull_request_review_state(&submitted)?;
    let review_url = submitted.html_url.clone();
    session.ledger_mut().tombstone_pending_review(
        pr,
        review.id,
        GitHubDeliveryTerminalReason::Submitted,
    )?;
    session.save()?;

    if open && let Err(error) = open_url(&review_url) {
        eprintln!("warning: failed to open submitted review URL {review_url}: {error:#}");
    }

    Ok(PullRequestFeedbackOutcome {
        plan: empty_pull_request_feedback_plan(),
        delivery: None,
        review_url: Some(review_url),
        submission: Some(PullRequestFeedbackSubmission::Submitted { review: submitted }),
    })
}

fn ensure_submitted_pull_request_review_state(review: &PostedPullRequestReview) -> Result<()> {
    if review.state.is_terminal() {
        return Ok(());
    }

    Err(anyhow!(
        "GitHub returned non-terminal review state {:?} after submitting review {}; leaving local pending review state unchanged",
        review.state,
        review.id
    ))
}

fn empty_pull_request_feedback_plan() -> PullRequestFeedbackPlan {
    PullRequestFeedbackPlan {
        draft: GitHubReviewDraft {
            body: String::new(),
            comments: Vec::new(),
        },
        staged_record_ids: Vec::new(),
        staged_comments: Vec::new(),
        general_declaration_feedback: Vec::new(),
        skipped: Vec::new(),
    }
}

fn select_pull_request_feedback_delivery(
    ledger: &GitHubDeliveryLedger,
    metadata: &PullRequestMetadata,
    snapshot: &GitHubPullRequestDeliverySnapshot,
) -> Result<PullRequestFeedbackDelivery> {
    if let Some(review) = find_trueflow_pending_review(ledger, metadata, snapshot)? {
        return Ok(PullRequestFeedbackDelivery::AppendToPendingReview { review });
    }

    ensure_viewer_has_no_pending_review(snapshot)?;
    Ok(PullRequestFeedbackDelivery::CreatePendingReview)
}

/// GitHub allows one pending review per user per pull request, so a create
/// beside any other viewer-authored pending review would be rejected after the
/// intent is already InFlight.
fn ensure_viewer_has_no_pending_review(snapshot: &GitHubPullRequestDeliverySnapshot) -> Result<()> {
    match snapshot
        .reviews
        .iter()
        .find(|review| review.viewer_did_author && review.state == PullRequestReviewState::Pending)
    {
        Some(review) => Err(anyhow!(
            "GitHub allows only one pending review per user on {}, and you already have pending review {} that trueflow cannot append to for head {}; submit or discard it on GitHub, then rerun trueflow feedback",
            snapshot.pr,
            review.html_url,
            snapshot.head_sha
        )),
        None => Ok(()),
    }
}

fn find_trueflow_pending_review(
    ledger: &GitHubDeliveryLedger,
    metadata: &PullRequestMetadata,
    snapshot: &GitHubPullRequestDeliverySnapshot,
) -> Result<Option<PostedPullRequestReview>> {
    for pending in ledger.pending_reviews().iter().rev() {
        if pending.pr != metadata.pr || pending.head_sha != metadata.head_sha {
            continue;
        }
        let Some(review) = snapshot
            .reviews
            .iter()
            .find(|review| review.database_id == Some(pending.review_id))
        else {
            continue;
        };
        if review.node_id != pending.review_node_id
            || review.state != PullRequestReviewState::Pending
            || !review.viewer_did_author
            || review.head_sha.as_ref() != Some(&metadata.head_sha)
            || !review_matches_pending_receipt(review.body.as_str(), pending)
        {
            continue;
        }
        return Ok(Some(PostedPullRequestReview {
            id: pending.review_id,
            html_url: review.html_url.clone(),
            state: review.state,
            body: review.body.clone(),
            node_id: Some(review.node_id.clone()),
        }));
    }

    Ok(None)
}

fn review_matches_pending_receipt(body: &str, pending: &GitHubDeliveryPendingReview) -> bool {
    let Some(operation_id) = pending.create_operation_id else {
        return false;
    };
    matches!(
        parse_trueflow_delivery_marker(body),
        Ok(Some(GitHubDeliveryMarker::CreatePendingReview {
            operation_id: marker_operation_id,
            head_sha,
        })) if marker_operation_id == operation_id.to_string() && head_sha == pending.head_sha
    )
}

fn load_pull_request_feedback_snapshot_with<LoadDatabase>(
    store: &FileStore,
    since: ParsedFeedbackSince,
    load_database: LoadDatabase,
) -> Result<PullRequestFeedbackSnapshot>
where
    LoadDatabase: FnOnce() -> Result<ReviewDatabase>,
{
    let cursor_guard = match since {
        ParsedFeedbackSince::Last => Some(FeedbackCursorReadGuard::acquire_for_store(store)?),
        ParsedFeedbackSince::All | ParsedFeedbackSince::Timestamp(_) => None,
    };
    let database = load_database()?;
    let since_filter = match cursor_guard.as_ref() {
        Some(guard) => feedback_since_filter_for_cursor(guard.cursor(), database.records())?,
        None => resolve_since_filter(store, since)?,
    };

    Ok(PullRequestFeedbackSnapshot {
        database,
        since_filter,
        _cursor_guard: cursor_guard,
    })
}

fn filter_pull_request_feedback_records(
    config: &crate::config::TrueflowConfig,
    repo_root: &Path,
    metadata: &PullRequestMetadata,
    records: &[Record],
    since_filter: &FeedbackSinceFilter,
    filters: FeedbackRecordFilterParams<'_>,
) -> Result<Vec<Record>> {
    let block_filters = config
        .feedback
        .filters
        .resolve_filters(filters.only, filters.exclude);
    let scan_options = config.scan.resolve_options();
    let allowed_revisions = Some(
        metadata
            .commits
            .iter()
            .map(|commit| commit.sha.as_str().to_string())
            .collect::<HashSet<_>>(),
    );
    let query = FeedbackQuery {
        filters: block_filters,
        explicit_selection: None,
        changed_selection: None,
        allowed_revisions,
        include_approved: filters.include_approved,
    };
    let content_source = ReviewContentSource::Revision(metadata.head_sha.clone());
    let mut resolver = RepoFeedbackContextResolver::new_for_repo_root(
        &content_source,
        &scan_options,
        None,
        repo_root,
    )?;
    let entries = collect_feedback_entries(records, since_filter, &query, &mut resolver)?;

    Ok(entries
        .into_iter()
        .flat_map(|entry| entry.reviews)
        .collect())
}

pub fn build_pull_request_feedback_plan(
    repo: &gix::Repository,
    metadata: &PullRequestMetadata,
    records: &[Record],
    excluded_ids: &HashSet<String>,
) -> Result<PullRequestFeedbackPlan> {
    let mut staged_comments = Vec::new();
    let mut general_declaration_feedback = Vec::new();
    let mut skipped = Vec::new();
    // GitHub diffs a PR from the merge base, not from the base-branch tip.
    let merge_base =
        vcs::merge_base_in_repo(repo, metadata.base_sha.as_str(), metadata.head_sha.as_str())?;

    for record in records {
        if excluded_ids.contains(&record.id) {
            continue;
        }
        let Some(note) = record.note.as_ref().filter(|note| !note.trim().is_empty()) else {
            continue;
        };

        if matches!(
            record.target,
            crate::store::ReviewTargetRef::Declaration { .. }
        ) {
            match map_record_to_github_comment(repo, metadata, &merge_base, record, note)? {
                Ok(comment) => staged_comments.push(StagedPullRequestComment {
                    record_id: record.id.clone(),
                    comment,
                }),
                Err(_) => {
                    let Some(locator) = record.declaration_locator.as_ref() else {
                        continue;
                    };
                    general_declaration_feedback.push(GeneralDeclarationFeedback {
                        record_id: record.id.clone(),
                        path: locator.path.clone(),
                        semantic_key: locator.declaration_key.as_str().to_string(),
                        note: note.clone(),
                    });
                }
            }
            continue;
        }

        let Some(record_revision) = effective_pull_request_record_revision(record) else {
            continue;
        };
        if !pull_request_contains_revision(metadata, record_revision) {
            continue;
        }
        match map_record_to_github_comment(repo, metadata, &merge_base, record, note)? {
            Ok(comment) => staged_comments.push(StagedPullRequestComment {
                record_id: record.id.clone(),
                comment,
            }),
            Err(reason) => skipped.push(SkippedPullRequestRecord {
                record_id: record.id.clone(),
                reason,
            }),
        }
    }

    staged_comments.sort_by(|left, right| {
        left.comment
            .path
            .cmp(&right.comment.path)
            .then(left.comment.line.cmp(&right.comment.line))
            .then(left.comment.body.cmp(&right.comment.body))
            .then(left.record_id.cmp(&right.record_id))
    });
    general_declaration_feedback.sort_by(|left, right| {
        left.path
            .cmp(&right.path)
            .then(left.semantic_key.cmp(&right.semantic_key))
            .then(left.record_id.cmp(&right.record_id))
            .then(left.note.cmp(&right.note))
    });
    let comments = staged_comments
        .iter()
        .map(|staged| staged.comment.clone())
        .collect::<Vec<_>>();
    let mut staged_record_ids = staged_comments
        .iter()
        .map(|staged| staged.record_id.clone())
        .chain(
            general_declaration_feedback
                .iter()
                .map(|feedback| feedback.record_id.clone()),
        )
        .collect::<Vec<_>>();
    staged_record_ids.sort();
    staged_record_ids.dedup();

    Ok(PullRequestFeedbackPlan {
        draft: GitHubReviewDraft {
            body: build_pull_request_review_body(
                metadata,
                comments.len(),
                skipped.len(),
                &general_declaration_feedback,
            ),
            comments,
        },
        staged_record_ids,
        staged_comments,
        general_declaration_feedback,
        skipped,
    })
}

fn map_record_to_github_comment(
    repo: &gix::Repository,
    metadata: &PullRequestMetadata,
    merge_base: &CommitId,
    record: &Record,
    note: &str,
) -> Result<std::result::Result<GitHubInlineComment, PullRequestFeedbackSkipReason>> {
    let Some(anchor) = &record.comment_anchor else {
        return Ok(Err(PullRequestFeedbackSkipReason::MissingCommentAnchor));
    };

    match anchor {
        CommentAnchor::Source(anchor) => {
            map_source_anchor_to_github_comment(repo, metadata, merge_base, anchor, note)
        }
        CommentAnchor::Diff(anchor) => {
            map_diff_anchor_to_github_comment(repo, metadata, merge_base, anchor, note)
        }
        CommentAnchor::Declaration(anchor) => map_declaration_anchor_to_github_comment(
            repo, metadata, merge_base, record, anchor, note,
        ),
    }
}

fn map_declaration_anchor_to_github_comment(
    repo: &gix::Repository,
    metadata: &PullRequestMetadata,
    merge_base: &CommitId,
    record: &Record,
    anchor: &DeclarationCommentAnchor,
    note: &str,
) -> Result<std::result::Result<GitHubInlineComment, PullRequestFeedbackSkipReason>> {
    if record.block_state != BlockState::Committed || anchor.ranges.len() != 1 {
        return Ok(Err(
            PullRequestFeedbackSkipReason::DeclarationAnchorUnsupported,
        ));
    }
    let Some(effective_revision) = effective_pull_request_record_revision(record) else {
        return Ok(Err(PullRequestFeedbackSkipReason::MissingPullRequestCommit));
    };
    if !pull_request_contains_revision(metadata, effective_revision) {
        return Ok(Err(PullRequestFeedbackSkipReason::MissingPullRequestCommit));
    }
    let Some(source_revision) = record_revision(record) else {
        return Ok(Err(PullRequestFeedbackSkipReason::MissingPullRequestCommit));
    };
    let Some(locator) = record.declaration_locator.as_ref() else {
        return Ok(Err(
            PullRequestFeedbackSkipReason::DeclarationAnchorUnsupported,
        ));
    };
    let Some(source) = source_blob_in_revision(repo, source_revision, &locator.path)? else {
        return Ok(Err(
            PullRequestFeedbackSkipReason::RangeDeletedByLaterCommit,
        ));
    };
    let path = Path::new(locator.path.as_str());
    let language = path
        .extension()
        .and_then(|extension| extension.to_str())
        .and_then(crate::analysis::Language::from_extension)
        .or_else(|| {
            path.file_name()
                .and_then(|name| name.to_str())
                .and_then(crate::analysis::Language::from_file_name)
        })
        .unwrap_or(crate::analysis::Language::Unknown);
    let snapshot = crate::declaration::snapshot::SourceSnapshot::new(
        crate::declaration::snapshot::SnapshotId::new(
            locator.reviewed_snapshot.snapshot_id.clone(),
        ),
        path,
        language,
        &source,
    );
    let catalog = [DeclarationFeedbackSource::from_snapshot(snapshot)?];
    if resolve_declaration_feedback(record, &catalog)?.is_none() {
        return Ok(Err(
            PullRequestFeedbackSkipReason::DeclarationAnchorUnsupported,
        ));
    }

    let range = &anchor.ranges[0];
    let Some(source_anchor) = declaration_range_source_anchor(
        source_revision,
        &locator.path,
        &source,
        range.start_byte,
        range.end_byte,
    ) else {
        return Ok(Err(PullRequestFeedbackSkipReason::InvalidSourceAnchorRange));
    };
    match &record.declaration_deletion {
        None => {
            map_source_anchor_to_github_comment(repo, metadata, merge_base, &source_anchor, note)
        }
        Some(_) => map_deleted_declaration_anchor_to_github_comment(
            repo,
            metadata,
            merge_base,
            &source_anchor,
            note,
        ),
    }
}

fn map_deleted_declaration_anchor_to_github_comment(
    repo: &gix::Repository,
    metadata: &PullRequestMetadata,
    merge_base: &CommitId,
    source_anchor: &SourceCommentAnchor,
    note: &str,
) -> Result<std::result::Result<GitHubInlineComment, PullRequestFeedbackSkipReason>> {
    let first_source_line = match source_anchor.start_line.checked_add(1) {
        Some(line) if line <= source_anchor.end_line => line,
        _ => return Ok(Err(PullRequestFeedbackSkipReason::InvalidSourceAnchorRange)),
    };
    let lines = (first_source_line..=source_anchor.end_line).collect::<Vec<_>>();
    let translated = if source_anchor.revision == *merge_base {
        if !path_exists_in_revision(repo, merge_base, &source_anchor.path)? {
            return Ok(Err(
                PullRequestFeedbackSkipReason::RangeDeletedByLaterCommit,
            ));
        }
        TranslatedSourceAnchor {
            path: source_anchor.path.clone(),
            first_line: first_source_line,
            last_line: source_anchor.end_line,
        }
    } else if let Some(base_commit_index) = metadata
        .commits
        .iter()
        .position(|commit| commit.sha == source_anchor.revision)
    {
        let Some(deleting_commit) = metadata.commits.get(base_commit_index + 1) else {
            return Ok(Err(PullRequestFeedbackSkipReason::MissingPullRequestCommit));
        };
        let diff_anchor = DiffCommentAnchor {
            revision: deleting_commit.sha.clone(),
            path: source_anchor.path.clone(),
            rows: lines
                .iter()
                .map(|&old_line| crate::store::DiffCommentAnchorRow {
                    kind: crate::store::CommentAnchorDiffLineKind::Removed,
                    old_line: Some(old_line),
                    new_line: None,
                })
                .collect(),
        };
        match translate_left_diff_anchor_to_base(repo, metadata, merge_base, &diff_anchor, &lines)?
        {
            Ok(translated) => translated,
            Err(reason) => return Ok(Err(reason)),
        }
    } else if source_anchor.revision == metadata.base_sha {
        let mut path = source_anchor.path.clone();
        let mut mapped_lines = lines;
        if !path_exists_in_revision(repo, merge_base, &path)? {
            let Some(source_path) =
                pure_rename_source(repo, merge_base, &metadata.base_sha, &path)?
            else {
                return Ok(Err(PullRequestFeedbackSkipReason::PathRemappingUnsupported));
            };
            path = source_path;
        } else {
            let hunks = vcs::diff_hunks_for_file_in_range(
                repo,
                merge_base.as_str(),
                metadata.base_sha.as_str(),
                &path,
            )?;
            if !hunks.is_empty() {
                let Some(previous_lines) = mapped_lines
                    .into_iter()
                    .map(|line| translate_new_line_to_old_line_strict(line, &hunks))
                    .collect::<Option<Vec<_>>>()
                else {
                    return Ok(Err(
                        PullRequestFeedbackSkipReason::RangeDeletedByLaterCommit,
                    ));
                };
                if !is_contiguous(&previous_lines) {
                    return Ok(Err(PullRequestFeedbackSkipReason::AmbiguousLineTranslation));
                }
                mapped_lines = previous_lines;
            }
        }
        let Some(&first_line) = mapped_lines.first() else {
            return Ok(Err(PullRequestFeedbackSkipReason::InvalidSourceAnchorRange));
        };
        let last_line = *mapped_lines.last().unwrap_or(&first_line);
        TranslatedSourceAnchor {
            path,
            first_line,
            last_line,
        }
    } else {
        return Ok(Err(PullRequestFeedbackSkipReason::MissingPullRequestCommit));
    };

    if !head_diff_contains_left_side_range(
        repo,
        metadata,
        merge_base,
        &translated.path,
        translated.first_line,
        translated.last_line,
    )? {
        return Ok(Err(PullRequestFeedbackSkipReason::NotPresentInPrHeadDiff));
    }

    Ok(Ok(GitHubInlineComment {
        path: translated.path,
        line: translated.last_line,
        side: GitHubCommentSide::Left,
        start_line: (translated.first_line != translated.last_line)
            .then_some(translated.first_line),
        start_side: (translated.first_line != translated.last_line)
            .then_some(GitHubCommentSide::Left),
        body: note.to_string(),
    }))
}

fn declaration_range_source_anchor(
    revision: &CommitId,
    path: &crate::repo_path::RepoPath,
    source: &str,
    start_byte: usize,
    end_byte: usize,
) -> Option<SourceCommentAnchor> {
    if start_byte >= end_byte
        || end_byte > source.len()
        || !source.is_char_boundary(start_byte)
        || !source.is_char_boundary(end_byte)
    {
        return None;
    }
    let newlines_before = |end: usize| {
        source.as_bytes()[..end]
            .iter()
            .filter(|byte| **byte == b'\n')
            .count()
    };
    let start_line = u32::try_from(newlines_before(start_byte)).ok()?;
    let last_line = u32::try_from(newlines_before(end_byte - 1)).ok()?;
    Some(SourceCommentAnchor {
        revision: revision.clone(),
        path: path.clone(),
        start_line,
        end_line: last_line.checked_add(1)?,
    })
}

fn map_source_anchor_to_github_comment(
    repo: &gix::Repository,
    metadata: &PullRequestMetadata,
    merge_base: &CommitId,
    anchor: &SourceCommentAnchor,
    note: &str,
) -> Result<std::result::Result<GitHubInlineComment, PullRequestFeedbackSkipReason>> {
    if !pull_request_contains_revision(metadata, &anchor.revision) {
        return Ok(Err(PullRequestFeedbackSkipReason::MissingPullRequestCommit));
    }

    let translated = match translate_source_anchor_to_head(repo, metadata, anchor)? {
        Ok(translated) => translated,
        Err(reason) => return Ok(Err(reason)),
    };
    let first_line = translated.first_line;
    let last_line = translated.last_line;
    if !head_diff_contains_right_side_range(
        repo,
        metadata,
        merge_base,
        &translated.path,
        first_line,
        last_line,
    )? {
        return Ok(Err(PullRequestFeedbackSkipReason::NotPresentInPrHeadDiff));
    }

    Ok(Ok(GitHubInlineComment {
        path: translated.path,
        line: last_line,
        side: GitHubCommentSide::Right,
        start_line: (first_line != last_line).then_some(first_line),
        start_side: (first_line != last_line).then_some(GitHubCommentSide::Right),
        body: note.to_string(),
    }))
}

fn map_diff_anchor_to_github_comment(
    repo: &gix::Repository,
    metadata: &PullRequestMetadata,
    merge_base: &CommitId,
    anchor: &DiffCommentAnchor,
    note: &str,
) -> Result<std::result::Result<GitHubInlineComment, PullRequestFeedbackSkipReason>> {
    let right_lines = match diff_anchor_lines_for_side(anchor, GitHubCommentSide::Right) {
        Ok(lines) => lines,
        Err(reason) => return Ok(Err(reason)),
    };
    if let Some(mapped_lines) = right_lines {
        let source_anchor = SourceCommentAnchor {
            revision: anchor.revision.clone(),
            path: anchor.path.clone(),
            start_line: mapped_lines[0].saturating_sub(1),
            end_line: *mapped_lines.last().unwrap_or(&mapped_lines[0]),
        };
        return map_source_anchor_to_github_comment(
            repo,
            metadata,
            merge_base,
            &source_anchor,
            note,
        );
    }

    let left_lines = match diff_anchor_lines_for_side(anchor, GitHubCommentSide::Left) {
        Ok(lines) => lines,
        Err(reason) => return Ok(Err(reason)),
    };
    if let Some(mapped_lines) = left_lines {
        let translated = match translate_left_diff_anchor_to_base(
            repo,
            metadata,
            merge_base,
            anchor,
            &mapped_lines,
        )? {
            Ok(translated) => translated,
            Err(reason) => return Ok(Err(reason)),
        };
        let first_line = translated.first_line;
        let last_line = translated.last_line;
        if !head_diff_contains_left_side_range(
            repo,
            metadata,
            merge_base,
            &translated.path,
            first_line,
            last_line,
        )? {
            return Ok(Err(PullRequestFeedbackSkipReason::NotPresentInPrHeadDiff));
        }
        return Ok(Ok(GitHubInlineComment {
            path: translated.path,
            line: last_line,
            side: GitHubCommentSide::Left,
            start_line: (first_line != last_line).then_some(first_line),
            start_side: (first_line != last_line).then_some(GitHubCommentSide::Left),
            body: note.to_string(),
        }));
    }

    Ok(Err(PullRequestFeedbackSkipReason::MixedDiffRowsUnsupported))
}

fn diff_anchor_lines_for_side(
    anchor: &DiffCommentAnchor,
    side: GitHubCommentSide,
) -> Result<Option<Vec<u32>>, PullRequestFeedbackSkipReason> {
    let lines = anchor
        .rows
        .iter()
        .map(|row| match side {
            GitHubCommentSide::Left => row.old_line,
            GitHubCommentSide::Right => row.new_line,
        })
        .collect::<Option<Vec<_>>>();
    let Some(lines) = lines else {
        return Ok(None);
    };
    if lines.is_empty() {
        return Ok(None);
    }
    if !is_contiguous(&lines) {
        return Err(PullRequestFeedbackSkipReason::AmbiguousLineTranslation);
    }
    Ok(Some(lines))
}

fn translate_left_diff_anchor_to_base(
    repo: &gix::Repository,
    metadata: &PullRequestMetadata,
    merge_base: &CommitId,
    anchor: &DiffCommentAnchor,
    lines: &[u32],
) -> Result<std::result::Result<TranslatedSourceAnchor, PullRequestFeedbackSkipReason>> {
    let Some(anchor_commit_index) = metadata
        .commits
        .iter()
        .position(|commit| commit.sha == anchor.revision)
    else {
        return Ok(Err(PullRequestFeedbackSkipReason::MissingPullRequestCommit));
    };
    let parent_revision = if anchor_commit_index == 0 {
        merge_base
    } else {
        &metadata.commits[anchor_commit_index - 1].sha
    };
    if !path_exists_in_revision(repo, parent_revision, &anchor.path)? {
        return Ok(Err(
            PullRequestFeedbackSkipReason::RangeDeletedByLaterCommit,
        ));
    }

    let mut path = anchor.path.clone();
    let mut mapped_lines = lines.to_vec();
    for commit_index in (0..anchor_commit_index).rev() {
        let current = &metadata.commits[commit_index].sha;
        let previous = if commit_index == 0 {
            merge_base
        } else {
            &metadata.commits[commit_index - 1].sha
        };
        if !path_exists_in_revision(repo, previous, &path)? {
            let Some(source_path) = pure_rename_source(repo, previous, current, &path)? else {
                return Ok(Err(PullRequestFeedbackSkipReason::PathRemappingUnsupported));
            };
            path = source_path;
            continue;
        }
        let hunks =
            vcs::diff_hunks_for_file_in_range(repo, previous.as_str(), current.as_str(), &path)?;
        if hunks.is_empty() {
            continue;
        }
        let Some(previous_lines) = mapped_lines
            .into_iter()
            .map(|line| translate_new_line_to_old_line_strict(line, &hunks))
            .collect::<Option<Vec<_>>>()
        else {
            return Ok(Err(
                PullRequestFeedbackSkipReason::RangeDeletedByLaterCommit,
            ));
        };
        mapped_lines = previous_lines;
        if !is_contiguous(&mapped_lines) {
            return Ok(Err(PullRequestFeedbackSkipReason::AmbiguousLineTranslation));
        }
    }

    Ok(mapped_lines
        .first()
        .zip(mapped_lines.last())
        .map(|(first, last)| TranslatedSourceAnchor {
            path,
            first_line: *first,
            last_line: *last,
        })
        .ok_or(PullRequestFeedbackSkipReason::RangeDeletedByLaterCommit))
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct TranslatedSourceAnchor {
    path: crate::repo_path::RepoPath,
    first_line: u32,
    last_line: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct InclusiveSourceLineRange {
    first_line: u32,
    last_line: u32,
}

fn validate_source_anchor_zero_based_half_open_range(
    anchor: &SourceCommentAnchor,
    source_blob_line_count: usize,
) -> std::result::Result<InclusiveSourceLineRange, PullRequestFeedbackSkipReason> {
    if anchor.start_line >= anchor.end_line {
        return Err(PullRequestFeedbackSkipReason::InvalidSourceAnchorRange);
    }
    let Ok(end_line) = usize::try_from(anchor.end_line) else {
        return Err(PullRequestFeedbackSkipReason::InvalidSourceAnchorRange);
    };
    if end_line > source_blob_line_count {
        return Err(PullRequestFeedbackSkipReason::InvalidSourceAnchorRange);
    }
    let Some(first_line) = anchor.start_line.checked_add(1) else {
        return Err(PullRequestFeedbackSkipReason::InvalidSourceAnchorRange);
    };
    Ok(InclusiveSourceLineRange {
        first_line,
        last_line: anchor.end_line,
    })
}

fn translate_inclusive_source_line_range_to_next(
    range: InclusiveSourceLineRange,
    hunks: &[crate::vcs::DiffHunk],
) -> std::result::Result<InclusiveSourceLineRange, PullRequestFeedbackSkipReason> {
    let mut first_mapped: Option<u32> = None;
    let mut previous_mapped: Option<u32> = None;

    for old_line in range.first_line..=range.last_line {
        let Some(mapped_line) = translate_old_line_to_new_line_strict(old_line, hunks)? else {
            return Err(PullRequestFeedbackSkipReason::RangeDeletedByLaterCommit);
        };
        if let Some(previous_line) = previous_mapped {
            let Some(expected_line) = previous_line.checked_add(1) else {
                return Err(PullRequestFeedbackSkipReason::AmbiguousLineTranslation);
            };
            if mapped_line != expected_line {
                return Err(PullRequestFeedbackSkipReason::AmbiguousLineTranslation);
            }
        } else {
            first_mapped = Some(mapped_line);
        }
        previous_mapped = Some(mapped_line);
    }

    match (first_mapped, previous_mapped) {
        (Some(first_line), Some(last_line)) => Ok(InclusiveSourceLineRange {
            first_line,
            last_line,
        }),
        (None, None) => Err(PullRequestFeedbackSkipReason::AmbiguousLineTranslation),
        _ => Err(PullRequestFeedbackSkipReason::AmbiguousLineTranslation),
    }
}

fn translate_source_anchor_to_head(
    repo: &gix::Repository,
    metadata: &PullRequestMetadata,
    anchor: &SourceCommentAnchor,
) -> Result<std::result::Result<TranslatedSourceAnchor, PullRequestFeedbackSkipReason>> {
    let Some(start_index) = metadata
        .commits
        .iter()
        .position(|commit| commit.sha == anchor.revision)
    else {
        return Ok(Err(PullRequestFeedbackSkipReason::MissingPullRequestCommit));
    };
    let Some(source_blob_line_count) =
        source_blob_line_count_in_revision(repo, &anchor.revision, &anchor.path)?
    else {
        return Ok(Err(
            PullRequestFeedbackSkipReason::RangeDeletedByLaterCommit,
        ));
    };
    let mut mapped_range =
        match validate_source_anchor_zero_based_half_open_range(anchor, source_blob_line_count) {
            Ok(range) => range,
            Err(reason) => return Ok(Err(reason)),
        };
    let mut path = anchor.path.clone();

    for pair in metadata.commits[start_index..].windows(2) {
        let current = &pair[0].sha;
        let next = &pair[1].sha;
        if !path_exists_in_revision(repo, next, &path)? {
            let Some(renamed_path) = pure_rename_target(repo, current, next, &path)? else {
                return Ok(Err(PullRequestFeedbackSkipReason::PathRemappingUnsupported));
            };
            path = renamed_path;
            continue;
        }
        let hunks =
            vcs::diff_hunks_for_file_in_range(repo, current.as_str(), next.as_str(), &path)?;
        if hunks.is_empty() {
            continue;
        }
        mapped_range = match translate_inclusive_source_line_range_to_next(mapped_range, &hunks) {
            Ok(range) => range,
            Err(reason) => return Ok(Err(reason)),
        };
    }

    Ok(Ok(TranslatedSourceAnchor {
        path,
        first_line: mapped_range.first_line,
        last_line: mapped_range.last_line,
    }))
}

fn translate_old_line_to_new_line_strict(
    old_line: u32,
    hunks: &[crate::vcs::DiffHunk],
) -> std::result::Result<Option<u32>, PullRequestFeedbackSkipReason> {
    let mut old_cursor = 1u32;
    let mut new_cursor = 1u32;

    for hunk in hunks {
        while old_cursor < hunk.old_start {
            if old_line == old_cursor {
                return Ok(Some(new_cursor));
            }
            old_cursor = old_cursor
                .checked_add(1)
                .ok_or(PullRequestFeedbackSkipReason::AmbiguousLineTranslation)?;
            new_cursor = new_cursor
                .checked_add(1)
                .ok_or(PullRequestFeedbackSkipReason::AmbiguousLineTranslation)?;
        }

        for line in &hunk.lines {
            match line.kind {
                crate::vcs::DiffLineKind::Context => {
                    if old_line == old_cursor {
                        return Ok(Some(new_cursor));
                    }
                    old_cursor = old_cursor
                        .checked_add(1)
                        .ok_or(PullRequestFeedbackSkipReason::AmbiguousLineTranslation)?;
                    new_cursor = new_cursor
                        .checked_add(1)
                        .ok_or(PullRequestFeedbackSkipReason::AmbiguousLineTranslation)?;
                }
                crate::vcs::DiffLineKind::Removed => {
                    if old_line == old_cursor {
                        return Ok(None);
                    }
                    old_cursor = old_cursor
                        .checked_add(1)
                        .ok_or(PullRequestFeedbackSkipReason::AmbiguousLineTranslation)?;
                }
                crate::vcs::DiffLineKind::Added => {
                    new_cursor = new_cursor
                        .checked_add(1)
                        .ok_or(PullRequestFeedbackSkipReason::AmbiguousLineTranslation)?;
                }
            }
        }
    }

    let delta = i64::from(new_cursor) - i64::from(old_cursor);
    let mapped = i64::from(old_line) + delta;
    if mapped < 1 {
        return Err(PullRequestFeedbackSkipReason::AmbiguousLineTranslation);
    }
    u32::try_from(mapped)
        .map(Some)
        .map_err(|_error| PullRequestFeedbackSkipReason::AmbiguousLineTranslation)
}

fn translate_new_line_to_old_line_strict(
    new_line: u32,
    hunks: &[crate::vcs::DiffHunk],
) -> Option<u32> {
    let mut old_cursor = 1u32;
    let mut new_cursor = 1u32;

    for hunk in hunks {
        while new_cursor < hunk.new_start {
            if new_line == new_cursor {
                return Some(old_cursor);
            }
            old_cursor = old_cursor.saturating_add(1);
            new_cursor = new_cursor.saturating_add(1);
        }

        for line in &hunk.lines {
            match line.kind {
                crate::vcs::DiffLineKind::Context => {
                    if new_line == new_cursor {
                        return Some(old_cursor);
                    }
                    old_cursor = old_cursor.saturating_add(1);
                    new_cursor = new_cursor.saturating_add(1);
                }
                crate::vcs::DiffLineKind::Removed => {
                    old_cursor = old_cursor.saturating_add(1);
                }
                crate::vcs::DiffLineKind::Added => {
                    if new_line == new_cursor {
                        return None;
                    }
                    new_cursor = new_cursor.saturating_add(1);
                }
            }
        }
    }

    let delta = i64::from(old_cursor) - i64::from(new_cursor);
    let mapped = i64::from(new_line) + delta;
    u32::try_from(mapped.max(1).min(i64::from(u32::MAX))).ok()
}

fn head_diff_contains_right_side_range(
    repo: &gix::Repository,
    metadata: &PullRequestMetadata,
    merge_base: &CommitId,
    path: &crate::repo_path::RepoPath,
    first_line: u32,
    last_line: u32,
) -> Result<bool> {
    let hunks = vcs::diff_hunks_for_file_in_range(
        repo,
        merge_base.as_str(),
        metadata.head_sha.as_str(),
        path,
    )?;
    if hunks.is_empty() {
        return Ok(false);
    }
    Ok(diff_contains_visible_range_for_side(
        &hunks,
        GitHubCommentSide::Right,
        first_line,
        last_line,
    ))
}

fn head_diff_contains_left_side_range(
    repo: &gix::Repository,
    metadata: &PullRequestMetadata,
    merge_base: &CommitId,
    path: &crate::repo_path::RepoPath,
    first_line: u32,
    last_line: u32,
) -> Result<bool> {
    let hunks = vcs::diff_hunks_for_file_in_range(
        repo,
        merge_base.as_str(),
        metadata.head_sha.as_str(),
        path,
    )?;
    if hunks.is_empty() {
        return Ok(false);
    }
    Ok(diff_contains_visible_range_for_side(
        &hunks,
        GitHubCommentSide::Left,
        first_line,
        last_line,
    ))
}

fn diff_contains_visible_range_for_side(
    hunks: &[crate::vcs::DiffHunk],
    side: GitHubCommentSide,
    first_line: u32,
    last_line: u32,
) -> bool {
    if first_line > last_line {
        return false;
    }

    let mut next_required = first_line;
    for hunk in hunks {
        let mut old_line = hunk.old_start;
        let mut new_line = hunk.new_start;
        for line in &hunk.lines {
            let visible_line = match line.kind {
                crate::vcs::DiffLineKind::Context => Some(match side {
                    GitHubCommentSide::Left => old_line,
                    GitHubCommentSide::Right => new_line,
                }),
                crate::vcs::DiffLineKind::Added => {
                    (side == GitHubCommentSide::Right).then_some(new_line)
                }
                crate::vcs::DiffLineKind::Removed => {
                    (side == GitHubCommentSide::Left).then_some(old_line)
                }
            };

            if let Some(visible_line) = visible_line {
                if visible_line > next_required {
                    return false;
                }
                if visible_line == next_required {
                    if next_required == last_line {
                        return true;
                    }
                    next_required = next_required.saturating_add(1);
                }
            }

            match line.kind {
                crate::vcs::DiffLineKind::Context => {
                    old_line = old_line.saturating_add(1);
                    new_line = new_line.saturating_add(1);
                }
                crate::vcs::DiffLineKind::Added => {
                    new_line = new_line.saturating_add(1);
                }
                crate::vcs::DiffLineKind::Removed => {
                    old_line = old_line.saturating_add(1);
                }
            }
        }
    }

    false
}

fn pure_rename_target(
    repo: &gix::Repository,
    start: &CommitId,
    end: &CommitId,
    path: &crate::repo_path::RepoPath,
) -> Result<Option<crate::repo_path::RepoPath>> {
    pure_rename_path(repo, start, end, path, PureRenameDirection::Target)
}

fn pure_rename_source(
    repo: &gix::Repository,
    start: &CommitId,
    end: &CommitId,
    path: &crate::repo_path::RepoPath,
) -> Result<Option<crate::repo_path::RepoPath>> {
    pure_rename_path(repo, start, end, path, PureRenameDirection::Source)
}

#[derive(Clone, Copy)]
enum PureRenameDirection {
    Source,
    Target,
}

impl PureRenameDirection {
    fn remapped_path<'a>(
        self,
        old_path: &'a str,
        new_path: &'a str,
        query_path: &crate::repo_path::RepoPath,
    ) -> Option<&'a str> {
        match self {
            Self::Source if new_path == query_path.as_str() => Some(old_path),
            Self::Target if old_path == query_path.as_str() => Some(new_path),
            Self::Source | Self::Target => None,
        }
    }
}

fn pure_rename_path(
    repo: &gix::Repository,
    start: &CommitId,
    end: &CommitId,
    path: &crate::repo_path::RepoPath,
    direction: PureRenameDirection,
) -> Result<Option<crate::repo_path::RepoPath>> {
    let workdir = repo
        .workdir()
        .ok_or_else(|| anyhow!("rename remapping requires a non-bare git repository"))?;
    // `-z` emits verbatim paths; otherwise git quotes non-ASCII or special
    // characters (core.quotePath) and the paths never match.
    let output = Command::new("git")
        .args([
            "diff",
            "-z",
            "--name-status",
            "--find-renames=100%",
            "--diff-filter=R",
            start.as_str(),
            end.as_str(),
            "--",
        ])
        .current_dir(workdir)
        .output()?;
    if !output.status.success() {
        return Err(anyhow!(
            "git diff --name-status failed while remapping rename history: {}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        ));
    }

    let stdout = String::from_utf8(output.stdout)?;
    let mut fields = stdout.split_terminator('\0');
    let mut matches = Vec::new();
    // Each rename entry is `R<score>\0<old>\0<new>\0`.
    while let Some(status) = fields.next() {
        let (Some(old_path), Some(new_path)) = (fields.next(), fields.next()) else {
            return Err(anyhow!(
                "git diff --name-status -z returned a truncated rename entry"
            ));
        };
        if status == "R100"
            && let Some(remapped_path) = direction.remapped_path(old_path, new_path, path)
        {
            matches.push(crate::repo_path::RepoPath::new(remapped_path)?);
        }
    }

    match matches.as_slice() {
        [] => Ok(None),
        [source] => Ok(Some(source.clone())),
        _ => Ok(None),
    }
}

fn path_exists_in_revision(
    repo: &gix::Repository,
    revision: &CommitId,
    path: &crate::repo_path::RepoPath,
) -> Result<bool> {
    let object = repo.rev_parse_single(revision.as_str())?;
    let commit = object.object()?.peel_to_commit()?;
    let tree = commit.tree()?;
    Ok(tree
        .lookup_entry_by_path(Path::new(path.as_str()))?
        .is_some())
}

fn source_blob_in_revision(
    repo: &gix::Repository,
    revision: &CommitId,
    path: &crate::repo_path::RepoPath,
) -> Result<Option<String>> {
    let object = repo.rev_parse_single(revision.as_str())?;
    let commit = object.object()?.peel_to_commit()?;
    let tree = commit.tree()?;
    let Some(entry) = tree.lookup_entry_by_path(Path::new(path.as_str()))? else {
        return Ok(None);
    };
    if entry.mode().kind() == EntryKind::Tree {
        return Ok(None);
    }
    let blob = entry.object()?.try_into_blob()?;
    Ok(Some(
        std::str::from_utf8(&blob.data)
            .with_context(|| format!("{} contains invalid UTF-8", path.as_str()))?
            .to_string(),
    ))
}

fn source_blob_line_count_in_revision(
    repo: &gix::Repository,
    revision: &CommitId,
    path: &crate::repo_path::RepoPath,
) -> Result<Option<usize>> {
    let object = repo.rev_parse_single(revision.as_str())?;
    let commit = object.object()?.peel_to_commit()?;
    let tree = commit.tree()?;
    let Some(entry) = tree.lookup_entry_by_path(Path::new(path.as_str()))? else {
        return Ok(None);
    };
    if entry.mode().kind() == EntryKind::Tree {
        return Ok(None);
    }
    let blob = entry.object()?.try_into_blob()?;
    Ok(Some(source_blob_logical_line_count(&blob.data)?))
}

fn source_blob_logical_line_count(source: &[u8]) -> Result<usize> {
    let newline_count =
        source
            .iter()
            .filter(|&&byte| byte == b'\n')
            .try_fold(0usize, |count, _| {
                count
                    .checked_add(1)
                    .ok_or_else(|| anyhow!("source blob line count exceeds usize"))
            })?;
    if source.last() == Some(&b'\n') || source.is_empty() {
        return Ok(newline_count);
    }
    newline_count
        .checked_add(1)
        .ok_or_else(|| anyhow!("source blob line count exceeds usize"))
}

fn pull_request_contains_revision(metadata: &PullRequestMetadata, revision: &CommitId) -> bool {
    metadata
        .commits
        .iter()
        .any(|commit| &commit.sha == revision)
}

fn effective_pull_request_record_revision(record: &Record) -> Option<&CommitId> {
    match (
        &record.declaration_deletion,
        &record.block_deletion,
        &record.repo_ref,
    ) {
        (Some(deletion), _, _) => Some(&deletion.head_revision),
        (None, Some(deletion), _) => Some(&deletion.head_revision),
        (None, None, RepoRef::Vcs { revision, .. }) => Some(revision),
        (None, None, RepoRef::Unknown) => None,
    }
}

fn record_revision(record: &Record) -> Option<&CommitId> {
    match &record.repo_ref {
        RepoRef::Vcs { revision, .. } => Some(revision),
        RepoRef::Unknown => None,
    }
}

fn build_pull_request_review_body(
    metadata: &PullRequestMetadata,
    staged_comments: usize,
    skipped_comments: usize,
    general_declaration_feedback: &[GeneralDeclarationFeedback],
) -> String {
    let mut body = format!(
        "{TRUEFLOW_PENDING_REVIEW_MARKER}\nGenerated by trueflow for PR #{} at head {}.\nInline comments staged: {}.\nGeneral declaration comments staged: {}.\nSkipped locally: {}.",
        metadata.pr.number,
        metadata.head_sha,
        staged_comments,
        general_declaration_feedback.len(),
        skipped_comments,
    );
    if let Some(general_body) =
        build_general_declaration_feedback_body(general_declaration_feedback)
    {
        body.push_str("\n\n");
        body.push_str(&general_body);
    }
    body
}

fn build_general_declaration_feedback_body(
    feedback: &[GeneralDeclarationFeedback],
) -> Option<String> {
    if feedback.is_empty() {
        return None;
    }
    let mut body = "## General declaration feedback".to_string();
    for feedback in feedback {
        body.push_str(&format!(
            "\n\n### `{}`\nPath: `{}`  \nRecord: `{}`\n\n{}",
            feedback.semantic_key, feedback.path, feedback.record_id, feedback.note,
        ));
    }
    Some(body)
}

fn print_pull_request_feedback_outcome(
    pr: &ResolvedPullRequestRef,
    outcome: &PullRequestFeedbackOutcome,
    dry_run: bool,
) {
    for line in pull_request_feedback_outcome_lines(pr, outcome, dry_run) {
        println!("{line}");
    }
}

fn pull_request_feedback_outcome_lines(
    pr: &ResolvedPullRequestRef,
    outcome: &PullRequestFeedbackOutcome,
    dry_run: bool,
) -> Vec<String> {
    if let Some(submission) = &outcome.submission {
        return pull_request_feedback_submission_outcome_lines(pr, submission, dry_run);
    }

    let action = if dry_run {
        "Planned"
    } else if outcome.review_url.is_some() {
        "Staged"
    } else {
        "No-op"
    };
    let mut lines = vec![format!(
        "{action} {} inline comment(s) for PR {} (skipped {}).",
        outcome.plan.draft.comments.len(),
        pr.number,
        outcome.plan.skipped.len()
    )];

    match (&outcome.delivery, dry_run, outcome.review_url.as_ref()) {
        (Some(PullRequestFeedbackDelivery::CreatePendingReview), true, _) => {
            lines.push("Would create a new trueflow pending review.".to_string());
        }
        (Some(PullRequestFeedbackDelivery::CreatePendingReview), false, Some(url)) => {
            lines.push(format!("Created pending review: {url}"));
        }
        (Some(PullRequestFeedbackDelivery::AppendToPendingReview { review }), true, _) => {
            lines.push(format!(
                "Would append to trueflow pending review {}: {}",
                review.id, review.html_url
            ));
        }
        (Some(PullRequestFeedbackDelivery::AppendToPendingReview { review }), false, Some(url)) => {
            lines.push(format!(
                "Appended to trueflow pending review {}: {url}",
                review.id
            ));
        }
        _ => {}
    }

    for skipped in &outcome.plan.skipped {
        lines.push(format!(
            "Skipped record {}: {}",
            skipped.record_id, skipped.reason
        ));
    }
    lines
}

fn pull_request_feedback_submission_outcome_lines(
    pr: &ResolvedPullRequestRef,
    submission: &PullRequestFeedbackSubmission,
    dry_run: bool,
) -> Vec<String> {
    match (submission, dry_run) {
        (PullRequestFeedbackSubmission::NoPendingReview, _) => vec![format!(
            "No trueflow-owned pending review found for PR {}.",
            pr.number
        )],
        (PullRequestFeedbackSubmission::Target { review }, true) => vec![format!(
            "Would submit trueflow pending review {} as COMMENT: {}",
            review.id, review.html_url
        )],
        (PullRequestFeedbackSubmission::Submitted { review }, false) => vec![format!(
            "Submitted trueflow pending review {} as COMMENT: {}",
            review.id, review.html_url
        )],
        (PullRequestFeedbackSubmission::Target { review }, false) => vec![format!(
            "Selected trueflow pending review {} for submission: {}",
            review.id, review.html_url
        )],
        (PullRequestFeedbackSubmission::Submitted { review }, true) => vec![format!(
            "Would have submitted trueflow pending review {} as COMMENT: {}",
            review.id, review.html_url
        )],
    }
}

fn open_url_in_browser(url: &str) -> Result<()> {
    #[cfg(target_os = "macos")]
    let mut command = Command::new("open");
    #[cfg(all(unix, not(target_os = "macos")))]
    let mut command = Command::new("xdg-open");
    #[cfg(target_os = "windows")]
    let mut command = {
        let mut command = Command::new("cmd");
        command.arg("/C").arg("start");
        command
    };

    let status = command.arg(url).status()?;
    if !status.success() {
        return Err(anyhow!("browser opener exited with status {status}"));
    }
    Ok(())
}

fn is_contiguous(lines: &[u32]) -> bool {
    lines
        .windows(2)
        .all(|pair| pair[1] == pair[0].saturating_add(1))
}

fn render_feedback(format: FeedbackFormat, entries: &[FeedbackEntry]) -> Result<()> {
    match format {
        FeedbackFormat::Json => print_feedback_json(entries)?,
        FeedbackFormat::Xml => print!("{}", feedback_entries_to_xml(entries)?),
    }
    Ok(())
}

fn print_feedback_json(entries: &[FeedbackEntry]) -> Result<()> {
    let stdout = std::io::stdout();
    let mut stdout = stdout.lock();
    serde_json::to_writer_pretty(&mut stdout, &feedback_entries_to_json_values(entries))?;
    writeln!(stdout)?;
    Ok(())
}

pub fn feedback_entries_to_json_values(entries: &[FeedbackEntry]) -> Vec<serde_json::Value> {
    entries.iter().map(feedback_entry_to_json_value).collect()
}

fn feedback_entry_to_json_value(entry: &FeedbackEntry) -> serde_json::Value {
    let mut object = serde_json::Map::new();
    object.insert("file".to_string(), serde_json::json!(entry.file_path));
    object.insert("reviews".to_string(), serde_json::json!(entry.reviews));
    object.insert(
        "latest_verdict".to_string(),
        serde_json::json!(entry.latest_verdict),
    );
    match &entry.kind {
        FeedbackEntryKind::Block => {
            object.insert("target".to_string(), serde_json::json!({ "kind": "block" }));
            if let Some(block) = &entry.block {
                object.insert("block".to_string(), serde_json::json!(block));
            }
        }
        FeedbackEntryKind::Declaration => {
            if let Some(declaration) = &entry.declaration {
                object.insert(
                    "target".to_string(),
                    serde_json::json!({
                        "kind": "declaration",
                        "semantic_key": declaration.semantic_key,
                    }),
                );
                object.insert("declaration".to_string(), serde_json::json!(declaration));
            }
        }
        FeedbackEntryKind::DeclarationResolutionFailed { reason } => {
            object.insert(
                "target".to_string(),
                serde_json::json!({ "kind": "declaration" }),
            );
            object.insert("resolution_error".to_string(), serde_json::json!(reason));
        }
    }
    serde_json::Value::Object(object)
}

pub fn feedback_entries_to_xml(entries: &[FeedbackEntry]) -> Result<String> {
    let mut xml = String::from("<trueflow_feedback>\n");
    let mut current_file_path: Option<&str> = None;
    for entry in entries {
        if current_file_path != Some(entry.file_path.as_str()) {
            if current_file_path.is_some() {
                xml.push_str("  </file>\n");
            }
            xml.push_str(&format!(
                "  <file path=\"{}\">\n",
                escape_xml(&entry.file_path)
            ));
            current_file_path = Some(entry.file_path.as_str());
        }
        match &entry.kind {
            FeedbackEntryKind::Block => {
                let Some(block) = entry.block.as_ref() else {
                    return Err(anyhow!("block feedback entry is missing its block surface"));
                };
                xml.push_str(&block_xml(block, &entry.reviews));
            }
            FeedbackEntryKind::Declaration => {
                let Some(declaration) = entry.declaration.as_ref() else {
                    return Err(anyhow!(
                        "declaration feedback entry is missing its declaration surface"
                    ));
                };
                xml.push_str(&declaration_xml(declaration, &entry.reviews));
            }
            FeedbackEntryKind::DeclarationResolutionFailed { reason } => {
                xml.push_str(&declaration_resolution_failure_xml(reason, &entry.reviews));
            }
        }
    }
    if current_file_path.is_some() {
        xml.push_str("  </file>\n");
    }
    xml.push_str("</trueflow_feedback>\n");
    Ok(xml)
}

fn block_xml(block: &FeedbackBlockView, reviews: &[crate::store::Record]) -> String {
    let mut xml = format!("{}\n", block_xml_open_tag(block));
    xml.push_str("      <context><![CDATA[\n");
    xml.push_str(&escape_cdata(&block.content));
    xml.push_str("\n]]></context>\n");
    xml.push_str(&reviews_xml(reviews));
    xml.push_str("    </block>\n");
    xml
}

fn declaration_xml(
    declaration: &crate::feedback_export::ResolvedDeclarationFeedback,
    reviews: &[crate::store::Record],
) -> String {
    let mut xml = format!(
        "    <declaration target_kind=\"declaration\" semantic_key=\"{}\" path=\"{}\" projection_hash=\"{}\">\n      <ranges>\n",
        escape_xml(declaration.semantic_key.as_str()),
        escape_xml(declaration.path.as_str()),
        escape_xml(declaration.projection_hash.as_str()),
    );
    for range in &declaration.ranges {
        xml.push_str(&format!(
            "        <range start_byte=\"{}\" end_byte=\"{}\"><![CDATA[{}]]></range>\n",
            range.start_byte,
            range.end_byte,
            escape_cdata(&range.exact_text),
        ));
    }
    xml.push_str("      </ranges>\n      <projection><![CDATA[");
    xml.push_str(&escape_cdata(&declaration.projection_text));
    xml.push_str("]]></projection>\n");
    if let Some(context) = &declaration.context {
        xml.push_str("      <context><![CDATA[");
        xml.push_str(&escape_cdata(context));
        xml.push_str("]]></context>\n");
    }
    xml.push_str(&reviews_xml(reviews));
    xml.push_str("    </declaration>\n");
    xml
}

fn declaration_resolution_failure_xml(reason: &str, reviews: &[crate::store::Record]) -> String {
    let mut xml = format!(
        "    <declaration target_kind=\"declaration\" resolution_error=\"{}\">\n",
        escape_xml(reason)
    );
    xml.push_str(&reviews_xml(reviews));
    xml.push_str("    </declaration>\n");
    xml
}

fn reviews_xml(reviews: &[crate::store::Record]) -> String {
    let mut xml = String::from("      <reviews>\n");
    for review in reviews {
        let author = match &review.identity {
            crate::store::Identity::Email { email, .. } => email,
        };
        xml.push_str(&format!(
            "        <review verdict=\"{}\" author=\"{}\">\n",
            escape_xml(review.verdict.as_str()),
            escape_xml(author),
        ));
        if let Some(note) = &review.note {
            xml.push_str(&format!(
                "          <comment>{}</comment>\n",
                escape_xml(note),
            ));
        }
        xml.push_str("        </review>\n");
    }
    xml.push_str("      </reviews>\n");
    xml
}

fn escape_cdata(s: &str) -> Cow<'_, str> {
    let s = replace_xml_forbidden_chars(s);
    if s.contains("]]>") {
        Cow::Owned(s.replace("]]>", "]]]]><![CDATA[>"))
    } else {
        s
    }
}

/// XML 1.0 `Char`. Other code points (C0 controls except tab/LF/CR, U+FFFE,
/// U+FFFF) are illegal anywhere, including CDATA and character references.
fn is_xml_char(ch: char) -> bool {
    matches!(
        ch,
        '\t' | '\n' | '\r' | '\u{20}'..='\u{D7FF}' | '\u{E000}'..='\u{FFFD}' | '\u{10000}'..
    )
}

/// Replaces characters XML 1.0 cannot represent with U+FFFD so scanned text
/// (form feeds, ANSI escapes) never makes the whole export unparsable.
fn replace_xml_forbidden_chars(s: &str) -> Cow<'_, str> {
    if s.chars().all(is_xml_char) {
        Cow::Borrowed(s)
    } else {
        Cow::Owned(
            s.chars()
                .map(|ch| if is_xml_char(ch) { ch } else { '\u{FFFD}' })
                .collect(),
        )
    }
}

fn block_xml_open_tag(block: &FeedbackBlockView) -> String {
    let common = format!(
        "    <block start_line=\"{}\" end_line=\"{}\" kind=\"{}\" hash=\"{}\"",
        block.start_line,
        block.end_line,
        escape_xml(block.kind.as_str()),
        block.hash
    );
    match block.byte_span {
        Some(byte_span) => format!(
            "{common} start_byte=\"{}\" end_byte=\"{}\">",
            byte_span.start_byte, byte_span.end_byte
        ),
        None => format!("{common}>"),
    }
}

fn escape_xml(s: &str) -> Cow<'_, str> {
    let Some(first_escape) =
        s.find(|ch| matches!(ch, '&' | '<' | '>' | '"' | '\'') || !is_xml_char(ch))
    else {
        return Cow::Borrowed(s);
    };

    let mut escaped = String::with_capacity(s.len() + 8);
    escaped.push_str(&s[..first_escape]);
    for ch in s[first_escape..].chars() {
        match ch {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            '"' => escaped.push_str("&quot;"),
            '\'' => escaped.push_str("&apos;"),
            ch if !is_xml_char(ch) => escaped.push('\u{FFFD}'),
            _ => escaped.push(ch),
        }
    }

    Cow::Owned(escaped)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::github::{GitRemote, PostedPullRequestReview, PullRequestReviewState};
    use crate::hashing::TreeHash;
    use crate::store::{BlockState, Identity, ReviewCheck, ReviewTargetRef, VcsSystem};
    use crate::test_git::{run_git, run_git_stdout, temp_git_repo};
    use std::cell::RefCell;
    use std::fs;

    #[test]
    fn feedback_format_exposes_xml_and_json_variants() {
        assert_eq!(
            FeedbackFormat::value_variants(),
            &[FeedbackFormat::Xml, FeedbackFormat::Json]
        );
    }

    #[test]
    fn escape_xml_escapes_only_when_needed() {
        assert_eq!(escape_xml("plain text").as_ref(), "plain text");
        assert_eq!(
            escape_xml("a&b<c>d\"e'f").as_ref(),
            "a&amp;b&lt;c&gt;d&quot;e&apos;f"
        );
    }

    #[test]
    fn validate_feedback_command_args_rejects_pull_request_target_in_target_flag() {
        let err = validate_feedback_command_args(
            &[ReviewTarget::PullRequest(PullRequestRef::Number {
                number: 11,
            })],
            None,
        )
        .unwrap_err();
        assert!(err.to_string().contains("use `feedback --pr ...` instead"));
    }

    #[test]
    fn feedback_changed_selection_keeps_main_target_changed_paths() -> Result<()> {
        let changed = crate::repo_path::RepoPath::new("src/changed.rs")?;
        let unchanged = crate::repo_path::RepoPath::new("src/unchanged.rs")?;
        let resolved_targets = ResolvedTargets::new(
            crate::targets::ReviewContentSource::Revision(CommitId::new("bbbbbbb")?),
            crate::targets::ReviewDiffSelection::Targets(vec![
                crate::targets::ReviewDiffTarget::MainDiff(crate::targets::CommitRange {
                    start: CommitId::new("aaaaaaa")?,
                    end: CommitId::new("bbbbbbb")?,
                }),
            ]),
            HashSet::new(),
            Vec::new(),
            HashSet::from([crate::vcs::ChangedPath::identity(changed.clone())]),
        );

        let selection = feedback_changed_selection(&[ReviewTarget::MainDiff], &resolved_targets)
            .ok_or_else(|| anyhow!("expected main target to keep changed selection"))?;

        assert!(selection.includes(&changed));
        assert!(!selection.includes(&unchanged));
        Ok(())
    }

    #[test]
    fn feedback_changed_selection_keeps_revision_ranges_record_centric() -> Result<()> {
        let changed = crate::repo_path::RepoPath::new("src/changed.rs")?;
        let resolved_targets = ResolvedTargets::new(
            crate::targets::ReviewContentSource::Revision(CommitId::new("bbbbbbb")?),
            crate::targets::ReviewDiffSelection::Targets(vec![
                crate::targets::ReviewDiffTarget::RevisionRange(crate::targets::CommitRange {
                    start: CommitId::new("aaaaaaa")?,
                    end: CommitId::new("bbbbbbb")?,
                }),
            ]),
            HashSet::new(),
            Vec::new(),
            HashSet::from([crate::vcs::ChangedPath::identity(changed)]),
        );

        assert!(
            feedback_changed_selection(
                &[ReviewTarget::RevisionRange(
                    crate::commands::review::RevisionRangeExpr::new("aaaaaaa", "bbbbbbb")?
                )],
                &resolved_targets,
            )
            .is_none()
        );
        Ok(())
    }

    #[test]
    fn resolve_local_feedback_targets_skips_revision_range_changed_paths() -> Result<()> {
        let start = CommitId::new("aaaaaaa")?;
        let end = CommitId::new("bbbbbbb")?;
        let resolved_revision_exprs = RefCell::new(Vec::new());
        let target =
            ReviewTarget::RevisionRange(crate::targets::RevisionRangeExpr::new("start", "end")?);
        let targets = [target];

        let resolved_targets = resolve_local_feedback_targets_with(
            &targets,
            |revision| {
                resolved_revision_exprs
                    .borrow_mut()
                    .push(revision.as_str().to_string());
                match revision.as_str() {
                    "start" => Ok(start.clone()),
                    "end" => Ok(end.clone()),
                    other => Err(anyhow!("unexpected revision expression {other}")),
                }
            },
            |_left, _right| Err(anyhow!("a two-dot range has no merge base lookup")),
            || -> Result<HashSet<crate::repo_path::RepoPath>> {
                Err(anyhow!("dirty files should not be resolved"))
            },
            || Err(anyhow!("main diff files should not be resolved")),
        )?;

        assert_eq!(resolved_revision_exprs.into_inner(), vec!["start", "end"]);
        assert_eq!(
            resolved_targets.content_source,
            crate::targets::ReviewContentSource::Revision(end.clone())
        );
        assert_eq!(
            resolved_targets.diff_selection,
            crate::targets::ReviewDiffSelection::Targets(vec![
                crate::targets::ReviewDiffTarget::RevisionRange(crate::targets::CommitRange {
                    start,
                    end,
                })
            ])
        );
        assert!(feedback_changed_selection(&targets, &resolved_targets).is_none());
        Ok(())
    }

    #[test]
    fn feedback_cursor_pr_snapshot_acquires_guard_before_database_load() -> Result<()> {
        use fs2::FileExt as _;

        let (repo_root, metadata) =
            single_commit_pull_request_fixture("feedback_pr_cursor_snapshot_guard")?;
        let store = FileStore::for_root(&repo_root)?;
        let cursor_path = crate::feedback_export::feedback_cursor_path(&store);
        let since = FeedbackSinceExpr::new("last")?;
        let writer_lock = || {
            fs::OpenOptions::new()
                .create(true)
                .truncate(false)
                .read(true)
                .write(true)
                .open(crate::feedback_export::feedback_cursor_lock_path(
                    cursor_path.as_path(),
                ))
        };

        let snapshot = load_pull_request_feedback_snapshot_with(&store, since.resolve()?, || {
            let writer = writer_lock()?;
            assert!(
                writer.try_lock_exclusive().is_err(),
                "the shared cursor guard must be acquired before loading the database"
            );
            store.load_database()
        })?;

        let config = load_config()?;
        let _records = filter_pull_request_feedback_records(
            &config,
            &repo_root,
            &metadata,
            snapshot.database.records(),
            &snapshot.since_filter,
            FeedbackRecordFilterParams::unfiltered(),
        )?;
        let writer = writer_lock()?;
        assert!(
            writer.try_lock_exclusive().is_err(),
            "the shared cursor guard must remain held through filtering"
        );

        drop(snapshot);
        writer.try_lock_exclusive()?;
        writer.unlock()?;
        Ok(())
    }

    #[test]
    fn source_backed_feedback_serializes_byte_span() {
        let content = "fn source_backed() {}\n";
        let block = crate::block::Block::new(
            content.to_string(),
            BlockKind::Function,
            crate::block::LineSpan::new(3, 4),
            crate::block::ByteSpan::new(23, 23 + content.len()),
        );
        let entry = FeedbackEntry {
            kind: FeedbackEntryKind::Block,
            file_path: "src/lib.rs".to_string(),
            block: Some(FeedbackBlockView::from_canonical_block(&block)),
            declaration: None,
            reviews: Vec::new(),
            latest_verdict: "comment".to_string(),
        };

        let value = feedback_entry_to_json_value(&entry);
        assert_eq!(value["block"]["start_byte"].as_u64(), Some(23));
        assert_eq!(
            value["block"]["end_byte"].as_u64(),
            u64::try_from(23 + content.len()).ok()
        );
        assert!(block_xml_open_tag(entry.block.as_ref().unwrap()).contains("start_byte=\"23\""));
    }

    #[test]
    fn resolved_scoped_feedback_does_not_copy_canonical_byte_span() {
        let block = FeedbackBlockView {
            hash: TreeHash::from_content("canonical"),
            content: "rewritten scoped context\n".to_string(),
            kind: BlockKind::Function,
            tags: Vec::new(),
            complexity: None,
            start_line: 10,
            end_line: 12,
            byte_span: None,
        };
        let entry = FeedbackEntry {
            kind: FeedbackEntryKind::Block,
            file_path: "src/lib.rs".to_string(),
            block: Some(block),
            declaration: None,
            reviews: Vec::new(),
            latest_verdict: "comment".to_string(),
        };

        let value = feedback_entry_to_json_value(&entry);
        assert!(value["block"].get("start_byte").is_none());
        assert!(value["block"].get("end_byte").is_none());
        assert!(!block_xml_open_tag(entry.block.as_ref().unwrap()).contains("start_byte="));
    }

    #[test]
    fn detached_feedback_does_not_fabricate_byte_span() {
        let entry = FeedbackEntry {
            kind: FeedbackEntryKind::Block,
            file_path: "<unknown>".to_string(),
            block: Some(FeedbackBlockView {
                hash: TreeHash::from_content("historical"),
                content: "[unresolved historical context]".to_string(),
                kind: BlockKind::Code,
                tags: Vec::new(),
                complexity: None,
                start_line: 0,
                end_line: 1,
                byte_span: None,
            }),
            declaration: None,
            reviews: Vec::new(),
            latest_verdict: "unreviewed".to_string(),
        };

        let value = feedback_entry_to_json_value(&entry);
        assert!(value["block"].get("start_byte").is_none());
        assert!(value["block"].get("end_byte").is_none());
        assert!(!block_xml_open_tag(entry.block.as_ref().unwrap()).contains("end_byte="));
    }

    #[test]
    fn build_pull_request_feedback_plan_maps_head_source_anchor_to_inline_comment() -> Result<()> {
        let (repo_root, metadata) = single_commit_pull_request_fixture("feedback_plan_source")?;
        let repo = gix::discover(&repo_root)?;
        let record = review_record(
            "source-note",
            &metadata.head_sha,
            Some(CommentAnchor::Source(SourceCommentAnchor {
                revision: metadata.head_sha.clone(),
                path: crate::repo_path::RepoPath::new("src/lib.rs")?,
                start_line: 0,
                end_line: 1,
            })),
            Some("nit: rename value"),
        );

        let plan = build_pull_request_feedback_plan(&repo, &metadata, &[record], &HashSet::new())?;

        assert_eq!(plan.staged_record_ids, vec!["source-note".to_string()]);
        assert_eq!(plan.draft.comments.len(), 1);
        let comment = &plan.draft.comments[0];
        assert_eq!(comment.path, crate::repo_path::RepoPath::new("src/lib.rs")?);
        assert_eq!(comment.line, 1);
        assert_eq!(comment.side, GitHubCommentSide::Right);
        assert_eq!(comment.start_line, None);
        assert_eq!(comment.body, "nit: rename value");
        Ok(())
    }

    #[test]
    fn build_pull_request_feedback_plan_skips_source_anchor_outside_anchored_blob() -> Result<()> {
        let (repo_root, metadata) = pull_request_fixture_with_file_contents(
            "feedback_plan_source_anchor_outside_blob",
            "before\n",
            "after\n",
        )?;
        let repo = gix::discover(&repo_root)?;
        let record = review_record(
            "outside-source-anchor",
            &metadata.head_sha,
            Some(source_anchor(&metadata, 0, 2)?),
            Some("invalid source range"),
        );

        let plan = build_pull_request_feedback_plan(&repo, &metadata, &[record], &HashSet::new())?;

        assert!(plan.draft.comments.is_empty());
        assert!(plan.staged_record_ids.is_empty());
        assert_eq!(
            plan.skipped,
            vec![SkippedPullRequestRecord {
                record_id: "outside-source-anchor".to_string(),
                reason: PullRequestFeedbackSkipReason::InvalidSourceAnchorRange,
            }]
        );
        let outcome = PullRequestFeedbackOutcome {
            plan,
            delivery: None,
            review_url: None,
            submission: None,
        };
        assert!(
            pull_request_feedback_outcome_lines(&metadata.pr, &outcome, true)
                .iter()
                .any(|line| line
                    == "Skipped record outside-source-anchor: source anchor range is outside the anchored source file")
        );
        Ok(())
    }

    #[test]
    fn source_anchor_range_validation_rejects_empty_inverted_and_past_end_ranges() -> Result<()> {
        let (repo_root, metadata) = pull_request_fixture_with_file_contents(
            "feedback_plan_source_anchor_invalid_shapes",
            "before\n",
            "after\n",
        )?;
        let repo = gix::discover(&repo_root)?;

        for (record_id, start_line, end_line) in [
            ("empty-source-anchor", 1, 1),
            ("inverted-source-anchor", 2, 1),
            ("past-end-source-anchor", 0, 2),
        ] {
            let record = review_record(
                record_id,
                &metadata.head_sha,
                Some(source_anchor(&metadata, start_line, end_line)?),
                Some("invalid source range"),
            );

            let plan =
                build_pull_request_feedback_plan(&repo, &metadata, &[record], &HashSet::new())?;

            assert!(plan.draft.comments.is_empty());
            assert!(plan.staged_record_ids.is_empty());
            assert_eq!(
                plan.skipped,
                vec![SkippedPullRequestRecord {
                    record_id: record_id.to_string(),
                    reason: PullRequestFeedbackSkipReason::InvalidSourceAnchorRange,
                }]
            );
        }
        Ok(())
    }

    #[test]
    fn source_anchor_range_validation_counts_terminated_and_unterminated_lines() {
        assert_eq!(source_blob_logical_line_count(b"").unwrap(), 0);
        assert_eq!(source_blob_logical_line_count(b"one").unwrap(), 1);
        assert_eq!(source_blob_logical_line_count(b"one\n").unwrap(), 1);
        assert_eq!(source_blob_logical_line_count(b"one\ntwo\n").unwrap(), 2);
        assert_eq!(source_blob_logical_line_count(b"one\ntwo").unwrap(), 2);

        let revision = CommitId::new("aaaaaaaa").unwrap();
        let anchor = |start_line, end_line| SourceCommentAnchor {
            revision: revision.clone(),
            path: crate::repo_path::RepoPath::new("src/lib.rs").unwrap(),
            start_line,
            end_line,
        };

        assert_eq!(
            validate_source_anchor_zero_based_half_open_range(&anchor(0, 1), 1),
            Ok(InclusiveSourceLineRange {
                first_line: 1,
                last_line: 1,
            })
        );
        assert_eq!(
            validate_source_anchor_zero_based_half_open_range(&anchor(0, 3), 3),
            Ok(InclusiveSourceLineRange {
                first_line: 1,
                last_line: 3,
            })
        );
        assert_eq!(
            validate_source_anchor_zero_based_half_open_range(&anchor(1, 3), 3),
            Ok(InclusiveSourceLineRange {
                first_line: 2,
                last_line: 3,
            })
        );
        for invalid_anchor in [anchor(0, 1), anchor(1, 1), anchor(2, 1), anchor(0, 4)] {
            assert_eq!(
                validate_source_anchor_zero_based_half_open_range(&invalid_anchor, 0),
                Err(PullRequestFeedbackSkipReason::InvalidSourceAnchorRange)
            );
        }
    }

    #[test]
    fn declaration_range_source_anchor_accepts_range_ending_in_multibyte_char() {
        let revision = CommitId::new("aaaaaaaa").unwrap();
        let path = crate::repo_path::RepoPath::new("src/lib.rs").unwrap();
        let source = "fn a() {}\nconst S: &str = \"é\";\nconst T: u8 = 0;\n";
        let start_byte = source.find("const S").unwrap();
        let end_byte = source.find(';').unwrap() - 1;
        assert!(!source.is_char_boundary(end_byte - 1));

        assert_eq!(
            declaration_range_source_anchor(&revision, &path, source, start_byte, end_byte),
            Some(SourceCommentAnchor {
                revision: revision.clone(),
                path: path.clone(),
                start_line: 1,
                end_line: 2,
            })
        );
    }

    #[test]
    fn source_anchor_range_validation_rejects_persisted_u32_max_without_expansion() -> Result<()> {
        let (repo_root, metadata) =
            single_commit_pull_request_fixture("feedback_plan_source_anchor_u32_max")?;
        let store = FileStore::for_root(&repo_root)?;
        let mut record = review_record(
            "max-source-anchor",
            &metadata.head_sha,
            Some(source_anchor(&metadata, 0, 1)?),
            Some("invalid source range"),
        );
        record.comment_anchor = Some(CommentAnchor::Source(SourceCommentAnchor {
            revision: metadata.head_sha,
            path: crate::repo_path::RepoPath::new("src/lib.rs")?,
            start_line: 0,
            end_line: u32::MAX,
        }));
        store.append(&record)?;

        let database = store.load_database()?;
        let CommentAnchor::Source(anchor) = database.records()[0]
            .comment_anchor
            .as_ref()
            .ok_or_else(|| anyhow!("persisted source anchor must be present"))?
        else {
            panic!("persisted anchor must remain a source anchor");
        };
        assert_eq!(anchor.end_line, u32::MAX);

        let repo = gix::discover(&repo_root)?;
        let source_blob_line_count =
            source_blob_line_count_in_revision(&repo, &anchor.revision, &anchor.path)?
                .ok_or_else(|| anyhow!("fixture source blob must exist"))?;
        assert_eq!(
            validate_source_anchor_zero_based_half_open_range(anchor, source_blob_line_count),
            Err(PullRequestFeedbackSkipReason::InvalidSourceAnchorRange)
        );
        Ok(())
    }

    #[test]
    fn translate_source_anchor_to_head_maps_multiline_range_after_insertion() -> Result<()> {
        let repo_root = temp_git_repo("feedback_plan_source_anchor_multiline_shift");
        let file_path = repo_root.join("src/lib.rs");
        fs::create_dir_all(file_path.parent().unwrap())?;
        fs::write(&file_path, "seed\n")?;
        run_git(&repo_root, &["add", "."]);
        run_git(&repo_root, &["commit", "-m", "Initial main"]);
        run_git(&repo_root, &["branch", "-M", "main"]);
        let base_sha = commit_id_at_head(&repo_root)?;

        fs::write(&file_path, "alpha\nbravo\ncharlie\n")?;
        run_git(&repo_root, &["add", "."]);
        run_git(&repo_root, &["commit", "-m", "Add anchored lines"]);
        let anchor_sha = commit_id_at_head(&repo_root)?;

        fs::write(&file_path, "intro\nalpha\nbravo\ncharlie\n")?;
        run_git(&repo_root, &["add", "."]);
        run_git(
            &repo_root,
            &["commit", "-m", "Insert before anchored lines"],
        );
        let head_sha = commit_id_at_head(&repo_root)?;
        let metadata = pull_request_metadata(
            base_sha,
            head_sha.clone(),
            vec![
                (anchor_sha.clone(), "Add anchored lines"),
                (head_sha, "Insert before anchored lines"),
            ],
        );
        let repo = gix::discover(&repo_root)?;
        let anchor = SourceCommentAnchor {
            revision: anchor_sha,
            path: crate::repo_path::RepoPath::new("src/lib.rs")?,
            start_line: 1,
            end_line: 3,
        };

        let translated = match translate_source_anchor_to_head(&repo, &metadata, &anchor)? {
            Ok(translated) => translated,
            Err(reason) => return Err(anyhow!("expected contiguous source lines: {reason}")),
        };
        assert_eq!(translated.first_line, 3);
        assert_eq!(translated.last_line, 4);

        let record = review_record(
            "multiline-source-anchor",
            &metadata.head_sha,
            Some(CommentAnchor::Source(anchor)),
            Some("multiline note"),
        );
        let plan = build_pull_request_feedback_plan(&repo, &metadata, &[record], &HashSet::new())?;
        assert_eq!(plan.draft.comments.len(), 1);
        assert_eq!(plan.draft.comments[0].start_line, Some(3));
        assert_eq!(plan.draft.comments[0].line, 4);
        Ok(())
    }

    #[test]
    fn translate_source_anchor_to_head_reports_valid_line_deleted_later() -> Result<()> {
        let repo_root = temp_git_repo("feedback_plan_source_anchor_deleted");
        let file_path = repo_root.join("src/lib.rs");
        fs::create_dir_all(file_path.parent().unwrap())?;
        fs::write(&file_path, "seed\n")?;
        run_git(&repo_root, &["add", "."]);
        run_git(&repo_root, &["commit", "-m", "Initial main"]);
        run_git(&repo_root, &["branch", "-M", "main"]);
        let base_sha = commit_id_at_head(&repo_root)?;

        fs::write(&file_path, "alpha\nbravo\ncharlie\n")?;
        run_git(&repo_root, &["add", "."]);
        run_git(&repo_root, &["commit", "-m", "Add anchored line"]);
        let anchor_sha = commit_id_at_head(&repo_root)?;

        fs::write(&file_path, "alpha\ncharlie\n")?;
        run_git(&repo_root, &["add", "."]);
        run_git(&repo_root, &["commit", "-m", "Delete anchored line"]);
        let head_sha = commit_id_at_head(&repo_root)?;
        let metadata = pull_request_metadata(
            base_sha,
            head_sha.clone(),
            vec![
                (anchor_sha.clone(), "Add anchored line"),
                (head_sha, "Delete anchored line"),
            ],
        );
        let repo = gix::discover(&repo_root)?;
        let anchor = SourceCommentAnchor {
            revision: anchor_sha,
            path: crate::repo_path::RepoPath::new("src/lib.rs")?,
            start_line: 1,
            end_line: 2,
        };

        assert_eq!(
            translate_source_anchor_to_head(&repo, &metadata, &anchor)?,
            Err(PullRequestFeedbackSkipReason::RangeDeletedByLaterCommit)
        );
        Ok(())
    }

    #[test]
    fn build_pull_request_feedback_plan_remaps_source_anchor_across_pure_rename() -> Result<()> {
        let repo_root = temp_git_repo("feedback_plan_single_rename");
        let file_path = repo_root.join("src/lib.rs");
        fs::create_dir_all(file_path.parent().unwrap())?;
        fs::write(&file_path, "pub fn value() -> u32 { 1 }\n")?;
        run_git(&repo_root, &["add", "."]);
        run_git(&repo_root, &["commit", "-m", "Initial main"]);
        run_git(&repo_root, &["branch", "-M", "main"]);
        let base_sha = commit_id_at_head(&repo_root)?;

        fs::write(&file_path, "pub fn value() -> u32 { 2 }\n")?;
        run_git(&repo_root, &["add", "."]);
        run_git(&repo_root, &["commit", "-m", "Update value"]);
        let anchor_sha = commit_id_at_head(&repo_root)?;

        let renamed_path = repo_root.join("src/main.rs");
        fs::rename(&file_path, &renamed_path)?;
        run_git(&repo_root, &["add", "."]);
        run_git(&repo_root, &["commit", "-m", "Rename lib to main"]);
        let head_sha = commit_id_at_head(&repo_root)?;
        let metadata = pull_request_metadata(
            base_sha,
            head_sha,
            vec![
                (anchor_sha.clone(), "Update value"),
                (commit_id_at_head(&repo_root)?, "Rename lib to main"),
            ],
        );
        let repo = gix::discover(&repo_root)?;
        let record = review_record(
            "rename-source",
            &anchor_sha,
            Some(CommentAnchor::Source(SourceCommentAnchor {
                revision: anchor_sha.clone(),
                path: crate::repo_path::RepoPath::new("src/lib.rs")?,
                start_line: 0,
                end_line: 1,
            })),
            Some("rename note"),
        );

        let plan = build_pull_request_feedback_plan(&repo, &metadata, &[record], &HashSet::new())?;

        assert_eq!(plan.draft.comments.len(), 1);
        let comment = &plan.draft.comments[0];
        assert_eq!(
            comment.path,
            crate::repo_path::RepoPath::new("src/main.rs")?
        );
        assert_eq!(comment.line, 1);
        assert_eq!(comment.side, GitHubCommentSide::Right);
        Ok(())
    }

    #[test]
    fn pure_rename_path_matches_non_ascii_paths() -> Result<()> {
        let repo_root = temp_git_repo("feedback_plan_non_ascii_rename");
        let old_path = repo_root.join("src/café.rs");
        fs::create_dir_all(old_path.parent().unwrap())?;
        fs::write(&old_path, "pub fn value() -> u32 { 1 }\n")?;
        run_git(&repo_root, &["add", "."]);
        run_git(&repo_root, &["commit", "-m", "Initial"]);
        let start = commit_id_at_head(&repo_root)?;
        fs::rename(&old_path, repo_root.join("src/naïve.rs"))?;
        run_git(&repo_root, &["add", "-A"]);
        run_git(&repo_root, &["commit", "-m", "Rename"]);
        let end = commit_id_at_head(&repo_root)?;
        let repo = gix::discover(&repo_root)?;
        let old = crate::repo_path::RepoPath::new("src/café.rs")?;
        let new = crate::repo_path::RepoPath::new("src/naïve.rs")?;

        assert_eq!(
            pure_rename_path(&repo, &start, &end, &old, PureRenameDirection::Target)?,
            Some(new.clone())
        );
        assert_eq!(
            pure_rename_path(&repo, &start, &end, &new, PureRenameDirection::Source)?,
            Some(old)
        );
        Ok(())
    }

    #[test]
    fn build_pull_request_feedback_plan_remaps_diff_anchor_across_pure_rename() -> Result<()> {
        let repo_root = temp_git_repo("feedback_plan_diff_rename");
        let file_path = repo_root.join("src/lib.rs");
        fs::create_dir_all(file_path.parent().unwrap())?;
        fs::write(&file_path, "pub fn value() -> u32 { 1 }\n")?;
        run_git(&repo_root, &["add", "."]);
        run_git(&repo_root, &["commit", "-m", "Initial main"]);
        run_git(&repo_root, &["branch", "-M", "main"]);
        let base_sha = commit_id_at_head(&repo_root)?;

        fs::write(&file_path, "pub fn value() -> u32 { 2 }\n")?;
        run_git(&repo_root, &["add", "."]);
        run_git(&repo_root, &["commit", "-m", "Update value"]);
        let anchor_sha = commit_id_at_head(&repo_root)?;

        let renamed_path = repo_root.join("src/main.rs");
        fs::rename(&file_path, &renamed_path)?;
        run_git(&repo_root, &["add", "."]);
        run_git(&repo_root, &["commit", "-m", "Rename lib to main"]);
        let head_sha = commit_id_at_head(&repo_root)?;
        let metadata = pull_request_metadata(
            base_sha,
            head_sha.clone(),
            vec![
                (anchor_sha.clone(), "Update value"),
                (head_sha, "Rename lib to main"),
            ],
        );
        let repo = gix::discover(&repo_root)?;
        let record = review_record(
            "rename-diff",
            &anchor_sha,
            Some(CommentAnchor::Diff(DiffCommentAnchor {
                revision: anchor_sha.clone(),
                path: crate::repo_path::RepoPath::new("src/lib.rs")?,
                rows: vec![crate::store::DiffCommentAnchorRow {
                    kind: crate::store::CommentAnchorDiffLineKind::Added,
                    old_line: None,
                    new_line: Some(1),
                }],
            })),
            Some("diff rename note"),
        );

        let plan = build_pull_request_feedback_plan(&repo, &metadata, &[record], &HashSet::new())?;

        assert_eq!(plan.draft.comments.len(), 1);
        assert_eq!(
            plan.draft.comments[0].path,
            crate::repo_path::RepoPath::new("src/main.rs")?
        );
        Ok(())
    }

    #[test]
    fn build_pull_request_feedback_plan_remaps_source_anchor_across_multiple_renames() -> Result<()>
    {
        let repo_root = temp_git_repo("feedback_plan_multiple_renames");
        let file_path = repo_root.join("src/lib.rs");
        fs::create_dir_all(file_path.parent().unwrap())?;
        fs::write(&file_path, "pub fn value() -> u32 { 1 }\n")?;
        run_git(&repo_root, &["add", "."]);
        run_git(&repo_root, &["commit", "-m", "Initial main"]);
        run_git(&repo_root, &["branch", "-M", "main"]);
        let base_sha = commit_id_at_head(&repo_root)?;

        fs::write(&file_path, "pub fn value() -> u32 { 2 }\n")?;
        run_git(&repo_root, &["add", "."]);
        run_git(&repo_root, &["commit", "-m", "Update value"]);
        let anchor_sha = commit_id_at_head(&repo_root)?;

        let main_path = repo_root.join("src/main.rs");
        fs::rename(&file_path, &main_path)?;
        run_git(&repo_root, &["add", "."]);
        run_git(&repo_root, &["commit", "-m", "Rename lib to main"]);
        let first_rename_sha = commit_id_at_head(&repo_root)?;

        let app_path = repo_root.join("src/app.rs");
        fs::rename(&main_path, &app_path)?;
        run_git(&repo_root, &["add", "."]);
        run_git(&repo_root, &["commit", "-m", "Rename main to app"]);
        let head_sha = commit_id_at_head(&repo_root)?;
        let metadata = pull_request_metadata(
            base_sha,
            head_sha.clone(),
            vec![
                (anchor_sha.clone(), "Update value"),
                (first_rename_sha, "Rename lib to main"),
                (head_sha, "Rename main to app"),
            ],
        );
        let repo = gix::discover(&repo_root)?;
        let record = review_record(
            "multi-rename-source",
            &anchor_sha,
            Some(CommentAnchor::Source(SourceCommentAnchor {
                revision: anchor_sha.clone(),
                path: crate::repo_path::RepoPath::new("src/lib.rs")?,
                start_line: 0,
                end_line: 1,
            })),
            Some("multi rename note"),
        );

        let plan = build_pull_request_feedback_plan(&repo, &metadata, &[record], &HashSet::new())?;

        assert_eq!(plan.draft.comments.len(), 1);
        assert_eq!(
            plan.draft.comments[0].path,
            crate::repo_path::RepoPath::new("src/app.rs")?
        );
        Ok(())
    }

    #[test]
    fn build_pull_request_feedback_plan_remaps_renamed_source_anchor_then_translates_lines()
    -> Result<()> {
        let repo_root = temp_git_repo("feedback_plan_rename_then_lines");
        let file_path = repo_root.join("src/lib.rs");
        fs::create_dir_all(file_path.parent().unwrap())?;
        fs::write(&file_path, "fn keep() {\n    old();\n}\n")?;
        run_git(&repo_root, &["add", "."]);
        run_git(&repo_root, &["commit", "-m", "Initial main"]);
        run_git(&repo_root, &["branch", "-M", "main"]);
        let base_sha = commit_id_at_head(&repo_root)?;

        fs::write(&file_path, "fn keep() {\n    new();\n}\n")?;
        run_git(&repo_root, &["add", "."]);
        run_git(&repo_root, &["commit", "-m", "Update call"]);
        let anchor_sha = commit_id_at_head(&repo_root)?;

        let renamed_path = repo_root.join("src/main.rs");
        fs::rename(&file_path, &renamed_path)?;
        run_git(&repo_root, &["add", "."]);
        run_git(&repo_root, &["commit", "-m", "Rename lib to main"]);
        let rename_sha = commit_id_at_head(&repo_root)?;

        fs::write(&renamed_path, "fn keep() {\n    setup();\n    new();\n}\n")?;
        run_git(&repo_root, &["add", "."]);
        run_git(&repo_root, &["commit", "-m", "Insert setup"]);
        let head_sha = commit_id_at_head(&repo_root)?;
        let metadata = pull_request_metadata(
            base_sha,
            head_sha.clone(),
            vec![
                (anchor_sha.clone(), "Update call"),
                (rename_sha, "Rename lib to main"),
                (head_sha, "Insert setup"),
            ],
        );
        let repo = gix::discover(&repo_root)?;
        let record = review_record(
            "rename-line-source",
            &anchor_sha,
            Some(CommentAnchor::Source(SourceCommentAnchor {
                revision: anchor_sha.clone(),
                path: crate::repo_path::RepoPath::new("src/lib.rs")?,
                start_line: 1,
                end_line: 2,
            })),
            Some("line note"),
        );

        let plan = build_pull_request_feedback_plan(&repo, &metadata, &[record], &HashSet::new())?;

        assert_eq!(plan.draft.comments.len(), 1);
        let comment = &plan.draft.comments[0];
        assert_eq!(
            comment.path,
            crate::repo_path::RepoPath::new("src/main.rs")?
        );
        assert_eq!(comment.line, 3);
        Ok(())
    }

    #[test]
    fn build_pull_request_feedback_plan_skips_non_pure_rename_history() -> Result<()> {
        let repo_root = temp_git_repo("feedback_plan_non_pure_rename");
        let file_path = repo_root.join("src/lib.rs");
        fs::create_dir_all(file_path.parent().unwrap())?;
        fs::write(&file_path, "fn keep() {\n    old();\n}\n")?;
        run_git(&repo_root, &["add", "."]);
        run_git(&repo_root, &["commit", "-m", "Initial main"]);
        run_git(&repo_root, &["branch", "-M", "main"]);
        let base_sha = commit_id_at_head(&repo_root)?;

        fs::write(&file_path, "fn keep() {\n    new();\n}\n")?;
        run_git(&repo_root, &["add", "."]);
        run_git(&repo_root, &["commit", "-m", "Update call"]);
        let anchor_sha = commit_id_at_head(&repo_root)?;

        let renamed_path = repo_root.join("src/main.rs");
        fs::rename(&file_path, &renamed_path)?;
        fs::write(&renamed_path, "completely different\ncontent\n")?;
        run_git(&repo_root, &["add", "."]);
        run_git(&repo_root, &["commit", "-m", "Rewrite while renaming"]);
        let head_sha = commit_id_at_head(&repo_root)?;
        let metadata = pull_request_metadata(
            base_sha,
            head_sha.clone(),
            vec![
                (anchor_sha.clone(), "Update call"),
                (head_sha, "Rewrite while renaming"),
            ],
        );
        let repo = gix::discover(&repo_root)?;
        let record = review_record(
            "non-pure-rename-source",
            &anchor_sha,
            Some(CommentAnchor::Source(SourceCommentAnchor {
                revision: anchor_sha.clone(),
                path: crate::repo_path::RepoPath::new("src/lib.rs")?,
                start_line: 1,
                end_line: 2,
            })),
            Some("skip note"),
        );

        let plan = build_pull_request_feedback_plan(&repo, &metadata, &[record], &HashSet::new())?;

        assert!(plan.draft.comments.is_empty());
        assert_eq!(plan.skipped.len(), 1);
        assert_eq!(
            plan.skipped[0].reason,
            PullRequestFeedbackSkipReason::PathRemappingUnsupported
        );
        Ok(())
    }

    #[test]
    fn pull_request_feedback_reuses_trueflow_owned_pending_review() -> Result<()> {
        let (repo_root, metadata) = single_commit_pull_request_fixture("feedback_reuse_pending")?;
        let repo = gix::discover(&repo_root)?;
        let store = FileStore::for_root(&repo_root)?;
        let old_record = review_record(
            "old-record",
            &metadata.head_sha,
            Some(source_anchor(&metadata, 0, 1)?),
            Some("old note"),
        );
        let new_record = review_record(
            "new-record",
            &metadata.head_sha,
            Some(source_anchor(&metadata, 0, 1)?),
            Some("new note"),
        );
        store.append(&old_record)?;
        store.append(&new_record)?;

        let pending =
            persist_pending_review(&store, &metadata, &metadata.head_sha, &["old-record"])?;

        let client = FeedbackTestGitHubClient::new(&metadata, vec![pending]);
        let prepared = prepared_review(metadata.clone());
        let outcome = run_prepared_pull_request_feedback(
            &repo_root,
            &prepared,
            &client,
            false,
            false,
            false,
            |_| Ok(()),
        )?;

        assert!(matches!(
            outcome.delivery,
            Some(PullRequestFeedbackDelivery::AppendToPendingReview { .. })
        ));
        assert!(client.created.borrow().is_empty());
        let appended = client.appended.borrow();
        assert_eq!(appended.len(), 1);
        assert_eq!(appended[0].0, 17);
        assert!(appended[0].1.body.starts_with("new note\n"));
        assert!(matches!(
            parse_trueflow_delivery_marker(&appended[0].1.body)?,
            Some(GitHubDeliveryMarker::ReviewThread { .. })
        ));
        assert_eq!(
            outcome.plan.staged_record_ids,
            vec!["new-record".to_string()]
        );
        let ledger = delivery_ledger_snapshot(&store)?;
        assert!(
            build_pull_request_feedback_plan(
                &repo,
                &metadata,
                &[old_record, new_record],
                &ledger.excluded_record_ids(&metadata.pr),
            )?
            .staged_record_ids
            .is_empty()
        );

        Ok(())
    }

    #[test]
    fn pull_request_feedback_filters_records_by_since() -> Result<()> {
        let (repo_root, metadata) = single_commit_pull_request_fixture("feedback_pr_since")?;
        let store = FileStore::for_root(&repo_root)?;
        let mut old_record = review_record(
            "old-record",
            &metadata.head_sha,
            Some(source_anchor(&metadata, 0, 1)?),
            Some("old note"),
        );
        old_record.timestamp = 1;
        let mut new_record = review_record(
            "new-record",
            &metadata.head_sha,
            Some(source_anchor(&metadata, 0, 1)?),
            Some("new note"),
        );
        new_record.timestamp = 2;
        store.append(&old_record)?;
        store.append(&new_record)?;

        let since = FeedbackSinceExpr::new("2")?;
        let client = FeedbackTestGitHubClient::new(&metadata, Vec::new());
        let prepared = prepared_review(metadata);
        let outcome = run_prepared_pull_request_feedback_with_filters(
            &repo_root,
            &prepared,
            &client,
            PullRequestFeedbackRunOptions {
                filters: FeedbackRecordFilterParams {
                    since: Some(&since),
                    include_approved: true,
                    only: &[],
                    exclude: &[],
                },
                dry_run: true,
                open: false,
                submit: false,
            },
            |_| Ok(()),
        )?;

        assert_eq!(
            outcome.plan.staged_record_ids,
            vec!["new-record".to_string()]
        );
        assert_eq!(outcome.plan.draft.comments.len(), 1);
        assert_eq!(outcome.plan.draft.comments[0].body, "new note");
        Ok(())
    }

    #[test]
    fn pull_request_feedback_honors_block_kind_filters() -> Result<()> {
        let (repo_root, metadata) = single_commit_pull_request_fixture("feedback_pr_block_filter")?;
        let store = FileStore::for_root(&repo_root)?;
        store.append(&review_record(
            "function-record",
            &metadata.head_sha,
            Some(source_anchor(&metadata, 0, 1)?),
            Some("function note"),
        ))?;

        let client = FeedbackTestGitHubClient::new(&metadata, Vec::new());
        let prepared = prepared_review(metadata);
        let outcome = run_prepared_pull_request_feedback_with_filters(
            &repo_root,
            &prepared,
            &client,
            PullRequestFeedbackRunOptions {
                filters: FeedbackRecordFilterParams {
                    since: None,
                    include_approved: true,
                    only: &[],
                    exclude: &[BlockKind::Code],
                },
                dry_run: true,
                open: false,
                submit: false,
            },
            |_| Ok(()),
        )?;

        assert!(outcome.plan.staged_record_ids.is_empty());
        assert!(outcome.plan.draft.comments.is_empty());
        Ok(())
    }

    #[test]
    fn pull_request_feedback_suppresses_records_approved_later() -> Result<()> {
        let (repo_root, metadata) =
            single_commit_pull_request_fixture("feedback_pr_later_approved")?;
        let store = FileStore::for_root(&repo_root)?;
        let mut comment = review_record(
            "same-target",
            &metadata.head_sha,
            Some(source_anchor(&metadata, 0, 1)?),
            Some("stale note"),
        );
        comment.id = "stale-comment".to_string();
        comment.timestamp = 1;
        let mut approval = review_record("same-target", &metadata.head_sha, None, None);
        approval.id = "later-approval".to_string();
        approval.verdict = crate::store::Verdict::Approved;
        approval.timestamp = 2;
        approval.path_hint = Some(crate::repo_path::RepoPath::new("src/lib.rs")?);
        approval.line_hint = Some(0);
        store.append(&comment)?;
        store.append(&approval)?;

        let client = FeedbackTestGitHubClient::new(&metadata, Vec::new());
        let prepared = prepared_review(metadata);
        let outcome = run_prepared_pull_request_feedback_with_filters(
            &repo_root,
            &prepared,
            &client,
            PullRequestFeedbackRunOptions {
                filters: FeedbackRecordFilterParams {
                    since: None,
                    include_approved: false,
                    only: &[],
                    exclude: &[],
                },
                dry_run: true,
                open: false,
                submit: false,
            },
            |_| Ok(()),
        )?;

        assert!(outcome.plan.staged_record_ids.is_empty());
        assert!(outcome.plan.draft.comments.is_empty());
        Ok(())
    }

    #[test]
    fn pull_request_feedback_records_successful_appends_before_later_append_failure() -> Result<()>
    {
        let (repo_root, metadata) =
            single_commit_pull_request_fixture("feedback_partial_append_failure")?;
        let store = FileStore::for_root(&repo_root)?;
        store.append(&review_record(
            "first-record",
            &metadata.head_sha,
            Some(source_anchor(&metadata, 0, 1)?),
            Some("first note"),
        ))?;
        store.append(&review_record(
            "second-record",
            &metadata.head_sha,
            Some(source_anchor(&metadata, 0, 1)?),
            Some("second note"),
        ))?;

        let pending =
            persist_pending_review(&store, &metadata, &metadata.head_sha, &["old-record"])?;

        let client =
            FeedbackTestGitHubClient::new(&metadata, vec![pending]).with_append_failure_at(2);
        let prepared = prepared_review(metadata.clone());
        let error = run_prepared_pull_request_feedback(
            &repo_root,
            &prepared,
            &client,
            false,
            false,
            false,
            |_| Ok(()),
        )
        .unwrap_err();

        assert!(error.to_string().contains("injected append failure"));
        let appended = client.appended.borrow();
        assert_eq!(appended.len(), 1);
        assert!(appended[0].1.body.starts_with("first note\n"));

        let ledger = delivery_ledger_snapshot(&store)?;
        let excluded = ledger.excluded_record_ids(&metadata.pr);
        assert!(excluded.contains("old-record"));
        assert!(excluded.contains("first-record"));
        assert!(excluded.contains("second-record"));
        assert!(ledger.active_operations().iter().any(|operation| {
            operation.status == GitHubDeliveryIntentStatus::InFlight
                && operation.intent.comments()[0].record_id == "second-record"
        }));

        Ok(())
    }

    #[test]
    fn pull_request_feedback_persists_append_intent_and_holds_ledger_lock_during_dispatch()
    -> Result<()> {
        let (repo_root, metadata) =
            single_commit_pull_request_fixture("feedback_append_journal_lock")?;
        let store = FileStore::for_root(&repo_root)?;
        store.append(&review_record(
            "new-record",
            &metadata.head_sha,
            Some(source_anchor(&metadata, 0, 1)?),
            Some("new note"),
        ))?;
        let pending =
            persist_pending_review(&store, &metadata, &metadata.head_sha, &["old-record"])?;
        let client = FeedbackTestGitHubClient::new(&metadata, vec![pending])
            .with_delivery_state_probe(store.trueflow_dir().as_path())
            .with_ledger_lock_probe(store.trueflow_dir().as_path());

        run_prepared_pull_request_feedback(
            &repo_root,
            &prepared_review(metadata),
            &client,
            false,
            false,
            false,
            |_| Ok(()),
        )?;

        assert_eq!(*client.dispatch_observations.borrow(), 1);
        assert_eq!(client.appended.borrow().len(), 1);
        Ok(())
    }

    #[test]
    fn pull_request_feedback_persists_create_intent_before_dispatch() -> Result<()> {
        let (repo_root, metadata) =
            single_commit_pull_request_fixture("feedback_create_journal_state")?;
        let store = FileStore::for_root(&repo_root)?;
        store.append(&review_record(
            "new-record",
            &metadata.head_sha,
            Some(source_anchor(&metadata, 0, 1)?),
            Some("new note"),
        ))?;
        let client = FeedbackTestGitHubClient::new(&metadata, Vec::new())
            .with_delivery_state_probe(store.trueflow_dir().as_path());

        run_prepared_pull_request_feedback(
            &repo_root,
            &prepared_review(metadata),
            &client,
            false,
            false,
            false,
            |_| Ok(()),
        )?;

        assert_eq!(*client.dispatch_observations.borrow(), 1);
        assert!(matches!(
            parse_trueflow_delivery_marker(&client.created.borrow()[0].body)?,
            Some(GitHubDeliveryMarker::CreatePendingReview { .. })
        ));
        Ok(())
    }

    #[test]
    fn pull_request_feedback_drops_cursor_guard_before_append_dispatch() -> Result<()> {
        let (repo_root, metadata) =
            single_commit_pull_request_fixture("feedback_cursor_before_append")?;
        let store = FileStore::for_root(&repo_root)?;
        store.append(&review_record(
            "new-record",
            &metadata.head_sha,
            Some(source_anchor(&metadata, 0, 1)?),
            Some("new note"),
        ))?;
        let pending =
            persist_pending_review(&store, &metadata, &metadata.head_sha, &["old-record"])?;
        let since = FeedbackSinceExpr::new("last")?;
        let cursor_lock_path = crate::feedback_export::feedback_cursor_lock_path(
            crate::feedback_export::feedback_cursor_path(&store).as_path(),
        );
        let client = FeedbackTestGitHubClient::new(&metadata, vec![pending])
            .with_cursor_lock_probe(cursor_lock_path);

        run_prepared_pull_request_feedback_with_filters(
            &repo_root,
            &prepared_review(metadata),
            &client,
            PullRequestFeedbackRunOptions {
                filters: FeedbackRecordFilterParams {
                    since: Some(&since),
                    include_approved: true,
                    only: &[],
                    exclude: &[],
                },
                dry_run: false,
                open: false,
                submit: false,
            },
            |_| Ok(()),
        )?;

        assert_eq!(client.appended.borrow().len(), 1);
        Ok(())
    }

    #[test]
    fn pull_request_feedback_fails_closed_for_unacknowledged_inflight_delivery() -> Result<()> {
        let (repo_root, metadata) =
            single_commit_pull_request_fixture("feedback_unknown_inflight")?;
        let store = FileStore::for_root(&repo_root)?;
        store.append(&review_record(
            "new-record",
            &metadata.head_sha,
            Some(source_anchor(&metadata, 0, 1)?),
            Some("new note"),
        ))?;
        let pending =
            persist_pending_review(&store, &metadata, &metadata.head_sha, &["old-record"])?;
        persist_in_flight_append(&store, &metadata, &pending, "stuck-record")?;
        let client = FeedbackTestGitHubClient::new(&metadata, Vec::new());

        let error = run_prepared_pull_request_feedback(
            &repo_root,
            &prepared_review(metadata),
            &client,
            false,
            false,
            false,
            |_| Ok(()),
        )
        .unwrap_err();

        assert!(error.to_string().contains("remains InFlight"));
        assert!(client.created.borrow().is_empty());
        assert!(client.appended.borrow().is_empty());
        Ok(())
    }

    #[test]
    fn pull_request_feedback_recovers_acknowledged_inflight_append_without_redispatch() -> Result<()>
    {
        let (repo_root, metadata) =
            single_commit_pull_request_fixture("feedback_recover_inflight_append")?;
        let store = FileStore::for_root(&repo_root)?;
        let pending =
            persist_pending_review(&store, &metadata, &metadata.head_sha, &["old-record"])?;
        persist_in_flight_append(&store, &metadata, &pending, "recovered-record")?;
        let persisted = delivery_ledger_snapshot(&store)?;
        let operation = persisted
            .active_operations()
            .first()
            .ok_or_else(|| anyhow!("fixture must contain one InFlight append"))?;
        let expected = operation.intent.comments()[0].clone();
        let thread = crate::github::GitHubPullRequestReviewThreadSnapshot {
            node_id: "PRT_recovered".to_string(),
            review_node_id: pending.node_id.clone(),
            path: expected.comment.path.as_str().to_string(),
            line: Some(expected.comment.line),
            side: Some(expected.comment.side),
            start_line: expected.comment.start_line,
            start_side: expected.comment.start_side,
            comments: vec![
                crate::github::GitHubPullRequestReviewThreadCommentSnapshot {
                    node_id: "PRC_recovered".to_string(),
                    body: expected.comment.body.clone(),
                    state: crate::github::GitHubPullRequestReviewCommentState::Pending,
                    review_node_id: pending.node_id.clone(),
                    reply_to_node_id: None,
                    viewer_did_author: true,
                },
            ],
        };
        let client = FeedbackTestGitHubClient::new(&metadata, vec![pending])
            .with_snapshot_threads(vec![thread]);

        run_prepared_pull_request_feedback(
            &repo_root,
            &prepared_review(metadata),
            &client,
            false,
            false,
            false,
            |_| Ok(()),
        )?;

        assert!(client.created.borrow().is_empty());
        assert!(client.appended.borrow().is_empty());
        let ledger = delivery_ledger_snapshot(&store)?;
        assert!(ledger.active_operations().is_empty());
        assert!(
            ledger
                .pending_reviews()
                .iter()
                .flat_map(|review| review.comments.iter())
                .any(|receipt| receipt.record_id == "recovered-record"
                    && receipt.operation_id == expected.operation_id)
        );
        Ok(())
    }

    #[test]
    fn pull_request_feedback_recovers_acknowledged_inflight_create_without_redispatch() -> Result<()>
    {
        let (repo_root, metadata) =
            single_commit_pull_request_fixture("feedback_recover_inflight_create")?;
        let store = FileStore::for_root(&repo_root)?;
        let (operation, review) =
            persist_in_flight_create(&store, &metadata, "recovered-create-record")?;
        let expected = operation.intent.comments()[0].clone();
        let thread = crate::github::GitHubPullRequestReviewThreadSnapshot {
            node_id: "PRT_recovered_create".to_string(),
            review_node_id: review.node_id.clone(),
            path: expected.comment.path.as_str().to_string(),
            line: Some(expected.comment.line),
            side: Some(expected.comment.side),
            start_line: expected.comment.start_line,
            start_side: expected.comment.start_side,
            comments: vec![
                crate::github::GitHubPullRequestReviewThreadCommentSnapshot {
                    node_id: "PRC_recovered_create".to_string(),
                    body: expected.comment.body.clone(),
                    state: crate::github::GitHubPullRequestReviewCommentState::Pending,
                    review_node_id: review.node_id.clone(),
                    reply_to_node_id: None,
                    viewer_did_author: true,
                },
            ],
        };
        let client = FeedbackTestGitHubClient::new(&metadata, vec![review])
            .with_snapshot_threads(vec![thread]);

        run_prepared_pull_request_feedback(
            &repo_root,
            &prepared_review(metadata),
            &client,
            false,
            false,
            false,
            |_| Ok(()),
        )?;

        assert!(client.created.borrow().is_empty());
        assert!(client.appended.borrow().is_empty());
        let ledger = delivery_ledger_snapshot(&store)?;
        assert!(ledger.active_operations().is_empty());
        assert!(ledger.pending_reviews().iter().any(|pending| {
            pending.create_operation_id == Some(operation.id)
                && pending.comments.iter().any(|receipt| {
                    receipt.record_id == "recovered-create-record"
                        && receipt.operation_id == expected.operation_id
                })
        }));
        Ok(())
    }

    #[test]
    fn pull_request_feedback_resumes_current_head_prepared_append_with_same_operation_id()
    -> Result<()> {
        let (repo_root, metadata) =
            single_commit_pull_request_fixture("feedback_resume_prepared_append")?;
        let store = FileStore::for_root(&repo_root)?;
        let pending =
            persist_pending_review(&store, &metadata, &metadata.head_sha, &["old-record"])?;
        let operation_id = persist_prepared_append(&store, &metadata, &pending, "prepared-record")?;
        let client = FeedbackTestGitHubClient::new(&metadata, vec![pending]);

        run_prepared_pull_request_feedback(
            &repo_root,
            &prepared_review(metadata.clone()),
            &client,
            false,
            false,
            false,
            |_| Ok(()),
        )?;

        assert_eq!(client.appended.borrow().len(), 1);
        assert_eq!(
            parse_trueflow_delivery_marker(&client.appended.borrow()[0].1.body)?,
            Some(GitHubDeliveryMarker::ReviewThread {
                operation_id: operation_id.to_string(),
            })
        );
        let ledger = delivery_ledger_snapshot(&store)?;
        assert!(ledger.operation(&operation_id).is_none());
        assert!(
            ledger
                .excluded_record_ids_for_head(&metadata.pr, &metadata.head_sha)
                .contains("prepared-record")
        );
        Ok(())
    }

    fn assert_refused_create_for_existing_pending_review(
        store: &FileStore,
        client: &FeedbackTestGitHubClient,
        error: &anyhow::Error,
        review_url: &str,
    ) -> Result<()> {
        let message = format!("{error:#}");
        assert!(message.contains(review_url), "{message}");
        assert!(message.contains("one pending review"), "{message}");
        assert!(client.created.borrow().is_empty());
        assert!(client.appended.borrow().is_empty());
        assert_eq!(*client.dispatch_observations.borrow(), 0);
        assert!(
            delivery_ledger_snapshot(store)?
                .active_operations()
                .iter()
                .all(|operation| operation.status == GitHubDeliveryIntentStatus::Prepared)
        );
        Ok(())
    }

    #[test]
    fn pull_request_feedback_refuses_create_when_pending_review_marker_mismatches() -> Result<()> {
        let (repo_root, metadata) = single_commit_pull_request_fixture("feedback_marker_mismatch")?;
        let store = FileStore::for_root(&repo_root)?;
        store.append(&review_record(
            "new-record",
            &metadata.head_sha,
            Some(source_anchor(&metadata, 0, 1)?),
            Some("new note"),
        ))?;

        let mut edited =
            persist_pending_review(&store, &metadata, &metadata.head_sha, &["old-record"])?;
        edited.body = "human edited body".to_string();
        let review_url = edited.html_url.clone();

        let client = FeedbackTestGitHubClient::new(&metadata, vec![edited]);
        let error = run_prepared_pull_request_feedback(
            &repo_root,
            &prepared_review(metadata),
            &client,
            false,
            false,
            false,
            |_| Ok(()),
        )
        .unwrap_err();

        assert_refused_create_for_existing_pending_review(&store, &client, &error, &review_url)?;
        assert!(
            delivery_ledger_snapshot(&store)?
                .active_operations()
                .is_empty()
        );
        Ok(())
    }

    #[test]
    fn pull_request_feedback_refuses_create_when_stale_head_pending_review_exists() -> Result<()> {
        let (repo_root, metadata) = single_commit_pull_request_fixture("feedback_stale_head")?;
        let store = FileStore::for_root(&repo_root)?;
        store.append(&review_record(
            "new-record",
            &metadata.head_sha,
            Some(source_anchor(&metadata, 0, 1)?),
            Some("new note"),
        ))?;

        let stale_pending =
            persist_pending_review(&store, &metadata, &metadata.base_sha, &["old-record"])?;
        let review_url = stale_pending.html_url.clone();

        let client = FeedbackTestGitHubClient::new(&metadata, vec![stale_pending]);
        let error = run_prepared_pull_request_feedback(
            &repo_root,
            &prepared_review(metadata),
            &client,
            false,
            false,
            false,
            |_| Ok(()),
        )
        .unwrap_err();

        assert_refused_create_for_existing_pending_review(&store, &client, &error, &review_url)?;
        assert!(
            delivery_ledger_snapshot(&store)?
                .active_operations()
                .is_empty()
        );
        Ok(())
    }

    #[test]
    fn pull_request_feedback_refuses_create_when_viewer_has_foreign_pending_review() -> Result<()> {
        let (repo_root, metadata) = single_commit_pull_request_fixture("feedback_foreign_pending")?;
        let store = FileStore::for_root(&repo_root)?;
        store.append(&review_record(
            "new-record",
            &metadata.head_sha,
            Some(source_anchor(&metadata, 0, 1)?),
            Some("new note"),
        ))?;
        let web_draft = posted_review(55, PullRequestReviewState::Pending, "started on GitHub");
        let review_url = web_draft.html_url.clone();

        let client = FeedbackTestGitHubClient::new(&metadata, vec![web_draft]);
        for dry_run in [true, false] {
            let error = run_prepared_pull_request_feedback(
                &repo_root,
                &prepared_review(metadata.clone()),
                &client,
                dry_run,
                false,
                false,
                |_| Ok(()),
            )
            .unwrap_err();
            assert_refused_create_for_existing_pending_review(
                &store,
                &client,
                &error,
                &review_url,
            )?;
        }
        assert!(
            delivery_ledger_snapshot(&store)?
                .active_operations()
                .is_empty()
        );
        Ok(())
    }

    #[test]
    fn pull_request_feedback_keeps_prepared_create_when_viewer_has_pending_review() -> Result<()> {
        let (repo_root, metadata) =
            single_commit_pull_request_fixture("feedback_prepared_create_foreign_pending")?;
        let store = FileStore::for_root(&repo_root)?;
        let operation_id = GitHubDeliveryOperationId::new();
        let review_body = materialize_pending_review_delivery_body(
            TRUEFLOW_PENDING_REVIEW_MARKER,
            &operation_id.to_string(),
            &metadata.head_sha,
        )?;
        {
            let mut session =
                GitHubDeliveryLedgerStore::for_directory(store.trueflow_dir()).lock()?;
            session
                .ledger_mut()
                .prepare(GitHubDeliveryOperation::prepared(
                    operation_id,
                    GitHubDeliveryIntent::CreatePendingReview {
                        pr: metadata.pr.clone(),
                        head_sha: metadata.head_sha.clone(),
                        review_body,
                        comments: vec![GitHubDeliveryComment {
                            record_id: "prepared-record".to_string(),
                            operation_id: GitHubDeliveryOperationId::new(),
                            comment: GitHubInlineComment {
                                path: crate::repo_path::RepoPath::new("src/lib.rs")?,
                                line: 1,
                                side: GitHubCommentSide::Right,
                                start_line: None,
                                start_side: None,
                                body: "prepared comment".to_string(),
                            },
                        }],
                    },
                ))?;
            session.save()?;
        }
        let web_draft = posted_review(55, PullRequestReviewState::Pending, "started on GitHub");
        let review_url = web_draft.html_url.clone();
        let client = FeedbackTestGitHubClient::new(&metadata, vec![web_draft]);

        let error = run_prepared_pull_request_feedback(
            &repo_root,
            &prepared_review(metadata),
            &client,
            false,
            false,
            false,
            |_| Ok(()),
        )
        .unwrap_err();

        assert_refused_create_for_existing_pending_review(&store, &client, &error, &review_url)?;
        let ledger = delivery_ledger_snapshot(&store)?;
        assert_eq!(ledger.active_operations().len(), 1);
        assert_eq!(ledger.active_operations()[0].id, operation_id);
        Ok(())
    }

    #[test]
    fn pull_request_feedback_creates_review_beside_other_users_pending_review() -> Result<()> {
        let (repo_root, metadata) =
            single_commit_pull_request_fixture("feedback_other_user_pending")?;
        let store = FileStore::for_root(&repo_root)?;
        store.append(&review_record(
            "new-record",
            &metadata.head_sha,
            Some(source_anchor(&metadata, 0, 1)?),
            Some("new note"),
        ))?;
        let client = FeedbackTestGitHubClient::new(
            &metadata,
            vec![posted_review(
                55,
                PullRequestReviewState::Pending,
                "someone else's draft",
            )],
        )
        .with_other_user_review_ids(vec![55]);

        let outcome = run_prepared_pull_request_feedback(
            &repo_root,
            &prepared_review(metadata),
            &client,
            false,
            false,
            false,
            |_| Ok(()),
        )?;

        assert_eq!(
            outcome.delivery,
            Some(PullRequestFeedbackDelivery::CreatePendingReview)
        );
        assert_eq!(client.created.borrow().len(), 1);
        Ok(())
    }

    #[test]
    fn pull_request_feedback_dry_run_reports_append_or_create_destination() -> Result<()> {
        let (repo_root, metadata) =
            single_commit_pull_request_fixture("feedback_dry_run_destination")?;
        let store = FileStore::for_root(&repo_root)?;
        store.append(&review_record(
            "new-record",
            &metadata.head_sha,
            Some(source_anchor(&metadata, 0, 1)?),
            Some("new note"),
        ))?;

        let prepared = prepared_review(metadata.clone());
        let create_outcome = run_prepared_pull_request_feedback(
            &repo_root,
            &prepared,
            &FeedbackTestGitHubClient::new(&metadata, Vec::new()),
            true,
            false,
            false,
            |_| Ok(()),
        )?;
        let create_lines = pull_request_feedback_outcome_lines(&metadata.pr, &create_outcome, true);
        assert!(
            create_lines
                .iter()
                .any(|line| line.contains("Would create"))
        );

        let pending = persist_pending_review(&store, &metadata, &metadata.head_sha, &[])?;
        let append_outcome = run_prepared_pull_request_feedback(
            &repo_root,
            &prepared,
            &FeedbackTestGitHubClient::new(&metadata, vec![pending]),
            true,
            false,
            false,
            |_| Ok(()),
        )?;
        let append_lines = pull_request_feedback_outcome_lines(&metadata.pr, &append_outcome, true);
        assert!(
            append_lines
                .iter()
                .any(|line| line.contains("Would append"))
        );

        Ok(())
    }

    #[test]
    fn pull_request_feedback_submit_includes_resumed_prepared_create() -> Result<()> {
        let (repo_root, metadata) =
            single_commit_pull_request_fixture("feedback_submit_resumed_create")?;
        let store = FileStore::for_root(&repo_root)?;
        let operation_id = GitHubDeliveryOperationId::new();
        let review_body = materialize_pending_review_delivery_body(
            TRUEFLOW_PENDING_REVIEW_MARKER,
            &operation_id.to_string(),
            &metadata.head_sha,
        )?;
        {
            let mut session =
                GitHubDeliveryLedgerStore::for_directory(store.trueflow_dir()).lock()?;
            session
                .ledger_mut()
                .prepare(GitHubDeliveryOperation::prepared(
                    operation_id,
                    GitHubDeliveryIntent::CreatePendingReviewWithGeneralFeedback {
                        pr: metadata.pr.clone(),
                        head_sha: metadata.head_sha.clone(),
                        review_body: format!("{review_body}\n\nRecovered general feedback"),
                        comments: Vec::new(),
                        general_records: vec![GitHubDeliveryBodyRecord {
                            record_id: "recovered-record".to_string(),
                            operation_id: GitHubDeliveryOperationId::new(),
                        }],
                    },
                ))?;
            session.save()?;
        }
        let client = FeedbackTestGitHubClient::new(&metadata, Vec::new());

        let outcome = run_prepared_pull_request_feedback(
            &repo_root,
            &prepared_review(metadata.clone()),
            &client,
            false,
            false,
            true,
            |_| Ok(()),
        )?;

        assert!(matches!(
            outcome.submission,
            Some(PullRequestFeedbackSubmission::Submitted { review })
                if review.id == 99 && review.state == PullRequestReviewState::Commented
        ));
        let remote = client
            .pull_request_review_status(&metadata.pr, 99)?
            .unwrap();
        assert_eq!(remote.state, PullRequestReviewState::Commented);
        assert!(remote.body.contains("Recovered general feedback"));
        assert!(
            delivery_ledger_snapshot(&store)?
                .pending_reviews()
                .is_empty()
        );
        Ok(())
    }

    #[test]
    fn pull_request_feedback_preserves_resumed_body_when_appending_new_general_feedback()
    -> Result<()> {
        use crate::declaration::project_source;
        use crate::store::{DeclarationRecordLocator, ReviewedDeclarationSnapshot};

        let (repo_root, metadata) =
            single_commit_pull_request_fixture("feedback_resumed_body_then_general")?;
        let store = FileStore::for_root(&repo_root)?;
        let source = "pub fn value() -> u32 { 2 }\n";
        let projection = project_source(
            Path::new("src/lib.rs"),
            crate::analysis::Language::Rust,
            source,
        )?;
        let declaration = projection
            .declarations()
            .iter()
            .find(|declaration| declaration.name == "value")
            .ok_or_else(|| anyhow!("fixture must project value"))?;
        let mut record = review_record(
            "new-general-record",
            &metadata.head_sha,
            None,
            Some("Newly eligible general feedback"),
        );
        record.target = ReviewTargetRef::Declaration {
            hash: declaration.projection_hash.clone(),
        };
        record.check = ReviewCheck::declaration();
        record.declaration_locator = Some(DeclarationRecordLocator {
            path: crate::repo_path::RepoPath::new("src/lib.rs")?,
            declaration_key: declaration.key.clone(),
            source_ordinal: declaration.source_ordinal,
            source_span: declaration.source_span.clone(),
            reviewed_snapshot: ReviewedDeclarationSnapshot {
                snapshot_id: "source:feedback_resumed_body_then_general".to_string(),
                content_hash: crate::hashing::BytesHash::from_bytes(source.as_bytes()),
            },
            projection_hash: declaration.projection_hash.clone(),
        });
        store.append(&record)?;
        let pending =
            persist_pending_review(&store, &metadata, &metadata.head_sha, &["old-record"])?;
        let recovered_body = format!("{}\n\nRecovered general feedback", pending.body);
        {
            let mut session =
                GitHubDeliveryLedgerStore::for_directory(store.trueflow_dir()).lock()?;
            session
                .ledger_mut()
                .prepare(GitHubDeliveryOperation::prepared(
                    GitHubDeliveryOperationId::new(),
                    GitHubDeliveryIntent::AppendReviewBody {
                        pr: metadata.pr.clone(),
                        head_sha: metadata.head_sha.clone(),
                        review_id: pending.id,
                        review_node_id: pending.node_id.clone().unwrap(),
                        review_url: pending.html_url.clone(),
                        body: recovered_body.clone(),
                        records: vec![GitHubDeliveryBodyRecord {
                            record_id: "recovered-general-record".to_string(),
                            operation_id: GitHubDeliveryOperationId::new(),
                        }],
                    },
                ))?;
            session.save()?;
        }
        let client = FeedbackTestGitHubClient::new(&metadata, vec![pending]);

        run_prepared_pull_request_feedback(
            &repo_root,
            &prepared_review(metadata.clone()),
            &client,
            false,
            false,
            false,
            |_| Ok(()),
        )?;

        let remote = client
            .pull_request_review_status(&metadata.pr, 17)?
            .unwrap();
        assert!(remote.body.contains("Newly eligible general feedback"));
        assert!(
            remote.body.starts_with(&recovered_body),
            "new general feedback must retain the body written by recovery: {}",
            remote.body
        );
        Ok(())
    }

    #[test]
    fn pull_request_feedback_submit_transitions_staged_ids_to_delivered() -> Result<()> {
        let (repo_root, metadata) = single_commit_pull_request_fixture("feedback_submit_pending")?;
        let store = FileStore::for_root(&repo_root)?;
        let pending =
            persist_pending_review(&store, &metadata, &metadata.head_sha, &["staged-record"])?;

        let client = FeedbackTestGitHubClient::new(&metadata, vec![pending]);
        let prepared = prepared_review(metadata.clone());
        let outcome = run_prepared_pull_request_feedback(
            &repo_root,
            &prepared,
            &client,
            false,
            false,
            true,
            |_| Ok(()),
        )?;

        assert!(matches!(
            outcome.submission,
            Some(PullRequestFeedbackSubmission::Submitted { .. })
        ));
        assert_eq!(client.submitted.borrow().as_slice(), &[17]);
        assert!(client.created.borrow().is_empty());
        assert!(client.appended.borrow().is_empty());
        let ledger = delivery_ledger_snapshot(&store)?;
        assert!(ledger.pending_reviews().is_empty());
        let excluded = ledger.excluded_record_ids(&metadata.pr);
        assert!(excluded.contains("staged-record"));

        Ok(())
    }

    #[test]
    fn pull_request_feedback_submit_keeps_pending_when_response_state_is_unknown() -> Result<()> {
        let (repo_root, metadata) =
            single_commit_pull_request_fixture("feedback_submit_unknown_state")?;
        let store = FileStore::for_root(&repo_root)?;
        let pending =
            persist_pending_review(&store, &metadata, &metadata.head_sha, &["staged-record"])?;

        let client = FeedbackTestGitHubClient::new(&metadata, vec![pending])
            .with_submit_state(PullRequestReviewState::Unknown);
        let prepared = prepared_review(metadata.clone());
        let error = run_prepared_pull_request_feedback(
            &repo_root,
            &prepared,
            &client,
            false,
            false,
            true,
            |_| Ok(()),
        )
        .unwrap_err();

        assert!(
            error
                .to_string()
                .contains("GitHub returned non-terminal review state")
        );
        assert_eq!(client.submitted.borrow().as_slice(), &[17]);
        let ledger = delivery_ledger_snapshot(&store)?;
        assert_eq!(ledger.pending_reviews().len(), 1);
        let excluded = ledger.excluded_record_ids(&metadata.pr);
        assert!(excluded.contains("staged-record"));

        Ok(())
    }

    #[test]
    fn pull_request_feedback_submit_reports_no_pending_review() -> Result<()> {
        let (repo_root, metadata) = single_commit_pull_request_fixture("feedback_submit_none")?;
        let client = FeedbackTestGitHubClient::new(&metadata, Vec::new());
        let prepared = prepared_review(metadata.clone());
        let outcome = run_prepared_pull_request_feedback(
            &repo_root,
            &prepared,
            &client,
            false,
            false,
            true,
            |_| Ok(()),
        )?;

        assert_eq!(
            outcome.submission,
            Some(PullRequestFeedbackSubmission::NoPendingReview)
        );
        assert!(client.submitted.borrow().is_empty());
        let lines = pull_request_feedback_outcome_lines(&metadata.pr, &outcome, false);
        assert!(
            lines
                .iter()
                .any(|line| line.contains("No trueflow-owned pending review"))
        );

        Ok(())
    }

    #[test]
    fn pull_request_feedback_submit_ignores_stale_ledger_review() -> Result<()> {
        let (repo_root, metadata) = single_commit_pull_request_fixture("feedback_submit_stale")?;
        let store = FileStore::for_root(&repo_root)?;
        let _pending =
            persist_pending_review(&store, &metadata, &metadata.head_sha, &["staged-record"])?;

        let client = FeedbackTestGitHubClient::new(&metadata, Vec::new());
        let prepared = prepared_review(metadata);
        let outcome = run_prepared_pull_request_feedback(
            &repo_root,
            &prepared,
            &client,
            false,
            false,
            true,
            |_| Ok(()),
        )?;

        assert_eq!(
            outcome.submission,
            Some(PullRequestFeedbackSubmission::NoPendingReview)
        );
        assert!(client.submitted.borrow().is_empty());
        let ledger = delivery_ledger_snapshot(&store)?;
        assert!(ledger.pending_reviews().is_empty());

        Ok(())
    }

    #[test]
    fn pull_request_feedback_submit_ignores_pending_review_from_stale_head() -> Result<()> {
        let (repo_root, metadata) =
            single_commit_pull_request_fixture("feedback_submit_stale_head")?;
        let store = FileStore::for_root(&repo_root)?;
        let pending =
            persist_pending_review(&store, &metadata, &metadata.base_sha, &["staged-record"])?;

        let client = FeedbackTestGitHubClient::new(&metadata, vec![pending]);
        let prepared = prepared_review(metadata);
        let outcome = run_prepared_pull_request_feedback(
            &repo_root,
            &prepared,
            &client,
            false,
            false,
            true,
            |_| Ok(()),
        )?;

        assert_eq!(
            outcome.submission,
            Some(PullRequestFeedbackSubmission::NoPendingReview)
        );
        assert!(client.submitted.borrow().is_empty());
        let ledger = delivery_ledger_snapshot(&store)?;
        assert_eq!(ledger.pending_reviews().len(), 1);

        Ok(())
    }

    #[test]
    fn pull_request_feedback_submit_dry_run_reports_target_review() -> Result<()> {
        let (repo_root, metadata) = single_commit_pull_request_fixture("feedback_submit_dry_run")?;
        let store = FileStore::for_root(&repo_root)?;
        let pending =
            persist_pending_review(&store, &metadata, &metadata.head_sha, &["staged-record"])?;

        let client = FeedbackTestGitHubClient::new(&metadata, vec![pending]);
        let prepared = prepared_review(metadata.clone());
        let outcome = run_prepared_pull_request_feedback(
            &repo_root,
            &prepared,
            &client,
            true,
            false,
            true,
            |_| Ok(()),
        )?;

        assert!(matches!(
            outcome.submission,
            Some(PullRequestFeedbackSubmission::Target { .. })
        ));
        assert!(client.submitted.borrow().is_empty());
        let lines = pull_request_feedback_outcome_lines(&metadata.pr, &outcome, true);
        assert!(lines.iter().any(|line| line.contains("Would submit")));

        Ok(())
    }

    #[test]
    fn build_pull_request_feedback_plan_maps_removed_diff_rows_to_left_comment() -> Result<()> {
        let (repo_root, metadata) = single_commit_pull_request_fixture("feedback_plan_removed")?;
        let repo = gix::discover(&repo_root)?;
        let record = review_record(
            "removed-diff",
            &metadata.head_sha,
            Some(diff_anchor(
                &metadata,
                vec![crate::store::DiffCommentAnchorRow {
                    kind: crate::store::CommentAnchorDiffLineKind::Removed,
                    old_line: Some(1),
                    new_line: None,
                }],
            )?),
            Some("nit: removed line"),
        );

        let plan = build_pull_request_feedback_plan(&repo, &metadata, &[record], &HashSet::new())?;

        assert_eq!(plan.staged_record_ids, vec!["removed-diff".to_string()]);
        assert!(plan.skipped.is_empty());
        assert_eq!(plan.draft.comments.len(), 1);
        let comment = &plan.draft.comments[0];
        assert_eq!(comment.path, crate::repo_path::RepoPath::new("src/lib.rs")?);
        assert_eq!(comment.line, 1);
        assert_eq!(comment.side, GitHubCommentSide::Left);
        assert_eq!(comment.start_line, None);
        assert_eq!(comment.start_side, None);
        assert_eq!(comment.body, "nit: removed line");
        Ok(())
    }

    #[test]
    fn build_pull_request_feedback_plan_maps_context_and_removed_rows_to_left_range() -> Result<()>
    {
        let (repo_root, metadata) = pull_request_fixture_with_file_contents(
            "feedback_plan_context_removed",
            "fn keep() {\n    old();\n}\n",
            "fn keep() {\n}\n",
        )?;
        let repo = gix::discover(&repo_root)?;
        let record = review_record(
            "context-removed-diff",
            &metadata.head_sha,
            Some(diff_anchor(
                &metadata,
                vec![
                    crate::store::DiffCommentAnchorRow {
                        kind: crate::store::CommentAnchorDiffLineKind::Context,
                        old_line: Some(1),
                        new_line: Some(1),
                    },
                    crate::store::DiffCommentAnchorRow {
                        kind: crate::store::CommentAnchorDiffLineKind::Removed,
                        old_line: Some(2),
                        new_line: None,
                    },
                ],
            )?),
            Some("range note"),
        );

        let plan = build_pull_request_feedback_plan(&repo, &metadata, &[record], &HashSet::new())?;

        assert_eq!(plan.draft.comments.len(), 1);
        let comment = &plan.draft.comments[0];
        assert_eq!(comment.line, 2);
        assert_eq!(comment.side, GitHubCommentSide::Left);
        assert_eq!(comment.start_line, Some(1));
        assert_eq!(comment.start_side, Some(GitHubCommentSide::Left));
        Ok(())
    }

    #[test]
    fn build_pull_request_feedback_plan_skips_mixed_added_and_removed_rows() -> Result<()> {
        let (repo_root, metadata) = single_commit_pull_request_fixture("feedback_plan_mixed")?;
        let repo = gix::discover(&repo_root)?;
        let record = review_record(
            "mixed-diff",
            &metadata.head_sha,
            Some(diff_anchor(
                &metadata,
                vec![
                    crate::store::DiffCommentAnchorRow {
                        kind: crate::store::CommentAnchorDiffLineKind::Removed,
                        old_line: Some(1),
                        new_line: None,
                    },
                    crate::store::DiffCommentAnchorRow {
                        kind: crate::store::CommentAnchorDiffLineKind::Added,
                        old_line: None,
                        new_line: Some(1),
                    },
                ],
            )?),
            Some("mixed note"),
        );

        let plan = build_pull_request_feedback_plan(&repo, &metadata, &[record], &HashSet::new())?;

        assert!(plan.draft.comments.is_empty());
        assert_eq!(plan.skipped.len(), 1);
        assert_eq!(
            plan.skipped[0].reason,
            PullRequestFeedbackSkipReason::MixedDiffRowsUnsupported
        );
        Ok(())
    }

    #[test]
    fn build_pull_request_feedback_plan_skips_noncontiguous_removed_rows() -> Result<()> {
        let (repo_root, metadata) = pull_request_fixture_with_file_contents(
            "feedback_plan_removed_noncontiguous",
            "one\ntwo\nthree\n",
            "two\n",
        )?;
        let repo = gix::discover(&repo_root)?;
        let record = review_record(
            "noncontiguous-removed-diff",
            &metadata.head_sha,
            Some(diff_anchor(
                &metadata,
                vec![
                    crate::store::DiffCommentAnchorRow {
                        kind: crate::store::CommentAnchorDiffLineKind::Removed,
                        old_line: Some(1),
                        new_line: None,
                    },
                    crate::store::DiffCommentAnchorRow {
                        kind: crate::store::CommentAnchorDiffLineKind::Removed,
                        old_line: Some(3),
                        new_line: None,
                    },
                ],
            )?),
            Some("ambiguous note"),
        );

        let plan = build_pull_request_feedback_plan(&repo, &metadata, &[record], &HashSet::new())?;

        assert!(plan.draft.comments.is_empty());
        assert_eq!(plan.skipped.len(), 1);
        assert_eq!(
            plan.skipped[0].reason,
            PullRequestFeedbackSkipReason::AmbiguousLineTranslation
        );
        Ok(())
    }

    /// A two-commit PR branched from `M` while `main` advanced to `M2`, which
    /// inserts three lines at the top of `src/lib.rs` and edits `l12`. GitHub
    /// diffs the PR as `merge-base(M2, head)..head`, so `M2` must not be the
    /// origin for left-side lines or for head-diff visibility.
    fn advanced_base_pull_request_fixture(
        name: &str,
    ) -> Result<(std::path::PathBuf, PullRequestMetadata, CommitId)> {
        let repo_root = temp_git_repo(name);
        let file_path = repo_root.join("src/lib.rs");
        fs::create_dir_all(file_path.parent().unwrap())?;
        let lines = (1..=30).map(|line| format!("l{line}")).collect::<Vec<_>>();
        let render = |lines: &[String]| format!("{}\n", lines.join("\n"));
        fs::write(&file_path, render(&lines))?;
        run_git(&repo_root, &["add", "."]);
        run_git(&repo_root, &["commit", "-m", "Initial main"]);
        run_git(&repo_root, &["branch", "-M", "main"]);

        run_git(&repo_root, &["switch", "-c", "feature/value"]);
        let mut first = lines.clone();
        first[27] = "l28 edited".to_string();
        fs::write(&file_path, render(&first))?;
        run_git(&repo_root, &["commit", "-am", "Edit l28"]);
        let first_sha = commit_id_at_head(&repo_root)?;
        let mut second = first.clone();
        second.drain(4..6);
        fs::write(&file_path, render(&second))?;
        run_git(&repo_root, &["commit", "-am", "Delete l5 and l6"]);
        let head_sha = commit_id_at_head(&repo_root)?;

        run_git(&repo_root, &["switch", "main"]);
        let mut advanced = ["t1", "t2", "t3"]
            .into_iter()
            .map(str::to_string)
            .chain(lines)
            .collect::<Vec<_>>();
        advanced[14] = "l12 main".to_string();
        fs::write(&file_path, render(&advanced))?;
        run_git(&repo_root, &["commit", "-am", "Advance main"]);
        let base_sha = commit_id_at_head(&repo_root)?;

        let metadata = pull_request_metadata(
            base_sha,
            head_sha.clone(),
            vec![
                (first_sha, "Edit l28"),
                (head_sha.clone(), "Delete l5 and l6"),
            ],
        );
        Ok((repo_root, metadata, head_sha))
    }

    #[test]
    fn left_side_anchor_maps_to_merge_base_when_base_branch_advanced() -> Result<()> {
        let (repo_root, metadata, deleting_commit) =
            advanced_base_pull_request_fixture("feedback_plan_left_merge_base")?;
        let repo = gix::discover(&repo_root)?;
        let record = review_record(
            "left-merge-base",
            &deleting_commit,
            Some(CommentAnchor::Diff(DiffCommentAnchor {
                revision: deleting_commit.clone(),
                path: crate::repo_path::RepoPath::new("src/lib.rs")?,
                rows: [5, 6]
                    .into_iter()
                    .map(|old_line| crate::store::DiffCommentAnchorRow {
                        kind: crate::store::CommentAnchorDiffLineKind::Removed,
                        old_line: Some(old_line),
                        new_line: None,
                    })
                    .collect(),
            })),
            Some("deleted lines note"),
        );

        let plan = build_pull_request_feedback_plan(&repo, &metadata, &[record], &HashSet::new())?;

        assert_eq!(plan.skipped, Vec::new());
        assert_eq!(plan.draft.comments.len(), 1);
        let comment = &plan.draft.comments[0];
        assert_eq!(comment.side, GitHubCommentSide::Left);
        assert_eq!(comment.start_line, Some(5));
        assert_eq!(comment.line, 6);
        Ok(())
    }

    #[test]
    fn right_side_anchor_outside_merge_base_diff_is_skipped() -> Result<()> {
        let (repo_root, metadata, head_sha) =
            advanced_base_pull_request_fixture("feedback_plan_right_merge_base")?;
        let repo = gix::discover(&repo_root)?;
        // `l12` sits at line 10 of the PR head; only `main` changed it.
        let record = review_record(
            "right-merge-base",
            &head_sha,
            Some(CommentAnchor::Source(SourceCommentAnchor {
                revision: head_sha.clone(),
                path: crate::repo_path::RepoPath::new("src/lib.rs")?,
                start_line: 9,
                end_line: 10,
            })),
            Some("line main changed"),
        );

        let plan = build_pull_request_feedback_plan(&repo, &metadata, &[record], &HashSet::new())?;

        assert!(plan.draft.comments.is_empty());
        assert_eq!(plan.skipped.len(), 1);
        assert_eq!(
            plan.skipped[0].reason,
            PullRequestFeedbackSkipReason::NotPresentInPrHeadDiff
        );
        Ok(())
    }

    struct FeedbackTestGitHubClient {
        reviews: RefCell<Vec<PostedPullRequestReview>>,
        snapshot_pr: ResolvedPullRequestRef,
        snapshot_head: CommitId,
        snapshot_threads: Vec<crate::github::GitHubPullRequestReviewThreadSnapshot>,
        other_user_review_ids: Vec<u64>,
        created: RefCell<Vec<GitHubReviewDraft>>,
        appended: RefCell<Vec<(u64, GitHubInlineComment)>>,
        submitted: RefCell<Vec<u64>>,
        dispatch_observations: RefCell<usize>,
        submit_state: PullRequestReviewState,
        append_failure_at: Option<usize>,
        delivery_state_probe_directory: Option<std::path::PathBuf>,
        ledger_lock_probe_directory: Option<std::path::PathBuf>,
        cursor_lock_probe_path: Option<std::path::PathBuf>,
    }

    impl FeedbackTestGitHubClient {
        fn new(metadata: &PullRequestMetadata, reviews: Vec<PostedPullRequestReview>) -> Self {
            Self {
                reviews: RefCell::new(reviews),
                snapshot_pr: metadata.pr.clone(),
                snapshot_head: metadata.head_sha.clone(),
                snapshot_threads: Vec::new(),
                other_user_review_ids: Vec::new(),
                created: RefCell::new(Vec::new()),
                appended: RefCell::new(Vec::new()),
                submitted: RefCell::new(Vec::new()),
                dispatch_observations: RefCell::new(0),
                submit_state: PullRequestReviewState::Commented,
                append_failure_at: None,
                delivery_state_probe_directory: None,
                ledger_lock_probe_directory: None,
                cursor_lock_probe_path: None,
            }
        }

        fn with_other_user_review_ids(mut self, other_user_review_ids: Vec<u64>) -> Self {
            self.other_user_review_ids = other_user_review_ids;
            self
        }

        fn with_submit_state(mut self, submit_state: PullRequestReviewState) -> Self {
            self.submit_state = submit_state;
            self
        }

        fn with_append_failure_at(mut self, append_failure_at: usize) -> Self {
            self.append_failure_at = Some(append_failure_at);
            self
        }

        fn with_delivery_state_probe(mut self, directory: &Path) -> Self {
            self.delivery_state_probe_directory = Some(directory.to_path_buf());
            self
        }

        fn with_ledger_lock_probe(mut self, directory: &Path) -> Self {
            self.ledger_lock_probe_directory = Some(directory.to_path_buf());
            self
        }

        fn with_cursor_lock_probe(mut self, lock_path: std::path::PathBuf) -> Self {
            self.cursor_lock_probe_path = Some(lock_path);
            self
        }

        fn with_snapshot_threads(
            mut self,
            snapshot_threads: Vec<crate::github::GitHubPullRequestReviewThreadSnapshot>,
        ) -> Self {
            self.snapshot_threads = snapshot_threads;
            self
        }

        fn assert_dispatch_preconditions(&self, operation_id: &str) -> Result<()> {
            if let Some(directory) = &self.ledger_lock_probe_directory {
                use fs2::FileExt as _;

                let lock = fs::OpenOptions::new()
                    .read(true)
                    .write(true)
                    .open(directory.join(GITHUB_DELIVERY_LEDGER_LOCK_FILE))?;
                if lock.try_lock_exclusive().is_ok() {
                    lock.unlock()?;
                    anyhow::bail!(
                        "GitHub delivery ledger lock was released before remote dispatch"
                    );
                }
            }
            if let Some(directory) = &self.delivery_state_probe_directory {
                let raw = fs::read_to_string(directory.join(GITHUB_DELIVERY_LEDGER_FILE))?;
                let ledger = serde_json::from_str::<GitHubDeliveryLedger>(&raw)?;
                let Some(operation) = ledger
                    .active_operations()
                    .iter()
                    .find(|operation| operation.id.to_string() == operation_id)
                else {
                    anyhow::bail!(
                        "remote dispatch for {operation_id} occurred before its intent was persisted"
                    );
                };
                if operation.status != GitHubDeliveryIntentStatus::InFlight {
                    anyhow::bail!(
                        "remote dispatch for {operation_id} observed {:?}, expected InFlight",
                        operation.status
                    );
                }
            }
            *self.dispatch_observations.borrow_mut() += 1;
            Ok(())
        }

        fn assert_cursor_guard_released(&self) -> Result<()> {
            let Some(lock_path) = &self.cursor_lock_probe_path else {
                return Ok(());
            };
            use fs2::FileExt as _;

            let lock = fs::OpenOptions::new()
                .create(true)
                .truncate(false)
                .read(true)
                .write(true)
                .open(lock_path)?;
            lock.try_lock_exclusive().map_err(|_error| {
                anyhow!("feedback cursor guard remained held during remote call")
            })?;
            lock.unlock()?;
            Ok(())
        }
    }

    impl GitHubClient for FeedbackTestGitHubClient {
        fn resolve_pull_request(
            &self,
            _pr: &ResolvedPullRequestRef,
        ) -> Result<PullRequestMetadata> {
            anyhow::bail!("not used in feedback tests")
        }

        fn create_pending_pull_request_review(
            &self,
            _pr: &ResolvedPullRequestRef,
            _head_sha: &CommitId,
            draft: &GitHubReviewDraft,
        ) -> Result<PostedPullRequestReview> {
            let Some(GitHubDeliveryMarker::CreatePendingReview { operation_id, .. }) =
                parse_trueflow_delivery_marker(&draft.body)?
            else {
                anyhow::bail!("create dispatch did not receive a durable delivery marker");
            };
            self.assert_dispatch_preconditions(&operation_id)?;
            self.assert_cursor_guard_released()?;
            self.created.borrow_mut().push(draft.clone());
            let mut review = posted_review(99, PullRequestReviewState::Pending, &draft.body);
            review.body = draft.body.clone();
            self.reviews.borrow_mut().push(review.clone());
            Ok(review)
        }

        fn add_comment_to_pending_pull_request_review(
            &self,
            _pr: &ResolvedPullRequestRef,
            review: &PostedPullRequestReview,
            comment: &GitHubInlineComment,
            operation_id: &str,
        ) -> Result<crate::github::PostedPullRequestReviewThread> {
            self.assert_dispatch_preconditions(operation_id)?;
            self.assert_cursor_guard_released()?;
            let append_index = self.appended.borrow().len() + 1;
            if self.append_failure_at == Some(append_index) {
                anyhow::bail!("injected append failure at {append_index}");
            }
            self.appended
                .borrow_mut()
                .push((review.id, comment.clone()));
            Ok(crate::github::PostedPullRequestReviewThread {
                operation_id: operation_id.to_string(),
                thread_id: format!("THREAD_{append_index}"),
            })
        }

        fn update_pending_pull_request_review_body(
            &self,
            _pr: &ResolvedPullRequestRef,
            review_id: u64,
            body: &str,
        ) -> Result<PostedPullRequestReview> {
            let mut reviews = self.reviews.borrow_mut();
            let review = reviews
                .iter_mut()
                .find(|review| review.id == review_id)
                .ok_or_else(|| anyhow!("pending review {review_id} does not exist"))?;
            review.body = body.to_string();
            Ok(review.clone())
        }

        fn pull_request_delivery_snapshot(
            &self,
            pr: &ResolvedPullRequestRef,
        ) -> Result<crate::github::GitHubPullRequestDeliverySnapshot> {
            if pr != &self.snapshot_pr {
                anyhow::bail!("unexpected pull request snapshot request for {pr}");
            }
            self.assert_cursor_guard_released()?;
            Ok(crate::github::GitHubPullRequestDeliverySnapshot {
                pr: self.snapshot_pr.clone(),
                head_sha: self.snapshot_head.clone(),
                reviews: self
                    .reviews
                    .borrow()
                    .iter()
                    .map(|review| crate::github::GitHubPullRequestReviewSnapshot {
                        node_id: review.node_id.clone().unwrap_or_default(),
                        database_id: Some(review.id),
                        state: review.state,
                        head_sha: Some(self.snapshot_head.clone()),
                        body: review.body.clone(),
                        html_url: review.html_url.clone(),
                        viewer_did_author: !self.other_user_review_ids.contains(&review.id),
                    })
                    .collect(),
                threads: self.snapshot_threads.clone(),
            })
        }
        fn submit_pending_pull_request_review(
            &self,
            _pr: &ResolvedPullRequestRef,
            review_id: u64,
        ) -> Result<PostedPullRequestReview> {
            self.submitted.borrow_mut().push(review_id);
            let mut reviews = self.reviews.borrow_mut();
            let review = reviews
                .iter_mut()
                .find(|review| review.id == review_id)
                .ok_or_else(|| anyhow!("pending review {review_id} does not exist"))?;
            review.state = self.submit_state;
            Ok(review.clone())
        }

        fn pull_request_review_status(
            &self,
            _pr: &ResolvedPullRequestRef,
            review_id: u64,
        ) -> Result<Option<PostedPullRequestReview>> {
            Ok(self
                .reviews
                .borrow()
                .iter()
                .find(|review| review.id == review_id)
                .cloned())
        }
    }

    fn persist_pending_review(
        store: &FileStore,
        metadata: &PullRequestMetadata,
        head_sha: &CommitId,
        record_ids: &[&str],
    ) -> Result<PostedPullRequestReview> {
        let create_operation_id = GitHubDeliveryOperationId::new();
        let body = materialize_pending_review_delivery_body(
            TRUEFLOW_PENDING_REVIEW_MARKER,
            &create_operation_id.to_string(),
            head_sha,
        )?;
        let pending = posted_review(17, PullRequestReviewState::Pending, &body);
        let ids = if record_ids.is_empty() {
            vec!["__fixture_pending_record__"]
        } else {
            record_ids.to_vec()
        };
        let comments = ids
            .into_iter()
            .map(|record_id| {
                Ok(GitHubDeliveryComment {
                    record_id: record_id.to_string(),
                    operation_id: GitHubDeliveryOperationId::new(),
                    comment: GitHubInlineComment {
                        path: crate::repo_path::RepoPath::new("src/lib.rs")?,
                        line: 1,
                        side: GitHubCommentSide::Right,
                        start_line: None,
                        start_side: None,
                        body: "fixture comment".to_string(),
                    },
                })
            })
            .collect::<Result<Vec<_>>>()?;
        let receipts = comments
            .iter()
            .map(|comment| GitHubDeliveryCommentReceipt {
                record_id: comment.record_id.clone(),
                operation_id: comment.operation_id,
                thread_node_id: None,
                comment_node_id: None,
            })
            .collect();
        let operation = GitHubDeliveryOperation::prepared(
            create_operation_id,
            GitHubDeliveryIntent::CreatePendingReview {
                pr: metadata.pr.clone(),
                head_sha: head_sha.clone(),
                review_body: body,
                comments,
            },
        );
        let mut session = GitHubDeliveryLedgerStore::for_directory(store.trueflow_dir()).lock()?;
        session.ledger_mut().prepare(operation.clone())?;
        session
            .ledger_mut()
            .transition_to_in_flight(&operation.id)?;
        session.ledger_mut().accept_create(
            &operation.id,
            GitHubDeliveryPendingReviewReceipt {
                review_id: pending.id,
                review_node_id: pending.node_id.clone().unwrap_or_default(),
                html_url: pending.html_url.clone(),
                comments: receipts,
            },
        )?;
        session.save()?;
        Ok(pending)
    }

    fn persist_in_flight_append(
        store: &FileStore,
        metadata: &PullRequestMetadata,
        pending: &PostedPullRequestReview,
        record_id: &str,
    ) -> Result<()> {
        let operation_id = GitHubDeliveryOperationId::new();
        let comment = GitHubDeliveryComment {
            record_id: record_id.to_string(),
            operation_id,
            comment: GitHubInlineComment {
                path: crate::repo_path::RepoPath::new("src/lib.rs")?,
                line: 1,
                side: GitHubCommentSide::Right,
                start_line: None,
                start_side: None,
                body: materialize_review_thread_delivery_body(
                    "in-flight fixture comment",
                    &operation_id.to_string(),
                )?,
            },
        };
        let operation = GitHubDeliveryOperation::prepared(
            operation_id,
            GitHubDeliveryIntent::AppendReviewThread {
                pr: metadata.pr.clone(),
                head_sha: metadata.head_sha.clone(),
                review_id: pending.id,
                review_node_id: pending
                    .node_id
                    .clone()
                    .ok_or_else(|| anyhow!("fixture pending review must have a node ID"))?,
                review_url: pending.html_url.clone(),
                comment,
            },
        );
        let mut session = GitHubDeliveryLedgerStore::for_directory(store.trueflow_dir()).lock()?;
        session.ledger_mut().prepare(operation.clone())?;
        session.save()?;
        session
            .ledger_mut()
            .transition_to_in_flight(&operation.id)?;
        session.save()
    }

    fn persist_in_flight_create(
        store: &FileStore,
        metadata: &PullRequestMetadata,
        record_id: &str,
    ) -> Result<(GitHubDeliveryOperation, PostedPullRequestReview)> {
        let operation_id = GitHubDeliveryOperationId::new();
        let comment_operation_id = GitHubDeliveryOperationId::new();
        let comment = GitHubDeliveryComment {
            record_id: record_id.to_string(),
            operation_id: comment_operation_id,
            comment: GitHubInlineComment {
                path: crate::repo_path::RepoPath::new("src/lib.rs")?,
                line: 1,
                side: GitHubCommentSide::Right,
                start_line: None,
                start_side: None,
                body: materialize_review_thread_delivery_body(
                    "in-flight create fixture comment",
                    &comment_operation_id.to_string(),
                )?,
            },
        };
        let review_body = materialize_pending_review_delivery_body(
            TRUEFLOW_PENDING_REVIEW_MARKER,
            &operation_id.to_string(),
            &metadata.head_sha,
        )?;
        let operation = GitHubDeliveryOperation::prepared(
            operation_id,
            GitHubDeliveryIntent::CreatePendingReview {
                pr: metadata.pr.clone(),
                head_sha: metadata.head_sha.clone(),
                review_body: review_body.clone(),
                comments: vec![comment],
            },
        );
        let mut session = GitHubDeliveryLedgerStore::for_directory(store.trueflow_dir()).lock()?;
        session.ledger_mut().prepare(operation.clone())?;
        session.save()?;
        session
            .ledger_mut()
            .transition_to_in_flight(&operation.id)?;
        session.save()?;
        let mut review = posted_review(31, PullRequestReviewState::Pending, &review_body);
        review.body = review_body;
        Ok((operation, review))
    }

    fn persist_prepared_append(
        store: &FileStore,
        metadata: &PullRequestMetadata,
        pending: &PostedPullRequestReview,
        record_id: &str,
    ) -> Result<GitHubDeliveryOperationId> {
        let operation_id = GitHubDeliveryOperationId::new();
        let comment = GitHubDeliveryComment {
            record_id: record_id.to_string(),
            operation_id,
            comment: GitHubInlineComment {
                path: crate::repo_path::RepoPath::new("src/lib.rs")?,
                line: 1,
                side: GitHubCommentSide::Right,
                start_line: None,
                start_side: None,
                body: materialize_review_thread_delivery_body(
                    "prepared fixture comment",
                    &operation_id.to_string(),
                )?,
            },
        };
        let operation = GitHubDeliveryOperation::prepared(
            operation_id,
            GitHubDeliveryIntent::AppendReviewThread {
                pr: metadata.pr.clone(),
                head_sha: metadata.head_sha.clone(),
                review_id: pending.id,
                review_node_id: pending
                    .node_id
                    .clone()
                    .ok_or_else(|| anyhow!("fixture pending review must have a node ID"))?,
                review_url: pending.html_url.clone(),
                comment,
            },
        );
        let mut session = GitHubDeliveryLedgerStore::for_directory(store.trueflow_dir()).lock()?;
        session.ledger_mut().prepare(operation)?;
        session.save()?;
        Ok(operation_id)
    }

    fn delivery_ledger_snapshot(store: &FileStore) -> Result<GitHubDeliveryLedger> {
        Ok(
            GitHubDeliveryLedgerStore::for_directory(store.trueflow_dir())
                .lock()?
                .ledger()
                .clone(),
        )
    }

    fn posted_review(
        id: u64,
        state: PullRequestReviewState,
        body: &str,
    ) -> PostedPullRequestReview {
        PostedPullRequestReview {
            id,
            html_url: format!("https://example.test/review/{id}"),
            state,
            body: body.to_string(),
            node_id: Some(format!("R_{id}")),
        }
    }

    fn prepared_review(metadata: PullRequestMetadata) -> PreparedPullRequestReview {
        PreparedPullRequestReview {
            remote: GitRemote {
                name: "origin".to_string(),
                fetch_url: "git@github.com:jmqd/trueflow.git".to_string(),
                host: metadata.pr.host.clone(),
                owner: metadata.pr.owner.clone(),
                repo: metadata.pr.repo.clone(),
            },
            metadata,
        }
    }

    fn source_anchor(
        metadata: &PullRequestMetadata,
        start_line: u32,
        end_line: u32,
    ) -> Result<CommentAnchor> {
        Ok(CommentAnchor::Source(SourceCommentAnchor {
            revision: metadata.head_sha.clone(),
            path: crate::repo_path::RepoPath::new("src/lib.rs")?,
            start_line,
            end_line,
        }))
    }

    fn diff_anchor(
        metadata: &PullRequestMetadata,
        rows: Vec<crate::store::DiffCommentAnchorRow>,
    ) -> Result<CommentAnchor> {
        Ok(CommentAnchor::Diff(DiffCommentAnchor {
            revision: metadata.head_sha.clone(),
            path: crate::repo_path::RepoPath::new("src/lib.rs")?,
            rows,
        }))
    }

    fn commit_id_at_head(repo_root: &std::path::Path) -> Result<CommitId> {
        CommitId::new(run_git_stdout(repo_root, &["rev-parse", "HEAD"]).trim())
    }

    fn pull_request_metadata(
        base_sha: CommitId,
        head_sha: CommitId,
        commits: Vec<(CommitId, &str)>,
    ) -> PullRequestMetadata {
        PullRequestMetadata {
            pr: ResolvedPullRequestRef {
                host: "github.com".to_string(),
                owner: "jmqd".to_string(),
                repo: "trueflow".to_string(),
                number: 11,
            },
            title: "Update value".to_string(),
            base_ref: "main".to_string(),
            base_sha,
            head_ref: "feature/value".to_string(),
            head_sha,
            commits: commits
                .into_iter()
                .map(|(sha, summary)| crate::github::PullRequestCommit {
                    sha,
                    summary: summary.to_string(),
                })
                .collect(),
        }
    }

    fn single_commit_pull_request_fixture(
        name: &str,
    ) -> Result<(std::path::PathBuf, PullRequestMetadata)> {
        pull_request_fixture_with_file_contents(
            name,
            "pub fn value() -> u32 { 1 }\n",
            "pub fn value() -> u32 { 2 }\n",
        )
    }

    fn pull_request_fixture_with_file_contents(
        name: &str,
        base_contents: &str,
        head_contents: &str,
    ) -> Result<(std::path::PathBuf, PullRequestMetadata)> {
        let repo_root = temp_git_repo(name);
        let file_path = repo_root.join("src/lib.rs");
        fs::create_dir_all(file_path.parent().unwrap())?;
        fs::write(&file_path, base_contents)?;
        run_git(&repo_root, &["add", "."]);
        run_git(&repo_root, &["commit", "-m", "Initial main"]);
        run_git(&repo_root, &["branch", "-M", "main"]);
        let base_sha = run_git_stdout(&repo_root, &["rev-parse", "HEAD"])
            .trim()
            .to_string();

        fs::write(&file_path, head_contents)?;
        run_git(&repo_root, &["add", "."]);
        run_git(&repo_root, &["commit", "-m", "Update value"]);
        let head_sha = run_git_stdout(&repo_root, &["rev-parse", "HEAD"])
            .trim()
            .to_string();

        Ok((
            repo_root,
            PullRequestMetadata {
                pr: ResolvedPullRequestRef {
                    host: "github.com".to_string(),
                    owner: "jmqd".to_string(),
                    repo: "trueflow".to_string(),
                    number: 11,
                },
                title: "Update value".to_string(),
                base_ref: "main".to_string(),
                base_sha: CommitId::new(base_sha)?,
                head_ref: "feature/value".to_string(),
                head_sha: CommitId::new(&head_sha)?,
                commits: vec![crate::github::PullRequestCommit {
                    sha: CommitId::new(head_sha)?,
                    summary: "Update value".to_string(),
                }],
            },
        ))
    }

    fn review_record(
        id: &str,
        revision: &CommitId,
        comment_anchor: Option<CommentAnchor>,
        note: Option<&str>,
    ) -> Record {
        Record {
            id: id.to_string(),
            version: crate::store::CURRENT_VERSION,
            target: ReviewTargetRef::Block {
                hash: TreeHash::from_content(id),
            },
            check: ReviewCheck::review(),
            verdict: crate::store::Verdict::Comment,
            identity: Identity::Email {
                email: "dev@example.com".to_string(),
            },
            repo_ref: RepoRef::Vcs {
                system: VcsSystem::Git,
                revision: revision.clone(),
            },
            block_state: BlockState::Committed,
            timestamp: 1,
            path_hint: Some(crate::repo_path::RepoPath::new("src/lib.rs").unwrap()),
            line_hint: Some(0),
            note: note.map(str::to_string),
            comment_scope: None,
            comment_context: None,
            comment_anchor,
            declaration_locator: None,
            declaration_deletion: None,
            block_deletion: None,
            tags: None,
            attestations: None,
        }
    }

    #[test]
    fn build_pull_request_feedback_plan_stages_deleted_block_with_base_repo_ref() -> Result<()> {
        let (repo_root, metadata) = pull_request_fixture_with_file_contents(
            "pr_feedback_deleted_block_base_repo_ref",
            "pub fn removed() -> u32 { 1 }\npub fn kept() -> u32 { 2 }\n",
            "pub fn kept() -> u32 { 2 }\n",
        )?;
        let repo = gix::discover(&repo_root)?;
        let mut record = review_record(
            "deleted-block-comment",
            &metadata.base_sha,
            Some(diff_anchor(
                &metadata,
                vec![crate::store::DiffCommentAnchorRow {
                    kind: crate::store::CommentAnchorDiffLineKind::Removed,
                    old_line: Some(1),
                    new_line: None,
                }],
            )?),
            Some("why remove this?"),
        );
        record.block_deletion = Some(crate::store::BlockDeletion {
            head_revision: metadata.head_sha.clone(),
        });

        let plan = build_pull_request_feedback_plan(
            &repo,
            &metadata,
            std::slice::from_ref(&record),
            &HashSet::new(),
        )?;
        assert_eq!(plan.draft.comments.len(), 1);
        assert_eq!(plan.draft.comments[0].side, GitHubCommentSide::Left);
        assert_eq!(plan.draft.comments[0].line, 1);
        assert_eq!(plan.draft.comments[0].body, "why remove this?");
        Ok(())
    }
}
