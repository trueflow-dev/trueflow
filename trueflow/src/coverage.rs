use crate::analysis::Language;
use crate::block::{Block, ByteSpan};
use crate::repo_path::RepoPath;
use crate::review_units::ReviewUnitSpan;
use crate::store::{
    Identity, Record, ReviewCheck, ReviewDatabase, ReviewTargetRef, ReviewedBlockChange, Verdict,
};
use crate::sub_splitter;
use crate::tree::{Tree, TreeNode, TreeNodeId, TreeNodeKind};
use anyhow::Context;
use serde::Serialize;
use std::collections::{HashMap, HashSet};

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub enum BindingRelation {
    Exact,
    PathScoped,
    HashOnly,
    TargetNode,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub enum CoverageDiagnostic {
    AmbiguousRecord {
        record_id: String,
        candidates: Vec<CoverageCandidate>,
    },
    UnresolvedRecord {
        record_id: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CoverageCandidate {
    Block {
        path: RepoPath,
        hash: crate::store::TreeHash,
        start_line: usize,
        end_line: usize,
        start_byte: usize,
        end_byte: usize,
    },
    TreeNode {
        node_id: TreeNodeId,
        path: RepoPath,
        hash: crate::store::TreeHash,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum CoverageUnitId {
    Node(TreeNodeId),
    Generated(CoverageBlockLocator),
}

/// One block unit: its content at a span of a file, and whether reviewing it
/// covers that content or its deletion. Records bind only units of the change
/// they review.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct CoverageBlockLocator {
    path: RepoPath,
    hash: crate::store::TreeHash,
    byte_span: ByteSpan,
    change: ReviewedBlockChange,
}

impl CoverageBlockLocator {
    fn new(path: &RepoPath, block: &Block, change: ReviewedBlockChange) -> Self {
        Self {
            path: path.clone(),
            hash: block.hash.clone(),
            byte_span: block.byte_span(),
            change,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CoverageScope {
    Direct,
    Effective,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VerdictRequirement {
    Any,
    ApprovedOnly,
}

#[derive(Debug, Clone)]
pub struct CoveragePolicy {
    pub required_checks: Vec<ReviewCheck>,
    pub min_distinct_identities: usize,
    pub verdict_requirement: VerdictRequirement,
    pub scope: CoverageScope,
}

impl CoveragePolicy {
    pub fn single_review() -> Self {
        Self {
            required_checks: vec![ReviewCheck::review()],
            min_distinct_identities: 1,
            verdict_requirement: VerdictRequirement::ApprovedOnly,
            scope: CoverageScope::Direct,
        }
    }

    pub fn two_person_review() -> Self {
        Self {
            required_checks: vec![ReviewCheck::review()],
            min_distinct_identities: 2,
            verdict_requirement: VerdictRequirement::ApprovedOnly,
            scope: CoverageScope::Direct,
        }
    }

    pub fn with_scope(mut self, scope: CoverageScope) -> Self {
        self.scope = scope;
        self
    }

    fn allows_verdict(&self, verdict: Option<&Verdict>) -> bool {
        match self.verdict_requirement {
            VerdictRequirement::Any => true,
            VerdictRequirement::ApprovedOnly => verdict == Some(&Verdict::Approved),
        }
    }
}

pub struct CoverageIndex<'a> {
    tree: &'a Tree,
    database: &'a ReviewDatabase,
    diagnostics: Vec<CoverageDiagnostic>,
    unit_facts: HashMap<CoverageUnitId, CoverageFacts>,
    block_units: HashMap<CoverageBlockLocator, CoverageUnitId>,
    block_nodes_by_path: HashMap<&'a RepoPath, Vec<&'a TreeNode>>,
    record_bindings: HashMap<String, RecordBinding>,
    /// Byte spans of the block units that have direct records, per path and
    /// change.
    recorded_block_spans_by_path: HashMap<(RepoPath, ReviewedBlockChange), Vec<ByteSpan>>,
    review_units: HashMap<TreeNodeId, Box<[ReviewUnitSpan]>>,
}

impl<'a> CoverageIndex<'a> {
    pub fn build(tree: &'a Tree, database: &'a ReviewDatabase) -> anyhow::Result<Self> {
        let referenced = ReferencedTargets::from_records(database.records());
        let mut lookups = CoverageLookups::from_tree(tree, &referenced);
        let mut coverage = Self {
            tree,
            database,
            diagnostics: Vec::new(),
            unit_facts: HashMap::new(),
            // `block_units` moves out of `lookups` only after deferred
            // child-navigation units are registered; `review_units` is
            // complete once `lookups` is built, so it moves now.
            block_units: HashMap::new(),
            block_nodes_by_path: HashMap::new(),
            record_bindings: HashMap::new(),
            recorded_block_spans_by_path: HashMap::new(),
            review_units: std::mem::take(&mut lookups.review_units),
        };
        let mut diagnostics = Vec::new();
        let mut deferred_block_records = Vec::new();

        for (record_index, record) in database.records().iter().enumerate() {
            let binding = match &record.target {
                ReviewTargetRef::Declaration { .. } => {
                    record.validate().with_context(|| {
                        format!("invalid declaration review record {}", record.id)
                    })?;
                    continue;
                }
                ReviewTargetRef::Block { hash } => {
                    match lookups.bind_block_record_first_pass(record, hash) {
                        FirstPassBlockBinding::Bound(binding) => binding,
                        FirstPassBlockBinding::Deferred => {
                            deferred_block_records.push((record_index, hash));
                            continue;
                        }
                    }
                }
                ReviewTargetRef::File { hash } => lookups.bind_path_target_record(
                    record,
                    hash,
                    &lookups.file_by_path_hash,
                    &lookups.file_by_hash,
                ),
                ReviewTargetRef::Tree { hash } => lookups.bind_path_target_record(
                    record,
                    hash,
                    &lookups.tree_by_path_hash,
                    &lookups.tree_by_hash,
                ),
            };
            coverage.apply_binding(&lookups, record_index, binding, &mut diagnostics);
        }

        // In the TUI, `C` splits any block into its children, even one too
        // short for the default review-unit split, and can split those
        // children again. Approvals of such children target units the default
        // split never produces. Register those units lazily, only under the
        // blocks that contain such a deferred record, then bind only those
        // records again so every earlier binding stays as it was. A located
        // record is deferred whenever its exact lookup misses, before any path
        // fallback, so an identical unit elsewhere in the file cannot capture
        // the approval of a child that only exists once registered.
        let mut expanded_blocks = HashSet::new();

        for (record_index, _) in &deferred_block_records {
            let record = &database.records()[*record_index];

            if let Some(path) = &record.path_hint {
                lookups.register_child_navigation_units(
                    path,
                    record.line_hint,
                    record.reviewed_block_change(),
                    &referenced,
                    &mut expanded_blocks,
                );
            }
        }

        for (record_index, hash) in deferred_block_records {
            let binding = lookups.bind_block_record(&database.records()[record_index], hash);
            coverage.apply_binding(&lookups, record_index, binding, &mut diagnostics);
        }

        diagnostics.sort_by_key(|(record_index, _)| *record_index);
        coverage.diagnostics = diagnostics
            .into_iter()
            .map(|(_, diagnostic)| diagnostic)
            .collect();

        for (unit_id, facts) in &mut coverage.unit_facts {
            facts.finalize(database.records());

            if facts.direct_record_indices.is_empty() {
                continue;
            }

            if let Some(CoverageCandidate::Block {
                path,
                start_byte,
                end_byte,
                ..
            }) = lookups.candidate_descriptions.get(unit_id)
            {
                coverage
                    .recorded_block_spans_by_path
                    .entry((path.clone(), lookups.unit_change(tree, unit_id)))
                    .or_default()
                    .push(ByteSpan::new(*start_byte, *end_byte));
            }
        }

        coverage.block_units = lookups.block_units;
        coverage.block_nodes_by_path = lookups.block_nodes_by_path;

        Ok(coverage)
    }

    fn apply_binding(
        &mut self,
        lookups: &CoverageLookups<'_>,
        record_index: usize,
        binding: Result<RecordBinding, RecordBindingFailure>,
        diagnostics: &mut Vec<(usize, CoverageDiagnostic)>,
    ) {
        match binding {
            Ok(binding) => {
                let facts = self.unit_facts.entry(binding.unit_id.clone()).or_default();
                facts.linked_record_indices.push(record_index);
                facts.direct_record_indices.push(record_index);
                let record_id = self.database.records()[record_index].id.clone();
                self.record_bindings.insert(record_id, binding);
            }
            Err(RecordBindingFailure::Ambiguous {
                record_id,
                candidates,
            }) => {
                for unit_id in &candidates {
                    self.unit_facts
                        .entry(unit_id.clone())
                        .or_default()
                        .linked_record_indices
                        .push(record_index);
                }

                diagnostics.push((
                    record_index,
                    lookups.ambiguous_diagnostic(record_id, candidates),
                ));
            }
            Err(RecordBindingFailure::Unresolved { record_id }) => {
                diagnostics.push((
                    record_index,
                    CoverageDiagnostic::UnresolvedRecord { record_id },
                ));
            }
        }
    }

    /// Whether a record is bound to a block unit of `change` strictly inside
    /// `block`, such as an approval of a child expanded in the TUI. Only then
    /// is it worth splitting `block` into its children to decide whether it is
    /// covered.
    pub fn has_block_records_within(
        &self,
        path: &RepoPath,
        block: &Block,
        change: ReviewedBlockChange,
    ) -> bool {
        self.has_block_records_within_span(path, block.byte_span(), change)
    }

    pub fn has_block_records_within_span(
        &self,
        path: &RepoPath,
        block_span: ByteSpan,
        change: ReviewedBlockChange,
    ) -> bool {
        if self.recorded_block_spans_by_path.is_empty() {
            return false;
        }

        self.recorded_block_spans_by_path
            .get(&(path.clone(), change))
            .is_some_and(|spans| {
                spans
                    .iter()
                    .any(|span| *span != block_span && block_span.contains(span))
            })
    }

    pub fn diagnostics(&self) -> &[CoverageDiagnostic] {
        &self.diagnostics
    }

    pub fn binding_relation_for_record(&self, record_id: &str) -> Option<BindingRelation> {
        self.record_bindings
            .get(record_id)
            .map(|binding| binding.relation.clone())
    }

    pub fn node(&'a self, node_id: TreeNodeId) -> NodeCoverage<'a> {
        NodeCoverage {
            index: self,
            node_id,
        }
    }

    /// Coverage of `block`'s content in `path`.
    pub fn block(&'a self, path: &RepoPath, block: &Block) -> BlockCoverage<'a> {
        self.block_showing(path, block, ReviewedBlockChange::Content)
    }

    /// Coverage of `change` of `block` in `path`: of its content, or of its
    /// deletion.
    pub fn block_showing(
        &'a self,
        path: &RepoPath,
        block: &Block,
        change: ReviewedBlockChange,
    ) -> BlockCoverage<'a> {
        let resolved_node_id = self
            .tree
            .find_block_node(path.as_str(), block)
            .filter(|node_id| self.tree.node(*node_id).change == change);
        let container_node_id = resolved_node_id
            .or_else(|| self.smallest_covering_block_node(path, block, change))
            .or_else(|| self.tree.find_file_by_path(path.as_str()));
        let facts = if self.unit_facts.is_empty() {
            None
        } else {
            let locator = CoverageBlockLocator::new(path, block, change);

            self.block_units
                .get(&locator)
                .and_then(|unit_id| self.unit_facts.get(unit_id))
        };

        BlockCoverage {
            index: self,
            change,
            resolved_node_id,
            container_node_id,
            direct_record_indices: facts
                .map(|facts| facts.direct_record_indices.clone())
                .unwrap_or_default(),
            linked_record_indices: facts
                .map(|facts| facts.linked_record_indices.clone())
                .unwrap_or_default(),
        }
    }

    pub fn direct_latest_for_span(
        &'a self,
        path: &RepoPath,
        hash: &crate::store::TreeHash,
        byte_span: ByteSpan,
        change: ReviewedBlockChange,
        check: &ReviewCheck,
    ) -> Option<LatestVerdict<'a>> {
        if self.unit_facts.is_empty() {
            return None;
        }

        let locator = CoverageBlockLocator {
            path: path.clone(),
            hash: hash.clone(),
            byte_span,
            change,
        };
        let unit_id = self.block_units.get(&locator)?;
        let record_indices = self.direct_record_indices_for_unit(unit_id);
        let record_index = preferred_record_index_for_check(
            self.database.records(),
            record_indices,
            check,
            |record_index| self.binding_relation_for_record_index(record_index),
        )?;

        Some(LatestVerdict::of(self.database.records(), record_index))
    }

    /// The review units that indexing cut from tree block `node_id`, if that
    /// node holds exactly `block` in `language` and split into review units.
    /// Units depend only on the parent's language, kind, span, and exact
    /// content; the hash alone would also match CRLF or trailing-space
    /// variants whose units have different spans.
    pub fn review_units_for(
        &self,
        node_id: TreeNodeId,
        block: &Block,
        language: Language,
    ) -> Option<&[ReviewUnitSpan]> {
        let node = self.tree.node(node_id);
        let indexed = node.block.as_ref()?;
        let same_block = node.language == Some(language)
            && indexed.kind == block.kind
            && indexed.byte_span() == block.byte_span()
            && indexed.content == block.content;

        if !same_block {
            return None;
        }

        self.review_units.get(&node_id).map(Box::as_ref)
    }

    /// `node_id` and the nodes enclosing it, nearest first, whose reviews cover
    /// the same change: a deleted block is enclosed only by the deleted blocks
    /// it was removed with, never by the content around it (approving that
    /// content says nothing about the removal).
    fn enclosing_units(
        &self,
        node_id: TreeNodeId,
        change: ReviewedBlockChange,
    ) -> impl Iterator<Item = TreeNodeId> + '_ {
        std::iter::successors(Some(node_id), move |&id| self.tree.parent(id))
            .take_while(move |ancestor_id| self.tree.node(*ancestor_id).change == change)
    }

    pub fn subtree(&'a self, node_id: TreeNodeId) -> SubtreeCoverage<'a> {
        SubtreeCoverage {
            index: self,
            root_id: node_id,
        }
    }

    pub fn is_container_block_node(&self, node_id: TreeNodeId) -> bool {
        self.tree.is_container_block(node_id)
    }

    fn direct_record_indices_for_node(&self, node_id: TreeNodeId) -> &[usize] {
        self.direct_record_indices_for_unit(&CoverageUnitId::Node(node_id))
    }

    fn linked_record_indices_for_node(&self, node_id: TreeNodeId) -> &[usize] {
        self.linked_record_indices_for_unit(&CoverageUnitId::Node(node_id))
    }

    fn direct_record_indices_for_unit(&self, unit_id: &CoverageUnitId) -> &[usize] {
        self.unit_facts
            .get(unit_id)
            .map_or(&[], |facts| facts.direct_record_indices.as_slice())
    }

    fn linked_record_indices_for_unit(&self, unit_id: &CoverageUnitId) -> &[usize] {
        self.unit_facts
            .get(unit_id)
            .map_or(&[], |facts| facts.linked_record_indices.as_slice())
    }

    fn latest_record_index_for_node(
        &self,
        node_id: TreeNodeId,
        check: &ReviewCheck,
    ) -> Option<usize> {
        preferred_record_index_for_check(
            self.database.records(),
            self.direct_record_indices_for_node(node_id),
            check,
            |record_index| self.binding_relation_for_record_index(record_index),
        )
    }

    fn smallest_covering_block_node(
        &self,
        path: &RepoPath,
        block: &Block,
        change: ReviewedBlockChange,
    ) -> Option<TreeNodeId> {
        self.block_nodes_by_path
            .get(path)?
            .iter()
            .filter(|node| node.change == change)
            .filter_map(|node| {
                let candidate = node.block.as_ref()?;
                let byte_span = candidate.byte_span();

                if byte_span.contains(&block.byte_span()) {
                    Some((
                        node.id,
                        byte_span.len(),
                        byte_span.start_byte,
                        byte_span.end_byte,
                    ))
                } else {
                    None
                }
            })
            .min_by_key(|(_, len, start, end)| (*len, *start, *end))
            .map(|(node_id, _, _, _)| node_id)
    }

    fn binding_relation_for_record_index(&self, record_index: usize) -> Option<BindingRelation> {
        let record_id = &self.database.records()[record_index].id;
        self.binding_relation_for_record(record_id)
    }
}

pub struct NodeCoverage<'a> {
    index: &'a CoverageIndex<'a>,
    node_id: TreeNodeId,
}

impl<'a> NodeCoverage<'a> {
    pub fn linked_records(&self) -> Vec<&'a Record> {
        self.linked_record_indices_for_node(self.node_id)
            .iter()
            .map(|&index| &self.index.database.records()[index])
            .collect()
    }

    pub fn direct_records(&self) -> Vec<&'a Record> {
        self.record_indices_for_node(self.node_id)
            .iter()
            .map(|&index| &self.index.database.records()[index])
            .collect()
    }

    pub fn effective_records(&self) -> Vec<&'a Record> {
        let mut record_indices = Vec::new();

        for ancestor_id in self.enclosing_units() {
            record_indices.extend_from_slice(self.record_indices_for_node(ancestor_id));
        }

        sort_record_indices(record_indices, self.index.database.records())
            .into_iter()
            .map(|index| &self.index.database.records()[index])
            .collect()
    }

    pub fn direct_latest_for(&self, check: &ReviewCheck) -> Option<LatestVerdict<'a>> {
        if self.index.unit_facts.is_empty() {
            return None;
        }

        let record_index = self
            .index
            .latest_record_index_for_node(self.node_id, check)?;

        Some(LatestVerdict::of(
            self.index.database.records(),
            record_index,
        ))
    }

    pub fn direct_latest_verdict_for(&self, check: &ReviewCheck) -> Option<&'a Verdict> {
        self.direct_latest_for(check).map(|latest| latest.verdict)
    }

    pub fn effective_latest_verdict_for(&self, check: &ReviewCheck) -> Option<&'a Verdict> {
        if self.index.unit_facts.is_empty() {
            return None;
        }

        let records = self.index.database.records();
        let record_index = effective_record_index(
            records,
            self.enclosing_units()
                .map(|ancestor_id| self.index.latest_record_index_for_node(ancestor_id, check)),
        )?;

        Some(&records[record_index].verdict)
    }

    fn enclosing_units(&self) -> impl Iterator<Item = TreeNodeId> + 'a {
        let index = self.index;
        index.enclosing_units(self.node_id, index.tree.node(self.node_id).change)
    }

    pub fn direct_distinct_identity_count(&self, check: &ReviewCheck) -> usize {
        self.index
            .unit_facts
            .get(&CoverageUnitId::Node(self.node_id))
            .and_then(|facts| facts.direct_identities_by_check.get(check))
            .map_or(0, HashSet::len)
    }

    pub fn effective_distinct_identity_count(&self, check: &ReviewCheck) -> usize {
        let mut identities = HashSet::new();

        for ancestor_id in self.enclosing_units() {
            let Some(facts) = self
                .index
                .unit_facts
                .get(&CoverageUnitId::Node(ancestor_id))
            else {
                continue;
            };

            let Some(check_identities) = facts.direct_identities_by_check.get(check) else {
                continue;
            };

            identities.extend(check_identities.iter().cloned());
        }

        identities.len()
    }

    fn direct_distinct_identity_count_matching(
        &self,
        check: &ReviewCheck,
        verdict_requirement: VerdictRequirement,
    ) -> usize {
        distinct_identity_count_matching(
            self.index
                .direct_record_indices_for_node(self.node_id)
                .iter()
                .map(|&index| &self.index.database.records()[index]),
            check,
            verdict_requirement,
        )
    }

    fn effective_distinct_identity_count_matching(
        &self,
        check: &ReviewCheck,
        verdict_requirement: VerdictRequirement,
    ) -> usize {
        distinct_identity_count_matching(
            self.effective_records().into_iter(),
            check,
            verdict_requirement,
        )
    }

    pub fn is_well_reviewed(&self, policy: &CoveragePolicy) -> bool {
        policy.required_checks.iter().all(|check| {
            let (verdict, identity_count) = match policy.scope {
                CoverageScope::Direct => (
                    self.direct_latest_verdict_for(check),
                    self.direct_distinct_identity_count_matching(check, policy.verdict_requirement),
                ),
                CoverageScope::Effective => (
                    self.effective_latest_verdict_for(check),
                    self.effective_distinct_identity_count_matching(
                        check,
                        policy.verdict_requirement,
                    ),
                ),
            };

            policy.allows_verdict(verdict) && identity_count >= policy.min_distinct_identities
        })
    }

    fn record_indices_for_node(&self, node_id: TreeNodeId) -> &'a [usize] {
        self.index.direct_record_indices_for_node(node_id)
    }

    fn linked_record_indices_for_node(&self, node_id: TreeNodeId) -> &'a [usize] {
        self.index.linked_record_indices_for_node(node_id)
    }
}

