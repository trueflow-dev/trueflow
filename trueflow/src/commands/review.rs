use crate::analysis::Language;
use crate::block::{Block, BlockKind, ByteSpan};
use crate::config::{BlockFilters, load as load_config};
use crate::context::TrueflowContext;
use crate::coverage::{CoverageIndex, LatestVerdict, RecordOrder};
use crate::focus::ReviewDuration;
use crate::policy::{
    should_skip_container_by_default, should_skip_imports_by_default,
    should_skip_whitespace_only_by_default,
};
use crate::repo_path::RepoPath;
use crate::review_metadata;
use crate::review_pass::{
    PassScope, PassSource, PassWhy, ReviewPass, format_reading_estimate, heuristic_pass,
    nothing_new_reason,
};
use crate::review_units::{MAX_REVIEW_UNIT_SPAN_LINES, ReviewUnitSpan};
use crate::scanner::{self, DirectScanPathIgnoreMatcher, ScanDiagnostic, ScanOptions};
use crate::store::{
    FileStore, ReviewCheck, ReviewStore, ReviewedBlockChange, StoreOverrides, Verdict,
};
use crate::sub_splitter;
use crate::targets::{
    ResolvedTargets, ReviewContentSource, ReviewDiffSelection, ReviewDiffTarget,
    ReviewPathSelection, extract_pull_request_target, resolve_targets,
    workdir_prefix_from_git_root,
};
use crate::tree;
use crate::vcs;
use anyhow::{Context, Result, anyhow};
use serde::Serialize;
use std::cmp::Reverse;
use std::collections::{HashMap, HashSet};
use std::io::{BufWriter, Write};
use tracing::info;

pub use crate::targets::{ReviewTarget, RevisionExpr, RevisionRangeExpr};

#[derive(Serialize)]
pub struct UnreviewedFile {
    pub path: RepoPath,
    pub language: Language,
    pub blocks: Vec<UnreviewedBlock>,
}

/// A block that still needs review, and which change of it: its content, or (in a diff
/// review) its deletion, which `mark --deleted-in` reviews.
#[derive(Serialize, Debug, Clone)]
pub struct UnreviewedBlock {
    #[serde(flatten)]
    pub block: Block,
    #[serde(skip_serializing_if = "ReviewedBlockChange::is_content")]
    pub change: ReviewedBlockChange,
}

