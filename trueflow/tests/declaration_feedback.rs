use std::cell::Cell;
use std::collections::HashSet;
use std::path::Path;

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use trueflow::analysis::Language;
use trueflow::commands::feedback::{
    build_pull_request_feedback_plan, feedback_entries_to_json_values, feedback_entries_to_xml,
};
use trueflow::commands::review::ResolvedReviewQuery;
use trueflow::commands::tui::declaration::{
    DeclarationAppRuntime, DeclarationRecordAppender, DeclarationReviewActionKind,
    prepare_declaration_launch,
};
use trueflow::config::BlockFilters;
use trueflow::declaration::capture::{CaptureBatch, capture_declaration_sources};
use trueflow::declaration::diff::diff_declarations;
use trueflow::declaration::snapshot::{SnapshotId, SourceSnapshot};
use trueflow::declaration::{
    DeclarationNode, DeclarationProjectionHash, SourceComponentRole, project_source,
};
use trueflow::feedback_export::{
    DeclarationFeedbackSource, FeedbackContextResolver, FeedbackEntry, FeedbackEntryKind,
    FeedbackQuery, FeedbackSinceFilter, RepoFeedbackContextResolver, ResolvedFeedbackContext,
    collect_feedback_entries, resolve_declaration_feedback,
};
use trueflow::github::{
    GitHubCommentSide, PullRequestCommit, PullRequestMetadata, ResolvedPullRequestRef,
};
use trueflow::hashing::BytesHash;
use trueflow::repo_path::RepoPath;
use trueflow::scanner::ScanOptions;
use trueflow::store::{
    BlockState, CommentAnchor, CommitId, DeclarationAnchorRange, DeclarationCommentAnchor,
    DeclarationRecordLocator, Identity, Record, RepoRef, ReviewCheck, ReviewTargetRef,
    ReviewedDeclarationSnapshot, TreeHash, VcsSystem, Verdict,
};
use trueflow::targets::{
    ReviewContentSource, ReviewDiffSelection, ReviewDiffTarget, ReviewPathSelection,
};
use trueflow::vcs::ChangedPath;
use trueflow_test_support::{
    FeedbackScenario, TestRepo, ordinary_block_coverage_record_ids, run_git_output,
};

const PATH: &str = "src/lib.rs";
const BODY_SENTINEL: &str = "EXECUTABLE BODY SENTINEL MUST NEVER EXPORT";
const DECLARATION_SOURCE: &str = r#"/// Converts one value.
pub fn convert(value: u8) -> u8 {
    let hidden = "EXECUTABLE BODY SENTINEL MUST NEVER EXPORT";
    value
}
"#;

type TestResult = Result<()>;

#[derive(Clone, Copy)]
enum AnchorSelection {
    Signature,
    DocumentationAndSignature,
}

struct PullRequestFixture {
    repo: TestRepo,
    metadata: PullRequestMetadata,
    revisions: Vec<CommitId>,
}

fn commit_id(repo: &TestRepo, revision: &str) -> Result<CommitId> {
    CommitId::new(run_git_output(&repo.path, &["rev-parse", revision])?)
}

fn revision_query(revision: CommitId) -> ResolvedReviewQuery {
    ResolvedReviewQuery {
        filters: BlockFilters::default(),
        scan_options: ScanOptions::default(),
        content_source: ReviewContentSource::Revision(revision.clone()),
        path_selection: ReviewPathSelection::All,
        diff_selection: ReviewDiffSelection::Targets(vec![ReviewDiffTarget::Revision(revision)]),
    }
}

fn captured_declaration(
    repo: &TestRepo,
    revision: &CommitId,
) -> Result<(SourceSnapshot, DeclarationNode)> {
    let batches = capture_declaration_sources(&repo.path, &revision_query(revision.clone()))?;
    let batch = match batches.as_slice() {
        [batch] => batch,
        other => bail!("expected one captured revision batch, got {}", other.len()),
    };

    declaration_from_batch(batch, "convert")
}

fn declaration_from_batch(
    batch: &CaptureBatch,
    name: &str,
) -> Result<(SourceSnapshot, DeclarationNode)> {
    let diff = diff_declarations(&batch.pairs)?;
    let declaration = diff
        .units
        .iter()
        .filter_map(|unit| unit.head.as_ref())
        .find(|declaration| declaration.name == name)
        .with_context(|| format!("missing projected declaration {name}"))?
        .clone();
    let snapshot_id = diff
        .units
        .iter()
        .find(|unit| {
            unit.head
                .as_ref()
                .is_some_and(|head| head.id == declaration.id)
        })
        .and_then(|unit| unit.head_snapshot_id.as_ref())
        .context("projected declaration must retain its exact head snapshot")?;
    let snapshot = batch
        .pairs
        .iter()
        .filter_map(|pair| pair.head.as_ref())
        .find(|snapshot| &snapshot.id == snapshot_id)
        .context("captured batch must contain the declaration source snapshot")?
        .clone();

    Ok((snapshot, declaration))
}

fn projected_snapshot(
    id: &str,
    path: &str,
    source: &str,
) -> Result<(SourceSnapshot, DeclarationNode)> {
    let snapshot =
        SourceSnapshot::new(SnapshotId::new(id), Path::new(path), Language::Rust, source);
    let declaration = project_source(Path::new(path), Language::Rust, source)?
        .declarations()
        .iter()
        .find(|declaration| declaration.name == "convert")
        .context("fixture must project convert")?
        .clone();

    Ok((snapshot, declaration))
}

fn reviewed_snapshot(snapshot: &SourceSnapshot) -> ReviewedDeclarationSnapshot {
    ReviewedDeclarationSnapshot {
        snapshot_id: snapshot.id.as_str().to_string(),
        content_hash: snapshot.bytes_hash().clone(),
    }
}