pub struct BlockCoverage<'a> {
    index: &'a CoverageIndex<'a>,
    change: ReviewedBlockChange,
    resolved_node_id: Option<TreeNodeId>,
    container_node_id: Option<TreeNodeId>,
    direct_record_indices: Vec<usize>,
    linked_record_indices: Vec<usize>,
}

impl<'a> BlockCoverage<'a> {
    pub fn resolved_node_id(&self) -> Option<TreeNodeId> {
        self.resolved_node_id
    }

    pub fn direct_records(&self) -> Vec<&'a Record> {
        self.direct_record_indices
            .iter()
            .map(|index| &self.index.database.records()[*index])
            .collect()
    }

    pub fn linked_records(&self) -> Vec<&'a Record> {
        self.linked_record_indices
            .iter()
            .map(|index| &self.index.database.records()[*index])
            .collect()
    }

    pub fn effective_records(&self) -> Vec<&'a Record> {
        let mut record_indices = self.direct_record_indices.clone();

        for ancestor_id in self.enclosing_units(self.resolved_node_id.or(self.container_node_id)) {
            record_indices
                .extend_from_slice(self.index.direct_record_indices_for_node(ancestor_id));
        }

        unique_sorted_record_indices(record_indices, self.index.database.records())
            .into_iter()
            .map(|index| &self.index.database.records()[index])
            .collect()
    }

    pub fn direct_latest_verdict_for(&self, check: &ReviewCheck) -> Option<&'a Verdict> {
        self.direct_latest_for(check).map(|latest| latest.verdict)
    }

    /// The block's own latest verdict for `check` and when it was recorded.
    pub fn direct_latest_for(&self, check: &ReviewCheck) -> Option<LatestVerdict<'a>> {
        let record_index = self.direct_latest_record_index(check)?;

        Some(LatestVerdict::of(
            self.index.database.records(),
            record_index,
        ))
    }

    pub fn effective_latest_verdict_for(&self, check: &ReviewCheck) -> Option<&'a Verdict> {
        let records = self.index.database.records();
        let enclosing = self
            .enclosing_units(self.container_node_id)
            .map(|ancestor_id| self.index.latest_record_index_for_node(ancestor_id, check));
        let record_index = effective_record_index(
            records,
            std::iter::once(self.direct_latest_record_index(check)).chain(enclosing),
        )?;

        Some(&records[record_index].verdict)
    }

    /// The units enclosing the block from `node_id` outward that review the
    /// block's change.
    fn enclosing_units(
        &self,
        node_id: Option<TreeNodeId>,
    ) -> impl Iterator<Item = TreeNodeId> + 'a {
        let index = self.index;
        let change = self.change;

        node_id
            .into_iter()
            .flat_map(move |node_id| index.enclosing_units(node_id, change))
    }

    fn direct_latest_record_index(&self, check: &ReviewCheck) -> Option<usize> {
        preferred_record_index_for_check(
            self.index.database.records(),
            &self.direct_record_indices,
            check,
            |record_index| self.index.binding_relation_for_record_index(record_index),
        )
    }

    pub fn direct_distinct_identity_count(&self, check: &ReviewCheck) -> usize {
        self.direct_records()
            .into_iter()
            .filter(|record| &record.check == check)
            .map(|record| identity_key(&record.identity))
            .collect::<HashSet<_>>()
            .len()
    }

    pub fn effective_distinct_identity_count(&self, check: &ReviewCheck) -> usize {
        self.effective_records()
            .into_iter()
            .filter(|record| &record.check == check)
            .map(|record| identity_key(&record.identity))
            .collect::<HashSet<_>>()
            .len()
    }

    fn direct_distinct_identity_count_matching(
        &self,
        check: &ReviewCheck,
        verdict_requirement: VerdictRequirement,
    ) -> usize {
        distinct_identity_count_matching(
            self.direct_records().into_iter(),
            check,
            verdict_requirement,
        )
    }

    fn effective_distinct_identity_count_matching(
        &self,
        check: &ReviewCheck,
        verdict_requirement: VerdictRequirement,
    ) -> usize {
        distinct_identity_count_matching(
            self.effective_records().into_iter(),
            check,
            verdict_requirement,
        )
    }

    pub fn is_well_reviewed(&self, policy: &CoveragePolicy) -> bool {
        policy.required_checks.iter().all(|check| {
            let (verdict, identity_count) = match policy.scope {
                CoverageScope::Direct => (
                    self.direct_latest_verdict_for(check),
                    self.direct_distinct_identity_count_matching(check, policy.verdict_requirement),
                ),
                CoverageScope::Effective => (
                    self.effective_latest_verdict_for(check),
                    self.effective_distinct_identity_count_matching(
                        check,
                        policy.verdict_requirement,
                    ),
                ),
            };

            policy.allows_verdict(verdict) && identity_count >= policy.min_distinct_identities
        })
    }
}

