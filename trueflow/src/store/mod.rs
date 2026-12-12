mod jsonl;
pub(crate) mod turso;

use anyhow::{Context, Result, anyhow};
use schemars::JsonSchema;
use serde::{Deserialize, Deserializer, Serialize};

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::fs;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::str::FromStr;

use crate::declaration::{DeclarationKey, DeclarationProjectionHash};
use crate::hashing::BytesHash;
use crate::path_utils;
use crate::repo_path::RepoPath;
use crate::vcs;

use self::jsonl::JsonlStoreBackend;
#[cfg(test)]
use self::jsonl::parse_records_jsonl;
use self::turso::TursoStoreBackend;

const TRUEFLOW_DIR: &str = ".trueflow";
const JSONL_DB_FILE: &str = "reviews.jsonl";
const TURSO_CACHE_SUBDIR: &str = "cache";
const TURSO_DB_FILE: &str = "trueflow.db";
pub const STORE_BACKEND_ENV: &str = "TRUEFLOW_STORE_BACKEND";
pub const STORE_PATH_ENV: &str = "TRUEFLOW_STORE_PATH";
pub const CURRENT_VERSION: u32 = 5;

#[derive(
    Serialize, Deserialize, Debug, Clone, Copy, Default, PartialEq, Eq, Hash, clap::ValueEnum,
)]
#[serde(rename_all = "snake_case")]
pub enum StoreBackendKind {
    #[default]
    Turso,
    Jsonl,
}

impl StoreBackendKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Turso => "turso",
            Self::Jsonl => "jsonl",
        }
    }
}

impl fmt::Display for StoreBackendKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for StoreBackendKind {
    type Err = anyhow::Error;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value.trim().to_ascii_lowercase().as_str() {
            "turso" => Ok(Self::Turso),
            "jsonl" => Ok(Self::Jsonl),
            other => Err(anyhow!(
                "unsupported store backend {other:?}; expected \"turso\" or \"jsonl\""
            )),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StoreOverrides {
    pub backend: Option<StoreBackendKind>,
    pub path: Option<PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StorePathOrigin {
    CliOrEnv(PathBuf),
    RepoRelative(PathBuf),
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct StoreEnvValues {
    pub backend: Option<String>,
    pub path: Option<PathBuf>,
}

impl StoreEnvValues {
    pub(crate) fn read() -> Self {
        let backend = std::env::var(STORE_BACKEND_ENV)
            .ok()
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty());
        let path = std::env::var_os(STORE_PATH_ENV)
            .filter(|value| !value.is_empty())
            .map(PathBuf::from);

        Self { backend, path }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedStoreSettings {
    pub backend: StoreBackendKind,
    pub path: Option<StorePathOrigin>,
}

impl ResolvedStoreSettings {
    pub fn resolve(
        overrides: &StoreOverrides,
        config: &crate::config::StoreConfig,
    ) -> Result<Self> {
        resolve_store_settings_from(overrides, &StoreEnvValues::read(), config)
    }
}

pub(crate) fn resolve_store_settings_from(
    overrides: &StoreOverrides,
    env_values: &StoreEnvValues,
    config: &crate::config::StoreConfig,
) -> Result<ResolvedStoreSettings> {
    let backend = match overrides.backend {
        Some(backend) => backend,
        None => match env_values.backend.as_deref() {
            Some(raw) => raw.parse::<StoreBackendKind>()?,
            None => config.backend,
        },
    };
    let path = match overrides.path.as_ref() {
        Some(path) => Some(StorePathOrigin::CliOrEnv(path.clone())),
        None => match env_values.path.as_ref() {
            Some(path) => Some(StorePathOrigin::CliOrEnv(path.clone())),
            None => config
                .path
                .as_ref()
                .map(|path| StorePathOrigin::RepoRelative(path.clone())),
        },
    };

    Ok(ResolvedStoreSettings { backend, path })
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, JsonSchema)]
#[serde(tag = "type")]
#[schemars(deny_unknown_fields)]
pub enum Identity {
    #[serde(rename = "email")]
    Email {
        #[schemars(email)]
        email: String,
    },
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, JsonSchema)]
#[serde(rename_all = "lowercase")]
#[schemars(deny_unknown_fields)]
pub enum Verdict {
    Approved,
    Rejected,
    #[serde(alias = "question")]
    Comment,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, JsonSchema)]
#[serde(rename_all = "lowercase")]
#[schemars(deny_unknown_fields)]
pub enum VcsSystem {
    Git,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, Hash, JsonSchema)]
#[serde(transparent)]
#[schemars(transparent)]
pub struct CommitId(String);

impl CommitId {
    pub fn new(value: impl AsRef<str>) -> Result<Self> {
        let value = value.as_ref().trim();

        if !(7..=40).contains(&value.len()) || !value.chars().all(|ch| ch.is_ascii_hexdigit()) {
            return Err(anyhow!(
                "commit id must be a 7-40 character hex string: {value}"
            ));
        }

        Ok(Self(value.to_ascii_lowercase()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for CommitId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for CommitId {
    type Err = anyhow::Error;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Self::new(value)
    }
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, JsonSchema)]
#[serde(tag = "type", rename_all = "lowercase")]
#[schemars(deny_unknown_fields)]
pub enum RepoRef {
    Vcs {
        system: VcsSystem,
        revision: CommitId,
    },
    Unknown,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, JsonSchema)]
#[serde(rename_all = "lowercase")]
#[schemars(deny_unknown_fields)]
pub enum BlockState {
    Committed,
    Uncommitted,
    Unknown,
}

pub use crate::hashing::TreeHash;

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, Hash, JsonSchema)]
#[serde(transparent)]
#[schemars(transparent)]
pub struct ReviewCheck(String);

impl ReviewCheck {
    pub fn new(value: impl AsRef<str>) -> Result<Self> {
        let value = value.as_ref().trim();

        if value.is_empty() {
            return Err(anyhow!("review check cannot be empty"));
        }

        Ok(Self(value.to_string()))
    }

    pub fn review() -> Self {
        Self("review".to_string())
    }

    pub fn declaration() -> Self {
        Self("declaration".to_string())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for ReviewCheck {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for ReviewCheck {
    type Err = anyhow::Error;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Self::new(value)
    }
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, Hash, JsonSchema)]
#[serde(rename_all = "snake_case")]
#[schemars(deny_unknown_fields)]
pub enum ReviewTargetKind {
    Block,
    File,
    Tree,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, Hash, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
#[schemars(deny_unknown_fields)]
pub enum ReviewTargetRef {
    Block { hash: TreeHash },
    File { hash: TreeHash },
    Tree { hash: TreeHash },
    Declaration { hash: DeclarationProjectionHash },
}

impl ReviewTargetRef {
    pub fn lookup_key(&self) -> &str {
        match self {
            ReviewTargetRef::Block { hash }
            | ReviewTargetRef::File { hash }
            | ReviewTargetRef::Tree { hash } => hash.as_str(),
            ReviewTargetRef::Declaration { hash } => hash.as_str(),
        }
    }
}

impl ReviewTargetKind {
    pub fn parse_target(self, raw: &str) -> Result<ReviewTargetRef> {
        match self {
            ReviewTargetKind::Block => Ok(ReviewTargetRef::Block {
                hash: TreeHash::parse(raw)?,
            }),
            ReviewTargetKind::File => Ok(ReviewTargetRef::File {
                hash: TreeHash::parse(raw)?,
            }),
            ReviewTargetKind::Tree => Ok(ReviewTargetRef::Tree {
                hash: TreeHash::parse(raw)?,
            }),
        }
    }
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, JsonSchema)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
#[schemars(deny_unknown_fields)]
pub enum AttestationKind {
    Pgp,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, JsonSchema)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
#[schemars(deny_unknown_fields)]
pub enum Canonicalization {
    JcsV1,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, JsonSchema)]
#[schemars(deny_unknown_fields)]
pub struct Attestation {
    pub kind: AttestationKind,
    pub canonicalization: Canonicalization,
    pub signature: String,
    pub public_key: String,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, JsonSchema)]
#[schemars(deny_unknown_fields)]
pub struct CommentScope {
    #[schemars(range(min = 0))]
    pub start_line: u32,
    #[schemars(range(min = 0))]
    pub end_line: u32,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, JsonSchema)]
#[serde(rename_all = "snake_case")]
#[schemars(deny_unknown_fields)]
pub enum CommentAnchorDiffLineKind {
    Context,
    Added,
    Removed,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, JsonSchema)]
#[schemars(deny_unknown_fields)]
pub struct SourceCommentAnchor {
    pub revision: CommitId,
    pub path: RepoPath,
    #[schemars(range(min = 0))]
    pub start_line: u32,
    #[schemars(range(min = 0))]
    pub end_line: u32,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, JsonSchema)]
#[schemars(deny_unknown_fields)]
pub struct DiffCommentAnchorRow {
    pub kind: CommentAnchorDiffLineKind,
    pub old_line: Option<u32>,
    pub new_line: Option<u32>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, JsonSchema)]
#[schemars(deny_unknown_fields)]
pub struct DiffCommentAnchor {
    pub revision: CommitId,
    pub path: RepoPath,
    pub rows: Vec<DiffCommentAnchorRow>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, Hash, JsonSchema)]
#[schemars(deny_unknown_fields)]
pub struct ReviewedDeclarationSnapshot {
    pub snapshot_id: String,
    pub content_hash: BytesHash,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, Hash, JsonSchema)]
#[schemars(deny_unknown_fields)]
pub struct DeclarationRecordLocator {
    pub path: RepoPath,
    pub declaration_key: DeclarationKey,
    pub source_ordinal: usize,
    pub source_span: Range<usize>,
    pub reviewed_snapshot: ReviewedDeclarationSnapshot,
    pub projection_hash: DeclarationProjectionHash,
}

/// Marks a declaration record as reviewing the deletion of the located surface.
/// The locator then names the comparison's base snapshot, where the surface
/// last existed, and `head_revision` is the head of the reviewed comparison
/// that deleted it.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, Hash, JsonSchema)]
#[schemars(deny_unknown_fields)]
pub struct DeclarationDeletion {
    pub head_revision: CommitId,
}

/// Marks a block record as reviewing the deletion of the block at
/// `path_hint`/`line_hint`. That block exists on the base of the reviewed
/// comparison; `head_revision`, the comparison's head, removes it. For a
/// worktree review, `head_revision` is `HEAD`, the commit the uncommitted
/// changes apply to.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, Hash, JsonSchema)]
#[schemars(deny_unknown_fields)]
pub struct BlockDeletion {
    pub head_revision: CommitId,
}

/// Which change a block review covers. Content and its deletion are separate
/// decisions: a record never covers a unit of the other kind, so approving code
/// when it was added says nothing about removing it, and approving a removal
/// says nothing about the code if it returns.
#[derive(Serialize, Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum ReviewedBlockChange {
    /// Content present in the reviewed snapshot.
    #[default]
    Content,
    /// Content the reviewed comparison deletes from its base.
    Deleted,
}

impl ReviewedBlockChange {
    pub fn is_content(&self) -> bool {
        matches!(self, Self::Content)
    }
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, Hash, JsonSchema)]
#[schemars(deny_unknown_fields)]
pub struct DeclarationAnchorRange {
    pub start_byte: usize,
    pub end_byte: usize,
    pub exact_text: String,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, Hash, JsonSchema)]
#[schemars(deny_unknown_fields)]
pub struct DeclarationCommentAnchor {
    pub reviewed_snapshot: ReviewedDeclarationSnapshot,
    pub projection_hash: DeclarationProjectionHash,
    pub source_len_bytes: usize,
    pub ranges: Vec<DeclarationAnchorRange>,
}

fn validate_protocol_hash(kind: &str, value: &str) -> Result<()> {
    if value.len() != 64 || !value.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(anyhow!("{kind} must be a 64-character hexadecimal hash"));
    }

    Ok(())
}

impl ReviewedDeclarationSnapshot {
    fn validate(&self) -> Result<()> {
        if self.snapshot_id.trim().is_empty() {
            return Err(anyhow!("reviewed declaration snapshot id cannot be empty"));
        }

        validate_protocol_hash(
            "reviewed declaration content hash",
            self.content_hash.as_str(),
        )
    }