fn selected_ranges(
    snapshot: &SourceSnapshot,
    declaration: &DeclarationNode,
    selection: AnchorSelection,
) -> Result<Vec<DeclarationAnchorRange>> {
    let roles: &[SourceComponentRole] = match selection {
        AnchorSelection::Signature => &[SourceComponentRole::Signature],
        AnchorSelection::DocumentationAndSignature => &[
            SourceComponentRole::Documentation,
            SourceComponentRole::Signature,
        ],
    };

    roles
        .iter()
        .map(|role| {
            let component = declaration
                .components
                .iter()
                .find(|component| component.role == *role)
                .with_context(|| format!("fixture declaration must have a {role:?} component"))?;
            let exact_text = snapshot
                .source()
                .get(component.source_range.clone())
                .context("component range must be an exact source slice")?;

            Ok(DeclarationAnchorRange {
                start_byte: component.source_range.start,
                end_byte: component.source_range.end,
                exact_text: exact_text.to_string(),
            })
        })
        .collect()
}

fn declaration_record(
    id: &str,
    revision: &CommitId,
    snapshot: &SourceSnapshot,
    declaration: &DeclarationNode,
    selection: AnchorSelection,
    note: &str,
) -> Result<Record> {
    let reviewed_snapshot = reviewed_snapshot(snapshot);
    let mut record = Record::new(
        ReviewTargetRef::Declaration {
            hash: declaration.projection_hash.clone(),
        },
        ReviewCheck::declaration(),
        Verdict::Comment,
        Identity::Email {
            email: "reviewer@example.com".to_string(),
        },
        RepoRef::Vcs {
            system: VcsSystem::Git,
            revision: revision.clone(),
        },
        BlockState::Committed,
    );
    record.id = id.to_string();
    record.timestamp = 1_700_000_000;
    record.note = Some(note.to_string());
    record.comment_context = Some("relationship: used by crate::caller".to_string());
    record.declaration_locator = Some(DeclarationRecordLocator {
        path: RepoPath::new(
            snapshot
                .path
                .to_str()
                .context("fixture snapshot path must be UTF-8")?,
        )?,
        declaration_key: declaration.key.clone(),
        source_ordinal: declaration.source_ordinal,
        source_span: declaration.source_span.clone(),
        reviewed_snapshot: reviewed_snapshot.clone(),
        projection_hash: declaration.projection_hash.clone(),
    });
    record.comment_anchor = Some(CommentAnchor::Declaration(DeclarationCommentAnchor {
        reviewed_snapshot,
        projection_hash: declaration.projection_hash.clone(),
        source_len_bytes: snapshot.source().len(),
        ranges: selected_ranges(snapshot, declaration, selection)?,
    }));
    record.validate()?;
    Ok(record)
}

fn declaration_anchor_mut(record: &mut Record) -> Result<&mut DeclarationCommentAnchor> {
    match record.comment_anchor.as_mut() {
        Some(CommentAnchor::Declaration(anchor)) => Ok(anchor),
        other => bail!("expected declaration anchor, got {other:?}"),
    }
}

fn locator_mut(record: &mut Record) -> Result<&mut DeclarationRecordLocator> {
    record
        .declaration_locator
        .as_mut()
        .context("expected declaration locator")
}

fn declaration_json_entry<'a>(entries: &'a [Value], id: &str) -> Result<&'a Value> {
    entries
        .iter()
        .find(|entry| {
            entry["reviews"]
                .as_array()
                .is_some_and(|reviews| reviews.iter().any(|review| review["id"] == id))
        })
        .with_context(|| format!("missing exported entry for {id}"))
}

#[test]
fn declaration_comment_json_and_xml_retain_exact_semantic_surface_without_body() -> TestResult {
    let (snapshot, declaration) = projected_snapshot("source:exported", PATH, DECLARATION_SOURCE)?;
    let revision = CommitId::new("0123456789abcdef")?;
    let record = declaration_record(
        "declaration-comment",
        &revision,
        &snapshot,
        &declaration,
        AnchorSelection::DocumentationAndSignature,
        "please clarify the public contract",
    )?;
    let expected_ranges = match record.comment_anchor.as_ref() {
        Some(CommentAnchor::Declaration(anchor)) => serde_json::to_value(&anchor.ranges)?,
        _ => bail!("fixture record lost its declaration anchor"),
    };
    let resolved = resolve_declaration_feedback(
        &record,
        &[DeclarationFeedbackSource::from_snapshot(snapshot)?],
    )?
    .context("exact declaration feedback must resolve before export")?;
    let entry = FeedbackEntry {
        kind: FeedbackEntryKind::Declaration,
        file_path: PATH.to_string(),
        block: None,
        declaration: Some(resolved),
        reviews: vec![record],
        latest_verdict: "comment".to_string(),
    };

    let entries = feedback_entries_to_json_values(std::slice::from_ref(&entry));
    let entry_json = declaration_json_entry(&entries, "declaration-comment")?;
    assert_eq!(
        entry_json["target"],
        json!({
            "kind": "declaration",
            "semantic_key": declaration.key.as_str(),
        })
    );
    assert_eq!(entry_json["declaration"]["path"], PATH);
    assert_eq!(entry_json["declaration"]["ranges"], expected_ranges);
    assert_eq!(
        entry_json["declaration"]["projection_text"],
        declaration.projection_text
    );
    assert_eq!(
        entry_json["declaration"]["context"],
        "relationship: used by crate::caller"
    );
    let json_text = serde_json::to_string(entry_json)?;
    assert!(!json_text.contains(BODY_SENTINEL));

    let xml = feedback_entries_to_xml(std::slice::from_ref(&entry))?;
    assert!(xml.contains("target_kind=\"declaration\""));
    assert!(xml.contains(&format!("semantic_key=\"{}\"", declaration.key.as_str())));
    assert!(xml.contains("path=\"src/lib.rs\""));

    for range in expected_ranges
        .as_array()
        .context("expected serialized declaration ranges")?
    {
        assert!(xml.contains(&format!(
            "start_byte=\"{}\" end_byte=\"{}\"",
            range["start_byte"], range["end_byte"]
        )));
        assert!(
            xml.contains(
                range["exact_text"]
                    .as_str()
                    .context("range exact_text must be a string")?
            )
        );
    }

    assert!(xml.contains(&declaration.projection_text));
    assert!(xml.contains("relationship: used by crate::caller"));
    assert!(!xml.contains(BODY_SENTINEL));
    Ok(())
}