pub struct SubtreeCoverage<'a> {
    index: &'a CoverageIndex<'a>,
    root_id: TreeNodeId,
}

impl<'a> SubtreeCoverage<'a> {
    pub fn descendant_block_nodes(&self) -> Vec<TreeNodeId> {
        let mut descendants = Vec::new();
        let mut stack = self
            .index
            .tree
            .node(self.root_id)
            .children
            .iter()
            .rev()
            .copied()
            .collect::<Vec<_>>();

        while let Some(node_id) = stack.pop() {
            let node = self.index.tree.node(node_id);

            for child_id in node.children.iter().rev() {
                stack.push(*child_id);
            }

            if matches!(node.kind, TreeNodeKind::Block) {
                descendants.push(node_id);
            }
        }

        descendants
    }

    pub fn all_descendant_blocks_well_reviewed(&self, policy: &CoveragePolicy) -> bool {
        self.descendant_block_nodes()
            .into_iter()
            .all(|node_id| self.index.node(node_id).is_well_reviewed(policy))
    }
}

#[derive(Debug, Clone)]
struct RecordBinding {
    unit_id: CoverageUnitId,
    relation: BindingRelation,
}

#[derive(Debug)]
enum RecordBindingFailure {
    Ambiguous {
        record_id: String,
        candidates: Vec<CoverageUnitId>,
    },
    Unresolved {
        record_id: String,
    },
}

enum FirstPassBlockBinding {
    Bound(Result<RecordBinding, RecordBindingFailure>),
    /// Bound once child-navigation units are registered.
    Deferred,
}

#[derive(Debug, Default)]
struct CoverageFacts {
    linked_record_indices: Vec<usize>,
    direct_record_indices: Vec<usize>,
    direct_identities_by_check: HashMap<ReviewCheck, HashSet<String>>,
}

impl CoverageFacts {
    fn finalize(&mut self, records: &[Record]) {
        self.linked_record_indices =
            sort_record_indices(self.linked_record_indices.clone(), records);
        self.direct_record_indices =
            sort_record_indices(self.direct_record_indices.clone(), records);

        for record_index in &self.direct_record_indices {
            let record = &records[*record_index];
            self.direct_identities_by_check
                .entry(record.check.clone())
                .or_default()
                .insert(identity_key(&record.identity));
        }
    }
}

/// Block lookup keys lead with the reviewed change, so a record only ever finds
/// units of the change it reviews.
type BlockExactKey = (ReviewedBlockChange, RepoPath, crate::store::TreeHash, u32);
type BlockPathHashKey = (ReviewedBlockChange, RepoPath, crate::store::TreeHash);
type BlockHashKey = (ReviewedBlockChange, crate::store::TreeHash);

struct ReferencedTargets<'a> {
    block_hashes: HashSet<&'a crate::store::TreeHash>,
    block_paths: HashSet<&'a RepoPath>,
    has_hash_only_block_records: bool,
    file_hashes: HashSet<&'a crate::store::TreeHash>,
    tree_hashes: HashSet<&'a crate::store::TreeHash>,
}

impl<'a> ReferencedTargets<'a> {
    fn from_records(records: &'a [Record]) -> Self {
        let mut referenced = Self {
            block_hashes: HashSet::new(),
            block_paths: HashSet::new(),
            has_hash_only_block_records: false,
            file_hashes: HashSet::new(),
            tree_hashes: HashSet::new(),
        };

        for record in records {
            match &record.target {
                ReviewTargetRef::Block { hash } => {
                    referenced.block_hashes.insert(hash);

                    match &record.path_hint {
                        Some(path) => {
                            referenced.block_paths.insert(path);
                        }
                        None => {
                            referenced.has_hash_only_block_records = true;
                        }
                    }
                }
                ReviewTargetRef::File { hash } => {
                    referenced.file_hashes.insert(hash);
                }
                ReviewTargetRef::Tree { hash } => {
                    referenced.tree_hashes.insert(hash);
                }
                ReviewTargetRef::Declaration { .. } => {}
            }
        }

        referenced
    }

    fn may_match_block_in_path(&self, path: &RepoPath) -> bool {
        self.has_hash_only_block_records || self.block_paths.contains(path)
    }
}

#[derive(Debug, Default)]
struct CoverageLookups<'a> {
    block_units: HashMap<CoverageBlockLocator, CoverageUnitId>,
    block_nodes_by_path: HashMap<&'a RepoPath, Vec<&'a TreeNode>>,
    block_exact: HashMap<BlockExactKey, Vec<CoverageUnitId>>,
    block_by_path_hash: HashMap<BlockPathHashKey, Vec<CoverageUnitId>>,
    block_by_hash: HashMap<BlockHashKey, Vec<CoverageUnitId>>,
    file_by_path_hash: HashMap<(RepoPath, crate::store::TreeHash), Vec<CoverageUnitId>>,
    file_by_hash: HashMap<crate::store::TreeHash, Vec<CoverageUnitId>>,
    tree_by_path_hash: HashMap<(RepoPath, crate::store::TreeHash), Vec<CoverageUnitId>>,
    tree_by_hash: HashMap<crate::store::TreeHash, Vec<CoverageUnitId>>,
    candidate_descriptions: HashMap<CoverageUnitId, CoverageCandidate>,
    /// Review units cut from each tree block, kept for review to reuse.
    review_units: HashMap<TreeNodeId, Box<[ReviewUnitSpan]>>,
}

impl<'a> CoverageLookups<'a> {
    fn from_tree(tree: &'a Tree, referenced: &ReferencedTargets<'_>) -> Self {
        let mut lookups = Self::default();

        for node in tree.nodes() {
            match node.kind {
                TreeNodeKind::Block => {
                    // Keep node-vector order: equal containing spans select the
                    // first inserted node, which need not be first in a
                    // traversal.
                    lookups
                        .block_nodes_by_path
                        .entry(&node.path)
                        .or_default()
                        .push(node);

                    if referenced.block_hashes.contains(&node.hash)
                        && referenced.may_match_block_in_path(&node.path)
                    {
                        lookups.register_tree_block(node);
                    }
                }
                TreeNodeKind::File => {
                    if referenced.file_hashes.contains(&node.hash) {
                        let unit_id = lookups.register_tree_node(node);
                        push_lookup(
                            &mut lookups.file_by_path_hash,
                            (node.path.clone(), node.hash.clone()),
                            unit_id.clone(),
                        );
                        push_lookup(&mut lookups.file_by_hash, node.hash.clone(), unit_id);
                    }
                }
                TreeNodeKind::Root | TreeNodeKind::Directory => {
                    if referenced.tree_hashes.contains(&node.hash) {
                        let unit_id = lookups.register_tree_node(node);
                        push_lookup(
                            &mut lookups.tree_by_path_hash,
                            (node.path.clone(), node.hash.clone()),
                            unit_id.clone(),
                        );
                        push_lookup(&mut lookups.tree_by_hash, node.hash.clone(), unit_id);
                    }
                }
            }
        }

        if !referenced.block_hashes.is_empty() {
            for node in tree.nodes() {
                if !referenced.may_match_block_in_path(&node.path) {
                    continue;
                }

                let Some(block) = node.block.as_ref() else {
                    continue;
                };

                let Some(language) = node.language else {
                    continue;
                };

                let Some(units) = sub_splitter::review_unit_spans(block, language) else {
                    continue;
                };

                for unit in &units {
                    if referenced.block_hashes.contains(&unit.hash) {
                        lookups.register_generated_span(&node.path, unit, node.change);
                    }
                }

                lookups.review_units.insert(node.id, units);
            }
        }

        lookups
    }

    fn register_tree_node(&mut self, node: &TreeNode) -> CoverageUnitId {
        let unit_id = CoverageUnitId::Node(node.id);
        self.candidate_descriptions
            .entry(unit_id.clone())
            .or_insert_with(|| CoverageCandidate::TreeNode {
                node_id: node.id,
                path: node.path.clone(),
                hash: node.hash.clone(),
            });

        unit_id
    }

