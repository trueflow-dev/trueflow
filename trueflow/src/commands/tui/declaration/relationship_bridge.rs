use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, SyncSender, TrySendError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::analysis::Language;
use anyhow::{Context, Result, anyhow, ensure};
use async_lsp::lsp_types::{CallHierarchyItem, Position, Range, Url};

use crate::declaration::relationships::{
    CallHierarchyBundle, DocumentHash, DocumentSnapshot, LspServerProfile, PositionEncoding,
    ProjectedDocument, ProviderCallHierarchyState, ProviderError, ProviderKillSwitch,
    RelationshipBackend, RelationshipEdge, RelationshipKind, RelationshipLocation,
    RelationshipMethod, RelationshipOutcome, RelationshipProjectionIndex, RelationshipProvenance,
    RelationshipProvider, RelationshipRequestKey, RelationshipResult, RelationshipScope,
    RelationshipTarget, SourceGeneration, WorkspaceTrust, declaration_name_start,
    execute_relationship_plan, lsp_position_for_byte_offset, plan_used_by, plan_uses_types,
    reconcile_relationship_execution,
};
use crate::declaration::snapshot::SnapshotId;
use crate::declaration::{DeclarationId, DeclarationNode, TypeUseRole, project_source};

use super::{
    DeclarationAppRuntime, PreparedDeclarationLaunch, PreparedDeclarationTarget, Relationship,
    RelationshipDestination, RelationshipGroup, RelationshipState,
};

const WORK_QUEUE_DEPTH: usize = 16;
const RESULT_QUEUE_DEPTH: usize = 16;
const BACKGROUND_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Debug, Clone)]
pub struct DeclarationRelationshipDocument {
    pub snapshot_id: String,
    pub path: String,
    pub uri: Url,
    pub version: i32,
    pub exact_source: String,
}

#[derive(Debug, Clone)]
pub struct DeclarationRelationshipRequest {
    pub workspace_root: PathBuf,
    pub key: RelationshipRequestKey,
    pub snapshot_id: SnapshotId,
    pub document: DeclarationRelationshipDocument,
    pub target: PreparedDeclarationTarget,
    companions: Vec<PreparedProviderDocument>,
    session_generation: SessionGeneration,
    projection: RelationshipProjectionIndex,
}

#[derive(Debug, Clone)]
struct PreparedProviderDocument {
    uri: Url,
    version: i32,
    language: Language,
    document_hash: DocumentHash,
    exact_source: String,
}

#[derive(Debug, Clone)]
pub struct DeclarationRelationshipResults {
    pub snapshot_id: SnapshotId,
    pub call_hierarchy: ProviderCallHierarchyState,
    pub uses_types: RelationshipResult,
    pub used_by: RelationshipResult,
}

pub trait DeclarationRelationshipProvider {
    fn request(
        &mut self,
        request: DeclarationRelationshipRequest,
    ) -> std::result::Result<(), ProviderError>;

    fn poll(&mut self) -> Option<DeclarationRelationshipResults>;

    fn shutdown(&mut self) -> std::result::Result<(), ProviderError>;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RelationshipUpdate {
    declaration_id: DeclarationId,
    declaration_key: crate::declaration::DeclarationKey,
    snapshot_id: SnapshotId,
    source_generation: SourceGeneration,
    state: RelationshipState,
}

impl RelationshipUpdate {
    pub fn declaration_id(&self) -> &DeclarationId {
        &self.declaration_id
    }

    pub const fn source_generation(&self) -> SourceGeneration {
        self.source_generation
    }