#[test]
fn declaration_resolution_requires_exact_snapshot_hash_path_and_valid_anchor() -> TestResult {
    let (snapshot, declaration) = projected_snapshot("source:captured", PATH, DECLARATION_SOURCE)?;
    let revision = CommitId::new("0123456789abcdef")?;
    let record = declaration_record(
        "exact-resolution",
        &revision,
        &snapshot,
        &declaration,
        AnchorSelection::Signature,
        "exactly anchored note",
    )?;
    let source = DeclarationFeedbackSource::from_snapshot(snapshot.clone())?;
    let resolved = resolve_declaration_feedback(&record, std::slice::from_ref(&source))?
        .context("an exact declaration locator and anchor must resolve")?;
    assert_eq!(resolved.path, RepoPath::new(PATH)?);
    assert_eq!(resolved.semantic_key, declaration.key);
    assert_eq!(resolved.projection_text, declaration.projection_text);
    assert_eq!(
        resolved.context.as_deref(),
        Some("relationship: used by crate::caller")
    );

    let mut wrong_snapshot = record.clone();
    locator_mut(&mut wrong_snapshot)?
        .reviewed_snapshot
        .snapshot_id = "source:not-captured".to_string();
    declaration_anchor_mut(&mut wrong_snapshot)?
        .reviewed_snapshot
        .snapshot_id = "source:not-captured".to_string();

    let other_hash = DeclarationProjectionHash::new(
        "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
    );
    let mut wrong_hash = record.clone();
    wrong_hash.target = ReviewTargetRef::Declaration {
        hash: other_hash.clone(),
    };
    locator_mut(&mut wrong_hash)?.projection_hash = other_hash.clone();
    declaration_anchor_mut(&mut wrong_hash)?.projection_hash = other_hash;

    let mut wrong_path = record.clone();
    locator_mut(&mut wrong_path)?.path = RepoPath::new("src/current_name.rs")?;

    for (case, candidate) in [
        ("snapshot identity", wrong_snapshot),
        ("projection hash", wrong_hash),
        ("persisted path", wrong_path),
    ] {
        assert!(
            resolve_declaration_feedback(&candidate, std::slice::from_ref(&source))?.is_none(),
            "resolver accepted the wrong {case}"
        );
    }

    let mut out_of_bounds = record;
    let source_len = snapshot.source().len();
    declaration_anchor_mut(&mut out_of_bounds)?.ranges = vec![DeclarationAnchorRange {
        start_byte: source_len,
        end_byte: source_len + 1,
        exact_text: "x".to_string(),
    }];
    assert!(
        resolve_declaration_feedback(&out_of_bounds, &[source]).is_err(),
        "an out-of-bounds persisted anchor must fail closed"
    );

    Ok(())
}

#[test]
fn declaration_resolution_does_not_fall_back_to_ambiguous_equal_projections() -> TestResult {
    let (captured, declaration) = projected_snapshot("source:captured", PATH, DECLARATION_SOURCE)?;
    let revision = CommitId::new("0123456789abcdef")?;
    let mut record = declaration_record(
        "ambiguous-projection",
        &revision,
        &captured,
        &declaration,
        AnchorSelection::Signature,
        "do not bind by name",
    )?;
    locator_mut(&mut record)?.reviewed_snapshot.snapshot_id = "source:missing".to_string();
    declaration_anchor_mut(&mut record)?
        .reviewed_snapshot
        .snapshot_id = "source:missing".to_string();

    let (first, first_declaration) = projected_snapshot("source:first", PATH, DECLARATION_SOURCE)?;
    let (second, second_declaration) =
        projected_snapshot("source:second", PATH, DECLARATION_SOURCE)?;
    assert_eq!(first_declaration.key, second_declaration.key);
    assert_eq!(
        first_declaration.projection_hash, second_declaration.projection_hash,
        "fixture must contain equal projections"
    );
    let candidates = [
        DeclarationFeedbackSource::from_snapshot(first)?,
        DeclarationFeedbackSource::from_snapshot(second)?,
    ];

    assert!(
        resolve_declaration_feedback(&record, &candidates)?.is_none(),
        "equal current projections must not replace the missing captured source identity"
    );

    Ok(())
}

struct CountingOrdinaryResolver {
    calls: Cell<usize>,
}

impl FeedbackContextResolver for CountingOrdinaryResolver {
    fn resolve_context(&mut self, _record: &Record) -> Result<ResolvedFeedbackContext> {
        self.calls.set(self.calls.get() + 1);
        bail!("the ordinary block resolver must not receive declaration records")
    }
}

