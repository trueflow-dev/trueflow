use std::collections::BTreeMap;
use std::path::Path;

use anyhow::{Context, Result, bail, ensure};

use crate::commands::mark::{StructuredMarkRequest, build_structured_record};
use crate::commands::review::ResolvedReviewQuery;
use crate::declaration::capture::{
    CaptureBatch, CaptureEndpointProvenance, capture_declaration_sources,
};
use crate::declaration::diff::{DeclarationChangeKind, diff_declarations};
use crate::declaration::review::{
    CollectedDeclarationItem, DeclarationReviewDiffBatch, DeclarationReviewQuery,
    DeclarationReviewStatus as CollectionStatus, collect_declaration_review,
};
use crate::declaration::{
    DeclarationFileCapability, DeclarationId, DeclarationNode, SourceComponentRole,
};
use crate::repo_path::RepoPath;
use crate::store::{
    CommentAnchor, DeclarationAnchorRange as RecordAnchorRange, DeclarationCommentAnchor,
    DeclarationDeletion, DeclarationRecordLocator, Identity, Record, RepoRef, ReviewCheck,
    ReviewTargetRef, ReviewedDeclarationSnapshot, Verdict,
};

use super::{
    DeclarationController, DeclarationDocument, DeclarationReviewAction,
    DeclarationReviewActionKind, DeclarationReviewStatus, OutlineRow, RelationshipState,
};

/// One collected declaration together with the immutable capture endpoint that
/// produced it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreparedDeclarationTarget {
    pub snapshot_pair_id: crate::declaration::snapshot::SnapshotPairId,
    pub display_path: RepoPath,
    pub snapshot: crate::declaration::snapshot::SourceSnapshot,
    pub declaration: DeclarationNode,
    pub diff_unit: crate::declaration::diff::DeclarationDiffUnit,
    pub latest_verdict: Option<Verdict>,
    provenance: TargetProvenance,
    merged_occurrences: Vec<MergedDeclarationOccurrence>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct MergedDeclarationOccurrence {
    display_path: RepoPath,
    snapshot: crate::declaration::snapshot::SourceSnapshot,
    declaration: DeclarationNode,
    provenance: TargetProvenance,
}

/// Where a target's source was captured and, for a deleted surface, which
/// comparison head deleted it. Feedback filters deletion records by that head,
/// not by the source endpoint.
#[derive(Debug, Clone, PartialEq, Eq)]
struct TargetProvenance {
    source: CaptureEndpointProvenance,
    deletion: Option<DeclarationDeletion>,
}

impl PreparedDeclarationTarget {
    fn from_collected(item: CollectedDeclarationItem, provenance: TargetProvenance) -> Self {
        Self {
            snapshot_pair_id: item.snapshot_pair_id,
            display_path: item.display_path,
            snapshot: item.snapshot,
            declaration: item.declaration,
            diff_unit: item.diff_unit,
            latest_verdict: item.latest_verdict,
            provenance,
            merged_occurrences: Vec::new(),
        }
    }
}

/// Fully captured, diffed, and collected declaration launch input.
#[derive(Debug, Clone)]
pub struct PreparedDeclarationLaunch {
    status: CollectionStatus,
    documents: Vec<DeclarationDocument>,
    targets: Vec<PreparedDeclarationTarget>,
    capability_notices: Vec<DeclarationFileCapability>,
    canonical_order: Vec<DeclarationId>,
}

impl PreparedDeclarationLaunch {
    pub fn status(&self) -> &CollectionStatus {
        &self.status
    }

    pub fn documents(&self) -> &[DeclarationDocument] {
        &self.documents
    }

    pub fn targets(&self) -> &[PreparedDeclarationTarget] {
        &self.targets
    }

    pub fn capability_notices(&self) -> &[DeclarationFileCapability] {
        &self.capability_notices
    }