    pub const fn state(&self) -> &RelationshipState {
        &self.state
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct CatalogGeneration {
    snapshot_id: SnapshotId,
    document_hash: DocumentHash,
}

#[derive(Debug, Clone)]
enum ExactSynchronization {
    Supported,
    Unavailable(String),
}

#[derive(Debug, Clone)]
struct CatalogEntry {
    target: PreparedDeclarationTarget,
    document: DeclarationRelationshipDocument,
    language: Language,
    generation: CatalogGeneration,
    synchronization: ExactSynchronization,
    selection_ranges: Vec<Range>,
}

pub struct RelationshipBridge<P> {
    provider: P,
    workspace_root: PathBuf,
    trust: WorkspaceTrust,
    configured_profile: Option<LspServerProfile>,
    catalog: HashMap<DeclarationId, CatalogEntry>,
    documents: Vec<PreparedProviderDocument>,
    projection: RelationshipProjectionIndex,
    current: HashMap<DeclarationId, RelationshipRequestKey>,
    current_snapshots: HashMap<DeclarationId, SnapshotId>,
    latest_generations: HashMap<DeclarationId, SourceGeneration>,
    issued: HashMap<RelationshipRequestKey, SnapshotId>,
    next_generation: u64,
    closed: bool,
}

impl<P: DeclarationRelationshipProvider> RelationshipBridge<P> {
    pub fn new(
        prepared: &PreparedDeclarationLaunch,
        workspace_root: &Path,
        trust: WorkspaceTrust,
        configured_profile: Option<LspServerProfile>,
        provider: P,
    ) -> Result<Self> {
        let uri_root = workspace_root.canonicalize().with_context(|| {
            format!(
                "cannot resolve relationship workspace {}",
                workspace_root.display()
            )
        })?;
        let mut projected = BTreeMap::new();
        let mut documents = Vec::new();

        for target in prepared.targets() {
            let path = target.display_path.as_str();
            let key = (path.to_owned(), target.snapshot.id.as_str().to_owned());

            if projected.contains_key(&key) {
                continue;
            }

            let absolute = uri_root.join(path);
            let uri = Url::from_file_path(&absolute)
                .map_err(|()| anyhow!("cannot create an LSP URI for {}", absolute.display()))?;
            let source = target.snapshot.source().to_owned();
            let document_hash = DocumentHash::from_bytes(source.as_bytes());
            let facts = project_source(&target.snapshot.path, target.snapshot.language, &source)
                .with_context(|| format!("cannot project exact relationship source for {path}"))?;
            projected.insert(
                key,
                ProjectedDocument::new(uri.clone(), source.clone(), facts),
            );
            documents.push(PreparedProviderDocument {
                uri,
                version: 1,
                language: target.snapshot.language,
                document_hash,
                exact_source: source,
            });
        }

        let projection = RelationshipProjectionIndex::new(
            RelationshipScope::ProjectedSubset,
            projected.into_values(),
        );

        let mut catalog = HashMap::with_capacity(prepared.targets().len());

        for target in prepared.targets() {
            let absolute = uri_root.join(target.display_path.as_str());
            let uri = Url::from_file_path(&absolute)
                .map_err(|()| anyhow!("cannot create an LSP URI for {}", absolute.display()))?;
            let exact_source = target.snapshot.source().to_owned();
            let document_hash = DocumentHash::from_bytes(exact_source.as_bytes());
            let generation = CatalogGeneration {
                snapshot_id: target.snapshot.id.clone(),
                document_hash: document_hash.clone(),
            };
            let (synchronization, selection_ranges) =
                match selection_ranges(&exact_source, &target.declaration) {
                    Ok(ranges) => (
                        exact_synchronization(&absolute, &uri, &exact_source, &documents),
                        ranges,
                    ),
                    // Without a name anchor no request can be issued and no
                    // provider item can match this entry, so it stays
                    // Unavailable instead of failing the whole launch.
                    Err(error) => (
                        ExactSynchronization::Unavailable(error.to_string()),
                        Vec::new(),
                    ),
                };

            catalog.insert(
                target.declaration.id.clone(),
                CatalogEntry {
                    target: target.clone(),
                    document: DeclarationRelationshipDocument {
                        snapshot_id: target.snapshot.id.as_str().to_owned(),
                        path: target.display_path.as_str().to_owned(),
                        uri,
                        version: 1,
                        exact_source,
                    },
                    language: target.snapshot.language,
                    generation,
                    synchronization,
                    selection_ranges,
                },
            );
        }

        Ok(Self {
            provider,
            workspace_root: workspace_root.to_path_buf(),
            trust,
            configured_profile,
            catalog,
            documents,
            projection,
            current: HashMap::new(),
            current_snapshots: HashMap::new(),
            issued: HashMap::new(),
            latest_generations: HashMap::new(),
            next_generation: 1,
            closed: false,
        })
    }

    pub fn request(&mut self, declaration_id: &DeclarationId) -> Result<RelationshipUpdate> {
        ensure!(!self.closed, "relationship bridge is shut down");
        let entry = self
            .catalog
            .get(declaration_id)
            .with_context(|| format!("unknown prepared declaration {}", declaration_id.as_str()))?
            .clone();
        let generation = SourceGeneration::new(self.next_generation);
        self.next_generation = self
            .next_generation
            .checked_add(1)
            .context("relationship source generation exhausted")?;
        self.latest_generations
            .insert(declaration_id.clone(), generation);

        let unavailable = |reason: String| RelationshipUpdate {
            declaration_id: entry.target.declaration.id.clone(),
            declaration_key: entry.target.declaration.key.clone(),
            snapshot_id: entry.target.snapshot.id.clone(),
            source_generation: generation,
            state: RelationshipState::Unavailable { reason },
        };

        if self.trust != WorkspaceTrust::TrustedForInvocation {
            return Ok(unavailable(
                "workspace is not trusted; pass --trust-lsp-workspace for semantic relationships"
                    .to_owned(),
            ));
        }

        let Some(profile) = self.configured_profile else {
            return Ok(unavailable(
                "a fixed LSP server profile is not configured for this language".to_owned(),
            ));
        };

        if LspServerProfile::for_language(entry.language) != Some(profile) {
            return Ok(unavailable(format!(
                "the configured LSP profile does not support {:?}",
                entry.language
            )));
        }

        if let ExactSynchronization::Unavailable(reason) = &entry.synchronization {
            return Ok(unavailable(reason.clone()));
        }

        let key = RelationshipRequestKey {
            source_generation: generation,
            server_profile: profile,
            declaration_id: entry.target.declaration.id.clone(),
            declaration_key: entry.target.declaration.key.clone(),
            document_uri: entry.document.uri.clone(),
            document_version: entry.document.version,
            document_hash: entry.generation.document_hash.clone(),
        };
        let request = DeclarationRelationshipRequest {
            workspace_root: self.workspace_root.clone(),
            key: key.clone(),
            snapshot_id: entry.target.snapshot.id.clone(),
            document: entry.document.clone(),
            target: entry.target.clone(),
            companions: companion_documents_for(&entry, &self.documents),
            session_generation: session_generation_for(&entry, &self.documents),
            projection: self.projection.clone(),
        };

        if let Err(error) = self.provider.request(request) {
            return Ok(unavailable(error.to_string()));
        }

        self.current.insert(declaration_id.clone(), key.clone());
        self.current_snapshots
            .insert(declaration_id.clone(), entry.target.snapshot.id.clone());
        self.issued.insert(key, entry.target.snapshot.id.clone());

        Ok(RelationshipUpdate {
            declaration_id: entry.target.declaration.id,
            declaration_key: entry.target.declaration.key,
            snapshot_id: entry.target.snapshot.id,
            source_generation: generation,
            state: RelationshipState::Checking,
        })
    }

    pub fn poll(&mut self) -> Option<RelationshipUpdate> {
        if self.closed {
            return None;
        }

        while let Some(results) = self.provider.poll() {
            let received = result_key(&results.call_hierarchy).clone();

            if results.uses_types.key != received || results.used_by.key != received {
                return None;
            }

            let issued_snapshot = self.issued.get(&received)?;

            if issued_snapshot != &results.snapshot_id {
                return None;
            }

            let is_current = self.current.get(&received.declaration_id) == Some(&received)
                && self.current_snapshots.get(&received.declaration_id)
                    == Some(&results.snapshot_id);

            if !is_current {
                self.issued.remove(&received);
                continue;
            }

            let entry = self.catalog.get(&received.declaration_id)?;

            if entry.target.declaration.key != received.declaration_key
                || entry.generation.snapshot_id != results.snapshot_id
                || entry.generation.document_hash != received.document_hash
            {
                return None;
            }

            let state = normalize_results(&results, &self.catalog, &received);
            self.issued.remove(&received);
            self.current.remove(&received.declaration_id);
            self.current_snapshots.remove(&received.declaration_id);
            return Some(RelationshipUpdate {
                declaration_id: received.declaration_id.clone(),
                declaration_key: received.declaration_key.clone(),
                snapshot_id: results.snapshot_id,
                source_generation: received.source_generation,
                state,
            });
        }

        None
    }

    pub fn apply<A>(
        &mut self,
        runtime: &mut DeclarationAppRuntime<A>,
        update: RelationshipUpdate,
    ) -> Result<bool> {
        if self.closed || runtime.controller().is_none() {
            return Ok(false);
        }

        let Some(latest_generation) = self.latest_generations.get(&update.declaration_id) else {
            return Ok(false);
        };

        let Some(entry) = self.catalog.get(&update.declaration_id) else {
            return Ok(false);
        };

        if *latest_generation != update.source_generation
            || entry.target.declaration.key != update.declaration_key
            || entry.target.snapshot.id != update.snapshot_id
        {
            return Ok(false);
        }

        runtime.apply_relationship_state(update.declaration_id.as_str(), update.state)?;
        Ok(true)
    }

    pub fn shutdown(&mut self) -> std::result::Result<(), ProviderError> {
        if self.closed {
            return Ok(());
        }

        self.closed = true;
        self.current.clear();
        self.current_snapshots.clear();
        self.issued.clear();
        self.latest_generations.clear();
        self.provider.shutdown()
    }
}

pub(crate) struct ProductionRelationshipCoordinator {
    bridges: Vec<RelationshipBridge<BackgroundRelationshipProvider>>,
    declaration_bridges: HashMap<DeclarationId, usize>,
}

impl ProductionRelationshipCoordinator {
    pub(crate) fn new(
        prepared: &PreparedDeclarationLaunch,
        workspace_root: &Path,
        trust: WorkspaceTrust,
    ) -> Result<Self> {
        let mut profiles = Vec::new();

        for target in prepared.targets() {
            let profile = LspServerProfile::for_language(target.snapshot.language);

            if !profiles.contains(&profile) {
                profiles.push(profile);
            }
        }

        let mut bridges = Vec::with_capacity(profiles.len());

        for profile in &profiles {
            bridges.push(RelationshipBridge::new(
                prepared,
                workspace_root,
                trust,
                *profile,
                BackgroundRelationshipProvider::new()?,
            )?);
        }

        let declaration_bridges = prepared
            .targets()
            .iter()
            .map(|target| {
                let profile = LspServerProfile::for_language(target.snapshot.language);
                let index = profiles
                    .iter()
                    .position(|candidate| *candidate == profile)
                    .with_context(|| {
                        format!(
                            "no relationship bridge was prepared for server profile {profile:?}"
                        )
                    })?;

                Ok((target.declaration.id.clone(), index))
            })
            .collect::<Result<_>>()?;

        Ok(Self {
            bridges,
            declaration_bridges,
        })
    }

    pub(crate) fn request(&mut self, declaration_id: &DeclarationId) -> Result<RelationshipUpdate> {
        let index = *self
            .declaration_bridges
            .get(declaration_id)
            .with_context(|| format!("unknown prepared declaration {}", declaration_id.as_str()))?;

        self.bridges[index].request(declaration_id)
    }

    pub(crate) fn poll(&mut self) -> Option<RelationshipUpdate> {
        self.bridges.iter_mut().find_map(RelationshipBridge::poll)
    }

    pub(crate) fn apply<A>(
        &mut self,
        runtime: &mut DeclarationAppRuntime<A>,
        update: RelationshipUpdate,
    ) -> Result<bool> {
        let Some(index) = self
            .declaration_bridges
            .get(update.declaration_id())
            .copied()
        else {
            return Ok(false);
        };

        self.bridges[index].apply(runtime, update)
    }

    pub(crate) fn shutdown(&mut self) {
        for bridge in &mut self.bridges {
            if let Err(error) = bridge.shutdown() {
                eprintln!("relationship bridge shutdown failed: {error}");
            }
        }
    }
}

impl Drop for ProductionRelationshipCoordinator {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn exact_synchronization(
    absolute: &Path,
    uri: &Url,
    exact_source: &str,
    documents: &[PreparedProviderDocument],
) -> ExactSynchronization {
    let live_bytes = match fs::read(absolute) {
        Ok(bytes) => bytes,
        Err(error) => {
            return ExactSynchronization::Unavailable(format!(
                "cannot verify the live workspace generation for {}: {error}",
                absolute.display()
            ));
        }
    };

    if live_bytes == exact_source.as_bytes() {
        return ExactSynchronization::Supported;
    }

    let live_hash = DocumentHash::from_bytes(&live_bytes);

    if documents
        .iter()
        .any(|document| document.uri == *uri && document.document_hash == live_hash)
    {
        ExactSynchronization::Supported
    } else {
        ExactSynchronization::Unavailable(format!(
            "the live workspace bytes for {} do not match any captured snapshot generation; exact semantic synchronization is unavailable",
            absolute.display()
        ))
    }
}

fn selection_ranges(exact_source: &str, declaration: &DeclarationNode) -> Result<Vec<Range>> {
    let name_start = declaration_name_start(exact_source, declaration)?;
    let name_end = name_start + declaration.name.len();
    let mut ranges = Vec::with_capacity(2);

    for encoding in [PositionEncoding::Utf8, PositionEncoding::Utf16] {
        let range = Range::new(
            lsp_position_for_byte_offset(exact_source, name_start, encoding)?,
            lsp_position_for_byte_offset(exact_source, name_end, encoding)?,
        );

        if !ranges.contains(&range) {
            ranges.push(range);
        }
    }

    Ok(ranges)
}

/// Which language-server session may serve a request. A session holds one
/// version (document hash) of each URI, so a target whose URI was also
/// captured with different content needs a session pinned to its own
/// version; every other target shares one session.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum SessionGeneration {
    Shared,
    Exact(DocumentHash),
}

fn session_generation_for(
    entry: &CatalogEntry,
    documents: &[PreparedProviderDocument],
) -> SessionGeneration {
    let conflicting = documents.iter().any(|document| {
        document.uri == entry.document.uri
            && document.document_hash != entry.generation.document_hash
    });

    if conflicting {
        SessionGeneration::Exact(entry.generation.document_hash.clone())
    } else {
        SessionGeneration::Shared
    }
}

/// Captured documents of other URIs that a session can hold alongside the
/// target. A URI captured with conflicting bytes is left to the server's own
/// view.
fn companion_documents_for(
    entry: &CatalogEntry,
    documents: &[PreparedProviderDocument],
) -> Vec<PreparedProviderDocument> {
    let mut selected: Vec<PreparedProviderDocument> = Vec::new();

    for document in documents {
        if document.uri == entry.document.uri
            || selected
                .iter()
                .any(|candidate| candidate.uri == document.uri)
        {
            continue;
        }

        let conflicting = documents.iter().any(|candidate| {
            candidate.uri == document.uri && candidate.document_hash != document.document_hash
        });

        if !conflicting {
            selected.push(document.clone());
        }
    }

    selected
}

fn result_key(state: &ProviderCallHierarchyState) -> &RelationshipRequestKey {
    match state {
        ProviderCallHierarchyState::Ready(bundle)
        | ProviderCallHierarchyState::Partial { bundle, .. } => &bundle.key,
        ProviderCallHierarchyState::Unsupported { key, .. }
        | ProviderCallHierarchyState::Failed { key, .. } => key,
        ProviderCallHierarchyState::Stale { received, .. } => received,
    }
}

fn normalize_results(
    results: &DeclarationRelationshipResults,
    catalog: &HashMap<DeclarationId, CatalogEntry>,
    expected: &RelationshipRequestKey,
) -> RelationshipState {
    let mut grouped: BTreeMap<u8, Vec<Relationship>> = BTreeMap::new();
    let mut diagnostics = Vec::new();
    let mut unsupported = Vec::new();
    let mut failures = Vec::new();

    match &results.call_hierarchy {
        ProviderCallHierarchyState::Ready(bundle) => {
            collect_calls(bundle, catalog, expected, &mut grouped);
        }
        ProviderCallHierarchyState::Partial {
            bundle,
            diagnostics: partial,
        } => {
            collect_calls(bundle, catalog, expected, &mut grouped);
            diagnostics.extend(partial.iter().cloned());
        }
        ProviderCallHierarchyState::Unsupported { capability, .. } => {
            unsupported.push(format!("{capability:?}"));
        }
        ProviderCallHierarchyState::Failed { message, .. } => failures.push(message.clone()),
        ProviderCallHierarchyState::Stale { .. } => {
            return RelationshipState::Unavailable {
                reason: "stale call hierarchy response".to_owned(),
            };
        }
    }

    collect_outcome(
        &results.uses_types.outcome,
        RelationshipKind::UsesType,
        catalog,
        expected,
        &mut grouped,
        &mut diagnostics,
        &mut unsupported,
        &mut failures,
    );
    collect_outcome(
        &results.used_by.outcome,
        RelationshipKind::UsedBy,
        catalog,
        expected,
        &mut grouped,
        &mut diagnostics,
        &mut unsupported,
        &mut failures,
    );

    let groups = build_groups(grouped);

    if !failures.is_empty() {
        return RelationshipState::Unavailable {
            reason: failures.join("; "),
        };
    }

    if groups.is_empty() && diagnostics.is_empty() && !unsupported.is_empty() {
        return RelationshipState::Unavailable {
            reason: format!(
                "semantic relationship capabilities are unsupported: {}",
                unsupported.join(", ")
            ),
        };
    }

    if !diagnostics.is_empty() || !unsupported.is_empty() {
        diagnostics.extend(
            unsupported
                .into_iter()
                .map(|capability| format!("unsupported capability {capability}")),
        );
        return RelationshipState::Partial {
            reason: diagnostics.join("; "),
            groups,
        };
    }

    if groups.is_empty() {
        RelationshipState::NoRelationships
    } else {
        RelationshipState::Ready(groups)
    }
}

fn collect_calls(
    bundle: &CallHierarchyBundle,
    catalog: &HashMap<DeclarationId, CatalogEntry>,
    expected: &RelationshipRequestKey,
    grouped: &mut BTreeMap<u8, Vec<Relationship>>,
) {
    for call in &bundle.incoming {
        grouped.entry(0).or_default().push(call_relationship(
            RelationshipKind::CalledBy,
            &call.from,
            &call.from_ranges,
            catalog,
            expected,
        ));
    }

    for call in &bundle.outgoing {
        grouped.entry(1).or_default().push(call_relationship(
            RelationshipKind::Calls,
            &call.to,
            &call.from_ranges,
            catalog,
            expected,
        ));
    }
}

fn call_relationship(
    kind: RelationshipKind,
    item: &CallHierarchyItem,
    call_ranges: &[Range],
    catalog: &HashMap<DeclarationId, CatalogEntry>,
    expected: &RelationshipRequestKey,
) -> Relationship {
    let mut details = vec![format!("selection {}", display_range(item.selection_range))];

    if item.range != item.selection_range {
        details.push(format!("symbol {}", display_range(item.range)));
    }

    if !call_ranges.is_empty() {
        details.push(format!(
            "call sites {}",
            call_ranges
                .iter()
                .map(|range| display_range(*range))
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }

    let detail = details.join(" · ");
    let destination = exact_call_target(item, catalog, expected)
        .map(|id| RelationshipDestination::InReview {
            declaration_id: id.as_str().to_owned(),
        })
        .unwrap_or_else(|| RelationshipDestination::External {
            context: format!("{} · {detail}", item.uri),
        });

    Relationship {
        id: format!(
            "{}:{}:{}:{}:{}",
            kind_key(kind),
            item.uri,
            display_range(item.selection_range),
            detail,
            item.name
        ),
        label: format!("{} — {detail}", item.name),
        destination,
    }
}

fn exact_call_target<'a>(
    item: &CallHierarchyItem,
    catalog: &'a HashMap<DeclarationId, CatalogEntry>,
    expected: &RelationshipRequestKey,
) -> Option<&'a DeclarationId> {
    let matches = catalog
        .iter()
        .filter(|(_, entry)| {
            entry.document.uri == item.uri && entry.selection_ranges.contains(&item.selection_range)
        })
        .collect::<Vec<_>>();

    if let Some((id, _)) = matches.iter().find(|(id, entry)| {
        **id == expected.declaration_id && entry.generation.document_hash == expected.document_hash
    }) {
        return Some(id);
    }

    match matches.as_slice() {
        [(id, _)] => Some(id),
        _ => None,
    }
}

#[allow(clippy::too_many_arguments)]
fn collect_outcome(
    outcome: &RelationshipOutcome,
    expected_kind: RelationshipKind,
    catalog: &HashMap<DeclarationId, CatalogEntry>,
    expected: &RelationshipRequestKey,
    grouped: &mut BTreeMap<u8, Vec<Relationship>>,
    diagnostics: &mut Vec<String>,
    unsupported: &mut Vec<String>,
    failures: &mut Vec<String>,
) {
    let edges = match outcome {
        RelationshipOutcome::Complete { edges } => edges,
        RelationshipOutcome::Partial {
            edges,
            diagnostics: partial,
        } => {
            diagnostics.extend(partial.iter().cloned());
            edges
        }
        RelationshipOutcome::Unsupported { capability } => {
            unsupported.push(format!("{capability:?}"));
            return;
        }
        RelationshipOutcome::Failed { message } => {
            failures.push(message.clone());
            return;
        }
    };

    for edge in edges {
        if edge.kind != expected_kind {
            diagnostics.push(format!(
                "provider returned {:?} while resolving {expected_kind:?}",
                edge.kind
            ));
            continue;
        }

        if edge.source != expected.declaration_id {
            diagnostics.push(format!(
                "provider returned an edge for a different declaration generation {}",
                edge.source.as_str()
            ));
            continue;
        }

        grouped
            .entry(group_order(edge.kind))
            .or_default()
            .push(edge_relationship(edge, catalog, expected));
    }
}

fn edge_relationship(
    edge: &RelationshipEdge,
    catalog: &HashMap<DeclarationId, CatalogEntry>,
    expected: &RelationshipRequestKey,
) -> Relationship {
    let location_details = edge
        .locations
        .iter()
        .map(relationship_location_text)
        .collect::<Vec<_>>()
        .join("; ");
    let (target_label, destination, identity) = match &edge.target {
        RelationshipTarget::InReview(id) => {
            let label = catalog
                .get(id)
                .map(|entry| entry.target.declaration.name.clone())
                .unwrap_or_else(|| id.as_str().to_owned());

            if catalog_target_is_exact(id, catalog, expected) {
                (
                    label,
                    RelationshipDestination::InReview {
                        declaration_id: id.as_str().to_owned(),
                    },
                    format!("review:{}", id.as_str()),
                )
            } else {
                (
                    label,
                    RelationshipDestination::Unresolved,
                    format!("unresolved-generation:{}", id.as_str()),
                )
            }
        }
        RelationshipTarget::External { uri, range } => (
            uri.to_string(),
            RelationshipDestination::External {
                context: external_context(uri, *range, &location_details),
            },
            format!("external:{uri}:{}", display_range(*range)),
        ),
        RelationshipTarget::Unresolved { name } => (
            name.clone(),
            RelationshipDestination::Unresolved,
            format!("unresolved:{name}"),
        ),
    };
    let label = if location_details.is_empty() {
        target_label
    } else {
        format!("{target_label} — {location_details}")
    };

    Relationship {
        id: format!("{}:{identity}:{location_details}", kind_key(edge.kind)),
        label,
        destination,
    }
}

fn catalog_target_is_exact(
    id: &DeclarationId,
    catalog: &HashMap<DeclarationId, CatalogEntry>,
    expected: &RelationshipRequestKey,
) -> bool {
    let Some(entry) = catalog.get(id) else {
        return false;
    };

    if id == &expected.declaration_id {
        return entry.generation.document_hash == expected.document_hash;
    }

    !catalog.values().any(|candidate| {
        candidate.generation != entry.generation
            && candidate.document.uri == entry.document.uri
            && candidate
                .selection_ranges
                .iter()
                .any(|range| entry.selection_ranges.contains(range))
    })
}

fn relationship_location_text(location: &RelationshipLocation) -> String {
    let target = location.target.as_ref().map_or_else(
        || "unresolved".to_owned(),
        |target| format!("{} {}", target.uri, display_range(target.range)),
    );

    format!(
        "{} {} -> {target} · {}",
        location.origin.uri,
        display_range(location.origin.range),
        provenance_text(location)
    )
}

fn provenance_text(location: &RelationshipLocation) -> String {
    match location.provenance {
        RelationshipProvenance::TypeUse {
            method,
            role,
            scope,
        } => format!(
            "{} · {} · {}",
            method_text(method),
            role_text(role),
            scope_text(scope)
        ),
    }
}

fn external_context(uri: &Url, range: Range, details: &str) -> String {
    if details.is_empty() {
        format!("{uri} {}", display_range(range))
    } else {
        format!("{uri} {} · {details}", display_range(range))
    }
}

fn build_groups(mut grouped: BTreeMap<u8, Vec<Relationship>>) -> Vec<RelationshipGroup> {
    let mut groups = Vec::new();

    for (order, label) in [
        (0, "Called by"),
        (1, "Calls"),
        (2, "Uses types"),
        (3, "Used by"),
    ] {
        let Some(mut relationships) = grouped.remove(&order) else {
            continue;
        };

        relationships.sort_by(|left, right| {
            left.label
                .cmp(&right.label)
                .then_with(|| left.id.cmp(&right.id))
        });
        relationships.dedup_by(|left, right| left.id == right.id);
        groups.push(RelationshipGroup {
            label: label.to_owned(),
            relationships,
        });
    }

    groups
}

const fn group_order(kind: RelationshipKind) -> u8 {
    match kind {
        RelationshipKind::CalledBy => 0,
        RelationshipKind::Calls => 1,
        RelationshipKind::UsesType => 2,
        RelationshipKind::UsedBy => 3,
    }
}

const fn kind_key(kind: RelationshipKind) -> &'static str {
    match kind {
        RelationshipKind::CalledBy => "called-by",
        RelationshipKind::Calls => "calls",
        RelationshipKind::UsesType => "uses-type",
        RelationshipKind::UsedBy => "used-by",
    }
}

fn display_range(range: Range) -> String {
    format!(
        "{}:{}-{}:{}",
        range.start.line + 1,
        range.start.character + 1,
        range.end.line + 1,
        range.end.character + 1
    )
}

const fn method_text(method: RelationshipMethod) -> &'static str {
    match method {
        RelationshipMethod::Declaration => "declaration",
        RelationshipMethod::Definition => "definition",
        RelationshipMethod::TypeDefinition => "type definition",
        RelationshipMethod::References => "references",
    }
}

const fn role_text(role: TypeUseRole) -> &'static str {
    match role {
        TypeUseRole::Parameter => "parameter",
        TypeUseRole::Return => "return",
        TypeUseRole::Field => "field",
        TypeUseRole::AliasTarget => "alias target",
        TypeUseRole::Variant => "variant",
        TypeUseRole::Bound => "bound",
        TypeUseRole::Other => "other",
    }
}

