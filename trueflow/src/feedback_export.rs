use crate::analysis::Language;
use crate::block::{Block, BlockKind, ByteSpan, FileState};
use crate::config::BlockFilters;
use crate::declaration::coverage::DeclarationSurfaceIdentity;
use crate::declaration::snapshot::SourceSnapshot;
use crate::declaration::{
    DeclarationKey, DeclarationNode, DeclarationProjectionHash, project_source,
};
use crate::feedback_since::ResolvedFeedbackSince as ParsedFeedbackSince;
use crate::hashing::hex_digest;
use crate::repo_path::RepoPath;
use crate::scanner::{self, DirectScanPathIgnoreMatcher, ScanOptions};
use crate::store::turso::TursoStoreBackend;
use crate::store::{
    BlockState, CommentAnchor, DeclarationAnchorRange, DeclarationRecordLocator, FileStore, Record,
    RepoRef, ReviewTargetRef, ReviewedBlockChange, TreeHash,
};
use crate::targets::{
    ReviewContentSource, ReviewDiffSelection, ReviewDiffTarget, ReviewPathSelection,
};
use crate::vcs;
use anyhow::{Context, Result, anyhow};
use fs2::FileExt as _;
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use std::collections::{HashMap, HashSet};
use std::ffi::OsStr;
use std::fs::{self, File, OpenOptions};
use std::path::{Path, PathBuf};