impl UnreviewedBlock {
    pub fn content(block: Block) -> Self {
        Self {
            block,
            change: ReviewedBlockChange::Content,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReviewRequest {
    AllFiles,
    Targets(Vec<ReviewTarget>),
}

#[derive(Debug, Clone)]
pub struct ResolvedReviewQuery {
    pub filters: BlockFilters,
    pub scan_options: ScanOptions,
    pub content_source: ReviewContentSource,
    pub path_selection: ReviewPathSelection,
    pub diff_selection: ReviewDiffSelection,
}

impl ResolvedReviewQuery {
    fn requires_repo(&self) -> bool {
        self.diff_selection.requires_repo()
            || matches!(self.content_source, ReviewContentSource::Revision(_))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReviewDiagnostic {
    Scan(ScanDiagnostic),
}

impl ReviewDiagnostic {
    pub fn display_message(&self) -> String {
        match self {
            Self::Scan(diagnostic) => diagnostic.display_message(),
        }
    }
}

impl From<ScanDiagnostic> for ReviewDiagnostic {
    fn from(value: ScanDiagnostic) -> Self {
        Self::Scan(value)
    }
}

pub struct ReviewSummary {
    pub files: Vec<UnreviewedFile>,
    pub total_blocks: usize,
    pub diagnostics: Vec<ReviewDiagnostic>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileChangeKind {
    Added,
    Deleted,
    Changed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BlockChangeKind {
    Added,
    Deleted,
    Changed,
}

impl BlockChangeKind {
    /// What reviewing a block with this change covers: a deleted block's review covers its
    /// deletion, never its (former) content.
    pub fn reviewed_change(self) -> ReviewedBlockChange {
        match self {
            Self::Added | Self::Changed => ReviewedBlockChange::Content,
            Self::Deleted => ReviewedBlockChange::Deleted,
        }
    }
}

pub struct CollectedReview {
    pub summary: ReviewSummary,
    pub diff_selection: ReviewDiffSelection,
    pub tree: tree::Tree,
    pub unreviewed_block_nodes: HashSet<tree::TreeNodeId>,
    pub commented_block_nodes: HashSet<tree::TreeNodeId>,
    pub collapsible_approved_block_nodes: HashSet<tree::TreeNodeId>,
    pub diff_block_sides: HashMap<tree::TreeNodeId, DiffBlockSides>,
    pub file_change_kinds: HashMap<tree::TreeNodeId, FileChangeKind>,
    pub block_change_kinds: HashMap<tree::TreeNodeId, BlockChangeKind>,
}

#[derive(Debug, Clone)]
pub struct DiffBlockSides {
    pub base: Option<Block>,
    pub head: Option<Block>,
}

impl DiffBlockSides {
    fn display_block(&self) -> &Block {
        self.head
            .as_ref()
            .or(self.base.as_ref())
            .unwrap_or_else(|| panic!("diff block sides must include at least one side"))
    }

    pub(crate) fn is_base_only(&self) -> bool {
        self.base.is_some() && self.head.is_none()
    }
}

#[derive(Debug, Clone)]
struct DiffReviewBlock {
    sides: DiffBlockSides,
    change_kind: BlockChangeKind,
}

impl DiffReviewBlock {
    fn display_block(&self) -> &Block {
        self.sides.display_block()
    }
}

#[derive(Debug, Clone)]
struct DiffReviewFile {
    path: RepoPath,
    language: Language,
    file_hash: crate::hashing::TreeHash,
    change_kind: FileChangeKind,
    blocks: Vec<DiffReviewBlock>,
}

struct DiffReviewContext<'a> {
    repo: &'a gix::Repository,
    database: &'a crate::store::ReviewDatabase,
    diff_targets: &'a [ReviewDiffTarget],
    review_check: &'a ReviewCheck,
}

struct DiffReviewPresentation {
    unreviewed_files: Vec<UnreviewedFile>,
    total_blocks: usize,
    unreviewed_block_nodes: HashSet<tree::TreeNodeId>,
    commented_block_nodes: HashSet<tree::TreeNodeId>,
}

pub fn parse_review_request(
    all: bool,
    values: &[ReviewTarget],
    since: Option<&str>,
) -> Result<ReviewRequest> {
    let targets = expand_cli_review_targets(values, since)?;
    review_request_from_cli_targets(all, &targets)
}

pub(crate) fn review_request_from_cli_targets(
    all: bool,
    targets: &[ReviewTarget],
) -> Result<ReviewRequest> {
    if all {
        if !targets.is_empty() {
            return Err(anyhow!(
                "Explicit review targets cannot be combined with --all"
            ));
        }
        return Ok(ReviewRequest::AllFiles);
    }

    if targets.is_empty() {
        Ok(ReviewRequest::Targets(vec![ReviewTarget::DirtyWorktree]))
    } else {
        Ok(ReviewRequest::Targets(targets.to_vec()))
    }
}

pub fn expand_cli_review_targets(
    values: &[ReviewTarget],
    since: Option<&str>,
) -> Result<Vec<ReviewTarget>> {
    expand_cli_review_targets_with(values, since, &validate_revision_exists_str)
}

pub(crate) fn expand_cli_review_targets_with<F>(
    values: &[ReviewTarget],
    since: Option<&str>,
    validate_revision: &F,
) -> Result<Vec<ReviewTarget>>
where
    F: Fn(&str) -> Result<()>,
{
    let Some(since) = since else {
        return Ok(values.to_vec());
    };

    let mut targets = values.to_vec();
    targets.push(since_review_target_with(since, validate_revision)?);
    Ok(targets)
}

pub fn since_review_target(since: &str) -> Result<ReviewTarget> {
    since_review_target_with(since, &validate_revision_exists_str)
}

fn since_review_target_with<F>(since: &str, validate_revision: &F) -> Result<ReviewTarget>
where
    F: Fn(&str) -> Result<()>,
{
    let start = RevisionExpr::new(since)?;
    validate_revision(start.as_str())?;
    validate_revision("HEAD")?;
    Ok(ReviewTarget::RevisionRange(RevisionRangeExpr::new(
        start.as_str(),
        "HEAD",
    )?))
}

fn validate_revision_exists_str(revision: &str) -> Result<()> {
    let repo = vcs::repo_from_workdir().context("git repository required for revision targets")?;
    vcs::resolve_commit_id_in_repo(&repo, revision)?;
    Ok(())
}

pub fn resolve_review_request(
    request: ReviewRequest,
    filters: BlockFilters,
    scan_options: ScanOptions,
) -> Result<ResolvedReviewQuery> {
    let resolved_targets = match request {
        ReviewRequest::AllFiles => ResolvedTargets::new(
            ReviewContentSource::Workdir,
            ReviewDiffSelection::None,
            HashSet::new(),
            Vec::new(),
            HashSet::new(),
        ),
        ReviewRequest::Targets(targets) if targets.is_empty() => {
            return Err(anyhow!(
                "review target list cannot be empty; use AllFiles or an explicit target"
            ));
        }
        ReviewRequest::Targets(targets) => resolve_targets(&targets)?,
    };

    let path_selection = resolved_targets.path_selection();
    let content_source = resolved_targets.content_source;
    let diff_selection = resolved_targets.diff_selection;

    Ok(ResolvedReviewQuery {
        filters,
        scan_options,
        content_source,
        path_selection,
        diff_selection,
    })
}

pub fn collect_review(query: &ResolvedReviewQuery) -> Result<CollectedReview> {
    collect_review_with_database_and_overrides(query, &StoreOverrides::default())
        .map(|(collected, _)| collected)
}

pub(crate) fn collect_review_with_overrides(
    query: &ResolvedReviewQuery,
    store_overrides: &StoreOverrides,
) -> Result<CollectedReview> {
    collect_review_with_database_and_overrides(query, store_overrides)
        .map(|(collected, _)| collected)
}

pub(crate) fn collect_review_with_database_and_overrides(
    query: &ResolvedReviewQuery,
    store_overrides: &StoreOverrides,
) -> Result<(CollectedReview, crate::store::ReviewDatabase)> {
    info!(
        "review collect (content_source={:?}, path_selection={:?}, diff_selection={:?})",
        query.content_source, query.path_selection, query.diff_selection
    );
    let review_repo = if query.requires_repo() {
        Some(vcs::repo_from_workdir()?)
    } else {
        None
    };

    let store = FileStore::open_readonly_with_overrides(store_overrides)?;
    let database = store.load_database()?;
    info!("loaded {} review records", database.records().len());

    let review_check = ReviewCheck::review();

    if matches!(query.path_selection, ReviewPathSelection::Empty) {
        return Ok((empty_collected_review(), database));
    }

    let load_scope = review_load_scope(&query.path_selection);
    let (files, diagnostics) = match &query.content_source {
        ReviewContentSource::Workdir => {
            let scan_result = match load_scope {
                ReviewLoadScope::Paths(paths) => {
                    scanner::scan_paths(".", &paths, &query.scan_options)?
                }
                ReviewLoadScope::CurrentDirectory => {
                    scanner::scan_directory(".", &query.scan_options)?
                }
                ReviewLoadScope::Repository => match vcs::git_root_from_workdir() {
                    Ok(Some(repo_root)) => scanner::scan_directory(repo_root, &query.scan_options)?,
                    Ok(None) | Err(_) => scanner::scan_directory(".", &query.scan_options)?,
                },
            };
            (
                scan_result.files,
                scan_result
                    .diagnostics
                    .into_iter()
                    .map(ReviewDiagnostic::from)
                    .collect(),
            )
        }
        ReviewContentSource::Revision(revision) => {
            let Some(repo) = review_repo.as_ref() else {
                return Err(anyhow!("review repo unavailable for revision target"));
            };
            let ignore = DirectScanPathIgnoreMatcher::new(&query.scan_options)?;
            let files = match load_scope {
                ReviewLoadScope::Paths(paths) => vcs::file_states_for_paths_in_revision(
                    repo,
                    revision.as_str(),
                    &paths,
                    None,
                    &ignore,
                )?,
                ReviewLoadScope::CurrentDirectory => vcs::file_states_in_revision(
                    repo,
                    revision.as_str(),
                    workdir_prefix_from_git_root().as_deref(),
                    &ignore,
                )?,
                ReviewLoadScope::Repository => {
                    vcs::file_states_in_revision(repo, revision.as_str(), None, &ignore)?
                }
            };
            (
                files.files,
                files
                    .diagnostics
                    .into_iter()
                    .map(ReviewDiagnostic::from)
                    .collect(),
            )
        }
    };
    info!("scanned {} files", files.len());
    if let (Some(repo), Some(diff_targets)) = (review_repo.as_ref(), query.diff_selection.targets())
    {
        let diff_context = DiffReviewContext {
            repo,
            database: &database,
            diff_targets,
            review_check: &review_check,
        };
        let collected = collect_diff_scoped_review(query, &diff_context, files, diagnostics)?;
        return Ok((collected, database));
    }

    let (tree, indexed_files) = tree::build_tree_from_files_owned(files);
    let coverage = CoverageIndex::build(&tree, &database)?;

    let mut unreviewed_files = Vec::new();
    let mut total_blocks = 0;
    let mut unreviewed_block_nodes = HashSet::new();
    let mut commented_block_nodes = HashSet::new();
    let mut collapsible_approved_block_nodes = HashSet::new();
    let current_identity = crate::commands::mark::structured_identity_from_workdir();

    for file in indexed_files {
        if !query.path_selection.includes(&file.path) {
            continue;
        }

        let language = file.language;
        let mut reviewable_blocks = Vec::with_capacity(file.block_nodes.len());
        for node_id in file.block_nodes {
            let Some(block) = tree.node(node_id).block.as_ref() else {
                continue;
            };
            if !query.filters.allows_block(block.kind) {
                continue;
            }
            if should_skip_whitespace_only_by_default(block, &query.filters) {
                collapsible_approved_block_nodes.insert(node_id);
                continue;
            }
            if should_skip_imports_by_default(file.path.as_str(), block, &query.filters) {
                collapsible_approved_block_nodes.insert(node_id);
                continue;
            }
            if should_skip_container_by_default(
                tree.is_container_block(node_id),
                block,
                &query.filters,
            ) {
                collapsible_approved_block_nodes.insert(node_id);
                continue;
            }
            reviewable_blocks.push(node_id);
        }
        total_blocks += reviewable_blocks.len();

        let subblocks = SubblockCoverage {
            language,
            query,
            coverage: &coverage,
            review_check: &review_check,
            file_path: &file.path,
            change: ReviewedBlockChange::Content,
        };
        let mut unreviewed_blocks = Vec::new();
        for node_id in reviewable_blocks {
            let Some(block) = tree.node(node_id).block.as_ref() else {
                continue;
            };
            let node_coverage = coverage.node(node_id);
            let effective_verdict = node_coverage.effective_latest_verdict_for(&review_check);
            if effective_verdict == Some(&Verdict::Approved) {
                if node_coverage.effective_records().iter().any(|record| {
                    record.check == review_check
                        && record.verdict == Verdict::Approved
                        && record.identity == current_identity
                }) {
                    collapsible_approved_block_nodes.insert(node_id);
                }
                continue;
            }

            if subblocks.is_covered(block, Some(node_id), None) {
                continue;
            }

            unreviewed_block_nodes.insert(node_id);
            if effective_verdict == Some(&Verdict::Comment) {
                commented_block_nodes.insert(node_id);
            }
            unreviewed_blocks.push(UnreviewedBlock::content(block.clone()));
        }

        if !unreviewed_blocks.is_empty() {
            unreviewed_files.push(UnreviewedFile {
                path: file.path,
                language,
                blocks: unreviewed_blocks,
            });
        }
    }

    sort_unreviewed_files(&mut unreviewed_files);

    Ok((
        CollectedReview {
            diff_selection: query.diff_selection.clone(),
            summary: ReviewSummary {
                files: unreviewed_files,
                total_blocks,
                diagnostics,
            },
            tree,
            unreviewed_block_nodes,
            commented_block_nodes,
            collapsible_approved_block_nodes,
            diff_block_sides: HashMap::new(),
            file_change_kinds: HashMap::new(),
            block_change_kinds: HashMap::new(),
        },
        database,
    ))
}

fn collect_diff_scoped_review(
    query: &ResolvedReviewQuery,
    diff_context: &DiffReviewContext<'_>,
    files: Vec<crate::block::FileState>,
    mut diagnostics: Vec<ReviewDiagnostic>,
) -> Result<CollectedReview> {
    let review_files = collect_diff_review_files(
        &query.path_selection,
        &DirectScanPathIgnoreMatcher::new(&query.scan_options)?,
        diff_context.repo,
        files,
        diff_context.diff_targets,
        &mut diagnostics,
    )?;
    let (tree, diff_block_sides, file_change_kinds, block_change_kinds) =
        build_tree_from_diff_review_files(&review_files)?;
    let coverage = CoverageIndex::build(&tree, diff_context.database)?;
    let DiffReviewPresentation {
        unreviewed_files,
        total_blocks,
        unreviewed_block_nodes,
        commented_block_nodes,
    } = collect_diff_review_presentation(
        query,
        &review_files,
        &tree,
        &coverage,
        diff_context.review_check,
    );

    Ok(CollectedReview {
        diff_selection: query.diff_selection.clone(),
        summary: ReviewSummary {
            files: unreviewed_files,
            total_blocks,
            diagnostics,
        },
        tree,
        unreviewed_block_nodes,
        commented_block_nodes,
        collapsible_approved_block_nodes: HashSet::new(),
        diff_block_sides,
        file_change_kinds,
        block_change_kinds,
    })
}

fn collect_diff_review_presentation(
    query: &ResolvedReviewQuery,
    review_files: &[DiffReviewFile],
    tree: &tree::Tree,
    coverage: &CoverageIndex<'_>,
    review_check: &ReviewCheck,
) -> DiffReviewPresentation {
    let mut unreviewed_files = Vec::new();
    let mut total_blocks = 0usize;
    let mut unreviewed_block_nodes = HashSet::new();
    let mut commented_block_nodes = HashSet::new();

    for file in review_files {
        let mut unreviewed_blocks = Vec::new();
        let residues = DiffContainerResidues::new(&file.blocks);
        for (index, review_block) in file.blocks.iter().enumerate() {
            let display_block = review_block.display_block();
            if !query.filters.allows_block(display_block.kind) {
                continue;
            }
            if should_skip_whitespace_only_by_default(display_block, &query.filters) {
                continue;
            }
            if should_skip_imports_by_default(file.path.as_str(), display_block, &query.filters) {
                continue;
            }
            let Some(node_id) = tree.find_block_node(&file.path, display_block) else {
                continue;
            };
            if should_skip_container_by_default(
                tree.is_container_block(node_id)
                    && residues.residue(index) == ContainerResidue::Unchanged,
                display_block,
                &query.filters,
            ) {
                continue;
            }
            total_blocks += 1;
            let change = review_block.change_kind.reviewed_change();
            let effective_verdict = if tree.node(node_id).change == change {
                coverage
                    .node(node_id)
                    .effective_latest_verdict_for(review_check)
            } else {
                coverage
                    .block_showing(&file.path, display_block, change)
                    .effective_latest_verdict_for(review_check)
            };
            if effective_verdict == Some(&Verdict::Approved) {
                continue;
            }

            let subblocks = SubblockCoverage {
                language: file.language,
                query,
                coverage,
                review_check,
                file_path: &file.path,
                change,
            };
            if subblocks.is_covered(display_block, Some(node_id), None) {
                continue;
            }

            unreviewed_block_nodes.insert(node_id);
            if effective_verdict == Some(&Verdict::Comment) {
                commented_block_nodes.insert(node_id);
            }
            unreviewed_blocks.push(UnreviewedBlock {
                block: display_block.clone(),
                change,
            });
        }

        if !unreviewed_blocks.is_empty() {
            unreviewed_files.push(UnreviewedFile {
                path: file.path.clone(),
                language: file.language,
                blocks: unreviewed_blocks,
            });
        }
    }

    sort_unreviewed_files(&mut unreviewed_files);

    DiffReviewPresentation {
        unreviewed_files,
        total_blocks,
        unreviewed_block_nodes,
        commented_block_nodes,
    }
}

/// Orders files and their blocks for review: by block kind, then by position.
fn sort_unreviewed_files(files: &mut [UnreviewedFile]) {
    for file in files.iter_mut() {
        file.blocks.sort_by_key(|unreviewed| {
            let block = &unreviewed.block;
            (
                kind_rank(block),
                block.start_byte,
                block.end_byte,
                block.start_line,
                block.end_line,
            )
        });
    }
    files.sort_by(|a, b| {
        let rank_fn = |file: &UnreviewedFile| {
            file.blocks
                .first()
                .map_or(100, |unreviewed| kind_rank(&unreviewed.block))
        };
        (rank_fn(a), &a.path).cmp(&(rank_fn(b), &b.path))
    });
}

/// Which files `collect_review` loads before path filtering. Explicit
/// targets and changed paths are repo-root-relative wherever the command
/// runs, so they never resolve against the current directory; only an
/// unscoped review narrows to it.
enum ReviewLoadScope {
    Paths(HashSet<RepoPath>),
    CurrentDirectory,
    Repository,
}

fn review_load_scope(path_selection: &ReviewPathSelection) -> ReviewLoadScope {
    match path_selection {
        ReviewPathSelection::All => ReviewLoadScope::CurrentDirectory,
        ReviewPathSelection::Empty => ReviewLoadScope::Paths(HashSet::new()),
        ReviewPathSelection::Scoped {
            changed: Some(changed),
            ..
        } => ReviewLoadScope::Paths(
            changed
                .iter()
                .filter(|path| path_selection.includes(&path.location))
                .map(|path| path.location.clone())
                .collect(),
        ),
        ReviewPathSelection::Scoped {
            files,
            dirs,
            changed: None,
        } if dirs.is_empty() => ReviewLoadScope::Paths(files.clone()),
        ReviewPathSelection::Scoped { .. } => ReviewLoadScope::Repository,
    }
}

fn empty_collected_review() -> CollectedReview {
    CollectedReview {
        diff_selection: ReviewDiffSelection::None,
        summary: ReviewSummary {
            files: Vec::new(),
            total_blocks: 0,
            diagnostics: Vec::new(),
        },
        tree: tree::TreeBuilder::new().finalize(),
        unreviewed_block_nodes: HashSet::new(),
        commented_block_nodes: HashSet::new(),
        collapsible_approved_block_nodes: HashSet::new(),
        diff_block_sides: HashMap::new(),
        file_change_kinds: HashMap::new(),
        block_change_kinds: HashMap::new(),
    }
}

struct TargetDiffBatch<'a> {
    target: &'a ReviewDiffTarget,
    diffs: vcs::SelectedFileDiffs,
}

#[derive(Clone)]
struct TargetFileDiffInput {
    base: Option<crate::block::FileState>,
    file_diff: vcs::FileDiff,
}

fn collect_target_diff_batches<'a>(
    repo: &gix::Repository,
    diff_targets: &'a [ReviewDiffTarget],
    selected_destinations: &[RepoPath],
) -> Result<Vec<TargetDiffBatch<'a>>> {
    diff_targets
        .iter()
        .map(|target| {
            let diffs = match target {
                ReviewDiffTarget::Revision(revision) => {
                    vcs::file_diffs_for_revision(repo, revision.as_str(), selected_destinations)?
                }
                ReviewDiffTarget::MainDiff(range) | ReviewDiffTarget::RevisionRange(range) => {
                    vcs::file_diffs_for_range(
                        repo,
                        range.start.as_str(),
                        range.end.as_str(),
                        selected_destinations,
                    )?
                }
            };
            Ok(TargetDiffBatch { target, diffs })
        })
        .collect()
}

fn collect_diff_review_files(
    path_selection: &ReviewPathSelection,
    ignore: &DirectScanPathIgnoreMatcher<'_>,
    repo: &gix::Repository,
    files: Vec<crate::block::FileState>,
    diff_targets: &[ReviewDiffTarget],
    diagnostics: &mut Vec<ReviewDiagnostic>,
) -> Result<Vec<DiffReviewFile>> {
    let mut head_files_by_path = files
        .into_iter()
        .map(|file| (file.path.clone(), file))
        .collect::<HashMap<_, _>>();
    let mut selected_paths = selected_review_paths(path_selection, &head_files_by_path);
    // Changed paths that no longer exist at the head (deletions) never went
    // through the content loader, so the scan ignore rules apply here too.
    selected_paths.retain(|path| !ignore.matches(path));
    selected_paths.sort();
    let mut target_batches = collect_target_diff_batches(repo, diff_targets, &selected_paths)?;

    let mut review_files = Vec::new();
    for display_path in selected_paths {
        let head_file = head_files_by_path.remove(&display_path);
        let mut target_inputs = Vec::with_capacity(target_batches.len());
        for target_batch in &mut target_batches {
            let file_diff = target_batch.diffs.take(&display_path);
            let base = match target_batch.target {
                ReviewDiffTarget::Revision(revision) => vcs::file_state_for_path_in_revision_base(
                    repo,
                    revision.as_str(),
                    &file_diff.changed_path().source_location,
                    &file_diff.changed_path().location,
                )?,
                ReviewDiffTarget::MainDiff(range) | ReviewDiffTarget::RevisionRange(range) => {
                    vcs::file_state_for_path_in_revision(
                        repo,
                        range.start.as_str(),
                        &file_diff.changed_path().source_location,
                        &file_diff.changed_path().location,
                    )?
                }
            };
            let base = match base {
                Some(vcs::RevisionBlob::Parsed(parsed)) => {
                    diagnostics.extend(parsed.diagnostics.into_iter().map(|diagnostic| {
                        ReviewDiagnostic::from(ScanDiagnostic::new(
                            Some(parsed.file_state.path.clone()),
                            diagnostic.reason,
                        ))
                    }));
                    Some(parsed.file_state)
                }
                Some(vcs::RevisionBlob::Skipped(diagnostic)) => {
                    diagnostics.push(ReviewDiagnostic::from(diagnostic));
                    None
                }
                None => None,
            };
            target_inputs.push(TargetFileDiffInput { base, file_diff });
        }

        let has_base = target_inputs.iter().any(|input| input.base.is_some());
        let base_language = target_inputs
            .iter()
            .find_map(|input| input.base.as_ref().map(|file| file.language));
        let base_file_hash = target_inputs
            .iter()
            .find_map(|input| input.base.as_ref().map(|file| file.tree_hash.clone()));
        let mut head_blocks = head_file
            .as_ref()
            .map(|file| file.blocks.clone())
            .unwrap_or_default();
        head_blocks.sort_by_key(|block| {
            (
                block.start_byte,
                Reverse(block.end_byte),
                block.start_line,
                Reverse(block.end_line),
                block.kind.as_str(),
            )
        });

        let language = head_file
            .as_ref()
            .map(|file| file.language)
            .or(base_language)
            .unwrap_or(Language::Unknown);
        let blocks =
            collect_diff_review_blocks_for_target_inputs(&target_inputs, &head_blocks, language);
        if blocks.is_empty() {
            continue;
        }

        let file_hash = head_file
            .as_ref()
            .map(|file| file.tree_hash.clone())
            .or(base_file_hash)
            .unwrap_or_default();

        let Some(change_kind) = classify_file_change_kind(has_base, head_file.is_some()) else {
            continue;
        };

        review_files.push(DiffReviewFile {
            path: display_path,
            language,
            file_hash,
            change_kind,
            blocks,
        });
    }

    Ok(review_files)
}

fn selected_review_paths(
    path_selection: &ReviewPathSelection,
    head_files_by_path: &HashMap<RepoPath, crate::block::FileState>,
) -> Vec<RepoPath> {
    match path_selection {
        ReviewPathSelection::All => head_files_by_path.keys().cloned().collect(),
        ReviewPathSelection::Empty => Vec::new(),
        ReviewPathSelection::Scoped {
            files,
            dirs,
            changed,
        } => {
            let candidate_paths = if let Some(changed_paths) = changed {
                files
                    .iter()
                    .cloned()
                    .chain(changed_paths.iter().map(|changed| changed.location.clone()))
                    .collect::<HashSet<_>>()
            } else if dirs.is_empty() {
                files.iter().cloned().collect::<HashSet<_>>()
            } else {
                head_files_by_path.keys().cloned().collect::<HashSet<_>>()
            };

            let mut selected = Vec::new();
            for path in candidate_paths {
                if path_selection.includes(&path) {
                    selected.push(path);
                }
            }
            selected
        }
    }
}

fn classify_file_change_kind(has_base: bool, has_head: bool) -> Option<FileChangeKind> {
    match (has_base, has_head) {
        (true, true) => Some(FileChangeKind::Changed),
        (true, false) => Some(FileChangeKind::Deleted),
        (false, true) => Some(FileChangeKind::Added),
        (false, false) => None,
    }
}

fn classify_block_change_kind(sides: &DiffBlockSides) -> Option<BlockChangeKind> {
    match (&sides.base, &sides.head) {
        (Some(_), Some(_)) => Some(BlockChangeKind::Changed),
        (Some(_), None) => Some(BlockChangeKind::Deleted),
        (None, Some(_)) => Some(BlockChangeKind::Added),
        (None, None) => None,
    }
}

type DiffReviewTreeBuild = (
    tree::Tree,
    HashMap<tree::TreeNodeId, DiffBlockSides>,
    HashMap<tree::TreeNodeId, FileChangeKind>,
    HashMap<tree::TreeNodeId, BlockChangeKind>,
);

fn build_tree_from_diff_review_files(files: &[DiffReviewFile]) -> Result<DiffReviewTreeBuild> {
    let mut builder = tree::TreeBuilder::new();
    let root = builder.root();
    let mut directories = HashMap::from([(RepoPath::root(), root)]);
    let mut diff_block_sides = HashMap::new();
    let mut file_change_kinds = HashMap::new();
    let mut block_change_kinds = HashMap::new();

    for file in files {
        let parts = file.path.as_str().split('/').collect::<Vec<_>>();
        let mut current_path = RepoPath::root();
        let mut parent = root;

        for (index, part) in parts.iter().enumerate() {
            let is_file = index == parts.len().saturating_sub(1);
            let next_path = current_path.join(part)?;
            if is_file {
                let file_id = builder.add_file(
                    parent,
                    (*part).to_string(),
                    next_path.clone(),
                    file.file_hash.clone(),
                    file.language,
                );
                file_change_kinds.insert(file_id, file.change_kind);

                let (base_parents, head_parents) = diff_parent_maps(&file.blocks);
                let parents = file
                    .blocks
                    .iter()
                    .enumerate()
                    .map(|(index, block)| {
                        if block.sides.head.is_some() {
                            head_parents[index]
                        } else {
                            base_parents[index]
                        }
                    })
                    .collect::<Vec<_>>();
                let depths = diff_parent_depths(&parents)?;
                let mut insertion_order = (0..file.blocks.len()).collect::<Vec<_>>();
                insertion_order.sort_by_key(|index| {
                    let block = file.blocks[*index].display_block();
                    (
                        depths[*index],
                        block.start_byte,
                        Reverse(block.end_byte),
                        *index,
                    )
                });

                let mut node_ids = vec![None; file.blocks.len()];
                for entry_index in insertion_order {
                    let review_block = &file.blocks[entry_index];
                    let parent = match parents[entry_index] {
                        Some(parent_index) => node_ids[parent_index].ok_or_else(|| {
                            anyhow!(
                                "diff parent must be inserted before child: parent={parent_index}, child={entry_index}"
                            )
                        })?,
                        None => file_id,
                    };
                    let display_block = review_block.display_block().clone();
                    let node_id = builder.add_block_showing(
                        parent,
                        diff_block_label(&display_block),
                        next_path.clone(),
                        display_block,
                        file.language,
                        review_block.change_kind.reviewed_change(),
                    );
                    node_ids[entry_index] = Some(node_id);
                    diff_block_sides.insert(node_id, review_block.sides.clone());
                    block_change_kinds.insert(node_id, review_block.change_kind);
                }
            } else {
                let dir_id = *directories.entry(next_path.clone()).or_insert_with(|| {
                    builder.add_dir(parent, (*part).to_string(), next_path.clone())
                });
                parent = dir_id;
                current_path = next_path;
            }
        }
    }

    Ok((
        builder.finalize(),
        diff_block_sides,
        file_change_kinds,
        block_change_kinds,
    ))
}

#[derive(Debug, Clone, Copy)]
enum DiffCoordinateSide {
    Base,
    Head,
}

fn diff_parent_maps(blocks: &[DiffReviewBlock]) -> (Vec<Option<usize>>, Vec<Option<usize>>) {
    (
        diff_parent_map_for_side(blocks, DiffCoordinateSide::Base),
        diff_parent_map_for_side(blocks, DiffCoordinateSide::Head),
    )
}

fn diff_parent_map_for_side(
    blocks: &[DiffReviewBlock],
    side: DiffCoordinateSide,
) -> Vec<Option<usize>> {
    let mut parents = vec![None; blocks.len()];
    let mut ordered = blocks
        .iter()
        .enumerate()
        .filter_map(|(index, review_block)| {
            let block = match side {
                DiffCoordinateSide::Base => review_block.sides.base.as_ref(),
                DiffCoordinateSide::Head => review_block.sides.head.as_ref(),
            }?;
            Some((index, block))
        })
        .collect::<Vec<_>>();
    ordered.sort_by_key(|(index, block)| {
        (
            block.start_byte,
            Reverse(block.end_byte),
            block.start_line,
            Reverse(block.end_line),
            *index,
        )
    });

    let mut containers: Vec<(usize, ByteSpan)> = Vec::new();
    for (index, block) in ordered {
        let byte_span = block.byte_span();
        while let Some((_, container_span)) = containers.last() {
            if container_span.properly_contains(&byte_span) {
                break;
            }
            containers.pop();
        }

        parents[index] = containers.last().map(|(parent, _)| *parent);
        if block.kind.can_contain_review_children() {
            containers.push((index, byte_span));
        }
    }

    parents
}

/// Whether a diff block changed outside the spans of its changed children.
/// A container whose own text (header, delimiters, non-member code)
/// changed must be reviewed itself, not hidden behind its children.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ContainerResidue {
    Unchanged,
    Changed,
}

/// Parent links of one file's diff blocks, used to compare each container's
/// own text across base and head.
struct DiffContainerResidues<'a> {
    blocks: &'a [DiffReviewBlock],
    base_parents: Vec<Option<usize>>,
    head_parents: Vec<Option<usize>>,
}

impl<'a> DiffContainerResidues<'a> {
    fn new(blocks: &'a [DiffReviewBlock]) -> Self {
        let (base_parents, head_parents) = diff_parent_maps(blocks);
        Self {
            blocks,
            base_parents,
            head_parents,
        }
    }