    fn register_tree_block(&mut self, node: &TreeNode) {
        let Some(block) = node.block.as_ref() else {
            return;
        };

        self.register_block_span_candidate(
            &node.path,
            &block.hash,
            block.start_line,
            block.end_line,
            block.start_byte,
            block.end_byte,
            node.change,
            Some(node.id),
        );
    }

    fn register_generated_block(
        &mut self,
        path: &RepoPath,
        block: &Block,
        change: ReviewedBlockChange,
    ) {
        self.register_block_span_candidate(
            path,
            &block.hash,
            block.start_line,
            block.end_line,
            block.start_byte,
            block.end_byte,
            change,
            None,
        );
    }

    fn register_generated_span(
        &mut self,
        path: &RepoPath,
        span: &ReviewUnitSpan,
        change: ReviewedBlockChange,
    ) {
        self.register_block_span_candidate(
            path,
            &span.hash,
            span.start_line,
            span.end_line,
            span.start_byte,
            span.end_byte,
            change,
            None,
        );
    }

    /// The change a unit's review covers.
    fn unit_change(&self, tree: &Tree, unit_id: &CoverageUnitId) -> ReviewedBlockChange {
        match unit_id {
            CoverageUnitId::Node(node_id) => tree.node(*node_id).change,
            CoverageUnitId::Generated(locator) => locator.change,
        }
    }

    /// Registers the child-navigation units (what the TUI's `C` reveals) that
    /// some record references. It starts from the tree blocks in `path` that
    /// review `change` and contain `line` (all of them when `line` is `None`),
    /// and recurses into children that also contain `line`. `expanded_blocks`
    /// keeps a block from being split again for another record.
    fn register_child_navigation_units(
        &mut self,
        path: &RepoPath,
        line: Option<u32>,
        change: ReviewedBlockChange,
        referenced: &ReferencedTargets<'_>,
        expanded_blocks: &mut HashSet<CoverageBlockLocator>,
    ) {
        let mut pending = self
            .block_nodes_by_path
            .get(path)
            .into_iter()
            .flatten()
            .filter(|node| node.change == change)
            .filter_map(|node| Some((node.block.clone()?, node.language?)))
            .filter(|(block, _)| block_contains_line(block, line))
            .collect::<Vec<_>>();

        while let Some((block, language)) = pending.pop() {
            if !expanded_blocks.insert(CoverageBlockLocator::new(path, &block, change)) {
                continue;
            }

            let Ok(split) = sub_splitter::child_navigation_split(&block, language) else {
                continue;
            };

            for child in split.blocks {
                if referenced.block_hashes.contains(&child.hash) {
                    self.register_generated_block(path, &child, change);
                }

                if block_contains_line(&child, line) {
                    pending.push((child, language));
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn register_block_span_candidate(
        &mut self,
        path: &RepoPath,
        hash: &crate::store::TreeHash,
        start_line: usize,
        end_line: usize,
        start_byte: usize,
        end_byte: usize,
        change: ReviewedBlockChange,
        tree_node_id: Option<TreeNodeId>,
    ) {
        let locator = CoverageBlockLocator {
            path: path.clone(),
            hash: hash.clone(),
            byte_span: ByteSpan::new(start_byte, end_byte),
            change,
        };

        if self.block_units.contains_key(&locator) {
            return;
        }

        let unit_id = match tree_node_id {
            Some(node_id) => CoverageUnitId::Node(node_id),
            None => CoverageUnitId::Generated(locator.clone()),
        };
        self.block_units.insert(locator, unit_id.clone());
        self.candidate_descriptions.insert(
            unit_id.clone(),
            CoverageCandidate::Block {
                path: path.clone(),
                hash: hash.clone(),
                start_line,
                end_line,
                start_byte,
                end_byte,
            },
        );

        if let Ok(start_line) = u32::try_from(start_line) {
            push_lookup(
                &mut self.block_exact,
                (change, path.clone(), hash.clone(), start_line),
                unit_id.clone(),
            );
        }

        push_lookup(
            &mut self.block_by_path_hash,
            (change, path.clone(), hash.clone()),
            unit_id.clone(),
        );
        push_lookup(&mut self.block_by_hash, (change, hash.clone()), unit_id);
    }

    /// Binds a block record before child-navigation units exist. A record
    /// with both a path and a line binds only by exact lookup in this pass; on
    /// a miss it is deferred until those units exist, because it may target a
    /// child expanded in the TUI, so it never falls back to an identical unit
    /// elsewhere in the file. Every other record goes through all the
    /// fallbacks, and is deferred only when it has a path hint and resolves
    /// nowhere.
    fn bind_block_record_first_pass(
        &self,
        record: &Record,
        hash: &crate::store::TreeHash,
    ) -> FirstPassBlockBinding {
        match self.bind_exact_block_record(record, hash) {
            Some(binding) => FirstPassBlockBinding::Bound(binding),
            None if record.line_hint.is_some() && record.path_hint.is_some() => {
                FirstPassBlockBinding::Deferred
            }
            None => match self.bind_block_record(record, hash) {
                Err(RecordBindingFailure::Unresolved { .. }) if record.path_hint.is_some() => {
                    FirstPassBlockBinding::Deferred
                }
                binding => FirstPassBlockBinding::Bound(binding),
            },
        }
    }

    fn bind_block_record(
        &self,
        record: &Record,
        hash: &crate::store::TreeHash,
    ) -> Result<RecordBinding, RecordBindingFailure> {
        if let Some(binding) = self.bind_exact_block_record(record, hash) {
            return binding;
        }

        if let Some(path_hint) = &record.path_hint {
            let candidates = unique_unit_candidates(
                self.block_by_path_hash
                    .get(&(
                        record.reviewed_block_change(),
                        path_hint.clone(),
                        hash.clone(),
                    ))
                    .cloned()
                    .unwrap_or_default(),
            );

            match candidates.as_slice() {
                [unit_id] => {
                    return Ok(RecordBinding {
                        unit_id: unit_id.clone(),
                        relation: BindingRelation::PathScoped,
                    });
                }
                [] => {
                    return Err(RecordBindingFailure::Unresolved {
                        record_id: record.id.clone(),
                    });
                }
                _ => return Err(self.ambiguous_failure(record, candidates)),
            }
        }

        let candidates = unique_unit_candidates(
            self.block_by_hash
                .get(&(record.reviewed_block_change(), hash.clone()))
                .cloned()
                .unwrap_or_default(),
        );

        match candidates.as_slice() {
            [unit_id] => Ok(RecordBinding {
                unit_id: unit_id.clone(),
                relation: BindingRelation::HashOnly,
            }),
            [] => Err(RecordBindingFailure::Unresolved {
                record_id: record.id.clone(),
            }),
            _ => Err(self.ambiguous_failure(record, candidates)),
        }
    }

    /// The binding of a record with a path and line to the units starting on
    /// that line with its hash, or `None` when no such unit exists.
    fn bind_exact_block_record(
        &self,
        record: &Record,
        hash: &crate::store::TreeHash,
    ) -> Option<Result<RecordBinding, RecordBindingFailure>> {
        let (Some(path_hint), Some(line_hint)) = (&record.path_hint, record.line_hint) else {
            return None;
        };

        let candidates = unique_unit_candidates(
            self.block_exact
                .get(&(
                    record.reviewed_block_change(),
                    path_hint.clone(),
                    hash.clone(),
                    line_hint,
                ))
                .cloned()
                .unwrap_or_default(),
        );

        match candidates.as_slice() {
            [] => None,
            [unit_id] => Some(Ok(RecordBinding {
                unit_id: unit_id.clone(),
                relation: BindingRelation::Exact,
            })),
            _ => Some(Err(self.ambiguous_failure(record, candidates))),
        }
    }

    fn bind_path_target_record(
        &self,
        record: &Record,
        hash: &crate::store::TreeHash,
        by_path_hash: &HashMap<(RepoPath, crate::store::TreeHash), Vec<CoverageUnitId>>,
        by_hash: &HashMap<crate::store::TreeHash, Vec<CoverageUnitId>>,
    ) -> Result<RecordBinding, RecordBindingFailure> {
        if let Some(path_hint) = &record.path_hint {
            let candidates = unique_unit_candidates(
                by_path_hash
                    .get(&(path_hint.clone(), hash.clone()))
                    .cloned()
                    .unwrap_or_default(),
            );

            match candidates.as_slice() {
                [unit_id] => {
                    return Ok(RecordBinding {
                        unit_id: unit_id.clone(),
                        relation: BindingRelation::TargetNode,
                    });
                }
                [] => {
                    return Err(RecordBindingFailure::Unresolved {
                        record_id: record.id.clone(),
                    });
                }
                _ => return Err(self.ambiguous_failure(record, candidates)),
            }
        }

        let candidates = unique_unit_candidates(by_hash.get(hash).cloned().unwrap_or_default());

        match candidates.as_slice() {
            [unit_id] => Ok(RecordBinding {
                unit_id: unit_id.clone(),
                relation: BindingRelation::HashOnly,
            }),
            [] => Err(RecordBindingFailure::Unresolved {
                record_id: record.id.clone(),
            }),
            _ => Err(self.ambiguous_failure(record, candidates)),
        }
    }

    fn ambiguous_failure(
        &self,
        record: &Record,
        candidates: Vec<CoverageUnitId>,
    ) -> RecordBindingFailure {
        RecordBindingFailure::Ambiguous {
            record_id: record.id.clone(),
            candidates,
        }
    }

    fn ambiguous_diagnostic(
        &self,
        record_id: String,
        candidate_unit_ids: Vec<CoverageUnitId>,
    ) -> CoverageDiagnostic {
        let candidates = candidate_unit_ids
            .into_iter()
            .map(|unit_id| {
                self.candidate_descriptions
                    .get(&unit_id)
                    .cloned()
                    .unwrap_or_else(|| {
                        panic!("coverage candidate missing description for {unit_id:?}")
                    })
            })
            .collect();

        CoverageDiagnostic::AmbiguousRecord {
            record_id,
            candidates,
        }
    }
}

fn push_lookup<K>(entries: &mut HashMap<K, Vec<CoverageUnitId>>, key: K, unit_id: CoverageUnitId)
where
    K: Eq + std::hash::Hash,
{
    entries.entry(key).or_default().push(unit_id);
}

fn sort_record_indices(mut record_indices: Vec<usize>, records: &[Record]) -> Vec<usize> {
    record_indices.sort_by_key(|record_index| {
        let record = &records[*record_index];
        (record.timestamp, *record_index)
    });

    record_indices
}

fn unique_sorted_record_indices(record_indices: Vec<usize>, records: &[Record]) -> Vec<usize> {
    let mut sorted = sort_record_indices(record_indices, records);
    sorted.dedup();
    sorted
}

fn unique_unit_candidates(unit_ids: Vec<CoverageUnitId>) -> Vec<CoverageUnitId> {
    let mut seen = HashSet::new();

    unit_ids
        .into_iter()
        .filter(|unit_id| seen.insert(unit_id.clone()))
        .collect()
}

fn preferred_record_index_for_check<F>(
    records: &[Record],
    record_indices: &[usize],
    check: &ReviewCheck,
    relation_for_record: F,
) -> Option<usize>
where
    F: Fn(usize) -> Option<BindingRelation>,
{
    record_indices
        .iter()
        .copied()
        .filter(|record_index| {
            &records[*record_index].check == check && relation_for_record(*record_index).is_some()
        })
        .max_by_key(|record_index| RecordOrder::of(records, *record_index))
}

/// When a record was made: its timestamp, then its position in the store
/// for records made in the same instant. A greater order is newer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct RecordOrder {
    timestamp: i64,
    position: usize,
}

impl RecordOrder {
    fn of(records: &[Record], position: usize) -> Self {
        Self {
            timestamp: records[position].timestamp,
            position,
        }
    }
}

/// A unit's latest verdict for a check and when it was recorded.
#[derive(Debug, Clone, Copy)]
pub struct LatestVerdict<'a> {
    pub verdict: &'a Verdict,
    pub order: RecordOrder,
}

impl<'a> LatestVerdict<'a> {
    fn of(records: &'a [Record], position: usize) -> Self {
        Self {
            verdict: &records[position].verdict,
            order: RecordOrder::of(records, position),
        }
    }
}

/// The record that decides a unit's effective verdict, from the latest
/// records of the unit and of each unit enclosing it, nearest first: the
/// nearest latest record wins unless it is a comment or rejection and an
/// enclosing unit has a newer approval. A file approval made after a comment
/// on (or a rejection of) a block in it therefore covers the block, while a
/// block verdict made after the file approval still overrides it.
fn effective_record_index(
    records: &[Record],
    latest_nearest_first: impl IntoIterator<Item = Option<usize>>,
) -> Option<usize> {
    latest_nearest_first
        .into_iter()
        .flatten()
        .reduce(|effective, enclosing| {
            match (&records[effective].verdict, &records[enclosing].verdict) {
                (Verdict::Approved, _) | (_, Verdict::Comment | Verdict::Rejected) => effective,
                (Verdict::Comment | Verdict::Rejected, Verdict::Approved)
                    if RecordOrder::of(records, enclosing)
                        > RecordOrder::of(records, effective) =>
                {
                    enclosing
                }
                (Verdict::Comment | Verdict::Rejected, Verdict::Approved) => effective,
            }
        })
}

/// Whether `line` (a record's line hint) falls on `block`'s lines; no hint
/// matches every block.
fn block_contains_line(block: &Block, line: Option<u32>) -> bool {
    match line.map(usize::try_from) {
        None => true,
        Some(Ok(line)) => {
            block.start_line == line || (block.start_line..block.end_line).contains(&line)
        }
        Some(Err(_)) => false,
    }
}

fn identity_key(identity: &Identity) -> String {
    match identity {
        Identity::Email { email } => email.trim().to_ascii_lowercase(),
    }
}

fn distinct_identity_count_matching<'a>(
    records: impl Iterator<Item = &'a Record>,
    check: &ReviewCheck,
    verdict_requirement: VerdictRequirement,
) -> usize {
    let mut latest_by_identity = HashMap::new();

    for (position, record) in records.enumerate() {
        if &record.check != check {
            continue;
        }

        latest_by_identity
            .entry(identity_key(&record.identity))
            .and_modify(|(best_position, best_record): &mut (usize, &Record)| {
                if (record.timestamp, position) > (best_record.timestamp, *best_position) {
                    *best_position = position;
                    *best_record = record;
                }
            })
            .or_insert((position, record));
    }

    latest_by_identity
        .values()
        .filter(|(_, record)| record_matches_review_requirement(record, check, verdict_requirement))
        .count()
}

fn record_matches_review_requirement(
    record: &Record,
    check: &ReviewCheck,
    verdict_requirement: VerdictRequirement,
) -> bool {
    &record.check == check
        && match verdict_requirement {
            VerdictRequirement::Any => true,
            VerdictRequirement::ApprovedOnly => record.verdict == Verdict::Approved,
        }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::analysis::Language;
    use crate::block::{Block, BlockKind, ByteSpan, LineSpan};
    use crate::hashing::{BytesHash, TreeHash};
    use crate::repo_path::RepoPath;
    use crate::store::{
        BlockState, CommitId, Identity, Record, RepoRef, ReviewTargetRef, VcsSystem,
    };
    use crate::tree::TreeBuilder;

    fn test_block_at(
        content: String,
        kind: BlockKind,
        start_line: usize,
        end_line: usize,
        start_byte: usize,
    ) -> Block {
        let end_byte = start_byte
            .checked_add(content.len())
            .unwrap_or_else(|| panic!("test block byte end overflow"));

        Block::new(
            content,
            kind,
            LineSpan::new(start_line, end_line),
            ByteSpan::new(start_byte, end_byte),
        )
    }

    fn test_block(content: String, kind: BlockKind, start_line: usize, end_line: usize) -> Block {
        let start_byte = start_line;
        test_block_at(content, kind, start_line, end_line, start_byte)
    }

    fn single_block_tree(source: &str, kind: BlockKind) -> (Tree, Block) {
        let block = Block::new(
            source.to_string(),
            kind,
            LineSpan::new(0, source.lines().count()),
            ByteSpan::new(0, source.len()),
        );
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
            kind.as_str().to_string(),
            "src/lib.rs".to_string(),
            block.clone(),
            Language::Rust,
        );

        (builder.finalize(), block)
    }

