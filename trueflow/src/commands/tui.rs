pub mod declaration;

use super::tui_speedread::SpeedReadController;
#[cfg(test)]
use super::tui_terminal::{
    TerminalCapabilities, enter_tui_mode, leave_tui_mode, tui_keyboard_enhancement_flags,
};
use super::tui_terminal::{TerminalSession, TuiTerminal};
use crate::ai::{
    AiAvailability, AiEnvironment, AiProvider, AiReviewContext, AiReviewPlan, AiReviewPlanBlock,
    AiReviewPlanCoverage, AiReviewPlanProvider, AiReviewPlanRequest, AiReviewSetContext,
    AiSuggestion, AiSuggestionKey, AiSuggestionProvider, AiSuggestionRequest,
    CommandAiReviewPlanProvider, CommandAiSuggestionProvider, DEFAULT_AI_RESPONSE_CHAR_LIMIT,
    resolve_ai_availability,
};
use crate::analysis::Language;
use crate::block::BlockKind;
use crate::cli::TuiReviewMode;
use crate::commands::mark;
use crate::commands::review::{
    BlockChangeKind, CollectedReview, DiffBlockSides, FileChangeKind, ReviewRequest, ReviewSummary,
    ReviewTarget, RevisionExpr, collect_review_with_overrides, expand_cli_review_targets,
    resolve_review_request, review_request_from_cli_targets,
};
use crate::config::{
    AiMode, BatchConfirmPolicy, BlockFilters, SpeedReadDefaultsWriter, TrueflowConfig, TuiConfig,
    TuiDiffFocusMode, TuiDiffLineNumbers, TuiKeybindsConfig, TuiSpeedReadConfig,
    load as load_config,
};
use crate::context::TrueflowContext;
use crate::declaration::review::{DeclarationReviewDiffBatch, DeclarationReviewQuery};
use crate::focus::ReviewDuration;
use crate::github::{
    GhGitHubClient, PullRequestCommit, PullRequestMetadata, PullRequestRef,
    prepare_pull_request_review, pull_request_review_commits,
};
use crate::hashing::{TreeHash, hash_str};
use crate::path_utils;
use crate::repo_path::RepoPath;
use crate::review_metadata;
use crate::review_navigator::ReviewNavigator;
use crate::review_order::{ReviewAnchor, ReviewOrder};
use crate::review_pass::{
    AiPick, PassCandidate, PassCard, PassPlan, PassScope, PassSignal, PassWhy, ReviewPass,
    format_reading_estimate,
};
use crate::review_scope::{
    DiffQuery, ScopeOption, ScopePreset, commit_scope_option, default_scope_options,
};
use crate::review_session;
use crate::review_speedread::PlaybackState;
use crate::store::{
    BlockDeletion, CommentAnchor, CommentAnchorDiffLineKind, DiffCommentAnchor,
    DiffCommentAnchorRow, FileStore, ReviewCheck, ReviewTargetKind, ReviewedBlockChange,
    SourceCommentAnchor, Verdict,
};
use crate::sub_splitter;
use crate::targets::{extract_pull_request_target, workdir_prefix_from_git_root};
use crate::tree::{Tree, TreeNodeId, TreeNodeKind};
use crate::vcs;
use anyhow::{Context, Result, anyhow};
use crossterm::event::{
    self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseEvent, MouseEventKind,
};
use ratatui::{
    Frame,
    layout::{Alignment, Constraint, Layout, Position, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block as UiBlock, Paragraph, Scrollbar, ScrollbarOrientation, ScrollbarState, Wrap},
};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
    mpsc,
};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

#[cfg(any(test, feature = "tui-test-support"))]
#[doc(hidden)]
pub mod test_support;

const REVIEW_COVERAGE_STATUS_CACHE_FILE: &str = "cache/review_coverage_status.json";
const REVIEW_COVERAGE_STATUS_CACHE_FORMAT_VERSION: u32 = 1;
const REVIEW_COVERAGE_STATUS_CACHE_MAX_ENTRIES: usize = 128;
const SCOPE_SELECTOR_STATUS_POLL_INTERVAL: Duration = Duration::from_millis(50);
const SCOPE_SELECTOR_STATUS_WORKER_COUNT: usize = 1;
const SCOPE_SELECTOR_STATUS_WORKER_STACK_BYTES: usize = 16 * 1024 * 1024;
/// Commits added to the scope selector per history page.
const SCOPE_SELECTOR_COMMIT_PAGE_SIZE: usize = 50;
/// Caps each page's first-parent walk when a workdir prefix filters commits,
/// so a subdirectory that history rarely touches cannot force a walk of the
/// whole history.
const SCOPE_SELECTOR_MAX_COMMITS_SCANNED_PER_PAGE: usize = 10 * SCOPE_SELECTOR_COMMIT_PAGE_SIZE;
/// Load the next page once the selection is this close to the last loaded row.
const SCOPE_SELECTOR_HISTORY_LOAD_AHEAD_ROWS: usize = 10;

// --- Core Structs ---

#[derive(Debug)]
struct ScopeSelector {
    options: Vec<ScopeSelectorOption>,
    selected: usize,
    history: Option<CommitHistoryPager>,
    load_failure: Option<ScopeLoadFailure>,
}

/// A picked scope whose review failed to load; the reopened selector shows
/// the message and keeps that scope selected.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ScopeLoadFailure {
    scope: ScopePreset,
    message: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ScopeSelectorOption {
    label: String,
    scope: ScopePreset,
    status: ScopeSelectorStatus,
    status_check: ScopeStatusCheck,
}

/// Background status work for one selector row. Rows are checked only while
/// visible.
#[derive(Debug, Clone, PartialEq, Eq)]
enum ScopeStatusCheck {
    NotNeeded,
    Needed { cache_key: String },
    Queued,
}

impl ScopeSelectorOption {
    fn from_scope_option(
        option: ScopeOption,
        status: ScopeSelectorStatus,
        status_check: ScopeStatusCheck,
    ) -> Self {
        Self {
            label: option.label,
            scope: option.scope,
            status,
            status_check,
        }
    }
}

/// Lazily pages HEAD's first-parent history into the scope selector.
#[derive(Debug)]
struct CommitHistoryPager {
    repo: gix::Repository,
    history: vcs::FirstParentHistory,
    workdir_prefix: Option<String>,
    state: CommitHistoryState,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum CommitHistoryState {
    More,
    End,
    Failed(String),
}

impl CommitHistoryPager {
    fn open(repo: gix::Repository, workdir_prefix: Option<String>) -> Self {
        let history = vcs::FirstParentHistory::from_head(&repo);
        let state = if history.is_exhausted() {
            CommitHistoryState::End
        } else {
            CommitHistoryState::More
        };

        Self {
            repo,
            history,
            workdir_prefix,
            state,
        }
    }

    fn has_more(&self) -> bool {
        self.state == CommitHistoryState::More
    }

    fn next_page(&mut self) -> Vec<vcs::CommitInfo> {
        if !self.has_more() {
            return Vec::new();
        }

        let Self {
            repo,
            history,
            workdir_prefix,
            state,
        } = self;
        let (commits, next_state) = collect_commit_page(
            || history.next_commit(repo),
            |commit| {
                commit_touches_workdir_prefix(
                    commit.id.as_str(),
                    workdir_prefix.as_deref(),
                    |revision| vcs::files_changed_in_revision_in_repo(repo, revision),
                )
            },
            SCOPE_SELECTOR_COMMIT_PAGE_SIZE,
            SCOPE_SELECTOR_MAX_COMMITS_SCANNED_PER_PAGE,
        );
        *state = match next_state {
            CommitHistoryState::More if history.is_exhausted() => CommitHistoryState::End,
            next_state => next_state,
        };

        commits
    }
}

/// Collects up to `page_size` relevant commits, consulting at most `scan_limit`
/// commits.
fn collect_commit_page<N, R>(
    mut next_commit: N,
    mut is_relevant: R,
    page_size: usize,
    scan_limit: usize,
) -> (Vec<vcs::CommitInfo>, CommitHistoryState)
where
    N: FnMut() -> Result<Option<vcs::CommitInfo>>,
    R: FnMut(&vcs::CommitInfo) -> bool,
{
    let mut page = Vec::new();

    for _ in 0..scan_limit {
        match next_commit() {
            Ok(Some(commit)) => {
                if is_relevant(&commit) {
                    page.push(commit);

                    if page.len() >= page_size {
                        break;
                    }
                }
            }
            Ok(None) => return (page, CommitHistoryState::End),
            Err(error) => return (page, CommitHistoryState::Failed(format!("{error:#}"))),
        }
    }

    (page, CommitHistoryState::More)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
enum ScopeSelectorStatus {
    Checking,
    Deferred,
    Pending {
        remaining_blocks: usize,
        total_blocks: usize,
    },
    Reviewed {
        total_blocks: usize,
    },
    Empty,
    Unavailable,
}

impl ScopeSelectorStatus {
    fn from_summary(summary: &ReviewSummary) -> Self {
        let remaining_blocks = summary
            .files
            .iter()
            .map(|file| file.blocks.len())
            .sum::<usize>();

        match (summary.total_blocks, remaining_blocks) {
            (0, _) => Self::Empty,
            (_, 0) => Self::Reviewed {
                total_blocks: summary.total_blocks,
            },
            (total_blocks, remaining_blocks) => Self::Pending {
                remaining_blocks,
                total_blocks,
            },
        }
    }

    fn is_cacheable(self) -> bool {
        matches!(
            self,
            Self::Pending { .. } | Self::Reviewed { .. } | Self::Empty
        )
    }

    fn label(self) -> String {
        match self {
            Self::Checking => "[checking...]".to_string(),
            Self::Deferred => "[select to scan]".to_string(),
            Self::Pending {
                remaining_blocks,
                total_blocks,
            } => format!("[{remaining_blocks}/{total_blocks} left]"),
            Self::Reviewed { .. } => "[reviewed]".to_string(),
            Self::Empty => "[no items]".to_string(),
            Self::Unavailable => "[unavailable]".to_string(),
        }
    }
}

struct LoadedScopeSelector {
    selector: ScopeSelector,
    status_poller: ScopeSelectorStatusPoller,
}

/// Everything besides the scope itself that identifies a cached selector
/// status.
#[derive(Debug, Clone, Default)]
struct ScopeStatusKeyContext {
    filters: BlockFilters,
    scan_options: crate::scanner::ScanOptions,
    workdir_prefix: Option<String>,
}

#[derive(Debug, Default)]
struct ScopeStatusQueue {
    jobs: VecDeque<ScopeSelectorStatusJob>,
    active_workers: usize,
}

type ScopeStatusLoader = dyn Fn(ScopePreset) -> ScopeSelectorStatus + Send + Sync;

#[derive(Debug, Clone)]
struct ScopeSelectorStatusJob {
    index: usize,
    scope: ScopePreset,
    cache_key: String,
}

#[derive(Debug, Clone)]
struct ScopeSelectorStatusUpdate {
    index: usize,
    status: ScopeSelectorStatus,
    cache_key: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
struct ReviewDatabaseFingerprint {
    size_bytes: u64,
    modified_unix_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct ReviewCoverageStatusCacheFile {
    format_version: u32,
    review_db_fingerprint: ReviewDatabaseFingerprint,
    entries: HashMap<String, ScopeSelectorStatus>,
    #[serde(default)]
    entry_updated_unix_ms: HashMap<String, u64>,
}

#[derive(Debug, Clone)]
enum ReviewCoverageStatusCacheStorage {
    Turso {
        backend: crate::store::turso::TursoStoreBackend,
        fingerprint: String,
    },
    JsonFile {
        path: PathBuf,
        fingerprint: ReviewDatabaseFingerprint,
    },
}

#[derive(Debug, Clone)]
struct ReviewCoverageStatusCacheStore {
    storage: ReviewCoverageStatusCacheStorage,
    /// Statuses computed against the current review database fingerprint; the
    /// only entries ever persisted.
    entries: HashMap<String, ScopeSelectorStatus>,
    entry_updated_unix_ms: HashMap<String, u64>,
    /// Statuses read from a cache written for an older review database. They
    /// seed the display until each row is re-checked, and are never written
    /// back.
    stale_entries: HashMap<String, ScopeSelectorStatus>,
    dirty: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CachedScopeStatus {
    /// Computed against the current review database.
    Current(ScopeSelectorStatus),
    /// Computed against an older review database; display only.
    Stale(ScopeSelectorStatus),
}

impl ReviewCoverageStatusCacheStore {
    fn load_for_overrides(store_overrides: &crate::store::StoreOverrides) -> Option<Self> {
        let store = FileStore::open_readonly_with_overrides(store_overrides).ok()?;
        Self::open_for_store(&store).ok()
    }

    fn open_for_store(store: &FileStore) -> Result<Self> {
        match store.turso_backend() {
            Some(backend) => {
                let fingerprint = store.review_database_fingerprint()?.canonical_key();
                let stored_rows = backend.read_coverage_status_entries()?;
                let mut entries = HashMap::new();
                let mut entry_updated_unix_ms = HashMap::new();
                let mut stale_entries = HashMap::new();

                for row in stored_rows {
                    let Ok(status) = serde_json::from_str::<ScopeSelectorStatus>(&row.status_json)
                    else {
                        continue;
                    };

                    if row.review_db_fingerprint == fingerprint {
                        entries.insert(row.cache_key.clone(), status);
                        entry_updated_unix_ms.insert(row.cache_key, row.updated_unix_ms);
                    } else {
                        stale_entries.insert(row.cache_key, status);
                    }
                }

                let mut cache = Self {
                    storage: ReviewCoverageStatusCacheStorage::Turso {
                        backend: backend.clone(),
                        fingerprint,
                    },
                    entries,
                    entry_updated_unix_ms,
                    stale_entries,
                    dirty: false,
                };

                if cache.prune_to_bound() {
                    cache.dirty = true;
                    cache.flush();
                }

                Ok(cache)
            }
            None => Ok(Self::open(
                store.trueflow_dir().join(REVIEW_COVERAGE_STATUS_CACHE_FILE),
                review_database_fingerprint(&store.db_path()),
            )),
        }
    }

    fn open(path: PathBuf, fingerprint: ReviewDatabaseFingerprint) -> Self {
        let cache = read_review_coverage_status_cache_file(&path);
        let (entries, entry_updated_unix_ms, stale_entries) = match cache {
            Some(cache) if cache.review_db_fingerprint == fingerprint => {
                (cache.entries, cache.entry_updated_unix_ms, HashMap::new())
            }
            Some(cache) => (HashMap::new(), HashMap::new(), cache.entries),
            None => (HashMap::new(), HashMap::new(), HashMap::new()),
        };
        let mut store = Self {
            storage: ReviewCoverageStatusCacheStorage::JsonFile { path, fingerprint },
            entries,
            entry_updated_unix_ms,
            stale_entries,
            dirty: false,
        };

        if store.prune_to_bound() {
            store.dirty = true;
            store.flush();
        }

        store
    }

    fn cached_status(&self, cache_key: &str) -> Option<CachedScopeStatus> {
        let cacheable = |status: &&ScopeSelectorStatus| status.is_cacheable();

        self.entries
            .get(cache_key)
            .filter(cacheable)
            .map(|status| CachedScopeStatus::Current(*status))
            .or_else(|| {
                self.stale_entries
                    .get(cache_key)
                    .filter(cacheable)
                    .map(|status| CachedScopeStatus::Stale(*status))
            })
    }

    fn record(&mut self, cache_key: &str, status: ScopeSelectorStatus) {
        if !status.is_cacheable() {
            return;
        }

        self.stale_entries.remove(cache_key);
        self.entries.insert(cache_key.to_string(), status);
        // A new timestamp is always a change: it keeps recently checked rows
        // ahead of eviction and stamps the current review database fingerprint.
        self.entry_updated_unix_ms
            .insert(cache_key.to_string(), current_unix_ms());
        self.dirty = true;
    }

    fn prune_to_bound(&mut self) -> bool {
        self.entry_updated_unix_ms
            .retain(|key, _| self.entries.contains_key(key));

        if self.entries.len() <= REVIEW_COVERAGE_STATUS_CACHE_MAX_ENTRIES {
            return false;
        }

        let mut ordered_keys = self.entries.keys().cloned().collect::<Vec<_>>();
        ordered_keys.sort_by(|left, right| {
            self.entry_updated_unix_ms
                .get(left)
                .copied()
                .unwrap_or_default()
                .cmp(
                    &self
                        .entry_updated_unix_ms
                        .get(right)
                        .copied()
                        .unwrap_or_default(),
                )
                .then_with(|| left.cmp(right))
        });

        let remove_count = self
            .entries
            .len()
            .saturating_sub(REVIEW_COVERAGE_STATUS_CACHE_MAX_ENTRIES);

        for key in ordered_keys.into_iter().take(remove_count) {
            self.entries.remove(&key);
            self.entry_updated_unix_ms.remove(&key);
        }

        true
    }

    fn flush(&mut self) {
        if !self.dirty {
            return;
        }

        self.prune_to_bound();

        match &self.storage {
            ReviewCoverageStatusCacheStorage::Turso {
                backend,
                fingerprint,
            } => {
                let mut rows = Vec::with_capacity(self.entries.len());

                for (cache_key, status) in &self.entries {
                    let Ok(status_json) = serde_json::to_string(status) else {
                        return;
                    };

                    let updated_unix_ms = self
                        .entry_updated_unix_ms
                        .get(cache_key)
                        .copied()
                        .unwrap_or_default();
                    rows.push(crate::store::turso::TursoCoverageStatusEntry {
                        cache_key: cache_key.clone(),
                        review_db_fingerprint: fingerprint.clone(),
                        status_json,
                        updated_unix_ms,
                    });
                }

                if backend.replace_coverage_status_entries(&rows).is_ok() {
                    self.dirty = false;
                }
            }
            ReviewCoverageStatusCacheStorage::JsonFile { path, fingerprint } => {
                if let Some(parent) = path.parent()
                    && fs::create_dir_all(parent).is_err()
                {
                    return;
                }

                let cache = ReviewCoverageStatusCacheFile {
                    format_version: REVIEW_COVERAGE_STATUS_CACHE_FORMAT_VERSION,
                    review_db_fingerprint: *fingerprint,
                    entries: self.entries.clone(),
                    entry_updated_unix_ms: self.entry_updated_unix_ms.clone(),
                };

                let Ok(contents) = serde_json::to_string_pretty(&cache) else {
                    return;
                };

                if fs::write(path, format!("{contents}\n")).is_ok() {
                    self.dirty = false;
                }
            }
        }
    }
}

/// Computes selector row statuses in the background, but only for rows the user
/// can see. Workers are spawned on demand and retire when the queue drains.
struct ScopeSelectorStatusPoller {
    receiver: mpsc::Receiver<ScopeSelectorStatusUpdate>,
    sender: mpsc::Sender<ScopeSelectorStatusUpdate>,
    queue: Arc<Mutex<ScopeStatusQueue>>,
    load_status: Arc<ScopeStatusLoader>,
    key_context: ScopeStatusKeyContext,
    /// Queued plus in-flight jobs whose updates have not been applied yet.
    pending_jobs: usize,
    cache: Option<ReviewCoverageStatusCacheStore>,
    cancelled: Arc<AtomicBool>,
}

impl ScopeSelectorStatusPoller {
    fn for_review(
        key_context: ScopeStatusKeyContext,
        store_overrides: crate::store::StoreOverrides,
        cache: Option<ReviewCoverageStatusCacheStore>,
    ) -> Self {
        let filters = key_context.filters.clone();
        let scan_options = key_context.scan_options.clone();

        Self::new(
            key_context,
            cache,
            move |scope| match load_review_summary_with_overrides(
                &scope,
                &filters,
                &scan_options,
                &store_overrides,
            ) {
                Ok(summary) => ScopeSelectorStatus::from_summary(&summary),
                Err(_) => ScopeSelectorStatus::Unavailable,
            },
        )
    }

    fn new<L>(
        key_context: ScopeStatusKeyContext,
        cache: Option<ReviewCoverageStatusCacheStore>,
        load_status: L,
    ) -> Self
    where
        L: Fn(ScopePreset) -> ScopeSelectorStatus + Send + Sync + 'static,
    {
        let (sender, receiver) = mpsc::channel();

        Self {
            receiver,
            sender,
            queue: Arc::new(Mutex::new(ScopeStatusQueue::default())),
            load_status: Arc::new(load_status),
            key_context,
            pending_jobs: 0,
            cache,
            cancelled: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Builds a selector row, seeding its status from the cache and recording
    /// whether it still needs a background check once visible.
    fn selector_option(&self, option: ScopeOption) -> ScopeSelectorOption {
        if matches!(option.scope, ScopePreset::All) {
            return ScopeSelectorOption::from_scope_option(
                option,
                ScopeSelectorStatus::Deferred,
                ScopeStatusCheck::NotNeeded,
            );
        }

        let cache_key = review_coverage_status_cache_key(
            &option.scope,
            &self.key_context.filters,
            &self.key_context.scan_options,
            self.key_context.workdir_prefix.as_deref(),
        );
        let cached_status = self
            .cache
            .as_ref()
            .and_then(|cache| cache.cached_status(&cache_key));
        let (status, should_refresh) = match cached_status {
            Some(CachedScopeStatus::Current(status)) => (
                status,
                scope_selector_status_should_refresh_when_cached(&option.scope),
            ),
            Some(CachedScopeStatus::Stale(status)) => (status, true),
            None => (ScopeSelectorStatus::Checking, true),
        };
        let status_check = if should_refresh {
            ScopeStatusCheck::Needed { cache_key }
        } else {
            ScopeStatusCheck::NotNeeded
        };

        ScopeSelectorOption::from_scope_option(option, status, status_check)
    }

    /// Restricts queued checks to `visible` rows, top to bottom. Rows that
    /// scrolled out of view before a worker started them go back to needing a
    /// check.
    fn sync_visible(&mut self, selector: &mut ScopeSelector, visible: std::ops::Range<usize>) {
        let visible =
            visible.start.min(selector.options.len())..visible.end.min(selector.options.len());
        let mut queue = lock_scope_status_queue(&self.queue);
        let mut dequeued = Vec::new();
        queue.jobs.retain(|job| {
            let keep = visible.contains(&job.index);

            if !keep {
                dequeued.push((job.index, job.cache_key.clone()));
            }

            keep
        });

        for (index, cache_key) in dequeued {
            self.pending_jobs = self.pending_jobs.saturating_sub(1);
            selector.options[index].status_check = ScopeStatusCheck::Needed { cache_key };
        }

        for index in visible {
            let option = &mut selector.options[index];

            let ScopeStatusCheck::Needed { cache_key } =
                std::mem::replace(&mut option.status_check, ScopeStatusCheck::Queued)
            else {
                continue;
            };

            queue.jobs.push_back(ScopeSelectorStatusJob {
                index,
                scope: option.scope.clone(),
                cache_key,
            });
            self.pending_jobs += 1;
        }

        let workers_wanted = SCOPE_SELECTOR_STATUS_WORKER_COUNT.min(queue.jobs.len());

        while queue.active_workers < workers_wanted {
            queue.active_workers += 1;

            if self.spawn_worker().is_err() {
                // Without a worker, no queued row would ever leave `Checking`.
                queue.active_workers -= 1;

                if queue.active_workers == 0 {
                    for job in queue.jobs.drain(..) {
                        self.pending_jobs = self.pending_jobs.saturating_sub(1);
                        let option = &mut selector.options[job.index];
                        option.status = ScopeSelectorStatus::Unavailable;
                        option.status_check = ScopeStatusCheck::NotNeeded;
                    }
                }

                break;
            }
        }
    }

    fn spawn_worker(&self) -> std::io::Result<()> {
        let queue = Arc::clone(&self.queue);
        let load_status = Arc::clone(&self.load_status);
        let sender = self.sender.clone();
        let cancelled = Arc::clone(&self.cancelled);

        thread::Builder::new()
            .name("trueflow-scope-selector-status".to_string())
            .stack_size(SCOPE_SELECTOR_STATUS_WORKER_STACK_BYTES)
            .spawn(move || run_scope_status_worker(&queue, &*load_status, &sender, &cancelled))
            .map(drop)
    }

    fn cancel(&self) {
        self.cancelled.store(true, Ordering::Relaxed);
    }

    fn has_pending_jobs(&self) -> bool {
        self.pending_jobs > 0
    }

    fn apply_update(&mut self, selector: &mut ScopeSelector, update: &ScopeSelectorStatusUpdate) {
        self.pending_jobs = self.pending_jobs.saturating_sub(1);

        if let Some(option) = selector.options.get_mut(update.index) {
            option.status = update.status;
            option.status_check = ScopeStatusCheck::NotNeeded;
        }

        if let Some(cache) = self.cache.as_mut() {
            cache.record(&update.cache_key, update.status);
        }
    }

    fn flush_cache_after_update(&mut self, updated: bool) {
        if updated && let Some(cache) = self.cache.as_mut() {
            cache.flush();
        }
    }

    fn drain_updates(&mut self, selector: &mut ScopeSelector) -> bool {
        let mut updated = false;

        // The poller owns a sender, so the channel never disconnects while it
        // lives.
        while let Ok(update) = self.receiver.try_recv() {
            self.apply_update(selector, &update);
            updated = true;
        }

        self.flush_cache_after_update(updated);
        updated
    }

    #[cfg(test)]
    fn wait_for_update(&mut self, selector: &mut ScopeSelector, timeout: Duration) -> bool {
        let updated = match self.receiver.recv_timeout(timeout) {
            Ok(update) => {
                self.apply_update(selector, &update);
                true
            }
            Err(_) => false,
        };
        let drained = self.drain_updates(selector);
        let updated = updated || drained;
        self.flush_cache_after_update(updated);
        updated
    }
}

fn lock_scope_status_queue(
    queue: &Mutex<ScopeStatusQueue>,
) -> std::sync::MutexGuard<'_, ScopeStatusQueue> {
    queue
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn run_scope_status_worker(
    queue: &Mutex<ScopeStatusQueue>,
    load_status: &ScopeStatusLoader,
    sender: &mpsc::Sender<ScopeSelectorStatusUpdate>,
    cancelled: &AtomicBool,
) {
    loop {
        let job = {
            let mut queue = lock_scope_status_queue(queue);

            // Retire under the same lock that observed the empty queue, so a
            // concurrent `sync_visible` either sees this worker active or
            // spawns a replacement.
            match queue.jobs.pop_front() {
                Some(job) if !cancelled.load(Ordering::Relaxed) => job,
                _ => {
                    queue.active_workers -= 1;
                    return;
                }
            }
        };

        let status =
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| load_status(job.scope)))
                .unwrap_or(ScopeSelectorStatus::Unavailable);
        let update = ScopeSelectorStatusUpdate {
            index: job.index,
            status,
            cache_key: job.cache_key,
        };

        if cancelled.load(Ordering::Relaxed) || sender.send(update).is_err() {
            lock_scope_status_queue(queue).active_workers -= 1;
            return;
        }
    }
}

impl Drop for ScopeSelectorStatusPoller {
    fn drop(&mut self) {
        self.cancel();
    }
}

#[cfg(test)]
fn load_review_coverage_status_cache_file(
    path: &Path,
    fingerprint: ReviewDatabaseFingerprint,
) -> Option<ReviewCoverageStatusCacheFile> {
    let cache = read_review_coverage_status_cache_file(path)?;

    if cache.review_db_fingerprint != fingerprint {
        return None;
    }

    Some(cache)
}

fn read_review_coverage_status_cache_file(path: &Path) -> Option<ReviewCoverageStatusCacheFile> {
    let contents = fs::read_to_string(path).ok()?;
    let cache = serde_json::from_str::<ReviewCoverageStatusCacheFile>(&contents).ok()?;

    if cache.format_version != REVIEW_COVERAGE_STATUS_CACHE_FORMAT_VERSION {
        return None;
    }

    Some(cache)
}

fn review_database_fingerprint(path: &Path) -> ReviewDatabaseFingerprint {
    let Ok(metadata) = fs::metadata(path) else {
        return ReviewDatabaseFingerprint::default();
    };

    ReviewDatabaseFingerprint {
        size_bytes: metadata.len(),
        modified_unix_ms: metadata
            .modified()
            .ok()
            .and_then(system_time_to_unix_ms)
            .unwrap_or_default(),
    }
}

fn system_time_to_unix_ms(time: SystemTime) -> Option<u64> {
    time.duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|duration| u64::try_from(duration.as_millis()).ok())
}

fn current_unix_ms() -> u64 {
    system_time_to_unix_ms(SystemTime::now()).unwrap_or_default()
}

fn review_coverage_status_cache_key(
    scope: &ScopePreset,
    filters: &BlockFilters,
    scan_options: &crate::scanner::ScanOptions,
    workdir_prefix: Option<&str>,
) -> String {
    let scope_key = match scope {
        ScopePreset::All => "all".to_string(),
        ScopePreset::MainDiff => "main-diff".to_string(),
        ScopePreset::DirtyWorktree => "dirty-worktree".to_string(),
        ScopePreset::Commit { id, .. } => format!("commit:{id}"),
        ScopePreset::RevisionRange { start, end } => format!("revision-range:{start}..{end}"),
    };
    // The key is persisted, so it is built from ordered data only. Of the
    // scan options, only the ignore rules change scan results.
    let fingerprint_input = serde_json::Value::Array(vec![
        filters.cache_key().into(),
        scan_options.ignore_names.as_slice().into(),
        scan_options.ignore_globs.as_slice().into(),
        scan_options
            .ignore_path_prefixes
            .iter()
            .map(RepoPath::as_str)
            .collect(),
        workdir_prefix.into(),
    ]);
    let fingerprint = hash_str(&fingerprint_input.to_string());

    format!("{scope_key}:{fingerprint}")
}

fn scope_selector_status_should_refresh_when_cached(scope: &ScopePreset) -> bool {
    matches!(
        scope,
        ScopePreset::MainDiff | ScopePreset::DirtyWorktree | ScopePreset::RevisionRange { .. }
    )
}

impl ScopeSelector {
    fn new(options: Vec<ScopeSelectorOption>) -> Self {
        let selected = options
            .iter()
            .position(|option| matches!(option.scope, ScopePreset::MainDiff))
            .unwrap_or(0);

        Self {
            options,
            selected,
            history: None,
            load_failure: None,
        }
    }

    fn with_history(mut self, history: Option<CommitHistoryPager>) -> Self {
        self.history = history;
        self
    }

    fn with_load_failure(mut self, failure: Option<ScopeLoadFailure>) -> Self {
        if let Some(index) = failure.as_ref().and_then(|failure| {
            self.options
                .iter()
                .position(|option| option.scope == failure.scope)
        }) {
            self.selected = index;
        }

        self.load_failure = failure;
        self
    }

    fn move_next(&mut self) {
        if self.options.is_empty() {
            return;
        }

        self.selected = (self.selected + 1).min(self.options.len() - 1);
    }

    fn move_prev(&mut self) {
        if self.options.is_empty() {
            return;
        }

        self.selected = self.selected.saturating_sub(1);
    }

    fn selected_scope(&self) -> Option<ScopePreset> {
        self.options
            .get(self.selected)
            .map(|option| option.scope.clone())
    }

    fn history_state(&self) -> Option<&CommitHistoryState> {
        self.history.as_ref().map(|history| &history.state)
    }

    /// Appends the next page of older commits once the selection nears the last
    /// row.
    fn load_more_history_if_near_end(&mut self, poller: &ScopeSelectorStatusPoller) {
        let near_end = self.selected + SCOPE_SELECTOR_HISTORY_LOAD_AHEAD_ROWS >= self.options.len();

        let Some(history) = self.history.as_mut().filter(|history| history.has_more()) else {
            return;
        };

        if !near_end {
            return;
        }

        let commits = history.next_page();
        self.options.extend(
            commits
                .iter()
                .map(|commit| poller.selector_option(commit_scope_option(commit))),
        );
    }
}

enum ScopeSelection {
    Quit,
    Selected {
        scope: ScopePreset,
        pass: ReviewPass,
    },
}

/// Runs the scope selector until a picked scope loads. A scope whose review
/// fails to load (for example, "diff vs main" without a main branch) reopens
/// the selector with the failure shown instead of ending the session.
fn select_loaded_scope<S, L, R>(mut select: S, mut load: L) -> Result<Option<R>>
where
    S: FnMut(Option<ScopeLoadFailure>) -> Result<ScopeSelection>,
    L: FnMut(&ScopePreset, ReviewPass) -> Result<R>,
{
    let mut failure = None;

    loop {
        match select(failure.take())? {
            ScopeSelection::Quit => return Ok(None),
            ScopeSelection::Selected { scope, pass } => match load(&scope, pass) {
                Ok(loaded) => return Ok(Some(loaded)),
                Err(error) => {
                    failure = Some(ScopeLoadFailure {
                        message: format!(
                            "{} unavailable: {}",
                            scope.label(),
                            single_line_error(&error)
                        ),
                        scope,
                    });
                }
            },
        }
    }
}

fn collect_launch_review(
    launch: &QueuedLaunch,
    filters: &BlockFilters,
    scan_options: &crate::scanner::ScanOptions,
    store_overrides: &crate::store::StoreOverrides,
) -> Result<CollectedReview> {
    let query = resolve_review_request(
        launch.request.request.clone(),
        filters.clone(),
        scan_options.clone(),
    )?;

    collect_review_with_overrides(&query, store_overrides)
}

/// Formats an error chain on one line for single-row status displays.
fn single_line_error(error: &anyhow::Error) -> String {
    format!("{error:#}")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

enum AppExit {
    Quit,
    ReviewSomethingElse,
    /// Reload the same scope and walk every pending block after a focused pass.
    ContinueFullReview,
    /// Reload the same scope and pick the next focused pass from what is left.
    NextFocusedPass,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RecapAction {
    Exit,
    ReviewSomethingElse,
    ContinueFullReview,
    NextFocusedPass,
}

#[derive(Debug, Clone)]
struct CliReviewRequest {
    request: ReviewRequest,
    scope: ScopePreset,
    scope_label: String,
    initial_view_mode: ViewMode,
}

impl CliReviewRequest {
    fn for_scope(scope: ScopePreset) -> Result<Self> {
        Ok(Self {
            request: scope.to_review_request()?,
            scope_label: scope.label(),
            scope,
            initial_view_mode: ViewMode::Diff,
        })
    }
}

/// A reloadable launch: what to collect and which pass to walk.
#[derive(Debug, Clone)]
struct QueuedLaunch {
    request: CliReviewRequest,
    pass: ReviewPass,
}

// --- Application Logic ---

#[derive(Debug, Clone, PartialEq, Eq)]
enum PendingAction {
    Single {
        node_id: TreeNodeId,
        verdict: Verdict,
        note: Option<String>,
    },
    Batch {
        node_id: TreeNodeId,
        verdict: Verdict,
        note: Option<String>,
    },
}

impl PendingAction {
    fn from_node(tree: &Tree, id: TreeNodeId, verdict: Verdict) -> Self {
        match tree.node(id).kind {
            TreeNodeKind::Block if !tree.is_container_block(id) => Self::Single {
                node_id: id,
                verdict,
                note: None,
            },
            _ => Self::Batch {
                node_id: id,
                verdict,
                note: None,
            },
        }
    }

    fn node_id(&self) -> TreeNodeId {
        match self {
            PendingAction::Single { node_id, .. } | PendingAction::Batch { node_id, .. } => {
                *node_id
            }
        }
    }

    fn with_note(&self, note: String) -> Self {
        match self {
            PendingAction::Single {
                node_id, verdict, ..
            } => PendingAction::Single {
                node_id: *node_id,
                verdict: verdict.clone(),
                note: Some(note),
            },
            PendingAction::Batch {
                node_id, verdict, ..
            } => PendingAction::Batch {
                node_id: *node_id,
                verdict: verdict.clone(),
                note: Some(note),
            },
        }
    }

    fn verdict_label(&self) -> &'static str {
        match self {
            PendingAction::Single { verdict, .. } | PendingAction::Batch { verdict, .. } => {
                match verdict {
                    Verdict::Comment => "note",
                    _ => verdict.as_str(),
                }
            }
        }
    }

    fn comment_note(&self) -> Option<&str> {
        match self {
            PendingAction::Single { verdict, note, .. }
            | PendingAction::Batch { verdict, note, .. } => match verdict {
                Verdict::Comment => note.as_deref(),
                _ => None,
            },
        }
    }
}

#[derive(PartialEq, Default)]
enum InputMode {
    #[default]
    Normal,
    Editing {
        action: PendingAction,
    },
    ConfirmBatch {
        action: PendingAction,
        count: usize,
    },
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct InputCursor {
    offset: usize,
    goal_column: Option<usize>,
}

impl InputCursor {
    fn clamped_to_buffer(self, content: &str) -> Self {
        Self {
            offset: clamp_cursor_offset_to_char_boundary(content, self.offset),
            goal_column: self.goal_column,
        }
    }

    fn reset(&mut self) {
        self.offset = 0;
        self.goal_column = None;
    }

    fn clear_goal_column(&mut self) {
        self.goal_column = None;
    }
}

struct AppState {
    review_scope: ScopePreset,
    navigator: ReviewNavigator,
    review_order: ReviewOrder,
    total_blocks: usize,
    initial_remaining_blocks: usize,
    remaining_blocks: usize,
    reviewable_nodes: HashSet<TreeNodeId>,
    commented_nodes: HashSet<TreeNodeId>,
    skipped_nodes: HashSet<TreeNodeId>,
    diff_block_sides: HashMap<TreeNodeId, DiffBlockSides>,
    file_change_kinds: HashMap<TreeNodeId, FileChangeKind>,
    block_change_kinds: HashMap<TreeNodeId, BlockChangeKind>,
    session_recap: SessionRecap,
    scope_label: String,
    input_mode: InputMode,
    input_buffer: String,
    input_cursor: InputCursor,
    input_draft: Option<String>,
    editing_validation: Option<EditingValidation>,
    /// Why the last review save failed; shown until the next key press.
    action_error: Option<String>,
    confirm_batch: BatchConfirmPolicy,
    repo_name: String,
    repo_root: Option<PathBuf>,
    /// `Err` holds a one-line read failure, cached so it is shown instead of
    /// retried each frame.
    file_cache: HashMap<PathBuf, Result<Arc<[String]>, Arc<str>>>,
    root_cursor: Option<TreeNodeId>,
    focus_block: Option<TreeNodeId>,
    pending_focus_scroll: bool,
    scroll_offset: u16,
    content_height: u16,
    viewport_height: u16,
    code_rect: Rect,
    rendered_comment_capture: Option<RenderedCommentCapture>,
    view_mode: ViewMode,
    block_diff_focus_mode: vcs::BlockDiffFocusMode,
    diff_line_numbers: TuiDiffLineNumbers,
    keybinds: TuiKeybindsConfig,
    /// `Err` holds a one-line load failure, cached so it is shown instead of
    /// retried each frame.
    file_diff_cache: HashMap<PathBuf, Result<vcs::FileDiff, Arc<str>>>,
    content_frame_cache: ContentFrameCache,
    highlighted_line_cache: HashMap<HighlightLineCacheKey, Vec<HighlightToken>>,
    speed_read: SpeedReadController,
    ai: TuiAiState,
    onboarding: Option<OnboardingState>,
}

/// A fixed queue of selected cards: an onboarding/focus plan or a focused pass.
struct OnboardingState {
    title: String,
    description: String,
    cards: Vec<crate::onboarding::OnboardingCard>,
    finished: bool,
    purpose: CardQueuePurpose,
    details_scroll: Option<u16>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CardQueuePurpose {
    /// A portable `onboard`/`focus` plan pinned to captured source.
    Plan(crate::onboarding::ReviewPurpose),
    /// A focused pass over the scope's pending blocks; the rest stay pending.
    /// `remainder` counts pending blocks outside the pass;
    /// `unpicked_candidates` counts those a later pass could pick (not
    /// commented, not covering).
    FocusedPass {
        remainder: usize,
        unpicked_candidates: usize,
    },
}

impl CardQueuePurpose {
    const fn label(self) -> &'static str {
        match self {
            Self::Plan(purpose) => purpose.label(),
            Self::FocusedPass { .. } => "Focused pass",
        }
    }

    /// Plans are pinned to captured source; passes keep the scope's diff/source
    /// toggle.
    const fn allows_view_toggle(self) -> bool {
        matches!(self, Self::FocusedPass { .. })
    }
}

/// What a finished focused pass can continue into.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PassContinuation {
    /// Every pending block of the scope was part of the pass.
    Nothing,
    /// Pending blocks remain, but none a pass would pick.
    FullReview,
    /// Pending blocks remain and another pass may pick some of them.
    FullReviewOrNextPass,
}

/// What the current session's finished queue can continue into; `None` for
/// portable plans, which have no scope to continue. Another pass is offered
/// only when it could pick something: a candidate the pass left out, or a
/// card that was skipped rather than approved or commented.
fn pass_continuation(state: &AppState) -> Option<PassContinuation> {
    let queue = state.onboarding.as_ref()?;
    let skipped_card = || {
        queue.cards.iter().any(|card| {
            state.reviewable_nodes.contains(&card.node_id)
                && !state.commented_nodes.contains(&card.node_id)
        })
    };

    match queue.purpose {
        CardQueuePurpose::Plan(_) => None,
        CardQueuePurpose::FocusedPass { remainder: 0, .. } => Some(PassContinuation::Nothing),
        CardQueuePurpose::FocusedPass { .. } if queue.cards.is_empty() => {
            Some(PassContinuation::FullReview)
        }
        CardQueuePurpose::FocusedPass {
            unpicked_candidates,
            ..
        } if unpicked_candidates > 0 || skipped_card() => {
            Some(PassContinuation::FullReviewOrNextPass)
        }
        CardQueuePurpose::FocusedPass { .. } => Some(PassContinuation::FullReview),
    }
}

const MOUSE_WHEEL_SCROLL_LINES: u16 = 3;
const DISPLAY_TAB_WIDTH: usize = 8;
const CONTENT_GUTTER_SPACING: &str = "       ";

struct ReviewStateBuildOptions {
    confirm_batch: BatchConfirmPolicy,
    block_diff_focus_mode: vcs::BlockDiffFocusMode,
    diff_line_numbers: TuiDiffLineNumbers,
    keybinds: TuiKeybindsConfig,
    scope_label: String,
    initial_view_mode: ViewMode,
    speed_read_config: TuiSpeedReadConfig,
    speed_read_defaults: SpeedReadDefaultsWriter,
    ai: TuiAiState,
}

struct TuiAiState {
    mode: AiMode,
    availability: Option<AiAvailability>,
    review_set: Option<AiReviewSetContext>,
    max_context_lines: usize,
    cache_enabled: bool,
    review_plan_provider: Option<Arc<dyn AiReviewPlanProvider>>,
    suggestion_provider: Option<Arc<dyn AiSuggestionProvider>>,
    priority_prefix: Vec<TreeNodeId>,
    cache: HashMap<AiSuggestionKey, AiSuggestion>,
    pending: Option<PendingAiSuggestion>,
    status: TuiAiStatus,
}

struct PendingAiSuggestion {
    key: AiSuggestionKey,
    receiver: mpsc::Receiver<AiSuggestionWorkerResult>,
    /// Replacing or dropping the pending entry kills its provider process.
    _cancel_on_drop: crate::ai::AiCancellationGuard,
    next_frame_at: Instant,
}

impl PendingAiSuggestion {
    fn new(
        key: AiSuggestionKey,
        receiver: mpsc::Receiver<AiSuggestionWorkerResult>,
        cancel_on_drop: crate::ai::AiCancellationGuard,
        now: Instant,
    ) -> Self {
        Self {
            key,
            receiver,
            _cancel_on_drop: cancel_on_drop,
            next_frame_at: now + AI_LOADING_FRAME_INTERVAL,
        }
    }
}

struct AiSuggestionWorkerResult {
    key: AiSuggestionKey,
    result: std::result::Result<AiSuggestion, String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum TuiAiStatus {
    Availability,
    Loading {
        key: AiSuggestionKey,
        frame: usize,
    },
    Suggestion {
        key: AiSuggestionKey,
        suggestion: AiSuggestion,
    },
    Error {
        key: AiSuggestionKey,
        message: String,
    },
}

impl TuiAiState {
    #[cfg(any(test, feature = "tui-test-support"))]
    fn empty() -> Self {
        Self::for_mode(AiMode::Off, None, 80, true)
    }

    #[cfg(test)]
    fn from_availability(
        availability: AiAvailability,
        max_context_lines: usize,
        cache_enabled: bool,
    ) -> Self {
        Self::for_mode(
            AiMode::BlockHints,
            Some(availability),
            max_context_lines,
            cache_enabled,
        )
    }

    fn for_mode(
        mode: AiMode,
        availability: Option<AiAvailability>,
        max_context_lines: usize,
        cache_enabled: bool,
    ) -> Self {
        Self {
            mode,
            availability,
            review_set: None,
            max_context_lines,
            cache_enabled,
            review_plan_provider: None,
            suggestion_provider: None,
            priority_prefix: Vec::new(),
            cache: HashMap::new(),
            pending: None,
            status: TuiAiStatus::Availability,
        }
    }

    fn hint_line_text(&self) -> Option<String> {
        if !self.mode.block_hints_enabled() {
            return None;
        }

        match &self.status {
            TuiAiStatus::Availability => self.availability.as_ref().map(|availability| {
                if self.suggestion_provider.is_none()
                    && let AiAvailability::Ready { provider, .. } = availability
                    && !matches!(provider, AiProvider::ClaudeCli | AiProvider::CodexCli)
                {
                    return format!(
                        "Suggestion unavailable ({} direct API suggestions not implemented; set provider = \"claude_cli\" or \"codex_cli\")",
                        provider.label()
                    );
                }

                availability.modeline_text()
            }),
            TuiAiStatus::Loading { frame, .. } => Some(ai_loading_hint_text(*frame).to_string()),
            TuiAiStatus::Suggestion { suggestion, .. } => {
                suggestion.visible_sentence().map(str::to_string)
            }
            TuiAiStatus::Error { message, .. } => Some(format!("Suggestion error ({message})")),
        }
    }

    fn current_suggestion_sentence(&self) -> Option<&str> {
        if !self.mode.block_hints_enabled() {
            return None;
        }

        let TuiAiStatus::Suggestion { suggestion, .. } = &self.status else {
            return None;
        };

        suggestion.proposed_change_sentence()
    }

    fn ai_poll_deadline(&self) -> Option<Instant> {
        self.pending.as_ref().map(|pending| pending.next_frame_at)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum KeybindAction {
    Up,
    Down,
    Prev,
    Next,
    Parent,
    Child,
    Approve,
    Note,
    ToggleView,
    SpeedRead,
    Root,
    Quit,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EditingValidation {
    NoteRequired,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct SessionRecap {
    approved_blocks: usize,
    rejected_blocks: usize,
    comments: usize,
    blocks_touched: usize,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct ActionImpact {
    affected_blocks: usize,
    removed_reviewable: usize,
}

impl SessionRecap {
    fn has_activity(self) -> bool {
        self.approved_blocks > 0 || self.rejected_blocks > 0 || self.comments > 0
    }

    fn record_action(&mut self, verdict: &Verdict, impact: ActionImpact) {
        self.blocks_touched = self.blocks_touched.saturating_add(impact.affected_blocks);

        match verdict {
            Verdict::Approved => {
                self.approved_blocks = self
                    .approved_blocks
                    .saturating_add(impact.removed_reviewable);
            }
            Verdict::Rejected => {
                self.rejected_blocks = self
                    .rejected_blocks
                    .saturating_add(impact.removed_reviewable);
            }
            Verdict::Comment => {
                self.comments = self.comments.saturating_add(1);
            }
        }
    }
}

#[derive(Default, Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum ViewMode {
    Source,
    #[default]
    Diff,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum UiMode {
    Navigation,
    DiffReview,
    SourceReview,
    SpeedRead,
    Recap,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HeaderChangeKind {
    File(FileChangeKind),
    Block(BlockChangeKind),
    Unknown,
}

impl HeaderChangeKind {
    fn label(self) -> &'static str {
        match self {
            HeaderChangeKind::File(FileChangeKind::Added) => "File Added",
            HeaderChangeKind::File(FileChangeKind::Deleted) => "File Deleted",
            HeaderChangeKind::File(FileChangeKind::Changed) => "File Changed",
            HeaderChangeKind::Block(BlockChangeKind::Added) => "Block Added",
            HeaderChangeKind::Block(BlockChangeKind::Deleted) => "Block Deleted",
            HeaderChangeKind::Block(BlockChangeKind::Changed) => "Block Changed",
            HeaderChangeKind::Unknown => "Unknown Change",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct ContentFrameCacheKey {
    node_id: TreeNodeId,
    focus_block: Option<TreeNodeId>,
    variant: ContentFrameCacheVariant,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum ContentFrameCacheVariant {
    FileDiff {
        code_width: u16,
    },
    FileSource {
        code_width: u16,
    },
    BlockDiff {
        focus_mode: vcs::BlockDiffFocusMode,
        code_width: u16,
    },
    BlockSource {
        code_width: u16,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum CommentAnchorRowCapture {
    SourceLine { line_index: usize },
    DiffRow { row: DiffCommentAnchorRow },
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct CommentContextRow {
    scope_line_index: usize,
    text: String,
    display_row_range: std::ops::Range<usize>,
    anchor: CommentAnchorRowCapture,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum CommentPresentation {
    FullBlock,
    Scoped {
        scope: crate::store::CommentScope,
        context: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct RenderedCommentCapture {
    node_id: TreeNodeId,
    presentation: CommentPresentation,
    anchor: CommentAnchorSelection,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum CommentAnchorSelection {
    Source { start_line: u32, end_line: u32 },
    Diff { rows: Vec<DiffCommentAnchorRow> },
}

const CONTENT_FRAME_CACHE_MAX_ENTRIES: usize = 16;

struct ContentFrameCache {
    entries: HashMap<ContentFrameCacheKey, (u64, Arc<BuiltContent>)>,
    next_access: u64,
    max_entries: usize,
}

impl ContentFrameCache {
    fn new() -> Self {
        Self::with_capacity(CONTENT_FRAME_CACHE_MAX_ENTRIES)
    }

    fn with_capacity(max_entries: usize) -> Self {
        Self {
            entries: HashMap::new(),
            next_access: 0,
            max_entries: max_entries.max(1),
        }
    }

    fn get(&mut self, key: &ContentFrameCacheKey) -> Option<Arc<BuiltContent>> {
        let entry = self.entries.get_mut(key)?;
        self.next_access = self.next_access.wrapping_add(1);
        entry.0 = self.next_access;
        Some(Arc::clone(&entry.1))
    }

    fn insert(&mut self, key: ContentFrameCacheKey, content: Arc<BuiltContent>) {
        self.next_access = self.next_access.wrapping_add(1);
        let access = self.next_access;

        if let Some(existing) = self.entries.get_mut(&key) {
            *existing = (access, content);
            return;
        }

        if self.entries.len() >= self.max_entries
            && let Some(evict_key) = self
                .entries
                .iter()
                .min_by_key(|(_, (last_access, _))| *last_access)
                .map(|(entry_key, _)| *entry_key)
        {
            self.entries.remove(&evict_key);
        }

        self.entries.insert(key, (access, content));
    }

    fn clear(&mut self) {
        self.entries.clear();
        self.next_access = 0;
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.entries.len()
    }

    #[cfg(test)]
    fn contains_key(&self, key: &ContentFrameCacheKey) -> bool {
        self.entries.contains_key(key)
    }
}

#[derive(Clone)]
struct BuiltContent {
    lines: Vec<Line<'static>>,
    total_lines: usize,
    focus_row_range: Option<std::ops::Range<usize>>,
    comment_rows: Option<Vec<CommentContextRow>>,
}

#[derive(Clone)]
struct ContentNodeSnapshot {
    id: TreeNodeId,
    kind: TreeNodeKind,
    path: RepoPath,
    block: Option<crate::block::Block>,
    language: Option<Language>,
}

impl ContentNodeSnapshot {
    fn from_node(node: &crate::tree::TreeNode) -> Self {
        let block = if matches!(node.kind, TreeNodeKind::Block) {
            node.block.clone()
        } else {
            None
        };

        Self {
            id: node.id,
            kind: node.kind,
            path: node.path.clone(),
            block,
            language: node.language,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TuiRuntimeKind {
    Blocks,
    Declarations,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TuiLaunchPayload {
    pub mode: TuiReviewMode,
    pub trust_lsp_workspace: bool,
    pub scope: ScopePreset,
}

impl TuiLaunchPayload {
    pub fn for_scope(&self, scope: ScopePreset) -> Self {
        Self {
            mode: self.mode,
            trust_lsp_workspace: self.trust_lsp_workspace,
            scope,
        }
    }

    pub fn runtime_kind(&self) -> TuiRuntimeKind {
        match self.mode {
            TuiReviewMode::Blocks => TuiRuntimeKind::Blocks,
            TuiReviewMode::Declarations => TuiRuntimeKind::Declarations,
        }
    }

    pub fn declaration_query(
        &self,
        batches: Vec<DeclarationReviewDiffBatch>,
    ) -> Result<DeclarationReviewQuery> {
        if self.mode != TuiReviewMode::Declarations {
            return Err(anyhow!(
                "declaration review queries require declaration TUI mode"
            ));
        }

        Ok(DeclarationReviewQuery::new(batches))
    }
}

pub fn resolve_tui_launch(
    config: &TrueflowConfig,
    mode: Option<TuiReviewMode>,
    trust_lsp_workspace: bool,
    scope: ScopePreset,
    only: &[BlockKind],
    exclude: &[BlockKind],
) -> Result<TuiLaunchPayload> {
    let mode = mode.unwrap_or(config.tui.mode);

    if mode == TuiReviewMode::Declarations {
        if !only.is_empty() {
            return Err(anyhow!(
                "--only is a block filter and cannot be used in declaration review mode"
            ));
        }

        if !exclude.is_empty() {
            return Err(anyhow!(
                "--exclude is a block filter and cannot be used in declaration review mode"
            ));
        }
    }

    Ok(TuiLaunchPayload {
        mode,
        trust_lsp_workspace,
        scope,
    })
}

pub fn build_pull_request_launch_queue(
    launch: &TuiLaunchPayload,
    commits: &[PullRequestCommit],
) -> Result<Vec<TuiLaunchPayload>> {
    Ok(commits
        .iter()
        .map(|commit| {
            launch.for_scope(ScopePreset::Commit {
                id: commit.sha.as_str().to_string(),
                summary: commit.summary.clone(),
            })
        })
        .collect())
}

#[derive(Debug, Clone, Copy)]
pub struct TuiRunRequest<'a> {
    pub mode: Option<TuiReviewMode>,
    pub trust_lsp_workspace: bool,
    pub all: bool,
    pub target: &'a [ReviewTarget],
    pub since: Option<&'a str>,
    pub only: &'a [BlockKind],
    pub exclude: &'a [BlockKind],
    pub pass: Option<ReviewPass>,
    pub budget: Option<ReviewDuration>,
}

/// The pass a launch starts with by default and the budget every focused pass
/// uses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PassDefaults {
    pass: ReviewPass,
    budget: ReviewDuration,
}

impl PassDefaults {
    fn resolve(
        config: &TuiConfig,
        pass: Option<ReviewPass>,
        budget: Option<ReviewDuration>,
    ) -> Self {
        Self {
            pass: pass.unwrap_or(config.pass),
            budget: budget.unwrap_or(config.pass_budget),
        }
    }
}

pub fn run(context: &TrueflowContext, request: TuiRunRequest<'_>) -> Result<()> {
    let config = load_config()?;
    let launch = resolve_tui_launch(
        &config,
        request.mode,
        request.trust_lsp_workspace,
        ScopePreset::All,
        request.only,
        request.exclude,
    )?;

    if launch.mode == TuiReviewMode::Declarations {
        anyhow::ensure!(
            request.pass.is_none() && request.budget.is_none(),
            "--pass and --budget choose block review passes and cannot be used in declaration review mode"
        );
        return declaration::terminal::run(context, &config, &request);
    }

    let scan_options = config.resolve_scan_options_for_overrides(&context.store_overrides())?;
    let filters = config.review.resolve_filters(request.only, request.exclude);
    let pass_defaults = PassDefaults::resolve(&config.tui, request.pass, request.budget);

    if let Some(pull_request) =
        resolve_pull_request_target_for_tui(request.all, request.target, request.since)?
    {
        return run_pull_request_review(
            context,
            &config,
            &scan_options,
            &filters,
            &pull_request,
            pass_defaults,
        );
    }

    let pending_launches = cli_review_request(
        request.all,
        request.target,
        request.since,
        request.only,
        request.exclude,
    )?
    .into_iter()
    .map(|request| QueuedLaunch {
        request,
        pass: pass_defaults.pass,
    })
    .collect::<VecDeque<_>>();

    run_tui_review_loop(
        context,
        &config,
        &scan_options,
        &filters,
        pending_launches,
        true,
        pass_defaults,
    )
}

pub fn run_onboarding(
    context: &TrueflowContext,
    config: &TrueflowConfig,
    prepared: crate::onboarding::PreparedOnboarding,
) -> Result<()> {
    let mut state = build_onboarding_state(context, config, prepared)?;
    // Pin source before entering the terminal so later cards cannot display
    // changed worktree bytes under the plan's captured approval identities.
    let plan = state
        .onboarding
        .as_ref()
        .context("onboarding state is unavailable")?;

    for card in &plan.cards {
        let node = state.navigator.tree.node(card.node_id);
        let path = PathBuf::from(node.path.as_str());

        if state.file_cache.contains_key(&path) {
            continue;
        }

        let content = fs::read_to_string(&path)
            .with_context(|| format!("failed to capture onboarding source {}", path.display()))?;

        for selected in &plan.cards {
            let selected_node = state.navigator.tree.node(selected.node_id);

            if selected_node.path == node.path {
                let block = selected_node
                    .block
                    .as_ref()
                    .context("onboarding target is not a source block")?;
                anyhow::ensure!(
                    content.get(block.start_byte..block.end_byte) == Some(block.content.as_str()),
                    "stale onboarding source {}; regenerate the plan",
                    path.display()
                );
            }
        }

        state.file_cache.insert(
            path,
            Ok(content
                .lines()
                .map(str::to_owned)
                .collect::<Vec<_>>()
                .into()),
        );
    }

    let mut session = TerminalSession::enter()?;
    let run_result = run_app(context, &mut session, state).map(|_| ());
    let restore_result = session.restore();

    match (run_result, restore_result) {
        (Ok(()), Ok(())) => Ok(()),
        (Err(error), Ok(())) | (Ok(()), Err(error)) => Err(error),
        (Err(primary), Err(restore)) => Err(anyhow!(
            "{primary:#}\nterminal restore also failed: {restore:#}"
        )),
    }
}

fn build_onboarding_state(
    context: &TrueflowContext,
    config: &TrueflowConfig,
    prepared: crate::onboarding::PreparedOnboarding,
) -> Result<AppState> {
    let crate::onboarding::PreparedOnboarding {
        review,
        title,
        description,
        cards,
        purpose,
    } = prepared;
    let mut state = build_review_state(
        context,
        review,
        ScopePreset::All,
        ReviewStateBuildOptions {
            confirm_batch: config.tui.confirm_batch_sub_blocks,
            block_diff_focus_mode: block_diff_focus_mode_from_config(&config.tui),
            diff_line_numbers: config.tui.diff_line_numbers,
            keybinds: config.tui.keybinds,
            scope_label: format!("{}: {title}", purpose.label()),
            initial_view_mode: ViewMode::Source,
            speed_read_config: config.tui.speed_read.clone(),
            speed_read_defaults: speed_read_defaults_writer()?,
            ai: TuiAiState::for_mode(AiMode::Off, None, config.ai.max_context_lines, false),
        },
    )?;
    configure_onboarding(
        &mut state,
        title,
        description,
        cards,
        CardQueuePurpose::Plan(purpose),
    )?;

    Ok(state)
}

fn configure_onboarding(
    state: &mut AppState,
    title: String,
    description: String,
    cards: Vec<crate::onboarding::OnboardingCard>,
    purpose: CardQueuePurpose,
) -> Result<()> {
    let selected = cards
        .iter()
        .map(|card| card.node_id)
        .collect::<HashSet<_>>();
    anyhow::ensure!(
        !cards.is_empty()
            && selected.len() == cards.len()
            && selected.is_subset(&state.reviewable_nodes),
        "onboarding cards must be distinct pending review blocks"
    );
    // A container approval covers every descendant. Plan cards must be leaves;
    // a focused pass may include a container whose descendants are not pending
    // (filtered out by `--only`), exactly as a full review of that scope would.
    anyhow::ensure!(
        selected.iter().all(|&id| match purpose {
            CardQueuePurpose::Plan(_) => !state.navigator.tree.is_container_block(id),
            CardQueuePurpose::FocusedPass { .. } => !pass_scope(state).has_pending_descendant(id),
        }),
        "onboarding cards must be leaf blocks: container approvals cover unselected descendants"
    );
    // Keep the captured tree for source context, but never expose its other
    // targets.
    let excluded = state
        .reviewable_nodes
        .difference(&selected)
        .copied()
        .collect::<Vec<_>>();

    for node_id in excluded {
        state.navigator.remove_visible_block(node_id);
    }

    state.reviewable_nodes = selected;
    state
        .commented_nodes
        .retain(|id| state.reviewable_nodes.contains(id));
    state.total_blocks = cards.len();
    state.initial_remaining_blocks = cards.len();
    state.remaining_blocks = cards.len();
    let order = cards.iter().map(|card| card.node_id).collect::<Vec<_>>();
    state.review_order = ReviewOrder::from_tree_with_priority_prefix(
        &state.navigator.tree,
        &state.reviewable_nodes,
        &order,
    );
    state.navigator.set_current(cards[0].node_id);
    state.focus_block = Some(cards[0].node_id);
    state.pending_focus_scroll = true;
    state.onboarding = Some(OnboardingState {
        title,
        description,
        cards,
        finished: false,
        purpose,
        details_scroll: None,
    });

    Ok(())
}

fn run_tui_review_loop(
    context: &TrueflowContext,
    config: &TrueflowConfig,
    scan_options: &crate::scanner::ScanOptions,
    filters: &BlockFilters,
    mut pending_launches: VecDeque<QueuedLaunch>,
    allow_scope_selector: bool,
    pass_defaults: PassDefaults,
) -> Result<()> {
    let store_overrides = context.store_overrides();
    let mut session = TerminalSession::enter()?;
    let run_result = (|| {
        loop {
            let (launch, review) = if let Some(launch) = pending_launches.pop_front() {
                let review =
                    collect_launch_review(&launch, filters, scan_options, &store_overrides)?;

                (launch, review)
            } else if allow_scope_selector {
                let loaded = select_loaded_scope(
                    |failure| {
                        let LoadedScopeSelector {
                            selector,
                            status_poller,
                        } = load_scope_selector(filters, scan_options, &store_overrides);

                        run_scope_selector(
                            session.terminal_mut(),
                            selector.with_load_failure(failure),
                            status_poller,
                            &config.tui.keybinds,
                            pass_defaults,
                        )
                    },
                    |scope, pass| {
                        let launch = QueuedLaunch {
                            request: CliReviewRequest::for_scope(scope.clone())?,
                            pass,
                        };
                        let review = collect_launch_review(
                            &launch,
                            filters,
                            scan_options,
                            &store_overrides,
                        )?;

                        Ok((launch, review))
                    },
                )?;

                let Some(loaded) = loaded else {
                    return Ok(());
                };

                loaded
            } else {
                return Ok(());
            };
            let mut state = build_review_state(
                context,
                review,
                launch.request.scope.clone(),
                ReviewStateBuildOptions {
                    confirm_batch: config.tui.confirm_batch_sub_blocks,
                    block_diff_focus_mode: block_diff_focus_mode_from_config(&config.tui),
                    diff_line_numbers: config.tui.diff_line_numbers,
                    keybinds: config.tui.keybinds,
                    scope_label: launch.request.scope_label.clone(),
                    initial_view_mode: launch.request.initial_view_mode,
                    speed_read_config: config.tui.speed_read.clone(),
                    speed_read_defaults: speed_read_defaults_writer()?,
                    ai: tui_ai_state_for_config(config),
                },
            )?;

            match run_ai_review_kickoff(
                session.terminal_mut(),
                &mut state,
                launch.pass,
                pass_defaults.budget,
            )? {
                ReviewStart::Quit => return Ok(()),
                ReviewStart::Full => {}
                ReviewStart::Focused(plan) => start_focused_pass(&mut state, &plan)?,
            }

            match run_app(context, &mut session, state)? {
                AppExit::Quit => return Ok(()),
                AppExit::ReviewSomethingElse => {
                    if pending_launches.is_empty() && !allow_scope_selector {
                        return Ok(());
                    }
                }
                AppExit::ContinueFullReview => pending_launches.push_front(QueuedLaunch {
                    pass: ReviewPass::Full,
                    ..launch
                }),
                AppExit::NextFocusedPass => pending_launches.push_front(QueuedLaunch {
                    pass: ReviewPass::Focused,
                    ..launch
                }),
            }
        }
    })();
    let restore_result = session.restore();

    match (run_result, restore_result) {
        (Ok(()), Ok(())) => Ok(()),
        (Err(error), Ok(())) => Err(error),
        (Ok(()), Err(error)) => Err(error),
        (Err(primary), Err(restore)) => Err(anyhow::anyhow!(
            "{primary:#}\nterminal restore also failed: {restore:#}"
        )),
    }
}

fn resolve_pull_request_target_for_tui(
    all: bool,
    target: &[ReviewTarget],
    since: Option<&str>,
) -> Result<Option<PullRequestRef>> {
    let targets = expand_cli_review_targets(target, since)?;
    let _ = review_request_from_cli_targets(all, &targets)?;
    Ok(extract_pull_request_target(&targets)?.cloned())
}

fn run_pull_request_review(
    context: &TrueflowContext,
    config: &TrueflowConfig,
    scan_options: &crate::scanner::ScanOptions,
    filters: &BlockFilters,
    pull_request: &PullRequestRef,
    pass_defaults: PassDefaults,
) -> Result<()> {
    let repo_root = vcs::git_root_from_workdir()?
        .ok_or_else(|| anyhow!("git repository required for pull request review targets"))?;
    let pending_launches = pull_request_cli_requests(&repo_root, pull_request)?
        .into_iter()
        .map(|request| QueuedLaunch {
            request,
            pass: pass_defaults.pass,
        })
        .collect();

    run_tui_review_loop(
        context,
        config,
        scan_options,
        filters,
        pending_launches,
        false,
        pass_defaults,
    )
}

/// Fetches the pull request and queues its reviewable commits.
fn pull_request_cli_requests(
    repo_root: &Path,
    pull_request: &PullRequestRef,
) -> Result<VecDeque<CliReviewRequest>> {
    let prepared = prepare_pull_request_review(repo_root, pull_request, &GhGitHubClient)?;
    let commits = pull_request_review_commits(repo_root, &prepared.metadata)?;
    build_pull_request_cli_requests(&prepared.metadata, &commits)
}

/// Queues `commits` (from [`pull_request_review_commits`]) oldest first.
fn build_pull_request_cli_requests(
    metadata: &PullRequestMetadata,
    commits: &[PullRequestCommit],
) -> Result<VecDeque<CliReviewRequest>> {
    if metadata.commits.is_empty() {
        return Err(anyhow!(
            "Pull request {} has no commits to review",
            metadata.pr.number
        ));
    }

    if commits.is_empty() {
        return Err(anyhow!(
            "Pull request {} only merges {} into its branch; there are no commits to review",
            metadata.pr.number,
            metadata.base_ref
        ));
    }

    commits
        .iter()
        .enumerate()
        .map(|(index, commit)| {
            pull_request_cli_review_request(metadata, index, commits.len(), commit)
        })
        .collect()
}

fn pull_request_cli_review_request(
    metadata: &PullRequestMetadata,
    index: usize,
    commit_count: usize,
    commit: &PullRequestCommit,
) -> Result<CliReviewRequest> {
    let revision = RevisionExpr::new(commit.sha.as_str())?;
    let request = ReviewRequest::Targets(vec![ReviewTarget::Revision(revision.clone())]);
    let scope = ScopePreset::Commit {
        id: revision.as_str().to_string(),
        summary: commit.summary.clone(),
    };
    let scope_label = pull_request_scope_label(metadata, index, commit_count, commit);

    Ok(CliReviewRequest {
        request,
        scope,
        scope_label,
        initial_view_mode: ViewMode::Diff,
    })
}

fn pull_request_scope_label(
    metadata: &PullRequestMetadata,
    index: usize,
    commit_count: usize,
    commit: &PullRequestCommit,
) -> String {
    let pr_title = truncate_scope_text(&metadata.title, 28);
    let commit_summary = truncate_scope_text(&commit.summary, 40);
    let short_sha = short_commit_id(commit.sha.as_str());

    if pr_title.is_empty() && commit_summary.is_empty() {
        format!(
            "PR #{} [{}/{}] {}",
            metadata.pr.number,
            index + 1,
            commit_count,
            short_sha
        )
    } else if commit_summary.is_empty() {
        format!(
            "PR #{} {} [{}/{}] {}",
            metadata.pr.number,
            pr_title,
            index + 1,
            commit_count,
            short_sha
        )
    } else if pr_title.is_empty() {
        format!(
            "PR #{} [{}/{}] {} {}",
            metadata.pr.number,
            index + 1,
            commit_count,
            short_sha,
            commit_summary
        )
    } else {
        format!(
            "PR #{} {} [{}/{}] {} {}",
            metadata.pr.number,
            pr_title,
            index + 1,
            commit_count,
            short_sha,
            commit_summary
        )
    }
}

fn short_commit_id(id: &str) -> String {
    id.chars().take(7).collect()
}

fn truncate_scope_text(text: &str, max_chars: usize) -> String {
    let trimmed = text.trim();

    if max_chars == 0 || trimmed.is_empty() {
        return String::new();
    }

    if trimmed.chars().count() <= max_chars {
        return trimmed.to_string();
    }

    let cutoff = max_chars.saturating_sub(3).max(1);
    let mut out = String::new();

    for (idx, ch) in trimmed.chars().enumerate() {
        if idx >= cutoff {
            break;
        }

        out.push(ch);
    }

    out.push_str("...");
    out
}

fn cli_review_request(
    all: bool,
    target: &[ReviewTarget],
    since: Option<&str>,
    only: &[BlockKind],
    exclude: &[BlockKind],
) -> Result<Option<CliReviewRequest>> {
    cli_review_request_with(
        all,
        target,
        since,
        only,
        exclude,
        resolve_cli_review_request,
    )
}

fn cli_review_request_with<F>(
    all: bool,
    target: &[ReviewTarget],
    since: Option<&str>,
    only: &[BlockKind],
    exclude: &[BlockKind],
    request_resolver: F,
) -> Result<Option<CliReviewRequest>>
where
    F: Fn(bool, &[ReviewTarget], Option<&str>) -> Result<CliReviewRequest>,
{
    let has_cli_overrides =
        all || !target.is_empty() || since.is_some() || !only.is_empty() || !exclude.is_empty();

    if !has_cli_overrides {
        return Ok(None);
    }

    Ok(Some(request_resolver(all, target, since)?))
}

fn resolve_cli_review_request(
    all: bool,
    target: &[ReviewTarget],
    since: Option<&str>,
) -> Result<CliReviewRequest> {
    let targets = expand_cli_review_targets(target, since)?;
    let request = review_request_from_cli_targets(all, &targets)?;
    let (scope, scope_label) = scope_preset_for_cli_targets(all, &targets);
    let initial_view_mode = initial_view_mode_for_cli_targets(all, &targets);

    Ok(CliReviewRequest {
        request,
        scope,
        scope_label,
        initial_view_mode,
    })
}

fn initial_view_mode_for_cli_targets(all: bool, targets: &[ReviewTarget]) -> ViewMode {
    if all {
        return ViewMode::Diff;
    }

    match targets {
        [ReviewTarget::File(_)] => ViewMode::Source,
        _ => ViewMode::Diff,
    }
}

fn scope_preset_for_cli_targets(all: bool, targets: &[ReviewTarget]) -> (ScopePreset, String) {
    if all {
        return (ScopePreset::All, "all files (CLI)".to_string());
    }

    match targets {
        [] | [ReviewTarget::DirtyWorktree] => {
            (ScopePreset::DirtyWorktree, "dirty worktree".to_string())
        }
        [ReviewTarget::MainDiff] => (ScopePreset::MainDiff, "diff vs main".to_string()),
        [ReviewTarget::File(path)] => (ScopePreset::MainDiff, format!("file {path}")),
        [ReviewTarget::Dir(path)] => (ScopePreset::MainDiff, format!("dir:{path}")),
        [ReviewTarget::Revision(revision)] => (
            ScopePreset::Commit {
                id: revision.as_str().to_string(),
                summary: String::new(),
            },
            format!("revision {revision}"),
        ),
        [ReviewTarget::RevisionRange(range)] => (
            ScopePreset::RevisionRange {
                start: range.start.as_str().to_string(),
                end: range.end.as_str().to_string(),
            },
            format!("revisions {range}"),
        ),
        _ => (ScopePreset::MainDiff, format!("{} targets", targets.len())),
    }
}

fn build_review_state(
    context: &TrueflowContext,
    review: CollectedReview,
    review_scope: ScopePreset,
    options: ReviewStateBuildOptions,
) -> Result<AppState> {
    let CollectedReview {
        summary,
        diff_selection,
        tree,
        unreviewed_block_nodes,
        commented_block_nodes,
        collapsible_approved_block_nodes,
        diff_block_sides,
        file_change_kinds,
        block_change_kinds,
    } = review;
    // Presentation and comment anchors must use the same pinned comparison as
    // collection.
    let review_scope = match diff_selection.targets().and_then(|targets| targets.first()) {
        Some(
            crate::targets::ReviewDiffTarget::MainDiff(range)
            | crate::targets::ReviewDiffTarget::RevisionRange(range),
        ) => ScopePreset::RevisionRange {
            start: range.start.to_string(),
            end: range.end.to_string(),
        },
        Some(crate::targets::ReviewDiffTarget::Revision(revision)) => ScopePreset::Commit {
            id: revision.to_string(),
            summary: String::new(),
        },
        None => review_scope,
    };
    let reviewable_nodes: HashSet<TreeNodeId> = unreviewed_block_nodes
        .iter()
        .copied()
        .filter(|&id| matches!(tree.node(id).kind, TreeNodeKind::Block))
        .collect();
    let remaining_blocks = reviewable_nodes.len();
    let commented_nodes = commented_block_nodes
        .intersection(&reviewable_nodes)
        .copied()
        .collect::<HashSet<_>>();

    let initial_root_cursor = tree.node(tree.root()).children.first().copied();
    let review_order = ReviewOrder::from_tree(&tree, &unreviewed_block_nodes);
    let mut navigator = ReviewNavigator::new(tree, unreviewed_block_nodes)?
        .with_collapsible_approved_blocks(collapsible_approved_block_nodes);
    let mut root_cursor = initial_root_cursor;
    let mut focus_block = None;
    let mut pending_focus_scroll = false;

    if let Some(initial_block) = review_order.first_reviewable_block() {
        navigator.set_current(initial_block);
        root_cursor = root_child_for_node(&navigator.tree, initial_block).or(root_cursor);
        focus_block = Some(initial_block);
        pending_focus_scroll = true;
    }

    let mut ai = options.ai;

    if ai.mode.block_hints_enabled() {
        ai.review_set = Some(ai_review_set_context_for_tree(
            &navigator.tree,
            &reviewable_nodes,
            &diff_block_sides,
            &review_scope,
            &options.scope_label,
            ai.max_context_lines,
        ));
    }

    Ok(AppState {
        review_scope,
        navigator,
        review_order,
        total_blocks: summary.total_blocks,
        initial_remaining_blocks: remaining_blocks,
        remaining_blocks,
        reviewable_nodes,
        commented_nodes,
        skipped_nodes: HashSet::new(),
        diff_block_sides,
        file_change_kinds,
        block_change_kinds,
        session_recap: SessionRecap::default(),
        scope_label: options.scope_label,
        input_mode: InputMode::Normal,
        input_buffer: String::new(),
        input_cursor: InputCursor::default(),
        input_draft: None,
        editing_validation: None,
        action_error: None,
        confirm_batch: options.confirm_batch,
        repo_name: detect_repo_name(context),
        repo_root: vcs::git_root_from_workdir().ok().flatten(),
        file_cache: HashMap::new(),
        root_cursor,
        focus_block,
        pending_focus_scroll,
        scroll_offset: 0,
        content_height: 0,
        viewport_height: 0,
        code_rect: Rect::default(),
        rendered_comment_capture: None,
        view_mode: options.initial_view_mode,
        block_diff_focus_mode: options.block_diff_focus_mode,
        diff_line_numbers: options.diff_line_numbers,
        keybinds: options.keybinds,
        file_diff_cache: HashMap::new(),
        content_frame_cache: ContentFrameCache::new(),
        highlighted_line_cache: HashMap::new(),
        speed_read: SpeedReadController::new(
            options.speed_read_config,
            options.speed_read_defaults,
        ),
        ai,
        onboarding: None,
    })
}

fn tui_ai_state_for_config(config: &TrueflowConfig) -> TuiAiState {
    let availability = resolve_ai_availability(&config.ai, &AiEnvironment::detect_current());
    let mut state = TuiAiState::for_mode(
        config.ai.mode,
        Some(availability),
        config.ai.max_context_lines,
        config.ai.cache,
    );

    if config.ai.mode.block_hints_enabled() {
        state.suggestion_provider =
            ai_suggestion_provider_for_availability(state.availability.as_ref());
    }

    if config.ai.mode.review_plan_enabled() {
        state.review_plan_provider =
            ai_review_plan_provider_for_availability(state.availability.as_ref());
    }

    state
}

fn ai_suggestion_provider_for_availability(
    availability: Option<&AiAvailability>,
) -> Option<Arc<dyn AiSuggestionProvider>> {
    let Some(AiAvailability::Ready { provider, model }) = availability else {
        return None;
    };

    if !matches!(provider, AiProvider::ClaudeCli | AiProvider::CodexCli) {
        return None;
    }

    CommandAiSuggestionProvider::new(*provider, model.clone())
        .map(|provider| Arc::new(provider) as Arc<dyn AiSuggestionProvider>)
        .ok()
}

fn ai_review_plan_provider_for_availability(
    availability: Option<&AiAvailability>,
) -> Option<Arc<dyn AiReviewPlanProvider>> {
    let Some(AiAvailability::Ready { provider, model }) = availability else {
        return None;
    };

    CommandAiReviewPlanProvider::new(*provider, model.clone())
        .map(|provider| Arc::new(provider) as Arc<dyn AiReviewPlanProvider>)
        .ok()
}

fn ai_review_plan_blocks_for_state(state: &AppState) -> Vec<(TreeNodeId, AiReviewPlanBlock)> {
    // Use the estimates a focused pass charges, so the AI plan fits the same
    // budget.
    let scope = pass_scope(state);
    let canonical_order = ReviewOrder::from_tree(&state.navigator.tree, &state.reviewable_nodes);

    canonical_order
        .iter_node_ids()
        .filter_map(|node_id| {
            let node = state.navigator.tree.node(node_id);
            let block = node.block.as_ref()?;

            Some((
                node_id,
                AiReviewPlanBlock {
                    block_id: String::new(),
                    is_test: crate::review_order::is_test_block(&node.path, node),
                    path: node.path.as_str().to_string(),
                    language: node.language.unwrap_or_default(),
                    block_kind: block.kind,
                    block_hash: block.hash.clone(),
                    start_line: block.start_line,
                    end_line: block.end_line,
                    estimated_seconds: scope.estimated_seconds(node_id).unwrap_or_default(),
                    focused_pass: if state.commented_nodes.contains(&node_id) {
                        crate::ai::FocusedPassEligibility::UnresolvedComment
                    } else if scope.has_pending_descendant(node_id) {
                        crate::ai::FocusedPassEligibility::CoversPendingBlocks
                    } else {
                        crate::ai::FocusedPassEligibility::Eligible
                    },
                    content: ai_block_context_content(
                        &block.content,
                        state.diff_block_sides.get(&node_id),
                    ),
                },
            ))
        })
        .collect()
}

fn ai_review_plan_hash(state: &AppState, blocks: &[(TreeNodeId, AiReviewPlanBlock)]) -> TreeHash {
    let mut input = format!(
        "scope:{:?}\nlabel:{}\n",
        state.review_scope, state.scope_label
    );

    for (node_id, block) in blocks {
        input.push_str(&format!(
            "{:?}:{}:{}:{}:{}:{}:{}\n",
            node_id,
            block.path,
            block.start_line,
            block.end_line,
            block.block_kind.as_str(),
            block.block_hash,
            hash_str(&block.content),
        ));
    }

    TreeHash::new(hash_str(&input))
}

fn ai_review_plan_request_for_state(
    state: &AppState,
    focused_pass_budget: ReviewDuration,
) -> Option<AiReviewPlanRequest> {
    if !state.ai.mode.review_plan_enabled() {
        return None;
    }

    let blocks = ai_review_plan_blocks_for_state(state);

    if blocks.is_empty() {
        return None;
    }

    let review_set_hash = ai_review_plan_hash(state, &blocks);
    let plan_blocks = blocks
        .into_iter()
        .map(|(_, block)| block)
        .collect::<Vec<_>>();

    Some(AiReviewPlanRequest::new(
        review_set_hash,
        &state.scope_label,
        &plan_blocks,
        state.ai.max_context_lines,
        focused_pass_budget.seconds(),
    ))
}

fn ai_review_plan_presented_node_ids(state: &AppState) -> HashMap<String, TreeNodeId> {
    let (nodes, blocks): (Vec<_>, Vec<_>) =
        ai_review_plan_blocks_for_state(state).into_iter().unzip();

    crate::ai::review_plan_manifest_indices(&blocks, 120)
        .into_iter()
        .map(|index| (format!("B{:04}", index + 1), nodes[index]))
        .collect()
}

fn apply_ai_review_plan_priorities(state: &mut AppState, plan: &AiReviewPlan) {
    let presented = ai_review_plan_presented_node_ids(state);
    let mut seen = HashSet::new();
    let mut prefix = Vec::new();

    for priority in &plan.priority_blocks {
        let Some(&node_id) = presented.get(&priority.block_id) else {
            continue;
        };

        if seen.insert(node_id) {
            prefix.push(node_id);
        }
    }

    state.ai.priority_prefix = prefix.clone();
    state.review_order = ReviewOrder::from_tree_with_priority_prefix(
        &state.navigator.tree,
        &state.reviewable_nodes,
        &prefix,
    );
    reset_review_focus_to_first_block(state);
}

fn clear_ai_review_plan_priorities(state: &mut AppState) {
    state.ai.priority_prefix.clear();
    state.review_order = ReviewOrder::from_tree(&state.navigator.tree, &state.reviewable_nodes);
    reset_review_focus_to_first_block(state);
}

fn pass_scope(state: &AppState) -> PassScope<'_> {
    PassScope {
        tree: &state.navigator.tree,
        pending: &state.reviewable_nodes,
        commented: &state.commented_nodes,
        diff_block_sides: &state.diff_block_sides,
        block_change_kinds: &state.block_change_kinds,
    }
}

fn focused_pass_candidates(state: &AppState) -> Vec<PassCandidate<'_, TreeNodeId>> {
    pass_scope(state).candidates()
}

fn heuristic_pass_for_state(state: &AppState, budget: ReviewDuration) -> PassPlan<TreeNodeId> {
    crate::review_pass::heuristic_pass(&focused_pass_candidates(state), budget)
}

fn ai_pass_for_state(
    state: &AppState,
    plan: &AiReviewPlan,
    budget: ReviewDuration,
) -> PassPlan<TreeNodeId> {
    let presented = ai_review_plan_presented_node_ids(state);
    let picks = plan
        .priority_blocks
        .iter()
        .filter_map(|priority| {
            presented.get(&priority.block_id).map(|&id| AiPick {
                id,
                reason: priority.reason.clone(),
                checks: priority.checks.clone(),
            })
        })
        .collect();

    crate::review_pass::ai_pass(&focused_pass_candidates(state), picks, budget)
}

/// Restricts the session to the pass's cards. When pending blocks exist but a
/// pass picks none of them, the session opens on a recap that says why and
/// offers the full review; it never turns into a full review silently.
fn start_focused_pass(state: &mut AppState, plan: &PassPlan<TreeNodeId>) -> Result<()> {
    let title = state.scope_label.clone();
    let pending_blocks = state.reviewable_nodes.len();

    if plan.cards.is_empty() {
        if pending_blocks > 0 {
            state.onboarding = Some(OnboardingState {
                title,
                description: crate::review_pass::nothing_new_reason(
                    pending_blocks,
                    state
                        .commented_nodes
                        .intersection(&state.reviewable_nodes)
                        .count(),
                ),
                cards: Vec::new(),
                finished: true,
                purpose: CardQueuePurpose::FocusedPass {
                    remainder: pending_blocks,
                    unpicked_candidates: 0,
                },
                details_scroll: None,
            });
        }

        return Ok(());
    }

    let card_ids = plan
        .cards
        .iter()
        .map(|card| card.id)
        .collect::<HashSet<_>>();
    let unpicked_candidates = focused_pass_candidates(state)
        .iter()
        .filter(|candidate| !card_ids.contains(&candidate.id))
        .count();

    configure_onboarding(
        state,
        title,
        focused_pass_summary(plan, pending_blocks),
        plan.cards.iter().map(focused_pass_card).collect(),
        CardQueuePurpose::FocusedPass {
            remainder: plan.remainder(pending_blocks),
            unpicked_candidates,
        },
    )
}

fn focused_pass_summary(plan: &PassPlan<TreeNodeId>, pending_blocks: usize) -> String {
    format!(
        "{} of {} pending blocks · ~{} of {} budget · chosen by {}",
        plan.cards.len(),
        pending_blocks,
        format_reading_estimate(plan.estimated_seconds()),
        format_reading_estimate(plan.budget.seconds()),
        plan.source.label(),
    )
}

fn focused_pass_card(card: &PassCard<TreeNodeId>) -> crate::onboarding::OnboardingCard {
    let estimate = format_reading_estimate(card.estimated_seconds);
    let (description, details) = match &card.why {
        PassWhy::Signals(signals) if signals.is_empty() => (
            format!("Why: fills the budget in canonical order; no weighted signal · ~{estimate}"),
            format!(
                "Heuristic focused pass\nNo weighted signal matched this block. It fills the remaining reading budget in canonical review order.\n\nReading estimate: ~{estimate}"
            ),
        ),
        PassWhy::Signals(signals) => {
            let labels = signals.iter().map(PassSignal::label).collect::<Vec<_>>();
            let observed = signals.iter().map(ToString::to_string).collect::<Vec<_>>();

            (
                format!("Why: {} · ~{estimate}", labels.join(" · ")),
                format!(
                    "Heuristic focused pass\nStructural and lexical observations, not findings:\n{}\n\nReading estimate: ~{estimate}",
                    observed
                        .iter()
                        .map(|signal| format!("• {signal}"))
                        .collect::<Vec<_>>()
                        .join("\n")
                ),
            )
        }
        PassWhy::AiPlan { reason, checks } => (
            format!("AI: {reason} · ~{estimate}"),
            format!(
                "AI review plan\n{reason}\n\nChecks:\n{}\n\nReading estimate: ~{estimate}",
                if checks.is_empty() {
                    "(none)".to_string()
                } else {
                    checks
                        .iter()
                        .map(|check| format!("• {check}"))
                        .collect::<Vec<_>>()
                        .join("\n")
                }
            ),
        ),
    };

    crate::onboarding::OnboardingCard {
        node_id: card.id,
        description,
        details: Some(details),
    }
}

fn reset_review_focus_to_first_block(state: &mut AppState) {
    let Some(first_block) = state.review_order.first_reviewable_block() else {
        state.focus_block = None;
        state.root_cursor = None;
        state.navigator.jump_root();
        state.scroll_offset = 0;
        state.pending_focus_scroll = false;
        return;
    };

    state.navigator.set_current(first_block);
    state.root_cursor = root_child_for_node(&state.navigator.tree, first_block);
    state.focus_block = Some(first_block);
    state.scroll_offset = 0;
    state.pending_focus_scroll = true;
    sync_speed_read_focus(state);
}

fn ai_review_plan_coverage_line(coverage: &AiReviewPlanCoverage) -> String {
    let suffix = if coverage.is_partial() {
        " (partial)"
    } else {
        " (all)"
    };

    format!(
        "Context: {}/{} blocks listed{}; {} excerpt lines across {} blocks",
        coverage.presented_blocks,
        coverage.total_blocks,
        suffix,
        coverage.excerpt_lines,
        coverage.excerpted_blocks,
    )
}

fn ai_review_plan_lines(
    state: &AppState,
    plan: &AiReviewPlan,
    coverage: &AiReviewPlanCoverage,
) -> Vec<Line<'static>> {
    let mut lines = vec![
        Line::from(ai_review_plan_coverage_line(coverage)),
        Line::from(""),
        Line::from("Review summary"),
        Line::from(plan.summary.clone()),
        Line::from(""),
        Line::from("Things to look at"),
    ];

    if plan.global_checks.is_empty() {
        lines.push(Line::from("(none)"));
    } else {
        lines.extend(
            plan.global_checks
                .iter()
                .map(|check| Line::from(format!("• {check}"))),
        );
    }

    lines.push(Line::from(""));
    lines.push(Line::from("Targeted order"));

    let presented = ai_review_plan_presented_node_ids(state);
    let mut rendered_priority = 0;
    let mut seen = HashSet::new();

    for priority in &plan.priority_blocks {
        let Some(node_id) = presented.get(&priority.block_id) else {
            continue;
        };

        if !seen.insert(*node_id) {
            continue;
        }

        rendered_priority += 1;
        let node = state.navigator.tree.node(*node_id);
        let block = node.block.as_ref();
        let (line_start, line_end) = block
            .map(|block| {
                (
                    block.start_line.saturating_add(1),
                    block.end_line.max(block.start_line.saturating_add(1)),
                )
            })
            .unwrap_or((0, 0));
        lines.push(Line::from(format!(
            "{}. {} — lines {line_start}-{line_end}",
            rendered_priority, node.path,
        )));
        lines.push(Line::from(format!("   {}", priority.reason)));

        for check in &priority.checks {
            lines.push(Line::from(format!("   • {check}")));
        }
    }

    if rendered_priority == 0 {
        lines.push(Line::from("(none; canonical order unchanged)"));
    }

    lines
}

fn render_ai_review_plan_screen(
    frame: &mut Frame,
    state: &AppState,
    plan: &AiReviewPlan,
    coverage: &AiReviewPlanCoverage,
    scroll: u16,
    footer: &str,
) {
    let (body, footer_area) = ai_briefing_layout(frame.area());
    let palette = UiPalette::default();
    let inner_width = body.width.saturating_sub(2);
    frame.render_widget(
        Paragraph::new(
            wrap_lines_into_rows(ai_review_plan_lines(state, plan, coverage), inner_width).rows,
        )
        .block(
            UiBlock::default()
                .title(" AI review briefing ")
                .borders(ratatui::widgets::Borders::ALL)
                .style(Style::default().bg(palette.code_bg).fg(palette.fg)),
        )
        .wrap(Wrap { trim: false })
        .scroll((scroll, 0)),
        body,
    );
    render_ai_briefing_footer(frame, footer_area, footer, &palette);
}

/// Rows reserved under briefing screens so long key hints wrap instead of
/// losing their trailing keys at 80 columns.
const AI_BRIEFING_FOOTER_ROWS: u16 = 2;

fn ai_briefing_layout(area: Rect) -> (Rect, Rect) {
    let chunks = Layout::vertical([
        Constraint::Min(0),
        Constraint::Length(AI_BRIEFING_FOOTER_ROWS),
    ])
    .split(area);

    (chunks[0], chunks[1])
}

fn render_ai_briefing_footer(frame: &mut Frame, area: Rect, footer: &str, palette: &UiPalette) {
    frame.render_widget(
        Paragraph::new(footer.to_string())
            .alignment(Alignment::Center)
            .wrap(Wrap { trim: true })
            .style(Style::default().bg(palette.bg).fg(palette.fg)),
        area,
    );
}

/// `focused pass: 5 cards ~4m 20s (AI review plan)`.
fn focused_pass_offer(plan: &PassPlan<TreeNodeId>) -> String {
    format!(
        "focused pass: {} card{} ~{} ({})",
        plan.cards.len(),
        if plan.cards.len() == 1 { "" } else { "s" },
        format_reading_estimate(plan.estimated_seconds()),
        plan.source.label(),
    )
}

fn ai_review_plan_ready_footer(
    keybinds: &TuiKeybindsConfig,
    pass: ReviewPass,
    focused: &PassPlan<TreeNodeId>,
) -> String {
    let scroll = format!("{}/{} scroll", keybinds.scroll_down, keybinds.scroll_up);
    let offer = focused_pass_offer(focused);

    match pass {
        ReviewPass::Full => format!(
            "{scroll}  •  Enter targeted order  •  {} {offer}  •  Esc canonical order  •  {} quit",
            keybinds.focused_pass, keybinds.quit,
        ),
        ReviewPass::Focused => format!(
            "{scroll}  •  Enter {offer}  •  Esc heuristic focused pass  •  {} quit",
            keybinds.quit,
        ),
    }
}

/// Footer for screens where only canonical or heuristic starts are possible.
fn ai_review_kickoff_fallback_footer(
    keybinds: &TuiKeybindsConfig,
    pass: ReviewPass,
    start_keys: &str,
) -> String {
    match pass {
        ReviewPass::Full => format!(
            "{start_keys} canonical order  •  {} heuristic focused pass  •  {} quit",
            keybinds.focused_pass, keybinds.quit
        ),
        ReviewPass::Focused => format!(
            "{start_keys} heuristic focused pass  •  {} quit",
            keybinds.quit
        ),
    }
}

fn ai_review_plan_scroll_limit(
    area: Rect,
    state: &AppState,
    plan: &AiReviewPlan,
    coverage: &AiReviewPlanCoverage,
) -> u16 {
    let (body, _) = ai_briefing_layout(area);
    let rows = wrap_lines_into_rows(
        ai_review_plan_lines(state, plan, coverage),
        body.width.saturating_sub(2),
    )
    .rows
    .len();

    usize_to_u16_saturating(rows.saturating_sub(body.height.saturating_sub(2).into()))
}

fn ai_review_plan_viewport_height(area: Rect) -> u16 {
    ai_briefing_layout(area).0.height.saturating_sub(2)
}

fn render_ai_review_kickoff_status(
    frame: &mut Frame,
    _state: &AppState,
    coverage: &AiReviewPlanCoverage,
    title: &str,
    message: &str,
    footer: &str,
) {
    let (body, footer_area) = ai_briefing_layout(frame.area());
    let palette = UiPalette::default();
    let lines = vec![
        Line::from(message.to_string()),
        Line::from(""),
        Line::from(ai_review_plan_coverage_line(coverage)),
    ];
    frame.render_widget(
        Paragraph::new(lines)
            .block(
                UiBlock::default()
                    .title(format!(" {title} "))
                    .borders(ratatui::widgets::Borders::ALL)
                    .style(Style::default().bg(palette.code_bg).fg(palette.fg)),
            )
            .wrap(Wrap { trim: false }),
        body,
    );
    render_ai_briefing_footer(frame, footer_area, footer, &palette);
}

fn render_ai_review_kickoff_loading(
    frame: &mut Frame,
    state: &AppState,
    coverage: &AiReviewPlanCoverage,
    frame_index: usize,
    pass: ReviewPass,
) {
    let message = format!(
        "{}  Planning a targeted review…",
        ai_loading_hint_text(frame_index)
    );
    let footer = ai_review_kickoff_fallback_footer(&state.keybinds, pass, "Esc");
    render_ai_review_kickoff_status(
        frame,
        state,
        coverage,
        "AI review briefing",
        &message,
        &footer,
    );
}

fn render_ai_review_plan_unavailable(
    frame: &mut Frame,
    state: &AppState,
    coverage: &AiReviewPlanCoverage,
    message: &str,
    pass: ReviewPass,
) {
    let message = format!("AI review plan unavailable: {message}");
    let footer = ai_review_kickoff_fallback_footer(&state.keybinds, pass, "Enter/Esc");
    render_ai_review_kickoff_status(
        frame,
        state,
        coverage,
        "AI review briefing",
        &message,
        &footer,
    );
}

/// How a review session starts once any AI briefing is dismissed.
enum ReviewStart {
    Quit,
    Full,
    Focused(PassPlan<TreeNodeId>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AiReviewKickoffKeyAction {
    ScrollUp,
    ScrollDown,
    PageUp,
    PageDown,
    Home,
    End,
    StartTargeted,
    StartCanonical,
    StartFocused,
    Quit,
    Ignore,
}

fn ai_review_kickoff_key_action(
    key_code: KeyCode,
    keybinds: &TuiKeybindsConfig,
) -> AiReviewKickoffKeyAction {
    match key_code {
        KeyCode::Char(ch) if ch == keybinds.quit => AiReviewKickoffKeyAction::Quit,
        KeyCode::Char(ch) if ch == keybinds.focused_pass => AiReviewKickoffKeyAction::StartFocused,
        KeyCode::Enter => AiReviewKickoffKeyAction::StartTargeted,
        KeyCode::Esc => AiReviewKickoffKeyAction::StartCanonical,
        KeyCode::Char(ch) if ch == keybinds.scroll_down => AiReviewKickoffKeyAction::ScrollDown,
        KeyCode::Down => AiReviewKickoffKeyAction::ScrollDown,
        KeyCode::Char(ch) if ch == keybinds.scroll_up => AiReviewKickoffKeyAction::ScrollUp,
        KeyCode::Up => AiReviewKickoffKeyAction::ScrollUp,
        KeyCode::PageDown => AiReviewKickoffKeyAction::PageDown,
        KeyCode::PageUp => AiReviewKickoffKeyAction::PageUp,
        KeyCode::Home => AiReviewKickoffKeyAction::Home,
        KeyCode::End => AiReviewKickoffKeyAction::End,
        _ => AiReviewKickoffKeyAction::Ignore,
    }
}

fn ai_review_kickoff_key_action_for_event(
    key_event: KeyEvent,
    keybinds: &TuiKeybindsConfig,
) -> Option<AiReviewKickoffKeyAction> {
    if !matches!(key_event.kind, KeyEventKind::Press | KeyEventKind::Repeat) {
        return None;
    }

    Some(ai_review_kickoff_key_action(key_event.code, keybinds))
}

type AiReviewPlanWorkerResult = std::result::Result<AiReviewPlan, String>;

fn start_ai_review_plan_worker<SpawnFn, WorkerHandle>(
    provider: Arc<dyn AiReviewPlanProvider>,
    request: AiReviewPlanRequest,
    options: crate::ai::AiExecutionOptions,
    spawn: SpawnFn,
) -> std::result::Result<mpsc::Receiver<AiReviewPlanWorkerResult>, String>
where
    SpawnFn: FnOnce(Box<dyn FnOnce() + Send + 'static>) -> std::io::Result<WorkerHandle>,
{
    let (sender, receiver) = mpsc::channel();
    let worker = Box::new(move || {
        let result = provider
            .plan(&request, &options)
            .map_err(|error| truncate_ai_error(&error.to_string()));
        let _ = sender.send(result);
    });
    spawn(worker)
        .map_err(|error| truncate_ai_error(&format!("failed to start provider worker: {error}")))?;

    Ok(receiver)
}

fn ai_review_plan_unavailable_message(state: &AppState) -> String {
    match state.ai.availability.as_ref() {
        Some(AiAvailability::Unavailable { reason, .. }) => reason.clone(),
        Some(AiAvailability::Ready { provider, .. }) => format!(
            "{} review plans are not available through the configured direct API provider",
            provider.label()
        ),
        Some(AiAvailability::Disabled { .. }) | None => {
            "AI review plan provider unavailable".to_string()
        }
    }
}

/// Starts without AI picks: canonical order for a full review, heuristics for a
/// focused pass.
fn start_without_ai_picks(
    state: &mut AppState,
    pass: ReviewPass,
    budget: ReviewDuration,
) -> ReviewStart {
    clear_ai_review_plan_priorities(state);

    match pass {
        ReviewPass::Full => ReviewStart::Full,
        ReviewPass::Focused => ReviewStart::Focused(heuristic_pass_for_state(state, budget)),
    }
}

fn run_ai_review_kickoff(
    terminal: &mut TuiTerminal,
    state: &mut AppState,
    pass: ReviewPass,
    budget: ReviewDuration,
) -> Result<ReviewStart> {
    let request = if state.ai.mode.review_plan_enabled() && !state.reviewable_nodes.is_empty() {
        ai_review_plan_request_for_state(state, budget)
    } else {
        None
    };

    let Some(request) = request else {
        return Ok(match pass {
            ReviewPass::Full => ReviewStart::Full,
            ReviewPass::Focused => ReviewStart::Focused(heuristic_pass_for_state(state, budget)),
        });
    };

    let coverage = request.coverage.clone();

    let Some(provider) = state.ai.review_plan_provider.clone() else {
        let message = ai_review_plan_unavailable_message(state);
        return run_ai_review_plan_unavailable(terminal, state, &coverage, &message, pass, budget);
    };

    let options = crate::ai::AiExecutionOptions::default();
    let _cancel_on_exit = options.cancellation.cancel_on_drop();
    let receiver = match start_ai_review_plan_worker(provider, request, options, |worker| {
        thread::Builder::new()
            .name("trueflow-ai-review-plan".to_string())
            .spawn(worker)
    }) {
        Ok(receiver) => receiver,
        Err(error) => {
            return run_ai_review_plan_unavailable(
                terminal, state, &coverage, &error, pass, budget,
            );
        }
    };

    let mut event_pump = EventPump::default();
    let mut frame_index = 0;
    let mut next_frame_at = Instant::now() + AI_LOADING_FRAME_INTERVAL;

    loop {
        terminal.draw(|frame| {
            render_ai_review_kickoff_loading(frame, state, &coverage, frame_index, pass);
        })?;

        match receiver.try_recv() {
            Ok(Ok(plan)) => {
                apply_ai_review_plan_priorities(state, &plan);
                return run_ai_review_plan_ready(terminal, state, &coverage, &plan, pass, budget);
            }
            Ok(Err(error)) => {
                return run_ai_review_plan_unavailable(
                    terminal, state, &coverage, &error, pass, budget,
                );
            }
            Err(mpsc::TryRecvError::Disconnected) => {
                return run_ai_review_plan_unavailable(
                    terminal,
                    state,
                    &coverage,
                    "provider worker disconnected",
                    pass,
                    budget,
                );
            }
            Err(mpsc::TryRecvError::Empty) => {}
        }

        let event = event_pump.read_with_deadline(Some(next_frame_at))?;

        match event {
            Some(Event::Key(key_event)) if key_event.kind == KeyEventKind::Press => {
                match ai_review_kickoff_key_action(key_event.code, &state.keybinds) {
                    AiReviewKickoffKeyAction::Quit => return Ok(ReviewStart::Quit),
                    AiReviewKickoffKeyAction::StartCanonical => {
                        return Ok(start_without_ai_picks(state, pass, budget));
                    }
                    AiReviewKickoffKeyAction::StartFocused => {
                        return Ok(start_without_ai_picks(state, ReviewPass::Focused, budget));
                    }
                    _ => {}
                }
            }
            Some(Event::Resize(_, _)) | Some(_) => {}
            None => {
                frame_index = frame_index.saturating_add(1);
                next_frame_at = Instant::now() + AI_LOADING_FRAME_INTERVAL;
            }
        }
    }
}

fn run_ai_review_plan_ready(
    terminal: &mut TuiTerminal,
    state: &mut AppState,
    coverage: &AiReviewPlanCoverage,
    plan: &AiReviewPlan,
    pass: ReviewPass,
    budget: ReviewDuration,
) -> Result<ReviewStart> {
    // An AI plan without usable picks offers the heuristic pass under its own
    // label.
    let focused = Some(ai_pass_for_state(state, plan, budget))
        .filter(|focused| !focused.cards.is_empty())
        .unwrap_or_else(|| heuristic_pass_for_state(state, budget));
    let footer = ai_review_plan_ready_footer(&state.keybinds, pass, &focused);
    let mut scroll = 0;
    let mut needs_render = true;

    loop {
        if needs_render {
            terminal.draw(|frame| {
                render_ai_review_plan_screen(frame, state, plan, coverage, scroll, &footer);
            })?;
            needs_render = false;
        }

        let event = event::read()?;

        match event {
            Event::Key(key_event) => {
                let Some(action) =
                    ai_review_kickoff_key_action_for_event(key_event, &state.keybinds)
                else {
                    continue;
                };

                match action {
                    AiReviewKickoffKeyAction::Quit => return Ok(ReviewStart::Quit),
                    AiReviewKickoffKeyAction::StartTargeted => {
                        return Ok(match pass {
                            ReviewPass::Full => ReviewStart::Full,
                            ReviewPass::Focused => ReviewStart::Focused(focused),
                        });
                    }
                    AiReviewKickoffKeyAction::StartFocused => {
                        return Ok(ReviewStart::Focused(focused));
                    }
                    AiReviewKickoffKeyAction::StartCanonical => {
                        return Ok(start_without_ai_picks(state, pass, budget));
                    }
                    AiReviewKickoffKeyAction::ScrollDown => {
                        let size = terminal.size()?;
                        let limit = ai_review_plan_scroll_limit(
                            Rect::new(0, 0, size.width, size.height),
                            state,
                            plan,
                            coverage,
                        );
                        scroll = scroll.saturating_add(1).min(limit);
                        needs_render = true;
                    }
                    AiReviewKickoffKeyAction::ScrollUp => {
                        scroll = scroll.saturating_sub(1);
                        needs_render = true;
                    }
                    AiReviewKickoffKeyAction::PageDown => {
                        let size = terminal.size()?;
                        let area = Rect::new(0, 0, size.width, size.height);
                        let limit = ai_review_plan_scroll_limit(area, state, plan, coverage);
                        scroll = scroll
                            .saturating_add(ai_review_plan_viewport_height(area))
                            .min(limit);
                        needs_render = true;
                    }
                    AiReviewKickoffKeyAction::PageUp => {
                        let size = terminal.size()?;
                        scroll = scroll.saturating_sub(ai_review_plan_viewport_height(Rect::new(
                            0,
                            0,
                            size.width,
                            size.height,
                        )));
                        needs_render = true;
                    }
                    AiReviewKickoffKeyAction::Home => {
                        scroll = 0;
                        needs_render = true;
                    }
                    AiReviewKickoffKeyAction::End => {
                        let size = terminal.size()?;
                        scroll = ai_review_plan_scroll_limit(
                            Rect::new(0, 0, size.width, size.height),
                            state,
                            plan,
                            coverage,
                        );
                        needs_render = true;
                    }
                    AiReviewKickoffKeyAction::Ignore => {}
                }
            }
            Event::Resize(_, _) => needs_render = true,
            _ => {}
        }
    }
}

fn run_ai_review_plan_unavailable(
    terminal: &mut TuiTerminal,
    state: &mut AppState,
    coverage: &AiReviewPlanCoverage,
    message: &str,
    pass: ReviewPass,
    budget: ReviewDuration,
) -> Result<ReviewStart> {
    let mut needs_render = true;

    loop {
        if needs_render {
            terminal.draw(|frame| {
                render_ai_review_plan_unavailable(frame, state, coverage, message, pass);
            })?;
            needs_render = false;
        }

        match event::read()? {
            Event::Key(key_event) if key_event.kind == KeyEventKind::Press => {
                match ai_review_kickoff_key_action(key_event.code, &state.keybinds) {
                    AiReviewKickoffKeyAction::Quit => return Ok(ReviewStart::Quit),
                    AiReviewKickoffKeyAction::StartTargeted
                    | AiReviewKickoffKeyAction::StartCanonical => {
                        return Ok(start_without_ai_picks(state, pass, budget));
                    }
                    AiReviewKickoffKeyAction::StartFocused => {
                        return Ok(start_without_ai_picks(state, ReviewPass::Focused, budget));
                    }
                    _ => {}
                }
            }
            Event::Resize(_, _) => needs_render = true,
            _ => {}
        }
    }
}

fn root_child_for_node(tree: &Tree, node_id: TreeNodeId) -> Option<TreeNodeId> {
    let root = tree.root();
    let mut current = node_id;

    while let Some(parent) = tree.parent(current) {
        if parent == root {
            return Some(current);
        }

        current = parent;
    }

    None
}

fn block_diff_focus_mode_from_config(config: &TuiConfig) -> vcs::BlockDiffFocusMode {
    match config.diff_focus_mode {
        TuiDiffFocusMode::WholeBlock => vcs::BlockDiffFocusMode::WholeBlock,
        TuiDiffFocusMode::ChangedWithContext => vcs::BlockDiffFocusMode::ChangedWithContext {
            context_lines: config.diff_focus_context_lines,
        },
    }
}

fn keybind_action_for_key_code(
    keybinds: &TuiKeybindsConfig,
    key_code: KeyCode,
) -> Option<KeybindAction> {
    match key_code {
        KeyCode::Up => Some(KeybindAction::Up),
        KeyCode::Down => Some(KeybindAction::Down),
        KeyCode::Left => Some(KeybindAction::Prev),
        KeyCode::Right => Some(KeybindAction::Next),
        KeyCode::Char(ch) if ch == keybinds.scroll_up => Some(KeybindAction::Up),
        KeyCode::Char(ch) if ch == keybinds.scroll_down => Some(KeybindAction::Down),
        KeyCode::Char(ch) if ch == keybinds.prev => Some(KeybindAction::Prev),
        KeyCode::Char(ch) if ch == keybinds.next => Some(KeybindAction::Next),
        KeyCode::Char(ch) if ch == keybinds.parent => Some(KeybindAction::Parent),
        KeyCode::Char(ch) if ch == keybinds.child => Some(KeybindAction::Child),
        KeyCode::Char(ch) if ch == keybinds.approve => Some(KeybindAction::Approve),
        KeyCode::Char(ch) if ch == keybinds.note => Some(KeybindAction::Note),
        KeyCode::Char(ch) if ch == keybinds.toggle_view => Some(KeybindAction::ToggleView),
        KeyCode::Char(ch) if ch == keybinds.speed_read => Some(KeybindAction::SpeedRead),
        KeyCode::Char(ch) if ch == keybinds.root => Some(KeybindAction::Root),
        KeyCode::Char(ch) if ch == keybinds.quit => Some(KeybindAction::Quit),
        _ => None,
    }
}

fn keybind_action_for_key_event(
    keybinds: &TuiKeybindsConfig,
    key_event: &KeyEvent,
) -> Option<KeybindAction> {
    if matches!(key_event.code, KeyCode::Char(_))
        && key_event
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER)
    {
        return None;
    }

    keybind_action_for_key_code(keybinds, key_event.code)
}

fn load_scope_selector(
    filters: &BlockFilters,
    scan_options: &crate::scanner::ScanOptions,
    store_overrides: &crate::store::StoreOverrides,
) -> LoadedScopeSelector {
    let workdir_prefix = workdir_prefix_from_git_root();
    let status_poller = ScopeSelectorStatusPoller::for_review(
        ScopeStatusKeyContext {
            filters: filters.clone(),
            scan_options: scan_options.clone(),
            workdir_prefix: workdir_prefix.clone(),
        },
        store_overrides.clone(),
        ReviewCoverageStatusCacheStore::load_for_overrides(store_overrides),
    );
    // Without an openable git repository (none, or one that fails to open) the
    // selector offers no commit history.
    let mut history = vcs::repo_from_workdir()
        .ok()
        .map(|repo| CommitHistoryPager::open(repo, workdir_prefix));
    let commits = history
        .as_mut()
        .map(CommitHistoryPager::next_page)
        .unwrap_or_default();
    let options = default_scope_options(&commits)
        .into_iter()
        .map(|option| status_poller.selector_option(option))
        .collect();

    LoadedScopeSelector {
        selector: ScopeSelector::new(options).with_history(history),
        status_poller,
    }
}

#[cfg(test)]
fn load_scope_selector_with<F>(
    options: Vec<ScopeOption>,
    filters: &BlockFilters,
    scan_options: &crate::scanner::ScanOptions,
    mut load_summary: F,
) -> Result<ScopeSelector>
where
    F: FnMut(&ScopePreset, &BlockFilters, &crate::scanner::ScanOptions) -> Result<ReviewSummary>,
{
    let options = options
        .into_iter()
        .map(|option| {
            let status = match load_summary(&option.scope, filters, scan_options) {
                Ok(summary) => ScopeSelectorStatus::from_summary(&summary),
                Err(_) => ScopeSelectorStatus::Unavailable,
            };

            ScopeSelectorOption::from_scope_option(option, status, ScopeStatusCheck::NotNeeded)
        })
        .collect();

    Ok(ScopeSelector::new(options))
}

/// Whether a commit touched the workdir prefix the TUI was launched from.
fn commit_touches_workdir_prefix<F>(
    revision: &str,
    workdir_prefix: Option<&str>,
    changed_paths_for_revision: F,
) -> bool
where
    F: FnOnce(&str) -> Result<HashSet<vcs::ChangedPath>>,
{
    let Some(prefix) = workdir_prefix
        .map(path_utils::normalize_path_str)
        .filter(|p| !p.is_empty())
    else {
        return true;
    };

    match changed_paths_for_revision(revision) {
        Ok(paths) => paths.iter().any(|path| {
            path_utils::path_matches_workdir_prefix(path.source_location.as_str(), &prefix)
                || path_utils::path_matches_workdir_prefix(path.location.as_str(), &prefix)
        }),
        // If we can't resolve changed paths, keep the option instead of hiding
        // it.
        Err(_) => true,
    }
}

fn speed_read_defaults_writer() -> Result<SpeedReadDefaultsWriter> {
    SpeedReadDefaultsWriter::for_current_dir(vcs::git_root_from_workdir().ok().flatten())
}

#[derive(Default)]
struct EventPump {
    pending: Option<Event>,
}

impl EventPump {
    fn read_blocking(&mut self) -> Result<Event> {
        if let Some(event) = self.pending.take() {
            return Ok(event);
        }

        Ok(event::read()?)
    }

    fn read_with_deadline(&mut self, deadline: Option<Instant>) -> Result<Option<Event>> {
        if let Some(event) = self.pending.take() {
            return Ok(Some(event));
        }

        let Some(deadline) = deadline else {
            return Ok(Some(event::read()?));
        };

        let now = Instant::now();

        if deadline <= now {
            return Ok(None);
        }

        let timeout = deadline.saturating_duration_since(now);

        if event::poll(timeout)? {
            Ok(Some(event::read()?))
        } else {
            Ok(None)
        }
    }

    fn coalesce_resize_burst(&mut self, first_event: Event) -> Result<Event> {
        coalesce_resize_event_with(
            first_event,
            &mut self.pending,
            || Ok(event::poll(Duration::from_millis(0))?),
            || Ok(event::read()?),
        )
    }
}

fn coalesce_resize_event_with<P, R>(
    first_event: Event,
    pending: &mut Option<Event>,
    mut poll_ready: P,
    mut read_event: R,
) -> Result<Event>
where
    P: FnMut() -> Result<bool>,
    R: FnMut() -> Result<Event>,
{
    let mut event = first_event;

    if !matches!(event, Event::Resize(_, _)) {
        return Ok(event);
    }

    while poll_ready()? {
        let next_event = read_event()?;

        if matches!(next_event, Event::Resize(_, _)) {
            event = next_event;
            continue;
        }

        let previous = pending.replace(next_event);
        debug_assert!(
            previous.is_none(),
            "pending event slot was unexpectedly occupied"
        );
        break;
    }

    Ok(event)
}

fn run_scope_selector(
    terminal: &mut TuiTerminal,
    mut selector: ScopeSelector,
    mut status_poller: ScopeSelectorStatusPoller,
    keybinds: &TuiKeybindsConfig,
    pass_defaults: PassDefaults,
) -> Result<ScopeSelection> {
    let mut needs_render = true;
    let mut event_pump = EventPump::default();

    // Dropping the poller on return cancels any queued status checks.
    loop {
        if status_poller.drain_updates(&mut selector) {
            needs_render = true;
        }

        if needs_render {
            let mut visible_options = 0..0;
            terminal.draw(|f| {
                visible_options = render_scope_selector(f, &selector, keybinds, pass_defaults);
            })?;
            status_poller.sync_visible(&mut selector, visible_options);
            needs_render = false;
        }

        let event = if status_poller.has_pending_jobs() {
            event_pump
                .read_with_deadline(Some(Instant::now() + SCOPE_SELECTOR_STATUS_POLL_INTERVAL))?
        } else {
            Some(event_pump.read_blocking()?)
        };

        let Some(event) = event else {
            continue;
        };

        let event = event_pump.coalesce_resize_burst(event)?;

        if should_rerender_on_event(&event) {
            needs_render = true;
            continue;
        }

        let Some(key_event) = key_event_for_press_or_repeat_event(&event) else {
            continue;
        };

        let key_code = key_event.code;

        if let Some(action) = keybind_action_for_key_event(keybinds, &key_event) {
            if key_event.kind == KeyEventKind::Repeat && !keybind_action_accepts_repeat(action) {
                continue;
            }

            match action {
                KeybindAction::Up => {
                    selector.move_prev();
                    needs_render = true;
                    continue;
                }
                KeybindAction::Down => {
                    selector.load_more_history_if_near_end(&status_poller);
                    selector.move_next();
                    needs_render = true;
                    continue;
                }
                KeybindAction::Quit => return Ok(ScopeSelection::Quit),
                KeybindAction::Prev
                | KeybindAction::Next
                | KeybindAction::Parent
                | KeybindAction::Child
                | KeybindAction::Approve
                | KeybindAction::Note
                | KeybindAction::ToggleView
                | KeybindAction::SpeedRead
                | KeybindAction::Root => {}
            }
        }

        if key_event.kind == KeyEventKind::Repeat {
            continue;
        }

        match key_code {
            KeyCode::Esc => return Ok(ScopeSelection::Quit),
            KeyCode::Enter => {
                if let Some(scope) = selector.selected_scope() {
                    return Ok(ScopeSelection::Selected {
                        scope,
                        pass: pass_defaults.pass,
                    });
                }
            }
            KeyCode::Char(ch)
                if ch == keybinds.focused_pass
                    && !key_event.modifiers.intersects(
                        KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER,
                    ) =>
            {
                if let Some(scope) = selector.selected_scope() {
                    return Ok(ScopeSelection::Selected {
                        scope,
                        pass: ReviewPass::Focused,
                    });
                }
            }
            _ => {}
        }
    }
}

fn run_app(
    context: &TrueflowContext,
    session: &mut TerminalSession,
    mut state: AppState,
) -> Result<AppExit> {
    let mut needs_render = true;
    let mut event_pump = EventPump::default();

    loop {
        if needs_render {
            session.terminal_mut().draw(|f| ui(f, &mut state))?;
            needs_render = false;
        }

        if refresh_ai_suggestion_state(&mut state) {
            needs_render = true;
            continue;
        }

        let event = read_next_app_event(&state, &mut event_pump)?;

        if event.is_none() {
            let now = Instant::now();
            let mut rerender = false;

            if handle_speed_read_autoplay_timeout(&mut state, now) {
                rerender = true;
            }

            if flush_due_speed_read_defaults(&mut state, now) {
                rerender = true;
            }

            if rerender {
                needs_render = true;
            }

            continue;
        }

        let Some(event) = event else {
            continue;
        };

        let mut host = LiveAppEventHost { session, context };

        match dispatch_app_event(&mut state, &event, &mut host)? {
            DispatchOutcome::Noop => {}
            DispatchOutcome::Render => needs_render = true,
            DispatchOutcome::Exit(exit) => return Ok(exit),
        }
    }
}

enum DispatchOutcome {
    Noop,
    Render,
    Exit(AppExit),
}

trait AppEventHost {
    fn on_approve(&mut self, state: &mut AppState) -> Result<()>;
    fn on_editing_submit(&mut self, state: &mut AppState) -> Result<()>;
    fn on_confirm_batch(&mut self, state: &mut AppState) -> Result<()>;
    fn on_recap_action(&mut self, state: &mut AppState, action: RecapAction) -> DispatchOutcome;
    fn on_quit(&mut self, state: &mut AppState) -> DispatchOutcome;
}

struct LiveAppEventHost<'a, 'b> {
    session: &'a mut TerminalSession,
    context: &'b TrueflowContext,
}

impl AppEventHost for LiveAppEventHost<'_, '_> {
    fn on_approve(&mut self, state: &mut AppState) -> Result<()> {
        let result = handle_action(self.session, self.context, state, Verdict::Approved);
        record_action_result(state, result);
        Ok(())
    }

    fn on_editing_submit(&mut self, state: &mut AppState) -> Result<()> {
        let result = handle_editing_submit(self.session, self.context, state);
        record_action_result(state, result);
        Ok(())
    }

    fn on_confirm_batch(&mut self, state: &mut AppState) -> Result<()> {
        let result = handle_confirm_batch(self.session, self.context, state);
        record_action_result(state, result);
        Ok(())
    }

    fn on_recap_action(&mut self, state: &mut AppState, action: RecapAction) -> DispatchOutcome {
        if flush_pending_speed_read_defaults(state) {
            DispatchOutcome::Exit(match action {
                RecapAction::Exit => AppExit::Quit,
                RecapAction::ReviewSomethingElse => AppExit::ReviewSomethingElse,
                RecapAction::ContinueFullReview => AppExit::ContinueFullReview,
                RecapAction::NextFocusedPass => AppExit::NextFocusedPass,
            })
        } else {
            DispatchOutcome::Render
        }
    }

    fn on_quit(&mut self, state: &mut AppState) -> DispatchOutcome {
        if flush_pending_speed_read_defaults(state) {
            DispatchOutcome::Exit(AppExit::Quit)
        } else {
            DispatchOutcome::Render
        }
    }
}

fn dispatch_app_event<H: AppEventHost>(
    state: &mut AppState,
    event: &Event,
    host: &mut H,
) -> Result<DispatchOutcome> {
    if should_rerender_on_event(event) {
        return Ok(DispatchOutcome::Render);
    }

    if let Event::Paste(pasted) = event {
        return Ok(if handle_paste_event(state, pasted) {
            DispatchOutcome::Render
        } else {
            DispatchOutcome::Noop
        });
    }

    if let Event::Mouse(mouse_event) = event {
        return Ok(if handle_mouse_event(state, *mouse_event) {
            DispatchOutcome::Render
        } else {
            DispatchOutcome::Noop
        });
    }

    let mut cleared_error = false;

    if key_event_for_press_or_repeat_event(event).is_some() && clear_action_error(state) {
        cleared_error = true;
    }

    let default_outcome = if cleared_error {
        DispatchOutcome::Render
    } else {
        DispatchOutcome::Noop
    };

    match &state.input_mode {
        InputMode::Normal => {
            let Some(key_event) = key_event_for_press_or_repeat_event(event) else {
                return Ok(default_outcome);
            };

            let key_code = key_event.code;
            let ui_mode = current_ui_mode(state);

            if handle_selected_review_details_key(state, key_code) {
                return Ok(DispatchOutcome::Render);
            }

            if matches!(ui_mode, UiMode::Recap) {
                if key_event.kind == KeyEventKind::Press
                    && let Some(action) = recap_action_for_state(state, key_code)
                {
                    return Ok(host.on_recap_action(state, action));
                }

                return Ok(default_outcome);
            }

            if matches!(ui_mode, UiMode::SpeedRead)
                && handle_speed_read_key_event(state, &key_event)
            {
                return Ok(DispatchOutcome::Render);
            }

            if let Some(action) = keybind_action_for_key_event(&state.keybinds, &key_event) {
                if key_event.kind == KeyEventKind::Repeat && !keybind_action_accepts_repeat(action)
                {
                    return Ok(default_outcome);
                }

                match action {
                    KeybindAction::Up => handle_scroll_line_up(state),
                    KeybindAction::Down => handle_scroll_line_down(state),
                    KeybindAction::Prev => handle_prev(state),
                    KeybindAction::Next => handle_next(state),
                    KeybindAction::Parent => handle_parent(state),
                    KeybindAction::Child => handle_child(state),
                    KeybindAction::Approve => host.on_approve(state)?,
                    KeybindAction::Note => handle_note_action(state)?,
                    KeybindAction::ToggleView
                        if state
                            .onboarding
                            .as_ref()
                            .is_some_and(|queue| !queue.purpose.allows_view_toggle()) => {}
                    KeybindAction::ToggleView => {
                        state.view_mode = match state.view_mode {
                            ViewMode::Source => ViewMode::Diff,
                            ViewMode::Diff => ViewMode::Source,
                        };
                        let preferred_focus = state.focus_block;
                        set_focus_for_current_node(state, preferred_focus);
                    }
                    KeybindAction::SpeedRead => toggle_speed_read_mode(state),
                    KeybindAction::Root if state.onboarding.is_some() => {}
                    KeybindAction::Root => {
                        state.navigator.jump_root();
                        clear_focus_scroll(state);
                        sync_speed_read_focus(state);
                    }
                    KeybindAction::Quit => return Ok(host.on_quit(state)),
                }

                return Ok(DispatchOutcome::Render);
            }

            if key_event.kind == KeyEventKind::Repeat
                && matches!(key_code, KeyCode::Char(' '))
                && state.navigator.current_id() != state.navigator.tree.root()
            {
                return Ok(default_outcome);
            }

            if key_event.kind == KeyEventKind::Repeat
                && !key_code_accepts_repeat_in_normal_mode(key_code)
            {
                return Ok(default_outcome);
            }

            match key_code {
                KeyCode::Char(' ')
                    if key_event.kind == KeyEventKind::Press
                        && state.navigator.current_id() != state.navigator.tree.root() =>
                {
                    handle_advance_review_target(state);
                    Ok(DispatchOutcome::Render)
                }
                KeyCode::Char(' ') | KeyCode::PageDown => {
                    handle_scroll_page_down(state);
                    Ok(DispatchOutcome::Render)
                }
                KeyCode::PageUp => {
                    handle_scroll_page_up(state);
                    Ok(DispatchOutcome::Render)
                }
                KeyCode::Home => {
                    state.scroll_offset = 0;
                    Ok(DispatchOutcome::Render)
                }
                KeyCode::End => {
                    state.scroll_offset =
                        state.content_height.saturating_sub(state.viewport_height);

                    Ok(DispatchOutcome::Render)
                }
                KeyCode::Enter
                    if key_event.kind == KeyEventKind::Press
                        && matches!(
                            state.navigator.tree.node(state.navigator.current_id()).kind,
                            TreeNodeKind::Root | TreeNodeKind::Directory
                        ) =>
                {
                    handle_child(state);
                    Ok(DispatchOutcome::Render)
                }
                _ => Ok(default_outcome),
            }
        }
        InputMode::Editing { .. } => {
            let Some(key_event) = key_event_for_press_or_repeat_event(event) else {
                return Ok(default_outcome);
            };

            match handle_editing_key_action(state, editing_key_action_for_event(&key_event)) {
                EditingActionResult::Submit => {
                    host.on_editing_submit(state)?;
                    Ok(DispatchOutcome::Render)
                }
                EditingActionResult::Handled => Ok(DispatchOutcome::Render),
                EditingActionResult::Noop => Ok(default_outcome),
            }
        }
        InputMode::ConfirmBatch { .. } => {
            let Some(key_event) = key_event_for_press_event(event) else {
                return Ok(default_outcome);
            };

            match key_event.code {
                KeyCode::Enter => {
                    host.on_confirm_batch(state)?;
                    Ok(DispatchOutcome::Render)
                }
                KeyCode::Esc => {
                    handle_confirm_cancel(state);
                    Ok(DispatchOutcome::Render)
                }
                _ => Ok(default_outcome),
            }
        }
    }
}

fn read_next_app_event(state: &AppState, event_pump: &mut EventPump) -> Result<Option<Event>> {
    let Some(event) = event_pump.read_with_deadline(next_app_deadline(state))? else {
        return Ok(None);
    };

    Ok(Some(event_pump.coalesce_resize_burst(event)?))
}

fn next_app_deadline(state: &AppState) -> Option<Instant> {
    earliest_deadline(
        state.speed_read.next_deadline(state.navigator.current_id()),
        state.ai.ai_poll_deadline(),
    )
}

fn earliest_deadline(left: Option<Instant>, right: Option<Instant>) -> Option<Instant> {
    match (left, right) {
        (Some(left), Some(right)) => Some(left.min(right)),
        (Some(deadline), None) | (None, Some(deadline)) => Some(deadline),
        (None, None) => None,
    }
}

fn refresh_ai_suggestion_state(state: &mut AppState) -> bool {
    if !state.ai.mode.block_hints_enabled() {
        return false;
    }

    let mut changed = poll_ai_suggestion_result(state);

    // The note editor keeps the request it opened with; a resize while
    // editing must not supersede it with a new provider call.
    if !matches!(state.input_mode, InputMode::Editing { .. })
        && ensure_ai_suggestion_for_current_focus(state)
    {
        changed = true;
    }

    if !changed && advance_ai_loading_frame(state) {
        changed = true;
    }

    changed
}

fn poll_ai_suggestion_result(state: &mut AppState) -> bool {
    let Some(pending) = state.ai.pending.as_ref() else {
        return false;
    };

    match pending.receiver.try_recv() {
        Ok(result) => {
            state.ai.pending = None;

            match result.result {
                Ok(suggestion) => {
                    if state.ai.cache_enabled {
                        state
                            .ai
                            .cache
                            .insert(result.key.clone(), suggestion.clone());
                    }

                    state.ai.status = TuiAiStatus::Suggestion {
                        key: result.key,
                        suggestion,
                    };
                }
                Err(message) => {
                    state.ai.status = TuiAiStatus::Error {
                        key: result.key,
                        message: truncate_ai_error(&message),
                    };
                }
            }

            true
        }
        Err(mpsc::TryRecvError::Empty) => false,
        Err(mpsc::TryRecvError::Disconnected) => {
            let key = pending.key.clone();
            state.ai.pending = None;
            state.ai.status = TuiAiStatus::Error {
                key,
                message: "provider worker disconnected".to_string(),
            };

            true
        }
    }
}

fn ensure_ai_suggestion_for_current_focus(state: &mut AppState) -> bool {
    let Some(request) = ai_suggestion_request_for_current_focus(state) else {
        return reset_ai_status_to_availability(state);
    };

    let key = request.key.clone();

    if state.ai.status.key() == Some(&key) {
        return false;
    }

    if state.ai.cache_enabled
        && let Some(suggestion) = state.ai.cache.get(&key).cloned()
    {
        state.ai.pending = None;
        state.ai.status = TuiAiStatus::Suggestion { key, suggestion };
        return true;
    }

    let Some(provider) = state.ai.suggestion_provider.clone() else {
        return reset_ai_status_to_availability(state);
    };

    let pending = match start_ai_suggestion_worker(provider, request, key.clone(), |worker| {
        thread::Builder::new()
            .name("trueflow-ai-suggestion".to_string())
            .spawn(worker)
    }) {
        Ok(pending) => pending,
        Err(error) => {
            state.ai.pending = None;
            state.ai.status = TuiAiStatus::Error {
                key,
                message: error,
            };
            return true;
        }
    };

    state.ai.pending = Some(pending);
    state.ai.status = TuiAiStatus::Loading { key, frame: 0 };
    true
}

fn start_ai_suggestion_worker<SpawnFn, WorkerHandle>(
    provider: Arc<dyn AiSuggestionProvider>,
    request: AiSuggestionRequest,
    key: AiSuggestionKey,
    spawn: SpawnFn,
) -> std::result::Result<PendingAiSuggestion, String>
where
    SpawnFn: FnOnce(Box<dyn FnOnce() + Send + 'static>) -> std::io::Result<WorkerHandle>,
{
    let (sender, receiver) = mpsc::channel();
    let options = crate::ai::AiExecutionOptions::default();
    let cancel_on_drop = options.cancellation.cancel_on_drop();
    let thread_key = key.clone();
    let worker = Box::new(move || {
        let result = provider
            .suggest(&request, &options)
            .map_err(|error| truncate_ai_error(&error.to_string()));
        let _ = sender.send(AiSuggestionWorkerResult {
            key: thread_key,
            result,
        });
    });

    spawn(worker)
        .map_err(|error| truncate_ai_error(&format!("failed to start provider worker: {error}")))?;

    Ok(PendingAiSuggestion::new(
        key,
        receiver,
        cancel_on_drop,
        Instant::now(),
    ))
}

const AI_LOADING_FRAME_INTERVAL: Duration = Duration::from_millis(480);
const AI_LOADING_HINT_FRAMES: &[&str] = &["✦ · ·", "· ✧ ·", "· · ✦", "· ✧ ·"];

fn ai_loading_hint_text(frame: usize) -> &'static str {
    AI_LOADING_HINT_FRAMES[frame % AI_LOADING_HINT_FRAMES.len()]
}

fn advance_ai_loading_frame(state: &mut AppState) -> bool {
    let Some(pending) = state.ai.pending.as_mut() else {
        return false;
    };

    let now = Instant::now();

    if pending.next_frame_at > now {
        return false;
    }

    let TuiAiStatus::Loading { frame, .. } = &mut state.ai.status else {
        return false;
    };

    *frame = frame.saturating_add(1);
    pending.next_frame_at = now + AI_LOADING_FRAME_INTERVAL;
    true
}

fn cancel_ai_suggestion(state: &mut AppState) -> bool {
    reset_ai_status_to_availability(state)
}

fn reset_ai_status_to_availability(state: &mut AppState) -> bool {
    state.ai.pending = None;

    if matches!(state.ai.status, TuiAiStatus::Availability) {
        return false;
    }

    state.ai.status = TuiAiStatus::Availability;
    true
}

const AI_REVIEW_SET_CONTEXT_MAX_BLOCKS: usize = 120;
const AI_REVIEW_SET_CONTEXT_LINES_PER_BLOCK: usize = 12;

fn ai_review_set_context_for_tree(
    tree: &Tree,
    reviewable_nodes: &HashSet<TreeNodeId>,
    diff_block_sides: &HashMap<TreeNodeId, DiffBlockSides>,
    review_scope: &ScopePreset,
    scope_label: &str,
    max_context_lines: usize,
) -> AiReviewSetContext {
    let entries = ai_review_set_entries(tree, reviewable_nodes, diff_block_sides);
    let review_set_hash = ai_review_set_hash(review_scope, scope_label, &entries);
    let overview = ai_review_set_overview(scope_label, review_scope, &entries, max_context_lines);
    AiReviewSetContext::new(review_set_hash, overview)
}

fn ai_review_set_entries(
    tree: &Tree,
    reviewable_nodes: &HashSet<TreeNodeId>,
    diff_block_sides: &HashMap<TreeNodeId, DiffBlockSides>,
) -> Vec<AiReviewContext> {
    let mut entries = reviewable_nodes
        .iter()
        .filter_map(|node_id| ai_review_context_for_node(tree, *node_id, diff_block_sides))
        .collect::<Vec<_>>();
    entries.sort_by(|left, right| {
        (
            left.path.as_str(),
            left.start_line,
            left.end_line,
            left.block_hash.as_str(),
        )
            .cmp(&(
                right.path.as_str(),
                right.start_line,
                right.end_line,
                right.block_hash.as_str(),
            ))
    });

    entries
}

fn ai_review_set_hash(
    review_scope: &ScopePreset,
    scope_label: &str,
    entries: &[AiReviewContext],
) -> TreeHash {
    let mut input = format!("scope:{review_scope:?}\nlabel:{scope_label}\n");

    for entry in entries {
        input.push_str(&format!(
            "{}:{}:{}:{}:{}:{}\n",
            entry.path,
            entry.start_line,
            entry.end_line,
            entry.block_kind.as_str(),
            entry.block_hash,
            hash_str(&entry.content),
        ));
    }

    TreeHash::new(hash_str(&input))
}

fn ai_review_set_overview(
    scope_label: &str,
    review_scope: &ScopePreset,
    entries: &[AiReviewContext],
    max_context_lines: usize,
) -> String {
    let mut lines = vec![
        format!("Scope: {scope_label}"),
        format!("Scope preset: {review_scope:?}"),
        format!("Review blocks: {}", entries.len()),
    ];
    let mut used_content_lines = 0;
    let content_line_budget = max_context_lines.max(1);

    for (index, entry) in entries
        .iter()
        .take(AI_REVIEW_SET_CONTEXT_MAX_BLOCKS)
        .enumerate()
    {
        if used_content_lines >= content_line_budget {
            lines.push("...".to_string());
            break;
        }

        let line_start = entry.start_line.saturating_add(1);
        let line_end = entry.end_line.max(entry.start_line.saturating_add(1));
        lines.push(format!(
            "## {}. {} lines {line_start}-{line_end} {} {}",
            index + 1,
            entry.path,
            entry.block_kind.as_str(),
            short_ai_hash(&entry.block_hash),
        ));
        let remaining_lines = content_line_budget.saturating_sub(used_content_lines);
        let snippet_lines = remaining_lines.min(AI_REVIEW_SET_CONTEXT_LINES_PER_BLOCK);
        used_content_lines +=
            push_ai_review_set_snippet_lines(&mut lines, &entry.content, snippet_lines);
    }

    if entries.len() > AI_REVIEW_SET_CONTEXT_MAX_BLOCKS {
        lines.push(format!(
            "... {} more review blocks omitted from AI context",
            entries.len() - AI_REVIEW_SET_CONTEXT_MAX_BLOCKS
        ));
    }

    lines.join("\n")
}

fn push_ai_review_set_snippet_lines(
    out: &mut Vec<String>,
    content: &str,
    max_lines: usize,
) -> usize {
    if max_lines == 0 {
        return 0;
    }

    let source = crate::ai::PlanSource::new(content);

    if source.line_count() == 0 {
        out.push("(empty block)".to_string());
        return 1;
    }

    out.extend(source.excerpt(max_lines));
    max_lines.min(source.line_count())
}

fn short_ai_hash(hash: &TreeHash) -> &str {
    hash.as_str().get(..12).unwrap_or_else(|| hash.as_str())
}

fn ai_review_context_for_node(
    tree: &Tree,
    node_id: TreeNodeId,
    diff_block_sides: &HashMap<TreeNodeId, DiffBlockSides>,
) -> Option<AiReviewContext> {
    let node = tree.node(node_id);
    let block = node.block.as_ref()?;

    Some(AiReviewContext {
        path: node.path.as_str().to_string(),
        language: node.language.unwrap_or_default(),
        block_kind: block.kind,
        block_hash: block.hash.clone(),
        start_line: block.start_line,
        end_line: block.end_line,
        content: ai_block_context_content(block.content.as_str(), diff_block_sides.get(&node_id)),
    })
}

fn ai_block_context_content(display_content: &str, sides: Option<&DiffBlockSides>) -> String {
    let Some(sides) = sides else {
        return display_content.to_string();
    };

    let mut out = String::new();

    if let Some(base) = sides.base.as_ref() {
        out.push_str("[base]\n");
        out.push_str(&base.content);

        if !base.content.ends_with('\n') {
            out.push('\n');
        }
    }

    if let Some(head) = sides.head.as_ref() {
        if !out.is_empty() {
            out.push('\n');
        }

        out.push_str("[head]\n");
        out.push_str(&head.content);
    }

    if out.trim().is_empty() {
        display_content.to_string()
    } else {
        out
    }
}

fn ai_suggestion_request_for_current_focus(state: &AppState) -> Option<AiSuggestionRequest> {
    if !state.ai.mode.block_hints_enabled() {
        return None;
    }

    let AiAvailability::Ready { provider, model } = state.ai.availability.as_ref()? else {
        return None;
    };

    let focus_block = state.focus_block?;
    let context =
        ai_review_context_for_node(&state.navigator.tree, focus_block, &state.diff_block_sides)?;
    let review_set = state.ai.review_set.clone().unwrap_or_else(|| {
        ai_review_set_context_for_tree(
            &state.navigator.tree,
            &state.reviewable_nodes,
            &state.diff_block_sides,
            &state.review_scope,
            &state.scope_label,
            state.ai.max_context_lines,
        )
    });

    Some(AiSuggestionRequest::with_response_char_limit(
        *provider,
        model.clone(),
        review_set,
        context,
        state.ai.max_context_lines,
        ai_response_char_limit(state),
    ))
}

fn ai_response_char_limit(state: &AppState) -> usize {
    let viewport_width = usize::from(state.code_rect.width);

    if viewport_width == 0 {
        DEFAULT_AI_RESPONSE_CHAR_LIMIT
    } else {
        viewport_width
    }
}

impl TuiAiStatus {
    fn key(&self) -> Option<&AiSuggestionKey> {
        match self {
            Self::Availability => None,
            Self::Loading { key, .. } | Self::Suggestion { key, .. } | Self::Error { key, .. } => {
                Some(key)
            }
        }
    }
}

fn truncate_ai_error(message: &str) -> String {
    let max_chars = 120;

    if message.chars().count() <= max_chars {
        return message.to_string();
    }

    let mut out = message
        .chars()
        .take(max_chars.saturating_sub(1))
        .collect::<String>();
    out.push('…');
    out
}

fn sync_speed_read_focus(state: &mut AppState) {
    state
        .speed_read
        .clear_if_not_on_current_node(state.navigator.current_id());
}

fn toggle_speed_read_mode(state: &mut AppState) {
    let current_id = state.navigator.current_id();
    let node = state.navigator.tree.node(current_id);

    if state
        .speed_read
        .toggle_for_node(current_id, node.kind, node.block.as_ref())
    {
        state.scroll_offset = 0;
    }
}

fn handle_speed_read_key_event(state: &mut AppState, key_event: &KeyEvent) -> bool {
    state
        .speed_read
        .handle_key_event(key_event, state.navigator.current_id())
}

#[cfg(test)]
fn handle_speed_read_key_binding(state: &mut AppState, key_code: KeyCode) -> bool {
    state
        .speed_read
        .handle_key_binding(key_code, state.navigator.current_id())
}

fn handle_speed_read_autoplay_timeout(state: &mut AppState, now: Instant) -> bool {
    state
        .speed_read
        .handle_autoplay_timeout(now, state.navigator.current_id())
}

/// Saves due speed-read defaults; returns whether the screen needs a redraw.
fn flush_due_speed_read_defaults(state: &mut AppState, now: Instant) -> bool {
    match state.speed_read.flush_due_defaults(now) {
        Ok(flushed) => flushed,
        Err(error) => {
            report_speed_read_save_failure(state, &error);
            true
        }
    }
}

/// Saves pending speed-read defaults before leaving; returns whether the
/// session may exit. A failure stays on screen until the next key press, so
/// repeating the exit key leaves without the unsaved defaults.
fn flush_pending_speed_read_defaults(state: &mut AppState) -> bool {
    match state.speed_read.flush_pending_defaults() {
        Ok(()) => true,
        Err(error) => {
            report_speed_read_save_failure(state, &error);
            false
        }
    }
}

fn report_speed_read_save_failure(state: &mut AppState, error: &anyhow::Error) {
    state.action_error = Some(format!(
        "Speed-read defaults not saved: {}",
        single_line_error(error)
    ));
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EditingKeyAction {
    Submit,
    InsertNewline,
    Cancel,
    Backspace,
    Delete,
    MoveLeft,
    MoveRight,
    MoveUp,
    MoveDown,
    MoveHome,
    MoveEnd,
    InsertChar(char),
    Ignore,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EditingActionResult {
    Noop,
    Handled,
    Submit,
}

fn editing_key_action_for_event(key_event: &KeyEvent) -> EditingKeyAction {
    match key_event.kind {
        KeyEventKind::Release => return EditingKeyAction::Ignore,
        KeyEventKind::Repeat => match key_event.code {
            KeyCode::Backspace => return EditingKeyAction::Backspace,
            KeyCode::Delete => return EditingKeyAction::Delete,
            KeyCode::Left => return EditingKeyAction::MoveLeft,
            KeyCode::Right => return EditingKeyAction::MoveRight,
            KeyCode::Up => return EditingKeyAction::MoveUp,
            KeyCode::Down => return EditingKeyAction::MoveDown,
            KeyCode::Home => return EditingKeyAction::MoveHome,
            KeyCode::End => return EditingKeyAction::MoveEnd,
            KeyCode::Char(c) => {
                if key_event
                    .modifiers
                    .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER)
                {
                    return EditingKeyAction::Ignore;
                }

                return EditingKeyAction::InsertChar(c);
            }
            _ => return EditingKeyAction::Ignore,
        },
        KeyEventKind::Press => {}
    }

    match key_event.code {
        KeyCode::Enter if key_event.modifiers.contains(KeyModifiers::SHIFT) => {
            EditingKeyAction::InsertNewline
        }
        KeyCode::Enter => EditingKeyAction::Submit,
        KeyCode::Esc => EditingKeyAction::Cancel,
        KeyCode::Backspace => EditingKeyAction::Backspace,
        KeyCode::Delete => EditingKeyAction::Delete,
        KeyCode::Left => EditingKeyAction::MoveLeft,
        KeyCode::Right => EditingKeyAction::MoveRight,
        KeyCode::Up => EditingKeyAction::MoveUp,
        KeyCode::Down => EditingKeyAction::MoveDown,
        KeyCode::Home => EditingKeyAction::MoveHome,
        KeyCode::End => EditingKeyAction::MoveEnd,
        KeyCode::Char('j')
            if key_event.modifiers.contains(KeyModifiers::CONTROL)
                && !key_event
                    .modifiers
                    .intersects(KeyModifiers::ALT | KeyModifiers::SUPER) =>
        {
            EditingKeyAction::InsertNewline
        }
        KeyCode::Char(c) => {
            if key_event
                .modifiers
                .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER)
            {
                EditingKeyAction::Ignore
            } else {
                EditingKeyAction::InsertChar(c)
            }
        }
        _ => EditingKeyAction::Ignore,
    }
}

fn handle_editing_key_action(
    state: &mut AppState,
    action: EditingKeyAction,
) -> EditingActionResult {
    match action {
        EditingKeyAction::Submit => EditingActionResult::Submit,
        EditingKeyAction::InsertNewline => {
            discard_input_draft(state);

            if insert_text_at_input_cursor(state, "\n") {
                EditingActionResult::Handled
            } else {
                EditingActionResult::Noop
            }
        }
        EditingKeyAction::Cancel => {
            handle_editing_cancel(state);
            EditingActionResult::Handled
        }
        EditingKeyAction::Backspace => {
            let cleared_validation = state.editing_validation.is_some();

            if cleared_validation {
                clear_editing_validation(state);
            }

            if discard_input_draft(state) || delete_before_input_cursor(state) || cleared_validation
            {
                EditingActionResult::Handled
            } else {
                EditingActionResult::Noop
            }
        }
        EditingKeyAction::Delete => {
            let cleared_validation = state.editing_validation.is_some();

            if cleared_validation {
                clear_editing_validation(state);
            }

            if discard_input_draft(state) || delete_after_input_cursor(state) || cleared_validation
            {
                EditingActionResult::Handled
            } else {
                EditingActionResult::Noop
            }
        }
        EditingKeyAction::MoveLeft => {
            if move_input_cursor_left(state) {
                EditingActionResult::Handled
            } else {
                EditingActionResult::Noop
            }
        }
        EditingKeyAction::MoveRight => {
            if accept_input_draft(state) || move_input_cursor_right(state) {
                EditingActionResult::Handled
            } else {
                EditingActionResult::Noop
            }
        }
        EditingKeyAction::MoveUp => {
            if move_input_cursor_vertically(state, -1) {
                EditingActionResult::Handled
            } else {
                EditingActionResult::Noop
            }
        }
        EditingKeyAction::MoveDown => {
            if move_input_cursor_vertically(state, 1) {
                EditingActionResult::Handled
            } else {
                EditingActionResult::Noop
            }
        }
        EditingKeyAction::MoveHome => {
            if move_input_cursor_to_comment_start(state) {
                EditingActionResult::Handled
            } else {
                EditingActionResult::Noop
            }
        }
        EditingKeyAction::MoveEnd => {
            if move_input_cursor_to_comment_end(state) {
                EditingActionResult::Handled
            } else {
                EditingActionResult::Noop
            }
        }
        EditingKeyAction::InsertChar(c) => {
            discard_input_draft(state);
            let mut utf8 = [0u8; 4];

            if insert_text_at_input_cursor(state, c.encode_utf8(&mut utf8)) {
                EditingActionResult::Handled
            } else {
                EditingActionResult::Noop
            }
        }
        EditingKeyAction::Ignore => EditingActionResult::Noop,
    }
}

fn clamp_cursor_offset_to_char_boundary(content: &str, offset: usize) -> usize {
    let mut clamped = offset.min(content.len());

    while clamped > 0 && !content.is_char_boundary(clamped) {
        clamped = clamped.saturating_sub(1);
    }

    clamped
}

fn previous_char_boundary(content: &str, offset: usize) -> usize {
    let offset = clamp_cursor_offset_to_char_boundary(content, offset);

    if offset == 0 {
        return 0;
    }

    content[..offset]
        .char_indices()
        .last()
        .map_or(0, |(index, _)| index)
}

fn next_char_boundary(content: &str, offset: usize) -> usize {
    let offset = clamp_cursor_offset_to_char_boundary(content, offset);

    if offset >= content.len() {
        return content.len();
    }

    let next_char_len = content[offset..].chars().next().map_or(0, char::len_utf8);
    offset.saturating_add(next_char_len)
}

fn line_start_for_cursor(content: &str, offset: usize) -> usize {
    let offset = clamp_cursor_offset_to_char_boundary(content, offset);
    content[..offset].rfind('\n').map_or(0, |index| index + 1)
}

fn line_end_for_start(content: &str, line_start: usize) -> usize {
    content[line_start..]
        .find('\n')
        .map_or(content.len(), |index| line_start + index)
}

fn char_column_for_offset(content: &str, line_start: usize, offset: usize) -> usize {
    let offset = clamp_cursor_offset_to_char_boundary(content, offset);
    content[line_start..offset].chars().count()
}

fn byte_offset_for_char_column(content: &str, column: usize) -> usize {
    let mut byte_offset = 0usize;
    let mut chars_seen = 0usize;

    for ch in content.chars() {
        if chars_seen == column {
            break;
        }

        byte_offset = byte_offset.saturating_add(ch.len_utf8());
        chars_seen = chars_seen.saturating_add(1);
    }

    byte_offset
}

fn previous_line_start(content: &str, current_line_start: usize) -> Option<usize> {
    if current_line_start == 0 {
        return None;
    }

    let search_end = current_line_start.saturating_sub(1);

    Some(
        content[..search_end]
            .rfind('\n')
            .map_or(0, |index| index + 1),
    )
}

fn next_line_start(content: &str, current_line_end: usize) -> Option<usize> {
    (current_line_end < content.len()).then_some(current_line_end + 1)
}

fn accept_input_draft(state: &mut AppState) -> bool {
    if !matches!(state.input_mode, InputMode::Editing { .. }) || !state.input_buffer.is_empty() {
        return false;
    }

    let Some(draft) = state.input_draft.take() else {
        return false;
    };

    state.input_buffer = draft;
    state.input_cursor.offset = state.input_buffer.len();
    state.input_cursor.clear_goal_column();
    clear_editing_validation(state);
    true
}

fn discard_input_draft(state: &mut AppState) -> bool {
    state.input_draft.take().is_some()
}

fn insert_text_at_input_cursor(state: &mut AppState, inserted: &str) -> bool {
    if inserted.is_empty() {
        return false;
    }

    discard_input_draft(state);
    state.input_cursor = state.input_cursor.clamped_to_buffer(&state.input_buffer);
    clear_editing_validation(state);
    state
        .input_buffer
        .insert_str(state.input_cursor.offset, inserted);
    state.input_cursor.offset = state.input_cursor.offset.saturating_add(inserted.len());
    state.input_cursor.clear_goal_column();
    true
}

fn delete_before_input_cursor(state: &mut AppState) -> bool {
    state.input_cursor = state.input_cursor.clamped_to_buffer(&state.input_buffer);

    if state.input_cursor.offset == 0 {
        return false;
    }

    let previous = previous_char_boundary(&state.input_buffer, state.input_cursor.offset);
    clear_editing_validation(state);
    state
        .input_buffer
        .replace_range(previous..state.input_cursor.offset, "");
    state.input_cursor.offset = previous;
    state.input_cursor.clear_goal_column();
    true
}

fn delete_after_input_cursor(state: &mut AppState) -> bool {
    state.input_cursor = state.input_cursor.clamped_to_buffer(&state.input_buffer);

    if state.input_cursor.offset >= state.input_buffer.len() {
        return false;
    }

    let next = next_char_boundary(&state.input_buffer, state.input_cursor.offset);
    clear_editing_validation(state);
    state
        .input_buffer
        .replace_range(state.input_cursor.offset..next, "");
    state.input_cursor.clear_goal_column();
    true
}

fn move_input_cursor_left(state: &mut AppState) -> bool {
    state.input_cursor = state.input_cursor.clamped_to_buffer(&state.input_buffer);

    if state.input_cursor.offset == 0 {
        return false;
    }

    state.input_cursor.offset =
        previous_char_boundary(&state.input_buffer, state.input_cursor.offset);
    state.input_cursor.clear_goal_column();
    true
}

fn move_input_cursor_right(state: &mut AppState) -> bool {
    state.input_cursor = state.input_cursor.clamped_to_buffer(&state.input_buffer);

    if state.input_cursor.offset >= state.input_buffer.len() {
        return false;
    }

    state.input_cursor.offset = next_char_boundary(&state.input_buffer, state.input_cursor.offset);
    state.input_cursor.clear_goal_column();
    true
}

fn move_input_cursor_to_comment_start(state: &mut AppState) -> bool {
    state.input_cursor = state.input_cursor.clamped_to_buffer(&state.input_buffer);

    if state.input_cursor.offset == 0 {
        state.input_cursor.clear_goal_column();
        return false;
    }

    state.input_cursor.offset = 0;
    state.input_cursor.clear_goal_column();
    true
}

fn move_input_cursor_to_comment_end(state: &mut AppState) -> bool {
    state.input_cursor = state.input_cursor.clamped_to_buffer(&state.input_buffer);
    let end = state.input_buffer.len();

    if state.input_cursor.offset == end {
        state.input_cursor.clear_goal_column();
        return false;
    }

    state.input_cursor.offset = end;
    state.input_cursor.clear_goal_column();
    true
}

fn move_input_cursor_vertically(state: &mut AppState, direction: isize) -> bool {
    state.input_cursor = state.input_cursor.clamped_to_buffer(&state.input_buffer);

    if state.input_buffer.is_empty() {
        return false;
    }

    let line_start = line_start_for_cursor(&state.input_buffer, state.input_cursor.offset);
    let line_end = line_end_for_start(&state.input_buffer, line_start);
    let current_column =
        char_column_for_offset(&state.input_buffer, line_start, state.input_cursor.offset);
    let goal_column = state.input_cursor.goal_column.unwrap_or(current_column);

    let target_start = if direction.is_negative() {
        previous_line_start(&state.input_buffer, line_start)
    } else {
        next_line_start(&state.input_buffer, line_end)
    };

    let Some(target_start) = target_start else {
        return false;
    };

    let target_end = line_end_for_start(&state.input_buffer, target_start);
    let target_line = &state.input_buffer[target_start..target_end];
    let target_column = goal_column.min(target_line.chars().count());
    let target_offset = target_start + byte_offset_for_char_column(target_line, target_column);

    if state.input_cursor.offset == target_offset {
        state.input_cursor.goal_column = Some(goal_column);
        return false;
    }

    state.input_cursor.offset = target_offset;
    state.input_cursor.goal_column = Some(goal_column);
    true
}

fn key_event_for_press_event(event: &Event) -> Option<KeyEvent> {
    match event {
        Event::Key(key) if key.kind == KeyEventKind::Press => Some(*key),
        _ => None,
    }
}

fn key_event_for_press_or_repeat_event(event: &Event) -> Option<KeyEvent> {
    match event {
        Event::Key(key) if matches!(key.kind, KeyEventKind::Press | KeyEventKind::Repeat) => {
            Some(*key)
        }
        _ => None,
    }
}

fn keybind_action_accepts_repeat(action: KeybindAction) -> bool {
    matches!(
        action,
        KeybindAction::Up
            | KeybindAction::Down
            | KeybindAction::Prev
            | KeybindAction::Next
            | KeybindAction::Parent
            | KeybindAction::Child
    )
}

fn key_code_accepts_repeat_in_normal_mode(key_code: KeyCode) -> bool {
    matches!(
        key_code,
        KeyCode::Char(' ') | KeyCode::PageUp | KeyCode::PageDown | KeyCode::Home | KeyCode::End
    )
}

#[cfg(test)]
fn key_code_for_press_event(event: &Event) -> Option<KeyCode> {
    key_event_for_press_event(event).map(|key| key.code)
}

#[cfg(test)]
fn key_code_for_press_or_repeat_event(event: &Event) -> Option<KeyCode> {
    key_event_for_press_or_repeat_event(event).map(|key| key.code)
}

fn should_rerender_on_event(event: &Event) -> bool {
    matches!(event, Event::Resize(_, _))
}

fn handle_paste_event(state: &mut AppState, pasted: &str) -> bool {
    if pasted.is_empty() || !matches!(state.input_mode, InputMode::Editing { .. }) {
        return false;
    }

    // Bracketed paste arrives raw: xterm/VTE send line breaks as `\r` and
    // Windows clipboards carry `\r\n`, while the editor splits on `\n` only.
    let pasted = pasted.replace("\r\n", "\n").replace('\r', "\n");
    insert_text_at_input_cursor(state, &pasted)
}

fn handle_mouse_event(state: &mut AppState, mouse_event: MouseEvent) -> bool {
    if !matches!(state.input_mode, InputMode::Normal) || is_recap_mode(state) {
        return false;
    }

    if !rect_contains(state.code_rect, mouse_event.column, mouse_event.row) {
        return false;
    }

    if state.content_height <= state.viewport_height {
        return false;
    }

    match mouse_event.kind {
        MouseEventKind::ScrollUp => {
            scroll_up_by(state, MOUSE_WHEEL_SCROLL_LINES);
            true
        }
        MouseEventKind::ScrollDown => {
            scroll_down_by(state, MOUSE_WHEEL_SCROLL_LINES);
            true
        }
        _ => false,
    }
}

fn is_recap_mode(state: &AppState) -> bool {
    matches!(state.input_mode, InputMode::Normal)
        && (state.remaining_blocks == 0
            || state.onboarding.as_ref().is_some_and(|plan| plan.finished))
}

fn recap_done_key(keybinds: &TuiKeybindsConfig) -> char {
    keybinds.recap_done
}

fn recap_done_action_text(keybinds: &TuiKeybindsConfig) -> String {
    format_key_action(recap_done_key(keybinds), "choose scope")
}

/// Recap keys for the current session; a focused pass with a remainder adds
/// Enter (continue the full review) and, when another pass could pick
/// something, the focused-pass key.
fn recap_action_for_state(state: &AppState, key_code: KeyCode) -> Option<RecapAction> {
    let continuation = pass_continuation(state);

    match (key_code, continuation) {
        (
            KeyCode::Enter,
            Some(PassContinuation::FullReview | PassContinuation::FullReviewOrNextPass),
        ) => Some(RecapAction::ContinueFullReview),
        (KeyCode::Char(key), Some(PassContinuation::FullReviewOrNextPass))
            if key == state.keybinds.focused_pass =>
        {
            Some(RecapAction::NextFocusedPass)
        }
        _ => recap_action_for_key_code(&state.keybinds, key_code),
    }
}

fn recap_action_for_key_code(
    keybinds: &TuiKeybindsConfig,
    key_code: KeyCode,
) -> Option<RecapAction> {
    if matches!(key_code, KeyCode::Esc)
        || matches!(
            keybind_action_for_key_code(keybinds, key_code),
            Some(KeybindAction::Quit)
        )
    {
        return Some(RecapAction::Exit);
    }

    matches!(key_code, KeyCode::Char(ch) if ch == recap_done_key(keybinds))
        .then_some(RecapAction::ReviewSomethingElse)
}

fn usize_to_u16_saturating(value: usize) -> u16 {
    u16::try_from(value).unwrap_or(u16::MAX)
}

fn usize_to_u32_saturating(value: usize) -> u32 {
    u32::try_from(value).unwrap_or(u32::MAX)
}

fn handle_parent(state: &mut AppState) {
    if state.onboarding.is_some() {
        return;
    }

    let previous_current = state.navigator.current_id();

    if previous_current == state.navigator.tree.root() {
        return;
    }

    state.navigator.ascend();
    state.scroll_offset = 0;
    set_focus_for_current_node(state, Some(previous_current));
    sync_speed_read_focus(state);
}

fn handle_child(state: &mut AppState) {
    if state.onboarding.is_some() {
        return;
    }

    let current = state.navigator.current_id();

    match state.navigator.tree.node(current).kind {
        TreeNodeKind::Root => {
            let root_children = visible_root_children(state);
            reseat_root_cursor(state, &root_children);

            if let Some(target) = state.root_cursor {
                state.navigator.set_current(target);
                state.scroll_offset = 0;
                set_focus_for_current_node(state, None);
                sync_speed_read_focus(state);
            }
        }
        TreeNodeKind::Directory => {
            let dir_children = visible_directory_children(state, current);
            reseat_directory_cursor(state, current, &dir_children);

            if let Some(target) = state.navigator.directory_cursor(current) {
                state.navigator.set_current(target);
                state.scroll_offset = 0;
                set_focus_for_current_node(state, None);
                sync_speed_read_focus(state);
            }
        }
        TreeNodeKind::File | TreeNodeKind::Block => {
            if state.navigator.first_visible_child(current).is_none()
                && state.navigator.tree.node(current).children.is_empty()
            {
                let _ = expand_current_node_children(state, current);
            }

            state.navigator.descend();
            state.scroll_offset = 0;
            set_focus_for_current_node(state, None);
            sync_speed_read_focus(state);
        }
    }
}

/// Splits `node_id` into its child-navigation blocks, inserts the new ones as
/// tree children, and returns whether it inserted any. It skips blocks the
/// tree already has as nodes, such as members a scanner emits as siblings of
/// a non-container parent (a Zig union's fields and methods).
fn expand_current_node_children(state: &mut AppState, node_id: TreeNodeId) -> bool {
    let node = state.navigator.tree.node(node_id);

    let Some(block) = node.block.as_ref() else {
        return false;
    };

    let Some(language) = node.language else {
        return false;
    };

    let Ok(sub_splitter::SubSplitResult {
        blocks: child_blocks,
        ..
    }) = sub_splitter::child_navigation_split(block, language)
    else {
        return false;
    };

    let new_child_blocks = child_blocks
        .into_iter()
        .filter(|child| {
            state
                .navigator
                .tree
                .find_block_node(&node.path, child)
                .is_none()
        })
        .collect::<Vec<_>>();

    if new_child_blocks.is_empty() {
        return false;
    }

    let previous_remaining = state.reviewable_nodes.len();
    state.reviewable_nodes.remove(&node_id);
    let parent_was_commented = state.commented_nodes.remove(&node_id);
    let parent_was_skipped = state.skipped_nodes.remove(&node_id);

    let inserted_ids = state
        .navigator
        .tree
        .insert_block_children(node_id, new_child_blocks);

    for child_id in &inserted_ids {
        state.reviewable_nodes.insert(*child_id);

        if parent_was_commented {
            state.commented_nodes.insert(*child_id);
        } else if parent_was_skipped {
            state.skipped_nodes.insert(*child_id);
        }
    }

    state
        .navigator
        .replace_visible_block_with_blocks(node_id, inserted_ids.iter().copied());
    refresh_review_state_after_refinement(state, previous_remaining, node_id, &inserted_ids);
    state.content_frame_cache.clear();

    true
}

fn refresh_review_state_after_refinement(
    state: &mut AppState,
    previous_remaining: usize,
    parent: TreeNodeId,
    children: &[TreeNodeId],
) {
    let next_remaining = state.reviewable_nodes.len();

    if next_remaining >= previous_remaining {
        let delta = next_remaining - previous_remaining;
        state.total_blocks = state.total_blocks.saturating_add(delta);
        state.initial_remaining_blocks = state.initial_remaining_blocks.saturating_add(delta);
    } else {
        let delta = previous_remaining - next_remaining;
        state.total_blocks = state.total_blocks.saturating_sub(delta);
        state.initial_remaining_blocks = state.initial_remaining_blocks.saturating_sub(delta);
    }

    state.remaining_blocks = next_remaining;

    if let Some(index) = state.ai.priority_prefix.iter().position(|id| *id == parent) {
        state
            .ai
            .priority_prefix
            .splice(index..=index, children.iter().copied());
    }

    if !state
        .review_order
        .replace_with_children(&state.navigator.tree, parent, children)
    {
        state.review_order = ReviewOrder::from_tree_with_priority_prefix(
            &state.navigator.tree,
            &state.reviewable_nodes,
            &state.ai.priority_prefix,
        );
    }
}

fn handle_scroll_line_up(state: &mut AppState) {
    let current = state.navigator.current_id();

    match state.navigator.tree.node(current).kind {
        TreeNodeKind::Root => move_root_cursor(state, -1),
        TreeNodeKind::Directory => move_directory_cursor(state, current, -1),
        TreeNodeKind::File | TreeNodeKind::Block => scroll_up_by(state, 1),
    }
}

fn handle_scroll_line_down(state: &mut AppState) {
    let current = state.navigator.current_id();

    match state.navigator.tree.node(current).kind {
        TreeNodeKind::Root => move_root_cursor(state, 1),
        TreeNodeKind::Directory => move_directory_cursor(state, current, 1),
        TreeNodeKind::File | TreeNodeKind::Block => scroll_down_by(state, 1),
    }
}

fn handle_prev(state: &mut AppState) {
    if let Some(plan) = &state.onboarding {
        let current = state.navigator.current_id();
        let previous = plan
            .cards
            .iter()
            .take_while(|card| card.node_id != current)
            .filter(|card| state.reviewable_nodes.contains(&card.node_id))
            .last()
            .map(|card| card.node_id);

        if let Some(previous) = previous {
            state.navigator.set_current(previous);
            state.scroll_offset = 0;
            set_focus_for_current_node(state, None);
            sync_speed_read_focus(state);
        }

        return;
    }

    if state.navigator.current_id() == state.navigator.tree.root() {
        return;
    }

    state.navigator.move_prev();
    state.scroll_offset = 0;
    set_focus_for_current_node(state, None);
    sync_speed_read_focus(state);
}

fn mark_focused_block_temporarily_skipped(state: &mut AppState) {
    let Some(block_id) = state.focus_block else {
        return;
    };

    if state.reviewable_nodes.contains(&block_id) && !state.commented_nodes.contains(&block_id) {
        state.skipped_nodes.insert(block_id);
    }
}

fn handle_next(state: &mut AppState) {
    if state.onboarding.is_some() {
        handle_advance_review_target(state);
        return;
    }

    if state.navigator.current_id() == state.navigator.tree.root() {
        handle_child(state);
        return;
    }

    mark_focused_block_temporarily_skipped(state);
    state.navigator.move_next();
    state.scroll_offset = 0;
    set_focus_for_current_node(state, None);
    sync_speed_read_focus(state);
}

fn handle_scroll_page_up(state: &mut AppState) {
    let scroll_amount = state.viewport_height.saturating_sub(1);
    scroll_up_by(state, scroll_amount);
}

fn handle_scroll_page_down(state: &mut AppState) {
    let scroll_amount = state.viewport_height.saturating_sub(1);
    scroll_down_by(state, scroll_amount);
}

fn scroll_up_by(state: &mut AppState, scroll_amount: u16) {
    state.scroll_offset = state.scroll_offset.saturating_sub(scroll_amount);
}

fn scroll_down_by(state: &mut AppState, scroll_amount: u16) {
    state.scroll_offset = state
        .scroll_offset
        .saturating_add(scroll_amount)
        .min(max_scroll_offset(state));
}

fn max_scroll_offset(state: &AppState) -> u16 {
    state.content_height.saturating_sub(state.viewport_height)
}

fn node_contains_block(tree: &Tree, node_id: TreeNodeId, block_id: TreeNodeId) -> bool {
    let mut current = Some(block_id);

    while let Some(current_id) = current {
        if current_id == node_id {
            return true;
        }

        current = tree.parent(current_id);
    }

    false
}

fn first_focusable_descendant_block(state: &AppState, node_id: TreeNodeId) -> Option<TreeNodeId> {
    let tree = &state.navigator.tree;
    let mut stack = vec![node_id];
    let mut best = None;

    while let Some(candidate_id) = stack.pop() {
        if !state.navigator.is_visible(candidate_id) {
            continue;
        }

        let candidate = tree.node(candidate_id);

        if state.navigator.is_visible_block(candidate_id) {
            let candidate_start = candidate
                .block
                .as_ref()
                .map(|block| block.start_line)
                .unwrap_or(usize::MAX);
            let is_better = match best {
                Some(best_id) => {
                    let best_node = tree.node(best_id);
                    let best_start = best_node
                        .block
                        .as_ref()
                        .map(|block| block.start_line)
                        .unwrap_or(usize::MAX);

                    (candidate.path.as_str(), candidate_start)
                        < (best_node.path.as_str(), best_start)
                }
                None => true,
            };

            if is_better {
                best = Some(candidate_id);
            }
        }

        for child in candidate.children.iter().rev() {
            stack.push(*child);
        }
    }

    best
}

fn focus_block_for_node(
    state: &AppState,
    node_id: TreeNodeId,
    preferred_child: Option<TreeNodeId>,
) -> Option<TreeNodeId> {
    let tree = &state.navigator.tree;

    match tree.node(node_id).kind {
        TreeNodeKind::Root | TreeNodeKind::Directory => None,
        TreeNodeKind::Block => preferred_child
            .filter(|child| {
                matches!(tree.node(*child).kind, TreeNodeKind::Block)
                    && node_contains_block(tree, node_id, *child)
            })
            .or(Some(node_id)),
        TreeNodeKind::File => preferred_child
            .filter(|child| {
                matches!(tree.node(*child).kind, TreeNodeKind::Block)
                    && node_contains_block(tree, node_id, *child)
            })
            .or_else(|| first_focusable_descendant_block(state, node_id)),
    }
}

fn set_focus_for_current_node(state: &mut AppState, preferred_child: Option<TreeNodeId>) {
    let previous_focus = state.focus_block;
    let current = state.navigator.current_id();
    state.focus_block = focus_block_for_node(state, current, preferred_child);
    state.pending_focus_scroll = matches!(
        state.navigator.tree.node(current).kind,
        TreeNodeKind::File | TreeNodeKind::Block
    ) && state.focus_block.is_some();

    if state.focus_block != previous_focus {
        cancel_ai_suggestion(state);
    }
}

fn clear_focus_scroll(state: &mut AppState) {
    let previous_focus = state.focus_block;
    state.focus_block = None;
    state.pending_focus_scroll = false;

    if previous_focus.is_some() {
        cancel_ai_suggestion(state);
    }
}

fn scroll_offset_for_focus_range(
    focus_row_range: &std::ops::Range<usize>,
    viewport_height: u16,
    total_lines: usize,
) -> u16 {
    if viewport_height == 0 || total_lines <= usize::from(viewport_height) {
        return 0;
    }

    let focus_start = focus_row_range.start.min(total_lines.saturating_sub(1));
    let focus_end = focus_row_range
        .end
        .max(focus_start.saturating_add(1))
        .min(total_lines);
    let focus_height = focus_end.saturating_sub(focus_start);
    let viewport_height = usize::from(viewport_height);

    let target = if focus_height > viewport_height {
        focus_start
    } else {
        focus_start.saturating_sub((viewport_height.saturating_sub(focus_height)) / 2)
    };

    let max_scroll = total_lines.saturating_sub(viewport_height);
    usize_to_u16_saturating(target.min(max_scroll))
}

fn rect_contains(rect: Rect, column: u16, row: u16) -> bool {
    if rect.width == 0 || rect.height == 0 {
        return false;
    }

    let right = rect.x.saturating_add(rect.width);
    let bottom = rect.y.saturating_add(rect.height);
    column >= rect.x && column < right && row >= rect.y && row < bottom
}

fn visible_root_children(state: &AppState) -> Vec<TreeNodeId> {
    let root = state.navigator.tree.root();

    state
        .navigator
        .tree
        .node(root)
        .children
        .iter()
        .copied()
        .filter(|child| state.navigator.is_visible(*child))
        .collect()
}

/// Keeps the root cursor on a visible root row, re-seating it onto the first
/// one when its row disappeared (for example, its file was fully approved).
fn reseat_root_cursor(state: &mut AppState, root_children: &[TreeNodeId]) {
    if !state
        .root_cursor
        .is_some_and(|cursor| root_children.contains(&cursor))
    {
        state.root_cursor = root_children.first().copied();
    }
}

/// Scroll offset that keeps `rows` in the viewport, moving it as little as
/// possible; a range taller than the viewport shows its first row.
fn scroll_offset_to_keep_rows_visible(
    current_scroll_offset: u16,
    viewport_height: u16,
    rows: std::ops::Range<usize>,
    total_rows: usize,
) -> u16 {
    if viewport_height == 0 || total_rows <= usize::from(viewport_height) {
        return 0;
    }

    let viewport_height = usize::from(viewport_height);
    let current_top = usize::from(current_scroll_offset);
    let next_top = if rows.start < current_top {
        rows.start
    } else if rows.end > current_top.saturating_add(viewport_height) {
        rows.end.saturating_sub(viewport_height).min(rows.start)
    } else {
        current_top
    };
    let max_scroll = total_rows.saturating_sub(viewport_height);
    usize_to_u16_saturating(next_top.min(max_scroll))
}

/// The rows a listing occupies in a `code_width` pane. Like `ui`, a listing
/// taller than the viewport gives up one column to the scrollbar.
fn listing_rows(lines: Vec<Line<'static>>, code_width: u16, viewport_height: u16) -> WrappedRows {
    let full_width = code_width.max(1);
    let rows = wrap_lines_into_rows(lines.clone(), full_width);

    if rows.rows.len() <= usize::from(viewport_height) {
        return rows;
    }

    wrap_lines_into_rows(lines, full_width.saturating_sub(1).max(1))
}

fn ensure_root_cursor_visible(state: &mut AppState, root_children: &[TreeNodeId]) {
    let RootViewLines {
        lines,
        first_entry_line,
    } = root_view_lines(state, root_children, &UiPalette::default());
    let rows = listing_rows(lines, state.code_rect.width, state.viewport_height);
    let total_rows = rows.rows.len();
    let selected_rows = state
        .root_cursor
        .and_then(|id| root_children.iter().position(|&child| child == id))
        .and_then(|index| {
            let line = first_entry_line.saturating_add(index);
            rows.row_range(&(line..line.saturating_add(1)))
        });

    let Some(selected_rows) = selected_rows else {
        if total_rows <= usize::from(state.viewport_height) {
            state.scroll_offset = 0;
        }

        return;
    };

    state.scroll_offset = scroll_offset_to_keep_rows_visible(
        state.scroll_offset,
        state.viewport_height,
        selected_rows,
        total_rows,
    );
}

fn move_root_cursor(state: &mut AppState, offset: isize) {
    let root_children = visible_root_children(state);

    if root_children.is_empty() {
        state.root_cursor = None;
        state.scroll_offset = 0;
        return;
    }

    reseat_root_cursor(state, &root_children);
    let current = state
        .root_cursor
        .and_then(|id| root_children.iter().position(|&child| child == id))
        .unwrap_or(0);
    let last_index = root_children.len().saturating_sub(1);
    let next = current
        .checked_add_signed(offset)
        .unwrap_or(if offset.is_negative() { 0 } else { last_index })
        .min(last_index);
    state.root_cursor = root_children.get(next).copied();
    ensure_root_cursor_visible(state, &root_children);
}

fn handle_action(
    session: &mut TerminalSession,
    context: &TrueflowContext,
    state: &mut AppState,
    verdict: Verdict,
) -> Result<()> {
    handle_action_with(state, verdict, |action, state| {
        execute_action(session, context, state, action)
    })
}

fn visible_directory_children(state: &AppState, dir_id: TreeNodeId) -> Vec<TreeNodeId> {
    state
        .navigator
        .tree
        .node(dir_id)
        .children
        .iter()
        .copied()
        .filter(|id| state.navigator.is_visible(*id))
        .collect()
}

fn reseat_directory_cursor(state: &mut AppState, dir_id: TreeNodeId, children: &[TreeNodeId]) {
    let valid = state
        .navigator
        .directory_cursor(dir_id)
        .filter(|id| children.contains(id))
        .or_else(|| children.first().copied());
    state.navigator.set_directory_cursor(dir_id, valid);
}

fn move_directory_cursor(state: &mut AppState, dir_id: TreeNodeId, offset: isize) {
    let children = visible_directory_children(state, dir_id);

    if children.is_empty() {
        state.navigator.set_directory_cursor(dir_id, None);
        state.scroll_offset = 0;
        return;
    }

    reseat_directory_cursor(state, dir_id, &children);
    let current = state
        .navigator
        .directory_cursor(dir_id)
        .and_then(|id| children.iter().position(|&child| child == id))
        .unwrap_or(0);
    let last_index = children.len().saturating_sub(1);
    let next = current
        .checked_add_signed(offset)
        .unwrap_or(if offset.is_negative() { 0 } else { last_index })
        .min(last_index);
    state
        .navigator
        .set_directory_cursor(dir_id, children.get(next).copied());

    if state.viewport_height > 0 {
        state.scroll_offset = scroll_offset_to_keep_rows_visible(
            state.scroll_offset,
            state.viewport_height,
            next..next.saturating_add(1),
            children.len().max(usize::from(state.content_height)),
        );
    }
}

fn action_target_node_id(state: &mut AppState) -> TreeNodeId {
    let current = state.navigator.current_id();

    match state.navigator.tree.node(current).kind {
        TreeNodeKind::Root => {
            let root_children = visible_root_children(state);
            reseat_root_cursor(state, &root_children);
            state.root_cursor.unwrap_or(current)
        }
        TreeNodeKind::Directory => {
            let dir_children = visible_directory_children(state, current);
            reseat_directory_cursor(state, current, &dir_children);
            state.navigator.directory_cursor(current).unwrap_or(current)
        }
        TreeNodeKind::File | TreeNodeKind::Block => current,
    }
}

fn handle_action_with<F>(state: &mut AppState, verdict: Verdict, on_action: F) -> Result<()>
where
    F: FnOnce(PendingAction, &mut AppState) -> Result<()>,
{
    let target_id = action_target_node_id(state);
    let action = PendingAction::from_node(&state.navigator.tree, target_id, verdict);

    if let Some(count) = batch_confirmation_count_for_action(state, &action) {
        state.input_mode = InputMode::ConfirmBatch { action, count };
    } else {
        on_action(action, state)?;
    }

    Ok(())
}

fn batch_confirmation_count_for_action(state: &AppState, action: &PendingAction) -> Option<usize> {
    let PendingAction::Batch { node_id, .. } = action else {
        return None;
    };

    let count = state.navigator.count_visible_descendant_blocks(*node_id);
    state.confirm_batch.should_confirm(count).then_some(count)
}

fn handle_note_action(state: &mut AppState) -> Result<()> {
    state.speed_read.pause();
    let target_id = action_target_node_id(state);
    let action = PendingAction::from_node(&state.navigator.tree, target_id, Verdict::Comment);
    let draft = current_comment_draft(state);
    state.input_mode = InputMode::Editing { action };
    state.input_buffer.clear();
    state.input_draft = draft;
    state.input_cursor.reset();
    clear_editing_validation(state);
    Ok(())
}

fn current_comment_draft(state: &AppState) -> Option<String> {
    state
        .ai
        .current_suggestion_sentence()
        .map(str::trim)
        .filter(|sentence| !sentence.is_empty())
        .map(str::to_string)
}

fn handle_editing_submit(
    session: &mut TerminalSession,
    context: &TrueflowContext,
    state: &mut AppState,
) -> Result<()> {
    handle_editing_submit_with(state, |action, state| {
        execute_action(session, context, state, action)
    })
}

fn handle_editing_submit_with<F>(state: &mut AppState, on_action: F) -> Result<()>
where
    F: FnOnce(PendingAction, &mut AppState) -> Result<()>,
{
    let Some(submit) = editing_submit_decision(&state.input_mode, &state.input_buffer) else {
        return Ok(());
    };

    match submit {
        EditingSubmitDecision::Empty => {
            state.editing_validation = Some(EditingValidation::NoteRequired);
        }
        EditingSubmitDecision::Ready(action) => {
            clear_editing_validation(state);

            if let Some(count) = batch_confirmation_count_for_action(state, &action) {
                state.input_buffer.clear();
                state.input_draft = None;
                state.input_cursor.reset();
                state.input_mode = InputMode::ConfirmBatch { action, count };
            } else {
                on_action(action, state)?;
                state.input_mode = InputMode::Normal;
                state.input_buffer.clear();
                state.input_draft = None;
                state.input_cursor.reset();
            }
        }
    }

    Ok(())
}

fn handle_editing_cancel(state: &mut AppState) {
    clear_editing_validation(state);

    if state.input_buffer.is_empty() {
        state.input_mode = InputMode::Normal;
        state.input_draft = None;
        state.input_cursor.reset();
    } else {
        state.input_buffer.clear();
        state.input_draft = None;
        state.input_cursor.reset();
    }
}

fn handle_confirm_batch(
    session: &mut TerminalSession,
    context: &TrueflowContext,
    state: &mut AppState,
) -> Result<()> {
    handle_confirm_batch_with(state, |action, state| {
        execute_action(session, context, state, action)
    })
}

fn handle_confirm_batch_with<F>(state: &mut AppState, on_action: F) -> Result<()>
where
    F: FnOnce(PendingAction, &mut AppState) -> Result<()>,
{
    let action = match &state.input_mode {
        InputMode::ConfirmBatch { action, .. } => action.clone(),
        _ => return Ok(()),
    };
    state.input_mode = InputMode::Normal;
    state.input_draft = None;
    let result = on_action(action.clone(), state);

    if result.is_err() {
        reopen_editor_for_comment(state, action);
    }

    result
}

fn handle_confirm_cancel(state: &mut AppState) {
    state.input_draft = None;

    if let InputMode::ConfirmBatch { action, .. } = std::mem::take(&mut state.input_mode) {
        reopen_editor_for_comment(state, action);
    }
}

/// Returns to the note editor with a comment action's typed note when its
/// batch confirmation is cancelled or its save fails, so the note is never
/// discarded; other actions leave the input mode as it is.
fn reopen_editor_for_comment(state: &mut AppState, action: PendingAction) {
    let Some(note) = action.comment_note() else {
        return;
    };

    state.input_buffer = note.to_string();
    state.input_cursor = InputCursor {
        offset: note.len(),
        goal_column: None,
    };
    state.input_mode = InputMode::Editing { action };
}

/// Records the outcome of saving a review. A failed save (signing cancelled,
/// unresolvable revision, store write error) must not end the session: the
/// input mode and any typed note stay as they are and the error is shown
/// until the next key press.
fn record_action_result(state: &mut AppState, result: Result<()>) {
    if let Err(error) = result {
        state.action_error = Some(format!("Save failed: {}", single_line_error(&error)));
    }
}

/// Clears a shown save failure; returns whether one was shown.
fn clear_action_error(state: &mut AppState) -> bool {
    state.action_error.take().is_some()
}

fn execute_action(
    session: &mut TerminalSession,
    context: &TrueflowContext,
    state: &mut AppState,
    action: PendingAction,
) -> Result<()> {
    execute_action_with(state, action, |batch| {
        let noninteractive_batch = batch.clone();

        execute_mark_for_tui(
            move || mark::run_batch_with_noninteractive_signing(context, noninteractive_batch),
            || session.suspend(|| mark::run_batch(context, batch)),
        )
    })
}

fn execute_mark_for_tui<F, G>(run_noninteractive: F, run_with_terminal_suspend: G) -> Result<()>
where
    F: FnOnce() -> Result<()>,
    G: FnOnce() -> Result<()>,
{
    match run_noninteractive() {
        Ok(()) => Ok(()),
        Err(error) if mark::is_noninteractive_signing_failure(&error) => {
            run_with_terminal_suspend()
        }
        Err(error) => Err(error),
    }
}

fn execute_action_with<F>(state: &mut AppState, action: PendingAction, run_mark: F) -> Result<()>
where
    F: FnOnce(Vec<mark::MarkParams>) -> Result<()>,
{
    let (node_id, verdict, note) = match action {
        PendingAction::Single {
            node_id,
            verdict,
            note,
        }
        | PendingAction::Batch {
            node_id,
            verdict,
            note,
        } => (node_id, verdict, note),
    };

    let current_before = state.navigator.current_id();
    let acting_on_listing_entry = current_before != node_id
        && matches!(
            state.navigator.tree.node(current_before).kind,
            TreeNodeKind::Root | TreeNodeKind::Directory
        );
    let next_id = if matches!(verdict, Verdict::Comment) || acting_on_listing_entry {
        Some(current_before)
    } else {
        compute_next_review_target(state, node_id)
    };
    let batch = mark_params_for_action(state, node_id, verdict.clone(), note)?;
    cancel_ai_suggestion(state);
    run_mark(batch)?;

    let impact = apply_action_locally(state, node_id, &verdict, next_id);

    if acting_on_listing_entry && state.remaining_blocks == 0 {
        state.navigator.jump_root();
    }

    state.session_recap.record_action(&verdict, impact);
    Ok(())
}

/// The marks that record `verdict` on `node_id`, shaped by
/// [`review_session::action_record_shape`] so that an approval covers
/// exactly the blocks the session removes.
fn mark_params_for_action(
    state: &mut AppState,
    node_id: TreeNodeId,
    verdict: Verdict,
    note: Option<String>,
) -> Result<Vec<mark::MarkParams>> {
    let shape = match state.onboarding {
        Some(_) => {
            anyhow::ensure!(
                state.reviewable_nodes.contains(&node_id)
                    && matches!(state.navigator.tree.node(node_id).kind, TreeNodeKind::Block),
                "onboarding actions may only mark a selected pending card"
            );

            review_session::ActionRecordShape::Node
        }
        None => review_session::action_record_shape(
            &state.navigator,
            node_id,
            &verdict,
            review_tree_content(&state.review_scope),
        ),
    };

    match shape {
        review_session::ActionRecordShape::Node => {
            Ok(vec![node_mark_params(state, node_id, verdict, note)?])
        }
        review_session::ActionRecordShape::Blocks(block_ids) => block_ids
            .into_iter()
            .map(|block_id| node_mark_params(state, block_id, verdict.clone(), note.clone()))
            .collect(),
    }
}

fn review_tree_content(scope: &ScopePreset) -> review_session::ReviewTreeContent {
    match scope {
        ScopePreset::All => review_session::ReviewTreeContent::FullScan,
        ScopePreset::MainDiff
        | ScopePreset::DirtyWorktree
        | ScopePreset::Commit { .. }
        | ScopePreset::RevisionRange { .. } => review_session::ReviewTreeContent::Diff,
    }
}

fn node_mark_params(
    state: &mut AppState,
    node_id: TreeNodeId,
    verdict: Verdict,
    note: Option<String>,
) -> Result<mark::MarkParams> {
    let node = state.navigator.tree.node(node_id);
    let (fingerprint, target_kind) = fingerprint_and_target_kind_for_node(node);

    let path_hint = if node.path.is_root() {
        None
    } else {
        Some(node.path.clone())
    };

    let comment_capture =
        if matches!(verdict, Verdict::Comment) && node_id == state.navigator.current_id() {
            state
                .rendered_comment_capture
                .as_ref()
                .filter(|capture| capture.node_id == node_id)
                .cloned()
        } else {
            None
        };
    let (comment_scope, comment_context) =
        comment_capture
            .as_ref()
            .map_or((None, None), |capture| match &capture.presentation {
                CommentPresentation::FullBlock => (None, None),
                CommentPresentation::Scoped { scope, context } => {
                    (Some(scope.clone()), Some(context.clone()))
                }
            });
    let line_hint = node
        .block
        .as_ref()
        .map(|block| usize_to_u32_saturating(block.start_line))
        .or_else(|| comment_scope.as_ref().map(|scope| scope.start_line));
    let comment_anchor = comment_capture
        .as_ref()
        .map(|capture| {
            decorate_comment_anchor_for_action(state, &capture.anchor, path_hint.as_ref())
        })
        .transpose()?
        .flatten();
    // A base-only diff block is reviewed as the comparison's deletion of it.
    let node_change = node.change;
    let deletion = match node_change {
        ReviewedBlockChange::Content => None,
        ReviewedBlockChange::Deleted => Some(BlockDeletion {
            head_revision: review_scope_revision(state)?.context(
                "reviewing a deleted block needs the commit at the head of the reviewed comparison",
            )?,
        }),
    };
    let provenance = historical_mark_provenance(state, node_change)?;

    Ok(mark::MarkParams {
        fingerprint,
        target_kind: Some(target_kind),
        verdict,
        check: ReviewCheck::review(),
        note,
        path: path_hint,
        line: line_hint,
        comment_scope,
        comment_context,
        comment_anchor,
        deletion,
        provenance,
    })
}

fn decorate_comment_anchor_for_action(
    state: &AppState,
    selection: &CommentAnchorSelection,
    path_hint: Option<&RepoPath>,
) -> Result<Option<CommentAnchor>> {
    let Some(path) = path_hint.cloned() else {
        return Ok(None);
    };

    let Some(revision) = review_scope_revision(state)? else {
        return Ok(None);
    };

    Ok(Some(match selection {
        CommentAnchorSelection::Source {
            start_line,
            end_line,
        } => CommentAnchor::Source(SourceCommentAnchor {
            revision,
            path,
            start_line: *start_line,
            end_line: *end_line,
        }),
        CommentAnchorSelection::Diff { rows } => CommentAnchor::Diff(DiffCommentAnchor {
            revision,
            path,
            rows: rows.clone(),
        }),
    }))
}

fn historical_mark_provenance(
    state: &AppState,
    change: ReviewedBlockChange,
) -> Result<Option<mark::MarkProvenance>> {
    let revision = match (&state.review_scope, change) {
        (ScopePreset::Commit { id, .. }, ReviewedBlockChange::Content) => Some(
            resolve_review_scope_revision(id, state.repo_root.as_deref())?,
        ),
        (ScopePreset::Commit { id, .. }, ReviewedBlockChange::Deleted) => {
            let head = resolve_review_scope_revision(id, state.repo_root.as_deref())?;
            let base =
                resolve_review_scope_revision(&format!("{id}~1"), state.repo_root.as_deref())
                    .unwrap_or(head);

            Some(base)
        }
        (ScopePreset::RevisionRange { end, .. }, ReviewedBlockChange::Content) => Some(
            resolve_review_scope_revision(end, state.repo_root.as_deref())?,
        ),
        (ScopePreset::RevisionRange { start, .. }, ReviewedBlockChange::Deleted) => Some(
            resolve_review_scope_revision(start, state.repo_root.as_deref())?,
        ),
        (ScopePreset::All | ScopePreset::MainDiff | ScopePreset::DirtyWorktree, _) => None,
    };

    Ok(revision.map(|revision| mark::MarkProvenance {
        repo_ref: crate::store::RepoRef::Vcs {
            system: crate::store::VcsSystem::Git,
            revision,
        },
        block_state: crate::store::BlockState::Committed,
    }))
}

fn review_scope_revision(state: &AppState) -> Result<Option<crate::store::CommitId>> {
    match &state.review_scope {
        ScopePreset::Commit { id, .. } => Ok(Some(resolve_review_scope_revision(
            id,
            state.repo_root.as_deref(),
        )?)),
        ScopePreset::RevisionRange { end, .. } => Ok(Some(resolve_review_scope_revision(
            end,
            state.repo_root.as_deref(),
        )?)),
        ScopePreset::All | ScopePreset::MainDiff | ScopePreset::DirtyWorktree => {
            Ok(vcs::snapshot_from_workdir().repo_ref_revision)
        }
    }
}

fn resolve_review_scope_revision(
    revision: &str,
    repo_root: Option<&Path>,
) -> Result<crate::store::CommitId> {
    let resolved = match repo_root {
        Some(repo_root) => gix::open(repo_root)
            .with_context(|| format!("failed to open git repository at {}", repo_root.display()))
            .and_then(|repo| vcs::resolve_commit_id_in_repo(&repo, revision)),
        None => vcs::resolve_commit_id_from_workdir(revision),
    };

    match resolved {
        Ok(commit_id) => Ok(commit_id),
        Err(resolve_error) => crate::store::CommitId::new(revision).map_err(|parse_error| {
            anyhow!(
                "review scope revision `{revision}` could not be resolved as a git commit ({resolve_error}) or parsed as a commit id ({parse_error})"
            )
        }),
    }
}

fn fingerprint_and_target_kind_for_node(
    node: &crate::tree::TreeNode,
) -> (String, ReviewTargetKind) {
    match node.kind {
        TreeNodeKind::Root | TreeNodeKind::Directory => {
            (node.hash.to_string(), ReviewTargetKind::Tree)
        }
        TreeNodeKind::File => (node.hash.to_string(), ReviewTargetKind::File),
        TreeNodeKind::Block => (node.hash.to_string(), ReviewTargetKind::Block),
    }
}

fn load_review_state_with_overrides(
    scope: &ScopePreset,
    filters: &BlockFilters,
    scan_options: &crate::scanner::ScanOptions,
    store_overrides: &crate::store::StoreOverrides,
) -> Result<CollectedReview> {
    let request = scope.to_review_request()?;
    let query = resolve_review_request(request, filters.clone(), scan_options.clone())?;
    collect_review_with_overrides(&query, store_overrides)
}

fn load_review_summary_with_overrides(
    scope: &ScopePreset,
    filters: &BlockFilters,
    scan_options: &crate::scanner::ScanOptions,
    store_overrides: &crate::store::StoreOverrides,
) -> Result<ReviewSummary> {
    Ok(load_review_state_with_overrides(scope, filters, scan_options, store_overrides)?.summary)
}

#[cfg(test)]
fn load_review_state(
    scope: &ScopePreset,
    filters: &BlockFilters,
    scan_options: &crate::scanner::ScanOptions,
) -> Result<CollectedReview> {
    load_review_state_with_overrides(
        scope,
        filters,
        scan_options,
        &crate::store::StoreOverrides::default(),
    )
}

#[cfg(test)]
fn load_review_summary(
    scope: &ScopePreset,
    filters: &BlockFilters,
    scan_options: &crate::scanner::ScanOptions,
) -> Result<ReviewSummary> {
    Ok(load_review_state(scope, filters, scan_options)?.summary)
}

fn apply_action_locally(
    state: &mut AppState,
    node_id: TreeNodeId,
    verdict: &Verdict,
    next_id: Option<TreeNodeId>,
) -> ActionImpact {
    let block_ids = if state.onboarding.is_some() {
        vec![node_id]
    } else {
        review_session::action_block_ids(&state.navigator, node_id)
    };
    let affected_blocks = block_ids.len();

    let mut removed_reviewable = 0;

    if matches!(verdict, Verdict::Approved | Verdict::Rejected) {
        let is_approved = matches!(verdict, Verdict::Approved);

        for &block_id in &block_ids {
            state.commented_nodes.remove(&block_id);
            state.skipped_nodes.remove(&block_id);

            if is_approved {
                state.navigator.mark_block_approved_by_session(block_id);
            }

            if state.navigator.remove_visible_block(block_id)
                && state.reviewable_nodes.remove(&block_id)
            {
                removed_reviewable += 1;
            }
        }

        state.remaining_blocks = state.remaining_blocks.saturating_sub(removed_reviewable);
        let root_children = visible_root_children(state);
        reseat_root_cursor(state, &root_children);
    }

    if matches!(verdict, Verdict::Comment) {
        for &block_id in &block_ids {
            if state.reviewable_nodes.contains(&block_id) {
                state.skipped_nodes.remove(&block_id);
                state.commented_nodes.insert(block_id);
            }
        }

        sync_speed_read_focus(state);
        return ActionImpact {
            affected_blocks,
            removed_reviewable,
        };
    }

    if let Some(node_id) = next_id {
        state.navigator.set_current(node_id);
        state.scroll_offset = 0;
        set_focus_for_current_node(state, None);
    } else {
        if let Some(plan) = &mut state.onboarding {
            plan.finished = true;
        }

        state.navigator.jump_root();
        state.scroll_offset = 0;
        clear_focus_scroll(state);
    }

    sync_speed_read_focus(state);

    ActionImpact {
        affected_blocks,
        removed_reviewable,
    }
}

fn compute_next_review_target(state: &AppState, node_id: TreeNodeId) -> Option<TreeNodeId> {
    if state.onboarding.is_some() {
        return state
            .review_order
            .next_remaining_after(ReviewAnchor::Block(node_id), &state.reviewable_nodes);
    }

    review_session::next_review_target(
        &state.navigator,
        &state.review_order,
        &state.reviewable_nodes,
        node_id,
    )
}

fn compute_manual_next_review_target(state: &AppState) -> Option<TreeNodeId> {
    let current = state.navigator.current_id();
    let tree = &state.navigator.tree;

    if current == tree.root() {
        return None;
    }

    match tree.node(current).kind {
        TreeNodeKind::Block => state
            .review_order
            .next_remaining_after(ReviewAnchor::Block(current), &state.reviewable_nodes),
        _ => first_focusable_descendant_block(state, current)
            .filter(|node_id| state.reviewable_nodes.contains(node_id))
            .or_else(|| compute_next_review_target(state, current)),
    }
}

fn handle_advance_review_target(state: &mut AppState) {
    let next_id = compute_manual_next_review_target(state);

    if next_id != state.focus_block {
        mark_focused_block_temporarily_skipped(state);
    }

    let Some(next_id) = next_id else {
        if let Some(plan) = &mut state.onboarding {
            plan.finished = true;
        }

        return;
    };

    state.navigator.set_current(next_id);
    state.scroll_offset = 0;
    set_focus_for_current_node(state, None);
    sync_speed_read_focus(state);
}

fn detect_repo_name(context: &TrueflowContext) -> String {
    if let Ok(path) = context.trueflow_dir()
        && let Some(parent) = path.parent()
    {
        return parent
            .file_name()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_else(|| "repo".to_string());
    }

    "repo".to_string()
}

// --- UI Rendering ---

/// Renders the scope selector and returns the option rows that are on screen.
fn render_scope_selector(
    frame: &mut Frame,
    selector: &ScopeSelector,
    keybinds: &TuiKeybindsConfig,
    pass_defaults: PassDefaults,
) -> std::ops::Range<usize> {
    let palette = UiPalette::default();
    let area = frame.area();

    frame.render_widget(
        UiBlock::default().style(Style::default().bg(palette.bg)),
        area,
    );

    let block = UiBlock::default()
        .title(" Review scope ")
        .borders(ratatui::widgets::Borders::ALL)
        .style(Style::default().bg(palette.bg).fg(palette.fg));

    let popup_area = centered_rect(area, 70, 60);
    let inner_area = block.inner(popup_area);
    frame.render_widget(block, popup_area);
    let layout = scope_selector_content_layout(inner_area);

    let mut lines = Vec::new();
    lines.push(Line::from(Span::styled(
        "Select review scope",
        Style::default()
            .fg(palette.fg)
            .bg(palette.bg)
            .add_modifier(Modifier::BOLD),
    )));
    // The spacer row doubles as the place to report that the picked scope or
    // older history failed to load.
    let (note, note_color) = match (&selector.load_failure, selector.history_state()) {
        (Some(failure), _) => (failure.message.clone(), palette.del),
        (None, Some(CommitHistoryState::Failed(error))) => {
            (format!("Older commits unavailable: {error}"), palette.dim)
        }
        (None, Some(CommitHistoryState::More | CommitHistoryState::End) | None) => {
            (String::new(), palette.dim)
        }
    };
    lines.push(Line::from(Span::styled(
        truncate_text_to_width(&note, usize::from(layout.content.width)),
        Style::default().fg(note_color).bg(palette.bg),
    )));

    let visible_options = if layout.content.height > 0 && layout.content.width > 0 {
        visible_scope_selector_option_range(
            selector.options.len(),
            selector.selected,
            usize::from(layout.content.height).saturating_sub(2),
        )
    } else {
        0..0
    };

    for idx in visible_options.clone() {
        let option = &selector.options[idx];
        let prefix = if idx == selector.selected { "> " } else { "  " };
        let style = if idx == selector.selected {
            Style::default()
                .fg(palette.fg)
                .bg(palette.meta_bg)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(palette.dim).bg(palette.bg)
        };
        let status = option.status.label();
        let row =
            format_scope_selector_option_text(prefix, &option.label, &status, layout.content.width);
        lines.push(Line::from(Span::styled(row, style)));
    }

    if layout.content.height > 0 && layout.content.width > 0 {
        frame.render_widget(
            Paragraph::new(lines)
                .alignment(Alignment::Left)
                .wrap(Wrap { trim: false }),
            layout.content,
        );
    }

    if layout.hints.height > 0 && layout.hints.width > 0 {
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                scope_selector_hint_text(keybinds, pass_defaults),
                Style::default().fg(palette.dim).bg(palette.bg),
            )))
            .alignment(Alignment::Left)
            .wrap(Wrap { trim: false }),
            layout.hints,
        );
    }

    visible_options
}

fn visible_scope_selector_option_range(
    option_count: usize,
    selected: usize,
    max_visible_options: usize,
) -> std::ops::Range<usize> {
    if option_count == 0 || max_visible_options == 0 {
        return 0..0;
    }

    let visible_count = max_visible_options.min(option_count);
    let selected = selected.min(option_count - 1);
    let end = selected
        .saturating_add(1)
        .max(visible_count)
        .min(option_count);
    let start = end - visible_count;
    start..end
}

fn format_scope_selector_option_text(
    prefix: &str,
    label: &str,
    status: &str,
    width: u16,
) -> String {
    let max_width = usize::from(width);

    if max_width == 0 {
        return String::new();
    }

    if status.is_empty() {
        return truncate_text_to_width(&format!("{prefix}{label}"), max_width);
    }

    let status_width = UnicodeWidthStr::width(status);

    if status_width >= max_width {
        return truncate_text_to_width(status, max_width);
    }

    let left_width_budget = max_width.saturating_sub(status_width + 1);
    let left = truncate_text_to_width(&format!("{prefix}{label}"), left_width_budget);
    let left_width = UnicodeWidthStr::width(left.as_str());
    let gap_width = max_width.saturating_sub(left_width + status_width);
    format!("{left}{}{status}", " ".repeat(gap_width))
}

fn truncate_text_to_width(text: &str, max_width: usize) -> String {
    if max_width == 0 {
        return String::new();
    }

    if UnicodeWidthStr::width(text) <= max_width {
        return text.to_string();
    }

    if max_width == 1 {
        return "…".to_string();
    }

    let mut truncated = String::new();
    let mut width = 0;

    for ch in text.chars() {
        let ch_width = UnicodeWidthChar::width(ch).unwrap_or(0);

        if width + ch_width + 1 > max_width {
            break;
        }

        truncated.push(ch);
        width += ch_width;
    }

    truncated.push('…');
    truncated
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ScopeSelectorContentLayout {
    content: Rect,
    hints: Rect,
}

fn scope_selector_content_layout(inner: Rect) -> ScopeSelectorContentLayout {
    let zero = Rect {
        x: inner.x,
        y: inner.y,
        width: inner.width,
        height: 0,
    };

    if inner.height == 0 || inner.width == 0 {
        return ScopeSelectorContentLayout {
            content: zero,
            hints: zero,
        };
    }

    if inner.height == 1 {
        return ScopeSelectorContentLayout {
            content: zero,
            hints: inner,
        };
    }

    let chunks = Layout::vertical([Constraint::Min(0), Constraint::Length(1)]).split(inner);

    ScopeSelectorContentLayout {
        content: chunks[0],
        hints: chunks[1],
    }
}

fn ui(frame: &mut Frame, state: &mut AppState) {
    let palette = UiPalette::default();
    let area = frame.area();
    state.code_rect = Rect::default();

    // 1. Background
    frame.render_widget(
        UiBlock::default().style(Style::default().bg(palette.bg)),
        area,
    );

    // 2. Main Layout
    let layout = Layout::vertical([
        Constraint::Min(0),    // Content
        Constraint::Length(1), // Footer
    ])
    .split(area);

    let content_area = layout[0];
    let footer_area = layout[1];

    if is_recap_mode(state) {
        render_recap_view(frame, state, content_area, &palette);
        let hint = match state.onboarding.as_ref().map(|queue| queue.purpose) {
            Some(CardQueuePurpose::Plan(purpose)) => format!(
                "Press [{}] finish {} or [{}/Esc] exit",
                recap_done_key(&state.keybinds),
                purpose.label().to_ascii_lowercase(),
                state.keybinds.quit
            ),
            Some(CardQueuePurpose::FocusedPass { .. }) => {
                focused_pass_recap_hint_text(&state.keybinds, pass_continuation(state))
            }
            None => recap_footer_hint_text(&state.keybinds),
        };

        match &state.action_error {
            Some(error) => render_action_error(frame, error, footer_area, &palette),
            None => render_recap_footer(frame, footer_area, &palette, hint),
        }
    } else {
        render_active_node(frame, state, content_area, &palette);
        render_footer(frame, state, footer_area, &palette);
    }

    // 3. Input Overlay
    if matches!(
        state.input_mode,
        InputMode::Editing { .. } | InputMode::ConfirmBatch { .. }
    ) {
        render_input_overlay(frame, state, area, &palette);
    }

    render_selected_review_details(frame, state, area, &palette);
}

fn handle_selected_review_details_key(state: &mut AppState, key: KeyCode) -> bool {
    let current = state.navigator.current_id();

    let Some(plan) = state.onboarding.as_mut() else {
        return false;
    };

    if !plan.cards.iter().any(|card| card.node_id == current) || plan.finished {
        return false;
    }

    if let Some(scroll) = &mut plan.details_scroll {
        match key {
            KeyCode::Esc | KeyCode::F(1) | KeyCode::Char('q') => plan.details_scroll = None,
            KeyCode::Down | KeyCode::Char('j') => *scroll = scroll.saturating_add(1),
            KeyCode::Up | KeyCode::Char('k') => *scroll = scroll.saturating_sub(1),
            KeyCode::PageDown | KeyCode::Char(' ') => *scroll = scroll.saturating_add(10),
            KeyCode::PageUp => *scroll = scroll.saturating_sub(10),
            KeyCode::Home => *scroll = 0,
            KeyCode::End => *scroll = u16::MAX,
            _ => {}
        }

        return true;
    }

    if key == KeyCode::F(1) {
        plan.details_scroll = Some(0);
        return true;
    }

    false
}

fn render_selected_review_details(
    frame: &mut Frame,
    state: &mut AppState,
    area: Rect,
    palette: &UiPalette,
) {
    let current = state.navigator.current_id();

    let Some(plan) = state.onboarding.as_mut() else {
        return;
    };

    let Some(scroll) = plan.details_scroll.as_mut() else {
        return;
    };

    let Some(card) = plan.cards.iter().find(|card| card.node_id == current) else {
        return;
    };

    let text: String = card
        .details
        .as_deref()
        .unwrap_or(&card.description)
        .chars()
        .filter(|ch| !ch.is_control() || matches!(ch, '\n' | '\t'))
        .collect();
    let panel = UiBlock::bordered()
        .title("Review evidence · arrows/j/k/PgUp/PgDown scroll · Esc/F1 close")
        .style(Style::default().bg(palette.bg));
    let inner = panel.inner(area);
    let lines = build_ai_hint_lines_from_text(&text, palette, inner.width);
    let max_scroll = usize_to_u16_saturating(lines.len()).saturating_sub(inner.height);
    *scroll = (*scroll).min(max_scroll);
    frame.render_widget(ratatui::widgets::Clear, area);
    frame.render_widget(
        Paragraph::new(lines).scroll((*scroll, 0)).block(panel),
        area,
    );
}

fn render_active_node(frame: &mut Frame, state: &mut AppState, area: Rect, palette: &UiPalette) {
    let node = state.navigator.tree.node(state.navigator.current_id());

    let header_lines = build_header_lines(node, state, palette);
    let mode_banner_line = build_mode_banner_line(state, palette);
    let ai_hint_width = focus_code_width(area);
    let ai_hint_lines = if let Some(plan) = &state.onboarding {
        let card = plan
            .cards
            .iter()
            .enumerate()
            .find(|(_, card)| card.node_id == node.id);

        card.map(|(index, card)| {
            build_ai_hint_lines_from_text(
                &format!(
                    "{}: {} · Card {}/{}\n{}",
                    plan.purpose.label(),
                    plan.title,
                    index + 1,
                    plan.cards.len(),
                    card.description
                ),
                palette,
                ai_hint_width,
            )
        })
    } else {
        state
            .ai
            .hint_line_text()
            .map(|text| build_ai_hint_lines_from_text(&text, palette, ai_hint_width))
    };
    // The full annotation remains accessible in the scrollable F1 panel.
    let ai_hint_lines = if state.onboarding.is_some() {
        ai_hint_lines.map(|lines| lines.into_iter().take(4).collect::<Vec<_>>())
    } else {
        ai_hint_lines
    };
    let ai_hint_line_count = usize_to_u16_saturating(ai_hint_lines.as_ref().map_or(0, Vec::len));

    let ui_mode = current_ui_mode(state);
    let actions_width = focus_code_width(area);
    let actions_lines: Vec<Line<'static>> = if let Some(queue) = state
        .onboarding
        .as_ref()
        .filter(|_| !matches!(ui_mode, UiMode::SpeedRead))
    {
        let keys = &state.keybinds;
        let mut actions = vec![
            format_key_action(keys.approve, "approve"),
            format_key_action(keys.note, note_action_label(keys.note)),
            format_key_action(keys.prev, "prev card"),
            format!("[{}/Space]skip/next", keys.next),
        ];

        if queue.purpose.allows_view_toggle() {
            actions.push(format_key_action(keys.toggle_view, "mode"));
        }

        actions.extend([
            "[PgUp/PgDown]scroll".to_string(),
            "[F1]evidence/details".to_string(),
            format_key_action(keys.quit, "quit"),
        ]);

        pack_action_phrases(actions_width, &actions)
            .into_iter()
            .map(|line| styled_ai_hint_line(line, palette))
            .collect()
    } else {
        build_action_lines(actions_width, ui_mode, &state.keybinds, palette)
    };
    let requested_actions_height = usize_to_u16_saturating(actions_lines.len())
        .clamp(ACTIONS_HEIGHT, ACTIONS_HEIGHT + CONTROLS_PADDING_HEIGHT);
    let focus_layout = compute_focus_layout_with_actions(
        area,
        usize_to_u16_saturating(header_lines.len()),
        ai_hint_line_count,
        requested_actions_height,
    );
    let node_snapshot = ContentNodeSnapshot::from_node(node);
    let full_code_width = focus_layout.code.width.max(1);
    let scrollbar_code_width = full_code_width.saturating_sub(1).max(1);
    let mut render_code_width = if scrollbar_code_width != full_code_width
        && source_content_guaranteed_to_overflow_viewport(
            state,
            &node_snapshot,
            focus_layout.code.height,
        ) {
        scrollbar_code_width
    } else {
        full_code_width
    };
    let mut content = build_render_content(
        state,
        &node_snapshot,
        palette,
        focus_layout.code.height,
        render_code_width,
    );
    let mut display_metrics = display_metrics_for_content(&content);

    let show_scrollbar = display_metrics.0 > usize::from(focus_layout.code.height);
    let desired_code_width = if show_scrollbar {
        scrollbar_code_width
    } else {
        full_code_width
    };

    if desired_code_width != render_code_width {
        render_code_width = desired_code_width;
        content = build_render_content(
            state,
            &node_snapshot,
            palette,
            focus_layout.code.height,
            render_code_width,
        );
        display_metrics = display_metrics_for_content(&content);
    }

    let (display_total_lines, display_focus_row_range) = display_metrics;
    state.content_height = usize_to_u16_saturating(display_total_lines);
    state.viewport_height = focus_layout.code.height;
    state.code_rect = focus_layout.code;

    if state.pending_focus_scroll {
        state.scroll_offset = display_focus_row_range
            .as_ref()
            .map(|range| {
                scroll_offset_for_focus_range(range, state.viewport_height, display_total_lines)
            })
            .unwrap_or(0);
        state.pending_focus_scroll = false;
    }

    state.scroll_offset = state
        .scroll_offset
        .min(state.content_height.saturating_sub(state.viewport_height));
    state.rendered_comment_capture = rendered_comment_capture_for_content(
        node_snapshot.id,
        &content,
        state.scroll_offset,
        state.viewport_height,
        state.content_height,
    );

    let meta_block = UiBlock::default()
        .borders(ratatui::widgets::Borders::ALL)
        .border_style(Style::default().fg(palette.meta_border).bg(palette.meta_bg))
        .style(Style::default().bg(palette.meta_bg).fg(palette.fg));

    frame.render_widget(
        Paragraph::new(header_lines)
            .block(meta_block)
            .alignment(Alignment::Left),
        focus_layout.meta,
    );

    let show_scrollbar = state.content_height > state.viewport_height;
    let code_content_area = if show_scrollbar {
        Rect {
            width: render_code_width,
            ..focus_layout.code
        }
    } else {
        focus_layout.code
    };

    let visible_start = usize::from(state.scroll_offset).min(content.lines.len());
    let visible_end = visible_start
        .saturating_add(usize::from(code_content_area.height))
        .min(content.lines.len());
    let visible_lines = content.lines[visible_start..visible_end].to_vec();

    frame.render_widget(
        Paragraph::new(visible_lines)
            .block(UiBlock::default().style(Style::default().bg(palette.code_bg))),
        code_content_area,
    );

    if show_scrollbar {
        let scrollbar = Scrollbar::default()
            .orientation(ScrollbarOrientation::VerticalRight)
            .begin_symbol(Some("▲"))
            .end_symbol(Some("▼"));
        let mut scrollbar_state = ScrollbarState::new(
            state
                .content_height
                .saturating_sub(state.viewport_height)
                .into(),
        )
        .position(state.scroll_offset.into());

        frame.render_stateful_widget(scrollbar, focus_layout.code, &mut scrollbar_state);
    }

    let actions_paragraph = Paragraph::new(actions_lines)
        .alignment(Alignment::Center)
        .style(Style::default().bg(palette.bg));

    frame.render_widget(actions_paragraph, focus_layout.actions);

    frame.render_widget(
        Paragraph::new(mode_banner_line).alignment(Alignment::Center),
        focus_layout.mode,
    );

    if let Some(ai_hint_lines) = ai_hint_lines {
        frame.render_widget(
            Paragraph::new(ai_hint_lines)
                .alignment(Alignment::Center)
                .style(Style::default().bg(palette.bg)),
            focus_layout.ai_hint,
        );
    }
}

fn source_content_guaranteed_to_overflow_viewport(
    state: &mut AppState,
    node: &ContentNodeSnapshot,
    viewport_height: u16,
) -> bool {
    if state.speed_read.is_active_for(node.id)
        || state.view_mode != ViewMode::Source
        || !matches!(node.kind, TreeNodeKind::File | TreeNodeKind::Block)
        || is_base_only_diff_node(state, node)
        || usize::from(viewport_height) >= MAX_VIEW_ROWS
    {
        return false;
    }

    matches!(
        load_file_lines(state, &node.path),
        Ok(Some(file_lines)) if file_lines.len() > usize::from(viewport_height)
    )
}

fn build_render_content(
    state: &mut AppState,
    node: &ContentNodeSnapshot,
    palette: &UiPalette,
    code_height: u16,
    code_width: u16,
) -> Arc<BuiltContent> {
    if let Some((lines, total_lines)) = build_speed_read_lines(state, node.id, palette, code_width)
    {
        Arc::new(BuiltContent {
            lines,
            total_lines,
            focus_row_range: None,
            comment_rows: None,
        })
    } else {
        build_content_lines_with_frame_cache(state, node, palette, code_height, code_width)
    }
}

fn display_metrics_for_content(content: &BuiltContent) -> (usize, Option<std::ops::Range<usize>>) {
    (content.total_lines, content.focus_row_range.clone())
}

/// Lines split into display rows: line `i` occupies rows
/// `line_row_prefixes[i]..line_row_prefixes[i + 1]`.
struct WrappedRows {
    rows: Vec<Line<'static>>,
    line_row_prefixes: Vec<usize>,
}

impl WrappedRows {
    fn row_range(&self, lines: &std::ops::Range<usize>) -> Option<std::ops::Range<usize>> {
        let line_count = self.line_row_prefixes.len().saturating_sub(1);
        let start = lines.start.min(line_count);
        let end = lines.end.max(start).min(line_count);
        (start < end).then(|| self.line_row_prefixes[start]..self.line_row_prefixes[end])
    }
}

/// Word-wraps `lines` into rows at most `width` cells wide. Every row fits, so
/// a `Paragraph` draws each as exactly one row and `rows.len()` is the rendered
/// height (ratatui reports a wrapped paragraph's row count only through the
/// unstable Paragraph::line_count, which trueflow does not enable).
fn wrap_lines_into_rows(lines: Vec<Line<'static>>, width: u16) -> WrappedRows {
    let mut rows = Vec::with_capacity(lines.len());
    let mut line_row_prefixes = Vec::with_capacity(lines.len().saturating_add(1));
    line_row_prefixes.push(0);

    for line in lines {
        rows.extend(wrap_line_into_rows(line, width));
        line_row_prefixes.push(rows.len());
    }

    WrappedRows {
        rows,
        line_row_prefixes,
    }
}

/// Byte position inside a line's spans.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct SpanPosition {
    span: usize,
    byte: usize,
}

/// Splits one line into rows of at most `width` cells. A row breaks after the
/// last whitespace that fits, or mid-word when one word is wider than a row;
/// a whitespace character that would overflow ends the row and is dropped.
fn wrap_line_into_rows(line: Line<'static>, width: u16) -> Vec<Line<'static>> {
    let width = usize::from(width.max(1));

    if line_display_width(&line) <= width {
        return vec![line];
    }

    // (end of row, start of the next row); they differ by a dropped space.
    let mut breaks: Vec<(SpanPosition, SpanPosition)> = Vec::new();
    let mut row_width = 0usize;
    let mut row_has_text = false;
    // Position after the row's last whitespace and the row width up to it.
    let mut word_break: Option<(SpanPosition, usize)> = None;

    for (span_index, span) in line.spans.iter().enumerate() {
        for (byte, ch) in span.content.char_indices() {
            let at = SpanPosition {
                span: span_index,
                byte,
            };
            let after = SpanPosition {
                span: span_index,
                byte: byte + ch.len_utf8(),
            };
            let ch_width = UnicodeWidthChar::width(ch).unwrap_or(0);
            let is_whitespace = ch.is_whitespace();

            if ch_width > 0 && row_width > 0 && row_width + ch_width > width {
                if is_whitespace {
                    breaks.push((at, after));
                    row_width = 0;
                    row_has_text = false;
                    word_break = None;
                    continue;
                }

                match word_break.take() {
                    Some((position, break_width)) => {
                        breaks.push((position, position));
                        row_width -= break_width;
                        row_has_text = row_width > 0;
                    }
                    None => {
                        breaks.push((at, at));
                        row_width = 0;
                        row_has_text = false;
                    }
                }

                if row_width > 0 && row_width + ch_width > width {
                    breaks.push((at, at));
                    row_width = 0;
                    row_has_text = false;
                }
            }

            row_width += ch_width;

            if is_whitespace {
                if row_has_text {
                    word_break = Some((after, row_width));
                }
            } else {
                row_has_text = true;
            }
        }
    }

    let line_end = SpanPosition {
        span: line.spans.len(),
        byte: 0,
    };
    let mut row_start = SpanPosition { span: 0, byte: 0 };
    let mut rows = Vec::with_capacity(breaks.len() + 1);

    for (row_end, next_start) in breaks.into_iter().chain([(line_end, line_end)]) {
        let mut row = Line::from(spans_between(&line.spans, row_start, row_end)).style(line.style);
        row.alignment = line.alignment;
        rows.push(row);
        row_start = next_start;
    }

    rows
}

fn spans_between(
    spans: &[Span<'static>],
    start: SpanPosition,
    end: SpanPosition,
) -> Vec<Span<'static>> {
    (start.span..spans.len().min(end.span.saturating_add(1)))
        .filter_map(|index| {
            let span = &spans[index];
            let from = if index == start.span { start.byte } else { 0 };
            let to = if index == end.span {
                end.byte
            } else {
                span.content.len()
            };

            (from < to).then(|| Span::styled(span.content[from..to].to_string(), span.style))
        })
        .collect()
}

fn line_display_width(line: &Line<'_>) -> usize {
    line.spans
        .iter()
        .map(|span| UnicodeWidthStr::width(span.content.as_ref()))
        .sum()
}

fn rendered_comment_capture_for_content(
    node_id: TreeNodeId,
    content: &BuiltContent,
    scroll_offset: u16,
    viewport_height: u16,
    content_height: u16,
) -> Option<RenderedCommentCapture> {
    let selected_rows =
        selected_comment_rows(content, scroll_offset, viewport_height, content_height)?;
    let presentation = if content_height > viewport_height {
        let (start_line, end_line) = selected_scope_lines(selected_rows)?;

        CommentPresentation::Scoped {
            scope: crate::store::CommentScope {
                start_line,
                end_line,
            },
            context: selected_rows
                .iter()
                .map(|row| row.text.as_str())
                .collect::<Vec<_>>()
                .join("\n"),
        }
    } else {
        CommentPresentation::FullBlock
    };

    Some(RenderedCommentCapture {
        node_id,
        presentation,
        anchor: comment_anchor_selection_for_rows(selected_rows)?,
    })
}

fn comment_anchor_selection_for_rows(
    selected_rows: &[CommentContextRow],
) -> Option<CommentAnchorSelection> {
    if let Some((start_line, end_line)) = selected_source_scope(selected_rows) {
        return Some(CommentAnchorSelection::Source {
            start_line,
            end_line,
        });
    }

    let diff_rows = selected_rows
        .iter()
        .map(|row| match &row.anchor {
            CommentAnchorRowCapture::DiffRow { row } => Some(row.clone()),
            CommentAnchorRowCapture::SourceLine { .. } => None,
        })
        .collect::<Option<Vec<_>>>()?;

    Some(CommentAnchorSelection::Diff { rows: diff_rows })
}

fn selected_comment_rows(
    content: &BuiltContent,
    scroll_offset: u16,
    viewport_height: u16,
    content_height: u16,
) -> Option<&[CommentContextRow]> {
    let comment_rows = content.comment_rows.as_deref()?;

    if content_height <= viewport_height {
        return (!comment_rows.is_empty()).then_some(comment_rows);
    }

    let visible_start = usize::from(scroll_offset);
    let visible_end = visible_start
        .saturating_add(usize::from(viewport_height))
        .min(usize::from(content_height));
    let first = comment_rows.partition_point(|row| row.display_row_range.end <= visible_start);
    let last = comment_rows.partition_point(|row| row.display_row_range.start < visible_end);
    let selected_rows = &comment_rows[first..last.max(first)];
    (!selected_rows.is_empty()).then_some(selected_rows)
}

fn selected_scope_lines(selected_rows: &[CommentContextRow]) -> Option<(u32, u32)> {
    let mut line_indices = selected_rows
        .iter()
        .map(|row| row.scope_line_index)
        .collect::<Vec<_>>();
    line_indices.sort_unstable();
    let start_line = *line_indices.first()?;
    let end_line = line_indices.last()?.saturating_add(1);

    Some((
        usize_to_u32_saturating(start_line),
        usize_to_u32_saturating(end_line),
    ))
}

fn selected_source_scope(selected_rows: &[CommentContextRow]) -> Option<(u32, u32)> {
    let mut line_indices = selected_rows
        .iter()
        .map(|row| match row.anchor {
            CommentAnchorRowCapture::SourceLine { line_index } => Some(line_index),
            CommentAnchorRowCapture::DiffRow { .. } => None,
        })
        .collect::<Option<Vec<_>>>()?;
    line_indices.sort_unstable();
    let start_line = *line_indices.first()?;
    let end_line = line_indices.last()?.saturating_add(1);

    Some((
        usize_to_u32_saturating(start_line),
        usize_to_u32_saturating(end_line),
    ))
}

fn comment_anchor_diff_line_kind(kind: vcs::DiffLineKind) -> CommentAnchorDiffLineKind {
    match kind {
        vcs::DiffLineKind::Context => CommentAnchorDiffLineKind::Context,
        vcs::DiffLineKind::Added => CommentAnchorDiffLineKind::Added,
        vcs::DiffLineKind::Removed => CommentAnchorDiffLineKind::Removed,
    }
}

fn build_speed_read_lines(
    state: &AppState,
    node_id: TreeNodeId,
    palette: &UiPalette,
    code_width: u16,
) -> Option<(Vec<Line<'static>>, usize)> {
    let mode = state.speed_read.active_for(node_id)?;

    let width = usize::from(code_width.max(1));
    let current_phrase = mode
        .model
        .phrases
        .get(mode.model.cursor)
        .map(|phrase| phrase.text.as_str())
        .unwrap_or("(No words)");
    let previous_phrase = mode
        .model
        .cursor
        .checked_sub(1)
        .and_then(|index| mode.model.phrases.get(index))
        .map(|phrase| phrase.text.as_str())
        .unwrap_or("");
    let next_phrase = mode
        .model
        .phrases
        .get(mode.model.cursor.saturating_add(1))
        .map(|phrase| phrase.text.as_str())
        .unwrap_or("");

    let status = format!(
        "Speed {}  WPM:{}  Chunk:{}  {}/{}",
        match mode.model.playback {
            PlaybackState::Paused => "paused",
            PlaybackState::Playing => "playing",
        },
        mode.model.settings.wpm,
        mode.model.settings.chunk_words,
        mode.model.cursor.saturating_add(1),
        mode.model.phrases.len(),
    );

    let mut lines = vec![
        Line::from(Span::styled(
            center_text(previous_phrase, width),
            Style::default().fg(palette.dim).bg(palette.code_bg),
        )),
        Line::from(""),
        Line::from(Span::styled(
            center_text(current_phrase, width),
            if state.speed_read.config().show_orp_highlight {
                Style::default()
                    .fg(palette.fg)
                    .bg(palette.code_bg)
                    .add_modifier(Modifier::BOLD | Modifier::UNDERLINED)
            } else {
                Style::default()
                    .fg(palette.fg)
                    .bg(palette.code_bg)
                    .add_modifier(Modifier::BOLD)
            },
        )),
        Line::from(Span::styled(
            center_text("^", width),
            Style::default().fg(palette.add).bg(palette.code_bg),
        )),
        Line::from(""),
        Line::from(Span::styled(
            center_text(next_phrase, width),
            Style::default().fg(palette.dim).bg(palette.code_bg),
        )),
        Line::from(""),
        Line::from(Span::styled(
            status,
            Style::default().fg(palette.dim).bg(palette.code_bg),
        )),
    ];

    if mode.show_prose_optimization_hint {
        lines.push(Line::from(Span::styled(
            "Speed mode is prose-optimized; code accuracy may be better in source/diff mode.",
            Style::default().fg(palette.dim).bg(palette.code_bg),
        )));
    }

    let wrapped = wrap_lines_into_rows(lines, code_width).rows;
    let line_count = wrapped.len();
    Some((wrapped, line_count))
}

fn center_text(text: &str, width: usize) -> String {
    let len = UnicodeWidthStr::width(text);

    if len >= width {
        return text.to_string();
    }

    let padding = (width - len) / 2;
    format!("{}{}", " ".repeat(padding), text)
}

fn content_frame_cache_key(
    node_id: TreeNodeId,
    focus_block: Option<TreeNodeId>,
    node_kind: TreeNodeKind,
    view_mode: ViewMode,
    block_diff_focus_mode: vcs::BlockDiffFocusMode,
    _code_height: u16,
    code_width: u16,
) -> Option<ContentFrameCacheKey> {
    if !is_content_kind_cacheable(node_kind) {
        return None;
    }

    let variant = match node_kind {
        TreeNodeKind::File => match view_mode {
            ViewMode::Diff => ContentFrameCacheVariant::FileDiff { code_width },
            ViewMode::Source => ContentFrameCacheVariant::FileSource { code_width },
        },
        TreeNodeKind::Block => match view_mode {
            ViewMode::Diff => ContentFrameCacheVariant::BlockDiff {
                focus_mode: block_diff_focus_mode,
                code_width,
            },
            ViewMode::Source => ContentFrameCacheVariant::BlockSource { code_width },
        },
        TreeNodeKind::Directory | TreeNodeKind::Root => return None,
    };

    Some(ContentFrameCacheKey {
        node_id,
        focus_block,
        variant,
    })
}

fn is_content_kind_cacheable(kind: TreeNodeKind) -> bool {
    matches!(kind, TreeNodeKind::Block | TreeNodeKind::File)
}

fn build_content_lines_with_frame_cache(
    state: &mut AppState,
    node: &ContentNodeSnapshot,
    palette: &UiPalette,
    code_height: u16,
    code_width: u16,
) -> Arc<BuiltContent> {
    let key = content_frame_cache_key(
        node.id,
        state.focus_block,
        node.kind,
        state.view_mode,
        state.block_diff_focus_mode,
        code_height,
        code_width,
    );

    if let Some(key) = key {
        if let Some(cached) = state.content_frame_cache.get(&key) {
            return cached;
        }

        let content = Arc::new(build_content_lines(
            state,
            node,
            palette,
            code_height,
            code_width,
        ));
        state.content_frame_cache.insert(key, Arc::clone(&content));
        return content;
    }

    Arc::new(build_content_lines(
        state,
        node,
        palette,
        code_height,
        code_width,
    ))
}

fn build_header_lines(
    node: &crate::tree::TreeNode,
    state: &AppState,
    palette: &UiPalette,
) -> Vec<Line<'static>> {
    let mut header_texts = block_header_lines(&state.navigator.tree, node.id)
        .unwrap_or_else(|| vec![compact_header_text(node, state)]);

    if let Some(change_kind) = header_change_kind_for_node(node, state) {
        if node.kind == TreeNodeKind::Block && header_texts.len() > 1 {
            header_texts[1] = prefix_arrow_header_change(&header_texts[1], change_kind);
        } else if let Some(header_text) = header_texts.first_mut() {
            *header_text = format!("{} · {header_text}", change_kind.label());
        }
    }

    header_texts
        .into_iter()
        .enumerate()
        .map(|(index, text)| format_header_row(&text, palette, index == 0))
        .collect()
}

fn compact_header_text(node: &crate::tree::TreeNode, state: &AppState) -> String {
    match node.kind {
        TreeNodeKind::Root => format!("Repository {}", state.repo_name),
        TreeNodeKind::Directory => format!("Directory {}/", node.name),
        TreeNodeKind::File => compact_file_header_text(node),
        TreeNodeKind::Block => compact_block_header_text(&state.navigator.tree, node.id)
            .unwrap_or_else(|| format!("Block {}", node.name)),
    }
}

fn compact_file_header_text(node: &crate::tree::TreeNode) -> String {
    if node.path.is_root() {
        format!("File {}", node.name)
    } else {
        format!("File {}", node.path.as_str())
    }
}

fn compact_block_header_text(tree: &Tree, node_id: TreeNodeId) -> Option<String> {
    let node = tree.node(node_id);
    let block = node.block.as_ref()?;
    let mut segments = vec![block_header_segment(block)];
    let mut file_segment = None;

    for ancestor_id in tree.ancestors(node_id).into_iter().skip(1) {
        let ancestor = tree.node(ancestor_id);

        match ancestor.kind {
            TreeNodeKind::Block if tree.is_container_block(ancestor_id) => {
                if let Some(block) = ancestor.block.as_ref() {
                    segments.push(block_header_segment(block));
                }
            }
            TreeNodeKind::File => {
                file_segment = Some(compact_file_header_text(ancestor));
            }
            TreeNodeKind::Root | TreeNodeKind::Directory | TreeNodeKind::Block => {}
        }
    }

    if let Some(file_segment) = file_segment {
        segments.push(file_segment);
    }

    Some(segments.join(" @ "))
}

fn block_header_lines(tree: &Tree, node_id: TreeNodeId) -> Option<Vec<String>> {
    let node = tree.node(node_id);

    if node.kind != TreeNodeKind::Block {
        return None;
    }

    let block = node.block.as_ref()?;
    let file_path = block_file_path(tree, node_id)?;
    let mut lines = vec![
        file_path,
        format!(
            "  -> {} (hash={})",
            raw_block_header_segment(block),
            short_tree_hash(&block.hash)
        ),
    ];
    lines.extend(subblock_tree_lines(tree, node_id));
    Some(lines)
}

fn prefix_arrow_header_change(line: &str, change_kind: HeaderChangeKind) -> String {
    let Some(rest) = line.strip_prefix("  -> ") else {
        return format!("{} · {line}", change_kind.label());
    };

    format!("  -> {} · {rest}", change_kind.label())
}

fn block_file_path(tree: &Tree, node_id: TreeNodeId) -> Option<String> {
    tree.ancestors(node_id)
        .into_iter()
        .skip(1)
        .find_map(|ancestor_id| {
            let ancestor = tree.node(ancestor_id);
            (ancestor.kind == TreeNodeKind::File).then(|| ancestor.path.as_str().to_string())
        })
}

/// Sub-block rows shown in a block header; the rest collapse into one
/// "… N more" row so a large split cannot crowd out the code area.
const SUBBLOCK_TREE_MAX_ROWS: usize = 6;

fn subblock_tree_lines(tree: &Tree, node_id: TreeNodeId) -> Vec<String> {
    let children = block_child_ids(tree, node_id);
    let mut lines = Vec::new();
    append_subblock_tree_lines(tree, &children, &mut lines);

    if lines.len() > SUBBLOCK_TREE_MAX_ROWS {
        let hidden = lines.len() - SUBBLOCK_TREE_MAX_ROWS;
        lines.truncate(SUBBLOCK_TREE_MAX_ROWS);
        lines.push(format!("     … {hidden} more sub-blocks"));
    }

    lines
}

fn append_subblock_tree_lines(tree: &Tree, children: &[TreeNodeId], lines: &mut Vec<String>) {
    let mut stack = children
        .iter()
        .enumerate()
        .rev()
        .map(|(index, child_id)| (*child_id, String::new(), index + 1 == children.len()))
        .collect::<Vec<_>>();

    while let Some((child_id, prefix, is_last)) = stack.pop() {
        let child = tree.node(child_id);
        let connector = if is_last { "└─" } else { "├─" };
        let label = child
            .block
            .as_ref()
            .map(raw_block_header_segment)
            .unwrap_or_else(|| child.name.clone());
        lines.push(format!("     {prefix}{connector} {label}"));

        let nested_children = block_child_ids(tree, child_id);
        let nested_prefix = if is_last {
            format!("{prefix}   ")
        } else {
            format!("{prefix}│  ")
        };

        stack.extend(
            nested_children
                .iter()
                .enumerate()
                .rev()
                .map(|(index, nested_child_id)| {
                    (
                        *nested_child_id,
                        nested_prefix.clone(),
                        index + 1 == nested_children.len(),
                    )
                }),
        );
    }
}

fn block_child_ids(tree: &Tree, node_id: TreeNodeId) -> Vec<TreeNodeId> {
    tree.node(node_id)
        .children
        .iter()
        .copied()
        .filter(|child_id| tree.node(*child_id).kind == TreeNodeKind::Block)
        .collect()
}

fn raw_block_header_segment(block: &crate::block::Block) -> String {
    let kind = block.kind.as_str();

    match review_metadata::semantic_block_identifier(block) {
        Some(identifier) => format!("{kind} {identifier}"),
        None => kind.to_string(),
    }
}

fn short_tree_hash(hash: &crate::hashing::TreeHash) -> String {
    hash.as_str().chars().take(8).collect()
}

fn block_header_segment(block: &crate::block::Block) -> String {
    let kind = header_kind_label(block.kind);

    match review_metadata::semantic_block_identifier(block) {
        Some(identifier) => format!("{kind} {identifier}"),
        None => kind,
    }
}

fn header_kind_label(kind: BlockKind) -> String {
    let raw = kind.as_str();
    let mut chars = raw.chars();

    let Some(first) = chars.next() else {
        return "Block".to_string();
    };

    let mut out = first.to_uppercase().collect::<String>();
    out.push_str(chars.as_str());
    out
}

fn build_mode_banner_line(state: &AppState, palette: &UiPalette) -> Line<'static> {
    Line::from(Span::styled(
        mode_banner_label(current_ui_mode(state)).to_string(),
        Style::default()
            .fg(palette.fg)
            .bg(palette.bg)
            .add_modifier(Modifier::BOLD),
    ))
}

#[cfg(test)]
fn build_ai_hint_line(state: &AppState, palette: &UiPalette) -> Option<Line<'static>> {
    state
        .ai
        .hint_line_text()
        .map(|text| styled_ai_hint_line(text, palette))
}

#[cfg(test)]
fn build_ai_hint_lines(
    state: &AppState,
    palette: &UiPalette,
    width: u16,
) -> Option<Vec<Line<'static>>> {
    state
        .ai
        .hint_line_text()
        .map(|text| build_ai_hint_lines_from_text(&text, palette, width))
}

fn build_ai_hint_lines_from_text(
    text: &str,
    palette: &UiPalette,
    width: u16,
) -> Vec<Line<'static>> {
    word_wrapped_text_to_width(text, usize::from(width.max(1)))
        .into_iter()
        .map(|line| styled_ai_hint_line(line, palette))
        .collect()
}

fn styled_ai_hint_line(text: String, palette: &UiPalette) -> Line<'static> {
    Line::from(Span::styled(
        text,
        Style::default()
            .fg(palette.fg)
            .bg(palette.bg)
            .add_modifier(Modifier::BOLD),
    ))
}

fn word_wrapped_text_to_width(text: &str, width: usize) -> Vec<String> {
    text.split('\n')
        .flat_map(|line| word_wrap_line_to_width(line, width.max(1)))
        .collect()
}

fn word_wrap_line_to_width(line: &str, width: usize) -> Vec<String> {
    let width = width.max(1);

    if line.is_empty() {
        return vec![String::new()];
    }

    let mut wrapped = Vec::new();
    let mut current = String::new();
    let mut current_width = 0usize;

    for word in line.split_whitespace() {
        let word_width = UnicodeWidthStr::width(word);

        if current.is_empty() {
            push_word_wrapped(&mut wrapped, &mut current, &mut current_width, word, width);
            continue;
        }

        if current_width.saturating_add(1).saturating_add(word_width) <= width {
            current.push(' ');
            current.push_str(word);
            current_width = current_width.saturating_add(1).saturating_add(word_width);
        } else {
            wrapped.push(std::mem::take(&mut current));
            current_width = 0;
            push_word_wrapped(&mut wrapped, &mut current, &mut current_width, word, width);
        }
    }

    if !current.is_empty() || wrapped.is_empty() {
        wrapped.push(current);
    }

    wrapped
}

fn push_word_wrapped(
    wrapped: &mut Vec<String>,
    current: &mut String,
    current_width: &mut usize,
    word: &str,
    width: usize,
) {
    for segment in hard_wrap_word_to_width(word, width) {
        if segment.width >= width {
            wrapped.push(segment.text);
            *current = String::new();
            *current_width = 0;
        } else {
            *current = segment.text;
            *current_width = segment.width;
        }
    }
}

struct WrappedWordSegment {
    text: String,
    width: usize,
}

fn hard_wrap_word_to_width(word: &str, width: usize) -> Vec<WrappedWordSegment> {
    let width = width.max(1);
    let mut out = Vec::new();
    let mut current = String::new();
    let mut current_width = 0usize;

    for ch in word.chars() {
        let ch_width = UnicodeWidthChar::width(ch).unwrap_or(0);

        if current_width > 0 && current_width.saturating_add(ch_width) > width {
            out.push(WrappedWordSegment {
                text: std::mem::take(&mut current),
                width: current_width,
            });
            current_width = 0;
        }

        current.push(ch);
        current_width = current_width.saturating_add(ch_width);
    }

    if !current.is_empty() || out.is_empty() {
        out.push(WrappedWordSegment {
            text: current,
            width: current_width,
        });
    }

    out
}

fn should_show_change_metadata(state: &AppState) -> bool {
    !matches!(state.review_scope, ScopePreset::All)
}

fn header_change_kind_for_node(
    node: &crate::tree::TreeNode,
    state: &AppState,
) -> Option<HeaderChangeKind> {
    if !should_show_change_metadata(state) {
        return None;
    }

    match node.kind {
        TreeNodeKind::File => Some(
            state
                .file_change_kinds
                .get(&node.id)
                .copied()
                .map(HeaderChangeKind::File)
                .unwrap_or(HeaderChangeKind::Unknown),
        ),
        TreeNodeKind::Block => Some(
            state
                .block_change_kinds
                .get(&node.id)
                .copied()
                .map(HeaderChangeKind::Block)
                .unwrap_or(HeaderChangeKind::Unknown),
        ),
        TreeNodeKind::Root | TreeNodeKind::Directory => None,
    }
}

/// Picks the UI mode by precedence: recap, then speed read for the current
/// block, then root navigation, then diff/source review.
fn current_ui_mode(state: &AppState) -> UiMode {
    if is_recap_mode(state) {
        UiMode::Recap
    } else if state.speed_read.is_active_for(state.navigator.current_id()) {
        UiMode::SpeedRead
    } else if state.navigator.current_id() == state.navigator.tree.root() {
        UiMode::Navigation
    } else {
        match state.view_mode {
            ViewMode::Diff => UiMode::DiffReview,
            ViewMode::Source => UiMode::SourceReview,
        }
    }
}

fn mode_banner_label(mode: UiMode) -> &'static str {
    match mode {
        UiMode::Navigation => "Navigation Mode",
        UiMode::DiffReview => "Diff Mode",
        UiMode::SourceReview => "Source Mode",
        UiMode::SpeedRead => "Speed Read Mode",
        UiMode::Recap => "Recap Mode",
    }
}

fn format_header_row(text: &str, palette: &UiPalette, bold: bool) -> Line<'static> {
    let style = if bold {
        Style::default()
            .fg(palette.fg)
            .bg(palette.meta_bg)
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default().fg(palette.dim).bg(palette.meta_bg)
    };

    Line::from(Span::styled(text.to_string(), style))
}

fn scope_selector_hint_text(keybinds: &TuiKeybindsConfig, pass_defaults: PassDefaults) -> String {
    let budget = format_reading_estimate(pass_defaults.budget.seconds());
    let start = match pass_defaults.pass {
        ReviewPass::Full => format!(
            "[Enter] review all  [{}] focused pass (~{budget})",
            keybinds.focused_pass
        ),
        ReviewPass::Focused => format!("[Enter] focused pass (~{budget})"),
    };

    format!(
        "{start}  [{}/{}] move  [{}] quit",
        keybinds.scroll_down, keybinds.scroll_up, keybinds.quit
    )
}

fn build_action_lines(
    width: u16,
    mode: UiMode,
    keybinds: &TuiKeybindsConfig,
    palette: &UiPalette,
) -> Vec<Line<'static>> {
    let approve_action = format_key_action(keybinds.approve, "approve");
    let note_action = format_key_action(keybinds.note, note_action_label(keybinds.note));
    let mode_action = format_key_action(keybinds.toggle_view, "mode");
    let quit_action = format_key_action(keybinds.quit, "quit");
    let phrases = match mode {
        UiMode::Navigation => vec![
            format!("[{}/{}]move", keybinds.scroll_down, keybinds.scroll_up),
            format!("[{}/{}/Enter]open", keybinds.next, keybinds.child),
            format!("[{}/{}]back", keybinds.prev, keybinds.parent),
            approve_action,
            note_action,
            quit_action,
        ],
        UiMode::DiffReview | UiMode::SourceReview => vec![
            approve_action,
            note_action,
            mode_action,
            format_key_action(keybinds.parent, "parent"),
            format_key_action(keybinds.child, "child"),
            "[Space]advance".to_string(),
            "[PgUp/PgDown]".to_string(),
            format_key_action(keybinds.prev, "prev"),
            format_key_action(keybinds.next, "next"),
            format_key_action(keybinds.scroll_down, "down"),
            format_key_action(keybinds.scroll_up, "up"),
            quit_action,
        ],
        UiMode::SpeedRead => vec![
            approve_action,
            note_action,
            "[Space]play/pause".to_string(),
            "[j]prev".to_string(),
            "[l]next".to_string(),
            "[J/L]sentence".to_string(),
            "[-/=]wpm".to_string(),
            "[[/]]words".to_string(),
            "[0]reset".to_string(),
            format!("[{}/Esc]exit", keybinds.speed_read),
            quit_action,
        ],
        UiMode::Recap => vec![recap_done_action_text(keybinds), quit_action],
    };

    pack_action_phrases(width, &phrases)
        .into_iter()
        .map(|line| {
            Line::from(Span::styled(
                line,
                Style::default()
                    .fg(palette.dim)
                    .bg(palette.bg)
                    .add_modifier(Modifier::BOLD),
            ))
        })
        .collect()
}

fn pack_action_phrases(width: u16, phrases: &[String]) -> Vec<String> {
    let max_width = usize::from(width.max(1));
    let mut lines = Vec::new();
    let mut current = String::new();
    let mut current_width = 0usize;

    for phrase in phrases {
        let phrase_width = UnicodeWidthStr::width(phrase.as_str());

        if current.is_empty() {
            current.push_str(phrase);
            current_width = phrase_width;
            continue;
        }

        if current_width.saturating_add(1).saturating_add(phrase_width) <= max_width {
            current.push(' ');
            current.push_str(phrase);
            current_width = current_width.saturating_add(1).saturating_add(phrase_width);
        } else {
            lines.push(std::mem::take(&mut current));
            current.push_str(phrase);
            current_width = phrase_width;
        }
    }

    if !current.is_empty() {
        lines.push(current);
    }

    if lines.is_empty() {
        vec![String::new()]
    } else {
        lines
    }
}

fn note_action_label(key: char) -> &'static str {
    if key.eq_ignore_ascii_case(&'c') {
        "comment"
    } else {
        "note"
    }
}

fn format_key_action(key: char, label: &str) -> String {
    let mut chars = label.chars();

    let Some(first) = chars.next() else {
        return format!("[{key}]");
    };

    if first.eq_ignore_ascii_case(&key) {
        format!("[{key}]{}", chars.as_str())
    } else {
        format!("[{key}]{label}")
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FooterProgressCounts {
    reviewed: usize,
    commented: usize,
    skipped: usize,
    remaining: usize,
    total: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FooterProgressBarWidths {
    commented: u16,
    skipped: u16,
    reviewed: u16,
    empty: u16,
}

fn footer_progress_counts(state: &AppState) -> FooterProgressCounts {
    let total = state.initial_remaining_blocks;
    let reviewed = total.saturating_sub(state.remaining_blocks);
    // Commented and skipped blocks are still reviewable; both are highlighted
    // subsets of `remaining`, with comments taking visual precedence over skip
    // state.
    let commented = state
        .commented_nodes
        .intersection(&state.reviewable_nodes)
        .count();
    let skipped = state
        .skipped_nodes
        .intersection(&state.reviewable_nodes)
        .filter(|node_id| !state.commented_nodes.contains(node_id))
        .count();

    FooterProgressCounts {
        reviewed,
        commented,
        skipped,
        remaining: state.remaining_blocks,
        total,
    }
}

#[cfg(test)]
fn footer_progress_ratio(state: &AppState) -> f64 {
    let counts = footer_progress_counts(state);

    if counts.total > 0 {
        counts.reviewed as f64 / counts.total as f64
    } else {
        1.0
    }
}

fn footer_progress_bar_widths(counts: FooterProgressCounts, width: u16) -> FooterProgressBarWidths {
    if width == 0 {
        return FooterProgressBarWidths {
            commented: 0,
            skipped: 0,
            reviewed: 0,
            empty: 0,
        };
    }

    if counts.total == 0 {
        return FooterProgressBarWidths {
            commented: 0,
            skipped: 0,
            reviewed: width,
            empty: 0,
        };
    }

    let commented_count = counts.commented.min(counts.total);
    let skipped_count = counts
        .skipped
        .min(counts.total.saturating_sub(commented_count));
    let reviewed_count = counts.reviewed.min(
        counts
            .total
            .saturating_sub(commented_count.saturating_add(skipped_count)),
    );
    let commented_end = scaled_footer_progress_width(commented_count, counts.total, width);
    let skipped_end = scaled_footer_progress_width(
        commented_count.saturating_add(skipped_count),
        counts.total,
        width,
    )
    .max(commented_end);
    let reviewed_end = scaled_footer_progress_width(
        commented_count
            .saturating_add(skipped_count)
            .saturating_add(reviewed_count),
        counts.total,
        width,
    )
    .max(skipped_end);

    FooterProgressBarWidths {
        commented: commented_end,
        skipped: skipped_end.saturating_sub(commented_end),
        reviewed: reviewed_end.saturating_sub(skipped_end),
        empty: width.saturating_sub(reviewed_end),
    }
}

fn scaled_footer_progress_width(count: usize, total: usize, width: u16) -> u16 {
    if total == 0 {
        return width;
    }

    let count = count.min(total) as u128;
    let total = total as u128;
    let width = u128::from(width);
    u16::try_from((count * width + (total / 2)) / total).unwrap_or(u16::MAX)
}

fn footer_progress_line(state: &AppState, palette: &UiPalette) -> Line<'static> {
    let counts = footer_progress_counts(state);
    let label_bg = Style::default().bg(palette.bg);
    let mut spans = vec![
        Span::styled(
            format!("{} reviewed", counts.reviewed),
            label_bg.fg(palette.add),
        ),
        Span::styled(" · ", label_bg.fg(palette.dim)),
        Span::styled(
            format!("{} commented", counts.commented),
            label_bg.fg(palette.orange),
        ),
        Span::styled(" · ", label_bg.fg(palette.dim)),
    ];

    if counts.skipped > 0 {
        spans.push(Span::styled(
            format!("{} skipped", counts.skipped),
            label_bg.fg(palette.dim),
        ));
        spans.push(Span::styled(" · ", label_bg.fg(palette.dim)));
    }

    spans.push(Span::styled(
        format!("{} remaining", counts.remaining),
        label_bg.fg(palette.yellow),
    ));

    Line::from(spans)
}

fn render_footer_progress_bar(
    frame: &mut Frame,
    counts: FooterProgressCounts,
    area: Rect,
    palette: &UiPalette,
) {
    let widths = footer_progress_bar_widths(counts, area.width);
    let commented_end = widths.commented;
    let skipped_end = commented_end.saturating_add(widths.skipped);
    let reviewed_end = skipped_end.saturating_add(widths.reviewed);
    let buffer = frame.buffer_mut();
    let bottom = area.y.saturating_add(area.height);
    let right = area.x.saturating_add(area.width);

    for row in area.y..bottom {
        for column in area.x..right {
            let offset = column.saturating_sub(area.x);
            let segment_color = if offset < commented_end {
                Some(palette.orange)
            } else if offset < skipped_end {
                Some(palette.context)
            } else if offset < reviewed_end {
                Some(palette.add)
            } else {
                None
            };

            let Some(cell) = buffer.cell_mut((column, row)) else {
                continue;
            };

            match segment_color {
                Some(color) => {
                    cell.set_symbol("█").set_fg(color).set_bg(palette.bg);
                }
                None => {
                    cell.set_symbol(" ").set_bg(palette.bg);
                }
            }
        }
    }
}

fn render_right_aligned_line(frame: &mut Frame, area: Rect, line: &Line<'_>) {
    if area.width == 0 || area.height == 0 {
        return;
    }

    let text_width = line_display_width(line);
    let text_width = u16::try_from(text_width).unwrap_or(u16::MAX);
    let mut x = area.x.saturating_add(area.width.saturating_sub(text_width));
    let y = area.y;
    let right = area.x.saturating_add(area.width);
    let buffer = frame.buffer_mut();

    for span in &line.spans {
        for ch in span.content.chars() {
            let width = UnicodeWidthChar::width(ch).unwrap_or(0);

            if width == 0 {
                continue;
            }

            if x >= right {
                return;
            }

            let symbol = ch.to_string();

            if let Some(cell) = buffer.cell_mut((x, y)) {
                cell.set_symbol(&symbol).set_style(span.style);
            }

            x = x.saturating_add(u16::try_from(width).unwrap_or(u16::MAX));
        }
    }
}

fn render_footer(frame: &mut Frame, state: &AppState, area: Rect, palette: &UiPalette) {
    if let Some(error) = &state.action_error {
        render_action_error(frame, error, area, palette);
        return;
    }

    let counts = footer_progress_counts(state);
    render_footer_progress_bar(frame, counts, area, palette);
    let line = footer_progress_line(state, palette);
    render_right_aligned_line(frame, area, &line);
}

fn render_action_error(frame: &mut Frame, error: &str, area: Rect, palette: &UiPalette) {
    let style = Style::default().fg(palette.del).bg(palette.bg);
    frame.render_widget(Paragraph::new(Span::styled(error, style)), area);
}

fn render_recap_view(frame: &mut Frame, state: &AppState, area: Rect, palette: &UiPalette) {
    let lines = recap_summary_lines(state)
        .into_iter()
        .map(|line| {
            let style = if line == "All Done" {
                Style::default()
                    .fg(palette.fg)
                    .bg(palette.meta_bg)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(palette.dim).bg(palette.code_bg)
            };

            Line::from(Span::styled(line, style))
        })
        .collect::<Vec<_>>();

    let panel = UiBlock::default()
        .title(" Review Recap ")
        .borders(ratatui::widgets::Borders::ALL)
        .style(Style::default().bg(palette.code_bg).fg(palette.fg));
    frame.render_widget(
        Paragraph::new(lines)
            .block(panel)
            .alignment(Alignment::Left)
            .wrap(Wrap { trim: false }),
        area,
    );
}

fn recap_footer_hint_text(keybinds: &TuiKeybindsConfig) -> String {
    format!(
        "Press [{}] review something else or [{}/Esc] exit",
        recap_done_key(keybinds),
        keybinds.quit
    )
}

fn focused_pass_recap_hint_text(
    keybinds: &TuiKeybindsConfig,
    continuation: Option<PassContinuation>,
) -> String {
    let rest = format!(
        "[{}] review something else  [{}/Esc] exit",
        recap_done_key(keybinds),
        keybinds.quit
    );

    match continuation {
        Some(PassContinuation::FullReviewOrNextPass) => format!(
            "Press [Enter] continue full review  [{}] next focused pass  {rest}",
            keybinds.focused_pass
        ),
        Some(PassContinuation::FullReview) => {
            format!("Press [Enter] continue full review  {rest}")
        }
        Some(PassContinuation::Nothing) | None => format!("Press {rest}"),
    }
}

fn render_recap_footer(frame: &mut Frame, area: Rect, palette: &UiPalette, hint: String) {
    frame.render_widget(
        Paragraph::new(Line::from(Span::styled(
            hint,
            Style::default()
                .fg(palette.fg)
                .bg(palette.bg)
                .add_modifier(Modifier::BOLD),
        )))
        .alignment(Alignment::Center)
        .style(Style::default().bg(palette.bg)),
        area,
    );
}

fn recap_summary_lines(state: &AppState) -> Vec<String> {
    if let Some(plan) = &state.onboarding {
        if matches!(plan.purpose, CardQueuePurpose::FocusedPass { .. }) && plan.cards.is_empty() {
            return vec![
                "Nothing new for a focused pass".to_string(),
                format!("Scope: {}", plan.title),
                plan.description.clone(),
            ];
        }

        let (completed, heading, outside) = match plan.purpose {
            CardQueuePurpose::Plan(purpose) => (
                format!("{} pass complete", purpose.label()),
                format!("Plan: {}", plan.title),
                "This completes only the selected pass, not the repository review.".to_string(),
            ),
            CardQueuePurpose::FocusedPass { remainder: 0, .. } => (
                "Focused pass complete".to_string(),
                format!("Scope: {}", plan.title),
                "Every pending block in this scope was part of the pass.".to_string(),
            ),
            CardQueuePurpose::FocusedPass { remainder, .. } => (
                "Focused pass complete".to_string(),
                format!("Scope: {}", plan.title),
                format!(
                    "Outside this pass: {remainder} pending block{} in this scope remain unreviewed.",
                    if remainder == 1 { "" } else { "s" }
                ),
            ),
        };
        return vec![
            completed,
            heading,
            plan.description.clone(),
            String::new(),
            format!("Selected cards: {}", plan.cards.len()),
            format!("Approvals: {} blocks", state.session_recap.approved_blocks),
            format!("Notes: {}", state.session_recap.comments),
            format!("Skipped: {} cards", state.skipped_nodes.len()),
            format!(
                "Still unreviewed in this pass: {} cards",
                state.remaining_blocks
            ),
            outside,
        ];
    }

    let mut lines = vec![
        "All Done".to_string(),
        format!("Scope: {}", state.scope_label),
        String::new(),
    ];

    let initial_reviewed = state
        .total_blocks
        .saturating_sub(state.initial_remaining_blocks);
    let current_reviewed = state.total_blocks.saturating_sub(state.remaining_blocks);
    let session_delta = current_reviewed.saturating_sub(initial_reviewed);
    lines.push(format!(
        "Scope progress: {current_reviewed}/{} blocks reviewed (+{session_delta} this session)",
        state.total_blocks
    ));

    let start_coverage = coverage_percent(initial_reviewed, state.total_blocks);
    let end_coverage = coverage_percent(current_reviewed, state.total_blocks);
    lines.push(format!(
        "Scope coverage: {start_coverage:.1}% -> {end_coverage:.1}% ({:+.1}%)",
        end_coverage - start_coverage
    ));
    lines.push(String::new());

    if !state.session_recap.has_activity() {
        lines.push("All Done (no reviews or feedback recorded)".to_string());
        return lines;
    }

    lines.push("Session recap:".to_string());
    lines.push(format!(
        "Approvals: {} blocks",
        state.session_recap.approved_blocks
    ));
    lines.push(format!("Notes: {}", state.session_recap.comments));
    lines.push(format!(
        "Blocks touched: {}",
        state.session_recap.blocks_touched
    ));

    lines
}

fn coverage_percent(reviewed: usize, total: usize) -> f64 {
    if total == 0 {
        return 100.0;
    }

    (reviewed as f64 / total as f64) * 100.0
}

fn build_content_lines(
    state: &mut AppState,
    node: &ContentNodeSnapshot,
    palette: &UiPalette,
    code_height: u16,
    code_width: u16,
) -> BuiltContent {
    match node.kind {
        TreeNodeKind::Block => build_block_lines(state, node, palette, code_height, code_width),
        TreeNodeKind::File => build_file_lines(state, node, palette, code_height, code_width),
        TreeNodeKind::Directory => {
            let lines = build_directory_lines(state, node, palette, code_height);
            wrapped_listing_content(lines, code_width)
        }
        TreeNodeKind::Root => {
            let lines = build_root_lines(state, palette, code_height);
            wrapped_listing_content(lines, code_width)
        }
    }
}

fn wrapped_listing_content(lines: Vec<Line<'static>>, code_width: u16) -> BuiltContent {
    let rows = wrap_lines_into_rows(lines, code_width).rows;

    BuiltContent {
        total_lines: rows.len(),
        lines: rows,
        focus_row_range: None,
        comment_rows: None,
    }
}

fn load_file_lines(
    state: &mut AppState,
    path: &RepoPath,
) -> Result<Option<Arc<[String]>>, Arc<str>> {
    if path.is_root() {
        return Ok(None);
    }

    let path_buf = PathBuf::from(path.as_str());

    if let Some(lines) = state.file_cache.get(&path_buf) {
        return lines.clone().map(Some);
    }

    let lines = match load_file_contents_for_scope(
        &state.review_scope,
        state.repo_root.as_deref(),
        path,
    ) {
        Ok(None) => return Ok(None),
        Ok(Some(contents)) => Ok(contents
            .lines()
            .map(str::to_owned)
            .collect::<Vec<_>>()
            .into()),
        Err(error) => {
            let reason = single_line_error(&error);
            tracing::warn!(path = path.as_str(), error = %reason, "failed to load file contents");
            Err(Arc::from(reason))
        }
    };
    state.file_cache.insert(path_buf, lines.clone());
    lines.map(Some)
}

/// `Ok(None)` means the scope has no text for the path (absent, or binary in a
/// revision).
fn load_file_contents_for_scope(
    scope: &ScopePreset,
    repo_root: Option<&Path>,
    path: &RepoPath,
) -> Result<Option<String>> {
    match scope {
        ScopePreset::All | ScopePreset::MainDiff | ScopePreset::DirtyWorktree => {
            let path = repo_root
                .map(|repo_root| repo_root.join(path.as_str()))
                .unwrap_or_else(|| PathBuf::from(path.as_str()));

            match std::fs::read_to_string(&path) {
                Ok(contents) => Ok(Some(contents)),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
                Err(error) => {
                    Err(error).with_context(|| format!("failed to read {}", path.display()))
                }
            }
        }
        ScopePreset::Commit { id, .. } => load_file_contents_from_revision(repo_root, id, path),
        ScopePreset::RevisionRange { end, .. } => {
            load_file_contents_from_revision(repo_root, end, path)
        }
    }
}

fn load_file_contents_from_revision(
    repo_root: Option<&Path>,
    revision: &str,
    path: &RepoPath,
) -> Result<Option<String>> {
    let repo = repo_for_tui_state(repo_root)?;
    let workdir_prefix = repo_root
        .and_then(path_utils::current_workdir_prefix_for_repo_root)
        .or_else(workdir_prefix_from_git_root);

    vcs::file_text_for_path_in_revision(&repo, revision, path, workdir_prefix.as_deref())
        .with_context(|| format!("failed to read {} at {revision}", path.as_str()))
}

fn repo_for_tui_state(repo_root: Option<&Path>) -> Result<gix::Repository> {
    match repo_root {
        Some(repo_root) => gix::open(repo_root)
            .with_context(|| format!("failed to open git repository at {}", repo_root.display())),
        None => vcs::repo_from_workdir(),
    }
}

fn focus_block_for_content_node(
    state: &AppState,
    node: &ContentNodeSnapshot,
) -> Option<crate::block::Block> {
    if let Some(focus_block_id) = state
        .focus_block
        .filter(|block_id| node_contains_block(&state.navigator.tree, node.id, *block_id))
    {
        return state.navigator.tree.node(focus_block_id).block.clone();
    }

    if matches!(node.kind, TreeNodeKind::Block) {
        node.block.clone()
    } else {
        None
    }
}

fn is_base_only_diff_node(state: &AppState, node: &ContentNodeSnapshot) -> bool {
    matches!(node.kind, TreeNodeKind::Block)
        && state
            .diff_block_sides
            .get(&node.id)
            .is_some_and(DiffBlockSides::is_base_only)
}

fn should_include_added_block_insertion_context(
    state: &AppState,
    node: &ContentNodeSnapshot,
) -> bool {
    // Newly inserted blocks need surrounding unchanged rows to show where the
    // insertion lands; otherwise a trailing added blank line has no context.
    matches!(node.kind, TreeNodeKind::Block)
        && state
            .block_change_kinds
            .get(&node.id)
            .is_some_and(|kind| matches!(kind, BlockChangeKind::Added))
}

fn focus_line_span_for_node(
    state: &AppState,
    node: &ContentNodeSnapshot,
    file_line_count: usize,
) -> Option<std::ops::Range<usize>> {
    let focus_block = focus_block_for_content_node(state, node)?;
    let mut start = focus_block.start_line.min(file_line_count);
    let mut end = focus_block.end_line.min(file_line_count);

    if start >= end {
        return None;
    }

    if state.view_mode == ViewMode::Diff
        && let vcs::BlockDiffFocusMode::ChangedWithContext { context_lines } =
            state.block_diff_focus_mode
    {
        start = start.saturating_sub(context_lines);
        end = end.saturating_add(context_lines).min(file_line_count);
    }

    Some(start..end)
}

fn block_line_span_for_node(
    node: &ContentNodeSnapshot,
    file_line_count: usize,
) -> Option<std::ops::Range<usize>> {
    let block = node.block.as_ref()?;
    let start = block.start_line.min(file_line_count);
    let end = block.end_line.min(file_line_count);
    (start < end).then_some(start..end)
}

fn focus_block_line_span_for_node(
    state: &AppState,
    node: &ContentNodeSnapshot,
    file_line_count: usize,
) -> Option<std::ops::Range<usize>> {
    let block = focus_block_for_content_node(state, node)?;
    let start = block.start_line.min(file_line_count);
    let end = block.end_line.min(file_line_count);
    (start < end).then_some(start..end)
}

fn changed_focus_line_span_for_source_node(
    state: &mut AppState,
    node: &ContentNodeSnapshot,
    file_line_count: usize,
) -> Option<std::ops::Range<usize>> {
    if !state.review_scope.is_diff_scope() {
        return None;
    }

    let focus_block_line_span = focus_block_line_span_for_node(state, node, file_line_count)?;

    let Ok(vcs::FileDiff::Text { hunks, .. }) = cached_file_diff_for_node(state, node)? else {
        return None;
    };

    changed_line_span_for_block(hunks, &focus_block_line_span)
}

fn changed_line_span_for_block(
    hunks: &[vcs::DiffHunk],
    block_line_span: &std::ops::Range<usize>,
) -> Option<std::ops::Range<usize>> {
    let mut first = None;
    let mut last = None;

    for hunk in hunks {
        let mut new_line = hunk.new_start;

        for line in &hunk.lines {
            match line.kind {
                vcs::DiffLineKind::Context => {
                    new_line = new_line.saturating_add(1);
                }
                vcs::DiffLineKind::Added => {
                    let anchor_index =
                        usize::try_from(new_line.saturating_sub(1)).unwrap_or(usize::MAX);

                    if block_line_span.contains(&anchor_index) {
                        first.get_or_insert(anchor_index);
                        last = Some(anchor_index.saturating_add(1));
                    }

                    new_line = new_line.saturating_add(1);
                }
                vcs::DiffLineKind::Removed => {
                    let anchor_index =
                        usize::try_from(new_line.saturating_sub(1)).unwrap_or(usize::MAX);

                    if block_line_span.contains(&anchor_index) {
                        first.get_or_insert(anchor_index);
                        last = Some(anchor_index.saturating_add(1));
                    }
                }
            }
        }
    }

    first.zip(last).map(|(start, end)| start..end)
}

fn build_source_context_content(
    state: &mut AppState,
    node: &ContentNodeSnapshot,
    palette: &UiPalette,
    code_width: u16,
) -> BuiltContent {
    if is_base_only_diff_node(state, node)
        && let Some(block) = node.block.as_ref()
    {
        let lines = block
            .content
            .lines()
            .map(|line| {
                format_code_line(
                    &mut state.highlighted_line_cache,
                    line,
                    palette,
                    node.language.as_ref(),
                )
            })
            .collect::<Vec<_>>();
        let raw_lines = block
            .content
            .lines()
            .map(ToString::to_string)
            .collect::<Vec<_>>();
        let line_count = raw_lines.len();
        return wrapped_source_content(
            lines,
            &raw_lines,
            block.start_line,
            Some(&(0..line_count)),
            code_width,
        );
    }

    let language = node.language;

    let file_lines = match load_file_lines(state, &node.path) {
        Ok(file_lines) => file_lines,
        Err(reason) => return source_unavailable_message(&reason, palette, code_width),
    };

    let Some(file_lines) = file_lines else {
        if let Some(block) = &node.block {
            let lines = block
                .content
                .lines()
                .map(|line| {
                    format_code_line(
                        &mut state.highlighted_line_cache,
                        line,
                        palette,
                        language.as_ref(),
                    )
                })
                .collect::<Vec<_>>();
            let raw_lines = block
                .content
                .lines()
                .map(ToString::to_string)
                .collect::<Vec<_>>();
            let line_count = raw_lines.len();
            return wrapped_source_content(
                lines,
                &raw_lines,
                block.start_line,
                Some(&(0..line_count)),
                code_width,
            );
        }

        return content_message("(File missing)", None, palette, code_width);
    };

    let highlight_line_span = focus_line_span_for_node(state, node, file_lines.len());
    let focus_line_range = changed_focus_line_span_for_source_node(state, node, file_lines.len())
        .or_else(|| highlight_line_span.clone());

    let mut lines = Vec::with_capacity(file_lines.len());

    for (index, line) in file_lines.iter().enumerate() {
        if highlight_line_span
            .as_ref()
            .is_some_and(|focus| focus.contains(&index))
        {
            lines.push(format_code_line(
                &mut state.highlighted_line_cache,
                line,
                palette,
                language.as_ref(),
            ));
        } else if highlight_line_span.is_some() {
            lines.push(format_context_line(
                &mut state.highlighted_line_cache,
                line,
                palette,
                language.as_ref(),
            ));
        } else {
            lines.push(format_code_line(
                &mut state.highlighted_line_cache,
                line,
                palette,
                language.as_ref(),
            ));
        }
    }

    wrapped_source_content(
        lines,
        file_lines.as_ref(),
        0,
        focus_line_range.as_ref(),
        code_width,
    )
}

/// Rows a view can address: `content_height` and ratatui's scroll offset are
/// `u16`, so longer content is cut to a window of this many rows.
const MAX_VIEW_ROWS: usize = u16::MAX as usize;

/// Source content for `raw_lines` (file lines from `start_line`) rendered as
/// `lines`, word-wrapped into rows of `code_width` cells. Content taller than
/// `MAX_VIEW_ROWS` keeps only the whole lines of a window around the focus.
fn wrapped_source_content(
    lines: Vec<Line<'static>>,
    raw_lines: &[String],
    start_line: usize,
    focus_line_range: Option<&std::ops::Range<usize>>,
    code_width: u16,
) -> BuiltContent {
    let wrapped = wrap_lines_into_rows(lines, code_width);
    let window = row_window_lines(&wrapped.line_row_prefixes, focus_line_range);
    let prefixes = &wrapped.line_row_prefixes;
    let row_base = prefixes[window.start];
    let focus_row_range = focus_line_range
        .and_then(|range| {
            wrapped.row_range(&(range.start.max(window.start)..range.end.min(window.end)))
        })
        .map(|rows| rows.start - row_base..rows.end - row_base);
    let comment_rows = window
        .clone()
        .map(|index| CommentContextRow {
            scope_line_index: start_line.saturating_add(index),
            text: raw_lines[index].clone(),
            display_row_range: prefixes[index] - row_base..prefixes[index + 1] - row_base,
            anchor: CommentAnchorRowCapture::SourceLine {
                line_index: start_line.saturating_add(index),
            },
        })
        .collect();
    let row_end = prefixes[window.end];
    let mut rows = wrapped.rows;
    rows.truncate(row_end);
    rows.drain(..row_base);

    BuiltContent {
        total_lines: rows.len(),
        lines: rows,
        focus_row_range,
        comment_rows: Some(comment_rows),
    }
}

/// Lines whose rows fit in `MAX_VIEW_ROWS`, starting about half a window
/// above the focus and pulled back when that would run past the end.
fn row_window_lines(
    line_row_prefixes: &[usize],
    focus_line_range: Option<&std::ops::Range<usize>>,
) -> std::ops::Range<usize> {
    let line_count = line_row_prefixes.len().saturating_sub(1);
    let total_rows = line_row_prefixes[line_count];

    if total_rows <= MAX_VIEW_ROWS {
        return 0..line_count;
    }

    let focus_row =
        focus_line_range.map_or(0, |range| line_row_prefixes[range.start.min(line_count)]);
    let start_row = focus_row
        .saturating_sub(MAX_VIEW_ROWS / 2)
        .min(total_rows - MAX_VIEW_ROWS);
    let first = line_row_prefixes.partition_point(|&row| row < start_row);
    let end_row = line_row_prefixes[first] + MAX_VIEW_ROWS;
    let end = line_row_prefixes.partition_point(|&row| row <= end_row) - 1;
    first..end
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ContextualDiffRow {
    kind: vcs::DiffLineKind,
    old_line: Option<u32>,
    new_line: Option<u32>,
    text: String,
    anchor_index: usize,
}

fn build_contextual_diff_rows(
    file_lines: &[String],
    hunks: &[vcs::DiffHunk],
) -> Vec<ContextualDiffRow> {
    build_contextual_diff_rows_matching(file_lines, hunks, None)
}

fn build_contextual_diff_rows_for_line_span(
    file_lines: &[String],
    hunks: &[vcs::DiffHunk],
    line_span: &std::ops::Range<usize>,
) -> Vec<ContextualDiffRow> {
    build_contextual_diff_rows_matching(file_lines, hunks, Some(line_span))
}

fn build_contextual_diff_rows_matching(
    file_lines: &[String],
    hunks: &[vcs::DiffHunk],
    line_span: Option<&std::ops::Range<usize>>,
) -> Vec<ContextualDiffRow> {
    let mut rows = Vec::new();
    let mut old_line: u32 = 1;
    let mut new_line: u32 = 1;

    for hunk in hunks {
        push_contextual_diff_gap_rows(
            &mut rows,
            file_lines,
            &mut old_line,
            &mut new_line,
            hunk.new_start,
            line_span,
        );

        for line in &hunk.lines {
            match line.kind {
                vcs::DiffLineKind::Context => {
                    let line_index = usize::try_from(new_line.saturating_sub(1)).unwrap_or(0);

                    if contextual_diff_row_matches(line_span, line_index) {
                        rows.push(ContextualDiffRow {
                            kind: vcs::DiffLineKind::Context,
                            old_line: Some(old_line),
                            new_line: Some(new_line),
                            text: line.text.trim_end_matches('\n').to_string(),
                            anchor_index: line_index,
                        });
                    }

                    old_line = old_line.saturating_add(1);
                    new_line = new_line.saturating_add(1);
                }
                vcs::DiffLineKind::Added => {
                    let line_index = usize::try_from(new_line.saturating_sub(1)).unwrap_or(0);

                    if contextual_diff_row_matches(line_span, line_index) {
                        rows.push(ContextualDiffRow {
                            kind: vcs::DiffLineKind::Added,
                            old_line: None,
                            new_line: Some(new_line),
                            text: line.text.trim_end_matches('\n').to_string(),
                            anchor_index: line_index,
                        });
                    }

                    new_line = new_line.saturating_add(1);
                }
                vcs::DiffLineKind::Removed => {
                    let line_index = usize::try_from(new_line.saturating_sub(1)).unwrap_or(0);

                    if contextual_diff_row_matches(line_span, line_index) {
                        rows.push(ContextualDiffRow {
                            kind: vcs::DiffLineKind::Removed,
                            old_line: Some(old_line),
                            new_line: None,
                            text: line.text.trim_end_matches('\n').to_string(),
                            anchor_index: line_index,
                        });
                    }

                    old_line = old_line.saturating_add(1);
                }
            }
        }
    }

    let tail_end = u32::try_from(file_lines.len())
        .unwrap_or(u32::MAX)
        .saturating_add(1);
    push_contextual_diff_gap_rows(
        &mut rows,
        file_lines,
        &mut old_line,
        &mut new_line,
        tail_end,
        line_span,
    );

    rows
}

fn push_contextual_diff_gap_rows(
    rows: &mut Vec<ContextualDiffRow>,
    file_lines: &[String],
    old_line: &mut u32,
    new_line: &mut u32,
    end_new_line: u32,
    line_span: Option<&std::ops::Range<usize>>,
) {
    if end_new_line <= *new_line {
        return;
    }

    let start_new_line = *new_line;
    let emit_start = line_span
        .and_then(|span| u32::try_from(span.start).ok())
        .map(|start| start.saturating_add(1).max(start_new_line))
        .unwrap_or(start_new_line);
    let emit_end = line_span
        .and_then(|span| u32::try_from(span.end).ok())
        .map(|end| end.saturating_add(1).min(end_new_line))
        .unwrap_or(end_new_line);

    if emit_start < emit_end {
        let mut emit_old_line = old_line.saturating_add(emit_start.saturating_sub(start_new_line));

        for current_new_line in emit_start..emit_end {
            let line_index =
                usize::try_from(current_new_line.saturating_sub(1)).unwrap_or(usize::MAX);

            if let Some(text) = file_lines.get(line_index) {
                rows.push(ContextualDiffRow {
                    kind: vcs::DiffLineKind::Context,
                    old_line: Some(emit_old_line),
                    new_line: Some(current_new_line),
                    text: text.clone(),
                    anchor_index: line_index,
                });
            }

            emit_old_line = emit_old_line.saturating_add(1);
        }
    }

    let delta = end_new_line.saturating_sub(start_new_line);
    *old_line = old_line.saturating_add(delta);
    *new_line = end_new_line;
}

fn contextual_diff_row_matches(
    line_span: Option<&std::ops::Range<usize>>,
    anchor_index: usize,
) -> bool {
    line_span.is_none_or(|span| span.contains(&anchor_index))
}

fn focus_row_range_for_contextual_diff_rows(
    rows: &[ContextualDiffRow],
    focus_line_span: &std::ops::Range<usize>,
) -> Option<std::ops::Range<usize>> {
    let mut first = None;
    let mut last = None;

    for (index, row) in rows.iter().enumerate() {
        if focus_line_span.contains(&row.anchor_index) {
            first.get_or_insert(index);
            last = Some(index.saturating_add(1));
        }
    }

    first.zip(last).map(|(start, end)| start..end)
}

fn changed_focus_row_range_for_contextual_diff_rows(
    rows: &[ContextualDiffRow],
    focus_line_span: &std::ops::Range<usize>,
) -> Option<std::ops::Range<usize>> {
    let mut first = None;
    let mut last = None;

    for (index, row) in rows.iter().enumerate() {
        if row.kind == vcs::DiffLineKind::Context || !focus_line_span.contains(&row.anchor_index) {
            continue;
        }

        first.get_or_insert(index);
        last = Some(index.saturating_add(1));
    }

    first.zip(last).map(|(start, end)| start..end)
}

fn style_for_contextual_diff_row(
    row: &ContextualDiffRow,
    focus_line_span: Option<&std::ops::Range<usize>>,
    palette: &UiPalette,
) -> Style {
    match row.kind {
        vcs::DiffLineKind::Added => Style::default()
            .fg(palette.add)
            .bg(palette.code_bg)
            .add_modifier(Modifier::BOLD),
        vcs::DiffLineKind::Removed => Style::default()
            .fg(palette.del)
            .bg(palette.code_bg)
            .add_modifier(Modifier::BOLD),
        vcs::DiffLineKind::Context => {
            if focus_line_span.is_some_and(|focus| focus.contains(&row.anchor_index)) {
                Style::default()
                    .fg(palette.fg)
                    .bg(palette.code_bg)
                    .add_modifier(Modifier::DIM)
            } else {
                Style::default()
                    .fg(palette.context)
                    .bg(palette.code_bg)
                    .add_modifier(Modifier::DIM)
            }
        }
    }
}

struct RenderedContextualDiffLines {
    lines: Vec<Line<'static>>,
    row_ranges: Vec<std::ops::Range<usize>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DiffOverlayFormat {
    Full,
    Compact,
}

const FULL_DIFF_OVERLAY_GUTTER_WIDTH: usize = 14;

fn render_contextual_diff_lines(
    rows: &[ContextualDiffRow],
    focus_line_span: Option<&std::ops::Range<usize>>,
    palette: &UiPalette,
    code_width: u16,
    line_numbers: TuiDiffLineNumbers,
) -> RenderedContextualDiffLines {
    let mut lines = Vec::new();
    let mut row_ranges = Vec::with_capacity(rows.len());

    for row in rows {
        let style = style_for_contextual_diff_row(row, focus_line_span, palette);
        let row_lines = wrap_contextual_diff_row(row, style, code_width, line_numbers);
        let start = lines.len();
        lines.extend(row_lines);
        row_ranges.push(start..lines.len());
    }

    RenderedContextualDiffLines { lines, row_ranges }
}

fn wrap_contextual_diff_row(
    row: &ContextualDiffRow,
    style: Style,
    code_width: u16,
    line_numbers: TuiDiffLineNumbers,
) -> Vec<Line<'static>> {
    wrap_diff_overlay_parts(
        row.kind,
        row.old_line,
        row.new_line,
        &row.text,
        style,
        code_width,
        line_numbers,
    )
}

fn wrap_diff_overlay_row(
    line: &vcs::DiffLine,
    style: Style,
    code_width: u16,
    line_numbers: TuiDiffLineNumbers,
) -> Vec<Line<'static>> {
    wrap_diff_overlay_parts(
        line.kind,
        line.old_line,
        line.new_line,
        &line.text,
        style,
        code_width,
        line_numbers,
    )
}

fn wrap_diff_overlay_parts(
    kind: vcs::DiffLineKind,
    old_line: Option<u32>,
    new_line: Option<u32>,
    text: &str,
    style: Style,
    code_width: u16,
    line_numbers: TuiDiffLineNumbers,
) -> Vec<Line<'static>> {
    let available_width = usize::from(code_width.max(1));
    let format = diff_overlay_format_for_width(code_width, line_numbers);
    let prefix = diff_overlay_prefix(kind, old_line, new_line, format, available_width);
    let prefix_width = UnicodeWidthStr::width(prefix.as_str());
    let text = expand_tabs_for_display(text);

    if prefix_width >= available_width {
        let mut lines = vec![Line::from(Span::styled(prefix, style))];

        if text.is_empty() {
            return lines;
        }

        lines.extend(
            wrap_text_to_width(&text, available_width)
                .into_iter()
                .map(|chunk| Line::from(Span::styled(chunk, style))),
        );
        return lines;
    }

    let continuation_prefix = " ".repeat(prefix_width);
    let text_width = available_width.saturating_sub(prefix_width).max(1);
    let wrapped_text = wrap_text_to_width(&text, text_width);

    if wrapped_text.is_empty() {
        return vec![Line::from(Span::styled(prefix, style))];
    }

    let mut lines = Vec::with_capacity(wrapped_text.len());

    for (index, chunk) in wrapped_text.into_iter().enumerate() {
        let row_text = if index == 0 {
            format!("{prefix}{chunk}")
        } else {
            format!("{continuation_prefix}{chunk}")
        };
        lines.push(Line::from(Span::styled(row_text, style)));
    }

    lines
}

fn diff_overlay_format_for_width(
    code_width: u16,
    line_numbers: TuiDiffLineNumbers,
) -> DiffOverlayFormat {
    match line_numbers {
        TuiDiffLineNumbers::Disabled => DiffOverlayFormat::Compact,
        TuiDiffLineNumbers::OldNew if usize::from(code_width) <= FULL_DIFF_OVERLAY_GUTTER_WIDTH => {
            DiffOverlayFormat::Compact
        }
        TuiDiffLineNumbers::OldNew => DiffOverlayFormat::Full,
    }
}

fn diff_overlay_prefix(
    kind: vcs::DiffLineKind,
    old_line: Option<u32>,
    new_line: Option<u32>,
    format: DiffOverlayFormat,
    available_width: usize,
) -> String {
    let marker = diff_overlay_marker(kind);

    match format {
        DiffOverlayFormat::Full if available_width > FULL_DIFF_OVERLAY_GUTTER_WIDTH => {
            let old_col = format_diff_line_number(old_line);
            let new_col = format_diff_line_number(new_line);
            format!("{old_col} {new_col} {marker} ")
        }
        DiffOverlayFormat::Full | DiffOverlayFormat::Compact => {
            if available_width > 1 {
                format!("{marker} ")
            } else {
                marker.to_string()
            }
        }
    }
}

fn diff_overlay_marker(kind: vcs::DiffLineKind) -> char {
    match kind {
        vcs::DiffLineKind::Context => ' ',
        vcs::DiffLineKind::Added => '+',
        vcs::DiffLineKind::Removed => '-',
    }
}

fn wrap_text_to_width(text: &str, width: usize) -> Vec<String> {
    let width = width.max(1);

    if text.is_empty() {
        return vec![String::new()];
    }

    let mut wrapped = Vec::new();
    let mut current = String::new();
    let mut current_width = 0usize;

    for ch in text.chars() {
        let ch_width = UnicodeWidthChar::width(ch).unwrap_or(0);

        if ch_width > 0 && current_width > 0 && current_width.saturating_add(ch_width) > width {
            wrapped.push(std::mem::take(&mut current));
            current_width = 0;
        }

        current.push(ch);
        current_width = current_width.saturating_add(ch_width);
    }

    if !current.is_empty() || wrapped.is_empty() {
        wrapped.push(current);
    }

    wrapped
}

fn wrapped_text_line_count(text: &str, width: usize) -> usize {
    let width = width.max(1);

    if text.is_empty() {
        return 1;
    }

    let mut rows = 0usize;
    let mut current_width = 0usize;
    let mut current_has_chars = false;

    for ch in text.chars() {
        let ch_width = UnicodeWidthChar::width(ch).unwrap_or(0);

        if ch_width > 0 && current_width > 0 && current_width.saturating_add(ch_width) > width {
            rows = rows.saturating_add(1);
            current_width = 0;
        }

        current_width = current_width.saturating_add(ch_width);
        current_has_chars = true;
    }

    if current_has_chars || rows == 0 {
        rows = rows.saturating_add(1);
    }

    rows
}

fn focus_row_range_for_wrapped_contextual_diff_rows(
    row_ranges: &[std::ops::Range<usize>],
    focus_row_range: &std::ops::Range<usize>,
) -> Option<std::ops::Range<usize>> {
    if focus_row_range.is_empty() {
        return None;
    }

    let start = row_ranges.get(focus_row_range.start)?.start;
    let end = row_ranges.get(focus_row_range.end.saturating_sub(1))?.end;
    Some(start..end)
}

fn source_hint_text(keybinds: &TuiKeybindsConfig) -> String {
    format!("Press [{}] to view source", keybinds.toggle_view)
}

fn content_message(
    message: &str,
    source_hint_keybinds: Option<&TuiKeybindsConfig>,
    palette: &UiPalette,
    code_width: u16,
) -> BuiltContent {
    let mut lines = vec![Line::from(Span::styled(
        message.to_string(),
        Style::default().fg(palette.dim).bg(palette.code_bg),
    ))];

    if let Some(keybinds) = source_hint_keybinds {
        lines.push(Line::from(Span::styled(
            source_hint_text(keybinds),
            Style::default().fg(palette.dim).bg(palette.code_bg),
        )));
    }

    wrapped_listing_content(lines, code_width)
}

fn build_diff_context_content(
    state: &mut AppState,
    node: &ContentNodeSnapshot,
    palette: &UiPalette,
    code_width: u16,
) -> BuiltContent {
    if is_base_only_diff_node(state, node)
        && let Some(block) = node.block.as_ref()
    {
        return build_deleted_block_diff_content(state, block, palette, code_width);
    }

    let file_lines = match load_file_lines(state, &node.path) {
        Ok(Some(file_lines)) => file_lines,
        Ok(None) => return content_message("(File missing)", None, palette, code_width),
        Err(reason) => return source_unavailable_message(&reason, palette, code_width),
    };

    let display_line_span = focus_line_span_for_node(state, node, file_lines.len());
    let block_line_span = block_line_span_for_node(node, file_lines.len());
    let focus_block_line_span = focus_block_line_span_for_node(state, node, file_lines.len());
    let include_added_block_insertion_context =
        should_include_added_block_insertion_context(state, node);

    let file_diff = match cached_file_diff_for_node(state, node) {
        Some(Ok(file_diff)) => file_diff,
        Some(Err(reason)) => {
            return content_message(
                &format!("(Diff unavailable: {reason})"),
                None,
                palette,
                code_width,
            );
        }
        None => return content_message("(No path for diff)", None, palette, code_width),
    };

    match file_diff {
        vcs::FileDiff::Text { hunks, .. } => {
            let rows = match (
                node.kind,
                display_line_span.as_ref(),
                include_added_block_insertion_context,
            ) {
                (TreeNodeKind::Block, Some(display_span), false) => {
                    build_contextual_diff_rows_for_line_span(&file_lines, hunks, display_span)
                }
                (TreeNodeKind::Block, Some(display_span), true) => {
                    build_contextual_diff_rows(&file_lines, hunks)
                        .into_iter()
                        .filter(|row| {
                            display_span.contains(&row.anchor_index)
                                || row.kind == vcs::DiffLineKind::Context
                        })
                        .collect::<Vec<_>>()
                }
                _ => build_contextual_diff_rows(&file_lines, hunks),
            };
            let focus_row_range = focus_block_line_span
                .as_ref()
                .and_then(|focus| changed_focus_row_range_for_contextual_diff_rows(&rows, focus))
                .or_else(|| match node.kind {
                    TreeNodeKind::Block => block_line_span
                        .as_ref()
                        .and_then(|focus| focus_row_range_for_contextual_diff_rows(&rows, focus)),
                    _ => display_line_span
                        .as_ref()
                        .and_then(|focus| focus_row_range_for_contextual_diff_rows(&rows, focus)),
                });
            let highlight_span = match node.kind {
                TreeNodeKind::Block => block_line_span.as_ref(),
                _ => display_line_span.as_ref(),
            };
            let rendered = render_contextual_diff_lines(
                &rows,
                highlight_span,
                palette,
                code_width,
                state.diff_line_numbers,
            );
            let focus_row_range = focus_row_range.as_ref().and_then(|focus| {
                focus_row_range_for_wrapped_contextual_diff_rows(&rendered.row_ranges, focus)
            });
            let comment_rows = Some(
                rows.iter()
                    .zip(rendered.row_ranges.iter())
                    .map(|(row, display_row_range)| CommentContextRow {
                        scope_line_index: row.anchor_index,
                        text: format_diff_overlay_parts(
                            row.kind,
                            row.old_line,
                            row.new_line,
                            &row.text,
                            state.diff_line_numbers,
                            code_width,
                        ),
                        display_row_range: display_row_range.clone(),
                        anchor: CommentAnchorRowCapture::DiffRow {
                            row: DiffCommentAnchorRow {
                                kind: comment_anchor_diff_line_kind(row.kind),
                                old_line: row.old_line,
                                new_line: row.new_line,
                            },
                        },
                    })
                    .collect::<Vec<_>>(),
            );

            BuiltContent {
                total_lines: rendered.lines.len(),
                lines: rendered.lines,
                focus_row_range,
                comment_rows,
            }
        }
        vcs::FileDiff::NoTextChanges { .. } => content_message(
            "(No diff changes in this file)",
            Some(&state.keybinds),
            palette,
            code_width,
        ),
        vcs::FileDiff::Unavailable {
            reason: vcs::FileDiffUnavailableReason::Binary,
            ..
        } => content_message(
            "(Diff unavailable for binary file)",
            None,
            palette,
            code_width,
        ),
        vcs::FileDiff::Unavailable {
            reason: vcs::FileDiffUnavailableReason::External,
            ..
        } => content_message(
            "(Diff unavailable from external diff command)",
            None,
            palette,
            code_width,
        ),
    }
}

fn build_deleted_block_diff_content(
    state: &AppState,
    block: &crate::block::Block,
    palette: &UiPalette,
    code_width: u16,
) -> BuiltContent {
    let style = Style::default()
        .fg(palette.del)
        .bg(palette.code_bg)
        .add_modifier(Modifier::BOLD);
    let mut lines = Vec::new();

    for (offset, line) in block.content.lines().enumerate() {
        let diff_line = vcs::DiffLine {
            kind: vcs::DiffLineKind::Removed,
            old_line: Some(u32::try_from(block.start_line + offset + 1).unwrap_or(u32::MAX)),
            new_line: None,
            text: line.to_string(),
            is_focus: true,
        };
        lines.extend(wrap_diff_overlay_row(
            &diff_line,
            style,
            code_width,
            state.diff_line_numbers,
        ));
    }

    let total_lines = lines.len();
    let comment_rows = Some(
        block
            .content
            .lines()
            .enumerate()
            .scan(0usize, |display_start, (offset, line)| {
                let diff_line = vcs::DiffLine {
                    kind: vcs::DiffLineKind::Removed,
                    old_line: Some(
                        u32::try_from(block.start_line + offset + 1).unwrap_or(u32::MAX),
                    ),
                    new_line: None,
                    text: line.to_string(),
                    is_focus: false,
                };
                let row_line_count =
                    wrap_diff_overlay_row(&diff_line, style, code_width, state.diff_line_numbers)
                        .len();
                let row = CommentContextRow {
                    scope_line_index: block.start_line.saturating_add(offset),
                    text: format_diff_overlay_row_for_width(
                        &diff_line,
                        state.diff_line_numbers,
                        code_width,
                    ),
                    display_row_range: *display_start..display_start.saturating_add(row_line_count),
                    anchor: CommentAnchorRowCapture::DiffRow {
                        row: DiffCommentAnchorRow {
                            kind: CommentAnchorDiffLineKind::Removed,
                            old_line: diff_line.old_line,
                            new_line: diff_line.new_line,
                        },
                    },
                };
                *display_start = display_start.saturating_add(row_line_count);
                Some(row)
            })
            .collect::<Vec<_>>(),
    );

    BuiltContent {
        total_lines,
        lines,
        focus_row_range: Some(0..total_lines),
        comment_rows,
    }
}

fn build_block_lines(
    state: &mut AppState,
    node: &ContentNodeSnapshot,
    palette: &UiPalette,
    _code_height: u16,
    code_width: u16,
) -> BuiltContent {
    if state.view_mode == ViewMode::Diff {
        return build_diff_context_content(state, node, palette, code_width);
    }

    build_source_context_content(state, node, palette, code_width)
}

fn format_diff_overlay_row_for_width(
    line: &vcs::DiffLine,
    line_numbers: TuiDiffLineNumbers,
    code_width: u16,
) -> String {
    format_diff_overlay_parts(
        line.kind,
        line.old_line,
        line.new_line,
        &line.text,
        line_numbers,
        code_width,
    )
}

fn format_diff_overlay_parts(
    kind: vcs::DiffLineKind,
    old_line: Option<u32>,
    new_line: Option<u32>,
    text: &str,
    line_numbers: TuiDiffLineNumbers,
    code_width: u16,
) -> String {
    let available_width = usize::from(code_width.max(1));
    let format = diff_overlay_format_for_width(code_width, line_numbers);
    let prefix = diff_overlay_prefix(kind, old_line, new_line, format, available_width);
    let text = expand_tabs_for_display(text);
    let mut row = String::with_capacity(prefix.len().saturating_add(text.len()));
    row.push_str(&prefix);
    row.push_str(&text);
    row
}

#[cfg(test)]
fn format_diff_overlay_row(line: &vcs::DiffLine, line_numbers: TuiDiffLineNumbers) -> String {
    format_diff_overlay_row_for_width(line, line_numbers, u16::MAX)
}

fn format_diff_line_number(line: Option<u32>) -> String {
    match line {
        Some(number) => format!("{number:>5}"),
        None => "     ".to_string(),
    }
}

fn source_unavailable_message(reason: &str, palette: &UiPalette, code_width: u16) -> BuiltContent {
    content_message(
        &format!("(Source unavailable: {reason})"),
        None,
        palette,
        code_width,
    )
}

fn ensure_cached_file_diff<'a, F>(
    cache: &'a mut HashMap<PathBuf, Result<vcs::FileDiff, Arc<str>>>,
    path: &Path,
    load_file_diff: F,
) -> &'a Result<vcs::FileDiff, Arc<str>>
where
    F: FnOnce() -> Result<vcs::FileDiff>,
{
    cache.entry(path.to_path_buf()).or_insert_with(|| {
        load_file_diff().map_err(|error| {
            let reason = single_line_error(&error);
            tracing::warn!(path = %path.display(), error = %reason, "failed to load file diff");
            Arc::from(reason)
        })
    })
}

fn cached_file_diff_for_node<'a>(
    state: &'a mut AppState,
    node: &ContentNodeSnapshot,
) -> Option<&'a Result<vcs::FileDiff, Arc<str>>> {
    if node.path.is_root() {
        return None;
    }

    let review_scope = state.review_scope.clone();
    let diff_path = node.path.as_str().to_string();
    let path = PathBuf::from(&diff_path);

    Some(ensure_cached_file_diff(
        &mut state.file_diff_cache,
        &path,
        || {
            let query = review_scope.diff_query_for_path(&diff_path);
            let repo = repo_for_tui_state(state.repo_root.as_deref())?;

            match query {
                DiffQuery::MainDiff { path } => vcs::diff_for_file(&repo, &RepoPath::new(path)?),
                DiffQuery::DirtyWorktree { path } => {
                    vcs::diff_for_file_in_worktree(&repo, &RepoPath::new(path)?)
                }
                DiffQuery::Revision { revision, path } => {
                    vcs::diff_for_file_in_revision(&repo, &revision, &RepoPath::new(path)?)
                }
                DiffQuery::RevisionRange { start, end, path } => {
                    vcs::diff_for_file_in_range(&repo, &start, &end, &RepoPath::new(path)?)
                }
            }
        },
    ))
}

fn build_file_lines(
    state: &mut AppState,
    node: &ContentNodeSnapshot,
    palette: &UiPalette,
    _code_height: u16,
    code_width: u16,
) -> BuiltContent {
    if state.view_mode == ViewMode::Diff {
        return build_diff_context_content(state, node, palette, code_width);
    }

    build_source_context_content(state, node, palette, code_width)
}

fn build_directory_lines(
    state: &mut AppState,
    node: &ContentNodeSnapshot,
    palette: &UiPalette,
    _code_height: u16,
) -> Vec<Line<'static>> {
    let children = visible_directory_children(state, node.id);
    reseat_directory_cursor(state, node.id, &children);
    let selected_id = state.navigator.directory_cursor(node.id);

    if children.is_empty() {
        return vec![Line::from(Span::styled(
            "(Empty)",
            Style::default().fg(palette.context).bg(palette.code_bg),
        ))];
    }

    children
        .into_iter()
        .map(|child_id| {
            let child = state.navigator.tree.node(child_id);
            let label = match child.kind {
                TreeNodeKind::Directory => format!("  {}/", child.name),
                TreeNodeKind::File => format!("  {}", child.name),
                TreeNodeKind::Block => format!("  {}:{}", child.name, child.hash),
                TreeNodeKind::Root => child.name.clone(),
            };

            format_root_entry_line(&label, palette, selected_id == Some(child_id))
        })
        .collect()
}

fn build_root_lines(
    state: &mut AppState,
    palette: &UiPalette,
    _code_height: u16,
) -> Vec<Line<'static>> {
    let root_children = visible_root_children(state);

    reseat_root_cursor(state, &root_children);

    root_view_lines(state, &root_children, palette).lines
}

/// Root view lines: a summary header, then one entry line per root child
/// starting at `first_entry_line`.
struct RootViewLines {
    lines: Vec<Line<'static>>,
    first_entry_line: usize,
}

fn root_view_lines(
    state: &AppState,
    root_children: &[TreeNodeId],
    palette: &UiPalette,
) -> RootViewLines {
    let mut lines = Vec::new();
    lines.push(Line::from(vec![
        Span::styled(
            format!("Unreviewed blocks: {}", state.remaining_blocks),
            Style::default().fg(palette.fg).bg(palette.code_bg),
        ),
        Span::styled(
            format!(" (scope: {})", state.scope_label),
            Style::default().fg(palette.dim).bg(palette.code_bg),
        ),
    ]));
    lines.push(Line::from(Span::styled(
        format!("Files/dirs: {}", root_children.len()),
        Style::default().fg(palette.dim).bg(palette.code_bg),
    )));

    let kind_counts = review_metadata::sorted_visible_block_kind_counts(
        &state.navigator.tree,
        state.navigator.visible_nodes(),
    );

    let mut last_parent = "";

    for (kind, count) in kind_counts {
        let parent = review_metadata::parent_kind_label(kind);

        if parent != last_parent {
            if !last_parent.is_empty() {
                lines.push(Line::from(""));
            }

            lines.push(Line::from(Span::styled(
                format!("{parent}:"),
                Style::default().fg(palette.fg).bg(palette.code_bg),
            )));
            last_parent = parent;
        }

        lines.push(Line::from(Span::styled(
            format!("  {}: {count}", kind.as_str()),
            Style::default().fg(palette.dim).bg(palette.code_bg),
        )));
    }

    lines.push(Line::from(Span::styled(
        "",
        Style::default().bg(palette.code_bg),
    )));
    let first_entry_line = lines.len();

    let mut listing = root_children
        .iter()
        .map(|id| {
            let child = state.navigator.tree.node(*id);
            let name = match child.kind {
                TreeNodeKind::Directory => format!("  {}/", child.name),
                TreeNodeKind::File => format!("  {}", child.name),
                TreeNodeKind::Block => format!("  {}", child.name),
                TreeNodeKind::Root => child.name.clone(),
            };
            let selected = state.root_cursor == Some(*id);
            format_root_entry_line(&name, palette, selected)
        })
        .collect::<Vec<_>>();

    if listing.is_empty() {
        listing.push(Line::from(Span::styled(
            "(Empty repository)",
            Style::default().fg(palette.context).bg(palette.code_bg),
        )));
    }

    lines.append(&mut listing);

    RootViewLines {
        lines,
        first_entry_line,
    }
}

fn format_root_entry_line(entry: &str, palette: &UiPalette, selected: bool) -> Line<'static> {
    let style = if selected {
        Style::default().fg(palette.fg).bg(palette.meta_bg)
    } else {
        Style::default().fg(palette.context).bg(palette.code_bg)
    };

    Line::from(Span::styled(entry.to_string(), style)).style(style)
}

fn format_context_line(
    highlighted_line_cache: &mut HashMap<HighlightLineCacheKey, Vec<HighlightToken>>,
    line: &str,
    palette: &UiPalette,
    language: Option<&Language>,
) -> Line<'static> {
    let tokens = cached_highlighted_tokens_for_line(highlighted_line_cache, line, language);
    let mut spans = Vec::with_capacity(tokens.len() + 1);
    spans.push(Span::styled(
        CONTENT_GUTTER_SPACING,
        Style::default().fg(palette.context).bg(palette.code_bg),
    ));

    for token in tokens {
        let style = style_for_token(token.kind, palette)
            .fg(palette.context)
            .bg(palette.code_bg);
        spans.push(Span::styled(token.text.clone(), style));
    }

    Line::from(spans)
}

fn render_input_overlay(frame: &mut Frame, state: &AppState, area: Rect, palette: &UiPalette) {
    let overlay_width = input_overlay_width(area.width);
    let (title, hints, content, draft, cursor) = match &state.input_mode {
        InputMode::Editing { .. } => {
            let content = state.input_buffer.clone();
            let draft = state.input_draft.as_deref().filter(|_| content.is_empty());

            (
                " Note ",
                match &state.action_error {
                    Some(error) => format!("{error} • Enter to retry • Esc to cancel"),
                    None => editing_overlay_hint(&content, draft, state.editing_validation),
                },
                content,
                draft,
                Some(state.input_cursor.clamped_to_buffer(&state.input_buffer)),
            )
        }
        InputMode::ConfirmBatch { count, action } => {
            let target_desc = batch_target_description(&state.navigator.tree, action.node_id());
            let content = format!(
                "Apply '{}' to {} unreviewed descendant block(s) in:\n{target_desc}",
                action.verdict_label(),
                count
            );

            (
                " Batch Action ",
                "Enter to confirm • Esc to cancel".to_string(),
                content,
                None,
                None,
            )
        }
        InputMode::Normal => return,
    };
    let popup_area = input_overlay_rect(
        area,
        input_overlay_body_lines(&content, draft, &hints, overlay_width),
    );
    frame.render_widget(ratatui::widgets::Clear, popup_area);

    let block = UiBlock::default()
        .title(title)
        .borders(ratatui::widgets::Borders::ALL)
        .style(Style::default().bg(palette.bg).fg(palette.fg));
    let inner_area = block.inner(popup_area);
    let lines = input_overlay_lines(&content, draft, &hints, palette, inner_area.width);
    let cursor_offset = cursor
        .map(|cursor| editing_cursor_visual_offset(&content, cursor.offset, inner_area.width));
    let layout = input_overlay_layout(
        inner_area,
        usize_to_u16_saturating(lines.hints.len()),
        cursor_offset.map(|(_, row)| row),
    );

    frame.render_widget(block, popup_area);
    frame.render_widget(
        Paragraph::new(lines.text).scroll((layout.text_scroll, 0)),
        layout.text,
    );
    frame.render_widget(Paragraph::new(lines.hints), layout.hints);

    if let Some((column, row)) = cursor_offset {
        frame.set_cursor_position(Position {
            x: inner_area.x + column.min(inner_area.width.saturating_sub(1)),
            y: layout.text.y + row.saturating_sub(layout.text_scroll),
        });
    }
}

/// Inner rows of the input overlay: the editor text, scrolled so the cursor
/// row stays visible, above a blank separator row and the hints pinned at the
/// bottom, so long notes never push the typed line or the hints out of view.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct InputOverlayLayout {
    text: Rect,
    text_scroll: u16,
    hints: Rect,
}

fn input_overlay_layout(
    inner: Rect,
    hint_rows: u16,
    cursor_row: Option<u16>,
) -> InputOverlayLayout {
    let hint_rows = hint_rows.min(inner.height);
    let text_rows = inner.height.saturating_sub(hint_rows).saturating_sub(1);
    let text_scroll = cursor_row.map_or(0, |row| row.saturating_sub(text_rows.saturating_sub(1)));

    InputOverlayLayout {
        text: Rect {
            height: text_rows,
            ..inner
        },
        text_scroll,
        hints: Rect {
            y: inner.y + inner.height - hint_rows,
            height: hint_rows,
            ..inner
        },
    }
}

fn visible_editor_text<'a>(content: &'a str, draft: Option<&'a str>) -> &'a str {
    if content.is_empty() {
        draft.unwrap_or(content)
    } else {
        content
    }
}

fn input_overlay_width(area_width: u16) -> u16 {
    if area_width >= 20 {
        area_width.min(96)
    } else {
        area_width
    }
}

fn input_overlay_body_lines(
    content: &str,
    draft: Option<&str>,
    hints: &str,
    overlay_width: u16,
) -> u16 {
    let inner_width = usize::from(overlay_width.saturating_sub(2).max(1));
    let editor_text = visible_editor_text(content, draft);
    let body_lines = wrapped_editor_line_count(editor_text, inner_width)
        .saturating_add(1)
        .saturating_add(wrapped_editor_line_count(hints, inner_width));

    usize_to_u16_saturating(body_lines)
}

#[cfg(test)]
fn editing_input_lines(content: &str, overlay_width: u16) -> u16 {
    let inner_width = usize::from(overlay_width.saturating_sub(2).max(1));
    usize_to_u16_saturating(wrapped_editor_line_count(content, inner_width))
}

fn wrapped_editor_line_count(text: &str, wrap_width: usize) -> usize {
    let wrap_width = wrap_width.max(1);

    text.split('\n')
        .map(|line| wrapped_text_line_count(line, wrap_width))
        .sum()
}

fn cell_wrapped_editor_lines(text: &str, wrap_width: usize) -> Vec<String> {
    text.split('\n')
        .flat_map(|line| wrap_text_to_width(line, wrap_width.max(1)))
        .collect()
}

fn editor_display_width(text: &str) -> usize {
    UnicodeWidthStr::width(text)
}

fn editing_cursor_visual_offset(
    content: &str,
    cursor_offset: usize,
    wrap_width: u16,
) -> (u16, u16) {
    if wrap_width == 0 {
        return (0, 0);
    }

    let wrap_width = usize::from(wrap_width.max(1));
    let cursor_offset = clamp_cursor_offset_to_char_boundary(content, cursor_offset);
    let wrapped_prefix = cell_wrapped_editor_lines(&content[..cursor_offset], wrap_width);
    let row = wrapped_prefix.len().saturating_sub(1);
    let column = wrapped_prefix
        .last()
        .map(|line| editor_display_width(line))
        .unwrap_or_default();
    // A row filled to the wrap width leaves the cursor at the start of the
    // next row, where the following character is (or will be) drawn.
    let (column, row) = if column >= wrap_width {
        (0, row.saturating_add(1))
    } else {
        (column, row)
    };

    (
        usize_to_u16_saturating(column),
        usize_to_u16_saturating(row),
    )
}

fn input_overlay_rect(area: Rect, body_lines: u16) -> Rect {
    let preferred_height = body_lines.saturating_add(2).clamp(5, 12);
    let height = area.height.min(preferred_height);
    let width = input_overlay_width(area.width);
    let x = area.x + (area.width.saturating_sub(width)) / 2;
    let y = area.y + area.height.saturating_sub(height);

    Rect {
        x,
        y,
        width,
        height,
    }
}

struct InputOverlayLines {
    text: Vec<Line<'static>>,
    hints: Vec<Line<'static>>,
}

fn input_overlay_lines(
    content: &str,
    draft: Option<&str>,
    hints: &str,
    palette: &UiPalette,
    wrap_width: u16,
) -> InputOverlayLines {
    let wrap_width = usize::from(wrap_width.max(1));
    let dim = Style::default().fg(palette.dim);
    let text = if content.is_empty() {
        cell_wrapped_editor_lines(visible_editor_text(content, draft), wrap_width)
            .into_iter()
            .map(|line| Line::from(Span::styled(line, dim)))
            .collect()
    } else {
        cell_wrapped_editor_lines(content, wrap_width)
            .into_iter()
            .map(Line::from)
            .collect()
    };
    let hints = cell_wrapped_editor_lines(hints, wrap_width)
        .into_iter()
        .map(|line| Line::from(Span::styled(line, dim)))
        .collect();

    InputOverlayLines { text, hints }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum EditingSubmitDecision {
    Empty,
    Ready(PendingAction),
}

fn editing_submit_decision(
    input_mode: &InputMode,
    input_buffer: &str,
) -> Option<EditingSubmitDecision> {
    let InputMode::Editing { action } = input_mode else {
        return None;
    };

    // The TUI intentionally requires visible note text before it will submit a
    // comment action. Lower layers still model notes as optional so non-TUI
    // callers can pass `None`, but the overlay UX treats blank submit as
    // validation failure instead of as an empty comment.
    if input_buffer.trim().is_empty() {
        return Some(EditingSubmitDecision::Empty);
    }

    Some(EditingSubmitDecision::Ready(
        action.with_note(input_buffer.to_string()),
    ))
}

fn clear_editing_validation(state: &mut AppState) {
    state.editing_validation = None;
}

fn editing_overlay_hint(
    content: &str,
    draft: Option<&str>,
    validation: Option<EditingValidation>,
) -> String {
    if matches!(validation, Some(EditingValidation::NoteRequired)) {
        return "Note required • Type a note • Ctrl+J newline • Esc to cancel".to_string();
    }

    if content.trim().is_empty() && draft.is_some() {
        "Right arrow to use suggestion • Type to discard • Enter to submit • Ctrl+J newline • Esc to cancel".to_string()
    } else if content.trim().is_empty() {
        "Type a note • Enter to submit • Ctrl+J newline • Esc to cancel".to_string()
    } else {
        "Enter to submit • Ctrl+J newline • Esc to cancel".to_string()
    }
}

fn centered_rect(r: Rect, percent_x: u16, percent_y: u16) -> Rect {
    let popup_layout = Layout::vertical([
        Constraint::Percentage((100 - percent_y) / 2),
        Constraint::Percentage(percent_y),
        Constraint::Percentage((100 - percent_y) / 2),
    ])
    .split(r);

    Layout::horizontal([
        Constraint::Percentage((100 - percent_x) / 2),
        Constraint::Percentage(percent_x),
        Constraint::Percentage((100 - percent_x) / 2),
    ])
    .split(popup_layout[1])[1]
}

struct FocusLayout {
    meta: Rect,
    code: Rect,
    ai_hint: Rect,
    actions: Rect,
    mode: Rect,
}

const ACTIONS_HEIGHT: u16 = 2;
const MODE_BANNER_HEIGHT: u16 = 1;
const CONTROLS_PADDING_HEIGHT: u16 = 1;

fn focus_code_width(area: Rect) -> u16 {
    area.width.min(120)
}

fn batch_target_description(tree: &Tree, node_id: TreeNodeId) -> String {
    let node = tree.node(node_id);

    match node.kind {
        TreeNodeKind::Root => "the repository".to_string(),
        TreeNodeKind::Directory => format!("directory '{}'", node.path),
        TreeNodeKind::File => format!("file '{}'", node.path),
        TreeNodeKind::Block => {
            let label = node
                .block
                .as_ref()
                .map(raw_block_header_segment)
                .unwrap_or_else(|| node.name.clone());

            format!("'{label}' ({})", node.path)
        }
    }
}

#[cfg(test)]
fn compute_focus_layout(
    area: Rect,
    header_lines: u16,
    requested_ai_hint_height: u16,
) -> FocusLayout {
    compute_focus_layout_with_actions(area, header_lines, requested_ai_hint_height, ACTIONS_HEIGHT)
}

fn compute_focus_layout_with_actions(
    area: Rect,
    header_lines: u16,
    requested_ai_hint_height: u16,
    requested_actions_height: u16,
) -> FocusLayout {
    let code_width = focus_code_width(area);
    let desired_code_height = area.height.min(32);
    let padding = u16::try_from((u32::from(area.height) * 5 + 50) / 100).unwrap_or(u16::MAX);

    let available_height = area.height.saturating_sub(padding * 2).max(1);
    let mode_height = MODE_BANNER_HEIGHT.min(available_height);
    let available_after_mode = available_height.saturating_sub(mode_height);
    let actions_height = requested_actions_height.min(available_after_mode.saturating_sub(2));
    let extra_actions = actions_height.saturating_sub(ACTIONS_HEIGHT);
    let available_after_actions = available_after_mode.saturating_sub(actions_height);
    let ai_hint_height = requested_ai_hint_height.min(available_after_actions.saturating_sub(2));
    let available_after_ai = available_after_actions.saturating_sub(ai_hint_height);
    let controls_padding_height = CONTROLS_PADDING_HEIGHT
        .saturating_sub(extra_actions)
        .min(available_after_ai.saturating_sub(2));
    let available_for_header_and_code = available_after_ai.saturating_sub(controls_padding_height);
    let min_header_height = 3.min(available_for_header_and_code);
    let desired_header_height = header_lines.saturating_add(2).max(min_header_height);
    let header_height = desired_header_height.min(available_for_header_and_code.saturating_sub(1));
    let code_height =
        desired_code_height.min(available_for_header_and_code.saturating_sub(header_height));
    let total_height = header_height
        + code_height
        + controls_padding_height
        + ai_hint_height
        + actions_height
        + mode_height;

    let content_top = area.y + (area.height.saturating_sub(total_height)) / 2;
    let content_left = area.x + (area.width.saturating_sub(code_width)) / 2;

    let meta = Rect {
        x: content_left,
        y: content_top,
        width: code_width,
        height: header_height,
    };

    let code = Rect {
        x: content_left,
        y: content_top + header_height,
        width: code_width,
        height: code_height,
    };

    let actions = Rect {
        x: content_left,
        y: content_top + header_height + code_height + controls_padding_height,
        width: code_width,
        height: actions_height,
    };

    let mode = Rect {
        x: content_left,
        y: content_top + header_height + code_height + controls_padding_height + actions_height,
        width: code_width,
        height: mode_height,
    };

    let ai_hint = Rect {
        x: content_left,
        y: content_top
            + header_height
            + code_height
            + controls_padding_height
            + actions_height
            + mode_height,
        width: code_width,
        height: ai_hint_height,
    };

    FocusLayout {
        meta,
        code,
        ai_hint,
        actions,
        mode,
    }
}

#[cfg(test)]
mod focus_layout_tests {
    use super::*;

    #[test]
    fn focus_layout_shrinks_when_area_is_small() {
        let area = Rect {
            x: 0,
            y: 0,
            width: 80,
            height: 20,
        };
        let layout = compute_focus_layout(area, 3, 0);
        assert!(layout.code.width <= 80);
        assert!(layout.code.height <= 20);
        assert!(layout.meta.y >= area.y);
    }

    #[test]
    fn focus_layout_centers_when_space_allows() {
        let area = Rect {
            x: 0,
            y: 0,
            width: 200,
            height: 60,
        };
        let layout = compute_focus_layout(area, 3, 0);
        assert_eq!(layout.code.width, 120);
        assert_eq!(layout.actions.height, 2);
        assert!(layout.code.y > area.y);
    }

    #[test]
    fn focus_layout_places_mode_banner_below_action_rows() {
        let area = Rect {
            x: 0,
            y: 0,
            width: 120,
            height: 40,
        };
        let layout = compute_focus_layout(area, 3, 0);
        assert_eq!(layout.mode.height, 1);
        assert_eq!(layout.mode.y, layout.actions.y + layout.actions.height);
    }

    #[test]
    fn focus_layout_leaves_blank_row_between_code_and_actions_when_space_allows() {
        let area = Rect {
            x: 0,
            y: 0,
            width: 120,
            height: 40,
        };
        let layout = compute_focus_layout(area, 3, 0);
        assert_eq!(layout.actions.y, layout.code.y + layout.code.height + 1);
    }

    #[test]
    fn focus_layout_reserves_header_border_space() {
        let area = Rect {
            x: 0,
            y: 0,
            width: 120,
            height: 40,
        };
        let layout = compute_focus_layout(area, 1, 0);
        assert_eq!(layout.meta.height, 3);
    }

    #[test]
    fn focus_layout_places_ai_hint_below_mode_banner() {
        let area = Rect {
            x: 0,
            y: 0,
            width: 120,
            height: 40,
        };
        let layout = compute_focus_layout(area, 1, 1);
        assert_eq!(layout.ai_hint.height, 1);
        assert_eq!(layout.mode.y, layout.actions.y + layout.actions.height);
        assert_eq!(layout.ai_hint.y, layout.mode.y + layout.mode.height);
    }

    #[test]
    fn focus_layout_reserves_multiple_ai_hint_rows() {
        let area = Rect {
            x: 0,
            y: 0,
            width: 120,
            height: 40,
        };
        let layout = compute_focus_layout(area, 1, 3);
        assert_eq!(layout.ai_hint.height, 3);
        assert_eq!(layout.ai_hint.y, layout.mode.y + layout.mode.height);
    }

    #[test]
    fn focus_layout_keeps_actions_within_content_area() {
        let area = Rect {
            x: 0,
            y: 0,
            width: 80,
            height: 20,
        };
        let layout = compute_focus_layout(area, 3, 0);
        assert!(
            layout.actions.y + layout.actions.height <= area.y + area.height,
            "actions rect should fit within content area"
        );
    }
}

#[cfg(test)]
mod diff_scope_tests {
    use super::*;
    use crate::ai::{
        AiReviewPlan, AiReviewPlanCoverage, AiReviewPlanPriority, AiReviewPlanProvider,
        AiReviewPlanRequest,
    };
    use crate::analysis::Language;
    use crate::block::{Block, BlockKind, FileState};
    use crate::block_splitter;
    use crate::cli::Cli;
    use crate::commands::review::{
        BlockChangeKind, CollectedReview, ReviewDiagnostic, ReviewRequest, ReviewSummary,
        UnreviewedBlock, UnreviewedFile,
    };
    use crate::config::{BatchConfirmPolicy, BlockFilters};
    use crate::context::TrueflowContext;
    use crate::repo_path::RepoPath;
    use crate::scanner::ScanOptions;
    use crate::store::{
        BlockState, CommitId, Identity, Record, RepoRef, ReviewStore, ReviewTargetKind,
    };
    use crate::test_git::{CurrentDirGuard, run_git, run_git_stdout, temp_git_repo, temp_test_dir};
    use crate::tree::{TreeBuilder, build_tree_from_files};
    use clap::Parser;
    use ratatui::{Terminal, backend::TestBackend};
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::sync::{Condvar, atomic::AtomicUsize, mpsc};

    struct StaticAiSuggestionProvider;

    struct CountingAiSuggestionProvider {
        calls: Arc<AtomicUsize>,
    }

    impl AiSuggestionProvider for CountingAiSuggestionProvider {
        fn suggest(
            &self,
            _request: &AiSuggestionRequest,
            _options: &crate::ai::AiExecutionOptions,
        ) -> Result<AiSuggestion> {
            self.calls.fetch_add(1, Ordering::Relaxed);

            Ok(AiSuggestion {
                explanation: None,
                proposed_change: Some("unexpected suggestion call".to_string()),
            })
        }
    }

    /// Blocks each request until its cancellation token fires, recording
    /// every token so tests can observe which requests were stopped.
    #[derive(Default)]
    struct BlockingAiSuggestionProvider {
        tokens: std::sync::Mutex<Vec<crate::ai::AiCancellationToken>>,
    }

    impl BlockingAiSuggestionProvider {
        fn wait_for_requests(
            &self,
            count: usize,
            timeout: Duration,
        ) -> Vec<crate::ai::AiCancellationToken> {
            let deadline = Instant::now() + timeout;

            loop {
                let tokens = self.tokens.lock().unwrap().clone();

                if tokens.len() >= count || Instant::now() >= deadline {
                    return tokens;
                }

                thread::sleep(Duration::from_millis(1));
            }
        }
    }

    impl AiSuggestionProvider for BlockingAiSuggestionProvider {
        fn suggest(
            &self,
            _request: &AiSuggestionRequest,
            options: &crate::ai::AiExecutionOptions,
        ) -> Result<AiSuggestion> {
            self.tokens
                .lock()
                .map_err(|error| anyhow!("blocking test provider token lock poisoned: {error}"))?
                .push(options.cancellation.clone());
            let deadline = Instant::now() + Duration::from_secs(10);

            while !options.cancellation.is_cancelled() {
                if Instant::now() >= deadline {
                    return Err(anyhow!("blocking test provider was never cancelled"));
                }

                thread::sleep(Duration::from_millis(1));
            }

            Err(anyhow!("blocking test provider cancelled"))
        }
    }

    struct StaticAiReviewPlanProvider {
        plan: AiReviewPlan,
    }

    impl AiReviewPlanProvider for StaticAiReviewPlanProvider {
        fn plan(
            &self,
            _request: &AiReviewPlanRequest,
            _options: &crate::ai::AiExecutionOptions,
        ) -> Result<AiReviewPlan> {
            Ok(self.plan.clone())
        }
    }

    fn test_review_plan() -> AiReviewPlan {
        AiReviewPlan {
            summary: "Review the changed invariants first.".to_string(),
            global_checks: vec!["Preserve error propagation.".to_string()],
            priority_blocks: vec![AiReviewPlanPriority {
                block_id: "B0001".to_string(),
                reason: "This block establishes the shared state.".to_string(),
                checks: vec!["Verify the state transition.".to_string()],
            }],
        }
    }

    #[test]
    fn ai_review_plan_request_walks_canonical_order_and_keeps_local_coverage() {
        let (mut state, _file, _blocks) = build_state_with_file_block_count(2);
        state.ai.mode = crate::config::AiMode::ReviewPlan;
        let request =
            ai_review_plan_request_for_state(&state, crate::review_pass::DEFAULT_PASS_BUDGET)
                .unwrap_or_else(|| panic!("expected review-plan request"));

        assert_eq!(request.coverage.total_blocks, 2);
        assert_eq!(request.coverage.presented_blocks, 2);
        assert!(request.prompt.contains("B0001"));
        assert!(request.prompt.contains("B0002"));
        assert!(request.prompt.contains("Context: 2/2 blocks listed (all)"));
    }

    #[test]
    fn ai_review_plan_applies_known_first_priorities_and_resets_focus() {
        let (mut state, _file, block_ids) = build_state_with_file_block_count(3);
        let plan = AiReviewPlan {
            summary: "summary".to_string(),
            global_checks: Vec::new(),
            priority_blocks: vec![
                AiReviewPlanPriority {
                    block_id: "B0003".to_string(),
                    reason: "late".to_string(),
                    checks: Vec::new(),
                },
                AiReviewPlanPriority {
                    block_id: "B0003".to_string(),
                    reason: "duplicate".to_string(),
                    checks: Vec::new(),
                },
                AiReviewPlanPriority {
                    block_id: "B9999".to_string(),
                    reason: "unknown".to_string(),
                    checks: Vec::new(),
                },
                AiReviewPlanPriority {
                    block_id: "B0001".to_string(),
                    reason: "first".to_string(),
                    checks: Vec::new(),
                },
            ],
        };

        apply_ai_review_plan_priorities(&mut state, &plan);

        assert_eq!(
            state.review_order.iter_node_ids().collect::<Vec<_>>(),
            vec![block_ids[2], block_ids[0], block_ids[1]]
        );
        assert_eq!(state.focus_block, Some(block_ids[2]));
        assert_eq!(state.navigator.current_id(), block_ids[2]);
        assert_eq!(state.scroll_offset, 0);
    }

    #[test]
    fn ai_review_ready_screen_renders_summary_checks_and_targeted_paths() {
        let (state, _file, _blocks) = build_state_with_file_block_count(1);
        let plan = test_review_plan();
        let coverage = AiReviewPlanCoverage {
            total_blocks: 1,
            presented_blocks: 1,
            excerpted_blocks: 1,
            fully_excerpted_blocks: 1,
            excerpt_lines: 1,
        };
        let mut terminal = Terminal::new(TestBackend::new(80, 24))
            .unwrap_or_else(|error| panic!("failed to build test terminal: {error}"));
        terminal
            .draw(|frame| {
                render_ai_review_plan_screen(frame, &state, &plan, &coverage, 0, "");
            })
            .unwrap_or_else(|error| panic!("failed to render review plan: {error}"));
        let buffer = terminal.backend().buffer();
        let width = usize::from(buffer.area.width);
        let screen = buffer
            .content()
            .chunks(width)
            .map(|row| row.iter().map(|cell| cell.symbol()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n");

        assert!(
            screen.contains("Review summary"),
            "missing summary section:\n{screen}"
        );
        assert!(
            screen.contains("Things to look at"),
            "missing checks section:\n{screen}"
        );
        assert!(
            screen.contains("Targeted order"),
            "missing target section:\n{screen}"
        );
        assert!(
            screen.contains("src/lib.rs"),
            "missing target path:\n{screen}"
        );
        assert!(
            screen.contains("shared state"),
            "missing target reason:\n{screen}"
        );
    }

    #[test]
    fn ai_review_ready_screen_scroll_limit_reaches_word_wrapped_end() {
        let (state, _file, _blocks) = build_state_with_file_block_count(1);
        let plan = AiReviewPlan {
            summary: "aaaa bbbbbb cccccc dddd eeeeee ffffff gggg hhhhhh iiiiii".to_string(),
            global_checks: Vec::new(),
            priority_blocks: Vec::new(),
        };
        let coverage = AiReviewPlanCoverage {
            total_blocks: 1,
            presented_blocks: 1,
            excerpted_blocks: 1,
            fully_excerpted_blocks: 1,
            excerpt_lines: 1,
        };
        let area = Rect::new(0, 0, 12, 8);
        let scroll = ai_review_plan_scroll_limit(area, &state, &plan, &coverage);
        let mut terminal = Terminal::new(TestBackend::new(area.width, area.height))
            .unwrap_or_else(|error| panic!("failed to build test terminal: {error}"));
        terminal
            .draw(|frame| {
                render_ai_review_plan_screen(frame, &state, &plan, &coverage, scroll, "");
            })
            .unwrap_or_else(|error| panic!("failed to render review plan: {error}"));
        let buffer = terminal.backend().buffer();
        let rows = buffer
            .content()
            .chunks(usize::from(buffer.area.width))
            .map(|row| row.iter().map(|cell| cell.symbol()).collect::<String>())
            .collect::<Vec<_>>();
        let screen = rows.join("\n");

        // The last content row sits just above the body's bottom border.
        let (body, _) = ai_briefing_layout(area);
        let last_content_row = &rows[usize::from(body.bottom()) - 2];
        assert!(
            last_content_row.contains("unchanged)"),
            "scrolling to the limit must show the final briefing row:\n{screen}"
        );
    }

    #[test]
    fn ai_review_ready_screen_numbers_targets_by_priority_order() {
        let (state, _file, _blocks) = build_state_with_file_block_count(2);
        let plan = AiReviewPlan {
            summary: "Review the prioritized block.".to_string(),
            global_checks: Vec::new(),
            priority_blocks: vec![AiReviewPlanPriority {
                block_id: "B0002".to_string(),
                reason: "Review this block first.".to_string(),
                checks: Vec::new(),
            }],
        };
        let coverage = AiReviewPlanCoverage {
            total_blocks: 2,
            presented_blocks: 2,
            excerpted_blocks: 2,
            fully_excerpted_blocks: 2,
            excerpt_lines: 2,
        };
        let mut terminal = Terminal::new(TestBackend::new(80, 24))
            .unwrap_or_else(|error| panic!("failed to build test terminal: {error}"));
        terminal
            .draw(|frame| {
                render_ai_review_plan_screen(frame, &state, &plan, &coverage, 0, "");
            })
            .unwrap_or_else(|error| panic!("failed to render review plan: {error}"));
        let buffer = terminal.backend().buffer();
        let screen = buffer
            .content()
            .chunks(usize::from(buffer.area.width))
            .map(|row| row.iter().map(|cell| cell.symbol()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n");

        assert!(
            screen.contains("1. src/lib.rs"),
            "missing first target:\n{screen}"
        );
        assert!(
            !screen.contains("2. src/lib.rs"),
            "used manifest numbering:\n{screen}"
        );
    }

    #[test]
    fn review_plan_mode_does_not_start_block_hint_provider() {
        let file_path = temp_test_file_path("tui_review_plan_mode_no_provider");
        let file_content = "fn checked() {}\n";
        let (mut state, _file, _block) =
            build_state_with_block_file(&file_path, file_content, file_content, 0, 1);
        let calls = Arc::new(AtomicUsize::new(0));
        state.ai = TuiAiState::for_mode(
            crate::config::AiMode::ReviewPlan,
            Some(AiAvailability::Ready {
                provider: AiProvider::CodexCli,
                model: "auto".to_string(),
            }),
            80,
            true,
        );
        state.ai.suggestion_provider = Some(Arc::new(CountingAiSuggestionProvider {
            calls: Arc::clone(&calls),
        }));

        assert!(!refresh_ai_suggestion_state(&mut state));
        assert_eq!(calls.load(Ordering::Relaxed), 0);
        assert!(state.ai.pending.is_none());
    }

    #[test]
    fn ai_review_kickoff_key_actions_use_configured_navigation() {
        let keybinds = TuiKeybindsConfig::default();
        let (state, _file, block_ids) = build_state_with_file_block_count(1);
        let focused = crate::review_pass::ai_pass(
            &focused_pass_candidates(&state),
            vec![AiPick {
                id: block_ids[0],
                reason: "shared state".to_string(),
                checks: Vec::new(),
            }],
            crate::review_pass::DEFAULT_PASS_BUDGET,
        );
        let offer = format!(
            "focused pass: 1 card ~{} (AI review plan)",
            format_reading_estimate(focused.estimated_seconds())
        );

        assert_eq!(
            ai_review_plan_ready_footer(&keybinds, ReviewPass::Full, &focused),
            format!(
                "j/k scroll  •  Enter targeted order  •  f {offer}  •  Esc canonical order  •  q quit"
            )
        );
        assert_eq!(
            ai_review_plan_ready_footer(&keybinds, ReviewPass::Focused, &focused),
            format!("j/k scroll  •  Enter {offer}  •  Esc heuristic focused pass  •  q quit")
        );
        assert_eq!(
            ai_review_kickoff_key_action(KeyCode::Char('f'), &keybinds),
            AiReviewKickoffKeyAction::StartFocused
        );

        assert_eq!(ai_review_plan_viewport_height(Rect::new(0, 0, 80, 24)), 20);

        assert_eq!(
            ai_review_kickoff_key_action(KeyCode::Char('j'), &keybinds),
            AiReviewKickoffKeyAction::ScrollDown
        );
        assert_eq!(
            ai_review_kickoff_key_action(KeyCode::Down, &keybinds),
            AiReviewKickoffKeyAction::ScrollDown
        );
        assert_eq!(
            ai_review_kickoff_key_action(KeyCode::Char('k'), &keybinds),
            AiReviewKickoffKeyAction::ScrollUp
        );
        assert_eq!(
            ai_review_kickoff_key_action(KeyCode::PageDown, &keybinds),
            AiReviewKickoffKeyAction::PageDown
        );
        assert_eq!(
            ai_review_kickoff_key_action(KeyCode::Enter, &keybinds),
            AiReviewKickoffKeyAction::StartTargeted
        );
        assert_eq!(
            ai_review_kickoff_key_action(KeyCode::Esc, &keybinds),
            AiReviewKickoffKeyAction::StartCanonical
        );
        assert_eq!(
            ai_review_kickoff_key_action(KeyCode::Char('q'), &keybinds),
            AiReviewKickoffKeyAction::Quit
        );
    }

    #[test]
    fn ai_review_kickoff_ignores_release_keys() {
        let keybinds = TuiKeybindsConfig::default();
        let release = KeyEvent::new_with_kind(
            KeyCode::Char('j'),
            KeyModifiers::NONE,
            KeyEventKind::Release,
        );

        assert_eq!(
            ai_review_kickoff_key_action_for_event(release, &keybinds),
            None
        );
    }

    #[test]
    fn ai_review_plan_worker_returns_provider_plan_and_reports_spawn_failure() {
        let (mut state, _file, _blocks) = build_state_with_file_block_count(1);
        state.ai.mode = crate::config::AiMode::ReviewPlan;
        let request =
            ai_review_plan_request_for_state(&state, crate::review_pass::DEFAULT_PASS_BUDGET)
                .unwrap_or_else(|| panic!("expected review-plan request"));
        let provider = Arc::new(StaticAiReviewPlanProvider {
            plan: test_review_plan(),
        });
        let receiver = start_ai_review_plan_worker(
            provider,
            request.clone(),
            crate::ai::AiExecutionOptions::default(),
            |worker| Ok(thread::spawn(worker)),
        )
        .unwrap_or_else(|error| panic!("expected worker spawn: {error}"));
        let result = receiver
            .recv_timeout(Duration::from_secs(1))
            .unwrap_or_else(|error| panic!("expected provider result: {error}"))
            .unwrap_or_else(|error| panic!("provider failed: {error}"));
        assert_eq!(result.summary, "Review the changed invariants first.");

        let provider = Arc::new(StaticAiReviewPlanProvider {
            plan: test_review_plan(),
        });
        let error = match start_ai_review_plan_worker(
            provider,
            request,
            crate::ai::AiExecutionOptions::default(),
            |_worker| {
                Err(std::io::Error::other("thread budget exhausted"))
                    as std::io::Result<thread::JoinHandle<()>>
            },
        ) {
            Ok(_) => panic!("expected worker spawn failure"),
            Err(error) => error,
        };
        assert!(error.contains("thread budget exhausted"));
    }

    #[test]
    fn ai_review_kickoff_status_screens_render_loading_and_unavailable_states() {
        let (state, _file, _blocks) = build_state_with_file_block_count(1);
        let coverage = AiReviewPlanCoverage {
            total_blocks: 3,
            presented_blocks: 2,
            excerpted_blocks: 1,
            fully_excerpted_blocks: 1,
            excerpt_lines: 4,
        };
        let mut terminal = Terminal::new(TestBackend::new(80, 12))
            .unwrap_or_else(|error| panic!("failed to build test terminal: {error}"));

        terminal
            .draw(|frame| {
                render_ai_review_kickoff_loading(frame, &state, &coverage, 0, ReviewPass::Full);
            })
            .unwrap_or_else(|error| panic!("failed to render loading screen: {error}"));
        let buffer = terminal.backend().buffer();
        let screen = buffer
            .content()
            .chunks(usize::from(buffer.area.width))
            .map(|row| row.iter().map(|cell| cell.symbol()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(screen.contains("AI review briefing"));
        assert!(screen.contains("Planning a targeted review"));
        assert!(screen.contains("Context: 2/3 blocks listed (partial)"));
        assert!(screen.contains("Esc canonical order"));
        assert!(screen.contains("f heuristic focused pass"));

        terminal
            .draw(|frame| {
                render_ai_review_plan_unavailable(
                    frame,
                    &state,
                    &coverage,
                    "provider worker disconnected",
                    ReviewPass::Focused,
                );
            })
            .unwrap_or_else(|error| panic!("failed to render unavailable screen: {error}"));
        let buffer = terminal.backend().buffer();
        let screen = buffer
            .content()
            .chunks(usize::from(buffer.area.width))
            .map(|row| row.iter().map(|cell| cell.symbol()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(screen.contains("AI review plan unavailable: provider worker disconnected"));
        assert!(screen.contains("Enter/Esc heuristic focused pass"));
        assert!(!screen.contains("canonical order"));
    }

    #[test]
    fn review_plan_mode_renders_no_per_block_ai_hint_row() {
        let file_path = temp_test_file_path("tui_review_plan_mode_no_hint");
        let file_content = "fn checked() {}\n";
        let (mut state, _file, _block) =
            build_state_with_block_file(&file_path, file_content, file_content, 0, 1);
        state.ai = TuiAiState::for_mode(
            crate::config::AiMode::ReviewPlan,
            Some(AiAvailability::Ready {
                provider: AiProvider::CodexCli,
                model: "auto".to_string(),
            }),
            80,
            true,
        );
        let mut terminal = Terminal::new(TestBackend::new(80, 24))
            .unwrap_or_else(|error| panic!("failed to build test terminal: {error}"));
        terminal
            .draw(|frame| ui(frame, &mut state))
            .unwrap_or_else(|error| panic!("failed to render review-plan mode: {error}"));
        let buffer = terminal.backend().buffer();
        let screen = buffer
            .content()
            .chunks(usize::from(buffer.area.width))
            .map(|row| row.iter().map(|cell| cell.symbol()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(!screen.contains("AI:"));
        assert!(!screen.contains("Suggestion"));
        assert!(!screen.contains("✦"));
    }

    fn onboarding_test_state() -> (AppState, TreeNodeId, Vec<TreeNodeId>) {
        let (base, file, ids) = build_state_with_file_block_count(3);
        let prepared = crate::onboarding::PreparedOnboarding {
            review: CollectedReview {
                tree: base.navigator.tree,
                summary: ReviewSummary {
                    files: Vec::new(),
                    total_blocks: 3,
                    diagnostics: Vec::new(),
                },
                diff_selection: crate::targets::ReviewDiffSelection::None,
                unreviewed_block_nodes: base.reviewable_nodes,
                commented_block_nodes: HashSet::from([ids[0]]),
                collapsible_approved_block_nodes: HashSet::new(),
                diff_block_sides: HashMap::new(),
                file_change_kinds: HashMap::new(),
                block_change_kinds: HashMap::new(),
            },
            title: "Trust boundaries".to_string(),
            description: "A selected first pass, not an exhaustive audit.".to_string(),
            purpose: crate::onboarding::ReviewPurpose::Onboarding,
            cards: vec![
                crate::onboarding::OnboardingCard {
                    node_id: ids[2],
                    description: "Trace the request across the trust boundary before accepting caller controlled values.".to_string(),
                    details: None,
                },
                crate::onboarding::OnboardingCard {
                    node_id: ids[0],
                    description: "Check the fallback path.".to_string(),
                    details: None,
                },
            ],
        };
        let context = TrueflowContext::new(Cli::parse_from(["trueflow", "tui"]));
        let mut config = TrueflowConfig::default();
        config.ai.mode = AiMode::ReviewPlan;
        let state = build_onboarding_state(&context, &config, prepared).unwrap();
        (state, file, ids)
    }

    #[test]
    fn onboarding_stays_in_selected_plan_order_without_refining_or_restarting_ai() {
        let (mut state, _file, ids) = onboarding_test_state();
        assert_eq!(state.navigator.current_id(), ids[2]);
        assert_eq!(state.view_mode, ViewMode::Source);
        assert!(!state.navigator.is_visible(ids[1]));
        assert!(state.commented_nodes.contains(&ids[0]));
        assert!(
            ai_review_plan_request_for_state(&state, crate::review_pass::DEFAULT_PASS_BUDGET)
                .is_none()
        );
        assert!(!refresh_ai_suggestion_state(&mut state));

        handle_parent(&mut state);
        handle_child(&mut state);
        assert_eq!(state.navigator.current_id(), ids[2]);
        assert_eq!(state.reviewable_nodes, HashSet::from([ids[2], ids[0]]));
        handle_next(&mut state);
        assert_eq!(state.navigator.current_id(), ids[0]);
        handle_prev(&mut state);
        assert_eq!(state.navigator.current_id(), ids[2]);
        handle_advance_review_target(&mut state);
        assert_eq!(state.navigator.current_id(), ids[0]);
        handle_advance_review_target(&mut state);
        assert!(is_recap_mode(&state));
        assert_eq!(state.remaining_blocks, 2);
        assert!(!state.navigator.is_visible(ids[1]));
    }

    #[test]
    fn onboarding_rejects_container_cards_that_would_inherit_approval_to_children() {
        let (mut state, _file, ids) = build_state_with_file_block_count(1);
        state.navigator.tree.insert_block_children(
            ids[0],
            vec![test_block("child".to_string(), BlockKind::Code, 0, 1)],
        );
        let result = configure_onboarding(
            &mut state,
            "Unsafe".to_string(),
            String::new(),
            vec![crate::onboarding::OnboardingCard {
                node_id: ids[0],
                description: "A container cannot be a standalone approval target.".to_string(),
                details: None,
            }],
            CardQueuePurpose::Plan(crate::onboarding::ReviewPurpose::Onboarding),
        );
        assert!(result.is_err());
        assert!(state.onboarding.is_none());
    }

    #[test]
    fn onboarding_approvals_reject_scope_widening_and_finish_after_selected_cards() {
        let (mut state, file, ids) = onboarding_test_state();

        for forbidden in [state.navigator.tree.root(), file, ids[1]] {
            let action =
                PendingAction::from_node(&state.navigator.tree, forbidden, Verdict::Approved);
            let result = execute_action_with(&mut state, action, |_| {
                panic!("an unselected or parent target must never reach the review store")
            });
            assert!(result.is_err());
        }

        let comment = PendingAction::Single {
            node_id: ids[2],
            verdict: Verdict::Comment,
            note: Some("Verify the caller boundary.".to_string()),
        };
        execute_action_with(&mut state, comment, |_| Ok(())).unwrap();
        assert_eq!(state.navigator.current_id(), ids[2]);
        assert!(state.commented_nodes.contains(&ids[2]));
        assert_eq!(state.remaining_blocks, 2);

        for selected in [ids[2], ids[0]] {
            assert_eq!(state.navigator.current_id(), selected);
            let action =
                PendingAction::from_node(&state.navigator.tree, selected, Verdict::Approved);
            execute_action_with(&mut state, action, |_| Ok(())).unwrap();
            assert!(!state.reviewable_nodes.contains(&selected));
        }

        assert!(is_recap_mode(&state));
        assert_eq!(state.session_recap.approved_blocks, 2);
        assert_eq!(state.session_recap.comments, 1);
        assert!(!state.navigator.is_visible(ids[1]));
    }

    #[test]
    fn onboarding_annotations_wrap_persist_while_scrolling_and_change_with_cards() {
        let (mut state, _file, ids) = onboarding_test_state();
        state.file_cache.insert(
            PathBuf::from("src/lib.rs"),
            Ok(Arc::from(
                (0..80)
                    .map(|index| format!("fn block_{index}() {{}}"))
                    .collect::<Vec<_>>(),
            )),
        );
        let mut terminal = Terminal::new(TestBackend::new(52, 30)).unwrap();
        let render = |terminal: &mut Terminal<TestBackend>, state: &mut AppState| {
            terminal.draw(|frame| ui(frame, state)).unwrap();
            let buffer = terminal.backend().buffer();

            buffer
                .content()
                .chunks(usize::from(buffer.area.width))
                .map(|row| row.iter().map(|cell| cell.symbol()).collect::<String>())
                .collect::<Vec<_>>()
                .join("\n")
        };
        let first = render(&mut terminal, &mut state);
        handle_scroll_page_down(&mut state);
        let scrolled = render(&mut terminal, &mut state);

        for screen in [&first, &scrolled] {
            let words = screen.split_whitespace().collect::<Vec<_>>().join(" ");
            assert!(words.contains("Trust boundaries"));
            assert!(words.contains("Trace the request across the trust boundary before accepting caller controlled values."));
            assert!(!words.contains("Check the fallback path."));
        }

        handle_next(&mut state);
        assert_eq!(state.navigator.current_id(), ids[0]);
        let second = render(&mut terminal, &mut state);
        assert!(second.contains("Check the fallback path."));
        assert!(!second.contains("Trace the request"));
        handle_next(&mut state);
        let recap = render(&mut terminal, &mut state);
        assert!(recap.contains("Onboarding pass complete"));
        assert!(recap.contains("finish onboarding"));
        assert!(!recap.contains("review something else"));
    }

    fn focused_pass_test_state(budget_seconds: usize) -> (AppState, TreeNodeId, Vec<TreeNodeId>) {
        let (mut state, file, ids) = build_state_with_file_block_count(3);
        let budget = crate::focus::ReviewDuration::from_seconds(budget_seconds).unwrap();
        let plan = heuristic_pass_for_state(&state, budget);
        start_focused_pass(&mut state, &plan).unwrap();
        (state, file, ids)
    }

    #[test]
    fn focused_pass_walks_only_selected_cards_and_keeps_the_diff_toggle() {
        // Each one-line block costs 12s, so a 24s budget selects two of three.
        let (mut state, file, ids) = focused_pass_test_state(24);
        let queue = state.onboarding.as_ref().unwrap();
        assert_eq!(
            queue.purpose,
            CardQueuePurpose::FocusedPass {
                remainder: 1,
                unpicked_candidates: 1,
            }
        );
        assert!(queue.purpose.allows_view_toggle());
        assert_eq!(
            queue
                .cards
                .iter()
                .map(|card| card.node_id)
                .collect::<Vec<_>>(),
            vec![ids[0], ids[1]]
        );
        assert!(queue.description.contains("2 of 3 pending blocks"));
        assert!(queue.description.contains("chosen by heuristics"));
        assert_eq!(state.view_mode, ViewMode::Diff);
        assert_eq!(state.navigator.current_id(), ids[0]);
        assert!(!state.navigator.is_visible(ids[2]));
        assert_eq!(state.remaining_blocks, 2);

        let screen = render_screen(&mut state, 100, 30);
        let words = screen.split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(words.contains("Focused pass: All · Card 1/2"), "{screen}");
        assert!(words.contains("[m]ode"), "{screen}");

        // A pass never widens: the file and unselected blocks cannot be marked.
        for forbidden in [state.navigator.tree.root(), file, ids[2]] {
            let action =
                PendingAction::from_node(&state.navigator.tree, forbidden, Verdict::Approved);
            let result = execute_action_with(&mut state, action, |_| {
                panic!("a target outside the pass must never reach the review store")
            });
            assert!(result.is_err());
        }
    }

    #[test]
    fn finished_focused_pass_offers_to_continue_the_full_review() {
        let (mut state, _file, ids) = focused_pass_test_state(24);
        let mut marked = Vec::new();

        for selected in [ids[0], ids[1]] {
            assert_eq!(state.navigator.current_id(), selected);
            let action =
                PendingAction::from_node(&state.navigator.tree, selected, Verdict::Approved);
            execute_action_with(&mut state, action, |batch| {
                marked.extend(batch.into_iter().map(|params| params.fingerprint));
                Ok(())
            })
            .unwrap();
        }

        assert_eq!(marked.len(), 2);
        assert!(is_recap_mode(&state));

        let recap = recap_summary_lines(&state).join("\n");
        assert!(recap.contains("Focused pass complete"), "{recap}");
        assert!(
            recap.contains("Outside this pass: 1 pending block in this scope remain unreviewed."),
            "{recap}"
        );
        let screen = render_screen(&mut state, 100, 30);
        assert!(screen.contains("[Enter] continue full review"), "{screen}");
        assert_eq!(
            recap_action_for_state(&state, KeyCode::Enter),
            Some(RecapAction::ContinueFullReview)
        );
        assert_eq!(
            recap_action_for_state(&state, KeyCode::Char('d')),
            Some(RecapAction::ReviewSomethingElse)
        );
        assert_eq!(
            recap_action_for_state(&state, KeyCode::Char('q')),
            Some(RecapAction::Exit)
        );
    }

    #[test]
    fn finished_focused_pass_offers_another_pass_over_the_remainder() {
        let (mut state, _file, ids) = focused_pass_test_state(24);

        for selected in [ids[0], ids[1]] {
            let action =
                PendingAction::from_node(&state.navigator.tree, selected, Verdict::Approved);
            execute_action_with(&mut state, action, |_| Ok(())).unwrap();
        }

        assert!(is_recap_mode(&state));

        let screen = render_screen(&mut state, 120, 30);
        assert!(screen.contains("[f] next focused pass"), "{screen}");
        assert_eq!(
            recap_action_for_state(&state, KeyCode::Char('f')),
            Some(RecapAction::NextFocusedPass)
        );
    }

    #[test]
    fn focused_pass_skips_blocks_already_commented_in_this_scope() {
        // A pending comment means the reviewer already read the block and
        // nothing changed since; a budgeted pass should spend time elsewhere.
        let (mut state, _file, ids) = build_state_with_file_block_count(3);
        state.commented_nodes.insert(ids[0]);
        let budget = crate::focus::ReviewDuration::from_seconds(300).unwrap();

        let plan = heuristic_pass_for_state(&state, budget);

        let picked = plan.cards.iter().map(|card| card.id).collect::<Vec<_>>();
        assert_eq!(picked, vec![ids[1], ids[2]]);
        start_focused_pass(&mut state, &plan).unwrap();
        assert_eq!(
            state.onboarding.as_ref().unwrap().purpose,
            CardQueuePurpose::FocusedPass {
                remainder: 1,
                unpicked_candidates: 0,
            },
            "the commented block stays pending for a full review"
        );

        for card in [ids[1], ids[2]] {
            let action = PendingAction::from_node(&state.navigator.tree, card, Verdict::Approved);
            execute_action_with(&mut state, action, |_| Ok(())).unwrap();
        }

        assert!(is_recap_mode(&state));
        assert_eq!(
            recap_action_for_state(&state, KeyCode::Enter),
            Some(RecapAction::ContinueFullReview)
        );
        assert_eq!(
            recap_action_for_state(&state, KeyCode::Char('f')),
            None,
            "only the commented block is left, so another pass would be empty"
        );
        let screen = render_screen(&mut state, 120, 30);
        assert!(!screen.contains("next focused pass"), "{screen}");
    }

    #[test]
    fn skipped_cards_keep_the_next_focused_pass_available() {
        let (mut state, _file, ids) = build_state_with_file_block_count(3);
        state.commented_nodes.insert(ids[0]);
        let budget = crate::focus::ReviewDuration::from_seconds(300).unwrap();
        let plan = heuristic_pass_for_state(&state, budget);
        start_focused_pass(&mut state, &plan).unwrap();

        let action = PendingAction::from_node(&state.navigator.tree, ids[1], Verdict::Approved);
        execute_action_with(&mut state, action, |_| Ok(())).unwrap();
        handle_next(&mut state);
        assert!(is_recap_mode(&state));
        assert_eq!(
            recap_action_for_state(&state, KeyCode::Char('f')),
            Some(RecapAction::NextFocusedPass),
            "the skipped card can lead the next pass"
        );
    }

    #[test]
    fn focused_pass_with_nothing_new_explains_itself_instead_of_starting_a_full_review() {
        let (mut state, _file, ids) = build_state_with_file_block_count(3);
        state.commented_nodes.extend(ids.iter().copied());
        let budget = crate::focus::ReviewDuration::from_seconds(300).unwrap();
        let plan = heuristic_pass_for_state(&state, budget);
        assert!(plan.cards.is_empty());

        start_focused_pass(&mut state, &plan).unwrap();

        assert!(
            is_recap_mode(&state),
            "an empty pass must not become a full review"
        );
        let recap = recap_summary_lines(&state).join("\n");
        assert!(recap.contains("Nothing new for a focused pass"), "{recap}");
        assert!(
            recap.contains("All 3 pending blocks have unresolved comments"),
            "{recap}"
        );
        assert_eq!(
            recap_action_for_state(&state, KeyCode::Enter),
            Some(RecapAction::ContinueFullReview)
        );
        assert_eq!(
            recap_action_for_state(&state, KeyCode::Char('f')),
            None,
            "another pass would be just as empty"
        );
        let screen = render_screen(&mut state, 120, 30);
        assert!(screen.contains("[Enter] continue full review"), "{screen}");
        assert!(!screen.contains("next focused pass"), "{screen}");
    }

    #[test]
    fn focused_pass_covering_the_whole_scope_does_not_offer_continuation() {
        let (mut state, _file, ids) = focused_pass_test_state(300);

        for selected in [ids[0], ids[1], ids[2]] {
            let action =
                PendingAction::from_node(&state.navigator.tree, selected, Verdict::Approved);
            execute_action_with(&mut state, action, |_| Ok(())).unwrap();
        }

        assert!(is_recap_mode(&state));
        let recap = recap_summary_lines(&state).join("\n");
        assert!(recap.contains("Every pending block in this scope was part of the pass."));
        assert_eq!(recap_action_for_state(&state, KeyCode::Enter), None);
        assert_eq!(recap_action_for_state(&state, KeyCode::Char('f')), None);
        let screen = render_screen(&mut state, 100, 30);
        assert!(!screen.contains("continue full review"), "{screen}");
        assert!(!screen.contains("next focused pass"), "{screen}");
    }

    #[test]
    fn ai_focused_pass_follows_plan_priorities_and_keeps_their_reasons() {
        let (mut state, _file, ids) = build_state_with_file_block_count(3);
        let plan = AiReviewPlan {
            summary: "Review shared state first.".to_string(),
            global_checks: Vec::new(),
            priority_blocks: vec![
                AiReviewPlanPriority {
                    block_id: "B0003".to_string(),
                    reason: "Guards shared state.".to_string(),
                    checks: vec!["Lock order".to_string()],
                },
                AiReviewPlanPriority {
                    block_id: "B0099".to_string(),
                    reason: "Invented block.".to_string(),
                    checks: Vec::new(),
                },
            ],
        };

        let pass = ai_pass_for_state(&state, &plan, crate::review_pass::DEFAULT_PASS_BUDGET);
        assert_eq!(
            pass.cards.iter().map(|card| card.id).collect::<Vec<_>>(),
            vec![ids[2]]
        );
        assert_eq!(pass.remainder(state.reviewable_nodes.len()), 2);

        start_focused_pass(&mut state, &pass).unwrap();
        let queue = state.onboarding.as_ref().unwrap();
        assert!(queue.description.contains("chosen by AI review plan"));
        assert!(
            queue.cards[0]
                .description
                .starts_with("AI: Guards shared state.")
        );
        assert!(
            queue.cards[0]
                .details
                .as_deref()
                .unwrap()
                .contains("• Lock order")
        );
        assert_eq!(state.navigator.current_id(), ids[2]);
    }

    #[test]
    fn focused_pass_includes_pending_containers_whose_children_are_filtered() {
        // `--only impl` keeps an impl pending while its methods are filtered
        // out: the container is the only reviewable unit, as in a full review.
        let (mut state, _file, ids) = build_state_with_file_block_count(1);
        state.navigator.tree.insert_block_children(
            ids[0],
            vec![test_block("child".to_string(), BlockKind::Code, 0, 1)],
        );
        assert!(state.navigator.tree.is_container_block(ids[0]));

        let plan = heuristic_pass_for_state(&state, crate::review_pass::DEFAULT_PASS_BUDGET);
        assert_eq!(
            plan.cards.iter().map(|card| card.id).collect::<Vec<_>>(),
            vec![ids[0]]
        );
        start_focused_pass(&mut state, &plan).unwrap();
        assert!(state.onboarding.is_some());
    }

    #[test]
    fn ai_briefing_footer_keeps_every_key_visible_at_80_columns() {
        let (state, _file, block_ids) = build_state_with_file_block_count(5);
        let picks = block_ids
            .iter()
            .map(|&id| AiPick {
                id,
                reason: "shared state".to_string(),
                checks: Vec::new(),
            })
            .collect();
        let focused = crate::review_pass::ai_pass(
            &focused_pass_candidates(&state),
            picks,
            crate::review_pass::DEFAULT_PASS_BUDGET,
        );
        let plan = test_review_plan();
        let coverage = AiReviewPlanCoverage {
            total_blocks: 5,
            presented_blocks: 5,
            excerpted_blocks: 5,
            fully_excerpted_blocks: 5,
            excerpt_lines: 5,
        };

        for pass in [ReviewPass::Full, ReviewPass::Focused] {
            let footer = ai_review_plan_ready_footer(&state.keybinds, pass, &focused);
            let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
            terminal
                .draw(|frame| {
                    render_ai_review_plan_screen(frame, &state, &plan, &coverage, 0, &footer);
                })
                .unwrap();
            let buffer = terminal.backend().buffer();
            let bottom = buffer
                .content()
                .chunks(usize::from(buffer.area.width))
                .skip(22)
                .map(|row| row.iter().map(|cell| cell.symbol()).collect::<String>())
                .collect::<Vec<_>>()
                .join("\n");
            assert!(bottom.contains("Esc"), "{pass:?}: {bottom}");
            assert!(bottom.contains("q quit"), "{pass:?}: {bottom}");
        }
    }

    impl AiSuggestionProvider for StaticAiSuggestionProvider {
        fn suggest(
            &self,
            _request: &AiSuggestionRequest,
            _options: &crate::ai::AiExecutionOptions,
        ) -> Result<AiSuggestion> {
            Ok(AiSuggestion {
                explanation: None,
                proposed_change: Some("Use the cached suggestion.".to_string()),
            })
        }
    }

    fn test_block(content: String, kind: BlockKind, start_line: usize, end_line: usize) -> Block {
        let start_byte = start_line;
        let end_byte = start_byte
            .checked_add(content.len())
            .unwrap_or_else(|| panic!("test block byte end overflow"));

        Block::new(
            content,
            kind,
            crate::block::LineSpan::new(start_line, end_line),
            crate::block::ByteSpan::new(start_byte, end_byte),
        )
    }

    fn build_test_state(
        review_scope: ScopePreset,
        file_diff_cache: HashMap<PathBuf, Result<vcs::FileDiff, Arc<str>>>,
    ) -> AppState {
        let tree = TreeBuilder::new().finalize();
        let review_order = ReviewOrder::from_tree(&tree, &HashSet::new());
        let navigator = ReviewNavigator::new(tree, HashSet::new())
            .unwrap_or_else(|error| panic!("failed to build navigator: {error}"));

        AppState {
            review_scope,
            navigator,
            review_order,
            total_blocks: 0,
            initial_remaining_blocks: 0,
            remaining_blocks: 0,
            reviewable_nodes: HashSet::new(),
            commented_nodes: HashSet::new(),
            skipped_nodes: HashSet::new(),
            diff_block_sides: HashMap::new(),
            file_change_kinds: HashMap::new(),
            block_change_kinds: HashMap::new(),
            session_recap: SessionRecap::default(),
            scope_label: String::new(),
            input_mode: InputMode::Normal,
            input_buffer: String::new(),
            input_cursor: InputCursor::default(),
            input_draft: None,
            editing_validation: None,
            action_error: None,
            confirm_batch: BatchConfirmPolicy::Never,
            repo_name: "repo".to_string(),
            repo_root: None,
            file_cache: HashMap::new(),
            root_cursor: None,
            focus_block: None,
            pending_focus_scroll: false,
            scroll_offset: 0,
            content_height: 0,
            viewport_height: 0,
            code_rect: Rect::default(),
            rendered_comment_capture: None,
            view_mode: ViewMode::Diff,
            block_diff_focus_mode: vcs::BlockDiffFocusMode::WholeBlock,
            diff_line_numbers: TuiDiffLineNumbers::Disabled,
            keybinds: TuiKeybindsConfig::default(),
            file_diff_cache,
            content_frame_cache: ContentFrameCache::new(),
            highlighted_line_cache: HashMap::new(),
            speed_read: SpeedReadController::new(
                TuiSpeedReadConfig::default(),
                SpeedReadDefaultsWriter::in_dir(PathBuf::from(".")),
            ),
            ai: TuiAiState::empty(),
            onboarding: None,
        }
    }

    fn build_state_with_single_block(content: &str) -> (AppState, TreeNodeId) {
        let mut builder = TreeBuilder::new();
        let root = builder.root();
        let src = builder.add_dir(root, "src".to_string(), "src".to_string());
        let file = builder.add_file(
            src,
            "lib.rs".to_string(),
            "src/lib.rs".to_string(),
            "file-hash".to_string(),
            Language::Rust,
        );
        let block = test_block(content.to_string(), BlockKind::Paragraph, 0, 1);
        let block_id = builder.add_block(
            file,
            "paragraph".to_string(),
            "src/lib.rs".to_string(),
            block,
            Language::Rust,
        );
        let tree = builder.finalize();
        let visible = HashSet::from([block_id]);
        let review_order = ReviewOrder::from_tree(&tree, &visible);
        let mut navigator = ReviewNavigator::new(tree, visible.clone())
            .unwrap_or_else(|error| panic!("failed to build navigator: {error}"));
        navigator.set_current(block_id);

        let state = AppState {
            review_scope: ScopePreset::All,
            navigator,
            review_order,
            total_blocks: 1,
            initial_remaining_blocks: 1,
            remaining_blocks: 1,
            reviewable_nodes: visible,
            commented_nodes: HashSet::new(),
            skipped_nodes: HashSet::new(),
            diff_block_sides: HashMap::new(),
            file_change_kinds: HashMap::new(),
            block_change_kinds: HashMap::new(),
            session_recap: SessionRecap::default(),
            scope_label: "All".to_string(),
            input_mode: InputMode::Normal,
            input_buffer: String::new(),
            input_cursor: InputCursor::default(),
            input_draft: None,
            editing_validation: None,
            action_error: None,
            confirm_batch: BatchConfirmPolicy::Never,
            repo_name: "repo".to_string(),
            repo_root: None,
            file_cache: HashMap::new(),
            root_cursor: None,
            focus_block: Some(block_id),
            pending_focus_scroll: false,
            scroll_offset: 0,
            content_height: 0,
            viewport_height: 0,
            code_rect: Rect::default(),
            rendered_comment_capture: None,
            view_mode: ViewMode::Diff,
            block_diff_focus_mode: vcs::BlockDiffFocusMode::WholeBlock,
            diff_line_numbers: TuiDiffLineNumbers::Disabled,
            keybinds: TuiKeybindsConfig::default(),
            file_diff_cache: HashMap::new(),
            content_frame_cache: ContentFrameCache::new(),
            highlighted_line_cache: HashMap::new(),
            speed_read: SpeedReadController::new(
                TuiSpeedReadConfig::default(),
                SpeedReadDefaultsWriter::in_dir(PathBuf::from(".")),
            ),
            ai: TuiAiState::empty(),
            onboarding: None,
        };

        (state, block_id)
    }

    struct TestSignal {
        ready: AtomicBool,
        lock: Mutex<()>,
        condvar: Condvar,
    }

    impl TestSignal {
        fn new() -> Self {
            Self {
                ready: AtomicBool::new(false),
                lock: Mutex::new(()),
                condvar: Condvar::new(),
            }
        }

        fn notify(&self) {
            let _guard = self
                .lock
                .lock()
                .unwrap_or_else(|error| panic!("failed to lock signal before notify: {error}"));
            self.ready.store(true, Ordering::Relaxed);
            self.condvar.notify_all();
        }

        fn wait(&self, timeout: Duration, description: &str) {
            if self.ready.load(Ordering::Relaxed) {
                return;
            }

            let guard = self
                .lock
                .lock()
                .unwrap_or_else(|error| panic!("failed to lock {description} signal: {error}"));
            let (_guard, _timeout) = self
                .condvar
                .wait_timeout_while(guard, timeout, |_| !self.ready.load(Ordering::Relaxed))
                .unwrap_or_else(|error| panic!("failed to wait for {description}: {error}"));
            assert!(
                self.ready.load(Ordering::Relaxed),
                "timed out waiting for {description}"
            );
        }
    }

    fn assert_phrase_order(rendered: &str, phrases: &[&str]) {
        let mut previous_index = None;

        for phrase in phrases {
            let index = rendered
                .find(phrase)
                .unwrap_or_else(|| panic!("expected phrase {phrase:?} in {rendered:?}"));

            if let Some(previous_index) = previous_index {
                assert!(
                    previous_index < index,
                    "expected phrases in order {phrases:?}, got {rendered:?}"
                );
            }

            previous_index = Some(index);
        }
    }

    fn build_state_at_root_with_two_files() -> (AppState, TreeNodeId, TreeNodeId) {
        let mut builder = TreeBuilder::new();
        let root = builder.root();
        let first_file = builder.add_file(
            root,
            "a.rs".to_string(),
            "a.rs".to_string(),
            "a-file-hash".to_string(),
            Language::Rust,
        );
        let first_block = builder.add_block(
            first_file,
            "first".to_string(),
            "a.rs".to_string(),
            test_block("fn a() {}".to_string(), BlockKind::Function, 0, 1),
            Language::Rust,
        );
        let second_file = builder.add_file(
            root,
            "b.rs".to_string(),
            "b.rs".to_string(),
            "b-file-hash".to_string(),
            Language::Rust,
        );
        let second_block = builder.add_block(
            second_file,
            "second".to_string(),
            "b.rs".to_string(),
            test_block("fn b() {}".to_string(), BlockKind::Function, 0, 1),
            Language::Rust,
        );
        let tree = builder.finalize();
        let visible = HashSet::from([first_block, second_block]);
        let review_order = ReviewOrder::from_tree(&tree, &visible);
        let mut navigator = ReviewNavigator::new(tree, visible.clone())
            .unwrap_or_else(|error| panic!("failed to build navigator: {error}"));
        navigator.jump_root();

        let state = AppState {
            review_scope: ScopePreset::All,
            navigator,
            review_order,
            total_blocks: 2,
            initial_remaining_blocks: 2,
            remaining_blocks: 2,
            reviewable_nodes: visible,
            commented_nodes: HashSet::new(),
            skipped_nodes: HashSet::new(),
            diff_block_sides: HashMap::new(),
            file_change_kinds: HashMap::new(),
            block_change_kinds: HashMap::new(),
            session_recap: SessionRecap::default(),
            scope_label: "All".to_string(),
            input_mode: InputMode::Normal,
            input_buffer: String::new(),
            input_cursor: InputCursor::default(),
            input_draft: None,
            editing_validation: None,
            action_error: None,
            confirm_batch: BatchConfirmPolicy::Never,
            repo_name: "repo".to_string(),
            repo_root: None,
            file_cache: HashMap::new(),
            root_cursor: Some(first_file),
            focus_block: None,
            pending_focus_scroll: false,
            scroll_offset: 0,
            content_height: 0,
            viewport_height: 0,
            code_rect: Rect::default(),
            rendered_comment_capture: None,
            view_mode: ViewMode::Diff,
            block_diff_focus_mode: vcs::BlockDiffFocusMode::WholeBlock,
            diff_line_numbers: TuiDiffLineNumbers::Disabled,
            keybinds: TuiKeybindsConfig::default(),
            file_diff_cache: HashMap::new(),
            content_frame_cache: ContentFrameCache::new(),
            highlighted_line_cache: HashMap::new(),
            speed_read: SpeedReadController::new(
                TuiSpeedReadConfig::default(),
                SpeedReadDefaultsWriter::in_dir(PathBuf::from(".")),
            ),
            ai: TuiAiState::empty(),
            onboarding: None,
        };

        (state, first_file, second_file)
    }

    fn build_state_with_block_file(
        file_path: &Path,
        file_content: &str,
        block_content: &str,
        block_start_line: usize,
        block_end_line: usize,
    ) -> (AppState, TreeNodeId, TreeNodeId) {
        build_state_with_block_file_metadata(
            file_path,
            file_content,
            block_content,
            block_start_line,
            block_end_line,
            BlockKind::Function,
            Language::Rust,
        )
    }

    fn build_state_with_block_file_metadata(
        file_path: &Path,
        file_content: &str,
        block_content: &str,
        block_start_line: usize,
        block_end_line: usize,
        block_kind: BlockKind,
        language: Language,
    ) -> (AppState, TreeNodeId, TreeNodeId) {
        fs::create_dir_all(file_path.parent().unwrap_or_else(|| Path::new(".")))
            .unwrap_or_else(|error| panic!("failed to create fixture directory: {error}"));
        fs::write(file_path, file_content)
            .unwrap_or_else(|error| panic!("failed to write fixture file: {error}"));

        let file_name = file_path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("fixture.rs")
            .to_string();
        let repo_path = format!("src/{file_name}");

        let mut builder = TreeBuilder::new();
        let root = builder.root();
        let file = builder.add_file(
            root,
            file_name,
            repo_path.clone(),
            "file-hash".to_string(),
            language,
        );
        let block = test_block(
            block_content.to_string(),
            block_kind,
            block_start_line,
            block_end_line,
        );
        let block_id = builder.add_block(
            file,
            block_kind.as_str().to_string(),
            repo_path.clone(),
            block,
            language,
        );
        let tree = builder.finalize();
        let visible = HashSet::from([block_id]);
        let review_order = ReviewOrder::from_tree(&tree, &visible);
        let mut navigator = ReviewNavigator::new(tree, visible.clone())
            .unwrap_or_else(|error| panic!("failed to build navigator: {error}"));
        navigator.set_current(block_id);

        let state = AppState {
            review_scope: ScopePreset::All,
            navigator,
            review_order,
            total_blocks: 1,
            initial_remaining_blocks: 1,
            remaining_blocks: 1,
            reviewable_nodes: visible,
            commented_nodes: HashSet::new(),
            skipped_nodes: HashSet::new(),
            diff_block_sides: HashMap::new(),
            file_change_kinds: HashMap::new(),
            block_change_kinds: HashMap::new(),
            session_recap: SessionRecap::default(),
            scope_label: "All".to_string(),
            input_mode: InputMode::Normal,
            input_buffer: String::new(),
            input_cursor: InputCursor::default(),
            input_draft: None,
            editing_validation: None,
            action_error: None,
            confirm_batch: BatchConfirmPolicy::Never,
            repo_name: "repo".to_string(),
            repo_root: None,
            file_cache: HashMap::from([(
                PathBuf::from(&repo_path),
                Ok(Arc::from(
                    file_content
                        .lines()
                        .map(|line| line.to_string())
                        .collect::<Vec<_>>()
                        .into_boxed_slice(),
                )),
            )]),
            root_cursor: None,
            focus_block: Some(block_id),
            pending_focus_scroll: false,
            scroll_offset: 0,
            content_height: 0,
            viewport_height: 0,
            code_rect: Rect::default(),
            rendered_comment_capture: None,
            view_mode: ViewMode::Source,
            block_diff_focus_mode: vcs::BlockDiffFocusMode::WholeBlock,
            diff_line_numbers: TuiDiffLineNumbers::Disabled,
            keybinds: TuiKeybindsConfig::default(),
            file_diff_cache: HashMap::new(),
            content_frame_cache: ContentFrameCache::new(),
            highlighted_line_cache: HashMap::new(),
            speed_read: SpeedReadController::new(
                TuiSpeedReadConfig::default(),
                SpeedReadDefaultsWriter::in_dir(PathBuf::from(".")),
            ),
            ai: TuiAiState::empty(),
            onboarding: None,
        };

        (state, file, block_id)
    }

    fn build_state_with_file_block_count(
        block_count: usize,
    ) -> (AppState, TreeNodeId, Vec<TreeNodeId>) {
        let mut builder = TreeBuilder::new();
        let root = builder.root();
        let file = builder.add_file(
            root,
            "lib.rs".to_string(),
            "src/lib.rs".to_string(),
            "file-hash".to_string(),
            Language::Rust,
        );
        let mut block_ids = Vec::new();

        for index in 0..block_count {
            let block_id = builder.add_block(
                file,
                format!("function-{index}"),
                "src/lib.rs".to_string(),
                test_block(
                    format!("fn block_{index}() {{}}\n"),
                    BlockKind::Function,
                    index,
                    index + 1,
                ),
                Language::Rust,
            );
            block_ids.push(block_id);
        }

        let tree = builder.finalize();
        let visible = block_ids.iter().copied().collect::<HashSet<_>>();
        let review_order = ReviewOrder::from_tree(&tree, &visible);
        let mut navigator = ReviewNavigator::new(tree, visible.clone())
            .unwrap_or_else(|error| panic!("failed to build navigator: {error}"));
        navigator.set_current(file);

        let state = AppState {
            review_scope: ScopePreset::All,
            navigator,
            review_order,
            total_blocks: visible.len(),
            initial_remaining_blocks: visible.len(),
            remaining_blocks: visible.len(),
            reviewable_nodes: visible,
            commented_nodes: HashSet::new(),
            skipped_nodes: HashSet::new(),
            diff_block_sides: HashMap::new(),
            file_change_kinds: HashMap::new(),
            block_change_kinds: HashMap::new(),
            session_recap: SessionRecap::default(),
            scope_label: "All".to_string(),
            input_mode: InputMode::Normal,
            input_buffer: String::new(),
            input_cursor: InputCursor::default(),
            input_draft: None,
            editing_validation: None,
            action_error: None,
            confirm_batch: BatchConfirmPolicy::Threshold(2),
            repo_name: "repo".to_string(),
            repo_root: None,
            file_cache: HashMap::new(),
            root_cursor: Some(file),
            focus_block: None,
            pending_focus_scroll: false,
            scroll_offset: 0,
            content_height: 0,
            viewport_height: 0,
            code_rect: Rect::default(),
            rendered_comment_capture: None,
            view_mode: ViewMode::Diff,
            block_diff_focus_mode: vcs::BlockDiffFocusMode::WholeBlock,
            diff_line_numbers: TuiDiffLineNumbers::Disabled,
            keybinds: TuiKeybindsConfig::default(),
            file_diff_cache: HashMap::new(),
            content_frame_cache: ContentFrameCache::new(),
            highlighted_line_cache: HashMap::new(),
            speed_read: SpeedReadController::new(
                TuiSpeedReadConfig::default(),
                SpeedReadDefaultsWriter::in_dir(PathBuf::from(".")),
            ),
            ai: TuiAiState::empty(),
            onboarding: None,
        };

        (state, file, block_ids)
    }

    fn build_state_with_markdown_file(
        repo_path: &str,
        file_content: &str,
    ) -> (AppState, TreeNodeId, TreeNodeId) {
        build_state_with_language_blocks(
            repo_path,
            Language::Markdown,
            file_content,
            block_splitter::split(file_content, Language::Markdown).blocks,
        )
    }

    fn build_state_with_single_markdown_section(
        repo_path: &str,
        file_content: &str,
    ) -> (AppState, TreeNodeId, TreeNodeId) {
        let end_line = file_content.lines().count();

        build_state_with_language_blocks(
            repo_path,
            Language::Markdown,
            file_content,
            vec![test_block(
                file_content.to_string(),
                BlockKind::Section,
                0,
                end_line,
            )],
        )
    }

    fn build_state_with_scanned_file(
        repo_path: &str,
        language: Language,
        file_content: &str,
    ) -> (AppState, TreeNodeId, TreeNodeId) {
        build_state_with_language_blocks(
            repo_path,
            language,
            file_content,
            block_splitter::split(file_content, language).blocks,
        )
    }

    fn build_state_with_language_blocks(
        repo_path: &str,
        language: Language,
        file_content: &str,
        blocks: Vec<Block>,
    ) -> (AppState, TreeNodeId, TreeNodeId) {
        let file_state = FileState::from_text(
            RepoPath::new(repo_path)
                .unwrap_or_else(|error| panic!("invalid repo path {repo_path}: {error}")),
            language,
            file_content.as_bytes(),
            blocks,
        );
        let tree = build_tree_from_files(&[file_state]);
        let file_id = tree
            .find_by_path(repo_path)
            .unwrap_or_else(|| panic!("expected file node for {repo_path}"));
        let top_level_blocks = tree.node(file_id).children.clone();
        let top_section = *top_level_blocks
            .first()
            .unwrap_or_else(|| panic!("expected at least one markdown review block"));
        let visible = top_level_blocks.into_iter().collect::<HashSet<_>>();
        let review_order = ReviewOrder::from_tree(&tree, &visible);
        let mut navigator = ReviewNavigator::new(tree, visible.clone())
            .unwrap_or_else(|error| panic!("failed to build navigator: {error}"));
        navigator.set_current(file_id);

        let mut state = AppState {
            review_scope: ScopePreset::All,
            navigator,
            review_order,
            total_blocks: visible.len(),
            initial_remaining_blocks: visible.len(),
            remaining_blocks: visible.len(),
            reviewable_nodes: visible,
            commented_nodes: HashSet::new(),
            skipped_nodes: HashSet::new(),
            diff_block_sides: HashMap::new(),
            file_change_kinds: HashMap::new(),
            block_change_kinds: HashMap::new(),
            session_recap: SessionRecap::default(),
            scope_label: "All".to_string(),
            input_mode: InputMode::Normal,
            input_buffer: String::new(),
            input_cursor: InputCursor::default(),
            input_draft: None,
            editing_validation: None,
            action_error: None,
            confirm_batch: BatchConfirmPolicy::Never,
            repo_name: "repo".to_string(),
            repo_root: None,
            file_cache: HashMap::from([(
                PathBuf::from(repo_path),
                Ok(Arc::from(
                    file_content
                        .lines()
                        .map(|line| line.to_string())
                        .collect::<Vec<_>>()
                        .into_boxed_slice(),
                )),
            )]),
            root_cursor: None,
            focus_block: None,
            pending_focus_scroll: false,
            scroll_offset: 0,
            content_height: 0,
            viewport_height: 0,
            code_rect: Rect::default(),
            rendered_comment_capture: None,
            view_mode: ViewMode::Source,
            block_diff_focus_mode: vcs::BlockDiffFocusMode::WholeBlock,
            diff_line_numbers: TuiDiffLineNumbers::Disabled,
            keybinds: TuiKeybindsConfig::default(),
            file_diff_cache: HashMap::new(),
            content_frame_cache: ContentFrameCache::new(),
            highlighted_line_cache: HashMap::new(),
            speed_read: SpeedReadController::new(
                TuiSpeedReadConfig::default(),
                SpeedReadDefaultsWriter::in_dir(PathBuf::from(".")),
            ),
            ai: TuiAiState::empty(),
            onboarding: None,
        };
        set_focus_for_current_node(&mut state, None);

        (state, file_id, top_section)
    }

    #[test]
    fn diff_query_uses_main_diff_for_main_scope() {
        let query = ScopePreset::MainDiff.diff_query_for_path("src/lib.rs");
        assert_eq!(
            query,
            DiffQuery::MainDiff {
                path: "src/lib.rs".to_string(),
            }
        );
    }

    #[test]
    fn diff_query_uses_revision_for_commit_scope() {
        let query = ScopePreset::Commit {
            id: "abc123".to_string(),
            summary: "test".to_string(),
        }
        .diff_query_for_path("src/lib.rs");
        assert_eq!(
            query,
            DiffQuery::Revision {
                revision: "abc123".to_string(),
                path: "src/lib.rs".to_string(),
            }
        );
    }

    #[test]
    fn diff_query_uses_revision_range_for_range_scope() {
        let query = ScopePreset::RevisionRange {
            start: "abc123".to_string(),
            end: "def456".to_string(),
        }
        .diff_query_for_path("src/lib.rs");
        assert_eq!(
            query,
            DiffQuery::RevisionRange {
                start: "abc123".to_string(),
                end: "def456".to_string(),
                path: "src/lib.rs".to_string(),
            }
        );
    }

    #[test]
    fn diff_query_uses_main_diff_for_all_scope() {
        let query = ScopePreset::All.diff_query_for_path("src/lib.rs");
        assert_eq!(
            query,
            DiffQuery::MainDiff {
                path: "src/lib.rs".to_string(),
            }
        );
    }

    #[test]
    fn path_matches_workdir_prefix_matches_exact_and_descendants() {
        assert!(path_utils::path_matches_workdir_prefix(
            "trueflow/src/lib.rs",
            "trueflow"
        ));
        assert!(path_utils::path_matches_workdir_prefix(
            "trueflow", "trueflow"
        ));
        assert!(!path_utils::path_matches_workdir_prefix(
            "other/src/lib.rs",
            "trueflow"
        ));
        assert!(!path_utils::path_matches_workdir_prefix(
            "trueflowish/src/lib.rs",
            "trueflow"
        ));
    }

    #[test]
    fn commit_touches_workdir_prefix_keeps_only_commits_touching_prefix() {
        let changed_paths = |revision: &str| {
            let path = match revision {
                "aaaaaaa" => "trueflow/src/lib.rs",
                "bbbbbbb" => "README.md",
                _ => return Err(anyhow::anyhow!("unknown revision")),
            };

            Ok(HashSet::from([vcs::ChangedPath::identity(
                RepoPath::new(path).unwrap(),
            )]))
        };

        assert!(commit_touches_workdir_prefix(
            "aaaaaaa",
            Some("trueflow"),
            changed_paths
        ));
        assert!(!commit_touches_workdir_prefix(
            "bbbbbbb",
            Some("trueflow"),
            changed_paths
        ));
        assert!(
            commit_touches_workdir_prefix("ccccccc", Some("trueflow"), changed_paths),
            "unresolvable commits stay visible rather than silently disappearing"
        );
        assert!(commit_touches_workdir_prefix(
            "bbbbbbb",
            None,
            changed_paths
        ));
    }

    fn numbered_commit(index: usize) -> vcs::CommitInfo {
        vcs::CommitInfo {
            id: CommitId::new(format!("{index:07x}")).unwrap(),
            summary: format!("commit {index}"),
        }
    }

    #[test]
    fn collect_commit_page_fills_page_within_scan_bound() {
        let mut history = (0..100).map(numbered_commit);
        let mut scanned = 0;

        let (page, state) = collect_commit_page(
            || {
                scanned += 1;
                Ok(history.next())
            },
            |commit| commit.summary.ends_with('0'),
            3,
            25,
        );

        assert_eq!(
            page.iter().map(|c| c.summary.as_str()).collect::<Vec<_>>(),
            ["commit 0", "commit 10", "commit 20"]
        );
        assert_eq!(state, CommitHistoryState::More);
        assert_eq!(scanned, 21, "stops as soon as the page is full");

        let mut sparse = (0..100).map(numbered_commit);
        let mut scanned = 0;
        let (page, state) = collect_commit_page(
            || {
                scanned += 1;
                Ok(sparse.next())
            },
            |commit| commit.summary == "commit 99",
            3,
            25,
        );
        assert!(page.is_empty());
        assert_eq!(state, CommitHistoryState::More);
        assert_eq!(scanned, 25, "a sparse history never scans past the bound");
    }

    #[test]
    fn collect_commit_page_reports_end_and_failure() {
        let mut short = (0..2).map(numbered_commit);
        let (page, state) = collect_commit_page(|| Ok(short.next()), |_| true, 5, 50);
        assert_eq!(page.len(), 2);
        assert_eq!(state, CommitHistoryState::End);

        let mut calls = 0;
        let (page, state) = collect_commit_page(
            || {
                calls += 1;

                if calls == 2 {
                    Err(anyhow::anyhow!("object missing"))
                } else {
                    Ok(Some(numbered_commit(calls)))
                }
            },
            |_| true,
            5,
            50,
        );
        assert_eq!(page.len(), 1, "commits before the failure are kept");
        assert_eq!(
            state,
            CommitHistoryState::Failed("object missing".to_string())
        );
    }

    #[test]
    fn scope_selector_pages_older_commits_as_selection_nears_end() {
        let repo_root = temp_git_repo("scope_selector_history_paging");
        let commit_count = SCOPE_SELECTOR_COMMIT_PAGE_SIZE + 12;

        for index in 1..=commit_count {
            run_git(
                &repo_root,
                &[
                    "commit",
                    "--allow-empty",
                    "-q",
                    "-m",
                    &format!("history {index:03}"),
                ],
            );
        }

        let repo = gix::open(&repo_root).unwrap();
        let poller = ScopeSelectorStatusPoller::new(ScopeStatusKeyContext::default(), None, |_| {
            ScopeSelectorStatus::Empty
        });
        let mut history = CommitHistoryPager::open(repo, None);
        let first_page = history.next_page();
        let options = default_scope_options(&first_page)
            .into_iter()
            .map(|option| poller.selector_option(option))
            .collect();
        let mut selector = ScopeSelector::new(options).with_history(Some(history));
        let base_rows = 2;
        assert_eq!(
            selector.options.len(),
            base_rows + SCOPE_SELECTOR_COMMIT_PAGE_SIZE
        );

        selector.load_more_history_if_near_end(&poller);
        assert_eq!(
            selector.options.len(),
            base_rows + SCOPE_SELECTOR_COMMIT_PAGE_SIZE,
            "no page loads while the selection is far from the end"
        );

        while selector.selected + 1 < selector.options.len() {
            selector.load_more_history_if_near_end(&poller);
            selector.move_next();
        }

        assert_eq!(selector.options.len(), base_rows + commit_count);
        assert_eq!(selector.history_state(), Some(&CommitHistoryState::End));
        assert!(
            selector.options[selector.selected]
                .label
                .ends_with("history 001"),
            "the root commit is reachable: {}",
            selector.options[selector.selected].label
        );
        assert!(matches!(
            selector.options[selector.selected].status_check,
            ScopeStatusCheck::Needed { .. }
        ));
    }

    #[test]
    fn diff_load_error_renders_unavailable_reason_instead_of_no_changes() {
        let file_path = temp_test_file_path("tui_file_diff_load_error");
        let (mut state, file_id, _block_id) =
            build_state_with_block_file(&file_path, "line1\nline2\n", "line1\n", 0, 1);
        state.view_mode = ViewMode::Diff;
        state.repo_root = Some(temp_test_dir("tui_file_diff_load_error_not_a_repo"));
        let snapshot = ContentNodeSnapshot::from_node(state.navigator.tree.node(file_id));

        let content = build_file_lines(&mut state, &snapshot, &UiPalette::default(), 3, 200);
        let rendered = content
            .lines
            .iter()
            .map(Line::to_string)
            .collect::<Vec<_>>()
            .join("\n");

        assert!(
            rendered.contains("(Diff unavailable: failed to open git repository"),
            "expected the load failure and its cause: {rendered}"
        );
        assert!(
            !rendered.contains("No diff changes"),
            "a failed load must not claim the file is unchanged: {rendered}"
        );
        assert!(
            state
                .file_diff_cache
                .get(Path::new("src/lib.rs"))
                .is_some_and(Result::is_err),
            "the failure is cached so later frames neither retry nor re-log it"
        );
    }

    #[test]
    fn source_read_error_renders_unavailable_reason_instead_of_missing_file() {
        let file_path = temp_test_file_path("tui_source_read_error");
        let (mut state, file_id, _block_id) =
            build_state_with_block_file(&file_path, "line1\nline2\n", "line1\n", 0, 1);
        let unreadable_root = temp_test_dir("tui_source_read_error_root");
        fs::create_dir_all(unreadable_root.join("src/lib.rs"))
            .unwrap_or_else(|error| panic!("failed to create fixture directory: {error}"));
        state.repo_root = Some(unreadable_root);
        state.file_cache.clear();
        let snapshot = ContentNodeSnapshot::from_node(state.navigator.tree.node(file_id));

        let content = build_file_lines(&mut state, &snapshot, &UiPalette::default(), 3, 200);
        let rendered = content
            .lines
            .iter()
            .map(Line::to_string)
            .collect::<Vec<_>>()
            .join("\n");

        assert!(
            rendered.contains("(Source unavailable: failed to read"),
            "expected the read failure and its cause: {rendered}"
        );
        assert!(
            !rendered.contains("File missing"),
            "a read failure must not claim the file is missing: {rendered}"
        );
        assert!(
            state
                .file_cache
                .get(Path::new("src/lib.rs"))
                .is_some_and(Result::is_err),
            "the failure is cached so later frames neither retry nor re-log it"
        );
    }

    #[test]
    fn block_diff_focus_mode_defaults_to_whole_block() {
        let config = TuiConfig::default();
        let mode = block_diff_focus_mode_from_config(&config);
        assert_eq!(mode, vcs::BlockDiffFocusMode::WholeBlock);
    }

    #[test]
    fn block_diff_focus_mode_uses_configured_context() {
        let config = TuiConfig {
            diff_focus_mode: TuiDiffFocusMode::ChangedWithContext,
            diff_focus_context_lines: 7,
            ..TuiConfig::default()
        };
        let mode = block_diff_focus_mode_from_config(&config);
        assert_eq!(
            mode,
            vcs::BlockDiffFocusMode::ChangedWithContext { context_lines: 7 }
        );
    }

    #[test]
    fn keybind_action_uses_default_review_and_scroll_bindings() {
        let keybinds = crate::config::TuiKeybindsConfig::default();
        assert_eq!(
            keybind_action_for_key_code(&keybinds, KeyCode::Char('h')),
            Some(KeybindAction::Prev)
        );
        assert_eq!(
            keybind_action_for_key_code(&keybinds, KeyCode::Char('j')),
            Some(KeybindAction::Down)
        );
        assert_eq!(
            keybind_action_for_key_code(&keybinds, KeyCode::Char('k')),
            Some(KeybindAction::Up)
        );
        assert_eq!(
            keybind_action_for_key_code(&keybinds, KeyCode::Char('l')),
            Some(KeybindAction::Next)
        );
        assert_eq!(
            keybind_action_for_key_code(&keybinds, KeyCode::Char('P')),
            Some(KeybindAction::Parent)
        );
        assert_eq!(
            keybind_action_for_key_code(&keybinds, KeyCode::Char('C')),
            Some(KeybindAction::Child)
        );
        assert_eq!(
            keybind_action_for_key_code(&keybinds, KeyCode::Char('c')),
            Some(KeybindAction::Note)
        );
        assert_eq!(
            keybind_action_for_key_code(&keybinds, KeyCode::Char('x')),
            None
        );
        assert_eq!(
            keybind_action_for_key_code(&keybinds, KeyCode::Left),
            Some(KeybindAction::Prev)
        );
        assert_eq!(
            keybind_action_for_key_code(&keybinds, KeyCode::Up),
            Some(KeybindAction::Up)
        );
    }

    #[test]
    fn keybind_action_ignores_control_modified_character_bindings() {
        let keybinds = crate::config::TuiKeybindsConfig::default();
        let ctrl_c = KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL);
        let shift_child = KeyEvent::new(KeyCode::Char('C'), KeyModifiers::SHIFT);

        assert_eq!(keybind_action_for_key_event(&keybinds, &ctrl_c), None);
        assert_eq!(
            keybind_action_for_key_event(&keybinds, &shift_child),
            Some(KeybindAction::Child)
        );
    }

    #[test]
    fn keybind_action_uses_configured_overrides() {
        let keybinds = crate::config::TuiKeybindsConfig {
            scroll_up: 'i',
            scroll_down: 'm',
            prev: 'j',
            next: 'l',
            parent: 'u',
            child: 'o',
            approve: 'y',
            note: 'e',
            toggle_view: 'v',
            speed_read: 's',
            root: 'z',
            recap_done: 'd',
            focused_pass: 'w',
            quit: 'x',
        };
        assert_eq!(
            keybind_action_for_key_code(&keybinds, KeyCode::Char('j')),
            Some(KeybindAction::Prev)
        );
        assert_eq!(
            keybind_action_for_key_code(&keybinds, KeyCode::Char('m')),
            Some(KeybindAction::Down)
        );
        assert_eq!(
            keybind_action_for_key_code(&keybinds, KeyCode::Char('i')),
            Some(KeybindAction::Up)
        );
        assert_eq!(
            keybind_action_for_key_code(&keybinds, KeyCode::Char('u')),
            Some(KeybindAction::Parent)
        );
        assert_eq!(
            keybind_action_for_key_code(&keybinds, KeyCode::Char('e')),
            Some(KeybindAction::Note)
        );
    }

    #[test]
    fn scope_selector_hint_text_uses_configured_keybinds() {
        let keybinds = crate::config::TuiKeybindsConfig {
            scroll_up: 'i',
            scroll_down: 'm',
            prev: 'j',
            next: 'l',
            parent: 'u',
            child: 'o',
            approve: 'y',
            note: 'e',
            toggle_view: 'v',
            speed_read: 's',
            root: 'z',
            recap_done: 'd',
            focused_pass: 'w',
            quit: 'x',
        };
        let budget = crate::focus::ReviewDuration::from_seconds(90).unwrap();
        assert_eq!(
            scope_selector_hint_text(
                &keybinds,
                PassDefaults {
                    pass: ReviewPass::Full,
                    budget,
                }
            ),
            "[Enter] review all  [w] focused pass (~1m 30s)  [m/i] move  [x] quit"
        );
        assert_eq!(
            scope_selector_hint_text(
                &keybinds,
                PassDefaults {
                    pass: ReviewPass::Focused,
                    budget,
                }
            ),
            "[Enter] focused pass (~1m 30s)  [m/i] move  [x] quit"
        );
    }

    #[test]
    fn scope_selector_status_from_summary_distinguishes_pending_reviewed_and_empty() {
        let pending_summary = ReviewSummary {
            files: vec![UnreviewedFile {
                path: RepoPath::new("src/lib.rs").unwrap(),
                language: Language::Rust,
                blocks: vec![
                    UnreviewedBlock::content(test_block(
                        "fn alpha() {}".to_string(),
                        BlockKind::Function,
                        1,
                        2,
                    )),
                    UnreviewedBlock::content(test_block(
                        "fn beta() {}".to_string(),
                        BlockKind::Function,
                        3,
                        4,
                    )),
                ],
            }],
            total_blocks: 5,
            diagnostics: Vec::new(),
        };
        assert_eq!(
            ScopeSelectorStatus::from_summary(&pending_summary),
            ScopeSelectorStatus::Pending {
                remaining_blocks: 2,
                total_blocks: 5,
            }
        );

        let reviewed_summary = ReviewSummary {
            files: Vec::new(),
            total_blocks: 3,
            diagnostics: Vec::new(),
        };
        let reviewed_status = ScopeSelectorStatus::from_summary(&reviewed_summary);
        assert_eq!(
            reviewed_status,
            ScopeSelectorStatus::Reviewed { total_blocks: 3 }
        );
        assert_eq!(reviewed_status.label(), "[reviewed]");

        let empty_summary = ReviewSummary {
            files: Vec::new(),
            total_blocks: 0,
            diagnostics: Vec::new(),
        };
        assert_eq!(
            ScopeSelectorStatus::from_summary(&empty_summary),
            ScopeSelectorStatus::Empty
        );
    }

    #[test]
    fn format_scope_selector_option_text_right_aligns_status_and_preserves_it_when_narrow() {
        let wide = format_scope_selector_option_text("> ", "All files", "[reviewed]", 28);
        assert_eq!(UnicodeWidthStr::width(wide.as_str()), 28);
        assert!(
            wide.starts_with("> All files"),
            "unexpected wide row: {wide:?}"
        );
        assert!(
            wide.ends_with("[reviewed]"),
            "unexpected wide row: {wide:?}"
        );

        let narrow = format_scope_selector_option_text(
            "> ",
            "An extremely long review scope label",
            "[4/9 left]",
            18,
        );
        assert_eq!(UnicodeWidthStr::width(narrow.as_str()), 18);
        assert!(
            narrow.ends_with("[4/9 left]"),
            "unexpected narrow row: {narrow:?}"
        );
        assert!(narrow.starts_with(">"), "unexpected narrow row: {narrow:?}");
    }

    #[test]
    fn visible_scope_selector_option_range_keeps_clamped_selection_visible() {
        for option_count in 0..12 {
            for selected in 0..14 {
                for max_visible_options in 0..8 {
                    let range = visible_scope_selector_option_range(
                        option_count,
                        selected,
                        max_visible_options,
                    );

                    if option_count == 0 || max_visible_options == 0 {
                        assert_eq!(range, 0..0);
                        continue;
                    }

                    let clamped_selected = selected.min(option_count - 1);
                    assert!(range.start <= clamped_selected, "range: {range:?}");
                    assert!(clamped_selected < range.end, "range: {range:?}");
                    assert!(range.end <= option_count, "range: {range:?}");
                    assert_eq!(range.len(), option_count.min(max_visible_options));
                }
            }
        }
    }

    #[test]
    fn scope_selector_render_keeps_selected_option_visible_when_options_overflow() {
        let options = (0..10)
            .map(|index| ScopeSelectorOption {
                label: format!("Commit {index:02}"),
                scope: ScopePreset::Commit {
                    id: format!("{index:07}"),
                    summary: format!("Commit {index:02}"),
                },
                status: ScopeSelectorStatus::Deferred,
                status_check: ScopeStatusCheck::NotNeeded,
            })
            .collect::<Vec<_>>();
        let mut selector = ScopeSelector::new(options);
        selector.selected = 9;

        let mut terminal = Terminal::new(TestBackend::new(80, 20))
            .unwrap_or_else(|error| panic!("failed to build test terminal: {error}"));
        let mut visible = 0..0;
        terminal
            .draw(|frame| {
                visible = render_scope_selector(
                    frame,
                    &selector,
                    &TuiKeybindsConfig::default(),
                    PassDefaults::resolve(&TuiConfig::default(), None, None),
                );
            })
            .unwrap_or_else(|error| panic!("failed to render scope selector: {error}"));
        assert!(visible.contains(&9), "visible rows: {visible:?}");
        assert!(!visible.contains(&0), "visible rows: {visible:?}");

        let buffer = terminal.backend().buffer();
        let width = usize::from(buffer.area.width);
        let screen = buffer
            .content()
            .chunks(width)
            .map(|row| row.iter().map(|cell| cell.symbol()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n");

        assert!(
            screen.contains("> Commit 09"),
            "expected selected overflowing option to stay visible:\n{screen}"
        );
    }

    #[test]
    fn select_loaded_scope_reopens_selector_after_load_failure() {
        let mut received_failures = Vec::new();
        let mut selections = vec![
            ScopeSelection::Selected {
                scope: ScopePreset::MainDiff,
                pass: ReviewPass::Full,
            },
            ScopeSelection::Selected {
                scope: ScopePreset::All,
                pass: ReviewPass::Focused,
            },
        ]
        .into_iter();

        let loaded = select_loaded_scope(
            |failure| {
                received_failures.push(failure);

                Ok(selections
                    .next()
                    .unwrap_or_else(|| panic!("selector reopened too often")))
            },
            |scope, pass| match scope {
                ScopePreset::MainDiff => Err(anyhow::anyhow!("no main branch\nfound")),
                _ => Ok((scope.clone(), pass, "all files review")),
            },
        )
        .unwrap_or_else(|error| panic!("a failed scope load must not end the session: {error}"));

        assert_eq!(
            loaded,
            Some((ScopePreset::All, ReviewPass::Focused, "all files review"))
        );
        assert_eq!(
            received_failures,
            vec![
                None,
                Some(ScopeLoadFailure {
                    scope: ScopePreset::MainDiff,
                    message: format!(
                        "{} unavailable: no main branch found",
                        ScopePreset::MainDiff.label()
                    ),
                }),
            ]
        );
    }

    #[test]
    fn scope_selector_shows_load_failure_and_reselects_failed_scope() {
        let options = [ScopePreset::All, ScopePreset::MainDiff]
            .into_iter()
            .map(|scope| ScopeSelectorOption {
                label: scope.label(),
                scope,
                status: ScopeSelectorStatus::Unavailable,
                status_check: ScopeStatusCheck::NotNeeded,
            })
            .collect::<Vec<_>>();
        let mut selector = ScopeSelector::new(options);
        selector.selected = 0;
        let selector = selector.with_load_failure(Some(ScopeLoadFailure {
            scope: ScopePreset::MainDiff,
            message: "Diff vs main unavailable: no main branch".to_string(),
        }));

        assert_eq!(selector.selected_scope(), Some(ScopePreset::MainDiff));
        let mut terminal = Terminal::new(TestBackend::new(100, 20))
            .unwrap_or_else(|error| panic!("failed to build test terminal: {error}"));
        terminal
            .draw(|frame| {
                render_scope_selector(
                    frame,
                    &selector,
                    &TuiKeybindsConfig::default(),
                    PassDefaults::resolve(&TuiConfig::default(), None, None),
                );
            })
            .unwrap_or_else(|error| panic!("failed to render scope selector: {error}"));
        let buffer = terminal.backend().buffer();
        let screen = buffer
            .content()
            .chunks(usize::from(buffer.area.width))
            .map(|row| row.iter().map(|cell| cell.symbol()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            screen.contains("Diff vs main unavailable: no main branch"),
            "expected the load failure on the selector:\n{screen}"
        );
    }

    #[test]
    fn load_scope_selector_with_populates_statuses_and_handles_lookup_failures() {
        let options = vec![
            ScopeOption {
                label: "All files".to_string(),
                scope: ScopePreset::All,
            },
            ScopeOption {
                label: "Diff vs main".to_string(),
                scope: ScopePreset::MainDiff,
            },
            ScopeOption {
                label: "Commit abc1234".to_string(),
                scope: ScopePreset::Commit {
                    id: "abc1234".to_string(),
                    summary: "Update".to_string(),
                },
            },
        ];

        let selector = load_scope_selector_with(
            options,
            &BlockFilters::default(),
            &ScanOptions::default(),
            |scope, _, _| match scope {
                ScopePreset::All => Ok(ReviewSummary {
                    files: Vec::new(),
                    total_blocks: 3,
                    diagnostics: Vec::new(),
                }),
                ScopePreset::MainDiff => Ok(ReviewSummary {
                    files: Vec::new(),
                    total_blocks: 0,
                    diagnostics: Vec::new(),
                }),
                ScopePreset::Commit { .. } => Err(anyhow::anyhow!("lookup failed")),
                ScopePreset::DirtyWorktree | ScopePreset::RevisionRange { .. } => {
                    panic!("unexpected test scope")
                }
            },
        )
        .unwrap_or_else(|error| panic!("expected selector with statuses: {error}"));

        assert_eq!(
            selector.options[0].status,
            ScopeSelectorStatus::Reviewed { total_blocks: 3 }
        );
        assert_eq!(selector.options[1].status, ScopeSelectorStatus::Empty);
        assert_eq!(selector.options[2].status, ScopeSelectorStatus::Unavailable);
    }

    #[test]
    fn scope_selector_status_label_includes_checking_and_deferred_markers() {
        assert_eq!(ScopeSelectorStatus::Checking.label(), "[checking...]");
        assert_eq!(ScopeSelectorStatus::Deferred.label(), "[select to scan]");
    }

    #[test]
    fn scope_selector_defaults_to_main_diff_when_available() {
        let selector = ScopeSelector::new(vec![
            ScopeSelectorOption {
                label: "All files".to_string(),
                scope: ScopePreset::All,
                status: ScopeSelectorStatus::Deferred,
                status_check: ScopeStatusCheck::NotNeeded,
            },
            ScopeSelectorOption {
                label: "Diff vs main".to_string(),
                scope: ScopePreset::MainDiff,
                status: ScopeSelectorStatus::Checking,
                status_check: ScopeStatusCheck::NotNeeded,
            },
        ]);

        assert_eq!(selector.selected, 1);
        assert_eq!(selector.selected_scope(), Some(ScopePreset::MainDiff));
    }

    fn commit_scope(id: &str) -> ScopeOption {
        ScopeOption {
            label: format!("Commit {id}"),
            scope: ScopePreset::Commit {
                id: id.to_string(),
                summary: "Update".to_string(),
            },
        }
    }

    fn status_cache(
        path: PathBuf,
        entries: Vec<(String, ScopeSelectorStatus)>,
        fresh: bool,
    ) -> ReviewCoverageStatusCacheStore {
        let entries = entries.into_iter().collect::<HashMap<_, _>>();
        let (entries, stale_entries) = if fresh {
            (entries, HashMap::new())
        } else {
            (HashMap::new(), entries)
        };

        ReviewCoverageStatusCacheStore {
            storage: ReviewCoverageStatusCacheStorage::JsonFile {
                path,
                fingerprint: ReviewDatabaseFingerprint::default(),
            },
            entries,
            entry_updated_unix_ms: HashMap::new(),
            stale_entries,
            dirty: false,
        }
    }

    fn unused_status_loader(_: ScopePreset) -> ScopeSelectorStatus {
        panic!("status loader should not run")
    }

    fn commit_status_cache_key(filters: &BlockFilters, scan_options: &ScanOptions) -> String {
        review_coverage_status_cache_key(
            &commit_scope("abc1234").scope,
            filters,
            scan_options,
            None,
        )
    }

    #[test]
    fn status_cache_key_does_not_depend_on_filter_kind_set_order() {
        let only = [BlockKind::Function, BlockKind::Struct, BlockKind::Enum];
        let exclude = [BlockKind::Comment, BlockKind::Import, BlockKind::Gap];
        let scan_options = ScanOptions::default();
        let expected =
            commit_status_cache_key(&BlockFilters::from_lists(&only, &exclude), &scan_options);

        // Every `HashSet` gets its own random iteration order, so many
        // instances built in both orders cover any order-dependent key.
        for round in 0..32 {
            let mut only = only;
            let mut exclude = exclude;

            if round % 2 == 1 {
                only.reverse();
                exclude.reverse();
            }

            let filters = BlockFilters::from_lists(&only, &exclude);
            assert_eq!(commit_status_cache_key(&filters, &scan_options), expected);
        }
    }

    #[test]
    fn status_cache_key_changes_only_with_result_affecting_inputs() {
        let filters = BlockFilters::from_lists(&[BlockKind::Function], &[BlockKind::Comment]);
        let scan_options = ScanOptions::default();
        let base = commit_status_cache_key(&filters, &scan_options);

        let changed_filters = [
            BlockFilters::from_lists(&[BlockKind::Struct], &[BlockKind::Comment]),
            BlockFilters::from_lists(&[BlockKind::Function], &[BlockKind::Import]),
            BlockFilters::from_lists(&[], &[BlockKind::Comment]),
        ];

        for changed in &changed_filters {
            assert_ne!(commit_status_cache_key(changed, &scan_options), base);
        }

        let changed_scan_options = [
            ScanOptions {
                ignore_names: vec!["vendor".to_string()],
                ..ScanOptions::default()
            },
            ScanOptions {
                ignore_globs: vec!["*.lock".to_string()],
                ..ScanOptions::default()
            },
            ScanOptions {
                ignore_path_prefixes: vec![RepoPath::new("generated").unwrap()],
                ..ScanOptions::default()
            },
        ];

        for changed in &changed_scan_options {
            assert_ne!(commit_status_cache_key(&filters, changed), base);
        }

        let cache_only_scan_options = [
            ScanOptions {
                cache_mode: crate::scanner::ScanCacheMode::Disabled,
                ..ScanOptions::default()
            },
            ScanOptions {
                cache_dir: Some(PathBuf::from("/tmp/trueflow-scan-cache")),
                ..ScanOptions::default()
            },
            ScanOptions {
                cache_storage: crate::scanner::ScanCacheStorage::Turso {
                    db_path: PathBuf::from("/tmp/trueflow-scan-cache.db"),
                },
                ..ScanOptions::default()
            },
        ];

        for unchanged in &cache_only_scan_options {
            assert_eq!(commit_status_cache_key(&filters, unchanged), base);
        }
    }

    #[test]
    fn selector_option_uses_fresh_cached_commit_statuses_without_rechecking() {
        let key_context = ScopeStatusKeyContext {
            workdir_prefix: Some("src".to_string()),
            ..ScopeStatusKeyContext::default()
        };
        let commit = commit_scope("abc1234");
        let cache_key = review_coverage_status_cache_key(
            &commit.scope,
            &key_context.filters,
            &key_context.scan_options,
            Some("src"),
        );
        let poller = ScopeSelectorStatusPoller::new(
            key_context,
            Some(status_cache(
                PathBuf::from("/tmp/review_coverage_status.json"),
                vec![(cache_key, ScopeSelectorStatus::Reviewed { total_blocks: 7 })],
                true,
            )),
            unused_status_loader,
        );

        let all = poller.selector_option(ScopeOption {
            label: "All files".to_string(),
            scope: ScopePreset::All,
        });
        let commit = poller.selector_option(commit);

        assert_eq!(all.status, ScopeSelectorStatus::Deferred);
        assert_eq!(all.status_check, ScopeStatusCheck::NotNeeded);
        assert_eq!(
            commit.status,
            ScopeSelectorStatus::Reviewed { total_blocks: 7 }
        );
        assert_eq!(commit.status_check, ScopeStatusCheck::NotNeeded);
    }

    #[test]
    fn selector_option_seeds_stale_volatile_or_missing_cache_but_still_rechecks() {
        let key_context = ScopeStatusKeyContext::default();
        let commit = commit_scope("abc1234");
        let main_diff = ScopeOption {
            label: "Diff vs main".to_string(),
            scope: ScopePreset::MainDiff,
        };
        let key = |scope: &ScopePreset| {
            review_coverage_status_cache_key(
                scope,
                &key_context.filters,
                &key_context.scan_options,
                None,
            )
        };
        let entries = vec![
            (
                key(&commit.scope),
                ScopeSelectorStatus::Reviewed { total_blocks: 7 },
            ),
            (key(&main_diff.scope), ScopeSelectorStatus::Empty),
        ];
        let cache_path = PathBuf::from("/tmp/review_coverage_status.json");

        let stale = ScopeSelectorStatusPoller::new(
            key_context.clone(),
            Some(status_cache(cache_path.clone(), entries.clone(), false)),
            unused_status_loader,
        );
        let stale_commit = stale.selector_option(commit.clone());
        assert_eq!(
            stale_commit.status,
            ScopeSelectorStatus::Reviewed { total_blocks: 7 }
        );
        assert!(matches!(
            stale_commit.status_check,
            ScopeStatusCheck::Needed { .. }
        ));

        let fresh = ScopeSelectorStatusPoller::new(
            key_context.clone(),
            Some(status_cache(cache_path, entries, true)),
            unused_status_loader,
        );
        let main_diff = fresh.selector_option(main_diff);
        assert_eq!(main_diff.status, ScopeSelectorStatus::Empty);
        assert!(matches!(
            main_diff.status_check,
            ScopeStatusCheck::Needed { .. }
        ));

        let uncached = ScopeSelectorStatusPoller::new(key_context, None, unused_status_loader);
        let uncached_commit = uncached.selector_option(commit);
        assert_eq!(uncached_commit.status, ScopeSelectorStatus::Checking);
        assert!(matches!(
            uncached_commit.status_check,
            ScopeStatusCheck::Needed { .. }
        ));
    }

    #[test]
    fn scope_selector_status_poller_checks_visible_row_and_writes_cache_entry() {
        let cache_dir = temp_test_dir("scope_selector_status_cache");
        fs::create_dir_all(&cache_dir)
            .unwrap_or_else(|error| panic!("failed to create cache dir {cache_dir:?}: {error}"));
        let cache_path = cache_dir.join("review_coverage_status.json");
        let mut poller = ScopeSelectorStatusPoller::new(
            ScopeStatusKeyContext::default(),
            Some(status_cache(cache_path.clone(), Vec::new(), true)),
            |_| ScopeSelectorStatus::Reviewed { total_blocks: 3 },
        );
        let option = poller.selector_option(commit_scope("abc1234"));

        let ScopeStatusCheck::Needed { cache_key } = option.status_check.clone() else {
            panic!("uncached commit should need a check");
        };

        let mut selector = ScopeSelector::new(vec![option]);

        poller.sync_visible(&mut selector, 0..1);
        assert!(poller.has_pending_jobs());
        assert!(poller.wait_for_update(&mut selector, Duration::from_secs(5)));

        assert!(!poller.has_pending_jobs());
        assert_eq!(
            selector.options[0].status,
            ScopeSelectorStatus::Reviewed { total_blocks: 3 }
        );
        assert_eq!(
            selector.options[0].status_check,
            ScopeStatusCheck::NotNeeded
        );
        let cache_contents = fs::read_to_string(&cache_path)
            .unwrap_or_else(|error| panic!("failed to read cache file {cache_path:?}: {error}"));
        let cache_file: ReviewCoverageStatusCacheFile = serde_json::from_str(&cache_contents)
            .unwrap_or_else(|error| panic!("failed to parse cache json: {error}"));
        assert_eq!(
            cache_file.entries.get(&cache_key),
            Some(&ScopeSelectorStatus::Reviewed { total_blocks: 3 })
        );
        assert!(cache_file.entry_updated_unix_ms.contains_key(&cache_key));
    }

    #[test]
    fn scope_selector_status_poller_reports_unavailable_when_status_loader_panics() {
        let mut poller =
            ScopeSelectorStatusPoller::new(ScopeStatusKeyContext::default(), None, |_| {
                panic!("simulated diff status panic");
            });
        let mut selector = ScopeSelector::new(vec![poller.selector_option(ScopeOption {
            label: "Diff vs main".to_string(),
            scope: ScopePreset::MainDiff,
        })]);

        poller.sync_visible(&mut selector, 0..1);
        let changed = poller.wait_for_update(&mut selector, Duration::from_secs(5));

        assert!(changed, "expected panic to produce status update");
        assert!(!poller.has_pending_jobs());
        assert_eq!(selector.options[0].status, ScopeSelectorStatus::Unavailable);
    }

    /// Records which commits a status loader checked and blocks on `commit-0`
    /// until released, so tests control what is in flight versus still queued.
    struct BlockingStatusLoader {
        started: Arc<Mutex<Vec<String>>>,
        first_started: Arc<TestSignal>,
        release_first: Arc<TestSignal>,
    }

    impl BlockingStatusLoader {
        fn new() -> Self {
            Self {
                started: Arc::new(Mutex::new(Vec::new())),
                first_started: Arc::new(TestSignal::new()),
                release_first: Arc::new(TestSignal::new()),
            }
        }

        fn loader(&self) -> impl Fn(ScopePreset) -> ScopeSelectorStatus + Send + Sync + 'static {
            let started = Arc::clone(&self.started);
            let first_started = Arc::clone(&self.first_started);
            let release_first = Arc::clone(&self.release_first);

            move |scope| {
                let ScopePreset::Commit { id, .. } = scope else {
                    panic!("unexpected scope");
                };

                started
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .push(id.clone());

                if id == "commit-0" {
                    first_started.notify();
                    release_first.wait(Duration::from_secs(5), "first-job release");
                }

                ScopeSelectorStatus::Reviewed { total_blocks: 1 }
            }
        }

        fn started(&self) -> Vec<String> {
            self.started
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone()
        }
    }

    fn wait_for_all_status_updates(
        poller: &mut ScopeSelectorStatusPoller,
        selector: &mut ScopeSelector,
    ) {
        let deadline = Instant::now() + Duration::from_secs(5);

        while poller.has_pending_jobs() {
            assert!(
                Instant::now() < deadline,
                "timed out waiting for status updates"
            );
            poller.wait_for_update(selector, Duration::from_millis(50));
        }
    }

    #[test]
    fn scope_selector_status_poller_only_checks_rows_while_they_are_visible() {
        let loader = BlockingStatusLoader::new();
        let mut poller =
            ScopeSelectorStatusPoller::new(ScopeStatusKeyContext::default(), None, loader.loader());
        let options = (0..4)
            .map(|index| poller.selector_option(commit_scope(&format!("commit-{index}"))))
            .collect();
        let mut selector = ScopeSelector::new(options);

        poller.sync_visible(&mut selector, 0..3);
        loader
            .first_started
            .wait(Duration::from_secs(5), "first job to start");
        assert!(
            matches!(
                selector.options[3].status_check,
                ScopeStatusCheck::Needed { .. }
            ),
            "off-screen rows are never queued"
        );

        // Row 1 scrolls away before a worker reaches it; row 2 stays on screen.
        poller.sync_visible(&mut selector, 2..3);
        assert!(matches!(
            selector.options[1].status_check,
            ScopeStatusCheck::Needed { .. }
        ));
        loader.release_first.notify();
        wait_for_all_status_updates(&mut poller, &mut selector);

        assert_eq!(loader.started(), ["commit-0", "commit-2"]);
        assert_eq!(selector.options[1].status, ScopeSelectorStatus::Checking);
        assert_eq!(
            selector.options[2].status,
            ScopeSelectorStatus::Reviewed { total_blocks: 1 }
        );

        // The worker retired once the queue drained; scrolling back starts a
        // new one.
        poller.sync_visible(&mut selector, 1..2);
        wait_for_all_status_updates(&mut poller, &mut selector);
        assert_eq!(loader.started(), ["commit-0", "commit-2", "commit-1"]);
        assert_eq!(
            selector.options[1].status,
            ScopeSelectorStatus::Reviewed { total_blocks: 1 }
        );
    }

    #[test]
    fn scope_selector_status_poller_bounds_background_checkers_and_cancels_queued_jobs() {
        let loader = BlockingStatusLoader::new();
        let mut poller =
            ScopeSelectorStatusPoller::new(ScopeStatusKeyContext::default(), None, loader.loader());
        let options = (0..3)
            .map(|index| poller.selector_option(commit_scope(&format!("commit-{index}"))))
            .collect();
        let mut selector = ScopeSelector::new(options);

        poller.sync_visible(&mut selector, 0..3);
        loader
            .first_started
            .wait(Duration::from_secs(5), "first job to start");
        assert_eq!(loader.started(), ["commit-0"]);

        drop(poller);
        loader.release_first.notify();
        // Give a wrongly surviving worker time to pick up the queued jobs.
        thread::sleep(Duration::from_millis(100));

        assert_eq!(loader.started(), ["commit-0"]);
    }

    #[test]
    fn stale_cache_record_flushes_current_review_database_fingerprint_even_when_status_matches() {
        let cache_dir = temp_test_dir("scope_selector_status_cache_stale_flush");
        fs::create_dir_all(&cache_dir)
            .unwrap_or_else(|error| panic!("failed to create cache dir {cache_dir:?}: {error}"));
        let cache_path = cache_dir.join("review_coverage_status.json");
        let fingerprint = ReviewDatabaseFingerprint {
            size_bytes: 42,
            modified_unix_ms: 1234,
        };
        let mut cache = ReviewCoverageStatusCacheStore {
            storage: ReviewCoverageStatusCacheStorage::JsonFile {
                path: cache_path.clone(),
                fingerprint,
            },
            entries: HashMap::new(),
            entry_updated_unix_ms: HashMap::new(),
            stale_entries: HashMap::from([(
                "commit:abc1234".to_string(),
                ScopeSelectorStatus::Reviewed { total_blocks: 3 },
            )]),
            dirty: false,
        };

        cache.record(
            "commit:abc1234",
            ScopeSelectorStatus::Reviewed { total_blocks: 3 },
        );
        cache.flush();

        let cache_contents = fs::read_to_string(&cache_path)
            .unwrap_or_else(|error| panic!("failed to read cache file {cache_path:?}: {error}"));
        let cache_file: ReviewCoverageStatusCacheFile = serde_json::from_str(&cache_contents)
            .unwrap_or_else(|error| panic!("failed to parse cache json: {error}"));
        assert_eq!(cache_file.review_db_fingerprint, fingerprint);
    }

    #[test]
    fn stale_cache_entries_are_not_promoted_to_current_by_an_unrelated_record() {
        let cache_dir = temp_test_dir("scope_selector_status_cache_stale_promotion");
        fs::create_dir_all(&cache_dir)
            .unwrap_or_else(|error| panic!("failed to create cache dir {cache_dir:?}: {error}"));
        let cache_path = cache_dir.join("review_coverage_status.json");
        let old_fingerprint = ReviewDatabaseFingerprint {
            size_bytes: 1,
            modified_unix_ms: 1,
        };
        let current_fingerprint = ReviewDatabaseFingerprint {
            size_bytes: 2,
            modified_unix_ms: 2,
        };
        let key_context = ScopeStatusKeyContext::default();
        let key = |scope: &ScopePreset| {
            review_coverage_status_cache_key(
                scope,
                &key_context.filters,
                &key_context.scan_options,
                None,
            )
        };
        let rechecked = commit_scope("aaaaaaa");
        let unchecked = commit_scope("bbbbbbb");
        let stale_file = ReviewCoverageStatusCacheFile {
            format_version: REVIEW_COVERAGE_STATUS_CACHE_FORMAT_VERSION,
            review_db_fingerprint: old_fingerprint,
            entries: HashMap::from([
                (
                    key(&rechecked.scope),
                    ScopeSelectorStatus::Reviewed { total_blocks: 1 },
                ),
                (
                    key(&unchecked.scope),
                    ScopeSelectorStatus::Reviewed { total_blocks: 9 },
                ),
            ]),
            entry_updated_unix_ms: HashMap::new(),
        };
        fs::write(&cache_path, serde_json::to_string(&stale_file).unwrap())
            .unwrap_or_else(|error| panic!("failed to write stale cache file: {error}"));

        // First launch after the review database changed re-checks one commit
        // only.
        let mut first_launch =
            ReviewCoverageStatusCacheStore::open(cache_path.clone(), current_fingerprint);
        first_launch.record(
            &key(&rechecked.scope),
            ScopeSelectorStatus::Pending {
                remaining_blocks: 1,
                total_blocks: 1,
            },
        );
        first_launch.flush();

        let second_launch = ScopeSelectorStatusPoller::new(
            key_context.clone(),
            Some(ReviewCoverageStatusCacheStore::open(
                cache_path,
                current_fingerprint,
            )),
            unused_status_loader,
        );
        let rechecked = second_launch.selector_option(rechecked);
        let unchecked = second_launch.selector_option(unchecked);

        assert_eq!(
            rechecked.status,
            ScopeSelectorStatus::Pending {
                remaining_blocks: 1,
                total_blocks: 1,
            }
        );
        assert_eq!(rechecked.status_check, ScopeStatusCheck::NotNeeded);
        assert!(
            matches!(unchecked.status_check, ScopeStatusCheck::Needed { .. }),
            "a status computed against an older review database must be re-checked: {unchecked:?}"
        );
    }

    #[test]
    fn fresh_cache_record_flushes_refreshed_timestamp_when_status_matches() {
        let cache_dir = temp_test_dir("scope_selector_status_cache_fresh_refresh");
        fs::create_dir_all(&cache_dir)
            .unwrap_or_else(|error| panic!("failed to create cache dir {cache_dir:?}: {error}"));
        let cache_path = cache_dir.join("review_coverage_status.json");
        let fingerprint = ReviewDatabaseFingerprint {
            size_bytes: 42,
            modified_unix_ms: 1234,
        };
        let mut cache = ReviewCoverageStatusCacheStore {
            storage: ReviewCoverageStatusCacheStorage::JsonFile {
                path: cache_path.clone(),
                fingerprint,
            },
            entries: HashMap::from([(
                "commit:abc1234".to_string(),
                ScopeSelectorStatus::Reviewed { total_blocks: 3 },
            )]),
            entry_updated_unix_ms: HashMap::from([("commit:abc1234".to_string(), 1)]),
            stale_entries: HashMap::new(),
            dirty: false,
        };

        cache.record(
            "commit:abc1234",
            ScopeSelectorStatus::Reviewed { total_blocks: 3 },
        );
        cache.flush();

        let cache_contents = fs::read_to_string(&cache_path)
            .unwrap_or_else(|error| panic!("failed to read cache file {cache_path:?}: {error}"));
        let cache_file: ReviewCoverageStatusCacheFile = serde_json::from_str(&cache_contents)
            .unwrap_or_else(|error| panic!("failed to parse cache json: {error}"));
        let refreshed = cache_file
            .entry_updated_unix_ms
            .get("commit:abc1234")
            .copied()
            .unwrap_or_else(|| panic!("expected refreshed timestamp"));
        assert!(refreshed > 1);
    }

    #[test]
    fn review_coverage_status_cache_store_prunes_oldest_entries_when_over_bound() {
        let mut store = ReviewCoverageStatusCacheStore {
            storage: ReviewCoverageStatusCacheStorage::JsonFile {
                path: PathBuf::from("/tmp/review_coverage_status.json"),
                fingerprint: ReviewDatabaseFingerprint::default(),
            },
            entries: HashMap::new(),
            entry_updated_unix_ms: HashMap::new(),
            stale_entries: HashMap::new(),
            dirty: false,
        };

        for index in 0..(REVIEW_COVERAGE_STATUS_CACHE_MAX_ENTRIES + 2) {
            let key = format!("commit:{index:03}");
            store.entries.insert(
                key.clone(),
                ScopeSelectorStatus::Reviewed {
                    total_blocks: index,
                },
            );
            store
                .entry_updated_unix_ms
                .insert(key, u64::try_from(index).unwrap_or(u64::MAX));
        }

        assert!(store.prune_to_bound());
        assert_eq!(
            store.entries.len(),
            REVIEW_COVERAGE_STATUS_CACHE_MAX_ENTRIES
        );
        assert!(!store.entries.contains_key("commit:000"));
        assert!(!store.entries.contains_key("commit:001"));
        assert!(store.entries.contains_key("commit:002"));
        assert!(!store.entry_updated_unix_ms.contains_key("commit:000"));
        assert!(!store.entry_updated_unix_ms.contains_key("commit:001"));
    }

    #[test]
    fn load_review_coverage_status_cache_file_defaults_missing_entry_timestamps() {
        let cache_dir = temp_test_dir("scope_selector_status_cache_legacy");
        fs::create_dir_all(&cache_dir)
            .unwrap_or_else(|error| panic!("failed to create cache dir {cache_dir:?}: {error}"));
        let cache_path = cache_dir.join("review_coverage_status.json");
        let legacy = serde_json::json!({
            "format_version": REVIEW_COVERAGE_STATUS_CACHE_FORMAT_VERSION,
            "review_db_fingerprint": {
                "size_bytes": 42,
                "modified_unix_ms": 1234
            },
            "entries": {
                "commit:abc1234": {
                    "Reviewed": {
                        "total_blocks": 3
                    }
                }
            }
        });
        fs::write(
            &cache_path,
            format!("{}\n", serde_json::to_string_pretty(&legacy).unwrap()),
        )
        .unwrap_or_else(|error| panic!("failed to write legacy cache file: {error}"));

        let cache = load_review_coverage_status_cache_file(
            &cache_path,
            ReviewDatabaseFingerprint {
                size_bytes: 42,
                modified_unix_ms: 1234,
            },
        )
        .unwrap_or_else(|| panic!("expected legacy cache file to load"));

        assert_eq!(
            cache.entries.get("commit:abc1234"),
            Some(&ScopeSelectorStatus::Reviewed { total_blocks: 3 })
        );
    }

    #[test]
    fn turso_coverage_status_cache_invalidates_when_review_records_change() {
        use crate::store::{
            BlockState, Identity, Record, RepoRef, ResolvedStoreSettings, ReviewCheck, ReviewStore,
            ReviewTargetRef, StoreBackendKind, Verdict,
        };

        let root = temp_test_dir("turso_coverage_status_cache");
        fs::create_dir_all(&root).unwrap_or_else(|error| panic!("create root: {error}"));
        let store = FileStore::for_root_with_settings(
            root.clone(),
            &ResolvedStoreSettings {
                backend: StoreBackendKind::Turso,
                path: None,
            },
        )
        .unwrap_or_else(|error| panic!("open turso store: {error}"));

        let mut cache = ReviewCoverageStatusCacheStore::open_for_store(&store)
            .unwrap_or_else(|error| panic!("open coverage cache: {error}"));
        cache.record(
            "commit:abc",
            ScopeSelectorStatus::Reviewed { total_blocks: 4 },
        );
        cache.flush();

        assert!(
            !store
                .trueflow_dir()
                .join(REVIEW_COVERAGE_STATUS_CACHE_FILE)
                .exists(),
            "TursoDB backend must not write review_coverage_status.json sidecar"
        );

        let reloaded = ReviewCoverageStatusCacheStore::open_for_store(&store)
            .unwrap_or_else(|error| panic!("reload coverage cache: {error}"));
        assert_eq!(
            reloaded.cached_status("commit:abc"),
            Some(CachedScopeStatus::Current(ScopeSelectorStatus::Reviewed {
                total_blocks: 4,
            }))
        );

        let rec = Record::new(
            ReviewTargetRef::Block {
                hash: TreeHash::new("h1"),
            },
            ReviewCheck::review(),
            Verdict::Approved,
            Identity::Email {
                email: "dev@example.com".to_string(),
            },
            RepoRef::Unknown,
            BlockState::Unknown,
        );
        store
            .append(&rec)
            .unwrap_or_else(|error| panic!("append record: {error}"));

        let invalidated = ReviewCoverageStatusCacheStore::open_for_store(&store)
            .unwrap_or_else(|error| panic!("reload after mutation: {error}"));
        assert_eq!(
            invalidated.cached_status("commit:abc"),
            Some(CachedScopeStatus::Stale(ScopeSelectorStatus::Reviewed {
                total_blocks: 4,
            }))
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn build_action_lines_use_root_spatial_navigation_labels() {
        let keybinds = crate::config::TuiKeybindsConfig {
            scroll_up: 'i',
            scroll_down: 'm',
            prev: 'j',
            next: 'l',
            parent: 'u',
            child: 'o',
            approve: 'y',
            note: 'e',
            toggle_view: 'v',
            speed_read: 's',
            root: 'z',
            recap_done: 'd',
            focused_pass: 'w',
            quit: 'x',
        };
        let palette = UiPalette::default();
        let lines = build_action_lines(80, UiMode::Navigation, &keybinds, &palette);
        let rendered = lines.iter().map(Line::to_string).collect::<Vec<_>>();
        let joined = rendered.join(" ");

        assert_eq!(lines.len(), 1);
        assert!(joined.contains("[m/i]move"));
        assert!(joined.contains("[l/o/Enter]open"));
        assert!(joined.contains("[j/u]back"));
        assert!(!joined.contains('↓'));
        assert!(!joined.contains('↑'));
        assert!(!joined.contains('←'));
        assert!(!joined.contains('→'));
        assert!(joined.contains("[y]approve"));
        assert!(joined.contains("[e]note"));
        assert!(joined.contains("[x]quit"));
        assert!(!joined.contains("prev/next"));
        assert!(!joined.contains("line-scroll"));
        assert!(!joined.contains("root"));
    }

    #[test]
    fn build_action_lines_for_review_nodes_use_mode_label_and_configured_keys() {
        let keybinds = crate::config::TuiKeybindsConfig::default();
        let palette = UiPalette::default();
        let lines = build_action_lines(120, UiMode::DiffReview, &keybinds, &palette);
        let rendered = lines.iter().map(Line::to_string).collect::<Vec<_>>();
        let joined = rendered.join(" ");

        assert_eq!(lines.len(), 1);
        assert!(!joined.contains("[r]speed"));
        assert!(joined.contains("[a]pprove"));
        assert!(joined.contains("[c]omment"));
        assert!(joined.contains("[m]ode"));
        assert!(joined.contains("[P]arent"));
        assert!(joined.contains("[C]hild"));
        assert!(joined.contains("[Space]advance"));
        assert!(joined.contains("[PgUp/PgDown]"));
        assert!(joined.contains("[h]prev"));
        assert!(joined.contains("[l]next"));
        assert!(joined.contains("[j]down"));
        assert!(joined.contains("[k]up"));
        assert!(joined.contains("[q]uit"));
        assert!(!joined.contains("[m]source"));
        assert!(!joined.contains("[m]diff"));
        assert!(!joined.contains('↓'));
        assert!(!joined.contains('↑'));
        assert!(!joined.contains('←'));
        assert!(!joined.contains('→'));
        assert!(!joined.contains("line-scroll"));
        assert!(!joined.contains("page-scroll"));
        assert!(!joined.contains("speed-read"));
        assert!(!joined.contains("root"));
        assert!(!joined.contains("[c]comment"));
        assert!(!joined.contains("[q]quit"));

        assert_phrase_order(
            &joined,
            &[
                "[a]pprove",
                "[c]omment",
                "[m]ode",
                "[P]arent",
                "[C]hild",
                "[Space]advance",
                "[PgUp/PgDown]",
                "[h]prev",
                "[l]next",
                "[j]down",
                "[k]up",
                "[q]uit",
            ],
        );
        assert!(
            joined.ends_with("[q]uit"),
            "expected quit to be last: {joined}"
        );
    }

    #[test]
    fn build_action_lines_for_source_review_use_mode_toggle_label() {
        let keybinds = crate::config::TuiKeybindsConfig::default();
        let palette = UiPalette::default();
        let lines = build_action_lines(120, UiMode::SourceReview, &keybinds, &palette);
        let rendered = lines.iter().map(Line::to_string).collect::<Vec<_>>();
        let joined = rendered.join(" ");

        assert!(joined.contains("[m]ode"));
        assert!(!joined.contains("[m]diff"));
        assert!(!joined.contains("[m]source"));
    }

    #[test]
    fn build_action_lines_for_speed_read_mode_use_speed_read_controls() {
        let keybinds = crate::config::TuiKeybindsConfig::default();
        let palette = UiPalette::default();
        let lines = build_action_lines(120, UiMode::SpeedRead, &keybinds, &palette);
        let rendered = lines.iter().map(Line::to_string).collect::<Vec<_>>();
        let joined = rendered.join(" ");

        assert!(joined.contains("[Space]play/pause"));
        assert!(joined.contains("[j]prev"));
        assert!(joined.contains("[l]next"));
        assert!(joined.contains("[-/=]wpm"));
        assert!(joined.contains("[[/]]words"));
        assert!(joined.contains("[0]reset"));
        assert!(joined.contains("[r/Esc]exit"));
    }

    #[test]
    fn build_action_lines_for_speed_read_mode_use_configured_exit_key() {
        let keybinds = crate::config::TuiKeybindsConfig {
            speed_read: 's',
            ..crate::config::TuiKeybindsConfig::default()
        };
        let palette = UiPalette::default();
        let lines = build_action_lines(120, UiMode::SpeedRead, &keybinds, &palette);
        let rendered = lines.iter().map(Line::to_string).collect::<Vec<_>>();
        let joined = rendered.join(" ");

        assert!(joined.contains("[s/Esc]exit"));
        assert!(!joined.contains("[r/Esc]exit"));
    }

    #[test]
    fn build_action_lines_for_recap_mode_only_show_recap_actions() {
        let keybinds = crate::config::TuiKeybindsConfig {
            recap_done: 'f',
            quit: 'x',
            ..crate::config::TuiKeybindsConfig::default()
        };
        let palette = UiPalette::default();
        let lines = build_action_lines(80, UiMode::Recap, &keybinds, &palette);
        let rendered = lines.iter().map(Line::to_string).collect::<Vec<_>>();
        let joined = rendered.join(" ");

        assert!(joined.contains("[f]choose scope"));
        assert!(joined.contains("[x]quit"));
        assert!(!joined.contains("approve"));
        assert!(!joined.contains("note"));
        assert!(!joined.contains("speed"));
        assert!(!joined.contains("source"));
        assert!(!joined.contains("diff"));
        assert!(!joined.contains("Esc"));
    }

    #[test]
    fn build_action_lines_wrap_when_width_is_narrow() {
        let keybinds = crate::config::TuiKeybindsConfig::default();
        let palette = UiPalette::default();
        let lines = build_action_lines(60, UiMode::DiffReview, &keybinds, &palette);
        let joined = lines
            .iter()
            .map(Line::to_string)
            .collect::<Vec<_>>()
            .join(" ");

        assert!(lines.len() > 1, "expected narrow action area to wrap");
        assert_phrase_order(
            &joined,
            &[
                "[a]pprove",
                "[c]omment",
                "[m]ode",
                "[P]arent",
                "[C]hild",
                "[Space]advance",
                "[PgUp/PgDown]",
                "[h]prev",
                "[l]next",
                "[j]down",
                "[k]up",
                "[q]uit",
            ],
        );
    }

    #[test]
    fn build_action_lines_use_comment_label_when_note_key_is_c() {
        let keybinds = crate::config::TuiKeybindsConfig {
            note: 'c',
            ..crate::config::TuiKeybindsConfig::default()
        };
        let palette = UiPalette::default();
        let lines = build_action_lines(80, UiMode::DiffReview, &keybinds, &palette);
        let rendered = lines.iter().map(Line::to_string).collect::<Vec<_>>();
        let joined = rendered.join(" ");

        assert!(joined.contains("[c]omment"));
        assert!(!joined.contains("[c]comment"));
    }

    #[test]
    fn handle_scroll_line_down_moves_root_cursor_down() {
        let (mut state, _first_file, second_file) = build_state_at_root_with_two_files();

        handle_scroll_line_down(&mut state);

        assert_eq!(state.navigator.current_id(), state.navigator.tree.root());
        assert_eq!(state.root_cursor, Some(second_file));
    }

    #[test]
    fn scroll_offset_to_keep_rows_visible_scrolls_down_for_offscreen_selection() {
        let offset = scroll_offset_to_keep_rows_visible(0, 4, 8..9, 16);
        assert_eq!(offset, 5);
    }

    #[test]
    fn scroll_offset_to_keep_rows_visible_keeps_visible_selection_stable() {
        let offset = scroll_offset_to_keep_rows_visible(4, 6, 7..8, 20);
        assert_eq!(offset, 4);
    }

    #[test]
    fn scroll_offset_to_keep_rows_visible_shows_every_row_of_a_wrapped_entry() {
        assert_eq!(scroll_offset_to_keep_rows_visible(0, 4, 5..7, 16), 3);
        assert_eq!(scroll_offset_to_keep_rows_visible(0, 2, 5..9, 16), 5);
    }

    #[test]
    fn handle_scroll_line_up_moves_root_cursor_up() {
        let (mut state, first_file, second_file) = build_state_at_root_with_two_files();
        state.root_cursor = Some(second_file);

        handle_scroll_line_up(&mut state);

        assert_eq!(state.navigator.current_id(), state.navigator.tree.root());
        assert_eq!(state.root_cursor, Some(first_file));
    }

    #[test]
    fn handle_prev_is_noop_at_root() {
        let (mut state, _first_file, second_file) = build_state_at_root_with_two_files();
        state.root_cursor = Some(second_file);

        handle_prev(&mut state);

        assert_eq!(state.navigator.current_id(), state.navigator.tree.root());
        assert_eq!(state.root_cursor, Some(second_file));
    }

    #[test]
    fn handle_next_opens_selected_root_item() {
        let (mut state, _first_file, second_file) = build_state_at_root_with_two_files();
        state.root_cursor = Some(second_file);

        handle_next(&mut state);

        assert_eq!(state.navigator.current_id(), second_file);
    }

    #[test]
    fn root_cursor_reseats_onto_visible_file_after_its_file_is_approved() {
        let mut builder = TreeBuilder::new();
        let root = builder.root();
        let (files, blocks): (Vec<_>, Vec<_>) = ["a.rs", "b.rs", "c.rs"]
            .into_iter()
            .map(|name| {
                let file = builder.add_file(
                    root,
                    name.to_string(),
                    name.to_string(),
                    format!("{name}-hash"),
                    Language::Rust,
                );
                let block = builder.add_block(
                    file,
                    format!("{name}-block"),
                    name.to_string(),
                    test_block(
                        format!("fn {}() {{}}", &name[..1]),
                        BlockKind::Function,
                        0,
                        1,
                    ),
                    Language::Rust,
                );

                (file, block)
            })
            .unzip();
        let tree = builder.finalize();
        let visible = blocks.iter().copied().collect::<HashSet<_>>();
        let mut state = build_test_state(ScopePreset::All, HashMap::new());
        state.review_order = ReviewOrder::from_tree(&tree, &visible);
        state.navigator = ReviewNavigator::new(tree, visible.clone())
            .unwrap_or_else(|error| panic!("failed to build navigator: {error}"));
        state.navigator.set_current(blocks[0]);
        state.remaining_blocks = visible.len();
        state.reviewable_nodes = visible;
        state.root_cursor = Some(files[0]);

        let action = PendingAction::from_node(&state.navigator.tree, blocks[0], Verdict::Approved);
        execute_action_with(&mut state, action, |_params| Ok(()))
            .unwrap_or_else(|error| panic!("approval should succeed: {error}"));
        state.navigator.jump_root();

        assert_eq!(state.root_cursor, Some(files[1]));
        handle_scroll_line_down(&mut state);
        assert_eq!(state.root_cursor, Some(files[2]));
    }

    #[test]
    fn cli_review_request_returns_none_without_cli_overrides() {
        let request = cli_review_request(false, &[], None, &[], &[])
            .unwrap_or_else(|error| panic!("expected no parse error: {error}"));
        assert!(request.is_none());
    }

    #[test]
    fn cli_review_request_file_target_uses_main_diff_scope() {
        let targets = vec![ReviewTarget::File(RepoPath::new("src/lib.rs").unwrap())];
        let request = cli_review_request(false, &targets, None, &[], &[])
            .unwrap_or_else(|error| panic!("expected file target request: {error}"));

        let Some(request) = request else {
            panic!("expected cli request");
        };

        assert_eq!(
            request.request,
            ReviewRequest::Targets(vec![ReviewTarget::File(
                RepoPath::new("src/lib.rs").unwrap()
            )])
        );
        assert_eq!(request.scope, ScopePreset::MainDiff);
        assert_eq!(request.scope_label, "file src/lib.rs");
        assert_eq!(request.initial_view_mode, ViewMode::Source);
    }

    #[test]
    fn cli_review_request_main_diff_target_uses_diff_initial_mode() {
        let targets = vec![ReviewTarget::MainDiff];
        let request = cli_review_request(false, &targets, None, &[], &[])
            .unwrap_or_else(|error| panic!("expected main diff request: {error}"));

        let Some(request) = request else {
            panic!("expected cli request");
        };

        assert_eq!(request.initial_view_mode, ViewMode::Diff);
    }

    #[test]
    fn cli_review_request_revision_range_target_uses_revision_range_scope() {
        let targets = vec![ReviewTarget::RevisionRange(
            crate::commands::review::RevisionRangeExpr::new("abc1234", "def5678").unwrap(),
        )];
        let request = cli_review_request(false, &targets, None, &[], &[])
            .unwrap_or_else(|error| panic!("expected revision range request: {error}"));

        let Some(request) = request else {
            panic!("expected cli request");
        };

        assert_eq!(
            request.request,
            ReviewRequest::Targets(vec![ReviewTarget::RevisionRange(
                crate::commands::review::RevisionRangeExpr::new("abc1234", "def5678").unwrap(),
            )])
        );
        assert_eq!(
            request.scope,
            ScopePreset::RevisionRange {
                start: "abc1234".to_string(),
                end: "def5678".to_string(),
            }
        );
        assert_eq!(request.scope_label, "revisions abc1234..def5678");
    }

    #[test]
    fn cli_review_request_only_exclude_without_targets_is_supported() {
        let only = vec![BlockKind::Function];
        let exclude = vec![BlockKind::Comment];
        let request = cli_review_request(false, &[], None, &only, &exclude)
            .unwrap_or_else(|error| panic!("expected filter-only request: {error}"));

        let Some(request) = request else {
            panic!("expected cli request");
        };

        assert_eq!(
            request.request,
            ReviewRequest::Targets(vec![ReviewTarget::DirtyWorktree])
        );
        assert_eq!(request.scope, ScopePreset::DirtyWorktree);
        assert_eq!(request.scope_label, "dirty worktree");
    }

    #[test]
    fn cli_review_request_errors_when_all_is_combined_with_targets() {
        let targets = vec![ReviewTarget::DirtyWorktree];
        let request = cli_review_request(true, &targets, None, &[], &[]);
        assert!(request.is_err());
    }

    #[test]
    fn resolve_pull_request_target_for_tui_accepts_single_pr_target() {
        let pull_request = resolve_pull_request_target_for_tui(
            false,
            &[ReviewTarget::from_cli("pr:11").unwrap()],
            None,
        )
        .unwrap_or_else(|error| panic!("expected pull request target: {error}"));
        assert_eq!(pull_request, Some(PullRequestRef::Number { number: 11 }));
    }

    #[test]
    fn resolve_pull_request_target_for_tui_rejects_pr_target_with_all() {
        let err = resolve_pull_request_target_for_tui(
            true,
            &[ReviewTarget::from_cli("pr:11").unwrap()],
            None,
        )
        .unwrap_err();
        assert!(
            err.to_string()
                .contains("Explicit review targets cannot be combined with --all")
        );
    }

    #[test]
    fn build_pull_request_cli_requests_orders_commits_oldest_to_newest() {
        let metadata = crate::github::PullRequestMetadata {
            pr: crate::github::ResolvedPullRequestRef {
                host: "github.com".to_string(),
                owner: "jmqd".to_string(),
                repo: "trueflow".to_string(),
                number: 11,
            },
            title: "Add PR review support".to_string(),
            base_ref: "main".to_string(),
            base_sha: CommitId::new("1111111111111111111111111111111111111111").unwrap(),
            head_ref: "feature/pr-review".to_string(),
            head_sha: CommitId::new("3333333333333333333333333333333333333333").unwrap(),
            commits: vec![
                crate::github::PullRequestCommit {
                    sha: CommitId::new("2222222222222222222222222222222222222222").unwrap(),
                    summary: "Seed review flow".to_string(),
                },
                crate::github::PullRequestCommit {
                    sha: CommitId::new("3333333333333333333333333333333333333333").unwrap(),
                    summary: "Fetch PR refs".to_string(),
                },
            ],
        };

        let requests = build_pull_request_cli_requests(&metadata, &metadata.commits)
            .unwrap_or_else(|error| panic!("expected pull request review sequence: {error}"));
        let requests = requests.into_iter().collect::<Vec<_>>();

        assert_eq!(requests.len(), 2);
        assert_eq!(
            requests[0].request,
            ReviewRequest::Targets(vec![ReviewTarget::Revision(
                RevisionExpr::new("2222222222222222222222222222222222222222").unwrap()
            )])
        );
        assert_eq!(
            requests[1].request,
            ReviewRequest::Targets(vec![ReviewTarget::Revision(
                RevisionExpr::new("3333333333333333333333333333333333333333").unwrap()
            )])
        );
        assert!(requests[0].scope_label.contains("PR #11"));
        assert!(requests[0].scope_label.contains("[1/2]"));
        assert!(requests[1].scope_label.contains("[2/2]"));
        assert!(requests[1].scope_label.contains("Fetch PR refs"));

        let reviewed = build_pull_request_cli_requests(&metadata, &metadata.commits[1..])
            .unwrap_or_else(|error| panic!("expected filtered review sequence: {error}"));
        assert_eq!(reviewed.len(), 1);
        assert!(reviewed[0].scope_label.contains("[1/1]"));
        let error = build_pull_request_cli_requests(&metadata, &[]).unwrap_err();
        assert!(error.to_string().contains("only merges main"), "{error}");
    }

    #[test]
    fn cli_review_request_since_uses_revision_range_scope() {
        let request =
            cli_review_request_with(false, &[], Some("HEAD"), &[], &[], |all, target, since| {
                let targets = crate::commands::review::expand_cli_review_targets_with(
                    target,
                    since,
                    &|_| Ok(()),
                )?;
                let request =
                    crate::commands::review::review_request_from_cli_targets(all, &targets)?;
                let (scope, scope_label) = scope_preset_for_cli_targets(all, &targets);

                Ok(CliReviewRequest {
                    request,
                    scope,
                    scope_label,
                    initial_view_mode: initial_view_mode_for_cli_targets(all, &targets),
                })
            })
            .unwrap_or_else(|error| panic!("expected since request: {error}"));

        let Some(request) = request else {
            panic!("expected cli request");
        };

        assert_eq!(
            request.request,
            ReviewRequest::Targets(vec![ReviewTarget::RevisionRange(
                crate::commands::review::RevisionRangeExpr::new("HEAD", "HEAD").unwrap(),
            )])
        );
        assert_eq!(
            request.scope,
            ScopePreset::RevisionRange {
                start: "HEAD".to_string(),
                end: "HEAD".to_string(),
            }
        );
        assert_eq!(request.scope_label, "revisions HEAD..HEAD");
    }

    #[test]
    fn build_review_state_starts_direct_launch_on_first_reviewable_block() {
        let mut builder = TreeBuilder::new();
        let root = builder.root();
        let src = builder.add_dir(root, "src".to_string(), "src".to_string());
        let file = builder.add_file(
            src,
            "lib.rs".to_string(),
            "src/lib.rs".to_string(),
            "file-hash".to_string(),
            Language::Rust,
        );
        let block = test_block("fn helper() {}\n".to_string(), BlockKind::Function, 3, 4);
        let block_id = builder.add_block(
            file,
            "helper".to_string(),
            "src/lib.rs".to_string(),
            block.clone(),
            Language::Rust,
        );
        let tree = builder.finalize();
        let review = CollectedReview {
            diff_selection: crate::targets::ReviewDiffSelection::None,
            summary: ReviewSummary {
                files: vec![UnreviewedFile {
                    path: RepoPath::new("src/lib.rs").unwrap(),
                    language: Language::Rust,
                    blocks: vec![UnreviewedBlock::content(block)],
                }],
                total_blocks: 1,
                diagnostics: Vec::<ReviewDiagnostic>::new(),
            },
            tree,
            unreviewed_block_nodes: HashSet::from([block_id]),
            commented_block_nodes: HashSet::from([block_id]),
            collapsible_approved_block_nodes: HashSet::new(),
            diff_block_sides: HashMap::new(),
            file_change_kinds: HashMap::new(),
            block_change_kinds: HashMap::new(),
        };
        let context = TrueflowContext::new(Cli::parse_from(["trueflow", "tui"]));

        let state = build_review_state(
            &context,
            review,
            ScopePreset::RevisionRange {
                start: "abc1234".to_string(),
                end: "HEAD".to_string(),
            },
            ReviewStateBuildOptions {
                confirm_batch: BatchConfirmPolicy::Never,
                block_diff_focus_mode: vcs::BlockDiffFocusMode::WholeBlock,
                diff_line_numbers: TuiDiffLineNumbers::Disabled,
                keybinds: TuiKeybindsConfig::default(),
                scope_label: "rev:abc1234..HEAD".to_string(),
                initial_view_mode: ViewMode::Source,
                speed_read_config: TuiSpeedReadConfig::default(),
                speed_read_defaults: SpeedReadDefaultsWriter::in_dir(PathBuf::from(".")),
                ai: TuiAiState::empty(),
            },
        )
        .unwrap_or_else(|error| panic!("expected review state: {error}"));

        assert_eq!(state.navigator.current_id(), block_id);
        assert_eq!(state.focus_block, Some(block_id));
        assert!(state.pending_focus_scroll);
        assert_eq!(state.root_cursor, Some(src));
        assert!(state.commented_nodes.contains(&block_id));
        assert_ne!(state.navigator.current_id(), state.navigator.tree.root());
        assert_eq!(state.view_mode, ViewMode::Source);
    }

    #[test]
    fn marking_a_deleted_block_reviews_its_deletion_at_the_comparison_head() {
        let mut builder = TreeBuilder::new();
        let root = builder.root();
        let src = builder.add_dir(root, "src".to_string(), "src".to_string());
        let file = builder.add_file(
            src,
            "lib.rs".to_string(),
            "src/lib.rs".to_string(),
            "file-hash".to_string(),
            Language::Rust,
        );
        let kept = test_block("fn kept() {}\n".to_string(), BlockKind::Function, 1, 2);
        let gone = test_block("fn gone() {}\n".to_string(), BlockKind::Function, 3, 4);
        let kept_id = builder.add_block(
            file,
            "kept".to_string(),
            "src/lib.rs".to_string(),
            kept.clone(),
            Language::Rust,
        );
        let gone_id = builder.add_block_showing(
            file,
            "gone".to_string(),
            "src/lib.rs".to_string(),
            gone.clone(),
            Language::Rust,
            ReviewedBlockChange::Deleted,
        );
        let review = CollectedReview {
            diff_selection: crate::targets::ReviewDiffSelection::None,
            summary: ReviewSummary {
                files: vec![UnreviewedFile {
                    path: RepoPath::new("src/lib.rs").unwrap(),
                    language: Language::Rust,
                    blocks: vec![
                        UnreviewedBlock::content(kept),
                        UnreviewedBlock {
                            block: gone,
                            change: ReviewedBlockChange::Deleted,
                        },
                    ],
                }],
                total_blocks: 2,
                diagnostics: Vec::<ReviewDiagnostic>::new(),
            },
            tree: builder.finalize(),
            unreviewed_block_nodes: HashSet::from([kept_id, gone_id]),
            commented_block_nodes: HashSet::new(),
            collapsible_approved_block_nodes: HashSet::new(),
            diff_block_sides: HashMap::new(),
            file_change_kinds: HashMap::new(),
            block_change_kinds: HashMap::from([(gone_id, BlockChangeKind::Deleted)]),
        };
        let head = "2222222222222222222222222222222222222222";
        let mut state = build_review_state(
            &TrueflowContext::new(Cli::parse_from(["trueflow", "tui"])),
            review,
            ScopePreset::Commit {
                id: head.to_string(),
                summary: String::new(),
            },
            ReviewStateBuildOptions {
                confirm_batch: BatchConfirmPolicy::Never,
                block_diff_focus_mode: vcs::BlockDiffFocusMode::WholeBlock,
                diff_line_numbers: TuiDiffLineNumbers::Disabled,
                keybinds: TuiKeybindsConfig::default(),
                scope_label: head.to_string(),
                initial_view_mode: ViewMode::Diff,
                speed_read_config: TuiSpeedReadConfig::default(),
                speed_read_defaults: SpeedReadDefaultsWriter::in_dir(PathBuf::from(".")),
                ai: TuiAiState::empty(),
            },
        )
        .unwrap_or_else(|error| panic!("expected review state: {error}"));

        let deletion = node_mark_params(&mut state, gone_id, Verdict::Approved, None)
            .unwrap_or_else(|error| panic!("expected deletion params: {error}"));
        let content = node_mark_params(&mut state, kept_id, Verdict::Approved, None)
            .unwrap_or_else(|error| panic!("expected content params: {error}"));

        assert_eq!(
            deletion.deletion,
            Some(BlockDeletion {
                head_revision: CommitId::new(head).unwrap(),
            })
        );
        assert_eq!(content.deletion, None);
    }

    #[test]
    fn fetch_only_pr_range_marks_stamp_reviewed_revisions_instead_of_worktree_head() {
        let repo_root = crate::test_git::temp_git_repo("tui_fetch_only_pr_provenance");
        let file_path = repo_root.join("src/lib.rs");
        fs::create_dir_all(file_path.parent().unwrap()).unwrap();
        fs::write(&file_path, "pub struct OldGone;\n").unwrap();
        crate::test_git::run_git(&repo_root, &["add", "."]);
        crate::test_git::run_git(&repo_root, &["commit", "-m", "base"]);
        crate::test_git::run_git(&repo_root, &["branch", "-M", "main"]);
        let base_sha = crate::test_git::run_git_stdout(&repo_root, &["rev-parse", "HEAD"])
            .trim()
            .to_string();

        // Create a PR commit without leaving `HEAD` on it: check out `main` and
        // advance `main`.
        crate::test_git::run_git(&repo_root, &["checkout", "-b", "pr-branch"]);
        fs::write(&file_path, "pub fn added() -> u32 { 7 }\n").unwrap();
        crate::test_git::run_git(&repo_root, &["add", "."]);
        crate::test_git::run_git(&repo_root, &["commit", "-m", "pr change"]);
        let pr_head_sha = crate::test_git::run_git_stdout(&repo_root, &["rev-parse", "HEAD"])
            .trim()
            .to_string();

        crate::test_git::run_git(&repo_root, &["checkout", "main"]);
        fs::write(repo_root.join("README.md"), "# main\n").unwrap();
        crate::test_git::run_git(&repo_root, &["add", "."]);
        crate::test_git::run_git(&repo_root, &["commit", "-m", "advance main"]);
        let main_head_sha = crate::test_git::run_git_stdout(&repo_root, &["rev-parse", "HEAD"])
            .trim()
            .to_string();
        assert_ne!(main_head_sha, pr_head_sha);

        let _guard = CurrentDirGuard::push(&repo_root);
        let query = resolve_review_request(
            ReviewRequest::Targets(vec![
                crate::targets::ReviewTarget::from_cli(&format!("rev:{base_sha}..{pr_head_sha}"))
                    .unwrap(),
            ]),
            BlockFilters::default(),
            crate::scanner::ScanOptions::default(),
        )
        .unwrap();
        let collected = crate::commands::review::collect_review(&query).unwrap();
        let mut state = build_review_state(
            &TrueflowContext::new(Cli::parse_from(["trueflow", "tui"])),
            collected,
            ScopePreset::RevisionRange {
                start: base_sha.clone(),
                end: pr_head_sha.clone(),
            },
            ReviewStateBuildOptions {
                confirm_batch: BatchConfirmPolicy::Never,
                block_diff_focus_mode: vcs::BlockDiffFocusMode::WholeBlock,
                diff_line_numbers: TuiDiffLineNumbers::Disabled,
                keybinds: TuiKeybindsConfig::default(),
                scope_label: "PR #7".to_string(),
                initial_view_mode: ViewMode::Diff,
                speed_read_config: TuiSpeedReadConfig::default(),
                speed_read_defaults: SpeedReadDefaultsWriter::in_dir(repo_root.clone()),
                ai: TuiAiState::empty(),
            },
        )
        .unwrap();
        state.repo_root = Some(repo_root.clone());

        let mut content_id = None;
        let mut deleted_id = None;

        for &node_id in &state.reviewable_nodes {
            match state.navigator.tree.node(node_id).change {
                ReviewedBlockChange::Content => content_id = Some(node_id),
                ReviewedBlockChange::Deleted => deleted_id = Some(node_id),
            }
        }

        let content_id = content_id.unwrap_or_else(|| panic!("expected added block node"));
        let deleted_id = deleted_id.unwrap_or_else(|| panic!("expected deleted block node"));

        let content_params = node_mark_params(
            &mut state,
            content_id,
            Verdict::Comment,
            Some("check added".to_string()),
        )
        .unwrap();
        let deleted_params = node_mark_params(
            &mut state,
            deleted_id,
            Verdict::Comment,
            Some("check deleted".to_string()),
        )
        .unwrap();

        let ctx = TrueflowContext::new(Cli::parse_from(["trueflow", "tui"]));
        mark::run_batch(&ctx, vec![content_params, deleted_params]).unwrap();

        let records = crate::store::FileStore::for_root(&repo_root)
            .unwrap()
            .read_history()
            .unwrap();
        assert_eq!(records.len(), 2);
        let added_record = records
            .iter()
            .find(|r| r.note.as_deref() == Some("check added"))
            .unwrap();
        let deleted_record = records
            .iter()
            .find(|r| r.note.as_deref() == Some("check deleted"))
            .unwrap();

        assert_eq!(
            added_record.repo_ref,
            crate::store::RepoRef::Vcs {
                system: crate::store::VcsSystem::Git,
                revision: CommitId::new(&pr_head_sha).unwrap(),
            },
            "fetch-only PR review must stamp PR head commit, not local worktree HEAD"
        );
        assert_eq!(
            added_record.block_state,
            crate::store::BlockState::Committed
        );
        assert_eq!(
            deleted_record.repo_ref,
            crate::store::RepoRef::Vcs {
                system: crate::store::VcsSystem::Git,
                revision: CommitId::new(&base_sha).unwrap(),
            },
            "deleted block in range review must stamp base commit as repo_ref"
        );
        assert_eq!(
            deleted_record.block_state,
            crate::store::BlockState::Committed
        );
    }

    #[test]
    fn format_diff_overlay_row_renders_disabled_line_numbers() {
        let line = vcs::DiffLine {
            kind: vcs::DiffLineKind::Added,
            old_line: None,
            new_line: Some(42),
            text: "let x = 1;".to_string(),
            is_focus: true,
        };
        assert_eq!(
            format_diff_overlay_row(&line, TuiDiffLineNumbers::Disabled),
            "+ let x = 1;".to_string()
        );
    }

    #[test]
    fn format_diff_overlay_row_renders_old_new_gutter_when_enabled() {
        let line = vcs::DiffLine {
            kind: vcs::DiffLineKind::Added,
            old_line: None,
            new_line: Some(42),
            text: "let x = 1;".to_string(),
            is_focus: true,
        };
        assert_eq!(
            format_diff_overlay_row(&line, TuiDiffLineNumbers::OldNew),
            "         42 + let x = 1;".to_string()
        );
    }

    #[test]
    fn format_diff_overlay_row_expands_tabs_before_rendering() {
        let line = vcs::DiffLine {
            kind: vcs::DiffLineKind::Context,
            old_line: Some(7),
            new_line: Some(9),
            text: "xx\tfoo".to_string(),
            is_focus: true,
        };
        assert_eq!(
            format_diff_overlay_row(&line, TuiDiffLineNumbers::Disabled),
            "  xx      foo".to_string()
        );
    }

    #[test]
    fn diff_mode_context_rows_are_dimmed_outside_focus_span() {
        let row = ContextualDiffRow {
            kind: vcs::DiffLineKind::Context,
            old_line: Some(7),
            new_line: Some(9),
            anchor_index: 12,
            text: "let stable = true;".to_string(),
        };
        let palette = UiPalette::default();

        let style = style_for_contextual_diff_row(&row, Some(&(20..25)), &palette);

        assert!(style.add_modifier.contains(Modifier::DIM));
    }

    #[test]
    fn diff_mode_context_rows_are_dimmed_inside_focus_span() {
        let row = ContextualDiffRow {
            kind: vcs::DiffLineKind::Context,
            old_line: Some(7),
            new_line: Some(9),
            anchor_index: 12,
            text: "let stable = true;".to_string(),
        };
        let palette = UiPalette::default();

        let style = style_for_contextual_diff_row(&row, Some(&(10..15)), &palette);

        assert!(style.add_modifier.contains(Modifier::DIM));
    }

    #[test]
    fn contextual_diff_rows_for_line_span_match_full_rows_filtered_to_span() {
        let file_lines = (1..=20)
            .map(|line| format!("line{line}"))
            .collect::<Vec<_>>();
        let hunks = vec![
            vcs::DiffHunk {
                file_path: RepoPath::new("src/lib.rs").unwrap(),
                old_start: 4,
                new_start: 4,
                lines: vec![
                    vcs::DiffHunkLine::context("line4\n"),
                    vcs::DiffHunkLine::removed("line5 old\n"),
                    vcs::DiffHunkLine::added("line5 new\n"),
                    vcs::DiffHunkLine::context("line6\n"),
                ],
            },
            vcs::DiffHunk {
                file_path: RepoPath::new("src/lib.rs").unwrap(),
                old_start: 16,
                new_start: 16,
                lines: vec![
                    vcs::DiffHunkLine::removed("line16 old\n"),
                    vcs::DiffHunkLine::added("line16 new\n"),
                ],
            },
        ];
        let span = 3..6;

        let full_filtered = build_contextual_diff_rows(&file_lines, &hunks)
            .into_iter()
            .filter(|row| span.contains(&row.anchor_index))
            .collect::<Vec<_>>();
        let clipped = build_contextual_diff_rows_for_line_span(&file_lines, &hunks, &span);

        assert_eq!(clipped, full_filtered);
        assert_eq!(
            clipped
                .iter()
                .map(|row| row.anchor_index)
                .collect::<Vec<_>>(),
            vec![3, 4, 4, 5]
        );
    }

    #[test]
    fn expand_tabs_for_display_accounts_for_wide_characters_before_tab() {
        assert_eq!(
            expand_tabs_for_display("界\tfoo"),
            "界      foo".to_string()
        );
    }

    #[test]
    fn key_code_for_press_event_extracts_key_code() {
        let event = Event::Key(crossterm::event::KeyEvent::new(
            KeyCode::Char('j'),
            crossterm::event::KeyModifiers::NONE,
        ));
        assert_eq!(key_code_for_press_event(&event), Some(KeyCode::Char('j')));
    }

    #[test]
    fn key_code_for_press_event_ignores_non_press_keys() {
        let event = Event::Key(crossterm::event::KeyEvent::new_with_kind(
            KeyCode::Char('j'),
            crossterm::event::KeyModifiers::NONE,
            KeyEventKind::Release,
        ));
        assert_eq!(key_code_for_press_event(&event), None);
    }

    #[test]
    fn key_code_for_press_or_repeat_event_extracts_repeat_key_code() {
        let event = Event::Key(crossterm::event::KeyEvent::new_with_kind(
            KeyCode::Char('j'),
            crossterm::event::KeyModifiers::NONE,
            KeyEventKind::Repeat,
        ));
        assert_eq!(
            key_code_for_press_or_repeat_event(&event),
            Some(KeyCode::Char('j'))
        );
    }

    #[test]
    fn should_rerender_on_event_handles_resize_only() {
        let resize = Event::Resize(120, 40);
        let key = Event::Key(crossterm::event::KeyEvent::new(
            KeyCode::Char('k'),
            crossterm::event::KeyModifiers::NONE,
        ));
        assert!(should_rerender_on_event(&resize));
        assert!(!should_rerender_on_event(&key));
    }

    #[test]
    fn coalesce_resize_event_returns_last_resize_in_burst() {
        let mut pending = None;
        let queued = std::cell::RefCell::new(std::collections::VecDeque::from([
            Event::Resize(121, 40),
            Event::Resize(122, 41),
        ]));

        let event = coalesce_resize_event_with(
            Event::Resize(120, 40),
            &mut pending,
            || Ok(!queued.borrow().is_empty()),
            || {
                let event = queued
                    .borrow_mut()
                    .pop_front()
                    .unwrap_or_else(|| panic!("expected queued event"));

                Ok(event)
            },
        )
        .unwrap_or_else(|error| panic!("expected coalesced resize: {error}"));

        assert_eq!(event, Event::Resize(122, 41));
        assert!(pending.is_none());
    }

    #[test]
    fn coalesce_resize_event_preserves_following_non_resize_event() {
        let key_event = Event::Key(crossterm::event::KeyEvent::new(
            KeyCode::Char('j'),
            crossterm::event::KeyModifiers::NONE,
        ));
        let mut pending = None;
        let queued = std::cell::RefCell::new(std::collections::VecDeque::from([
            Event::Resize(122, 41),
            key_event,
        ]));

        let event = coalesce_resize_event_with(
            Event::Resize(120, 40),
            &mut pending,
            || Ok(!queued.borrow().is_empty()),
            || {
                let event = queued
                    .borrow_mut()
                    .pop_front()
                    .unwrap_or_else(|| panic!("expected queued event"));

                Ok(event)
            },
        )
        .unwrap_or_else(|error| panic!("expected coalesced resize: {error}"));

        assert_eq!(event, Event::Resize(122, 41));
        let pending = pending.unwrap_or_else(|| panic!("expected pending key"));
        assert_eq!(key_code_for_press_event(&pending), Some(KeyCode::Char('j')));
    }

    #[test]
    fn event_pump_read_with_deadline_returns_pending_event_before_timeout() {
        let pending_key = Event::Key(crossterm::event::KeyEvent::new(
            KeyCode::Char('j'),
            crossterm::event::KeyModifiers::NONE,
        ));
        let mut event_pump = EventPump {
            pending: Some(pending_key),
        };

        let event = event_pump
            .read_with_deadline(Some(Instant::now()))
            .unwrap_or_else(|error| panic!("expected pending event: {error}"));

        let event = event.unwrap_or_else(|| panic!("expected pending event"));
        assert_eq!(key_code_for_press_event(&event), Some(KeyCode::Char('j')));
        assert!(event_pump.pending.is_none());
    }

    #[test]
    fn handle_mouse_event_scrolls_when_pointer_is_inside_code_pane() {
        let mut state = build_test_state(ScopePreset::MainDiff, HashMap::new());
        state.code_rect = Rect {
            x: 10,
            y: 5,
            width: 40,
            height: 12,
        };
        state.total_blocks = 1;
        state.initial_remaining_blocks = 1;
        state.remaining_blocks = 1;
        state.content_height = 40;
        state.viewport_height = 12;
        state.scroll_offset = 4;

        let rerender = handle_mouse_event(
            &mut state,
            crossterm::event::MouseEvent {
                kind: crossterm::event::MouseEventKind::ScrollDown,
                column: 12,
                row: 8,
                modifiers: crossterm::event::KeyModifiers::NONE,
            },
        );

        assert!(rerender);
        assert_eq!(state.scroll_offset, 7);
    }

    #[test]
    fn handle_mouse_event_ignores_scroll_outside_code_pane() {
        let mut state = build_test_state(ScopePreset::MainDiff, HashMap::new());
        state.code_rect = Rect {
            x: 10,
            y: 5,
            width: 40,
            height: 12,
        };
        state.total_blocks = 1;
        state.initial_remaining_blocks = 1;
        state.remaining_blocks = 1;
        state.content_height = 40;
        state.viewport_height = 12;
        state.scroll_offset = 4;

        let rerender = handle_mouse_event(
            &mut state,
            crossterm::event::MouseEvent {
                kind: crossterm::event::MouseEventKind::ScrollDown,
                column: 4,
                row: 8,
                modifiers: crossterm::event::KeyModifiers::NONE,
            },
        );

        assert!(!rerender);
        assert_eq!(state.scroll_offset, 4);
    }

    #[test]
    fn handle_mouse_event_ignores_scroll_while_editing() {
        let mut state = build_test_state(ScopePreset::MainDiff, HashMap::new());
        state.code_rect = Rect {
            x: 10,
            y: 5,
            width: 40,
            height: 12,
        };
        state.total_blocks = 1;
        state.initial_remaining_blocks = 1;
        state.remaining_blocks = 1;
        state.content_height = 40;
        state.viewport_height = 12;
        state.scroll_offset = 4;
        state.input_mode = InputMode::Editing {
            action: PendingAction::Single {
                node_id: TreeBuilder::new().root(),
                verdict: Verdict::Comment,
                note: None,
            },
        };

        let rerender = handle_mouse_event(
            &mut state,
            crossterm::event::MouseEvent {
                kind: crossterm::event::MouseEventKind::ScrollDown,
                column: 12,
                row: 8,
                modifiers: crossterm::event::KeyModifiers::NONE,
            },
        );

        assert!(!rerender);
        assert_eq!(state.scroll_offset, 4);
    }

    #[test]
    fn input_overlay_rect_anchors_to_bottom() {
        let area = Rect {
            x: 0,
            y: 0,
            width: 120,
            height: 40,
        };
        let rect = input_overlay_rect(area, 3);
        assert_eq!(rect.width, 96);
        assert_eq!(rect.height, 5);
        assert_eq!(rect.y + rect.height, area.y + area.height);
    }

    #[test]
    fn input_overlay_rect_grows_for_multiline_editing() {
        let area = Rect {
            x: 0,
            y: 0,
            width: 120,
            height: 40,
        };
        let rect = input_overlay_rect(area, 6);
        assert_eq!(rect.height, 8);
    }

    #[test]
    fn editing_input_lines_counts_soft_wrapped_single_line_content() {
        let content = "x".repeat(200);
        let wrapped = editing_input_lines(&content, 30);
        assert!(wrapped > 1, "expected soft wrapping to increase line count");
    }

    #[test]
    fn editing_input_lines_counts_display_width_for_wide_characters() {
        assert_eq!(editing_input_lines("界界界", 4), 3);
    }

    #[test]
    fn editing_cursor_visual_offset_counts_display_width_for_wide_characters() {
        assert_eq!(editing_cursor_visual_offset("界a", "界".len(), 4), (2, 0));
        assert_eq!(editing_cursor_visual_offset("界a", "界a".len(), 4), (3, 0));
    }

    #[test]
    fn editing_cursor_visual_offset_moves_to_next_row_after_exactly_full_row() {
        assert_eq!(editing_cursor_visual_offset("abcd", 4, 4), (0, 1));
        assert_eq!(editing_cursor_visual_offset("abcdef", 4, 4), (0, 1));
        assert_eq!(editing_cursor_visual_offset("a界", "a界".len(), 3), (0, 1));
    }

    #[test]
    fn input_overlay_rect_grows_for_soft_wrapped_editing_content() {
        let area = Rect {
            x: 0,
            y: 0,
            width: 30,
            height: 40,
        };
        let body_lines = input_overlay_body_lines(
            &"x".repeat(200),
            None,
            "Enter to submit • Ctrl+J newline • Esc to cancel",
            input_overlay_width(area.width),
        );
        let rect = input_overlay_rect(area, body_lines);
        assert!(rect.height > 5);
    }

    #[test]
    fn input_overlay_rect_grows_for_confirm_batch_message_and_hint() {
        let area = Rect {
            x: 0,
            y: 0,
            width: 120,
            height: 40,
        };
        let rect = input_overlay_rect(area, 3);
        assert_eq!(rect.height, 5);
    }

    #[test]
    fn input_overlay_rect_grows_for_soft_wrapped_confirm_batch_content() {
        let area = Rect {
            x: 0,
            y: 0,
            width: 30,
            height: 40,
        };
        let body_lines = input_overlay_body_lines(
            &"x".repeat(200),
            None,
            "Enter to confirm • Esc to cancel",
            input_overlay_width(area.width),
        );
        let rect = input_overlay_rect(area, body_lines);
        assert!(rect.height > 5);
    }

    #[test]
    fn input_overlay_rect_clamps_with_small_viewport() {
        let area = Rect {
            x: 3,
            y: 2,
            width: 18,
            height: 3,
        };
        let rect = input_overlay_rect(area, 3);
        assert_eq!(rect.width, 18);
        assert_eq!(rect.height, 3);
        assert_eq!(rect.x, 3);
        assert_eq!(rect.y, 2);
    }

    #[test]
    fn scope_selector_content_layout_anchors_hints_to_bottom() {
        let inner = Rect {
            x: 4,
            y: 3,
            width: 70,
            height: 12,
        };

        let layout = scope_selector_content_layout(inner);
        assert_eq!(layout.hints.height, 1);
        assert_eq!(layout.hints.y + layout.hints.height, inner.y + inner.height);
        assert_eq!(layout.content.y, inner.y);
    }

    #[test]
    fn scope_selector_content_layout_handles_single_line_inner_area() {
        let inner = Rect {
            x: 1,
            y: 2,
            width: 30,
            height: 1,
        };

        let layout = scope_selector_content_layout(inner);
        assert_eq!(layout.content.height, 0);
        assert_eq!(layout.hints, inner);
    }

    #[test]
    fn editing_key_action_shift_enter_inserts_newline() {
        let key =
            crossterm::event::KeyEvent::new(KeyCode::Enter, crossterm::event::KeyModifiers::SHIFT);
        assert_eq!(
            editing_key_action_for_event(&key),
            EditingKeyAction::InsertNewline
        );
    }

    #[test]
    fn editing_key_action_ctrl_j_inserts_newline() {
        let key = crossterm::event::KeyEvent::new(
            KeyCode::Char('j'),
            crossterm::event::KeyModifiers::CONTROL,
        );
        assert_eq!(
            editing_key_action_for_event(&key),
            EditingKeyAction::InsertNewline
        );
    }

    #[test]
    fn editing_key_action_plain_enter_submits() {
        let key =
            crossterm::event::KeyEvent::new(KeyCode::Enter, crossterm::event::KeyModifiers::NONE);
        assert_eq!(editing_key_action_for_event(&key), EditingKeyAction::Submit);
    }

    #[test]
    fn editing_key_action_repeat_char_inserts_char() {
        let key = crossterm::event::KeyEvent::new_with_kind(
            KeyCode::Char('x'),
            crossterm::event::KeyModifiers::NONE,
            KeyEventKind::Repeat,
        );
        assert_eq!(
            editing_key_action_for_event(&key),
            EditingKeyAction::InsertChar('x')
        );
    }

    #[test]
    fn editing_key_action_repeat_enter_is_ignored() {
        let key = crossterm::event::KeyEvent::new_with_kind(
            KeyCode::Enter,
            crossterm::event::KeyModifiers::NONE,
            KeyEventKind::Repeat,
        );
        assert_eq!(editing_key_action_for_event(&key), EditingKeyAction::Ignore);
    }

    #[test]
    fn editing_key_action_arrow_keys_home_end_and_delete_map_to_editor_actions() {
        assert_eq!(
            editing_key_action_for_event(&KeyEvent::new(KeyCode::Left, KeyModifiers::NONE)),
            EditingKeyAction::MoveLeft
        );
        assert_eq!(
            editing_key_action_for_event(&KeyEvent::new(KeyCode::Right, KeyModifiers::NONE)),
            EditingKeyAction::MoveRight
        );
        assert_eq!(
            editing_key_action_for_event(&KeyEvent::new(KeyCode::Up, KeyModifiers::NONE)),
            EditingKeyAction::MoveUp
        );
        assert_eq!(
            editing_key_action_for_event(&KeyEvent::new(KeyCode::Down, KeyModifiers::NONE)),
            EditingKeyAction::MoveDown
        );
        assert_eq!(
            editing_key_action_for_event(&KeyEvent::new(KeyCode::Home, KeyModifiers::NONE)),
            EditingKeyAction::MoveHome
        );
        assert_eq!(
            editing_key_action_for_event(&KeyEvent::new(KeyCode::End, KeyModifiers::NONE)),
            EditingKeyAction::MoveEnd
        );
        assert_eq!(
            editing_key_action_for_event(&KeyEvent::new(KeyCode::Delete, KeyModifiers::NONE)),
            EditingKeyAction::Delete
        );
    }

    #[test]
    fn handle_note_action_seeds_comment_draft_from_current_ai_suggestion() {
        let file_path = temp_test_file_path("tui_ai_comment_draft");
        let file_content = "fn checked() {}\n";
        let (mut state, _file_id, _block_id) =
            build_state_with_block_file(&file_path, file_content, file_content, 0, 1);
        state.ai = TuiAiState::from_availability(
            AiAvailability::Ready {
                provider: AiProvider::CodexCli,
                model: "auto".to_string(),
            },
            80,
            true,
        );
        let request = match ai_suggestion_request_for_current_focus(&state) {
            Some(request) => request,
            None => panic!("expected AI request for focused block"),
        };
        state.ai.status = TuiAiStatus::Suggestion {
            key: request.key,
            suggestion: AiSuggestion {
                explanation: Some("This calls code that may panic.".to_string()),
                proposed_change: Some("Consider asking why this unwrap is safe.".to_string()),
            },
        };

        handle_note_action(&mut state).unwrap_or_else(|error| panic!("open note: {error}"));

        assert!(matches!(state.input_mode, InputMode::Editing { .. }));
        assert!(state.input_buffer.is_empty());
        assert_eq!(
            state.input_draft.as_deref(),
            Some("Consider asking why this unwrap is safe.")
        );
    }

    #[test]
    fn handle_note_action_does_not_seed_comment_draft_from_lgtm_explanation() {
        let file_path = temp_test_file_path("tui_ai_comment_explanation_only");
        let file_content = "fn checked() {}\n";
        let (mut state, _file_id, _block_id) =
            build_state_with_block_file(&file_path, file_content, file_content, 0, 1);
        state.ai = TuiAiState::from_availability(
            AiAvailability::Ready {
                provider: AiProvider::CodexCli,
                model: "auto".to_string(),
            },
            80,
            true,
        );
        let request = match ai_suggestion_request_for_current_focus(&state) {
            Some(request) => request,
            None => panic!("expected AI request for focused block"),
        };
        state.ai.status = TuiAiStatus::Suggestion {
            key: request.key,
            suggestion: AiSuggestion {
                explanation: Some("This wrapper is straightforward; LGTM.".to_string()),
                proposed_change: None,
            },
        };

        handle_note_action(&mut state).unwrap_or_else(|error| panic!("open note: {error}"));

        assert!(matches!(state.input_mode, InputMode::Editing { .. }));
        assert!(state.input_buffer.is_empty());
        assert!(state.input_draft.is_none());
    }

    #[test]
    fn handle_editing_key_action_right_arrow_accepts_comment_draft() {
        let mut state = build_test_state(ScopePreset::MainDiff, HashMap::new());
        state.input_mode = InputMode::Editing {
            action: PendingAction::Single {
                node_id: TreeBuilder::new().root(),
                verdict: Verdict::Comment,
                note: None,
            },
        };
        state.input_draft = Some("Consider asking why this unwrap is safe.".to_string());

        assert_eq!(
            handle_editing_key_action(&mut state, EditingKeyAction::MoveRight),
            EditingActionResult::Handled
        );
        assert_eq!(
            state.input_buffer,
            "Consider asking why this unwrap is safe."
        );
        assert!(state.input_draft.is_none());
        assert_eq!(state.input_cursor.offset, state.input_buffer.len());
    }

    #[test]
    fn handle_editing_key_action_typing_discards_comment_draft() {
        let mut state = build_test_state(ScopePreset::MainDiff, HashMap::new());
        state.input_mode = InputMode::Editing {
            action: PendingAction::Single {
                node_id: TreeBuilder::new().root(),
                verdict: Verdict::Comment,
                note: None,
            },
        };
        state.input_draft = Some("draft text".to_string());

        assert_eq!(
            handle_editing_key_action(&mut state, EditingKeyAction::InsertChar('x')),
            EditingActionResult::Handled
        );
        assert_eq!(state.input_buffer, "x");
        assert!(state.input_draft.is_none());
    }

    #[test]
    fn handle_editing_key_action_inserts_and_deletes_at_cursor() {
        let mut state = build_test_state(ScopePreset::MainDiff, HashMap::new());
        state.input_mode = InputMode::Editing {
            action: PendingAction::Single {
                node_id: TreeBuilder::new().root(),
                verdict: Verdict::Comment,
                note: None,
            },
        };
        state.input_buffer = "ab".to_string();
        state.input_cursor = InputCursor {
            offset: 1,
            goal_column: None,
        };

        assert_eq!(
            handle_editing_key_action(&mut state, EditingKeyAction::InsertChar('x')),
            EditingActionResult::Handled
        );
        assert_eq!(state.input_buffer, "axb");
        assert_eq!(
            state.input_cursor,
            InputCursor {
                offset: 2,
                goal_column: None,
            }
        );

        assert_eq!(
            handle_editing_key_action(&mut state, EditingKeyAction::Backspace),
            EditingActionResult::Handled
        );
        assert_eq!(state.input_buffer, "ab");
        assert_eq!(
            state.input_cursor,
            InputCursor {
                offset: 1,
                goal_column: None,
            }
        );

        assert_eq!(
            handle_editing_key_action(&mut state, EditingKeyAction::Delete),
            EditingActionResult::Handled
        );
        assert_eq!(state.input_buffer, "a");
        assert_eq!(
            state.input_cursor,
            InputCursor {
                offset: 1,
                goal_column: None,
            }
        );
    }

    #[test]
    fn handle_editing_key_action_moves_cursor_horizontally_and_to_comment_bounds() {
        let mut state = build_test_state(ScopePreset::MainDiff, HashMap::new());
        state.input_mode = InputMode::Editing {
            action: PendingAction::Single {
                node_id: TreeBuilder::new().root(),
                verdict: Verdict::Comment,
                note: None,
            },
        };
        state.input_buffer = "abcd".to_string();
        state.input_cursor = InputCursor {
            offset: 2,
            goal_column: None,
        };

        assert_eq!(
            handle_editing_key_action(&mut state, EditingKeyAction::MoveLeft),
            EditingActionResult::Handled
        );
        assert_eq!(state.input_cursor.offset, 1);

        assert_eq!(
            handle_editing_key_action(&mut state, EditingKeyAction::MoveRight),
            EditingActionResult::Handled
        );
        assert_eq!(state.input_cursor.offset, 2);

        assert_eq!(
            handle_editing_key_action(&mut state, EditingKeyAction::MoveHome),
            EditingActionResult::Handled
        );
        assert_eq!(state.input_cursor.offset, 0);

        assert_eq!(
            handle_editing_key_action(&mut state, EditingKeyAction::MoveEnd),
            EditingActionResult::Handled
        );
        assert_eq!(state.input_cursor.offset, 4);
    }

    #[test]
    fn handle_editing_key_action_moves_cursor_vertically_across_multiline_comments() {
        let mut state = build_test_state(ScopePreset::MainDiff, HashMap::new());
        state.input_mode = InputMode::Editing {
            action: PendingAction::Single {
                node_id: TreeBuilder::new().root(),
                verdict: Verdict::Comment,
                note: None,
            },
        };
        state.input_buffer = "abcd\nx\nwxyz".to_string();
        state.input_cursor = InputCursor {
            offset: 3,
            goal_column: None,
        };

        assert_eq!(
            handle_editing_key_action(&mut state, EditingKeyAction::MoveDown),
            EditingActionResult::Handled
        );
        assert_eq!(
            state.input_cursor,
            InputCursor {
                offset: 6,
                goal_column: Some(3),
            }
        );

        assert_eq!(
            handle_editing_key_action(&mut state, EditingKeyAction::MoveDown),
            EditingActionResult::Handled
        );
        assert_eq!(
            state.input_cursor,
            InputCursor {
                offset: 10,
                goal_column: Some(3),
            }
        );

        assert_eq!(
            handle_editing_key_action(&mut state, EditingKeyAction::MoveUp),
            EditingActionResult::Handled
        );
        assert_eq!(
            state.input_cursor,
            InputCursor {
                offset: 6,
                goal_column: Some(3),
            }
        );

        assert_eq!(
            handle_editing_key_action(&mut state, EditingKeyAction::MoveHome),
            EditingActionResult::Handled
        );
        assert_eq!(
            state.input_cursor,
            InputCursor {
                offset: 0,
                goal_column: None,
            }
        );
    }

    #[test]
    fn ui_renders_real_cursor_inside_editing_overlay() {
        let mut state = build_test_state(ScopePreset::MainDiff, HashMap::new());
        state.input_mode = InputMode::Editing {
            action: PendingAction::Single {
                node_id: TreeBuilder::new().root(),
                verdict: Verdict::Comment,
                note: None,
            },
        };
        state.input_buffer = "hello".to_string();
        state.input_cursor = InputCursor {
            offset: 2,
            goal_column: None,
        };

        let mut terminal = Terminal::new(TestBackend::new(40, 12))
            .unwrap_or_else(|error| panic!("failed to build test terminal: {error}"));
        terminal
            .draw(|frame| ui(frame, &mut state))
            .unwrap_or_else(|error| panic!("failed to render editing overlay: {error}"));

        let area = Rect {
            x: 0,
            y: 0,
            width: 40,
            height: 12,
        };
        let hints = editing_overlay_hint("hello", None, None);
        let popup_area = input_overlay_rect(
            area,
            input_overlay_body_lines("hello", None, &hints, input_overlay_width(area.width)),
        );
        let inner = UiBlock::default()
            .title(" Note ")
            .borders(ratatui::widgets::Borders::ALL)
            .inner(popup_area);

        terminal
            .backend_mut()
            .assert_cursor_position((inner.x + 2, inner.y));
    }

    #[test]
    fn long_note_overlay_keeps_typed_line_cursor_and_hint_visible() {
        let mut state = build_test_state(ScopePreset::MainDiff, HashMap::new());
        state.input_mode = InputMode::Editing {
            action: PendingAction::Single {
                node_id: TreeBuilder::new().root(),
                verdict: Verdict::Comment,
                note: None,
            },
        };
        state.input_buffer = (1..=14)
            .map(|index| format!("line-{index:02}"))
            .collect::<Vec<_>>()
            .join("\n");
        state.input_cursor = InputCursor {
            offset: state.input_buffer.len(),
            goal_column: None,
        };

        let mut terminal = Terminal::new(TestBackend::new(120, 20))
            .unwrap_or_else(|error| panic!("failed to build test terminal: {error}"));
        terminal
            .draw(|frame| ui(frame, &mut state))
            .unwrap_or_else(|error| panic!("failed to render editing overlay: {error}"));
        let buffer = terminal.backend().buffer();
        let rows = buffer
            .content()
            .chunks(usize::from(buffer.area.width))
            .map(|row| row.iter().map(|cell| cell.symbol()).collect::<String>())
            .collect::<Vec<_>>();
        let screen = rows.join("\n");
        assert!(
            screen.contains("Enter to submit"),
            "expected the submit hint to stay visible:\n{screen}"
        );
        let (typed_row, typed_line) = rows
            .iter()
            .enumerate()
            .find(|(_, row)| row.contains("line-14"))
            .unwrap_or_else(|| panic!("expected the typed line to stay visible:\n{screen}"));
        let typed_column = typed_line
            .find("line-14")
            .map(|byte| typed_line[..byte].chars().count())
            .unwrap_or_default();

        terminal.backend_mut().assert_cursor_position((
            u16::try_from(typed_column + "line-14".len()).unwrap_or(u16::MAX),
            u16::try_from(typed_row).unwrap_or(u16::MAX),
        ));
    }

    #[test]
    fn tui_keyboard_enhancement_flags_report_modified_enter_events() {
        let flags = tui_keyboard_enhancement_flags();
        assert!(
            flags.contains(crossterm::event::KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES)
        );
        assert!(
            flags.contains(
                crossterm::event::KeyboardEnhancementFlags::REPORT_ALL_KEYS_AS_ESCAPE_CODES
            )
        );
        assert!(flags.contains(crossterm::event::KeyboardEnhancementFlags::REPORT_EVENT_TYPES));
    }

    #[test]
    fn tui_keyboard_enhancement_flags_report_shifted_characters() {
        // Without alternate keys, Kitty-protocol terminals report Shift+c as
        // `Char('c')` + SHIFT, so `C` would trigger the lowercase `c` binding
        // and the note editor could not type capitals.
        let flags = tui_keyboard_enhancement_flags();
        assert!(flags.contains(crossterm::event::KeyboardEnhancementFlags::REPORT_ALTERNATE_KEYS));
    }

    #[test]
    fn enter_tui_mode_requests_keyboard_enhancement_flags() {
        let mut output = Vec::new();
        enter_tui_mode(
            &mut output,
            TerminalCapabilities::with_keyboard_enhancement_supported(true),
        )
        .unwrap_or_else(|err| panic!("enter tui mode: {err}"));

        let rendered =
            String::from_utf8(output).unwrap_or_else(|err| panic!("invalid ansi bytes: {err}"));
        assert!(
            rendered.contains("\u{1b}[>15u"),
            "expected keyboard enhancement push sequence in output: {rendered:?}"
        );
    }

    #[test]
    fn enter_tui_mode_enables_bracketed_paste() {
        let mut output = Vec::new();
        enter_tui_mode(
            &mut output,
            TerminalCapabilities::with_keyboard_enhancement_supported(true),
        )
        .unwrap_or_else(|err| panic!("enter tui mode: {err}"));

        let rendered =
            String::from_utf8(output).unwrap_or_else(|err| panic!("invalid ansi bytes: {err}"));
        assert!(
            rendered.contains("\u{1b}[?2004h"),
            "expected bracketed paste enable sequence in output: {rendered:?}"
        );
    }

    #[test]
    fn leave_tui_mode_pops_keyboard_enhancement_flags() {
        let mut output = Vec::new();
        leave_tui_mode(
            &mut output,
            TerminalCapabilities::with_keyboard_enhancement_supported(true),
        )
        .unwrap_or_else(|err| panic!("leave tui mode: {err}"));

        let rendered =
            String::from_utf8(output).unwrap_or_else(|err| panic!("invalid ansi bytes: {err}"));
        assert!(
            rendered.contains("\u{1b}[<1u"),
            "expected keyboard enhancement pop sequence in output: {rendered:?}"
        );
    }

    #[test]
    fn leave_tui_mode_disables_bracketed_paste() {
        let mut output = Vec::new();
        leave_tui_mode(
            &mut output,
            TerminalCapabilities::with_keyboard_enhancement_supported(true),
        )
        .unwrap_or_else(|err| panic!("leave tui mode: {err}"));

        let rendered =
            String::from_utf8(output).unwrap_or_else(|err| panic!("invalid ansi bytes: {err}"));
        assert!(
            rendered.contains("\u{1b}[?2004l"),
            "expected bracketed paste disable sequence in output: {rendered:?}"
        );
    }

    #[test]
    fn input_overlay_lines_preserve_multiline_content() {
        let palette = UiPalette::default();
        let lines = input_overlay_lines(
            "first line\nsecond line",
            None,
            "Enter to submit • Ctrl+J newline • Esc to cancel",
            &palette,
            80,
        );

        assert_eq!(lines.text[0].to_string(), "first line");
        assert_eq!(lines.text[1].to_string(), "second line");
        assert_eq!(lines.text.len(), 2);
        assert!(
            lines.hints[0].to_string().contains("Ctrl+J newline"),
            "expected multiline hint line to include Ctrl+J guidance"
        );
    }

    #[test]
    fn input_overlay_lines_render_comment_draft_as_visible_editor_text() {
        let palette = UiPalette::default();
        let lines = input_overlay_lines(
            "",
            Some("Consider asking why this unwrap is safe."),
            "Right arrow to use suggestion • Type to discard • Enter to submit",
            &palette,
            80,
        );

        assert_eq!(
            lines.text[0].to_string(),
            "Consider asking why this unwrap is safe."
        );
        assert_eq!(lines.text.len(), 1);
        assert!(
            lines.hints[0]
                .to_string()
                .contains("Right arrow to use suggestion")
        );
    }

    #[test]
    fn input_overlay_lines_cell_wrap_long_note_content() {
        let palette = UiPalette::default();
        let lines = input_overlay_lines(
            "hello world",
            None,
            "Enter to submit • Ctrl+J newline • Esc to cancel",
            &palette,
            8,
        );

        assert_eq!(lines.text[0].to_string(), "hello wo");
        assert_eq!(lines.text[1].to_string(), "rld");
        assert_eq!(lines.text.len(), 2);
    }

    #[test]
    fn editing_submit_decision_returns_empty_for_blank_note_input() {
        let action = PendingAction::Single {
            node_id: TreeBuilder::new().root(),
            verdict: Verdict::Comment,
            note: None,
        };
        let input_mode = InputMode::Editing { action };
        let decision = editing_submit_decision(&input_mode, "   \n\t");
        assert_eq!(decision, Some(EditingSubmitDecision::Empty));
    }

    #[test]
    fn editing_submit_decision_returns_ready_with_original_note_whitespace() {
        let action = PendingAction::Single {
            node_id: TreeBuilder::new().root(),
            verdict: Verdict::Comment,
            note: None,
        };
        let input_mode = InputMode::Editing { action };
        let decision = editing_submit_decision(&input_mode, "  keep this note  ");

        let Some(EditingSubmitDecision::Ready(PendingAction::Single { note, .. })) = decision
        else {
            panic!("expected ready single action");
        };

        assert_eq!(note.as_deref(), Some("  keep this note  "));
    }

    #[test]
    fn editing_overlay_hint_allows_empty_note_input() {
        assert_eq!(
            editing_overlay_hint("", None, None),
            "Type a note • Enter to submit • Ctrl+J newline • Esc to cancel"
        );
        assert_eq!(
            editing_overlay_hint("", Some("draft"), None),
            "Right arrow to use suggestion • Type to discard • Enter to submit • Ctrl+J newline • Esc to cancel"
        );
        assert_eq!(
            editing_overlay_hint("note", None, None),
            "Enter to submit • Ctrl+J newline • Esc to cancel"
        );
        assert_eq!(
            editing_overlay_hint("", None, Some(EditingValidation::NoteRequired)),
            "Note required • Type a note • Ctrl+J newline • Esc to cancel"
        );
    }

    #[test]
    fn handle_editing_submit_with_empty_note_sets_validation_and_keeps_editing() {
        let mut state = build_test_state(ScopePreset::MainDiff, HashMap::new());
        state.input_mode = InputMode::Editing {
            action: PendingAction::Single {
                node_id: TreeBuilder::new().root(),
                verdict: Verdict::Comment,
                note: None,
            },
        };

        handle_editing_submit_with(&mut state, |_action, _state| {
            panic!("empty note should not execute an action");
        })
        .unwrap_or_else(|error| panic!("expected empty submit to stay in editor: {error}"));

        assert!(matches!(state.input_mode, InputMode::Editing { .. }));
        assert_eq!(
            state.editing_validation,
            Some(EditingValidation::NoteRequired)
        );
    }

    #[test]
    fn handle_editing_submit_with_action_error_preserves_editor_state() {
        let mut state = build_test_state(ScopePreset::MainDiff, HashMap::new());
        state.input_mode = InputMode::Editing {
            action: PendingAction::Single {
                node_id: TreeBuilder::new().root(),
                verdict: Verdict::Comment,
                note: None,
            },
        };
        state.input_buffer = "keep me".to_string();

        let result = handle_editing_submit_with(&mut state, |_action, _state| {
            Err(anyhow::anyhow!("mark failed"))
        });

        let Err(error) = result else {
            panic!("expected submit failure to preserve editor state");
        };

        assert!(error.to_string().contains("mark failed"));
        assert!(matches!(state.input_mode, InputMode::Editing { .. }));
        assert_eq!(state.input_buffer, "keep me");
        assert_eq!(state.editing_validation, None);
    }

    #[test]
    fn confirm_cancel_of_batch_note_returns_to_editor_with_note() {
        let (mut state, _file_id, _block_ids) = build_state_with_file_block_count(3);
        handle_note_action(&mut state)
            .unwrap_or_else(|error| panic!("failed to open note editor: {error}"));
        state.input_buffer = "alpha\nbeta".to_string();
        state.input_cursor.offset = state.input_buffer.len();

        handle_editing_submit_with(&mut state, |_action, _state| {
            panic!("batch note should ask for confirmation first");
        })
        .unwrap_or_else(|error| panic!("expected batch confirmation: {error}"));
        assert!(matches!(state.input_mode, InputMode::ConfirmBatch { .. }));

        handle_confirm_cancel(&mut state);

        assert!(matches!(state.input_mode, InputMode::Editing { .. }));
        assert_eq!(state.input_buffer, "alpha\nbeta");
        assert_eq!(state.input_cursor.offset, "alpha\nbeta".len());
    }

    #[test]
    fn confirm_cancel_of_batch_approval_returns_to_normal() {
        let (mut state, file_id, _block_ids) = build_state_with_file_block_count(3);
        state.input_mode = InputMode::ConfirmBatch {
            action: PendingAction::from_node(&state.navigator.tree, file_id, Verdict::Approved),
            count: 3,
        };

        handle_confirm_cancel(&mut state);

        assert!(matches!(state.input_mode, InputMode::Normal));
        assert!(state.input_buffer.is_empty());
    }

    fn render_screen(state: &mut AppState, width: u16, height: u16) -> String {
        let mut terminal = Terminal::new(TestBackend::new(width, height))
            .unwrap_or_else(|error| panic!("failed to build test terminal: {error}"));
        terminal
            .draw(|frame| ui(frame, state))
            .unwrap_or_else(|error| panic!("failed to render state: {error}"));
        let buffer = terminal.backend().buffer();

        buffer
            .content()
            .chunks(usize::from(buffer.area.width))
            .map(|row| row.iter().map(|cell| cell.symbol()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn failed_batch_note_save_returns_to_editor_with_note_and_error() {
        let (mut state, _file_id, _block_ids) = build_state_with_file_block_count(3);
        handle_note_action(&mut state)
            .unwrap_or_else(|error| panic!("failed to open note editor: {error}"));
        state.input_buffer = "alpha".to_string();
        handle_editing_submit_with(&mut state, |_action, _state| {
            panic!("batch note should ask for confirmation first");
        })
        .unwrap_or_else(|error| panic!("expected batch confirmation: {error}"));

        let result = handle_confirm_batch_with(&mut state, |action, state| {
            execute_action_with(state, action, |_params| {
                Err(anyhow::anyhow!("pinentry cancelled"))
            })
        });
        record_action_result(&mut state, result);

        assert!(matches!(state.input_mode, InputMode::Editing { .. }));
        assert_eq!(state.input_buffer, "alpha");
        assert_eq!(state.remaining_blocks, 3);
        assert!(render_screen(&mut state, 100, 24).contains("Save failed: pinentry cancelled"));
    }

    #[test]
    fn failed_approval_keeps_block_pending_and_shows_error_until_next_key() {
        let (mut state, _file_id, block_ids) = build_state_with_file_block_count(2);
        state.navigator.set_current(block_ids[0]);
        let action =
            PendingAction::from_node(&state.navigator.tree, block_ids[0], Verdict::Approved);

        let result = execute_action_with(&mut state, action, |_params| {
            Err(anyhow::anyhow!("store write failed\ndisk full"))
        });
        record_action_result(&mut state, result);

        assert_eq!(state.navigator.current_id(), block_ids[0]);
        assert!(state.reviewable_nodes.contains(&block_ids[0]));
        assert!(matches!(state.input_mode, InputMode::Normal));
        assert!(
            render_screen(&mut state, 100, 24)
                .contains("Save failed: store write failed disk full")
        );
        assert!(clear_action_error(&mut state));
        assert!(!render_screen(&mut state, 100, 24).contains("Save failed"));
    }

    #[test]
    fn editing_cancel_clears_non_empty_buffer_before_exit() {
        let mut state = build_test_state(ScopePreset::MainDiff, HashMap::new());
        state.input_mode = InputMode::Editing {
            action: PendingAction::Single {
                node_id: TreeBuilder::new().root(),
                verdict: Verdict::Comment,
                note: None,
            },
        };
        state.input_buffer = "note".to_string();
        state.editing_validation = Some(EditingValidation::NoteRequired);

        handle_editing_cancel(&mut state);
        assert!(matches!(state.input_mode, InputMode::Editing { .. }));
        assert!(state.input_buffer.is_empty());
        assert_eq!(state.editing_validation, None);

        handle_editing_cancel(&mut state);
        assert!(matches!(state.input_mode, InputMode::Normal));
    }

    #[test]
    fn handle_paste_event_inserts_single_line_text_at_cursor_while_editing() {
        let mut state = build_test_state(ScopePreset::MainDiff, HashMap::new());
        state.input_mode = InputMode::Editing {
            action: PendingAction::Single {
                node_id: TreeBuilder::new().root(),
                verdict: Verdict::Comment,
                note: None,
            },
        };
        state.input_buffer = "note".to_string();
        state.input_cursor = InputCursor {
            offset: 2,
            goal_column: None,
        };
        state.editing_validation = Some(EditingValidation::NoteRequired);

        let rerender = handle_paste_event(&mut state, " plus");

        assert!(rerender);
        assert_eq!(state.input_buffer, "no pluste");
        assert_eq!(
            state.input_cursor,
            InputCursor {
                offset: 7,
                goal_column: None,
            }
        );
        assert_eq!(state.editing_validation, None);
    }

    #[test]
    fn handle_paste_event_preserves_multiline_text_and_inserts_at_cursor_while_editing() {
        let mut state = build_test_state(ScopePreset::MainDiff, HashMap::new());
        state.input_mode = InputMode::Editing {
            action: PendingAction::Single {
                node_id: TreeBuilder::new().root(),
                verdict: Verdict::Comment,
                note: None,
            },
        };
        state.input_buffer = "ab".to_string();
        state.input_cursor = InputCursor {
            offset: 1,
            goal_column: None,
        };

        let rerender = handle_paste_event(&mut state, "x\ny");

        assert!(rerender);
        assert_eq!(state.input_buffer, "ax\nyb");
        assert_eq!(
            state.input_cursor,
            InputCursor {
                offset: 4,
                goal_column: None,
            }
        );
    }

    #[test]
    fn handle_paste_event_normalizes_carriage_return_line_breaks() {
        let mut state = build_test_state(ScopePreset::MainDiff, HashMap::new());
        state.input_mode = InputMode::Editing {
            action: PendingAction::Single {
                node_id: TreeBuilder::new().root(),
                verdict: Verdict::Comment,
                note: None,
            },
        };

        let rerender = handle_paste_event(&mut state, "a\r\nb\rc");

        assert!(rerender);
        assert_eq!(state.input_buffer, "a\nb\nc");
        assert_eq!(
            state.input_cursor,
            InputCursor {
                offset: "a\nb\nc".len(),
                goal_column: None,
            }
        );
    }

    #[test]
    fn handle_paste_event_ignores_normal_mode() {
        let mut state = build_test_state(ScopePreset::MainDiff, HashMap::new());
        state.input_buffer = "note".to_string();

        let rerender = handle_paste_event(&mut state, " plus");

        assert!(!rerender);
        assert_eq!(state.input_buffer, "note");
    }

    #[test]
    fn handle_paste_event_ignores_confirm_batch_mode() {
        let mut state = build_test_state(ScopePreset::MainDiff, HashMap::new());
        state.input_mode = InputMode::ConfirmBatch {
            action: PendingAction::Single {
                node_id: TreeBuilder::new().root(),
                verdict: Verdict::Approved,
                note: None,
            },
            count: 3,
        };
        state.input_buffer = "note".to_string();

        let rerender = handle_paste_event(&mut state, " plus");

        assert!(!rerender);
        assert_eq!(state.input_buffer, "note");
    }

    #[test]
    fn content_cache_is_enabled_for_block_and_file_nodes() {
        assert!(is_content_kind_cacheable(TreeNodeKind::Block));
        assert!(is_content_kind_cacheable(TreeNodeKind::File));
        assert!(!is_content_kind_cacheable(TreeNodeKind::Directory));
        assert!(!is_content_kind_cacheable(TreeNodeKind::Root));
    }

    #[test]
    fn content_cache_key_ignores_height_for_block_source_when_width_matches() {
        let node_id = crate::tree::TreeBuilder::new().root();
        let key_a = content_frame_cache_key(
            node_id,
            None,
            TreeNodeKind::Block,
            ViewMode::Source,
            vcs::BlockDiffFocusMode::WholeBlock,
            20,
            80,
        );
        let key_b = content_frame_cache_key(
            node_id,
            None,
            TreeNodeKind::Block,
            ViewMode::Source,
            vcs::BlockDiffFocusMode::WholeBlock,
            20,
            80,
        );
        let key_c = content_frame_cache_key(
            node_id,
            None,
            TreeNodeKind::Block,
            ViewMode::Source,
            vcs::BlockDiffFocusMode::WholeBlock,
            25,
            80,
        );

        assert!(key_a.is_some());
        assert_eq!(key_a, key_b);
        assert_eq!(key_a, key_c);
    }

    #[test]
    fn content_cache_key_tracks_block_source_width() {
        let node_id = crate::tree::TreeBuilder::new().root();
        let key_a = content_frame_cache_key(
            node_id,
            None,
            TreeNodeKind::Block,
            ViewMode::Source,
            vcs::BlockDiffFocusMode::WholeBlock,
            20,
            80,
        );
        let key_b = content_frame_cache_key(
            node_id,
            None,
            TreeNodeKind::Block,
            ViewMode::Source,
            vcs::BlockDiffFocusMode::WholeBlock,
            20,
            40,
        );

        assert_ne!(key_a, key_b);
    }

    #[test]
    fn content_cache_key_tracks_file_source_width() {
        let node_id = crate::tree::TreeBuilder::new().root();
        let key_a = content_frame_cache_key(
            node_id,
            None,
            TreeNodeKind::File,
            ViewMode::Source,
            vcs::BlockDiffFocusMode::WholeBlock,
            20,
            80,
        );
        let key_b = content_frame_cache_key(
            node_id,
            None,
            TreeNodeKind::File,
            ViewMode::Source,
            vcs::BlockDiffFocusMode::WholeBlock,
            20,
            40,
        );

        assert_ne!(key_a, key_b);
    }

    fn temp_test_file_path(name: &str) -> PathBuf {
        temp_test_dir(name).join("src/lib.rs")
    }

    #[test]
    fn build_block_lines_source_mode_includes_full_file_context_for_scroll() {
        let file_path = temp_test_file_path("tui_source_scroll_context");
        let file_content = "line1\nline2\nline3\nline4\nline5\nline6\n";
        let block_content = "line3\nline4\n";
        let (mut state, _file_id, block_id) =
            build_state_with_block_file(&file_path, file_content, block_content, 2, 4);
        let node = state.navigator.tree.node(block_id);
        let snapshot = ContentNodeSnapshot::from_node(node);
        let palette = UiPalette::default();

        let content = build_block_lines(&mut state, &snapshot, &palette, 2, 80);
        let rendered = content
            .lines
            .iter()
            .map(Line::to_string)
            .collect::<Vec<_>>();

        assert_eq!(content.total_lines, 6);
        assert_eq!(rendered.len(), 6);
        assert!(rendered[0].contains("line1"));
        assert!(rendered[1].contains("line2"));
        assert!(rendered[2].contains("line3"));
        assert!(rendered[3].contains("line4"));
        assert!(rendered[5].contains("line6"));
    }

    #[test]
    fn build_file_lines_source_mode_renders_full_file_source() {
        let file_path = temp_test_file_path("tui_file_source_mode");
        let file_content = "line1\nline2\nline3\n";
        let block_content = "line2\n";
        let (mut state, file_id, _block_id) =
            build_state_with_block_file(&file_path, file_content, block_content, 1, 2);
        state.view_mode = ViewMode::Source;
        let node = state.navigator.tree.node(file_id);
        let snapshot = ContentNodeSnapshot::from_node(node);
        let palette = UiPalette::default();

        let content = build_file_lines(&mut state, &snapshot, &palette, 3, 80);
        let rendered = content
            .lines
            .iter()
            .map(Line::to_string)
            .collect::<Vec<_>>();

        assert_eq!(content.total_lines, 3);
        assert!(rendered[0].contains("line1"));
        assert_eq!(rendered[1], "line2");
        assert!(rendered[2].contains("line3"));
        assert_eq!(content.focus_row_range, Some(1..2));
    }

    #[test]
    fn build_file_lines_source_mode_focuses_changed_rows_within_selected_block() {
        let file_path = temp_test_file_path("tui_file_source_focuses_changed_rows");
        let file_content = concat!(
            "line1
",
            "line2
",
            "line3
",
            "line4
",
            "line5
",
            "line6
",
            "line7
",
            "line8 changed
",
            "line9
",
            "line10
"
        );
        let block_content = concat!(
            "line5
",
            "line6
",
            "line7
",
            "line8 changed
",
            "line9
"
        );
        let (mut state, file_id, _block_id) =
            build_state_with_block_file(&file_path, file_content, block_content, 4, 9);
        state.review_scope = ScopePreset::MainDiff;
        state.view_mode = ViewMode::Source;
        state.file_diff_cache.insert(
            PathBuf::from("src/lib.rs"),
            Ok(vcs::FileDiff::Text {
                changed_path: vcs::ChangedPath::identity(RepoPath::new("src/lib.rs").unwrap()),
                hunks: vec![vcs::DiffHunk {
                    file_path: RepoPath::new("src/lib.rs").unwrap(),
                    old_start: 1,
                    new_start: 1,
                    lines: vec![
                        vcs::DiffHunkLine::context(
                            "line1
            ",
                        ),
                        vcs::DiffHunkLine::context(
                            "line2
            ",
                        ),
                        vcs::DiffHunkLine::context(
                            "line3
            ",
                        ),
                        vcs::DiffHunkLine::context(
                            "line4
            ",
                        ),
                        vcs::DiffHunkLine::context(
                            "line5
            ",
                        ),
                        vcs::DiffHunkLine::context(
                            "line6
            ",
                        ),
                        vcs::DiffHunkLine::context(
                            "line7
            ",
                        ),
                        vcs::DiffHunkLine::removed(
                            "line8
            ",
                        ),
                        vcs::DiffHunkLine::added(
                            "line8 changed
            ",
                        ),
                        vcs::DiffHunkLine::context(
                            "line9
            ",
                        ),
                        vcs::DiffHunkLine::context(
                            "line10
            ",
                        ),
                    ],
                }],
            }),
        );
        let node = state.navigator.tree.node(file_id);
        let snapshot = ContentNodeSnapshot::from_node(node);
        let palette = UiPalette::default();

        let content = build_file_lines(&mut state, &snapshot, &palette, 5, 80);

        assert_eq!(content.focus_row_range, Some(7..8));
        assert_eq!(
            scroll_offset_for_focus_range(
                content
                    .focus_row_range
                    .as_ref()
                    .unwrap_or_else(|| panic!("expected source focus row range")),
                5,
                content.total_lines,
            ),
            5
        );
    }

    #[test]
    fn build_file_lines_source_mode_skips_git_diff_query_in_all_scope() {
        let file_path = temp_test_file_path("tui_file_source_skips_diff_in_all_scope");
        let file_content =
            "line1\nline2\nline3\nline4\nline5\nline6\nline7\nline8\nline9\nline10\n";
        let block_content = "line5\nline6\nline7\nline8\nline9\n";
        let (mut state, file_id, _block_id) =
            build_state_with_block_file(&file_path, file_content, block_content, 4, 9);
        state.review_scope = ScopePreset::All;
        state.view_mode = ViewMode::Source;
        let node = state.navigator.tree.node(file_id);
        let snapshot = ContentNodeSnapshot::from_node(node);
        let palette = UiPalette::default();

        let content = build_file_lines(&mut state, &snapshot, &palette, 5, 80);

        assert!(
            state.file_diff_cache.is_empty(),
            "Source mode in ScopePreset::All must not execute git diff queries inside draw()"
        );
        assert_eq!(content.focus_row_range, Some(4..9));
    }

    #[test]
    fn wrapped_display_metrics_account_for_context_gutter_wrapping() {
        let palette = UiPalette::default();
        let mut highlighted_line_cache = HashMap::new();
        let lines = vec![
            format_context_line(
                &mut highlighted_line_cache,
                "abcdefghijklmnop",
                &palette,
                Some(&Language::Rust),
            ),
            format_code_line(
                &mut highlighted_line_cache,
                "focus()",
                &palette,
                Some(&Language::Rust),
            ),
        ];

        let wrapped = wrap_lines_into_rows(lines, 20);

        assert_eq!(wrapped.rows.len(), 3);
        assert_eq!(wrapped.row_range(&(1..2)), Some(2..3));
    }

    #[test]
    fn build_file_lines_source_mode_stores_wrapped_display_metrics() {
        let file_path = temp_test_file_path("tui_file_source_cached_wrapped_metrics");
        let file_content = "short\nthis_is_a_very_long_source_line_that_wraps_in_a_narrow_view\n";
        let block_content = "this_is_a_very_long_source_line_that_wraps_in_a_narrow_view\n";
        let (mut state, file_id, _block_id) =
            build_state_with_block_file(&file_path, file_content, block_content, 1, 2);
        state.view_mode = ViewMode::Source;
        let node = state.navigator.tree.node(file_id);
        let snapshot = ContentNodeSnapshot::from_node(node);
        let palette = UiPalette::default();

        let content = build_file_lines(&mut state, &snapshot, &palette, 3, 12);
        let display_metrics = display_metrics_for_content(&content);

        assert!(
            content.total_lines > 2 && content.total_lines == content.lines.len(),
            "narrow source content should be stored as pre-wrapped rows"
        );
        assert_eq!(
            display_metrics,
            (content.total_lines, content.focus_row_range)
        );
    }

    /// Rows ratatui actually draws for `lines` word-wrapped at `width`.
    fn rendered_wrapped_row_count(lines: &[Line<'static>], width: u16) -> usize {
        use ratatui::widgets::Widget;
        let area = Rect::new(0, 0, width, 200);
        let mut buffer = ratatui::buffer::Buffer::empty(area);
        Paragraph::new(lines.to_vec())
            .wrap(Wrap { trim: false })
            .render(area, &mut buffer);

        buffer
            .content()
            .chunks(usize::from(width))
            .rposition(|row| row.iter().any(|cell| cell.symbol() != " "))
            .map_or(0, |last| last + 1)
    }

    #[test]
    fn source_view_metrics_match_word_wrapped_rows() {
        let file_path = temp_test_file_path("tui_source_word_wrapped_rows");
        let file_content = "aaaa bbbbbb cccccc\n";
        let (mut state, file_id, _block_id) =
            build_state_with_block_file(&file_path, file_content, file_content, 0, 1);
        state.view_mode = ViewMode::Source;
        let snapshot = ContentNodeSnapshot::from_node(state.navigator.tree.node(file_id));

        let content = build_file_lines(&mut state, &snapshot, &UiPalette::default(), 3, 10);

        assert_eq!(content.total_lines, 3);
        assert_eq!(
            rendered_wrapped_row_count(&content.lines, 10),
            content.total_lines
        );
        assert_eq!(content.focus_row_range, Some(0..3));
    }

    #[test]
    fn content_message_wraps_and_counts_rendered_rows_on_narrow_panes() {
        let keybinds = TuiKeybindsConfig::default();
        let content = content_message(
            "(Diff unavailable from external diff command)",
            Some(&keybinds),
            &UiPalette::default(),
            20,
        );
        assert!(content.total_lines > 2);
        assert_eq!(
            rendered_wrapped_row_count(&content.lines, 20),
            content.total_lines
        );
    }

    #[test]
    fn root_view_metrics_count_wrapped_scope_label_rows() {
        let mut state = build_test_state(ScopePreset::MainDiff, HashMap::new());
        state.scope_label = "pull request 1234 from a long feature branch".to_string();
        let snapshot =
            ContentNodeSnapshot::from_node(state.navigator.tree.node(state.navigator.tree.root()));

        let content = build_content_lines(&mut state, &snapshot, &UiPalette::default(), 10, 20);

        assert_eq!(
            rendered_wrapped_row_count(&content.lines, 20),
            content.total_lines
        );
    }

    #[test]
    fn root_cursor_on_last_entry_stays_visible_when_header_lines_wrap() {
        let mut builder = TreeBuilder::new();
        let root = builder.root();
        let mut visible = HashSet::new();

        for index in 0..20 {
            let path = format!("file_{index:02}.rs");
            let file = builder.add_file(
                root,
                path.clone(),
                path.clone(),
                format!("file-hash-{index}"),
                Language::Rust,
            );
            let block = test_block(format!("fn f{index}() {{}}\n"), BlockKind::Function, 0, 1);
            visible.insert(builder.add_block(
                file,
                "function".to_string(),
                path,
                block,
                Language::Rust,
            ));
        }

        let tree = builder.finalize();
        let mut state = build_test_state(ScopePreset::All, HashMap::new());
        state.review_order = ReviewOrder::from_tree(&tree, &visible);
        state.navigator = ReviewNavigator::new(tree, visible.clone())
            .unwrap_or_else(|error| panic!("failed to build navigator: {error}"));
        state.navigator.set_current(root);
        state.total_blocks = visible.len();
        state.initial_remaining_blocks = visible.len();
        state.remaining_blocks = visible.len();
        state.reviewable_nodes = visible;
        state.scope_label = "pull request 1234 from a long feature branch".to_string();
        let (width, height) = (40, 24);
        render_screen(&mut state, width, height);
        assert!(
            state.content_height > state.viewport_height,
            "the root listing must scroll for this test to exercise anything"
        );

        for _ in 0..20 {
            move_root_cursor(&mut state, 1);
        }

        let screen = render_screen(&mut state, width, height);

        assert!(
            screen.contains("file_19.rs"),
            "the selected last entry must be scrolled into view:\n{screen}"
        );
    }

    #[test]
    fn source_view_focus_on_block_past_u16_rows_is_visible() {
        let file_path = temp_test_file_path("tui_source_past_u16_rows");
        let block_line = 69_000;
        let block_content = "fn target_block_past_u16_rows() {}\n";
        let file_content = (0..70_000)
            .map(|index| {
                if index == block_line {
                    block_content.to_string()
                } else {
                    "filler\n".to_string()
                }
            })
            .collect::<String>();
        let (mut state, _file_id, _block_id) = build_state_with_block_file(
            &file_path,
            &file_content,
            block_content,
            block_line,
            block_line + 1,
        );
        state.pending_focus_scroll = true;

        let screen = render_screen(&mut state, 100, 30);

        // The header names the block too, so only look below its frame.
        let code_area = screen
            .split_once('└')
            .map_or(screen.as_str(), |(_, code)| code);
        assert!(
            code_area.contains("target_block_past_u16_rows"),
            "block beyond row 65,535 must be scrolled into view:\n{screen}"
        );
    }

    #[test]
    fn build_file_lines_diff_mode_renders_diff_rows() {
        let file_path = temp_test_file_path("tui_file_diff_mode");
        let file_content = "line1 changed\nline2\n";
        let block_content = "line1 changed\n";
        let (mut state, file_id, _block_id) =
            build_state_with_block_file(&file_path, file_content, block_content, 0, 1);
        state.view_mode = ViewMode::Diff;
        state.file_diff_cache.insert(
            PathBuf::from("src/lib.rs"),
            Ok(vcs::FileDiff::Text {
                changed_path: vcs::ChangedPath::identity(RepoPath::new("src/lib.rs").unwrap()),
                hunks: vec![vcs::DiffHunk {
                    file_path: RepoPath::new("src/lib.rs").unwrap(),
                    old_start: 1,
                    new_start: 1,
                    lines: vec![
                        vcs::DiffHunkLine::removed("line1\n"),
                        vcs::DiffHunkLine::added("line1 changed\n"),
                        vcs::DiffHunkLine::context("line2\n"),
                    ],
                }],
            }),
        );
        let node = state.navigator.tree.node(file_id);
        let snapshot = ContentNodeSnapshot::from_node(node);
        let palette = UiPalette::default();

        let content = build_file_lines(&mut state, &snapshot, &palette, 3, 80);
        let rendered = content
            .lines
            .iter()
            .map(Line::to_string)
            .collect::<Vec<_>>();

        assert_eq!(content.total_lines, 3);
        assert_eq!(
            rendered,
            vec![
                format_diff_overlay_row(
                    &vcs::DiffLine {
                        kind: vcs::DiffLineKind::Removed,
                        old_line: Some(1),
                        new_line: None,
                        text: "line1".to_string(),
                        is_focus: true,
                    },
                    TuiDiffLineNumbers::Disabled,
                ),
                format_diff_overlay_row(
                    &vcs::DiffLine {
                        kind: vcs::DiffLineKind::Added,
                        old_line: None,
                        new_line: Some(1),
                        text: "line1 changed".to_string(),
                        is_focus: true,
                    },
                    TuiDiffLineNumbers::Disabled,
                ),
                format_diff_overlay_row(
                    &vcs::DiffLine {
                        kind: vcs::DiffLineKind::Context,
                        old_line: Some(2),
                        new_line: Some(2),
                        text: "line2".to_string(),
                        is_focus: false,
                    },
                    TuiDiffLineNumbers::Disabled,
                ),
            ]
        );
    }

    #[test]
    fn rendered_comment_capture_source_uses_scrollbar_adjusted_boundary_rows() {
        let file_path = temp_test_file_path("tui_scrollbar_boundary_source");
        let file_content = "first\nabcdefgh\nlast\n";
        let (mut state, _file_id, block_id) =
            build_state_with_block_file(&file_path, file_content, file_content, 0, 3);
        state.review_scope = ScopePreset::Commit {
            id: "1111111111111111111111111111111111111111".to_string(),
            summary: String::new(),
        };
        state.view_mode = ViewMode::Source;
        state.code_rect = Rect {
            x: 0,
            y: 0,
            width: 8,
            height: 2,
        };
        let snapshot = ContentNodeSnapshot::from_node(state.navigator.tree.node(block_id));
        let full_width_content =
            build_block_lines(&mut state, &snapshot, &UiPalette::default(), 2, 8);
        assert_eq!(full_width_content.total_lines, 3);
        let content = build_block_lines(&mut state, &snapshot, &UiPalette::default(), 2, 7);
        assert_eq!(content.total_lines, 4);
        state.content_height = usize_to_u16_saturating(content.total_lines);
        state.viewport_height = 2;
        state.scroll_offset = 2;
        state.rendered_comment_capture = rendered_comment_capture_for_content(
            block_id,
            &content,
            state.scroll_offset,
            state.viewport_height,
            state.content_height,
        );

        let expected_fingerprint =
            fingerprint_and_target_kind_for_node(state.navigator.tree.node(block_id)).0;
        let params = node_mark_params(
            &mut state,
            block_id,
            Verdict::Comment,
            Some("note".to_string()),
        )
        .unwrap_or_else(|error| panic!("expected source comment params: {error}"));

        assert_eq!(params.fingerprint, expected_fingerprint);
        assert_eq!(
            params.comment_scope,
            Some(crate::store::CommentScope {
                start_line: 1,
                end_line: 3,
            })
        );
        assert_eq!(params.comment_context.as_deref(), Some("abcdefgh\nlast"));
        assert_eq!(
            params.comment_anchor,
            Some(CommentAnchor::Source(SourceCommentAnchor {
                revision: CommitId::new("1111111111111111111111111111111111111111").unwrap(),
                path: RepoPath::new("src/lib.rs").unwrap(),
                start_line: 1,
                end_line: 3,
            }))
        );
    }

    #[test]
    fn rendered_comment_capture_diff_uses_scrollbar_adjusted_boundary_rows() {
        let file_path = temp_test_file_path("tui_scrollbar_boundary_diff");
        let file_content = "pre\nnew\npost\n";
        let (mut state, _file_id, block_id) =
            build_state_with_block_file(&file_path, file_content, file_content, 0, 3);
        state.review_scope = ScopePreset::Commit {
            id: "2222222222222222222222222222222222222222".to_string(),
            summary: String::new(),
        };
        state.view_mode = ViewMode::Diff;
        state.code_rect = Rect {
            x: 0,
            y: 0,
            width: 10,
            height: 2,
        };
        state.file_diff_cache.insert(
            PathBuf::from("src/lib.rs"),
            Ok(vcs::FileDiff::Text {
                changed_path: vcs::ChangedPath::identity(RepoPath::new("src/lib.rs").unwrap()),
                hunks: vec![vcs::DiffHunk {
                    file_path: RepoPath::new("src/lib.rs").unwrap(),
                    old_start: 1,
                    new_start: 1,
                    lines: vec![
                        vcs::DiffHunkLine::context("pre\n"),
                        vcs::DiffHunkLine::removed("abcdefgh\n"),
                        vcs::DiffHunkLine::added("new\n"),
                        vcs::DiffHunkLine::context("post\n"),
                    ],
                }],
            }),
        );
        let snapshot = ContentNodeSnapshot::from_node(state.navigator.tree.node(block_id));
        let full_width_content =
            build_block_lines(&mut state, &snapshot, &UiPalette::default(), 2, 10);
        assert_eq!(full_width_content.total_lines, 4);
        let content = build_block_lines(&mut state, &snapshot, &UiPalette::default(), 2, 9);
        assert_eq!(content.total_lines, 5);
        state.content_height = usize_to_u16_saturating(content.total_lines);
        state.viewport_height = 2;
        state.scroll_offset = 2;
        state.rendered_comment_capture = rendered_comment_capture_for_content(
            block_id,
            &content,
            state.scroll_offset,
            state.viewport_height,
            state.content_height,
        );

        let expected_fingerprint =
            fingerprint_and_target_kind_for_node(state.navigator.tree.node(block_id)).0;
        let params = node_mark_params(
            &mut state,
            block_id,
            Verdict::Comment,
            Some("note".to_string()),
        )
        .unwrap_or_else(|error| panic!("expected diff comment params: {error}"));

        assert_eq!(params.fingerprint, expected_fingerprint);
        assert_eq!(
            params.comment_scope,
            Some(crate::store::CommentScope {
                start_line: 1,
                end_line: 2,
            })
        );
        assert_eq!(params.comment_context.as_deref(), Some("- abcdefgh\n+ new"));
        assert_eq!(
            params.comment_anchor,
            Some(CommentAnchor::Diff(DiffCommentAnchor {
                revision: CommitId::new("2222222222222222222222222222222222222222").unwrap(),
                path: RepoPath::new("src/lib.rs").unwrap(),
                rows: vec![
                    DiffCommentAnchorRow {
                        kind: CommentAnchorDiffLineKind::Removed,
                        old_line: Some(2),
                        new_line: None,
                    },
                    DiffCommentAnchorRow {
                        kind: CommentAnchorDiffLineKind::Added,
                        old_line: None,
                        new_line: Some(2),
                    },
                ],
            }))
        );
    }

    #[test]
    fn rendered_comment_capture_source_no_scroll_anchors_full_target() {
        let file_path = temp_test_file_path("tui_no_scroll_source");
        let file_content = "first\nabcdefgh\nlast\n";
        let (mut state, _file_id, block_id) =
            build_state_with_block_file(&file_path, file_content, file_content, 0, 3);
        state.review_scope = ScopePreset::Commit {
            id: "1111111111111111111111111111111111111111".to_string(),
            summary: String::new(),
        };
        state.view_mode = ViewMode::Source;
        state.code_rect = Rect {
            x: 0,
            y: 0,
            width: 8,
            height: 4,
        };
        let snapshot = ContentNodeSnapshot::from_node(state.navigator.tree.node(block_id));
        let content = build_block_lines(&mut state, &snapshot, &UiPalette::default(), 4, 8);
        assert_eq!(content.total_lines, 3);
        state.content_height = usize_to_u16_saturating(content.total_lines);
        state.viewport_height = 4;
        state.rendered_comment_capture = rendered_comment_capture_for_content(
            block_id,
            &content,
            state.scroll_offset,
            state.viewport_height,
            state.content_height,
        );

        let params = node_mark_params(
            &mut state,
            block_id,
            Verdict::Comment,
            Some("note".to_string()),
        )
        .unwrap_or_else(|error| panic!("expected source comment params: {error}"));

        assert!(params.comment_scope.is_none());
        assert!(params.comment_context.is_none());
        assert_eq!(
            params.comment_anchor,
            Some(CommentAnchor::Source(SourceCommentAnchor {
                revision: CommitId::new("1111111111111111111111111111111111111111").unwrap(),
                path: RepoPath::new("src/lib.rs").unwrap(),
                start_line: 0,
                end_line: 3,
            }))
        );
    }

    #[test]
    fn rendered_comment_capture_diff_no_scroll_anchors_full_target() {
        let file_path = temp_test_file_path("tui_no_scroll_diff");
        let file_content = "pre\nnew\npost\n";
        let (mut state, _file_id, block_id) =
            build_state_with_block_file(&file_path, file_content, file_content, 0, 3);
        state.review_scope = ScopePreset::Commit {
            id: "2222222222222222222222222222222222222222".to_string(),
            summary: String::new(),
        };
        state.view_mode = ViewMode::Diff;
        state.code_rect = Rect {
            x: 0,
            y: 0,
            width: 10,
            height: 5,
        };
        state.file_diff_cache.insert(
            PathBuf::from("src/lib.rs"),
            Ok(vcs::FileDiff::Text {
                changed_path: vcs::ChangedPath::identity(RepoPath::new("src/lib.rs").unwrap()),
                hunks: vec![vcs::DiffHunk {
                    file_path: RepoPath::new("src/lib.rs").unwrap(),
                    old_start: 1,
                    new_start: 1,
                    lines: vec![
                        vcs::DiffHunkLine::context("pre\n"),
                        vcs::DiffHunkLine::removed("abcdefgh\n"),
                        vcs::DiffHunkLine::added("new\n"),
                        vcs::DiffHunkLine::context("post\n"),
                    ],
                }],
            }),
        );
        let snapshot = ContentNodeSnapshot::from_node(state.navigator.tree.node(block_id));
        let content = build_block_lines(&mut state, &snapshot, &UiPalette::default(), 5, 10);
        assert_eq!(content.total_lines, 4);
        state.content_height = usize_to_u16_saturating(content.total_lines);
        state.viewport_height = 5;
        state.rendered_comment_capture = rendered_comment_capture_for_content(
            block_id,
            &content,
            state.scroll_offset,
            state.viewport_height,
            state.content_height,
        );

        let params = node_mark_params(
            &mut state,
            block_id,
            Verdict::Comment,
            Some("note".to_string()),
        )
        .unwrap_or_else(|error| panic!("expected diff comment params: {error}"));

        assert!(params.comment_scope.is_none());
        assert!(params.comment_context.is_none());
        assert_eq!(
            params.comment_anchor,
            Some(CommentAnchor::Diff(DiffCommentAnchor {
                revision: CommitId::new("2222222222222222222222222222222222222222").unwrap(),
                path: RepoPath::new("src/lib.rs").unwrap(),
                rows: vec![
                    DiffCommentAnchorRow {
                        kind: CommentAnchorDiffLineKind::Context,
                        old_line: Some(1),
                        new_line: Some(1),
                    },
                    DiffCommentAnchorRow {
                        kind: CommentAnchorDiffLineKind::Removed,
                        old_line: Some(2),
                        new_line: None,
                    },
                    DiffCommentAnchorRow {
                        kind: CommentAnchorDiffLineKind::Added,
                        old_line: None,
                        new_line: Some(2),
                    },
                    DiffCommentAnchorRow {
                        kind: CommentAnchorDiffLineKind::Context,
                        old_line: Some(3),
                        new_line: Some(3),
                    },
                ],
            }))
        );
    }

    #[test]
    fn rendered_comment_capture_for_source_content_uses_scrolled_logical_lines() {
        let file_path = temp_test_file_path("tui_comment_scope_source");
        let file_lines = (1..=12)
            .map(|index| format!("scope_line_{index:02}"))
            .collect::<Vec<_>>();
        let file_content = format!("{}\n", file_lines.join("\n"));
        let (mut state, _file_id, block_id) = build_state_with_block_file(
            &file_path,
            &file_content,
            &file_content,
            0,
            file_lines.len(),
        );
        let snapshot = ContentNodeSnapshot::from_node(state.navigator.tree.node(block_id));
        let content = build_block_lines(&mut state, &snapshot, &UiPalette::default(), 6, 40);
        let capture = rendered_comment_capture_for_content(block_id, &content, 3, 4, 12)
            .unwrap_or_else(|| panic!("expected rendered comment capture"));

        assert_eq!(capture.node_id, block_id);
        assert_eq!(
            capture.presentation,
            CommentPresentation::Scoped {
                scope: crate::store::CommentScope {
                    start_line: 3,
                    end_line: 7,
                },
                context: file_lines[3..7].join("\n"),
            }
        );
        assert_eq!(
            capture.anchor,
            CommentAnchorSelection::Source {
                start_line: 3,
                end_line: 7,
            }
        );
    }

    #[test]
    fn rendered_comment_capture_for_diff_content_uses_scrolled_diff_rows() {
        let file_path = temp_test_file_path("tui_comment_scope_diff");
        let file_lines = (1..=8)
            .map(|index| format!("diff_line_{index:02}"))
            .collect::<Vec<_>>();
        let file_content = format!("{}\n", file_lines.join("\n"));
        let (mut state, _file_id, block_id) = build_state_with_block_file(
            &file_path,
            &file_content,
            &file_content,
            0,
            file_lines.len(),
        );
        state.view_mode = ViewMode::Diff;
        state.file_diff_cache.insert(
            PathBuf::from("src/lib.rs"),
            Ok(vcs::FileDiff::Text {
                changed_path: vcs::ChangedPath::identity(RepoPath::new("src/lib.rs").unwrap()),
                hunks: vec![vcs::DiffHunk {
                    file_path: RepoPath::new("src/lib.rs").unwrap(),
                    old_start: 1,
                    new_start: 1,
                    lines: file_lines
                        .iter()
                        .map(|line| vcs::DiffHunkLine::context(format!("{line}\n")))
                        .collect::<Vec<_>>(),
                }],
            }),
        );
        let snapshot = ContentNodeSnapshot::from_node(state.navigator.tree.node(block_id));
        let content = build_block_lines(&mut state, &snapshot, &UiPalette::default(), 6, 80);
        let capture = rendered_comment_capture_for_content(block_id, &content, 2, 3, 8)
            .unwrap_or_else(|| panic!("expected rendered comment capture"));
        let expected_context = (3..=5)
            .map(|index| {
                format_diff_overlay_row(
                    &vcs::DiffLine {
                        kind: vcs::DiffLineKind::Context,
                        old_line: Some(index),
                        new_line: Some(index),
                        text: format!("diff_line_{index:02}"),
                        is_focus: false,
                    },
                    TuiDiffLineNumbers::Disabled,
                )
            })
            .collect::<Vec<_>>()
            .join("\n");

        assert_eq!(capture.node_id, block_id);
        assert_eq!(
            capture.presentation,
            CommentPresentation::Scoped {
                scope: crate::store::CommentScope {
                    start_line: 2,
                    end_line: 5,
                },
                context: expected_context,
            }
        );
        assert_eq!(
            capture.anchor,
            CommentAnchorSelection::Diff {
                rows: vec![
                    DiffCommentAnchorRow {
                        kind: CommentAnchorDiffLineKind::Context,
                        old_line: Some(3),
                        new_line: Some(3),
                    },
                    DiffCommentAnchorRow {
                        kind: CommentAnchorDiffLineKind::Context,
                        old_line: Some(4),
                        new_line: Some(4),
                    },
                    DiffCommentAnchorRow {
                        kind: CommentAnchorDiffLineKind::Context,
                        old_line: Some(5),
                        new_line: Some(5),
                    },
                ],
            }
        );
    }

    fn commit_rust_lib(repo_root: &Path, content: &str, message: &str) {
        fs::create_dir_all(repo_root.join("src"))
            .unwrap_or_else(|error| panic!("failed to create src: {error}"));
        fs::write(repo_root.join("src/lib.rs"), content)
            .unwrap_or_else(|error| panic!("failed to write src/lib.rs: {error}"));
        run_git(repo_root, &["add", "."]);
        run_git(repo_root, &["commit", "-qm", message]);
    }

    /// The TUI state for `scope` over the repository in the current directory.
    fn repo_review_state(scope: ScopePreset, only: &[BlockKind]) -> AppState {
        let filters = TrueflowConfig::default().review.resolve_filters(only, &[]);
        let review = load_review_state(&scope, &filters, &ScanOptions::default())
            .unwrap_or_else(|error| panic!("failed to collect review: {error}"));
        let context = TrueflowContext::new(Cli::parse_from(["trueflow", "tui"]));

        build_review_state(
            &context,
            review,
            scope,
            ReviewStateBuildOptions {
                confirm_batch: BatchConfirmPolicy::Never,
                block_diff_focus_mode: vcs::BlockDiffFocusMode::WholeBlock,
                diff_line_numbers: TuiDiffLineNumbers::Disabled,
                keybinds: TuiKeybindsConfig::default(),
                scope_label: "test".to_string(),
                initial_view_mode: ViewMode::Source,
                speed_read_config: TuiSpeedReadConfig::default(),
                speed_read_defaults: SpeedReadDefaultsWriter::in_dir(PathBuf::from(".")),
                ai: TuiAiState::empty(),
            },
        )
        .unwrap_or_else(|error| panic!("failed to build review state: {error}"))
    }

    /// Approves `node_id` as the TUI does and appends what it marks to the
    /// review store in the current directory.
    fn approve_and_store(state: &mut AppState, node_id: TreeNodeId) -> Vec<mark::MarkParams> {
        let action = PendingAction::from_node(&state.navigator.tree, node_id, Verdict::Approved);
        let mut marked = Vec::new();
        execute_action_with(state, action, |batch| {
            marked.extend(batch);
            Ok(())
        })
        .unwrap_or_else(|error| panic!("approval failed: {error}"));
        let store = FileStore::new().unwrap_or_else(|error| panic!("no store: {error}"));

        for params in &marked {
            let target = params
                .target_kind
                .unwrap_or_else(|| panic!("TUI marks name their target kind"))
                .parse_target(&params.fingerprint)
                .unwrap_or_else(|error| panic!("invalid target: {error}"));
            let mut record = Record::new(
                target,
                params.check.clone(),
                params.verdict.clone(),
                Identity::Email {
                    email: "test@example.com".to_string(),
                },
                RepoRef::Unknown,
                BlockState::Committed,
            );
            record.path_hint = params.path.clone();
            record.line_hint = params.line;
            store
                .append(&record)
                .unwrap_or_else(|error| panic!("failed to store record: {error}"));
        }

        marked
    }

    /// The first lines of the blocks an unfiltered full review leaves pending.
    fn pending_block_heads_in_full_review() -> Vec<String> {
        let filters = TrueflowConfig::default().review.resolve_filters(&[], &[]);

        load_review_summary(&ScopePreset::All, &filters, &ScanOptions::default())
            .unwrap_or_else(|error| panic!("failed to collect full review: {error}"))
            .files
            .into_iter()
            .flat_map(|file| file.blocks)
            .map(|unreviewed| {
                unreviewed
                    .block
                    .content
                    .lines()
                    .next()
                    .unwrap_or_default()
                    .to_string()
            })
            .collect()
    }

    fn file_node(state: &AppState, path: &str) -> TreeNodeId {
        state
            .navigator
            .tree
            .find_by_path(path)
            .unwrap_or_else(|| panic!("expected a node for {path}"))
    }

    #[test]
    fn batch_file_approval_in_main_diff_leaves_unchanged_blocks_pending() {
        let repo_root = temp_git_repo("tui_batch_file_approval_main_diff");
        let unchanged = "pub fn unchanged() -> u32 {\n    1\n}\n";
        commit_rust_lib(
            &repo_root,
            &format!("{unchanged}\npub fn changed() -> u32 {{\n    2\n}}\n"),
            "base",
        );
        run_git(&repo_root, &["branch", "-M", "main"]);
        run_git(&repo_root, &["switch", "-qc", "feature"]);
        commit_rust_lib(
            &repo_root,
            &format!("{unchanged}\npub fn changed() -> u32 {{\n    3\n}}\n"),
            "change one function",
        );
        let _cwd = CurrentDirGuard::push(&repo_root);
        let mut state = repo_review_state(ScopePreset::MainDiff, &[]);
        let file = file_node(&state, "src/lib.rs");

        approve_and_store(&mut state, file);

        assert_eq!(
            pending_block_heads_in_full_review(),
            vec!["pub fn unchanged() -> u32 {".to_string()],
            "approving the diff's file node must cover only the changed block"
        );
    }

    #[test]
    fn batch_file_approval_under_only_filter_leaves_filtered_blocks_pending() {
        let repo_root = temp_git_repo("tui_batch_file_approval_only_filter");
        commit_rust_lib(
            &repo_root,
            "pub struct Config {\n    pub size: u32,\n}\n\npub fn first() -> u32 {\n    1\n}\n\npub fn second() -> u32 {\n    2\n}\n",
            "base",
        );
        let _cwd = CurrentDirGuard::push(&repo_root);
        let mut state = repo_review_state(ScopePreset::All, &[BlockKind::Function]);
        let file = file_node(&state, "src/lib.rs");

        approve_and_store(&mut state, file);

        assert_eq!(
            pending_block_heads_in_full_review(),
            vec!["pub struct Config {".to_string()],
            "approving the file under --only function must not cover the struct"
        );
    }

    #[test]
    fn batch_file_approval_of_fully_shown_file_records_the_file() {
        let repo_root = temp_git_repo("tui_batch_file_approval_full_scope");
        commit_rust_lib(
            &repo_root,
            "pub fn first() -> u32 {\n    1\n}\n\npub fn second() -> u32 {\n    2\n}\n",
            "base",
        );
        let _cwd = CurrentDirGuard::push(&repo_root);
        let mut state = repo_review_state(ScopePreset::All, &[]);
        let file = file_node(&state, "src/lib.rs");

        let marked = approve_and_store(&mut state, file);

        assert_eq!(
            marked
                .iter()
                .map(|params| params.target_kind)
                .collect::<Vec<_>>(),
            vec![Some(ReviewTargetKind::File)]
        );
        assert_eq!(pending_block_heads_in_full_review(), Vec::<String>::new());
    }

    #[test]
    fn mark_params_for_action_persists_source_comment_anchor_for_visible_source_block() {
        let file_path = temp_test_file_path("tui_source_comment_anchor");
        let file_content = "fn demo() {\n    alpha();\n    beta();\n}\n";
        let (mut state, _file_id, block_id) =
            build_state_with_block_file(&file_path, file_content, file_content, 0, 4);
        state.review_scope = ScopePreset::Commit {
            id: "1111111111111111111111111111111111111111".to_string(),
            summary: String::new(),
        };
        state.view_mode = ViewMode::Source;
        state.code_rect = Rect {
            x: 0,
            y: 0,
            width: 80,
            height: 20,
        };
        let node = state.navigator.tree.node(block_id);
        let snapshot = ContentNodeSnapshot::from_node(node);
        let palette = UiPalette::default();
        let content = build_block_lines(&mut state, &snapshot, &palette, 20, 80);
        state.content_height = usize_to_u16_saturating(content.total_lines);
        state.viewport_height = 20;
        state.rendered_comment_capture = rendered_comment_capture_for_content(
            block_id,
            &content,
            state.scroll_offset,
            state.viewport_height,
            state.content_height,
        );

        let params = node_mark_params(
            &mut state,
            block_id,
            Verdict::Comment,
            Some("note".to_string()),
        )
        .unwrap_or_else(|error| panic!("expected source comment params: {error}"));

        assert!(params.comment_scope.is_none());
        assert!(params.comment_context.is_none());
        assert_eq!(
            params.comment_anchor,
            Some(CommentAnchor::Source(SourceCommentAnchor {
                revision: crate::store::CommitId::new("1111111111111111111111111111111111111111")
                    .unwrap(),
                path: RepoPath::new("src/lib.rs").unwrap(),
                start_line: 0,
                end_line: 4,
            }))
        );
    }

    #[test]
    fn review_scope_revision_resolves_symbolic_commit_scope_for_comment_anchors() {
        let repo_root = temp_git_repo("tui_symbolic_commit_anchor_revision");
        fs::write(repo_root.join("lib.rs"), "pub fn demo() {}\n")
            .unwrap_or_else(|error| panic!("failed to write fixture file: {error}"));
        run_git(&repo_root, &["add", "."]);
        run_git(&repo_root, &["commit", "-m", "Initial"]);
        let expected_revision =
            CommitId::new(run_git_stdout(&repo_root, &["rev-parse", "HEAD"]).trim())
                .unwrap_or_else(|error| panic!("expected valid fixture revision: {error}"));

        let mut state = build_test_state(
            ScopePreset::Commit {
                id: "HEAD".to_string(),
                summary: String::new(),
            },
            HashMap::new(),
        );
        state.repo_root = Some(repo_root);

        let revision = review_scope_revision(&state)
            .unwrap_or_else(|error| panic!("expected symbolic commit scope to resolve: {error}"));

        assert_eq!(revision, Some(expected_revision));
    }

    #[test]
    fn review_scope_revision_resolves_symbolic_revision_range_end_for_comment_anchors() {
        let repo_root = temp_git_repo("tui_symbolic_range_anchor_revision");
        fs::write(repo_root.join("lib.rs"), "pub fn demo() -> u8 { 1 }\n")
            .unwrap_or_else(|error| panic!("failed to write fixture file: {error}"));
        run_git(&repo_root, &["add", "."]);
        run_git(&repo_root, &["commit", "-m", "Initial"]);
        fs::write(repo_root.join("lib.rs"), "pub fn demo() -> u8 { 2 }\n")
            .unwrap_or_else(|error| panic!("failed to update fixture file: {error}"));
        run_git(&repo_root, &["add", "."]);
        run_git(&repo_root, &["commit", "-m", "Update"]);
        let expected_revision =
            CommitId::new(run_git_stdout(&repo_root, &["rev-parse", "HEAD"]).trim())
                .unwrap_or_else(|error| panic!("expected valid fixture revision: {error}"));

        let mut state = build_test_state(
            ScopePreset::RevisionRange {
                start: "HEAD~1".to_string(),
                end: "HEAD".to_string(),
            },
            HashMap::new(),
        );
        state.repo_root = Some(repo_root);

        let revision = review_scope_revision(&state).unwrap_or_else(|error| {
            panic!("expected symbolic revision range end to resolve: {error}")
        });

        assert_eq!(revision, Some(expected_revision));
    }

    #[test]
    fn mark_params_for_action_resolves_symbolic_scope_for_source_comment_anchor() {
        let repo_root = temp_git_repo("tui_symbolic_source_comment_anchor");
        fs::write(repo_root.join("lib.rs"), "pub fn demo() {}\n")
            .unwrap_or_else(|error| panic!("failed to write fixture file: {error}"));
        run_git(&repo_root, &["add", "."]);
        run_git(&repo_root, &["commit", "-m", "Initial"]);
        let expected_revision =
            CommitId::new(run_git_stdout(&repo_root, &["rev-parse", "HEAD"]).trim())
                .unwrap_or_else(|error| panic!("expected valid fixture revision: {error}"));

        let file_path = temp_test_file_path("tui_symbolic_source_comment_anchor");
        let file_content = "fn demo() {\n    alpha();\n}\n";
        let (mut state, _file_id, block_id) =
            build_state_with_block_file(&file_path, file_content, file_content, 0, 3);
        state.review_scope = ScopePreset::Commit {
            id: "HEAD".to_string(),
            summary: String::new(),
        };
        state.repo_root = Some(repo_root);
        state.view_mode = ViewMode::Source;
        state.code_rect = Rect {
            x: 0,
            y: 0,
            width: 80,
            height: 20,
        };
        let node = state.navigator.tree.node(block_id);
        let snapshot = ContentNodeSnapshot::from_node(node);
        let palette = UiPalette::default();
        let content = build_block_lines(&mut state, &snapshot, &palette, 20, 80);
        state.content_height = usize_to_u16_saturating(content.total_lines);
        state.viewport_height = 20;
        state.rendered_comment_capture = rendered_comment_capture_for_content(
            block_id,
            &content,
            state.scroll_offset,
            state.viewport_height,
            state.content_height,
        );

        let params = node_mark_params(
            &mut state,
            block_id,
            Verdict::Comment,
            Some("note".to_string()),
        )
        .unwrap_or_else(|error| panic!("expected symbolic source comment params: {error}"));

        assert_eq!(
            params.comment_anchor,
            Some(CommentAnchor::Source(SourceCommentAnchor {
                revision: expected_revision,
                path: RepoPath::new("src/lib.rs").unwrap(),
                start_line: 0,
                end_line: 3,
            }))
        );
    }

    #[test]
    fn mark_params_for_action_persists_diff_comment_anchor_rows() {
        let file_path = temp_test_file_path("tui_diff_comment_anchor");
        let block_content = "fn demo() {\n    new();\n}\n";
        let (mut state, _file_id, block_id) =
            build_state_with_block_file(&file_path, block_content, block_content, 0, 3);
        state.review_scope = ScopePreset::Commit {
            id: "2222222222222222222222222222222222222222".to_string(),
            summary: String::new(),
        };
        state.view_mode = ViewMode::Diff;
        state.code_rect = Rect {
            x: 0,
            y: 0,
            width: 80,
            height: 20,
        };
        state.file_diff_cache.insert(
            PathBuf::from("src/lib.rs"),
            Ok(vcs::FileDiff::Text {
                changed_path: vcs::ChangedPath::identity(RepoPath::new("src/lib.rs").unwrap()),
                hunks: vec![vcs::DiffHunk {
                    file_path: RepoPath::new("src/lib.rs").unwrap(),
                    old_start: 1,
                    new_start: 1,
                    lines: vec![
                        vcs::DiffHunkLine::context("fn demo() {\n"),
                        vcs::DiffHunkLine::removed("    old();\n"),
                        vcs::DiffHunkLine::added("    new();\n"),
                        vcs::DiffHunkLine::context("}\n"),
                    ],
                }],
            }),
        );
        let node = state.navigator.tree.node(block_id);
        let snapshot = ContentNodeSnapshot::from_node(node);
        let palette = UiPalette::default();
        let content = build_block_lines(&mut state, &snapshot, &palette, 20, 80);
        state.content_height = usize_to_u16_saturating(content.total_lines);
        state.viewport_height = 20;
        state.rendered_comment_capture = rendered_comment_capture_for_content(
            block_id,
            &content,
            state.scroll_offset,
            state.viewport_height,
            state.content_height,
        );

        let params = node_mark_params(
            &mut state,
            block_id,
            Verdict::Comment,
            Some("note".to_string()),
        )
        .unwrap_or_else(|error| panic!("expected diff comment params: {error}"));

        assert_eq!(
            params.comment_anchor,
            Some(CommentAnchor::Diff(DiffCommentAnchor {
                revision: crate::store::CommitId::new("2222222222222222222222222222222222222222")
                    .unwrap(),
                path: RepoPath::new("src/lib.rs").unwrap(),
                rows: vec![
                    DiffCommentAnchorRow {
                        kind: CommentAnchorDiffLineKind::Context,
                        old_line: Some(1),
                        new_line: Some(1),
                    },
                    DiffCommentAnchorRow {
                        kind: CommentAnchorDiffLineKind::Removed,
                        old_line: Some(2),
                        new_line: None,
                    },
                    DiffCommentAnchorRow {
                        kind: CommentAnchorDiffLineKind::Added,
                        old_line: None,
                        new_line: Some(2),
                    },
                    DiffCommentAnchorRow {
                        kind: CommentAnchorDiffLineKind::Context,
                        old_line: Some(3),
                        new_line: Some(3),
                    },
                ],
            }))
        );
    }

    #[test]
    fn build_file_lines_diff_mode_can_render_old_new_line_numbers() {
        let file_path = temp_test_file_path("tui_file_diff_mode_old_new");
        let file_content = "line1\nline2\n";
        let block_content = "line1\n";
        let (mut state, file_id, _block_id) =
            build_state_with_block_file(&file_path, file_content, block_content, 0, 1);
        state.view_mode = ViewMode::Diff;
        state.diff_line_numbers = TuiDiffLineNumbers::OldNew;
        state.file_diff_cache.insert(
            PathBuf::from("src/lib.rs"),
            Ok(vcs::FileDiff::Text {
                changed_path: vcs::ChangedPath::identity(RepoPath::new("src/lib.rs").unwrap()),
                hunks: vec![vcs::DiffHunk {
                    file_path: RepoPath::new("src/lib.rs").unwrap(),
                    old_start: 1,
                    new_start: 1,
                    lines: vec![
                        vcs::DiffHunkLine::removed("line1\n"),
                        vcs::DiffHunkLine::added("line1 changed\n"),
                        vcs::DiffHunkLine::context("line2\n"),
                    ],
                }],
            }),
        );
        let node = state.navigator.tree.node(file_id);
        let snapshot = ContentNodeSnapshot::from_node(node);
        let palette = UiPalette::default();

        let content = build_file_lines(&mut state, &snapshot, &palette, 3, 80);
        let rendered = content
            .lines
            .iter()
            .map(Line::to_string)
            .collect::<Vec<_>>();

        assert_eq!(
            rendered,
            vec![
                format_diff_overlay_row(
                    &vcs::DiffLine {
                        kind: vcs::DiffLineKind::Removed,
                        old_line: Some(1),
                        new_line: None,
                        text: "line1".to_string(),
                        is_focus: true,
                    },
                    TuiDiffLineNumbers::OldNew,
                ),
                format_diff_overlay_row(
                    &vcs::DiffLine {
                        kind: vcs::DiffLineKind::Added,
                        old_line: None,
                        new_line: Some(1),
                        text: "line1 changed".to_string(),
                        is_focus: true,
                    },
                    TuiDiffLineNumbers::OldNew,
                ),
                format_diff_overlay_row(
                    &vcs::DiffLine {
                        kind: vcs::DiffLineKind::Context,
                        old_line: Some(2),
                        new_line: Some(2),
                        text: "line2".to_string(),
                        is_focus: false,
                    },
                    TuiDiffLineNumbers::OldNew,
                ),
            ]
        );
    }

    #[test]
    fn build_file_lines_diff_mode_uses_compact_gutter_when_code_width_is_narrow() {
        let file_path = temp_test_file_path("tui_file_diff_mode_narrow_gutter");
        let file_content =
            "fn demo() {\n    let value = \"this_is_a_very_long_changed_line\";\n}\n";
        let block_content = file_content;
        let (mut state, file_id, _block_id) =
            build_state_with_block_file(&file_path, file_content, block_content, 0, 3);
        state.view_mode = ViewMode::Diff;
        state.file_diff_cache.insert(
            PathBuf::from("src/lib.rs"),
            Ok(vcs::FileDiff::Text {
                changed_path: vcs::ChangedPath::identity(RepoPath::new("src/lib.rs").unwrap()),
                hunks: vec![vcs::DiffHunk {
                    file_path: RepoPath::new("src/lib.rs").unwrap(),
                    old_start: 1,
                    new_start: 1,
                    lines: vec![
                        vcs::DiffHunkLine::context("fn demo() {\n"),
                        vcs::DiffHunkLine::removed("    let value = \"short\";\n"),
                        vcs::DiffHunkLine::added(
                            "    let value = \"this_is_a_very_long_changed_line\";\n",
                        ),
                        vcs::DiffHunkLine::context("}\n"),
                    ],
                }],
            }),
        );
        let node = state.navigator.tree.node(file_id);
        let snapshot = ContentNodeSnapshot::from_node(node);
        let palette = UiPalette::default();

        let content = build_file_lines(&mut state, &snapshot, &palette, 3, 12);
        let rendered = content
            .lines
            .iter()
            .map(Line::to_string)
            .collect::<Vec<_>>();

        assert!(
            rendered.iter().any(|line| line.starts_with('-')),
            "expected compact removed gutter in narrow diff mode: {rendered:?}"
        );
        assert!(
            rendered.iter().any(|line| line.starts_with('+')),
            "expected compact added gutter in narrow diff mode: {rendered:?}"
        );
        assert!(
            rendered.iter().all(|line| line.trim() != "2"),
            "did not expect wrapped rows to split line-number gutters: {rendered:?}"
        );
    }

    #[test]
    fn build_file_lines_diff_mode_shows_no_changes_hint() {
        let file_path = temp_test_file_path("tui_file_diff_empty");
        let file_content = "line1\nline2\n";
        let block_content = "line1\n";
        let (mut state, file_id, _block_id) =
            build_state_with_block_file(&file_path, file_content, block_content, 0, 1);
        state.view_mode = ViewMode::Diff;
        state.file_diff_cache.insert(
            PathBuf::from("src/lib.rs"),
            Ok(vcs::FileDiff::NoTextChanges {
                changed_path: vcs::ChangedPath::identity(RepoPath::new("src/lib.rs").unwrap()),
            }),
        );
        let node = state.navigator.tree.node(file_id);
        let snapshot = ContentNodeSnapshot::from_node(node);
        let palette = UiPalette::default();

        let content = build_file_lines(&mut state, &snapshot, &palette, 3, 80);
        let rendered = content
            .lines
            .iter()
            .map(Line::to_string)
            .collect::<Vec<_>>();

        assert_eq!(content.total_lines, 2);
        assert_eq!(
            rendered,
            vec!["(No diff changes in this file)", "Press [m] to view source"]
        );
    }

    #[test]
    fn build_file_lines_diff_mode_uses_configured_toggle_view_key_for_source_hint() {
        let file_path = temp_test_file_path("tui_file_diff_toggle_hint");
        let file_content = "line1\nline2\n";
        let block_content = "line1\n";
        let (mut state, file_id, _block_id) =
            build_state_with_block_file(&file_path, file_content, block_content, 0, 1);
        state.view_mode = ViewMode::Diff;
        state.keybinds.toggle_view = 'v';
        state.file_diff_cache.insert(
            PathBuf::from("src/lib.rs"),
            Ok(vcs::FileDiff::NoTextChanges {
                changed_path: vcs::ChangedPath::identity(RepoPath::new("src/lib.rs").unwrap()),
            }),
        );
        let node = state.navigator.tree.node(file_id);
        let snapshot = ContentNodeSnapshot::from_node(node);
        let palette = UiPalette::default();

        let content = build_file_lines(&mut state, &snapshot, &palette, 3, 80);
        let rendered = content
            .lines
            .iter()
            .map(Line::to_string)
            .collect::<Vec<_>>();

        assert_eq!(rendered[1], "Press [v] to view source");
    }

    #[test]
    fn build_added_markdown_section_diff_lines_include_greyed_continuation_context() {
        let file_path =
            temp_test_dir("tui_added_markdown_section_diff_context").join("src/README.md");
        let file_content = concat!(
            "# Guide\n",
            "\n",
            "## Added section\n",
            "New paragraph.\n",
            "\n",
            "## Existing section\n",
            "Existing continuation.\n"
        );
        let block_content = concat!("## Added section\n", "New paragraph.\n", "\n");
        let (mut state, _file_id, block_id) = build_state_with_block_file_metadata(
            &file_path,
            file_content,
            block_content,
            2,
            5,
            BlockKind::Section,
            Language::Markdown,
        );
        state.view_mode = ViewMode::Diff;
        state
            .block_change_kinds
            .insert(block_id, BlockChangeKind::Added);
        state.file_diff_cache.insert(
            PathBuf::from("src/README.md"),
            Ok(vcs::FileDiff::Text {
                changed_path: vcs::ChangedPath::identity(RepoPath::new("src/README.md").unwrap()),
                hunks: vec![vcs::DiffHunk {
                    file_path: RepoPath::new("src/README.md").unwrap(),
                    old_start: 3,
                    new_start: 3,
                    lines: vec![
                        vcs::DiffHunkLine::added("## Added section\n"),
                        vcs::DiffHunkLine::added("New paragraph.\n"),
                        vcs::DiffHunkLine::added("\n"),
                    ],
                }],
            }),
        );
        let node = state.navigator.tree.node(block_id);
        let snapshot = ContentNodeSnapshot::from_node(node);
        let palette = UiPalette::default();

        let content = build_block_lines(&mut state, &snapshot, &palette, 7, 80);
        let rendered = content
            .lines
            .iter()
            .map(Line::to_string)
            .collect::<Vec<_>>();

        let blank_added_index = rendered
            .iter()
            .position(|line| line == "+ ")
            .unwrap_or_else(|| panic!("expected trailing blank added row: {rendered:?}"));
        let continuation_index = rendered
            .iter()
            .position(|line| line.contains("## Existing section"))
            .unwrap_or_else(|| {
                panic!("expected continuation context after added block: {rendered:?}")
            });
        assert!(
            blank_added_index < continuation_index,
            "expected blank added row to separate added content from continuation context: {rendered:?}"
        );
        assert!(
            rendered
                .iter()
                .any(|line| line.contains("Existing continuation.")),
            "expected file continuation context after added block: {rendered:?}"
        );

        let continuation_style = content.lines[continuation_index].spans[0].style;
        assert_eq!(continuation_style.fg, Some(palette.context));
        assert!(continuation_style.add_modifier.contains(Modifier::DIM));
    }

    #[test]
    fn build_block_diff_lines_no_changes_include_source_hint() {
        let file_path = temp_test_file_path("tui_block_diff_empty");
        let file_content = "line1\nline2\n";
        let block_content = "line1\n";
        let (mut state, _file_id, block_id) =
            build_state_with_block_file(&file_path, file_content, block_content, 0, 1);
        state.file_diff_cache.insert(
            PathBuf::from("src/lib.rs"),
            Ok(vcs::FileDiff::NoTextChanges {
                changed_path: vcs::ChangedPath::identity(RepoPath::new("src/lib.rs").unwrap()),
            }),
        );
        let node = state.navigator.tree.node(block_id);
        let snapshot = ContentNodeSnapshot::from_node(node);
        let palette = UiPalette::default();

        state.view_mode = ViewMode::Diff;
        let content = build_block_lines(&mut state, &snapshot, &palette, 3, 80);
        let rendered = content
            .lines
            .iter()
            .map(Line::to_string)
            .collect::<Vec<_>>();

        assert_eq!(content.total_lines, 2);
        assert_eq!(
            rendered,
            vec!["(No diff changes in this file)", "Press [m] to view source"]
        );
    }

    #[test]
    fn build_block_lines_diff_mode_focuses_changed_rows_in_long_block() {
        let file_path = temp_test_file_path("tui_block_diff_focuses_changed_rows");
        let file_content = concat!(
            "line1\n",
            "line2\n",
            "line3\n",
            "line4\n",
            "line5\n",
            "line6\n",
            "line7\n",
            "line8 changed\n",
            "line9\n",
            "line10\n"
        );
        let block_content = file_content;
        let (mut state, _file_id, block_id) =
            build_state_with_block_file(&file_path, file_content, block_content, 0, 10);
        state.view_mode = ViewMode::Diff;
        state.file_diff_cache.insert(
            PathBuf::from("src/lib.rs"),
            Ok(vcs::FileDiff::Text {
                changed_path: vcs::ChangedPath::identity(RepoPath::new("src/lib.rs").unwrap()),
                hunks: vec![vcs::DiffHunk {
                    file_path: RepoPath::new("src/lib.rs").unwrap(),
                    old_start: 1,
                    new_start: 1,
                    lines: vec![
                        vcs::DiffHunkLine::context("line1\n"),
                        vcs::DiffHunkLine::context("line2\n"),
                        vcs::DiffHunkLine::context("line3\n"),
                        vcs::DiffHunkLine::context("line4\n"),
                        vcs::DiffHunkLine::context("line5\n"),
                        vcs::DiffHunkLine::context("line6\n"),
                        vcs::DiffHunkLine::context("line7\n"),
                        vcs::DiffHunkLine::removed("line8\n"),
                        vcs::DiffHunkLine::added("line8 changed\n"),
                        vcs::DiffHunkLine::context("line9\n"),
                        vcs::DiffHunkLine::context("line10\n"),
                    ],
                }],
            }),
        );
        let node = state.navigator.tree.node(block_id);
        let snapshot = ContentNodeSnapshot::from_node(node);
        let palette = UiPalette::default();

        let content = build_block_lines(&mut state, &snapshot, &palette, 5, 80);
        let focus_row_range = content.focus_row_range.clone();

        assert_eq!(focus_row_range, Some(7..9));
        assert_eq!(
            scroll_offset_for_focus_range(
                focus_row_range
                    .as_ref()
                    .unwrap_or_else(|| panic!("expected diff focus row range")),
                5,
                content.total_lines,
            ),
            6
        );
    }

    #[test]
    fn build_file_lines_diff_mode_focuses_changed_rows_within_selected_block() {
        let file_path = temp_test_file_path("tui_file_diff_focuses_changed_rows");
        let file_content = concat!(
            "line1\n",
            "line2\n",
            "line3\n",
            "line4\n",
            "line5\n",
            "line6\n",
            "line7\n",
            "line8 changed\n",
            "line9\n",
            "line10\n"
        );
        let block_content = concat!(
            "line5\n",
            "line6\n",
            "line7\n",
            "line8 changed\n",
            "line9\n"
        );
        let (mut state, file_id, _block_id) =
            build_state_with_block_file(&file_path, file_content, block_content, 4, 9);
        state.view_mode = ViewMode::Diff;
        state.file_diff_cache.insert(
            PathBuf::from("src/lib.rs"),
            Ok(vcs::FileDiff::Text {
                changed_path: vcs::ChangedPath::identity(RepoPath::new("src/lib.rs").unwrap()),
                hunks: vec![vcs::DiffHunk {
                    file_path: RepoPath::new("src/lib.rs").unwrap(),
                    old_start: 1,
                    new_start: 1,
                    lines: vec![
                        vcs::DiffHunkLine::context("line1\n"),
                        vcs::DiffHunkLine::context("line2\n"),
                        vcs::DiffHunkLine::context("line3\n"),
                        vcs::DiffHunkLine::context("line4\n"),
                        vcs::DiffHunkLine::context("line5\n"),
                        vcs::DiffHunkLine::context("line6\n"),
                        vcs::DiffHunkLine::context("line7\n"),
                        vcs::DiffHunkLine::removed("line8\n"),
                        vcs::DiffHunkLine::added("line8 changed\n"),
                        vcs::DiffHunkLine::context("line9\n"),
                        vcs::DiffHunkLine::context("line10\n"),
                    ],
                }],
            }),
        );
        let node = state.navigator.tree.node(file_id);
        let snapshot = ContentNodeSnapshot::from_node(node);
        let palette = UiPalette::default();

        let content = build_file_lines(&mut state, &snapshot, &palette, 5, 80);

        assert_eq!(content.focus_row_range, Some(7..9));
    }

    #[test]
    fn build_block_lines_diff_mode_excludes_previous_function_rows() {
        let file_path = temp_test_file_path("tui_block_diff_scoped");
        let file_content = concat!(
            "fn previous() {\n",
            "    Ok(());\n",
            "}\n",
            "fn myfun() {\n",
            "    new_body();\n",
            "}\n"
        );
        let block_content = "fn myfun() {\n    new_body();\n}\n";
        let (mut state, _file_id, block_id) =
            build_state_with_block_file(&file_path, file_content, block_content, 3, 6);
        state.view_mode = ViewMode::Diff;
        state.file_diff_cache.insert(
            PathBuf::from("src/lib.rs"),
            Ok(vcs::FileDiff::Text {
                changed_path: vcs::ChangedPath::identity(RepoPath::new("src/lib.rs").unwrap()),
                hunks: vec![vcs::DiffHunk {
                    file_path: RepoPath::new("src/lib.rs").unwrap(),
                    old_start: 1,
                    new_start: 1,
                    lines: vec![
                        vcs::DiffHunkLine::context("fn previous()\n"),
                        vcs::DiffHunkLine::removed("    old_previous();\n"),
                        vcs::DiffHunkLine::added("    Ok(());\n"),
                        vcs::DiffHunkLine::context("}\n"),
                        vcs::DiffHunkLine::context("fn myfun() {\n"),
                        vcs::DiffHunkLine::removed("    old_body();\n"),
                        vcs::DiffHunkLine::added("    new_body();\n"),
                        vcs::DiffHunkLine::context("}\n"),
                    ],
                }],
            }),
        );
        let node = state.navigator.tree.node(block_id);
        let snapshot = ContentNodeSnapshot::from_node(node);
        let palette = UiPalette::default();

        let content = build_block_lines(&mut state, &snapshot, &palette, 6, 80);
        let rendered = content
            .lines
            .iter()
            .map(Line::to_string)
            .collect::<Vec<_>>();

        assert!(
            rendered.iter().all(|line| !line.contains("Ok(())")),
            "block diff should not include previous-function rows: {rendered:?}"
        );
        assert!(
            rendered.iter().any(|line| line.contains("fn myfun() {")),
            "expected block diff to include the current function signature: {rendered:?}"
        );
        assert!(
            rendered.iter().any(|line| line.contains("new_body();")),
            "expected block diff to include the current function change: {rendered:?}"
        );
    }

    #[test]
    fn build_block_lines_diff_mode_for_deleted_block_excludes_following_function_rows() {
        let file_path = temp_test_file_path("tui_deleted_block_diff_scoped");
        let file_content = concat!("fn kept() {\n", "    body();\n", "}\n");
        let deleted_block_content = "fn removed() {\n    old_body();\n}\n";
        let (mut state, _file_id, block_id) =
            build_state_with_block_file(&file_path, file_content, deleted_block_content, 0, 3);
        state.view_mode = ViewMode::Diff;
        let deleted_block = state
            .navigator
            .tree
            .node(block_id)
            .block
            .clone()
            .unwrap_or_else(|| panic!("expected deleted block fixture"));
        state.diff_block_sides.insert(
            block_id,
            DiffBlockSides {
                base: Some(deleted_block),
                head: None,
            },
        );
        state.file_diff_cache.insert(
            PathBuf::from("src/lib.rs"),
            Ok(vcs::FileDiff::Text {
                changed_path: vcs::ChangedPath::identity(RepoPath::new("src/lib.rs").unwrap()),
                hunks: vec![vcs::DiffHunk {
                    file_path: RepoPath::new("src/lib.rs").unwrap(),
                    old_start: 1,
                    new_start: 1,
                    lines: vec![
                        vcs::DiffHunkLine::removed("fn removed() {\n"),
                        vcs::DiffHunkLine::removed("    old_body();\n"),
                        vcs::DiffHunkLine::removed("}\n"),
                        vcs::DiffHunkLine::context("fn kept() {\n"),
                        vcs::DiffHunkLine::context("    body();\n"),
                        vcs::DiffHunkLine::context("}\n"),
                    ],
                }],
            }),
        );
        let node = state.navigator.tree.node(block_id);
        let snapshot = ContentNodeSnapshot::from_node(node);
        let palette = UiPalette::default();

        let content = build_block_lines(&mut state, &snapshot, &palette, 6, 80);
        let rendered = content
            .lines
            .iter()
            .map(Line::to_string)
            .collect::<Vec<_>>();

        assert!(
            rendered.iter().any(|line| line.contains("fn removed()")),
            "expected deleted block diff to include removed function: {rendered:?}"
        );
        assert!(
            rendered.iter().any(|line| line.contains("old_body();")),
            "expected deleted block diff to include removed body: {rendered:?}"
        );
        assert!(
            rendered.iter().all(|line| !line.contains("fn kept()")),
            "deleted block diff should not include following function rows: {rendered:?}"
        );
    }

    #[test]
    fn build_block_lines_source_mode_for_deleted_block_uses_base_content_only() {
        // GIVEN: a deleted base-only block exists at a path whose current file
        // content is different
        let file_path = temp_test_file_path("tui_deleted_block_source_scoped");
        let file_content = concat!("fn kept() {\n", "    body();\n", "}\n");
        let deleted_block_content = "fn removed() {\n    old_body();\n}\n";
        let (mut state, _file_id, block_id) =
            build_state_with_block_file(&file_path, file_content, deleted_block_content, 0, 3);
        state.view_mode = ViewMode::Source;
        let deleted_block = state
            .navigator
            .tree
            .node(block_id)
            .block
            .clone()
            .unwrap_or_else(|| panic!("expected deleted block fixture"));
        state.diff_block_sides.insert(
            block_id,
            DiffBlockSides {
                base: Some(deleted_block),
                head: None,
            },
        );
        let node = state.navigator.tree.node(block_id);
        let snapshot = ContentNodeSnapshot::from_node(node);
        let palette = UiPalette::default();

        // WHEN: source mode renders that deleted block
        let content = build_block_lines(&mut state, &snapshot, &palette, 6, 80);
        let rendered = content
            .lines
            .iter()
            .map(Line::to_string)
            .collect::<Vec<_>>();

        // THEN: source mode shows only the deleted base-side block content
        assert_eq!(content.total_lines, 3);
        assert_eq!(content.focus_row_range, Some(0..3));
        assert!(
            rendered.iter().any(|line| line.contains("fn removed()")),
            "expected deleted block source to include removed function: {rendered:?}"
        );
        assert!(
            rendered.iter().any(|line| line.contains("old_body();")),
            "expected deleted block source to include removed body: {rendered:?}"
        );
        assert!(
            rendered.iter().all(|line| !line.contains("fn kept()")),
            "deleted block source should not include current file rows: {rendered:?}"
        );
    }

    #[test]
    fn build_mode_banner_line_shows_navigation_mode() {
        let mut state = build_test_state(ScopePreset::All, HashMap::new());
        state.total_blocks = 1;
        state.initial_remaining_blocks = 1;
        state.remaining_blocks = 1;
        state.navigator.jump_root();
        let palette = UiPalette::default();

        assert_eq!(
            build_mode_banner_line(&state, &palette).to_string(),
            "Navigation Mode"
        );
    }

    #[test]
    fn build_mode_banner_line_shows_speed_read_mode() {
        let (mut state, _block_id) = build_state_with_single_block("alpha beta gamma delta");
        let palette = UiPalette::default();

        toggle_speed_read_mode(&mut state);

        assert_eq!(
            build_mode_banner_line(&state, &palette).to_string(),
            "Speed Read Mode"
        );
    }

    #[test]
    fn build_ai_hint_line_shows_ai_availability_on_own_line() {
        let mut state = build_test_state(ScopePreset::All, HashMap::new());
        state.total_blocks = 1;
        state.initial_remaining_blocks = 1;
        state.remaining_blocks = 1;
        state.navigator.jump_root();
        state.ai = TuiAiState::from_availability(
            AiAvailability::Ready {
                provider: AiProvider::CodexCli,
                model: "gpt-5-mini".to_string(),
            },
            80,
            true,
        );
        let palette = UiPalette::default();

        assert_eq!(
            build_mode_banner_line(&state, &palette).to_string(),
            "Navigation Mode"
        );
        assert_eq!(
            build_ai_hint_line(&state, &palette).map(|line| line.to_string()),
            Some("AI: ready (Codex CLI / gpt-5-mini)".to_string())
        );
    }

    #[test]
    fn ai_suggestion_provider_for_availability_supports_cli_providers_only() {
        assert!(
            ai_suggestion_provider_for_availability(Some(&AiAvailability::Ready {
                provider: AiProvider::CodexCli,
                model: "auto".to_string(),
            }))
            .is_some()
        );
        assert!(
            ai_suggestion_provider_for_availability(Some(&AiAvailability::Ready {
                provider: AiProvider::Anthropic,
                model: "auto".to_string(),
            }))
            .is_none()
        );
    }

    #[test]
    fn ai_modeline_reports_direct_api_suggestions_as_unimplemented() {
        let state = TuiAiState::from_availability(
            AiAvailability::Ready {
                provider: AiProvider::Anthropic,
                model: "auto".to_string(),
            },
            80,
            true,
        );

        assert_eq!(
            state.hint_line_text().as_deref(),
            Some(
                "Suggestion unavailable (Anthropic direct API suggestions not implemented; set provider = \"claude_cli\" or \"codex_cli\")"
            )
        );
    }

    #[test]
    fn ai_suggestion_request_for_current_focus_uses_block_metadata() {
        let file_path = temp_test_file_path("tui_ai_request");
        let file_content = "fn checked() {\n    call();\n}\n";
        let (mut state, _file_id, _block_id) =
            build_state_with_block_file(&file_path, file_content, file_content, 0, 3);
        state.ai = TuiAiState::from_availability(
            AiAvailability::Ready {
                provider: crate::ai::AiProvider::Anthropic,
                model: "claude-3-5-haiku".to_string(),
            },
            2,
            true,
        );

        let request = match ai_suggestion_request_for_current_focus(&state) {
            Some(request) => request,
            None => panic!("expected AI request for focused block"),
        };

        assert_eq!(request.key.path, "src/lib.rs");
        assert_eq!(request.key.model, "claude-3-5-haiku");
        assert_eq!(request.key.start_line, 0);
        assert_eq!(request.key.end_line, 3);
        assert_eq!(request.key.max_context_lines, 2);
        assert_eq!(
            request.key.max_response_chars,
            DEFAULT_AI_RESPONSE_CHAR_LIMIT
        );
        assert!(request.prompt.contains("within 90 visible characters"));
        assert_eq!(
            request.key.review_set_hash,
            request.review_set.review_set_hash
        );
        assert!(request.review_set.overview.contains("Review blocks: 1"));
        assert!(request.review_set.overview.contains("fn checked() {"));
        assert!(
            request
                .prompt
                .contains("fn checked() {\n    call();\n[source partial; remaining lines omitted]")
        );
    }

    #[test]
    fn ai_suggestion_request_for_current_focus_uses_viewport_width_for_response_limit() {
        let file_path = temp_test_file_path("tui_ai_request_width");
        let file_content = "fn checked() {}\n";
        let (mut state, _file_id, _block_id) =
            build_state_with_block_file(&file_path, file_content, file_content, 0, 1);
        state.code_rect = Rect {
            x: 0,
            y: 0,
            width: 72,
            height: 10,
        };
        state.ai = TuiAiState::from_availability(
            AiAvailability::Ready {
                provider: crate::ai::AiProvider::Anthropic,
                model: "claude-3-5-haiku".to_string(),
            },
            2,
            true,
        );

        let request = match ai_suggestion_request_for_current_focus(&state) {
            Some(request) => request,
            None => panic!("expected AI request for focused block"),
        };

        assert_eq!(request.key.max_response_chars, 72);
        assert!(request.prompt.contains("within 72 visible characters"));

        state.code_rect.width = 120;
        let wide_request = match ai_suggestion_request_for_current_focus(&state) {
            Some(request) => request,
            None => panic!("expected AI request for focused block"),
        };

        assert_eq!(wide_request.key.max_response_chars, 120);
        assert!(
            wide_request
                .prompt
                .contains("within 120 visible characters")
        );
    }

    #[test]
    fn ai_suggestion_request_for_current_focus_includes_base_and_head_diff_context() {
        let file_path = temp_test_file_path("tui_ai_diff_request");
        let head_content = "fn checked() {\n    new_call();\n}\n";
        let base_content = "fn checked() {\n    old_call();\n}\n";
        let (mut state, _file_id, block_id) =
            build_state_with_block_file(&file_path, head_content, head_content, 0, 3);
        state.ai = TuiAiState::from_availability(
            AiAvailability::Ready {
                provider: crate::ai::AiProvider::Anthropic,
                model: "claude-3-5-haiku".to_string(),
            },
            20,
            true,
        );
        state.diff_block_sides.insert(
            block_id,
            DiffBlockSides {
                base: Some(test_block(
                    base_content.to_string(),
                    BlockKind::Function,
                    0,
                    3,
                )),
                head: Some(test_block(
                    head_content.to_string(),
                    BlockKind::Function,
                    0,
                    3,
                )),
            },
        );

        let request = match ai_suggestion_request_for_current_focus(&state) {
            Some(request) => request,
            None => panic!("expected AI request for focused block"),
        };

        assert!(request.prompt.contains("[base]\nfn checked() {"));
        assert!(request.prompt.contains("old_call();"));
        assert!(request.prompt.contains("[head]\nfn checked() {"));
        assert!(request.prompt.contains("new_call();"));
        assert!(request.review_set.overview.contains("[base]"));
        assert!(request.review_set.overview.contains("[head]"));
    }

    #[test]
    fn ai_review_set_overview_keeps_head_side_for_long_base() {
        let content = format!("[base]\n{}\n[head]\nNEW_MARKER\n", "old();\n".repeat(20));
        let entry = AiReviewContext {
            path: "src/lib.rs".to_string(),
            language: Language::Rust,
            block_kind: BlockKind::Function,
            block_hash: TreeHash::from_content(&content),
            start_line: 0,
            end_line: 20,
            content,
        };

        let overview = ai_review_set_overview("diff vs main", &ScopePreset::MainDiff, &[entry], 80);

        assert!(overview.contains("NEW_MARKER"), "{overview}");
        assert!(overview.matches("old();").count() < AI_REVIEW_SET_CONTEXT_LINES_PER_BLOCK);
    }

    #[test]
    fn refresh_ai_suggestion_state_uses_cached_suggestion_in_ai_hint_line() {
        let file_path = temp_test_file_path("tui_ai_cached_suggestion");
        let file_content = "fn checked() {}\n";
        let (mut state, _file_id, _block_id) =
            build_state_with_block_file(&file_path, file_content, file_content, 0, 1);
        state.ai = TuiAiState::from_availability(
            AiAvailability::Ready {
                provider: crate::ai::AiProvider::Anthropic,
                model: "auto".to_string(),
            },
            80,
            true,
        );
        let request = match ai_suggestion_request_for_current_focus(&state) {
            Some(request) => request,
            None => panic!("expected AI request for focused block"),
        };
        state.ai.cache.insert(
            request.key,
            AiSuggestion {
                explanation: Some("This is a straightforward wrapper.".to_string()),
                proposed_change: Some("Guard the wrapper against an empty input.".to_string()),
            },
        );

        assert!(refresh_ai_suggestion_state(&mut state));
        let palette = UiPalette::default();
        assert_eq!(
            build_mode_banner_line(&state, &palette).to_string(),
            "Source Mode"
        );
        assert_eq!(
            build_ai_hint_line(&state, &palette).map(|line| line.to_string()),
            Some("Guard the wrapper against an empty input.".to_string())
        );
    }

    #[test]
    fn build_ai_hint_lines_wrap_long_suggestions_on_word_boundaries() {
        let file_path = temp_test_file_path("tui_ai_wrapped_suggestion");
        let file_content = "fn checked() {}\n";
        let (mut state, _file_id, _block_id) =
            build_state_with_block_file(&file_path, file_content, file_content, 0, 1);
        state.ai = TuiAiState::from_availability(
            AiAvailability::Ready {
                provider: crate::ai::AiProvider::Anthropic,
                model: "auto".to_string(),
            },
            80,
            true,
        );
        let request = match ai_suggestion_request_for_current_focus(&state) {
            Some(request) => request,
            None => panic!("expected AI request for focused block"),
        };
        state.ai.status = TuiAiStatus::Suggestion {
            key: request.key,
            suggestion: AiSuggestion {
                explanation: None,
                proposed_change: Some(
                    "Ask reviewers to require a concrete timeout before this network wait ships."
                        .to_string(),
                ),
            },
        };
        let palette = UiPalette::default();

        let rendered = build_ai_hint_lines(&state, &palette, 24)
            .unwrap_or_else(|| panic!("expected AI hint lines"))
            .iter()
            .map(Line::to_string)
            .collect::<Vec<_>>();

        assert_eq!(
            rendered,
            vec![
                "Ask reviewers to require",
                "a concrete timeout",
                "before this network wait",
                "ships."
            ]
        );
    }

    #[test]
    fn build_ai_hint_line_shows_explanation_for_lgtm_suggestion_without_proposed_change() {
        let file_path = temp_test_file_path("tui_ai_no_change_suggestion");
        let file_content = "fn checked() {}\n";
        let (mut state, _file_id, _block_id) =
            build_state_with_block_file(&file_path, file_content, file_content, 0, 1);
        state.ai = TuiAiState::from_availability(
            AiAvailability::Ready {
                provider: crate::ai::AiProvider::Anthropic,
                model: "auto".to_string(),
            },
            80,
            true,
        );
        let request = match ai_suggestion_request_for_current_focus(&state) {
            Some(request) => request,
            None => panic!("expected AI request for focused block"),
        };
        state.ai.status = TuiAiStatus::Suggestion {
            key: request.key,
            suggestion: AiSuggestion {
                explanation: Some("This wrapper is straightforward; LGTM.".to_string()),
                proposed_change: None,
            },
        };
        let palette = UiPalette::default();

        assert_eq!(
            build_ai_hint_line(&state, &palette).map(|line| line.to_string()),
            Some("This wrapper is straightforward; LGTM.".to_string())
        );
    }

    #[test]
    fn build_ai_hint_line_shows_ai_loading_state() {
        let file_path = temp_test_file_path("tui_ai_loading");
        let file_content = "fn checked() {}\n";
        let (mut state, _file_id, _block_id) =
            build_state_with_block_file(&file_path, file_content, file_content, 0, 1);
        state.ai = TuiAiState::from_availability(
            AiAvailability::Ready {
                provider: crate::ai::AiProvider::Anthropic,
                model: "auto".to_string(),
            },
            80,
            true,
        );
        let request = match ai_suggestion_request_for_current_focus(&state) {
            Some(request) => request,
            None => panic!("expected AI request for focused block"),
        };
        state.ai.status = TuiAiStatus::Loading {
            key: request.key,
            frame: 0,
        };
        let palette = UiPalette::default();

        assert_eq!(
            build_mode_banner_line(&state, &palette).to_string(),
            "Source Mode"
        );
        assert_eq!(
            build_ai_hint_line(&state, &palette).map(|line| line.to_string()),
            Some("✦ · ·".to_string())
        );
    }

    #[test]
    fn refresh_ai_suggestion_state_advances_loading_hint_frame() {
        let file_path = temp_test_file_path("tui_ai_loading_animation");
        let file_content = "fn checked() {}\n";
        let (mut state, _file_id, _block_id) =
            build_state_with_block_file(&file_path, file_content, file_content, 0, 1);
        state.ai = TuiAiState::from_availability(
            AiAvailability::Ready {
                provider: crate::ai::AiProvider::Anthropic,
                model: "auto".to_string(),
            },
            80,
            true,
        );
        let request = match ai_suggestion_request_for_current_focus(&state) {
            Some(request) => request,
            None => panic!("expected AI request for focused block"),
        };
        let (_sender, receiver) = mpsc::channel();
        state.ai.pending = Some(PendingAiSuggestion::new(
            request.key.clone(),
            receiver,
            crate::ai::AiCancellationToken::default().cancel_on_drop(),
            Instant::now() - AI_LOADING_FRAME_INTERVAL,
        ));
        state.ai.status = TuiAiStatus::Loading {
            key: request.key,
            frame: 0,
        };

        assert!(refresh_ai_suggestion_state(&mut state));
        let palette = UiPalette::default();
        assert_eq!(
            build_ai_hint_line(&state, &palette).map(|line| line.to_string()),
            Some("· ✧ ·".to_string())
        );
    }

    #[test]
    fn refresh_ai_suggestion_state_waits_for_loading_hint_deadline() {
        let file_path = temp_test_file_path("tui_ai_loading_animation_waits");
        let file_content = "fn checked() {}\n";
        let (mut state, _file_id, _block_id) =
            build_state_with_block_file(&file_path, file_content, file_content, 0, 1);
        state.ai = TuiAiState::from_availability(
            AiAvailability::Ready {
                provider: crate::ai::AiProvider::Anthropic,
                model: "auto".to_string(),
            },
            80,
            true,
        );
        let request = match ai_suggestion_request_for_current_focus(&state) {
            Some(request) => request,
            None => panic!("expected AI request for focused block"),
        };
        let (_sender, receiver) = mpsc::channel();
        state.ai.pending = Some(PendingAiSuggestion::new(
            request.key.clone(),
            receiver,
            crate::ai::AiCancellationToken::default().cancel_on_drop(),
            Instant::now(),
        ));
        state.ai.status = TuiAiStatus::Loading {
            key: request.key,
            frame: 0,
        };

        assert!(!refresh_ai_suggestion_state(&mut state));
        let palette = UiPalette::default();
        assert_eq!(
            build_ai_hint_line(&state, &palette).map(|line| line.to_string()),
            Some("✦ · ·".to_string())
        );
    }

    #[test]
    fn ai_worker_spawn_failure_reports_error() {
        let file_path = temp_test_file_path("tui_ai_spawn_failure");
        let file_content = "fn checked() {}\n";
        let (mut state, _file_id, _block_id) =
            build_state_with_block_file(&file_path, file_content, file_content, 0, 1);
        state.ai = TuiAiState::from_availability(
            AiAvailability::Ready {
                provider: crate::ai::AiProvider::Anthropic,
                model: "auto".to_string(),
            },
            80,
            true,
        );
        let request = match ai_suggestion_request_for_current_focus(&state) {
            Some(request) => request,
            None => panic!("expected AI request for focused block"),
        };
        let key = request.key.clone();
        let provider = Arc::new(StaticAiSuggestionProvider);

        let result = start_ai_suggestion_worker(provider, request, key, |_worker| {
            Err(std::io::Error::other("thread budget exhausted"))
                as std::io::Result<std::thread::JoinHandle<()>>
        });

        let Err(error) = result else {
            panic!("expected worker spawn failure");
        };

        assert!(error.contains("thread budget exhausted"));
    }

    #[test]
    fn ai_loading_hint_animation_is_slow_enough_to_not_starve_input() {
        assert!(AI_LOADING_FRAME_INTERVAL >= Duration::from_millis(400));
    }

    #[test]
    fn handle_next_cancels_pending_ai_suggestion_for_previous_focus() {
        let (mut state, _file_id, block_ids) = build_state_with_file_block_count(2);
        state.navigator.set_current(block_ids[0]);
        state.focus_block = Some(block_ids[0]);
        state.ai = TuiAiState::from_availability(
            AiAvailability::Ready {
                provider: crate::ai::AiProvider::Anthropic,
                model: "auto".to_string(),
            },
            80,
            true,
        );
        let request = match ai_suggestion_request_for_current_focus(&state) {
            Some(request) => request,
            None => panic!("expected AI request for focused block"),
        };
        let (_sender, receiver) = mpsc::channel();
        let cancellation = crate::ai::AiCancellationToken::default();
        state.ai.pending = Some(PendingAiSuggestion::new(
            request.key.clone(),
            receiver,
            cancellation.cancel_on_drop(),
            Instant::now(),
        ));
        state.ai.status = TuiAiStatus::Loading {
            key: request.key,
            frame: 0,
        };

        handle_next(&mut state);

        assert_eq!(state.focus_block, Some(block_ids[1]));
        assert!(state.ai.pending.is_none());
        assert!(cancellation.is_cancelled());
        assert_eq!(state.ai.status, TuiAiStatus::Availability);
    }

    #[test]
    fn navigating_across_blocks_cancels_superseded_ai_suggestion_requests() {
        let (mut state, _file_id, block_ids) = build_state_with_file_block_count(3);
        state.navigator.set_current(block_ids[0]);
        state.focus_block = Some(block_ids[0]);
        state.ai = TuiAiState::from_availability(
            AiAvailability::Ready {
                provider: crate::ai::AiProvider::Anthropic,
                model: "auto".to_string(),
            },
            80,
            true,
        );
        let provider = Arc::new(BlockingAiSuggestionProvider::default());
        state.ai.suggestion_provider = Some(provider.clone());

        assert!(refresh_ai_suggestion_state(&mut state));
        assert_eq!(
            provider.wait_for_requests(1, Duration::from_secs(5)).len(),
            1
        );

        for (expected_requests, expected_focus) in [(2, block_ids[1]), (3, block_ids[2])] {
            handle_next(&mut state);
            assert_eq!(state.focus_block, Some(expected_focus));
            assert!(refresh_ai_suggestion_state(&mut state));
            assert_eq!(
                provider
                    .wait_for_requests(expected_requests, Duration::from_secs(5))
                    .len(),
                expected_requests
            );
        }

        let tokens = provider.wait_for_requests(3, Duration::from_secs(5));
        assert!(tokens[0].is_cancelled(), "first request still live");
        assert!(tokens[1].is_cancelled(), "second request still live");
        assert!(!tokens[2].is_cancelled(), "focused request was cancelled");

        drop(state);

        assert!(tokens[2].is_cancelled(), "AppState drop left request live");
    }

    #[test]
    fn handle_note_action_keeps_in_flight_ai_suggestion_without_respawning() {
        let file_path = temp_test_file_path("tui_ai_note_keeps_pending");
        let file_content = "fn checked() {}\n";
        let (mut state, _file_id, _block_id) =
            build_state_with_block_file(&file_path, file_content, file_content, 0, 1);
        state.ai = TuiAiState::from_availability(
            AiAvailability::Ready {
                provider: crate::ai::AiProvider::Anthropic,
                model: "auto".to_string(),
            },
            80,
            true,
        );
        let provider = Arc::new(BlockingAiSuggestionProvider::default());
        state.ai.suggestion_provider = Some(provider.clone());

        assert!(refresh_ai_suggestion_state(&mut state));
        assert_eq!(
            provider.wait_for_requests(1, Duration::from_secs(5)).len(),
            1
        );
        let loading_key = state.ai.status.key().cloned();

        handle_note_action(&mut state).unwrap_or_else(|error| panic!("open note: {error}"));
        refresh_ai_suggestion_state(&mut state);

        assert!(matches!(state.input_mode, InputMode::Editing { .. }));
        assert!(state.input_draft.is_none());
        assert_eq!(state.ai.status.key().cloned(), loading_key);
        let tokens = provider.wait_for_requests(2, Duration::from_millis(200));
        assert_eq!(tokens.len(), 1, "note editor respawned the same request");
        assert!(
            !tokens[0].is_cancelled(),
            "note editor cancelled the request"
        );

        // Resizing changes the request key; editing must not spawn for it.
        state.code_rect.width = 61;
        refresh_ai_suggestion_state(&mut state);

        let tokens = provider.wait_for_requests(2, Duration::from_millis(200));
        assert_eq!(tokens.len(), 1, "editing spawned a new request");
        assert!(!tokens[0].is_cancelled(), "editing cancelled the request");
    }

    #[test]
    fn compact_block_header_text_collapses_nested_breadcrumbs_into_one_row() {
        let mut builder = TreeBuilder::new();
        let root = builder.root();
        let file = builder.add_file(
            root,
            "lib.rs".to_string(),
            "src/lib.rs".to_string(),
            "file-hash".to_string(),
            Language::Rust,
        );
        let impl_block = builder.add_block(
            file,
            "impl".to_string(),
            "src/lib.rs".to_string(),
            test_block(
                "impl Thing {\n    fn do_it(&self) {}\n}\n".to_string(),
                BlockKind::Impl,
                0,
                3,
            ),
            Language::Rust,
        );
        let method = builder.add_block(
            impl_block,
            "method".to_string(),
            "src/lib.rs".to_string(),
            test_block(
                "fn do_it(&self) {}\n".to_string(),
                BlockKind::Function,
                1,
                2,
            ),
            Language::Rust,
        );
        let tree = builder.finalize();

        assert_eq!(
            compact_block_header_text(&tree, method).as_deref(),
            Some("Function do_it @ Impl Thing @ File src/lib.rs")
        );
    }

    #[test]
    fn build_header_lines_show_block_path_named_hash_and_subblock_tree() {
        let mut builder = TreeBuilder::new();
        let root = builder.root();
        let file = builder.add_file(
            root,
            "main.rs".to_string(),
            "example_repos/all_languages/main.rs".to_string(),
            "file-hash".to_string(),
            Language::Rust,
        );
        let struct_block = test_block(
            "#[derive(Debug, Clone)]\nstruct Config {\n    name: String,\n}\n".to_string(),
            BlockKind::Struct,
            0,
            4,
        );
        let expected_hash = struct_block
            .hash
            .as_str()
            .chars()
            .take(8)
            .collect::<String>();
        let struct_id = builder.add_block(
            file,
            "struct".to_string(),
            "example_repos/all_languages/main.rs".to_string(),
            struct_block,
            Language::Rust,
        );
        builder.add_block(
            struct_id,
            "CodeParagraph".to_string(),
            "example_repos/all_languages/main.rs".to_string(),
            test_block(
                "name: String,\n".to_string(),
                BlockKind::CodeParagraph,
                2,
                3,
            ),
            Language::Rust,
        );
        let tree = builder.finalize();
        let visible = HashSet::from([struct_id]);
        let review_order = ReviewOrder::from_tree(&tree, &visible);
        let mut navigator = ReviewNavigator::new(tree, visible.clone())
            .unwrap_or_else(|error| panic!("failed to build navigator: {error}"));
        navigator.set_current(struct_id);
        let mut state = build_test_state(ScopePreset::All, HashMap::new());
        state.navigator = navigator;
        state.review_order = review_order;
        state.total_blocks = visible.len();
        state.initial_remaining_blocks = visible.len();
        state.remaining_blocks = visible.len();
        state.reviewable_nodes = visible;
        state.focus_block = Some(struct_id);
        let palette = UiPalette::default();
        let block_node = state.navigator.tree.node(struct_id);

        let header = build_header_lines(block_node, &state, &palette)
            .iter()
            .map(Line::to_string)
            .collect::<Vec<_>>();

        assert_eq!(
            header,
            vec![
                "example_repos/all_languages/main.rs".to_string(),
                format!("  -> struct Config (hash={expected_hash})"),
                "     └─ CodeParagraph".to_string(),
            ]
        );
    }

    #[test]
    fn subblock_tree_lines_render_nested_children_in_preorder() {
        let mut builder = TreeBuilder::new();
        let root = builder.root();
        let file = builder.add_file(
            root,
            "lib.rs".to_string(),
            "src/lib.rs".to_string(),
            "file-hash".to_string(),
            Language::Rust,
        );
        let parent = builder.add_block(
            file,
            "impl".to_string(),
            "src/lib.rs".to_string(),
            test_block(
                "impl Thing {\n    fn first(&self) {}\n    fn second(&self) {}\n}\n".to_string(),
                BlockKind::Impl,
                0,
                4,
            ),
            Language::Rust,
        );
        let first = builder.add_block(
            parent,
            "function".to_string(),
            "src/lib.rs".to_string(),
            test_block(
                "fn first(&self) {}\n".to_string(),
                BlockKind::Function,
                1,
                2,
            ),
            Language::Rust,
        );
        builder.add_block(
            first,
            "CodeParagraph".to_string(),
            "src/lib.rs".to_string(),
            test_block(
                "self.value();\n".to_string(),
                BlockKind::CodeParagraph,
                1,
                2,
            ),
            Language::Rust,
        );
        builder.add_block(
            parent,
            "function".to_string(),
            "src/lib.rs".to_string(),
            test_block(
                "fn second(&self) {}\n".to_string(),
                BlockKind::Function,
                2,
                3,
            ),
            Language::Rust,
        );
        let tree = builder.finalize();

        assert_eq!(
            subblock_tree_lines(&tree, parent),
            vec![
                "     ├─ function first".to_string(),
                "     │  └─ CodeParagraph".to_string(),
                "     └─ function second".to_string(),
            ]
        );
    }

    #[test]
    fn block_header_caps_large_subblock_tree_to_keep_code_area_usable() {
        let mut builder = TreeBuilder::new();
        let root = builder.root();
        let file = builder.add_file(
            root,
            "lib.rs".to_string(),
            "src/lib.rs".to_string(),
            "file-hash".to_string(),
            Language::Rust,
        );
        let parent = builder.add_block(
            file,
            "impl".to_string(),
            "src/lib.rs".to_string(),
            test_block("impl Thing {}\n".to_string(), BlockKind::Impl, 0, 42),
            Language::Rust,
        );

        for index in 0..40 {
            builder.add_block(
                parent,
                "function".to_string(),
                "src/lib.rs".to_string(),
                test_block(
                    format!("fn method_{index}(&self) {{}}\n"),
                    BlockKind::Function,
                    index + 1,
                    index + 2,
                ),
                Language::Rust,
            );
        }

        let tree = builder.finalize();

        let header = block_header_lines(&tree, parent)
            .unwrap_or_else(|| panic!("impl block should have a header"));
        let layout = compute_focus_layout(
            Rect::new(0, 0, 100, 40),
            usize_to_u16_saturating(header.len()),
            0,
        );

        assert!(
            layout.code.height >= 5,
            "header of {} rows left a {}-row code area",
            header.len(),
            layout.code.height
        );
        assert_eq!(
            header.last().map(String::as_str),
            Some("     … 34 more sub-blocks")
        );
    }

    #[test]
    fn build_header_lines_show_unknown_change_when_diff_metadata_missing() {
        let file_path = temp_test_file_path("tui_header_unknown_change_label");
        let file_content = "line1\n";
        let block_content = "line1\n";
        let (state, _file_id, block_id) =
            build_state_with_block_file(&file_path, file_content, block_content, 0, 1);
        let mut state = state;
        state.review_scope = ScopePreset::MainDiff;
        let palette = UiPalette::default();
        let block_node = state.navigator.tree.node(block_id);

        let header = build_header_lines(block_node, &state, &palette)
            .iter()
            .map(Line::to_string)
            .collect::<Vec<_>>();
        assert_eq!(
            header,
            vec![
                "src/lib.rs".to_string(),
                format!(
                    "  -> Unknown Change · function (hash={})",
                    short_tree_hash(&block_node.hash)
                ),
            ]
        );
    }

    #[test]
    fn content_cache_key_ignores_height_for_block_diff_when_width_matches() {
        let node_id = crate::tree::TreeBuilder::new().root();
        let key_a = content_frame_cache_key(
            node_id,
            None,
            TreeNodeKind::Block,
            ViewMode::Diff,
            vcs::BlockDiffFocusMode::WholeBlock,
            20,
            80,
        );
        let key_b = content_frame_cache_key(
            node_id,
            None,
            TreeNodeKind::Block,
            ViewMode::Diff,
            vcs::BlockDiffFocusMode::WholeBlock,
            40,
            80,
        );

        assert_eq!(key_a, key_b);
    }

    #[test]
    fn content_cache_key_tracks_block_diff_width() {
        let node_id = crate::tree::TreeBuilder::new().root();
        let key_a = content_frame_cache_key(
            node_id,
            None,
            TreeNodeKind::Block,
            ViewMode::Diff,
            vcs::BlockDiffFocusMode::WholeBlock,
            20,
            80,
        );
        let key_b = content_frame_cache_key(
            node_id,
            None,
            TreeNodeKind::Block,
            ViewMode::Diff,
            vcs::BlockDiffFocusMode::WholeBlock,
            20,
            40,
        );

        assert_ne!(key_a, key_b);
    }

    #[test]
    fn content_cache_key_distinguishes_file_modes() {
        let node_id = crate::tree::TreeBuilder::new().root();
        let diff_key = content_frame_cache_key(
            node_id,
            None,
            TreeNodeKind::File,
            ViewMode::Diff,
            vcs::BlockDiffFocusMode::WholeBlock,
            20,
            80,
        );
        let source_key = content_frame_cache_key(
            node_id,
            None,
            TreeNodeKind::File,
            ViewMode::Source,
            vcs::BlockDiffFocusMode::ChangedWithContext { context_lines: 3 },
            40,
            80,
        );

        assert_ne!(diff_key, source_key);
    }

    #[test]
    fn content_cache_key_distinguishes_focus_blocks() {
        let node_id = crate::tree::TreeBuilder::new().root();
        let key_a = content_frame_cache_key(
            node_id,
            Some(node_id),
            TreeNodeKind::File,
            ViewMode::Source,
            vcs::BlockDiffFocusMode::WholeBlock,
            20,
            80,
        );
        let key_b = content_frame_cache_key(
            node_id,
            None,
            TreeNodeKind::File,
            ViewMode::Source,
            vcs::BlockDiffFocusMode::WholeBlock,
            20,
            80,
        );

        assert_ne!(key_a, key_b);
    }

    #[test]
    fn scroll_offset_for_focus_range_centers_short_focus_span() {
        let offset = scroll_offset_for_focus_range(&(10..12), 8, 40);
        assert_eq!(offset, 7);
    }

    #[test]
    fn scroll_offset_for_focus_range_top_aligns_tall_focus_span() {
        let offset = scroll_offset_for_focus_range(&(10..20), 5, 40);
        assert_eq!(offset, 10);
    }

    #[test]
    fn handle_child_lazily_expands_small_markdown_section_into_inclusive_sections() {
        let content =
            "# Root\nIntro paragraph.\n\n## Coding\nDetails live here.\n\n### Dev Guide\nSteps.\n";
        let (mut state, file_id, root_section) =
            build_state_with_single_markdown_section("docs/guide.md", content);

        assert_eq!(state.navigator.current_id(), file_id);
        assert_eq!(state.reviewable_nodes.len(), 1);

        handle_child(&mut state);
        assert_eq!(state.navigator.current_id(), root_section);

        handle_child(&mut state);
        let current = state.navigator.tree.node(state.navigator.current_id());
        assert_eq!(
            current.block.as_ref().map(|block| block.kind),
            Some(BlockKind::Section)
        );
        assert_eq!(
            current.block.as_ref().map(|block| block.content.as_str()),
            Some("# Root\nIntro paragraph.\n\n")
        );

        let child_blocks: Vec<_> = state
            .navigator
            .tree
            .node(root_section)
            .children
            .iter()
            .map(|child| state.navigator.tree.node(*child).block.as_ref().unwrap())
            .collect();
        assert_eq!(child_blocks.len(), 2);
        assert!(
            child_blocks
                .iter()
                .all(|block| block.kind == BlockKind::Section)
        );
        assert_eq!(child_blocks[0].content, "# Root\nIntro paragraph.\n\n");
        assert_eq!(
            child_blocks[1].content,
            "## Coding\nDetails live here.\n\n### Dev Guide\nSteps.\n"
        );
        let visible_child_blocks = state.navigator.visible_descendant_block_ids(root_section);
        assert_eq!(visible_child_blocks.len(), 2);
        assert!(!visible_child_blocks.contains(&root_section));
        assert!(!state.reviewable_nodes.contains(&root_section));
        assert_eq!(state.reviewable_nodes.len(), 2);

        handle_next(&mut state);
        let nested_section = state.navigator.current_id();
        assert_eq!(
            state
                .navigator
                .tree
                .node(nested_section)
                .block
                .as_ref()
                .map(|block| block.kind),
            Some(BlockKind::Section)
        );

        handle_child(&mut state);
        let nested_current = state.navigator.tree.node(state.navigator.current_id());
        assert_eq!(
            nested_current.block.as_ref().map(|block| block.kind),
            Some(BlockKind::Section)
        );
        assert_eq!(
            nested_current
                .block
                .as_ref()
                .map(|block| block.content.as_str()),
            Some("## Coding\nDetails live here.\n\n")
        );

        let nested_child_blocks: Vec<_> = state
            .navigator
            .tree
            .node(nested_section)
            .children
            .iter()
            .map(|child| state.navigator.tree.node(*child).block.as_ref().unwrap())
            .collect();
        assert_eq!(nested_child_blocks.len(), 2);
        assert!(
            nested_child_blocks
                .iter()
                .all(|block| block.kind == BlockKind::Section)
        );
        assert_eq!(
            nested_child_blocks[0].content,
            "## Coding\nDetails live here.\n\n"
        );
        assert_eq!(nested_child_blocks[1].content, "### Dev Guide\nSteps.\n");
    }

    #[test]
    fn handle_child_lazily_expands_small_markdown_paragraph_into_sentences() {
        let content = "# Root\nSentence one. Sentence two?\n";
        let (mut state, _file_id, _root_section) =
            build_state_with_markdown_file("docs/guide.md", content);

        handle_child(&mut state);
        handle_child(&mut state);
        handle_next(&mut state);

        let paragraph_id = state.navigator.current_id();
        assert_eq!(
            state
                .navigator
                .tree
                .node(paragraph_id)
                .block
                .as_ref()
                .map(|block| block.kind),
            Some(BlockKind::Paragraph)
        );

        handle_child(&mut state);
        let first_sentence_id = state.navigator.current_id();
        let sentence = state.navigator.tree.node(first_sentence_id);
        assert_eq!(
            sentence.block.as_ref().map(|block| block.kind),
            Some(BlockKind::Sentence)
        );
        assert!(!state.reviewable_nodes.contains(&paragraph_id));

        let sentence_children = state.navigator.tree.node(paragraph_id).children.clone();
        let sentence_kinds: Vec<_> = sentence_children
            .iter()
            .map(|child| {
                state
                    .navigator
                    .tree
                    .node(*child)
                    .block
                    .as_ref()
                    .map(|block| block.kind)
            })
            .collect();
        assert_eq!(
            sentence_kinds,
            vec![Some(BlockKind::Sentence), Some(BlockKind::Sentence)]
        );
        assert_eq!(
            compute_next_review_target(&state, first_sentence_id),
            sentence_children.get(1).copied()
        );
    }

    #[test]
    fn handle_child_on_zig_union_with_member_blocks_does_not_duplicate_nodes() {
        let content = "const std = @import(\"std\");\n\nconst U = union(enum) {\n    a: u32,\n    b: bool,\n\n    pub fn f(self: U) void {\n        _ = self;\n    }\n};\n\npub fn main() void {\n    std.debug.print(\"hi\\n\", .{});\n}\n";
        let (mut state, file_id, _first) =
            build_state_with_scanned_file("src/u.zig", Language::Zig, content);
        let union_id = state
            .navigator
            .tree
            .node(file_id)
            .children
            .iter()
            .copied()
            .find(|id| {
                state
                    .navigator
                    .tree
                    .node(*id)
                    .block
                    .as_ref()
                    .is_some_and(|block| {
                        block.kind == BlockKind::Type && block.content.contains("union")
                    })
            })
            .unwrap_or_else(|| panic!("expected a union block under the file"));
        assert!(state.navigator.tree.node(union_id).children.is_empty());
        state.navigator.set_current(union_id);

        handle_child(&mut state);

        let mut keys = HashSet::new();

        for node in state.navigator.tree.nodes() {
            let Some(block) = node.block.as_ref() else {
                continue;
            };

            assert!(
                keys.insert((node.path.clone(), block.hash.clone(), block.byte_span())),
                "duplicate block node {:?}",
                block.content
            );
        }

        assert_eq!(state.navigator.current_id(), union_id);
        assert!(state.reviewable_nodes.contains(&union_id));
        assert!(state.navigator.tree.node(union_id).children.is_empty());
    }

    #[test]
    fn handle_child_on_unsplittable_rust_struct_is_noop() {
        let file_path = temp_test_file_path("tui_child_unsplittable_struct");
        let content = "struct Point {\n    x: i32,\n}\n";
        let (mut state, _file_id, block_id) = build_state_with_block_file_metadata(
            &file_path,
            content,
            content,
            0,
            3,
            BlockKind::Struct,
            Language::Rust,
        );

        handle_child(&mut state);

        assert_eq!(state.navigator.current_id(), block_id);
        assert_eq!(state.reviewable_nodes, HashSet::from([block_id]));
        assert!(state.navigator.tree.node(block_id).children.is_empty());
    }

    #[test]
    fn handle_child_on_single_sentence_paragraph_is_noop() {
        let content = "# Root\nOnly one sentence.\n";
        let (mut state, _file_id, _root_section) =
            build_state_with_markdown_file("docs/guide.md", content);

        handle_child(&mut state);
        handle_child(&mut state);
        handle_next(&mut state);
        let paragraph_id = state.navigator.current_id();
        let reviewable_before = state.reviewable_nodes.clone();

        handle_child(&mut state);

        assert_eq!(state.navigator.current_id(), paragraph_id);
        assert_eq!(state.reviewable_nodes, reviewable_before);
        assert!(state.navigator.tree.node(paragraph_id).children.is_empty());
    }

    fn build_state_with_rust_functions(sources: &[&str]) -> (AppState, Vec<TreeNodeId>) {
        let mut builder = TreeBuilder::new();
        let root = builder.root();
        let file = builder.add_file(
            root,
            "lib.rs".to_string(),
            "src/lib.rs".to_string(),
            "file-hash".to_string(),
            Language::Rust,
        );
        let mut start_line = 0;
        let mut start_byte = 0;
        let block_ids = sources
            .iter()
            .enumerate()
            .map(|(index, source)| {
                let end_line = start_line + source.lines().count();
                let end_byte = start_byte + source.len();
                let block = Block::new(
                    source.to_string(),
                    BlockKind::Function,
                    crate::block::LineSpan::new(start_line, end_line),
                    crate::block::ByteSpan::new(start_byte, end_byte),
                );
                start_line = end_line;
                start_byte = end_byte;

                builder.add_block(
                    file,
                    format!("function-{index}"),
                    "src/lib.rs".to_string(),
                    block,
                    Language::Rust,
                )
            })
            .collect::<Vec<_>>();
        let tree = builder.finalize();
        let visible = block_ids.iter().copied().collect::<HashSet<_>>();
        let mut state = build_test_state(ScopePreset::All, HashMap::new());
        state.review_order = ReviewOrder::from_tree(&tree, &visible);
        state.navigator = ReviewNavigator::new(tree, visible.clone())
            .unwrap_or_else(|error| panic!("failed to build navigator: {error}"));
        state.navigator.set_current(block_ids[0]);
        state.total_blocks = visible.len();
        state.initial_remaining_blocks = visible.len();
        state.remaining_blocks = visible.len();
        state.reviewable_nodes = visible;
        (state, block_ids)
    }

    const MULTI_STATEMENT_FUNCTION: &str = "fn a() {\n    one();\n\n    two();\n}\n";

    #[test]
    fn child_refinement_keeps_children_contiguous_in_review_order() {
        let (mut state, block_ids) =
            build_state_with_rust_functions(&[MULTI_STATEMENT_FUNCTION, "fn b() {}\n"]);
        let (parent, sibling) = (block_ids[0], block_ids[1]);

        handle_child(&mut state);

        let children = state.navigator.tree.node(parent).children.clone();
        assert!(children.len() > 1, "expected sub-blocks, got {children:?}");
        assert_eq!(state.navigator.current_id(), children[0]);
        assert_eq!(
            compute_next_review_target(&state, children[0]),
            Some(children[1])
        );
        let expected_order = children
            .iter()
            .copied()
            .chain([sibling])
            .collect::<Vec<_>>();
        assert_eq!(
            state.review_order.iter_node_ids().collect::<Vec<_>>(),
            expected_order
        );
    }

    #[test]
    fn child_refinement_replaces_prioritized_parent_with_children() {
        let (mut state, block_ids) =
            build_state_with_rust_functions(&[MULTI_STATEMENT_FUNCTION, "fn b() {}\n"]);
        let (parent, sibling) = (block_ids[0], block_ids[1]);
        state.ai.priority_prefix = vec![parent, sibling];
        state.review_order = ReviewOrder::from_tree_with_priority_prefix(
            &state.navigator.tree,
            &state.reviewable_nodes,
            &state.ai.priority_prefix,
        );

        handle_child(&mut state);

        let children = state.navigator.tree.node(parent).children.clone();
        let expected_order = children
            .iter()
            .copied()
            .chain([sibling])
            .collect::<Vec<_>>();
        assert_eq!(state.ai.priority_prefix, expected_order);
        assert_eq!(
            state.review_order.iter_node_ids().collect::<Vec<_>>(),
            expected_order
        );
    }

    #[test]
    fn execute_action_with_comment_keeps_current_block_selected() {
        let (mut state, _file_id, block_ids) = build_state_with_file_block_count(2);
        let first_block = block_ids[0];
        state.navigator.set_current(first_block);
        state.focus_block = Some(first_block);

        execute_action_with(
            &mut state,
            PendingAction::Single {
                node_id: first_block,
                verdict: Verdict::Comment,
                note: Some("note".to_string()),
            },
            |_params| Ok(()),
        )
        .unwrap_or_else(|error| panic!("expected comment action to succeed: {error}"));

        assert_eq!(state.navigator.current_id(), first_block);
        assert_eq!(state.remaining_blocks, 2);
        assert_eq!(state.session_recap.comments, 1);
    }

    #[test]
    fn execute_action_with_comment_preserves_scroll_position_and_focus_state() {
        let file_path = temp_test_file_path("tui_comment_scroll_preserve");
        let file_lines = (1..=20)
            .map(|index| format!("scroll_line_{index:02}"))
            .collect::<Vec<_>>();
        let file_content = format!("{}\n", file_lines.join("\n"));
        let (mut state, _file_id, block_id) = build_state_with_block_file(
            &file_path,
            &file_content,
            &file_content,
            0,
            file_lines.len(),
        );
        state.navigator.set_current(block_id);
        state.focus_block = Some(block_id);
        state.pending_focus_scroll = false;
        state.scroll_offset = 5;

        execute_action_with(
            &mut state,
            PendingAction::Single {
                node_id: block_id,
                verdict: Verdict::Comment,
                note: Some("note".to_string()),
            },
            |_params| Ok(()),
        )
        .unwrap_or_else(|error| panic!("expected comment action to succeed: {error}"));

        assert_eq!(state.navigator.current_id(), block_id);
        assert_eq!(state.scroll_offset, 5);
        assert_eq!(state.focus_block, Some(block_id));
        assert!(!state.pending_focus_scroll);
        assert_eq!(state.session_recap.comments, 1);
    }

    #[test]
    fn handle_advance_review_target_moves_to_next_remaining_block() {
        let (mut state, _file_id, block_ids) = build_state_with_file_block_count(2);
        let first_block = block_ids[0];
        let second_block = block_ids[1];
        state.navigator.set_current(first_block);
        state.focus_block = Some(first_block);

        handle_advance_review_target(&mut state);

        assert_eq!(state.navigator.current_id(), second_block);
    }

    #[test]
    fn handle_advance_review_target_marks_current_block_temporarily_skipped() {
        let (mut state, _file_id, block_ids) = build_state_with_file_block_count(2);
        let first_block = block_ids[0];
        state.navigator.set_current(first_block);
        state.focus_block = Some(first_block);

        handle_advance_review_target(&mut state);

        assert!(state.skipped_nodes.contains(&first_block));
        let counts = footer_progress_counts(&state);
        assert_eq!(counts.skipped, 1);
        assert_eq!(counts.remaining, 2);
    }

    #[test]
    fn handle_next_marks_current_block_temporarily_skipped() {
        let (mut state, _file_id, block_ids) = build_state_with_file_block_count(2);
        let first_block = block_ids[0];
        state.navigator.set_current(first_block);
        state.focus_block = Some(first_block);

        handle_next(&mut state);

        assert!(state.skipped_nodes.contains(&first_block));
    }

    #[test]
    fn comment_action_clears_temporary_skip_state() {
        let (mut state, _file_id, block_ids) = build_state_with_file_block_count(1);
        let block_id = block_ids[0];
        state.skipped_nodes.insert(block_id);

        execute_action_with(
            &mut state,
            PendingAction::Single {
                node_id: block_id,
                verdict: Verdict::Comment,
                note: Some("note".to_string()),
            },
            |_params| Ok(()),
        )
        .unwrap_or_else(|error| panic!("expected comment action to succeed: {error}"));

        assert!(!state.skipped_nodes.contains(&block_id));
        assert!(state.commented_nodes.contains(&block_id));
    }

    #[test]
    fn batch_confirmation_threshold_defaults_to_skipping_single_sub_block_batch_actions() {
        let (state, file_id, _block_ids) = build_state_with_file_block_count(1);
        let action = PendingAction::from_node(&state.navigator.tree, file_id, Verdict::Approved);

        assert_eq!(batch_confirmation_count_for_action(&state, &action), None);
    }

    #[test]
    fn batch_confirmation_threshold_can_confirm_single_sub_block_batch_actions() {
        let (mut state, file_id, _block_ids) = build_state_with_file_block_count(1);
        state.confirm_batch = BatchConfirmPolicy::Threshold(1);
        let action = PendingAction::from_node(&state.navigator.tree, file_id, Verdict::Approved);

        assert_eq!(
            batch_confirmation_count_for_action(&state, &action),
            Some(1)
        );
    }

    #[test]
    fn batch_confirmation_threshold_never_disables_batch_confirmation() {
        let (mut state, file_id, _block_ids) = build_state_with_file_block_count(3);
        state.confirm_batch = BatchConfirmPolicy::Never;
        let action = PendingAction::from_node(&state.navigator.tree, file_id, Verdict::Approved);

        assert_eq!(batch_confirmation_count_for_action(&state, &action), None);
    }

    #[test]
    fn handle_parent_preserves_child_focus_block_for_parent_file() {
        let file_path = temp_test_file_path("tui_parent_focus_anchor");
        let file_content = "line1\nline2\nline3\n";
        let block_content = "line2\n";
        let (mut state, file_id, block_id) =
            build_state_with_block_file(&file_path, file_content, block_content, 1, 2);

        handle_parent(&mut state);

        assert_eq!(state.navigator.current_id(), file_id);
        assert_eq!(state.focus_block, Some(block_id));
        assert!(state.pending_focus_scroll);
    }

    #[test]
    fn content_cache_key_ignores_height_for_file_modes_when_width_matches() {
        let node_id = crate::tree::TreeBuilder::new().root();
        let key_a = content_frame_cache_key(
            node_id,
            None,
            TreeNodeKind::File,
            ViewMode::Diff,
            vcs::BlockDiffFocusMode::WholeBlock,
            20,
            80,
        );
        let key_b = content_frame_cache_key(
            node_id,
            None,
            TreeNodeKind::File,
            ViewMode::Diff,
            vcs::BlockDiffFocusMode::WholeBlock,
            40,
            80,
        );

        assert_eq!(key_a, key_b);
    }

    #[test]
    fn content_cache_key_is_none_for_non_cacheable_kinds() {
        let node_id = crate::tree::TreeBuilder::new().root();
        let key = content_frame_cache_key(
            node_id,
            None,
            TreeNodeKind::Directory,
            ViewMode::Diff,
            vcs::BlockDiffFocusMode::WholeBlock,
            12,
            80,
        );
        assert!(key.is_none());
    }

    #[test]
    fn content_frame_cache_stores_multiple_keys() {
        let node_id = crate::tree::TreeBuilder::new().root();
        let key_a = content_frame_cache_key(
            node_id,
            None,
            TreeNodeKind::Block,
            ViewMode::Diff,
            vcs::BlockDiffFocusMode::WholeBlock,
            20,
            80,
        );
        let key_b = content_frame_cache_key(
            node_id,
            None,
            TreeNodeKind::Block,
            ViewMode::Source,
            vcs::BlockDiffFocusMode::WholeBlock,
            20,
            80,
        );

        let Some(key_a) = key_a else {
            panic!("expected cache key");
        };

        let Some(key_b) = key_b else {
            panic!("expected cache key");
        };

        let mut cache = ContentFrameCache::with_capacity(2);
        let entry_a = Arc::new(BuiltContent {
            lines: vec![Line::from("a")],
            total_lines: 1,
            focus_row_range: None,
            comment_rows: None,
        });
        let entry_b = Arc::new(BuiltContent {
            lines: vec![Line::from("b")],
            total_lines: 1,
            focus_row_range: None,
            comment_rows: None,
        });
        let entry_c = Arc::new(BuiltContent {
            lines: vec![Line::from("c")],
            total_lines: 1,
            focus_row_range: None,
            comment_rows: None,
        });
        let key_c = content_frame_cache_key(
            node_id,
            None,
            TreeNodeKind::File,
            ViewMode::Source,
            vcs::BlockDiffFocusMode::WholeBlock,
            20,
            80,
        )
        .unwrap_or_else(|| panic!("expected cache key"));

        cache.insert(key_a, Arc::clone(&entry_a));
        cache.insert(key_b, Arc::clone(&entry_b));
        assert_eq!(cache.len(), 2);

        // Touch key_a so key_b becomes least recently used and gets evicted on
        // key_c insert.
        let hit_a = cache
            .get(&key_a)
            .unwrap_or_else(|| panic!("expected key_a hit"));
        assert!(Arc::ptr_eq(&hit_a, &entry_a));
        cache.insert(key_c, entry_c);

        assert_eq!(cache.len(), 2);
        assert!(cache.contains_key(&key_a));
        assert!(!cache.contains_key(&key_b));
        assert!(cache.contains_key(&key_c));
    }

    #[test]
    fn build_content_lines_with_frame_cache_shares_arc_without_cloning_lines() {
        let file_path = temp_test_file_path("tui_content_frame_cache_arc_sharing");
        let file_content = "fn demo() {\n    let x = 1;\n}\n";
        let (mut state, _file_id, block_id) =
            build_state_with_block_file(&file_path, file_content, file_content, 0, 3);
        let snapshot = ContentNodeSnapshot::from_node(state.navigator.tree.node(block_id));
        let palette = UiPalette::default();

        let first = build_content_lines_with_frame_cache(&mut state, &snapshot, &palette, 20, 80);
        let second = build_content_lines_with_frame_cache(&mut state, &snapshot, &palette, 30, 80);

        assert!(
            Arc::ptr_eq(&first, &second),
            "expected cache hit across height change to return shared Arc<BuiltContent>"
        );
    }

    #[test]
    fn content_frame_cache_bounds_entries_by_lru() {
        let file_path = temp_test_file_path("tui_content_frame_cache_bounded_lru");
        let file_content = "fn demo() {\n    let x = 1;\n}\n";
        let (mut state, _file_id, block_id) =
            build_state_with_block_file(&file_path, file_content, file_content, 0, 3);
        let snapshot = ContentNodeSnapshot::from_node(state.navigator.tree.node(block_id));
        let palette = UiPalette::default();

        for width in 40..72u16 {
            let _ =
                build_content_lines_with_frame_cache(&mut state, &snapshot, &palette, 20, width);
        }

        assert!(
            state.content_frame_cache.len() <= 16,
            "expected bounded content frame cache (<= 16 entries), got {}",
            state.content_frame_cache.len()
        );
    }

    #[test]
    fn large_file_scroll_frames_render_without_full_content_clones_or_rewrapping() {
        let file_path = temp_test_file_path("tui_large_file_scroll_perf");
        let line_count = 6_000usize;
        let mut file_content = String::with_capacity(line_count * 40);

        for index in 0..line_count {
            file_content.push_str(&format!("let value_{index:05} = {index} + 1;\n"));
        }

        let block_content = "let value_04000 = 4000 + 1;\n";
        let (mut state, _file_id, _block_id) =
            build_state_with_block_file(&file_path, &file_content, block_content, 4000, 4001);
        state.review_scope = ScopePreset::All;
        state.view_mode = ViewMode::Source;

        let mut terminal = Terminal::new(TestBackend::new(80, 30))
            .unwrap_or_else(|error| panic!("failed to build test terminal: {error}"));
        terminal
            .draw(|frame| ui(frame, &mut state))
            .unwrap_or_else(|error| panic!("initial draw failed: {error}"));

        assert_eq!(
            state.content_frame_cache.len(),
            1,
            "scrollable source file should only build scrollbar-adjusted width once"
        );

        let started = std::time::Instant::now();

        for offset in 4_000..4_080u16 {
            state.scroll_offset = offset;
            terminal
                .draw(|frame| ui(frame, &mut state))
                .unwrap_or_else(|error| panic!("scroll draw failed: {error}"));
        }

        let elapsed = started.elapsed();

        let buffer = terminal.backend().buffer();
        let rendered = buffer
            .content()
            .chunks(usize::from(buffer.area.width))
            .map(|row| row.iter().map(|cell| cell.symbol()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            rendered.contains("let value_04079 = 4079 + 1;"),
            "expected final scrolled line in rendered viewport:\n{rendered}"
        );
        assert!(
            elapsed < std::time::Duration::from_millis(250),
            "expected 80 scroll draws over {line_count}-line file to finish under 250ms, took {elapsed:?}"
        );
    }

    #[test]
    fn highlighted_tokens_for_line_reuses_cached_tokens() {
        let mut cache = HashMap::new();
        let first =
            highlighted_tokens_for_line(&mut cache, "let value = 42;", Some(&Language::Rust));
        let second =
            highlighted_tokens_for_line(&mut cache, "let value = 42;", Some(&Language::Rust));

        assert_eq!(first, second);
        assert_eq!(cache.len(), 1);
    }

    #[test]
    fn highlight_line_rust_recognizes_keyword_number_and_comment() {
        let tokens = highlight_line("let value = 42; // note", Some(&Language::Rust));
        let rendered = tokens
            .iter()
            .map(|token| (token.text.as_str(), token.kind))
            .collect::<Vec<_>>();

        assert_eq!(
            rendered,
            vec![
                ("let", TokenKind::Keyword),
                (" value = ", TokenKind::Base),
                ("42", TokenKind::Number),
                ("; ", TokenKind::Base),
                ("// note", TokenKind::Comment),
            ]
        );
    }

    #[test]
    fn highlight_line_rust_recognizes_string_literals() {
        let tokens = highlight_line("println!(\"hi\");", Some(&Language::Rust));
        let rendered = tokens
            .iter()
            .map(|token| (token.text.as_str(), token.kind))
            .collect::<Vec<_>>();

        assert_eq!(
            rendered,
            vec![
                ("println!(", TokenKind::Base),
                ("\"hi\"", TokenKind::String),
                (");", TokenKind::Base),
            ]
        );
    }

    #[test]
    fn highlight_line_markdown_recognizes_headings() {
        let tokens = highlight_line("## Setup", Some(&Language::Markdown));
        let rendered = tokens
            .iter()
            .map(|token| (token.text.as_str(), token.kind))
            .collect::<Vec<_>>();

        assert_eq!(
            rendered,
            vec![("##", TokenKind::Keyword), (" Setup", TokenKind::Strong)]
        );
    }

    #[test]
    fn highlight_line_markdown_recognizes_lists_and_inline_code() {
        let tokens = highlight_line("- Run `trueflow tui` first", Some(&Language::Markdown));
        let rendered = tokens
            .iter()
            .map(|token| (token.text.as_str(), token.kind))
            .collect::<Vec<_>>();

        assert_eq!(
            rendered,
            vec![
                ("-", TokenKind::Keyword),
                (" Run ", TokenKind::Base),
                ("`trueflow tui`", TokenKind::InlineCode),
                (" first", TokenKind::Base),
            ]
        );
    }

    #[test]
    fn highlight_line_markdown_recognizes_bold_and_italic_spans() {
        let tokens = highlight_line("Use **bold** and *italic* text", Some(&Language::Markdown));
        let rendered = tokens
            .iter()
            .map(|token| (token.text.as_str(), token.kind))
            .collect::<Vec<_>>();

        assert_eq!(
            rendered,
            vec![
                ("Use ", TokenKind::Base),
                ("**bold**", TokenKind::Strong),
                (" and ", TokenKind::Base),
                ("*italic*", TokenKind::Emphasis),
                (" text", TokenKind::Base),
            ]
        );
    }

    #[test]
    fn highlight_line_markdown_recognizes_links_quotes_and_fences() {
        let link_tokens = highlight_line(
            "Read [docs](https://trueflow.dev).",
            Some(&Language::Markdown),
        );
        assert_eq!(
            link_tokens
                .iter()
                .map(|token| (token.text.as_str(), token.kind))
                .collect::<Vec<_>>(),
            vec![
                ("Read ", TokenKind::Base),
                ("[docs](https://trueflow.dev)", TokenKind::Link),
                (".", TokenKind::Base),
            ]
        );

        assert_eq!(
            highlight_line("> quoted", Some(&Language::Markdown))
                .iter()
                .map(|token| (token.text.as_str(), token.kind))
                .collect::<Vec<_>>(),
            vec![("> quoted", TokenKind::Comment)]
        );
        assert_eq!(
            highlight_line("```rust", Some(&Language::Markdown))
                .iter()
                .map(|token| (token.text.as_str(), token.kind))
                .collect::<Vec<_>>(),
            vec![("```rust", TokenKind::InlineCode)]
        );
    }

    #[test]
    fn highlight_line_unknown_language_falls_back_to_plain_text() {
        let tokens = highlight_line("let value = 42; // note", Some(&Language::Unknown));

        assert_eq!(
            tokens,
            vec![HighlightToken {
                text: "let value = 42; // note".to_string(),
                kind: TokenKind::Base,
            }]
        );
    }

    #[test]
    fn highlight_line_without_language_falls_back_to_plain_text() {
        let tokens = highlight_line("let value = 42;", None);

        assert_eq!(
            tokens,
            vec![HighlightToken {
                text: "let value = 42;".to_string(),
                kind: TokenKind::Base,
            }]
        );
    }

    #[test]
    fn build_commit_scope_diff_uses_historical_file_content_when_current_path_is_missing() {
        let repo_root = temp_git_repo("tui_commit_scope_missing_current_path");
        let file_path = repo_root.join("src/lib.rs");
        fs::create_dir_all(file_path.parent().unwrap_or_else(|| Path::new(".")))
            .unwrap_or_else(|error| panic!("failed to create fixture directory: {error}"));

        fs::write(
            &file_path,
            "pub fn demo() {\n    println!(\"before\");\n}\n",
        )
        .unwrap_or_else(|error| panic!("failed to write initial fixture file: {error}"));
        run_git(&repo_root, &["add", "."]);
        run_git(&repo_root, &["commit", "-m", "Initial"]);

        fs::write(
            &file_path,
            "pub fn demo() {\n    println!(\"historical target\");\n}\n",
        )
        .unwrap_or_else(|error| panic!("failed to write target fixture file: {error}"));
        run_git(&repo_root, &["add", "."]);
        run_git(&repo_root, &["commit", "-m", "Update old path"]);
        let target_revision = run_git_stdout(&repo_root, &["rev-parse", "HEAD"])
            .trim()
            .to_string();

        run_git(&repo_root, &["mv", "src/lib.rs", "src/renamed.rs"]);
        run_git(&repo_root, &["commit", "-m", "Rename old path"]);
        assert!(
            !file_path.exists(),
            "test setup should remove old path from current worktree"
        );

        let mut state = build_test_state(
            ScopePreset::Commit {
                id: target_revision,
                summary: "Update old path".to_string(),
            },
            HashMap::new(),
        );
        state.repo_root = Some(repo_root);
        let node = ContentNodeSnapshot {
            id: state.navigator.tree.root(),
            kind: TreeNodeKind::Block,
            path: RepoPath::new("src/lib.rs").unwrap(),
            block: Some(Block {
                hash: crate::hashing::TreeHash::new("block"),
                content: "pub fn demo() {\n    println!(\"historical target\");\n}".to_string(),
                kind: BlockKind::Function,
                tags: vec![],
                complexity: None,
                start_line: 0,
                end_line: 3,
                start_byte: 0,
                end_byte: "pub fn demo() {\n    println!(\"historical target\");\n}".len(),
            }),
            language: Some(Language::Rust),
        };
        let palette = UiPalette::default();

        let content = build_block_lines(&mut state, &node, &palette, 5, 80);
        let rendered = content
            .lines
            .iter()
            .map(Line::to_string)
            .collect::<Vec<_>>();

        assert!(
            rendered.iter().all(|line| !line.contains("(File missing)")),
            "historical commit scope should not depend on current worktree path: {rendered:?}"
        );
        assert!(
            rendered
                .iter()
                .any(|line| line.contains("historical target")),
            "expected rendered diff to use historical file content: {rendered:?}"
        );
    }

    #[test]
    fn load_workdir_scope_file_contents_uses_repo_root() {
        let repo_root = temp_git_repo("tui_workdir_scope_file_contents_repo_root");
        let file_path = repo_root.join("src/lib.rs");
        fs::create_dir_all(file_path.parent().unwrap_or_else(|| Path::new(".")))
            .unwrap_or_else(|error| panic!("failed to create fixture directory: {error}"));
        fs::write(&file_path, "pub fn from_repo_root() {}\n")
            .unwrap_or_else(|error| panic!("failed to write fixture file: {error}"));

        let contents = load_file_contents_for_scope(
            &ScopePreset::MainDiff,
            Some(&repo_root),
            &RepoPath::new("src/lib.rs").unwrap(),
        )
        .unwrap_or_else(|error| panic!("failed to load file contents: {error:#}"));

        assert_eq!(
            contents.as_deref(),
            Some("pub fn from_repo_root() {}\n"),
            "workdir-backed TUI source rendering should not depend on process cwd"
        );
    }

    #[test]
    fn build_block_diff_lines_uses_repo_relative_path_for_commit_scope_blocks() {
        let repo_root = temp_git_repo("tui_commit_scope");
        let package_dir = repo_root.join("pkg");
        let file_path = package_dir.join("src/lib.rs");
        fs::create_dir_all(file_path.parent().unwrap_or_else(|| Path::new(".")))
            .unwrap_or_else(|error| panic!("failed to create fixture directory: {error}"));

        let initial = include_str!("../../example_repos/basic_changes/src/main.rs");
        let updated = initial.replace("Hello, world!", "Hello from commit scope");
        fs::write(&file_path, initial)
            .unwrap_or_else(|error| panic!("failed to write initial fixture file: {error}"));

        run_git(&repo_root, &["add", "."]);
        run_git(&repo_root, &["commit", "-m", "Initial"]);

        fs::write(&file_path, updated)
            .unwrap_or_else(|error| panic!("failed to write updated fixture file: {error}"));
        run_git(&repo_root, &["add", "."]);
        run_git(&repo_root, &["commit", "-m", "Update greeting"]);

        let revision = run_git_stdout(&repo_root, &["rev-parse", "HEAD"])
            .trim()
            .to_string();
        let repo = gix::open(&repo_root)
            .unwrap_or_else(|error| panic!("failed to open git fixture repo: {error}"));
        let hunks = vcs::diff_hunks_for_file_in_revision(
            &repo,
            &revision,
            &RepoPath::new("pkg/src/lib.rs").unwrap(),
        )
        .unwrap_or_else(|error| panic!("failed to compute revision diff hunks: {error}"));
        assert!(
            !hunks.is_empty(),
            "expected fixture commit to produce diff hunks"
        );

        let mut state = build_test_state(
            ScopePreset::Commit {
                id: revision,
                summary: "Update greeting".to_string(),
            },
            HashMap::from([(
                PathBuf::from("pkg/src/lib.rs"),
                Ok(vcs::FileDiff::Text {
                    changed_path: vcs::ChangedPath::identity(
                        RepoPath::new("pkg/src/lib.rs").unwrap(),
                    ),
                    hunks,
                }),
            )]),
        );

        let node = ContentNodeSnapshot {
            id: state.navigator.tree.root(),
            kind: TreeNodeKind::Block,
            path: RepoPath::new("src/lib.rs").unwrap(),
            block: Some(Block {
                hash: crate::hashing::TreeHash::new("block"),
                content: "fn main() {\n    println!(\"Hello from commit scope\");\n}".to_string(),
                kind: BlockKind::Function,
                tags: vec![],
                complexity: None,
                start_line: 0,
                end_line: 3,
                start_byte: 0,
                end_byte: "fn main() {\n    println!(\"Hello from commit scope\");\n}".len(),
            }),
            language: Some(Language::Rust),
        };
        let palette = UiPalette::default();

        let content = build_block_lines(&mut state, &node, &palette, 3, 80);
        let rendered = content
            .lines
            .iter()
            .map(Line::to_string)
            .collect::<Vec<_>>();

        assert!(
            rendered
                .iter()
                .all(|line| !line.contains("(No diff changes in this block)")),
            "expected real diff rows for commit scope block, got: {rendered:?}"
        );
    }

    #[test]
    fn dirty_target_diff_mode_shows_uncommitted_hunks() {
        // GIVEN: `main` with only an uncommitted working-tree edit
        let repo_root = temp_git_repo("tui_dirty_target_diff");
        let file_path = repo_root.join("src/lib.rs");
        fs::create_dir_all(file_path.parent().unwrap_or_else(|| Path::new(".")))
            .unwrap_or_else(|error| panic!("failed to create fixture directory: {error}"));
        fs::write(&file_path, "fn demo() {\n    committed();\n}\n")
            .unwrap_or_else(|error| panic!("failed to write committed fixture: {error}"));
        run_git(&repo_root, &["add", "."]);
        run_git(&repo_root, &["commit", "-m", "Initial"]);
        run_git(&repo_root, &["branch", "-M", "main"]);
        let edited = "fn demo() {\n    uncommitted();\n}\n";
        fs::write(&file_path, edited)
            .unwrap_or_else(|error| panic!("failed to write working-tree edit: {error}"));

        // WHEN: the `--target dirty` scope renders the block in diff mode
        let (scope, _) = scope_preset_for_cli_targets(false, &[ReviewTarget::DirtyWorktree]);
        let mut state = build_test_state(scope, HashMap::new());
        state.repo_root = Some(repo_root);
        state.view_mode = ViewMode::Diff;
        let node = ContentNodeSnapshot {
            id: state.navigator.tree.root(),
            kind: TreeNodeKind::Block,
            path: RepoPath::new("src/lib.rs").unwrap(),
            block: Some(test_block(edited.to_string(), BlockKind::Function, 0, 3)),
            language: Some(Language::Rust),
        };
        let content = build_block_lines(&mut state, &node, &UiPalette::default(), 10, 80);
        let rendered = content
            .lines
            .iter()
            .map(Line::to_string)
            .collect::<Vec<_>>();

        // THEN: the HEAD-to-working-tree hunk is shown
        assert!(
            rendered
                .iter()
                .any(|line| line.trim_start().starts_with('+') && line.contains("uncommitted();")),
            "expected the uncommitted edit as an added row, got: {rendered:?}"
        );
        assert!(
            rendered
                .iter()
                .any(|line| line.trim_start().starts_with('-') && line.contains("committed();")),
            "expected the HEAD line as a removed row, got: {rendered:?}"
        );
    }

    #[test]
    fn fingerprint_and_target_kind_for_root_uses_tree_hash() {
        let mut builder = TreeBuilder::new();
        let root = builder.root();
        let src = builder.add_dir(root, "src".to_string(), "src".to_string());
        let file = builder.add_file(
            src,
            "lib.rs".to_string(),
            "src/lib.rs".to_string(),
            "file-hash".to_string(),
            Language::Rust,
        );
        builder.add_block(
            file,
            "function".to_string(),
            "src/lib.rs".to_string(),
            test_block("fn run() {}".to_string(), BlockKind::Function, 0, 1),
            Language::Rust,
        );
        let tree = builder.finalize();
        let root_node = tree.node(root);

        let (fingerprint, kind) = fingerprint_and_target_kind_for_node(root_node);
        assert_eq!(fingerprint, root_node.hash.to_string());
        assert_eq!(kind, ReviewTargetKind::Tree);
    }

    #[test]
    fn footer_progress_uses_session_remaining_blocks_not_scope_total() {
        let mut state = build_test_state(ScopePreset::MainDiff, HashMap::new());
        state.total_blocks = 5;
        state.initial_remaining_blocks = 1;
        state.remaining_blocks = 1;

        let counts = footer_progress_counts(&state);

        assert_eq!(counts.reviewed, 0);
        assert_eq!(counts.commented, 0);
        assert_eq!(counts.skipped, 0);
        assert_eq!(counts.remaining, 1);
        assert_eq!(counts.total, 1);
    }

    #[test]
    fn footer_progress_reaches_complete_when_session_blocks_are_done() {
        let mut state = build_test_state(ScopePreset::MainDiff, HashMap::new());
        state.total_blocks = 5;
        state.initial_remaining_blocks = 1;
        state.remaining_blocks = 0;

        let ratio = footer_progress_ratio(&state);
        let counts = footer_progress_counts(&state);

        assert_eq!(counts.reviewed, 1);
        assert_eq!(counts.commented, 0);
        assert_eq!(counts.skipped, 0);
        assert_eq!(counts.remaining, 0);
        assert_eq!(counts.total, 1);
        assert!((ratio - 1.0).abs() < f64::EPSILON);
    }

    #[test]
    fn footer_progress_counts_commented_blocks_as_still_remaining() {
        let (mut state, _file_id, block_ids) = build_state_with_file_block_count(2);
        let first_block = block_ids[0];

        execute_action_with(
            &mut state,
            PendingAction::Single {
                node_id: first_block,
                verdict: Verdict::Comment,
                note: Some("note".to_string()),
            },
            |_params| Ok(()),
        )
        .unwrap_or_else(|error| panic!("expected comment action to succeed: {error}"));

        let counts = footer_progress_counts(&state);

        assert_eq!(counts.reviewed, 0);
        assert_eq!(counts.commented, 1);
        assert_eq!(counts.skipped, 0);
        assert_eq!(counts.remaining, 2);
        assert_eq!(counts.total, 2);
    }

    #[test]
    fn approve_action_prunes_visible_ancestors_after_last_block() {
        let file_path = temp_test_file_path("tui_approve_prunes_ancestors");
        let file_content = "fn checked() {}\n";
        let (mut state, file_id, block_id) =
            build_state_with_block_file(&file_path, file_content, file_content, 0, 1);

        execute_action_with(
            &mut state,
            PendingAction::Single {
                node_id: block_id,
                verdict: Verdict::Approved,
                note: None,
            },
            |_params| Ok(()),
        )
        .unwrap_or_else(|error| panic!("expected approve action to succeed: {error}"));

        assert!(state.navigator.is_visible(state.navigator.tree.root()));
        assert!(!state.navigator.is_visible(file_id));
        assert!(!state.navigator.is_visible(block_id));
        assert!(state.reviewable_nodes.is_empty());
        assert_eq!(state.remaining_blocks, 0);
    }

    #[test]
    fn footer_progress_line_formats_review_comment_and_remaining_counts() {
        let (mut state, _file_id, block_ids) = build_state_with_file_block_count(2);
        state.reviewable_nodes.remove(&block_ids[0]);
        state.remaining_blocks = 1;
        state.commented_nodes.insert(block_ids[1]);
        let palette = UiPalette::default();

        let line = footer_progress_line(&state, &palette);

        assert_eq!(line.to_string(), "1 reviewed · 1 commented · 1 remaining");
        assert_eq!(line.spans[0].style.fg, Some(palette.add));
        assert_eq!(line.spans[2].style.fg, Some(palette.orange));
        assert_eq!(line.spans[4].style.fg, Some(palette.yellow));
    }

    #[test]
    fn footer_progress_line_includes_skipped_count_when_present() {
        let (mut state, _file_id, block_ids) = build_state_with_file_block_count(3);
        state.reviewable_nodes.remove(&block_ids[0]);
        state.remaining_blocks = 2;
        state.commented_nodes.insert(block_ids[1]);
        state.skipped_nodes.insert(block_ids[2]);
        let palette = UiPalette::default();

        let line = footer_progress_line(&state, &palette);

        assert_eq!(
            line.to_string(),
            "1 reviewed · 1 commented · 1 skipped · 2 remaining"
        );
        assert_eq!(line.spans[4].style.fg, Some(palette.dim));
    }

    #[test]
    fn footer_progress_bar_widths_stack_comment_skip_and_review_segments() {
        let counts = FooterProgressCounts {
            reviewed: 2,
            commented: 1,
            skipped: 1,
            remaining: 2,
            total: 4,
        };

        let widths = footer_progress_bar_widths(counts, 20);

        assert_eq!(
            widths,
            FooterProgressBarWidths {
                commented: 5,
                skipped: 5,
                reviewed: 10,
                empty: 0,
            }
        );
    }

    #[test]
    fn footer_progress_bar_widths_leave_empty_space_for_unseen_remaining_blocks() {
        let counts = FooterProgressCounts {
            reviewed: 1,
            commented: 1,
            skipped: 1,
            remaining: 4,
            total: 5,
        };

        let widths = footer_progress_bar_widths(counts, 20);

        assert_eq!(
            widths,
            FooterProgressBarWidths {
                commented: 4,
                skipped: 4,
                reviewed: 4,
                empty: 8,
            }
        );
    }

    #[test]
    fn recap_summary_reports_no_activity_when_session_is_empty() {
        let mut state = build_test_state(ScopePreset::MainDiff, HashMap::new());
        state.total_blocks = 3;
        state.initial_remaining_blocks = 0;
        state.remaining_blocks = 0;

        let lines = recap_summary_lines(&state);
        assert!(
            lines
                .iter()
                .any(|line| line.contains("All Done (no reviews or feedback recorded)")),
            "expected no-activity recap message, got: {lines:?}"
        );
    }

    #[test]
    fn recap_summary_reports_scope_coverage_delta_and_rollups() {
        let mut state = build_test_state(ScopePreset::MainDiff, HashMap::new());
        state.total_blocks = 10;
        state.initial_remaining_blocks = 4;
        state.remaining_blocks = 0;
        state.session_recap.approved_blocks = 4;
        state.session_recap.comments = 2;

        let lines = recap_summary_lines(&state);
        assert!(
            lines
                .iter()
                .any(|line| line.contains("Scope coverage: 60.0% -> 100.0% (+40.0%)")),
            "expected coverage delta line, got: {lines:?}"
        );
        assert!(
            lines
                .iter()
                .any(|line| line.contains("Approvals: 4 blocks")),
            "expected approvals rollup, got: {lines:?}"
        );
        assert!(
            lines.iter().any(|line| line.contains("Notes: 2")),
            "expected notes rollup, got: {lines:?}"
        );
        assert!(
            !lines.iter().any(|line| line.contains("Questions:")),
            "did not expect separate questions rollup, got: {lines:?}"
        );
    }

    #[test]
    fn recap_key_handler_uses_configured_done_quit_and_escape_keys() {
        let keybinds = crate::config::TuiKeybindsConfig {
            recap_done: 'f',
            quit: 'x',
            ..crate::config::TuiKeybindsConfig::default()
        };
        assert_eq!(
            recap_action_for_key_code(&keybinds, KeyCode::Char('f')),
            Some(RecapAction::ReviewSomethingElse)
        );
        assert_eq!(
            recap_action_for_key_code(&keybinds, KeyCode::Char('x')),
            Some(RecapAction::Exit)
        );
        assert_eq!(
            recap_action_for_key_code(&keybinds, KeyCode::Esc),
            Some(RecapAction::Exit)
        );
        assert_eq!(
            recap_action_for_key_code(&keybinds, KeyCode::Char('d')),
            None
        );
        assert_eq!(
            recap_action_for_key_code(&keybinds, KeyCode::Char('m')),
            None
        );
    }

    #[test]
    fn recap_footer_hint_text_uses_configured_keybinds() {
        let default_keybinds = crate::config::TuiKeybindsConfig::default();
        assert_eq!(
            recap_footer_hint_text(&default_keybinds),
            "Press [d] review something else or [q/Esc] exit"
        );

        let custom_keybinds = crate::config::TuiKeybindsConfig {
            scroll_up: 'i',
            scroll_down: 'k',
            prev: 'j',
            next: 'l',
            parent: 'u',
            child: 'o',
            approve: 'y',
            note: 'e',
            toggle_view: 'v',
            speed_read: 's',
            root: 'z',
            recap_done: 'f',
            focused_pass: 'w',
            quit: 'x',
        };
        assert_eq!(
            recap_footer_hint_text(&custom_keybinds),
            "Press [f] review something else or [x/Esc] exit"
        );
    }

    #[test]
    fn execute_mark_for_tui_runs_noninteractive_without_suspend() {
        let calls = std::cell::RefCell::new(Vec::new());

        execute_mark_for_tui(
            || {
                calls.borrow_mut().push("noninteractive");
                Ok(())
            },
            || {
                calls.borrow_mut().push("suspend");
                Ok(())
            },
        )
        .unwrap_or_else(|error| panic!("expected mark execution: {error}"));

        assert_eq!(calls.into_inner(), vec!["noninteractive"]);
    }

    #[test]
    fn execute_mark_for_tui_falls_back_after_noninteractive_signing_failure() {
        let calls = std::cell::RefCell::new(Vec::new());

        execute_mark_for_tui(
            || {
                calls.borrow_mut().push("noninteractive");
                Err(anyhow!("non-interactive GPG signing failed"))
            },
            || {
                calls.borrow_mut().push("suspend");
                Ok(())
            },
        )
        .unwrap_or_else(|error| panic!("expected fallback mark execution: {error}"));

        assert_eq!(calls.into_inner(), vec!["noninteractive", "suspend"]);
    }

    #[test]
    fn execute_mark_for_tui_does_not_retry_non_signing_failure() {
        let calls = std::cell::RefCell::new(Vec::new());

        let error = execute_mark_for_tui(
            || {
                calls.borrow_mut().push("noninteractive");
                Err(anyhow!("store append failed"))
            },
            || {
                calls.borrow_mut().push("suspend");
                Ok(())
            },
        )
        .unwrap_err();

        assert_eq!(error.to_string(), "store append failed");
        assert_eq!(calls.into_inner(), vec!["noninteractive"]);
    }

    #[test]
    fn mark_terminal_suspend_requirement_without_signing_key_is_not_required() {
        assert_eq!(
            mark::suspend_policy_for_signing_key(None),
            mark::TerminalSuspendRequirement::NotRequired
        );
    }

    #[test]
    fn mark_terminal_suspend_requirement_with_signing_key_is_required() {
        assert_eq!(
            mark::suspend_policy_for_signing_key(Some("ABC123")),
            mark::TerminalSuspendRequirement::Required
        );
    }

    #[test]
    fn toggle_speed_read_mode_starts_paused_on_block_node() {
        let (mut state, block_id) = build_state_with_single_block("alpha beta gamma");
        assert!(state.speed_read.is_none());

        toggle_speed_read_mode(&mut state);

        let Some(mode) = state.speed_read.as_ref() else {
            panic!("expected speed read mode to activate");
        };

        assert_eq!(mode.node_id, block_id);
        assert_eq!(mode.model.playback, PlaybackState::Paused);
        assert!(mode.next_tick_at.is_none());
    }

    #[test]
    fn toggle_speed_read_mode_ignores_non_block_nodes() {
        let mut state = build_test_state(ScopePreset::All, HashMap::new());
        state.navigator.jump_root();

        toggle_speed_read_mode(&mut state);

        assert!(state.speed_read.is_none());
    }

    #[test]
    fn speed_read_space_starts_playback_when_mode_is_paused() {
        let (mut state, _) = build_state_with_single_block("alpha beta gamma delta");
        toggle_speed_read_mode(&mut state);

        assert!(handle_speed_read_key_binding(
            &mut state,
            KeyCode::Char(' ')
        ));

        let Some(mode) = state.speed_read.as_ref() else {
            panic!("expected speed read mode to remain active");
        };

        assert_eq!(mode.model.playback, PlaybackState::Playing);
        assert!(mode.next_tick_at.is_some());
    }

    #[test]
    fn speed_read_boundary_adjustments_do_not_write_unchanged_defaults() {
        let dir = temp_test_dir("speed_read_noop_boundary_persist");
        let config_path = dir.join("trueflow.toml");
        let config = TuiSpeedReadConfig {
            default_wpm: 900,
            max_wpm: 900,
            default_chunk_words: 5,
            max_chunk_words: 5,
            ..TuiSpeedReadConfig::default()
        };
        let (mut state, _) = build_state_with_single_block("alpha beta gamma delta");
        state.speed_read = SpeedReadController::new(config, SpeedReadDefaultsWriter::in_dir(dir));

        toggle_speed_read_mode(&mut state);
        assert!(handle_speed_read_key_binding(
            &mut state,
            KeyCode::Char('=')
        ));
        assert!(handle_speed_read_key_binding(
            &mut state,
            KeyCode::Char(']')
        ));

        let did_flush = state
            .speed_read
            .flush_due_defaults(Instant::now() + std::time::Duration::from_secs(1))
            .unwrap_or_else(|error| panic!("flush speed-read defaults: {error}"));

        assert!(!did_flush);
        assert!(
            !config_path.exists(),
            "boundary no-op speed-read adjustments should not create a config file"
        );
    }

    #[test]
    fn speed_read_persist_respects_layered_bounds() {
        let dir = temp_test_dir("speed_read_layered_bounds_persist");
        let home = dir.join("home");
        let project = dir.join("project");
        fs::create_dir_all(&home)
            .unwrap_or_else(|error| panic!("failed to create {home:?}: {error}"));
        fs::create_dir_all(&project)
            .unwrap_or_else(|error| panic!("failed to create {project:?}: {error}"));
        fs::write(
            home.join(".trueflow.toml"),
            "[tui.speed_read]\nmax_wpm = 1200\n",
        )
        .unwrap_or_else(|error| panic!("failed to write global config: {error}"));
        let config = TuiSpeedReadConfig {
            default_wpm: 900,
            max_wpm: 1200,
            ..TuiSpeedReadConfig::default()
        };
        let (mut state, _) = build_state_with_single_block("alpha beta gamma delta");
        state.speed_read = SpeedReadController::new(
            config,
            SpeedReadDefaultsWriter::new(project.clone(), Some(home), project.clone()),
        );

        toggle_speed_read_mode(&mut state);
        assert!(handle_speed_read_key_binding(
            &mut state,
            KeyCode::Char('=')
        ));
        let wpm = state
            .speed_read
            .as_ref()
            .map(|mode| mode.model.settings.wpm)
            .unwrap_or_else(|| panic!("expected speed read mode"));
        assert!(
            wpm > 900,
            "expected the raised speed to exceed built-in max"
        );

        let result = state.speed_read.flush_pending_defaults();
        assert!(result.is_ok(), "save failed: {result:?}");
        let saved = fs::read_to_string(project.join("trueflow.toml"))
            .unwrap_or_else(|error| panic!("failed to read saved config: {error}"));
        assert!(saved.contains(&format!("default_wpm = {wpm}")), "{saved}");
    }

    #[test]
    fn speed_read_save_failure_is_reported_in_footer_without_exiting() {
        let dir = temp_test_dir("speed_read_save_failure_status");
        fs::create_dir_all(&dir)
            .unwrap_or_else(|error| panic!("failed to create {dir:?}: {error}"));
        let config_path = dir.join("trueflow.toml");
        fs::write(&config_path, "[tui\n")
            .unwrap_or_else(|error| panic!("failed to write {config_path:?}: {error}"));
        let (mut state, _) = build_state_with_single_block("alpha beta gamma delta");
        state.speed_read = SpeedReadController::new(
            TuiSpeedReadConfig::default(),
            SpeedReadDefaultsWriter::in_dir(dir),
        );

        toggle_speed_read_mode(&mut state);
        assert!(handle_speed_read_key_binding(
            &mut state,
            KeyCode::Char('=')
        ));
        assert!(flush_due_speed_read_defaults(
            &mut state,
            Instant::now() + std::time::Duration::from_secs(1),
        ));

        let Some(error) = state.action_error.clone() else {
            panic!("expected the idle save failure to be shown in the footer");
        };

        assert!(error.contains("Speed-read defaults not saved"), "{error}");
        assert!(render_screen(&mut state, 120, 24).contains("Speed-read defaults not saved"));

        assert!(clear_action_error(&mut state));
        assert!(handle_speed_read_key_binding(
            &mut state,
            KeyCode::Char('=')
        ));
        assert!(!flush_pending_speed_read_defaults(&mut state));
        assert!(
            state.action_error.is_some(),
            "expected the save failure on exit to be shown in the footer"
        );
        assert!(
            flush_pending_speed_read_defaults(&mut state),
            "the failed save is dropped, so exiting again proceeds"
        );
        assert_eq!(
            fs::read_to_string(&config_path).unwrap_or_default(),
            "[tui\n",
            "a failed save must not rewrite the config"
        );
    }

    #[test]
    fn toggle_speed_read_mode_with_whitespace_only_content_stays_paused_without_next_tick() {
        let (mut state, _) = build_state_with_single_block("  \n\t  ");

        toggle_speed_read_mode(&mut state);

        let Some(mode) = state.speed_read.as_ref() else {
            panic!("expected speed read mode to activate");
        };

        assert!(mode.model.phrases.is_empty());
        assert_eq!(mode.model.playback, PlaybackState::Paused);
        assert!(mode.next_tick_at.is_none());
    }

    #[test]
    fn speed_read_autoplay_timeout_exits_to_normal_view_at_end() {
        let (mut state, _) = build_state_with_single_block("alpha beta");
        toggle_speed_read_mode(&mut state);
        assert!(handle_speed_read_key_binding(
            &mut state,
            KeyCode::Char(' ')
        ));

        if let Some(mode) = state.speed_read.as_mut() {
            mode.next_tick_at = Some(Instant::now());
        }

        let updated = handle_speed_read_autoplay_timeout(
            &mut state,
            Instant::now() + std::time::Duration::from_millis(5),
        );
        assert!(updated);
        assert!(state.speed_read.is_none());
    }
}

struct UiPalette {
    bg: Color,
    fg: Color,
    code_fg: Color,
    dim: Color,
    add: Color,
    del: Color,
    orange: Color,
    yellow: Color,
    keyword: Color,
    string: Color,
    number: Color,
    comment: Color,
    code_bg: Color,
    meta_bg: Color,
    meta_border: Color,
    context: Color,
}

impl Default for UiPalette {
    fn default() -> Self {
        Self {
            bg: Color::Rgb(248, 248, 245),
            fg: Color::Rgb(60, 56, 54),
            code_fg: Color::Rgb(40, 40, 40),
            dim: Color::Rgb(146, 131, 116),
            add: Color::Rgb(184, 187, 38),
            del: Color::Rgb(251, 73, 52),
            orange: Color::Rgb(214, 93, 14),
            yellow: Color::Rgb(215, 153, 33),
            keyword: Color::Rgb(69, 133, 136),
            string: Color::Rgb(215, 153, 33),
            number: Color::Rgb(177, 98, 134),
            comment: Color::Rgb(124, 111, 100),
            code_bg: Color::Rgb(240, 240, 238),
            meta_bg: Color::Rgb(244, 244, 242),
            meta_border: Color::Rgb(204, 204, 200),
            context: Color::Rgb(200, 200, 196),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TokenKind {
    Base,
    Keyword,
    String,
    Number,
    Comment,
    InlineCode,
    Strong,
    Emphasis,
    Link,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct HighlightToken {
    text: String,
    kind: TokenKind,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct HighlightLineCacheKey {
    line: String,
    language: Option<Language>,
}

#[derive(Debug, Clone, Copy)]
struct LanguageHighlightRules {
    keywords: &'static [&'static str],
    line_comment_start: Option<&'static str>,
}

#[derive(Debug, Clone, Copy)]
struct LineHighlighter {
    rules: LanguageHighlightRules,
}

impl LineHighlighter {
    fn tokenize_line(self, line: &str) -> Vec<HighlightToken> {
        if line.is_empty() {
            return Vec::new();
        }

        let mut tokens = Vec::new();
        let mut index = 0;

        while index < line.len() {
            let rest = &line[index..];

            if let Some(comment_start) = self.rules.line_comment_start
                && rest.starts_with(comment_start)
            {
                tokens.push(HighlightToken {
                    text: rest.to_string(),
                    kind: TokenKind::Comment,
                });
                break;
            }

            if let Some(string_end) = consume_string_literal(rest) {
                tokens.push(HighlightToken {
                    text: rest[..string_end].to_string(),
                    kind: TokenKind::String,
                });
                index += string_end;
                continue;
            }

            if let Some(number_end) = consume_number(rest) {
                tokens.push(HighlightToken {
                    text: rest[..number_end].to_string(),
                    kind: TokenKind::Number,
                });
                index += number_end;
                continue;
            }

            if let Some(identifier_end) = consume_identifier(rest) {
                let text = &rest[..identifier_end];
                let kind = if self.rules.keywords.contains(&text) {
                    TokenKind::Keyword
                } else {
                    TokenKind::Base
                };
                push_token(&mut tokens, text, kind);
                index += identifier_end;
                continue;
            }

            let char_end = rest
                .char_indices()
                .nth(1)
                .map(|(next, _)| next)
                .unwrap_or(rest.len());
            push_token(&mut tokens, &rest[..char_end], TokenKind::Base);
            index += char_end;
        }

        tokens
    }
}

fn highlight_line(line: &str, language: Option<&Language>) -> Vec<HighlightToken> {
    if matches!(language, Some(Language::Markdown)) {
        return highlight_markdown_line(line);
    }

    match line_highlighter_for(language) {
        Some(highlighter) => highlighter.tokenize_line(line),
        None => plain_text_tokens(line),
    }
}

fn highlight_markdown_line(line: &str) -> Vec<HighlightToken> {
    if line.is_empty() {
        return Vec::new();
    }

    let content_start = markdown_content_start(line);
    let (leading, content) = line.split_at(content_start);

    if markdown_is_fence_line(content) {
        return markdown_prefix_tokens(leading, content, TokenKind::InlineCode);
    }

    if let Some(marker_len) = markdown_heading_marker_len(content) {
        let (marker, heading) = content.split_at(marker_len);
        let mut tokens = Vec::new();
        push_token(&mut tokens, leading, TokenKind::Base);
        push_token(&mut tokens, marker, TokenKind::Keyword);
        push_token(&mut tokens, heading, TokenKind::Strong);
        return tokens;
    }

    if content.starts_with('>') {
        return markdown_prefix_tokens(leading, content, TokenKind::Comment);
    }

    if let Some(marker_len) = markdown_list_marker_len(content) {
        let (marker, rest) = content.split_at(marker_len);
        let mut tokens = Vec::new();
        push_token(&mut tokens, leading, TokenKind::Base);
        push_token(&mut tokens, marker.trim_end(), TokenKind::Keyword);
        let marker_tail = &marker[marker.trim_end().len()..];
        push_token(&mut tokens, marker_tail, TokenKind::Base);
        extend_tokens(&mut tokens, highlight_markdown_inline(rest));
        return tokens;
    }

    let mut tokens = Vec::new();
    push_token(&mut tokens, leading, TokenKind::Base);
    extend_tokens(&mut tokens, highlight_markdown_inline(content));
    tokens
}

fn markdown_content_start(line: &str) -> usize {
    let mut spaces = 0usize;

    for (index, ch) in line.char_indices() {
        match ch {
            ' ' if spaces < 3 => spaces += 1,
            _ => return index,
        }
    }

    line.len()
}

fn markdown_prefix_tokens(leading: &str, content: &str, kind: TokenKind) -> Vec<HighlightToken> {
    let mut tokens = Vec::new();
    push_token(&mut tokens, leading, TokenKind::Base);
    push_token(&mut tokens, content, kind);
    tokens
}

fn markdown_is_fence_line(content: &str) -> bool {
    content.starts_with("```") || content.starts_with("~~~")
}

fn markdown_heading_marker_len(content: &str) -> Option<usize> {
    let marker_len = content.bytes().take_while(|byte| *byte == b'#').count();

    if !(1..=6).contains(&marker_len) {
        return None;
    }

    if content.len() == marker_len
        || content[marker_len..]
            .chars()
            .next()
            .is_some_and(char::is_whitespace)
    {
        Some(marker_len)
    } else {
        None
    }
}

fn markdown_list_marker_len(content: &str) -> Option<usize> {
    if content.len() >= 2 {
        let mut chars = content.chars();

        if let (Some(marker @ ('-' | '*' | '+')), Some(space)) = (chars.next(), chars.next())
            && space.is_whitespace()
        {
            return Some(marker.len_utf8() + space.len_utf8());
        }
    }

    let digit_len = content.bytes().take_while(u8::is_ascii_digit).count();

    if digit_len == 0 || digit_len > 9 {
        return None;
    }

    let rest = &content[digit_len..];
    let mut chars = rest.chars();

    if let (Some(marker @ ('.' | ')')), Some(space)) = (chars.next(), chars.next())
        && space.is_whitespace()
    {
        return Some(digit_len + marker.len_utf8() + space.len_utf8());
    }

    None
}

fn highlight_markdown_inline(line: &str) -> Vec<HighlightToken> {
    let mut tokens = Vec::new();
    let mut index = 0usize;

    while index < line.len() {
        let rest = &line[index..];

        if let Some(token_len) = markdown_delimited_span_len(rest, "`") {
            push_token(&mut tokens, &rest[..token_len], TokenKind::InlineCode);
            index += token_len;
            continue;
        }

        if let Some(token_len) = markdown_delimited_span_len(rest, "**") {
            push_token(&mut tokens, &rest[..token_len], TokenKind::Strong);
            index += token_len;
            continue;
        }

        if let Some(token_len) = markdown_delimited_span_len(rest, "__") {
            push_token(&mut tokens, &rest[..token_len], TokenKind::Strong);
            index += token_len;
            continue;
        }

        if let Some(token_len) = markdown_delimited_span_len(rest, "*") {
            push_token(&mut tokens, &rest[..token_len], TokenKind::Emphasis);
            index += token_len;
            continue;
        }

        if let Some(token_len) = markdown_delimited_span_len(rest, "_") {
            push_token(&mut tokens, &rest[..token_len], TokenKind::Emphasis);
            index += token_len;
            continue;
        }

        if let Some(token_len) = markdown_link_span_len(rest) {
            push_token(&mut tokens, &rest[..token_len], TokenKind::Link);
            index += token_len;
            continue;
        }

        let plain_len = markdown_plain_span_len(rest);
        push_token(&mut tokens, &rest[..plain_len], TokenKind::Base);
        index += plain_len;
    }

    tokens
}

fn markdown_delimited_span_len(rest: &str, delimiter: &str) -> Option<usize> {
    if !rest.starts_with(delimiter) {
        return None;
    }

    let start = delimiter.len();
    let end = rest[start..].find(delimiter)? + start;
    (end > start).then_some(end + delimiter.len())
}

fn markdown_link_span_len(rest: &str) -> Option<usize> {
    if !rest.starts_with('[') {
        return None;
    }

    let label_end = rest.find("](")?;

    if label_end <= 1 {
        return None;
    }

    let url_start = label_end + 2;
    let url_end = rest[url_start..].find(')')? + url_start;
    (url_end > url_start).then_some(url_end + 1)
}

fn markdown_plain_span_len(rest: &str) -> usize {
    rest.char_indices()
        .skip(1)
        .find_map(|(index, ch)| matches!(ch, '`' | '*' | '_' | '[').then_some(index))
        .unwrap_or(rest.len())
}

fn line_highlighter_for(language: Option<&Language>) -> Option<LineHighlighter> {
    let rules = match language.copied()? {
        Language::Rust => LanguageHighlightRules {
            keywords: RUST_KEYWORDS,
            line_comment_start: Some("//"),
        },
        Language::Swift => LanguageHighlightRules {
            keywords: SWIFT_KEYWORDS,
            line_comment_start: Some("//"),
        },
        Language::Elisp => LanguageHighlightRules {
            keywords: ELISP_KEYWORDS,
            line_comment_start: Some(";"),
        },
        Language::JavaScript => LanguageHighlightRules {
            keywords: JAVASCRIPT_KEYWORDS,
            line_comment_start: Some("//"),
        },
        Language::TypeScript => LanguageHighlightRules {
            keywords: TYPESCRIPT_KEYWORDS,
            line_comment_start: Some("//"),
        },
        Language::Java | Language::Kotlin => LanguageHighlightRules {
            keywords: JAVA_KEYWORDS,
            line_comment_start: Some("//"),
        },
        Language::CSharp => LanguageHighlightRules {
            keywords: JAVA_KEYWORDS,
            line_comment_start: Some("//"),
        },
        Language::Python | Language::Ruby => LanguageHighlightRules {
            keywords: PYTHON_KEYWORDS,
            line_comment_start: Some("#"),
        },
        Language::Php => LanguageHighlightRules {
            keywords: JAVA_KEYWORDS,
            line_comment_start: Some("//"),
        },
        Language::Go => LanguageHighlightRules {
            keywords: GO_KEYWORDS,
            line_comment_start: Some("//"),
        },
        Language::C | Language::Cpp => LanguageHighlightRules {
            keywords: CPP_KEYWORDS,
            line_comment_start: Some("//"),
        },
        Language::Shell => LanguageHighlightRules {
            keywords: SHELL_KEYWORDS,
            line_comment_start: Some("#"),
        },
        Language::Nix => LanguageHighlightRules {
            keywords: NIX_KEYWORDS,
            line_comment_start: Some("#"),
        },
        Language::Just => LanguageHighlightRules {
            keywords: JUST_KEYWORDS,
            line_comment_start: Some("#"),
        },
        _ => return None,
    };

    Some(LineHighlighter { rules })
}

fn plain_text_tokens(line: &str) -> Vec<HighlightToken> {
    if line.is_empty() {
        Vec::new()
    } else {
        vec![HighlightToken {
            text: line.to_string(),
            kind: TokenKind::Base,
        }]
    }
}

fn expand_tabs_for_display(line: &str) -> String {
    let mut expanded = String::with_capacity(line.len());
    let mut column = 0usize;

    for ch in line.chars() {
        if ch == '\t' {
            let spaces = DISPLAY_TAB_WIDTH - (column % DISPLAY_TAB_WIDTH);

            for _ in 0..spaces {
                expanded.push(' ');
            }

            column = column.saturating_add(spaces);
            continue;
        }

        expanded.push(ch);
        column = column.saturating_add(ch.width().unwrap_or(0));
    }

    expanded
}

fn consume_string_literal(rest: &str) -> Option<usize> {
    let mut chars = rest.char_indices();
    let (_, first) = chars.next()?;

    if first != '"' {
        return None;
    }

    let mut escaped = false;

    for (index, ch) in chars {
        if escaped {
            escaped = false;
            continue;
        }

        match ch {
            '\\' => escaped = true,
            '"' => return Some(index + ch.len_utf8()),
            _ => {}
        }
    }

    Some(rest.len())
}

fn consume_number(rest: &str) -> Option<usize> {
    let mut chars = rest.char_indices();
    let (_, first) = chars.next()?;

    if !first.is_ascii_digit() {
        return None;
    }

    let mut end = first.len_utf8();

    for (index, ch) in chars {
        if ch.is_ascii_digit() || matches!(ch, '_' | '.') {
            end = index + ch.len_utf8();
        } else {
            break;
        }
    }

    Some(end)
}

fn consume_identifier(rest: &str) -> Option<usize> {
    let mut chars = rest.char_indices();
    let (_, first) = chars.next()?;

    if !(first.is_alphabetic() || first == '_') {
        return None;
    }

    let mut end = first.len_utf8();

    for (index, ch) in chars {
        if ch.is_alphanumeric() || ch == '_' {
            end = index + ch.len_utf8();
        } else {
            break;
        }
    }

    Some(end)
}

fn extend_tokens(tokens: &mut Vec<HighlightToken>, new_tokens: Vec<HighlightToken>) {
    for token in new_tokens {
        push_token(tokens, &token.text, token.kind);
    }
}

fn push_token(tokens: &mut Vec<HighlightToken>, text: &str, kind: TokenKind) {
    if text.is_empty() {
        return;
    }

    if kind == TokenKind::Base
        && let Some(last) = tokens.last_mut()
        && last.kind == TokenKind::Base
    {
        last.text.push_str(text);
        return;
    }

    tokens.push(HighlightToken {
        text: text.to_string(),
        kind,
    });
}

const RUST_KEYWORDS: &[&str] = &[
    "as", "async", "await", "break", "const", "continue", "else", "enum", "fn", "for", "if",
    "impl", "in", "let", "loop", "match", "mod", "mut", "pub", "return", "self", "Self", "static",
    "struct", "trait", "type", "unsafe", "use", "where", "while",
];
const SWIFT_KEYWORDS: &[&str] = &[
    "actor",
    "break",
    "case",
    "class",
    "continue",
    "default",
    "defer",
    "do",
    "else",
    "enum",
    "extension",
    "for",
    "func",
    "guard",
    "if",
    "import",
    "in",
    "let",
    "mutating",
    "protocol",
    "return",
    "struct",
    "switch",
    "throw",
    "try",
    "var",
    "where",
    "while",
];
const ELISP_KEYWORDS: &[&str] = &[
    "defconst",
    "defcustom",
    "defgroup",
    "defmacro",
    "defun",
    "if",
    "lambda",
    "let",
    "let*",
    "progn",
    "setq",
    "when",
    "unless",
    "while",
];
const JAVASCRIPT_KEYWORDS: &[&str] = &[
    "async", "await", "break", "case", "class", "const", "continue", "default", "else", "export",
    "extends", "for", "function", "if", "import", "in", "let", "new", "return", "switch", "this",
    "throw", "try", "var", "while", "yield",
];
const TYPESCRIPT_KEYWORDS: &[&str] = &[
    "abstract",
    "async",
    "await",
    "break",
    "case",
    "class",
    "const",
    "continue",
    "default",
    "else",
    "enum",
    "export",
    "extends",
    "for",
    "function",
    "if",
    "implements",
    "import",
    "interface",
    "let",
    "new",
    "private",
    "protected",
    "public",
    "readonly",
    "return",
    "switch",
    "type",
    "var",
    "while",
];
const JAVA_KEYWORDS: &[&str] = &[
    "abstract",
    "assert",
    "boolean",
    "break",
    "byte",
    "case",
    "catch",
    "char",
    "class",
    "const",
    "continue",
    "default",
    "do",
    "double",
    "else",
    "enum",
    "extends",
    "false",
    "final",
    "finally",
    "float",
    "for",
    "if",
    "implements",
    "import",
    "instanceof",
    "int",
    "interface",
    "long",
    "native",
    "new",
    "null",
    "package",
    "private",
    "protected",
    "public",
    "record",
    "return",
    "sealed",
    "short",
    "static",
    "strictfp",
    "super",
    "switch",
    "synchronized",
    "this",
    "throw",
    "throws",
    "transient",
    "true",
    "try",
    "var",
    "void",
    "volatile",
    "while",
];
const PYTHON_KEYWORDS: &[&str] = &[
    "and", "as", "async", "await", "class", "def", "elif", "else", "except", "False", "for",
    "from", "if", "import", "in", "is", "lambda", "None", "not", "or", "pass", "return", "True",
    "try", "while", "with", "yield",
];
const GO_KEYWORDS: &[&str] = &[
    "break",
    "case",
    "chan",
    "const",
    "continue",
    "default",
    "defer",
    "else",
    "fallthrough",
    "for",
    "func",
    "go",
    "if",
    "import",
    "interface",
    "map",
    "package",
    "range",
    "return",
    "select",
    "struct",
    "switch",
    "type",
    "var",
];
const CPP_KEYWORDS: &[&str] = &[
    "auto",
    "break",
    "case",
    "class",
    "const",
    "continue",
    "else",
    "enum",
    "for",
    "if",
    "include",
    "namespace",
    "return",
    "struct",
    "switch",
    "template",
    "typename",
    "using",
    "virtual",
    "while",
];
const SHELL_KEYWORDS: &[&str] = &[
    "case", "do", "done", "elif", "else", "esac", "fi", "for", "function", "if", "in", "local",
    "return", "then", "while",
];
const NIX_KEYWORDS: &[&str] = &[
    "assert", "else", "if", "in", "inherit", "let", "or", "rec", "then", "with",
];
const JUST_KEYWORDS: &[&str] = &["alias", "export", "import", "mod", "set", "unexport"];

fn style_for_token(kind: TokenKind, palette: &UiPalette) -> Style {
    match kind {
        TokenKind::Base => Style::default().fg(palette.code_fg),
        TokenKind::Keyword => Style::default()
            .fg(palette.keyword)
            .add_modifier(Modifier::BOLD),
        TokenKind::String => Style::default().fg(palette.string),
        TokenKind::Number => Style::default().fg(palette.number),
        TokenKind::Comment => Style::default().fg(palette.comment),
        TokenKind::InlineCode => Style::default()
            .fg(palette.string)
            .add_modifier(Modifier::BOLD),
        TokenKind::Strong => Style::default()
            .fg(palette.code_fg)
            .add_modifier(Modifier::BOLD),
        TokenKind::Emphasis => Style::default()
            .fg(palette.code_fg)
            .add_modifier(Modifier::ITALIC),
        TokenKind::Link => Style::default()
            .fg(palette.keyword)
            .add_modifier(Modifier::UNDERLINED),
    }
}

fn format_code_line(
    highlighted_line_cache: &mut HashMap<HighlightLineCacheKey, Vec<HighlightToken>>,
    line: &str,
    palette: &UiPalette,
    language: Option<&Language>,
) -> Line<'static> {
    let tokens = cached_highlighted_tokens_for_line(highlighted_line_cache, line, language);
    let mut spans = Vec::with_capacity(tokens.len());

    for token in tokens {
        spans.push(Span::styled(
            token.text.clone(),
            style_for_token(token.kind, palette).bg(palette.code_bg),
        ));
    }

    Line::from(spans)
}

fn cached_highlighted_tokens_for_line<'a>(
    cache: &'a mut HashMap<HighlightLineCacheKey, Vec<HighlightToken>>,
    line: &str,
    language: Option<&Language>,
) -> &'a [HighlightToken] {
    let display_line = expand_tabs_for_display(line);
    let key = HighlightLineCacheKey {
        line: display_line.clone(),
        language: language.copied(),
    };

    cache
        .entry(key)
        .or_insert_with(|| highlight_line(&display_line, language))
        .as_slice()
}

#[cfg(test)]
fn highlighted_tokens_for_line(
    cache: &mut HashMap<HighlightLineCacheKey, Vec<HighlightToken>>,
    line: &str,
    language: Option<&Language>,
) -> Vec<HighlightToken> {
    cached_highlighted_tokens_for_line(cache, line, language).to_vec()
}