    pub fn canonical_order(&self) -> &[DeclarationId] {
        &self.canonical_order
    }
}

/// Persistence seam used by the declaration runtime; appends one record per
/// call.
pub trait DeclarationRecordAppender {
    fn append(&mut self, record: &Record) -> Result<()>;
}

/// Capture once, diff every captured batch, collect against raw records, and
/// retain endpoint provenance for each resulting target.
pub fn prepare_declaration_launch(
    repo_root: &Path,
    query: &ResolvedReviewQuery,
    records: Vec<Record>,
) -> Result<PreparedDeclarationLaunch> {
    let captures = capture_declaration_sources(repo_root, query)?;
    let mut review_batches = Vec::with_capacity(captures.len());

    for capture in &captures {
        let diff = diff_declarations(&capture.pairs)?;
        review_batches.push(
            DeclarationReviewDiffBatch::new(capture.pairs.clone(), diff)
                .with_capability_notices(capture.capability_notices.clone())
                .with_capture_diagnostics(capture.diagnostics.clone()),
        );
    }

    let collection_query = DeclarationReviewQuery::new(review_batches).with_records(records);
    let collected = collect_declaration_review(&collection_query)?;
    let mut seen: BTreeMap<(DeclarationId, String, bool), usize> = BTreeMap::new();
    let mut targets: Vec<PreparedDeclarationTarget> = Vec::with_capacity(collected.items.len());

    for item in collected.items {
        // Overlapping diff targets (for example `rev:HEAD` and `HEAD^..HEAD`)
        // capture the same surface once per target. Merge identical occurrences
        // onto one target and retain each occurrence so submitting a review
        // records against every merged occurrence.
        let provenance = resolve_target_provenance(&captures, &item)?;
        let merge_key = (
            item.declaration.id.clone(),
            item.snapshot.bytes_hash().as_str().to_owned(),
            matches!(item.diff_unit.change_kind, DeclarationChangeKind::Deleted),
        );

        if let Some(&target_index) = seen.get(&merge_key) {
            let existing = &mut targets[target_index];

            if existing.latest_verdict.is_none() {
                existing.latest_verdict = item.latest_verdict;
            }

            existing
                .merged_occurrences
                .push(MergedDeclarationOccurrence {
                    display_path: item.display_path,
                    snapshot: item.snapshot,
                    declaration: item.declaration,
                    provenance,
                });
            continue;
        }

        seen.insert(merge_key, targets.len());
        targets.push(PreparedDeclarationTarget::from_collected(item, provenance));
    }

    let documents = build_documents(&targets)?;
    let canonical_order = targets
        .iter()
        .map(|target| target.declaration.id.clone())
        .collect();

    Ok(PreparedDeclarationLaunch {
        status: collected.status,
        documents,
        targets,
        capability_notices: collected.capability_notices,
        canonical_order,
    })
}

fn resolve_target_provenance(
    captures: &[CaptureBatch],
    item: &CollectedDeclarationItem,
) -> Result<TargetProvenance> {
    let mut matches = Vec::new();

    for capture in captures {
        for pair in &capture.pairs {
            if pair.id != item.snapshot_pair_id {
                continue;
            }

            if pair
                .base
                .as_ref()
                .is_some_and(|snapshot| snapshot.id == item.snapshot.id)
            {
                let source = capture.provenance.base.clone().with_context(|| {
                    format!(
                        "snapshot pair {} selected a base snapshot without base capture provenance",
                        pair.id.as_str()
                    )
                })?;

                // Only a deleted surface is displayed from the comparison base.
                let RepoRef::Vcs { revision, .. } = &capture.provenance.head.repo_ref else {
                    bail!(
                        "snapshot pair {} deleted a declaration without a head revision",
                        pair.id.as_str()
                    );
                };

                matches.push(TargetProvenance {
                    source,
                    deletion: Some(DeclarationDeletion {
                        head_revision: revision.clone(),
                    }),
                });
            }

            if pair
                .head
                .as_ref()
                .is_some_and(|snapshot| snapshot.id == item.snapshot.id)
            {
                matches.push(TargetProvenance {
                    source: capture.provenance.head.clone(),
                    deletion: None,
                });
            }
        }
    }

    match matches.len() {
        1 => Ok(matches.remove(0)),
        0 => bail!(
            "missing capture provenance for declaration {} in snapshot pair {}",
            item.declaration.id.as_str(),
            item.snapshot_pair_id.as_str()
        ),
        count => bail!(
            "ambiguous capture provenance ({count} matches) for declaration {} in snapshot pair {}",
            item.declaration.id.as_str(),
            item.snapshot_pair_id.as_str()
        ),
    }
}

