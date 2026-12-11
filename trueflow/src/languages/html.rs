use super::{
    LanguageRegistration, LanguageSubSplitSemantics, NestedBlock, SubSplitRegistration,
    TopLevelRegistration, default_code_sub_split, no_attribute_nodes, no_test_ranges,
};
use crate::analysis::Language;
use crate::block::{Block, BlockKind, ByteSpan, ParentBlock};

use anyhow::{Context, Result};
use std::collections::HashMap;
use tree_sitter::{Language as TsLanguage, Node};

#[derive(Debug, Clone, Copy)]
struct SemanticSpan {
    start_byte: usize,
    end_byte: usize,
    kind: BlockKind,
}

pub(crate) fn registration() -> LanguageRegistration {
    LanguageRegistration {
        top_level: TopLevelRegistration {
            parser_language,
            map_kind,
            is_attribute_node: no_attribute_nodes,
            collect_nested_blocks,
            collect_test_ranges: no_test_ranges,
            custom_splitter: None,
        },
        sub_split: sub_split_registration,
    }
}

fn parser_language(_content: &str) -> TsLanguage {
    tree_sitter_html::LANGUAGE.into()
}

fn map_kind(node: Node<'_>, content: &str) -> BlockKind {
    let mut memo = HashMap::new();
    map_kind_with_memo(node, content, &mut memo)
}

fn map_kind_with_memo(
    node: Node<'_>,
    content: &str,
    memo: &mut HashMap<usize, BlockKind>,
) -> BlockKind {
    match node.kind() {
        "doctype" => BlockKind::Preamble,
        "text" | "raw_text" | "entity" => {
            if node_text(node, content)
                .map(|text| text.trim().is_empty())
                .unwrap_or(false)
            {
                BlockKind::Gap
            } else {
                BlockKind::Content
            }
        }
        "style_element" | "script_element" | "self_closing_tag" => BlockKind::Element,
        "element" => classify_element_with_memo(node, content, memo),
        _ => BlockKind::Element,
    }
}

fn is_generic_container_tag(tag_name: &str) -> bool {
    matches!(tag_name, "div") || tag_name.contains('-')
}

fn classify_element_immediate(node: Node<'_>, content: &str) -> Option<BlockKind> {
    let Some(tag_name) = element_tag_name(node, content) else {
        return Some(BlockKind::Element);
    };

    if is_structural_tag(tag_name) {
        return Some(BlockKind::Section);
    }

    if !is_generic_container_tag(tag_name) {
        return Some(BlockKind::Element);
    }

    let line_span = node_line_span(node);
    let mut child_elements = 0usize;
    let mut has_generic_child = false;
    let mut cursor = node.walk();

    for child in node.named_children(&mut cursor) {
        if !matches!(child.kind(), "element" | "style_element" | "script_element") {
            continue;
        }

        if !is_inline_like_child(child, content) {
            child_elements += 1;

            if child_elements >= 2 && line_span >= 8 {
                return Some(BlockKind::Section);
            }
        }

        if child.kind() == "element"
            && let Some(child_tag) = element_tag_name(child, content)
        {
            if is_structural_tag(child_tag) {
                return Some(BlockKind::Section);
            }

            if is_generic_container_tag(child_tag) {
                has_generic_child = true;
            }
        }
    }

    if !has_generic_child {
        return Some(BlockKind::Element);
    }

    None
}