const fn scope_text(scope: RelationshipScope) -> &'static str {
    match scope {
        RelationshipScope::Workspace => "workspace",
        RelationshipScope::ProjectedSubset => "projected subset",
    }
}

pub struct BackgroundRelationshipProvider {
    work_tx: Option<SyncSender<DeclarationRelationshipRequest>>,
    result_rx: Receiver<DeclarationRelationshipResults>,
    worker: Option<JoinHandle<()>>,
    kill_switch: ProviderKillSwitch,
    closed: bool,
}

impl BackgroundRelationshipProvider {
    pub fn new() -> std::result::Result<Self, ProviderError> {
        let kill_switch = ProviderKillSwitch::default();

        Self::with_launcher(
            LspSessionLauncher {
                kill_switch: kill_switch.clone(),
            },
            kill_switch,
        )
    }

    /// Every session `launcher` starts must be bound to `kill_switch`.
    fn with_launcher<L: SessionLauncher + Send + 'static>(
        launcher: L,
        kill_switch: ProviderKillSwitch,
    ) -> std::result::Result<Self, ProviderError> {
        let (work_tx, work_rx) = mpsc::sync_channel(WORK_QUEUE_DEPTH);
        let (result_tx, result_rx) = mpsc::sync_channel(RESULT_QUEUE_DEPTH);
        let worker = thread::Builder::new()
            .name("trueflow-relationship-coordinator".to_owned())
            .spawn(move || provider_worker(&work_rx, &result_tx, launcher))
            .map_err(|error| {
                ProviderError::Protocol(format!(
                    "cannot start relationship coordinator worker: {error}"
                ))
            })?;

        Ok(Self {
            work_tx: Some(work_tx),
            result_rx,
            worker: Some(worker),
            kill_switch,
            closed: false,
        })
    }
}