    /// A two-sided container changed when its own lines differ; a container
    /// on one side only (added or deleted) needs its own review only when it
    /// has lines its displayed children do not already show, such as an impl
    /// header. A Markdown section whose own text is its own leaf block has none.
    fn residue(&self, index: usize) -> ContainerResidue {
        match (
            self.residue_text(index, DiffCoordinateSide::Base),
            self.residue_text(index, DiffCoordinateSide::Head),
        ) {
            (Some(base), Some(head)) if residue_lines(&base).eq(residue_lines(&head)) => {
                ContainerResidue::Unchanged
            }
            (Some(only), None) | (None, Some(only)) if residue_lines(&only).next().is_none() => {
                ContainerResidue::Unchanged
            }
            _ => ContainerResidue::Changed,
        }
    }

    /// The container's text on `side` with its changed children cut out.
    fn residue_text(&self, index: usize, side: DiffCoordinateSide) -> Option<String> {
        let side_block = |block: &'a DiffReviewBlock| match side {
            DiffCoordinateSide::Base => block.sides.base.as_ref(),
            DiffCoordinateSide::Head => block.sides.head.as_ref(),
        };
        let parents = match side {
            DiffCoordinateSide::Base => &self.base_parents,
            DiffCoordinateSide::Head => &self.head_parents,
        };
        let container = side_block(&self.blocks[index])?;
        let mut children = parents
            .iter()
            .zip(self.blocks)
            .filter(|(parent, _)| **parent == Some(index))
            .filter_map(|(_, child)| side_block(child).map(Block::byte_span))
            .collect::<Vec<_>>();
        children.sort_by_key(|span| span.start_byte);

        let offset = container.start_byte;
        let mut residue = String::with_capacity(container.content.len());
        let mut cursor = offset;
        for child in children {
            if child.start_byte > cursor {
                residue.push_str(&container.content[cursor - offset..child.start_byte - offset]);
            }
            cursor = cursor.max(child.end_byte);
        }
        residue.push_str(&container.content[cursor - offset..]);
        Some(residue)
    }
}

/// Non-blank lines without trailing whitespace, so moving, adding or
/// resizing a child does not count as a change of the container itself.
fn residue_lines(residue: &str) -> impl Iterator<Item = &str> {
    residue
        .lines()
        .map(|line| line.trim_end_matches([' ', '\t']))
        .filter(|line| !line.is_empty())
}

fn diff_parent_depths(parents: &[Option<usize>]) -> Result<Vec<usize>> {
    parents
        .iter()
        .enumerate()
        .map(|(index, _)| {
            let mut depth = 0usize;
            let mut seen = HashSet::new();
            let mut current = parents[index];
            while let Some(parent) = current {
                if !seen.insert(parent) {
                    return Err(anyhow!(
                        "diff block parent relation must be acyclic: entry={index}, parent={parent}"
                    ));
                }
                depth = depth
                    .checked_add(1)
                    .ok_or_else(|| anyhow!("diff block parent depth overflow"))?;
                current = parents[parent];
            }
            Ok(depth)
        })
        .collect()
}

fn diff_block_label(block: &Block) -> String {
    let start = block.start_line + 1;
    let end = block.end_line.max(start);
    format!("{}:L{}-L{}", block.kind.as_str(), start, end)
}

pub fn collect_review_summary(query: &ResolvedReviewQuery) -> Result<ReviewSummary> {
    let collected = collect_review(query)?;
    Ok(collected.summary)
}

pub(crate) fn collect_review_summary_with_overrides(
    query: &ResolvedReviewQuery,
    store_overrides: &StoreOverrides,
) -> Result<ReviewSummary> {
    let collected = collect_review_with_overrides(query, store_overrides)?;
    Ok(collected.summary)
}

pub fn collect_main_diff_summary() -> Result<ReviewSummary> {
    collect_main_diff_summary_with_overrides(&StoreOverrides::default())
}

pub(crate) fn collect_main_diff_summary_with_overrides(
    store_overrides: &StoreOverrides,
) -> Result<ReviewSummary> {
    let config = load_config()?;
    let filters = config.review.resolve_filters(&[], &[]);
    let scan_options = config.resolve_scan_options_for_overrides(store_overrides)?;
    let query = resolve_review_request(
        ReviewRequest::Targets(vec![ReviewTarget::MainDiff]),
        filters,
        scan_options,
    )?;
    collect_review_summary_with_overrides(&query, store_overrides)
}

pub(crate) fn run_request(
    store_overrides: &StoreOverrides,
    json: bool,
    request: ReviewRequest,
    only: &[BlockKind],
    exclude: &[BlockKind],
) -> Result<()> {
    let config = load_config()?;
    let filters = config.review.resolve_filters(only, exclude);
    let scan_options = config.resolve_scan_options_for_overrides(store_overrides)?;
    let query = resolve_review_request(request, filters, scan_options)?;
    let summary = collect_review_summary_with_overrides(&query, store_overrides)?;
    print_review_summary(summary, json)
}

pub fn print_review_summary(summary: ReviewSummary, json: bool) -> Result<()> {
    for diagnostic in &summary.diagnostics {
        eprintln!("warning: {}", diagnostic.display_message());
    }
    let unreviewed_files = summary.files;

    let total_blocks: usize = unreviewed_files.iter().map(|file| file.blocks.len()).sum();
    info!(
        "unreviewed summary (files={}, blocks={})",
        unreviewed_files.len(),
        total_blocks
    );
    let mut out = BufWriter::new(std::io::stdout().lock());
    if json {
        serde_json::to_writer_pretty(&mut out, &unreviewed_files)?;
        writeln!(out)?;
    } else if unreviewed_files.is_empty() {
        writeln!(out, "All clear! No unreviewed blocks found.")?;
    } else {
        for file in unreviewed_files {
            writeln!(out, "File: {}", file.path)?;
            for UnreviewedBlock { block, change } in file.blocks {
                let status = match change {
                    ReviewedBlockChange::Content => "Unreviewed",
                    ReviewedBlockChange::Deleted => "Unreviewed deletion",
                };
                writeln!(
                    out,
                    "  [{status}] L{}-L{} (Hash: {}) Kind: {}",
                    block.start_line, block.end_line, block.hash, block.kind
                )?;
                if let Some(first_line) = block.content.lines().next() {
                    writeln!(out, "    > {}", first_line.trim())?;
                }
            }
        }
    }
    out.flush()?;

    Ok(())
}

/// Arguments of `trueflow review`.
#[derive(Debug, Clone, Copy)]
pub struct ReviewRunRequest<'a> {
    pub json: bool,
    pub all: bool,
    pub target: &'a [ReviewTarget],
    pub since: Option<&'a str>,
    pub only: &'a [BlockKind],
    pub exclude: &'a [BlockKind],
    pub pass: ReviewPass,
    pub budget: Option<ReviewDuration>,
}

pub fn run(context: &TrueflowContext, request: ReviewRunRequest<'_>) -> Result<()> {
    info!("review start ({request:?})");
    let store_overrides = context.store_overrides();
    let targets = resolve_review_command_targets(request.all, request.target, request.since)?;
    let review_request = review_request_from_cli_targets(request.all, &targets)?;
    match (request.pass, request.budget) {
        (ReviewPass::Full, Some(_)) => Err(anyhow!(
            "--budget applies to focused passes; add --pass focused"
        )),
        (ReviewPass::Full, None) => run_request(
            &store_overrides,
            request.json,
            review_request,
            request.only,
            request.exclude,
        ),
        (ReviewPass::Focused, budget) => run_focused_pass(
            &store_overrides,
            request.json,
            review_request,
            request.only,
            request.exclude,
            budget,
        ),
    }
}

/// One explained card of a focused pass, in the block coordinates of `review --json`.
#[derive(Serialize)]
struct FocusedPassCardReport<'a> {
    path: &'a RepoPath,
    fingerprint: &'a crate::hashing::TreeHash,
    kind: BlockKind,
    start_line: usize,
    end_line: usize,
    estimated_seconds: usize,
    why: Vec<String>,
    content: &'a str,
}

#[derive(Serialize)]
struct FocusedPassReport<'a> {
    pass: ReviewPass,
    source: PassSource,
    budget_seconds: usize,
    estimated_seconds: usize,
    /// Pending blocks the pass leaves for a full review of the same scope.
    remainder: usize,
    cards: Vec<FocusedPassCardReport<'a>>,
}

fn run_focused_pass(
    store_overrides: &StoreOverrides,
    json: bool,
    request: ReviewRequest,
    only: &[BlockKind],
    exclude: &[BlockKind],
    budget: Option<ReviewDuration>,
) -> Result<()> {
    let config = load_config()?;
    let budget = budget.unwrap_or(config.tui.pass_budget);
    let filters = config.review.resolve_filters(only, exclude);
    let scan_options = config.resolve_scan_options_for_overrides(store_overrides)?;
    let query = resolve_review_request(request, filters, scan_options)?;
    let review = collect_review_with_overrides(&query, store_overrides)?;
    for diagnostic in &review.summary.diagnostics {
        eprintln!("warning: {}", diagnostic.display_message());
    }
    let pending = review
        .unreviewed_block_nodes
        .iter()
        .copied()
        .filter(|&id| matches!(review.tree.node(id).kind, tree::TreeNodeKind::Block))
        .collect::<HashSet<_>>();
    let scope = PassScope {
        tree: &review.tree,
        pending: &pending,
        commented: &review.commented_block_nodes,
        diff_block_sides: &review.diff_block_sides,
        block_change_kinds: &review.block_change_kinds,
    };
    let plan = heuristic_pass(&scope.candidates(), budget);
    let cards = plan
        .cards
        .iter()
        .filter_map(|card| {
            let node = review.tree.node(card.id);
            let block = node.block.as_ref()?;
            let why = match &card.why {
                PassWhy::Signals(signals) => signals.iter().map(ToString::to_string).collect(),
                PassWhy::AiPlan { reason, .. } => vec![reason.clone()],
            };
            Some(FocusedPassCardReport {
                path: &node.path,
                fingerprint: &block.hash,
                kind: block.kind,
                start_line: block.start_line,
                end_line: block.end_line,
                estimated_seconds: card.estimated_seconds,
                why,
                content: &block.content,
            })
        })
        .collect::<Vec<_>>();
    let report = FocusedPassReport {
        pass: ReviewPass::Focused,
        source: plan.source,
        budget_seconds: plan.budget.seconds(),
        estimated_seconds: plan.estimated_seconds(),
        remainder: plan.remainder(pending.len()),
        cards,
    };
    if json {
        println!("{}", serde_json::to_string_pretty(&report)?);
        return Ok(());
    }
    match (report.cards.is_empty(), report.remainder) {
        (true, 0) => {
            println!("All clear! No unreviewed blocks found.");
            return Ok(());
        }
        (true, remainder) => {
            println!(
                "Nothing new for a focused pass: {}",
                nothing_new_reason(
                    remainder,
                    review.commented_block_nodes.intersection(&pending).count()
                )
            );
            println!("Run without --pass focused to review them.");
            return Ok(());
        }
        (false, _) => {}
    }
    println!(
        "Focused pass: {} of {} pending blocks, ~{} of {} (chosen by {})",
        report.cards.len(),
        report.cards.len() + report.remainder,
        format_reading_estimate(report.estimated_seconds),
        format_reading_estimate(report.budget_seconds),
        plan.source.label(),
    );
    for card in &report.cards {
        println!(
            "  {}:L{}-L{} {} ~{} (Hash: {})",
            card.path,
            card.start_line,
            card.end_line,
            card.kind,
            format_reading_estimate(card.estimated_seconds),
            card.fingerprint
        );
        for reason in &card.why {
            println!("    why: {reason}");
        }
    }
    if report.remainder > 0 {
        println!(
            "{} pending blocks stay outside this pass; run without --pass focused for all of them.",
            report.remainder
        );
    }
    Ok(())
}

fn resolve_review_command_targets(
    all: bool,
    target: &[ReviewTarget],
    since: Option<&str>,
) -> Result<Vec<ReviewTarget>> {
    let targets = expand_cli_review_targets(target, since)?;
    let _ = review_request_from_cli_targets(all, &targets)?;

    if let Some(_pull_request) = extract_pull_request_target(&targets)? {
        return Err(anyhow!(
            "Pull request targets are only supported by `trueflow tui --target ...`"
        ));
    }

    Ok(targets)
}

fn kind_rank(block: &Block) -> u8 {
    if block.tags.iter().any(|tag| tag == "test") {
        return 10;
    }
    block.kind.default_review_priority()
}

/// The file-level context a sub-block coverage check needs besides the
/// block itself, including which change of the block is reviewed: the
/// review units of a deleted block are deleted too.
#[derive(Clone, Copy)]
struct SubblockCoverage<'a, 'tree> {
    language: Language,
    query: &'a ResolvedReviewQuery,
    coverage: &'a CoverageIndex<'tree>,
    review_check: &'a ReviewCheck,
    file_path: &'a RepoPath,
    change: ReviewedBlockChange,
}