fn classify_element_with_memo(
    root: Node<'_>,
    content: &str,
    memo: &mut HashMap<usize, BlockKind>,
) -> BlockKind {
    if let Some(&cached) = memo.get(&root.id()) {
        return cached;
    }

    if let Some(immediate) = classify_element_immediate(root, content) {
        memo.insert(root.id(), immediate);
        return immediate;
    }

    let mut stack: Vec<(Node<'_>, bool)> = vec![(root, false)];

    while let Some((node, children_ready)) = stack.pop() {
        if memo.contains_key(&node.id()) {
            continue;
        }

        if !children_ready {
            if let Some(immediate) = classify_element_immediate(node, content) {
                memo.insert(node.id(), immediate);
                continue;
            }

            stack.push((node, true));
            let mut cursor = node.walk();

            for child in node.named_children(&mut cursor) {
                if child.kind() != "element" || memo.contains_key(&child.id()) {
                    continue;
                }

                if let Some(child_kind) = classify_element_immediate(child, content) {
                    memo.insert(child.id(), child_kind);
                } else {
                    stack.push((child, false));
                }
            }
        } else {
            let mut has_structural_child = false;
            let mut cursor = node.walk();

            for child in node.named_children(&mut cursor) {
                if child.kind() == "element"
                    && memo.get(&child.id()).copied() == Some(BlockKind::Section)
                {
                    has_structural_child = true;
                    break;
                }
            }

            let kind = if has_structural_child {
                BlockKind::Section
            } else {
                BlockKind::Element
            };
            memo.insert(node.id(), kind);
        }
    }

    memo.get(&root.id()).copied().unwrap_or(BlockKind::Element)
}

fn is_structural_tag(tag_name: &str) -> bool {
    matches!(
        tag_name,
        "html"
            | "head"
            | "body"
            | "main"
            | "section"
            | "article"
            | "nav"
            | "header"
            | "footer"
            | "aside"
            | "form"
            | "table"
            | "ul"
            | "ol"
            | "template"
            | "dialog"
            | "details"
            | "figure"
            | "fieldset"
    )
}

fn is_inline_like_child(node: Node<'_>, content: &str) -> bool {
    let Some(tag_name) = element_tag_name(node, content) else {
        return false;
    };

    matches!(
        tag_name,
        "a" | "abbr"
            | "b"
            | "button"
            | "em"
            | "i"
            | "img"
            | "input"
            | "label"
            | "option"
            | "select"
            | "small"
            | "span"
            | "strong"
            | "textarea"
    )
}

fn collect_nested_blocks(node: Node<'_>, content: &str, _lang: Language) -> Vec<NestedBlock> {
    let mut blocks = Vec::new();
    collect_semantic_descendants(node, content, &mut blocks);
    blocks
}

fn collect_semantic_descendants(node: Node<'_>, content: &str, blocks: &mut Vec<NestedBlock>) {
    let mut memo = HashMap::new();
    let mut pending = immediate_content_children(node);
    pending.reverse();

    while let Some(child) = pending.pop() {
        if !matches!(child.kind(), "element" | "style_element" | "script_element") {
            continue;
        }

        let kind = map_kind_with_memo(child, content, &mut memo);

        if should_collect_nested_child(child, content, kind) {
            blocks.push(NestedBlock::without_complexity(
                child.start_byte(),
                child.end_byte(),
                kind,
            ));
        }

        if kind == BlockKind::Section || child.kind() == "element" {
            let mut children = immediate_content_children(child);
            children.reverse();
            pending.extend(children);
        }
    }
}

fn should_collect_nested_child(node: Node<'_>, content: &str, kind: BlockKind) -> bool {
    match kind {
        BlockKind::Section => true,
        BlockKind::Element => element_tag_name(node, content)
            .map(|tag_name| matches!(tag_name, "style" | "script"))
            .unwrap_or(false),
        _ => false,
    }
}

fn sub_split_registration(kind: BlockKind) -> SubSplitRegistration {
    match kind {
        BlockKind::Section => SubSplitRegistration {
            semantics: LanguageSubSplitSemantics::ReviewUnits,
            splitter: split_section_review_units,
        },
        _ => default_code_sub_split(kind),
    }
}

fn split_section_review_units(block: &ParentBlock<'_>) -> Result<Vec<Block>> {
    let tree = parse_html(&block.content).context("Failed to parse HTML review block")?;
    let root = tree.root_node();

    let Some(review_root) = find_primary_review_root(root) else {
        return crate::sub_splitter::split_code_review_units(block);
    };

    let spans = collect_review_spans(review_root, &block.content);

    if spans.is_empty() {
        return crate::sub_splitter::split_code_review_units(block);
    }

    build_review_blocks(block, &spans)
}

fn parse_html(content: &str) -> Result<tree_sitter::Tree> {
    crate::tree_sitter_support::parse_with_language(content, &tree_sitter_html::LANGUAGE.into())
        .context("Failed to parse HTML")
}

fn find_primary_review_root(root: Node<'_>) -> Option<Node<'_>> {
    let mut cursor = root.walk();

    root.named_children(&mut cursor)
        .find(|child| matches!(child.kind(), "element" | "style_element" | "script_element"))
}

fn collect_review_spans(node: Node<'_>, content: &str) -> Vec<SemanticSpan> {
    let mut memo = HashMap::new();
    let children = immediate_content_children(node);
    let semantic_spans = children
        .iter()
        .copied()
        .filter_map(|child| semantic_child_span(child, content, &mut memo))
        .collect::<Vec<_>>();

    if !semantic_spans.is_empty() {
        return semantic_spans;
    }

    children
        .into_iter()
        .filter_map(|child| leaf_child_span(child, content, &mut memo))
        .collect()
}

fn semantic_child_span(
    node: Node<'_>,
    content: &str,
    memo: &mut HashMap<usize, BlockKind>,
) -> Option<SemanticSpan> {
    if !matches!(node.kind(), "element" | "style_element" | "script_element") {
        return None;
    }

    let kind = map_kind_with_memo(node, content, memo);

    if !matches!(kind, BlockKind::Section | BlockKind::Element) {
        return None;
    }

    if kind == BlockKind::Section || should_collect_nested_child(node, content, kind) {
        Some(SemanticSpan {
            start_byte: node.start_byte(),
            end_byte: node.end_byte(),
            kind,
        })
    } else {
        None
    }
}

fn leaf_child_span(
    node: Node<'_>,
    content: &str,
    memo: &mut HashMap<usize, BlockKind>,
) -> Option<SemanticSpan> {
    match node.kind() {
        "text" | "raw_text" | "entity" => node_text(node, content)
            .filter(|text| !text.trim().is_empty())
            .map(|_| SemanticSpan {
                start_byte: node.start_byte(),
                end_byte: node.end_byte(),
                kind: BlockKind::Content,
            }),
        "element" | "style_element" | "script_element" => Some(SemanticSpan {
            start_byte: node.start_byte(),
            end_byte: node.end_byte(),
            kind: map_kind_with_memo(node, content, memo),
        }),
        _ => None,
    }
}

fn build_review_blocks(parent: &ParentBlock<'_>, spans: &[SemanticSpan]) -> Result<Vec<Block>> {
    let mut blocks = Vec::new();
    let mut last_end = 0usize;

    for span in spans {
        push_fragment_block(&mut blocks, parent, last_end, span.start_byte)?;
        blocks.push(create_sub_block(
            parent,
            &parent.content[span.start_byte..span.end_byte],
            span.start_byte,
            span.kind,
        )?);
        last_end = span.end_byte;
    }

    push_fragment_block(&mut blocks, parent, last_end, parent.content.len())?;
    Ok(blocks)
}

fn push_fragment_block(
    blocks: &mut Vec<Block>,
    parent: &ParentBlock<'_>,
    start: usize,
    end: usize,
) -> Result<()> {
    if start >= end {
        return Ok(());
    }

    let fragment = &parent.content[start..end];
    let kind = classify_fragment(fragment);
    blocks.push(create_sub_block(parent, fragment, start, kind)?);
    Ok(())
}

fn classify_fragment(fragment: &str) -> BlockKind {
    if fragment.trim().is_empty() {
        BlockKind::Gap
    } else {
        BlockKind::Content
    }
}

fn create_sub_block(
    parent: &ParentBlock<'_>,
    content: &str,
    start_offset: usize,
    kind: BlockKind,
) -> Result<Block> {
    let end_offset = start_offset
        .checked_add(content.len())
        .context("HTML sub-split end offset overflow")?;
    let mut block = parent
        .child(kind, ByteSpan::new(start_offset, end_offset))
        .context("HTML sub-split range must be a valid parent UTF-8 slice")?;
    assert_eq!(
        block.content, content,
        "HTML sub-split range must name content"
    );
    block.tags = parent.tags.clone();
    Ok(block)
}

fn immediate_content_children(node: Node<'_>) -> Vec<Node<'_>> {
    let mut cursor = node.walk();

    node.named_children(&mut cursor)
        .filter(|child| !matches!(child.kind(), "start_tag" | "end_tag"))
        .collect()
}

fn element_tag_name<'a>(node: Node<'a>, content: &'a str) -> Option<&'a str> {
    match node.kind() {
        "element" | "style_element" | "script_element" => {
            let mut cursor = node.walk();
            let start_tag = node
                .named_children(&mut cursor)
                .find(|child| child.kind() == "start_tag")?;

            tag_name_from_tag_node(start_tag, content)
        }
        "self_closing_tag" | "start_tag" | "end_tag" => tag_name_from_tag_node(node, content),
        _ => None,
    }
}

fn tag_name_from_tag_node<'a>(node: Node<'a>, content: &'a str) -> Option<&'a str> {
    let mut cursor = node.walk();
    let tag_node = node
        .named_children(&mut cursor)
        .find(|child| matches!(child.kind(), "tag_name" | "erroneous_end_tag_name"))?;

    content.get(tag_node.byte_range())
}

fn node_text<'a>(node: Node<'a>, content: &'a str) -> Option<&'a str> {
    content.get(node.byte_range())
}

fn node_line_span(node: Node<'_>) -> usize {
    node.end_position()
        .row
        .saturating_sub(node.start_position().row)
        + 1
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    #[test]
    fn deeply_nested_divs_classify_linearly_and_accurately() {
        let depth = 350usize;
        let mut non_promoting = String::new();

        for _ in 0..depth {
            non_promoting.push_str("<div>\n");
        }

        non_promoting.push_str("<span>leaf</span>\n");

        for _ in 0..depth {
            non_promoting.push_str("</div>\n");
        }

        let start = Instant::now();
        let split = crate::block_splitter::split(&non_promoting, Language::Html);
        let elapsed = start.elapsed();

        assert!(
            elapsed < Duration::from_millis(500),
            "splitting {depth} nested divs took {elapsed:?}, expected linear-time < 500ms"
        );
        assert_eq!(split.blocks.len(), 1);
        assert_eq!(split.blocks[0].kind, BlockKind::Element);

        // Now wrap a structural <section> inside 350 divs: every ancestor div
        // must promote.
        let mut promoting = String::new();

        for _ in 0..depth {
            promoting.push_str("<div>\n");
        }

        promoting.push_str("<section><p>inner</p></section>\n");

        for _ in 0..depth {
            promoting.push_str("</div>\n");
        }

        let promoted = crate::block_splitter::split(&promoting, Language::Html);
        assert_eq!(promoted.blocks[0].kind, BlockKind::Section);
        assert_eq!(
            promoted
                .blocks
                .iter()
                .filter(|block| block.kind == BlockKind::Section)
                .count(),
            depth + 1
        );
    }
}