fn build_documents(targets: &[PreparedDeclarationTarget]) -> Result<Vec<DeclarationDocument>> {
    let mut grouped: BTreeMap<(RepoPath, String), Vec<&PreparedDeclarationTarget>> =
        BTreeMap::new();

    for target in targets {
        grouped
            .entry((
                target.display_path.clone(),
                target.snapshot.id.as_str().to_owned(),
            ))
            .or_default()
            .push(target);
    }

    grouped
        .into_values()
        .map(|mut group| {
            group.sort_by(|left, right| {
                left.declaration
                    .source_span
                    .start
                    .cmp(&right.declaration.source_span.start)
                    .then_with(|| {
                        left.declaration
                            .source_ordinal
                            .cmp(&right.declaration.source_ordinal)
                    })
                    .then_with(|| left.declaration.id.cmp(&right.declaration.id))
            });
            let first = group.first().context("empty declaration document group")?;
            let snapshot = &first.snapshot;
            let path = first.display_path.as_str().to_owned();
            ensure!(
                group.iter().all(|target| {
                    target.snapshot.id == snapshot.id
                        && target.display_path == first.display_path
                        && target.snapshot.source() == snapshot.source()
                }),
                "declaration document group contains conflicting snapshot sources"
            );

            let mut rows = Vec::new();
            let mut canonical_order = Vec::with_capacity(group.len());
            let mut expanded = std::collections::BTreeSet::new();
            let mut relationships = BTreeMap::new();

            for target in group {
                let declaration = &target.declaration;
                let owner_id = declaration.id.as_str().to_owned();
                let display_range = display_range(declaration).with_context(|| {
                    format!(
                        "declaration {} has no body-free display component",
                        declaration.id.as_str()
                    )
                })?;
                let mut row = OutlineRow::review_target(
                    owner_id.clone(),
                    declaration.source_span.clone(),
                    display_range,
                    declaration
                        .components
                        .iter()
                        .map(|component| component.source_range.clone())
                        .collect(),
                );
                row.status = status_for_verdict(target.latest_verdict.as_ref());
                canonical_order.push(owner_id.clone());
                rows.push(row);

                for (index, component) in declaration.components.iter().enumerate() {
                    if component.role == SourceComponentRole::Layout
                        || component.text.trim().is_empty()
                    {
                        continue;
                    }

                    rows.push(OutlineRow::aggregate_component(
                        format!("{}::{}:{index}", owner_id, component.role.protocol_tag()),
                        owner_id.clone(),
                        component.source_range.clone(),
                    ));
                }

                expanded.insert(owner_id.clone());
                relationships.insert(
                    owner_id,
                    RelationshipState::Unavailable {
                        reason: "relationship provider is not connected for this launch".to_owned(),
                    },
                );
            }

            let document = DeclarationDocument {
                snapshot_id: snapshot.id.as_str().to_owned(),
                path,
                exact_source: snapshot.source().to_owned(),
                outline_rows: rows,
                canonical_order: canonical_order.clone(),
                relationships,
                initial_outline_selection: canonical_order.first().cloned(),
                initial_expanded: expanded,
                initial_graph_selection: None,
            };
            document.validate()?;
            Ok(document)
        })
        .collect()
}