    fn validate_against_source(&self, source: &str) -> Result<()> {
        self.validate()?;

        if self.content_hash != BytesHash::from_bytes(source.as_bytes()) {
            return Err(anyhow!(
                "reviewed declaration content hash does not match the supplied source"
            ));
        }

        Ok(())
    }
}

impl DeclarationRecordLocator {
    fn validate(&self) -> Result<()> {
        if self.path.is_root() {
            return Err(anyhow!(
                "declaration locator path cannot be the repository root"
            ));
        }

        if self.declaration_key.as_str().trim().is_empty() {
            return Err(anyhow!("declaration locator key cannot be empty"));
        }

        if self.source_span.start >= self.source_span.end {
            return Err(anyhow!("declaration locator source span must be non-empty"));
        }

        self.reviewed_snapshot.validate()?;

        validate_protocol_hash(
            "declaration locator projection hash",
            self.projection_hash.as_str(),
        )
    }

    fn validate_against_source(&self, source: &str) -> Result<()> {
        self.validate()?;
        self.reviewed_snapshot.validate_against_source(source)?;

        if self.source_span.end > source.len()
            || !source.is_char_boundary(self.source_span.start)
            || !source.is_char_boundary(self.source_span.end)
        {
            return Err(anyhow!(
                "declaration locator source span is not an exact UTF-8 range in the supplied source"
            ));
        }

        Ok(())
    }
}

impl DeclarationCommentAnchor {
    fn validate_structure(&self) -> Result<()> {
        self.reviewed_snapshot.validate()?;
        validate_protocol_hash(
            "declaration comment anchor projection hash",
            self.projection_hash.as_str(),
        )?;

        if self.ranges.is_empty() {
            return Err(anyhow!(
                "declaration comment anchor must contain a source range"
            ));
        }

        let mut previous_end = None;

        for range in &self.ranges {
            if range.start_byte >= range.end_byte {
                return Err(anyhow!(
                    "declaration comment anchor ranges must be non-empty"
                ));
            }

            if range.end_byte > self.source_len_bytes {
                return Err(anyhow!(
                    "declaration comment anchor range exceeds the reviewed source"
                ));
            }

            if previous_end.is_some_and(|end| range.start_byte < end) {
                return Err(anyhow!(
                    "declaration comment anchor ranges must be ordered and non-overlapping"
                ));
            }

            if range.exact_text.len() != range.end_byte - range.start_byte {
                return Err(anyhow!(
                    "declaration comment anchor exact text must match its byte range width"
                ));
            }

            previous_end = Some(range.end_byte);
        }

        Ok(())
    }

    pub fn validate_against_source(&self, source: &str) -> Result<()> {
        self.validate_structure()?;

        if source.len() != self.source_len_bytes {
            return Err(anyhow!(
                "declaration comment anchor source length does not match the supplied source"
            ));
        }

        self.reviewed_snapshot.validate_against_source(source)?;

        for range in &self.ranges {
            let exact_slice = source
                .get(range.start_byte..range.end_byte)
                .ok_or_else(|| anyhow!("declaration comment anchor range splits UTF-8 source"))?;

            if exact_slice != range.exact_text {
                return Err(anyhow!(
                    "declaration comment anchor exact text does not match the supplied source"
                ));
            }
        }

        Ok(())
    }
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, JsonSchema)]
#[serde(tag = "type", rename_all = "snake_case")]
#[schemars(deny_unknown_fields)]
pub enum CommentAnchor {
    Source(SourceCommentAnchor),
    Diff(DiffCommentAnchor),
    Declaration(DeclarationCommentAnchor),
}

fn add_record_shape_constraints(schema: &mut schemars::Schema) {
    let declaration_locator = serde_json::json!({ "$ref": "#/$defs/DeclarationRecordLocator" });
    schema.insert(
        "allOf".to_string(),
        serde_json::json!([
            {
                "if": {
                    "properties": {
                        "target": {
                            "properties": { "kind": { "const": "declaration" } },
                            "required": ["kind"]
                        }
                    },
                    "required": ["target"]
                },
                "then": {
                    "properties": {
                        "version": { "const": 5 },
                        "check": { "const": "declaration" },
                        "declaration_locator": declaration_locator
                    },
                    "required": ["declaration_locator"]
                }
            },
            {
                "if": {
                    "properties": {
                        "declaration_locator": declaration_locator
                    },
                    "required": ["declaration_locator"]
                },
                "then": {
                    "properties": {
                        "version": { "const": 5 },
                        "target": {
                            "properties": { "kind": { "const": "declaration" } },
                            "required": ["kind"]
                        },
                        "check": { "const": "declaration" }
                    }
                }
            },
            {
                "if": {
                    "properties": { "check": { "const": "declaration" } },
                    "required": ["check"]
                },
                "then": {
                    "properties": {
                        "version": { "const": 5 },
                        "target": {
                            "properties": { "kind": { "const": "declaration" } },
                            "required": ["kind"]
                        },
                        "declaration_locator": declaration_locator
                    },
                    "required": ["declaration_locator"]
                }
            },
            {
                "if": {
                    "properties": {
                        "comment_anchor": {
                            "type": "object",
                            "properties": { "type": { "const": "declaration" } },
                            "required": ["type"]
                        }
                    },
                    "required": ["comment_anchor"]
                },
                "then": {
                    "properties": {
                        "version": { "const": 5 },
                        "target": {
                            "properties": { "kind": { "const": "declaration" } },
                            "required": ["kind"]
                        },
                        "check": { "const": "declaration" },
                        "declaration_locator": declaration_locator
                    },
                    "required": ["declaration_locator"]
                }
            },
            {
                "if": {
                    "properties": {
                        "declaration_deletion": { "$ref": "#/$defs/DeclarationDeletion" }
                    },
                    "required": ["declaration_deletion"]
                },
                "then": {
                    "properties": {
                        "version": { "const": 5 },
                        "target": {
                            "properties": { "kind": { "const": "declaration" } },
                            "required": ["kind"]
                        },
                        "check": { "const": "declaration" },
                        "declaration_locator": declaration_locator
                    },
                    "required": ["declaration_locator"]
                }
            },
            {
                "if": {
                    "properties": {
                        "block_deletion": { "$ref": "#/$defs/BlockDeletion" }
                    },
                    "required": ["block_deletion"]
                },
                "then": {
                    "properties": {
                        "version": { "const": 5 },
                        "target": {
                            "properties": { "kind": { "const": "block" } },
                            "required": ["kind"]
                        }
                    }
                }
            }
        ]),
    );
}

#[derive(Serialize, Debug, Clone, JsonSchema)]
#[schemars(deny_unknown_fields, transform = add_record_shape_constraints)]
pub struct Record {
    pub id: String,
    #[schemars(range(min = 2, max = 5))]
    pub version: u32,
    pub target: ReviewTargetRef,
    pub check: ReviewCheck,
    pub verdict: Verdict,
    pub identity: Identity,
    pub repo_ref: RepoRef,
    pub block_state: BlockState,
    #[schemars(range(min = 0))]
    pub timestamp: i64,
    pub path_hint: Option<RepoPath>,
    pub line_hint: Option<u32>,
    pub note: Option<String>,
    pub comment_scope: Option<CommentScope>,
    pub comment_context: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub comment_anchor: Option<CommentAnchor>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub declaration_locator: Option<DeclarationRecordLocator>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub declaration_deletion: Option<DeclarationDeletion>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub block_deletion: Option<BlockDeletion>,
    #[schemars(inner(length(min = 1)))]
    pub tags: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub attestations: Option<Vec<Attestation>>,
}

#[derive(Deserialize)]
struct RecordWire {
    id: String,
    version: u32,
    target: ReviewTargetRef,
    check: ReviewCheck,
    verdict: Verdict,
    identity: Identity,
    repo_ref: RepoRef,
    block_state: BlockState,
    timestamp: i64,
    path_hint: Option<RepoPath>,
    line_hint: Option<u32>,
    note: Option<String>,
    comment_scope: Option<CommentScope>,
    comment_context: Option<String>,
    comment_anchor: Option<CommentAnchor>,
    declaration_locator: Option<DeclarationRecordLocator>,
    declaration_deletion: Option<DeclarationDeletion>,
    block_deletion: Option<BlockDeletion>,
    tags: Option<Vec<String>>,
    attestations: Option<Vec<Attestation>>,
}

impl From<RecordWire> for Record {
    fn from(record: RecordWire) -> Self {
        Self {
            id: record.id,
            version: record.version,
            target: record.target,
            check: record.check,
            verdict: record.verdict,
            identity: record.identity,
            repo_ref: record.repo_ref,
            block_state: record.block_state,
            timestamp: record.timestamp,
            path_hint: record.path_hint,
            line_hint: record.line_hint,
            note: record.note,
            comment_scope: record.comment_scope,
            comment_context: record.comment_context,
            comment_anchor: record.comment_anchor,
            declaration_locator: record.declaration_locator,
            declaration_deletion: record.declaration_deletion,
            block_deletion: record.block_deletion,
            tags: record.tags,
            attestations: record.attestations,
        }
    }
}

impl<'de> Deserialize<'de> for Record {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let record = Self::from(RecordWire::deserialize(deserializer)?);
        record.validate().map_err(serde::de::Error::custom)?;
        Ok(record)
    }
}

#[derive(Serialize)]
struct SignableRecordV2<'a> {
    id: &'a str,
    version: u32,
    target: &'a ReviewTargetRef,
    check: &'a ReviewCheck,
    verdict: &'a Verdict,
    identity: &'a Identity,
    repo_ref: &'a RepoRef,
    block_state: &'a BlockState,
    timestamp: i64,
    path_hint: &'a Option<RepoPath>,
    line_hint: &'a Option<u32>,
    note: &'a Option<String>,
    tags: &'a Option<Vec<String>>,
}

#[derive(Serialize)]
struct SignableRecordV3<'a> {
    id: &'a str,
    version: u32,
    target: &'a ReviewTargetRef,
    check: &'a ReviewCheck,
    verdict: &'a Verdict,
    identity: &'a Identity,
    repo_ref: &'a RepoRef,
    block_state: &'a BlockState,
    timestamp: i64,
    path_hint: &'a Option<RepoPath>,
    line_hint: &'a Option<u32>,
    note: &'a Option<String>,
    comment_scope: &'a Option<CommentScope>,
    comment_context: &'a Option<String>,
    tags: &'a Option<Vec<String>>,
}

#[derive(Serialize)]
struct SignableRecordV4<'a> {
    id: &'a str,
    version: u32,
    target: &'a ReviewTargetRef,
    check: &'a ReviewCheck,
    verdict: &'a Verdict,
    identity: &'a Identity,
    repo_ref: &'a RepoRef,
    block_state: &'a BlockState,
    timestamp: i64,
    path_hint: &'a Option<RepoPath>,
    line_hint: &'a Option<u32>,
    note: &'a Option<String>,
    comment_scope: &'a Option<CommentScope>,
    comment_context: &'a Option<String>,
    comment_anchor: &'a Option<CommentAnchor>,
    tags: &'a Option<Vec<String>>,
}

#[derive(Serialize)]
struct SignableRecordV5<'a> {
    id: &'a str,
    version: u32,
    target: &'a ReviewTargetRef,
    check: &'a ReviewCheck,
    verdict: &'a Verdict,
    identity: &'a Identity,
    repo_ref: &'a RepoRef,
    block_state: &'a BlockState,
    timestamp: i64,
    path_hint: &'a Option<RepoPath>,
    line_hint: &'a Option<u32>,
    note: &'a Option<String>,
    comment_scope: &'a Option<CommentScope>,
    comment_context: &'a Option<String>,
    comment_anchor: &'a Option<CommentAnchor>,
    declaration_locator: &'a Option<DeclarationRecordLocator>,
    // Omitted when absent, so records signed before deletion reviews existed
    // serialize to the same bytes and their signatures still verify.
    #[serde(skip_serializing_if = "Option::is_none")]
    declaration_deletion: &'a Option<DeclarationDeletion>,
    // Omitted when absent, so records signed before deletion reviews existed
    // serialize to the same bytes and their signatures still verify.
    #[serde(skip_serializing_if = "Option::is_none")]
    block_deletion: &'a Option<BlockDeletion>,
    tags: &'a Option<Vec<String>>,
}