    fn approved_child_records(children: &[Block]) -> Vec<Record> {
        children
            .iter()
            .enumerate()
            .map(|(index, child)| {
                approved_block_record(
                    &format!("child-{index}"),
                    child.hash.clone(),
                    "src/lib.rs",
                    u32::try_from(child.start_line).unwrap(),
                    "a@example.com",
                    i64::try_from(index).unwrap(),
                )
            })
            .collect()
    }

    #[test]
    fn approvals_of_tui_expanded_children_of_short_block_bind() {
        let (tree, function) = single_block_tree(
            "fn helper() {\n    let a = 1;\n    let b = 2;\n\n    a + b\n}\n",
            BlockKind::Function,
        );
        let children = sub_splitter::child_navigation_split(&function, Language::Rust)
            .unwrap()
            .blocks;
        assert!(children.len() > 1, "expected TUI children: {children:?}");
        let database = ReviewDatabase::from_records(approved_child_records(&children));
        let coverage = CoverageIndex::build(&tree, &database).unwrap();
        let path = RepoPath::new("src/lib.rs").unwrap();

        assert_eq!(coverage.diagnostics(), &[]);

        for child in &children {
            assert_eq!(
                coverage
                    .block(&path, child)
                    .direct_latest_verdict_for(&ReviewCheck::review()),
                Some(&Verdict::Approved),
                "child {child:?}"
            );
        }

        assert!(coverage.has_block_records_within(&path, &function, ReviewedBlockChange::Content));
    }

    #[test]
    fn approvals_of_tui_expanded_grandchildren_bind() {
        let (tree, impl_block) = single_block_tree(
            "impl Foo {\n    fn a(&self) {\n        one();\n\n        two();\n    }\n}\n",
            BlockKind::Impl,
        );
        let units = sub_splitter::child_navigation_split(&impl_block, Language::Rust)
            .unwrap()
            .blocks;

        let [method] = units
            .iter()
            .filter(|unit| unit.kind == BlockKind::Method)
            .collect::<Vec<_>>()[..]
        else {
            panic!("expected one method child: {units:?}");
        };

        let grandchildren = sub_splitter::child_navigation_split(method, Language::Rust)
            .unwrap()
            .blocks;
        assert!(
            grandchildren.len() > 1,
            "expected grandchildren: {grandchildren:?}"
        );
        let database = ReviewDatabase::from_records(approved_child_records(&grandchildren));
        let coverage = CoverageIndex::build(&tree, &database).unwrap();
        let path = RepoPath::new("src/lib.rs").unwrap();

        assert_eq!(coverage.diagnostics(), &[]);

        for grandchild in &grandchildren {
            assert_eq!(
                coverage
                    .block(&path, grandchild)
                    .direct_latest_verdict_for(&ReviewCheck::review()),
                Some(&Verdict::Approved),
                "grandchild {grandchild:?}"
            );
        }

        assert!(coverage.has_block_records_within(&path, method, ReviewedBlockChange::Content));
        assert!(!coverage.has_block_records_within(
            &path,
            &grandchildren[0],
            ReviewedBlockChange::Content
        ));
    }

    fn sequential_function_tree(sources: &[&str]) -> (Tree, Vec<Block>) {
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
        let mut start_line = 0;
        let mut start_byte = 0;
        let mut blocks = Vec::new();

        for (index, source) in sources.iter().enumerate() {
            let end_line = start_line + source.lines().count();
            let block = test_block_at(
                (*source).to_string(),
                BlockKind::Function,
                start_line,
                end_line,
                start_byte,
            );
            start_line = end_line;
            start_byte = block.end_byte;
            builder.add_block(
                file,
                format!("function-{index}"),
                "src/lib.rs".to_string(),
                block.clone(),
                Language::Rust,
            );
            blocks.push(block);
        }

        (builder.finalize(), blocks)
    }

    #[test]
    fn approvals_of_tui_expanded_children_bind_despite_identical_unit_elsewhere() {
        let steps = (1..=30)
            .map(|step| format!("    step_{step:02}();\n"))
            .collect::<String>();
        let long = format!("fn long() -> Result<()> {{\n{steps}\n    Ok(())\n}}\n");
        let short = "fn short() -> Result<()> {\n    let a = 1;\n    let b = 2;\n\n    Ok(())\n}\n";
        let (tree, blocks) = sequential_function_tree(&[&long, short]);

        let [long_block, short_block] = &blocks[..] else {
            panic!("expected two functions");
        };

        let long_units = sub_splitter::split_result(long_block, Language::Rust)
            .unwrap()
            .blocks;
        let children = sub_splitter::child_navigation_split(short_block, Language::Rust)
            .unwrap()
            .blocks;
        let last_child = children
            .last()
            .unwrap_or_else(|| panic!("expected children of the short function"));
        let shared_unit = long_units
            .iter()
            .find(|unit| unit.hash == last_child.hash)
            .unwrap_or_else(|| {
                panic!("expected a long-function unit equal to {last_child:?}: {long_units:?}")
            });
        let database = ReviewDatabase::from_records(approved_child_records(&children));
        let coverage = CoverageIndex::build(&tree, &database).unwrap();
        let path = RepoPath::new("src/lib.rs").unwrap();

        assert_eq!(coverage.diagnostics(), &[]);

        for child in &children {
            assert_eq!(
                coverage
                    .block(&path, child)
                    .direct_latest_verdict_for(&ReviewCheck::review()),
                Some(&Verdict::Approved),
                "child {child:?}"
            );
        }

        assert_eq!(
            coverage
                .block(&path, shared_unit)
                .direct_latest_verdict_for(&ReviewCheck::review()),
            None,
            "the long function's never-viewed unit must stay unapproved"
        );
    }