fn display_range(declaration: &DeclarationNode) -> Option<std::ops::Range<usize>> {
    declaration
        .components
        .iter()
        .find(|component| component.role == SourceComponentRole::Signature)
        .or_else(|| {
            declaration.components.iter().find(|component| {
                matches!(
                    component.role,
                    SourceComponentRole::AggregateShape
                        | SourceComponentRole::TypeAlias
                        | SourceComponentRole::Value
                )
            })
        })
        .or_else(|| {
            declaration.components.iter().find(|component| {
                !matches!(
                    component.role,
                    SourceComponentRole::Documentation
                        | SourceComponentRole::Attribute
                        | SourceComponentRole::Layout
                )
            })
        })
        .or_else(|| declaration.components.first())
        .map(|component| component.source_range.clone())
}

fn status_for_verdict(verdict: Option<&Verdict>) -> DeclarationReviewStatus {
    match verdict {
        Some(Verdict::Approved) => DeclarationReviewStatus::Approved,
        Some(Verdict::Comment) => DeclarationReviewStatus::Commented,
        Some(Verdict::Rejected) => DeclarationReviewStatus::Rejected,
        None => DeclarationReviewStatus::Pending,
    }
}

/// Marker used when the terminal owns the persistence boundary so it can
/// suspend itself for GPG.
pub struct ExternalDeclarationPersistence {
    _private: (),
}

/// Runtime coordinator that persists a validated V5 record before changing
/// review state.
pub struct DeclarationAppRuntime<A> {
    prepared: PreparedDeclarationLaunch,
    identity: Identity,
    appender: A,
    queue_index: usize,
    completed: Vec<bool>,
    controller: Option<DeclarationController>,
    inner_width: u16,
    inner_height: u16,
}

impl DeclarationAppRuntime<ExternalDeclarationPersistence> {
    pub fn new_with_external_persistence(
        prepared: PreparedDeclarationLaunch,
        identity: Identity,
        inner_width: u16,
        inner_height: u16,
    ) -> Result<Self> {
        Self::initialize(
            prepared,
            identity,
            ExternalDeclarationPersistence { _private: () },
            inner_width,
            inner_height,
        )
    }
}

impl<A> DeclarationAppRuntime<A> {
    fn initialize(
        mut prepared: PreparedDeclarationLaunch,
        identity: Identity,
        appender: A,
        inner_width: u16,
        inner_height: u16,
    ) -> Result<Self> {
        let controller = prepared
            .targets
            .first()
            .map(|target| target.declaration.id.as_str().to_owned())
            .map(|active_declaration| {
                DeclarationController::new_with_document_catalog(
                    std::mem::take(&mut prepared.documents),
                    active_declaration,
                    inner_width,
                    inner_height,
                )
            })
            .transpose()?;
        let completed = vec![false; prepared.targets.len()];

        Ok(Self {
            prepared,
            identity,
            appender,
            queue_index: 0,
            completed,
            controller,
            inner_width,
            inner_height,
        })
    }

    pub fn status(&self) -> &CollectionStatus {
        self.prepared.status()
    }

    pub fn queue_current(&self) -> Option<&PreparedDeclarationTarget> {
        self.prepared.targets.get(self.queue_index)
    }

    pub fn selected_target(&self) -> Option<&PreparedDeclarationTarget> {
        self.selected_target_index()
            .map(|index| &self.prepared.targets[index])
    }

    fn selected_target_index(&self) -> Option<usize> {
        let owner = self.controller.as_ref()?.active_declaration_id();

        self.prepared
            .targets
            .iter()
            .position(|target| target.declaration.id.as_str() == owner)
    }

    pub fn controller(&self) -> Option<&DeclarationController> {
        self.controller.as_ref()
    }

    pub fn controller_mut(&mut self) -> Option<&mut DeclarationController> {
        self.controller.as_mut()
    }