impl DeclarationRelationshipProvider for BackgroundRelationshipProvider {
    fn request(
        &mut self,
        request: DeclarationRelationshipRequest,
    ) -> std::result::Result<(), ProviderError> {
        if self.closed {
            return Err(ProviderError::SessionClosed);
        }

        match self
            .work_tx
            .as_ref()
            .ok_or(ProviderError::SessionClosed)?
            .try_send(request)
        {
            Ok(()) => Ok(()),
            Err(TrySendError::Full(_)) => Err(ProviderError::ResourceLimit(
                "relationship background work queue is full".to_owned(),
            )),
            Err(TrySendError::Disconnected(_)) => Err(ProviderError::SessionClosed),
        }
    }

    fn poll(&mut self) -> Option<DeclarationRelationshipResults> {
        if self.closed {
            return None;
        }

        self.result_rx.try_recv().ok()
    }

    fn shutdown(&mut self) -> std::result::Result<(), ProviderError> {
        self.closed = true;
        self.work_tx.take();
        while self.result_rx.try_recv().is_ok() {}

        let Some(worker) = self.worker.as_ref() else {
            return Ok(());
        };

        if !wait_until_finished(worker, BACKGROUND_SHUTDOWN_TIMEOUT) {
            // A language server that does not stop in time must not outlive the
            // review.
            self.kill_switch.kill();

            if !wait_until_finished(worker, BACKGROUND_SHUTDOWN_TIMEOUT) {
                return Err(ProviderError::Timeout);
            }
        }

        let Some(worker) = self.worker.take() else {
            return Err(ProviderError::Protocol(
                "relationship coordinator worker disappeared during shutdown".to_owned(),
            ));
        };

        worker.join().map_err(|panic_payload| {
            ProviderError::Protocol(format!(
                "relationship coordinator worker panicked: {panic_payload:?}"
            ))
        })
    }
}