    #[test]
    fn newer_file_approval_overrides_older_block_comment_but_not_newer_one() {
        let (tree, file_id, function_id, _, _) = build_function_tree();
        let file_hash = tree.node(file_id).hash.clone();
        let function_hash = tree.node(function_id).hash.clone();
        let path = RepoPath::new("src/lib.rs").unwrap();
        let function = tree.node(function_id).block.clone().unwrap();
        let comment_at = |timestamp| {
            let mut record = approved_block_record(
                &format!("comment-{timestamp}"),
                function_hash.clone(),
                "src/lib.rs",
                1,
                "a@example.com",
                timestamp,
            );
            record.verdict = Verdict::Comment;
            record.note = Some("look again".to_string());
            record
        };
        let file_approval =
            approved_file_record("file", file_hash, "src/lib.rs", "a@example.com", 2);

        for (comment_timestamp, expected) in [(1, Verdict::Approved), (3, Verdict::Comment)] {
            let database = ReviewDatabase::from_records(vec![
                comment_at(comment_timestamp),
                file_approval.clone(),
            ]);
            let coverage = CoverageIndex::build(&tree, &database).unwrap();
            assert_eq!(
                coverage
                    .node(function_id)
                    .effective_latest_verdict_for(&ReviewCheck::review()),
                Some(&expected),
                "node with comment at {comment_timestamp}"
            );
            assert_eq!(
                coverage
                    .block(&path, &function)
                    .effective_latest_verdict_for(&ReviewCheck::review()),
                Some(&expected),
                "block with comment at {comment_timestamp}"
            );
        }
    }

    /// A diff tree of `src/lib.rs` where `impl Worker` changed and lost `fn
    /// stop`, and `impl Gone` was deleted with its `fn gone`: `[worker, start,
    /// stop, gone_impl, gone_fn]`.
    fn build_deletion_tree() -> (Tree, [TreeNodeId; 5]) {
        let mut builder = TreeBuilder::new();
        let root = builder.root();
        let src = builder.add_dir(root, "src".to_string(), "src".to_string());
        let file = builder.add_file(
            src,
            "lib.rs".to_string(),
            "src/lib.rs".to_string(),
            BytesHash::new("bytes").to_string(),
            Language::Rust,
        );
        let mut add = |parent, content: &str, kind, line, change| {
            builder.add_block_showing(
                parent,
                content.lines().next().unwrap_or_default().to_string(),
                "src/lib.rs".to_string(),
                test_block(
                    content.to_string(),
                    kind,
                    line,
                    line + content.lines().count(),
                ),
                Language::Rust,
                change,
            )
        };
        let worker = add(
            file,
            "impl Worker {\n    fn start(&self) {}\n}\n",
            BlockKind::Impl,
            1,
            ReviewedBlockChange::Content,
        );
        let start = add(
            worker,
            "fn start(&self) {}\n",
            BlockKind::Method,
            2,
            ReviewedBlockChange::Content,
        );
        let stop = add(
            worker,
            "fn stop(&self) {}\n",
            BlockKind::Method,
            3,
            ReviewedBlockChange::Deleted,
        );
        let gone_impl = add(
            file,
            "impl Gone {\n    fn gone(&self) {}\n}\n",
            BlockKind::Impl,
            10,
            ReviewedBlockChange::Deleted,
        );
        let gone_fn = add(
            gone_impl,
            "fn gone(&self) {}\n",
            BlockKind::Method,
            11,
            ReviewedBlockChange::Deleted,
        );

        (
            builder.finalize(),
            [worker, start, stop, gone_impl, gone_fn],
        )
    }

    fn approval_of(tree: &Tree, node_id: TreeNodeId, id: &str) -> Record {
        let block = tree.node(node_id).block.as_ref().unwrap();

        approved_block_record(
            id,
            block.hash.clone(),
            "src/lib.rs",
            u32::try_from(block.start_line).unwrap(),
            "a@example.com",
            1,
        )
    }

    fn effective_verdict(
        coverage: &CoverageIndex<'_>,
        tree: &Tree,
        node_id: TreeNodeId,
    ) -> Option<Verdict> {
        let node = tree.node(node_id);
        let block = node
            .block
            .as_ref()
            .unwrap_or_else(|| panic!("deletion tree nodes are blocks"));
        let node_verdict = coverage
            .node(node_id)
            .effective_latest_verdict_for(&ReviewCheck::review())
            .cloned();
        let block_verdict = coverage
            .block_showing(&node.path, block, node.change)
            .effective_latest_verdict_for(&ReviewCheck::review())
            .cloned();
        assert_eq!(node_verdict, block_verdict, "node and block coverage agree");
        node_verdict
    }

    #[test]
    fn content_approvals_never_cover_deleted_blocks() {
        let (tree, [worker, start, stop, gone_impl, gone_fn]) = build_deletion_tree();
        let file_id = tree.find_by_path("src/lib.rs").unwrap();
        // Approvals of every block's content, of the file, and of the changed
        // container.
        let mut records = [worker, start, stop, gone_impl, gone_fn]
            .into_iter()
            .enumerate()
            .map(|(index, node_id)| approval_of(&tree, node_id, &format!("content-{index}")))
            .collect::<Vec<_>>();
        records.push(approved_file_record(
            "file",
            tree.node(file_id).hash.clone(),
            "src/lib.rs",
            "a@example.com",
            2,
        ));
        let database = ReviewDatabase::from_records(records);
        let coverage = CoverageIndex::build(&tree, &database).unwrap();

        for node_id in [worker, start] {
            assert_eq!(
                effective_verdict(&coverage, &tree, node_id),
                Some(Verdict::Approved)
            );
        }

        for node_id in [stop, gone_impl, gone_fn] {
            assert_eq!(
                effective_verdict(&coverage, &tree, node_id),
                None,
                "{}",
                tree.node(node_id).name
            );
        }
    }

    #[test]
    fn deletion_approvals_cover_their_deletion_and_the_deletions_inside_it() {
        let (tree, [worker, start, stop, gone_impl, gone_fn]) = build_deletion_tree();
        let deletion = |node_id, id: &str| {
            let mut record = approval_of(&tree, node_id, id);
            record.block_deletion = Some(crate::store::BlockDeletion {
                head_revision: CommitId::new("fedcba9876543210").unwrap(),
            });

            record
        };
        let database = ReviewDatabase::from_records(vec![
            deletion(gone_impl, "gone"),
            // A deletion marker never binds present content.
            deletion(start, "start"),
        ]);
        let coverage = CoverageIndex::build(&tree, &database).unwrap();

        for node_id in [gone_impl, gone_fn] {
            assert_eq!(
                effective_verdict(&coverage, &tree, node_id),
                Some(Verdict::Approved)
            );
        }

        for node_id in [worker, start, stop] {
            assert_eq!(effective_verdict(&coverage, &tree, node_id), None);
        }

        assert_eq!(
            coverage.diagnostics(),
            [CoverageDiagnostic::UnresolvedRecord {
                record_id: "start".to_string()
            }]
        );
    }

    #[test]
    fn block_coverage_distinguishes_direct_and_inherited_reviews() {
        let (tree, file_id, function_id, _, _) = build_function_tree();
        let file_hash = tree.node(file_id).hash.clone();
        let function_hash = tree.node(function_id).hash.clone();
        let records = vec![
            approved_file_record("1", file_hash, "src/lib.rs", "alice@example.com", 1),
            approved_block_record("2", function_hash, "src/lib.rs", 1, "bob@example.com", 2)
                .with_check("security"),
        ];
        let database = ReviewDatabase::from_records(records);
        let coverage = CoverageIndex::build(&tree, &database).unwrap();
        let security = ReviewCheck::new("security").unwrap();

        assert_eq!(
            coverage
                .node(function_id)
                .direct_latest_verdict_for(&ReviewCheck::review()),
            None
        );
        assert_eq!(
            coverage
                .node(function_id)
                .effective_latest_verdict_for(&ReviewCheck::review()),
            Some(&Verdict::Approved)
        );
        assert_eq!(
            coverage
                .node(function_id)
                .direct_distinct_identity_count(&ReviewCheck::review()),
            0
        );
        assert_eq!(
            coverage
                .node(function_id)
                .effective_distinct_identity_count(&ReviewCheck::review()),
            1
        );
        assert_eq!(
            coverage
                .node(function_id)
                .direct_latest_verdict_for(&security),
            Some(&Verdict::Approved)
        );
    }

    #[test]
    fn single_review_policy_defaults_to_direct_approved_scope() {
        let policy = CoveragePolicy::single_review();

        assert_eq!(policy.scope, CoverageScope::Direct);
        assert_eq!(policy.verdict_requirement, VerdictRequirement::ApprovedOnly);
        assert_eq!(policy.min_distinct_identities, 1);
    }

    #[test]
    fn effective_scope_policy_counts_inherited_reviews() {
        let (tree, file_id, function_id, _, _) = build_function_tree();
        let file_hash = tree.node(file_id).hash.clone();
        let records = vec![approved_file_record(
            "1",
            file_hash,
            "src/lib.rs",
            "alice@example.com",
            1,
        )];
        let database = ReviewDatabase::from_records(records);
        let coverage = CoverageIndex::build(&tree, &database).unwrap();

        assert!(
            !coverage
                .node(function_id)
                .is_well_reviewed(&CoveragePolicy::single_review())
        );
        assert!(coverage.node(function_id).is_well_reviewed(
            &CoveragePolicy::single_review().with_scope(CoverageScope::Effective)
        ));
    }

    #[test]
    fn path_scoped_file_approval_does_not_cover_same_hash_sibling_file() {
        let (tree, approved_file_id, approved_block_id, sibling_block_id) =
            build_same_hash_file_tree();
        let file_hash = tree.node(approved_file_id).hash.clone();
        let records = vec![approved_file_record(
            "1",
            file_hash,
            "src/a.rs",
            "alice@example.com",
            1,
        )];
        let database = ReviewDatabase::from_records(records);
        let coverage = CoverageIndex::build(&tree, &database).unwrap();

        assert_eq!(
            coverage
                .node(approved_block_id)
                .effective_latest_verdict_for(&ReviewCheck::review()),
            Some(&Verdict::Approved)
        );
        assert_eq!(
            coverage
                .node(sibling_block_id)
                .effective_latest_verdict_for(&ReviewCheck::review()),
            None
        );
    }

    #[test]
    fn scoped_approvals_do_not_rebind_when_original_path_is_outside_review() {
        let (tree, file_id, function_id, _, _) = build_function_tree();

        for target in [
            ReviewTargetRef::Block {
                hash: tree.node(function_id).hash.clone(),
            },
            ReviewTargetRef::File {
                hash: tree.node(file_id).hash.clone(),
            },
            ReviewTargetRef::Tree {
                hash: tree.node(tree.root()).hash.clone(),
            },
        ] {
            let record =
                TestRecord::approved("1", target, "alice@example.com", 1).with_path_hint("outside");
            let database = ReviewDatabase::from_records(vec![record]);
            let coverage = CoverageIndex::build(&tree, &database).unwrap();
            assert_eq!(
                coverage
                    .node(function_id)
                    .effective_latest_verdict_for(&ReviewCheck::review()),
                None,
                "an absent scoped locator must not approve another occurrence"
            );
        }
    }

    #[test]
    fn exact_block_binding_supports_two_person_review_policy() {
        let (tree, _, function_id, _, _) = build_function_tree();
        let function_hash = tree.node(function_id).hash.clone();
        let records = vec![
            approved_block_record(
                "1",
                function_hash.clone(),
                "src/lib.rs",
                1,
                "alice@example.com",
                1,
            ),
            approved_block_record("2", function_hash, "src/lib.rs", 1, "bob@example.com", 2),
        ];
        let database = ReviewDatabase::from_records(records);
        let coverage = CoverageIndex::build(&tree, &database).unwrap();

        assert_eq!(
            coverage
                .node(function_id)
                .direct_distinct_identity_count(&ReviewCheck::review()),
            2
        );
        assert!(
            coverage
                .node(function_id)
                .is_well_reviewed(&CoveragePolicy::two_person_review())
        );
    }

