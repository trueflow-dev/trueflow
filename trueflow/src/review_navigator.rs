use crate::tree::{Tree, TreeNodeId, TreeNodeKind};
use anyhow::Result;
use std::collections::{HashMap, HashSet};

pub struct ReviewNavigator {
    pub tree: Tree,
    visible_nodes: HashSet<TreeNodeId>,
    visible_block_nodes: HashSet<TreeNodeId>,
    collapsible_approved_blocks: HashSet<TreeNodeId>,
    directory_cursors: HashMap<TreeNodeId, TreeNodeId>,
    visible_block_descendant_counts: HashMap<TreeNodeId, usize>,
    current: TreeNodeId,
}

impl ReviewNavigator {
    pub fn new(tree: Tree, unreviewed_blocks: HashSet<TreeNodeId>) -> Result<Self> {
        let root = tree.root();
        let visible = VisibleState::from_blocks(&tree, unreviewed_blocks);

        Ok(Self {
            visible_nodes: visible.nodes,
            visible_block_nodes: visible.block_nodes,
            collapsible_approved_blocks: HashSet::new(),
            directory_cursors: HashMap::new(),
            visible_block_descendant_counts: visible.block_descendant_counts,
            tree,
            current: root,
        })
    }

    pub fn directory_cursor(&self, dir_id: TreeNodeId) -> Option<TreeNodeId> {
        self.directory_cursors.get(&dir_id).copied()
    }

    pub fn set_directory_cursor(&mut self, dir_id: TreeNodeId, target: Option<TreeNodeId>) {
        match target {
            Some(target) => {
                self.directory_cursors.insert(dir_id, target);
            }
            None => {
                self.directory_cursors.remove(&dir_id);
            }
        }
    }

    pub fn with_collapsible_approved_blocks(
        mut self,
        collapsible_approved_blocks: HashSet<TreeNodeId>,
    ) -> Self {
        self.collapsible_approved_blocks = collapsible_approved_blocks;
        self
    }

    pub fn mark_block_approved_by_session(&mut self, id: TreeNodeId) {
        if matches!(self.tree.node(id).kind, TreeNodeKind::Block) {
            self.collapsible_approved_blocks.insert(id);
        }
    }

    pub fn is_collapsible_approved_block(&self, id: TreeNodeId) -> bool {
        self.collapsible_approved_blocks.contains(&id)
    }

    pub fn current_id(&self) -> TreeNodeId {
        self.current
    }

    pub fn visible_nodes(&self) -> &HashSet<TreeNodeId> {
        &self.visible_nodes
    }

    pub fn is_visible(&self, id: TreeNodeId) -> bool {
        self.visible_nodes.contains(&id)
    }

    pub fn is_visible_block(&self, id: TreeNodeId) -> bool {
        self.visible_block_nodes.contains(&id)
    }

    pub fn set_current(&mut self, id: TreeNodeId) {
        if self.is_visible(id) {
            self.current = id;
        }
    }

    pub fn jump_root(&mut self) {
        self.current = self.tree.root();
    }

    pub fn first_visible_child(&self, parent: TreeNodeId) -> Option<TreeNodeId> {
        self.tree
            .node(parent)
            .children
            .iter()
            .copied()
            .find(|child| self.is_visible(*child))
    }

    pub fn descend(&mut self) {
        if let Some(child) = self.first_visible_child(self.current) {
            self.current = child;
        }
    }

    pub fn ascend(&mut self) {
        if let Some(parent) = self.tree.parent(self.current)
            && self.is_visible(parent)
        {
            self.current = parent;
        }
    }

    pub fn move_next(&mut self) {
        if let Some(next) = self.sibling_at_offset(self.current, 1) {
            self.current = next;
        }
    }

    pub fn move_prev(&mut self) {
        if let Some(prev) = self.sibling_at_offset(self.current, -1) {
            self.current = prev;
        }
    }