impl Drop for BackgroundRelationshipProvider {
    fn drop(&mut self) {
        if let Err(error) = self.shutdown() {
            eprintln!("relationship background shutdown failed: {error}");
        }
    }
}

fn wait_until_finished(worker: &JoinHandle<()>, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;

    while !worker.is_finished() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(10));
    }

    worker.is_finished()
}

/// Language-server operations the background worker drives.
/// `RelationshipProvider` is the production session; the trait keeps the
/// worker's session policy testable.
trait ProviderSession: RelationshipBackend {
    fn language(&self) -> Language;
    fn position_encoding(&self) -> PositionEncoding;
    fn synchronize_document(
        &mut self,
        document: DocumentSnapshot,
    ) -> std::result::Result<(), ProviderError>;
    fn close_document(&mut self, uri: Url) -> std::result::Result<(), ProviderError>;
    fn call_hierarchy(
        &mut self,
        key: RelationshipRequestKey,
        position: Position,
    ) -> ProviderCallHierarchyState;
    fn session_available(&self) -> bool;
    fn shutdown(&mut self) -> std::result::Result<(), ProviderError>;
}

impl ProviderSession for RelationshipProvider {
    fn language(&self) -> Language {
        Self::language(self)
    }

    fn position_encoding(&self) -> PositionEncoding {
        Self::position_encoding(self)
    }