impl Record {
    pub fn new(
        target: ReviewTargetRef,
        check: ReviewCheck,
        verdict: Verdict,
        identity: Identity,
        repo_ref: RepoRef,
        block_state: BlockState,
    ) -> Self {
        Self {
            id: uuid::Uuid::new_v4().to_string(),
            version: CURRENT_VERSION,
            target,
            check,
            verdict,
            identity,
            repo_ref,
            block_state,
            timestamp: chrono::Utc::now().timestamp(),
            path_hint: None,
            line_hint: None,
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

    /// Which block change the record reviews: a deletion exactly when it
    /// carries the marker.
    pub fn reviewed_block_change(&self) -> ReviewedBlockChange {
        match self.block_deletion {
            Some(_) => ReviewedBlockChange::Deleted,
            None => ReviewedBlockChange::Content,
        }
    }

    /// The revision that owns this record for scoping/reset purposes: deletion
    /// reviews bind to their comparison head revision, while ordinary reviews
    /// bind to `repo_ref`.
    pub fn effective_revision(&self) -> Option<&CommitId> {
        if let Some(deletion) = &self.declaration_deletion {
            return Some(&deletion.head_revision);
        }

        if let Some(deletion) = &self.block_deletion {
            return Some(&deletion.head_revision);
        }

        match &self.repo_ref {
            RepoRef::Vcs { revision, .. } => Some(revision),
            RepoRef::Unknown => None,
        }
    }

    pub fn validate(&self) -> Result<()> {
        if !matches!(self.version, 2..=5) {
            return Err(anyhow!(
                "unsupported review record version {}",
                self.version
            ));
        }

        if self.block_deletion.is_some() {
            if self.version != 5 {
                return Err(anyhow!("block deletions require review record version 5"));
            }

            if !matches!(self.target, ReviewTargetRef::Block { .. }) {
                return Err(anyhow!("a block deletion requires a block target"));
            }
        }

        let declaration_target = matches!(self.target, ReviewTargetRef::Declaration { .. });
        let declaration_anchor = matches!(self.comment_anchor, Some(CommentAnchor::Declaration(_)));
        let has_declaration_shape = declaration_target
            || self.declaration_locator.is_some()
            || self.declaration_deletion.is_some()
            || declaration_anchor;

        if self.version < 5 && has_declaration_shape {
            return Err(anyhow!(
                "declaration record fields require review record version 5"
            ));
        }

        if !declaration_target {
            if self.check.as_str() == ReviewCheck::declaration().as_str() {
                return Err(anyhow!(
                    "the declaration review check requires a declaration target"
                ));
            }

            if self.declaration_locator.is_some()
                || self.declaration_deletion.is_some()
                || declaration_anchor
            {
                return Err(anyhow!(
                    "declaration locator, deletion, and anchor require a declaration target"
                ));
            }

            return Ok(());
        }

        if self.version != 5 {
            return Err(anyhow!(
                "declaration targets require review record version 5"
            ));
        }

        if self.check.as_str() != ReviewCheck::declaration().as_str() {
            return Err(anyhow!(
                "declaration targets require the declaration review check"
            ));
        }

        let ReviewTargetRef::Declaration { hash: target_hash } = &self.target else {
            return Err(anyhow!(
                "declaration target validation requires a declaration target"
            ));
        };

        validate_protocol_hash("declaration target projection hash", target_hash.as_str())?;

        let locator = self
            .declaration_locator
            .as_ref()
            .ok_or_else(|| anyhow!("declaration targets require a signed declaration locator"))?;
        locator.validate()?;

        if &locator.projection_hash != target_hash {
            return Err(anyhow!(
                "declaration target and locator projection hashes do not match"
            ));
        }

        match &self.comment_anchor {
            Some(CommentAnchor::Declaration(anchor)) => {
                anchor.validate_structure()?;

                if anchor.projection_hash != locator.projection_hash {
                    return Err(anyhow!(
                        "declaration anchor and locator projection hashes do not match"
                    ));
                }

                if anchor.reviewed_snapshot != locator.reviewed_snapshot {
                    return Err(anyhow!(
                        "declaration anchor and locator reviewed snapshots do not match"
                    ));
                }

                if locator.source_span.end > anchor.source_len_bytes {
                    return Err(anyhow!(
                        "declaration locator source span exceeds the reviewed source"
                    ));
                }

                if anchor.ranges.iter().any(|range| {
                    range.start_byte < locator.source_span.start
                        || range.end_byte > locator.source_span.end
                }) {
                    return Err(anyhow!(
                        "declaration anchor ranges must be contained by the declaration source span"
                    ));
                }
            }
            Some(_) => {
                return Err(anyhow!(
                    "declaration targets cannot use ordinary source or diff anchors"
                ));
            }
            None => {}
        }

        Ok(())
    }

    pub fn validate_against_source(&self, source: &str) -> Result<()> {
        self.validate()?;

        let Some(locator) = &self.declaration_locator else {
            return Ok(());
        };

        locator.validate_against_source(source)?;

        if let Some(CommentAnchor::Declaration(anchor)) = &self.comment_anchor {
            anchor.validate_against_source(source)?;
        }

        Ok(())
    }

    pub fn signing_payload(&self) -> Result<String> {
        self.validate()?;

        match self.version {
            2 => Ok(serde_jcs::to_string(&SignableRecordV2 {
                id: &self.id,
                version: self.version,
                target: &self.target,
                check: &self.check,
                verdict: &self.verdict,
                identity: &self.identity,
                repo_ref: &self.repo_ref,
                block_state: &self.block_state,
                timestamp: self.timestamp,
                path_hint: &self.path_hint,
                line_hint: &self.line_hint,
                note: &self.note,
                tags: &self.tags,
            })?),
            3 => Ok(serde_jcs::to_string(&SignableRecordV3 {
                id: &self.id,
                version: self.version,
                target: &self.target,
                check: &self.check,
                verdict: &self.verdict,
                identity: &self.identity,
                repo_ref: &self.repo_ref,
                block_state: &self.block_state,
                timestamp: self.timestamp,
                path_hint: &self.path_hint,
                line_hint: &self.line_hint,
                note: &self.note,
                comment_scope: &self.comment_scope,
                comment_context: &self.comment_context,
                tags: &self.tags,
            })?),
            4 => Ok(serde_jcs::to_string(&SignableRecordV4 {
                id: &self.id,
                version: self.version,
                target: &self.target,
                check: &self.check,
                verdict: &self.verdict,
                identity: &self.identity,
                repo_ref: &self.repo_ref,
                block_state: &self.block_state,
                timestamp: self.timestamp,
                path_hint: &self.path_hint,
                line_hint: &self.line_hint,
                note: &self.note,
                comment_scope: &self.comment_scope,
                comment_context: &self.comment_context,
                comment_anchor: &self.comment_anchor,
                tags: &self.tags,
            })?),
            5 => Ok(serde_jcs::to_string(&SignableRecordV5 {
                id: &self.id,
                version: self.version,
                target: &self.target,
                check: &self.check,
                verdict: &self.verdict,
                identity: &self.identity,
                repo_ref: &self.repo_ref,
                block_state: &self.block_state,
                timestamp: self.timestamp,
                path_hint: &self.path_hint,
                line_hint: &self.line_hint,
                note: &self.note,
                comment_scope: &self.comment_scope,
                comment_context: &self.comment_context,
                comment_anchor: &self.comment_anchor,
                declaration_locator: &self.declaration_locator,
                declaration_deletion: &self.declaration_deletion,
                block_deletion: &self.block_deletion,
                tags: &self.tags,
            })?),
            version => Err(anyhow!("unsupported review record version {version}")),
        }
    }
}

impl Verdict {
    pub fn as_str(&self) -> &'static str {
        match self {
            Verdict::Approved => "approved",
            Verdict::Rejected => "rejected",
            Verdict::Comment => "comment",
        }
    }
}

impl fmt::Display for Verdict {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for Verdict {
    type Err = anyhow::Error;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value.trim().to_ascii_lowercase().as_str() {
            "approved" => Ok(Verdict::Approved),
            "rejected" => Ok(Verdict::Rejected),
            "question" => Ok(Verdict::Comment),
            "comment" => Ok(Verdict::Comment),
            _ => Err(anyhow!("Unknown verdict: {value}")),
        }
    }
}

impl VcsSystem {
    pub fn as_str(&self) -> &'static str {
        match self {
            VcsSystem::Git => "git",
        }
    }
}

impl fmt::Display for VcsSystem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl BlockState {
    pub fn as_str(&self) -> &'static str {
        match self {
            BlockState::Committed => "committed",
            BlockState::Uncommitted => "uncommitted",
            BlockState::Unknown => "unknown",
        }
    }
}

impl From<crate::vcs::BlockStateResult> for BlockState {
    fn from(result: crate::vcs::BlockStateResult) -> Self {
        match result {
            crate::vcs::BlockStateResult::Committed => BlockState::Committed,
            crate::vcs::BlockStateResult::Uncommitted => BlockState::Uncommitted,
            crate::vcs::BlockStateResult::Unknown => BlockState::Unknown,
        }
    }
}

impl fmt::Display for BlockState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum BlockLocator {
    Hash(TreeHash),
    Path {
        hash: TreeHash,
        path: RepoPath,
    },
    Exact {
        hash: TreeHash,
        path: RepoPath,
        start_line: u32,
    },
}

