#[path = "feedback_scenario.rs"]
mod feedback_scenario;
#[path = "fs_support.rs"]
mod fs_support;
#[path = "vt100_backend.rs"]
pub mod vt100_backend;

pub use feedback_scenario::FeedbackScenario;

use anyhow::{Context, Result, anyhow};
use serde_json::Value;
use std::fs;
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{LazyLock, Mutex};
use trueflow::analysis::Language;
use trueflow::block::{Block, BlockKind, ByteSpan, FileState, LineSpan};
use trueflow::commands::review::{ReviewRequest, ReviewSummary, ReviewTarget};
use trueflow::coverage::CoverageIndex;
use trueflow::repo_path::RepoPath;
use trueflow::scanner::{ScanCacheMode, ScanOptions, ScanResult};
use trueflow::store::{Record, ReviewDatabase, ReviewTargetRef, TreeHash};
use trueflow::tree::build_tree_from_files;
use uuid::Uuid;

static CWD_LOCK: LazyLock<Mutex<()>> = LazyLock::new(|| Mutex::new(()));

pub struct TestRepo {
    pub path: PathBuf,
    env_dir: PathBuf,
}

impl TestRepo {
    pub fn new(name: &str) -> Result<Self> {
        let path = temp_dir("trueflow_tests", name);
        let env_dir = create_test_env_dir("trueflow_test_envs", name)?;
        fs::create_dir_all(&path)?;
        init_git_with_identity(&path, "test@example.com", "Test User")?;
        Ok(Self { path, env_dir })
    }

    pub fn from_path(name: &str, path: PathBuf) -> Result<Self> {
        let env_dir = create_test_env_dir("trueflow_test_envs", name)?;
        Ok(Self { path, env_dir })
    }

    pub fn fixture(name: &str) -> Result<Self> {
        let path = prepare_fixture_repo(
            name,
            "trueflow_e2e",
            "test@example.com",
            "Test User",
            "test fixture",
        )?;
        let env_dir = create_test_env_dir("trueflow_e2e_envs", name)?;
        Ok(Self { path, env_dir })
    }

    pub fn write(&self, path: &str, content: &str) -> Result<()> {
        let p = self.path.join(path);

        if let Some(parent) = p.parent() {
            fs::create_dir_all(parent)?;
        }

        fs::write(p, content)?;
        Ok(())
    }

    pub fn git(&self, args: &[&str]) -> Result<()> {
        run_git(&self.path, args)
    }

    pub fn add(&self, path: &str) -> Result<()> {
        self.git(&["add", path])
    }

    pub fn commit(&self, msg: &str) -> Result<()> {
        self.git(&["commit", "-m", msg])
    }

    pub fn commit_all(&self, msg: &str) -> Result<()> {
        self.add(".")?;
        self.commit(msg)
    }

    pub fn run(&self, args: &[&str]) -> Result<String> {
        run_cmd(&self.path, &self.env_dir, args)
    }

    pub fn run_with_env(&self, args: &[&str], envs: &[(&str, &str)]) -> Result<String> {
        run_cmd_with_env(&self.path, &self.env_dir, args, envs)
    }

    pub fn run_in(&self, args: &[&str], dir: &Path) -> Result<String> {
        run_cmd(dir, &self.env_dir, args)
    }

    pub fn run_err(&self, args: &[&str]) -> Result<String> {
        let output = build_cmd(&self.path, &self.env_dir, args)?.output()?;

        if output.status.success() {
            anyhow::bail!("trueflow succeeded but expected failure");
        }

        Ok(String::from_utf8(output.stderr)?)
    }

    pub fn run_raw(&self, args: &[&str]) -> Result<std::process::Output> {
        Ok(build_cmd(&self.path, &self.env_dir, args)?.output()?)
    }

    pub fn scan_without_cache(&self) -> Result<ScanResult> {
        let options = ScanOptions {
            cache_mode: ScanCacheMode::Disabled,
            ..ScanOptions::default()
        };

        trueflow::scanner::scan_directory(&self.path, &options)
    }

    pub fn review_summary(
        &self,
        request: ReviewRequest,
        only: &[BlockKind],
        exclude: &[BlockKind],
    ) -> Result<ReviewSummary> {
        run_review_summary(&self.path, request, only, exclude)
    }