    fn synchronize_document(
        &mut self,
        document: DocumentSnapshot,
    ) -> std::result::Result<(), ProviderError> {
        Self::synchronize_document(self, document)
    }

    fn close_document(&mut self, uri: Url) -> std::result::Result<(), ProviderError> {
        Self::close_document(self, uri)
    }

    fn call_hierarchy(
        &mut self,
        key: RelationshipRequestKey,
        position: Position,
    ) -> ProviderCallHierarchyState {
        Self::call_hierarchy(self, key, position)
    }

    fn session_available(&self) -> bool {
        Self::session_available(self)
    }

    fn shutdown(&mut self) -> std::result::Result<(), ProviderError> {
        Self::shutdown(self)
    }
}

trait SessionLauncher {
    type Session: ProviderSession;

    fn launch(
        &mut self,
        profile: LspServerProfile,
        language: Language,
        workspace_root: &Path,
    ) -> std::result::Result<Self::Session, ProviderError>;
}

struct LspSessionLauncher {
    kill_switch: ProviderKillSwitch,
}

impl SessionLauncher for LspSessionLauncher {
    type Session = RelationshipProvider;

    fn launch(
        &mut self,
        profile: LspServerProfile,
        language: Language,
        workspace_root: &Path,
    ) -> std::result::Result<RelationshipProvider, ProviderError> {
        RelationshipProvider::launch(
            profile,
            language,
            workspace_root,
            WorkspaceTrust::TrustedForInvocation,
            &self.kill_switch,
        )
    }
}