    pub fn remove_visible_block(&mut self, id: TreeNodeId) -> bool {
        if !matches!(self.tree.node(id).kind, TreeNodeKind::Block) {
            return false;
        }

        if !self.visible_block_nodes.remove(&id) {
            return false;
        }

        for ancestor in self.tree.ancestors(id) {
            let Some(count) = self.visible_block_descendant_counts.get_mut(&ancestor) else {
                continue;
            };

            *count = count.saturating_sub(1);

            if *count == 0 {
                self.visible_block_descendant_counts.remove(&ancestor);

                if ancestor != self.tree.root() {
                    self.visible_nodes.remove(&ancestor);
                }
            }
        }

        self.visible_nodes.insert(self.tree.root());

        if !self.is_visible(self.current) {
            self.jump_root();
        }

        true
    }

    pub fn reveal_blocks<I>(&mut self, block_ids: I)
    where
        I: IntoIterator<Item = TreeNodeId>,
    {
        for block_id in block_ids {
            add_visible_block_path(
                &self.tree,
                &mut self.visible_nodes,
                &mut self.visible_block_nodes,
                &mut self.visible_block_descendant_counts,
                block_id,
            );
        }

        self.visible_nodes.insert(self.tree.root());
    }

    pub fn replace_visible_block_with_blocks<I>(
        &mut self,
        old_block_id: TreeNodeId,
        new_block_ids: I,
    ) where
        I: IntoIterator<Item = TreeNodeId>,
    {
        self.reveal_blocks(new_block_ids);
        self.remove_visible_block(old_block_id);
    }

    pub fn visible_descendant_block_ids(&self, root: TreeNodeId) -> Vec<TreeNodeId> {
        let mut blocks = Vec::with_capacity(self.count_visible_descendant_blocks(root));
        let mut stack = vec![root];

        while let Some(node_id) = stack.pop() {
            if !self.is_visible(node_id) {
                continue;
            }

            let node = self.tree.node(node_id);

            if self.visible_block_nodes.contains(&node_id) {
                blocks.push(node_id);
            }

            for child in node.children.iter().rev() {
                stack.push(*child);
            }
        }

        blocks
    }

    pub fn visible_descendant_block_id_set(&self, root: TreeNodeId) -> HashSet<TreeNodeId> {
        let mut blocks = HashSet::with_capacity(self.count_visible_descendant_blocks(root));
        let mut stack = vec![root];

        while let Some(node_id) = stack.pop() {
            if !self.is_visible(node_id) {
                continue;
            }

            let node = self.tree.node(node_id);

            if self.visible_block_nodes.contains(&node_id) {
                blocks.insert(node_id);
            }

            for child in node.children.iter().rev() {
                stack.push(*child);
            }
        }

        blocks
    }

    pub fn count_visible_descendant_blocks(&self, root: TreeNodeId) -> usize {
        self.visible_block_descendant_counts
            .get(&root)
            .copied()
            .unwrap_or(0)
    }

    fn sibling_at_offset(&self, node_id: TreeNodeId, offset: isize) -> Option<TreeNodeId> {
        let parent = self.tree.parent(node_id)?;
        let siblings = &self.tree.node(parent).children;
        let mut visible_index = 0usize;
        let mut current_index = None;

        for &child in siblings {
            if !self.is_visible(child) {
                continue;
            }

            if child == node_id {
                current_index = Some(visible_index);
                break;
            }

            visible_index += 1;
        }

        let target_index = current_index?.checked_add_signed(offset)?;
        let mut visible_index = 0usize;

        for &child in siblings {
            if !self.is_visible(child) {
                continue;
            }

            if visible_index == target_index {
                return Some(child);
            }

            visible_index += 1;
        }

        None
    }
}

struct VisibleState {
    nodes: HashSet<TreeNodeId>,
    block_nodes: HashSet<TreeNodeId>,
    block_descendant_counts: HashMap<TreeNodeId, usize>,
}