    pub fn review_summary_in(
        &self,
        dir: &Path,
        request: ReviewRequest,
        only: &[BlockKind],
        exclude: &[BlockKind],
    ) -> Result<ReviewSummary> {
        run_review_summary(dir, request, only, exclude)
    }
}

impl Drop for TestRepo {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
        let _ = fs::remove_dir_all(&self.env_dir);
    }
}

pub struct ReviewBenchRepo {
    pub path: PathBuf,
}

impl ReviewBenchRepo {
    pub fn fixture(name: &str) -> Result<Self> {
        let path = prepare_fixture_repo(
            name,
            "trueflow_review_bench",
            "bench@example.com",
            "Bench User",
            "benchmark fixture",
        )?;

        Ok(Self { path })
    }

    pub fn generated_main_diff(name: &str, file_count: usize) -> Result<Self> {
        let path = temp_dir("trueflow_review_bench", name);
        fs::create_dir_all(path.join("src"))?;
        init_git_with_identity(&path, "bench@example.com", "Bench User")?;

        for index in 0..file_count {
            fs::write(
                path.join(format!("src/generated_{index:03}.rs")),
                format!("pub fn generated_{index:03}() {{ println!(\"before\"); }}\n"),
            )?;
        }

        run_git(&path, &["add", "."])?;
        run_git(&path, &["commit", "-m", "base"])?;
        run_git(&path, &["branch", "-M", "main"])?;
        run_git(&path, &["switch", "-c", "feature"])?;

        for index in 0..file_count {
            fs::write(
                path.join(format!("src/generated_{index:03}.rs")),
                format!("pub fn generated_{index:03}() {{ println!(\"after\"); }}\n"),
            )?;
        }

        run_git(&path, &["add", "."])?;
        run_git(&path, &["commit", "-m", "modify generated files"])?;

        Ok(Self { path })
    }

    pub fn full_review_summary(&self) -> Result<ReviewSummary> {
        run_full_review(&self.path)
    }

    pub fn main_diff_review_summary(&self) -> Result<ReviewSummary> {
        run_review_summary(
            &self.path,
            ReviewRequest::Targets(vec![ReviewTarget::MainDiff]),
            &[],
            &[],
        )
    }
}