#[test]
fn ordinary_feedback_export_retains_unresolved_declaration_while_ordinary_coverage_skips_it()
-> TestResult {
    let (snapshot, declaration) =
        projected_snapshot("source:ordinary-skip", PATH, DECLARATION_SOURCE)?;
    let record = declaration_record(
        "declaration-only",
        &CommitId::new("0123456789abcdef")?,
        &snapshot,
        &declaration,
        AnchorSelection::Signature,
        "dedicated path only",
    )?;
    let mut resolver = CountingOrdinaryResolver {
        calls: Cell::new(0),
    };
    let entries = collect_feedback_entries(
        std::slice::from_ref(&record),
        &FeedbackSinceFilter::All,
        &FeedbackQuery {
            filters: BlockFilters::default(),
            explicit_selection: None,
            changed_selection: None,
            allowed_revisions: None,
            include_approved: true,
        },
        &mut resolver,
    )?;

    let [entry] = entries.as_slice() else {
        bail!(
            "expected one unresolved declaration feedback entry, got {}",
            entries.len()
        );
    };

    let resolution_error = match &entry.kind {
        FeedbackEntryKind::DeclarationResolutionFailed { reason } => reason,
        other => bail!("expected a declaration resolution failure, got {other:?}"),
    };
    assert!(!resolution_error.trim().is_empty());
    assert!(entry.declaration.is_none());
    assert!(entry.block.is_none());
    assert_eq!(entry.reviews.len(), 1);
    assert_eq!(
        serde_json::to_value(&entry.reviews[0])?,
        serde_json::to_value(&record)?,
        "the unresolved entry must retain the original review record"
    );

    let rendered = feedback_entries_to_json_values(&entries);

    let [rendered] = rendered.as_slice() else {
        bail!(
            "expected one rendered feedback entry, got {}",
            rendered.len()
        );
    };

    assert_eq!(rendered["target"]["kind"], "declaration");
    assert!(
        rendered["resolution_error"]
            .as_str()
            .is_some_and(|reason| !reason.trim().is_empty()),
        "rendered unresolved declarations must explain the resolution failure"
    );
    assert_eq!(resolver.calls.get(), 0);

    let colliding_hash = TreeHash::parse(declaration.projection_hash.as_str())?;
    // Control: an ordinary approval of the same hash must link, so an empty
    // result cannot come from the hashes failing to collide.
    let mut block_approval = record.clone();
    block_approval.id = "block-approval".to_string();
    block_approval.target = ReviewTargetRef::Block {
        hash: colliding_hash.clone(),
    };
    block_approval.check = ReviewCheck::review();
    block_approval.verdict = Verdict::Approved;
    block_approval.declaration_locator = None;
    block_approval.comment_anchor = None;
    assert_eq!(
        ordinary_block_coverage_record_ids(colliding_hash, vec![record, block_approval])?,
        ["block-approval"]
    );

    Ok(())
}

#[test]
fn mixed_block_and_declaration_history_exports_each_through_its_own_shape() -> TestResult {
    let scenario = FeedbackScenario::new("mixed_declaration_feedback")?;
    let source = "pub fn convert(value: u8) -> u8 { value }\n";
    scenario.write(PATH, source)?;
    let revision = CommitId::new(scenario.commit_all("add mixed feedback source")?)?;
    let block = scenario.review_block_in_process(PATH, "comment")?;
    let (snapshot, declaration) = captured_declaration(scenario.repo(), &revision)?;
    let declaration_record = declaration_record(
        "mixed-declaration",
        &revision,
        &snapshot,
        &declaration,
        AnchorSelection::Signature,
        "declaration note",
    )?;
    scenario.write_reviews(&[block.clone(), declaration_record])?;

    let entries = scenario.feedback_json_in_process(&["--since", "all"])?;
    assert_eq!(entries.len(), 2);
    let block_entry = declaration_json_entry(&entries, &block.id)?;
    assert_eq!(block_entry["target"]["kind"], "block");
    assert_eq!(
        block_entry["block"]["content"],
        source.trim_end_matches('\n')
    );
    assert!(block_entry.get("declaration").is_none());

    let declaration_entry = declaration_json_entry(&entries, "mixed-declaration")?;
    assert_eq!(declaration_entry["target"]["kind"], "declaration");
    assert_eq!(
        declaration_entry["target"]["semantic_key"],
        declaration.key.as_str()
    );
    assert!(declaration_entry.get("block").is_none());
    Ok(())
}

#[test]
fn declaration_feedback_uses_newest_timestamp_when_older_comment_is_stored_last() -> TestResult {
    const STALE_NOTE: &str = "stale declaration comment must not export";

    let scenario = FeedbackScenario::new("declaration_feedback_latest_timestamp")?;
    scenario.write(PATH, DECLARATION_SOURCE)?;
    let revision = CommitId::new(scenario.commit_all("add declaration feedback source")?)?;
    let (snapshot, declaration) = captured_declaration(scenario.repo(), &revision)?;

    let mut older_comment = declaration_record(
        "older-comment",
        &revision,
        &snapshot,
        &declaration,
        AnchorSelection::Signature,
        STALE_NOTE,
    )?;
    older_comment.timestamp = 1_700_000_000;
    older_comment.validate()?;

    let mut newer_approval = older_comment.clone();
    newer_approval.id = "newer-approval".to_string();
    newer_approval.timestamp = 1_700_000_001;
    newer_approval.verdict = Verdict::Approved;
    newer_approval.note = None;
    newer_approval.validate()?;

    // The file order intentionally opposes time order: the stale comment is
    // physically last.
    scenario.write_reviews(&[newer_approval, older_comment])?;

    let entries = scenario.feedback_json_in_process(&["--since", "all"])?;
    assert!(
        entries.is_empty(),
        "the newer approval must suppress feedback for its exact declaration locator; \
         stale note {STALE_NOTE:?} was exported in {entries:#?}"
    );

    Ok(())
}