    #[test]
    fn newer_hash_only_block_record_overrides_older_exact_record() {
        let (tree, _, function_id, _, function_hash) = build_function_tree();
        let mut rejected =
            approved_hash_only_block_record("2", function_hash.clone(), "alice@example.com", 2);
        rejected.verdict = Verdict::Rejected;
        let records = vec![
            approved_block_record("1", function_hash, "src/lib.rs", 1, "alice@example.com", 1),
            rejected,
        ];
        let database = ReviewDatabase::from_records(records);
        let coverage = CoverageIndex::build(&tree, &database).unwrap();

        assert_eq!(
            coverage
                .node(function_id)
                .direct_latest_verdict_for(&ReviewCheck::review()),
            Some(&Verdict::Rejected)
        );
    }

    #[test]
    fn approved_only_two_person_policy_ignores_non_approving_identities() {
        let (tree, _, function_id, _, _) = build_function_tree();
        let function_hash = tree.node(function_id).hash.clone();
        let mut rejected = approved_block_record(
            "1",
            function_hash.clone(),
            "src/lib.rs",
            1,
            "alice@example.com",
            1,
        );
        rejected.verdict = Verdict::Rejected;
        let records = vec![
            rejected,
            approved_block_record("2", function_hash, "src/lib.rs", 1, "bob@example.com", 2),
        ];
        let database = ReviewDatabase::from_records(records);
        let coverage = CoverageIndex::build(&tree, &database).unwrap();

        assert_eq!(
            coverage
                .node(function_id)
                .direct_distinct_identity_count(&ReviewCheck::review()),
            2
        );
        assert!(
            !coverage
                .node(function_id)
                .is_well_reviewed(&CoveragePolicy::two_person_review())
        );
    }

    #[test]
    fn two_person_policy_ignores_withdrawn_approval() {
        let (tree, _, function_id, _, _) = build_function_tree();
        let function_hash = tree.node(function_id).hash.clone();
        let mut alice_rejected = approved_block_record(
            "2",
            function_hash.clone(),
            "src/lib.rs",
            1,
            "alice@example.com",
            2,
        );
        alice_rejected.verdict = Verdict::Rejected;
        let records = vec![
            approved_block_record(
                "1",
                function_hash.clone(),
                "src/lib.rs",
                1,
                "alice@example.com",
                1,
            ),
            alice_rejected,
            approved_block_record("3", function_hash, "src/lib.rs", 1, "bob@example.com", 3),
        ];
        let database = ReviewDatabase::from_records(records);
        let coverage = CoverageIndex::build(&tree, &database).unwrap();
        let function_coverage = coverage.node(function_id);

        assert_eq!(
            function_coverage.direct_latest_verdict_for(&ReviewCheck::review()),
            Some(&Verdict::Approved)
        );
        assert!(!function_coverage.is_well_reviewed(&CoveragePolicy::two_person_review()));
    }

    #[test]
    fn hash_only_block_record_is_reported_as_ambiguous() {
        let (tree, first_id, second_id, first_hash, second_hash) = build_duplicate_hash_tree();
        assert_eq!(first_hash, second_hash);

        let records = vec![approved_hash_only_block_record(
            "1",
            first_hash,
            "alice@example.com",
            1,
        )];
        let database = ReviewDatabase::from_records(records);
        let coverage = CoverageIndex::build(&tree, &database).unwrap();

        assert_eq!(coverage.diagnostics().len(), 1);
        assert_eq!(coverage.binding_relation_for_record("1"), None);
        assert_eq!(coverage.node(first_id).linked_records().len(), 1);
        assert_eq!(coverage.node(second_id).linked_records().len(), 1);
        assert_eq!(
            coverage
                .node(first_id)
                .direct_latest_verdict_for(&ReviewCheck::review()),
            None
        );
        assert_eq!(
            coverage
                .node(second_id)
                .direct_latest_verdict_for(&ReviewCheck::review()),
            None
        );
    }

    #[test]
    fn generated_review_unit_binding_keeps_same_line_byte_distinct_candidates() {
        let mut source = String::from("Twin. Twin. Tail.\n");

        for line in 0..50 {
            source.push_str(&format!("Tail {line}.\n"));
        }

        let parent = Block::from_file_range(
            &source,
            BlockKind::Paragraph,
            ByteSpan::new(0, source.len()),
        )
        .unwrap_or_else(|error| panic!("markdown parent should be source-backed: {error}"));
        let split = crate::sub_splitter::split_result(&parent, Language::Markdown)
            .unwrap_or_else(|error| panic!("markdown parent should split: {error}"));
        assert_eq!(
            split.semantics,
            crate::sub_splitter::SubSplitSemantics::ReviewUnits
        );
        let twins = split
            .blocks
            .into_iter()
            .filter(|block| block.content == "Twin. ")
            .collect::<Vec<_>>();
        assert_eq!(twins.len(), 2);
        assert_eq!(twins[0].hash, twins[1].hash);
        assert_eq!(twins[0].start_line, twins[1].start_line);
        assert_ne!(twins[0].byte_span(), twins[1].byte_span());
        assert!(!twins[0].byte_span().overlaps(&twins[1].byte_span()));

        let mut builder = TreeBuilder::new();
        let root = builder.root();
        let file = builder.add_file(
            root,
            "README.md".to_string(),
            "README.md".to_string(),
            "file-hash".to_string(),
            Language::Markdown,
        );
        builder.add_block(
            file,
            "paragraph".to_string(),
            "README.md".to_string(),
            parent,
            Language::Markdown,
        );
        let tree = builder.finalize();
        let path = RepoPath::new("README.md").unwrap();

        let records = vec![
            approved_hash_only_block_record("hash-only", twins[0].hash.clone(), "a@example.com", 1),
            TestRecord::approved(
                "path-only",
                ReviewTargetRef::Block {
                    hash: twins[0].hash.clone(),
                },
                "b@example.com",
                2,
            )
            .with_path_hint("README.md"),
            approved_block_record(
                "persisted-exact",
                twins[0].hash.clone(),
                "README.md",
                u32::try_from(twins[0].start_line).unwrap(),
                "c@example.com",
                3,
            ),
        ];
        let database = ReviewDatabase::from_records(records);
        let coverage = CoverageIndex::build(&tree, &database).unwrap();

        for record_id in ["hash-only", "path-only", "persisted-exact"] {
            assert_eq!(coverage.binding_relation_for_record(record_id), None);
            let candidates = coverage
                .diagnostics()
                .iter()
                .find_map(|diagnostic| match diagnostic {
                    CoverageDiagnostic::AmbiguousRecord {
                        record_id: diagnostic_record_id,
                        candidates,
                    } if diagnostic_record_id == record_id => Some(candidates),
                    _ => None,
                })
                .unwrap_or_else(|| panic!("{record_id} should be ambiguous"));
            assert_eq!(candidates.len(), 2);
            let byte_spans = candidates
                .iter()
                .map(|candidate| match candidate {
                    CoverageCandidate::Block {
                        path: candidate_path,
                        hash,
                        start_line,
                        end_line,
                        start_byte,
                        end_byte,
                    } => {
                        assert_eq!(candidate_path, &path);
                        assert_eq!(hash, &twins[0].hash);
                        assert_eq!(*start_line, twins[0].start_line);
                        assert_eq!(*end_line, twins[0].end_line);
                        ByteSpan::new(*start_byte, *end_byte)
                    }
                    CoverageCandidate::TreeNode { .. } => {
                        panic!("generated ambiguity should describe block candidates")
                    }
                })
                .collect::<Vec<_>>();
            assert_eq!(byte_spans, vec![twins[0].byte_span(), twins[1].byte_span()]);
        }

        for twin in &twins {
            let block_coverage = coverage.block(&path, twin);
            assert!(block_coverage.direct_records().is_empty());
            assert_eq!(block_coverage.linked_records().len(), 3);
            assert_eq!(
                block_coverage.direct_latest_verdict_for(&ReviewCheck::review()),
                None
            );
        }
    }

    #[test]
    fn subtree_queries_descendant_block_review_status() {
        let (tree, container_id, first_method_id, second_method_id) = build_container_tree();
        let first_hash = tree.node(first_method_id).hash.clone();
        let second_hash = tree.node(second_method_id).hash.clone();
        let records = vec![
            approved_block_record("1", first_hash, "src/lib.rs", 2, "alice@example.com", 1),
            approved_block_record("2", second_hash, "src/lib.rs", 4, "bob@example.com", 2),
        ];
        let database = ReviewDatabase::from_records(records);
        let coverage = CoverageIndex::build(&tree, &database).unwrap();

        assert_eq!(
            coverage
                .subtree(container_id)
                .descendant_block_nodes()
                .len(),
            2
        );
        assert!(
            coverage
                .subtree(container_id)
                .all_descendant_blocks_well_reviewed(&CoveragePolicy::single_review())
        );
    }

    #[test]
    fn block_coverage_resolves_identical_same_line_blocks_by_byte_span() {
        let content = "const _: () = ();";
        let first = test_block_at(content.to_string(), BlockKind::Const, 0, 1, 0);
        let second = test_block_at(
            content.to_string(),
            BlockKind::Const,
            0,
            1,
            content.len() + 1,
        );
        let mut builder = TreeBuilder::new();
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
            "first".to_string(),
            "src/lib.rs".to_string(),
            first,
            Language::Rust,
        );
        let second_id = builder.add_block(
            file,
            "second".to_string(),
            "src/lib.rs".to_string(),
            second.clone(),
            Language::Rust,
        );
        let tree = builder.finalize();
        let database = ReviewDatabase::from_records(Vec::new());
        let coverage = CoverageIndex::build(&tree, &database).unwrap();