impl SubblockCoverage<'_, '_> {
    /// Whether `block` is covered: skipped by the filters, approved itself, or
    /// split into review units that are all covered by approvals newer than
    /// the block's own comment or rejection, so approving every child expanded
    /// in the TUI after commenting on their parent covers the parent. Verdicts
    /// not newer than `after` (an enclosing block's comment or rejection) are
    /// ignored.
    fn is_covered(
        &self,
        block: &Block,
        node_id: Option<tree::TreeNodeId>,
        after: Option<RecordOrder>,
    ) -> bool {
        if !self.query.filters.allows_subblock(block.kind)
            || should_skip_whitespace_only_by_default(block, &self.query.filters)
        {
            return true;
        }
        let latest = self
            .coverage
            .direct_latest_for_span(
                self.file_path,
                &block.hash,
                block.byte_span(),
                self.change,
                self.review_check,
            )
            .filter(|latest| after.is_none_or(|after| latest.order > after));
        match latest {
            Some(LatestVerdict {
                verdict: Verdict::Approved,
                ..
            }) => true,
            Some(LatestVerdict {
                verdict: Verdict::Comment | Verdict::Rejected,
                order,
            }) => self.are_review_units_covered(block, node_id, Some(order)),
            None => self.are_review_units_covered(block, node_id, after),
        }
    }

    fn is_span_covered(
        &self,
        span: &ReviewUnitSpan,
        parent: &Block,
        after: Option<RecordOrder>,
    ) -> bool {
        if !self.query.filters.allows_subblock(span.kind)
            || (!self.query.filters.only_contains(span.kind) && span.is_blank)
        {
            return true;
        }
        let latest = self
            .coverage
            .direct_latest_for_span(
                self.file_path,
                &span.hash,
                span.byte_span(),
                self.change,
                self.review_check,
            )
            .filter(|latest| after.is_none_or(|after| latest.order > after));
        match latest {
            Some(LatestVerdict {
                verdict: Verdict::Approved,
                ..
            }) => true,
            Some(LatestVerdict {
                verdict: Verdict::Comment | Verdict::Rejected,
                order,
            }) => span
                .to_block_from_parent(parent)
                .is_some_and(|unit| self.are_review_units_covered(&unit, None, Some(order))),
            None => {
                if span.line_span().len() <= MAX_REVIEW_UNIT_SPAN_LINES
                    && !self.coverage.has_block_records_within_span(
                        self.file_path,
                        span.byte_span(),
                        self.change,
                    )
                {
                    return false;
                }
                span.to_block_from_parent(parent)
                    .is_some_and(|unit| self.are_review_units_covered(&unit, None, after))
            }
        }
    }

    fn are_unit_spans_covered(
        &self,
        units: &[ReviewUnitSpan],
        parent: &Block,
        skip_gaps: bool,
        after: Option<RecordOrder>,
    ) -> bool {
        let parent_span = parent.byte_span();
        let mut units = units
            .iter()
            .filter(|unit| {
                (!skip_gaps || unit.kind != BlockKind::Gap) && unit.byte_span() != parent_span
            })
            .peekable();
        units.peek().is_some() && units.all(|unit| self.is_span_covered(unit, parent, after))
    }

    /// Whether `block` splits into review units that are all covered. Records
    /// bound strictly inside the block (for example, approvals of children
    /// expanded with the TUI's `C`, also of short blocks and of children of
    /// children) select the TUI's child-navigation split, so coverage agrees
    /// with the units the TUI showed; otherwise the default review-unit split
    /// applies, reusing the units coverage indexing already cut from tree
    /// block `node_id`. Structural children never cover their parent, since
    /// they omit its header.
    fn are_review_units_covered(
        &self,
        block: &Block,
        node_id: Option<tree::TreeNodeId>,
        after: Option<RecordOrder>,
    ) -> bool {
        if self
            .coverage
            .has_block_records_within(self.file_path, block, self.change)
        {
            if !self.query.filters.only_contains(BlockKind::Gap)
                && let Some(units) = node_id.and_then(|node_id| {
                    self.coverage
                        .review_units_for(node_id, block, self.language)
                })
            {
                return self.are_unit_spans_covered(units, block, true, after);
            }
            let Ok(split) = sub_splitter::child_navigation_split(block, self.language) else {
                return false;
            };
            if split.semantics != sub_splitter::SubSplitSemantics::ReviewUnits {
                return false;
            }
            let mut units = split
                .blocks
                .iter()
                .filter(|unit| unit.byte_span() != block.byte_span())
                .peekable();
            return units.peek().is_some() && units.all(|unit| self.is_covered(unit, None, after));
        }

        // A block that stays whole, or splits only into structural
        // children, has no review units of its own to approve.
        if !sub_splitter::may_split_into_review_units(block, self.language) {
            return false;
        }
        // Every ReviewUnits splitter tiles its parent completely and never
        // classifies alphanumeric tokens as Gap. With no excluded kinds and no
        // direct records inside `block`, at least one non-Gap non-blank unit is
        // unapproved.
        if !self.query.filters.has_explicit_excludes()
            && block
                .content
                .bytes()
                .any(|byte| byte.is_ascii_alphanumeric())
        {
            return false;
        }
        if let Some(units) = node_id.and_then(|node_id| {
            self.coverage
                .review_units_for(node_id, block, self.language)
        }) {
            return self.are_unit_spans_covered(units, block, false, after);
        }
        let Some(units) = sub_splitter::review_unit_spans(block, self.language) else {
            return false;
        };
        self.are_unit_spans_covered(&units, block, false, after)
    }
}

fn collect_diff_review_blocks_for_target_inputs(
    target_inputs: &[TargetFileDiffInput],
    head_blocks: &[Block],
    language: Language,
) -> Vec<DiffReviewBlock> {
    let mut candidates = Vec::new();
    for target_input in target_inputs {
        let base_blocks = target_input
            .base
            .as_ref()
            .map(|file| file.blocks.as_slice())
            .unwrap_or_default();
        candidates.extend(collect_diff_review_blocks_for_file(
            base_blocks,
            head_blocks,
            target_input.file_diff.hunks(),
            language,
        ));
    }
    dedupe_diff_review_blocks(candidates)
}

fn collect_diff_review_blocks_for_file(
    base_blocks: &[Block],
    head_blocks: &[Block],
    hunks: &[vcs::DiffHunk],
    language: Language,
) -> Vec<DiffReviewBlock> {
    let changed_lines = vcs::DiffChangedLineIndex::from_hunks(hunks, language);
    let mut unmatched_base = vec![true; base_blocks.len()];
    let mut unmatched_head = vec![true; head_blocks.len()];
    // Reserve semantic survivors before positional evidence can consume them.
    let mut matched = reserve_unique_semantic_matches(
        base_blocks,
        head_blocks,
        &mut unmatched_base,
        &mut unmatched_head,
    );
    // Remaining survivors require real unchanged old/head coordinate overlap.
    let unchanged_lines = UnchangedLineIndex::from_hunks(hunks);
    matched.extend(reserve_unique_unchanged_line_matches(
        base_blocks,
        head_blocks,
        &mut unmatched_base,
        &mut unmatched_head,
        &unchanged_lines,
    ));
    // Positional anchors may pair only blocks independently changed on both sides.
    matched.extend(reserve_unique_positional_matches(
        base_blocks,
        head_blocks,
        &mut unmatched_base,
        &mut unmatched_head,
        &changed_lines,
        hunks,
    ));

    let mut diff_blocks = Vec::new();
    for (base_index, head_index) in matched {
        let base = &base_blocks[base_index];
        let head = &head_blocks[head_index];
        if changed_lines.change_kind_for_block(vcs::DiffBlockOwnership::Matched { base, head })
            == vcs::BlockDiffChangeKind::ReviewableChanges
        {
            diff_blocks.push(diff_review_block(Some(base.clone()), Some(head.clone())));
        }
    }

    for (index, base) in base_blocks.iter().enumerate() {
        if unmatched_base[index]
            && changed_lines.change_kind_for_block(vcs::DiffBlockOwnership::BaseOnly(base))
                == vcs::BlockDiffChangeKind::ReviewableChanges
        {
            diff_blocks.push(diff_review_block(Some(base.clone()), None));
        }
    }

    for (index, head) in head_blocks.iter().enumerate() {
        if unmatched_head[index]
            && changed_lines.change_kind_for_block(vcs::DiffBlockOwnership::HeadOnly(head))
                == vcs::BlockDiffChangeKind::ReviewableChanges
        {
            diff_blocks.push(diff_review_block(None, Some(head.clone())));
        }
    }

    sort_diff_review_blocks(&mut diff_blocks);
    diff_blocks
}

fn diff_review_block(base: Option<Block>, head: Option<Block>) -> DiffReviewBlock {
    let sides = DiffBlockSides { base, head };
    DiffReviewBlock {
        change_kind: classify_block_change_kind(&sides)
            .unwrap_or_else(|| panic!("diff review block must own at least one side")),
        sides,
    }
}

fn reserve_unique_semantic_matches(
    base_blocks: &[Block],
    head_blocks: &[Block],
    unmatched_base: &mut [bool],
    unmatched_head: &mut [bool],
) -> Vec<(usize, usize)> {
    let mut base_by_identifier = semantic_block_indices(base_blocks);
    let head_by_identifier = semantic_block_indices(head_blocks);
    let mut matches = Vec::new();

    for (identifier, base_indices) in base_by_identifier.drain() {
        let Some(head_indices) = head_by_identifier.get(&identifier) else {
            continue;
        };
        if base_indices.len() != 1 || head_indices.len() != 1 {
            continue;
        }

        let base_index = base_indices[0];
        let head_index = head_indices[0];
        if unmatched_base[base_index] && unmatched_head[head_index] {
            unmatched_base[base_index] = false;
            unmatched_head[head_index] = false;
            matches.push((base_index, head_index));
        }
    }
    matches.sort_unstable_by_key(|(base_index, _)| *base_index);
    matches
}

fn semantic_block_indices(blocks: &[Block]) -> HashMap<(BlockKind, String), Vec<usize>> {
    let mut by_identifier = HashMap::new();
    for (index, block) in blocks.iter().enumerate() {
        let Some(identifier) = review_metadata::semantic_block_identifier(block) else {
            continue;
        };
        by_identifier
            .entry((block.kind, identifier))
            .or_insert_with(Vec::new)
            .push(index);
    }
    by_identifier
}

fn reserve_unique_unchanged_line_matches(
    base_blocks: &[Block],
    head_blocks: &[Block],
    unmatched_base: &mut [bool],
    unmatched_head: &mut [bool],
    unchanged_lines: &UnchangedLineIndex,
) -> Vec<(usize, usize)> {
    let base_choices = base_blocks
        .iter()
        .enumerate()
        .map(|(base_index, base)| {
            unmatched_base[base_index].then(|| {
                unique_best_overlap(
                    head_blocks
                        .iter()
                        .enumerate()
                        .filter(|(head_index, head)| {
                            unmatched_head[*head_index] && head.kind == base.kind
                        })
                        .map(|(head_index, head)| {
                            (head_index, unchanged_lines.overlap_for_blocks(base, head))
                        }),
                )
            })
        })
        .collect::<Vec<_>>();
    let head_choices = head_blocks
        .iter()
        .enumerate()
        .map(|(head_index, head)| {
            unmatched_head[head_index].then(|| {
                unique_best_overlap(
                    base_blocks
                        .iter()
                        .enumerate()
                        .filter(|(base_index, base)| {
                            unmatched_base[*base_index] && base.kind == head.kind
                        })
                        .map(|(base_index, base)| {
                            (base_index, unchanged_lines.overlap_for_blocks(base, head))
                        }),
                )
            })
        })
        .collect::<Vec<_>>();

    let mut matches = Vec::new();
    for (base_index, head_index) in base_choices.into_iter().enumerate() {
        let Some(Some(head_index)) = head_index else {
            continue;
        };
        if head_choices[head_index] == Some(Some(base_index)) {
            unmatched_base[base_index] = false;
            unmatched_head[head_index] = false;
            matches.push((base_index, head_index));
        }
    }
    matches
}
fn reserve_unique_positional_matches(
    base_blocks: &[Block],
    head_blocks: &[Block],
    unmatched_base: &mut [bool],
    unmatched_head: &mut [bool],
    changed_lines: &vcs::DiffChangedLineIndex,
    hunks: &[vcs::DiffHunk],
) -> Vec<(usize, usize)> {
    let base_reviewable = base_blocks
        .iter()
        .enumerate()
        .map(|(index, block)| {
            unmatched_base[index]
                && changed_lines.change_kind_for_block(vcs::DiffBlockOwnership::BaseOnly(block))
                    == vcs::BlockDiffChangeKind::ReviewableChanges
        })
        .collect::<Vec<_>>();
    let head_reviewable = head_blocks
        .iter()
        .enumerate()
        .map(|(index, block)| {
            unmatched_head[index]
                && changed_lines.change_kind_for_block(vcs::DiffBlockOwnership::HeadOnly(block))
                    == vcs::BlockDiffChangeKind::ReviewableChanges
        })
        .collect::<Vec<_>>();
    let mut sorted_hunks = hunks.iter().collect::<Vec<_>>();
    sorted_hunks.sort_by_key(|hunk| (hunk.old_start, hunk.new_start));
    let mapped_base_ranges = base_blocks
        .iter()
        .map(|block| mapped_head_range_for_base_block(block, &sorted_hunks))
        .collect::<Vec<_>>();

    let base_choices = base_blocks
        .iter()
        .enumerate()
        .map(|(base_index, base)| {
            base_reviewable[base_index].then(|| {
                unique_best_overlap(
                    head_blocks
                        .iter()
                        .enumerate()
                        .filter(|(head_index, head)| {
                            head_reviewable[*head_index] && head.kind == base.kind
                        })
                        .map(|(head_index, head)| {
                            (
                                head_index,
                                line_range_overlap(
                                    &mapped_base_ranges[base_index],
                                    &block_line_range(head),
                                ),
                            )
                        }),
                )
            })
        })
        .collect::<Vec<_>>();
    let head_choices = head_blocks
        .iter()
        .enumerate()
        .map(|(head_index, head)| {
            head_reviewable[head_index].then(|| {
                unique_best_overlap(
                    base_blocks
                        .iter()
                        .enumerate()
                        .filter(|(base_index, base)| {
                            base_reviewable[*base_index] && base.kind == head.kind
                        })
                        .map(|(base_index, _)| {
                            (
                                base_index,
                                line_range_overlap(
                                    &mapped_base_ranges[base_index],
                                    &block_line_range(head),
                                ),
                            )
                        }),
                )
            })
        })
        .collect::<Vec<_>>();

    let mut matches = Vec::new();
    for (base_index, head_index) in base_choices.into_iter().enumerate() {
        let Some(Some(head_index)) = head_index else {
            continue;
        };
        if head_choices[head_index] == Some(Some(base_index)) {
            unmatched_base[base_index] = false;
            unmatched_head[head_index] = false;
            matches.push((base_index, head_index));
        }
    }
    matches
}

fn unique_best_overlap(overlaps: impl Iterator<Item = (usize, u32)>) -> Option<usize> {
    let mut best_index = None;
    let mut best_overlap = 0;
    let mut tied = false;
    for (index, overlap) in overlaps.filter(|(_, overlap)| *overlap > 0) {
        if overlap > best_overlap {
            best_index = Some(index);
            best_overlap = overlap;
            tied = false;
        } else if overlap == best_overlap {
            tied = true;
        }
    }
    (!tied).then_some(best_index).flatten()
}
fn mapped_head_range_for_base_block(
    base_block: &Block,
    sorted_hunks: &[&vcs::DiffHunk],
) -> std::ops::Range<u32> {
    let old_start = u32::try_from(base_block.start_line.saturating_add(1)).unwrap_or(u32::MAX);
    let old_end_inclusive = u32::try_from(base_block.end_line)
        .unwrap_or(u32::MAX)
        .max(old_start);
    let start = map_base_line_to_head_anchor(old_start, sorted_hunks);
    let end_anchor = map_base_line_to_head_anchor(old_end_inclusive, sorted_hunks);
    start..end_anchor.saturating_add(1)
}

