use crate::analysis::{self, Language, ParsedFile};
use crate::block::{Block, FileState};
use crate::path_utils;
use crate::repo_path::RepoPath;
use crate::scanner::{self, DirectScanPathIgnoreMatcher, ScanDiagnostic};
use crate::store::CommitId;
use crate::targets::CommitRange;
use anyhow::{Context, Result};
use gix::bstr::ByteSlice;
use gix::object::tree::{EntryKind, EntryMode};
use gix::status::UntrackedFiles;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

#[derive(Clone)]
pub struct RepoSnapshot {
    pub repo_ref_revision: Option<CommitId>,
    repo: Option<gix::Repository>,
}

impl RepoSnapshot {
    pub fn repo(&self) -> Option<&gix::Repository> {
        self.repo.as_ref()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiffLineKind {
    Context,
    Added,
    Removed,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiffHunkLine {
    pub kind: DiffLineKind,
    /// Original line content without the leading unified-diff prefix.
    /// Trailing newlines are preserved if present.
    pub text: String,
}

impl DiffHunkLine {
    pub fn context(text: impl Into<String>) -> Self {
        Self {
            kind: DiffLineKind::Context,
            text: text.into(),
        }
    }

    pub fn added(text: impl Into<String>) -> Self {
        Self {
            kind: DiffLineKind::Added,
            text: text.into(),
        }
    }

    pub fn removed(text: impl Into<String>) -> Self {
        Self {
            kind: DiffLineKind::Removed,
            text: text.into(),
        }
    }

    fn from_unified_line(line: &str) -> Option<Self> {
        if let Some(text) = line.strip_prefix(' ') {
            return Some(Self::context(format!("{text}\n")));
        }

        if let Some(text) = line.strip_prefix('+') {
            return Some(Self::added(format!("{text}\n")));
        }

        if let Some(text) = line.strip_prefix('-') {
            return Some(Self::removed(format!("{text}\n")));
        }

        None
    }

    fn display_text(&self) -> &str {
        self.text.trim_end_matches('\n')
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiffHunk {
    pub file_path: RepoPath,
    pub old_start: u32,
    pub new_start: u32,
    pub lines: Vec<DiffHunkLine>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiffLine {
    pub kind: DiffLineKind,
    pub old_line: Option<u32>,
    pub new_line: Option<u32>,
    pub text: String,
    pub is_focus: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FileDiffUnavailableReason {
    Binary,
    External,
}

/// A changed file: where to read its base side (`source_location`) and where
/// it lives now (`location`). The two differ only for a rename. A copy, whose
/// source file still exists, is recorded as a change at the destination alone
/// (`ChangedPath::identity`).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ChangedPath {
    pub source_location: RepoPath,
    pub location: RepoPath,
}

impl ChangedPath {
    pub fn identity(location: RepoPath) -> Self {
        Self {
            source_location: location.clone(),
            location,
        }
    }

    pub(crate) fn from_change(
        change: &gix::diff::tree_with_rewrites::ChangeRef<'_>,
    ) -> Result<Self> {
        let location = RepoPath::new(change.location().to_str_lossy().as_ref())?;

        if matches!(
            change,
            gix::diff::tree_with_rewrites::ChangeRef::Rewrite { copy: true, .. }
        ) {
            return Ok(Self::identity(location));
        }

        Ok(Self {
            source_location: RepoPath::new(change.source_location().to_str_lossy().as_ref())?,
            location,
        })
    }

    fn from_change_with_location(
        change: &gix::diff::tree_with_rewrites::ChangeRef<'_>,
        location: RepoPath,
    ) -> Result<Self> {
        if matches!(
            change,
            gix::diff::tree_with_rewrites::ChangeRef::Rewrite { copy: true, .. }
        ) {
            return Ok(Self::identity(location));
        }

        Ok(Self {
            source_location: RepoPath::new(change.source_location().to_str_lossy().as_ref())?,
            location,
        })
    }
}

#[derive(Debug, Default)]
pub(crate) struct SelectedFileDiffs {
    by_destination: HashMap<RepoPath, FileDiff>,
}

impl SelectedFileDiffs {
    pub(crate) fn take(&mut self, destination: &RepoPath) -> FileDiff {
        self.by_destination
            .remove(destination)
            .unwrap_or_else(|| FileDiff::NoTextChanges {
                changed_path: ChangedPath::identity(destination.clone()),
            })
    }
}

#[cfg(test)]
thread_local! {
    static FILE_DIFF_TREE_TRAVERSALS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static FILE_DIFF_INSPECTED_CHANGES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
pub(crate) fn reset_file_diff_test_counters() {
    FILE_DIFF_TREE_TRAVERSALS.with(|counter| counter.set(0));
    FILE_DIFF_INSPECTED_CHANGES.with(|counter| counter.set(0));
}

#[cfg(test)]
pub(crate) fn file_diff_test_counters() -> (usize, usize) {
    (
        FILE_DIFF_TREE_TRAVERSALS.with(std::cell::Cell::get),
        FILE_DIFF_INSPECTED_CHANGES.with(std::cell::Cell::get),
    )
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum FileDiff {
    Text {
        changed_path: ChangedPath,
        hunks: Vec<DiffHunk>,
    },
    NoTextChanges {
        changed_path: ChangedPath,
    },
    Unavailable {
        changed_path: ChangedPath,
        reason: FileDiffUnavailableReason,
    },
}

impl FileDiff {
    pub(crate) fn changed_path(&self) -> &ChangedPath {
        match self {
            Self::Text { changed_path, .. }
            | Self::NoTextChanges { changed_path }
            | Self::Unavailable { changed_path, .. } => changed_path,
        }
    }

    pub(crate) fn hunks(&self) -> &[DiffHunk] {
        match self {
            Self::Text { hunks, .. } => hunks,
            Self::NoTextChanges { .. } | Self::Unavailable { .. } => &[],
        }
    }

    pub(crate) fn into_hunks(self) -> Vec<DiffHunk> {
        match self {
            Self::Text { hunks, .. } => hunks,
            Self::NoTextChanges { .. } | Self::Unavailable { .. } => Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BlockDiffFocusMode {
    WholeBlock,
    ChangedWithContext { context_lines: usize },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BlockDiffChangeKind {
    NoTextChanges,
    OnlyNonreviewableChurn,
    ReviewableChanges,
}

#[derive(Debug, Clone, Copy)]
pub(crate) enum DiffBlockOwnership<'a> {
    BaseOnly(&'a Block),
    HeadOnly(&'a Block),
    Matched { base: &'a Block, head: &'a Block },
}

#[derive(Debug, Clone)]
pub(crate) struct DiffChangedLineIndex {
    changed_lines: Vec<IndexedChangedDiffLine>,
    base_changed_line_indices: Vec<usize>,
    head_changed_line_indices: Vec<usize>,
    indentation: Indentation,
}

/// Whether leading whitespace can change a file's meaning, which decides if
/// an indentation-only replacement is mechanical churn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Indentation {
    Significant,
    Insignificant,
}

impl Indentation {
    fn of(language: Language) -> Self {
        match language {
            Language::Python | Language::Yaml | Language::Haskell | Language::Markdown => {
                Self::Significant
            }
            Language::Rust
            | Language::Swift
            | Language::Elisp
            | Language::JavaScript
            | Language::TypeScript
            | Language::Java
            | Language::Kotlin
            | Language::CSharp
            | Language::Ruby
            | Language::Php
            | Language::Go
            | Language::C
            | Language::Cpp
            | Language::Zig
            | Language::Lua
            | Language::Dart
            | Language::Scala
            | Language::OCaml
            | Language::Elixir
            | Language::Clojure
            | Language::Sql
            | Language::Json
            | Language::Html
            | Language::Css
            | Language::Shell
            | Language::Toml
            | Language::Nix
            | Language::Just
            | Language::Text
            | Language::Unknown => Self::Insignificant,
        }
    }

    /// The part of a line that must match for a replacement to be churn.
    fn semantic_text(self, text: &str) -> &str {
        match self {
            Self::Significant => text.trim_end(),
            Self::Insignificant => text.trim(),
        }
    }
}

#[derive(Debug, Clone)]
struct IndexedChangedDiffLine {
    diff_order: usize,
    /// Identifies a maximal run of changed lines inside one hunk with no
    /// context line between them. Only lines in one run are adjacent edits.
    change_run: usize,
    line: DiffLine,
}

impl DiffChangedLineIndex {
    pub(crate) fn from_hunks(hunks: &[DiffHunk], language: Language) -> Self {
        let mut changed_lines = Vec::new();
        let mut next_change_run = 0;

        for hunk in hunks {
            next_change_run =
                push_indexed_changed_lines_for_hunk(&mut changed_lines, hunk, next_change_run);
        }

        let mut base_changed_line_indices = changed_lines
            .iter()
            .enumerate()
            .filter_map(|(index, line)| line.line.old_line.is_some().then_some(index))
            .collect::<Vec<_>>();
        base_changed_line_indices.sort_by_key(|index| changed_lines[*index].line.old_line);

        let mut head_changed_line_indices = changed_lines
            .iter()
            .enumerate()
            .filter_map(|(index, line)| line.line.new_line.is_some().then_some(index))
            .collect::<Vec<_>>();
        head_changed_line_indices.sort_by_key(|index| changed_lines[*index].line.new_line);

        Self {
            changed_lines,
            base_changed_line_indices,
            head_changed_line_indices,
            indentation: Indentation::of(language),
        }
    }

    pub(crate) fn change_kind_for_block(
        &self,
        ownership: DiffBlockOwnership<'_>,
    ) -> BlockDiffChangeKind {
        let mut changed_lines = match ownership {
            DiffBlockOwnership::BaseOnly(base) => self.changed_lines_in_base_range(base),
            DiffBlockOwnership::HeadOnly(head) => self.changed_lines_in_head_range(head),
            DiffBlockOwnership::Matched { base, head } => {
                let mut changed_lines = self.changed_lines_in_base_range(base);
                changed_lines.extend(self.changed_lines_in_head_range(head));
                changed_lines
            }
        };
        changed_lines.sort_unstable_by_key(|line| line.diff_order);

        if changed_lines.is_empty() {
            return BlockDiffChangeKind::NoTextChanges;
        }

        if all_changed_lines_are_nonreviewable(&changed_lines, self.indentation) {
            BlockDiffChangeKind::OnlyNonreviewableChurn
        } else {
            BlockDiffChangeKind::ReviewableChanges
        }
    }

    fn changed_lines_in_base_range(&self, block: &Block) -> Vec<&IndexedChangedDiffLine> {
        self.changed_lines_in_range(
            &self.base_changed_line_indices,
            block_diff_line_range(block),
            |line| line.old_line,
        )
    }

    fn changed_lines_in_head_range(&self, block: &Block) -> Vec<&IndexedChangedDiffLine> {
        self.changed_lines_in_range(
            &self.head_changed_line_indices,
            block_diff_line_range(block),
            |line| line.new_line,
        )
    }

    fn changed_lines_in_range(
        &self,
        line_indices: &[usize],
        range: std::ops::Range<u32>,
        line_number: impl Fn(&DiffLine) -> Option<u32>,
    ) -> Vec<&IndexedChangedDiffLine> {
        let first = line_indices.partition_point(|index| {
            line_number(&self.changed_lines[*index].line).is_some_and(|line| line < range.start)
        });
        let end = line_indices[first..].partition_point(|index| {
            line_number(&self.changed_lines[*index].line).is_some_and(|line| line < range.end)
        }) + first;

        line_indices[first..end]
            .iter()
            .map(|index| &self.changed_lines[*index])
            .collect()
    }
}

fn block_diff_line_range(block: &Block) -> std::ops::Range<u32> {
    let start = usize_to_u32_saturating(block.start_line).saturating_add(1);
    let end = usize_to_u32_saturating(block.end_line).saturating_add(1);
    start..end
}

pub struct GitConfig {
    pub email: String,
    pub signing_key: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommitInfo {
    pub id: CommitId,
    pub summary: String,
}

pub fn repo_from_workdir() -> Result<gix::Repository> {
    Ok(gix::discover(".")?)
}

pub fn git_root_from_workdir() -> Result<Option<PathBuf>> {
    let repo = repo_from_workdir()?;
    Ok(repo.workdir().map(Path::to_path_buf))
}

pub fn snapshot_from_workdir() -> RepoSnapshot {
    let repo = repo_from_workdir().ok();
    let repo_ref_revision = repo
        .as_ref()
        .and_then(|repo| repo.head_id().ok())
        .and_then(|id| CommitId::new(id.detach().to_string()).ok());

    RepoSnapshot {
        repo_ref_revision,
        repo,
    }
}

pub fn resolve_commit_id_in_repo(repo: &gix::Repository, revision: &str) -> Result<CommitId> {
    let object = repo
        .rev_parse_single(revision)
        .with_context(|| format!("revision `{revision}` could not be resolved"))?;
    let commit = object
        .object()?
        .peel_to_commit()
        .with_context(|| format!("revision `{revision}` must resolve to a commit"))?;

    CommitId::new(commit.id().detach().to_string())
}

pub fn resolve_commit_id_from_workdir(revision: &str) -> Result<CommitId> {
    let repo = repo_from_workdir()?;
    resolve_commit_id_in_repo(&repo, revision)
}

/// Git's `gpg.format`: which signing backend `user.signingkey` names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GitSigningFormat {
    OpenPgp,
    /// `ssh`, `x509`, or a value Git itself rejects; never an OpenPGP key.
    NotOpenPgp,
}

impl GitSigningFormat {
    fn from_config_value(value: Option<&gix::bstr::BStr>) -> Self {
        match value {
            None => Self::OpenPgp,
            Some(format) if format == "openpgp" => Self::OpenPgp,
            Some(_) => Self::NotOpenPgp,
        }
    }
}

pub fn git_config_from_repo(repo: &gix::Repository) -> GitConfig {
    let config = repo.config_snapshot();
    let email = config.string("user.email").map_or_else(
        || "unknown@localhost".to_string(),
        |value| value.to_string(),
    );
    // Trueflow signs with `gpg`, so only OpenPGP signing keys apply; SSH and
    // X.509 signing configs record unsigned reviews.
    let signing_key =
        match GitSigningFormat::from_config_value(config.string("gpg.format").as_deref()) {
            GitSigningFormat::OpenPgp => config
                .string("user.signingkey")
                .map(|value| value.to_string()),
            GitSigningFormat::NotOpenPgp => None,
        };

    GitConfig { email, signing_key }
}

pub fn git_config_from_workdir() -> Result<GitConfig> {
    let repo = repo_from_workdir()?;
    Ok(git_config_from_repo(&repo))
}

pub fn dirty_files_from_workdir() -> Result<HashSet<RepoPath>> {
    let repo = repo_from_workdir()?;
    dirty_files(&repo)
}

pub fn dirty_files(repo: &gix::Repository) -> Result<HashSet<RepoPath>> {
    let changed = dirty_changed_paths(repo)?;
    let mut dirty = HashSet::with_capacity(changed.len());

    for path in changed {
        dirty.insert(path.location);
        dirty.insert(path.source_location);
    }

    Ok(dirty)
}

pub fn dirty_changed_paths(repo: &gix::Repository) -> Result<HashSet<ChangedPath>> {
    let mut changed = HashSet::new();
    let iter = repo
        .status(gix::progress::Discard)?
        .untracked_files(UntrackedFiles::Files)
        .into_iter(Vec::new())?;

    for entry in iter {
        match entry? {
            gix::status::Item::IndexWorktree(item) => {
                if item.summary().is_some() {
                    changed.insert(ChangedPath::identity(repo_path(item.rela_path())?));
                }
            }
            gix::status::Item::TreeIndex(change) => {
                changed.insert(changed_path_from_index_change(change)?);
            }
        }
    }

    Ok(changed)
}

fn changed_path_from_index_change(
    change: gix::diff::index::ChangeRef<'_, '_>,
) -> Result<ChangedPath> {
    let destination = repo_path(change.location())?;

    match change {
        gix::diff::index::ChangeRef::Rewrite {
            source_location,
            copy: false,
            ..
        } => Ok(ChangedPath {
            source_location: repo_path(source_location.as_ref())?,
            location: destination,
        }),
        gix::diff::index::ChangeRef::Addition { .. }
        | gix::diff::index::ChangeRef::Deletion { .. }
        | gix::diff::index::ChangeRef::Modification { .. }
        | gix::diff::index::ChangeRef::Rewrite { copy: true, .. } => {
            Ok(ChangedPath::identity(destination))
        }
    }
}

fn repo_path(path: &gix::bstr::BStr) -> Result<RepoPath> {
    RepoPath::new(path.to_str_lossy().as_ref())
}

pub struct BatchBlockStateResolver<'a> {
    repo: Option<&'a gix::Repository>,
    workdir_prefix: Option<String>,
    head_tree_loaded: bool,
    head_tree: Option<gix::Tree<'a>>,
    head_block_hashes: HashMap<RepoPath, Option<HashSet<String>>>,
    dirty_loaded: bool,
    dirty_files: Option<HashSet<RepoPath>>,
}

impl<'a> BatchBlockStateResolver<'a> {
    pub fn new(repo_snapshot: &'a RepoSnapshot) -> Self {
        let repo = repo_snapshot.repo.as_ref();
        let workdir_prefix = repo
            .and_then(|repo| repo.workdir())
            .and_then(path_utils::current_workdir_prefix_for_repo_root);

        Self {
            repo,
            workdir_prefix,
            head_tree_loaded: false,
            head_tree: None,
            head_block_hashes: HashMap::new(),
            dirty_loaded: false,
            dirty_files: None,
        }
    }

    pub fn workdir_prefix(&self) -> Option<&str> {
        self.workdir_prefix.as_deref()
    }

    pub fn block_state_for_path(
        &mut self,
        path_hint: Option<&str>,
        fingerprint: &str,
    ) -> BlockStateResult {
        let Some(repo) = self.repo else {
            return BlockStateResult::Unknown;
        };

        let Some(path) = path_hint else {
            return BlockStateResult::Unknown;
        };

        let candidate_paths =
            path_utils::repo_path_candidates(path, self.workdir_prefix.as_deref(), repo.workdir());
        tracing::debug!(
            path_hint = %path,
            ?candidate_paths,
            "resolving block state path candidates"
        );

        for candidate in &candidate_paths {
            let Ok(candidate_path) = RepoPath::new(candidate) else {
                continue;
            };

            if self
                .head_hashes_for_path(repo, &candidate_path)
                .is_some_and(|hashes| hashes.contains(fingerprint))
            {
                tracing::debug!(
                    path_hint = %path,
                    resolved_path = %candidate,
                    "block state resolved as committed"
                );
                return BlockStateResult::Committed;
            }
        }

        if !self.dirty_loaded {
            self.dirty_loaded = true;
            self.dirty_files = dirty_files(repo).ok();
        }

        if let Some(dirty) = &self.dirty_files
            && candidate_paths
                .iter()
                .filter_map(|candidate| RepoPath::new(candidate).ok())
                .any(|candidate| dirty.contains(&candidate))
        {
            tracing::debug!(
                path_hint = %path,
                ?candidate_paths,
                "block state resolved as uncommitted"
            );
            return BlockStateResult::Uncommitted;
        }

        tracing::debug!(
            path_hint = %path,
            ?candidate_paths,
            "block state resolution fell back to unknown"
        );

        BlockStateResult::Unknown
    }

    fn head_hashes_for_path(
        &mut self,
        repo: &'a gix::Repository,
        path: &RepoPath,
    ) -> Option<&HashSet<String>> {
        if !self.head_block_hashes.contains_key(path) {
            if !self.head_tree_loaded {
                self.head_tree_loaded = true;
                self.head_tree = repo.head_tree().ok();
            }

            let hashes = self.head_tree.as_ref().and_then(|head_tree| {
                let entry = head_tree
                    .lookup_entry_by_path(Path::new(path.as_str()))
                    .ok()??;

                if entry.mode().kind() == EntryKind::Tree {
                    return Some(HashSet::new());
                }

                let blob = entry.object().ok()?.try_into_blob().ok()?;
                let parsed = analysis::parse_file(path, &blob.data).ok()?;

                Some(
                    parsed
                        .file_state
                        .blocks
                        .into_iter()
                        .map(|block| block.hash.as_str().to_owned())
                        .collect(),
                )
            });
            self.head_block_hashes.insert(path.clone(), hashes);
        }

        self.head_block_hashes.get(path).and_then(Option::as_ref)
    }
}

pub fn block_state_for_path(
    repo_snapshot: &RepoSnapshot,
    path_hint: Option<&str>,
    fingerprint: &str,
) -> BlockStateResult {
    BatchBlockStateResolver::new(repo_snapshot).block_state_for_path(path_hint, fingerprint)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BlockStateResult {
    Committed,
    Uncommitted,
    Unknown,
}

pub fn head_blocks_for_path(repo: &gix::Repository, path: &RepoPath) -> Result<Vec<Block>> {
    let head_tree = repo.head_tree()?;
    let tree_path = Path::new(path.as_str());
    let entry = head_tree
        .lookup_entry_by_path(tree_path)?
        .context("path not found in head tree")?;

    if entry.mode().kind() == EntryKind::Tree {
        return Ok(Vec::new());
    }

    let blob = entry.object()?.try_into_blob()?;
    Ok(analysis::parse_file(path, &blob.data)?.file_state.blocks)
}

#[derive(Debug, Default)]
pub struct RevisionFiles {
    pub files: Vec<FileState>,
    pub diagnostics: Vec<ScanDiagnostic>,
}

impl RevisionFiles {
    fn push(&mut self, blob: RevisionBlob) {
        match blob {
            RevisionBlob::Parsed(parsed) => {
                self.diagnostics
                    .extend(parsed.diagnostics.into_iter().map(|diagnostic| {
                        ScanDiagnostic::new(Some(parsed.file_state.path.clone()), diagnostic.reason)
                    }));
                self.files.push(parsed.file_state);
            }
            RevisionBlob::Skipped(diagnostic) => self.diagnostics.push(diagnostic),
        }
    }
}

/// One file read from a revision tree: parsed into review blocks, or left
/// out with the reason, exactly like the worktree scanner skips such files.
#[derive(Debug)]
pub(crate) enum RevisionBlob {
    Parsed(ParsedFile),
    Skipped(ScanDiagnostic),
}

/// Loads `paths` from `revision`, leaving out every path the scan ignore
/// rules exclude, exactly like the worktree scanner does.
pub fn file_states_for_paths_in_revision(
    repo: &gix::Repository,
    revision: &str,
    paths: &HashSet<RepoPath>,
    workdir_prefix: Option<&str>,
    ignore: &DirectScanPathIgnoreMatcher<'_>,
) -> Result<RevisionFiles> {
    let tree = tree_for_revision(repo, revision)?;
    file_states_for_paths_in_tree(&tree, paths, workdir_prefix, ignore)
}

/// Loads every file of `revision` the scan ignore rules admit.
pub fn file_states_in_revision(
    repo: &gix::Repository,
    revision: &str,
    workdir_prefix: Option<&str>,
    ignore: &DirectScanPathIgnoreMatcher<'_>,
) -> Result<RevisionFiles> {
    let tree = tree_for_revision(repo, revision)?;
    let mut files = RevisionFiles::default();
    collect_file_states_in_tree(&tree, "", workdir_prefix, ignore, &mut files)?;
    files
        .files
        .sort_by(|left, right| left.path.cmp(&right.path));

    Ok(files)
}

pub(crate) fn file_state_for_path_in_revision(
    repo: &gix::Repository,
    revision: &str,
    repo_relative_path: &RepoPath,
    output_path: &RepoPath,
) -> Result<Option<RevisionBlob>> {
    let tree = tree_for_revision(repo, revision)?;
    file_state_for_path_in_tree(&tree, repo_relative_path.as_str(), output_path)
}

pub(crate) fn file_text_for_path_in_revision(
    repo: &gix::Repository,
    revision: &str,
    path: &RepoPath,
    workdir_prefix: Option<&str>,
) -> Result<Option<String>> {
    let tree = tree_for_revision(repo, revision)?;

    for candidate in path_utils::tree_path_candidates_for_repo_path(path.as_str(), workdir_prefix) {
        if let Some(text) = file_text_for_path_in_tree(&tree, &candidate)? {
            return Ok(Some(text));
        }
    }

    Ok(None)
}

pub(crate) fn file_state_for_path_in_revision_base(
    repo: &gix::Repository,
    revision: &str,
    repo_relative_path: &RepoPath,
    output_path: &RepoPath,
) -> Result<Option<RevisionBlob>> {
    let object = repo.rev_parse_single(revision)?;
    let commit = object
        .object()?
        .peel_to_commit()
        .context("revision must resolve to a commit")?;
    let base_tree = first_parent_tree(repo, &commit)?;
    file_state_for_path_in_tree(&base_tree, repo_relative_path.as_str(), output_path)
}

fn tree_for_revision<'repo>(
    repo: &'repo gix::Repository,
    revision: &str,
) -> Result<gix::Tree<'repo>> {
    let object = repo.rev_parse_single(revision)?;
    let commit = object
        .object()?
        .peel_to_commit()
        .context("revision must resolve to a commit")?;

    commit.tree().map_err(Into::into)
}

fn file_states_for_paths_in_tree(
    tree: &gix::Tree<'_>,
    paths: &HashSet<RepoPath>,
    workdir_prefix: Option<&str>,
    ignore: &DirectScanPathIgnoreMatcher<'_>,
) -> Result<RevisionFiles> {
    let mut ordered_paths = paths
        .iter()
        .filter(|path| !ignore.matches(path))
        .collect::<Vec<_>>();
    ordered_paths.sort();

    let mut files = RevisionFiles::default();

    for requested_path in ordered_paths {
        let candidates =
            path_utils::tree_path_candidates_for_repo_path(requested_path.as_str(), workdir_prefix);

        for candidate in candidates {
            if let Some(blob) = file_state_for_path_in_tree(tree, &candidate, requested_path)? {
                files.push(blob);
                break;
            }
        }
    }

    Ok(files)
}

fn file_state_for_path_in_tree(
    tree: &gix::Tree<'_>,
    tree_path_str: &str,
    output_path: &RepoPath,
) -> Result<Option<RevisionBlob>> {
    let tree_path = Path::new(tree_path_str);

    let Some(entry) = tree.lookup_entry_by_path(tree_path)? else {
        return Ok(None);
    };

    if entry.mode().kind() == EntryKind::Tree {
        return Ok(None);
    }

    let blob = entry.object()?.try_into_blob()?;
    revision_blob(&blob, tree_path, output_path.clone()).map(Some)
}

fn file_text_for_path_in_tree(tree: &gix::Tree<'_>, tree_path_str: &str) -> Result<Option<String>> {
    let tree_path = Path::new(tree_path_str);

    let Some(entry) = tree.lookup_entry_by_path(tree_path)? else {
        return Ok(None);
    };

    if entry.mode().kind() == EntryKind::Tree {
        return Ok(None);
    }

    let blob = entry.object()?.try_into_blob()?;

    let Ok(content) = std::str::from_utf8(&blob.data) else {
        return Ok(None);
    };

    Ok(Some(content.to_string()))
}

fn collect_file_states_in_tree(
    tree: &gix::Tree<'_>,
    prefix: &str,
    workdir_prefix: Option<&str>,
    ignore: &DirectScanPathIgnoreMatcher<'_>,
    files: &mut RevisionFiles,
) -> Result<()> {
    let mut pending = vec![(tree.clone(), prefix.to_string())];

    while let Some((tree, prefix)) = pending.pop() {
        for entry in tree.iter() {
            let entry = entry?;
            let file_name = entry.filename().to_str_lossy();
            let full_path = if prefix.is_empty() {
                file_name.to_string()
            } else {
                format!("{prefix}/{file_name}")
            };

            match entry.kind() {
                EntryKind::Tree => {
                    if ignore.matches(&display_path_for_tree_entry(&full_path, workdir_prefix)?) {
                        continue;
                    }

                    let child_tree = entry.object()?.try_into_tree()?;
                    pending.push((child_tree, full_path));
                }
                EntryKind::Blob | EntryKind::BlobExecutable | EntryKind::Link => {
                    if let Some(prefix) = workdir_prefix
                        && !path_utils::path_matches_workdir_prefix(&full_path, prefix)
                    {
                        continue;
                    }

                    let output_path = display_path_for_tree_entry(&full_path, workdir_prefix)?;

                    if ignore.matches(&output_path) {
                        continue;
                    }

                    let blob = entry.object()?.try_into_blob()?;
                    files.push(revision_blob(&blob, Path::new(&full_path), output_path)?);
                }
                _ => {}
            }
        }
    }

    Ok(())
}

fn display_path_for_tree_entry(path: &str, _workdir_prefix: Option<&str>) -> Result<RepoPath> {
    let normalized_path = path_utils::normalize_path_str(path);
    RepoPath::new(normalized_path)
}

fn revision_blob(
    blob: &gix::Blob<'_>,
    tree_path: &Path,
    output_path: RepoPath,
) -> Result<RevisionBlob> {
    let source_path = RepoPath::new(tree_path.to_string_lossy().as_ref())?;

    Ok(match analysis::parse_file(&source_path, &blob.data) {
        Ok(mut parsed) => {
            parsed.file_state.path = output_path;
            RevisionBlob::Parsed(parsed)
        }
        Err(err) => RevisionBlob::Skipped(ScanDiagnostic::new(
            Some(output_path),
            scanner::skipped_file_reason(&err),
        )),
    })
}

pub fn diff_hunks_for_file(repo: &gix::Repository, path: &RepoPath) -> Result<Vec<DiffHunk>> {
    Ok(diff_for_file(repo, path)?.into_hunks())
}

pub(crate) fn diff_for_file(repo: &gix::Repository, path: &RepoPath) -> Result<FileDiff> {
    let mut diffs = file_diffs_for_main_to_head(repo, std::slice::from_ref(path))?;
    Ok(diffs.take(path))
}

/// Diff of `path` from `HEAD` to the working tree: what `--target dirty`
/// reviews. A path missing from `HEAD` diffs as added, a path missing from
/// the working tree as deleted.
pub(crate) fn diff_for_file_in_worktree(
    repo: &gix::Repository,
    path: &RepoPath,
) -> Result<FileDiff> {
    use gix::diff::blob::ResourceKind;
    use gix::diff::blob::pipeline::{Mode, WorktreeRoots};

    let workdir = repo
        .workdir()
        .context("working-tree diffs need a repository with a working tree")?;
    let head_tree = repo.find_tree(repo.head_tree_id_or_empty()?)?;
    let (head_id, head_kind) = match head_tree.lookup_entry_by_path(path.as_str())? {
        Some(entry) => (entry.object_id(), entry.mode().kind()),
        None => (gix::ObjectId::null(repo.object_hash()), EntryKind::Blob),
    };
    let worktree_kind = match std::fs::symlink_metadata(workdir.join(path.as_str())) {
        Ok(metadata) if metadata.file_type().is_symlink() => EntryKind::Link,
        _ => EntryKind::Blob,
    };

    let mut diff_cache = repo.diff_resource_cache(
        Mode::ToGit,
        WorktreeRoots {
            old_root: None,
            new_root: Some(workdir.to_path_buf()),
        },
    )?;
    let rela_path = path.as_str().into();
    diff_cache.set_resource(
        head_id,
        head_kind,
        rela_path,
        ResourceKind::OldOrSource,
        &repo.objects,
    )?;
    // The worktree side is read from disk, so its id is never consulted.
    diff_cache.set_resource(
        gix::ObjectId::null(repo.object_hash()),
        worktree_kind,
        rela_path,
        ResourceKind::NewOrDestination,
        &repo.objects,
    )?;

    file_diff_from_change(&mut diff_cache, ChangedPath::identity(path.clone()))
}

pub(crate) fn file_diffs_for_main_to_head(
    repo: &gix::Repository,
    selected_destinations: &[RepoPath],
) -> Result<SelectedFileDiffs> {
    let (base_tree, head_tree) = main_and_head_trees(repo)?;
    diffs_for_paths_between_trees(repo, &base_tree, &head_tree, selected_destinations)
}

pub fn diff_hunks_for_file_in_revision(
    repo: &gix::Repository,
    revision: &str,
    path: &RepoPath,
) -> Result<Vec<DiffHunk>> {
    Ok(diff_for_file_in_revision(repo, revision, path)?.into_hunks())
}

pub(crate) fn diff_for_file_in_revision(
    repo: &gix::Repository,
    revision: &str,
    path: &RepoPath,
) -> Result<FileDiff> {
    let mut diffs = file_diffs_for_revision(repo, revision, std::slice::from_ref(path))?;
    Ok(diffs.take(path))
}

pub(crate) fn file_diffs_for_revision(
    repo: &gix::Repository,
    revision: &str,
    selected_destinations: &[RepoPath],
) -> Result<SelectedFileDiffs> {
    let object = repo.rev_parse_single(revision)?;
    let commit = object
        .object()?
        .peel_to_commit()
        .context("revision must resolve to a commit")?;
    let head_tree = commit.tree()?;
    let base_tree = first_parent_tree(repo, &commit)?;
    diffs_for_paths_between_trees(repo, &base_tree, &head_tree, selected_destinations)
}

pub fn diff_hunks_for_file_in_range(
    repo: &gix::Repository,
    start: &str,
    end: &str,
    path: &RepoPath,
) -> Result<Vec<DiffHunk>> {
    Ok(diff_for_file_in_range(repo, start, end, path)?.into_hunks())
}

pub(crate) fn diff_for_file_in_range(
    repo: &gix::Repository,
    start: &str,
    end: &str,
    path: &RepoPath,
) -> Result<FileDiff> {
    let mut diffs = file_diffs_for_range(repo, start, end, std::slice::from_ref(path))?;
    Ok(diffs.take(path))
}

pub(crate) fn file_diffs_for_range(
    repo: &gix::Repository,
    start: &str,
    end: &str,
    selected_destinations: &[RepoPath],
) -> Result<SelectedFileDiffs> {
    let start_obj = repo.rev_parse_single(start)?;
    let end_obj = repo.rev_parse_single(end)?;
    let start_commit = start_obj
        .object()?
        .peel_to_commit()
        .context("start revision must resolve to a commit")?;
    let end_commit = end_obj
        .object()?
        .peel_to_commit()
        .context("end revision must resolve to a commit")?;
    let start_tree = start_commit.tree()?;
    let end_tree = end_commit.tree()?;
    diffs_for_paths_between_trees(repo, &start_tree, &end_tree, selected_destinations)
}

pub(crate) fn visit_selected_diffs_between_trees<T, S, F>(
    repo: &gix::Repository,
    base_tree: &gix::Tree<'_>,
    head_tree: &gix::Tree<'_>,
    mut select: S,
    mut visit: F,
) -> Result<()>
where
    S: FnMut(&ChangedPath) -> Result<Option<T>>,
    F: FnMut(ChangedPath, T, FileDiff) -> Result<()>,
{
    let mut diff_cache = repo.diff_resource_cache_for_tree_diff()?;
    let changes = repo.diff_tree_to_tree(Some(base_tree), Some(head_tree), None)?;

    for change in changes {
        let change_ref = change.to_ref();

        if !is_blob_change(&change_ref) {
            continue;
        }

        let Ok(changed_path) = ChangedPath::from_change(&change_ref) else {
            continue;
        };

        let Some(selected) = select(&changed_path)? else {
            continue;
        };

        diff_cache.set_resource_by_change(change_ref, &repo.objects)?;
        let file_diff = file_diff_from_change(&mut diff_cache, changed_path.clone())?;
        diff_cache.clear_resource_cache_keep_allocation();
        visit(changed_path, selected, file_diff)?;
    }

    Ok(())
}

fn diffs_for_paths_between_trees(
    repo: &gix::Repository,
    base_tree: &gix::Tree<'_>,
    head_tree: &gix::Tree<'_>,
    selected_destinations: &[RepoPath],
) -> Result<SelectedFileDiffs> {
    if selected_destinations.is_empty() {
        return Ok(SelectedFileDiffs::default());
    }

    let mut diff_cache = repo.diff_resource_cache_for_tree_diff()?;

    diffs_for_paths_between_trees_with_cache(
        repo,
        base_tree,
        head_tree,
        selected_destinations,
        &mut diff_cache,
    )
}

fn diffs_for_paths_between_trees_with_cache(
    repo: &gix::Repository,
    base_tree: &gix::Tree<'_>,
    head_tree: &gix::Tree<'_>,
    selected_destinations: &[RepoPath],
    diff_cache: &mut gix::diff::blob::Platform,
) -> Result<SelectedFileDiffs> {
    if selected_destinations.is_empty() {
        return Ok(SelectedFileDiffs::default());
    }

    let selected_by_location = selected_destinations
        .iter()
        .map(|path| (path.as_str(), path))
        .collect::<HashMap<_, _>>();
    let mut selected_diffs = SelectedFileDiffs {
        by_destination: HashMap::with_capacity(selected_by_location.len()),
    };

    #[cfg(test)]
    FILE_DIFF_TREE_TRAVERSALS.with(|counter| counter.set(counter.get() + 1));
    let changes = repo.diff_tree_to_tree(Some(base_tree), Some(head_tree), None)?;

    for change in changes {
        let change_ref = change.to_ref();

        if !is_blob_change(&change_ref) {
            continue;
        }

        #[cfg(test)]
        FILE_DIFF_INSPECTED_CHANGES.with(|counter| counter.set(counter.get() + 1));

        let Some(destination) =
            selected_destination_for_location(change_ref.location(), &selected_by_location)
        else {
            continue;
        };

        if selected_diffs.by_destination.contains_key(destination) {
            continue;
        }

        let changed_path =
            ChangedPath::from_change_with_location(&change_ref, destination.clone())?;
        diff_cache.set_resource_by_change(change_ref, &repo.objects)?;
        let file_diff = file_diff_from_change(diff_cache, changed_path)?;
        diff_cache.clear_resource_cache_keep_allocation();
        selected_diffs
            .by_destination
            .insert(destination.clone(), file_diff);
    }

    Ok(selected_diffs)
}

fn selected_destination_for_location<'a>(
    location: &gix::bstr::BStr,
    selected_by_location: &HashMap<&str, &'a RepoPath>,
) -> Option<&'a RepoPath> {
    match std::str::from_utf8(location.as_ref()) {
        Ok(location) => selected_by_location.get(location).copied(),
        Err(_) => {
            let location = location.to_str_lossy();
            selected_by_location.get(location.as_ref()).copied()
        }
    }
}

/// Appends the hunk's added and removed lines and returns the next unused
/// change-run id.
fn push_indexed_changed_lines_for_hunk(
    changed_lines: &mut Vec<IndexedChangedDiffLine>,
    hunk: &DiffHunk,
    first_change_run: usize,
) -> usize {
    let mut old_line = hunk.old_start;
    let mut new_line = hunk.new_start;
    let mut change_run = first_change_run;

    for line in &hunk.lines {
        match line.kind {
            DiffLineKind::Context => {
                old_line = old_line.saturating_add(1);
                new_line = new_line.saturating_add(1);
                change_run += 1;
            }
            DiffLineKind::Added => {
                let diff_order = changed_lines.len();
                changed_lines.push(IndexedChangedDiffLine {
                    diff_order,
                    change_run,
                    line: DiffLine {
                        kind: DiffLineKind::Added,
                        old_line: None,
                        new_line: Some(new_line),
                        text: line.display_text().to_string(),
                        is_focus: true,
                    },
                });
                new_line = new_line.saturating_add(1);
            }
            DiffLineKind::Removed => {
                let diff_order = changed_lines.len();
                changed_lines.push(IndexedChangedDiffLine {
                    diff_order,
                    change_run,
                    line: DiffLine {
                        kind: DiffLineKind::Removed,
                        old_line: Some(old_line),
                        new_line: None,
                        text: line.display_text().to_string(),
                        is_focus: true,
                    },
                });
                old_line = old_line.saturating_add(1);
            }
        }
    }

    change_run + 1
}

fn all_changed_lines_are_nonreviewable(
    changed_lines: &[&IndexedChangedDiffLine],
    indentation: Indentation,
) -> bool {
    let mut index = 0;

    while index < changed_lines.len() {
        let line = &changed_lines[index].line;

        if is_trivial_closing_brace_addition(line) || is_trivial_whitespace_only_change(line) {
            index += 1;
            continue;
        }

        if let Some(consumed) =
            trivial_formatting_only_replacement_run(&changed_lines[index..], indentation)
        {
            index += consumed;
            continue;
        }

        return false;
    }

    true
}

fn trivial_formatting_only_replacement_run(
    changed_lines: &[&IndexedChangedDiffLine],
    indentation: Indentation,
) -> Option<usize> {
    trivial_formatting_only_replacement_run_for_order(
        changed_lines,
        DiffLineKind::Removed,
        DiffLineKind::Added,
        indentation,
    )
    .or_else(|| {
        trivial_formatting_only_replacement_run_for_order(
            changed_lines,
            DiffLineKind::Added,
            DiffLineKind::Removed,
            indentation,
        )
    })
}

/// Pairs a run of `first_kind` lines with an equally long run of
/// `second_kind` lines that directly follows it in the same change run, so
/// a statement moved past unchanged context is never mistaken for churn.
fn trivial_formatting_only_replacement_run_for_order(
    changed_lines: &[&IndexedChangedDiffLine],
    first_kind: DiffLineKind,
    second_kind: DiffLineKind,
    indentation: Indentation,
) -> Option<usize> {
    let change_run = changed_lines.first()?.change_run;
    let in_run_with_kind = |index: usize, kind: DiffLineKind| {
        changed_lines
            .get(index)
            .is_some_and(|line| line.line.kind == kind && line.change_run == change_run)
    };

    let mut first_len = 0;

    while in_run_with_kind(first_len, first_kind) {
        first_len += 1;
    }

    let mut second_len = 0;

    while in_run_with_kind(first_len + second_len, second_kind) {
        second_len += 1;
    }

    if first_len == 0 || first_len != second_len {
        return None;
    }

    let mut saw_nonempty_line = false;

    for index in 0..first_len {
        let first_trimmed = indentation.semantic_text(&changed_lines[index].line.text);
        let second_trimmed = indentation.semantic_text(&changed_lines[first_len + index].line.text);

        if first_trimmed != second_trimmed {
            return None;
        }

        saw_nonempty_line |= !first_trimmed.is_empty();
    }

    saw_nonempty_line.then_some(first_len + second_len)
}

fn is_trivial_closing_brace_addition(line: &DiffLine) -> bool {
    if line.kind != DiffLineKind::Added {
        return false;
    }

    let trimmed = line.text.trim();

    if trimmed.is_empty() {
        return false;
    }

    let mut chars = trimmed.chars().peekable();
    let mut closing_brace_count = 0usize;

    while matches!(chars.peek(), Some('}')) {
        chars.next();
        closing_brace_count += 1;
    }

    if closing_brace_count == 0 {
        return false;
    }

    match chars.next() {
        None => true,
        Some(ch) if (ch == ';' || ch == ',') && chars.next().is_none() => true,
        _ => false,
    }
}

fn is_trivial_whitespace_only_change(line: &DiffLine) -> bool {
    matches!(line.kind, DiffLineKind::Added | DiffLineKind::Removed) && line.text.trim().is_empty()
}

pub fn files_changed_main_to_head() -> Result<HashSet<ChangedPath>> {
    let repo = repo_from_workdir()?;
    files_changed_main_to_head_in_repo(&repo)
}

pub(crate) fn resolved_main_diff(
    repo: &gix::Repository,
) -> Result<(CommitRange, HashSet<ChangedPath>)> {
    let range = main_diff_range(repo)?;
    let paths = files_changed_in_range_in_repo(repo, range.start.as_str(), range.end.as_str())?;
    Ok((range, paths))
}

pub fn main_diff_range(repo: &gix::Repository) -> Result<CommitRange> {
    let head = repo.head_commit()?.id().detach();
    let main = mainline_commit(repo)?.id().detach();
    let base = if head == main {
        main
    } else {
        repo.merge_base(head, main)
            .with_context(|| {
                if repo.is_shallow() {
                    "HEAD and main branch have no merge base in this shallow clone; deepen history or pass an explicit revision range"
                } else {
                    "HEAD and main branch have no merge base; pass an explicit revision range"
                }
            })?
            .detach()
    };

    Ok(CommitRange {
        start: CommitId::new(base.to_string())?,
        end: CommitId::new(head.to_string())?,
    })
}

/// The best common ancestor of two revisions, as `git merge-base` reports it.
pub fn merge_base_in_repo(repo: &gix::Repository, left: &str, right: &str) -> Result<CommitId> {
    let resolve = |revision: &str| {
        repo.rev_parse_single(revision)
            .map(|id| id.detach())
            .with_context(|| format!("revision `{revision}` could not be resolved"))
    };
    let base = repo
        .merge_base(resolve(left)?, resolve(right)?)
        .with_context(|| format!("revisions `{left}` and `{right}` have no merge base"))?;

    CommitId::new(base.detach().to_string())
}

pub fn files_changed_main_to_head_in_repo(repo: &gix::Repository) -> Result<HashSet<ChangedPath>> {
    let (base_tree, head_tree) = main_and_head_trees(repo)?;
    collect_changed_paths(repo, Some(&base_tree), Some(&head_tree))
}

/// Up to `limit` of HEAD's newest first-parent commits. A commit that cannot
/// be read ends the walk without discarding the newer commits already read.
#[derive(Debug)]
pub struct RecentCommits {
    pub commits: Vec<CommitInfo>,
    /// Why the walk stopped before reaching `limit` or the root, if it did.
    pub unreadable: Option<anyhow::Error>,
}

pub fn recent_commits_in_repo(repo: &gix::Repository, limit: usize) -> RecentCommits {
    let mut history = FirstParentHistory::from_head(repo);
    let mut commits = Vec::new();

    while commits.len() < limit {
        match history.next_commit(repo) {
            Ok(Some(commit)) => commits.push(commit),
            Ok(None) => break,
            Err(error) => {
                return RecentCommits {
                    commits,
                    unreadable: Some(error),
                };
            }
        }
    }

    RecentCommits {
        commits,
        unreadable: None,
    }
}

#[derive(Debug, Clone)]
enum ShallowBoundaries {
    Loaded(HashSet<gix::ObjectId>),
    Unloaded,
}

/// Resumable walk of HEAD's first-parent chain, newest first.
#[derive(Debug, Clone)]
pub struct FirstParentHistory {
    next: Option<gix::ObjectId>,
    shallow_boundaries: ShallowBoundaries,
}

impl FirstParentHistory {
    /// Starts at HEAD; an unborn or unreadable HEAD yields an empty history.
    pub fn from_head(repo: &gix::Repository) -> Self {
        let shallow_boundaries = match repo.shallow_commits() {
            Ok(Some(boundaries)) => ShallowBoundaries::Loaded(boundaries.iter().copied().collect()),
            Ok(None) => ShallowBoundaries::Loaded(HashSet::new()),
            Err(_) => ShallowBoundaries::Unloaded,
        };

        Self {
            next: repo.head_commit().ok().map(|commit| commit.id),
            shallow_boundaries,
        }
    }

    pub fn is_exhausted(&self) -> bool {
        self.next.is_none()
    }

    /// Returns the next older commit, or `None` once the root has been
    /// returned.
    pub fn next_commit(&mut self, repo: &gix::Repository) -> Result<Option<CommitInfo>> {
        let Some(id) = self.next else {
            return Ok(None);
        };

        let commit = repo.find_commit(id)?;
        let summary = commit.message().map_or_else(
            |_| "(no message)".to_string(),
            |message| message.summary().to_str_lossy().to_string(),
        );
        let info = CommitInfo {
            id: CommitId::new(id.to_string())?,
            summary,
        };
        self.next = match &self.shallow_boundaries {
            ShallowBoundaries::Loaded(boundaries) => {
                if boundaries.contains(&commit.id) {
                    None
                } else {
                    commit.parent_ids().next().map(gix::Id::detach)
                }
            }
            ShallowBoundaries::Unloaded => first_parent_id(repo, &commit)?,
        };

        Ok(Some(info))
    }
}

pub fn files_changed_in_revision(revision: &str) -> Result<HashSet<ChangedPath>> {
    let repo = repo_from_workdir()?;
    files_changed_in_revision_in_repo(&repo, revision)
}

pub fn files_changed_in_revision_in_repo(
    repo: &gix::Repository,
    revision: &str,
) -> Result<HashSet<ChangedPath>> {
    let object = repo.rev_parse_single(revision)?;
    let commit = object
        .object()?
        .peel_to_commit()
        .context("revision must resolve to a commit")?;
    let commit_tree = commit.tree()?;
    let parent_tree = first_parent_tree(repo, &commit)?;
    collect_changed_paths(repo, Some(&parent_tree), Some(&commit_tree))
}

/// `commit`'s first parent as this repository knows it. A shallow clone's
/// boundary commits have no parents here, so they act as roots, the way
/// `git log` and `git show` treat them.
pub(crate) fn first_parent_id(
    repo: &gix::Repository,
    commit: &gix::Commit<'_>,
) -> Result<Option<gix::ObjectId>> {
    let is_shallow_boundary = repo
        .shallow_commits()?
        .is_some_and(|boundary| boundary.contains(&commit.id));

    if is_shallow_boundary {
        return Ok(None);
    }

    Ok(commit.parent_ids().next().map(gix::Id::detach))
}

/// The tree `commit` changed: its first parent's, or empty for a root.
pub(crate) fn first_parent_tree<'repo>(
    repo: &'repo gix::Repository,
    commit: &gix::Commit<'repo>,
) -> Result<gix::Tree<'repo>> {
    Ok(match first_parent_id(repo, commit)? {
        Some(parent_id) => repo.find_commit(parent_id)?.tree()?,
        None => repo.empty_tree(),
    })
}

pub fn files_changed_in_range(start: &str, end: &str) -> Result<HashSet<ChangedPath>> {
    let repo = repo_from_workdir()?;
    files_changed_in_range_in_repo(&repo, start, end)
}

pub fn files_changed_in_range_in_repo(
    repo: &gix::Repository,
    start: &str,
    end: &str,
) -> Result<HashSet<ChangedPath>> {
    let start_obj = repo.rev_parse_single(start)?;
    let end_obj = repo.rev_parse_single(end)?;
    let start_commit = start_obj
        .object()?
        .peel_to_commit()
        .context("start revision must resolve to a commit")?;
    let end_commit = end_obj
        .object()?
        .peel_to_commit()
        .context("end revision must resolve to a commit")?;
    let start_tree = start_commit.tree()?;
    let end_tree = end_commit.tree()?;
    collect_changed_paths(repo, Some(&start_tree), Some(&end_tree))
}

fn file_diff_from_change(
    diff_cache: &mut gix::diff::blob::Platform,
    changed_path: ChangedPath,
) -> Result<FileDiff> {
    let prep = diff_cache.prepare_diff()?;

    match prep.operation {
        gix::diff::blob::platform::prepare_diff::Operation::SourceOrDestinationIsBinary => {
            Ok(FileDiff::Unavailable {
                changed_path,
                reason: FileDiffUnavailableReason::Binary,
            })
        }
        gix::diff::blob::platform::prepare_diff::Operation::ExternalCommand { .. } => {
            Ok(FileDiff::Unavailable {
                changed_path,
                reason: FileDiffUnavailableReason::External,
            })
        }
        gix::diff::blob::platform::prepare_diff::Operation::InternalDiff { algorithm } => {
            let input = prep.interned_input();
            let diff = gix::diff::blob::Diff::compute(algorithm, &input);
            let unified = gix::diff::blob::UnifiedDiff::new(
                &diff,
                &input,
                // Bytes, not `String`: a non-UTF-8 side must not fail the
                // review.
                gix::diff::blob::unified_diff::ConsumeBinaryHunk::new(
                    gix::bstr::BString::default(),
                    "\n",
                ),
                gix::diff::blob::unified_diff::ContextSize::symmetrical(3),
            )
            .consume()?;
            let mut hunks = Vec::new();
            collect_hunks(&mut hunks, &changed_path.location, &unified.to_str_lossy())?;

            if hunks.is_empty() {
                Ok(FileDiff::NoTextChanges { changed_path })
            } else {
                Ok(FileDiff::Text {
                    changed_path,
                    hunks,
                })
            }
        }
    }
}

pub(crate) fn mainline_commit(repo: &gix::Repository) -> Result<gix::Commit<'_>> {
    let mut main_ref = repo
        .find_reference("main")
        .or_else(|_| repo.find_reference("master"))
        .or_else(|_| repo.find_reference("refs/remotes/origin/main"))
        .or_else(|_| repo.find_reference("refs/remotes/origin/master"))
        .context("Could not find main, master, origin/main, or origin/master branch")?;

    Ok(main_ref.peel_to_commit()?)
}

fn main_and_head_trees<'repo>(
    repo: &'repo gix::Repository,
) -> Result<(gix::Tree<'repo>, gix::Tree<'repo>)> {
    let range = main_diff_range(repo)?;

    Ok((
        tree_for_revision(repo, range.start.as_str())?,
        tree_for_revision(repo, range.end.as_str())?,
    ))
}

fn collect_changed_paths(
    repo: &gix::Repository,
    base_tree: Option<&gix::Tree<'_>>,
    head_tree: Option<&gix::Tree<'_>>,
) -> Result<HashSet<ChangedPath>> {
    let changes = repo.diff_tree_to_tree(base_tree, head_tree, None)?;
    let mut paths = HashSet::new();

    for change in changes {
        let change_ref = change.to_ref();

        if change_ref.location().is_empty() || !is_blob_change(&change_ref) {
            continue;
        }

        paths.insert(ChangedPath::from_change(&change_ref)?);
    }

    Ok(paths)
}

fn is_blob_change(change: &gix::diff::tree_with_rewrites::ChangeRef<'_>) -> bool {
    let is_blob = |mode: EntryMode| {
        matches!(
            mode.kind(),
            EntryKind::Blob | EntryKind::BlobExecutable | EntryKind::Link
        )
    };
    let (mode, _) = change.entry_mode_and_id();
    let (source_mode, _) = change.source_entry_mode_and_id();
    is_blob(mode) || is_blob(source_mode)
}

fn collect_hunks(hunks: &mut Vec<DiffHunk>, path: &RepoPath, unified: &str) -> Result<()> {
    let mut current: Option<DiffHunk> = None;

    for line in unified.lines() {
        if let Some(header) = parse_hunk_header(line) {
            if let Some(hunk) = current.take() {
                hunks.push(hunk);
            }

            current = Some(DiffHunk {
                file_path: path.clone(),
                old_start: header.before_start,
                new_start: header.after_start,
                lines: Vec::new(),
            });
            continue;
        }

        if line == r"\ No newline at end of file" {
            if let Some(previous_line) = current.as_mut().and_then(|hunk| hunk.lines.last_mut())
                && previous_line.text.ends_with('\n')
            {
                previous_line.text.pop();
            }

            continue;
        }

        if let Some(hunk) = &mut current
            && let Some(line) = DiffHunkLine::from_unified_line(line)
        {
            hunk.lines.push(line);
        }
    }

    if let Some(hunk) = current {
        hunks.push(hunk);
    }

    Ok(())
}

fn parse_hunk_header(line: &str) -> Option<HunkHeader> {
    let line = line.strip_prefix("@@ -")?;
    let (before, rest) = line.split_once(' ')?;
    let rest = rest.strip_prefix('+')?;
    let (after, _) = rest.split_once(" @@")?;

    Some(HunkHeader {
        before_start: parse_hunk_start(before)?,
        after_start: parse_hunk_start(after)?,
    })
}

fn parse_hunk_start(range: &str) -> Option<u32> {
    let (start, _) = range.split_once(',').unwrap_or((range, ""));
    start.parse().ok()
}

struct HunkHeader {
    before_start: u32,
    after_start: u32,
}

fn usize_to_u32_saturating(value: usize) -> u32 {
    u32::try_from(value).unwrap_or(u32::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::block::BlockKind;

    fn unified(line: &str) -> DiffHunkLine {
        let line = line.trim_end_matches('\n');

        DiffHunkLine::from_unified_line(line)
            .unwrap_or_else(|| panic!("expected valid unified diff line: {line:?}"))
    }

    /// Builds a line-range fixture from a hypothetical source with one newline
    /// byte per preceding line, keeping byte and line coordinates coherent.
    fn line_only_block(start_line: usize, end_line: usize) -> Block {
        let content = "\n".repeat(end_line - start_line);

        Block::new(
            content,
            BlockKind::Code,
            crate::block::LineSpan::new(start_line, end_line),
            crate::block::ByteSpan::new(start_line, end_line),
        )
    }

    fn local_source_block(content: &str, start_line: usize, end_line: usize) -> Block {
        Block::new(
            content.to_string(),
            BlockKind::Code,
            crate::block::LineSpan::new(start_line, end_line),
            crate::block::ByteSpan::new(0, content.len()),
        )
    }

    fn block_has_changed_lines_in_diff(
        block: &crate::block::Block,
        hunks: &[DiffHunk],
    ) -> BlockDiffChangeKind {
        block_change_kind_in_language_diff(block, hunks, Language::Rust)
    }

    fn block_change_kind_in_language_diff(
        block: &crate::block::Block,
        hunks: &[DiffHunk],
        language: Language,
    ) -> BlockDiffChangeKind {
        DiffChangedLineIndex::from_hunks(hunks, language).change_kind_for_block(
            DiffBlockOwnership::Matched {
                base: block,
                head: block,
            },
        )
    }

    #[test]
    fn selected_destination_lookup_preserves_lossy_non_utf8_locations() {
        let selected_path = RepoPath::new("src/\u{fffd}.rs").unwrap();
        let selected_by_location = HashMap::from([(selected_path.as_str(), &selected_path)]);

        let found = selected_destination_for_location(
            gix::bstr::BStr::new(b"src/\xff.rs"),
            &selected_by_location,
        );

        assert_eq!(found, Some(&selected_path));
    }

    #[test]
    fn diffs_for_paths_between_trees_preserve_changed_paths_and_file_diff_states() {
        use crate::test_git::{run_git, temp_git_repo};
        use std::fs;

        let repo_path = temp_git_repo("batch_file_diffs");
        run_git(&repo_path, &["config", "diff.renames", "true"]);
        fs::create_dir_all(repo_path.join("src")).unwrap();
        fs::write(
            repo_path.join("src/text.rs"),
            "pub fn text() { println!(\"before\"); }\n",
        )
        .unwrap();
        fs::write(
            repo_path.join("src/old.rs"),
            "pub fn retained_alpha() {}\npub fn retained_beta() {}\npub fn retained_gamma() {}\n",
        )
        .unwrap();
        fs::write(repo_path.join("src/binary.bin"), [0_u8, 255, 1]).unwrap();
        fs::write(
            repo_path.join("src/external.external"),
            "pub fn external() { println!(\"before\"); }\n",
        )
        .unwrap();
        fs::write(
            repo_path.join(".gitattributes"),
            "*.external diff=external\n",
        )
        .unwrap();
        run_git(&repo_path, &["add", "."]);
        run_git(&repo_path, &["commit", "-m", "base"]);
        run_git(&repo_path, &["branch", "-M", "main"]);
        run_git(&repo_path, &["checkout", "-b", "feature"]);
        run_git(&repo_path, &["config", "diff.external.command", "cat"]);

        fs::write(
            repo_path.join("src/text.rs"),
            "pub fn text() { println!(\"after\"); }\n",
        )
        .unwrap();
        run_git(&repo_path, &["mv", "src/old.rs", "src/new.rs"]);
        fs::write(repo_path.join("src/binary.bin"), [0_u8, 255, 2]).unwrap();
        fs::write(
            repo_path.join("src/external.external"),
            "pub fn external() { println!(\"after\"); }\n",
        )
        .unwrap();
        run_git(&repo_path, &["add", "."]);
        run_git(&repo_path, &["commit", "-m", "feature changes"]);

        let repo = gix::open(&repo_path).unwrap();
        let (base_tree, head_tree) = main_and_head_trees(&repo).unwrap();
        let selected = [
            RepoPath::new("src/text.rs").unwrap(),
            RepoPath::new("src/new.rs").unwrap(),
            RepoPath::new("src/binary.bin").unwrap(),
            RepoPath::new("src/external.external").unwrap(),
        ];
        let mut cache = repo.diff_resource_cache_for_tree_diff().unwrap();
        cache.options.skip_internal_diff_if_external_is_configured = true;
        let mut diffs = diffs_for_paths_between_trees_with_cache(
            &repo, &base_tree, &head_tree, &selected, &mut cache,
        )
        .unwrap();

        let text = diffs.take(&selected[0]);
        assert!(matches!(text, FileDiff::Text { .. }));
        assert_eq!(
            text.changed_path(),
            &ChangedPath::identity(selected[0].clone())
        );

        let renamed = diffs.take(&selected[1]);
        assert!(matches!(renamed, FileDiff::NoTextChanges { .. }));
        assert_eq!(
            renamed.changed_path(),
            &ChangedPath {
                source_location: RepoPath::new("src/old.rs").unwrap(),
                location: selected[1].clone(),
            }
        );

        let binary = diffs.take(&selected[2]);
        assert!(matches!(
            binary,
            FileDiff::Unavailable {
                reason: FileDiffUnavailableReason::Binary,
                ..
            }
        ));
        assert_eq!(
            binary.changed_path(),
            &ChangedPath::identity(selected[2].clone())
        );

        let external = diffs.take(&selected[3]);
        assert!(matches!(
            external,
            FileDiff::Unavailable {
                reason: FileDiffUnavailableReason::External,
                ..
            }
        ));
        assert_eq!(
            external.changed_path(),
            &ChangedPath::identity(selected[3].clone())
        );
    }

    #[test]
    fn diff_for_file_in_worktree_compares_head_to_working_tree() {
        use crate::test_git::{run_git, temp_git_repo};
        use std::fs;

        let repo_path = temp_git_repo("worktree_file_diff");
        fs::write(repo_path.join("tracked.rs"), "fn a() {}\nfn b() {}\n").unwrap();
        fs::write(repo_path.join("clean.rs"), "fn clean() {}\n").unwrap();
        run_git(&repo_path, &["add", "."]);
        run_git(&repo_path, &["commit", "-m", "base"]);
        fs::write(repo_path.join("tracked.rs"), "fn a() {}\nfn edited() {}\n").unwrap();
        fs::write(repo_path.join("untracked.rs"), "fn new() {}\n").unwrap();
        let repo = gix::open(&repo_path).unwrap();
        let lines = |path: &str| {
            diff_for_file_in_worktree(&repo, &RepoPath::new(path).unwrap())
                .unwrap()
                .into_hunks()
                .into_iter()
                .flat_map(|hunk| hunk.lines)
                .filter(|line| line.kind != DiffLineKind::Context)
                .map(|line| (line.kind, line.text))
                .collect::<Vec<_>>()
        };

        assert_eq!(
            lines("tracked.rs"),
            vec![
                (DiffLineKind::Removed, "fn b() {}\n".to_string()),
                (DiffLineKind::Added, "fn edited() {}\n".to_string()),
            ]
        );
        assert_eq!(
            lines("untracked.rs"),
            vec![(DiffLineKind::Added, "fn new() {}\n".to_string())]
        );
        assert!(matches!(
            diff_for_file_in_worktree(&repo, &RepoPath::new("clean.rs").unwrap()).unwrap(),
            FileDiff::NoTextChanges { .. }
        ));
    }

    #[test]
    fn tree_index_rewrite_paths_distinguish_rename_from_copy() {
        use std::borrow::Cow;

        fn rewrite(copy: bool) -> gix::diff::index::Change {
            gix::diff::index::ChangeRef::Rewrite {
                source_location: Cow::Borrowed(gix::bstr::BStr::new(b"src/old.rs")),
                source_index: 0,
                source_entry_mode: gix::index::entry::Mode::FILE,
                source_id: Cow::Owned(gix::ObjectId::null(gix::hash::Kind::Sha1)),
                location: Cow::Borrowed(gix::bstr::BStr::new(b"src/new.rs")),
                index: 0,
                entry_mode: gix::index::entry::Mode::FILE,
                id: Cow::Owned(gix::ObjectId::null(gix::hash::Kind::Sha1)),
                copy,
            }
        }

        assert_eq!(
            changed_path_from_index_change(rewrite(false)).unwrap(),
            ChangedPath {
                source_location: RepoPath::new("src/old.rs").unwrap(),
                location: RepoPath::new("src/new.rs").unwrap(),
            }
        );

        assert_eq!(
            changed_path_from_index_change(rewrite(true)).unwrap(),
            ChangedPath::identity(RepoPath::new("src/new.rs").unwrap())
        );
    }

    #[test]
    fn collect_hunks_groups_lines_by_header() {
        let diff = "@@ -1,1 +1,2 @@\n-foo\n+foo\n+bar\n@@ -5,1 +6,1 @@\n-baz\n+qux\n";
        let mut hunks = Vec::new();
        collect_hunks(&mut hunks, &RepoPath::new("src/main.rs").unwrap(), diff).unwrap();

        assert_eq!(hunks.len(), 2);
        assert_eq!(hunks[0].file_path, RepoPath::new("src/main.rs").unwrap());
        assert_eq!(hunks[0].old_start, 1);
        assert_eq!(hunks[0].new_start, 1);
        assert_eq!(
            hunks[0].lines,
            vec![unified("-foo\n"), unified("+foo\n"), unified("+bar\n")]
        );
        assert_eq!(hunks[1].old_start, 5);
        assert_eq!(hunks[1].new_start, 6);
        assert_eq!(hunks[1].lines, vec![unified("-baz\n"), unified("+qux\n")]);
    }

    #[test]
    fn block_has_changed_lines_reports_overlap_and_non_overlap() {
        let block = line_only_block(10, 20);

        let hunk_inside = DiffHunk {
            file_path: RepoPath::root(),
            old_start: 12,
            new_start: 12,
            lines: vec![unified("+line12\n")],
        };
        let hunk_before = DiffHunk {
            file_path: RepoPath::root(),
            old_start: 5,
            new_start: 5,
            lines: vec![unified("+line5\n")],
        };
        let hunk_after = DiffHunk {
            file_path: RepoPath::root(),
            old_start: 25,
            new_start: 25,
            lines: vec![unified("+line25\n")],
        };

        assert_eq!(
            block_has_changed_lines_in_diff(&block, std::slice::from_ref(&hunk_inside)),
            BlockDiffChangeKind::ReviewableChanges
        );
        assert_eq!(
            block_has_changed_lines_in_diff(&block, &[hunk_before.clone(), hunk_after.clone()]),
            BlockDiffChangeKind::NoTextChanges
        );
        assert_eq!(
            block_has_changed_lines_in_diff(&block, &[hunk_before, hunk_inside, hunk_after]),
            BlockDiffChangeKind::ReviewableChanges
        );
    }

    #[test]
    fn block_has_changed_lines_respects_exclusive_end_line() {
        let block = line_only_block(10, 20);

        let hunk_at_exclusive_end = DiffHunk {
            file_path: RepoPath::root(),
            old_start: 21,
            new_start: 21,
            lines: vec![unified("+line21\n")],
        };

        assert_eq!(
            block_has_changed_lines_in_diff(&block, &[hunk_at_exclusive_end]),
            BlockDiffChangeKind::NoTextChanges,
            "exclusive end_line must not overlap"
        );
    }

    #[test]
    fn block_has_changed_lines_counts_removed_lines_from_overlapping_hunks() {
        let block = line_only_block(10, 12);

        let hunk = DiffHunk {
            file_path: RepoPath::root(),
            old_start: 10,
            new_start: 10,
            lines: vec![
                unified(" before\n"),
                unified("-removed\n"),
                unified("+added\n"),
                unified(" after\n"),
            ],
        };

        assert_eq!(
            block_has_changed_lines_in_diff(&block, &[hunk]),
            BlockDiffChangeKind::ReviewableChanges,
            "overlapping hunks with removed lines must still count as reviewable changes"
        );
    }

    #[test]
    fn head_changed_line_index_does_not_attribute_deletion_to_following_block() {
        let following_head_block = line_only_block(10, 12);
        let following_base_block = line_only_block(11, 13);
        let hunk = DiffHunk {
            file_path: RepoPath::root(),
            old_start: 11,
            new_start: 11,
            lines: vec![
                unified("-deleted before following block\n"),
                unified(" following line 1\n"),
                unified(" following line 2\n"),
            ],
        };

        let index = DiffChangedLineIndex::from_hunks(&[hunk], Language::Rust);

        assert_eq!(
            index.change_kind_for_block(DiffBlockOwnership::Matched {
                base: &following_base_block,
                head: &following_head_block,
            }),
            BlockDiffChangeKind::NoTextChanges
        );
    }

    #[test]
    fn diff_changed_line_index_matches_block_change_detection() {
        let block = line_only_block(10, 11);
        let hunks = vec![DiffHunk {
            file_path: RepoPath::root(),
            old_start: 11,
            new_start: 11,
            lines: vec![unified("-    value\n"), unified("+value\n")],
        }];

        let index = DiffChangedLineIndex::from_hunks(&hunks, Language::Rust);
        assert_eq!(
            index.change_kind_for_block(DiffBlockOwnership::Matched {
                base: &block,
                head: &block,
            }),
            BlockDiffChangeKind::OnlyNonreviewableChurn
        );

        assert_eq!(
            index.change_kind_for_block(DiffBlockOwnership::BaseOnly(&block)),
            BlockDiffChangeKind::ReviewableChanges
        );
    }

    #[test]
    fn diff_changed_line_index_block_start_whitespace_replacement_is_nonreviewable() {
        let base = local_source_block("    value\n", 0, 1);
        let head = local_source_block("value\n", 0, 1);
        let index = DiffChangedLineIndex::from_hunks(
            &[DiffHunk {
                file_path: RepoPath::root(),
                old_start: 1,
                new_start: 1,
                lines: vec![unified("-    value\n"), unified("+value\n")],
            }],
            Language::Rust,
        );

        assert_eq!(
            index.change_kind_for_block(DiffBlockOwnership::Matched {
                base: &base,
                head: &head,
            }),
            BlockDiffChangeKind::OnlyNonreviewableChurn
        );
    }

    #[test]
    fn diff_changed_line_index_block_start_whitespace_only_changes_are_nonreviewable() {
        let base = local_source_block(" \n", 0, 1);
        let head = local_source_block("\t\n", 0, 1);
        let index = DiffChangedLineIndex::from_hunks(
            &[DiffHunk {
                file_path: RepoPath::root(),
                old_start: 1,
                new_start: 1,
                lines: vec![unified("- \n"), unified("+\t\n")],
            }],
            Language::Rust,
        );

        assert_eq!(
            index.change_kind_for_block(DiffBlockOwnership::Matched {
                base: &base,
                head: &head,
            }),
            BlockDiffChangeKind::OnlyNonreviewableChurn
        );
    }

    #[test]
    fn diff_changed_line_index_block_start_whitespace_mixed_with_removal_is_reviewable() {
        let base = local_source_block(" \nremoved\n", 0, 2);
        let head = line_only_block(0, 1);
        let index = DiffChangedLineIndex::from_hunks(
            &[DiffHunk {
                file_path: RepoPath::root(),
                old_start: 1,
                new_start: 1,
                lines: vec![unified("- \n"), unified("-removed\n")],
            }],
            Language::Rust,
        );

        assert_eq!(
            index.change_kind_for_block(DiffBlockOwnership::Matched {
                base: &base,
                head: &head,
            }),
            BlockDiffChangeKind::ReviewableChanges
        );
    }

    #[test]
    fn diff_changed_line_index_handles_unsorted_hunks() {
        let block = line_only_block(10, 20);
        let hunk_after = DiffHunk {
            file_path: RepoPath::root(),
            old_start: 25,
            new_start: 25,
            lines: vec![unified("+line25\n")],
        };
        let hunk_inside = DiffHunk {
            file_path: RepoPath::root(),
            old_start: 12,
            new_start: 12,
            lines: vec![unified("+line12\n")],
        };

        let index = DiffChangedLineIndex::from_hunks(&[hunk_after, hunk_inside], Language::Rust);

        assert_eq!(
            index.change_kind_for_block(DiffBlockOwnership::HeadOnly(&block)),
            BlockDiffChangeKind::ReviewableChanges
        );
    }

    #[test]
    fn collect_hunks_preserves_missing_trailing_newlines() {
        let unified_text =
            "@@ -1 +1 @@\n-old\n\\ No newline at end of file\n+new\n\\ No newline at end of file\n";
        let mut hunks = Vec::new();

        collect_hunks(
            &mut hunks,
            &RepoPath::new("src/lib.rs").unwrap(),
            unified_text,
        )
        .unwrap_or_else(|error| panic!("collect hunks should succeed: {error}"));

        assert_eq!(hunks.len(), 1);
        assert_eq!(
            hunks[0].lines,
            vec![DiffHunkLine::removed("old"), DiffHunkLine::added("new")]
        );
    }

    #[test]
    fn block_has_changed_lines_ignores_closing_brace_only_additions() {
        let block = line_only_block(2, 5);

        let hunk = DiffHunk {
            file_path: RepoPath::new("src/lib.rs").unwrap(),
            old_start: 3,
            new_start: 3,
            lines: vec![unified("+}\n")],
        };

        assert_eq!(
            block_has_changed_lines_in_diff(&block, &[hunk]),
            BlockDiffChangeKind::OnlyNonreviewableChurn,
            "brace-only additions should not mark a block as changed for review"
        );
    }

    #[test]
    fn block_has_changed_lines_ignores_whitespace_only_additions() {
        let block = line_only_block(2, 5);

        let hunk = DiffHunk {
            file_path: RepoPath::new("src/lib.rs").unwrap(),
            old_start: 3,
            new_start: 3,
            lines: vec![unified("+    \n"), unified("+\t\n")],
        };

        assert_eq!(
            block_has_changed_lines_in_diff(&block, &[hunk]),
            BlockDiffChangeKind::OnlyNonreviewableChurn,
            "whitespace-only additions should not mark a block as changed for review"
        );
    }

    #[test]
    fn block_has_changed_lines_ignores_whitespace_only_removals() {
        let block = line_only_block(2, 5);

        let hunk = DiffHunk {
            file_path: RepoPath::new("src/lib.rs").unwrap(),
            old_start: 3,
            new_start: 3,
            lines: vec![unified("-    \n"), unified("-\t\n")],
        };

        assert_eq!(
            block_has_changed_lines_in_diff(&block, &[hunk]),
            BlockDiffChangeKind::OnlyNonreviewableChurn,
            "whitespace-only removals should not mark a block as changed for review"
        );
    }

    #[test]
    fn block_has_changed_lines_keeps_mixed_whitespace_and_real_changes() {
        let block = line_only_block(2, 5);

        let hunk = DiffHunk {
            file_path: RepoPath::new("src/lib.rs").unwrap(),
            old_start: 3,
            new_start: 3,
            lines: vec![unified("+    \n"), unified("+let value = 42;\n")],
        };

        assert_eq!(
            block_has_changed_lines_in_diff(&block, &[hunk]),
            BlockDiffChangeKind::ReviewableChanges,
            "mixed whitespace and non-whitespace changes must remain reviewable"
        );
    }

    #[test]
    fn block_has_changed_lines_ignores_indentation_only_replacements() {
        let block = line_only_block(2, 5);

        let hunk = DiffHunk {
            file_path: RepoPath::new("src/lib.rs").unwrap(),
            old_start: 3,
            new_start: 3,
            lines: vec![
                unified("-let value = 42;\n"),
                unified("+    let value = 42;\n"),
            ],
        };

        assert_eq!(
            block_has_changed_lines_in_diff(&block, &[hunk]),
            BlockDiffChangeKind::OnlyNonreviewableChurn,
            "indentation-only replacements should not mark a block as changed for review"
        );
    }

    #[test]
    fn block_has_changed_lines_ignores_trailing_whitespace_only_replacements() {
        let block = line_only_block(2, 5);

        let hunk = DiffHunk {
            file_path: RepoPath::new("src/lib.rs").unwrap(),
            old_start: 3,
            new_start: 3,
            lines: vec![
                unified("-let value = 42;\n"),
                unified("+let value = 42;   \n"),
            ],
        };

        assert_eq!(
            block_has_changed_lines_in_diff(&block, &[hunk]),
            BlockDiffChangeKind::OnlyNonreviewableChurn,
            "trailing-whitespace-only replacements should not mark a block as changed for review"
        );
    }

    #[test]
    fn block_has_changed_lines_keeps_internal_spacing_replacements_reviewable() {
        let block = line_only_block(2, 5);

        let hunk = DiffHunk {
            file_path: RepoPath::new("src/lib.rs").unwrap(),
            old_start: 3,
            new_start: 3,
            lines: vec![
                unified("-let value = compute(a, b);\n"),
                unified("+let value = compute(a,  b);\n"),
            ],
        };

        assert_eq!(
            block_has_changed_lines_in_diff(&block, &[hunk]),
            BlockDiffChangeKind::ReviewableChanges,
            "internal spacing replacements should remain reviewable under conservative filtering"
        );
    }

    #[test]
    fn block_has_changed_lines_ignores_crlf_to_lf_only_replacements() {
        let block = line_only_block(2, 5);

        let hunk = DiffHunk {
            file_path: RepoPath::new("src/lib.rs").unwrap(),
            old_start: 3,
            new_start: 3,
            lines: vec![
                unified("-let value = 42;\r\n"),
                unified("+let value = 42;\n"),
            ],
        };

        assert_eq!(
            block_has_changed_lines_in_diff(&block, &[hunk]),
            BlockDiffChangeKind::OnlyNonreviewableChurn,
            "CRLF/LF-only replacements should not mark a block as changed for review"
        );
    }

    #[test]
    fn block_has_changed_lines_ignores_missing_final_newline_only_replacements() {
        let block = line_only_block(2, 5);

        let hunk = DiffHunk {
            file_path: RepoPath::new("src/lib.rs").unwrap(),
            old_start: 3,
            new_start: 3,
            lines: vec![unified("-let value = 42;\n"), unified("+let value = 42;\n")],
        };

        assert_eq!(
            block_has_changed_lines_in_diff(&block, &[hunk]),
            BlockDiffChangeKind::OnlyNonreviewableChurn,
            "missing-final-newline-only replacements should not mark a block as changed for review"
        );
    }

    #[test]
    fn block_has_changed_lines_ignores_multiline_indentation_only_replacements() {
        let block = line_only_block(2, 8);

        let hunk = DiffHunk {
            file_path: RepoPath::new("src/lib.rs").unwrap(),
            old_start: 3,
            new_start: 3,
            lines: vec![
                unified("-let value = 42;\n"),
                unified("-return value;\n"),
                unified("+    let value = 42;\n"),
                unified("+    return value;\n"),
            ],
        };

        assert_eq!(
            block_has_changed_lines_in_diff(&block, &[hunk]),
            BlockDiffChangeKind::OnlyNonreviewableChurn,
            "multiline indentation-only replacements should not mark a block as changed for review"
        );
    }

    #[test]
    fn block_has_changed_lines_keeps_moved_statement_reviewable() {
        let block = line_only_block(0, 5);

        let hunk = DiffHunk {
            file_path: RepoPath::new("src/lib.rs").unwrap(),
            old_start: 1,
            new_start: 1,
            lines: vec![
                unified(" fn f() {\n"),
                unified("-    a();\n"),
                unified("     b();\n"),
                unified("+    a();\n"),
                unified(" }\n"),
            ],
        };

        assert_eq!(
            block_has_changed_lines_in_diff(&block, &[hunk]),
            BlockDiffChangeKind::ReviewableChanges,
            "a statement moved past unchanged context must remain reviewable"
        );
    }

    #[test]
    fn block_has_changed_lines_keeps_statement_moved_across_hunks_reviewable() {
        let block = line_only_block(0, 20);

        let removal = DiffHunk {
            file_path: RepoPath::new("src/lib.rs").unwrap(),
            old_start: 2,
            new_start: 2,
            lines: vec![unified("-    a();\n")],
        };
        let addition = DiffHunk {
            file_path: RepoPath::new("src/lib.rs").unwrap(),
            old_start: 15,
            new_start: 14,
            lines: vec![unified("+    a();\n")],
        };

        assert_eq!(
            block_has_changed_lines_in_diff(&block, &[removal, addition]),
            BlockDiffChangeKind::ReviewableChanges,
            "a statement moved between hunks must remain reviewable"
        );
    }

    #[test]
    fn block_has_changed_lines_keeps_python_dedent_reviewable() {
        let block = line_only_block(0, 5);

        let hunk = DiffHunk {
            file_path: RepoPath::new("app.py").unwrap(),
            old_start: 1,
            new_start: 1,
            lines: vec![
                unified(" def f(x):\n"),
                unified("     if x:\n"),
                unified("         a()\n"),
                unified("-        b()\n"),
                unified("+    b()\n"),
            ],
        };

        for language in [
            Language::Python,
            Language::Yaml,
            Language::Haskell,
            Language::Markdown,
        ] {
            assert_eq!(
                block_change_kind_in_language_diff(&block, std::slice::from_ref(&hunk), language),
                BlockDiffChangeKind::ReviewableChanges,
                "indentation-only changes are meaningful in {language:?}"
            );
        }
    }

    #[test]
    fn block_has_changed_lines_ignores_python_trailing_whitespace_replacements() {
        let block = line_only_block(2, 5);

        let hunk = DiffHunk {
            file_path: RepoPath::new("app.py").unwrap(),
            old_start: 3,
            new_start: 3,
            lines: vec![unified("-    b()\n"), unified("+    b()   \n")],
        };

        assert_eq!(
            block_change_kind_in_language_diff(&block, &[hunk], Language::Python),
            BlockDiffChangeKind::OnlyNonreviewableChurn,
            "trailing whitespace stays churn even where indentation is significant"
        );
    }

    fn signing_key_with_gpg_format(gpg_format: &str) -> Option<String> {
        use crate::test_git::{CurrentDirGuard, run_git, temp_git_repo};

        let repo_path = temp_git_repo("git_config_signing_format");
        run_git(
            &repo_path,
            &["config", "user.signingkey", "/tmp/signing.pub"],
        );
        run_git(&repo_path, &["config", "gpg.format", gpg_format]);
        let _cwd = CurrentDirGuard::push(&repo_path);
        git_config_from_workdir().unwrap().signing_key
    }

    #[test]
    fn git_config_ignores_ssh_and_x509_signing_keys() {
        assert_eq!(signing_key_with_gpg_format("ssh"), None);
        assert_eq!(signing_key_with_gpg_format("x509"), None);
    }

    #[test]
    fn git_config_uses_openpgp_signing_keys() {
        assert_eq!(
            signing_key_with_gpg_format("openpgp").as_deref(),
            Some("/tmp/signing.pub")
        );
    }

    /// A three-commit history in which every commit touches `lib.rs`.
    fn three_commit_repo(name: &str) -> PathBuf {
        use crate::test_git::{run_git, temp_git_repo};

        let source = temp_git_repo(name);

        for body in ["one", "two", "three"] {
            std::fs::write(
                source.join("lib.rs"),
                format!("pub fn value() -> &'static str {{ \"{body}\" }}\n"),
            )
            .unwrap();
            run_git(&source, &["add", "."]);
            run_git(&source, &["commit", "-q", "-m", body]);
        }

        source
    }

    #[test]
    fn shallow_boundary_commit_is_treated_as_root() {
        let source = three_commit_repo("shallow_boundary_root");
        let repo = gix::open(crate::test_git::shallow_clone(&source)).unwrap();
        assert!(repo.is_shallow(), "fixture must be a shallow clone");
        let lib = RepoPath::new("lib.rs").unwrap();

        let changed = files_changed_in_revision_in_repo(&repo, "HEAD").unwrap();
        assert!(
            changed.contains(&ChangedPath::identity(lib.clone())),
            "the boundary commit adds every file it contains: {changed:?}"
        );
        let diff = diff_for_file_in_revision(&repo, "HEAD", &lib).unwrap();
        assert!(!diff.into_hunks().is_empty());
        assert!(
            file_state_for_path_in_revision_base(&repo, "HEAD", &lib, &lib)
                .unwrap()
                .is_none(),
            "a root commit has no base file"
        );

        let recent = recent_commits_in_repo(&repo, 5);
        assert_eq!(recent.commits.len(), 1);
        assert!(recent.unreadable.is_none(), "{:?}", recent.unreadable);
        let mut history = FirstParentHistory::from_head(&repo);
        assert!(history.next_commit(&repo).unwrap().is_some());
        assert!(history.is_exhausted());
        assert!(history.next_commit(&repo).unwrap().is_none());
    }

    #[test]
    fn recent_commits_keep_commits_read_before_an_unreadable_parent() {
        use crate::test_git::run_git_stdout;

        let root_path = three_commit_repo("recent_commits_unreadable_parent");
        let root_commit = run_git_stdout(&root_path, &["rev-list", "--max-parents=0", "HEAD"]);
        let root_commit = root_commit.trim();
        let (fanout, rest) = root_commit.split_at(2);
        std::fs::remove_file(root_path.join(".git/objects").join(fanout).join(rest)).unwrap();
        let repo = gix::open(&root_path).unwrap();

        let recent = recent_commits_in_repo(&repo, 5);
        assert_eq!(
            recent
                .commits
                .iter()
                .map(|commit| commit.summary.as_str())
                .collect::<Vec<_>>(),
            ["three", "two"]
        );
        assert!(recent.unreadable.is_some());
    }
}