    pub fn is_finished(&self) -> bool {
        self.queue_current().is_none()
    }

    pub fn visible_text(&self) -> String {
        if let Some(controller) = &self.controller {
            let review_text = controller.render_model().visible_text;
            return self
                .incomplete_status_text()
                .map_or(review_text.clone(), |status| {
                    format!("{status}\n\n{review_text}")
                });
        }

        collection_status_text(self.prepared.status())
    }

    pub fn incomplete_status_text(&self) -> Option<String> {
        match self.prepared.status() {
            CollectionStatus::UnsupportedLanguage { .. } | CollectionStatus::Partial { .. } => {
                Some(collection_status_text(self.prepared.status()))
            }
            CollectionStatus::Ready
            | CollectionStatus::NoSurfaceChanges
            | CollectionStatus::FullyReviewed => None,
        }
    }

    pub fn resize(&mut self, inner_width: u16, inner_height: u16) {
        self.inner_width = inner_width;
        self.inner_height = inner_height;

        if let Some(controller) = &mut self.controller {
            controller.resize(inner_width, inner_height);
        }
    }

    pub fn skip_current(&mut self) -> Result<()> {
        ensure!(
            !self.is_finished(),
            "declaration review is already finished"
        );
        self.queue_index += 1;
        self.rebuild_controller()
    }

    pub fn apply_relationship_state(
        &mut self,
        declaration_id: &str,
        state: RelationshipState,
    ) -> Result<()> {
        let controller = self
            .controller
            .as_mut()
            .context("declaration review is already finished")?;

        controller.apply_relationship_state(declaration_id, state)
    }

    pub fn submit_action_with_persistence<F>(
        &mut self,
        action: &DeclarationReviewAction,
        mut persist: F,
    ) -> Result<()>
    where
        F: FnMut(&Record) -> Result<()>,
    {
        let (target_index, records) = self.prepare_submission(action)?;

        // Neither status nor cursor changes until every record persists.
        // Records persist one at a time, so a failure after the first leaves
        // earlier occurrences recorded.
        for record in &records {
            persist(record)?;
        }

        self.finish_submission(target_index, action.kind)
    }

    /// Persists the controller's queued actions in order. A failed save
    /// (signing cancelled, unwritable store) must not end the session: the
    /// review state stays as it was, a typed note returns to the editor, and
    /// the error stays visible until the next key press.
    pub fn submit_actions_with_persistence<F>(
        &mut self,
        actions: Vec<DeclarationReviewAction>,
        mut persist: F,
    ) -> Result<()>
    where
        F: FnMut(&Record) -> Result<()>,
    {
        for action in actions {
            let (target_index, records) = self.prepare_submission(&action)?;
            let persisted = (|| -> Result<()> {
                for record in &records {
                    persist(record)?;
                }

                Ok(())
            })();

            match persisted {
                Ok(()) => self.finish_submission(target_index, action.kind)?,
                Err(error) => {
                    if let Some(controller) = &mut self.controller {
                        controller.report_failed_save(action, &error);
                    }
                }
            }
        }

        Ok(())
    }

    fn prepare_submission(&self, action: &DeclarationReviewAction) -> Result<(usize, Vec<Record>)> {
        let target_index = self
            .selected_target_index()
            .context("declaration review has no selected target")?;
        let target = &self.prepared.targets[target_index];
        validate_action_for_target(action, target)?;
        let records = build_records(target, &self.identity, action)?;
        Ok((target_index, records))
    }

    fn finish_submission(
        &mut self,
        target_index: usize,
        action: DeclarationReviewActionKind,
    ) -> Result<()> {
        let status = match action {
            DeclarationReviewActionKind::Approve => DeclarationReviewStatus::Approved,
            DeclarationReviewActionKind::Comment => DeclarationReviewStatus::Commented,
            DeclarationReviewActionKind::Reject => DeclarationReviewStatus::Rejected,
        };

        if let Some(controller) = &mut self.controller {
            controller.apply_review_status(
                self.prepared.targets[target_index].declaration.id.as_str(),
                status,
            );
        }

        self.completed[target_index] = true;
        self.rebuild_controller()
    }