const FEEDBACK_CURSOR_FILE: &str = "feedback.cursor";
const FEEDBACK_CURSOR_SCHEMA_VERSION: u32 = 1;
const FEEDBACK_CURSOR_DIGEST_DOMAIN: &[u8] = b"trueflow.feedback.cursor.v1\0";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FeedbackSinceFilter {
    All,
    TimestampInclusive(i64),
    Cursor(FeedbackCursor),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FeedbackCursor {
    pub version: u32,
    pub checkpoint: FeedbackCursorCheckpoint,
    pub pending_record_ids: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FeedbackCursorCheckpoint {
    pub record_count: u64,
    pub last_record_id: Option<String>,
    pub record_ids_sha256: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct FeedbackBlockView {
    pub hash: TreeHash,
    pub content: String,
    pub kind: BlockKind,
    pub tags: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub complexity: Option<u32>,
    pub start_line: usize,
    pub end_line: usize,
    #[serde(flatten, skip_serializing_if = "Option::is_none")]
    pub byte_span: Option<ByteSpan>,
}

impl FeedbackBlockView {
    pub fn from_canonical_block(block: &Block) -> Self {
        Self {
            hash: block.hash.clone(),
            content: block.content.clone(),
            kind: block.kind,
            tags: block.tags.clone(),
            complexity: block.complexity,
            start_line: block.start_line,
            end_line: block.end_line,
            byte_span: Some(block.byte_span()),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum FeedbackEntryKind {
    Block,
    Declaration,
    DeclarationResolutionFailed { reason: String },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ResolvedDeclarationFeedback {
    pub path: RepoPath,
    pub semantic_key: DeclarationKey,
    pub projection_hash: DeclarationProjectionHash,
    pub projection_text: String,
    pub ranges: Vec<DeclarationAnchorRange>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context: Option<String>,
}

#[derive(Debug, Clone)]
pub struct DeclarationFeedbackSource {
    snapshot: SourceSnapshot,
    declarations: Vec<DeclarationNode>,
}

impl DeclarationFeedbackSource {
    pub fn from_snapshot(snapshot: SourceSnapshot) -> Result<Self> {
        let declarations = project_source(&snapshot.path, snapshot.language, snapshot.source())?
            .into_declarations();

        Ok(Self {
            snapshot,
            declarations,
        })
    }
}

pub fn resolve_declaration_feedback(
    record: &Record,
    sources: &[DeclarationFeedbackSource],
) -> Result<Option<ResolvedDeclarationFeedback>> {
    if !matches!(record.target, ReviewTargetRef::Declaration { .. }) {
        return Ok(None);
    }

    record.validate()?;

    let Some(locator) = record.declaration_locator.as_ref() else {
        return Ok(None);
    };

    let anchor = match record.comment_anchor.as_ref() {
        Some(CommentAnchor::Declaration(anchor)) => Some(anchor),
        Some(_) => return Ok(None),
        None => None,
    };

    let matching_sources = sources
        .iter()
        .filter(|source| {
            source.snapshot.id.as_str() == locator.reviewed_snapshot.snapshot_id
                && source.snapshot.bytes_hash() == &locator.reviewed_snapshot.content_hash
                && RepoPath::from_relative_path(&source.snapshot.path)
                    .is_ok_and(|path| path == locator.path)
        })
        .collect::<Vec<_>>();
    let source = match matching_sources.as_slice() {
        [] => return Ok(None),
        [source] => *source,
        _ => return Err(anyhow!("declaration feedback source identity is ambiguous")),
    };
    record.validate_against_source(source.snapshot.source())?;

    let matching_declarations = source
        .declarations
        .iter()
        .filter(|declaration| {
            declaration.key == locator.declaration_key
                && declaration.source_ordinal == locator.source_ordinal
                && declaration.source_span == locator.source_span
                && declaration.projection_hash == locator.projection_hash
        })
        .collect::<Vec<_>>();
    let declaration = match matching_declarations.as_slice() {
        [] => return Ok(None),
        [declaration] => *declaration,
        _ => return Err(anyhow!("declaration feedback locator is ambiguous")),
    };

    Ok(Some(ResolvedDeclarationFeedback {
        path: locator.path.clone(),
        semantic_key: declaration.key.clone(),
        projection_hash: declaration.projection_hash.clone(),
        projection_text: declaration.projection_text.clone(),
        ranges: anchor.map_or_else(Vec::new, |anchor| anchor.ranges.clone()),
        context: record.comment_context.clone(),
    }))
}

#[derive(Debug, Clone)]
pub struct FeedbackEntry {
    pub kind: FeedbackEntryKind,
    pub file_path: String,
    pub block: Option<FeedbackBlockView>,
    pub declaration: Option<ResolvedDeclarationFeedback>,
    pub reviews: Vec<Record>,
    pub latest_verdict: String,
}

#[derive(Debug, Clone)]
pub struct FeedbackQuery {
    pub filters: BlockFilters,
    pub explicit_selection: Option<ReviewPathSelection>,
    pub changed_selection: Option<ReviewPathSelection>,
    pub allowed_revisions: Option<HashSet<String>>,
    pub include_approved: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum FeedbackSnapshot {
    Workdir,
    Revision(String),
}

#[derive(Debug, Clone)]
pub struct ResolvedFeedbackBlock {
    pub unscoped: Block,
    pub presentation: FeedbackBlockView,
    pub presentation_is_scoped: bool,
}

#[derive(Debug, Clone)]
pub struct ResolvedFeedbackContext {
    pub file_path: Option<String>,
    pub block: Option<ResolvedFeedbackBlock>,
}

pub trait FeedbackContextResolver {
    fn resolve_context(&mut self, record: &Record) -> Result<ResolvedFeedbackContext>;

    fn resolve_declaration_context(
        &mut self,
        _record: &Record,
    ) -> Result<Option<ResolvedDeclarationFeedback>> {
        Ok(None)
    }
}

pub struct RepoFeedbackContextResolver<'a> {
    default_snapshot: FeedbackSnapshot,
    scan_options: &'a ScanOptions,
    ignore_matcher: DirectScanPathIgnoreMatcher<'a>,
    workdir_prefix: Option<&'a str>,
    repo_root: Option<PathBuf>,
    cached_repo: Option<gix::Repository>,
    revision_commit_ids: HashMap<String, gix::ObjectId>,
    snapshot_files: HashMap<FeedbackSnapshot, SnapshotFileCache>,
    committed_declaration_sources:
        HashMap<gix::ObjectId, HashMap<RepoPath, HashMap<String, DeclarationFeedbackSource>>>,
}

#[derive(Debug, Default)]
struct SnapshotFileCache {
    files: Vec<FileState>,
    complete: bool,
    attempted_paths: HashSet<RepoPath>,
}

impl<'a> RepoFeedbackContextResolver<'a> {
    pub fn new(
        content_source: &ReviewContentSource,
        scan_options: &'a ScanOptions,
        workdir_prefix: Option<&'a str>,
    ) -> Result<Self> {
        Self::new_with_repo_root(content_source, scan_options, workdir_prefix, None)
    }

    pub fn new_for_repo_root(
        content_source: &ReviewContentSource,
        scan_options: &'a ScanOptions,
        workdir_prefix: Option<&'a str>,
        repo_root: impl AsRef<Path>,
    ) -> Result<Self> {
        Self::new_with_repo_root(
            content_source,
            scan_options,
            workdir_prefix,
            Some(repo_root.as_ref().to_path_buf()),
        )
    }

    fn new_with_repo_root(
        content_source: &ReviewContentSource,
        scan_options: &'a ScanOptions,
        workdir_prefix: Option<&'a str>,
        repo_root: Option<PathBuf>,
    ) -> Result<Self> {
        let default_snapshot = snapshot_from_content_source(content_source);
        let ignore_matcher = DirectScanPathIgnoreMatcher::new(scan_options)?;
        let snapshot_files = HashMap::new();

        Ok(Self {
            default_snapshot,
            scan_options,
            ignore_matcher,
            workdir_prefix,
            repo_root,
            cached_repo: None,
            revision_commit_ids: HashMap::new(),
            snapshot_files,
            committed_declaration_sources: HashMap::new(),
        })
    }
}

impl FeedbackContextResolver for RepoFeedbackContextResolver<'_> {
    fn resolve_context(&mut self, record: &Record) -> Result<ResolvedFeedbackContext> {
        resolve_feedback_context(
            record,
            &self.default_snapshot,
            &mut self.snapshot_files,
            self.scan_options,
            &self.ignore_matcher,
            self.workdir_prefix,
            self.repo_root.as_deref(),
            &mut self.cached_repo,
        )
    }

    fn resolve_declaration_context(
        &mut self,
        record: &Record,
    ) -> Result<Option<ResolvedDeclarationFeedback>> {
        let Some(locator) = record.declaration_locator.as_ref() else {
            return Ok(None);
        };

        let RepoRef::Vcs { revision, .. } = &record.repo_ref else {
            return Ok(None);
        };

        if matches!(record.block_state, BlockState::Committed)
            && let Some(commit_id) = self.revision_commit_ids.get(revision.as_str())
            && let Some(source) = self
                .committed_declaration_sources
                .get(commit_id)
                .and_then(|paths| paths.get(&locator.path))
                .and_then(|snapshots| snapshots.get(&locator.reviewed_snapshot.snapshot_id))
        {
            return resolve_declaration_feedback(record, std::slice::from_ref(source));
        }

        let repo = discover_or_reuse_repo(&mut self.cached_repo, self.repo_root.as_deref())?;
        let path = Path::new(locator.path.as_str());
        let (commit_id, bytes) = match &record.block_state {
            BlockState::Committed => {
                let commit = repo
                    .rev_parse_single(revision.as_str())?
                    .object()?
                    .peel_to_commit()?;
                let commit_id = commit.id().detach();
                self.revision_commit_ids
                    .insert(revision.as_str().to_owned(), commit_id);

                if let Some(source) = self
                    .committed_declaration_sources
                    .get(&commit_id)
                    .and_then(|paths| paths.get(&locator.path))
                    .and_then(|snapshots| snapshots.get(&locator.reviewed_snapshot.snapshot_id))
                {
                    // Cache immutable sources, not record resolutions: each
                    // caller's content hash, locator, anchor and context must
                    // still be checked.
                    return resolve_declaration_feedback(record, std::slice::from_ref(source));
                }

                let tree = commit.tree()?;

                let Some(entry) = tree.lookup_entry_by_path(path)? else {
                    return Ok(None);
                };

                let blob = match entry.object()?.try_into_blob() {
                    Ok(blob) => blob,
                    Err(_) => return Ok(None),
                };

                (Some(commit_id), blob.data.clone())
            }
            BlockState::Uncommitted => {
                let workdir = repo
                    .workdir()
                    .context("uncommitted declaration feedback requires a non-bare repository")?;
                let absolute = workdir.join(path);
                let metadata = match fs::symlink_metadata(&absolute) {
                    Ok(metadata) => metadata,
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
                    Err(error) => return Err(error.into()),
                };

                if !metadata.file_type().is_file() {
                    return Ok(None);
                }

                let bytes = fs::read(&absolute)
                    .with_context(|| format!("failed to read {}", locator.path.as_str()))?;

                (None, bytes)
            }
            BlockState::Unknown => return Ok(None),
        };
        let source = std::str::from_utf8(&bytes)
            .with_context(|| format!("{} contains invalid UTF-8", locator.path))?;
        let language = path
            .extension()
            .and_then(OsStr::to_str)
            .and_then(Language::from_extension)
            .or_else(|| {
                path.file_name()
                    .and_then(OsStr::to_str)
                    .and_then(Language::from_file_name)
            })
            .unwrap_or(Language::Unknown);
        let snapshot = SourceSnapshot::new(
            crate::declaration::snapshot::SnapshotId::new(
                locator.reviewed_snapshot.snapshot_id.clone(),
            ),
            path,
            language,
            source,
        );
        let source = DeclarationFeedbackSource::from_snapshot(snapshot)?;
        let resolved = resolve_declaration_feedback(record, std::slice::from_ref(&source))?;

        if let Some(commit_id) = commit_id
            && resolved.is_some()
        {
            self.committed_declaration_sources
                .entry(commit_id)
                .or_default()
                .entry(locator.path.clone())
                .or_default()
                .insert(locator.reviewed_snapshot.snapshot_id.clone(), source);
        }

        Ok(resolved)
    }
}

/// Groups records presented as one entry. Revision-independent like the
/// store's block locators: an unchanged block reviewed at several commits
/// (or once dirty, then committed) is one entry. A block's deletion is a
/// separate entry from its content.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct FeedbackPresentationEntryKey {
    target: ReviewTargetRef,
    change: ReviewedBlockChange,
    file_path: String,
    block_hash: TreeHash,
    start_line: usize,
    end_line: usize,
    discriminator: FeedbackPresentationDiscriminator,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum FeedbackPresentationDiscriminator {
    Unscoped,
    Scoped {
        start_line: u32,
        end_line: u32,
        context: String,
        anchor: Option<FeedbackCommentAnchorKey>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum FeedbackCommentAnchorKey {
    Source {
        revision: String,
        path: String,
        start_line: u32,
        end_line: u32,
    },
    Diff {
        revision: String,
        path: String,
        rows: Vec<FeedbackDiffAnchorRowKey>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct FeedbackDiffAnchorRowKey {
    kind: FeedbackDiffAnchorRowKind,
    old_line: Option<u32>,
    new_line: Option<u32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum FeedbackDiffAnchorRowKind {
    Context,
    Added,
    Removed,
}

/// Latest-verdict identity. Revision-independent so a later approval at a
/// different commit supersedes an earlier comment on the same block. Like
/// coverage, only a review of the same change answers a block comment: an
/// approval of the content never resolves a comment on its deletion.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum FeedbackVerdictKey {
    Block {
        target_hash: TreeHash,
        change: ReviewedBlockChange,
        file_path: String,
        block_hash: TreeHash,
        start_line: usize,
        end_line: usize,
    },
    File {
        target_hash: TreeHash,
        path: Option<String>,
    },
    Tree {
        target_hash: TreeHash,
        path: Option<String>,
    },
}

struct ResolvedFeedbackRecord<'a> {
    index: usize,
    record: &'a Record,
    file_path: String,
    block: FeedbackBlockView,
    entry_key: FeedbackPresentationEntryKey,
    verdict_key: FeedbackVerdictKey,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum DeclarationFeedbackEntryKey {
    Resolved {
        locator: DeclarationRecordLocator,
        ranges: Vec<DeclarationAnchorRange>,
        context: Option<String>,
    },
    ResolutionFailed {
        locator: DeclarationRecordLocator,
        reason: String,
    },
}

enum DeclarationFeedbackResolution {
    Resolved(ResolvedDeclarationFeedback),
    Failed(String),
}

fn resolve_feedback_records<'a>(
    records: &'a [Record],
    allowed_revisions: Option<&HashSet<String>>,
    resolver: &mut impl FeedbackContextResolver,
) -> Result<Vec<ResolvedFeedbackRecord<'a>>> {
    let mut resolved = Vec::new();

    for (index, record) in records.iter().enumerate() {
        if !record_matches_allowed_revisions(record, allowed_revisions) {
            continue;
        }

        match &record.target {
            ReviewTargetRef::Declaration { .. } => continue,
            ReviewTargetRef::Block { .. }
            | ReviewTargetRef::File { .. }
            | ReviewTargetRef::Tree { .. } => {}
        }

        let context = resolver.resolve_context(record)?;

        let Some((file_path, block, entry_key, verdict_key)) =
            feedback_entry_parts(record, &context)
        else {
            continue;
        };

        resolved.push(ResolvedFeedbackRecord {
            index,
            record,
            file_path,
            block,
            entry_key,
            verdict_key,
        });
    }

    Ok(resolved)
}

pub fn collect_feedback_entries(
    records: &[Record],
    since_filter: &FeedbackSinceFilter,
    query: &FeedbackQuery,
    resolver: &mut impl FeedbackContextResolver,
) -> Result<Vec<FeedbackEntry>> {
    let validated_cursor = match since_filter {
        FeedbackSinceFilter::Cursor(cursor) => Some(validate_feedback_cursor(cursor, records)?),
        _ => None,
    };
    let resolved_records =
        resolve_feedback_records(records, query.allowed_revisions.as_ref(), resolver)?;
    let latest_verdicts = latest_verdicts_by_verdict_key(&resolved_records);

    let mut grouped = HashMap::<FeedbackPresentationEntryKey, FeedbackEntry>::new();

    for resolved in resolved_records {
        let record = resolved.record;

        if !record_matches_since(
            record,
            resolved.index,
            since_filter,
            validated_cursor.as_ref(),
        ) || !record_matches_allowed_revisions(record, query.allowed_revisions.as_ref())
        {
            continue;
        }

        let file_path = &resolved.file_path;
        let block = &resolved.block;

        if !path_matches_feedback_selections(
            file_path.as_str(),
            query.explicit_selection.as_ref(),
            query.changed_selection.as_ref(),
        ) {
            continue;
        }

        let latest_verdict = latest_verdicts
            .get(&resolved.verdict_key)
            .copied()
            .unwrap_or("unreviewed");

        if !query.include_approved && latest_verdict == "approved" {
            continue;
        }

        if !query.filters.allows_block(block.kind) {
            continue;
        }

        if should_skip_feedback_whitespace_only_by_default(block, &query.filters) {
            continue;
        }

        if file_path != "<unknown>"
            && should_skip_feedback_imports_by_default(file_path.as_str(), block, &query.filters)
        {
            continue;
        }

        let ResolvedFeedbackRecord {
            record,
            file_path,
            block,
            entry_key,
            ..
        } = resolved;
        let entry = grouped.entry(entry_key).or_insert_with(|| FeedbackEntry {
            kind: FeedbackEntryKind::Block,
            file_path,
            block: Some(block),
            declaration: None,
            reviews: Vec::new(),
            latest_verdict: latest_verdict.to_string(),
        });
        entry.reviews.push(record.clone());
    }

    let mut entries = grouped.into_values().collect::<Vec<_>>();
    entries.extend(collect_declaration_feedback_entries(
        records,
        since_filter,
        query,
        validated_cursor.as_ref(),
        resolver,
    )?);

    for entry in &mut entries {
        entry.reviews.sort_by(|left, right| {
            left.timestamp
                .cmp(&right.timestamp)
                .then_with(|| left.id.cmp(&right.id))
        });
    }

    entries.sort_by(|left, right| feedback_entry_order(left).cmp(&feedback_entry_order(right)));

    Ok(entries)
}

/// Total order for exported entries; entries come out of a `HashMap`, so
/// every tie must be broken. The earliest review's `(timestamp, id)` is
/// unique per entry because each record belongs to one entry.
fn feedback_entry_order(entry: &FeedbackEntry) -> impl Ord + '_ {
    let block = entry.block.as_ref();

    (
        entry.file_path.as_str(),
        block.map_or(usize::MAX, |block| block.start_line),
        entry
            .declaration
            .as_ref()
            .map(|declaration| declaration.semantic_key.as_str()),
        block.map(|block| (block.end_line, block.hash.as_str(), block.content.as_str())),
        entry
            .reviews
            .first()
            .map(|review| (review.timestamp, review.id.as_str())),
    )
}

fn collect_declaration_feedback_entries(
    records: &[Record],
    since_filter: &FeedbackSinceFilter,
    query: &FeedbackQuery,
    validated_cursor: Option<&ValidatedFeedbackCursor>,
    resolver: &mut impl FeedbackContextResolver,
) -> Result<Vec<FeedbackEntry>> {
    let mut candidates = Vec::new();
    // Like block verdicts, declaration verdicts are revision-independent: a
    // later approval from any snapshot of the same reviewed surface change
    // resolves earlier comments on it.
    let mut latest = HashMap::<DeclarationSurfaceIdentity<'_>, (i64, usize, &'static str)>::new();

    for (index, record) in records.iter().enumerate() {
        if !matches!(record.target, ReviewTargetRef::Declaration { .. })
            || !record_matches_allowed_revisions(record, query.allowed_revisions.as_ref())
        {
            continue;
        }

        let (Some(locator), Some(surface)) = (
            record.declaration_locator.as_ref(),
            DeclarationSurfaceIdentity::of_record(record),
        ) else {
            continue;
        };

        candidates.push((index, record, locator, surface));

        if latest
            .get(&surface)
            .is_none_or(|(timestamp, existing_index, _)| {
                record.timestamp > *timestamp
                    || (record.timestamp == *timestamp && index > *existing_index)
            })
        {
            latest.insert(surface, (record.timestamp, index, record.verdict.as_str()));
        }
    }

    let mut grouped = HashMap::<DeclarationFeedbackEntryKey, FeedbackEntry>::new();

    for (index, record, locator, surface) in candidates {
        let latest_verdict = latest
            .get(&surface)
            .map_or("unreviewed", |(_, _, verdict)| *verdict);

        // Historical verdicts still participate above, but excluded records
        // need neither source IO nor semantic projection.
        if !record_matches_since(record, index, since_filter, validated_cursor)
            || (!query.include_approved && latest_verdict == "approved")
        {
            continue;
        }

        let resolution = match resolver.resolve_declaration_context(record) {
            Ok(Some(declaration)) => DeclarationFeedbackResolution::Resolved(declaration),
            Ok(None) => DeclarationFeedbackResolution::Failed(
                "captured declaration source or projection is unavailable".to_owned(),
            ),
            Err(error) => DeclarationFeedbackResolution::Failed(format!("{error:#}")),
        };
        let display_path = match &resolution {
            DeclarationFeedbackResolution::Resolved(declaration) => declaration.path.as_str(),
            DeclarationFeedbackResolution::Failed(_) => locator.path.as_str(),
        };

        if !path_matches_feedback_selections(
            display_path,
            query.explicit_selection.as_ref(),
            query.changed_selection.as_ref(),
        ) {
            continue;
        }

        match resolution {
            DeclarationFeedbackResolution::Resolved(declaration) => {
                let key = DeclarationFeedbackEntryKey::Resolved {
                    locator: locator.clone(),
                    ranges: declaration.ranges.clone(),
                    context: declaration.context.clone(),
                };
                let file_path = declaration.path.to_string();
                let entry = grouped.entry(key).or_insert_with(|| FeedbackEntry {
                    kind: FeedbackEntryKind::Declaration,
                    file_path,
                    block: None,
                    declaration: Some(declaration),
                    reviews: Vec::new(),
                    latest_verdict: latest_verdict.to_string(),
                });
                entry.reviews.push(record.clone());
            }
            DeclarationFeedbackResolution::Failed(reason) => {
                let file_path = locator.path.to_string();
                let key = DeclarationFeedbackEntryKey::ResolutionFailed {
                    locator: locator.clone(),
                    reason: reason.clone(),
                };
                let entry = grouped.entry(key).or_insert_with(|| FeedbackEntry {
                    kind: FeedbackEntryKind::DeclarationResolutionFailed { reason },
                    file_path,
                    block: None,
                    declaration: None,
                    reviews: Vec::new(),
                    latest_verdict: latest_verdict.to_string(),
                });
                entry.reviews.push(record.clone());
            }
        }
    }

    Ok(grouped.into_values().collect())
}

fn feedback_entry_parts(
    record: &Record,
    context: &ResolvedFeedbackContext,
) -> Option<(
    String,
    FeedbackBlockView,
    FeedbackPresentationEntryKey,
    FeedbackVerdictKey,
)> {
    let file_path = context
        .file_path
        .clone()
        .or_else(|| record.path_hint.as_ref().map(RepoPath::to_string))
        .unwrap_or_else(|| "<unknown>".to_string());
    let (block, presentation_is_scoped) = match context.block.as_ref() {
        Some(block) => (block.presentation.clone(), block.presentation_is_scoped),
        None => match scoped_unresolved_feedback_block_for_record(record) {
            Some(block) => (block, true),
            None => (
                unresolved_unscoped_feedback_block_for_record(record)?,
                false,
            ),
        },
    };
    let entry_key = FeedbackPresentationEntryKey {
        target: record.target.clone(),
        change: record.reviewed_block_change(),
        file_path: file_path.clone(),
        block_hash: block.hash.clone(),
        start_line: block.start_line,
        end_line: block.end_line,
        discriminator: feedback_presentation_discriminator(record, presentation_is_scoped),
    };
    let verdict_key = feedback_verdict_key(record, context, &file_path)?;

    Some((file_path, block, entry_key, verdict_key))
}

fn feedback_presentation_discriminator(
    record: &Record,
    presentation_is_scoped: bool,
) -> FeedbackPresentationDiscriminator {
    let (Some(scope), Some(context)) = (
        record.comment_scope.as_ref(),
        record.comment_context.as_ref(),
    ) else {
        return FeedbackPresentationDiscriminator::Unscoped;
    };

    if !presentation_is_scoped {
        return FeedbackPresentationDiscriminator::Unscoped;
    }

    FeedbackPresentationDiscriminator::Scoped {
        start_line: scope.start_line,
        end_line: scope.end_line,
        context: context.clone(),
        anchor: feedback_comment_anchor_key(record),
    }
}

fn feedback_comment_anchor_key(record: &Record) -> Option<FeedbackCommentAnchorKey> {
    match record.comment_anchor.as_ref()? {
        crate::store::CommentAnchor::Source(anchor) => Some(FeedbackCommentAnchorKey::Source {
            revision: anchor.revision.as_str().to_string(),
            path: anchor.path.as_str().to_string(),
            start_line: anchor.start_line,
            end_line: anchor.end_line,
        }),
        crate::store::CommentAnchor::Diff(anchor) => Some(FeedbackCommentAnchorKey::Diff {
            revision: anchor.revision.as_str().to_string(),
            path: anchor.path.as_str().to_string(),
            rows: anchor
                .rows
                .iter()
                .map(|row| FeedbackDiffAnchorRowKey {
                    kind: match row.kind {
                        crate::store::CommentAnchorDiffLineKind::Context => {
                            FeedbackDiffAnchorRowKind::Context
                        }
                        crate::store::CommentAnchorDiffLineKind::Added => {
                            FeedbackDiffAnchorRowKind::Added
                        }
                        crate::store::CommentAnchorDiffLineKind::Removed => {
                            FeedbackDiffAnchorRowKind::Removed
                        }
                    },
                    old_line: row.old_line,
                    new_line: row.new_line,
                })
                .collect(),
        }),
        crate::store::CommentAnchor::Declaration(_) => None,
    }
}

fn feedback_verdict_key(
    record: &Record,
    context: &ResolvedFeedbackContext,
    canonical_file_path: &str,
) -> Option<FeedbackVerdictKey> {
    Some(match &record.target {
        ReviewTargetRef::Block { hash } => {
            let (block_hash, start_line, end_line) = context
                .block
                .as_ref()
                .map(|block| {
                    (
                        block.unscoped.hash.clone(),
                        block.unscoped.start_line,
                        block.unscoped.end_line,
                    )
                })
                .unwrap_or_else(|| {
                    let (start_line, end_line) = unresolved_block_line_range(record);
                    (hash.clone(), start_line, end_line)
                });

            FeedbackVerdictKey::Block {
                target_hash: hash.clone(),
                change: record.reviewed_block_change(),
                file_path: canonical_file_path.to_string(),
                block_hash,
                start_line,
                end_line,
            }
        }
        ReviewTargetRef::File { hash } => FeedbackVerdictKey::File {
            target_hash: hash.clone(),
            path: record.path_hint.as_ref().map(RepoPath::to_string),
        },
        ReviewTargetRef::Tree { hash } => FeedbackVerdictKey::Tree {
            target_hash: hash.clone(),
            path: record.path_hint.as_ref().map(RepoPath::to_string),
        },
        ReviewTargetRef::Declaration { .. } => return None,
    })
}

pub fn resolve_since_filter(
    store: &FileStore,
    since: ParsedFeedbackSince,
) -> Result<FeedbackSinceFilter> {
    Ok(match since {
        ParsedFeedbackSince::All => FeedbackSinceFilter::All,
        ParsedFeedbackSince::Timestamp(timestamp) => {
            FeedbackSinceFilter::TimestampInclusive(timestamp)
        }
        ParsedFeedbackSince::Last => read_feedback_cursor_for_store(store)?
            .map(FeedbackSinceFilter::Cursor)
            .unwrap_or(FeedbackSinceFilter::All),
    })
}

pub fn feedback_cursor_path(store: &FileStore) -> PathBuf {
    store.trueflow_dir().join(FEEDBACK_CURSOR_FILE)
}

pub fn read_feedback_cursor_for_store(store: &FileStore) -> Result<Option<FeedbackCursor>> {
    match store.turso_backend() {
        Some(backend) => {
            if !backend.db_path().exists() {
                return Ok(None);
            }

            let guard = FeedbackCursorReadGuard::acquire_for_store(store)?;
            Ok(guard.cursor().cloned())
        }
        None => read_feedback_cursor(feedback_cursor_path(store).as_path()),
    }
}

#[derive(Debug, Clone)]
enum FeedbackCursorStorage {
    Turso(TursoStoreBackend),
    JsonFile(PathBuf),
}

impl FeedbackCursorStorage {
    fn for_store(store: &FileStore) -> Self {
        match store.turso_backend() {
            Some(backend) => Self::Turso(backend.clone()),
            None => Self::JsonFile(feedback_cursor_path(store)),
        }
    }

    fn read_unlocked(&self) -> Result<Option<FeedbackCursor>> {
        match self {
            Self::Turso(backend) => backend.read_feedback_cursor(),
            Self::JsonFile(path) => read_feedback_cursor_unlocked(path),
        }
    }

    fn write(&self, cursor: &FeedbackCursor) -> Result<()> {
        match self {
            Self::Turso(backend) => backend.write_feedback_cursor(cursor),
            Self::JsonFile(path) => write_feedback_cursor_atomically(path, cursor),
        }
    }
}

#[derive(Debug)]
struct ValidatedFeedbackCursor {
    checkpoint_len: usize,
    pending_record_ids: HashSet<String>,
}

pub(crate) struct FeedbackCursorReadGuard {
    lock_file: File,
    cursor: Option<FeedbackCursor>,
}

impl FeedbackCursorReadGuard {
    pub(crate) fn acquire_for_store(store: &FileStore) -> Result<Self> {
        let lock_file = open_feedback_cursor_lock(feedback_cursor_path(store).as_path())?;
        lock_file.lock_shared()?;
        let cursor = FeedbackCursorStorage::for_store(store).read_unlocked()?;
        Ok(Self { lock_file, cursor })
    }

    pub(crate) fn acquire(path: &Path) -> Result<Self> {
        let lock_file = open_feedback_cursor_lock(path)?;
        lock_file.lock_shared()?;
        let cursor = read_feedback_cursor_unlocked(path)?;
        Ok(Self { lock_file, cursor })
    }

    pub(crate) fn cursor(&self) -> Option<&FeedbackCursor> {
        self.cursor.as_ref()
    }
}

impl Drop for FeedbackCursorReadGuard {
    fn drop(&mut self) {
        let _ = self.lock_file.unlock();
    }
}

pub(crate) struct FeedbackCursorUpdateGuard {
    storage: FeedbackCursorStorage,
    lock_file: File,
    cursor: Option<FeedbackCursor>,
}

impl FeedbackCursorUpdateGuard {
    pub(crate) fn acquire_for_store(store: &FileStore) -> Result<Self> {
        let lock_file = open_feedback_cursor_lock(feedback_cursor_path(store).as_path())?;
        lock_file.lock_exclusive()?;
        let storage = FeedbackCursorStorage::for_store(store);
        let cursor = storage.read_unlocked()?;

        Ok(Self {
            storage,
            lock_file,
            cursor,
        })
    }

    #[cfg(test)]
    pub(crate) fn acquire(path: &Path) -> Result<Self> {
        let lock_file = open_feedback_cursor_lock(path)?;
        lock_file.lock_exclusive()?;
        let storage = FeedbackCursorStorage::JsonFile(path.to_path_buf());
        let cursor = storage.read_unlocked()?;

        Ok(Self {
            storage,
            lock_file,
            cursor,
        })
    }

    pub(crate) fn cursor(&self) -> Option<&FeedbackCursor> {
        self.cursor.as_ref()
    }

    pub(crate) fn prepare_reconciled_cursor_after_removal(
        &self,
        before_records: &[Record],
        removed_record_ids: &HashSet<&str>,
    ) -> Result<Option<FeedbackCursor>> {
        let Some(current) = self.cursor.as_ref() else {
            return Ok(None);
        };

        Ok(Some(reconcile_feedback_cursor_after_removal(
            current,
            before_records,
            removed_record_ids,
        )?))
    }

    pub(crate) fn write_prepared(self, cursor: &FeedbackCursor) -> Result<()> {
        self.storage.write(cursor)
    }

    pub(crate) fn commit(
        self,
        records: &[Record],
        exported_record_ids: &HashSet<String>,
    ) -> Result<()> {
        let current = self.storage.read_unlocked()?;
        let next = advance_feedback_cursor(current.as_ref(), records, exported_record_ids)?;
        self.storage.write(&next)
    }
}

impl Drop for FeedbackCursorUpdateGuard {
    fn drop(&mut self) {
        let _ = self.lock_file.unlock();
    }
}

pub(crate) fn acquire_feedback_cursor_workflow_lock(store: &FileStore) -> Result<File> {
    let lock_file = open_feedback_cursor_lock(feedback_cursor_path(store).as_path())?;
    lock_file.lock_exclusive()?;
    Ok(lock_file)
}

pub(crate) fn feedback_since_filter_for_cursor(
    cursor: Option<&FeedbackCursor>,
    records: &[Record],
) -> Result<FeedbackSinceFilter> {
    match cursor {
        Some(cursor) => {
            validate_feedback_cursor(cursor, records)?;
            Ok(FeedbackSinceFilter::Cursor(cursor.clone()))
        }
        None => {
            logical_record_indices(records)?;
            Ok(FeedbackSinceFilter::All)
        }
    }
}

pub fn read_feedback_cursor(path: &Path) -> Result<Option<FeedbackCursor>> {
    let guard = FeedbackCursorReadGuard::acquire(path)?;
    Ok(guard.cursor().cloned())
}

pub(crate) fn feedback_cursor_lock_path(cursor_path: &Path) -> PathBuf {
    let file_name = cursor_path
        .file_name()
        .unwrap_or_else(|| OsStr::new(FEEDBACK_CURSOR_FILE));
    let mut lock_name = file_name.to_os_string();
    lock_name.push(".lock");
    cursor_path.with_file_name(lock_name)
}

pub(crate) fn advance_feedback_cursor(
    previous: Option<&FeedbackCursor>,
    records: &[Record],
    exported_record_ids: &HashSet<String>,
) -> Result<FeedbackCursor> {
    let (checkpoint_len, mut pending_record_ids) = match previous {
        Some(cursor) => {
            let validated = validate_feedback_cursor(cursor, records)?;
            (validated.checkpoint_len, validated.pending_record_ids)
        }
        None => {
            logical_record_indices(records)?;
            (0, HashSet::new())
        }
    };
    let record_indices = logical_record_indices(records)?;

    for exported_id in exported_record_ids {
        let index = record_indices.get(exported_id.as_str()).ok_or_else(|| {
            anyhow!(
                "Cannot advance feedback cursor: exported record ID {exported_id:?} is absent from the transaction snapshot"
            )
        })?;

        if *index < checkpoint_len && !pending_record_ids.contains(exported_id) {
            return Err(anyhow!(
                "Cannot advance feedback cursor: exported record ID {exported_id:?} was already delivered"
            ));
        }
    }

    pending_record_ids.extend(
        records[checkpoint_len..]
            .iter()
            .map(|record| record.id.clone()),
    );
    pending_record_ids.retain(|id| !exported_record_ids.contains(id));
    let mut pending_record_ids = pending_record_ids.into_iter().collect::<Vec<_>>();
    pending_record_ids.sort_unstable();

    Ok(FeedbackCursor {
        version: FEEDBACK_CURSOR_SCHEMA_VERSION,
        checkpoint: feedback_cursor_checkpoint(records)?,
        pending_record_ids,
    })
}

pub(crate) fn reconcile_feedback_cursor_after_removal(
    cursor: &FeedbackCursor,
    before_records: &[Record],
    removed_record_ids: &HashSet<&str>,
) -> Result<FeedbackCursor> {
    let validated = validate_feedback_cursor(cursor, before_records)?;
    let surviving_prefix: Vec<&Record> = before_records[..validated.checkpoint_len]
        .iter()
        .filter(|record| !removed_record_ids.contains(record.id.as_str()))
        .collect();
    let mut pending_record_ids: Vec<String> = validated
        .pending_record_ids
        .into_iter()
        .filter(|id| !removed_record_ids.contains(id.as_str()))
        .collect();
    pending_record_ids.sort_unstable();

    let record_count = u64::try_from(surviving_prefix.len()).map_err(|_error| {
        anyhow!(
            "Cannot reconcile feedback cursor: prefix length {} exceeds cursor capacity",
            surviving_prefix.len()
        )
    })?;
    let mut hasher = Sha256::new();
    hasher.update(FEEDBACK_CURSOR_DIGEST_DOMAIN);

    for record in &surviving_prefix {
        let length = u64::try_from(record.id.len()).map_err(|_error| {
            anyhow!(
                "Cannot hash feedback cursor record ID {:?}: byte length exceeds cursor capacity",
                record.id
            )
        })?;
        hasher.update(length.to_be_bytes());
        hasher.update(record.id.as_bytes());
    }

    let checkpoint = FeedbackCursorCheckpoint {
        record_count,
        last_record_id: surviving_prefix.last().map(|record| record.id.clone()),
        record_ids_sha256: hex_digest(hasher.finalize()),
    };

    Ok(FeedbackCursor {
        version: FEEDBACK_CURSOR_SCHEMA_VERSION,
        checkpoint,
        pending_record_ids,
    })
}

fn open_feedback_cursor_lock(path: &Path) -> Result<File> {
    let parent = feedback_cursor_parent(path);
    fs::create_dir_all(parent)?;

    Ok(OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(feedback_cursor_lock_path(path))?)
}

fn feedback_cursor_parent(path: &Path) -> &Path {
    path.parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
}

fn read_feedback_cursor_unlocked(path: &Path) -> Result<Option<FeedbackCursor>> {
    let content = match fs::read_to_string(path) {
        Ok(content) => content,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let trimmed = content.trim();

    if trimmed.is_empty() {
        return Err(anyhow!(
            "Invalid feedback cursor at {}: cursor file is empty",
            path.display()
        ));
    }

    let cursor = serde_json::from_str::<FeedbackCursor>(trimmed).map_err(|error| {
        anyhow!(
            "Invalid feedback cursor at {}: expected feedback cursor schema v{FEEDBACK_CURSOR_SCHEMA_VERSION} ({error})",
            path.display()
        )
    })?;
    validate_feedback_cursor_shape(&cursor)?;
    Ok(Some(cursor))
}

pub(crate) fn validate_feedback_cursor_shape(cursor: &FeedbackCursor) -> Result<()> {
    if cursor.version != FEEDBACK_CURSOR_SCHEMA_VERSION {
        return Err(anyhow!(
            "Unsupported feedback cursor version {}; expected {}",
            cursor.version,
            FEEDBACK_CURSOR_SCHEMA_VERSION
        ));
    }

    match (
        cursor.checkpoint.record_count,
        cursor.checkpoint.last_record_id.as_ref(),
    ) {
        (0, Some(_)) => {
            return Err(anyhow!(
                "Invalid feedback cursor checkpoint: empty checkpoint must not contain a tail record ID"
            ));
        }
        (count, None) if count > 0 => {
            return Err(anyhow!(
                "Invalid feedback cursor checkpoint: non-empty checkpoint must contain a tail record ID"
            ));
        }
        _ => {}
    }

    if cursor
        .pending_record_ids
        .windows(2)
        .any(|ids| ids[0] >= ids[1])
    {
        return Err(anyhow!(
            "Invalid feedback cursor: pending record IDs must be sorted and unique"
        ));
    }

    Ok(())
}

fn validate_feedback_cursor(
    cursor: &FeedbackCursor,
    records: &[Record],
) -> Result<ValidatedFeedbackCursor> {
    validate_feedback_cursor_shape(cursor)?;
    logical_record_indices(records)?;
    let checkpoint_len = usize::try_from(cursor.checkpoint.record_count).map_err(|_error| {
        anyhow!(
            "Invalid feedback cursor checkpoint: record count {} does not fit this platform",
            cursor.checkpoint.record_count
        )
    })?;

    if checkpoint_len > records.len() {
        return Err(anyhow!(
            "Invalid feedback cursor checkpoint: record count {} exceeds the current database length {}",
            checkpoint_len,
            records.len()
        ));
    }

    let prefix = &records[..checkpoint_len];
    let expected_last_record_id = prefix.last().map(|record| record.id.as_str());

    if cursor.checkpoint.last_record_id.as_deref() != expected_last_record_id {
        return Err(anyhow!(
            "Invalid feedback cursor checkpoint: tail record ID does not match the database prefix"
        ));
    }

    let expected_digest = feedback_cursor_prefix_digest(prefix)?;

    if cursor.checkpoint.record_ids_sha256 != expected_digest {
        return Err(anyhow!(
            "Invalid feedback cursor checkpoint: record ID digest does not match the database prefix"
        ));
    }

    let prefix_ids = prefix
        .iter()
        .map(|record| record.id.as_str())
        .collect::<HashSet<_>>();
    let mut pending_record_ids = HashSet::with_capacity(cursor.pending_record_ids.len());

    for pending_id in &cursor.pending_record_ids {
        if !prefix_ids.contains(pending_id.as_str()) {
            return Err(anyhow!(
                "Invalid feedback cursor: pending record ID {pending_id:?} is outside the checkpoint prefix"
            ));
        }

        if !pending_record_ids.insert(pending_id.clone()) {
            return Err(anyhow!(
                "Invalid feedback cursor: duplicate pending record ID {pending_id:?}"
            ));
        }
    }

    Ok(ValidatedFeedbackCursor {
        checkpoint_len,
        pending_record_ids,
    })
}

fn logical_record_indices(records: &[Record]) -> Result<HashMap<&str, usize>> {
    let mut record_indices = HashMap::with_capacity(records.len());

    for (index, record) in records.iter().enumerate() {
        if record_indices.insert(record.id.as_str(), index).is_some() {
            return Err(anyhow!(
                "Invalid review database: duplicate feedback record ID {:?}",
                record.id
            ));
        }
    }

    Ok(record_indices)
}

fn feedback_cursor_checkpoint(records: &[Record]) -> Result<FeedbackCursorCheckpoint> {
    let record_count = u64::try_from(records.len()).map_err(|_error| {
        anyhow!(
            "Cannot advance feedback cursor: database length {} exceeds cursor capacity",
            records.len()
        )
    })?;

    Ok(FeedbackCursorCheckpoint {
        record_count,
        last_record_id: records.last().map(|record| record.id.clone()),
        record_ids_sha256: feedback_cursor_prefix_digest(records)?,
    })
}

fn feedback_cursor_prefix_digest(records: &[Record]) -> Result<String> {
    let mut hasher = Sha256::new();
    hasher.update(FEEDBACK_CURSOR_DIGEST_DOMAIN);

    for record in records {
        let length = u64::try_from(record.id.len()).map_err(|_error| {
            anyhow!(
                "Cannot hash feedback cursor record ID {:?}: byte length exceeds cursor capacity",
                record.id
            )
        })?;
        hasher.update(length.to_be_bytes());
        hasher.update(record.id.as_bytes());
    }

    Ok(hex_digest(hasher.finalize()))
}

fn write_feedback_cursor_atomically(path: &Path, cursor: &FeedbackCursor) -> Result<()> {
    write_feedback_cursor_atomically_with(path, cursor, |_| Ok(()))
}

fn write_feedback_cursor_atomically_with<F>(
    path: &Path,
    cursor: &FeedbackCursor,
    before_rename: F,
) -> Result<()>
where
    F: FnOnce(&Path) -> Result<()>,
{
    let mut serialized = serde_json::to_vec(cursor)?;
    serialized.push(b'\n');
    crate::fs_atomic::replace(path, &serialized, before_rename)
}

pub fn resolve_allowed_revisions(
    diff_selection: &ReviewDiffSelection,
) -> Result<Option<HashSet<String>>> {
    let Some(diff_targets) = diff_selection.targets() else {
        return Ok(None);
    };

    let repo = vcs::repo_from_workdir()?;
    let mut allowed = HashSet::new();

    for target in diff_targets {
        match target {
            ReviewDiffTarget::Revision(revision) => {
                allowed.insert(resolve_revision_id(&repo, revision.as_str())?);
            }
            ReviewDiffTarget::MainDiff(range) | ReviewDiffTarget::RevisionRange(range) => {
                allowed.extend(revisions_in_range(
                    &repo,
                    range.start.as_str(),
                    range.end.as_str(),
                )?);
            }
        }
    }

    Ok(Some(allowed))
}

fn latest_verdicts_by_verdict_key(
    records: &[ResolvedFeedbackRecord<'_>],
) -> HashMap<FeedbackVerdictKey, &'static str> {
    let mut latest = HashMap::<FeedbackVerdictKey, (i64, usize, &'static str)>::new();

    for resolved in records {
        let record = resolved.record;
        let should_replace =
            latest
                .get(&resolved.verdict_key)
                .is_none_or(|(timestamp, existing_index, _)| {
                    record.timestamp > *timestamp
                        || (record.timestamp == *timestamp && resolved.index > *existing_index)
                });

        if should_replace {
            latest.insert(
                resolved.verdict_key.clone(),
                (record.timestamp, resolved.index, record.verdict.as_str()),
            );
        }
    }

    latest
        .into_iter()
        .map(|(target, (_, _, verdict))| (target, verdict))
        .collect()
}

fn resolve_revision_id(repo: &gix::Repository, revision: &str) -> Result<String> {
    let object = repo.rev_parse_single(revision)?;
    let commit = object
        .object()?
        .peel_to_commit()
        .map_err(|error| anyhow!("revision must resolve to a commit: {error}"))?;

    Ok(commit.id().detach().to_string())
}

fn revisions_in_range(repo: &gix::Repository, start: &str, end: &str) -> Result<HashSet<String>> {
    let start_id = resolve_revision_id(repo, start)?;
    let end_id = resolve_revision_id(repo, end)?;
    revisions_reachable_from_tip_with_hidden(repo, &end_id, &[start_id])
}

fn revisions_reachable_from_tip_with_hidden(
    repo: &gix::Repository,
    tip: &str,
    hidden: &[String],
) -> Result<HashSet<String>> {
    let tip_id = gix::hash::ObjectId::from_hex(tip.as_bytes())?;
    let hidden_ids = hidden
        .iter()
        .map(|revision| gix::hash::ObjectId::from_hex(revision.as_bytes()))
        .collect::<std::result::Result<Vec<_>, _>>()?;

    let mut revisions = HashSet::new();
    let walk = repo.rev_walk([tip_id]).with_hidden(hidden_ids).all()?;

    for info in walk {
        revisions.insert(info?.id.to_string());
    }

    Ok(revisions)
}

/// Whether `record` belongs to an allowed revision (`None` allows all). A
/// content review belongs to its `repo_ref` revision. A deletion review's
/// content lives on the comparison base, which the target's revision set
/// excludes, so a deletion record matches by the head that deleted it.
fn record_matches_allowed_revisions(record: &Record, allowed: Option<&HashSet<String>>) -> bool {
    let Some(allowed) = allowed else {
        return true;
    };

    match (
        &record.declaration_deletion,
        &record.block_deletion,
        &record.repo_ref,
    ) {
        (Some(deletion), _, _) => allowed.contains(deletion.head_revision.as_str()),
        (None, Some(deletion), _) => allowed.contains(deletion.head_revision.as_str()),
        (None, None, RepoRef::Vcs { revision, .. }) => allowed.contains(revision.as_str()),
        (None, None, RepoRef::Unknown) => false,
    }
}

fn snapshot_from_content_source(content_source: &ReviewContentSource) -> FeedbackSnapshot {
    match content_source {
        ReviewContentSource::Workdir => FeedbackSnapshot::Workdir,
        ReviewContentSource::Revision(revision) => {
            FeedbackSnapshot::Revision(revision.as_str().to_string())
        }
    }
}

fn discover_or_reuse_repo<'a>(
    cached_repo: &'a mut Option<gix::Repository>,
    repo_root: Option<&Path>,
) -> Result<&'a gix::Repository> {
    match cached_repo {
        Some(repo) => Ok(repo),
        None => {
            let repo = match repo_root {
                Some(root) => gix::discover(root)?,
                None => vcs::repo_from_workdir()?,
            };

            Ok(cached_repo.insert(repo))
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn resolve_feedback_context(
    record: &Record,
    default_snapshot: &FeedbackSnapshot,
    snapshot_files: &mut HashMap<FeedbackSnapshot, SnapshotFileCache>,
    scan_options: &ScanOptions,
    ignore_matcher: &DirectScanPathIgnoreMatcher,
    workdir_prefix: Option<&str>,
    repo_root: Option<&Path>,
    cached_repo: &mut Option<gix::Repository>,
) -> Result<ResolvedFeedbackContext> {
    for snapshot in candidate_snapshots_for_record(record, default_snapshot)
        .iter()
        .flatten()
    {
        let strict = snapshot == default_snapshot;
        let cache = match record.path_hint.as_ref() {
            // A path-hinted record binds only to that path, so loading it is
            // enough; other snapshots are tried before giving up.
            Some(path_hint) => snapshot_file_cache_for_path(
                snapshot_files,
                snapshot,
                path_hint,
                scan_options,
                ignore_matcher,
                workdir_prefix,
                repo_root,
                cached_repo,
                strict,
            )?,
            None => complete_snapshot_file_cache(
                snapshot_files,
                snapshot,
                scan_options,
                ignore_matcher,
                workdir_prefix,
                repo_root,
                cached_repo,
                strict,
            )?,
        };

        if let Some((file_path, block)) = resolve_record_in_files(record, &cache.files) {
            return Ok(ResolvedFeedbackContext {
                file_path: Some(file_path),
                block: Some(resolved_feedback_block_for_record(record, block)),
            });
        }
    }

    Ok(ResolvedFeedbackContext {
        file_path: record.path_hint.as_ref().map(RepoPath::to_string),
        block: None,
    })
}

fn scoped_feedback_block_for_record(record: &Record, block: &Block) -> Option<FeedbackBlockView> {
    let scope = record.comment_scope.as_ref()?;
    let context = record.comment_context.as_ref()?;
    let start_line = usize::try_from(scope.start_line).unwrap_or(usize::MAX);
    let end_line = usize::try_from(scope.end_line).unwrap_or(usize::MAX);

    if start_line >= end_line {
        return None;
    }

    Some(FeedbackBlockView {
        hash: block.hash.clone(),
        content: context.clone(),
        kind: block.kind,
        tags: block.tags.clone(),
        complexity: block.complexity,
        start_line,
        end_line,
        byte_span: None,
    })
}

fn resolved_feedback_block_for_record(record: &Record, unscoped: Block) -> ResolvedFeedbackBlock {
    match scoped_feedback_block_for_record(record, &unscoped) {
        Some(presentation) => ResolvedFeedbackBlock {
            unscoped,
            presentation,
            presentation_is_scoped: true,
        },
        None => ResolvedFeedbackBlock {
            presentation: FeedbackBlockView::from_canonical_block(&unscoped),
            unscoped,
            presentation_is_scoped: false,
        },
    }
}

fn scoped_unresolved_feedback_block_for_record(record: &Record) -> Option<FeedbackBlockView> {
    let scope = record.comment_scope.as_ref()?;
    let context = record.comment_context.as_ref()?;
    let hash = feedback_target_hash(record)?.clone();
    let start_line = usize::try_from(scope.start_line).unwrap_or(usize::MAX);
    let end_line = usize::try_from(scope.end_line).unwrap_or(usize::MAX);

    if start_line >= end_line {
        return None;
    }

    Some(FeedbackBlockView {
        hash,
        content: context.clone(),
        kind: BlockKind::Code,
        tags: Vec::new(),
        complexity: None,
        start_line,
        end_line,
        byte_span: None,
    })
}

fn candidate_snapshots_for_record(
    record: &Record,
    default_snapshot: &FeedbackSnapshot,
) -> [Option<FeedbackSnapshot>; 3] {
    let record_snapshot = match &record.repo_ref {
        RepoRef::Vcs { revision, .. } => {
            Some(FeedbackSnapshot::Revision(revision.as_str().to_string()))
        }
        RepoRef::Unknown => None,
    };
    let default_snapshot =
        (record_snapshot.as_ref() != Some(default_snapshot)).then(|| default_snapshot.clone());
    let workdir_snapshot = (!matches!(record_snapshot.as_ref(), Some(FeedbackSnapshot::Workdir))
        && !matches!(default_snapshot.as_ref(), Some(FeedbackSnapshot::Workdir)))
    .then_some(FeedbackSnapshot::Workdir);

    [record_snapshot, default_snapshot, workdir_snapshot]
}

fn load_snapshot_files_strict(
    snapshot: &FeedbackSnapshot,
    scan_options: &ScanOptions,
    ignore_matcher: &DirectScanPathIgnoreMatcher,
    workdir_prefix: Option<&str>,
    repo_root: Option<&Path>,
    cached_repo: &mut Option<gix::Repository>,
) -> Result<Vec<FileState>> {
    match snapshot {
        FeedbackSnapshot::Workdir => Ok(scanner::scan_directory(
            repo_root.unwrap_or_else(|| Path::new(".")),
            scan_options,
        )?
        .files),
        FeedbackSnapshot::Revision(revision) => {
            let repo = discover_or_reuse_repo(cached_repo, repo_root)?;
            Ok(vcs::file_states_in_revision(repo, revision, workdir_prefix, ignore_matcher)?.files)
        }
    }
}

fn load_snapshot_files_for_paths_strict(
    snapshot: &FeedbackSnapshot,
    paths: &HashSet<RepoPath>,
    scan_options: &ScanOptions,
    ignore_matcher: &DirectScanPathIgnoreMatcher,
    workdir_prefix: Option<&str>,
    repo_root: Option<&Path>,
    cached_repo: &mut Option<gix::Repository>,
) -> Result<Vec<FileState>> {
    if paths.is_empty() {
        return Ok(Vec::new());
    }

    match snapshot {
        FeedbackSnapshot::Workdir => Ok(scanner::scan_paths(
            repo_root.unwrap_or_else(|| Path::new(".")),
            paths,
            scan_options,
        )?
        .files),
        FeedbackSnapshot::Revision(revision) => {
            let repo = discover_or_reuse_repo(cached_repo, repo_root)?;

            Ok(vcs::file_states_for_paths_in_revision(
                repo,
                revision,
                paths,
                workdir_prefix,
                ignore_matcher,
            )?
            .files)
        }
    }
}

fn load_snapshot_files_best_effort(
    snapshot: &FeedbackSnapshot,
    scan_options: &ScanOptions,
    ignore_matcher: &DirectScanPathIgnoreMatcher,
    workdir_prefix: Option<&str>,
    repo_root: Option<&Path>,
    cached_repo: &mut Option<gix::Repository>,
) -> Vec<FileState> {
    load_snapshot_files_strict(
        snapshot,
        scan_options,
        ignore_matcher,
        workdir_prefix,
        repo_root,
        cached_repo,
    )
    .unwrap_or_default()
}

fn load_snapshot_files_for_paths_best_effort(
    snapshot: &FeedbackSnapshot,
    paths: &HashSet<RepoPath>,
    scan_options: &ScanOptions,
    ignore_matcher: &DirectScanPathIgnoreMatcher,
    workdir_prefix: Option<&str>,
    repo_root: Option<&Path>,
    cached_repo: &mut Option<gix::Repository>,
) -> Vec<FileState> {
    load_snapshot_files_for_paths_strict(
        snapshot,
        paths,
        scan_options,
        ignore_matcher,
        workdir_prefix,
        repo_root,
        cached_repo,
    )
    .unwrap_or_default()
}

#[allow(clippy::too_many_arguments)]
fn snapshot_file_cache_for_path<'a>(
    snapshot_files: &'a mut HashMap<FeedbackSnapshot, SnapshotFileCache>,
    snapshot: &FeedbackSnapshot,
    path: &RepoPath,
    scan_options: &ScanOptions,
    ignore_matcher: &DirectScanPathIgnoreMatcher,
    workdir_prefix: Option<&str>,
    repo_root: Option<&Path>,
    cached_repo: &mut Option<gix::Repository>,
    strict: bool,
) -> Result<&'a SnapshotFileCache> {
    let cache = snapshot_files.entry(snapshot.clone()).or_default();

    if cache.complete || cache.attempted_paths.contains(path) {
        return Ok(cache);
    }

    let paths = HashSet::from([path.clone()]);
    let files = if strict {
        load_snapshot_files_for_paths_strict(
            snapshot,
            &paths,
            scan_options,
            ignore_matcher,
            workdir_prefix,
            repo_root,
            cached_repo,
        )?
    } else {
        load_snapshot_files_for_paths_best_effort(
            snapshot,
            &paths,
            scan_options,
            ignore_matcher,
            workdir_prefix,
            repo_root,
            cached_repo,
        )
    };
    merge_snapshot_files(cache, files);
    cache.attempted_paths.insert(path.clone());
    Ok(cache)
}

#[allow(clippy::too_many_arguments)]
fn complete_snapshot_file_cache<'a>(
    snapshot_files: &'a mut HashMap<FeedbackSnapshot, SnapshotFileCache>,
    snapshot: &FeedbackSnapshot,
    scan_options: &ScanOptions,
    ignore_matcher: &DirectScanPathIgnoreMatcher,
    workdir_prefix: Option<&str>,
    repo_root: Option<&Path>,
    cached_repo: &mut Option<gix::Repository>,
    strict: bool,
) -> Result<&'a SnapshotFileCache> {
    let already_complete = snapshot_files
        .get(snapshot)
        .is_some_and(|cache| cache.complete);

    if !already_complete {
        let mut files = if strict {
            load_snapshot_files_strict(
                snapshot,
                scan_options,
                ignore_matcher,
                workdir_prefix,
                repo_root,
                cached_repo,
            )?
        } else {
            load_snapshot_files_best_effort(
                snapshot,
                scan_options,
                ignore_matcher,
                workdir_prefix,
                repo_root,
                cached_repo,
            )
        };
        files.sort_by(|a, b| a.path.cmp(&b.path));
        let cache = snapshot_files.entry(snapshot.clone()).or_default();
        cache.files = files;
        cache.complete = true;
    }

    Ok(snapshot_files
        .get(snapshot)
        .unwrap_or_else(|| panic!("snapshot cache should contain {snapshot:?}")))
}

fn merge_snapshot_files(cache: &mut SnapshotFileCache, files: Vec<FileState>) {
    for file in files {
        match cache
            .files
            .binary_search_by(|existing| existing.path.cmp(&file.path))
        {
            Ok(index) => cache.files[index] = file,
            Err(index) => cache.files.insert(index, file),
        }
    }
}

/// Finds the record's block. A record with a path binds only to that path;
/// only path-less records may match by hash anywhere.
fn resolve_record_in_files(record: &Record, files: &[FileState]) -> Option<(String, Block)> {
    let block_in_file = |file: &FileState| -> Option<Block> {
        match &record.target {
            ReviewTargetRef::Block { hash } => {
                best_block_for_hash(file, hash, record.line_hint).cloned()
            }
            ReviewTargetRef::File { hash } if file.tree_hash == *hash => {
                best_block_for_file(file, record.line_hint).cloned()
            }
            ReviewTargetRef::File { .. }
            | ReviewTargetRef::Tree { .. }
            | ReviewTargetRef::Declaration { .. } => None,
        }
    };
    let resolve =
        |file: &FileState| block_in_file(file).map(|block| (file.path.as_str().to_string(), block));

    match record.path_hint.as_ref() {
        Some(path_hint) => files
            .binary_search_by(|file| file.path.cmp(path_hint))
            .ok()
            .and_then(|index| resolve(&files[index])),
        None => files.iter().find_map(resolve),
    }
}

fn best_block_for_hash<'a>(
    file: &'a FileState,
    hash: &TreeHash,
    line_hint: Option<u32>,
) -> Option<&'a Block> {
    let line_hint = line_hint.map(|line| line as usize);

    line_hint
        .and_then(|line| {
            file.blocks.iter().find(|block| {
                block.hash == *hash && block.start_line <= line && line < block.end_line
            })
        })
        .or_else(|| file.blocks.iter().find(|block| block.hash == *hash))
}

fn best_block_for_file(file: &FileState, line_hint: Option<u32>) -> Option<&Block> {
    let line_hint = line_hint.map(|line| line as usize);

    line_hint
        .and_then(|line| {
            file.blocks
                .iter()
                .find(|block| block.start_line <= line && line < block.end_line)
        })
        .or_else(|| file.blocks.first())
}

fn path_matches_feedback_selections(
    file_path: &str,
    explicit_selection: Option<&ReviewPathSelection>,
    changed_selection: Option<&ReviewPathSelection>,
) -> bool {
    let Ok(repo_path) = RepoPath::new(file_path) else {
        return false;
    };

    if let Some(selection) = explicit_selection
        && !selection.includes(&repo_path)
    {
        return false;
    }

    if let Some(selection) = changed_selection
        && !selection.includes(&repo_path)
    {
        return false;
    }

    true
}

fn unresolved_unscoped_feedback_block_for_record(record: &Record) -> Option<FeedbackBlockView> {
    let (start_line, end_line) = unresolved_block_line_range(record);

    Some(FeedbackBlockView {
        hash: feedback_target_hash(record)?.clone(),
        content: "[unresolved historical context]".to_string(),
        kind: BlockKind::Code,
        tags: Vec::new(),
        complexity: None,
        start_line,
        end_line,
        byte_span: None,
    })
}

fn unresolved_block_line_range(record: &Record) -> (usize, usize) {
    let start_line = record
        .line_hint
        .and_then(|line| usize::try_from(line).ok())
        .unwrap_or(0);

    (start_line, start_line.saturating_add(1))
}

fn feedback_target_hash(record: &Record) -> Option<&TreeHash> {
    match &record.target {
        ReviewTargetRef::Block { hash }
        | ReviewTargetRef::File { hash }
        | ReviewTargetRef::Tree { hash } => Some(hash),
        ReviewTargetRef::Declaration { .. } => None,
    }
}

fn should_skip_feedback_whitespace_only_by_default(
    block: &FeedbackBlockView,
    filters: &BlockFilters,
) -> bool {
    block.content.trim().is_empty() && !filters.only_contains(block.kind)
}

fn should_skip_feedback_imports_by_default(
    path: &str,
    block: &FeedbackBlockView,
    filters: &BlockFilters,
) -> bool {
    block.kind.is_import_like()
        && !path.ends_with("/lib.rs")
        && path != "lib.rs"
        && !filters.only_contains(block.kind)
}

fn record_matches_since(
    record: &Record,
    index: usize,
    since_filter: &FeedbackSinceFilter,
    validated_cursor: Option<&ValidatedFeedbackCursor>,
) -> bool {
    match since_filter {
        FeedbackSinceFilter::All => true,
        FeedbackSinceFilter::TimestampInclusive(timestamp) => record.timestamp >= *timestamp,
        FeedbackSinceFilter::Cursor(_) => validated_cursor.is_some_and(|cursor| {
            index >= cursor.checkpoint_len || cursor.pending_record_ids.contains(&record.id)
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::block::LineSpan;
    use crate::hashing::TreeHash;
    use crate::store::{BlockState, Identity, ReviewCheck, VcsSystem, Verdict};
    use std::iter::FromIterator;
    use std::sync::{
        Arc, Barrier,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    };
    use std::thread;
    use uuid::Uuid;

    struct FakeResolver {
        contexts: HashMap<String, ResolvedFeedbackContext>,
    }

    impl FeedbackContextResolver for FakeResolver {
        fn resolve_context(&mut self, record: &Record) -> Result<ResolvedFeedbackContext> {
            let mut context = self
                .contexts
                .get(&record.id)
                .cloned()
                .ok_or_else(|| anyhow!("missing fake context for {}", record.id))?;

            if let Some(block) = context.block.as_ref() {
                context.block = Some(resolved_feedback_block_for_record(
                    record,
                    block.unscoped.clone(),
                ));
            }

            Ok(context)
        }
    }

    #[test]
    fn collect_feedback_entries_filters_by_record_revision_membership() {
        let keep = build_record("keep", "aaaaaaa", "src/lib.rs", 10, Verdict::Comment);
        let skip = build_record("skip", "bbbbbbb", "src/lib.rs", 20, Verdict::Comment);
        let mut resolver = FakeResolver {
            contexts: HashMap::from_iter([(
                "keep".to_string(),
                resolved_context("src/lib.rs", "pub fn keep() {}\n"),
            )]),
        };
        let query = FeedbackQuery {
            filters: BlockFilters::default(),
            explicit_selection: None,
            changed_selection: None,
            allowed_revisions: Some(HashSet::from_iter(["aaaaaaa".to_string()])),
            include_approved: true,
        };

        let entries = collect_feedback_entries(
            &[keep.clone(), skip],
            &FeedbackSinceFilter::All,
            &query,
            &mut resolver,
        )
        .unwrap_or_else(|error| panic!("collection should succeed: {error}"));

        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].reviews.len(), 1);
        assert_eq!(entries[0].reviews[0].id, keep.id);
    }

    #[test]
    fn collect_feedback_entries_excludes_scoped_comment_after_later_full_block_approval() {
        let mut comment = build_record("comment", "aaaaaaa", "src/lib.rs", 10, Verdict::Comment);
        comment.comment_scope = Some(crate::store::CommentScope {
            start_line: 11,
            end_line: 12,
        });
        comment.comment_context = Some("    work();\n".to_string());
        let approval = build_record("approval", "aaaaaaa", "src/lib.rs", 20, Verdict::Approved);
        let canonical = resolved_context_with_span(
            "src/lib.rs",
            "fn core() {\n    work();\n}\n",
            LineSpan::new(10, 13),
        );
        let mut resolver = FakeResolver {
            contexts: HashMap::from_iter([
                ("comment".to_string(), canonical.clone()),
                ("approval".to_string(), canonical),
            ]),
        };

        let entries = collect_feedback_entries(
            &[comment, approval],
            &FeedbackSinceFilter::All,
            &unapproved_feedback_query(),
            &mut resolver,
        )
        .unwrap_or_else(|error| panic!("collection should succeed: {error}"));

        assert!(entries.is_empty());
    }

    #[test]
    fn collect_feedback_entries_orders_same_start_entries_deterministically() {
        let scoped_comment = |id: &str, timestamp: i64, end_line: u32, context: &str| {
            let mut record = build_record(id, "aaaaaaa", "src/lib.rs", timestamp, Verdict::Comment);
            record.comment_scope = Some(crate::store::CommentScope {
                start_line: 11,
                end_line,
            });
            record.comment_context = Some(context.to_string());
            record
        };
        // Inserted longest-first so only the sort, not input order, decides.
        let records = [
            scoped_comment("wide", 10, 13, "    a();\n    b();\n"),
            scoped_comment("narrow-b", 30, 12, "    b();\n"),
            scoped_comment("narrow-a", 20, 12, "    a();\n"),
        ];
        let canonical = resolved_context_with_span(
            "src/lib.rs",
            "fn core() {\n    a();\n    b();\n}\n",
            LineSpan::new(10, 14),
        );

        for _ in 0..32 {
            let mut resolver = FakeResolver {
                contexts: records
                    .iter()
                    .map(|record| (record.id.clone(), canonical.clone()))
                    .collect(),
            };
            let entries = collect_feedback_entries(
                &records,
                &FeedbackSinceFilter::All,
                &unapproved_feedback_query(),
                &mut resolver,
            )
            .unwrap_or_else(|error| panic!("collection should succeed: {error}"));

            let ids = entries
                .iter()
                .map(|entry| entry.reviews[0].id.as_str())
                .collect::<Vec<_>>();
            assert_eq!(ids, vec!["narrow-a", "narrow-b", "wide"]);
        }
    }

    #[test]
    fn collect_feedback_entries_ignores_approvals_outside_allowed_revisions() {
        let comment = build_record("comment", "aaaaaaa", "src/lib.rs", 10, Verdict::Comment);
        let approval = build_record("approval", "bbbbbbb", "src/lib.rs", 20, Verdict::Approved);
        let context = resolved_context("src/lib.rs", "pub fn core() {}\n");
        let mut resolver = FakeResolver {
            contexts: HashMap::from_iter([
                ("comment".to_string(), context.clone()),
                ("approval".to_string(), context),
            ]),
        };
        let query = FeedbackQuery {
            filters: BlockFilters::default(),
            explicit_selection: None,
            changed_selection: None,
            allowed_revisions: Some(HashSet::from_iter(["aaaaaaa".to_string()])),
            include_approved: false,
        };

        let entries = collect_feedback_entries(
            &[comment.clone(), approval],
            &FeedbackSinceFilter::All,
            &query,
            &mut resolver,
        )
        .unwrap_or_else(|error| panic!("collection should succeed: {error}"));

        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].reviews.len(), 1);
        assert_eq!(entries[0].reviews[0].id, comment.id);
    }

    #[test]
    fn collect_feedback_entries_keeps_distinct_same_scope_diff_comments_for_one_target() {
        let mut removed = build_record("removed", "aaaaaaa", "src/lib.rs", 10, Verdict::Comment);
        removed.comment_scope = Some(crate::store::CommentScope {
            start_line: 11,
            end_line: 12,
        });
        removed.comment_context = Some("-before\n".to_string());
        removed.comment_anchor = Some(crate::store::CommentAnchor::Diff(
            crate::store::DiffCommentAnchor {
                revision: crate::store::CommitId::new("aaaaaaa")
                    .unwrap_or_else(|error| panic!("valid test revision: {error}")),
                path: RepoPath::new("src/lib.rs")
                    .unwrap_or_else(|error| panic!("valid repo path: {error}")),
                rows: vec![crate::store::DiffCommentAnchorRow {
                    kind: crate::store::CommentAnchorDiffLineKind::Removed,
                    old_line: Some(11),
                    new_line: None,
                }],
            },
        ));
        let mut added = build_record("added", "aaaaaaa", "src/lib.rs", 20, Verdict::Comment);
        added.comment_scope = removed.comment_scope.clone();
        added.comment_context = Some("+after\n".to_string());
        added.comment_anchor = Some(crate::store::CommentAnchor::Diff(
            crate::store::DiffCommentAnchor {
                revision: crate::store::CommitId::new("aaaaaaa")
                    .unwrap_or_else(|error| panic!("valid test revision: {error}")),
                path: RepoPath::new("src/lib.rs")
                    .unwrap_or_else(|error| panic!("valid repo path: {error}")),
                rows: vec![crate::store::DiffCommentAnchorRow {
                    kind: crate::store::CommentAnchorDiffLineKind::Added,
                    old_line: None,
                    new_line: Some(11),
                }],
            },
        ));
        let canonical = resolved_context_with_span(
            "src/lib.rs",
            "fn core() {\n    work();\n}\n",
            LineSpan::new(10, 13),
        );
        let mut resolver = FakeResolver {
            contexts: HashMap::from_iter([
                ("removed".to_string(), canonical.clone()),
                ("added".to_string(), canonical),
            ]),
        };

        let mut entries = collect_feedback_entries(
            &[removed, added],
            &FeedbackSinceFilter::All,
            &unapproved_feedback_query(),
            &mut resolver,
        )
        .unwrap_or_else(|error| panic!("collection should succeed: {error}"));
        entries.sort_by(|left, right| {
            left.block
                .as_ref()
                .unwrap()
                .content
                .cmp(&right.block.as_ref().unwrap().content)
        });

        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].block.as_ref().unwrap().content, "+after\n");
        assert_eq!(entries[0].reviews.len(), 1);
        assert_eq!(entries[0].reviews[0].id, "added");
        assert_eq!(entries[1].block.as_ref().unwrap().content, "-before\n");
        assert_eq!(entries[1].reviews.len(), 1);
        assert_eq!(entries[1].reviews[0].id, "removed");
    }

    #[test]
    fn collect_feedback_entries_excludes_approved_target_across_hint_precision() {
        let mut earlier = build_record("earlier", "aaaaaaa", "src/lib.rs", 10, Verdict::Comment);
        earlier.line_hint = Some(0);
        let mut later = build_record("later", "aaaaaaa", "src/lib.rs", 20, Verdict::Approved);
        later.line_hint = None;
        let context = resolved_context("src/lib.rs", "pub fn core() {}\n");
        let mut resolver = FakeResolver {
            contexts: HashMap::from_iter([
                ("earlier".to_string(), context.clone()),
                ("later".to_string(), context),
            ]),
        };
        let query = FeedbackQuery {
            filters: BlockFilters::default(),
            explicit_selection: None,
            changed_selection: None,
            allowed_revisions: None,
            include_approved: false,
        };

        let entries = collect_feedback_entries(
            &[earlier, later],
            &FeedbackSinceFilter::All,
            &query,
            &mut resolver,
        )
        .unwrap_or_else(|error| panic!("collection should succeed: {error}"));

        assert!(entries.is_empty());
    }

    #[test]
    fn collect_feedback_entries_keeps_scoped_comment_when_same_hash_in_other_path_is_approved() {
        let shared_hash = TreeHash::from_content("fn duplicate() {}\n");
        let mut comment = build_record("comment", "aaaaaaa", "src/a.rs", 10, Verdict::Comment);
        comment.target = ReviewTargetRef::Block {
            hash: shared_hash.clone(),
        };
        comment.comment_scope = Some(crate::store::CommentScope {
            start_line: 1,
            end_line: 2,
        });
        comment.comment_context = Some("fn duplicate() {}\n".to_string());
        let mut approval = build_record("approval", "aaaaaaa", "src/b.rs", 20, Verdict::Approved);
        approval.target = ReviewTargetRef::Block { hash: shared_hash };
        let canonical = "fn duplicate() {}\n";
        let mut resolver = FakeResolver {
            contexts: HashMap::from_iter([
                (
                    "comment".to_string(),
                    resolved_context_with_span("src/a.rs", canonical, LineSpan::new(0, 2)),
                ),
                (
                    "approval".to_string(),
                    resolved_context_with_span("src/b.rs", canonical, LineSpan::new(0, 2)),
                ),
            ]),
        };

        let entries = collect_feedback_entries(
            &[comment, approval],
            &FeedbackSinceFilter::All,
            &unapproved_feedback_query(),
            &mut resolver,
        )
        .unwrap_or_else(|error| panic!("collection should succeed: {error}"));

        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].file_path, "src/a.rs");
        assert_eq!(entries[0].block.as_ref().unwrap().content, canonical);
        assert_eq!(entries[0].reviews.len(), 1);
        assert_eq!(entries[0].reviews[0].id, "comment");
    }

    #[test]
    fn collect_feedback_entries_excludes_paged_file_comment_after_later_file_approval() {
        let file_hash = TreeHash::from_content("file target");
        let mut comment = build_record("comment", "aaaaaaa", "src/lib.rs", 10, Verdict::Comment);
        comment.target = ReviewTargetRef::File {
            hash: file_hash.clone(),
        };
        comment.line_hint = Some(11);
        comment.comment_scope = Some(crate::store::CommentScope {
            start_line: 11,
            end_line: 12,
        });
        comment.comment_context = Some("fn second() {}\n".to_string());
        let mut approval = build_record("approval", "aaaaaaa", "src/lib.rs", 20, Verdict::Approved);
        approval.target = ReviewTargetRef::File { hash: file_hash };
        approval.line_hint = None;
        let mut resolver = FakeResolver {
            contexts: HashMap::from_iter([
                (
                    "comment".to_string(),
                    resolved_context_with_span(
                        "src/lib.rs",
                        "fn second() {}\n",
                        LineSpan::new(10, 12),
                    ),
                ),
                (
                    "approval".to_string(),
                    resolved_context_with_span(
                        "src/lib.rs",
                        "fn first() {}\n",
                        LineSpan::new(0, 2),
                    ),
                ),
            ]),
        };

        let entries = collect_feedback_entries(
            &[comment, approval],
            &FeedbackSinceFilter::All,
            &unapproved_feedback_query(),
            &mut resolver,
        )
        .unwrap_or_else(|error| panic!("collection should succeed: {error}"));

        assert!(entries.is_empty());
    }

    #[test]
    fn collect_feedback_entries_intersects_explicit_and_changed_path_selections() {
        let keep = build_record("keep", "aaaaaaa", "src/keep.rs", 10, Verdict::Comment);
        let skip = build_record("skip", "aaaaaaa", "src/skip.rs", 20, Verdict::Comment);
        let mut resolver = FakeResolver {
            contexts: HashMap::from_iter([
                (
                    "keep".to_string(),
                    resolved_context("src/keep.rs", "pub fn keep() {}\n"),
                ),
                (
                    "skip".to_string(),
                    resolved_context("src/skip.rs", "pub fn skip() {}\n"),
                ),
            ]),
        };
        let query = FeedbackQuery {
            filters: BlockFilters::default(),
            explicit_selection: Some(ReviewPathSelection::scoped(
                HashSet::new(),
                vec![RepoPath::new("src").unwrap()],
                None,
            )),
            changed_selection: Some(ReviewPathSelection::scoped(
                HashSet::new(),
                Vec::new(),
                Some(HashSet::from_iter([crate::vcs::ChangedPath::identity(
                    RepoPath::new("src/keep.rs").unwrap(),
                )])),
            )),
            allowed_revisions: None,
            include_approved: true,
        };

        let entries = collect_feedback_entries(
            &[keep.clone(), skip],
            &FeedbackSinceFilter::All,
            &query,
            &mut resolver,
        )
        .unwrap_or_else(|error| panic!("collection should succeed: {error}"));

        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].file_path, "src/keep.rs");
        assert_eq!(entries[0].reviews[0].id, keep.id);
    }

    #[test]
    fn collect_feedback_entries_groups_reviews_and_sorts_by_timestamp() {
        let later = build_record("later", "aaaaaaa", "src/lib.rs", 20, Verdict::Comment);
        let earlier = build_record("earlier", "aaaaaaa", "src/lib.rs", 10, Verdict::Rejected);
        let context = resolved_context("src/lib.rs", "pub fn core() {}\n");
        let mut resolver = FakeResolver {
            contexts: HashMap::from_iter([
                ("later".to_string(), context.clone()),
                ("earlier".to_string(), context),
            ]),
        };
        let query = FeedbackQuery {
            filters: BlockFilters::default(),
            explicit_selection: None,
            changed_selection: None,
            allowed_revisions: None,
            include_approved: true,
        };

        let entries = collect_feedback_entries(
            &[later, earlier],
            &FeedbackSinceFilter::All,
            &query,
            &mut resolver,
        )
        .unwrap_or_else(|error| panic!("collection should succeed: {error}"));

        assert_eq!(entries.len(), 1);
        assert_eq!(
            entries[0]
                .reviews
                .iter()
                .map(|record| record.id.as_str())
                .collect::<Vec<_>>(),
            vec!["earlier", "later"]
        );
    }

    #[test]
    fn feedback_cursor_keeps_filtered_lower_timestamp_gap() {
        let newer_selected = build_record(
            "newer-selected",
            "aaaaaaa",
            "src/a.rs",
            2_000,
            Verdict::Comment,
        );
        let older_filtered = build_record(
            "older-filtered",
            "aaaaaaa",
            "src/b.rs",
            1_000,
            Verdict::Comment,
        );
        let records = vec![newer_selected, older_filtered];
        let cursor = advance_feedback_cursor(
            None,
            &records,
            &HashSet::from_iter(["newer-selected".to_string()]),
        )
        .unwrap_or_else(|error| panic!("cursor advance should succeed: {error}"));

        assert_eq!(cursor.pending_record_ids, vec!["older-filtered"]);

        let entries = collect_feedback_entries(
            &records,
            &FeedbackSinceFilter::Cursor(cursor),
            &unfiltered_feedback_query(),
            &mut fake_resolver_for(&records),
        )
        .unwrap_or_else(|error| panic!("collection should succeed: {error}"));
        assert_eq!(feedback_entry_ids(&entries), vec!["older-filtered"]);
    }

    #[test]
    fn feedback_cursor_keeps_same_second_ids_independent() {
        let first = build_record("first", "aaaaaaa", "src/a.rs", 1_000, Verdict::Comment);
        let second = build_record("second", "aaaaaaa", "src/b.rs", 1_000, Verdict::Comment);
        let records = vec![first, second];
        let cursor =
            advance_feedback_cursor(None, &records, &HashSet::from_iter(["first".to_string()]))
                .unwrap_or_else(|error| panic!("first cursor advance should succeed: {error}"));

        let entries = collect_feedback_entries(
            &records,
            &FeedbackSinceFilter::Cursor(cursor.clone()),
            &unfiltered_feedback_query(),
            &mut fake_resolver_for(&records),
        )
        .unwrap_or_else(|error| panic!("collection should succeed: {error}"));
        assert_eq!(feedback_entry_ids(&entries), vec!["second"]);

        let drained = advance_feedback_cursor(
            Some(&cursor),
            &records,
            &HashSet::from_iter(["second".to_string()]),
        )
        .unwrap_or_else(|error| panic!("second cursor advance should succeed: {error}"));
        let entries = collect_feedback_entries(
            &records,
            &FeedbackSinceFilter::Cursor(drained),
            &unfiltered_feedback_query(),
            &mut fake_resolver_for(&records),
        )
        .unwrap_or_else(|error| panic!("collection should succeed: {error}"));
        assert!(entries.is_empty());
    }

    #[test]
    fn feedback_cursor_keeps_backdated_appended_record() {
        let initial = build_record("initial", "aaaaaaa", "src/a.rs", 2_000, Verdict::Comment);
        let appended = build_record("appended", "aaaaaaa", "src/b.rs", 1_000, Verdict::Comment);
        let first_snapshot = vec![initial.clone()];
        let cursor = advance_feedback_cursor(
            None,
            &first_snapshot,
            &HashSet::from_iter(["initial".to_string()]),
        )
        .unwrap_or_else(|error| panic!("initial cursor advance should succeed: {error}"));
        let records = vec![initial, appended];

        let entries = collect_feedback_entries(
            &records,
            &FeedbackSinceFilter::Cursor(cursor),
            &unfiltered_feedback_query(),
            &mut fake_resolver_for(&records),
        )
        .unwrap_or_else(|error| panic!("collection should succeed: {error}"));
        assert_eq!(feedback_entry_ids(&entries), vec!["appended"]);
    }

    #[test]
    fn resolve_record_in_files_uses_line_hint_for_duplicate_block_hashes() {
        let first = Block::new(
            "fn duplicate() {}\n".to_string(),
            BlockKind::Function,
            LineSpan::new(1, 2),
            ByteSpan::new(0, "fn duplicate() {}\n".len()),
        );
        let second = Block::new(
            "fn duplicate() {}\n".to_string(),
            BlockKind::Function,
            LineSpan::new(10, 11),
            ByteSpan::new(100, 100 + "fn duplicate() {}\n".len()),
        );
        let file = FileState::from_text(
            RepoPath::new("src/lib.rs").unwrap(),
            crate::analysis::Language::Rust,
            b"fn duplicate() {}\n\nfn duplicate() {}\n",
            vec![first.clone(), second.clone()],
        );
        let mut record = build_record("duplicate", "aaaaaaa", "src/lib.rs", 10, Verdict::Comment);
        record.target = ReviewTargetRef::Block { hash: first.hash };
        record.line_hint = Some(10);

        let (_, block) = resolve_record_in_files(&record, &[file])
            .unwrap_or_else(|| panic!("expected duplicate block to resolve"));

        assert_eq!(block.start_line, second.start_line);
    }

    #[test]
    fn resolve_record_in_files_does_not_bind_tree_target_to_arbitrary_child() {
        let block = Block::new(
            "fn child() {}\n".to_string(),
            BlockKind::Function,
            LineSpan::new(0, 1),
            ByteSpan::new(0, "fn child() {}\n".len()),
        );
        let file = FileState::from_text(
            RepoPath::new("src/child.rs").unwrap(),
            crate::analysis::Language::Rust,
            b"fn child() {}\n",
            vec![block],
        );
        let mut record = build_record("tree", "aaaaaaa", "src", 10, Verdict::Comment);
        record.target = ReviewTargetRef::Tree {
            hash: TreeHash::new("unrelated-tree"),
        };

        assert!(resolve_record_in_files(&record, &[file]).is_none());
    }

    #[test]
    fn candidate_snapshots_keep_record_default_workdir_order_without_duplicates() {
        let record = build_record("record", "aaaaaaa", "src/lib.rs", 10, Verdict::Comment);

        assert_eq!(
            candidate_snapshots_for_record(
                &record,
                &FeedbackSnapshot::Revision("aaaaaaa".to_string()),
            )
            .into_iter()
            .flatten()
            .collect::<Vec<_>>(),
            vec![
                FeedbackSnapshot::Revision("aaaaaaa".to_string()),
                FeedbackSnapshot::Workdir,
            ]
        );
        assert_eq!(
            candidate_snapshots_for_record(&record, &FeedbackSnapshot::Workdir)
                .into_iter()
                .flatten()
                .collect::<Vec<_>>(),
            vec![
                FeedbackSnapshot::Revision("aaaaaaa".to_string()),
                FeedbackSnapshot::Workdir,
            ]
        );

        let mut workdir_record = record;
        workdir_record.repo_ref = RepoRef::Unknown;
        assert_eq!(
            candidate_snapshots_for_record(&workdir_record, &FeedbackSnapshot::Workdir)
                .into_iter()
                .flatten()
                .collect::<Vec<_>>(),
            vec![FeedbackSnapshot::Workdir]
        );
    }

    #[test]
    fn merge_snapshot_files_replaces_paths_and_preserves_sorted_order() {
        let mut cache = SnapshotFileCache::default();
        merge_snapshot_files(
            &mut cache,
            vec![
                test_file_state("src/c.rs", b"fn c() {}\n"),
                test_file_state("src/a.rs", b"fn a() {}\n"),
                test_file_state("src/b.rs", b"fn old_b() {}\n"),
            ],
        );
        let replacement = test_file_state("src/b.rs", b"fn new_b() {}\n");
        let replacement_hash = replacement.tree_hash.clone();

        merge_snapshot_files(&mut cache, vec![replacement]);

        assert_eq!(
            cache
                .files
                .iter()
                .map(|file| file.path.as_str())
                .collect::<Vec<_>>(),
            vec!["src/a.rs", "src/b.rs", "src/c.rs"]
        );
        assert_eq!(cache.files[1].tree_hash, replacement_hash);
    }

    #[test]
    fn repo_resolver_uses_path_hint_without_full_workdir_scan() {
        let repo = trueflow_test_support::temp_test_dir("feedback_resolver_targeted");
        write_rust_file(&repo, "src/target.rs", "fn target() {}\n");
        write_rust_file(&repo, "src/unrelated.rs", "fn unrelated() {}\n");
        let hash = first_scanned_block_hash(&repo, "src/target.rs");
        let mut record = build_record("target", "aaaaaaa", "src/target.rs", 10, Verdict::Comment);
        record.repo_ref = RepoRef::Unknown;
        record.target = ReviewTargetRef::Block { hash };

        let scan_options = ScanOptions::default();
        let mut resolver = RepoFeedbackContextResolver::new_for_repo_root(
            &ReviewContentSource::Workdir,
            &scan_options,
            None,
            &repo,
        )
        .unwrap_or_else(|error| panic!("resolver construction should be lazy: {error}"));

        let context = resolver
            .resolve_context(&record)
            .unwrap_or_else(|error| panic!("context should resolve: {error}"));

        assert_eq!(context.file_path.as_deref(), Some("src/target.rs"));
        let cache = resolver
            .snapshot_files
            .get(&FeedbackSnapshot::Workdir)
            .unwrap_or_else(|| panic!("workdir cache should be present"));
        assert!(!cache.complete);
        assert_eq!(cache.files.len(), 1);
        assert_eq!(cache.files[0].path.as_str(), "src/target.rs");
        assert!(
            cache
                .attempted_paths
                .contains(&RepoPath::new("src/target.rs").unwrap())
        );
    }

    fn resolver_fallback_repo(name: &str) -> (std::path::PathBuf, TreeHash) {
        let repo = trueflow_test_support::temp_test_dir(name);
        write_rust_file(&repo, "src/target.rs", "fn target() {}\n");
        write_rust_file(&repo, "src/unrelated.rs", "fn unrelated() {}\n");
        let hash = first_scanned_block_hash(&repo, "src/target.rs");
        (repo, hash)
    }

    #[test]
    fn repo_resolver_falls_back_to_full_scan_for_pathless_record() {
        let (repo, hash) = resolver_fallback_repo("feedback_resolver_fallback");
        let mut record = build_record("target", "aaaaaaa", "src/moved.rs", 10, Verdict::Comment);
        record.repo_ref = RepoRef::Unknown;
        record.target = ReviewTargetRef::Block { hash };
        record.path_hint = None;

        let scan_options = ScanOptions::default();
        let mut resolver = RepoFeedbackContextResolver::new_for_repo_root(
            &ReviewContentSource::Workdir,
            &scan_options,
            None,
            &repo,
        )
        .unwrap_or_else(|error| panic!("resolver construction should be lazy: {error}"));

        let context = resolver
            .resolve_context(&record)
            .unwrap_or_else(|error| panic!("context should resolve after fallback: {error}"));

        assert_eq!(context.file_path.as_deref(), Some("src/target.rs"));
        let cache = resolver
            .snapshot_files
            .get(&FeedbackSnapshot::Workdir)
            .unwrap_or_else(|| panic!("workdir cache should be present"));
        assert!(cache.complete);
        assert_eq!(
            cache
                .files
                .iter()
                .map(|file| file.path.as_str())
                .collect::<Vec<_>>(),
            vec!["src/target.rs", "src/unrelated.rs"]
        );
    }

    #[test]
    fn repo_resolver_never_moves_path_hinted_record_to_same_hash_elsewhere() {
        let (repo, hash) = resolver_fallback_repo("feedback_resolver_path_bound");
        let mut record = build_record("target", "aaaaaaa", "src/moved.rs", 10, Verdict::Comment);
        record.repo_ref = RepoRef::Unknown;
        record.target = ReviewTargetRef::Block { hash };

        let scan_options = ScanOptions::default();
        let mut resolver = RepoFeedbackContextResolver::new_for_repo_root(
            &ReviewContentSource::Workdir,
            &scan_options,
            None,
            &repo,
        )
        .unwrap_or_else(|error| panic!("resolver construction should be lazy: {error}"));

        let context = resolver
            .resolve_context(&record)
            .unwrap_or_else(|error| panic!("unresolved context is not an error: {error}"));

        assert_eq!(context.file_path.as_deref(), Some("src/moved.rs"));
        assert!(context.block.is_none());
    }

    #[test]
    fn feedback_cursor_rejects_legacy_corrupt_and_unsupported_files() {
        let dir = trueflow_test_support::temp_test_dir("feedback_cursor_rejection");
        let path = dir.join("feedback.cursor");
        fs::create_dir_all(&dir).unwrap_or_else(|error| panic!("failed to create dir: {error}"));

        for content in [
            "1234\n",
            "{\"timestamp\":1234,\"record_ids_at_timestamp\":[]}\n",
            "\n",
            "{\n",
            "{\"version\":2,\"checkpoint\":{\"record_count\":0,\"last_record_id\":null,\"record_ids_sha256\":\"x\"},\"pending_record_ids\":[]}\n",
            "{\"version\":1,\"checkpoint\":{\"record_count\":0,\"last_record_id\":null,\"record_ids_sha256\":\"x\"},\"pending_record_ids\":[],\"unexpected\":true}\n",
            "{\"version\":1,\"checkpoint\":{\"record_count\":1,\"last_record_id\":null,\"record_ids_sha256\":\"x\"},\"pending_record_ids\":[]}\n",
        ] {
            fs::write(&path, content)
                .unwrap_or_else(|error| panic!("failed to write cursor fixture: {error}"));
            assert!(
                read_feedback_cursor(&path).is_err(),
                "cursor should reject {content:?}"
            );
        }

        fs::remove_file(&path).unwrap_or_else(|error| panic!("failed to remove cursor: {error}"));
        assert!(
            read_feedback_cursor(&path)
                .unwrap_or_else(|error| panic!("missing cursor should be accepted: {error}"))
                .is_none()
        );
    }

    #[test]
    fn feedback_cursor_rejects_inconsistent_and_outside_pending_ids() {
        let record = build_record("known", "aaaaaaa", "src/a.rs", 1, Verdict::Comment);
        let records = vec![record];
        let mut inconsistent = feedback_cursor_for_records(&records);
        inconsistent.checkpoint.last_record_id = None;
        assert!(
            feedback_since_filter_for_cursor(Some(&inconsistent), &records).is_err(),
            "a non-empty checkpoint without a tail ID must fail"
        );

        let mut outside_pending = feedback_cursor_for_records(&records);
        outside_pending.pending_record_ids = vec!["unknown".to_string()];
        assert!(
            feedback_since_filter_for_cursor(Some(&outside_pending), &records).is_err(),
            "pending IDs must occur in the checkpoint prefix"
        );
    }

    #[test]
    fn feedback_cursor_rejects_unsorted_or_duplicate_pending_ids() {
        let records = vec![
            build_record("first", "aaaaaaa", "src/a.rs", 1, Verdict::Comment),
            build_record("second", "aaaaaaa", "src/b.rs", 2, Verdict::Comment),
        ];
        let mut unsorted = feedback_cursor_for_records(&records);
        unsorted.pending_record_ids.reverse();
        assert!(
            feedback_since_filter_for_cursor(Some(&unsorted), &records).is_err(),
            "pending IDs must have deterministic sorted serialization"
        );

        let mut duplicate = feedback_cursor_for_records(&records);
        duplicate.pending_record_ids = vec!["first".to_string(), "first".to_string()];
        assert!(
            feedback_since_filter_for_cursor(Some(&duplicate), &records).is_err(),
            "pending IDs must be unique"
        );
    }

    #[test]
    fn feedback_cursor_rejects_prefix_mismatch() {
        let original = build_record("original", "aaaaaaa", "src/a.rs", 1, Verdict::Comment);
        let replaced = build_record("replaced", "aaaaaaa", "src/a.rs", 1, Verdict::Comment);
        let cursor = feedback_cursor_for_records(&[original]);

        assert!(
            feedback_since_filter_for_cursor(Some(&cursor), &[replaced]).is_err(),
            "a cursor checkpoint must match the exact logical record prefix"
        );
    }

    #[test]
    fn feedback_cursor_no_exported_entries_and_final_drain() {
        let first = build_record("first", "aaaaaaa", "src/a.rs", 2, Verdict::Comment);
        let second = build_record("second", "aaaaaaa", "src/b.rs", 1, Verdict::Comment);
        let records = vec![first, second];
        let pending = advance_feedback_cursor(None, &records, &HashSet::new())
            .unwrap_or_else(|error| panic!("empty export should advance cursor: {error}"));
        assert_eq!(pending.pending_record_ids, vec!["first", "second"]);

        let partially_drained = advance_feedback_cursor(
            Some(&pending),
            &records,
            &HashSet::from_iter(["first".to_string()]),
        )
        .unwrap_or_else(|error| panic!("partial drain should succeed: {error}"));
        assert_eq!(partially_drained.pending_record_ids, vec!["second"]);

        let drained = advance_feedback_cursor(
            Some(&partially_drained),
            &records,
            &HashSet::from_iter(["second".to_string()]),
        )
        .unwrap_or_else(|error| panic!("final drain should succeed: {error}"));
        assert!(drained.pending_record_ids.is_empty());
    }

    #[test]
    fn feedback_cursor_pre_rename_failure_preserves_complete_old_bytes() {
        let dir = trueflow_test_support::temp_test_dir("feedback_cursor_pre_rename_failure");
        let path = dir.join("feedback.cursor");
        let old_records = vec![build_record(
            "old",
            "aaaaaaa",
            "src/a.rs",
            1,
            Verdict::Comment,
        )];
        let old = feedback_cursor_for_records(&old_records);
        write_feedback_cursor_atomically(&path, &old)
            .unwrap_or_else(|error| panic!("initial cursor write should succeed: {error}"));
        let old_bytes = fs::read(&path)
            .unwrap_or_else(|error| panic!("failed to read initial cursor bytes: {error}"));

        let new_records = vec![
            old_records[0].clone(),
            build_record("new", "aaaaaaa", "src/b.rs", 2, Verdict::Comment),
        ];
        let new = feedback_cursor_for_records(&new_records);
        let result = write_feedback_cursor_atomically_with(&path, &new, |_| {
            Err(anyhow!("injected pre-rename failure"))
        });

        assert!(result.is_err());
        assert_eq!(
            fs::read(&path).unwrap_or_else(|error| panic!("failed to re-read cursor: {error}")),
            old_bytes
        );
        assert_eq!(
            read_feedback_cursor(&path)
                .unwrap_or_else(|error| panic!("old cursor must still parse: {error}")),
            Some(old)
        );
        let directory_entries = fs::read_dir(&dir)
            .unwrap_or_else(|error| panic!("failed to inspect cursor directory: {error}"))
            .map(|entry| entry.unwrap_or_else(|error| panic!("failed to read entry: {error}")))
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .collect::<Vec<_>>();
        assert!(
            directory_entries.iter().all(|name| !name.ends_with(".tmp")),
            "failed atomic writes must not leave a temporary cursor candidate"
        );
    }

    #[test]
    fn feedback_cursor_reader_writer_concurrency_observes_complete_states() {
        let dir = trueflow_test_support::temp_test_dir("feedback_cursor_reader_writer");
        let path = dir.join("feedback.cursor");
        let records = vec![
            build_record("first", "aaaaaaa", "src/a.rs", 1, Verdict::Comment),
            build_record("second", "aaaaaaa", "src/b.rs", 2, Verdict::Comment),
        ];
        FeedbackCursorUpdateGuard::acquire(&path)
            .unwrap_or_else(|error| panic!("initial writer lock should succeed: {error}"))
            .commit(&records, &HashSet::from_iter(["first".to_string()]))
            .unwrap_or_else(|error| panic!("initial commit should succeed: {error}"));
        let old = read_feedback_cursor(&path)
            .unwrap_or_else(|error| panic!("old cursor should parse: {error}"))
            .unwrap_or_else(|| panic!("old cursor should exist"));
        let new = advance_feedback_cursor(
            Some(&old),
            &records,
            &HashSet::from_iter(["second".to_string()]),
        )
        .unwrap_or_else(|error| panic!("expected new cursor should build: {error}"));

        let start = Arc::new(Barrier::new(2));
        let reads = Arc::new(AtomicUsize::new(0));
        let done = Arc::new(AtomicBool::new(false));
        let reader_path = path.clone();
        let reader_start = Arc::clone(&start);
        let reader_reads = Arc::clone(&reads);
        let reader_done = Arc::clone(&done);
        let reader_old = old;
        let reader_new = new;
        let reader = thread::spawn(move || {
            reader_start.wait();

            while !reader_done.load(Ordering::Acquire) {
                let observed = read_feedback_cursor(&reader_path).unwrap_or_else(|error| {
                    panic!("reader must see complete cursor state: {error}")
                });
                assert!(
                    observed == Some(reader_old.clone()) || observed == Some(reader_new.clone())
                );
                reader_reads.fetch_add(1, Ordering::Release);
                thread::yield_now();
            }
        });

        start.wait();
        FeedbackCursorUpdateGuard::acquire(&path)
            .unwrap_or_else(|error| panic!("writer lock should succeed: {error}"))
            .commit(&records, &HashSet::from_iter(["second".to_string()]))
            .unwrap_or_else(|error| panic!("writer commit should succeed: {error}"));
        done.store(true, Ordering::Release);
        reader
            .join()
            .unwrap_or_else(|_| panic!("reader thread must not panic"));
        assert!(reads.load(Ordering::Acquire) > 0);
    }

    #[test]
    fn feedback_cursor_writer_monotonic_merge() {
        let dir = trueflow_test_support::temp_test_dir("feedback_cursor_monotonic_merge");
        let path = dir.join("feedback.cursor");
        let records = vec![
            build_record("first", "aaaaaaa", "src/a.rs", 2, Verdict::Comment),
            build_record("second", "aaaaaaa", "src/b.rs", 1, Verdict::Comment),
        ];

        FeedbackCursorUpdateGuard::acquire(&path)
            .unwrap_or_else(|error| panic!("first writer lock should succeed: {error}"))
            .commit(&records, &HashSet::from_iter(["first".to_string()]))
            .unwrap_or_else(|error| panic!("first writer commit should succeed: {error}"));
        FeedbackCursorUpdateGuard::acquire(&path)
            .unwrap_or_else(|error| panic!("second writer lock should succeed: {error}"))
            .commit(&records, &HashSet::from_iter(["second".to_string()]))
            .unwrap_or_else(|error| panic!("second writer commit should merge: {error}"));

        let cursor = read_feedback_cursor(&path)
            .unwrap_or_else(|error| panic!("merged cursor should parse: {error}"))
            .unwrap_or_else(|| panic!("merged cursor should exist"));
        assert_eq!(cursor.checkpoint.record_count, 2);
        assert!(cursor.pending_record_ids.is_empty());
    }

    fn feedback_cursor_for_records(records: &[Record]) -> FeedbackCursor {
        advance_feedback_cursor(None, records, &HashSet::new())
            .unwrap_or_else(|error| panic!("cursor fixture should build: {error}"))
    }

    fn fake_resolver_for(records: &[Record]) -> FakeResolver {
        let contexts = records
            .iter()
            .map(|record| {
                let path = record
                    .path_hint
                    .as_ref()
                    .unwrap_or_else(|| panic!("cursor fixture record needs a path"))
                    .to_string();

                (
                    record.id.clone(),
                    resolved_context(&path, "pub fn feedback() {}\n"),
                )
            })
            .collect();

        FakeResolver { contexts }
    }

    fn feedback_entry_ids(entries: &[FeedbackEntry]) -> Vec<String> {
        entries
            .iter()
            .flat_map(|entry| entry.reviews.iter().map(|record| record.id.clone()))
            .collect()
    }

    fn unfiltered_feedback_query() -> FeedbackQuery {
        FeedbackQuery {
            filters: BlockFilters::default(),
            explicit_selection: None,
            changed_selection: None,
            allowed_revisions: None,
            include_approved: true,
        }
    }

    fn test_file_state(path: &str, content: &[u8]) -> FileState {
        FileState::from_text(
            RepoPath::new(path).unwrap_or_else(|error| panic!("valid repo path: {error}")),
            crate::analysis::Language::Rust,
            content,
            Vec::new(),
        )
    }

    fn write_rust_file(root: &Path, path: &str, content: &str) {
        let full_path = root.join(path);

        if let Some(parent) = full_path.parent() {
            fs::create_dir_all(parent)
                .unwrap_or_else(|error| panic!("failed to create test parent: {error}"));
        }

        fs::write(&full_path, content)
            .unwrap_or_else(|error| panic!("failed to write test file: {error}"));
    }

    fn first_scanned_block_hash(root: &Path, path: &str) -> TreeHash {
        let repo_path = RepoPath::new(path).unwrap_or_else(|error| panic!("valid path: {error}"));
        let paths = HashSet::from_iter([repo_path.clone()]);
        let files = scanner::scan_paths(root, &paths, &ScanOptions::default())
            .unwrap_or_else(|error| panic!("test scan should succeed: {error}"))
            .files;
        let file = files
            .iter()
            .find(|file| file.path == repo_path)
            .unwrap_or_else(|| panic!("test scan should include {path}"));

        file.blocks
            .first()
            .unwrap_or_else(|| panic!("test scan should find a block in {path}"))
            .hash
            .clone()
    }

    fn build_record(
        id: &str,
        revision: &str,
        path: &str,
        timestamp: i64,
        verdict: Verdict,
    ) -> Record {
        Record {
            id: id.to_string(),
            version: crate::store::CURRENT_VERSION,
            target: ReviewTargetRef::Block {
                hash: TreeHash::from_content(path),
            },
            check: ReviewCheck::review(),
            verdict,
            identity: Identity::Email {
                email: "dev@example.com".to_string(),
            },
            repo_ref: RepoRef::Vcs {
                system: VcsSystem::Git,
                revision: crate::store::CommitId::new(revision)
                    .unwrap_or_else(|error| panic!("valid test revision: {error}")),
            },
            block_state: BlockState::Committed,
            timestamp,
            path_hint: Some(
                RepoPath::new(path).unwrap_or_else(|error| panic!("valid repo path: {error}")),
            ),
            line_hint: Some(0),
            note: None,
            comment_scope: None,
            comment_context: None,
            comment_anchor: None,
            declaration_locator: None,
            declaration_deletion: None,
            block_deletion: None,
            tags: None,
            attestations: None,
        }
    }

    fn resolved_context(path: &str, content: &str) -> ResolvedFeedbackContext {
        ResolvedFeedbackContext {
            file_path: Some(path.to_string()),
            block: Some(fully_presented_feedback_block(Block::new(
                content.to_string(),
                BlockKind::Code,
                LineSpan::new(0, 1),
                ByteSpan::new(0, content.len()),
            ))),
        }
    }

    fn resolved_context_with_span(
        path: &str,
        content: &str,
        line_span: LineSpan,
    ) -> ResolvedFeedbackContext {
        ResolvedFeedbackContext {
            file_path: Some(path.to_string()),
            block: Some(fully_presented_feedback_block(Block::new(
                content.to_string(),
                BlockKind::Code,
                line_span,
                ByteSpan::new(0, content.len()),
            ))),
        }
    }

    fn fully_presented_feedback_block(unscoped: Block) -> ResolvedFeedbackBlock {
        ResolvedFeedbackBlock {
            presentation: FeedbackBlockView::from_canonical_block(&unscoped),
            unscoped,
            presentation_is_scoped: false,
        }
    }

    fn unapproved_feedback_query() -> FeedbackQuery {
        FeedbackQuery {
            filters: BlockFilters::default(),
            explicit_selection: None,
            changed_selection: None,
            allowed_revisions: None,
            include_approved: false,
        }
    }

    #[test]
    fn canonical_feedback_view_serializes_its_source_span() {
        let content = "fn canonical() {}\n";
        let block = Block::new(
            content.to_string(),
            BlockKind::Function,
            LineSpan::new(2, 3),
            ByteSpan::new(17, 17 + content.len()),
        );

        let value = serde_json::to_value(FeedbackBlockView::from_canonical_block(&block))
            .unwrap_or_else(|error| panic!("canonical feedback view should serialize: {error}"));

        assert_eq!(value["start_byte"].as_u64(), Some(17));
        assert_eq!(
            value["end_byte"].as_u64(),
            u64::try_from(17 + content.len()).ok()
        );
    }

    #[test]
    fn scoped_and_unresolved_feedback_views_omit_source_spans() {
        let content = "fn canonical() {}\n";
        let block = Block::new(
            content.to_string(),
            BlockKind::Function,
            LineSpan::new(2, 3),
            ByteSpan::new(17, 17 + content.len()),
        );
        let mut record = build_record("scoped", "aaaaaaa", "src/lib.rs", 10, Verdict::Comment);
        record.comment_scope = Some(crate::store::CommentScope {
            start_line: 7,
            end_line: 9,
        });
        record.comment_context = Some("rewritten feedback context\n".to_string());

        let scoped = scoped_feedback_block_for_record(&record, &block)
            .unwrap_or_else(|| panic!("expected scoped feedback view"));
        let unresolved = scoped_unresolved_feedback_block_for_record(&record)
            .unwrap_or_else(|| panic!("expected unresolved feedback view"));

        for view in [scoped, unresolved] {
            assert_eq!(view.byte_span, None);
            let value = serde_json::to_value(view)
                .unwrap_or_else(|error| panic!("detached feedback view should serialize: {error}"));
            assert!(value.get("start_byte").is_none());
            assert!(value.get("end_byte").is_none());
        }
    }

    #[test]
    fn turso_feedback_cursor_persists_in_db_and_reconciles_atomically_on_reset() {
        use crate::store::{ResolvedStoreSettings, ReviewStore, StoreBackendKind};

        let root =
            std::env::temp_dir().join(format!("trueflow_turso_feedback_cursor_{}", Uuid::new_v4()));
        fs::create_dir_all(&root).unwrap_or_else(|error| panic!("create root: {error}"));
        let store = FileStore::for_root_with_settings(
            root.clone(),
            &ResolvedStoreSettings {
                backend: StoreBackendKind::Turso,
                path: None,
            },
        )
        .unwrap_or_else(|error| panic!("open store: {error}"));

        let r1 = build_record("r1", "1111111", "src/a.rs", 10, Verdict::Comment);
        let r2 = build_record("r2", "2222222", "src/b.rs", 20, Verdict::Comment);
        let r3 = build_record("r3", "2222222", "src/c.rs", 30, Verdict::Comment);
        store
            .append_batch(&[r1.clone(), r2.clone(), r3.clone()])
            .unwrap_or_else(|error| panic!("append records: {error}"));

        assert!(
            read_feedback_cursor_for_store(&store)
                .unwrap_or_else(|error| panic!("initial cursor: {error}"))
                .is_none()
        );

        let guard = FeedbackCursorUpdateGuard::acquire_for_store(&store)
            .unwrap_or_else(|error| panic!("acquire guard: {error}"));
        let exported = HashSet::from(["r1".to_string()]);
        guard
            .commit(&[r1, r2.clone(), r3], &exported)
            .unwrap_or_else(|error| panic!("commit cursor: {error}"));

        assert!(
            !feedback_cursor_path(&store).exists(),
            "TursoDB backend must not create a sidecar .trueflow/feedback.cursor file"
        );
        let read_guard = FeedbackCursorReadGuard::acquire_for_store(&store)
            .unwrap_or_else(|error| panic!("read guard: {error}"));
        let cursor = read_guard
            .cursor()
            .unwrap_or_else(|| panic!("expected stored cursor"));
        assert_eq!(cursor.checkpoint.record_count, 3);
        assert_eq!(
            cursor.pending_record_ids,
            vec!["r2".to_string(), "r3".to_string()]
        );
        drop(read_guard);

        let removed = store
            .reset_records_with_cursor_reconcile(|rec| rec.id == "r3")
            .unwrap_or_else(|error| panic!("atomic reset: {error}"));
        assert_eq!(removed.removed_ids, vec!["r3".to_string()]);
        assert_eq!(removed.remaining_count, 2);

        let surviving = store
            .read_history()
            .unwrap_or_else(|error| panic!("read surviving: {error}"));
        let reconciled = read_feedback_cursor_for_store(&store)
            .unwrap_or_else(|error| panic!("read reconciled cursor: {error}"))
            .unwrap_or_else(|| panic!("expected reconciled cursor"));
        assert_eq!(reconciled.checkpoint.record_count, 2);
        assert_eq!(reconciled.pending_record_ids, vec!["r2".to_string()]);
        feedback_since_filter_for_cursor(Some(&reconciled), &surviving).unwrap_or_else(|error| {
            panic!("reconciled cursor must validate against surviving records: {error}")
        });
        assert_eq!(surviving[1].id, r2.id);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn jsonl_reset_waits_for_feedback_cursor_guard_when_no_cursor_file_exists() {
        use crate::store::{ResolvedStoreSettings, ReviewStore, StoreBackendKind};
        use std::sync::mpsc;
        use std::time::Duration;

        let root =
            std::env::temp_dir().join(format!("trueflow_jsonl_reset_cursor_{}", Uuid::new_v4()));
        fs::create_dir_all(&root).unwrap_or_else(|error| panic!("create root: {error}"));
        let store = FileStore::for_root_with_settings(
            root.clone(),
            &ResolvedStoreSettings {
                backend: StoreBackendKind::Jsonl,
                path: None,
            },
        )
        .unwrap_or_else(|error| panic!("open store: {error}"));
        let records = vec![
            build_record("r1", "1111111", "src/a.rs", 10, Verdict::Comment),
            build_record("r2", "2222222", "src/b.rs", 20, Verdict::Comment),
            build_record("r3", "2222222", "src/c.rs", 30, Verdict::Comment),
        ];
        store
            .append_batch(&records)
            .unwrap_or_else(|error| panic!("append records: {error}"));
        assert!(!feedback_cursor_path(&store).exists());

        // Simulates a first-ever `feedback --since last`: it holds the cursor
        // guard while exporting a snapshot and then commits over it.
        let guard = FeedbackCursorUpdateGuard::acquire_for_store(&store)
            .unwrap_or_else(|error| panic!("acquire guard: {error}"));
        let snapshot = store
            .read_history()
            .unwrap_or_else(|error| panic!("read snapshot: {error}"));
        let exported: HashSet<String> = snapshot.iter().map(|rec| rec.id.clone()).collect();
        let committed = AtomicBool::new(false);
        let (evaluated_tx, evaluated_rx) = mpsc::channel();

        thread::scope(|scope| {
            let reset = scope.spawn(|| {
                store.reset_records_with_cursor_reconcile(|rec| {
                    evaluated_tx
                        .send(committed.load(Ordering::SeqCst))
                        .unwrap_or_else(|error| panic!("signal evaluation: {error}"));

                    rec.id == "r3"
                })
            });

            match evaluated_rx.recv_timeout(Duration::from_millis(500)) {
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                other => panic!(
                    "JSONL reset rewrote history while the feedback cursor guard was held: {other:?}"
                ),
            }

            committed.store(true, Ordering::SeqCst);
            guard
                .commit(&snapshot, &exported)
                .unwrap_or_else(|error| panic!("commit cursor: {error}"));

            let outcome = reset
                .join()
                .unwrap_or_else(|panic| panic!("reset panicked: {panic:?}"))
                .unwrap_or_else(|error| panic!("reset failed: {error}"));
            assert_eq!(outcome.removed_ids, vec!["r3".to_string()]);
            assert_eq!(outcome.remaining_count, 2);
        });
        assert!(
            evaluated_rx.try_iter().all(|after_commit| after_commit),
            "reset evaluated records before the cursor guard was released"
        );

        let surviving = store
            .read_history()
            .unwrap_or_else(|error| panic!("read surviving: {error}"));
        let cursor = read_feedback_cursor_for_store(&store)
            .unwrap_or_else(|error| panic!("read cursor: {error}"))
            .unwrap_or_else(|| panic!("expected committed cursor"));
        assert_eq!(cursor.checkpoint.record_count, 2);
        feedback_since_filter_for_cursor(Some(&cursor), &surviving).unwrap_or_else(|error| {
            panic!("cursor must validate against the reset history: {error}")
        });

        let _ = fs::remove_dir_all(&root);
    }
}