impl VisibleState {
    fn from_blocks(tree: &Tree, block_ids: impl IntoIterator<Item = TreeNodeId>) -> Self {
        let mut state = Self {
            nodes: HashSet::new(),
            block_nodes: HashSet::new(),
            block_descendant_counts: HashMap::new(),
        };

        for block_id in block_ids {
            add_visible_block_path(
                tree,
                &mut state.nodes,
                &mut state.block_nodes,
                &mut state.block_descendant_counts,
                block_id,
            );
        }

        state.nodes.insert(tree.root());
        state
    }
}

fn add_visible_block_path(
    tree: &Tree,
    visible_nodes: &mut HashSet<TreeNodeId>,
    visible_block_nodes: &mut HashSet<TreeNodeId>,
    visible_block_descendant_counts: &mut HashMap<TreeNodeId, usize>,
    block_id: TreeNodeId,
) {
    if !matches!(tree.node(block_id).kind, TreeNodeKind::Block) {
        return;
    }

    if !visible_block_nodes.insert(block_id) {
        return;
    }

    for ancestor in tree.ancestors(block_id) {
        visible_nodes.insert(ancestor);
        *visible_block_descendant_counts.entry(ancestor).or_insert(0) += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::analysis::Language;
    use crate::block::{Block, BlockKind, ByteSpan, LineSpan};
    use crate::tree::TreeBuilder;

    fn test_block(kind: BlockKind, start: usize) -> Block {
        let content = format!("{kind:?}-{start}");
        let line_span = LineSpan::new(start, start + content.lines().count());
        let byte_span = ByteSpan::new(0, content.len());
        Block::new(content, kind, line_span, byte_span)
    }

    struct TreeFixture {
        tree: Tree,
        root: TreeNodeId,
        src: TreeNodeId,
        docs: TreeNodeId,
        lib_file: TreeNodeId,
        readme_file: TreeNodeId,
        block_a: TreeNodeId,
        block_b: TreeNodeId,
        block_docs: TreeNodeId,
    }

    fn build_fixture() -> TreeFixture {
        let mut builder = TreeBuilder::new();
        let root = builder.root();
        let src = builder.add_dir(root, "src".to_string(), "src".to_string());
        let docs = builder.add_dir(root, "docs".to_string(), "docs".to_string());
        let lib_file = builder.add_file(
            src,
            "lib.rs".to_string(),
            "src/lib.rs".to_string(),
            "lib-hash".to_string(),
            Language::Rust,
        );
        let readme_file = builder.add_file(
            docs,
            "readme.md".to_string(),
            "docs/readme.md".to_string(),
            "readme-hash".to_string(),
            Language::Markdown,
        );
        let block_a = builder.add_block(
            lib_file,
            "a".to_string(),
            "src/lib.rs".to_string(),
            test_block(BlockKind::Function, 1),
            Language::Rust,
        );
        let block_b = builder.add_block(
            lib_file,
            "b".to_string(),
            "src/lib.rs".to_string(),
            test_block(BlockKind::Function, 10),
            Language::Rust,
        );
        let block_docs = builder.add_block(
            readme_file,
            "p".to_string(),
            "docs/readme.md".to_string(),
            test_block(BlockKind::Paragraph, 1),
            Language::Markdown,
        );

        TreeFixture {
            tree: builder.finalize(),
            root,
            src,
            docs,
            lib_file,
            readme_file,
            block_a,
            block_b,
            block_docs,
        }
    }

    #[test]
    fn new_marks_root_and_block_ancestors_visible() {
        let fixture = build_fixture();
        let unreviewed = HashSet::from([fixture.block_b]);
        let navigator = ReviewNavigator::new(fixture.tree, unreviewed).unwrap_or_else(|error| {
            panic!("failed to create navigator: {error}");
        });

        assert!(navigator.is_visible(fixture.root));
        assert!(navigator.is_visible(fixture.src));
        assert!(navigator.is_visible(fixture.lib_file));
        assert!(navigator.is_visible(fixture.block_b));
        assert!(!navigator.is_visible(fixture.block_a));
        assert!(!navigator.is_visible(fixture.docs));
        assert!(!navigator.is_visible(fixture.readme_file));
        assert!(!navigator.is_visible(fixture.block_docs));
        assert_eq!(navigator.current_id(), fixture.root);
    }

    #[test]
    fn descend_and_ascend_follow_visible_path() {
        let fixture = build_fixture();
        let unreviewed = HashSet::from([fixture.block_a]);
        let mut navigator =
            ReviewNavigator::new(fixture.tree, unreviewed).unwrap_or_else(|error| {
                panic!("failed to create navigator: {error}");
            });

        navigator.descend();
        assert_eq!(navigator.current_id(), fixture.src);

        navigator.descend();
        assert_eq!(navigator.current_id(), fixture.lib_file);

        navigator.descend();
        assert_eq!(navigator.current_id(), fixture.block_a);

        navigator.ascend();
        assert_eq!(navigator.current_id(), fixture.lib_file);

        navigator.ascend();
        assert_eq!(navigator.current_id(), fixture.src);
    }

    #[test]
    fn move_next_and_prev_use_visible_sibling_order() {
        let fixture = build_fixture();
        let unreviewed = HashSet::from([fixture.block_a, fixture.block_b]);
        let mut navigator =
            ReviewNavigator::new(fixture.tree, unreviewed).unwrap_or_else(|error| {
                panic!("failed to create navigator: {error}");
            });
        navigator.set_current(fixture.block_a);

        navigator.move_next();
        assert_eq!(navigator.current_id(), fixture.block_b);

        navigator.move_next();
        assert_eq!(navigator.current_id(), fixture.block_b);

        navigator.move_prev();
        assert_eq!(navigator.current_id(), fixture.block_a);
    }

    #[test]
    fn visible_descendant_block_ids_follow_tree_order() {
        let fixture = build_fixture();
        let unreviewed = HashSet::from([fixture.block_a, fixture.block_b]);
        let navigator = ReviewNavigator::new(fixture.tree, unreviewed).unwrap_or_else(|error| {
            panic!("failed to create navigator: {error}");
        });

        assert_eq!(
            navigator.visible_descendant_block_ids(fixture.lib_file),
            vec![fixture.block_a, fixture.block_b]
        );
    }

    #[test]
    fn visible_descendant_block_helpers_use_current_visibility() {
        let fixture = build_fixture();
        let unreviewed = HashSet::from([fixture.block_a, fixture.block_b, fixture.block_docs]);
        let mut navigator =
            ReviewNavigator::new(fixture.tree, unreviewed).unwrap_or_else(|error| {
                panic!("failed to create navigator: {error}");
            });

        assert_eq!(navigator.count_visible_descendant_blocks(fixture.root), 3);
        assert_eq!(
            navigator.count_visible_descendant_blocks(fixture.lib_file),
            2
        );
        assert_eq!(
            navigator.visible_descendant_block_id_set(fixture.lib_file),
            HashSet::from([fixture.block_a, fixture.block_b])
        );

        assert!(navigator.remove_visible_block(fixture.block_docs));
        assert_eq!(navigator.count_visible_descendant_blocks(fixture.root), 2);
    }

    #[test]
    fn set_current_ignores_invisible_nodes() {
        let fixture = build_fixture();
        let unreviewed = HashSet::from([fixture.block_a]);
        let mut navigator =
            ReviewNavigator::new(fixture.tree, unreviewed).unwrap_or_else(|error| {
                panic!("failed to create navigator: {error}");
            });

        navigator.set_current(fixture.block_docs);
        assert_eq!(navigator.current_id(), fixture.root);
    }

    #[test]
    fn remove_visible_block_resets_current_when_selection_becomes_hidden() {
        let fixture = build_fixture();
        let unreviewed = HashSet::from([fixture.block_a, fixture.block_b]);
        let mut navigator =
            ReviewNavigator::new(fixture.tree, unreviewed).unwrap_or_else(|error| {
                panic!("failed to create navigator: {error}");
            });
        navigator.set_current(fixture.block_b);

        assert!(navigator.remove_visible_block(fixture.block_b));

        assert_eq!(navigator.current_id(), fixture.root);
        assert!(navigator.is_visible(fixture.root));
        assert!(navigator.is_visible(fixture.src));
        assert!(navigator.is_visible(fixture.lib_file));
        assert!(navigator.is_visible(fixture.block_a));
        assert!(!navigator.is_visible(fixture.block_b));
    }

    #[test]
    fn remove_visible_block_prunes_dead_ancestors_immediately() {
        let fixture = build_fixture();
        let unreviewed = HashSet::from([fixture.block_b]);
        let mut navigator =
            ReviewNavigator::new(fixture.tree, unreviewed).unwrap_or_else(|error| {
                panic!("failed to create navigator: {error}");
            });

        assert!(navigator.remove_visible_block(fixture.block_b));

        assert!(navigator.is_visible(fixture.root));
        assert!(!navigator.is_visible(fixture.src));
        assert!(!navigator.is_visible(fixture.lib_file));
        assert!(!navigator.is_visible(fixture.block_b));
    }

    #[test]
    fn remove_visible_block_keeps_counted_block_ancestors_visible() {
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
            test_block(BlockKind::Impl, 0),
            Language::Rust,
        );
        let child = builder.add_block(
            parent,
            "method".to_string(),
            "src/lib.rs".to_string(),
            test_block(BlockKind::Function, 1),
            Language::Rust,
        );
        let tree = builder.finalize();
        let mut navigator = ReviewNavigator::new(tree, HashSet::from([parent, child]))
            .unwrap_or_else(|error| {
                panic!("failed to create navigator: {error}");
            });

        assert!(navigator.is_visible(parent));
        assert!(navigator.remove_visible_block(child));

        assert!(navigator.is_visible(root));
        assert!(navigator.is_visible(file));
        assert!(navigator.is_visible(parent));
        assert!(!navigator.is_visible(child));
    }

    #[test]
    fn remove_visible_block_is_idempotent() {
        let fixture = build_fixture();
        let mut navigator = ReviewNavigator::new(fixture.tree, HashSet::from([fixture.block_b]))
            .unwrap_or_else(|error| {
                panic!("failed to create navigator: {error}");
            });

        assert!(navigator.remove_visible_block(fixture.block_b));
        assert!(!navigator.remove_visible_block(fixture.block_b));

        assert!(navigator.is_visible(fixture.root));
        assert!(!navigator.is_visible(fixture.src));
        assert!(!navigator.is_visible(fixture.lib_file));
    }

    #[test]
    fn reveal_blocks_is_idempotent() {
        let fixture = build_fixture();
        let mut navigator = ReviewNavigator::new(fixture.tree, HashSet::from([fixture.block_b]))
            .unwrap_or_else(|error| {
                panic!("failed to create navigator: {error}");
            });

        navigator.reveal_blocks([fixture.block_b]);
        assert!(navigator.remove_visible_block(fixture.block_b));

        assert!(navigator.is_visible(fixture.root));
        assert!(!navigator.is_visible(fixture.src));
        assert!(!navigator.is_visible(fixture.lib_file));
    }

    #[test]
    fn replace_visible_block_with_blocks_removes_parent_contribution() {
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
            test_block(BlockKind::Impl, 0),
            Language::Rust,
        );
        let child = builder.add_block(
            parent,
            "method".to_string(),
            "src/lib.rs".to_string(),
            test_block(BlockKind::Function, 1),
            Language::Rust,
        );
        let tree = builder.finalize();
        let mut navigator =
            ReviewNavigator::new(tree, HashSet::from([parent])).unwrap_or_else(|error| {
                panic!("failed to create navigator: {error}");
            });
        navigator.set_current(parent);

        navigator.replace_visible_block_with_blocks(parent, [child]);

        assert_eq!(navigator.current_id(), parent);
        assert!(navigator.is_visible(root));
        assert!(navigator.is_visible(file));
        assert!(navigator.is_visible(parent));
        assert!(navigator.is_visible(child));
        assert_eq!(navigator.visible_descendant_block_ids(parent), vec![child]);
    }
}