    fn rebuild_controller(&mut self) -> Result<()> {
        while self.completed.get(self.queue_index) == Some(&true) {
            self.queue_index += 1;
        }

        let Some(declaration_id) = self
            .queue_current()
            .map(|target| target.declaration.id.as_str().to_owned())
        else {
            self.controller = None;
            return Ok(());
        };

        self.controller
            .as_mut()
            .context("declaration document catalog disappeared before review completed")?
            .begin_review(&declaration_id)
    }
}

impl<A: DeclarationRecordAppender> DeclarationAppRuntime<A> {
    pub fn new(
        prepared: PreparedDeclarationLaunch,
        identity: Identity,
        appender: A,
        inner_width: u16,
        inner_height: u16,
    ) -> Result<Self> {
        Self::initialize(prepared, identity, appender, inner_width, inner_height)
    }

    pub fn submit(
        &mut self,
        kind: DeclarationReviewActionKind,
        note: Option<String>,
    ) -> Result<()> {
        let target_index = self
            .selected_target_index()
            .context("declaration review has no selected target")?;
        let target = &self.prepared.targets[target_index];
        let action = full_declaration_action(target, kind, note);
        validate_action_for_target(&action, target)?;
        let records = build_records(target, &self.identity, &action)?;

        for record in &records {
            self.appender.append(record)?;
        }

        self.finish_submission(target_index, kind)
    }

    pub fn into_appender(self) -> A {
        self.appender
    }
}

fn full_declaration_action(
    target: &PreparedDeclarationTarget,
    kind: DeclarationReviewActionKind,
    comment_body: Option<String>,
) -> DeclarationReviewAction {
    DeclarationReviewAction {
        kind,
        owner_id: target.declaration.id.as_str().to_owned(),
        comment_body,
        anchor: Some(super::DeclarationAnchor::new(
            target.snapshot.id.as_str(),
            target.display_path.as_str(),
            target
                .declaration
                .components
                .iter()
                .map(|component| (component.source_range.clone(), component.text.clone())),
        )),
    }
}

fn validate_action_for_target(
    action: &DeclarationReviewAction,
    target: &PreparedDeclarationTarget,
) -> Result<()> {
    ensure!(
        action.owner_id == target.declaration.id.as_str(),
        "declaration action owner does not match the current review target"
    );
    validate_note(action.kind, action.comment_body.as_deref())?;
    let anchor = action
        .anchor
        .as_ref()
        .context("declaration source action requires an exact anchor")?;
    ensure!(
        anchor.snapshot_id == target.snapshot.id.as_str(),
        "declaration action snapshot does not match the current review target"
    );
    ensure!(
        anchor.path == target.display_path.as_str(),
        "declaration action path does not match the current review target"
    );
    ensure!(
        !anchor.ranges.is_empty(),
        "declaration action anchor has no ranges"
    );

    for range in &anchor.ranges {
        ensure!(
            target.snapshot.source().get(range.source_range.clone())
                == Some(range.exact_text.as_str()),
            "declaration action anchor does not match the captured source"
        );
    }

    Ok(())
}

fn validate_note(action: DeclarationReviewActionKind, note: Option<&str>) -> Result<()> {
    if note.is_some_and(|note| note.trim().is_empty()) {
        bail!("declaration review notes cannot be empty");
    }

    if matches!(
        action,
        DeclarationReviewActionKind::Comment | DeclarationReviewActionKind::Reject
    ) {
        ensure!(
            note.is_some(),
            "comment and rejection actions require a non-empty note"
        );
    }

    Ok(())
}