#[test]
fn declaration_feedback_later_approval_from_another_snapshot_suppresses_comment() -> TestResult {
    const STALE_NOTE: &str = "comment resolved by a later session's approval";

    let scenario = FeedbackScenario::new("declaration_feedback_cross_snapshot_approval")?;
    scenario.write(PATH, DECLARATION_SOURCE)?;
    let revision = CommitId::new(scenario.commit_all("add declaration feedback source")?)?;
    let (snapshot, declaration) = captured_declaration(scenario.repo(), &revision)?;

    let comment = declaration_record(
        "earlier-comment",
        &revision,
        &snapshot,
        &declaration,
        AnchorSelection::Signature,
        STALE_NOTE,
    )?;

    // A later session captures the same surface under another comparison, so
    // its snapshot identity differs while path, semantic key, and projection
    // stay the same.
    let mut later_approval = comment.clone();
    later_approval.id = "later-approval".to_string();
    later_approval.timestamp = comment.timestamp + 1;
    later_approval.verdict = Verdict::Approved;
    later_approval.note = None;
    later_approval.comment_context = None;
    locator_mut(&mut later_approval)?
        .reviewed_snapshot
        .snapshot_id = "source:later-session".to_string();
    declaration_anchor_mut(&mut later_approval)?
        .reviewed_snapshot
        .snapshot_id = "source:later-session".to_string();
    later_approval.validate()?;

    scenario.write_reviews(&[comment, later_approval])?;

    let entries = scenario.feedback_json_in_process(&["--since", "all"])?;
    assert!(
        entries.is_empty(),
        "a later approval of the same declaration surface must resolve its comment; \
         stale note {STALE_NOTE:?} was exported in {entries:#?}"
    );

    Ok(())
}

#[derive(Default)]
struct RecordingAppender {
    records: Vec<Record>,
}

impl DeclarationRecordAppender for RecordingAppender {
    fn append(&mut self, record: &Record) -> Result<()> {
        record.validate()?;
        self.records.push(record.clone());
        Ok(())
    }
}

const DELETION_NOTE: &str = "why was the old entry point removed?";

/// Commits `old`, deletes it, and comments on the deletion through the
/// declaration runtime.
fn deleted_declaration_comment(name: &str) -> Result<(FeedbackScenario, CommitId, Record)> {
    const BASE_SOURCE: &str = "pub fn kept() -> u8 {\n    0\n}\n\npub fn old() -> u8 {\n    1\n}\n";
    const HEAD_SOURCE: &str = "pub fn kept() -> u8 {\n    0\n}\n";

    let scenario = FeedbackScenario::new(name)?;
    scenario.write(PATH, BASE_SOURCE)?;
    scenario.commit_all("add old entry point")?;
    scenario.write(PATH, HEAD_SOURCE)?;
    let deleting = CommitId::new(scenario.commit_all("remove old entry point")?)?;

    let prepared = prepare_declaration_launch(
        &scenario.repo().path,
        &revision_query(deleting.clone()),
        Vec::new(),
    )?;
    let names = prepared
        .targets()
        .iter()
        .map(|target| target.declaration.name.as_str())
        .collect::<Vec<_>>();
    assert_eq!(names, ["old"], "the deleted declaration is the only target");
    let identity = Identity::Email {
        email: "reviewer@example.com".to_string(),
    };
    let mut runtime =
        DeclarationAppRuntime::new(prepared, identity, RecordingAppender::default(), 120, 20)?;
    runtime.submit(
        DeclarationReviewActionKind::Comment,
        Some(DELETION_NOTE.to_string()),
    )?;
    let [comment] = <[Record; 1]>::try_from(runtime.into_appender().records)
        .map_err(|records| anyhow::anyhow!("expected one comment, got {records:#?}"))?;

    Ok((scenario, deleting, comment))
}

#[test]
fn comment_on_deleted_declaration_exports_for_the_deleting_revision_target() -> TestResult {
    let (scenario, deleting, comment) =
        deleted_declaration_comment("declaration_feedback_deleted_revision_target")?;
    scenario.write_reviews(&[comment])?;

    let entries = scenario.feedback_json_in_process(&[
        "--since",
        "all",
        "--target",
        &format!("rev:{deleting}"),
    ])?;
    assert_eq!(
        entries.len(),
        1,
        "the comment made while reviewing rev:{deleting} must export for that target: \
         {entries:#?}"
    );
    assert_eq!(entries[0]["target"]["kind"], "declaration");
    assert_eq!(
        entries[0]["declaration"]["path"], PATH,
        "the deleted surface must still resolve against the comparison base"
    );
    assert_eq!(entries[0]["reviews"][0]["note"], DELETION_NOTE);
    Ok(())
}

#[test]
fn deletion_comment_is_resolved_only_by_a_deletion_approval() -> TestResult {
    let (scenario, _, comment) =
        deleted_declaration_comment("declaration_feedback_deletion_resolution")?;
    let mut surface_approval = comment.clone();
    surface_approval.id = "surface-approval".to_string();
    surface_approval.timestamp = comment.timestamp + 1;
    surface_approval.verdict = Verdict::Approved;
    surface_approval.note = None;
    surface_approval.comment_context = None;
    surface_approval.declaration_deletion = None;
    surface_approval.validate()?;
    scenario.write_reviews(&[comment.clone(), surface_approval])?;
    let entries = scenario.feedback_json_in_process(&["--since", "all"])?;
    assert_eq!(
        entries.len(),
        1,
        "approving the surface itself must not resolve a comment on its deletion: \
         {entries:#?}"
    );

    let mut deletion_approval = comment.clone();
    deletion_approval.id = "deletion-approval".to_string();
    deletion_approval.timestamp = comment.timestamp + 1;
    deletion_approval.verdict = Verdict::Approved;
    deletion_approval.note = None;
    deletion_approval.comment_context = None;
    deletion_approval.validate()?;
    scenario.write_reviews(&[comment, deletion_approval])?;
    let entries = scenario.feedback_json_in_process(&["--since", "all"])?;
    assert!(
        entries.is_empty(),
        "approving the deletion must resolve its comment: {entries:#?}"
    );

    Ok(())
}