impl Drop for ReviewBenchRepo {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

pub fn temp_test_dir(name: &str) -> PathBuf {
    temp_dir("trueflow_tests", name)
}

fn temp_dir(base: &str, name: &str) -> PathBuf {
    std::env::temp_dir()
        .join(base)
        .join(name)
        .join(Uuid::new_v4().to_string())
}

fn fixture_source_dir(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("example_repos")
        .join(name)
}

fn prepare_fixture_repo(
    name: &str,
    temp_base: &str,
    email: &str,
    user_name: &str,
    missing_label: &str,
) -> Result<PathBuf> {
    let src = fixture_source_dir(name);

    if !src.is_dir() {
        return Err(anyhow!("{missing_label} not found: {}", src.display()));
    }

    let path = temp_dir(temp_base, name);

    if path.exists() {
        fs::remove_dir_all(&path)?;
    }

    fs_support::copy_dir_all(&src, &path)?;
    init_git_with_identity(&path, email, user_name)?;
    Ok(path)
}

fn init_git_with_identity(path: &Path, email: &str, user_name: &str) -> Result<()> {
    run_git(path, &["init", "-q"])?;
    run_git(path, &["config", "user.email", email])?;
    run_git(path, &["config", "user.name", user_name])?;
    Ok(())
}

fn trueflow_bin() -> Result<PathBuf> {
    if let Some(path) = std::env::var_os("CARGO_BIN_EXE_trueflow") {
        return Ok(PathBuf::from(path));
    }

    let test_exe = std::env::current_exe().context("failed to resolve current test executable")?;
    let debug_dir = test_exe
        .parent()
        .and_then(Path::parent)
        .context("failed to resolve target/debug directory from current test executable")?;
    let candidate = debug_dir.join(format!("trueflow{}", std::env::consts::EXE_SUFFIX));

    if candidate.is_file() {
        return Ok(candidate);
    }

    anyhow::bail!(
        "could not locate trueflow binary; checked CARGO_BIN_EXE_trueflow and {}",
        candidate.display()
    )
}

fn create_test_env_dir(base: &str, name: &str) -> Result<PathBuf> {
    let env_dir = temp_dir(base, name);
    fs::create_dir_all(env_dir.join("home"))?;
    fs::create_dir_all(env_dir.join("cache"))?;
    Ok(env_dir)
}

fn build_cmd(dir: &Path, env_dir: &Path, args: &[&str]) -> Result<Command> {
    let home = env_dir.join("home");
    let cache = env_dir.join("cache");
    let mut cmd = Command::new(trueflow_bin()?);
    cmd.args(args)
        .current_dir(dir)
        .env("HOME", &home)
        .env("XDG_CACHE_HOME", &cache)
        .env("TRUEFLOW_CACHE_DIR", cache.join("trueflow-scan"))
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", home.join(".gitconfig"));

    Ok(cmd)
}

fn run_cmd(dir: &Path, env_dir: &Path, args: &[&str]) -> Result<String> {
    run_cmd_with_env(dir, env_dir, args, &[])
}

fn run_cmd_with_env(
    dir: &Path,
    env_dir: &Path,
    args: &[&str],
    envs: &[(&str, &str)],
) -> Result<String> {
    let mut cmd = build_cmd(dir, env_dir, args)?;

    for (key, value) in envs {
        cmd.env(key, value);
    }

    let output = cmd.output()?;

    if !output.status.success() {
        anyhow::bail!(
            "trueflow failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    Ok(String::from_utf8(output.stdout)?)
}

fn run_git_checked(dir: &Path, args: &[&str]) -> Result<Vec<u8>> {
    let output = Command::new("git").args(args).current_dir(dir).output()?;

    if !output.status.success() {
        anyhow::bail!(
            "git {:?} failed: {}{}",
            args,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    Ok(output.stdout)
}

pub fn run_git(dir: &Path, args: &[&str]) -> Result<()> {
    run_git_checked(dir, args).map(|_| ())
}

pub fn run_git_output(dir: &Path, args: &[&str]) -> Result<String> {
    Ok(String::from_utf8(run_git_checked(dir, args)?)?)
}

/// Parse CLI JSON output into a serde_json::Value.
pub fn json(output: &str) -> Result<Value> {
    serde_json::from_str(output).with_context(|| format!("Invalid JSON: {}", truncate(output, 200)))
}

fn truncate(s: &str, max: usize) -> String {
    if s.len() <= max {
        s.to_string()
    } else {
        format!("{}...", &s[..max])
    }
}

/// Parse CLI JSON output into a file array.
///
/// Supports both legacy top-level arrays and scan-result objects with a
/// top-level `files` array.
pub fn json_array(output: &str) -> Result<Vec<Value>> {
    let json = json(output)?;

    if let Some(array) = json.as_array() {
        return Ok(array.clone());
    }

    json["files"]
        .as_array()
        .cloned()
        .context("Output should be array or object with files array")
}

/// Check if a block kind is "gap" (case-insensitive).
pub fn is_gap(kind: &str) -> bool {
    kind.eq_ignore_ascii_case("gap")
}

/// Extract block kinds from a blocks array, filtering out gaps.
pub fn block_kinds_without_gaps(blocks: &[Value]) -> Vec<&str> {
    blocks
        .iter()
        .filter_map(|block| block["kind"].as_str())
        .filter(|kind| !is_gap(kind))
        .collect()
}

fn first_file(output: &str) -> Result<Value> {
    json_array(output)?
        .into_iter()
        .next()
        .context("Expected file in output")
}

/// Return the first file's blocks from scan/review JSON output.
///
/// Input contract: JSON array or scan-result object with at least one file
/// entry containing a `blocks` array.
pub fn first_file_blocks(output: &str) -> Result<Vec<Value>> {
    let file = first_file(output)?;

    file["blocks"]
        .as_array()
        .cloned()
        .context("Blocks should be array")
}

/// Return the `tree_hash` from the first file entry in scan JSON output.
///
/// Input contract: JSON array or scan-result object with at least one file
/// entry containing `tree_hash`.
pub fn first_file_tree_hash(output: &str) -> Result<String> {
    let file = first_file(output)?;

    file["tree_hash"]
        .as_str()
        .map(str::to_string)
        .context("tree_hash should be string")
}

/// Return the first block hash from the first file entry in scan/review JSON
/// output.
///
/// Input contract: JSON array or scan-result object with at least one file
/// entry containing a non-empty `blocks` array.
pub fn first_block_hash(output: &str) -> Result<String> {
    let blocks = first_file_blocks(output)?;

    blocks.first().context("Expected block in output")?["hash"]
        .as_str()
        .map(str::to_string)
        .context("Hash should be string")
}

/// Return the first block hash and its file path from scan/review JSON output.
///
/// Input contract: JSON array or scan-result object with at least one file
/// entry containing a non-empty `blocks` array.
pub fn first_block_info(output: &str) -> Result<(String, String)> {
    let file = first_file(output)?;
    let path = file["path"].as_str().context("Path should be string")?;
    let blocks = file["blocks"]
        .as_array()
        .context("Blocks should be array")?;
    let hash = blocks.first().context("Expected block in output")?["hash"]
        .as_str()
        .context("Hash should be string")?;

    Ok((hash.to_string(), path.to_string()))
}

/// Locate a tree node hash for the given path in scan --tree JSON output.
pub fn find_tree_hash(root: &Value, path: &str) -> Result<String> {
    find_tree_hash_inner(root, path)
        .with_context(|| format!("Tree node not found for path '{path}'"))
}

fn find_tree_hash_inner(node: &Value, path: &str) -> Option<String> {
    if node.get("path")?.as_str()? == path {
        return node.get("hash")?.as_str().map(str::to_string);
    }

    node.get("children")?
        .as_array()?
        .iter()
        .find_map(|child| find_tree_hash_inner(child, path))
}

pub fn read_review_records(path: &Path) -> Result<Vec<Record>> {
    if !path.exists() {
        return Ok(Vec::new());
    }

    let content = fs::read_to_string(path)?;

    Ok(content
        .lines()
        .filter(|line| !line.trim().is_empty())
        .filter_map(|line| serde_json::from_str::<Record>(line).ok())
        .collect())
}

pub fn read_repo_review_records(repo_root: &Path) -> Result<Vec<Record>> {
    use trueflow::store::{FileStore, ReviewStore};

    FileStore::open_readonly_for_root(repo_root)?.read_history()
}

pub fn write_repo_review_records(repo_root: &Path, records: &[Record]) -> Result<()> {
    let store = trueflow::store::FileStore::for_root(repo_root)?;
    store.rewrite_history_with(|_| Ok((Some(records.to_vec()), ())))
}

pub fn write_repo_review_values(repo_root: &Path, records: &[Value]) -> Result<()> {
    let parsed = records
        .iter()
        .enumerate()
        .map(|(idx, value)| {
            serde_json::from_value::<Record>(value.clone())
                .with_context(|| format!("test review record at index {idx} failed to deserialize"))
        })
        .collect::<Result<Vec<_>>>()?;

    write_repo_review_records(repo_root, &parsed)
}

#[derive(Debug, Clone, Default)]
pub struct ReviewRecordOverrides<'a> {
    pub id: Option<&'a str>,
    pub check: Option<&'a str>,
    pub verdict: Option<&'a str>,
    pub email: Option<&'a str>,
    pub timestamp: Option<i64>,
    pub repo_revision: Option<&'a str>,
    pub block_state: Option<&'a str>,
    pub target_kind: Option<&'a str>,
    pub path_hint: Option<&'a str>,
    pub line_hint: Option<u32>,
    pub note: Option<&'a str>,
    pub comment_scope: Option<(u32, u32)>,
    pub comment_context: Option<&'a str>,
    pub attestations: Option<Value>,
}

pub fn record_target_key(record: &Record) -> &str {
    match &record.target {
        ReviewTargetRef::Block { hash }
        | ReviewTargetRef::File { hash }
        | ReviewTargetRef::Tree { hash } => hash.as_str(),
        ReviewTargetRef::Declaration { hash } => hash.as_str(),
    }
}

/// Ids of the records that ordinary block coverage, the `CoverageIndex` that
/// `check`, `review`, and the TUI use, links to a single block in `src/lib.rs`
/// whose content hash is forced to `block_hash`. Forcing the hash lets a test
/// collide a non-block target hash with a block hash.
pub fn ordinary_block_coverage_record_ids(
    block_hash: TreeHash,
    records: Vec<Record>,
) -> Result<Vec<String>> {
    let content = "pub fn colliding() {}\n";
    let mut block = Block::new(
        content.to_string(),
        BlockKind::Function,
        LineSpan::new(0, 1),
        ByteSpan::new(0, content.len()),
    );
    block.hash = block_hash;
    let path = RepoPath::new("src/lib.rs")?;
    let file = FileState::from_text(
        path.clone(),
        Language::Rust,
        content.as_bytes(),
        vec![block.clone()],
    );
    let tree = build_tree_from_files(&[file]);
    let database = ReviewDatabase::from_records(records);
    let coverage = CoverageIndex::build(&tree, &database)?;

    Ok(coverage
        .block(&path, &block)
        .linked_records()
        .into_iter()
        .map(|record| record.id.clone())
        .collect())
}

pub fn build_review_record(target_key: &str, overrides: ReviewRecordOverrides<'_>) -> Value {
    let id = overrides
        .id
        .map(str::to_string)
        .unwrap_or_else(|| Uuid::new_v4().to_string());

    serde_json::json!({
        "id": id,
        "version": trueflow::store::CURRENT_VERSION,
        "target": { "kind": overrides.target_kind.unwrap_or("block"), "hash": target_key },
        "check": overrides.check.unwrap_or("review"),
        "verdict": overrides.verdict.unwrap_or("approved"),
        "identity": { "type": "email", "email": overrides.email.unwrap_or("a@example.com") },
        "repo_ref": { "type": "vcs", "system": "git", "revision": overrides.repo_revision.unwrap_or("deadbeef") },
        "block_state": overrides.block_state.unwrap_or("committed"),
        "timestamp": overrides.timestamp.unwrap_or(0),
        "path_hint": overrides.path_hint,
        "line_hint": overrides.line_hint,
        "note": overrides.note,
        "comment_scope": overrides.comment_scope.map(|(start_line, end_line)| serde_json::json!({
            "start_line": start_line,
            "end_line": end_line,
        })),
        "comment_context": overrides.comment_context,
        "tags": null,
        "attestations": overrides.attestations.unwrap_or(Value::Null)
    })
}

fn write_jsonl<T>(
    dir: &Path,
    records: &[T],
    write_record: impl Fn(&mut BufWriter<fs::File>, &T) -> serde_json::Result<()>,
) -> Result<()> {
    fs::create_dir_all(dir)?;
    let file = fs::File::create(dir.join("reviews.jsonl"))?;
    let mut writer = BufWriter::new(file);

    for record in records {
        write_record(&mut writer, record)?;
        writer.write_all(b"\n")?;
    }

    Ok(())
}

pub fn write_reviews_jsonl(dir: &Path, records: &[Value]) -> Result<()> {
    write_jsonl(dir, records, |writer, record| {
        serde_json::to_writer(writer, record)
    })
}

pub fn write_review_records(dir: &Path, records: &[Record]) -> Result<()> {
    write_jsonl(dir, records, |writer, record| {
        serde_json::to_writer(writer, record)
    })
}

pub fn run_full_review(path: &Path) -> Result<ReviewSummary> {
    run_review_summary(path, ReviewRequest::AllFiles, &[], &[])
}

pub fn run_review_summary(
    path: &Path,
    request: ReviewRequest,
    only: &[BlockKind],
    exclude: &[BlockKind],
) -> Result<ReviewSummary> {
    with_current_dir(path, || {
        let config = trueflow::config::load()?;
        let filters = config.review.resolve_filters(only, exclude);
        let scan_options = config
            .resolve_scan_options_for_overrides(&trueflow::store::StoreOverrides::default())?;
        let query =
            trueflow::commands::review::resolve_review_request(request, filters, scan_options)?;

        trueflow::commands::review::collect_review_summary(&query)
    })
}

fn with_current_dir<T>(path: &Path, action: impl FnOnce() -> Result<T>) -> Result<T> {
    let _guard = CWD_LOCK
        .lock()
        .map_err(|error| anyhow!("current-directory lock poisoned: {error}"))?;
    let original = std::env::current_dir().context("failed to capture original cwd")?;
    std::env::set_current_dir(path)
        .with_context(|| format!("failed to switch cwd to {}", path.display()))?;

    let result = action();
    let restore_result = std::env::set_current_dir(&original)
        .with_context(|| format!("failed to restore cwd to {}", original.display()));

    match (result, restore_result) {
        (Ok(value), Ok(())) => Ok(value),
        (Err(error), Ok(())) => Err(error),
        (Ok(_), Err(restore_error)) => Err(restore_error),
        (Err(error), Err(restore_error)) => {
            Err(error.context(format!("also failed to restore cwd: {restore_error}")))
        }
    }
}
