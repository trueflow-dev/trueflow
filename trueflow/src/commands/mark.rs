use crate::config::load as load_config;
use crate::context::TrueflowContext;
use crate::gpg::{GpgClient, SigningMode};
use crate::path_utils;
use crate::repo_path::RepoPath;
use crate::store::{
    Attestation, AttestationKind, BlockDeletion, BlockState, Canonicalization, CommentAnchor,
    CommentScope, DeclarationDeletion, DeclarationRecordLocator, Identity, Record, RepoRef,
    ReviewCheck, ReviewStore, ReviewTargetKind, ReviewTargetRef, VcsSystem, Verdict,
};
use crate::tree::{self, TreeNodeKind};
use crate::vcs;
use anyhow::{Context, Result};
use tracing::info;

const NONINTERACTIVE_SIGNING_FAILURE_CONTEXT: &str = "non-interactive GPG signing failed";

pub(crate) fn is_noninteractive_signing_failure(error: &anyhow::Error) -> bool {
    error
        .chain()
        .any(|cause| cause.to_string() == NONINTERACTIVE_SIGNING_FAILURE_CONTEXT)
}

fn with_noninteractive_signing_context<T>(result: Result<T>, mode: SigningMode) -> Result<T> {
    match mode {
        SigningMode::Interactive => result,
        SigningMode::NonInteractive => result.context(NONINTERACTIVE_SIGNING_FAILURE_CONTEXT),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MarkProvenance {
    pub repo_ref: RepoRef,
    pub block_state: BlockState,
}

#[derive(Debug, Clone)]
pub struct MarkParams {
    pub fingerprint: String,
    pub target_kind: Option<ReviewTargetKind>,
    pub verdict: Verdict,
    pub check: ReviewCheck,
    pub note: Option<String>,
    pub path: Option<RepoPath>,
    pub line: Option<u32>,
    pub comment_scope: Option<CommentScope>,
    pub comment_context: Option<String>,
    pub comment_anchor: Option<CommentAnchor>,
    /// Set when the mark reviews the block's deletion rather than its content.
    pub deletion: Option<BlockDeletion>,
    /// Explicit provenance when marking an immutable historical scope (e.g. a
    /// fetched PR or commit range whose revision differs from worktree `HEAD`).
    pub provenance: Option<MarkProvenance>,
}

#[derive(Debug, Clone)]
pub struct StructuredMarkRequest {
    pub target: ReviewTargetRef,
    pub check: ReviewCheck,
    pub verdict: Verdict,
    pub identity: Identity,
    pub repo_ref: RepoRef,
    pub block_state: BlockState,
    pub note: Option<String>,
    pub comment_context: Option<String>,
    pub comment_anchor: Option<CommentAnchor>,
    pub declaration_locator: Option<DeclarationRecordLocator>,
    pub declaration_deletion: Option<DeclarationDeletion>,
}

pub fn build_structured_record(request: StructuredMarkRequest) -> Result<Record> {
    let StructuredMarkRequest {
        target,
        check,
        verdict,
        identity,
        repo_ref,
        block_state,
        note,
        comment_context,
        comment_anchor,
        declaration_locator,
        declaration_deletion,
    } = request;
    let mut record = Record::new(target, check, verdict, identity, repo_ref, block_state);
    record.note = note;
    record.comment_context = comment_context;
    record.comment_anchor = comment_anchor;
    record.declaration_locator = declaration_locator;
    record.declaration_deletion = declaration_deletion;
    record.validate()?;
    Ok(record)
}

pub(crate) fn structured_identity_from_workdir() -> Identity {
    let config = runtime_config_from_git_config(vcs::git_config_from_workdir().ok());

    Identity::Email {
        email: config.email,
    }
}

pub(crate) fn append_structured_record(context: &TrueflowContext, record: &Record) -> Result<()> {
    append_structured_record_with_signing_mode(context, record, SigningMode::Interactive)
}

pub(crate) fn append_structured_record_with_noninteractive_signing(
    context: &TrueflowContext,
    record: &Record,
) -> Result<()> {
    append_structured_record_with_signing_mode(context, record, SigningMode::NonInteractive)
}

fn append_structured_record_with_signing_mode(
    context: &TrueflowContext,
    record: &Record,
    signing_mode: SigningMode,
) -> Result<()> {
    record.validate()?;
    let runtime_config = runtime_config_from_git_config(vcs::git_config_from_workdir().ok());
    let mut record = record.clone();

    if let Some(signing_key) = runtime_config.signing_key.as_deref() {
        let gpg = GpgClient::new();
        let payload = record.signing_payload()?;
        let signature = with_noninteractive_signing_context(
            gpg.sign_detached(&payload, Some(signing_key), signing_mode),
            signing_mode,
        )?;
        let public_key = with_noninteractive_signing_context(
            gpg.export_public_key(Some(signing_key)),
            signing_mode,
        )?;
        record.attestations = Some(vec![Attestation {
            kind: AttestationKind::Pgp,
            canonicalization: Canonicalization::JcsV1,
            signature,
            public_key,
        }]);
    }

    context.open_store()?.append(&record)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TerminalSuspendRequirement {
    NotRequired,
    Required,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct RuntimeConfig {
    email: String,
    signing_key: Option<String>,
    terminal_suspend_requirement: TerminalSuspendRequirement,
}

fn runtime_config_from_git_config(config: Option<vcs::GitConfig>) -> RuntimeConfig {
    match config {
        Some(config) => {
            let terminal_suspend_requirement =
                suspend_policy_for_signing_key(config.signing_key.as_deref());

            RuntimeConfig {
                email: config.email,
                signing_key: config.signing_key,
                terminal_suspend_requirement,
            }
        }
        None => RuntimeConfig {
            email: "unknown@localhost".to_string(),
            signing_key: None,
            terminal_suspend_requirement: TerminalSuspendRequirement::NotRequired,
        },
    }
}

pub(crate) fn suspend_policy_for_signing_key(
    signing_key: Option<&str>,
) -> TerminalSuspendRequirement {
    match signing_key {
        Some(_) => TerminalSuspendRequirement::Required,
        None => TerminalSuspendRequirement::NotRequired,
    }
}

pub fn terminal_suspend_requirement_from_workdir() -> TerminalSuspendRequirement {
    runtime_config_from_git_config(vcs::git_config_from_workdir().ok()).terminal_suspend_requirement
}

/// Resolves a user-supplied `--path` against the repository root: it may be
/// repository-relative or relative to the current directory.
pub(crate) fn resolve_path_hint_from_workdir(path: &RepoPath) -> RepoPath {
    let prefix = vcs::git_root_from_workdir()
        .ok()
        .flatten()
        .and_then(|repo_root| path_utils::current_workdir_prefix_for_repo_root(&repo_root))
        .and_then(|prefix| RepoPath::new(prefix).ok());

    match prefix {
        Some(prefix) => path.resolve_from_prefix(&prefix),
        None => path.clone(),
    }
}

pub fn run(context: &TrueflowContext, params: MarkParams) -> Result<()> {
    run_batch(context, vec![params])
}

/// Records every mark in `batch`, or none if building or signing any record
/// fails: each record is built and signed before any is appended. Turso
/// appends the batch in one transaction; a JSONL write error can leave a
/// partial batch.
pub(crate) fn run_batch(context: &TrueflowContext, batch: Vec<MarkParams>) -> Result<()> {
    run_batch_with_signing_mode(context, batch, SigningMode::Interactive)
}

pub(crate) fn run_batch_with_noninteractive_signing(
    context: &TrueflowContext,
    batch: Vec<MarkParams>,
) -> Result<()> {
    run_batch_with_signing_mode(context, batch, SigningMode::NonInteractive)
}

fn run_batch_with_signing_mode(
    context: &TrueflowContext,
    batch: Vec<MarkParams>,
    signing_mode: SigningMode,
) -> Result<()> {
    for params in &batch {
        validate_mark_params(params)?;
    }

    let store = context.open_store()?;

    let repo_snapshot = vcs::snapshot_from_workdir();
    let runtime_config =
        runtime_config_from_git_config(repo_snapshot.repo().map(vcs::git_config_from_repo));
    let email = runtime_config.email;
    let identity = Identity::Email {
        email: email.clone(),
    };
    let repo_ref = match repo_snapshot.repo_ref_revision.clone() {
        Some(revision) => RepoRef::Vcs {
            system: VcsSystem::Git,
            revision,
        },
        None => RepoRef::Unknown,
    };
    let mut state_resolver = vcs::BatchBlockStateResolver::new(&repo_snapshot);
    let workdir_prefix = state_resolver
        .workdir_prefix()
        .and_then(|prefix| RepoPath::new(prefix).ok());
    let mut inferred_tree: Option<tree::Tree> = None;
    let mut records = Vec::with_capacity(batch.len());

    for params in batch {
        records.push(build_mark_record(
            params,
            &store,
            &identity,
            &repo_ref,
            &mut state_resolver,
            workdir_prefix.as_ref(),
            &mut inferred_tree,
        )?);
    }

    let signed_msg = match runtime_config.terminal_suspend_requirement {
        TerminalSuspendRequirement::Required => {
            let signing_key = runtime_config.signing_key.as_deref();
            let gpg = GpgClient::new();
            let public_key = with_noninteractive_signing_context(
                gpg.export_public_key(signing_key),
                signing_mode,
            )?;

            for record in &mut records {
                let payload = record.signing_payload()?;
                let signature = with_noninteractive_signing_context(
                    gpg.sign_detached(&payload, signing_key, signing_mode),
                    signing_mode,
                )?;
                record.attestations = Some(vec![Attestation {
                    kind: AttestationKind::Pgp,
                    canonicalization: Canonicalization::JcsV1,
                    signature,
                    public_key: public_key.clone(),
                }]);
            }

            " (Signed)"
        }
        TerminalSuspendRequirement::NotRequired => "",
    };

    store.append_batch(&records)?;

    for record in &records {
        info!(
            "Recorded verdict '{}' for {} by {email}{signed_msg}",
            record.verdict,
            record.target.lookup_key()
        );
    }

    Ok(())
}

fn validate_mark_params(params: &MarkParams) -> Result<()> {
    if params.verdict == Verdict::Comment
        && params
            .note
            .as_ref()
            .is_none_or(|note| note.trim().is_empty())
    {
        anyhow::bail!("comment verdict requires non-empty note text");
    }

    if let Some(scope) = &params.comment_scope
        && scope.start_line >= scope.end_line
    {
        anyhow::bail!("comment scope end must be greater than start");
    }

    Ok(())
}

fn build_mark_record(
    params: MarkParams,
    store: &crate::store::FileStore,
    identity: &Identity,
    repo_ref: &RepoRef,
    state_resolver: &mut vcs::BatchBlockStateResolver<'_>,
    workdir_prefix: Option<&RepoPath>,
    inferred_tree: &mut Option<tree::Tree>,
) -> Result<Record> {
    info!(
        "mark start (fingerprint={}, verdict={}, check={}, note_present={}, path={:?}, line={:?}, comment_scope={:?}, comment_context_present={}, comment_anchor_present={})",
        &params.fingerprint,
        &params.verdict,
        &params.check,
        params.note.is_some(),
        params.path.as_ref().map(RepoPath::as_str),
        params.line,
        params.comment_scope,
        params.comment_context.is_some(),
        params.comment_anchor.is_some(),
    );
    let MarkParams {
        fingerprint,
        target_kind,
        verdict,
        check,
        note,
        path,
        line,
        comment_scope,
        comment_context,
        comment_anchor,
        deletion,
        provenance,
    } = params;

    let path_hint = path.as_ref().map(|raw_path| match workdir_prefix {
        Some(prefix) => raw_path.resolve_from_prefix(prefix),
        None => raw_path.clone(),
    });
    // A deletion's content is gone from the worktree, so only a block target
    // can name it.
    let target_kind = match (target_kind, &deletion) {
        (Some(kind), _) => kind,
        (None, Some(_)) => ReviewTargetKind::Block,
        (None, None) => {
            let tree = match inferred_tree {
                Some(tree) => tree,
                None => {
                    let mut scan_options = load_config()?.resolve_scan_options(store);
                    scan_options.cache_mode = scan_options.cache_mode.read_only();
                    let scan_result = crate::scanner::scan_directory(".", &scan_options)?;
                    inferred_tree.insert(tree::build_tree_from_files(&scan_result.files))
                }
            };

            infer_target_kind_with_tree(tree, &fingerprint, path_hint.as_ref(), line)?
        }
    };
    let target = target_kind.parse_target(&fingerprint)?;
    let (record_repo_ref, block_state) = match provenance {
        Some(MarkProvenance {
            repo_ref,
            block_state,
        }) => (repo_ref, block_state),
        None => {
            let block_state: BlockState = state_resolver
                .block_state_for_path(
                    path_hint.as_ref().map(RepoPath::as_str),
                    target.lookup_key(),
                )
                .into();

            (repo_ref.clone(), block_state)
        }
    };

    let mut record = Record::new(
        target,
        check,
        verdict,
        identity.clone(),
        record_repo_ref,
        block_state,
    );
    record.path_hint = path_hint;
    record.line_hint = line;
    record.note = note;
    record.comment_scope = comment_scope;
    record.comment_context = comment_context;
    record.comment_anchor = comment_anchor;
    record.block_deletion = deletion;
    record.validate()?;
    Ok(record)
}

fn infer_target_kind_with_tree(
    tree: &tree::Tree,
    fingerprint: &str,
    path_hint: Option<&RepoPath>,
    line_hint: Option<u32>,
) -> Result<ReviewTargetKind> {
    if let Some(kind) =
        infer_target_kind_from_tree_location(tree, fingerprint, path_hint, line_hint)?
    {
        return Ok(kind);
    }

    // Unmatched hashes stay Block targets: deleted diff blocks and generated
    // review units are valid Block records absent from the current tree.
    Ok(infer_target_kind_from_tree(tree, fingerprint).unwrap_or(ReviewTargetKind::Block))
}

fn infer_target_kind_from_tree_location(
    tree: &tree::Tree,
    fingerprint: &str,
    path_hint: Option<&RepoPath>,
    line_hint: Option<u32>,
) -> Result<Option<ReviewTargetKind>> {
    let Some(path_hint) = path_hint else {
        return Ok(None);
    };

    if let Some(line_hint) = line_hint {
        for node in tree.nodes() {
            if node.kind != TreeNodeKind::Block
                || node.path != *path_hint
                || node.hash.as_str() != fingerprint
            {
                continue;
            }

            let Some(block) = node.block.as_ref() else {
                continue;
            };

            if u32::try_from(block.start_line).ok() == Some(line_hint) {
                return Ok(Some(ReviewTargetKind::Block));
            }
        }
    }

    for node in tree.nodes() {
        if node.path != *path_hint || node.hash.as_str() != fingerprint {
            continue;
        }

        let kind = match node.kind {
            TreeNodeKind::Root | TreeNodeKind::Directory => ReviewTargetKind::Tree,
            TreeNodeKind::File => ReviewTargetKind::File,
            TreeNodeKind::Block => ReviewTargetKind::Block,
        };
        return Ok(Some(kind));
    }

    // A directory path only binds Tree records for that directory's hash, so
    // any other fingerprint there would be recorded but never bind.
    match (
        tree.find_dir_by_path(path_hint.as_str()),
        tree.find_file_by_path(path_hint.as_str()),
    ) {
        (Some(_), None) => anyhow::bail!(
            "fingerprint {fingerprint} does not match directory `{path_hint}` in the current scan; \
             use the directory hash from `trueflow scan --json --tree`"
        ),
        _ => Ok(None),
    }
}

fn infer_target_kind_from_tree(tree: &tree::Tree, fingerprint: &str) -> Option<ReviewTargetKind> {
    for node in tree.nodes() {
        if node.hash.as_str() != fingerprint {
            continue;
        }

        let kind = match node.kind {
            TreeNodeKind::Root | TreeNodeKind::Directory => ReviewTargetKind::Tree,
            TreeNodeKind::File => ReviewTargetKind::File,
            TreeNodeKind::Block => ReviewTargetKind::Block,
        };
        return Some(kind);
    }

    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::block::{Block, BlockKind, ByteSpan, LineSpan};
    use crate::hashing::TreeHash;
    use crate::tree::TreeBuilder;
    use anyhow::anyhow;

    fn test_block(hash: &str, start_line: usize) -> Block {
        let content = "fn demo() {}\n".to_string();
        let line_span = LineSpan::new(start_line, start_line + content.lines().count());
        let byte_span = ByteSpan::new(0, content.len());
        let mut block = Block::new(content, BlockKind::Function, line_span, byte_span);
        block.hash = TreeHash::new(hash);
        block
    }

    #[test]
    fn target_kind_inference_prefers_exact_path_and_line_block_match() {
        let mut builder = TreeBuilder::new();
        let root = builder.root();
        let src = builder.add_dir(root, "src".to_string(), RepoPath::new("src").unwrap());
        let file = builder.add_file(
            src,
            "lib.rs".to_string(),
            RepoPath::new("src/lib.rs").unwrap(),
            TreeHash::new("file"),
            crate::analysis::Language::Rust,
        );
        builder.add_block(
            file,
            "demo".to_string(),
            RepoPath::new("src/lib.rs").unwrap(),
            test_block("same-hash", 4),
            crate::analysis::Language::Rust,
        );
        let tree = builder.finalize();

        assert_eq!(
            infer_target_kind_from_tree_location(
                &tree,
                "same-hash",
                Some(&RepoPath::new("src/lib.rs").unwrap()),
                Some(4),
            )
            .unwrap(),
            Some(ReviewTargetKind::Block)
        );
    }

    #[test]
    fn target_kind_inference_falls_back_to_hash_only_tree_match() {
        let mut builder = TreeBuilder::new();
        let root = builder.root();
        builder.add_dir(root, "src".to_string(), RepoPath::new("src").unwrap());
        let tree = builder.finalize();
        let dir_hash = tree
            .find_by_path("src")
            .map(|id| tree.node(id).hash.to_string())
            .unwrap_or_else(|| panic!("expected src directory"));

        assert_eq!(
            infer_target_kind_from_tree(&tree, &dir_hash),
            Some(ReviewTargetKind::Tree)
        );
    }

    #[test]
    fn noninteractive_signing_failure_predicate_matches_context_chain() {
        let error = anyhow!("gpg failed").context(NONINTERACTIVE_SIGNING_FAILURE_CONTEXT);

        assert!(is_noninteractive_signing_failure(&error));
    }

    #[test]
    fn noninteractive_signing_failure_predicate_rejects_unrelated_errors() {
        let error = anyhow!("store append failed");

        assert!(!is_noninteractive_signing_failure(&error));
    }

    #[test]
    fn runtime_config_without_signing_key_does_not_require_terminal_suspend() {
        let config = runtime_config_from_git_config(Some(vcs::GitConfig {
            email: "reviewer@example.com".to_string(),
            signing_key: None,
        }));

        assert_eq!(config.email, "reviewer@example.com");
        assert_eq!(config.signing_key, None);
        assert_eq!(
            config.terminal_suspend_requirement,
            TerminalSuspendRequirement::NotRequired
        );
    }

    #[test]
    fn runtime_config_with_signing_key_requires_terminal_suspend() {
        let config = runtime_config_from_git_config(Some(vcs::GitConfig {
            email: "reviewer@example.com".to_string(),
            signing_key: Some("ABC123".to_string()),
        }));

        assert_eq!(config.email, "reviewer@example.com");
        assert_eq!(config.signing_key.as_deref(), Some("ABC123"));
        assert_eq!(
            config.terminal_suspend_requirement,
            TerminalSuspendRequirement::Required
        );
    }

    #[test]
    fn runtime_config_without_git_config_falls_back_to_unsigned_defaults() {
        let config = runtime_config_from_git_config(None);

        assert_eq!(config.email, "unknown@localhost");
        assert_eq!(config.signing_key, None);
        assert_eq!(
            config.terminal_suspend_requirement,
            TerminalSuspendRequirement::NotRequired
        );
    }
}