#[test]
fn uncommitted_declaration_feedback_resolves_against_captured_worktree_snapshot() -> TestResult {
    const INITIAL_SOURCE: &str =
        "/// Converts one wide value.\npub fn convert(value: u16) -> u16 { value }\n";
    const RECORD_ID: &str = "uncommitted-declaration";
    const NOTE: &str = "the dirty declaration contract needs revision";
    const EXPECTED_PROJECTION: &str = "/// Converts one value.\npub fn convert(value: u8) -> u8";

    let scenario = FeedbackScenario::new("uncommitted_declaration_feedback")?;
    scenario.write(PATH, INITIAL_SOURCE)?;
    let revision = CommitId::new(scenario.commit_all("add initial declaration")?)?;
    scenario.write(PATH, DECLARATION_SOURCE)?;

    let changed = HashSet::from([ChangedPath::identity(RepoPath::new(PATH)?)]);
    let query = ResolvedReviewQuery {
        filters: BlockFilters::default(),
        scan_options: ScanOptions::default(),
        content_source: ReviewContentSource::Workdir,
        path_selection: ReviewPathSelection::scoped(HashSet::new(), Vec::new(), Some(changed)),
        diff_selection: ReviewDiffSelection::None,
    };
    let batches = capture_declaration_sources(&scenario.repo().path, &query)?;
    let batch = match batches.as_slice() {
        [batch] => batch,
        other => bail!("expected one dirty capture batch, got {}", other.len()),
    };
    let (snapshot, declaration) = declaration_from_batch(batch, "convert")?;
    assert_eq!(
        snapshot.source(),
        DECLARATION_SOURCE,
        "the record fixture must bind to the dirty worktree bytes"
    );

    let mut record = declaration_record(
        RECORD_ID,
        &revision,
        &snapshot,
        &declaration,
        AnchorSelection::DocumentationAndSignature,
        NOTE,
    )?;
    record.block_state = BlockState::Uncommitted;
    record.validate()?;
    let expected_ranges = match record.comment_anchor.as_ref() {
        Some(CommentAnchor::Declaration(anchor)) => serde_json::to_value(&anchor.ranges)?,
        _ => bail!("fixture record lost its declaration anchor"),
    };
    scenario.write_reviews(std::slice::from_ref(&record))?;

    let entries = scenario.feedback_json_in_process(&["--since", "all"])?;
    assert!(
        entries.iter().any(|entry| {
            entry["reviews"]
                .as_array()
                .is_some_and(|reviews| reviews.iter().any(|review| review["id"] == RECORD_ID))
        }),
        "uncommitted declaration feedback must resolve against its captured worktree snapshot; \
         exported entries: {entries:#?}"
    );

    let entry = declaration_json_entry(&entries, RECORD_ID)?;
    assert_eq!(
        entry["target"],
        json!({
            "kind": "declaration",
            "semantic_key": declaration.key.as_str(),
        })
    );
    assert_eq!(entry["declaration"]["path"], PATH);
    assert_eq!(entry["declaration"]["ranges"], expected_ranges);
    assert_eq!(entry["declaration"]["projection_text"], EXPECTED_PROJECTION);
    assert_eq!(entry["reviews"][0]["note"], NOTE);
    assert!(
        !serde_json::to_string(entry)?.contains(BODY_SENTINEL),
        "declaration feedback must not export executable body text"
    );

    Ok(())
}

fn pull_request_fixture(name: &str, versions: &[&str]) -> Result<PullRequestFixture> {
    let [base, feature_versions @ ..] = versions else {
        bail!("pull request fixture requires a base version")
    };

    let repo = TestRepo::new(name)?;
    repo.write(PATH, base)?;
    repo.commit_all("base")?;
    repo.git(&["branch", "-M", "main"])?;
    let base_sha = commit_id(&repo, "HEAD")?;
    repo.git(&["switch", "-c", "feature/declaration-feedback"])?;

    let mut revisions = Vec::new();

    for (index, contents) in feature_versions.iter().enumerate() {
        repo.write(PATH, contents)?;
        repo.commit_all(&format!("feature version {index}"))?;
        revisions.push(commit_id(&repo, "HEAD")?);
    }

    let head_sha = revisions
        .last()
        .cloned()
        .context("pull request fixture requires at least one feature revision")?;
    let metadata = PullRequestMetadata {
        pr: ResolvedPullRequestRef {
            host: "github.com".to_string(),
            owner: "trueflow".to_string(),
            repo: "trueflow".to_string(),
            number: 7,
        },
        title: "Declaration feedback".to_string(),
        base_ref: "main".to_string(),
        base_sha,
        head_ref: "feature/declaration-feedback".to_string(),
        head_sha,
        commits: revisions
            .iter()
            .enumerate()
            .map(|(index, sha)| PullRequestCommit {
                sha: sha.clone(),
                summary: format!("feature version {index}"),
            })
            .collect(),
    };

    Ok(PullRequestFixture {
        repo,
        metadata,
        revisions,
    })
}

fn record_at_source(
    fixture: &PullRequestFixture,
    revision_index: usize,
    source: &str,
    selection: AnchorSelection,
    id: &str,
    note: &str,
) -> Result<Record> {
    let revision = fixture
        .revisions
        .get(revision_index)
        .context("fixture revision index must exist")?;
    let (snapshot, declaration) = projected_snapshot(&format!("source:{id}"), PATH, source)?;
    declaration_record(id, revision, &snapshot, &declaration, selection, note)
}