fn provider_worker<L: SessionLauncher>(
    work_rx: &Receiver<DeclarationRelationshipRequest>,
    result_tx: &SyncSender<DeclarationRelationshipResults>,
    mut launcher: L,
) {
    let mut sessions = HashMap::new();

    while let Ok(request) = work_rx.recv() {
        let result = execute_provider_request(&request, &mut sessions, &mut launcher);

        match result_tx.try_send(result) {
            Ok(()) | Err(TrySendError::Full(_)) => {}
            Err(TrySendError::Disconnected(_)) => break,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct ProviderSessionKey {
    workspace_root: PathBuf,
    profile: LspServerProfile,
    language: Language,
    generation: SessionGeneration,
}

fn execute_provider_request<L: SessionLauncher>(
    request: &DeclarationRelationshipRequest,
    sessions: &mut HashMap<ProviderSessionKey, OpenSession<L::Session>>,
    launcher: &mut L,
) -> DeclarationRelationshipResults {
    let session_key = ProviderSessionKey {
        workspace_root: request.workspace_root.clone(),
        profile: request.key.server_profile,
        language: request.target.snapshot.language,
        generation: request.session_generation.clone(),
    };

    if !sessions.contains_key(&session_key) {
        let provider = match launcher.launch(
            request.key.server_profile,
            request.target.snapshot.language,
            &request.workspace_root,
        ) {
            Ok(provider) => provider,
            Err(error) => return failed_results(request, error.to_string()),
        };
        sessions.insert(session_key.clone(), OpenSession::new(provider));
    }

    let Some(session) = sessions.get_mut(&session_key) else {
        return failed_results(
            request,
            "relationship provider disappeared after launch".to_owned(),
        );
    };

    let result = match session.synchronize(request) {
        Ok(()) => execute_with_provider(request, &mut session.session),
        Err(error) => failed_results(request, error.to_string()),
    };
    let replace = sessions
        .get(&session_key)
        .is_some_and(|session| !session.session.session_available());

    if replace
        && let Some(mut session) = sessions.remove(&session_key)
        && let Err(error) = session.session.shutdown()
    {
        eprintln!("failed to retire an unhealthy relationship session: {error}");
    }

    result
}

/// A language-server session plus the documents the worker opened in it, least
/// recently used first. Sessions cap open documents by count and total bytes,
/// so the worker evicts least recently used documents until the target fits
/// (failing only when it cannot fit alone); companions only fill the remaining
/// room.
struct OpenSession<S> {
    session: S,
    documents: Vec<Url>,
}

impl<S: ProviderSession> OpenSession<S> {
    const fn new(session: S) -> Self {
        Self {
            session,
            documents: Vec::new(),
        }
    }

    fn synchronize(
        &mut self,
        request: &DeclarationRelationshipRequest,
    ) -> std::result::Result<(), ProviderError> {
        let language = self.session.language();
        let target = exact_snapshot(
            &request.document.uri,
            request.document.version,
            language,
            &request.key.document_hash,
            &request.document.exact_source,
        )?;
        self.open_target(&target)?;

        for companion in &request.companions {
            if companion.language != language {
                continue;
            }

            let snapshot = exact_snapshot(
                &companion.uri,
                companion.version,
                companion.language,
                &companion.document_hash,
                &companion.exact_source,
            )?;

            match self.open(snapshot) {
                // A full session leaves the remaining companions to the
                // server's own view.
                Ok(()) | Err(ProviderError::ResourceLimit(_)) => {}
                Err(error) => return Err(error),
            }
        }

        Ok(())
    }

    fn open_target(&mut self, target: &DocumentSnapshot) -> std::result::Result<(), ProviderError> {
        loop {
            match self.open(target.clone()) {
                Err(ProviderError::ResourceLimit(reason)) => {
                    let Some(index) = self.documents.iter().position(|uri| *uri != target.uri)
                    else {
                        return Err(ProviderError::ResourceLimit(reason));
                    };

                    let evicted = self.documents.remove(index);
                    self.session.close_document(evicted)?;
                }
                result => return result,
            }
        }
    }

    fn open(&mut self, document: DocumentSnapshot) -> std::result::Result<(), ProviderError> {
        let uri = document.uri.clone();
        self.session.synchronize_document(document)?;
        self.documents.retain(|open| *open != uri);
        self.documents.push(uri);
        Ok(())
    }
}

fn exact_snapshot(
    uri: &Url,
    version: i32,
    language: Language,
    hash: &DocumentHash,
    exact_source: &str,
) -> std::result::Result<DocumentSnapshot, ProviderError> {
    if *hash != DocumentHash::from_bytes(exact_source.as_bytes()) {
        return Err(ProviderError::InvalidDocument(
            "prepared relationship document hash does not match its exact bytes".to_owned(),
        ));
    }

    Ok(DocumentSnapshot::new(
        uri.clone(),
        version,
        language,
        exact_source,
    ))
}

fn execute_with_provider<S: ProviderSession>(
    request: &DeclarationRelationshipRequest,
    provider: &mut S,
) -> DeclarationRelationshipResults {
    let name_start = match declaration_name_start(
        request.target.snapshot.source(),
        &request.target.declaration,
    ) {
        Ok(start) => start,
        Err(error) => return failed_results(request, error.to_string()),
    };
    let position = match lsp_position_for_byte_offset(
        &request.document.exact_source,
        name_start,
        provider.position_encoding(),
    ) {
        Ok(position) => position,
        Err(error) => return failed_results(request, error.to_string()),
    };
    let call_hierarchy = provider.call_hierarchy(request.key.clone(), position);
    let uses_types = run_relationship_plan(request, provider, true);
    let used_by = run_relationship_plan(request, provider, false);

    DeclarationRelationshipResults {
        snapshot_id: request.snapshot_id.clone(),
        call_hierarchy,
        uses_types: RelationshipResult {
            key: request.key.clone(),
            outcome: uses_types,
        },
        used_by: RelationshipResult {
            key: request.key.clone(),
            outcome: used_by,
        },
    }
}

fn run_relationship_plan<S: ProviderSession>(
    request: &DeclarationRelationshipRequest,
    provider: &mut S,
    uses_types: bool,
) -> RelationshipOutcome {
    let plan = if uses_types {
        plan_uses_types(
            &request.projection,
            &request.key.declaration_id,
            provider.position_encoding(),
        )
    } else {
        plan_used_by(
            &request.projection,
            &request.key.declaration_id,
            provider.position_encoding(),
        )
    };
    let plan = match plan {
        Ok(plan) => plan,
        Err(error) => {
            return RelationshipOutcome::Failed {
                message: error.to_string(),
            };
        }
    };
    let execution = match execute_relationship_plan(&plan, provider) {
        Ok(execution) => execution,
        Err(error) => {
            return RelationshipOutcome::Failed {
                message: error.to_string(),
            };
        }
    };

    reconcile_relationship_execution(&plan, execution, &request.projection).unwrap_or_else(
        |error| RelationshipOutcome::Failed {
            message: error.to_string(),
        },
    )
}

fn failed_results(
    request: &DeclarationRelationshipRequest,
    message: String,
) -> DeclarationRelationshipResults {
    DeclarationRelationshipResults {
        snapshot_id: request.snapshot_id.clone(),
        call_hierarchy: ProviderCallHierarchyState::Failed {
            key: request.key.clone(),
            message: message.clone(),
        },
        uses_types: RelationshipResult {
            key: request.key.clone(),
            outcome: RelationshipOutcome::Failed {
                message: message.clone(),
            },
        },
        used_by: RelationshipResult {
            key: request.key.clone(),
            outcome: RelationshipOutcome::Failed { message },
        },
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use trueflow_test_support::TestRepo;

    use super::*;
    use crate::commands::review::ResolvedReviewQuery;
    use crate::config::BlockFilters;
    use crate::declaration::relationships::RelationshipCapability;
    use crate::repo_path::RepoPath;
    use crate::scanner::ScanOptions;
    use crate::store::CommitId;
    use crate::targets::{
        CommitRange, ReviewContentSource, ReviewDiffSelection, ReviewDiffTarget,
        ReviewPathSelection,
    };
    use crate::vcs::ChangedPath;
    use trueflow_test_support::run_git_output;

    #[derive(Default)]
    struct RecordingProvider {
        requests: Vec<DeclarationRelationshipRequest>,
    }

    impl DeclarationRelationshipProvider for RecordingProvider {
        fn request(
            &mut self,
            request: DeclarationRelationshipRequest,
        ) -> std::result::Result<(), ProviderError> {
            self.requests.push(request);
            Ok(())
        }

        fn poll(&mut self) -> Option<DeclarationRelationshipResults> {
            None
        }

        fn shutdown(&mut self) -> std::result::Result<(), ProviderError> {
            Ok(())
        }
    }

    /// Mirrors the LSP client's open-document bookkeeping and its 32-document
    /// session limit. With `hang_until_killed` it models a server that never
    /// answers until it is killed.
    struct FakeSession {
        open: HashMap<Url, DocumentHash>,
        hang_until_killed: Option<ProviderKillSwitch>,
    }

    impl RelationshipBackend for FakeSession {
        fn supports(&self, _capability: RelationshipCapability) -> bool {
            false
        }

        fn request(
            &mut self,
            _request: crate::declaration::relationships::RelationshipRequest,
        ) -> std::result::Result<Vec<async_lsp::lsp_types::Location>, ProviderError> {
            Err(ProviderError::Protocol("no capabilities".to_owned()))
        }
    }

    impl ProviderSession for FakeSession {
        fn language(&self) -> Language {
            Language::Rust
        }

        fn position_encoding(&self) -> PositionEncoding {
            PositionEncoding::Utf16
        }

        fn synchronize_document(
            &mut self,
            document: DocumentSnapshot,
        ) -> std::result::Result<(), ProviderError> {
            let hash = document.hash();

            match self.open.get(&document.uri) {
                Some(open) if *open == hash => return Ok(()),
                Some(_) => return Err(ProviderError::SessionReplacementRequired),
                None => {}
            }

            if self.open.len() >= 32 {
                return Err(ProviderError::ResourceLimit(
                    "session already has the maximum 32 open documents".to_owned(),
                ));
            }

            self.open.insert(document.uri, hash);
            Ok(())
        }

        fn close_document(&mut self, uri: Url) -> std::result::Result<(), ProviderError> {
            self.open.remove(&uri);
            Ok(())
        }

        fn call_hierarchy(
            &mut self,
            key: RelationshipRequestKey,
            _position: Position,
        ) -> ProviderCallHierarchyState {
            if let Some(kill_switch) = &self.hang_until_killed {
                // A hung server: only the kill switch ends the request.
                while !kill_switch.is_killed() {
                    std::thread::sleep(Duration::from_millis(10));
                }

                return ProviderCallHierarchyState::Failed {
                    key,
                    message: "language server was killed".to_owned(),
                };
            }

            if self.open.contains_key(&key.document_uri) {
                ProviderCallHierarchyState::Ready(CallHierarchyBundle {
                    key,
                    prepared: Vec::new(),
                    incoming: Vec::new(),
                    outgoing: Vec::new(),
                })
            } else {
                ProviderCallHierarchyState::Failed {
                    key,
                    message: "the exact request document is not synchronized".to_owned(),
                }
            }
        }

        fn session_available(&self) -> bool {
            true
        }

        fn shutdown(&mut self) -> std::result::Result<(), ProviderError> {
            Ok(())
        }
    }

    #[derive(Default)]
    struct FakeLauncher {
        launches: usize,
        hang_until_killed: Option<ProviderKillSwitch>,
    }

    impl SessionLauncher for FakeLauncher {
        type Session = FakeSession;

        fn launch(
            &mut self,
            _profile: LspServerProfile,
            _language: Language,
            _workspace_root: &Path,
        ) -> std::result::Result<FakeSession, ProviderError> {
            self.launches += 1;

            Ok(FakeSession {
                open: HashMap::new(),
                hang_until_killed: self.hang_until_killed.clone(),
            })
        }
    }

    fn rust_function(name: &str, ty: &str) -> String {
        format!("pub fn {name}(value: {ty}) -> {ty} {{\n    value\n}}\n")
    }

    /// Commits one function per file, widens each in the working tree, and
    /// captures the relationship request the bridge issues for every changed
    /// declaration.
    fn dirty_requests(
        name: &str,
        files: usize,
    ) -> Result<(TestRepo, Vec<DeclarationRelationshipRequest>)> {
        let repo = TestRepo::new(name)?;
        let paths = (0..files)
            .map(|index| format!("src/file_{index:02}.rs"))
            .collect::<Vec<_>>();

        for (index, path) in paths.iter().enumerate() {
            repo.write(path, &rust_function(&format!("function_{index:02}"), "u8"))?;
        }

        repo.commit_all("base functions")?;

        for (index, path) in paths.iter().enumerate() {
            repo.write(path, &rust_function(&format!("function_{index:02}"), "u16"))?;
        }

        let changed = paths
            .iter()
            .map(|path| RepoPath::new(path).map(ChangedPath::identity))
            .collect::<Result<HashSet<_>>>()?;
        let query = ResolvedReviewQuery {
            filters: BlockFilters::default(),
            scan_options: ScanOptions::default(),
            content_source: ReviewContentSource::Workdir,
            path_selection: ReviewPathSelection::scoped(HashSet::new(), Vec::new(), Some(changed)),
            diff_selection: ReviewDiffSelection::None,
        };
        let requests = bridge_requests(&repo, &query)?;
        ensure!(requests.len() == files, "expected one request per file");
        Ok((repo, requests))
    }

    fn bridge_requests(
        repo: &TestRepo,
        query: &ResolvedReviewQuery,
    ) -> Result<Vec<DeclarationRelationshipRequest>> {
        let prepared = super::super::prepare_declaration_launch(&repo.path, query, Vec::new())?;
        let mut bridge = RelationshipBridge::new(
            &prepared,
            &repo.path,
            WorkspaceTrust::TrustedForInvocation,
            Some(LspServerProfile::RustAnalyzer),
            RecordingProvider::default(),
        )?;

        for target in prepared.targets() {
            let update = bridge.request(&target.declaration.id)?;
            ensure!(
                update.state == RelationshipState::Checking,
                "fixture request did not reach the provider: {:?}",
                update.state
            );
        }

        Ok(std::mem::take(&mut bridge.provider.requests))
    }

    fn commit_id(repo: &TestRepo) -> Result<CommitId> {
        CommitId::new(run_git_output(&repo.path, &["rev-parse", "HEAD"])?)
    }

    fn assert_synchronized(results: &DeclarationRelationshipResults) {
        assert!(
            matches!(results.call_hierarchy, ProviderCallHierarchyState::Ready(_)),
            "relationship request failed: {:?}",
            results.call_hierarchy
        );
    }

    #[test]
    fn one_language_server_session_serves_targets_in_different_files() -> Result<()> {
        let (_repo, requests) = dirty_requests("relationship_worker_shared_session", 2)?;
        let mut sessions = HashMap::new();
        let mut launcher = FakeLauncher::default();

        for request in &requests {
            assert_synchronized(&execute_provider_request(
                request,
                &mut sessions,
                &mut launcher,
            ));
        }

        assert_eq!(
            launcher.launches, 1,
            "every reviewed file of one language must share one language server"
        );

        Ok(())
    }

    #[test]
    fn conflicting_captured_generations_of_one_file_use_separate_sessions() -> Result<()> {
        let repo = TestRepo::new("relationship_worker_conflicting_generations")?;
        repo.write("src/a.rs", &rust_function("alpha", "u8"))?;
        repo.commit_all("base")?;
        let base = commit_id(&repo)?;
        repo.write("src/a.rs", &rust_function("alpha", "u16"))?;
        repo.commit_all("first generation")?;
        let first = commit_id(&repo)?;
        repo.write("src/a.rs", &rust_function("alpha", "u32"))?;
        repo.commit_all("second generation")?;
        let second = commit_id(&repo)?;
        let query = ResolvedReviewQuery {
            filters: BlockFilters::default(),
            scan_options: ScanOptions::default(),
            content_source: ReviewContentSource::Revision(second.clone()),
            path_selection: ReviewPathSelection::All,
            diff_selection: ReviewDiffSelection::Targets(vec![
                ReviewDiffTarget::RevisionRange(CommitRange {
                    start: base,
                    end: first.clone(),
                }),
                ReviewDiffTarget::RevisionRange(CommitRange {
                    start: first,
                    end: second,
                }),
            ]),
        };
        let requests = bridge_requests(&repo, &query)?;
        ensure!(requests.len() == 2, "expected one request per generation");

        let mut sessions = HashMap::new();
        let mut launcher = FakeLauncher::default();

        for request in &requests {
            assert_synchronized(&execute_provider_request(
                request,
                &mut sessions,
                &mut launcher,
            ));
        }

        assert_eq!(
            launcher.launches, 2,
            "one URI with two captured byte generations needs one session per generation"
        );

        Ok(())
    }

    #[test]
    fn more_same_language_files_than_a_session_holds_still_serve_every_target() -> Result<()> {
        let (_repo, requests) = dirty_requests("relationship_worker_document_limit", 33)?;
        let mut sessions = HashMap::new();
        let mut launcher = FakeLauncher::default();

        for request in &requests {
            assert_synchronized(&execute_provider_request(
                request,
                &mut sessions,
                &mut launcher,
            ));
        }

        assert_eq!(launcher.launches, 1);
        Ok(())
    }

    #[test]
    fn shutdown_kills_language_servers_behind_an_in_flight_request() -> Result<()> {
        let (_repo, mut requests) = dirty_requests("relationship_worker_shutdown_kill", 1)?;
        let kill_switch = ProviderKillSwitch::default();
        let mut provider = BackgroundRelationshipProvider::with_launcher(
            FakeLauncher {
                launches: 0,
                hang_until_killed: Some(kill_switch.clone()),
            },
            kill_switch.clone(),
        )?;
        provider.request(requests.remove(0))?;

        let shutdown = provider.shutdown();
        assert!(
            kill_switch.is_killed(),
            "quitting must kill a language server that does not stop in time"
        );
        assert!(
            shutdown.is_ok(),
            "the relationship worker must stop once its servers are killed: {shutdown:?}"
        );

        Ok(())
    }
}