fn map_base_line_to_head_anchor(old_line: u32, sorted_hunks: &[&vcs::DiffHunk]) -> u32 {
    let mut old_cursor = 1u32;
    let mut new_cursor = 1u32;

    for hunk in sorted_hunks {
        if old_cursor < hunk.old_start {
            if old_line >= old_cursor && old_line < hunk.old_start {
                return new_cursor.saturating_add(old_line - old_cursor);
            }
            let gap = hunk.old_start - old_cursor;
            old_cursor = hunk.old_start;
            new_cursor = new_cursor.saturating_add(gap);
        }

        for line in &hunk.lines {
            match line.kind {
                vcs::DiffLineKind::Context => {
                    if old_line == old_cursor {
                        return new_cursor;
                    }
                    old_cursor = old_cursor.saturating_add(1);
                    new_cursor = new_cursor.saturating_add(1);
                }
                vcs::DiffLineKind::Removed => {
                    if old_line == old_cursor {
                        return new_cursor;
                    }
                    old_cursor = old_cursor.saturating_add(1);
                }
                vcs::DiffLineKind::Added => new_cursor = new_cursor.saturating_add(1),
            }
        }
    }

    let delta = i64::from(new_cursor) - i64::from(old_cursor);
    let mapped = i64::from(old_line) + delta;
    u32::try_from(mapped.max(1).min(i64::from(u32::MAX))).unwrap_or(u32::MAX)
}

#[derive(Debug, Clone, Copy)]
struct UnchangedLineSegment {
    base_start: u32,
    base_end: u32,
    head_start: u32,
}

#[derive(Debug, Default)]
struct UnchangedLineIndex {
    segments: Vec<UnchangedLineSegment>,
}

impl UnchangedLineIndex {
    fn from_hunks(hunks: &[vcs::DiffHunk]) -> Self {
        let mut sorted_hunks = hunks.iter().collect::<Vec<_>>();
        sorted_hunks.sort_by_key(|hunk| (hunk.old_start, hunk.new_start));

        let mut index = Self::default();
        let mut old_line = 1;
        let mut new_line = 1;
        for hunk in sorted_hunks {
            index.push_segment(old_line, hunk.old_start, new_line);
            old_line = hunk.old_start;
            new_line = hunk.new_start;

            for line in &hunk.lines {
                match line.kind {
                    vcs::DiffLineKind::Context => {
                        index.push_segment(old_line, old_line.saturating_add(1), new_line);
                        old_line = old_line.saturating_add(1);
                        new_line = new_line.saturating_add(1);
                    }
                    vcs::DiffLineKind::Removed => old_line = old_line.saturating_add(1),
                    vcs::DiffLineKind::Added => new_line = new_line.saturating_add(1),
                }
            }
        }
        index.push_segment(old_line, u32::MAX, new_line);
        index
    }

    fn overlap_for_blocks(&self, base: &Block, head: &Block) -> u32 {
        let base_range = block_line_range(base);
        let head_range = block_line_range(head);
        let first = self
            .segments
            .partition_point(|segment| segment.base_end <= base_range.start);
        let mut total = 0u32;
        for segment in &self.segments[first..] {
            if segment.base_start >= base_range.end {
                break;
            }
            let base_overlap_start = base_range.start.max(segment.base_start);
            let base_overlap_end = base_range.end.min(segment.base_end);
            if base_overlap_start >= base_overlap_end {
                continue;
            }

            let offset = base_overlap_start.saturating_sub(segment.base_start);
            let mapped_head_start = segment.head_start.saturating_add(offset);
            let mapped_head_end =
                mapped_head_start.saturating_add(base_overlap_end - base_overlap_start);
            total = total.saturating_add(line_range_overlap(
                &(mapped_head_start..mapped_head_end),
                &head_range,
            ));
        }
        total
    }

    fn push_segment(&mut self, base_start: u32, base_end: u32, head_start: u32) {
        if base_start >= base_end {
            return;
        }
        if let Some(last) = self.segments.last_mut()
            && last.base_end == base_start
            && last
                .head_start
                .saturating_add(last.base_end - last.base_start)
                == head_start
        {
            last.base_end = base_end;
            return;
        }
        self.segments.push(UnchangedLineSegment {
            base_start,
            base_end,
            head_start,
        });
    }
}

/// Keeps one candidate per display block. Overlapping targets (e.g. `main`
/// plus `rev:HEAD`) pair the same head block with different bases, but each
/// display block is a single review node, so the most informative pair wins:
/// a changed pair over an addition over a deletion, first target on ties.
fn dedupe_diff_review_blocks(blocks: Vec<DiffReviewBlock>) -> Vec<DiffReviewBlock> {
    let mut index_by_display: HashMap<_, usize> = HashMap::new();
    let mut deduped: Vec<DiffReviewBlock> = Vec::with_capacity(blocks.len());
    for block in blocks {
        let display = block.display_block();
        match index_by_display.entry((display.hash.clone(), display.byte_span())) {
            std::collections::hash_map::Entry::Occupied(entry) => {
                let kept = &mut deduped[*entry.get()];
                if diff_candidate_preference(block.change_kind)
                    < diff_candidate_preference(kept.change_kind)
                {
                    *kept = block;
                }
            }
            std::collections::hash_map::Entry::Vacant(entry) => {
                entry.insert(deduped.len());
                deduped.push(block);
            }
        }
    }
    sort_diff_review_blocks(&mut deduped);
    deduped
}

fn diff_candidate_preference(change_kind: BlockChangeKind) -> u8 {
    match change_kind {
        BlockChangeKind::Changed => 0,
        BlockChangeKind::Added => 1,
        BlockChangeKind::Deleted => 2,
    }
}

fn sort_diff_review_blocks(blocks: &mut [DiffReviewBlock]) {
    blocks.sort_by(|left, right| {
        let left_display = left.display_block();
        let right_display = right.display_block();
        (
            left_display.start_byte,
            Reverse(left_display.end_byte),
            left_display.start_line,
            Reverse(left_display.end_line),
            left_display.kind.default_review_priority(),
            left_display.hash.as_str(),
            left.sides
                .base
                .as_ref()
                .map(|side| (side.hash.as_str(), side.start_byte, side.end_byte)),
            left.sides
                .head
                .as_ref()
                .map(|side| (side.hash.as_str(), side.start_byte, side.end_byte)),
        )
            .cmp(&(
                right_display.start_byte,
                Reverse(right_display.end_byte),
                right_display.start_line,
                Reverse(right_display.end_line),
                right_display.kind.default_review_priority(),
                right_display.hash.as_str(),
                right
                    .sides
                    .base
                    .as_ref()
                    .map(|side| (side.hash.as_str(), side.start_byte, side.end_byte)),
                right
                    .sides
                    .head
                    .as_ref()
                    .map(|side| (side.hash.as_str(), side.start_byte, side.end_byte)),
            ))
    });
}

fn block_line_range(block: &Block) -> std::ops::Range<u32> {
    let start = u32::try_from(block.start_line.saturating_add(1)).unwrap_or(u32::MAX);
    let end = u32::try_from(block.end_line.saturating_add(1)).unwrap_or(u32::MAX);
    start..end
}