#[test]
fn github_declaration_mapper_inlines_one_exact_added_or_context_anchor() -> TestResult {
    let cases = [
        (
            "declaration_feedback_github_added",
            "",
            DECLARATION_SOURCE,
            2,
            "added declaration note",
        ),
        (
            "declaration_feedback_github_context",
            "/// Converts one value.\npub fn convert(value: u8) -> u8 {\n    value\n}\n",
            "/// Converts one value.\npub fn convert(value: u8) -> u8 {\n    value.saturating_add(1)\n}\n",
            2,
            "context declaration note",
        ),
    ];

    for (name, base, head, expected_line, note) in cases {
        let fixture = pull_request_fixture(name, &[base, head])?;
        let record = record_at_source(&fixture, 0, head, AnchorSelection::Signature, name, note)?;
        let repo = gix::discover(&fixture.repo.path)?;
        let plan = build_pull_request_feedback_plan(
            &repo,
            &fixture.metadata,
            std::slice::from_ref(&record),
            &HashSet::new(),
        )?;

        assert_eq!(plan.staged_record_ids, vec![name.to_string()]);
        assert_eq!(plan.draft.comments.len(), 1, "{name}");
        let comment = &plan.draft.comments[0];
        assert_eq!(comment.path, RepoPath::new(PATH)?, "{name}");
        assert_eq!(comment.line, expected_line, "{name}");
        assert_eq!(comment.side, GitHubCommentSide::Right, "{name}");
        assert_eq!(comment.start_line, None, "{name}");
        assert_eq!(comment.start_side, None, "{name}");
        assert_eq!(comment.body, note, "{name}");
        assert!(
            !plan.draft.body.contains(note),
            "{name} was duplicated as general feedback"
        );
    }

    Ok(())
}

#[test]
fn github_declaration_mapper_uses_general_feedback_without_inventing_coordinates() -> TestResult {
    let multi = pull_request_fixture(
        "declaration_feedback_github_multi_range",
        &["", DECLARATION_SOURCE],
    )?;
    let multi_record = record_at_source(
        &multi,
        0,
        DECLARATION_SOURCE,
        AnchorSelection::DocumentationAndSignature,
        "multi-range",
        "multi-range declaration note",
    )?;

    let rewritten_source =
        "/// Converts one value.\npub fn convert(value: u16) -> u16 {\n    value\n}\n";
    let rewritten = pull_request_fixture(
        "declaration_feedback_github_unmappable",
        &["", DECLARATION_SOURCE, rewritten_source],
    )?;
    let rewritten_record = record_at_source(
        &rewritten,
        0,
        DECLARATION_SOURCE,
        AnchorSelection::Signature,
        "rewritten-anchor",
        "unmappable declaration note",
    )?;

    let deleted = pull_request_fixture(
        "declaration_feedback_github_deleted",
        &["", DECLARATION_SOURCE, ""],
    )?;
    let deleted_record = record_at_source(
        &deleted,
        0,
        DECLARATION_SOURCE,
        AnchorSelection::Signature,
        "deleted-anchor",
        "deleted declaration note",
    )?;

    for (case, fixture, record, note) in [
        (
            "multi-range",
            multi,
            multi_record,
            "multi-range declaration note",
        ),
        (
            "unmappable",
            rewritten,
            rewritten_record,
            "unmappable declaration note",
        ),
        (
            "deleted",
            deleted,
            deleted_record,
            "deleted declaration note",
        ),
    ] {
        let repo = gix::discover(&fixture.repo.path)?;
        let plan = build_pull_request_feedback_plan(
            &repo,
            &fixture.metadata,
            std::slice::from_ref(&record),
            &HashSet::new(),
        )?;

        assert!(
            plan.draft.comments.is_empty(),
            "{case} fabricated an inline coordinate"
        );
        assert_eq!(plan.staged_record_ids, vec![record.id.clone()], "{case}");
        assert!(
            plan.draft.body.contains(note),
            "{case} feedback was dropped"
        );
        let semantic_key = record
            .declaration_locator
            .as_ref()
            .context("declaration record must retain its locator")?
            .declaration_key
            .as_str();
        assert!(
            plan.draft.body.contains(semantic_key),
            "{case} general feedback lost declaration identity"
        );
        assert!(!plan.draft.body.contains("src/lib.rs:0"), "{case}");
        assert!(!plan.draft.body.contains("line 0"), "{case}");
    }

    Ok(())
}

#[test]
fn github_declaration_mapper_inlines_deleted_declaration_on_left_side() -> TestResult {
    let fixture = pull_request_fixture(
        "declaration_feedback_github_deleted_left_side",
        &[
            DECLARATION_SOURCE,
            "pub fn replacement() -> u8 {\n    0\n}\n",
        ],
    )?;
    let (snapshot, declaration) =
        projected_snapshot("source:deleted-decl", PATH, DECLARATION_SOURCE)?;
    let mut record = declaration_record(
        "deleted-decl",
        &fixture.metadata.base_sha,
        &snapshot,
        &declaration,
        AnchorSelection::Signature,
        "deleted declaration left-side note",
    )?;
    record.declaration_deletion = Some(trueflow::store::DeclarationDeletion {
        head_revision: fixture.metadata.head_sha.clone(),
    });
    record.validate()?;

    let repo = gix::discover(&fixture.repo.path)?;
    let plan = build_pull_request_feedback_plan(
        &repo,
        &fixture.metadata,
        std::slice::from_ref(&record),
        &HashSet::new(),
    )?;

    assert_eq!(plan.staged_record_ids, vec!["deleted-decl".to_string()]);
    assert_eq!(plan.draft.comments.len(), 1);
    let comment = &plan.draft.comments[0];
    assert_eq!(comment.path, RepoPath::new(PATH)?);
    assert_eq!(comment.line, 2);
    assert_eq!(comment.side, GitHubCommentSide::Left);
    assert_eq!(comment.start_line, None);
    assert_eq!(comment.start_side, None);
    assert_eq!(comment.body, "deleted declaration left-side note");
    assert!(
        !plan
            .draft
            .body
            .contains("deleted declaration left-side note"),
        "deleted declaration comment mapped inline must not be duplicated in review body"
    );

    Ok(())
}