fn build_records(
    target: &PreparedDeclarationTarget,
    identity: &Identity,
    action: &DeclarationReviewAction,
) -> Result<Vec<Record>> {
    let mut records = Vec::with_capacity(1 + target.merged_occurrences.len());
    records.push(build_record_for_occurrence(
        &target.display_path,
        &target.snapshot,
        &target.declaration,
        &target.provenance,
        identity.clone(),
        action,
    )?);

    for merged in &target.merged_occurrences {
        records.push(build_record_for_occurrence(
            &merged.display_path,
            &merged.snapshot,
            &merged.declaration,
            &merged.provenance,
            identity.clone(),
            action,
        )?);
    }

    Ok(records)
}

fn build_record_for_occurrence(
    display_path: &RepoPath,
    snapshot: &crate::declaration::snapshot::SourceSnapshot,
    declaration: &DeclarationNode,
    provenance: &TargetProvenance,
    identity: Identity,
    action: &DeclarationReviewAction,
) -> Result<Record> {
    let reviewed_snapshot = ReviewedDeclarationSnapshot {
        snapshot_id: snapshot.id.as_str().to_owned(),
        content_hash: snapshot.bytes_hash().clone(),
    };
    let locator = DeclarationRecordLocator {
        path: display_path.clone(),
        declaration_key: declaration.key.clone(),
        source_ordinal: declaration.source_ordinal,
        source_span: declaration.source_span.clone(),
        reviewed_snapshot: reviewed_snapshot.clone(),
        projection_hash: declaration.projection_hash.clone(),
    };
    let action_anchor = action
        .anchor
        .as_ref()
        .context("declaration source action requires an exact anchor")?;
    let anchor = DeclarationCommentAnchor {
        reviewed_snapshot,
        projection_hash: declaration.projection_hash.clone(),
        source_len_bytes: snapshot.source().len(),
        ranges: action_anchor
            .ranges
            .iter()
            .map(|range| RecordAnchorRange {
                start_byte: range.source_range.start,
                end_byte: range.source_range.end,
                exact_text: range.exact_text.clone(),
            })
            .collect(),
    };
    anchor.validate_against_source(snapshot.source())?;

    let verdict = match action.kind {
        DeclarationReviewActionKind::Approve => Verdict::Approved,
        DeclarationReviewActionKind::Comment => Verdict::Comment,
        DeclarationReviewActionKind::Reject => Verdict::Rejected,
    };
    let comment_context = (!matches!(action.kind, DeclarationReviewActionKind::Approve))
        .then(|| declaration.projection_text.clone());

    build_structured_record(StructuredMarkRequest {
        target: ReviewTargetRef::Declaration {
            hash: declaration.projection_hash.clone(),
        },
        check: ReviewCheck::declaration(),
        verdict,
        identity,
        repo_ref: provenance.source.repo_ref.clone(),
        block_state: provenance.source.block_state.clone(),
        note: action.comment_body.clone(),
        comment_context,
        comment_anchor: Some(CommentAnchor::Declaration(anchor)),
        declaration_locator: Some(locator),
        declaration_deletion: provenance.deletion.clone(),
    })
}

fn collection_status_text(status: &CollectionStatus) -> String {
    match status {
        CollectionStatus::Ready => "Declaration review complete".to_owned(),
        CollectionStatus::NoSurfaceChanges => "No declaration surface changes".to_owned(),
        CollectionStatus::UnsupportedLanguage { languages } => format!(
            "Unsupported language: {}",
            languages
                .iter()
                .map(|language| format!("{language:?}"))
                .collect::<Vec<_>>()
                .join(", ")
        ),
        CollectionStatus::Partial { diagnostic_count } => {
            format!("Declaration review is partial: {diagnostic_count} projection diagnostic(s)")
        }
        CollectionStatus::FullyReviewed => {
            "All declaration surfaces are already reviewed".to_owned()
        }
    }
}