fn line_range_overlap(a: &std::ops::Range<u32>, b: &std::ops::Range<u32>) -> u32 {
    let start = a.start.max(b.start);
    let end = a.end.min(b.end);
    end.saturating_sub(start)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::block::ByteSpan;
    use crate::hashing::TreeHash;
    use crate::store::{CommitId, Record, ReviewDatabase};
    use crate::test_git::{CurrentDirGuard, run_git, temp_git_repo};
    use std::fs;
    use std::path::Path;

    fn make_block(kind: BlockKind, tags: &[&str]) -> Block {
        Block {
            hash: TreeHash::new("hash"),
            content: "content".to_string(),
            kind,
            tags: tags.iter().map(|tag| (*tag).to_string()).collect(),
            complexity: None,
            start_line: 0,
            end_line: 1,
            start_byte: 0,
            end_byte: "content".len(),
        }
    }

    #[test]
    fn test_review_priority_ordering() {
        let test_block = make_block(BlockKind::Function, &["test"]);
        let signature_block = make_block(BlockKind::FunctionSignature, &[]);
        let function_block = make_block(BlockKind::Function, &[]);

        let ordered = [
            make_block(BlockKind::Struct, &[]),
            test_block,
            signature_block,
            function_block,
        ];

        for window in ordered.windows(2) {
            let first = kind_rank(&window[0]);
            let second = kind_rank(&window[1]);
            assert!(
                first < second,
                "expected {:?} (rank {}) before {:?} (rank {})",
                window[0].kind,
                first,
                window[1].kind,
                second
            );
        }

        let data_rank = kind_rank(&make_block(BlockKind::Struct, &[]));
        assert_eq!(data_rank, kind_rank(&make_block(BlockKind::Enum, &[])));
        assert_eq!(data_rank, kind_rank(&make_block(BlockKind::Type, &[])));
        assert_eq!(data_rank, kind_rank(&make_block(BlockKind::Interface, &[])));
        assert_eq!(data_rank, kind_rank(&make_block(BlockKind::Class, &[])));
    }

    fn approved_record_for_block(block: &Block, path: &str) -> Record {
        serde_json::from_value(serde_json::json!({
            "id": uuid::Uuid::new_v4().to_string(),
            "version": crate::store::CURRENT_VERSION,
            "target": { "kind": "block", "hash": block.hash.as_str() },
            "check": "review",
            "verdict": "approved",
            "identity": { "type": "email", "email": "a@example.com" },
            "repo_ref": { "type": "vcs", "system": "git", "revision": "deadbeef" },
            "block_state": "committed",
            "timestamp": 1,
            "path_hint": path,
            "line_hint": block.start_line,
            "note": null,
            "comment_scope": null,
            "comment_context": null,
            "comment_anchor": null,
            "attestations": null
        }))
        .unwrap()
    }

    fn approved_hash_only_record_for_block(block: &Block) -> Record {
        serde_json::from_value(serde_json::json!({
            "id": uuid::Uuid::new_v4().to_string(),
            "version": crate::store::CURRENT_VERSION,
            "target": { "kind": "block", "hash": block.hash.as_str() },
            "check": "review",
            "verdict": "approved",
            "identity": { "type": "email", "email": "a@example.com" },
            "repo_ref": { "type": "vcs", "system": "git", "revision": "deadbeef" },
            "block_state": "committed",
            "timestamp": 1,
            "path_hint": null,
            "line_hint": null,
            "note": null,
            "comment_scope": null,
            "comment_context": null,
            "comment_anchor": null,
            "attestations": null
        }))
        .unwrap()
    }

    /// A long block is covered exactly when every review unit is approved,
    /// and the units indexed during coverage build must give the same answer
    /// as splitting the block again.
    #[test]
    fn approved_review_units_cover_long_block_through_indexed_split() {
        let body = (0..20)
            .map(|index| format!("    let value_{index} = {index};\n\n"))
            .collect::<String>();
        let source = format!("fn long() {{\n{body}}}\n");
        let function =
            Block::from_file_range(&source, BlockKind::Function, ByteSpan::new(0, source.len()))
                .unwrap_or_else(|error| panic!("function source range should be valid: {error}"));
        let units = sub_splitter::split_result(&function, Language::Rust)
            .unwrap_or_else(|error| panic!("long function should split: {error:#}"));
        assert_eq!(
            units.semantics,
            sub_splitter::SubSplitSemantics::ReviewUnits
        );
        assert!(units.blocks.len() > 2, "{:#?}", units.blocks);

        let mut builder = crate::tree::TreeBuilder::new();
        let root = builder.root();
        let file = builder.add_file(
            root,
            "lib.rs".to_string(),
            "src/lib.rs".to_string(),
            "file-hash".to_string(),
            Language::Rust,
        );
        builder.add_block(
            file,
            "long".to_string(),
            "src/lib.rs".to_string(),
            function.clone(),
            Language::Rust,
        );
        let tree = builder.finalize();
        let file_path = RepoPath::new("src/lib.rs").unwrap();
        let node_id = tree.find_block_node(file_path.as_str(), &function);
        assert!(node_id.is_some());
        let query = ResolvedReviewQuery {
            filters: BlockFilters::default(),
            scan_options: ScanOptions::default(),
            content_source: ReviewContentSource::Workdir,
            path_selection: ReviewPathSelection::All,
            diff_selection: ReviewDiffSelection::None,
        };
        let review_check = ReviewCheck::review();
        // Exactly the units coverage requires, so dropping one must uncover.
        let approvals = units
            .blocks
            .iter()
            .filter(|unit| {
                query.filters.allows_subblock(unit.kind)
                    && !should_skip_whitespace_only_by_default(unit, &query.filters)
            })
            .map(|unit| approved_record_for_block(unit, "src/lib.rs"))
            .collect::<Vec<_>>();
        assert!(approvals.len() > 1);

        for (approved, expected) in [(approvals.len(), true), (approvals.len() - 1, false)] {
            let database = ReviewDatabase::from_records(approvals[..approved].to_vec());
            let coverage = CoverageIndex::build(&tree, &database).unwrap();
            for node in [node_id, None] {
                assert_eq!(
                    SubblockCoverage {
                        language: Language::Rust,
                        query: &query,
                        coverage: &coverage,
                        review_check: &review_check,
                        change: ReviewedBlockChange::Content,
                        file_path: &file_path,
                    }
                    .is_covered(&function, node, None),
                    expected,
                    "{approved} of {} units approved, node {node:?}",
                    approvals.len()
                );
            }
        }
    }

    #[test]
    fn structural_child_coverage_does_not_cover_container_header() {
        let source = "type User struct {\n\tName string\n\tAge int\n}\n";
        let container =
            Block::from_file_range(source, BlockKind::Struct, ByteSpan::new(0, source.len()))
                .unwrap_or_else(|error| panic!("container source range should be valid: {error}"));
        let children = match sub_splitter::split_result(&container, Language::Go) {
            Ok(children) => children,
            Err(error) => panic!("expected split result: {error:#}"),
        };
        assert_eq!(
            children.semantics,
            sub_splitter::SubSplitSemantics::StructuralChildren
        );
        assert!(!children.blocks.is_empty());

        let mut builder = crate::tree::TreeBuilder::new();
        let root = builder.root();
        let file = builder.add_file(
            root,
            "model.go".to_string(),
            "src/model.go".to_string(),
            "file-hash".to_string(),
            Language::Go,
        );
        builder.add_block(
            file,
            "user".to_string(),
            "src/model.go".to_string(),
            container.clone(),
            Language::Go,
        );
        let tree = builder.finalize();
        let records = children
            .blocks
            .iter()
            .map(|block| approved_record_for_block(block, "src/model.go"))
            .collect::<Vec<_>>();
        let database = ReviewDatabase::from_records(records);
        let coverage = CoverageIndex::build(&tree, &database).unwrap();
        let query = ResolvedReviewQuery {
            filters: BlockFilters::default(),
            scan_options: ScanOptions::default(),
            content_source: ReviewContentSource::Workdir,
            path_selection: ReviewPathSelection::All,
            diff_selection: ReviewDiffSelection::None,
        };
        let review_check = ReviewCheck::new("review").unwrap();
        let file_path = RepoPath::new("src/model.go").unwrap();

        assert!(
            !SubblockCoverage {
                language: Language::Go,
                query: &query,
                coverage: &coverage,
                review_check: &review_check,
                change: ReviewedBlockChange::Content,
                file_path: &file_path,
            }
            .is_covered(
                &container,
                tree.find_block_node(file_path.as_str(), &container),
                None,
            ),
            "approved structural children must not cover omitted container header"
        );
    }

    #[test]
    fn diff_coverage_candidate_universe_precedes_display_filters() {
        let visible_content = std::iter::once("Shared review unit.\n".to_string())
            .chain((1..=50).map(|index| format!("Visible review unit {index}.\n")))
            .collect::<String>();
        let hidden_content = std::iter::once("Shared review unit.\n".to_string())
            .chain((1..=50).map(|index| format!("Hidden review unit {index}.\n")))
            .collect::<String>();
        let source = format!("{visible_content}{hidden_content}");
        let visible_parent = Block::from_file_range(
            &source,
            BlockKind::Paragraph,
            ByteSpan::new(0, visible_content.len()),
        )
        .unwrap_or_else(|error| panic!("visible parent should be source-backed: {error:#}"));
        let hidden_parent = Block::from_file_range(
            &source,
            BlockKind::Import,
            ByteSpan::new(visible_content.len(), source.len()),
        )
        .unwrap_or_else(|error| panic!("hidden parent should be source-backed: {error:#}"));
        let visible_units = sub_splitter::split_result(&visible_parent, Language::Text)
            .unwrap_or_else(|error| panic!("visible parent should split: {error:#}"));
        let hidden_units = sub_splitter::split_result(&hidden_parent, Language::Text)
            .unwrap_or_else(|error| panic!("hidden parent should split: {error:#}"));
        assert_eq!(
            visible_units.semantics,
            sub_splitter::SubSplitSemantics::ReviewUnits
        );
        assert_eq!(
            hidden_units.semantics,
            sub_splitter::SubSplitSemantics::ReviewUnits
        );
        assert!(visible_units.blocks.len() > 50);
        assert!(hidden_units.blocks.len() > 50);
        let visible_shared = &visible_units.blocks[0];
        let hidden_shared = &hidden_units.blocks[0];
        assert_eq!(visible_shared.hash, hidden_shared.hash);
        assert_ne!(visible_shared.byte_span(), hidden_shared.byte_span());

        let mut records = visible_units
            .blocks
            .iter()
            .skip(1)
            .chain(hidden_units.blocks.iter().skip(1))
            .map(|unit| approved_record_for_block(unit, "notes.txt"))
            .collect::<Vec<_>>();
        records.push(approved_hash_only_record_for_block(visible_shared));
        let database = ReviewDatabase::from_records(records);
        let review_files = vec![DiffReviewFile {
            path: RepoPath::new("notes.txt").unwrap(),
            language: Language::Text,
            file_hash: TreeHash::new("notes-tree"),
            change_kind: FileChangeKind::Changed,
            blocks: vec![
                DiffReviewBlock {
                    sides: DiffBlockSides {
                        base: Some(visible_parent.clone()),
                        head: Some(visible_parent.clone()),
                    },
                    change_kind: BlockChangeKind::Changed,
                },
                DiffReviewBlock {
                    sides: DiffBlockSides {
                        base: Some(hidden_parent.clone()),
                        head: Some(hidden_parent.clone()),
                    },
                    change_kind: BlockChangeKind::Changed,
                },
            ],
        }];
        let (tree, _, _, _) = build_tree_from_diff_review_files(&review_files)
            .unwrap_or_else(|error| panic!("complete changed diff tree should build: {error:#}"));
        let coverage = CoverageIndex::build(&tree, &database).unwrap();
        let review_check = ReviewCheck::review();
        let file_path = RepoPath::new("notes.txt").unwrap();
        let modes = [
            (
                "only",
                BlockFilters::from_lists(&[BlockKind::Paragraph], &[]),
            ),
            (
                "exclude",
                BlockFilters::from_lists(&[], &[BlockKind::Import]),
            ),
            ("default", BlockFilters::default()),
        ];

        for (mode, filters) in modes {
            let query = ResolvedReviewQuery {
                filters,
                scan_options: ScanOptions::default(),
                content_source: ReviewContentSource::Workdir,
                path_selection: ReviewPathSelection::All,
                diff_selection: ReviewDiffSelection::None,
            };
            assert!(
                query.filters.allows_block(visible_parent.kind)
                    && !should_skip_whitespace_only_by_default(&visible_parent, &query.filters)
                    && !should_skip_imports_by_default(
                        file_path.as_str(),
                        &visible_parent,
                        &query.filters,
                    ),
                "{mode} must retain the visible changed parent"
            );
            assert!(
                !query.filters.allows_block(hidden_parent.kind)
                    || should_skip_whitespace_only_by_default(&hidden_parent, &query.filters)
                    || should_skip_imports_by_default(
                        file_path.as_str(),
                        &hidden_parent,
                        &query.filters,
                    ),
                "{mode} must hide the second changed parent from presentation"
            );
            assert_eq!(
                coverage
                    .block(&file_path, visible_shared)
                    .direct_latest_verdict_for(&review_check),
                None,
                "{mode} must leave the visible shared generated unit unapproved"
            );
            assert_eq!(
                coverage
                    .block(&file_path, hidden_shared)
                    .direct_latest_verdict_for(&review_check),
                None,
                "{mode} must retain the hidden shared generated unit as an ambiguous candidate"
            );
            let visible_node = tree.find_block_node(file_path.as_str(), &visible_parent);
            assert!(visible_node.is_some());
            for node in [visible_node, None] {
                assert!(
                    !SubblockCoverage {
                        language: Language::Text,
                        query: &query,
                        coverage: &coverage,
                        review_check: &review_check,
                        change: ReviewedBlockChange::Content,
                        file_path: &file_path,
                    }
                    .is_covered(&visible_parent, node, None),
                    "{mode} must not clear the visible parent from the shared coarse approval \
                     (node {node:?})"
                );
            }
            let presentation = collect_diff_review_presentation(
                &query,
                &review_files,
                &tree,
                &coverage,
                &review_check,
            );
            let visible_node = tree
                .find_block_node(file_path.as_str(), &visible_parent)
                .unwrap_or_else(|| panic!("{mode} visible parent should remain in the diff tree"));
            let hidden_node = tree
                .find_block_node(file_path.as_str(), &hidden_parent)
                .unwrap_or_else(|| panic!("{mode} hidden parent should remain in the diff tree"));
            assert_eq!(
                presentation.total_blocks, 1,
                "{mode} must count only the visible changed parent"
            );
            assert_eq!(
                presentation.unreviewed_files.len(),
                1,
                "{mode} must present the visible parent as unreviewed"
            );
            assert_eq!(
                presentation.unreviewed_files[0].blocks.len(),
                1,
                "{mode} must not leak the hidden parent into the visible summary"
            );
            assert_eq!(
                (
                    presentation.unreviewed_files[0].blocks[0]
                        .block
                        .hash
                        .clone(),
                    presentation.unreviewed_files[0].blocks[0].block.byte_span(),
                ),
                (visible_parent.hash.clone(), visible_parent.byte_span()),
                "{mode} must present only the visible parent"
            );
            assert!(
                presentation.unreviewed_block_nodes.contains(&visible_node)
                    && !presentation.unreviewed_block_nodes.contains(&hidden_node)
                    && presentation.unreviewed_block_nodes.len() == 1,
                "{mode} must keep hidden diff nodes out of visible unreviewed state"
            );
            assert!(
                presentation.commented_block_nodes.is_empty(),
                "{mode} must keep hidden diff nodes out of visible comment state"
            );
        }
    }

    #[test]
    fn parse_review_request_defaults_to_dirty_worktree() {
        let request = parse_review_request(false, &[], None)
            .unwrap_or_else(|error| panic!("expected default request: {error}"));
        assert_eq!(
            request,
            ReviewRequest::Targets(vec![ReviewTarget::DirtyWorktree])
        );
    }

    #[test]
    fn parse_review_request_parses_typed_file_and_revision_targets() {
        let request = parse_review_request(
            false,
            &[
                ReviewTarget::File(RepoPath::new("src/lib.rs").unwrap()),
                ReviewTarget::RevisionRange(RevisionRangeExpr::new("abc1234", "def5678").unwrap()),
            ],
            None,
        )
        .unwrap_or_else(|error| panic!("expected typed targets: {error}"));

        assert_eq!(
            request,
            ReviewRequest::Targets(vec![
                ReviewTarget::File(RepoPath::new("src/lib.rs").unwrap()),
                ReviewTarget::RevisionRange(RevisionRangeExpr::new("abc1234", "def5678").unwrap()),
            ])
        );
    }

    #[test]
    fn review_target_from_str_supports_dirty_and_main() {
        assert_eq!(
            ReviewTarget::from_cli("dirty").unwrap(),
            ReviewTarget::DirtyWorktree
        );
        assert_eq!(
            ReviewTarget::from_cli("main").unwrap(),
            ReviewTarget::MainDiff
        );
    }

    #[test]
    fn resolve_review_command_targets_rejects_pull_request_target() {
        let err = resolve_review_command_targets(
            false,
            &[ReviewTarget::from_cli("pr:11").unwrap()],
            None,
        )
        .unwrap_err();
        assert!(
            err.to_string()
                .contains("Pull request targets are only supported by `trueflow tui --target ...`")
        );
    }

    #[test]
    fn expand_cli_review_targets_combines_since_with_explicit_targets() {
        let targets = expand_cli_review_targets_with(
            &[ReviewTarget::Dir(RepoPath::new("src").unwrap())],
            Some("abc1234"),
            &|_| Ok(()),
        )
        .unwrap_or_else(|error| panic!("expected combined since+target expansion: {error}"));

        assert_eq!(
            targets,
            vec![
                ReviewTarget::Dir(RepoPath::new("src").unwrap()),
                ReviewTarget::RevisionRange(RevisionRangeExpr::new("abc1234", "HEAD").unwrap()),
            ]
        );
    }

    #[test]
    fn collect_review_returns_empty_without_scanning_when_path_selection_is_empty() {
        let query = ResolvedReviewQuery {
            filters: BlockFilters::default(),
            scan_options: ScanOptions::default(),
            content_source: ReviewContentSource::Workdir,
            path_selection: ReviewPathSelection::Empty,
            diff_selection: ReviewDiffSelection::None,
        };

        let collected = collect_review(&query)
            .unwrap_or_else(|error| panic!("expected empty review to collect: {error}"));

        assert!(collected.summary.files.is_empty());
        assert_eq!(collected.summary.total_blocks, 0);
        assert!(collected.unreviewed_block_nodes.is_empty());
    }

    #[test]
    fn resolve_review_request_rejects_mixed_historical_and_worktree_content_sources() {
        let targets = vec![
            ReviewTarget::DirtyWorktree,
            ReviewTarget::Revision(RevisionExpr::new("abc1234").unwrap()),
        ];

        let err = resolve_review_request(
            ReviewRequest::Targets(targets),
            BlockFilters::default(),
            ScanOptions::default(),
        )
        .unwrap_err();
        assert!(
            err.to_string()
                .contains("Historical targets cannot be mixed with worktree-based targets")
        );
    }

    fn make_diff_block(
        hash: &str,
        kind: BlockKind,
        start_line: usize,
        end_line: usize,
        content: &str,
    ) -> Block {
        let start_byte = start_line;
        let end_byte = start_byte
            .checked_add(content.len())
            .unwrap_or_else(|| panic!("diff fixture byte end overflow"));
        Block {
            hash: TreeHash::new(hash),
            content: content.to_string(),
            kind,
            tags: Vec::new(),
            complexity: None,
            start_line,
            end_line,
            start_byte,
            end_byte,
        }
    }

    fn changed_impl_and_method(base: &str, head: &str) -> Vec<DiffReviewBlock> {
        let pick = |blocks: &[Block], kind: BlockKind| {
            blocks
                .iter()
                .find(|block| block.kind == kind)
                .cloned()
                .unwrap_or_else(|| panic!("missing {kind:?}: {blocks:#?}"))
        };
        let (base_blocks, head_blocks) = (rust_review_blocks(base), rust_review_blocks(head));
        [BlockKind::Impl, BlockKind::Method]
            .into_iter()
            .map(|kind| {
                diff_review_block(
                    Some(pick(&base_blocks, kind)),
                    Some(pick(&head_blocks, kind)),
                )
            })
            .collect()
    }

    #[test]
    fn diff_container_residue_tracks_own_lines_outside_children() {
        let base =
            "struct A;\n\nimpl Foo for A {\n    fn run(&self) -> i32 {\n        1\n    }\n}\n";
        let body_only = changed_impl_and_method(
            base,
            &base.replace("        1\n", "        let value = 2;\n\n        value\n"),
        );
        assert_eq!(
            DiffContainerResidues::new(&body_only).residue(0),
            ContainerResidue::Unchanged,
            "a change inside the only changed child keeps the container hidden"
        );

        let header = changed_impl_and_method(
            base,
            &base
                .replace("impl Foo for A", "impl Foo for A where A: Send")
                .replace("        1\n", "        2\n"),
        );
        assert_eq!(
            DiffContainerResidues::new(&header).residue(0),
            ContainerResidue::Changed,
            "a changed impl header must surface the container"
        );
    }

    #[test]
    fn diff_tree_parenting_uses_shared_side_byte_containment_for_deleted_child() {
        let base_parent = make_diff_block("base-parent", BlockKind::Class, 0, 1, &"P".repeat(100));
        let head_parent = make_diff_block("head-parent", BlockKind::Class, 2, 3, &"H".repeat(100));
        let deleted_child = make_diff_block("deleted-child", BlockKind::Method, 0, 1, "child");
        let file = DiffReviewFile {
            path: RepoPath::new("src/Main.java").unwrap(),
            language: Language::Java,
            file_hash: TreeHash::new("file"),
            change_kind: FileChangeKind::Changed,
            blocks: vec![
                DiffReviewBlock {
                    sides: DiffBlockSides {
                        base: Some(deleted_child.clone()),
                        head: None,
                    },
                    change_kind: BlockChangeKind::Deleted,
                },
                DiffReviewBlock {
                    sides: DiffBlockSides {
                        base: Some(base_parent),
                        head: Some(head_parent.clone()),
                    },
                    change_kind: BlockChangeKind::Changed,
                },
            ],
        };

        let (tree, _, _, _) = build_tree_from_diff_review_files(&[file])
            .unwrap_or_else(|error| panic!("diff tree should build: {error}"));
        let parent_id = tree
            .find_block_node("src/Main.java", &head_parent)
            .unwrap_or_else(|| panic!("expected changed parent display node"));
        let child_id = tree
            .find_block_node("src/Main.java", &deleted_child)
            .unwrap_or_else(|| panic!("expected deleted child node"));

        assert_eq!(tree.parent(child_id), Some(parent_id));
    }

    fn diff_review_blocks(blocks: &[DiffReviewBlock]) -> Vec<&DiffBlockSides> {
        blocks.iter().map(|block| &block.sides).collect()
    }
    fn rust_review_blocks(content: &str) -> Vec<Block> {
        crate::block_splitter::split(content, Language::Rust).into_review_blocks(content)
    }
    fn target_file_diff_input(
        source_path: &str,
        base_content: &str,
        base_blocks: Vec<Block>,
        hunk: vcs::DiffHunk,
    ) -> TargetFileDiffInput {
        let source_location = RepoPath::new(source_path).unwrap();
        let location = RepoPath::new("src/dest.rs").unwrap();
        TargetFileDiffInput {
            base: Some(crate::block::FileState::from_text(
                source_location.clone(),
                Language::Rust,
                base_content.as_bytes(),
                base_blocks,
            )),
            file_diff: vcs::FileDiff::Text {
                changed_path: vcs::ChangedPath {
                    source_location,
                    location,
                },
                hunks: vec![hunk],
            },
        }
    }

    #[test]
    fn classify_file_change_kind_marks_head_and_base_as_changed() {
        assert_eq!(
            classify_file_change_kind(true, true),
            Some(FileChangeKind::Changed)
        );
    }

    #[test]
    fn classify_file_change_kind_marks_base_only_as_deleted() {
        assert_eq!(
            classify_file_change_kind(true, false),
            Some(FileChangeKind::Deleted)
        );
    }

    #[test]
    fn classify_file_change_kind_marks_head_only_as_added() {
        assert_eq!(
            classify_file_change_kind(false, true),
            Some(FileChangeKind::Added)
        );
    }

    #[test]
    fn classify_file_change_kind_returns_none_when_neither_side_exists() {
        assert_eq!(classify_file_change_kind(false, false), None);
    }

    #[test]
    fn classify_block_change_kind_marks_head_only_as_added() {
        let head_block = make_diff_block("head-only", BlockKind::Function, 0, 1, "fn add() {}\n");
        assert_eq!(
            classify_block_change_kind(&DiffBlockSides {
                base: None,
                head: Some(head_block),
            }),
            Some(BlockChangeKind::Added)
        );
    }

    #[test]
    fn classify_block_change_kind_marks_base_only_as_deleted() {
        let base_block = make_diff_block("base-only", BlockKind::Function, 0, 1, "fn gone() {}\n");
        assert_eq!(
            classify_block_change_kind(&DiffBlockSides {
                base: Some(base_block),
                head: None,
            }),
            Some(BlockChangeKind::Deleted)
        );
    }

    #[test]
    fn classify_block_change_kind_marks_paired_block_as_changed() {
        let base_block = make_diff_block(
            "base",
            BlockKind::Function,
            0,
            2,
            "fn demo() {\n    old();\n}\n",
        );
        let head_block = make_diff_block(
            "head",
            BlockKind::Function,
            0,
            2,
            "fn demo() {\n    new();\n}\n",
        );
        assert_eq!(
            classify_block_change_kind(&DiffBlockSides {
                base: Some(base_block),
                head: Some(head_block),
            }),
            Some(BlockChangeKind::Changed)
        );
    }

    #[test]
    fn classify_block_change_kind_returns_none_when_neither_side_exists() {
        assert_eq!(
            classify_block_change_kind(&DiffBlockSides {
                base: None,
                head: None,
            }),
            None
        );
    }

    #[test]
    fn collect_diff_review_blocks_includes_deleted_single_line_module() {
        let base_module = make_diff_block("base-module", BlockKind::Module, 0, 1, "mod common;\n");
        let blocks = collect_diff_review_blocks_for_file(
            std::slice::from_ref(&base_module),
            &[],
            &[vcs::DiffHunk {
                file_path: RepoPath::new("src/lib.rs").unwrap(),
                old_start: 1,
                new_start: 1,
                lines: vec![vcs::DiffHunkLine::removed("mod common;\n")],
            }],
            Language::Rust,
        );

        let sides = diff_review_blocks(&blocks);
        assert_eq!(sides.len(), 1, "expected deleted module review unit");
        assert_eq!(
            sides[0].base.as_ref().map(|block| block.hash.as_str()),
            Some(base_module.hash.as_str())
        );
        assert!(sides[0].head.is_none());
        assert!(sides[0].is_base_only());
    }

    #[test]
    fn collect_diff_review_blocks_includes_deleted_function() {
        let base_function = make_diff_block(
            "base-function",
            BlockKind::Function,
            0,
            3,
            "fn removed() {\n    old_body();\n}\n",
        );
        let blocks = collect_diff_review_blocks_for_file(
            std::slice::from_ref(&base_function),
            &[],
            &[vcs::DiffHunk {
                file_path: RepoPath::new("src/lib.rs").unwrap(),
                old_start: 1,
                new_start: 1,
                lines: vec![
                    vcs::DiffHunkLine::removed("fn removed() {\n"),
                    vcs::DiffHunkLine::removed("    old_body();\n"),
                    vcs::DiffHunkLine::removed("}\n"),
                ],
            }],
            Language::Rust,
        );

        let sides = diff_review_blocks(&blocks);
        assert_eq!(sides.len(), 1, "expected deleted function review unit");
        assert_eq!(
            sides[0].base.as_ref().map(|block| block.hash.as_str()),
            Some(base_function.hash.as_str())
        );
        assert!(sides[0].head.is_none());
    }

    #[test]
    fn collect_diff_review_blocks_keeps_modified_function_and_deleted_code_paragraph() {
        let base_function = make_diff_block(
            "base-function",
            BlockKind::Function,
            0,
            4,
            "fn keep() {\n    first();\n    second();\n}\n",
        );
        let deleted_paragraph = make_diff_block(
            "deleted-paragraph",
            BlockKind::CodeParagraph,
            2,
            3,
            "    second();\n",
        );
        let head_function = make_diff_block(
            "head-function",
            BlockKind::Function,
            0,
            3,
            "fn keep() {\n    first();\n}\n",
        );

        let blocks = collect_diff_review_blocks_for_file(
            &[base_function.clone(), deleted_paragraph.clone()],
            std::slice::from_ref(&head_function),
            &[vcs::DiffHunk {
                file_path: RepoPath::new("src/lib.rs").unwrap(),
                old_start: 1,
                new_start: 1,
                lines: vec![
                    vcs::DiffHunkLine::context("fn keep() {\n"),
                    vcs::DiffHunkLine::context("    first();\n"),
                    vcs::DiffHunkLine::removed("    second();\n"),
                    vcs::DiffHunkLine::context("}\n"),
                ],
            }],
            Language::Rust,
        );

        let sides = diff_review_blocks(&blocks);
        assert_eq!(
            sides.len(),
            2,
            "expected one modified function review unit and one deleted paragraph"
        );
        assert!(
            sides.iter().any(|side| {
                side.base.as_ref().map(|block| block.hash.as_str())
                    == Some(base_function.hash.as_str())
                    && side.head.as_ref().map(|block| block.hash.as_str())
                        == Some(head_function.hash.as_str())
            }),
            "expected paired function review unit: {sides:?}"
        );
        assert!(
            sides.iter().any(|side| {
                side.base.as_ref().map(|block| block.hash.as_str())
                    == Some(deleted_paragraph.hash.as_str())
                    && side.head.is_none()
            }),
            "expected deleted code paragraph review unit: {sides:?}"
        );
    }

    #[test]
    fn collect_diff_review_blocks_does_not_extend_single_line_mapping_after_insertion() {
        let base = make_diff_block("base", BlockKind::CodeParagraph, 9, 10, "target\n");
        let shifted_target = make_diff_block(
            "head-target",
            BlockKind::CodeParagraph,
            10,
            11,
            "target changed\n",
        );
        let adjacent = make_diff_block(
            "head-adjacent",
            BlockKind::CodeParagraph,
            11,
            12,
            "adjacent changed\n",
        );

        let blocks = collect_diff_review_blocks_for_file(
            std::slice::from_ref(&base),
            &[shifted_target.clone(), adjacent.clone()],
            &[vcs::DiffHunk {
                file_path: RepoPath::new("src/lib.rs").unwrap(),
                old_start: 1,
                new_start: 1,
                lines: vec![
                    vcs::DiffHunkLine::added("inserted\n"),
                    vcs::DiffHunkLine::context("line1\n"),
                    vcs::DiffHunkLine::context("line2\n"),
                    vcs::DiffHunkLine::context("line3\n"),
                    vcs::DiffHunkLine::context("line4\n"),
                    vcs::DiffHunkLine::context("line5\n"),
                    vcs::DiffHunkLine::context("line6\n"),
                    vcs::DiffHunkLine::context("line7\n"),
                    vcs::DiffHunkLine::context("line8\n"),
                    vcs::DiffHunkLine::context("line9\n"),
                    vcs::DiffHunkLine::removed("target\n"),
                    vcs::DiffHunkLine::added("target changed\n"),
                    vcs::DiffHunkLine::removed("adjacent\n"),
                    vcs::DiffHunkLine::added("adjacent changed\n"),
                ],
            }],
            Language::Rust,
        );

        let sides = diff_review_blocks(&blocks);
        assert_eq!(sides.len(), 2);
        assert_eq!(
            sides[0].head.as_ref().map(|block| block.hash.as_str()),
            Some(shifted_target.hash.as_str())
        );
        assert_eq!(
            sides[1].head.as_ref().map(|block| block.hash.as_str()),
            Some(adjacent.hash.as_str())
        );
        assert!(sides[1].base.is_none());
    }

    #[test]
    fn collect_diff_review_blocks_block_start_removal_marks_attached_attribute_as_changed() {
        let base_blocks = rust_review_blocks("#[inline]\npub fn retained() {}\n");
        let head_blocks = rust_review_blocks("pub fn retained() {}\n");
        assert_eq!(base_blocks.len(), 1);
        assert_eq!(head_blocks.len(), 1);

        let blocks = collect_diff_review_blocks_for_file(
            &base_blocks,
            &head_blocks,
            &[vcs::DiffHunk {
                file_path: RepoPath::new("src/lib.rs").unwrap(),
                old_start: 1,
                new_start: 1,
                lines: vec![
                    vcs::DiffHunkLine::removed("#[inline]\n"),
                    vcs::DiffHunkLine::context("pub fn retained() {}\n"),
                ],
            }],
            Language::Rust,
        );

        assert_eq!(
            blocks.len(),
            1,
            "expected one paired review unit: {blocks:?}"
        );
        assert_eq!(blocks[0].change_kind, BlockChangeKind::Changed);
        assert_eq!(
            blocks[0]
                .sides
                .base
                .as_ref()
                .map(|block| block.hash.as_str()),
            Some(base_blocks[0].hash.as_str())
        );
        assert_eq!(
            blocks[0]
                .sides
                .head
                .as_ref()
                .map(|block| block.hash.as_str()),
            Some(head_blocks[0].hash.as_str())
        );
        assert_eq!(blocks[0].display_block().hash, head_blocks[0].hash);
    }

    #[test]
    fn collect_diff_review_blocks_block_start_removal_marks_attached_doc_comment_as_changed() {
        let base_blocks = rust_review_blocks("/// Retained documentation.\npub fn retained() {}\n");
        let head_blocks = rust_review_blocks("pub fn retained() {}\n");
        assert_eq!(base_blocks.len(), 1);
        assert_eq!(head_blocks.len(), 1);

        let blocks = collect_diff_review_blocks_for_file(
            &base_blocks,
            &head_blocks,
            &[vcs::DiffHunk {
                file_path: RepoPath::new("src/lib.rs").unwrap(),
                old_start: 1,
                new_start: 1,
                lines: vec![
                    vcs::DiffHunkLine::removed("/// Retained documentation.\n"),
                    vcs::DiffHunkLine::context("pub fn retained() {}\n"),
                ],
            }],
            Language::Rust,
        );

        assert_eq!(
            blocks.len(),
            1,
            "expected one paired review unit: {blocks:?}"
        );
        assert_eq!(blocks[0].change_kind, BlockChangeKind::Changed);
        assert_eq!(
            blocks[0]
                .sides
                .base
                .as_ref()
                .map(|block| block.hash.as_str()),
            Some(base_blocks[0].hash.as_str())
        );
        assert_eq!(
            blocks[0]
                .sides
                .head
                .as_ref()
                .map(|block| block.hash.as_str()),
            Some(head_blocks[0].hash.as_str())
        );
        assert_eq!(blocks[0].display_block().hash, head_blocks[0].hash);
    }

    #[test]
    fn collect_diff_review_blocks_block_start_removal_does_not_attribute_predecessor_to_survivor() {
        let base_blocks = rust_review_blocks("pub fn removed() {}\npub fn retained() {}\n");
        let head_blocks = rust_review_blocks("pub fn retained() {}\n");
        assert_eq!(base_blocks.len(), 2);
        assert_eq!(head_blocks.len(), 1);

        let blocks = collect_diff_review_blocks_for_file(
            &base_blocks,
            &head_blocks,
            &[vcs::DiffHunk {
                file_path: RepoPath::new("src/lib.rs").unwrap(),
                old_start: 1,
                new_start: 1,
                lines: vec![
                    vcs::DiffHunkLine::removed("pub fn removed() {}\n"),
                    vcs::DiffHunkLine::context("pub fn retained() {}\n"),
                ],
            }],
            Language::Rust,
        );

        assert_eq!(
            blocks.len(),
            1,
            "unexpected survivor review unit: {blocks:?}"
        );
        assert_eq!(blocks[0].change_kind, BlockChangeKind::Deleted);
        assert_eq!(
            blocks[0]
                .sides
                .base
                .as_ref()
                .map(|block| block.hash.as_str()),
            Some(base_blocks[0].hash.as_str())
        );
        assert!(blocks[0].sides.head.is_none());
        assert!(
            blocks.iter().all(|block| {
                block
                    .sides
                    .head
                    .as_ref()
                    .is_none_or(|head| head.hash != head_blocks[0].hash)
            }),
            "retained block must not be paired or added: {blocks:?}"
        );
    }

    #[test]
    fn collect_diff_review_blocks_keeps_block_start_replacement_paired() {
        let base = make_diff_block(
            "base-retained",
            BlockKind::Function,
            0,
            1,
            "pub fn retained() {}\n",
        );
        let head = make_diff_block(
            "head-retained",
            BlockKind::Function,
            0,
            1,
            "fn retained() {}\n",
        );

        let blocks = collect_diff_review_blocks_for_file(
            std::slice::from_ref(&base),
            std::slice::from_ref(&head),
            &[vcs::DiffHunk {
                file_path: RepoPath::new("src/lib.rs").unwrap(),
                old_start: 1,
                new_start: 1,
                lines: vec![
                    vcs::DiffHunkLine::removed("pub fn retained() {}\n"),
                    vcs::DiffHunkLine::added("fn retained() {}\n"),
                ],
            }],
            Language::Rust,
        );

        assert_eq!(
            blocks.len(),
            1,
            "expected one paired review unit: {blocks:?}"
        );
        assert_eq!(blocks[0].change_kind, BlockChangeKind::Changed);
        assert_eq!(
            blocks[0]
                .sides
                .base
                .as_ref()
                .map(|block| block.hash.as_str()),
            Some(base.hash.as_str())
        );
        assert_eq!(
            blocks[0]
                .sides
                .head
                .as_ref()
                .map(|block| block.hash.as_str()),
            Some(head.hash.as_str())
        );
    }

    #[test]
    fn collect_diff_review_blocks_filters_block_start_whitespace_churn() {
        let base = make_diff_block("base-whitespace", BlockKind::Code, 0, 1, " \n");
        let head = make_diff_block("head-whitespace", BlockKind::Code, 0, 1, "\t\n");

        let blocks = collect_diff_review_blocks_for_file(
            std::slice::from_ref(&base),
            std::slice::from_ref(&head),
            &[vcs::DiffHunk {
                file_path: RepoPath::new("src/lib.rs").unwrap(),
                old_start: 1,
                new_start: 1,
                lines: vec![
                    vcs::DiffHunkLine::removed(" \n"),
                    vcs::DiffHunkLine::added("\t\n"),
                ],
            }],
            Language::Rust,
        );

        assert!(
            blocks.is_empty(),
            "whitespace churn must be absent: {blocks:?}"
        );
    }

    #[test]
    fn collect_diff_review_files_block_start_removal_scopes_ownership_by_target_source_path() {
        let head_blocks = rust_review_blocks("pub fn retained() {}\n");
        let base_a_blocks = rust_review_blocks("#[inline]\npub fn retained() {}\n");
        let base_b_blocks = rust_review_blocks("pub fn removed() {}\npub fn retained() {}\n");
        assert_eq!(head_blocks.len(), 1);
        assert_eq!(base_a_blocks.len(), 1);
        assert_eq!(base_b_blocks.len(), 2);

        let target_a = target_file_diff_input(
            "src/old-a.rs",
            "#[inline]\npub fn retained() {}\n",
            base_a_blocks.clone(),
            vcs::DiffHunk {
                file_path: RepoPath::new("src/dest.rs").unwrap(),
                old_start: 1,
                new_start: 1,
                lines: vec![
                    vcs::DiffHunkLine::removed("#[inline]\n"),
                    vcs::DiffHunkLine::context("pub fn retained() {}\n"),
                ],
            },
        );
        let target_b = target_file_diff_input(
            "src/old-b.rs",
            "pub fn removed() {}\npub fn retained() {}\n",
            base_b_blocks.clone(),
            vcs::DiffHunk {
                file_path: RepoPath::new("src/dest.rs").unwrap(),
                old_start: 1,
                new_start: 1,
                lines: vec![
                    vcs::DiffHunkLine::removed("pub fn removed() {}\n"),
                    vcs::DiffHunkLine::context("pub fn retained() {}\n"),
                ],
            },
        );

        let blocks = collect_diff_review_blocks_for_target_inputs(
            &[target_a.clone(), target_b.clone()],
            &head_blocks,
            Language::Rust,
        );
        assert_eq!(
            blocks.len(),
            2,
            "expected one result per target: {blocks:?}"
        );
        assert!(blocks.iter().any(|block| {
            block.change_kind == BlockChangeKind::Changed
                && block
                    .sides
                    .base
                    .as_ref()
                    .is_some_and(|base| base.hash == base_a_blocks[0].hash)
                && block
                    .sides
                    .head
                    .as_ref()
                    .is_some_and(|head| head.hash == head_blocks[0].hash)
        }));
        assert!(blocks.iter().any(|block| {
            block.change_kind == BlockChangeKind::Deleted
                && block
                    .sides
                    .base
                    .as_ref()
                    .is_some_and(|base| base.hash == base_b_blocks[0].hash)
                && block.sides.head.is_none()
        }));
        let reversed = collect_diff_review_blocks_for_target_inputs(
            &[target_b, target_a],
            &head_blocks,
            Language::Rust,
        );
        assert_eq!(
            blocks
                .iter()
                .map(|block| block.display_block().hash.clone())
                .collect::<Vec<_>>(),
            reversed
                .iter()
                .map(|block| block.display_block().hash.clone())
                .collect::<Vec<_>>(),
            "target processing order must not change final display ordering"
        );
    }

    #[test]
    fn collect_diff_review_files_block_start_removal_preserves_duplicate_target_boundaries() {
        let head_blocks = rust_review_blocks("pub fn retained() {}\n");
        let base_blocks = rust_review_blocks("#[inline]\npub fn retained() {}\n");
        let input = target_file_diff_input(
            "src/old.rs",
            "#[inline]\npub fn retained() {}\n",
            base_blocks.clone(),
            vcs::DiffHunk {
                file_path: RepoPath::new("src/dest.rs").unwrap(),
                old_start: 1,
                new_start: 1,
                lines: vec![
                    vcs::DiffHunkLine::removed("#[inline]\n"),
                    vcs::DiffHunkLine::context("pub fn retained() {}\n"),
                ],
            },
        );

        let per_target = collect_diff_review_blocks_for_file(
            input
                .base
                .as_ref()
                .map(|base| base.blocks.as_slice())
                .unwrap(),
            &head_blocks,
            input.file_diff.hunks(),
            Language::Rust,
        );
        assert_eq!(per_target.len(), 1);
        assert_eq!(per_target[0].change_kind, BlockChangeKind::Changed);

        let blocks = collect_diff_review_blocks_for_target_inputs(
            &[input.clone(), input],
            &head_blocks,
            Language::Rust,
        );
        assert_eq!(
            blocks.len(),
            1,
            "duplicate inputs must survive mapping then deduplicate visibly: {blocks:?}"
        );
        assert_eq!(blocks[0].change_kind, BlockChangeKind::Changed);
        assert_eq!(
            blocks[0].sides.base.as_ref().map(|base| base.hash.as_str()),
            Some(base_blocks[0].hash.as_str())
        );
        assert_eq!(
            blocks[0].sides.head.as_ref().map(|head| head.hash.as_str()),
            Some(head_blocks[0].hash.as_str())
        );
    }

    #[test]
    fn collect_review_main_diff_includes_deleted_base_only_module_block() {
        let repo_root = temp_git_repo("review_deleted_module_collect");
        let file_path = repo_root.join("src/lib.rs");
        fs::create_dir_all(file_path.parent().unwrap_or_else(|| Path::new(".")))
            .unwrap_or_else(|error| panic!("failed to create fixture directory: {error}"));
        fs::write(
            &file_path,
            concat!(
                "mod common;\n",
                "\n",
                "fn kept() {\n",
                "    body();\n",
                "}\n"
            ),
        )
        .unwrap_or_else(|error| panic!("failed to write initial fixture file: {error}"));

        run_git(&repo_root, &["add", "."]);
        run_git(&repo_root, &["commit", "-m", "Initial"]);
        run_git(&repo_root, &["branch", "-M", "main"]);
        run_git(&repo_root, &["switch", "-c", "feature"]);

        fs::write(&file_path, concat!("fn kept() {\n", "    body();\n", "}\n"))
            .unwrap_or_else(|error| panic!("failed to write updated fixture file: {error}"));
        run_git(&repo_root, &["add", "."]);
        run_git(&repo_root, &["commit", "-m", "Delete module"]);

        let _guard = CurrentDirGuard::push(&repo_root);
        let query = resolve_review_request(
            ReviewRequest::Targets(vec![ReviewTarget::MainDiff]),
            BlockFilters::default(),
            ScanOptions::default(),
        )
        .unwrap_or_else(|error| panic!("expected main diff query: {error}"));
        let collected = collect_review(&query)
            .unwrap_or_else(|error| panic!("expected collected review: {error}"));

        let deleted = collected
            .summary
            .files
            .iter()
            .flat_map(|file| file.blocks.iter())
            .find(|unreviewed| unreviewed.block.content.contains("mod common;"))
            .unwrap_or_else(|| panic!("expected deleted module block in summary"));
        assert_eq!(deleted.change, ReviewedBlockChange::Deleted);
        let deleted_block = &deleted.block;
        assert!(
            !deleted_block.content.trim().is_empty(),
            "expected deleted block to keep original content"
        );

        let node_id = collected
            .tree
            .find_block_node("src/lib.rs", deleted_block)
            .unwrap_or_else(|| panic!("expected deleted module node in tree"));
        let sides = collected
            .diff_block_sides
            .get(&node_id)
            .unwrap_or_else(|| panic!("expected diff sides for deleted module node"));
        assert!(sides.is_base_only());
        assert!(
            sides
                .base
                .as_ref()
                .is_some_and(|block| block.content.contains("mod common;"))
        );
        assert!(sides.head.is_none());
    }

    #[test]
    fn resolved_main_comparison_survives_head_and_main_advancing() -> Result<()> {
        let repo_root = temp_git_repo("pinned_main_comparison");
        let path = repo_root.join("lib.rs");
        fs::write(&path, "pub fn value() -> u8 { 1 }\n")?;
        run_git(&repo_root, &["add", "."]);
        run_git(&repo_root, &["commit", "-m", "base"]);
        run_git(&repo_root, &["branch", "-M", "main"]);
        run_git(&repo_root, &["switch", "-c", "feature"]);
        fs::write(&path, "pub fn value() -> u8 { 2 }\n")?;
        run_git(&repo_root, &["add", "."]);
        run_git(&repo_root, &["commit", "-m", "reviewed snapshot"]);
        let _guard = CurrentDirGuard::push(&repo_root);
        let query = resolve_review_request(
            ReviewRequest::Targets(vec![ReviewTarget::MainDiff]),
            BlockFilters::default(),
            ScanOptions::default(),
        )?;
        fs::write(&path, "pub fn value() -> u8 { 3 }\n")?;
        run_git(&repo_root, &["add", "."]);
        run_git(&repo_root, &["commit", "-m", "later snapshot"]);
        run_git(&repo_root, &["branch", "-f", "main", "HEAD"]);
        let collected = collect_review(&query)?;
        let sides = collected
            .diff_block_sides
            .values()
            .find(|sides| {
                sides
                    .head
                    .as_ref()
                    .is_some_and(|block| block.kind == BlockKind::Function)
            })
            .ok_or_else(|| anyhow!("pinned comparison lost its changed function"))?;
        assert_eq!(
            sides.base.as_ref().unwrap().content,
            "pub fn value() -> u8 { 1 }"
        );
        assert_eq!(
            sides.head.as_ref().unwrap().content,
            "pub fn value() -> u8 { 2 }"
        );
        Ok(())
    }

    fn collect_review_for_targets(targets: Vec<ReviewTarget>) -> Result<CollectedReview> {
        let query = resolve_review_request(
            ReviewRequest::Targets(targets),
            BlockFilters::default(),
            ScanOptions::default(),
        )?;
        collect_review(&query)
    }

    fn unreviewed_head_contents(collected: &CollectedReview) -> Vec<String> {
        let mut contents = collected
            .unreviewed_block_nodes
            .iter()
            .filter_map(|node_id| collected.tree.node(*node_id).block.as_ref())
            .map(|block| block.content.clone())
            .collect::<Vec<_>>();
        contents.sort();
        contents
    }

    #[test]
    fn collect_review_overlapping_historical_targets_shares_head_block() -> Result<()> {
        let repo_root = temp_git_repo("overlapping_historical_targets");
        let path = repo_root.join("lib.rs");
        fs::write(&path, "pub fn value() -> u8 { 1 }\n")?;
        run_git(&repo_root, &["add", "."]);
        run_git(&repo_root, &["commit", "-m", "base"]);
        run_git(&repo_root, &["branch", "-M", "main"]);
        run_git(&repo_root, &["switch", "-c", "feature"]);
        fs::write(
            &path,
            "pub fn value() -> u8 { 2 }\npub fn added() -> u8 { 4 }\n",
        )?;
        run_git(&repo_root, &["commit", "-am", "first edit"]);
        fs::write(
            &path,
            "pub fn value() -> u8 { 3 }\npub fn added() -> u8 { 5 }\n",
        )?;
        run_git(&repo_root, &["commit", "-am", "second edit"]);
        let _guard = CurrentDirGuard::push(&repo_root);

        let collected = collect_review_for_targets(vec![
            ReviewTarget::MainDiff,
            ReviewTarget::Revision(RevisionExpr::new("HEAD")?),
        ])?;

        assert_eq!(
            unreviewed_head_contents(&collected),
            vec![
                "pub fn added() -> u8 { 5 }".to_string(),
                "pub fn value() -> u8 { 3 }".to_string(),
            ]
        );
        let value_sides = collected
            .diff_block_sides
            .values()
            .find(|sides| {
                sides
                    .head
                    .as_ref()
                    .is_some_and(|block| block.content.contains("value"))
            })
            .ok_or_else(|| anyhow!("missing value block sides"))?;
        assert_eq!(
            value_sides
                .base
                .as_ref()
                .map(|block| block.content.as_str()),
            Some("pub fn value() -> u8 { 1 }"),
            "the first target's changed pair must win a changed/changed tie"
        );
        let added_sides = collected
            .diff_block_sides
            .values()
            .find(|sides| {
                sides
                    .head
                    .as_ref()
                    .is_some_and(|block| block.content.contains("added"))
            })
            .ok_or_else(|| anyhow!("missing added block sides"))?;
        assert_eq!(
            added_sides
                .base
                .as_ref()
                .map(|block| block.content.as_str()),
            Some("pub fn added() -> u8 { 4 }"),
            "the changed pair must win over the branch-wide addition"
        );
        Ok(())
    }

    #[test]
    fn collect_review_revision_replacing_file_with_directory_does_not_panic() -> Result<()> {
        let repo_root = temp_git_repo("file_replaced_by_directory");
        fs::write(repo_root.join("notes"), "pub fn old_note() -> u8 { 1 }\n")?;
        run_git(&repo_root, &["add", "."]);
        run_git(&repo_root, &["commit", "-m", "file"]);
        run_git(&repo_root, &["rm", "-q", "notes"]);
        fs::create_dir_all(repo_root.join("notes"))?;
        fs::write(repo_root.join("notes/today.md"), "# Today\n\nNew words.\n")?;
        run_git(&repo_root, &["add", "."]);
        run_git(&repo_root, &["commit", "-m", "directory"]);
        let _guard = CurrentDirGuard::push(&repo_root);

        let collected = std::panic::catch_unwind(|| {
            collect_review_for_targets(vec![ReviewTarget::Revision(RevisionExpr::new("HEAD")?)])
        })
        .map_err(|_panic_payload| anyhow!("collect_review panicked"))??;

        assert!(collected.tree.find_file_by_path("notes").is_some());
        assert!(collected.tree.find_dir_by_path("notes").is_some());
        assert!(
            collected
                .summary
                .files
                .iter()
                .any(|file| file.path.as_str() == "notes/today.md")
        );
        Ok(())
    }

    #[test]
    fn collect_diff_review_files_traverses_and_inspects_once_per_diff_target() {
        let repo_root = temp_git_repo("review_target_first_batch");
        let source_dir = repo_root.join("src");
        fs::create_dir_all(&source_dir).unwrap();
        for index in 0..128 {
            fs::write(
                source_dir.join(format!("file_{index:03}.rs")),
                format!("pub fn file_{index:03}() {{ println!(\"before\"); }}\n"),
            )
            .unwrap();
        }
        run_git(&repo_root, &["add", "."]);
        run_git(&repo_root, &["commit", "-m", "base"]);
        run_git(&repo_root, &["branch", "-M", "main"]);
        run_git(&repo_root, &["switch", "-c", "feature"]);
        for index in 0..128 {
            fs::write(
                source_dir.join(format!("file_{index:03}.rs")),
                format!("pub fn file_{index:03}() {{ println!(\"after\"); }}\n"),
            )
            .unwrap();
        }
        run_git(&repo_root, &["add", "."]);
        run_git(&repo_root, &["commit", "-m", "change all files"]);

        let _guard = CurrentDirGuard::push(&repo_root);
        let query = resolve_review_request(
            ReviewRequest::Targets(vec![ReviewTarget::MainDiff, ReviewTarget::MainDiff]),
            BlockFilters::default(),
            ScanOptions::default(),
        )
        .unwrap();
        vcs::reset_file_diff_test_counters();

        let collected = collect_review(&query).unwrap();
        let paths = collected
            .summary
            .files
            .iter()
            .map(|file| file.path.as_str())
            .collect::<Vec<_>>();
        assert_eq!(paths.len(), 128);
        assert_eq!(paths.first(), Some(&"src/file_000.rs"));
        assert_eq!(paths.last(), Some(&"src/file_127.rs"));
        assert_eq!(vcs::file_diff_test_counters(), (2, 256));
    }

    #[test]
    fn target_diff_batches_preserve_order_duplicates_and_sources() {
        use crate::test_git::run_git_stdout;

        let repo_root = temp_git_repo("review_target_batch_order");
        let source_dir = repo_root.join("src");
        fs::create_dir_all(&source_dir).unwrap();
        fs::write(
            source_dir.join("old_a.rs"),
            "pub fn retained_alpha() {}\npub fn retained_beta() {}\npub fn retained_gamma() {}\npub fn replaced_a() {}\n",
        )
        .unwrap();
        run_git(&repo_root, &["config", "diff.renames", "true"]);
        run_git(&repo_root, &["add", "."]);
        run_git(&repo_root, &["commit", "-m", "base"]);
        run_git(&repo_root, &["branch", "-M", "main"]);
        run_git(&repo_root, &["switch", "-c", "feature"]);

        run_git(&repo_root, &["mv", "src/old_a.rs", "src/dest.rs"]);
        fs::write(
            source_dir.join("dest.rs"),
            "pub fn retained_alpha() {}\npub fn retained_beta() {}\npub fn retained_gamma() {}\npub fn first_marker() {}\n",
        )
        .unwrap();
        run_git(&repo_root, &["add", "."]);
        run_git(&repo_root, &["commit", "-m", "first rename"]);
        let first = run_git_stdout(&repo_root, &["rev-parse", "HEAD"]);

        fs::remove_file(source_dir.join("dest.rs")).unwrap();
        fs::write(
            source_dir.join("old_b.rs"),
            "pub fn retained_alpha() {}\npub fn retained_beta() {}\npub fn retained_gamma() {}\npub fn replaced_b() {}\n",
        )
        .unwrap();
        run_git(&repo_root, &["add", "."]);
        run_git(&repo_root, &["commit", "-m", "prepare second rename"]);
        run_git(&repo_root, &["mv", "src/old_b.rs", "src/dest.rs"]);
        fs::write(
            source_dir.join("dest.rs"),
            "pub fn retained_alpha() {}\npub fn retained_beta() {}\npub fn retained_gamma() {}\npub fn second_marker() {}\n",
        )
        .unwrap();
        run_git(&repo_root, &["add", "."]);
        run_git(&repo_root, &["commit", "-m", "second rename"]);
        let second = run_git_stdout(&repo_root, &["rev-parse", "HEAD"]);

        let repo = gix::open(&repo_root).unwrap();
        let first_target = ReviewDiffTarget::Revision(CommitId::new(first.trim()).unwrap());
        let second_target = ReviewDiffTarget::Revision(CommitId::new(second.trim()).unwrap());
        let targets = vec![first_target.clone(), second_target, first_target];
        let destination = RepoPath::new("src/dest.rs").unwrap();
        let mut batches =
            collect_target_diff_batches(&repo, &targets, std::slice::from_ref(&destination))
                .unwrap();
        let diffs = batches
            .iter_mut()
            .map(|batch| batch.diffs.take(&destination))
            .collect::<Vec<_>>();

        assert_eq!(
            diffs
                .iter()
                .map(|diff| diff.changed_path().source_location.as_str())
                .collect::<Vec<_>>(),
            vec!["src/old_a.rs", "src/old_b.rs", "src/old_a.rs"]
        );
        assert_eq!(
            diffs
                .into_iter()
                .map(|diff| {
                    diff.into_hunks()
                        .into_iter()
                        .flat_map(|hunk| hunk.lines)
                        .find(|line| matches!(line.kind, vcs::DiffLineKind::Added))
                        .map(|line| line.text)
                })
                .collect::<Vec<_>>(),
            vec![
                Some("pub fn first_marker() {}\n".to_string()),
                Some("pub fn second_marker() {}\n".to_string()),
                Some("pub fn first_marker() {}\n".to_string()),
            ]
        );
    }
}