        assert_eq!(
            coverage
                .block(&RepoPath::new("src/lib.rs").unwrap(), &second)
                .resolved_node_id(),
            Some(second_id)
        );
    }

    #[test]
    fn smallest_covering_block_uses_byte_containment_on_same_line() {
        let source = "class Outer { class A {} class B {} }";
        let outer =
            Block::from_file_range(source, BlockKind::Class, ByteSpan::new(0, source.len()))
                .unwrap_or_else(|error| panic!("outer source range should be valid: {error}"));
        let sibling_start = source
            .find("class B {}")
            .unwrap_or_else(|| panic!("expected same-line sibling"));
        let sibling = Block::from_file_range(
            source,
            BlockKind::Class,
            ByteSpan::new(sibling_start, sibling_start + "class B {}".len()),
        )
        .unwrap_or_else(|error| panic!("sibling source range should be valid: {error}"));
        let probe_start = source
            .find("class A {}")
            .unwrap_or_else(|| panic!("expected probe source"));
        let probe = test_block_at("class C {}".to_string(), BlockKind::Code, 0, 1, probe_start);

        let mut builder = TreeBuilder::new();
        let root = builder.root();
        let file = builder.add_file(
            root,
            "Main.java".to_string(),
            "src/Main.java".to_string(),
            "file-hash".to_string(),
            Language::Java,
        );
        let outer_id = builder.add_block(
            file,
            "outer".to_string(),
            "src/Main.java".to_string(),
            outer,
            Language::Java,
        );
        builder.add_block(
            file,
            "sibling".to_string(),
            "src/Main.java".to_string(),
            sibling,
            Language::Java,
        );
        let tree = builder.finalize();
        let database = ReviewDatabase::from_records(Vec::new());
        let coverage = CoverageIndex::build(&tree, &database).unwrap();

        assert_eq!(
            coverage
                .block(&RepoPath::new("src/Main.java").unwrap(), &probe)
                .container_node_id,
            Some(outer_id)
        );
    }

    #[test]
    fn generated_block_equal_containers_keep_node_insertion_order() {
        let mut builder = TreeBuilder::new();
        let root = builder.root();
        let file = builder.add_file(root, "a.rs".into(), "a.rs", "file", Language::Rust);
        let outer = builder.add_block(
            file,
            "outer".into(),
            "a.rs",
            test_block_at("o".repeat(20), BlockKind::Code, 0, 1, 0),
            Language::Rust,
        );
        let first = test_block_at("a".repeat(10), BlockKind::Code, 0, 1, 5);
        builder.add_block(file, "first".into(), "a.rs", first.clone(), Language::Rust);
        let mut tree = builder.finalize();
        // Traversing the outer block's descendants would encounter this later
        // insertion before its equal-span sibling.
        let nested = test_block_at("b".repeat(10), BlockKind::Code, 0, 1, 5);
        tree.insert_block_children(outer, vec![nested.clone()]);
        let mut first_record =
            approved_block_record("first", first.hash, "a.rs", 0, "a@example.com", 1);
        first_record.verdict = Verdict::Rejected;
        let database = ReviewDatabase::from_records(vec![
            first_record,
            approved_block_record("nested", nested.hash, "a.rs", 0, "b@example.com", 2),
        ]);
        let coverage = CoverageIndex::build(&tree, &database).unwrap();
        let path = RepoPath::new("a.rs").unwrap();
        let probe = test_block_at("x".into(), BlockKind::Code, 0, 1, 8);
        let result = coverage.block(&path, &probe);

        assert_eq!(result.resolved_node_id(), None);
        assert_eq!(
            result.direct_latest_verdict_for(&ReviewCheck::review()),
            None
        );
        assert_eq!(
            result.effective_latest_verdict_for(&ReviewCheck::review()),
            Some(&Verdict::Rejected)
        );
    }

    #[test]
    fn generated_empty_blocks_keep_nested_path_and_endpoint_containment() {
        let mut builder = TreeBuilder::new();
        let root = builder.root();
        let file = builder.add_file(root, "a.rs".into(), "a.rs", "file-a", Language::Rust);
        let outer = test_block_at("o".repeat(20), BlockKind::Code, 0, 1, 0);
        let outer_id =
            builder.add_block(file, "outer".into(), "a.rs", outer.clone(), Language::Rust);
        let other = builder.add_file(root, "b.rs".into(), "b.rs", "file-b", Language::Rust);
        let empty = test_block_at(String::new(), BlockKind::Code, 0, 0, 10);
        builder.add_block(other, "empty".into(), "b.rs", empty.clone(), Language::Rust);
        let mut tree = builder.finalize();
        let nested = test_block_at("n".repeat(5), BlockKind::Code, 0, 1, 5);
        tree.insert_block_children(outer_id, vec![nested.clone()]);
        let mut outer_record =
            approved_block_record("outer", outer.hash, "a.rs", 0, "a@example.com", 1);
        outer_record.verdict = Verdict::Rejected;
        let mut other_record =
            approved_block_record("other", empty.hash.clone(), "b.rs", 0, "a@example.com", 3);
        other_record.verdict = Verdict::Rejected;
        let database = ReviewDatabase::from_records(vec![
            approved_file_record(
                "file",
                tree.node(file).hash.clone(),
                "a.rs",
                "a@example.com",
                0,
            ),
            outer_record,
            approved_block_record("nested", nested.hash, "a.rs", 0, "a@example.com", 2),
            other_record,
        ]);
        let coverage = CoverageIndex::build(&tree, &database).unwrap();
        let path = RepoPath::new("a.rs").unwrap();

        for (offset, expected) in [
            (0, Verdict::Rejected),
            (5, Verdict::Approved),
            (10, Verdict::Approved),
            (20, Verdict::Rejected),
            (21, Verdict::Approved),
        ] {
            let probe = test_block_at(String::new(), BlockKind::Code, 0, 0, offset);
            let result = coverage.block(&path, &probe);
            assert_eq!(result.resolved_node_id(), None);
            assert_eq!(
                result.effective_latest_verdict_for(&ReviewCheck::review()),
                Some(&expected),
                "empty generated block at byte {offset}"
            );
        }

        assert_eq!(
            coverage
                .block(&RepoPath::new("missing.rs").unwrap(), &empty)
                .effective_latest_verdict_for(&ReviewCheck::review()),
            None
        );
    }

    fn build_function_tree() -> (Tree, TreeNodeId, TreeNodeId, TreeHash, TreeHash) {
        let mut builder = TreeBuilder::new();
        let root = builder.root();
        let src = builder.add_dir(root, "src".to_string(), "src".to_string());
        let file_id = builder.add_file(
            src,
            "lib.rs".to_string(),
            "src/lib.rs".to_string(),
            "file-hash".to_string(),
            Language::Rust,
        );
        let function = test_block("fn helper() {}\n".to_string(), BlockKind::Function, 1, 2);
        let function_hash = function.hash.clone();
        let function_id = builder.add_block(
            file_id,
            "fn helper".to_string(),
            "src/lib.rs".to_string(),
            function,
            Language::Rust,
        );
        let tree = builder.finalize();
        let file_hash = tree.node(file_id).hash.clone();
        (tree, file_id, function_id, file_hash, function_hash)
    }

    fn build_same_hash_file_tree() -> (Tree, TreeNodeId, TreeNodeId, TreeNodeId) {
        let mut builder = TreeBuilder::new();
        let root = builder.root();
        let src = builder.add_dir(root, "src".to_string(), "src".to_string());
        let file_hash = BytesHash::new("same-bytes").to_string();
        let first_file = builder.add_file(
            src,
            "a.rs".to_string(),
            "src/a.rs".to_string(),
            file_hash.clone(),
            Language::Rust,
        );
        let second_file = builder.add_file(
            src,
            "b.rs".to_string(),
            "src/b.rs".to_string(),
            file_hash,
            Language::Rust,
        );
        let first_block = builder.add_block(
            first_file,
            "fn duplicate".to_string(),
            "src/a.rs".to_string(),
            test_block("fn duplicate() {}\n".to_string(), BlockKind::Function, 1, 2),
            Language::Rust,
        );
        let second_block = builder.add_block(
            second_file,
            "fn duplicate".to_string(),
            "src/b.rs".to_string(),
            test_block("fn duplicate() {}\n".to_string(), BlockKind::Function, 1, 2),
            Language::Rust,
        );

        (builder.finalize(), first_file, first_block, second_block)
    }

    fn build_duplicate_hash_tree() -> (Tree, TreeNodeId, TreeNodeId, TreeHash, TreeHash) {
        let shared_content = "fn dup() {}\n".to_string();
        let first = test_block(shared_content.clone(), BlockKind::Function, 1, 2);
        let second = test_block(shared_content, BlockKind::Function, 10, 11);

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
        let first_hash = first.hash.clone();
        let second_hash = second.hash.clone();
        let first_id = builder.add_block(
            file,
            "dup-1".to_string(),
            "src/lib.rs".to_string(),
            first,
            Language::Rust,
        );
        let second_id = builder.add_block(
            file,
            "dup-2".to_string(),
            "src/lib.rs".to_string(),
            second,
            Language::Rust,
        );

        let tree = builder.finalize();
        (tree, first_id, second_id, first_hash, second_hash)
    }

    fn build_container_tree() -> (Tree, TreeNodeId, TreeNodeId, TreeNodeId) {
        let mut builder = TreeBuilder::new();
        let root = builder.root();
        let src = builder.add_dir(root, "src".to_string(), "src".to_string());
        let file = builder.add_file(
            src,
            "lib.rs".to_string(),
            "src/lib.rs".to_string(),
            BytesHash::new("bytes").to_string(),
            Language::Rust,
        );
        let container = test_block(
            "impl Worker {\n    fn start(&self) {}\n\n    fn stop(&self) {}\n}\n".to_string(),
            BlockKind::Impl,
            1,
            6,
        );
        let first_method = test_block("fn start(&self) {}\n".to_string(), BlockKind::Method, 2, 3);
        let second_method = test_block("fn stop(&self) {}\n".to_string(), BlockKind::Method, 4, 5);

        let container_id = builder.add_block(
            file,
            "impl Worker".to_string(),
            "src/lib.rs".to_string(),
            container,
            Language::Rust,
        );
        let first_method_id = builder.add_block(
            container_id,
            "fn start".to_string(),
            "src/lib.rs".to_string(),
            first_method,
            Language::Rust,
        );
        let second_method_id = builder.add_block(
            container_id,
            "fn stop".to_string(),
            "src/lib.rs".to_string(),
            second_method,
            Language::Rust,
        );

        (
            builder.finalize(),
            container_id,
            first_method_id,
            second_method_id,
        )
    }

    fn approved_file_record(
        id: &str,
        hash: TreeHash,
        path: &str,
        email: &str,
        timestamp: i64,
    ) -> Record {
        TestRecord::approved(id, ReviewTargetRef::File { hash }, email, timestamp)
            .with_path_hint(path)
    }

    fn approved_block_record(
        id: &str,
        hash: TreeHash,
        path: &str,
        start_line: u32,
        email: &str,
        timestamp: i64,
    ) -> Record {
        TestRecord::approved(id, ReviewTargetRef::Block { hash }, email, timestamp)
            .with_path_hint(path)
            .with_line_hint(start_line)
    }

    fn approved_hash_only_block_record(
        id: &str,
        hash: TreeHash,
        email: &str,
        timestamp: i64,
    ) -> Record {
        TestRecord::approved(id, ReviewTargetRef::Block { hash }, email, timestamp)
    }

    struct TestRecord;

    impl TestRecord {
        fn approved(id: &str, target: ReviewTargetRef, email: &str, timestamp: i64) -> Record {
            let mut record = Record::new(
                target,
                ReviewCheck::review(),
                Verdict::Approved,
                Identity::Email {
                    email: email.to_string(),
                },
                RepoRef::Vcs {
                    system: VcsSystem::Git,
                    revision: CommitId::new("0123456789abcdef").unwrap(),
                },
                BlockState::Committed,
            );
            record.id = id.to_string();
            record.timestamp = timestamp;
            record
        }
    }

    trait TestRecordExt {
        fn with_check(self, check: &str) -> Self;
        fn with_path_hint(self, path: &str) -> Self;
        fn with_line_hint(self, line: u32) -> Self;
    }

    impl TestRecordExt for Record {
        fn with_check(mut self, check: &str) -> Self {
            self.check = ReviewCheck::new(check).unwrap();
            self
        }

        fn with_path_hint(mut self, path: &str) -> Self {
            self.path_hint = Some(RepoPath::new(path).unwrap());
            self
        }

        fn with_line_hint(mut self, line: u32) -> Self {
            self.line_hint = Some(line);
            self
        }
    }
}