impl BlockLocator {
    fn from_record(hash: &TreeHash, path_hint: Option<&RepoPath>, line_hint: Option<u32>) -> Self {
        match (path_hint, line_hint) {
            (Some(path), Some(start_line)) => Self::Exact {
                hash: hash.clone(),
                path: path.clone(),
                start_line,
            },
            (Some(path), None) => Self::Path {
                hash: hash.clone(),
                path: path.clone(),
            },
            (None, _) => Self::Hash(hash.clone()),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum PathTargetLocator {
    Hash(TreeHash),
    Path { hash: TreeHash, path: RepoPath },
}

impl PathTargetLocator {
    fn from_record(hash: &TreeHash, path_hint: Option<&RepoPath>) -> Self {
        match path_hint {
            Some(path) => Self::Path {
                hash: hash.clone(),
                path: path.clone(),
            },
            None => Self::Hash(hash.clone()),
        }
    }

    fn hash(&self) -> &TreeHash {
        match self {
            Self::Hash(hash) | Self::Path { hash, .. } => hash,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct ApprovedTargets {
    block_targets: HashSet<BlockLocator>,
    file_targets: HashSet<PathTargetLocator>,
    tree_targets: HashSet<PathTargetLocator>,
}

impl ApprovedTargets {
    pub fn contains_target(&self, target: &ReviewTargetRef) -> bool {
        match target {
            ReviewTargetRef::Block { hash } => self
                .block_targets
                .contains(&BlockLocator::Hash(hash.clone())),
            ReviewTargetRef::File { hash } => {
                self.file_targets.iter().any(|target| target.hash() == hash)
            }
            ReviewTargetRef::Tree { hash } => {
                self.tree_targets.iter().any(|target| target.hash() == hash)
            }
            ReviewTargetRef::Declaration { .. } => false,
        }
    }

    pub fn contains_file(
        &self,
        hash: &TreeHash,
        path: &RepoPath,
        workdir_prefix: Option<&str>,
    ) -> bool {
        contains_path_locator(&self.file_targets, hash, path, workdir_prefix)
    }

    pub fn contains_tree(
        &self,
        hash: &TreeHash,
        path: &RepoPath,
        workdir_prefix: Option<&str>,
    ) -> bool {
        contains_path_locator(&self.tree_targets, hash, path, workdir_prefix)
    }

    pub fn contains_block(
        &self,
        hash: &TreeHash,
        path: &RepoPath,
        start_line: usize,
        workdir_prefix: Option<&str>,
    ) -> bool {
        contains_block_locator(&self.block_targets, hash, path, start_line, workdir_prefix)
    }
}

#[derive(Debug, Clone, Default)]
pub struct ReviewIndex {
    #[cfg(test)]
    latest_verdicts: HashMap<ReviewTargetRef, Verdict>,
    block_verdicts: HashMap<BlockLocator, Verdict>,
    file_verdicts: HashMap<PathTargetLocator, Verdict>,
    tree_verdicts: HashMap<PathTargetLocator, Verdict>,
}

impl ReviewIndex {
    pub fn from_records(records: &[Record], check_filter: Option<&ReviewCheck>) -> Self {
        #[cfg(test)]
        let mut latest_by_target: HashMap<ReviewTargetRef, (i64, Verdict)> = HashMap::new();
        let mut block_verdicts: HashMap<BlockLocator, (i64, Verdict)> = HashMap::new();
        let mut file_verdicts: HashMap<PathTargetLocator, (i64, Verdict)> = HashMap::new();
        let mut tree_verdicts: HashMap<PathTargetLocator, (i64, Verdict)> = HashMap::new();

        for record in records {
            if check_filter.is_some_and(|check| &record.check != check) {
                continue;
            }

            if matches!(record.target, ReviewTargetRef::Declaration { .. }) {
                continue;
            }

            #[cfg(test)]
            {
                match latest_by_target.get_mut(&record.target) {
                    Some((timestamp, verdict)) => {
                        if record.timestamp >= *timestamp {
                            *timestamp = record.timestamp;
                            *verdict = record.verdict.clone();
                        }
                    }
                    None => {
                        latest_by_target.insert(
                            record.target.clone(),
                            (record.timestamp, record.verdict.clone()),
                        );
                    }
                }
            }

            match &record.target {
                ReviewTargetRef::Block { hash } => {
                    update_latest_verdict(
                        &mut block_verdicts,
                        BlockLocator::from_record(
                            hash,
                            record.path_hint.as_ref(),
                            record.line_hint,
                        ),
                        record.timestamp,
                        record.verdict.clone(),
                    );
                }
                ReviewTargetRef::File { hash } => {
                    update_latest_verdict(
                        &mut file_verdicts,
                        PathTargetLocator::from_record(hash, record.path_hint.as_ref()),
                        record.timestamp,
                        record.verdict.clone(),
                    );
                }
                ReviewTargetRef::Tree { hash } => {
                    update_latest_verdict(
                        &mut tree_verdicts,
                        PathTargetLocator::from_record(hash, record.path_hint.as_ref()),
                        record.timestamp,
                        record.verdict.clone(),
                    );
                }
                ReviewTargetRef::Declaration { .. } => {}
            }
        }

        Self {
            #[cfg(test)]
            latest_verdicts: latest_by_target
                .into_iter()
                .map(|(target, (_, verdict))| (target, verdict))
                .collect(),
            block_verdicts: block_verdicts
                .into_iter()
                .map(|(key, (_, verdict))| (key, verdict))
                .collect(),
            file_verdicts: file_verdicts
                .into_iter()
                .map(|(key, (_, verdict))| (key, verdict))
                .collect(),
            tree_verdicts: tree_verdicts
                .into_iter()
                .map(|(key, (_, verdict))| (key, verdict))
                .collect(),
        }
    }

    #[cfg(test)]
    pub fn verdict_for(&self, target: &ReviewTargetRef) -> Option<&Verdict> {
        self.latest_verdicts.get(target)
    }

    #[cfg(test)]
    pub fn block_verdict_for(
        &self,
        hash: &TreeHash,
        path: &RepoPath,
        start_line: usize,
        workdir_prefix: Option<&str>,
    ) -> Option<&Verdict> {
        find_block_verdict(&self.block_verdicts, hash, path, start_line, workdir_prefix)
    }

    pub fn approved_targets(&self) -> ApprovedTargets {
        let mut approved = ApprovedTargets::default();

        for (locator, verdict) in &self.file_verdicts {
            if verdict != &Verdict::Approved {
                continue;
            }

            approved.file_targets.insert(locator.clone());
        }

        for (locator, verdict) in &self.tree_verdicts {
            if verdict != &Verdict::Approved {
                continue;
            }

            approved.tree_targets.insert(locator.clone());
        }

        for (locator, verdict) in &self.block_verdicts {
            if verdict == &Verdict::Approved {
                approved.block_targets.insert(locator.clone());
            }
        }

        approved
    }
}

fn update_latest_verdict<K: Eq + std::hash::Hash>(
    entries: &mut HashMap<K, (i64, Verdict)>,
    key: K,
    timestamp: i64,
    verdict: Verdict,
) {
    match entries.get_mut(&key) {
        Some((existing_timestamp, existing_verdict)) => {
            if timestamp >= *existing_timestamp {
                *existing_timestamp = timestamp;
                *existing_verdict = verdict;
            }
        }
        None => {
            entries.insert(key, (timestamp, verdict));
        }
    }
}

fn contains_path_locator(
    targets: &HashSet<PathTargetLocator>,
    hash: &TreeHash,
    path: &RepoPath,
    workdir_prefix: Option<&str>,
) -> bool {
    for path in block_path_candidates(path, workdir_prefix) {
        if targets.contains(&PathTargetLocator::Path {
            hash: hash.clone(),
            path,
        }) {
            return true;
        }
    }

    targets.contains(&PathTargetLocator::Hash(hash.clone()))
}

fn contains_block_locator(
    targets: &HashSet<BlockLocator>,
    hash: &TreeHash,
    path: &RepoPath,
    start_line: usize,
    workdir_prefix: Option<&str>,
) -> bool {
    let paths = block_path_candidates(path, workdir_prefix);

    if let Ok(start_line) = u32::try_from(start_line) {
        for path in &paths {
            if targets.contains(&BlockLocator::Exact {
                hash: hash.clone(),
                path: path.clone(),
                start_line,
            }) {
                return true;
            }
        }
    }

    for path in paths {
        if targets.contains(&BlockLocator::Path {
            hash: hash.clone(),
            path,
        }) {
            return true;
        }
    }

    targets.contains(&BlockLocator::Hash(hash.clone()))
}

#[cfg(test)]
fn find_block_verdict<'a>(
    entries: &'a HashMap<BlockLocator, Verdict>,
    hash: &TreeHash,
    path: &RepoPath,
    start_line: usize,
    workdir_prefix: Option<&str>,
) -> Option<&'a Verdict> {
    let paths = block_path_candidates(path, workdir_prefix);

    if let Ok(start_line) = u32::try_from(start_line) {
        for path in &paths {
            let candidate = BlockLocator::Exact {
                hash: hash.clone(),
                path: path.clone(),
                start_line,
            };

            if let Some(verdict) = entries.get(&candidate) {
                return Some(verdict);
            }
        }
    }

    for path in paths {
        let candidate = BlockLocator::Path {
            hash: hash.clone(),
            path,
        };

        if let Some(verdict) = entries.get(&candidate) {
            return Some(verdict);
        }
    }

    entries.get(&BlockLocator::Hash(hash.clone()))
}

fn block_path_candidates(path: &RepoPath, workdir_prefix: Option<&str>) -> Vec<RepoPath> {
    let mut candidates = Vec::with_capacity(2);

    for candidate in path_utils::repo_path_candidates(path.as_str(), workdir_prefix, None) {
        let Ok(candidate) = RepoPath::new(candidate) else {
            continue;
        };

        if !candidates.contains(&candidate) {
            candidates.push(candidate);
        }
    }

    candidates
}

#[derive(Debug, Clone, Default)]
pub struct ReviewDatabase {
    records: Vec<Record>,
}

impl ReviewDatabase {
    pub fn from_records(records: Vec<Record>) -> Self {
        Self { records }
    }

    pub fn load(store: &impl ReviewStore) -> Result<Self> {
        Ok(Self {
            records: store.read_history()?,
        })
    }

    pub fn records(&self) -> &[Record] {
        &self.records
    }

    pub fn max_timestamp(&self) -> Option<i64> {
        self.records.iter().map(|record| record.timestamp).max()
    }

    pub fn latest_index(&self, check_filter: Option<&ReviewCheck>) -> ReviewIndex {
        ReviewIndex::from_records(&self.records, check_filter)
    }
}

#[cfg(test)]
pub fn merge_record_histories<I, J>(left: I, right: J) -> Vec<Record>
where
    I: IntoIterator<Item = Record>,
    J: IntoIterator<Item = Record>,
{
    let mut all_records = Vec::new();
    let mut seen_ids = HashSet::new();

    for record in left.into_iter().chain(right) {
        if seen_ids.insert(record.id.clone()) {
            all_records.push(record);
        }
    }

    all_records.sort_by_key(|record| record.timestamp);
    all_records
}

pub trait ReviewStore {
    fn read_history(&self) -> Result<Vec<Record>>;
    fn append(&self, record: &Record) -> Result<()>;

    fn append_batch(&self, records: &[Record]) -> Result<()> {
        for record in records {
            self.append(record)?;
        }

        Ok(())
    }

    fn load_database(&self) -> Result<ReviewDatabase>
    where
        Self: Sized,
    {
        ReviewDatabase::load(self)
    }
}

#[derive(Debug, Clone)]
pub struct StoreLocation {
    root_path: PathBuf,
}

impl StoreLocation {
    pub fn from_root(root_path: impl Into<PathBuf>) -> Self {
        Self {
            root_path: root_path.into(),
        }
    }

    pub fn discover_readonly() -> Result<Self> {
        if let Ok(Some(root)) = vcs::git_root_from_workdir() {
            return Ok(Self { root_path: root });
        }

        let raw_start_dir = std::env::current_dir()?;
        let start_dir = fs::canonicalize(&raw_start_dir).unwrap_or_else(|_| raw_start_dir.clone());
        let home_dir = dirs::home_dir().map(|home| fs::canonicalize(&home).unwrap_or(home));
        let root_path = existing_store_root_outside_git(&start_dir, home_dir.as_deref())
            .unwrap_or(raw_start_dir);

        Ok(Self { root_path })
    }

    pub fn discover() -> Result<Self> {
        let location = Self::discover_readonly()?;
        location.ensure_trueflow_dir()?;
        Ok(location)
    }

    pub fn root_path(&self) -> &Path {
        &self.root_path
    }

    pub fn db_path(&self) -> PathBuf {
        self.jsonl_db_path()
    }

    pub fn jsonl_db_path(&self) -> PathBuf {
        self.trueflow_dir().join(JSONL_DB_FILE)
    }

    pub fn turso_db_path(&self) -> PathBuf {
        self.trueflow_dir()
            .join(TURSO_CACHE_SUBDIR)
            .join(TURSO_DB_FILE)
    }

    pub fn resolve_db_path(&self, settings: &ResolvedStoreSettings) -> Result<PathBuf> {
        match settings.path.as_ref() {
            Some(StorePathOrigin::CliOrEnv(path)) => {
                if path.is_absolute() {
                    Ok(path.clone())
                } else {
                    Ok(std::env::current_dir()?.join(path))
                }
            }
            Some(StorePathOrigin::RepoRelative(path)) => {
                if path.is_absolute() {
                    Ok(path.clone())
                } else {
                    Ok(self.root_path.join(path))
                }
            }
            None => Ok(match settings.backend {
                StoreBackendKind::Turso => self.turso_db_path(),
                StoreBackendKind::Jsonl => self.jsonl_db_path(),
            }),
        }
    }

    pub fn trueflow_dir(&self) -> PathBuf {
        self.root_path.join(TRUEFLOW_DIR)
    }

    fn ensure_trueflow_dir(&self) -> Result<()> {
        let trueflow_dir = self.trueflow_dir();

        if !trueflow_dir.exists() {
            fs::create_dir_all(&trueflow_dir)?;
        }

        Ok(())
    }
}

/// The closest ancestor of `start_dir` holding a `.trueflow` store. The search
/// skips `$HOME`, and skips any `.trueflow` whose only entry is a legacy
/// `cache/` folder without a TursoDB database, so non-git projects never
/// deposit review records into a cache directory.
fn existing_store_root_outside_git(start_dir: &Path, home_dir: Option<&Path>) -> Option<PathBuf> {
    start_dir
        .ancestors()
        .filter(|dir| Some(*dir) != home_dir)
        .find(|dir| is_usable_trueflow_store_dir(&dir.join(TRUEFLOW_DIR)))
        .map(Path::to_path_buf)
}

fn is_usable_trueflow_store_dir(trueflow_dir: &Path) -> bool {
    let Ok(entries) = fs::read_dir(trueflow_dir) else {
        return false;
    };

    let names: Vec<_> = entries
        .filter_map(Result::ok)
        .map(|entry| entry.file_name())
        .collect();

    if names.as_slice() == [std::ffi::OsStr::new(TURSO_CACHE_SUBDIR)] {
        return trueflow_dir
            .join(TURSO_CACHE_SUBDIR)
            .join(TURSO_DB_FILE)
            .is_file();
    }

    true
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum StoreFingerprint {
    Turso {
        generation: u64,
        record_count: u64,
        max_seq: i64,
    },
    Jsonl {
        size_bytes: u64,
        modified_unix_ms: u64,
    },
}

impl StoreFingerprint {
    pub fn canonical_key(&self) -> String {
        match self {
            Self::Turso {
                generation,
                record_count,
                max_seq,
            } => format!("turso:{generation}:{record_count}:{max_seq}"),
            Self::Jsonl {
                size_bytes,
                modified_unix_ms,
            } => format!("jsonl:{size_bytes}:{modified_unix_ms}"),
        }
    }
}

#[derive(Debug, Clone)]
enum StoreBackend {
    Turso(TursoStoreBackend),
    Jsonl(JsonlStoreBackend),
}

impl StoreBackend {
    fn backend_kind(&self) -> StoreBackendKind {
        match self {
            Self::Turso(_) => StoreBackendKind::Turso,
            Self::Jsonl(_) => StoreBackendKind::Jsonl,
        }
    }

    fn db_path(&self) -> &Path {
        match self {
            Self::Turso(backend) => backend.db_path(),
            Self::Jsonl(backend) => backend.db_path(),
        }
    }

    fn read_history(&self) -> Result<Vec<Record>> {
        match self {
            Self::Turso(backend) => backend.read_history(),
            Self::Jsonl(backend) => backend.read_history(),
        }
    }

    fn append(&self, record: &Record) -> Result<()> {
        match self {
            Self::Turso(backend) => backend.append(record),
            Self::Jsonl(backend) => backend.append(record),
        }
    }

    fn append_batch(&self, records: &[Record]) -> Result<()> {
        match self {
            Self::Turso(backend) => backend.append_batch(records),
            Self::Jsonl(backend) => backend.append_batch(records),
        }
    }

    fn rewrite_with<F, T>(&self, transform: F) -> Result<T>
    where
        F: FnOnce(Vec<Record>) -> Result<(Option<Vec<Record>>, T)>,
    {
        match self {
            Self::Turso(backend) => backend.rewrite_with(transform),
            Self::Jsonl(backend) => backend.rewrite_with(transform),
        }
    }

    fn review_database_fingerprint(&self) -> Result<StoreFingerprint> {
        match self {
            Self::Turso(backend) => backend.review_database_fingerprint(),
            Self::Jsonl(backend) => Ok(backend.review_database_fingerprint()),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResetStoreOutcome {
    pub removed_ids: Vec<String>,
    pub remaining_count: usize,
}

#[derive(Debug, Clone)]
pub struct FileStore {
    location: StoreLocation,
    backend: StoreBackend,
}

impl FileStore {
    pub fn new() -> Result<Self> {
        Self::open_with_overrides(&StoreOverrides::default())
    }

    pub fn open_readonly() -> Result<Self> {
        Self::open_readonly_with_overrides(&StoreOverrides::default())
    }

    pub fn open_with_overrides(overrides: &StoreOverrides) -> Result<Self> {
        let location = StoreLocation::discover()?;
        let config = crate::config::load().context("loading store settings")?;
        let settings = ResolvedStoreSettings::resolve(overrides, &config.store)?;
        Self::from_location_and_settings(location, &settings)
    }

    pub fn open_readonly_with_overrides(overrides: &StoreOverrides) -> Result<Self> {
        let location = StoreLocation::discover_readonly()?;
        let config = crate::config::load().context("loading store settings")?;
        let settings = ResolvedStoreSettings::resolve(overrides, &config.store)?;
        Self::from_location_and_settings(location, &settings)
    }

    pub fn for_root(root_path: impl Into<PathBuf>) -> Result<Self> {
        let root_path = root_path.into();
        let config = crate::config::load_from_root(&root_path).context("loading store settings")?;
        let settings = ResolvedStoreSettings::resolve(&StoreOverrides::default(), &config.store)?;
        Self::for_root_with_settings(root_path, &settings)
    }

    pub fn open_readonly_for_root(root_path: impl Into<PathBuf>) -> Result<Self> {
        let root_path = root_path.into();
        let config = crate::config::load_from_root(&root_path).context("loading store settings")?;
        let settings = ResolvedStoreSettings::resolve(&StoreOverrides::default(), &config.store)?;
        Self::open_readonly_for_root_with_settings(root_path, &settings)
    }

    pub fn for_root_with_overrides(
        root_path: impl Into<PathBuf>,
        overrides: &StoreOverrides,
    ) -> Result<Self> {
        let root_path = root_path.into();
        let config = crate::config::load_from_root(&root_path).context("loading store settings")?;
        let settings = ResolvedStoreSettings::resolve(overrides, &config.store)?;
        Self::for_root_with_settings(root_path, &settings)
    }

    pub fn for_root_with_settings(
        root_path: impl Into<PathBuf>,
        settings: &ResolvedStoreSettings,
    ) -> Result<Self> {
        let location = StoreLocation::from_root(root_path);
        location.ensure_trueflow_dir()?;
        Self::from_location_and_settings(location, settings)
    }

    pub fn open_readonly_for_root_with_settings(
        root_path: impl Into<PathBuf>,
        settings: &ResolvedStoreSettings,
    ) -> Result<Self> {
        let location = StoreLocation::from_root(root_path);
        Self::from_location_and_settings(location, settings)
    }

    fn from_location_and_settings(
        location: StoreLocation,
        settings: &ResolvedStoreSettings,
    ) -> Result<Self> {
        let db_path = location.resolve_db_path(settings)?;
        let backend = match settings.backend {
            StoreBackendKind::Turso => StoreBackend::Turso(TursoStoreBackend::new(db_path)),
            StoreBackendKind::Jsonl => StoreBackend::Jsonl(JsonlStoreBackend::new(db_path)),
        };

        Ok(Self { location, backend })
    }

    pub fn backend_kind(&self) -> StoreBackendKind {
        self.backend.backend_kind()
    }

    pub fn db_path(&self) -> PathBuf {
        self.backend.db_path().to_path_buf()
    }

    pub fn root_path(&self) -> &Path {
        self.location.root_path()
    }

    pub fn trueflow_dir(&self) -> PathBuf {
        self.location.trueflow_dir()
    }

    pub fn review_database_fingerprint(&self) -> Result<StoreFingerprint> {
        self.backend.review_database_fingerprint()
    }

    pub(crate) fn turso_backend(&self) -> Option<&TursoStoreBackend> {
        match &self.backend {
            StoreBackend::Turso(backend) => Some(backend),
            StoreBackend::Jsonl(_) => None,
        }
    }

    pub fn rewrite_history_with<F, T>(&self, transform: F) -> Result<T>
    where
        F: FnOnce(Vec<Record>) -> Result<(Option<Vec<Record>>, T)>,
    {
        self.backend.rewrite_with(transform)
    }

    pub fn reset_records_with_cursor_reconcile<F>(
        &self,
        should_remove: F,
    ) -> Result<ResetStoreOutcome>
    where
        F: Fn(&Record) -> bool,
    {
        match &self.backend {
            StoreBackend::Turso(backend) => {
                if !backend.db_path().exists() {
                    return Ok(ResetStoreOutcome {
                        removed_ids: Vec::new(),
                        remaining_count: 0,
                    });
                }

                let lock_file =
                    crate::feedback_export::acquire_feedback_cursor_workflow_lock(self)?;
                let outcome = backend.reset_records_with_cursor_reconcile(should_remove);
                let _ = fs2::FileExt::unlock(&lock_file);
                outcome
            }
            StoreBackend::Jsonl(_) => {
                let cursor_path = crate::feedback_export::feedback_cursor_path(self);
                let cursor_guard =
                    crate::feedback_export::FeedbackCursorUpdateGuard::acquire_if_present(
                        &cursor_path,
                    )?;
                let (outcome, prepared_cursor) = self.rewrite_history_with(|records| {
                    let removed_ids: Vec<String> = records
                        .iter()
                        .filter(|record| should_remove(record))
                        .map(|record| record.id.clone())
                        .collect();

                    if removed_ids.is_empty() {
                        let remaining_count = records.len();
                        return Ok((
                            None,
                            (
                                ResetStoreOutcome {
                                    removed_ids,
                                    remaining_count,
                                },
                                None,
                            ),
                        ));
                    }

                    let removed_set: HashSet<&str> =
                        removed_ids.iter().map(String::as_str).collect();
                    let prepared = match cursor_guard.as_ref() {
                        Some(guard) => {
                            guard.prepare_reconciled_cursor_after_removal(&records, &removed_set)?
                        }
                        None => None,
                    };
                    let surviving: Vec<Record> = records
                        .into_iter()
                        .filter(|record| !removed_set.contains(record.id.as_str()))
                        .collect();
                    let remaining_count = surviving.len();

                    Ok((
                        Some(surviving),
                        (
                            ResetStoreOutcome {
                                removed_ids,
                                remaining_count,
                            },
                            prepared,
                        ),
                    ))
                })?;

                if let (Some(guard), Some(next_cursor)) = (cursor_guard, prepared_cursor.as_ref()) {
                    guard.write_prepared(next_cursor)?;
                }

                Ok(outcome)
            }
        }
    }

    pub(crate) fn query_log_filtered(
        &self,
        verdicts: &[Verdict],
        checks: &[ReviewCheck],
        path_filter: Option<&RepoPath>,
        limit: Option<usize>,
    ) -> Result<Option<(Vec<Record>, usize)>> {
        match &self.backend {
            StoreBackend::Turso(backend) => backend
                .query_log_filtered(verdicts, checks, path_filter, limit)
                .map(Some),
            StoreBackend::Jsonl(_) => Ok(None),
        }
    }
}

impl ReviewStore for FileStore {
    fn read_history(&self) -> Result<Vec<Record>> {
        self.backend.read_history()
    }

    fn append(&self, record: &Record) -> Result<()> {
        self.backend.append(record)
    }

    fn append_batch(&self, records: &[Record]) -> Result<()> {
        self.backend.append_batch(records)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(
        id: &str,
        target: ReviewTargetRef,
        check: &str,
        verdict: Verdict,
        timestamp: i64,
    ) -> Record {
        Record {
            id: id.to_string(),
            version: CURRENT_VERSION,
            target,
            check: ReviewCheck::new(check).unwrap(),
            verdict,
            identity: Identity::Email {
                email: "dev@example.com".to_string(),
            },
            repo_ref: RepoRef::Vcs {
                system: VcsSystem::Git,
                revision: CommitId::new("0123456789abcdef").unwrap(),
            },
            block_state: BlockState::Committed,
            timestamp,
            path_hint: Some(RepoPath::new("src/lib.rs").unwrap()),
            line_hint: Some(1),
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

    #[test]
    fn block_deletion_is_a_signed_v5_block_field_omitted_when_absent() {
        let hash = TreeHash::from_content("fn gone() {}\n");
        let content = record(
            "content",
            ReviewTargetRef::Block { hash: hash.clone() },
            "review",
            Verdict::Approved,
            1,
        );
        let mut deletion = content.clone();
        deletion.block_deletion = Some(BlockDeletion {
            head_revision: CommitId::new("fedcba9876543210").unwrap(),
        });

        assert_eq!(
            content.reviewed_block_change(),
            ReviewedBlockChange::Content
        );
        assert_eq!(
            deletion.reviewed_block_change(),
            ReviewedBlockChange::Deleted
        );
        assert!(
            !content
                .signing_payload()
                .unwrap()
                .contains("block_deletion")
        );
        assert!(
            !serde_json::to_string(&content)
                .unwrap()
                .contains("block_deletion")
        );
        assert!(
            deletion
                .signing_payload()
                .unwrap()
                .contains(r#""block_deletion":{"head_revision":"fedcba9876543210"}"#)
        );

        let mut legacy = deletion.clone();
        legacy.version = 4;
        let mut file = deletion;
        file.target = ReviewTargetRef::File { hash };

        for invalid in [legacy, file] {
            assert!(invalid.validate().is_err(), "{invalid:?}");
        }
    }

    #[test]
    fn record_new_generates_identity_fields_and_empty_optional_metadata() {
        let before = chrono::Utc::now().timestamp();
        let target = ReviewTargetRef::Block {
            hash: TreeHash::from_content("fn demo() {}\n"),
        };
        let record = Record::new(
            target.clone(),
            ReviewCheck::review(),
            Verdict::Approved,
            Identity::Email {
                email: "dev@example.com".to_string(),
            },
            RepoRef::Unknown,
            BlockState::Unknown,
        );
        let after = chrono::Utc::now().timestamp();

        assert_eq!(record.version, CURRENT_VERSION);
        assert_eq!(record.target, target);
        assert_eq!(record.check, ReviewCheck::review());
        assert_eq!(record.verdict, Verdict::Approved);
        assert!(uuid::Uuid::parse_str(&record.id).is_ok());
        assert!((before..=after).contains(&record.timestamp));
        assert_eq!(record.path_hint, None);
        assert_eq!(record.line_hint, None);
        assert_eq!(record.note, None);
        assert_eq!(record.comment_scope, None);
        assert_eq!(record.comment_context, None);
        assert_eq!(record.comment_anchor, None);
        assert_eq!(record.tags, None);
        assert!(record.attestations.is_none());
    }

    #[test]
    fn review_target_kind_parses_typed_hash_targets() {
        let hash = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        let block = ReviewTargetKind::Block.parse_target(hash).unwrap();
        let file = ReviewTargetKind::File.parse_target(hash).unwrap();
        let tree = ReviewTargetKind::Tree.parse_target(hash).unwrap();

        assert_eq!(
            block,
            ReviewTargetRef::Block {
                hash: TreeHash::parse(hash).unwrap()
            }
        );
        assert_eq!(
            file,
            ReviewTargetRef::File {
                hash: TreeHash::parse(hash).unwrap()
            }
        );
        assert_eq!(
            tree,
            ReviewTargetRef::Tree {
                hash: TreeHash::parse(hash).unwrap()
            }
        );
    }

    #[test]
    fn signing_payload_omits_scoped_comment_fields_for_legacy_versions() {
        let mut legacy = record(
            "legacy",
            ReviewTargetRef::Block {
                hash: TreeHash::parse(
                    "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
                )
                .unwrap(),
            },
            "review",
            Verdict::Comment,
            1,
        );
        legacy.version = 2;
        legacy.comment_scope = Some(CommentScope {
            start_line: 3,
            end_line: 7,
        });
        legacy.comment_context = Some("scoped".to_string());

        let payload = legacy
            .signing_payload()
            .unwrap_or_else(|error| panic!("legacy signing payload: {error}"));

        assert!(!payload.contains("comment_scope"));
        assert!(!payload.contains("comment_context"));
    }

    #[test]
    fn parse_records_jsonl_rejects_unsupported_diff_target_records() {
        let content = concat!(
            "{\"id\":\"legacy-diff\",\"version\":2,\"target\":{\"kind\":\"diff\",\"fingerprint\":\"0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef\"},\"check\":\"review\",\"verdict\":\"approved\",\"identity\":{\"type\":\"email\",\"email\":\"dev@example.com\"},\"repo_ref\":{\"type\":\"vcs\",\"system\":\"git\",\"revision\":\"0123456789abcdef\"},\"block_state\":\"committed\",\"timestamp\":1,\"path_hint\":null,\"line_hint\":null,\"note\":null,\"tags\":null}\n",
            "{\"id\":\"typed\",\"version\":2,\"target\":{\"kind\":\"block\",\"hash\":\"0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef\"},\"check\":\"review\",\"verdict\":\"approved\",\"identity\":{\"type\":\"email\",\"email\":\"dev@example.com\"},\"repo_ref\":{\"type\":\"vcs\",\"system\":\"git\",\"revision\":\"0123456789abcdef\"},\"block_state\":\"committed\",\"timestamp\":2,\"path_hint\":null,\"line_hint\":null,\"note\":null,\"tags\":null}\n"
        );

        assert!(
            parse_records_jsonl(content).is_err(),
            "unsupported events must not be skipped to load partial history"
        );
    }

    #[test]
    fn review_index_prefers_highest_timestamp_for_typed_target() {
        let target = ReviewTargetRef::Block {
            hash: TreeHash::new("typed-key"),
        };
        let records = vec![
            record("1", target.clone(), "review", Verdict::Rejected, 1),
            record("2", target.clone(), "review", Verdict::Approved, 2),
            record("3", target.clone(), "review", Verdict::Comment, 0),
        ];

        let index = ReviewIndex::from_records(&records, Some(&ReviewCheck::review()));
        assert_eq!(index.verdict_for(&target), Some(&Verdict::Approved));
    }

    #[test]
    fn review_index_uses_last_entry_for_equal_timestamp() {
        let target = ReviewTargetRef::Block {
            hash: TreeHash::new("typed-key"),
        };
        let records = vec![
            record("1", target.clone(), "review", Verdict::Rejected, 5),
            record("2", target.clone(), "review", Verdict::Approved, 5),
        ];

        let index = ReviewIndex::from_records(&records, Some(&ReviewCheck::review()));
        assert_eq!(index.verdict_for(&target), Some(&Verdict::Approved));
    }

    #[test]
    fn review_index_ignores_non_matching_checks() {
        let target = ReviewTargetRef::Block {
            hash: TreeHash::new("typed-key"),
        };
        let records = vec![
            record("1", target.clone(), "security", Verdict::Rejected, 10),
            record("2", target.clone(), "review", Verdict::Approved, 1),
        ];

        let review_index = ReviewIndex::from_records(&records, Some(&ReviewCheck::review()));
        let any_index = ReviewIndex::from_records(&records, None);
        assert_eq!(review_index.verdict_for(&target), Some(&Verdict::Approved));
        assert_eq!(any_index.verdict_for(&target), Some(&Verdict::Rejected));
    }

    #[test]
    fn review_index_uses_exact_block_location_before_hash_fallback() {
        let hash = TreeHash::new("typed-key");
        let target = ReviewTargetRef::Block { hash: hash.clone() };
        let mut precise = record("1", target.clone(), "review", Verdict::Approved, 2);
        precise.path_hint = Some(RepoPath::new("src/lib.rs").unwrap());
        precise.line_hint = Some(10);

        let mut coarse = record("2", target, "review", Verdict::Rejected, 1);
        coarse.path_hint = None;
        coarse.line_hint = None;

        let index = ReviewIndex::from_records(&[precise, coarse], Some(&ReviewCheck::review()));

        assert_eq!(
            index.block_verdict_for(&hash, &RepoPath::new("src/lib.rs").unwrap(), 10, None),
            Some(&Verdict::Approved)
        );
        assert_eq!(
            index.block_verdict_for(&hash, &RepoPath::new("src/lib.rs").unwrap(), 11, None),
            Some(&Verdict::Rejected)
        );
    }

    #[test]
    fn approved_targets_track_typed_target_kinds_separately() {
        let approved = vec![
            record(
                "1",
                ReviewTargetRef::Block {
                    hash: TreeHash::new("block-hash"),
                },
                "review",
                Verdict::Approved,
                1,
            ),
            record(
                "2",
                ReviewTargetRef::File {
                    hash: TreeHash::new("file-hash"),
                },
                "review",
                Verdict::Approved,
                2,
            ),
            record(
                "3",
                ReviewTargetRef::Tree {
                    hash: TreeHash::new("tree-hash"),
                },
                "review",
                Verdict::Approved,
                3,
            ),
        ];

        let index = ReviewIndex::from_records(&approved, Some(&ReviewCheck::review()));
        let approved_targets = index.approved_targets();

        assert!(approved_targets.contains_block(
            &TreeHash::new("block-hash"),
            &RepoPath::new("src/lib.rs").unwrap(),
            1,
            None,
        ));
        assert!(approved_targets.contains_target(&ReviewTargetRef::File {
            hash: TreeHash::new("file-hash")
        }));
        assert!(approved_targets.contains_target(&ReviewTargetRef::Tree {
            hash: TreeHash::new("tree-hash")
        }));
    }

    #[test]
    fn approved_targets_keep_path_scoped_file_hashes_distinct() {
        let hash = TreeHash::new("shared-file-hash");
        let mut approved = record(
            "1",
            ReviewTargetRef::File { hash: hash.clone() },
            "review",
            Verdict::Approved,
            1,
        );
        approved.path_hint = Some(RepoPath::new("src/a.rs").unwrap());

        let index = ReviewIndex::from_records(&[approved], Some(&ReviewCheck::review()));
        let approved_targets = index.approved_targets();

        assert!(approved_targets.contains_file(&hash, &RepoPath::new("src/a.rs").unwrap(), None));
        assert!(!approved_targets.contains_file(&hash, &RepoPath::new("src/b.rs").unwrap(), None));
    }

    #[test]
    fn merge_record_histories_dedupes_by_id_and_sorts_by_timestamp() {
        let target = ReviewTargetRef::Block {
            hash: TreeHash::new("typed-key"),
        };
        let merged = merge_record_histories(
            vec![record(
                "dup",
                target.clone(),
                "review",
                Verdict::Approved,
                2,
            )],
            vec![
                record("dup", target.clone(), "review", Verdict::Rejected, 1),
                record("unique", target, "review", Verdict::Comment, 0),
            ],
        );

        assert_eq!(merged.len(), 2);
        assert_eq!(merged[0].id, "unique");
        assert_eq!(merged[1].id, "dup");
    }

    #[test]
    fn store_settings_precedence_prefers_cli_over_env_over_config() {
        let config = crate::config::StoreConfig {
            backend: StoreBackendKind::Jsonl,
            path: Some(PathBuf::from("config-path.jsonl")),
        };
        let env_values = StoreEnvValues {
            backend: Some("turso".to_string()),
            path: Some(PathBuf::from("env-path.db")),
        };
        let overrides = StoreOverrides {
            backend: Some(StoreBackendKind::Jsonl),
            path: Some(PathBuf::from("cli-path.jsonl")),
        };

        let from_cli = resolve_store_settings_from(&overrides, &env_values, &config)
            .unwrap_or_else(|error| panic!("cli settings: {error}"));
        assert_eq!(from_cli.backend, StoreBackendKind::Jsonl);
        assert_eq!(
            from_cli.path,
            Some(StorePathOrigin::CliOrEnv(PathBuf::from("cli-path.jsonl")))
        );

        let from_env =
            resolve_store_settings_from(&StoreOverrides::default(), &env_values, &config)
                .unwrap_or_else(|error| panic!("env settings: {error}"));
        assert_eq!(from_env.backend, StoreBackendKind::Turso);
        assert_eq!(
            from_env.path,
            Some(StorePathOrigin::CliOrEnv(PathBuf::from("env-path.db")))
        );

        let from_config = resolve_store_settings_from(
            &StoreOverrides::default(),
            &StoreEnvValues::default(),
            &config,
        )
        .unwrap_or_else(|error| panic!("config settings: {error}"));
        assert_eq!(from_config.backend, StoreBackendKind::Jsonl);
        assert_eq!(
            from_config.path,
            Some(StorePathOrigin::RepoRelative(PathBuf::from(
                "config-path.jsonl"
            )))
        );
    }

    #[test]
    fn store_location_resolves_default_turso_and_jsonl_paths_and_usability() {
        let base = std::env::temp_dir().join(format!(
            "trueflow_store_location_test_{}",
            uuid::Uuid::new_v4()
        ));
        let cache_only = base.join("cache_only");
        fs::create_dir_all(cache_only.join(".trueflow/cache"))
            .unwrap_or_else(|error| panic!("create cache_only: {error}"));
        assert!(!is_usable_trueflow_store_dir(&cache_only.join(".trueflow")));

        let with_turso = base.join("with_turso");
        fs::create_dir_all(with_turso.join(".trueflow/cache"))
            .unwrap_or_else(|error| panic!("create with_turso: {error}"));
        fs::write(with_turso.join(".trueflow/cache/trueflow.db"), b"")
            .unwrap_or_else(|error| panic!("create dummy db: {error}"));
        assert!(is_usable_trueflow_store_dir(&with_turso.join(".trueflow")));

        let location = StoreLocation::from_root(with_turso.clone());
        assert_eq!(
            location.turso_db_path(),
            with_turso.join(".trueflow/cache/trueflow.db")
        );
        assert_eq!(
            location.jsonl_db_path(),
            with_turso.join(".trueflow/reviews.jsonl")
        );
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn turso_store_read_only_missing_db_returns_empty_without_creating_files() {
        let root = std::env::temp_dir().join(format!(
            "trueflow_turso_readonly_empty_{}",
            uuid::Uuid::new_v4()
        ));
        fs::create_dir_all(&root).unwrap_or_else(|error| panic!("create root: {error}"));
        let store = FileStore::open_readonly_for_root_with_settings(
            root.clone(),
            &ResolvedStoreSettings {
                backend: StoreBackendKind::Turso,
                path: None,
            },
        )
        .unwrap_or_else(|error| panic!("open readonly store: {error}"));

        let history = store
            .read_history()
            .unwrap_or_else(|error| panic!("read history: {error}"));
        assert!(history.is_empty());
        assert!(!root.join(".trueflow").exists());
        assert!(!store.db_path().exists());

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn turso_store_round_trips_rich_records_and_preserves_jcs_signing_payload() {
        let root =
            std::env::temp_dir().join(format!("trueflow_turso_roundtrip_{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&root).unwrap_or_else(|error| panic!("create root: {error}"));
        let store = FileStore::for_root_with_settings(
            root.clone(),
            &ResolvedStoreSettings {
                backend: StoreBackendKind::Turso,
                path: None,
            },
        )
        .unwrap_or_else(|error| panic!("open turso store: {error}"));

        let hash_hex = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        let content_hash = BytesHash::from_bytes(b"pub fn demo() {}\n");
        let proj_hash = DeclarationProjectionHash::new(hash_hex);
        let rev = CommitId::new("1111111111111111111111111111111111111111")
            .unwrap_or_else(|error| panic!("rev: {error}"));
        let del_rev = CommitId::new("2222222222222222222222222222222222222222")
            .unwrap_or_else(|error| panic!("del rev: {error}"));

        let mut block_rec = record(
            "rec-block",
            ReviewTargetRef::Block {
                hash: TreeHash::parse(hash_hex).unwrap_or_else(|error| panic!("hash: {error}")),
            },
            "review",
            Verdict::Comment,
            100,
        );
        block_rec.note = Some("line 1\nline 2".to_string());
        block_rec.comment_scope = Some(CommentScope {
            start_line: 2,
            end_line: 5,
        });
        block_rec.comment_context = Some("fn demo()".to_string());
        block_rec.comment_anchor = Some(CommentAnchor::Diff(DiffCommentAnchor {
            revision: rev,
            path: RepoPath::new("src/lib.rs").unwrap_or_else(|error| panic!("path: {error}")),
            rows: vec![
                DiffCommentAnchorRow {
                    kind: CommentAnchorDiffLineKind::Removed,
                    old_line: Some(1),
                    new_line: None,
                },
                DiffCommentAnchorRow {
                    kind: CommentAnchorDiffLineKind::Added,
                    old_line: None,
                    new_line: Some(1),
                },
            ],
        }));
        block_rec.block_deletion = Some(BlockDeletion {
            head_revision: del_rev.clone(),
        });
        block_rec.tags = Some(vec!["security".to_string(), "urgent".to_string()]);
        block_rec.attestations = Some(vec![Attestation {
            kind: AttestationKind::Pgp,
            canonicalization: Canonicalization::JcsV1,
            signature: "-----BEGIN PGP SIGNATURE-----\nabc\n-----END PGP SIGNATURE-----"
                .to_string(),
            public_key:
                "-----BEGIN PGP PUBLIC KEY BLOCK-----\nxyz\n-----END PGP PUBLIC KEY BLOCK-----"
                    .to_string(),
        }]);

        let snapshot = ReviewedDeclarationSnapshot {
            snapshot_id: "git:11111111".to_string(),
            content_hash,
        };
        let mut decl_rec = Record::new(
            ReviewTargetRef::Declaration {
                hash: proj_hash.clone(),
            },
            ReviewCheck::declaration(),
            Verdict::Comment,
            Identity::Email {
                email: "alice@example.com".to_string(),
            },
            RepoRef::Unknown,
            BlockState::Unknown,
        );
        decl_rec.id = "rec-decl".to_string();
        decl_rec.timestamp = 100;
        decl_rec.note = Some("declaration note".to_string());
        decl_rec.declaration_locator = Some(DeclarationRecordLocator {
            path: RepoPath::new("src/api.rs").unwrap_or_else(|error| panic!("path: {error}")),
            declaration_key: DeclarationKey::new("fn:demo"),
            source_ordinal: 0,
            source_span: 0..17,
            reviewed_snapshot: snapshot.clone(),
            projection_hash: proj_hash.clone(),
        });
        decl_rec.declaration_deletion = Some(DeclarationDeletion {
            head_revision: del_rev,
        });
        decl_rec.comment_anchor = Some(CommentAnchor::Declaration(DeclarationCommentAnchor {
            reviewed_snapshot: snapshot,
            projection_hash: proj_hash,
            source_len_bytes: 17,
            ranges: vec![DeclarationAnchorRange {
                start_byte: 0,
                end_byte: 11,
                exact_text: "pub fn demo".to_string(),
            }],
        }));
        decl_rec.tags = Some(Vec::new());

        let expected_payloads = [
            block_rec
                .signing_payload()
                .unwrap_or_else(|error| panic!("block payload: {error}")),
            decl_rec
                .signing_payload()
                .unwrap_or_else(|error| panic!("decl payload: {error}")),
        ];

        store
            .append_batch(&[block_rec.clone(), decl_rec])
            .unwrap_or_else(|error| panic!("append_batch: {error}"));
        assert!(root.join(".trueflow/cache/trueflow.db").is_file());
        assert!(!root.join(".trueflow/reviews.jsonl").exists());

        let loaded = store
            .read_history()
            .unwrap_or_else(|error| panic!("read_history: {error}"));
        assert_eq!(loaded.len(), 2);
        assert_eq!(loaded[0].id, "rec-block");
        assert_eq!(loaded[1].id, "rec-decl");
        assert_eq!(
            loaded[0].tags,
            Some(vec!["security".to_string(), "urgent".to_string()])
        );
        assert_eq!(loaded[1].tags, Some(Vec::new()));
        assert_eq!(
            loaded[0]
                .signing_payload()
                .unwrap_or_else(|error| panic!("loaded block payload: {error}")),
            expected_payloads[0]
        );
        assert_eq!(
            loaded[1]
                .signing_payload()
                .unwrap_or_else(|error| panic!("loaded decl payload: {error}")),
            expected_payloads[1]
        );
        assert_eq!(loaded[0].attestations, block_rec.attestations);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn turso_store_append_batch_rolls_back_on_duplicate_id() {
        let root = std::env::temp_dir().join(format!(
            "trueflow_turso_batch_atomicity_{}",
            uuid::Uuid::new_v4()
        ));
        fs::create_dir_all(&root).unwrap_or_else(|error| panic!("create root: {error}"));
        let store = FileStore::for_root_with_settings(
            root.clone(),
            &ResolvedStoreSettings {
                backend: StoreBackendKind::Turso,
                path: None,
            },
        )
        .unwrap_or_else(|error| panic!("open turso store: {error}"));

        let first = record(
            "dup-id",
            ReviewTargetRef::Block {
                hash: TreeHash::new("h1"),
            },
            "review",
            Verdict::Approved,
            10,
        );
        let second = record(
            "dup-id",
            ReviewTargetRef::Block {
                hash: TreeHash::new("h2"),
            },
            "review",
            Verdict::Rejected,
            11,
        );

        let err = store.append_batch(&[first, second]).unwrap_err();
        let full_err = format!("{err:#}").to_ascii_lowercase();
        assert!(
            full_err.contains("unique") || full_err.contains("constraint"),
            "expected unique constraint error, got: {err:#}"
        );
        assert!(
            store
                .read_history()
                .unwrap_or_else(|error| panic!("read history: {error}"))
                .is_empty(),
            "failed batch must roll back cleanly"
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn turso_store_rewrite_increments_fingerprint_and_supports_concurrent_threads() {
        let root = std::env::temp_dir().join(format!(
            "trueflow_turso_concurrency_{}",
            uuid::Uuid::new_v4()
        ));
        fs::create_dir_all(&root).unwrap_or_else(|error| panic!("create root: {error}"));
        let settings = ResolvedStoreSettings {
            backend: StoreBackendKind::Turso,
            path: None,
        };
        let store = FileStore::for_root_with_settings(root.clone(), &settings)
            .unwrap_or_else(|error| panic!("open turso store: {error}"));

        let fp0 = store
            .review_database_fingerprint()
            .unwrap_or_else(|error| panic!("fp0: {error}"));
        std::thread::scope(|scope| {
            for worker in 0..4_u32 {
                let root = root.clone();
                let settings = settings.clone();
                scope.spawn(move || {
                    let thread_store = FileStore::for_root_with_settings(root, &settings)
                        .unwrap_or_else(|error| panic!("thread store: {error}"));

                    for item in 0..5_u32 {
                        let rec = record(
                            &format!("w{worker}-{item}"),
                            ReviewTargetRef::Block {
                                hash: TreeHash::new(format!("hash-{worker}-{item}")),
                            },
                            "review",
                            Verdict::Approved,
                            i64::from(worker * 10 + item),
                        );
                        thread_store
                            .append(&rec)
                            .unwrap_or_else(|error| panic!("thread append: {error}"));
                    }
                });
            }
        });

        let history = store
            .read_history()
            .unwrap_or_else(|error| panic!("read history: {error}"));
        assert_eq!(history.len(), 20);
        let fp1 = store
            .review_database_fingerprint()
            .unwrap_or_else(|error| panic!("fp1: {error}"));
        assert_ne!(fp0, fp1);

        let kept = store
            .rewrite_history_with(|records| {
                let next: Vec<_> = records
                    .into_iter()
                    .filter(|rec| rec.id.starts_with("w0-"))
                    .collect();
                let count = next.len();
                Ok((Some(next), count))
            })
            .unwrap_or_else(|error| panic!("rewrite: {error}"));
        assert_eq!(kept, 5);
        assert_eq!(
            store
                .read_history()
                .unwrap_or_else(|error| panic!("read after rewrite: {error}"))
                .len(),
            5
        );
        let fp2 = store
            .review_database_fingerprint()
            .unwrap_or_else(|error| panic!("fp2: {error}"));
        assert_ne!(fp1, fp2);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn turso_store_fails_closed_on_corrupted_file_and_unknown_schema_version() {
        let root =
            std::env::temp_dir().join(format!("trueflow_turso_corrupt_{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(root.join(".trueflow/cache"))
            .unwrap_or_else(|error| panic!("create cache dir: {error}"));
        let settings = ResolvedStoreSettings {
            backend: StoreBackendKind::Turso,
            path: None,
        };
        let store = FileStore::for_root_with_settings(root.clone(), &settings)
            .unwrap_or_else(|error| panic!("open store: {error}"));
        fs::write(store.db_path(), b"definitely not a sqlite database file")
            .unwrap_or_else(|error| panic!("write corrupt bytes: {error}"));

        assert!(
            store.read_history().is_err(),
            "corrupted database bytes must fail closed"
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn turso_store_fails_closed_on_incompatible_schema_and_tampered_row() {
        let root = std::env::temp_dir().join(format!(
            "trueflow_turso_schema_and_row_tamper_{}",
            uuid::Uuid::new_v4()
        ));
        fs::create_dir_all(&root).unwrap_or_else(|error| panic!("create root: {error}"));
        let settings = ResolvedStoreSettings {
            backend: StoreBackendKind::Turso,
            path: None,
        };
        let store = FileStore::for_root_with_settings(root.clone(), &settings)
            .unwrap_or_else(|error| panic!("open store: {error}"));
        store
            .append(&record(
                "r1",
                ReviewTargetRef::Block {
                    hash: TreeHash::new("h1"),
                },
                "review",
                Verdict::Approved,
                10,
            ))
            .unwrap_or_else(|error| panic!("append: {error}"));

        let backend = store
            .turso_backend()
            .unwrap_or_else(|| panic!("expected turso backend"));
        backend
            .with_write(|conn| async move {
                conn.execute(
                    "UPDATE review_records SET comment_scope_start_line = 3 WHERE id = 'r1'",
                    (),
                )
                .await?;

                Ok(())
            })
            .unwrap_or_else(|error| panic!("tamper row: {error}"));
        let row_err = store.read_history().unwrap_err();
        assert!(
            row_err.to_string().contains("malformed record at seq"),
            "unexpected row tamper error: {row_err:#}"
        );

        backend
            .with_write(|conn| async move {
                conn.execute(
                    "UPDATE review_records SET comment_scope_start_line = NULL WHERE id = 'r1'",
                    (),
                )
                .await?;
                conn.execute(
                    "UPDATE schema_meta SET value = '99' WHERE key = 'schema_version'",
                    (),
                )
                .await?;

                Ok(())
            })
            .unwrap_or_else(|error| panic!("bump schema version: {error}"));
        let schema_err = store.read_history().unwrap_err();
        assert!(
            schema_err
                .to_string()
                .contains("unsupported TursoDB schema version 99"),
            "unexpected schema error: {schema_err:#}"
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn turso_store_query_log_filters_and_escapes_path_boundaries() {
        let root =
            std::env::temp_dir().join(format!("trueflow_turso_log_query_{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&root).unwrap_or_else(|error| panic!("create root: {error}"));
        let store = FileStore::for_root_with_settings(
            root.clone(),
            &ResolvedStoreSettings {
                backend: StoreBackendKind::Turso,
                path: None,
            },
        )
        .unwrap_or_else(|error| panic!("open store: {error}"));

        let mut r1 = record(
            "r1",
            ReviewTargetRef::Block {
                hash: TreeHash::new("h1"),
            },
            "review",
            Verdict::Approved,
            10,
        );
        r1.path_hint =
            Some(RepoPath::new("src_a/lib.rs").unwrap_or_else(|error| panic!("path: {error}")));
        let mut r2 = record(
            "r2",
            ReviewTargetRef::Block {
                hash: TreeHash::new("h2"),
            },
            "security",
            Verdict::Comment,
            10,
        );
        r2.path_hint =
            Some(RepoPath::new("src_a/sub/mod.rs").unwrap_or_else(|error| panic!("path: {error}")));
        r2.note = Some("check".to_string());
        let mut r3 = record(
            "r3",
            ReviewTargetRef::Block {
                hash: TreeHash::new("h3"),
            },
            "security",
            Verdict::Comment,
            10,
        );
        r3.path_hint =
            Some(RepoPath::new("srcXa/lib.rs").unwrap_or_else(|error| panic!("path: {error}")));
        r3.note = Some("wildcard underscore must not match X".to_string());
        let mut r4 = record(
            "r4",
            ReviewTargetRef::Block {
                hash: TreeHash::new("h4"),
            },
            "security",
            Verdict::Comment,
            11,
        );
        r4.path_hint = Some(
            RepoPath::new("src_a_extra/lib.rs").unwrap_or_else(|error| panic!("path: {error}")),
        );
        r4.note = Some("segment boundary".to_string());

        store
            .append_batch(&[r1, r2, r3, r4])
            .unwrap_or_else(|error| panic!("append_batch: {error}"));

        let src_a = RepoPath::new("src_a").unwrap_or_else(|error| panic!("path: {error}"));
        let (rows, total) = store
            .query_log_filtered(&[], &[], Some(&src_a), Some(1))
            .unwrap_or_else(|error| panic!("query_log_filtered: {error}"))
            .unwrap_or_else(|| panic!("expected turso query result"));
        assert_eq!(
            total, 2,
            "must match only src_a/*, not srcXa/* or src_a_extra/*"
        );
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].id, "r2", "equal timestamp tie-breaks by latest seq");

        let (sec_rows, sec_total) = store
            .query_log_filtered(
                &[Verdict::Comment],
                &[ReviewCheck::new("security").unwrap_or_else(|error| panic!("check: {error}"))],
                Some(&src_a),
                None,
            )
            .unwrap_or_else(|error| panic!("query_log_filtered: {error}"))
            .unwrap_or_else(|| panic!("expected turso query result"));
        assert_eq!(sec_total, 1);
        assert_eq!(sec_rows[0].id, "r2");

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn turso_log_path_filter_is_byte_exact_and_matches_jsonl() {
        use crate::commands::log::{LogLimit, LogQuery, select_log_records};

        let root =
            std::env::temp_dir().join(format!("trueflow_log_path_parity_{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&root).unwrap_or_else(|error| panic!("create root: {error}"));
        let open = |backend| {
            FileStore::for_root_with_settings(
                root.clone(),
                &ResolvedStoreSettings {
                    backend,
                    path: None,
                },
            )
            .unwrap_or_else(|error| panic!("open store: {error}"))
        };
        let turso = open(StoreBackendKind::Turso);
        let jsonl = open(StoreBackendKind::Jsonl);

        let records: Vec<Record> = [
            ("exact", "src"),
            ("lower", "src/a.rs"),
            ("upper", "SRC/b.rs"),
            ("sibling", "src_a/x.rs"),
            ("accent", "dé/ü.rs"),
            ("accent_upper", "DÉ/ü.rs"),
        ]
        .into_iter()
        .enumerate()
        .map(|(index, (id, path))| {
            let mut r = record(
                id,
                ReviewTargetRef::Block {
                    hash: TreeHash::new(format!("h{index}")),
                },
                "review",
                Verdict::Approved,
                i64::try_from(index).unwrap_or_else(|error| panic!("index: {error}")),
            );
            r.path_hint = Some(RepoPath::new(path).unwrap_or_else(|error| panic!("path: {error}")));
            r
        })
        .collect();
        turso
            .append_batch(&records)
            .unwrap_or_else(|error| panic!("turso append_batch: {error}"));
        jsonl
            .append_batch(&records)
            .unwrap_or_else(|error| panic!("jsonl append_batch: {error}"));
        let jsonl_history = jsonl
            .read_history()
            .unwrap_or_else(|error| panic!("jsonl read_history: {error}"));

        let turso_ids = |filter: &RepoPath| -> Vec<String> {
            let (rows, total) = turso
                .query_log_filtered(&[], &[], Some(filter), None)
                .unwrap_or_else(|error| panic!("query_log_filtered: {error}"))
                .unwrap_or_else(|| panic!("expected turso query result"));
            assert_eq!(total, rows.len());
            rows.into_iter().map(|r| r.id).collect()
        };

        let src = RepoPath::new("src").unwrap_or_else(|error| panic!("path: {error}"));
        assert_eq!(
            turso_ids(&src),
            vec!["lower", "exact"],
            "`src` must not match `SRC/` or `src_a/`"
        );

        for filter in [
            "src",
            "SRC",
            "src_a",
            "sr",
            "src/a.rs",
            "dé",
            "DÉ",
            "dé/ü.rs",
        ] {
            let filter = RepoPath::new(filter).unwrap_or_else(|error| panic!("path: {error}"));
            assert!(
                jsonl
                    .query_log_filtered(&[], &[], Some(&filter), None)
                    .unwrap_or_else(|error| panic!("jsonl query_log_filtered: {error}"))
                    .is_none(),
                "jsonl backend has no SQL log path"
            );
            let selection = select_log_records(
                &jsonl_history,
                &LogQuery {
                    verdicts: Vec::new(),
                    checks: Vec::new(),
                    path: Some(filter.clone()),
                    limit: Some(LogLimit::All),
                },
            );
            let jsonl_ids: Vec<String> = selection.records.iter().map(|r| r.id.clone()).collect();
            assert_eq!(
                turso_ids(&filter),
                jsonl_ids,
                "backends disagree for filter `{}`",
                filter.as_str()
            );
        }

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn file_store_respects_jsonl_backend_selection() {
        let root =
            std::env::temp_dir().join(format!("trueflow_jsonl_adapter_{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&root).unwrap_or_else(|error| panic!("create root: {error}"));
        let store = FileStore::for_root_with_settings(
            root.clone(),
            &ResolvedStoreSettings {
                backend: StoreBackendKind::Jsonl,
                path: None,
            },
        )
        .unwrap_or_else(|error| panic!("open jsonl store: {error}"));
        assert_eq!(store.backend_kind(), StoreBackendKind::Jsonl);
        assert_eq!(store.db_path(), root.join(".trueflow/reviews.jsonl"));

        store
            .append(&record(
                "j1",
                ReviewTargetRef::Block {
                    hash: TreeHash::new("h1"),
                },
                "review",
                Verdict::Approved,
                42,
            ))
            .unwrap_or_else(|error| panic!("append jsonl: {error}"));
        assert!(root.join(".trueflow/reviews.jsonl").is_file());
        assert!(!root.join(".trueflow/cache/trueflow.db").exists());
        assert_eq!(
            store
                .read_history()
                .unwrap_or_else(|error| panic!("read jsonl: {error}"))
                .len(),
            1
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn turso_existing_reads_run_concurrently_without_exclusive_lock_serialization() {
        use std::sync::mpsc;
        use std::time::Duration;

        let root = std::env::temp_dir().join(format!(
            "trueflow_turso_shared_reads_{}",
            uuid::Uuid::new_v4()
        ));
        fs::create_dir_all(&root).unwrap_or_else(|error| panic!("create root: {error}"));
        let store = FileStore::for_root_with_settings(
            root.clone(),
            &ResolvedStoreSettings {
                backend: StoreBackendKind::Turso,
                path: None,
            },
        )
        .unwrap_or_else(|error| panic!("open turso store: {error}"));
        store
            .append(&record(
                "r1",
                ReviewTargetRef::Block {
                    hash: TreeHash::new("h1"),
                },
                "review",
                Verdict::Approved,
                10,
            ))
            .unwrap_or_else(|error| panic!("append seed: {error}"));

        let backend = store
            .turso_backend()
            .cloned()
            .unwrap_or_else(|| panic!("expected turso backend"));
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();

        std::thread::scope(|scope| {
            let reader_a = {
                let backend = backend.clone();

                scope.spawn(move || {
                    backend
                        .with_existing_read(move |conn| async move {
                            let _ = entered_tx.send(());
                            let released = release_rx.recv_timeout(Duration::from_secs(2)).is_ok();
                            let records = crate::store::turso::read_all_records_conn(conn).await?;
                            Ok((released, records.len()))
                        })
                        .unwrap_or_else(|error| panic!("reader_a failed: {error}"))
                        .unwrap_or_else(|| panic!("reader_a expected existing db"))
                })
            };

            entered_rx
                .recv_timeout(Duration::from_secs(2))
                .unwrap_or_else(|error| panic!("reader_a did not enter read lock: {error}"));

            // Second concurrent read must proceed while reader_a still holds
            // the shared lock.
            let reader_b_records = backend
                .read_history()
                .unwrap_or_else(|error| panic!("reader_b failed: {error}"));
            assert_eq!(reader_b_records.len(), 1);
            let _ = release_tx.send(());

            let (released_before_timeout, reader_a_count) = reader_a
                .join()
                .unwrap_or_else(|panic| panic!("reader_a panicked: {panic:?}"));
            assert!(
                released_before_timeout,
                "concurrent reader_b blocked until reader_a timed out instead of sharing the read lock"
            );
            assert_eq!(reader_a_count, 1);
        });

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn block_on_turso_parks_instead_of_busy_spinning() {
        use std::future::Future;
        use std::pin::Pin;
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        use std::task::{Context, Poll};
        use std::time::Duration;

        struct DelayedFuture {
            ready: Arc<AtomicBool>,
            polls: Arc<AtomicUsize>,
            spawned: bool,
        }

        impl Future for DelayedFuture {
            type Output = u32;

            fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
                self.polls.fetch_add(1, Ordering::SeqCst);

                if self.ready.load(Ordering::Acquire) {
                    return Poll::Ready(42);
                }

                if !self.spawned {
                    self.spawned = true;
                    let ready = Arc::clone(&self.ready);
                    let waker = cx.waker().clone();
                    std::thread::spawn(move || {
                        std::thread::sleep(Duration::from_millis(25));
                        ready.store(true, Ordering::Release);
                        waker.wake();
                    });
                }

                Poll::Pending
            }
        }

        let polls = Arc::new(AtomicUsize::new(0));
        let value = crate::store::turso::block_on_turso(DelayedFuture {
            ready: Arc::new(AtomicBool::new(false)),
            polls: Arc::clone(&polls),
            spawned: false,
        });
        assert_eq!(value, 42);
        let total_polls = polls.load(Ordering::SeqCst);
        assert!(
            total_polls <= 3,
            "block_on_turso busy-spun {total_polls} times instead of parking"
        );
    }
}