#[test]
fn exact_resolution_rejects_same_snapshot_id_with_wrong_source_hash() -> TestResult {
    let (snapshot, declaration) =
        projected_snapshot("source:hash-bound", PATH, DECLARATION_SOURCE)?;
    let record = declaration_record(
        "wrong-source-hash",
        &CommitId::new("0123456789abcdef")?,
        &snapshot,
        &declaration,
        AnchorSelection::Signature,
        "hash-bound note",
    )?;
    let changed_source = DECLARATION_SOURCE.replace("value\n}", "value.saturating_add(1)\n}");
    let impostor =
        SourceSnapshot::new(snapshot.id, Path::new(PATH), Language::Rust, changed_source);
    assert_ne!(
        impostor.bytes_hash(),
        &BytesHash::from_bytes(DECLARATION_SOURCE.as_bytes())
    );

    assert!(
        resolve_declaration_feedback(
            &record,
            &[DeclarationFeedbackSource::from_snapshot(impostor)?],
        )?
        .is_none(),
        "snapshot ID equality must not bypass the persisted content hash"
    );

    Ok(())
}

#[test]
fn repeated_committed_resolution_keeps_record_validation_and_revision_identity() -> TestResult {
    let repo = TestRepo::new("declaration_source_reuse")?;
    repo.write(PATH, DECLARATION_SOURCE)?;
    repo.commit_all("initial declaration")?;
    let revision = commit_id(&repo, "HEAD")?;
    let (snapshot, declaration) = projected_snapshot("capture", PATH, DECLARATION_SOURCE)?;
    let record = declaration_record(
        "original",
        &revision,
        &snapshot,
        &declaration,
        AnchorSelection::Signature,
        "first note",
    )?;
    let options = ScanOptions::default();
    let mut resolver = RepoFeedbackContextResolver::new_for_repo_root(
        &ReviewContentSource::Workdir,
        &options,
        None,
        &repo.path,
    )?;
    let original = resolver
        .resolve_declaration_context(&record)?
        .context("original must resolve")?;
    assert_eq!(original.projection_text, declaration.projection_text);

    let mut wrong_hash = record.clone();
    let hash = BytesHash::from_bytes(b"not the captured source");
    locator_mut(&mut wrong_hash)?.reviewed_snapshot.content_hash = hash.clone();
    declaration_anchor_mut(&mut wrong_hash)?
        .reviewed_snapshot
        .content_hash = hash;
    wrong_hash.validate()?;
    assert!(resolver.resolve_declaration_context(&wrong_hash)?.is_none());

    let mut wrong_text = record.clone();
    let range = &mut declaration_anchor_mut(&mut wrong_text)?.ranges[0];
    range.exact_text = "x".repeat(range.exact_text.len());
    wrong_text.validate()?;
    assert!(resolver.resolve_declaration_context(&wrong_text).is_err());

    let mut other_anchor = declaration_record(
        "other-anchor",
        &revision,
        &snapshot,
        &declaration,
        AnchorSelection::DocumentationAndSignature,
        "second note",
    )?;
    other_anchor.comment_context = Some("a different relationship".to_owned());
    let resolved = resolver
        .resolve_declaration_context(&other_anchor)?
        .context("other anchor must resolve")?;
    assert_eq!(resolved.context, other_anchor.comment_context);
    assert_eq!(
        resolved.ranges,
        declaration_anchor_mut(&mut other_anchor)?.ranges
    );
    assert_ne!(resolved.ranges, original.ranges);

    let (other_snapshot, _) = projected_snapshot("another capture", PATH, DECLARATION_SOURCE)?;
    let other_capture = declaration_record(
        "other-capture",
        &revision,
        &other_snapshot,
        &declaration,
        AnchorSelection::Signature,
        "another capture of the same bytes",
    )?;
    assert_eq!(
        resolver.resolve_declaration_context(&other_capture)?,
        Some(original.clone())
    );

    let changed = DECLARATION_SOURCE.replace("u8", "u16");
    repo.write(PATH, &changed)?;
    repo.commit_all("change declaration")?;
    let changed_revision = commit_id(&repo, "HEAD")?;
    let (changed_snapshot, changed_declaration) = projected_snapshot("capture", PATH, &changed)?;
    let changed_record = declaration_record(
        "changed",
        &changed_revision,
        &changed_snapshot,
        &changed_declaration,
        AnchorSelection::Signature,
        "new revision",
    )?;
    let resolved = resolver
        .resolve_declaration_context(&changed_record)?
        .context("new commit must resolve")?;
    assert_eq!(
        resolved.projection_text,
        changed_declaration.projection_text
    );
    assert_ne!(resolved.projection_text, original.projection_text);
    assert_eq!(
        resolver.resolve_declaration_context(&record)?,
        Some(original)
    );

    Ok(())
}

#[test]
fn repeated_worktree_resolution_observes_edits_and_recovers_from_mismatched_source() -> TestResult {
    let repo = TestRepo::new("declaration_worktree_freshness")?;
    repo.write(PATH, DECLARATION_SOURCE)?;
    repo.commit_all("initial declaration")?;
    let revision = commit_id(&repo, "HEAD")?;
    let (snapshot, declaration) = projected_snapshot("worktree", PATH, DECLARATION_SOURCE)?;
    let mut record = declaration_record(
        "worktree",
        &revision,
        &snapshot,
        &declaration,
        AnchorSelection::Signature,
        "dirty note",
    )?;
    record.block_state = BlockState::Uncommitted;
    let options = ScanOptions::default();
    let mut resolver = RepoFeedbackContextResolver::new_for_repo_root(
        &ReviewContentSource::Workdir,
        &options,
        None,
        &repo.path,
    )?;
    let original = resolver
        .resolve_declaration_context(&record)?
        .context("original must resolve")?;
    assert_eq!(original.projection_text, declaration.projection_text);

    repo.write(PATH, &DECLARATION_SOURCE.replace("u8", "u16"))?;
    assert!(resolver.resolve_declaration_context(&record)?.is_none());
    repo.write(PATH, DECLARATION_SOURCE)?;
    assert_eq!(
        resolver.resolve_declaration_context(&record)?,
        Some(original)
    );

    Ok(())
}
