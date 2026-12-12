use crate::analysis::Language;
use crate::block::{Block, BlockKind, ByteSpan, ParentBlock};
use crate::code_comments::{self, CommentSyntax};
use crate::review_units::{
    MAX_MARKDOWN_REVIEW_UNIT_SPAN_LINES, MAX_REVIEW_UNIT_SPAN_LINES, ReviewUnitSpan,
};
use crate::text_split::paragraph_break_regex;
use crate::tree_sitter_support::{
    classify_kotlin_class_kind, classify_kotlin_property_kind, elisp_list_head_symbol,
    find_named_descendant, find_named_descendant_any, kotlin_type_body, markdown_heading_level,
    parse_with_language, ruby_assignment_targets_constant, ruby_call_method_name,
};
use crate::{languages, nix_blocks, rust, swift, toml_blocks};
use anyhow::{Context, Result};
use tracing::info;
use tree_sitter_md;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubSplitSemantics {
    /// The returned blocks are the direct review units for the parent block.
    ReviewUnits,
    /// The returned blocks are semantic children that may themselves be split
    /// further.
    StructuralChildren,
}

impl SubSplitSemantics {
    pub fn supports_review_unit_invariant(self) -> bool {
        matches!(self, Self::ReviewUnits)
    }
}

#[derive(Debug, Clone)]
pub struct SubSplitResult {
    pub blocks: Vec<Block>,
    pub semantics: SubSplitSemantics,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SplitPlan {
    IdentityReviewUnit,
    MarkdownChildren,
    MarkdownReviewUnits,
    SentenceReviewUnits,
    CodeReviewUnits,
    RustFunctionReviewUnits,
    ElispFunctionReviewUnits,
    RustImplReviewUnits,
    SwiftFunctionReviewUnits,
    SwiftTypeReviewUnits,
    KotlinFunctionReviewUnits,
    KotlinTypeReviewUnits,
    PythonFunctionReviewUnits,
    RubyMethodReviewUnits,
    RubyScopeReviewUnits,
    JsFunctionReviewUnits,
    JavaFunctionReviewUnits,
    JavaTypeReviewUnits,
    CSharpFunctionReviewUnits,
    CSharpTypeReviewUnits,
    PhpFunctionReviewUnits,
    PhpTypeReviewUnits,
    CFunctionReviewUnits,
    CTypeReviewUnits,
}

impl SplitPlan {
    fn semantics(self) -> SubSplitSemantics {
        match self {
            Self::MarkdownChildren => SubSplitSemantics::StructuralChildren,
            Self::IdentityReviewUnit
            | Self::MarkdownReviewUnits
            | Self::SentenceReviewUnits
            | Self::CodeReviewUnits
            | Self::RustFunctionReviewUnits
            | Self::ElispFunctionReviewUnits
            | Self::RustImplReviewUnits
            | Self::SwiftFunctionReviewUnits
            | Self::SwiftTypeReviewUnits
            | Self::KotlinFunctionReviewUnits
            | Self::KotlinTypeReviewUnits
            | Self::PythonFunctionReviewUnits
            | Self::RubyMethodReviewUnits
            | Self::RubyScopeReviewUnits
            | Self::JsFunctionReviewUnits
            | Self::JavaFunctionReviewUnits
            | Self::JavaTypeReviewUnits
            | Self::CSharpFunctionReviewUnits
            | Self::CSharpTypeReviewUnits
            | Self::PhpFunctionReviewUnits
            | Self::PhpTypeReviewUnits
            | Self::CFunctionReviewUnits
            | Self::CTypeReviewUnits => SubSplitSemantics::ReviewUnits,
        }
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub struct SplitOptions {
    pub force_expand_children: bool,
}

pub fn split(block: &Block, lang: Language) -> Result<Vec<Block>> {
    split_result(block, lang).map(|result| result.blocks)
}

pub fn split_result(block: &Block, lang: Language) -> Result<SubSplitResult> {
    split_result_with_options(block, lang, SplitOptions::default())
}

pub fn split_result_for_child_navigation(block: &Block, lang: Language) -> Result<SubSplitResult> {
    split_result_with_options(
        block,
        lang,
        SplitOptions {
            force_expand_children: true,
        },
    )
}

/// Semantic children that child navigation (the TUI's `C`) reveals under
/// `block`: the forced child split, minus gaps and minus any child spanning
/// the parent's whole byte range (which would be the parent again, not a
/// child).
/// Coverage resolves approvals of expanded children through the same split.
pub fn child_navigation_split(block: &Block, lang: Language) -> Result<SubSplitResult> {
    let parent_span = block.byte_span();
    let SubSplitResult { blocks, semantics } = split_result_for_child_navigation(block, lang)?;

    Ok(SubSplitResult {
        blocks: blocks
            .into_iter()
            .filter(|child| child.kind != BlockKind::Gap && child.byte_span() != parent_span)
            .collect(),
        semantics,
    })
}

/// Whether `split_result(block, lang)` can yield review units other than
/// `block` itself. When it cannot, the split returns the block alone or
/// structural children, or fails, so callers that only consume review units
/// skip it and its parse. Mirrors the branch order of
/// `split_result_with_options` without `force_expand_children`.
pub fn may_split_into_review_units(block: &Block, lang: Language) -> bool {
    if let Some(language_registration) = languages::registration(lang) {
        let registration = (language_registration.sub_split)(block.kind);
        return matches!(
            registration.semantics,
            languages::LanguageSubSplitSemantics::ReviewUnits
        ) && block.line_span().len() > MAX_REVIEW_UNIT_SPAN_LINES;
    }

    if is_toml_structural_kind(lang, block.kind) {
        return false;
    }

    let plan = determine_split_plan(block.kind, lang);

    !matches!(plan, SplitPlan::IdentityReviewUnit)
        && !should_keep_parent_review_unit(plan, block)
        && plan.semantics() == SubSplitSemantics::ReviewUnits
}

pub fn review_unit_spans(block: &Block, lang: Language) -> Option<Box<[ReviewUnitSpan]>> {
    if !may_split_into_review_units(block, lang) {
        return None;
    }

    let split = split_result(block, lang).ok()?;

    if split.semantics != SubSplitSemantics::ReviewUnits {
        return None;
    }

    Some(
        split
            .blocks
            .iter()
            .map(ReviewUnitSpan::from_block)
            .collect::<Vec<_>>()
            .into_boxed_slice(),
    )
}

fn is_toml_structural_kind(lang: Language, kind: BlockKind) -> bool {
    matches!(lang, Language::Toml) && matches!(kind, BlockKind::Section | BlockKind::List)
}

fn is_nix_structural_candidate(lang: Language, kind: BlockKind) -> bool {
    matches!(lang, Language::Nix)
        && matches!(
            kind,
            BlockKind::Variable
                | BlockKind::Section
                | BlockKind::List
                | BlockKind::Code
                | BlockKind::Function
        )
}

fn split_result_with_options(
    block: &Block,
    lang: Language,
    options: SplitOptions,
) -> Result<SubSplitResult> {
    info!(
        "sub_splitter start (lang={:?}, kind={}, bytes={}, hash={}, force_expand_children={})",
        lang,
        block.kind.as_str(),
        block.content.len(),
        block.hash,
        options.force_expand_children
    );
    let parent = &ParentBlock::new(block, lang);

    if let Some(language_registration) = languages::registration(lang) {
        let registration = (language_registration.sub_split)(block.kind);

        if !options.force_expand_children
            && matches!(
                registration.semantics,
                languages::LanguageSubSplitSemantics::ReviewUnits
            )
            && block.line_span().len() <= MAX_REVIEW_UNIT_SPAN_LINES
        {
            let result = SubSplitResult {
                blocks: vec![block.clone()],
                semantics: SubSplitSemantics::ReviewUnits,
            };
            info!(
                "sub_splitter kept parent review unit (lines={}, max_lines={})",
                block.line_span().len(),
                MAX_REVIEW_UNIT_SPAN_LINES
            );
            return Ok(result);
        }

        let result = SubSplitResult {
            blocks: (registration.splitter)(parent)?,
            semantics: match registration.semantics {
                languages::LanguageSubSplitSemantics::ReviewUnits => SubSplitSemantics::ReviewUnits,
                languages::LanguageSubSplitSemantics::StructuralChildren => {
                    SubSplitSemantics::StructuralChildren
                }
            },
        };

        info!(
            "sub_splitter done (blocks={}, semantics={:?})",
            result.blocks.len(),
            result.semantics
        );
        return Ok(result);
    }

    if is_toml_structural_kind(lang, block.kind) {
        let blocks = split_toml_structural_children(parent, block.kind)?;
        let result = SubSplitResult {
            blocks,
            semantics: SubSplitSemantics::StructuralChildren,
        };
        info!(
            "sub_splitter done (blocks={}, semantics={:?})",
            result.blocks.len(),
            result.semantics
        );
        return Ok(result);
    }

    if is_nix_structural_candidate(lang, block.kind)
        && let Some(blocks) = split_nix_structural_children(parent)?
    {
        let result = SubSplitResult {
            blocks,
            semantics: SubSplitSemantics::StructuralChildren,
        };
        info!(
            "sub_splitter done (blocks={}, semantics={:?})",
            result.blocks.len(),
            result.semantics
        );
        return Ok(result);
    }

    let plan = determine_split_plan(block.kind, lang);

    if !options.force_expand_children && should_keep_parent_review_unit(plan, block) {
        let result = SubSplitResult {
            blocks: vec![block.clone()],
            semantics: SubSplitSemantics::ReviewUnits,
        };
        info!(
            "sub_splitter kept parent review unit (lines={}, max_lines={})",
            block.line_span().len(),
            MAX_REVIEW_UNIT_SPAN_LINES
        );
        return Ok(result);
    }

    let blocks = match plan {
        SplitPlan::IdentityReviewUnit => vec![block.clone()],
        SplitPlan::MarkdownChildren => split_markdown_tree(parent)?,
        SplitPlan::MarkdownReviewUnits => split_markdown_sentences(parent)?,
        SplitPlan::SentenceReviewUnits => split_sentences(parent)?,
        SplitPlan::CodeReviewUnits => split_code(parent)?,
        SplitPlan::RustFunctionReviewUnits => split_rust_function(parent)?,
        SplitPlan::ElispFunctionReviewUnits => split_elisp_function(parent)?,
        SplitPlan::RustImplReviewUnits => split_rust_impl(parent)?,
        SplitPlan::SwiftFunctionReviewUnits => split_swift_function(parent)?,
        SplitPlan::SwiftTypeReviewUnits => split_swift_type(parent)?,
        SplitPlan::KotlinFunctionReviewUnits => split_kotlin_function(parent)?,
        SplitPlan::KotlinTypeReviewUnits => split_kotlin_type(parent)?,
        SplitPlan::PythonFunctionReviewUnits => split_python_function(parent)?,
        SplitPlan::RubyMethodReviewUnits => split_ruby_method(parent)?,
        SplitPlan::RubyScopeReviewUnits => split_ruby_scope(parent)?,
        SplitPlan::JsFunctionReviewUnits => split_js_function(parent, lang)?,
        SplitPlan::JavaFunctionReviewUnits => split_java_function(parent)?,
        SplitPlan::JavaTypeReviewUnits => split_java_type(parent)?,
        SplitPlan::CSharpFunctionReviewUnits => split_csharp_function(parent)?,
        SplitPlan::CSharpTypeReviewUnits => split_csharp_type(parent)?,
        SplitPlan::PhpFunctionReviewUnits => split_php_function(parent)?,
        SplitPlan::PhpTypeReviewUnits => split_php_type(parent)?,
        SplitPlan::CFunctionReviewUnits => split_c_function(parent)?,
        SplitPlan::CTypeReviewUnits => split_c_type(parent)?,
    };

    let result = SubSplitResult {
        blocks,
        semantics: plan.semantics(),
    };

    info!(
        "sub_splitter done (blocks={}, semantics={:?})",
        result.blocks.len(),
        result.semantics
    );

    Ok(result)
}

fn should_keep_parent_review_unit(plan: SplitPlan, block: &Block) -> bool {
    !matches!(plan, SplitPlan::IdentityReviewUnit)
        && block.line_span().len() <= max_review_unit_span_lines_for_plan(plan)
}

fn max_review_unit_span_lines_for_plan(plan: SplitPlan) -> usize {
    match plan {
        SplitPlan::MarkdownChildren | SplitPlan::MarkdownReviewUnits => {
            MAX_MARKDOWN_REVIEW_UNIT_SPAN_LINES
        }
        _ => MAX_REVIEW_UNIT_SPAN_LINES,
    }
}

fn determine_split_plan(kind: BlockKind, lang: Language) -> SplitPlan {
    match lang {
        Language::Markdown if matches!(kind, BlockKind::Paragraph | BlockKind::ListItem) => {
            SplitPlan::MarkdownReviewUnits
        }
        Language::Markdown
            if matches!(
                kind,
                BlockKind::Header | BlockKind::CodeBlock | BlockKind::Quote | BlockKind::Element
            ) =>
        {
            SplitPlan::IdentityReviewUnit
        }
        Language::Markdown => SplitPlan::MarkdownChildren,
        Language::Text => SplitPlan::SentenceReviewUnits,
        Language::Toml | Language::Nix | Language::Just => SplitPlan::CodeReviewUnits,
        Language::Elisp if matches!(kind, BlockKind::Function | BlockKind::Macro) => {
            SplitPlan::ElispFunctionReviewUnits
        }
        Language::Rust if matches!(kind, BlockKind::Function | BlockKind::Method) => {
            SplitPlan::RustFunctionReviewUnits
        }
        Language::Rust if matches!(kind, BlockKind::Impl | BlockKind::Interface) => {
            SplitPlan::RustImplReviewUnits
        }
        Language::Swift if matches!(kind, BlockKind::Function | BlockKind::Method) => {
            SplitPlan::SwiftFunctionReviewUnits
        }
        Language::Swift
            if matches!(
                kind,
                BlockKind::Impl
                    | BlockKind::Interface
                    | BlockKind::Class
                    | BlockKind::Struct
                    | BlockKind::Enum
            ) =>
        {
            SplitPlan::SwiftTypeReviewUnits
        }
        Language::Kotlin if matches!(kind, BlockKind::Function | BlockKind::Method) => {
            SplitPlan::KotlinFunctionReviewUnits
        }
        Language::Kotlin
            if matches!(
                kind,
                BlockKind::Class | BlockKind::Interface | BlockKind::Enum
            ) =>
        {
            SplitPlan::KotlinTypeReviewUnits
        }
        Language::Python if matches!(kind, BlockKind::Function | BlockKind::Method) => {
            SplitPlan::PythonFunctionReviewUnits
        }
        Language::Ruby if matches!(kind, BlockKind::Method) => SplitPlan::RubyMethodReviewUnits,
        Language::Ruby if matches!(kind, BlockKind::Namespace | BlockKind::Class) => {
            SplitPlan::RubyScopeReviewUnits
        }
        Language::JavaScript | Language::TypeScript
            if matches!(
                kind,
                BlockKind::Function | BlockKind::Method | BlockKind::Export
            ) =>
        {
            SplitPlan::JsFunctionReviewUnits
        }
        Language::Java if matches!(kind, BlockKind::Function | BlockKind::Method) => {
            SplitPlan::JavaFunctionReviewUnits
        }
        Language::Java
            if matches!(
                kind,
                BlockKind::Class
                    | BlockKind::Interface
                    | BlockKind::Enum
                    | BlockKind::Struct
                    | BlockKind::Type
            ) =>
        {
            SplitPlan::JavaTypeReviewUnits
        }
        Language::CSharp if matches!(kind, BlockKind::Function | BlockKind::Method) => {
            SplitPlan::CSharpFunctionReviewUnits
        }
        Language::CSharp
            if matches!(
                kind,
                BlockKind::Class | BlockKind::Interface | BlockKind::Enum | BlockKind::Struct
            ) =>
        {
            SplitPlan::CSharpTypeReviewUnits
        }
        Language::Php if matches!(kind, BlockKind::Function | BlockKind::Method) => {
            SplitPlan::PhpFunctionReviewUnits
        }
        Language::Php
            if matches!(
                kind,
                BlockKind::Class | BlockKind::Interface | BlockKind::Enum | BlockKind::Impl
            ) =>
        {
            SplitPlan::PhpTypeReviewUnits
        }
        Language::C if matches!(kind, BlockKind::Function) => SplitPlan::CFunctionReviewUnits,
        Language::C if matches!(kind, BlockKind::Struct | BlockKind::Enum | BlockKind::Type) => {
            SplitPlan::CTypeReviewUnits
        }
        _ => SplitPlan::CodeReviewUnits,
    }
}

pub(crate) fn split_code_review_units(block: &ParentBlock<'_>) -> Result<Vec<Block>> {
    let content = &block.content;
    let syntax = CommentSyntax::of(block.language());
    let mut tracker = code_comments::BlockCommentTracker::new();

    Ok(collect_valid_paragraph_blocks(
        content,
        |chunk, start, end, is_gap| {
            let block_kind = if is_gap {
                BlockKind::Gap
            } else {
                classify_code_chunk_tracked(chunk, syntax, &mut tracker)
            };

            create_sub_block_with_kind(block, chunk, start, end, block_kind).ok()
        },
    ))
}

fn collect_valid_paragraph_blocks<F>(content: &str, mut make_block: F) -> Vec<Block>
where
    F: FnMut(&str, usize, usize, bool) -> Option<Block>,
{
    let re = paragraph_break_regex();
    let mut blocks = Vec::new();
    let mut start_offset = 0;

    for mat in re.find_iter(content) {
        let end_offset = mat.start();

        if start_offset < end_offset
            && let Some(chunk) = content.get(start_offset..end_offset)
            && !chunk.is_empty()
            && let Some(block) = make_block(chunk, start_offset, end_offset, false)
        {
            blocks.push(block);
        }

        if let Some(gap_chunk) = content.get(mat.start()..mat.end())
            && let Some(block) = make_block(gap_chunk, mat.start(), mat.end(), true)
        {
            blocks.push(block);
        }

        start_offset = mat.end();
    }

    if start_offset < content.len()
        && let Some(chunk) = content.get(start_offset..)
        && !chunk.is_empty()
        && let Some(block) = make_block(chunk, start_offset, content.len(), false)
    {
        blocks.push(block);
    }

    blocks
}

fn split_code(block: &ParentBlock<'_>) -> Result<Vec<Block>> {
    split_code_review_units(block)
}

fn split_toml_structural_children(block: &ParentBlock<'_>, kind: BlockKind) -> Result<Vec<Block>> {
    let spans = match kind {
        BlockKind::Section => toml_blocks::split_section_children(&block.content)?,
        BlockKind::List => toml_blocks::split_list_children(&block.content)?,
        _ => Vec::new(),
    };

    spans_to_sub_blocks(block, &spans)
}

fn split_nix_structural_children(block: &ParentBlock<'_>) -> Result<Option<Vec<Block>>> {
    let Some(spans) = nix_blocks::split_structural_children(&block.content, block.kind)? else {
        return Ok(None);
    };

    Ok(Some(spans_to_sub_blocks(block, &spans)?))
}

fn spans_to_sub_blocks<T>(block: &ParentBlock<'_>, spans: &[T]) -> Result<Vec<Block>>
where
    T: StructuralSpan,
{
    spans
        .iter()
        .map(|span| {
            create_sub_block_with_kind(
                block,
                &block.content[span.start()..span.end()],
                span.start(),
                span.end(),
                span.kind(),
            )
        })
        .collect()
}

trait StructuralSpan {
    fn start(&self) -> usize;
    fn end(&self) -> usize;
    fn kind(&self) -> BlockKind;
}

impl StructuralSpan for toml_blocks::TomlSpan {
    fn start(&self) -> usize {
        self.start
    }

    fn end(&self) -> usize {
        self.end
    }

    fn kind(&self) -> BlockKind {
        self.kind
    }
}

impl StructuralSpan for nix_blocks::NixSpan {
    fn start(&self) -> usize {
        self.start
    }

    fn end(&self) -> usize {
        self.end
    }

    fn kind(&self) -> BlockKind {
        self.kind
    }
}

fn split_markdown_tree(block: &ParentBlock<'_>) -> Result<Vec<Block>> {
    let content = block.content.as_str();
    let tree = parse_with_language(content, &tree_sitter_md::LANGUAGE.into())
        .context("Failed to parse markdown")?;
    let root = tree.root_node();

    let mut headings = Vec::new();
    collect_markdown_heading_spans(root, content, &mut headings);
    headings.sort_by_key(|heading| heading.start);

    let Some(root_heading) = headings
        .first()
        .copied()
        .filter(|heading| heading.start == 0)
    else {
        return split_markdown_flat_range(block, 0, content.len());
    };

    let child_sections =
        immediate_markdown_child_sections(&headings, root_heading.level, content.len());

    if child_sections.is_empty() {
        let body = content.get(root_heading.end..).unwrap_or_default();

        if body.trim().is_empty() {
            return Ok(vec![block.block().clone()]);
        }

        let attached_blocks = split_markdown_flat_range_attaching_heading(
            block,
            root_heading.start,
            root_heading.end,
            content.len(),
        )?;

        if attached_blocks.len() == 1 && attached_blocks[0].content == block.content {
            return split_markdown_flat_range(block, root_heading.end, content.len());
        }

        return Ok(attached_blocks);
    }

    let mut blocks = Vec::new();
    let content_end = child_sections[0].start;
    // Keep headings attached to their body text, but do not create a standalone
    // title-only child when the first subsection starts immediately.
    let root_intro_body = content
        .get(root_heading.end..content_end)
        .unwrap_or_default();

    if !root_intro_body.trim().is_empty() {
        blocks.push(create_sub_block_with_kind(
            block,
            &content[root_heading.start..content_end],
            root_heading.start,
            content_end,
            BlockKind::Section,
        )?);
    }

    for section in child_sections {
        blocks.push(create_sub_block_with_kind(
            block,
            &content[section.start..section.end],
            section.start,
            section.end,
            BlockKind::Section,
        )?);
    }

    if blocks.is_empty() {
        return split_code(block);
    }

    Ok(blocks)
}

#[derive(Debug, Clone, Copy)]
struct MarkdownHeadingSpan {
    start: usize,
    end: usize,
    level: u8,
}

#[derive(Debug, Clone, Copy)]
struct MarkdownSectionSpan {
    start: usize,
    end: usize,
}

#[derive(Debug, Clone, Copy)]
struct MarkdownFlatPart {
    start: usize,
    end: usize,
    kind: BlockKind,
}

fn split_markdown_flat_range(
    block: &ParentBlock<'_>,
    start: usize,
    end: usize,
) -> Result<Vec<Block>> {
    split_markdown_flat_range_with_attached_heading(block, None, start, end)
}

fn split_markdown_flat_range_attaching_heading(
    block: &ParentBlock<'_>,
    heading_start: usize,
    body_start: usize,
    end: usize,
) -> Result<Vec<Block>> {
    split_markdown_flat_range_with_attached_heading(block, Some(heading_start), body_start, end)
}

fn split_markdown_flat_range_with_attached_heading(
    block: &ParentBlock<'_>,
    attached_heading_start: Option<usize>,
    start: usize,
    end: usize,
) -> Result<Vec<Block>> {
    if start >= end {
        return Ok(Vec::new());
    }

    let content = block.content.as_str();
    let slice = &content[start..end];
    let tree = parse_with_language(slice, &tree_sitter_md::LANGUAGE.into())
        .context("Failed to parse markdown")?;
    let root = tree.root_node();

    let mut spans = Vec::new();
    collect_markdown_spans(root, &mut spans);
    spans.sort_by_key(|span| span.start);

    let mut parts = Vec::new();
    let mut last_end = 0;

    for span in spans {
        if span.start > last_end {
            push_markdown_unstructured_part(slice, start, last_end, span.start, &mut parts);
        }

        parts.push(MarkdownFlatPart {
            start: start + span.start,
            end: start + span.end,
            kind: span.kind,
        });
        last_end = span.end;
    }

    if last_end < slice.len() {
        push_markdown_unstructured_part(slice, start, last_end, slice.len(), &mut parts);
    }

    attach_markdown_heading_to_first_content(content, &mut parts, attached_heading_start);

    parts
        .into_iter()
        .map(|part| {
            create_sub_block_with_kind(
                block,
                &content[part.start..part.end],
                part.start,
                part.end,
                part.kind,
            )
        })
        .collect()
}

fn push_markdown_unstructured_part(
    slice: &str,
    offset: usize,
    start: usize,
    end: usize,
    parts: &mut Vec<MarkdownFlatPart>,
) {
    let chunk = &slice[start..end];

    if chunk.is_empty() {
        return;
    }

    let kind = if chunk.trim().is_empty() {
        BlockKind::Gap
    } else {
        BlockKind::Paragraph
    };
    parts.push(MarkdownFlatPart {
        start: offset + start,
        end: offset + end,
        kind,
    });
}

fn attach_markdown_heading_to_first_content(
    content: &str,
    parts: &mut Vec<MarkdownFlatPart>,
    attached_heading_start: Option<usize>,
) {
    let Some(heading_start) = attached_heading_start else {
        return;
    };

    let Some(first_content_index) = parts.iter().position(|part| {
        part.kind != BlockKind::Gap && !content[part.start..part.end].trim().is_empty()
    }) else {
        return;
    };

    parts.drain(..first_content_index);

    if let Some(first) = parts.first_mut() {
        first.start = heading_start;
    }
}

fn collect_markdown_heading_spans(
    node: tree_sitter::Node<'_>,
    content: &str,
    headings: &mut Vec<MarkdownHeadingSpan>,
) {
    let mut pending = vec![node];

    while let Some(current) = pending.pop() {
        if let Some(level) = markdown_heading_level(current, content) {
            headings.push(MarkdownHeadingSpan {
                start: current.start_byte(),
                end: current.end_byte(),
                level,
            });
            continue;
        }

        let mut cursor = current.walk();
        let children = current.named_children(&mut cursor).collect::<Vec<_>>();
        pending.extend(children.into_iter().rev());
    }
}

fn immediate_markdown_child_sections(
    headings: &[MarkdownHeadingSpan],
    root_level: u8,
    content_len: usize,
) -> Vec<MarkdownSectionSpan> {
    let mut sections: Vec<MarkdownSectionSpan> = Vec::new();
    let mut level_stack = vec![root_level];

    for heading in headings.iter().skip(1) {
        while level_stack
            .last()
            .is_some_and(|level| *level >= heading.level)
        {
            level_stack.pop();
        }

        let parent_level = level_stack.last().copied().unwrap_or(root_level);

        if parent_level == root_level {
            if let Some(previous) = sections.last_mut() {
                previous.end = heading.start;
            }

            sections.push(MarkdownSectionSpan {
                start: heading.start,
                end: content_len,
            });
        }

        level_stack.push(heading.level);
    }

    sections
}

fn split_markdown_sentences(block: &ParentBlock<'_>) -> Result<Vec<Block>> {
    let content = block.content.as_str();
    let mut spans = Vec::new();
    let mut start = 0;
    let bytes = content.as_bytes();
    let mut idx = 0;

    while idx < bytes.len() {
        let ch = bytes[idx] as char;

        if matches!(ch, '.' | '!' | '?') {
            let mut end = idx + 1;

            while end < bytes.len() && bytes[end].is_ascii_whitespace() {
                end += 1;
            }

            spans.push((start, end));
            start = end;
            idx = end;
            continue;
        }

        idx += 1;
    }

    if start < bytes.len() {
        spans.push((start, bytes.len()));
    }

    let mut blocks = Vec::new();

    for (start, end) in spans {
        let chunk = &content[start..end];

        if chunk.trim().is_empty() {
            continue;
        }

        blocks.push(create_sub_block_with_kind(
            block,
            chunk,
            start,
            end,
            BlockKind::Sentence,
        )?);
    }

    if blocks.is_empty() {
        blocks.push(create_sub_block_with_kind(
            block,
            content,
            0,
            content.len(),
            BlockKind::Sentence,
        )?);
    }

    Ok(blocks)
}

fn split_sentences(block: &ParentBlock<'_>) -> Result<Vec<Block>> {
    split_markdown_sentences(block)
}

struct FunctionSplitConfig<'a> {
    language: tree_sitter::Language,
    function_kinds: &'a [&'a str],
    body_kind: &'a str,
    body_statement_kind: Option<&'a str>,
    signature_end: fn(&str, usize) -> usize,
    comment_kinds: &'a [&'a str],
    comment_syntax: CommentSyntax,
    trailing_delimiters: &'a [&'a str],
}

fn split_rust_function(block: &ParentBlock<'_>) -> Result<Vec<Block>> {
    split_function_with_parser(
        block,
        &FunctionSplitConfig {
            language: tree_sitter_rust::LANGUAGE.into(),
            function_kinds: &["function_item"],
            body_kind: "block",
            body_statement_kind: None,
            signature_end: signature_end_offset,
            comment_kinds: &["line_comment", "block_comment"],
            comment_syntax: CommentSyntax::of(Language::Rust),
            trailing_delimiters: &["}"],
        },
    )
}

fn split_rust_impl(block: &ParentBlock<'_>) -> Result<Vec<Block>> {
    let content = block.content.as_str();
    let tree = parse_with_language(content, &tree_sitter_rust::LANGUAGE.into())
        .context("Failed to parse impl")?;
    let root = tree.root_node();
    let mut cursor = root.walk();

    let Some(impl_node) = root
        .children(&mut cursor)
        .find(|child| child.kind() == "impl_item")
    else {
        return split_code(block);
    };

    review_unit_blocks_from_member_spans(
        block,
        collect_rust_impl_items(impl_node),
        CommentSyntax::of(Language::Rust),
    )
}

fn split_elisp_function(block: &ParentBlock<'_>) -> Result<Vec<Block>> {
    let content = block.content.as_str();
    let tree = parse_with_language(content, &tree_sitter_elisp::LANGUAGE.into())
        .context("Failed to parse elisp function")?;
    let root = tree.root_node();

    let Some(form_node) =
        find_named_descendant_any(root, &["function_definition", "macro_definition", "list"])
    else {
        return split_code(block);
    };

    let signature_end = match form_node.kind() {
        "function_definition" | "macro_definition" => elisp_definition_signature_end(form_node),
        "list" => elisp_ert_test_signature_end(form_node, content),
        _ => None,
    };

    let Some(signature_end) = signature_end else {
        return split_code(block);
    };

    if signature_end >= content.len() {
        return split_code(block);
    }

    let mut blocks = vec![create_sub_block_with_kind(
        block,
        &content[..signature_end],
        0,
        signature_end,
        BlockKind::FunctionSignature,
    )?];
    let mut tracker = code_comments::BlockCommentTracker::new();
    blocks.extend(collect_valid_paragraph_blocks(
        &content[signature_end..],
        |chunk, start, end, is_gap| {
            let kind = if is_gap {
                BlockKind::Gap
            } else {
                classify_code_chunk_tracked(chunk, CommentSyntax::of(Language::Elisp), &mut tracker)
            };

            create_sub_block_with_kind(
                block,
                chunk,
                signature_end + start,
                signature_end + end,
                kind,
            )
            .ok()
        },
    ));

    Ok(blocks)
}

fn elisp_definition_signature_end(node: tree_sitter::Node<'_>) -> Option<usize> {
    let name = node.child_by_field_name("name")?;
    let parameters = node.child_by_field_name("parameters");
    let docstring = node.child_by_field_name("docstring");

    collect_elisp_form_items(node, |child| {
        same_tree_sitter_node(child, name)
            || parameters.is_some_and(|parameters| same_tree_sitter_node(child, parameters))
            || docstring.is_some_and(|docstring| same_tree_sitter_node(child, docstring))
    })
    .first()
    .map(|node| node.start_byte())
}

fn elisp_ert_test_signature_end(node: tree_sitter::Node<'_>, content: &str) -> Option<usize> {
    if !matches!(elisp_list_head_symbol(node, content), Some("ert-deftest")) {
        return None;
    }

    let head = node.named_child(0)?;
    let name = node.named_child(1)?;
    let parameters = node.named_child(2)?;
    let docstring = node.named_child(3).filter(|node| node.kind() == "string");

    collect_elisp_form_items(node, |child| {
        same_tree_sitter_node(child, head)
            || same_tree_sitter_node(child, name)
            || same_tree_sitter_node(child, parameters)
            || docstring.is_some_and(|docstring| same_tree_sitter_node(child, docstring))
    })
    .first()
    .map(|node| node.start_byte())
}

fn collect_elisp_form_items<'a, F>(
    node: tree_sitter::Node<'a>,
    mut should_skip: F,
) -> Vec<tree_sitter::Node<'a>>
where
    F: FnMut(tree_sitter::Node<'a>) -> bool,
{
    let mut items = Vec::new();
    let mut cursor = node.walk();

    for child in node.children(&mut cursor) {
        if (child.is_named() || child.kind() == "comment") && !should_skip(child) {
            items.push(child);
        }
    }

    items
}

fn same_tree_sitter_node(left: tree_sitter::Node<'_>, right: tree_sitter::Node<'_>) -> bool {
    left.kind() == right.kind()
        && left.start_byte() == right.start_byte()
        && left.end_byte() == right.end_byte()
}

fn collect_rust_impl_items(impl_node: tree_sitter::Node<'_>) -> Vec<MemberSpan> {
    rust::collect_impl_member_spans(impl_node)
        .into_iter()
        .map(|member| MemberSpan {
            start_byte: member.start_byte,
            end_byte: member.end_byte,
            kind: member.kind,
        })
        .collect()
}

fn split_python_function(block: &ParentBlock<'_>) -> Result<Vec<Block>> {
    split_function_with_parser(
        block,
        &FunctionSplitConfig {
            language: tree_sitter_python::LANGUAGE.into(),
            function_kinds: &["function_definition"],
            body_kind: "block",
            body_statement_kind: None,
            signature_end: signature_end_before_body,
            comment_kinds: &["comment", "line_comment", "block_comment"],
            comment_syntax: CommentSyntax::of(Language::Python),
            trailing_delimiters: &[],
        },
    )
}

fn split_ruby_method(block: &ParentBlock<'_>) -> Result<Vec<Block>> {
    split_function_with_parser(
        block,
        &FunctionSplitConfig {
            language: tree_sitter_ruby::LANGUAGE.into(),
            function_kinds: &["method", "singleton_method"],
            body_kind: "body_statement",
            body_statement_kind: None,
            signature_end: signature_end_before_body,
            comment_kinds: &["comment"],
            comment_syntax: CommentSyntax::of(Language::Ruby),
            trailing_delimiters: &["end"],
        },
    )
}

fn split_js_function(block: &ParentBlock<'_>, lang: Language) -> Result<Vec<Block>> {
    let language = match lang {
        Language::TypeScript => tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into(),
        _ => tree_sitter_javascript::LANGUAGE.into(),
    };

    split_function_with_parser(
        block,
        &FunctionSplitConfig {
            language,
            function_kinds: &["function_declaration"],
            body_kind: "statement_block",
            body_statement_kind: None,
            signature_end: signature_end_offset,
            comment_kinds: &["comment", "line_comment", "block_comment"],
            comment_syntax: CommentSyntax::of(lang),
            trailing_delimiters: &["}"],
        },
    )
}

fn split_swift_function(block: &ParentBlock<'_>) -> Result<Vec<Block>> {
    split_function_with_parser(
        block,
        &FunctionSplitConfig {
            language: tree_sitter_swift::LANGUAGE.into(),
            function_kinds: &["function_declaration"],
            body_kind: "function_body",
            body_statement_kind: Some("statements"),
            signature_end: signature_end_offset,
            comment_kinds: &["comment", "multiline_comment"],
            comment_syntax: CommentSyntax::of(Language::Swift),
            trailing_delimiters: &["}"],
        },
    )
}

fn split_swift_type(block: &ParentBlock<'_>) -> Result<Vec<Block>> {
    let content = block.content.as_str();
    let tree = parse_with_language(content, &tree_sitter_swift::LANGUAGE.into())
        .context("Failed to parse swift type")?;
    let root = tree.root_node();
    let type_node = find_named_descendant(root, "class_declaration")
        .or_else(|| find_named_descendant(root, "protocol_declaration"));

    let Some(type_node) = type_node else {
        return split_code(block);
    };

    let Some(body) = type_node.child_by_field_name("body") else {
        return split_code(block);
    };

    if !swift::body_is_non_trivial(body, content) {
        return split_code(block);
    }

    review_unit_blocks_from_member_spans(
        block,
        collect_swift_type_items(body, content),
        CommentSyntax::of(Language::Swift),
    )
}

fn split_kotlin_function(block: &ParentBlock<'_>) -> Result<Vec<Block>> {
    split_function_with_parser(
        block,
        &FunctionSplitConfig {
            language: tree_sitter_kotlin_ng::LANGUAGE.into(),
            function_kinds: &["function_declaration"],
            body_kind: "function_body",
            body_statement_kind: Some("block"),
            signature_end: signature_end_offset,
            comment_kinds: &["line_comment", "block_comment"],
            comment_syntax: CommentSyntax::of(Language::Kotlin),
            trailing_delimiters: &["}"],
        },
    )
}

fn split_kotlin_type(block: &ParentBlock<'_>) -> Result<Vec<Block>> {
    let content = block.content.as_str();
    let tree = parse_with_language(content, &tree_sitter_kotlin_ng::LANGUAGE.into())
        .context("Failed to parse kotlin type")?;
    let root = tree.root_node();
    let type_node = find_named_descendant_any(root, &["class_declaration", "object_declaration"]);

    let Some(type_node) = type_node else {
        return split_code(block);
    };

    let Some(body) = kotlin_type_body(type_node) else {
        return split_code(block);
    };

    review_unit_blocks_from_member_spans(
        block,
        collect_kotlin_type_items(body, content),
        CommentSyntax::of(Language::Kotlin),
    )
}

fn split_java_function(block: &ParentBlock<'_>) -> Result<Vec<Block>> {
    split_function_with_parser(
        block,
        &FunctionSplitConfig {
            language: tree_sitter_java::LANGUAGE.into(),
            function_kinds: &[
                "method_declaration",
                "constructor_declaration",
                "compact_constructor_declaration",
            ],
            body_kind: "block",
            body_statement_kind: None,
            signature_end: signature_end_offset,
            comment_kinds: &["line_comment", "block_comment"],
            comment_syntax: CommentSyntax::of(Language::Java),
            trailing_delimiters: &["}"],
        },
    )
}

fn split_java_type(block: &ParentBlock<'_>) -> Result<Vec<Block>> {
    let content = block.content.as_str();
    let tree = parse_with_language(content, &tree_sitter_java::LANGUAGE.into())
        .context("Failed to parse java type")?;
    let root = tree.root_node();
    let type_node = find_named_descendant_any(
        root,
        &[
            "class_declaration",
            "interface_declaration",
            "enum_declaration",
            "record_declaration",
            "annotation_type_declaration",
        ],
    );

    let Some(type_node) = type_node else {
        return split_code(block);
    };

    let Some(body) = type_node.child_by_field_name("body") else {
        return split_code(block);
    };

    review_unit_blocks_from_member_spans(
        block,
        collect_java_type_items(body),
        CommentSyntax::of(Language::Java),
    )
}

fn split_csharp_function(block: &ParentBlock<'_>) -> Result<Vec<Block>> {
    let content = block.content.as_str();

    let Some(body_start) = content.find('{') else {
        return split_code(block);
    };

    let signature_end = signature_end_offset(content, body_start);

    if signature_end == 0 || signature_end > content.len() {
        return split_code(block);
    }

    let mut blocks = vec![create_sub_block_with_kind(
        block,
        &content[..signature_end],
        0,
        signature_end,
        BlockKind::FunctionSignature,
    )?];

    let rest = &content[signature_end..];
    let mut push_chunk = |chunk: &str, start: usize, end: usize, is_gap: bool| -> Result<()> {
        if is_gap {
            blocks.push(create_sub_block_with_kind(
                block,
                chunk,
                signature_end + start,
                signature_end + end,
                BlockKind::Gap,
            )?);
            return Ok(());
        }

        if let Some(comment_end) = leading_comment_prefix_len(chunk) {
            let comment = &chunk[..comment_end];
            blocks.push(create_sub_block_with_kind(
                block,
                comment,
                signature_end + start,
                signature_end + start + comment_end,
                BlockKind::Comment,
            )?);

            let remainder = &chunk[comment_end..];

            if !remainder.trim().is_empty() {
                blocks.push(create_sub_block_with_kind(
                    block,
                    remainder,
                    signature_end + start + comment_end,
                    signature_end + end,
                    BlockKind::CodeParagraph,
                )?);
            }

            return Ok(());
        }

        let kind = classify_code_chunk(chunk, CommentSyntax::of(Language::CSharp));
        blocks.push(create_sub_block_with_kind(
            block,
            chunk,
            signature_end + start,
            signature_end + end,
            kind,
        )?);

        Ok(())
    };

    let re = paragraph_break_regex();
    let mut start = 0;

    for mat in re.find_iter(rest) {
        if start < mat.start() {
            let chunk = &rest[start..mat.start()];

            if !chunk.is_empty() {
                push_chunk(chunk, start, mat.start(), false)?;
            }
        }

        let gap = &rest[mat.start()..mat.end()];
        push_chunk(gap, mat.start(), mat.end(), true)?;
        start = mat.end();
    }

    if start < rest.len() {
        let chunk = &rest[start..];

        if !chunk.is_empty() {
            push_chunk(chunk, start, rest.len(), false)?;
        }
    }

    Ok(blocks)
}

fn split_csharp_type(block: &ParentBlock<'_>) -> Result<Vec<Block>> {
    let content = block.content.as_str();
    let tree = parse_with_language(content, &tree_sitter_c_sharp::LANGUAGE.into())
        .context("Failed to parse csharp type")?;
    let root = tree.root_node();
    let type_node = find_named_descendant_any(
        root,
        &[
            "class_declaration",
            "interface_declaration",
            "enum_declaration",
            "record_declaration",
            "struct_declaration",
        ],
    );

    let Some(type_node) = type_node else {
        return split_code(block);
    };

    let Some(body) = type_node.child_by_field_name("body") else {
        return split_code(block);
    };

    review_unit_blocks_from_member_spans(
        block,
        collect_csharp_type_items(body),
        CommentSyntax::of(Language::CSharp),
    )
}

fn split_ruby_scope(block: &ParentBlock<'_>) -> Result<Vec<Block>> {
    let content = block.content.as_str();
    let tree = parse_with_language(content, &tree_sitter_ruby::LANGUAGE.into())
        .context("Failed to parse ruby scope")?;
    let root = tree.root_node();
    let scope_node = find_named_descendant_any(root, &["module", "class"]);

    let Some(scope_node) = scope_node else {
        return split_code(block);
    };

    review_unit_blocks_from_member_spans(
        block,
        collect_ruby_scope_items(scope_node, content),
        CommentSyntax::of(Language::Ruby),
    )
}

fn split_php_function(block: &ParentBlock<'_>) -> Result<Vec<Block>> {
    split_function_with_parser(
        block,
        &FunctionSplitConfig {
            language: tree_sitter_php::LANGUAGE_PHP_ONLY.into(),
            function_kinds: &["function_definition", "method_declaration"],
            body_kind: "compound_statement",
            body_statement_kind: None,
            signature_end: signature_end_offset,
            comment_kinds: &["comment"],
            comment_syntax: CommentSyntax::of(Language::Php),
            trailing_delimiters: &["}"],
        },
    )
}

fn split_php_type(block: &ParentBlock<'_>) -> Result<Vec<Block>> {
    let content = block.content.as_str();
    let tree = parse_with_language(content, &tree_sitter_php::LANGUAGE_PHP_ONLY.into())
        .context("Failed to parse php type")?;
    let root = tree.root_node();
    let type_node = find_named_descendant_any(
        root,
        &[
            "class_declaration",
            "interface_declaration",
            "trait_declaration",
            "enum_declaration",
        ],
    );

    let Some(type_node) = type_node else {
        return split_code(block);
    };

    let Some(body) = type_node.child_by_field_name("body") else {
        return split_code(block);
    };

    review_unit_blocks_from_member_spans(
        block,
        collect_php_type_items(body),
        CommentSyntax::of(Language::Php),
    )
}

fn split_c_function(block: &ParentBlock<'_>) -> Result<Vec<Block>> {
    split_function_with_parser(
        block,
        &FunctionSplitConfig {
            language: tree_sitter_c::LANGUAGE.into(),
            function_kinds: &["function_definition"],
            body_kind: "compound_statement",
            body_statement_kind: None,
            signature_end: signature_end_offset,
            comment_kinds: &["comment"],
            comment_syntax: CommentSyntax::of(Language::C),
            trailing_delimiters: &["}"],
        },
    )
}

fn split_c_type(block: &ParentBlock<'_>) -> Result<Vec<Block>> {
    let content = block.content.as_str();
    let tree = parse_with_language(content, &tree_sitter_c::LANGUAGE.into())
        .context("Failed to parse C type")?;
    let root = tree.root_node();
    let type_node = find_named_descendant_any(
        root,
        &[
            "type_definition",
            "struct_specifier",
            "union_specifier",
            "enum_specifier",
        ],
    );

    let Some(type_node) = type_node else {
        return split_code(block);
    };

    review_unit_blocks_from_member_spans(
        block,
        collect_c_type_items(type_node),
        CommentSyntax::of(Language::C),
    )
}

fn split_function_with_parser(
    block: &ParentBlock<'_>,
    config: &FunctionSplitConfig<'_>,
) -> Result<Vec<Block>> {
    let tree = parse_with_language(&block.content, &config.language)
        .context("Failed to parse function block")?;
    let root = tree.root_node();

    let Some(function_node) = find_named_descendant_any(root, config.function_kinds) else {
        return split_code(block);
    };

    let Some(body_node) = find_named_descendant(function_node, config.body_kind) else {
        return split_code(block);
    };

    let split_node = config
        .body_statement_kind
        .and_then(|kind| find_named_descendant(body_node, kind))
        .unwrap_or(body_node);

    let mut blocks = Vec::new();
    let content = block.content.as_str();
    let signature_end = (config.signature_end)(content, body_node.start_byte());

    if signature_end > 0 {
        blocks.push(create_sub_block_with_kind(
            block,
            &content[..signature_end],
            0,
            signature_end,
            BlockKind::FunctionSignature,
        )?);
    }

    let nodes = collect_body_nodes(split_node, config.comment_kinds);

    if nodes.is_empty() {
        return split_code(block);
    }

    let mut last_end = signature_end;
    let mut current_start: Option<usize> = None;
    let mut current_end = signature_end;
    let mut last_kind: Option<BlockKind> = None;

    for (idx, node) in nodes.iter().enumerate() {
        let start = node.start_byte();
        let gap = if start > last_end {
            &content[last_end..start]
        } else {
            ""
        };
        let gap_has_blank = paragraph_break_regex().is_match(gap);
        let gap_prefix_len = if gap_has_blank {
            gap_prefix_length(gap)
        } else {
            0
        };
        let leading_start = last_end + gap_prefix_len;

        let mut end = node.end_byte();

        if idx == nodes.len().saturating_sub(1)
            && config
                .trailing_delimiters
                .iter()
                .any(|delimiter| content[end..].trim() == *delimiter)
        {
            end = content.len();
        }

        let node_kind = if config.comment_kinds.iter().any(|kind| *kind == node.kind()) {
            BlockKind::Comment
        } else {
            BlockKind::CodeParagraph
        };

        if (gap_has_blank
            || last_kind == Some(BlockKind::Comment)
            || node_kind == BlockKind::Comment)
            && let Some(start_idx) = current_start.take()
        {
            blocks.push(create_sub_block_with_kind(
                block,
                &content[start_idx..current_end],
                start_idx,
                current_end,
                BlockKind::CodeParagraph,
            )?);
        }

        if gap_prefix_len > 0 {
            let gap_prefix_end = last_end + gap_prefix_len;
            blocks.push(create_sub_block_with_kind(
                block,
                &content[last_end..gap_prefix_end],
                last_end,
                gap_prefix_end,
                BlockKind::Gap,
            )?);
        }

        if node_kind == BlockKind::Comment {
            blocks.push(create_sub_block_with_kind(
                block,
                &content[leading_start..end],
                leading_start,
                end,
                node_kind,
            )?);
            last_kind = Some(BlockKind::Comment);
            last_end = end;
            continue;
        }

        if current_start.is_none() || gap_has_blank || last_kind == Some(BlockKind::Comment) {
            current_start = Some(leading_start);
            current_end = end;
        } else {
            current_end = end;
        }

        last_kind = Some(BlockKind::CodeParagraph);
        last_end = end;
    }

    if let Some(start_idx) = current_start.take() {
        blocks.push(create_sub_block_with_kind(
            block,
            &content[start_idx..current_end],
            start_idx,
            current_end,
            BlockKind::CodeParagraph,
        )?);
    }

    if last_end < content.len() {
        let tail = &content[last_end..];
        let kind = classify_code_chunk(tail, config.comment_syntax);

        if !tail.is_empty() && kind != BlockKind::Gap {
            blocks.push(create_sub_block_with_kind(
                block,
                tail,
                last_end,
                content.len(),
                kind,
            )?);
        }
    }

    Ok(blocks)
}

#[derive(Debug, Clone)]
struct MarkdownSpan {
    start: usize,
    end: usize,
    kind: BlockKind,
}

fn collect_markdown_spans(node: tree_sitter::Node<'_>, spans: &mut Vec<MarkdownSpan>) {
    let mut pending = vec![node];

    while let Some(current) = pending.pop() {
        if let Some(kind) = markdown_kind(current.kind()) {
            spans.push(MarkdownSpan {
                start: current.start_byte(),
                end: current.end_byte(),
                kind,
            });
            continue;
        }

        let mut cursor = current.walk();
        let children = current.named_children(&mut cursor).collect::<Vec<_>>();
        pending.extend(children.into_iter().rev());
    }
}

fn markdown_kind(kind: &str) -> Option<BlockKind> {
    match kind {
        "atx_heading" | "setext_heading" => Some(BlockKind::Header),
        "paragraph" => Some(BlockKind::Paragraph),
        "list" => Some(BlockKind::List),
        "list_item" => Some(BlockKind::ListItem),
        "fenced_code_block" | "indented_code_block" => Some(BlockKind::CodeBlock),
        "block_quote" => Some(BlockKind::Quote),
        "thematic_break" | "html_block" | "link_reference_definition" | "table" => {
            Some(BlockKind::Element)
        }
        _ => None,
    }
}

fn signature_end_offset(content: &str, block_start: usize) -> usize {
    let bytes = content.as_bytes();

    if block_start >= bytes.len() {
        return bytes.len();
    }

    let mut end = block_start.saturating_add(1);

    if bytes.get(block_start + 1) == Some(&b'\r') && bytes.get(block_start + 2) == Some(&b'\n') {
        end = block_start + 3;
    } else if bytes.get(block_start + 1) == Some(&b'\n') {
        end = block_start + 2;
    }

    end.min(bytes.len())
}

fn signature_end_before_body(content: &str, block_start: usize) -> usize {
    if block_start == 0 || block_start > content.len() {
        return block_start.min(content.len());
    }

    let prefix = &content[..block_start];
    prefix.rfind('\n').map(|idx| idx + 1).unwrap_or(block_start)
}

fn collect_body_nodes<'a>(
    body_node: tree_sitter::Node<'a>,
    comment_kinds: &[&str],
) -> Vec<tree_sitter::Node<'a>> {
    let mut nodes = Vec::new();
    let mut cursor = body_node.walk();

    for child in body_node.children(&mut cursor) {
        if child.is_named() || comment_kinds.iter().any(|kind| *kind == child.kind()) {
            nodes.push(child);
        }
    }

    nodes
}

fn collect_swift_type_items(body: tree_sitter::Node<'_>, content: &str) -> Vec<MemberSpan> {
    swift::collect_type_member_spans(body, content)
        .into_iter()
        .map(|member| MemberSpan {
            start_byte: member.start_byte,
            end_byte: member.end_byte,
            kind: member.kind,
        })
        .collect()
}

/// A recognised member of a type or scope body, relative to the parent block.
#[derive(Debug, Clone, Copy)]
struct MemberSpan {
    start_byte: usize,
    end_byte: usize,
    kind: BlockKind,
}

impl MemberSpan {
    fn of_node(node: tree_sitter::Node<'_>, kind: BlockKind) -> Self {
        Self {
            start_byte: node.start_byte(),
            end_byte: node.end_byte(),
            kind,
        }
    }
}

/// Turn recognised members into review units that tile the parent exactly.
///
/// `members` are sibling nodes in source order, so they never overlap.
/// Bytes outside every member (type headers, closing delimiters, comments,
/// initializers, unrecognised members) become their own units so that
/// approving every unit really covers the whole parent.
fn review_unit_blocks_from_member_spans(
    parent: &ParentBlock<'_>,
    members: Vec<MemberSpan>,
    syntax: CommentSyntax,
) -> Result<Vec<Block>> {
    if members.is_empty() {
        return split_code(parent);
    }

    let content = parent.content.as_str();
    let mut blocks = Vec::with_capacity(members.len() * 2 + 1);
    let mut cursor = 0;

    for member in members {
        if cursor < member.start_byte {
            let chunk = &content[cursor..member.start_byte];
            blocks.push(create_sub_block_with_kind(
                parent,
                chunk,
                cursor,
                member.start_byte,
                classify_code_chunk(chunk, syntax),
            )?);
        }

        blocks.push(create_sub_block_with_kind(
            parent,
            &content[member.start_byte..member.end_byte],
            member.start_byte,
            member.end_byte,
            member.kind,
        )?);
        cursor = member.end_byte;
    }

    if cursor < content.len() {
        let chunk = &content[cursor..];
        blocks.push(create_sub_block_with_kind(
            parent,
            chunk,
            cursor,
            content.len(),
            classify_code_chunk(chunk, syntax),
        )?);
    }

    Ok(blocks)
}

fn collect_java_type_items(body: tree_sitter::Node<'_>) -> Vec<MemberSpan> {
    let mut cursor = body.walk();

    body.named_children(&mut cursor)
        .filter_map(|child| {
            let kind = match child.kind() {
                "field_declaration" => BlockKind::Variable,
                "constant_declaration" => BlockKind::Const,
                "method_declaration"
                | "constructor_declaration"
                | "compact_constructor_declaration" => BlockKind::Method,
                "class_declaration" => BlockKind::Class,
                "interface_declaration" => BlockKind::Interface,
                "enum_declaration" => BlockKind::Enum,
                "record_declaration" => BlockKind::Struct,
                "annotation_type_declaration" => BlockKind::Type,
                _ => return None,
            };

            Some(MemberSpan::of_node(child, kind))
        })
        .collect()
}

fn collect_kotlin_type_items(body: tree_sitter::Node<'_>, content: &str) -> Vec<MemberSpan> {
    let mut cursor = body.walk();

    body.named_children(&mut cursor)
        .filter_map(|child| {
            let kind = match child.kind() {
                "function_declaration" => {
                    if find_named_descendant(child, "function_body").is_some() {
                        BlockKind::Method
                    } else {
                        BlockKind::FunctionSignature
                    }
                }
                "property_declaration" => {
                    classify_kotlin_property_kind(&content[child.start_byte()..child.end_byte()])
                }
                "class_declaration" => classify_kotlin_class_kind(child, content),
                "object_declaration" | "companion_object" => BlockKind::Class,
                "secondary_constructor" => BlockKind::Method,
                _ => return None,
            };

            Some(MemberSpan::of_node(child, kind))
        })
        .collect()
}

fn collect_csharp_type_items(body: tree_sitter::Node<'_>) -> Vec<MemberSpan> {
    let mut cursor = body.walk();

    body.named_children(&mut cursor)
        .filter_map(|child| {
            let kind = match child.kind() {
                "field_declaration" | "property_declaration" | "event_declaration" => {
                    BlockKind::Variable
                }
                "method_declaration" | "constructor_declaration" => BlockKind::Method,
                "class_declaration" => BlockKind::Class,
                "interface_declaration" => BlockKind::Interface,
                "enum_declaration" => BlockKind::Enum,
                "record_declaration" | "struct_declaration" => BlockKind::Struct,
                _ => return None,
            };

            Some(MemberSpan::of_node(child, kind))
        })
        .collect()
}

fn leading_comment_prefix_len(chunk: &str) -> Option<usize> {
    code_comments::leading_c_style_comment_prefix_len(chunk)
}

/// Direct members of a Ruby scope. A nested `class`/`module` is a single
/// unit; its own members are never emitted again alongside it.
fn collect_ruby_scope_items(scope_node: tree_sitter::Node<'_>, content: &str) -> Vec<MemberSpan> {
    let Some(body) = scope_node.child_by_field_name("body") else {
        return Vec::new();
    };

    let mut cursor = body.walk();

    body.named_children(&mut cursor)
        .filter_map(|child| {
            let kind = match child.kind() {
                "class" => BlockKind::Class,
                "module" => BlockKind::Namespace,
                "method" | "singleton_method" => BlockKind::Method,
                "assignment" if ruby_assignment_targets_constant(child) => BlockKind::Const,
                "call" if ruby_call_is_import(child, content) => BlockKind::Import,
                _ => return None,
            };

            Some(MemberSpan::of_node(child, kind))
        })
        .collect()
}

fn ruby_call_is_import(node: tree_sitter::Node<'_>, content: &str) -> bool {
    matches!(
        ruby_call_method_name(node, content).as_deref(),
        Some("require") | Some("require_relative")
    )
}

fn collect_php_type_items(body: tree_sitter::Node<'_>) -> Vec<MemberSpan> {
    let mut cursor = body.walk();

    body.named_children(&mut cursor)
        .filter_map(|child| {
            let kind = match child.kind() {
                "const_declaration" | "enum_case" => BlockKind::Const,
                "property_declaration" => BlockKind::Variable,
                "method_declaration" => BlockKind::Method,
                "use_declaration" => BlockKind::Impl,
                _ => return None,
            };

            Some(MemberSpan::of_node(child, kind))
        })
        .collect()
}

fn collect_c_type_items(type_node: tree_sitter::Node<'_>) -> Vec<MemberSpan> {
    let specifier = if type_node.kind() == "type_definition" {
        type_node.child_by_field_name("type").unwrap_or(type_node)
    } else {
        type_node
    };

    let Some(body) = specifier.child_by_field_name("body") else {
        return Vec::new();
    };

    let mut cursor = body.walk();

    body.children(&mut cursor)
        .filter_map(|child| {
            let kind = match child.kind() {
                "field_declaration" => BlockKind::Variable,
                "enumerator" => BlockKind::Const,
                "comment" => BlockKind::Comment,
                _ => return None,
            };

            Some(MemberSpan::of_node(child, kind))
        })
        .collect()
}

fn gap_prefix_length(gap: &str) -> usize {
    if gap.is_empty() {
        return 0;
    }

    gap.rfind('\n').map(|idx| idx + 1).unwrap_or(gap.len())
}

fn classify_code_chunk(chunk: &str, syntax: CommentSyntax) -> BlockKind {
    let mut tracker = code_comments::BlockCommentTracker::new();
    classify_code_chunk_tracked(chunk, syntax, &mut tracker)
}

fn classify_code_chunk_tracked(
    chunk: &str,
    syntax: CommentSyntax,
    tracker: &mut code_comments::BlockCommentTracker,
) -> BlockKind {
    let trimmed = chunk.trim();

    if trimmed.is_empty() {
        return BlockKind::Gap;
    }

    if trimmed.chars().all(|ch| ch == '}' || ch == ';') {
        return BlockKind::Gap;
    }

    if tracker.chunk_is_comment_only(chunk, syntax) {
        BlockKind::Comment
    } else {
        BlockKind::CodeParagraph
    }
}

fn create_sub_block_with_kind(
    parent: &ParentBlock<'_>,
    content: &str,
    start_offset: usize,
    end_offset: usize,
    kind: BlockKind,
) -> Result<Block> {
    let mut block = parent.child(kind, ByteSpan::new(start_offset, end_offset))?;
    assert_eq!(block.content, content, "sub-split range must name content");
    block.tags = parent.tags.clone();
    Ok(block)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::analysis::Language;
    use crate::block::Block;

    fn make_block(content: &str, kind: BlockKind) -> Block {
        match Block::from_file_range(content, kind, ByteSpan::new(0, content.len())) {
            Ok(block) => block,
            Err(error) => panic!("test source range must be valid: {error}"),
        }
    }

    /// Coverage and review skip the split whenever the predicate says it
    /// cannot yield new review units, so for every language, kind, and size
    /// on either side of the review-unit limits the split must fail, return
    /// structural children, or return the block itself.
    #[test]
    fn skipped_splits_never_yield_new_review_units() {
        const LANGUAGES: [Language; 34] = [
            Language::Rust,
            Language::Swift,
            Language::Elisp,
            Language::JavaScript,
            Language::TypeScript,
            Language::Java,
            Language::Kotlin,
            Language::CSharp,
            Language::Python,
            Language::Ruby,
            Language::Php,
            Language::Go,
            Language::C,
            Language::Cpp,
            Language::Zig,
            Language::Lua,
            Language::Dart,
            Language::Scala,
            Language::Haskell,
            Language::OCaml,
            Language::Elixir,
            Language::Clojure,
            Language::Sql,
            Language::Yaml,
            Language::Json,
            Language::Html,
            Language::Css,
            Language::Shell,
            Language::Markdown,
            Language::Toml,
            Language::Nix,
            Language::Just,
            Language::Text,
            Language::Unknown,
        ];
        const KINDS: [BlockKind; 36] = [
            BlockKind::TextBlock,
            BlockKind::Code,
            BlockKind::Gap,
            BlockKind::Comment,
            BlockKind::Section,
            BlockKind::Preamble,
            BlockKind::Function,
            BlockKind::Struct,
            BlockKind::Enum,
            BlockKind::Impl,
            BlockKind::Module,
            BlockKind::Modules,
            BlockKind::Import,
            BlockKind::Const,
            BlockKind::Static,
            BlockKind::Macro,
            BlockKind::Class,
            BlockKind::Export,
            BlockKind::Variable,
            BlockKind::Decorator,
            BlockKind::Interface,
            BlockKind::Type,
            BlockKind::Method,
            BlockKind::Command,
            BlockKind::CodeParagraph,
            BlockKind::Header,
            BlockKind::Paragraph,
            BlockKind::CodeBlock,
            BlockKind::List,
            BlockKind::ListItem,
            BlockKind::Quote,
            BlockKind::Element,
            BlockKind::Content,
            BlockKind::Sentence,
            BlockKind::Imports,
            BlockKind::FunctionSignature,
        ];

        for line_count in [
            1,
            MAX_REVIEW_UNIT_SPAN_LINES + 1,
            MAX_MARKDOWN_REVIEW_UNIT_SPAN_LINES + 1,
        ] {
            // Blank-line-separated statements: every code, paragraph, and
            // sentence splitter cuts this into several review units, so a
            // wrongly skipped split cannot pass as "only itself".
            let content = (0..line_count)
                .map(|line| if line % 2 == 0 { "x = 1.\n" } else { "\n" })
                .collect::<String>();

            for kind in KINDS {
                let block = make_block(&content, kind);

                for lang in LANGUAGES {
                    if may_split_into_review_units(&block, lang) {
                        continue;
                    }

                    let Ok(result) = split_result(&block, lang) else {
                        continue;
                    };

                    let only_itself = matches!(
                        result.blocks.as_slice(),
                        [unit] if unit.content == block.content
                            && unit.byte_span() == block.byte_span()
                    );
                    assert!(
                        result.semantics == SubSplitSemantics::StructuralChildren || only_itself,
                        "{lang:?} {kind:?} with {line_count} lines was skipped but splits into {} review units",
                        result.blocks.len()
                    );
                }
            }
        }
    }

    fn merge_blocks(blocks: Vec<Block>) -> String {
        blocks.into_iter().map(|b| b.content).collect()
    }

    #[test]
    fn test_split_code_simple() {
        let content = "fn foo() {\n    print();\n}";
        let block = make_block(content, BlockKind::Code);
        let chunks = split(&block, Language::Rust).unwrap();
        assert_eq!(chunks.len(), 1);
        assert_eq!(chunks[0].kind, BlockKind::Code);
        assert_eq!(chunks[0].content, content);
    }

    #[test]
    fn test_split_code_multiple() {
        let content = "fn foo() {\n    part1();\n\n    part2();\n}";
        let block = make_block(content, BlockKind::Code);
        let chunks = split_result_for_child_navigation(&block, Language::Rust)
            .unwrap()
            .blocks;

        // "fn foo() {\n    part1();" (CodeParagraph)
        // "\n\n" (Gap)
        // "    part2();\n}" (CodeParagraph)
        assert_eq!(chunks.len(), 3);
        assert_eq!(chunks[0].kind, BlockKind::CodeParagraph);
        assert_eq!(chunks[1].kind, BlockKind::Gap);
        assert_eq!(chunks[2].kind, BlockKind::CodeParagraph);

        assert_eq!(merge_blocks(chunks), content);
    }

    #[test]
    fn test_split_markdown() {
        let content = "Para 1.\n\nPara 2.";
        let block = make_block(content, BlockKind::Code);
        let chunks = split_result_for_child_navigation(&block, Language::Markdown)
            .unwrap()
            .blocks;

        let kinds: Vec<BlockKind> = chunks.iter().map(|b| b.kind).collect();
        assert_eq!(
            kinds,
            vec![BlockKind::Paragraph, BlockKind::Gap, BlockKind::Paragraph]
        );

        assert_eq!(merge_blocks(chunks), content);
    }

    #[test]
    fn test_split_text_sentences() {
        let content = "Line one. Line two?";
        let block = make_block(content, BlockKind::Paragraph);
        let chunks = split(&block, Language::Text).unwrap();
        assert_eq!(chunks.len(), 1);
        assert_eq!(chunks[0].kind, BlockKind::Paragraph);
        assert_eq!(merge_blocks(chunks), content);
    }

    #[test]
    fn test_split_text_sentences_when_block_exceeds_threshold() {
        let content = "Line one. Line two?";
        let block = make_block(content, BlockKind::Paragraph);
        let chunks = split_result_for_child_navigation(&block, Language::Text)
            .unwrap()
            .blocks;
        assert_eq!(chunks.len(), 2);
        assert_eq!(chunks[0].kind, BlockKind::Sentence);
        assert_eq!(merge_blocks(chunks), content);
    }

    #[test]
    fn forced_markdown_section_split_creates_inclusive_section_children_under_threshold() {
        let content =
            "# Root\nIntro paragraph.\n\n## Coding\nDetails live here.\n\n### Dev Guide\nSteps.\n";
        let block = make_block(content, BlockKind::Section);
        let result = split_result_for_child_navigation(&block, Language::Markdown).unwrap();
        assert_eq!(result.semantics, SubSplitSemantics::StructuralChildren);

        let sections: Vec<_> = result
            .blocks
            .iter()
            .filter(|block| block.kind != BlockKind::Gap)
            .collect();
        assert_eq!(sections.len(), 2);
        assert!(
            sections
                .iter()
                .all(|block| block.kind == BlockKind::Section)
        );
        assert_eq!(sections[0].content, "# Root\nIntro paragraph.\n\n");
        assert_eq!(
            sections[1].content,
            "## Coding\nDetails live here.\n\n### Dev Guide\nSteps.\n"
        );
        assert_eq!(merge_blocks(result.blocks.clone()), content);

        let coding_section = result
            .blocks
            .into_iter()
            .find(|block| block.content.starts_with("## Coding"))
            .unwrap_or_else(|| panic!("expected nested section child"));
        let nested =
            split_result_for_child_navigation(&coding_section, Language::Markdown).unwrap();
        let nested_sections: Vec<_> = nested
            .blocks
            .iter()
            .filter(|block| block.kind != BlockKind::Gap)
            .collect();
        assert_eq!(nested_sections.len(), 2);
        assert!(
            nested_sections
                .iter()
                .all(|block| block.kind == BlockKind::Section)
        );
        assert_eq!(
            nested_sections[0].content,
            "## Coding\nDetails live here.\n\n"
        );
        assert_eq!(nested_sections[1].content, "### Dev Guide\nSteps.\n");
    }

    #[test]
    fn forced_markdown_section_split_skips_title_only_root_before_child_sections() {
        let content = "# Root\n\n## Coding\nDetails live here.\n\n## Testing\nTest details.\n";
        let block = make_block(content, BlockKind::Section);
        let result = split_result_for_child_navigation(&block, Language::Markdown).unwrap();
        assert_eq!(result.semantics, SubSplitSemantics::StructuralChildren);

        let sections: Vec<_> = result
            .blocks
            .iter()
            .filter(|block| block.kind != BlockKind::Gap)
            .collect();
        assert_eq!(sections.len(), 2);
        assert!(
            sections
                .iter()
                .all(|block| block.kind == BlockKind::Section)
        );
        assert_eq!(sections[0].content, "## Coding\nDetails live here.\n\n");
        assert_eq!(sections[1].content, "## Testing\nTest details.\n");
    }

    #[test]
    fn forced_markdown_leaf_section_split_attaches_header_to_first_body_child() {
        let content = "# Notes\n\nPara one.\n\nPara two.";
        let block = make_block(content, BlockKind::Section);
        let result = split_result_for_child_navigation(&block, Language::Markdown).unwrap();
        assert_eq!(result.semantics, SubSplitSemantics::StructuralChildren);

        let review_blocks: Vec<_> = result
            .blocks
            .iter()
            .filter(|block| block.kind != BlockKind::Gap)
            .collect();
        assert_eq!(review_blocks.len(), 2);
        assert_eq!(review_blocks[0].kind, BlockKind::Paragraph);
        assert_eq!(review_blocks[0].content, "# Notes\n\nPara one.\n");
        assert_eq!(review_blocks[1].kind, BlockKind::Paragraph);
        assert_eq!(review_blocks[1].content, "Para two.");
        assert!(
            !result
                .blocks
                .iter()
                .any(|block| block.kind == BlockKind::Header)
        );
        assert_eq!(merge_blocks(result.blocks), content);
    }

    #[test]
    fn forced_markdown_title_only_section_does_not_create_standalone_header() {
        let content = "# Notes\n";
        let block = make_block(content, BlockKind::Section);
        let result = split_result_for_child_navigation(&block, Language::Markdown).unwrap();

        assert_eq!(result.blocks.len(), 1);
        assert_eq!(result.blocks[0].kind, BlockKind::Section);
        assert_eq!(result.blocks[0].content, content);
    }

    #[test]
    fn forced_markdown_paragraph_split_creates_sentence_children_under_threshold() {
        let content = "Sentence one. Sentence two?";
        let block = make_block(content, BlockKind::Paragraph);
        let result = split_result_for_child_navigation(&block, Language::Markdown).unwrap();
        assert_eq!(result.semantics, SubSplitSemantics::ReviewUnits);
        let kinds: Vec<_> = result.blocks.iter().map(|block| block.kind).collect();
        assert_eq!(kinds, vec![BlockKind::Sentence, BlockKind::Sentence]);
        assert_eq!(merge_blocks(result.blocks), content);
    }

    #[test]
    fn test_split_toml_table_into_structural_children() {
        let content = "[database]\nports = [8001, 8002]\ntargets = { primary = \"cache\", secondary = \"backup\" }\n";
        let block = make_block(content, BlockKind::Section);
        let result = split_result(&block, Language::Toml).unwrap();
        assert_eq!(result.semantics, SubSplitSemantics::StructuralChildren);
        let chunks = result.blocks;
        let kinds: Vec<_> = chunks.iter().map(|block| block.kind).collect();
        assert!(!kinds.contains(&BlockKind::Preamble));
        assert!(kinds.contains(&BlockKind::List));
        assert!(kinds.contains(&BlockKind::Section));
        assert!(
            chunks
                .iter()
                .any(|block| block.content.contains("ports = [8001, 8002]"))
        );
        assert!(
            chunks
                .iter()
                .any(|block| block.content.contains("targets = { primary = \"cache\""))
        );
    }

    #[test]
    fn test_small_toml_table_still_splits_structurally_under_threshold() {
        let content = "[owner]\nname = \"sample\"\nactive = true\n";
        let block = make_block(content, BlockKind::Section);
        let result = split_result(&block, Language::Toml).unwrap();
        assert_eq!(result.semantics, SubSplitSemantics::StructuralChildren);
        let kinds: Vec<_> = result.blocks.iter().map(|block| block.kind).collect();
        assert_eq!(kinds, vec![BlockKind::Content, BlockKind::Content]);
    }

    #[test]
    fn test_small_toml_list_still_splits_structurally_under_threshold() {
        let content = "keywords = [\"blue\", \"green\"]";
        let block = make_block(content, BlockKind::List);
        let result = split_result(&block, Language::Toml).unwrap();
        assert_eq!(result.semantics, SubSplitSemantics::StructuralChildren);
        let kinds: Vec<_> = result.blocks.iter().map(|block| block.kind).collect();
        assert_eq!(kinds, vec![BlockKind::Content, BlockKind::Content]);
        assert!(
            result
                .blocks
                .iter()
                .any(|block| block.content == "\"blue\"")
        );
        assert!(
            result
                .blocks
                .iter()
                .any(|block| block.content == "\"green\"")
        );
    }

    #[test]
    fn test_small_nix_variable_still_splits_structurally_under_threshold() {
        let content =
            "selected = if enabled then { system = \"linux\"; } else { system = \"other\"; };";
        let block = make_block(content, BlockKind::Variable);
        let result = split_result(&block, Language::Nix).unwrap();
        assert_eq!(result.semantics, SubSplitSemantics::StructuralChildren);
        let kinds: Vec<_> = result
            .blocks
            .iter()
            .filter(|block| block.kind != BlockKind::Gap)
            .map(|block| block.kind)
            .collect();
        assert!(kinds.contains(&BlockKind::Preamble));
        assert_eq!(
            kinds
                .iter()
                .filter(|kind| **kind == BlockKind::Section)
                .count(),
            2
        );
        assert_eq!(merge_blocks(result.blocks), content);
    }

    #[test]
    fn test_small_nix_attrset_still_splits_structurally_under_threshold() {
        let content = "{ inherit name; meta = { role = \"worker\"; }; }";
        let block = make_block(content, BlockKind::Section);
        let result = split_result(&block, Language::Nix).unwrap();
        assert_eq!(result.semantics, SubSplitSemantics::StructuralChildren);
        let kinds: Vec<_> = result
            .blocks
            .iter()
            .filter(|block| block.kind != BlockKind::Gap)
            .map(|block| block.kind)
            .collect();
        assert!(kinds.contains(&BlockKind::Import));
        assert!(kinds.contains(&BlockKind::Variable));
        assert_eq!(merge_blocks(result.blocks), content);
    }

    #[test]
    fn test_small_nix_list_still_splits_structurally_under_threshold() {
        let content = "[ pkgs.git { name = \"helper\"; enabled = true; } ]";
        let block = make_block(content, BlockKind::List);
        let result = split_result(&block, Language::Nix).unwrap();
        assert_eq!(result.semantics, SubSplitSemantics::StructuralChildren);
        let kinds: Vec<_> = result
            .blocks
            .iter()
            .filter(|block| block.kind != BlockKind::Gap)
            .map(|block| block.kind)
            .collect();
        assert!(kinds.contains(&BlockKind::Content));
        assert!(kinds.contains(&BlockKind::Section));
        assert_eq!(merge_blocks(result.blocks), content);
    }

    #[test]
    fn test_split_rust_impl_into_items() {
        let content = "impl Foo {\n    fn read_heavy(&self) {}\n    const MAX: usize = 1;\n}\n";
        let block = make_block(content, BlockKind::Impl);
        let chunks = split_result_for_child_navigation(&block, Language::Rust)
            .unwrap()
            .blocks;
        assert!(chunks.iter().any(|b| b.kind == BlockKind::Method));
        assert!(chunks.iter().any(|b| b.kind == BlockKind::Const));
        assert!(!chunks.iter().any(|b| b.kind == BlockKind::Impl));
    }

    #[test]
    fn test_split_swift_extension_into_members_when_non_trivial() {
        let content = "extension Context {\n    func fetchWorld() -> World {\n        world\n    }\n\n    func reset() async -> [UInt8] {\n        await world.transform([])\n    }\n}\n";
        let block = make_block(content, BlockKind::Impl);
        let chunks = split_result_for_child_navigation(&block, Language::Swift)
            .unwrap()
            .blocks;
        assert!(chunks.iter().any(|b| b.kind == BlockKind::Method));
        assert!(!chunks.iter().any(|b| b.kind == BlockKind::Impl));
    }

    #[test]
    fn test_split_java_class_into_members() {
        let content = "class Worker {\n    private final int scale;\n\n    Worker(int scale) {\n        this.scale = scale;\n    }\n\n    int process(int value) {\n        if (value > 0) {\n            return value * scale;\n        }\n        return 0;\n    }\n}\n";
        let block = make_block(content, BlockKind::Class);
        let chunks = split_result_for_child_navigation(&block, Language::Java)
            .unwrap()
            .blocks;
        assert!(chunks.iter().any(|b| b.kind == BlockKind::Variable));
        assert!(chunks.iter().any(|b| b.kind == BlockKind::Method));
        assert!(!chunks.iter().any(|b| b.kind == BlockKind::Class));
    }

    #[test]
    fn test_split_kotlin_class_into_members() {
        let content = "class Worker {\n    val name = \"worker\"\n    var enabled = true\n\n    fun load(id: String): Worker {\n        return this\n    }\n\n    fun reset() {\n        enabled = true\n    }\n}\n";
        let block = make_block(content, BlockKind::Class);
        let chunks = split_result_for_child_navigation(&block, Language::Kotlin)
            .unwrap()
            .blocks;
        assert!(chunks.iter().any(|b| b.kind == BlockKind::Const));
        assert!(chunks.iter().any(|b| b.kind == BlockKind::Variable));
        assert!(chunks.iter().any(|b| b.kind == BlockKind::Method));
        assert!(!chunks.iter().any(|b| b.kind == BlockKind::Class));
    }

    #[test]
    fn test_split_kotlin_function_into_review_units() {
        let content = "fun process(values: List<Int>): Int {\n    var total = 0\n\n    // accumulate positive values\n    for (value in values) {\n        if (value > 0) {\n            total += value\n        }\n    }\n\n    return total\n}\n";
        let block = make_block(content, BlockKind::Function);
        let chunks = split_result_for_child_navigation(&block, Language::Kotlin)
            .unwrap()
            .blocks;
        let kinds: Vec<_> = chunks.iter().map(|block| block.kind).collect();
        assert_eq!(
            kinds,
            vec![
                BlockKind::FunctionSignature,
                BlockKind::CodeParagraph,
                BlockKind::Gap,
                BlockKind::Comment,
                BlockKind::CodeParagraph,
                BlockKind::Gap,
                BlockKind::CodeParagraph,
            ]
        );
        assert_eq!(merge_blocks(chunks), content);
    }

    #[test]
    fn test_split_java_method_into_review_units() {
        let content = "int process(int value) {\n    int total = value;\n\n    // only positive values count\n    if (value > 0) {\n        total += scale;\n    }\n\n    return total;\n}\n";
        let block = make_block(content, BlockKind::Method);
        let chunks = split_result_for_child_navigation(&block, Language::Java)
            .unwrap()
            .blocks;
        let kinds: Vec<_> = chunks.iter().map(|block| block.kind).collect();
        assert_eq!(
            kinds,
            vec![
                BlockKind::FunctionSignature,
                BlockKind::CodeParagraph,
                BlockKind::Gap,
                BlockKind::Comment,
                BlockKind::CodeParagraph,
                BlockKind::Gap,
                BlockKind::CodeParagraph,
            ]
        );
        assert_eq!(merge_blocks(chunks), content);
    }

    #[test]
    fn test_split_csharp_class_into_members() {
        let content = "public class Greeter {\n    public string Name { get; }\n\n    public WorkflowStatus Status { get; private set; }\n\n    public Greeter(string name) {\n        Name = name;\n    }\n\n    public GreetingResult BuildGreeting(string target) {\n        return new GreetingResult(target, 1);\n    }\n}\n";
        let block = make_block(content, BlockKind::Class);
        let chunks = split_result_for_child_navigation(&block, Language::CSharp)
            .unwrap()
            .blocks;
        assert!(chunks.iter().any(|b| b.kind == BlockKind::Variable));
        assert!(chunks.iter().any(|b| b.kind == BlockKind::Method));
        assert!(!chunks.iter().any(|b| b.kind == BlockKind::Class));
    }

    #[test]
    fn test_split_csharp_method_into_review_units() {
        let content = "public GreetingResult BuildGreeting(string target) {\n    var parts = new List<string>();\n\n    // normalize the target before storing it\n    if (target.Length > 0) {\n        parts.Add(target.ToUpperInvariant());\n    }\n\n    return new GreetingResult(string.Join(\",\", parts), parts.Count);\n}\n";
        let block = make_block(content, BlockKind::Method);
        let chunks = split_result_for_child_navigation(&block, Language::CSharp)
            .unwrap()
            .blocks;
        let kinds: Vec<_> = chunks.iter().map(|block| block.kind).collect();
        assert_eq!(
            kinds,
            vec![
                BlockKind::FunctionSignature,
                BlockKind::CodeParagraph,
                BlockKind::Gap,
                BlockKind::Comment,
                BlockKind::CodeParagraph,
                BlockKind::Gap,
                BlockKind::CodeParagraph,
            ]
        );
        assert_eq!(merge_blocks(chunks), content);
    }

    #[test]
    fn test_split_ruby_method_into_review_units() {
        let content = "def process(values)\n  output = []\n\n  # Preserve only meaningful slices.\n  values.each do |value|\n    output << value * SCALE\n  end\n\n  Formatting.render(output)\nend\n";
        let block = make_block(content, BlockKind::Method);
        let chunks = split_result_for_child_navigation(&block, Language::Ruby)
            .unwrap()
            .blocks;
        let kinds: Vec<_> = chunks.iter().map(|block| block.kind).collect();
        assert_eq!(
            kinds,
            vec![
                BlockKind::FunctionSignature,
                BlockKind::CodeParagraph,
                BlockKind::Gap,
                BlockKind::Comment,
                BlockKind::CodeParagraph,
                BlockKind::Gap,
                BlockKind::CodeParagraph,
            ]
        );
        assert_eq!(merge_blocks(chunks.clone()), content);
        assert!(chunks.iter().all(|chunk| chunk.complexity.is_none()));
    }

    #[test]
    fn test_split_ruby_module_into_members() {
        let content = "module Trueflow\n  DEFAULT_LIMIT = 4\n\n  module Formatting\n    def self.render(values)\n      values.join(\",\")\n    end\n  end\n\n  class Processor\n    SCALE = 2\n\n    def process(values)\n      values.map { |value| value * SCALE }\n    end\n  end\nend\n";
        let block = make_block(content, BlockKind::Namespace);
        let chunks = split_result_for_child_navigation(&block, Language::Ruby)
            .unwrap()
            .blocks;
        assert!(chunks.iter().any(|block| block.kind == BlockKind::Const));
        assert!(
            chunks
                .iter()
                .any(|block| block.kind == BlockKind::Namespace)
        );
        assert!(chunks.iter().any(|block| block.kind == BlockKind::Class));
        assert!(
            !chunks
                .iter()
                .any(|block| block.kind == BlockKind::Namespace && block.content == content)
        );
    }

    fn padded_members(template: &str, count: usize) -> String {
        (0..count)
            .map(|index| template.replace("{n}", &index.to_string()))
            .collect()
    }

    fn assert_review_units_tile_parent(
        content: &str,
        kind: BlockKind,
        lang: Language,
    ) -> Vec<Block> {
        let block = make_block(content, kind);
        assert!(block.line_span().len() > MAX_REVIEW_UNIT_SPAN_LINES);
        let result = split_result(&block, lang).unwrap();
        assert_eq!(result.semantics, SubSplitSemantics::ReviewUnits);
        let mut cursor = block.start_byte;

        for unit in &result.blocks {
            assert_eq!(
                unit.start_byte, cursor,
                "review unit {:?} must start where the previous unit ended",
                unit.content
            );
            cursor = unit.end_byte;
        }

        assert_eq!(cursor, block.end_byte);
        assert_eq!(merge_blocks(result.blocks.clone()), content);
        result.blocks
    }

    #[test]
    fn test_java_type_review_units_cover_header_and_non_members() {
        let content = format!(
            "/** Worker docs. */\nclass Worker extends SecuredController {{\n    static {{\n        init();\n    }}\n\n    private final int scale = 2;\n{}}}\n",
            padded_members(
                "\n    int process{n}(int value) {\n        return value * scale;\n    }\n",
                8
            )
        );
        let units = assert_review_units_tile_parent(&content, BlockKind::Class, Language::Java);
        assert!(units.iter().any(|unit| unit.kind == BlockKind::Method));
        assert!(
            units
                .iter()
                .any(|unit| unit.content.contains("extends SecuredController")
                    && unit.kind != BlockKind::Gap)
        );
    }

    #[test]
    fn test_kotlin_type_review_units_cover_header_and_enum_entries() {
        let content = format!(
            "enum class Mode(val weight: Int) : Weighted {{\n    FAST(1),\n    SLOW(2);\n{}}}\n",
            padded_members(
                "\n    fun weigh{n}(value: Int): Int {\n        return value * weight\n    }\n",
                8
            )
        );
        let units = assert_review_units_tile_parent(&content, BlockKind::Enum, Language::Kotlin);
        assert!(units.iter().any(|unit| unit.kind == BlockKind::Method));
        assert!(
            units
                .iter()
                .any(|unit| unit.content.contains("FAST(1)") && unit.kind != BlockKind::Gap)
        );
    }

    #[test]
    fn test_csharp_type_review_units_cover_header_and_operators() {
        let content = format!(
            "public class Money : IComparable {{\n    public static Money operator +(Money a, Money b) => a;\n{}}}\n",
            padded_members(
                "\n    public int Scale{n}(int value) {\n        return value;\n    }\n",
                8
            )
        );
        let units = assert_review_units_tile_parent(&content, BlockKind::Class, Language::CSharp);
        assert!(units.iter().any(|unit| unit.kind == BlockKind::Method));
        assert!(
            units
                .iter()
                .any(|unit| unit.content.contains("operator +") && unit.kind != BlockKind::Gap)
        );
    }

    #[test]
    fn test_php_type_review_units_cover_header() {
        let content = format!(
            "class Worker extends BaseController {{\n{}}}\n",
            padded_members(
                "\n    public function process{n}($value) {\n        return $value;\n    }\n",
                8
            )
        );
        let units = assert_review_units_tile_parent(&content, BlockKind::Class, Language::Php);
        assert!(units.iter().any(|unit| unit.kind == BlockKind::Method));
        assert!(
            units
                .iter()
                .any(|unit| unit.content.contains("extends BaseController")
                    && unit.kind != BlockKind::Gap)
        );
    }

    #[test]
    fn test_ruby_scope_review_units_cover_calls_without_overlap() {
        let content = format!(
            "class UsersController < ApplicationController\n  before_action :skip_auth\n\n  class Helper\n    def help\n      1\n    end\n  end\n{}end\n",
            padded_members("\n  def action{n}\n    render :ok\n  end\n", 8)
        );
        let units = assert_review_units_tile_parent(&content, BlockKind::Class, Language::Ruby);
        assert!(units.iter().any(|unit| unit.kind == BlockKind::Method));
        assert!(units.iter().any(|unit| unit.kind == BlockKind::Class));
        assert!(
            units
                .iter()
                .any(|unit| unit.content.contains("before_action") && unit.kind != BlockKind::Gap)
        );
    }

    fn assert_non_gap_unit_contains(units: &[Block], needle: &str) {
        assert!(
            units
                .iter()
                .any(|unit| unit.content.contains(needle) && unit.kind != BlockKind::Gap),
            "{needle:?} must land in a reviewable unit: {units:#?}"
        );
    }

    #[test]
    fn test_rust_impl_review_units_cover_header() {
        let content = format!(
            "impl<T: Clone> Worker<T>\nwhere\n    T: Send,\n{{\n    // Shared helpers.\n{}}}\n",
            padded_members(
                "\n    fn process{n}(&self, value: T) -> T {\n        value.clone()\n    }\n",
                8
            )
        );
        let units = assert_review_units_tile_parent(&content, BlockKind::Impl, Language::Rust);
        assert!(units.iter().any(|unit| unit.kind == BlockKind::Method));
        assert_non_gap_unit_contains(&units, "impl<T: Clone> Worker<T>");
        assert_non_gap_unit_contains(&units, "T: Send");
    }

    #[test]
    fn test_swift_enum_review_units_cover_cases() {
        let content = format!(
            "enum Role: String {{\n    case admin\n    case user\n{}}}\n",
            padded_members(
                "\n    func scale{n}(value: Int) -> Int {\n        return value\n    }\n",
                8
            )
        );
        let units = assert_review_units_tile_parent(&content, BlockKind::Enum, Language::Swift);
        assert!(units.iter().any(|unit| unit.kind == BlockKind::Method));
        assert_non_gap_unit_contains(&units, "enum Role: String");
        assert_non_gap_unit_contains(&units, "case admin");
    }

    #[test]
    fn test_c_type_review_units_cover_header_and_preproc() {
        let content = format!(
            "typedef struct {{\n    int x;\n#ifdef DEBUG\n    void (*hook)(void);\n#endif\n{}}} config_t;\n",
            padded_members("    int field{n};\n", 40)
        );
        let units = assert_review_units_tile_parent(&content, BlockKind::Struct, Language::C);
        assert!(units.iter().any(|unit| unit.kind == BlockKind::Variable));
        assert_non_gap_unit_contains(&units, "typedef struct");
        assert_non_gap_unit_contains(&units, "hook");
        assert_non_gap_unit_contains(&units, "config_t");
    }

    #[test]
    fn test_split_nix_paragraphs_preserve_content() {
        let content = "{ foo = \"bar\"; }\n\n{ baz = \"qux\"; }";
        let block = make_block(content, BlockKind::Code);
        let chunks = split_result_for_child_navigation(&block, Language::Nix)
            .unwrap()
            .blocks;
        assert_eq!(chunks.len(), 3);
        assert_eq!(chunks[0].kind, BlockKind::CodeParagraph);
        assert_eq!(chunks[1].kind, BlockKind::Gap);
        assert_eq!(chunks[2].kind, BlockKind::CodeParagraph);
        assert_eq!(merge_blocks(chunks), content);
    }

    #[test]
    fn test_split_just_paragraphs_preserve_content() {
        let content = "build:\n\techo ok\n\ntest:\n\techo ok";
        let block = make_block(content, BlockKind::Code);
        let chunks = split_result_for_child_navigation(&block, Language::Just)
            .unwrap()
            .blocks;
        assert_eq!(chunks.len(), 3);
        assert_eq!(chunks[0].kind, BlockKind::CodeParagraph);
        assert_eq!(chunks[1].kind, BlockKind::Gap);
        assert_eq!(chunks[2].kind, BlockKind::CodeParagraph);
        assert_eq!(merge_blocks(chunks), content);
    }

    #[test]
    fn test_split_elisp_function_into_review_units() {
        let content = "(defun elisp-support-run (items)\n  \"Normalize ITEMS and report the active entries.\"\n  (let ((normalized (seq-filter #'identity items))\n        (results nil))\n    ;; keep only truthy values\n    (dolist (item normalized)\n      (push (string-trim item) results))\n\n    (when elisp-support-enabled\n      (message \"%s\" elisp-support-mode-name))\n\n    (nreverse results)))\n";
        let block = make_block(content, BlockKind::Function);
        let chunks = split_result_for_child_navigation(&block, Language::Elisp)
            .unwrap()
            .blocks;
        let kinds: Vec<_> = chunks.iter().map(|block| block.kind).collect();
        assert_eq!(
            kinds,
            vec![
                BlockKind::FunctionSignature,
                BlockKind::CodeParagraph,
                BlockKind::Gap,
                BlockKind::CodeParagraph,
                BlockKind::Gap,
                BlockKind::CodeParagraph,
            ]
        );
        assert_eq!(merge_blocks(chunks), content);
    }

    #[test]
    fn test_sub_blocks_do_not_inherit_parent_complexity() {
        let content = "fn foo() {\n    if true {\n        run();\n    }\n\n    finish();\n}";
        let mut block = make_block(content, BlockKind::Function);
        block.complexity = Some(7);

        let chunks = split_result_for_child_navigation(&block, Language::Rust)
            .unwrap()
            .blocks;

        assert!(chunks.len() > 1);
        assert!(chunks.iter().all(|chunk| chunk.complexity.is_none()));
    }

    #[test]
    fn sub_blocks_translate_relative_offsets_to_absolute_byte_spans() {
        let source = "prefix α\nimpl Outer {\n    const FLAG: bool = true;\n\n    fn nested() {\n        let β = 1;\n\n        let gamma = 2;\n    }\n}\n";
        let parent_start = source.find("impl Outer").unwrap();
        let parent = Block::from_file_range(
            source,
            BlockKind::Impl,
            ByteSpan::new(parent_start, source.len()),
        )
        .unwrap();

        let first_level = split_result_for_child_navigation(&parent, Language::Rust)
            .unwrap()
            .blocks;
        assert!(first_level.len() > 1);

        for child in &first_level {
            assert!(source.is_char_boundary(child.start_byte));
            assert!(source.is_char_boundary(child.end_byte));
            assert_eq!(
                child.content,
                source[child.start_byte..child.end_byte],
                "first-level child range must remain absolute"
            );
        }

        let code = first_level
            .iter()
            .find(|child| child.kind == BlockKind::Method && child.content.contains("fn nested"))
            .unwrap();
        let second_level = split_result_for_child_navigation(code, Language::Rust)
            .unwrap()
            .blocks;
        assert!(second_level.len() > 1);

        for child in second_level {
            assert!(source.is_char_boundary(child.start_byte));
            assert!(source.is_char_boundary(child.end_byte));
            assert_eq!(
                child.content,
                source[child.start_byte..child.end_byte],
                "nested child range must remain absolute"
            );
            assert!(parent.byte_span().contains(&child.byte_span()));
        }
    }

    #[test]
    fn test_c_family_code_lines_are_not_comment_units() {
        let cases = [
            (
                Language::C,
                BlockKind::Function,
                "int run(int *out) {\n    *out = 1;\n\n#if DEBUG\n#define TRACE 1\n#endif\n\n    return 0;\n}\n",
            ),
            (
                Language::Cpp,
                BlockKind::Function,
                "int run(int *out) {\n    *out = 1;\n\n#if DEBUG\n#define TRACE 1\n#endif\n\n    return 0;\n}\n",
            ),
            (
                Language::CSharp,
                BlockKind::Method,
                "public int Run() {\n#region setup\n    var total = 0;\n#endregion\n\n    return total;\n}\n",
            ),
        ];

        for (language, kind, content) in cases {
            let block = make_block(content, kind);
            let units = split_result_for_child_navigation(&block, language)
                .unwrap()
                .blocks;
            assert_eq!(merge_blocks(units.clone()), content);
            let comments = units
                .iter()
                .filter(|unit| unit.kind == BlockKind::Comment)
                .map(|unit| unit.content.as_str())
                .collect::<Vec<_>>();
            assert!(
                comments.is_empty(),
                "{language:?} code labelled as comment: {comments:?}"
            );
        }
    }

    #[test]
    fn csharp_region_paragraph_in_long_namespace_is_code() {
        let csharp_namespace = format!(
            "namespace Demo {{\n{}\n#region Helpers\n\n{}}}\n",
            "    class A { }\n".repeat(20),
            "    class B { }\n".repeat(20)
        );
        let csharp = make_block(&csharp_namespace, BlockKind::Namespace);
        assert!(csharp.line_span().len() > MAX_REVIEW_UNIT_SPAN_LINES);
        let csharp_units = split(&csharp, Language::CSharp).unwrap();
        assert_eq!(merge_blocks(csharp_units.clone()), csharp_namespace);
        let region = csharp_units
            .iter()
            .find(|unit| unit.content.trim() == "#region Helpers")
            .unwrap();
        assert_eq!(region.kind, BlockKind::CodeParagraph);
    }

    #[test]
    fn cpp_define_paragraph_in_code_block_is_code() {
        let cpp_source = "#include <vector>\n#define LIMIT 4\n\nint limit() { return LIMIT; }\n";
        let cpp = make_block(cpp_source, BlockKind::Code);
        let cpp_units = split_result_for_child_navigation(&cpp, Language::Cpp)
            .unwrap()
            .blocks;
        assert_eq!(merge_blocks(cpp_units.clone()), cpp_source);
        assert_eq!(cpp_units[0].content, "#include <vector>\n#define LIMIT 4");
        assert_eq!(cpp_units[0].kind, BlockKind::CodeParagraph);
    }

    #[test]
    fn python_hash_comment_paragraph_stays_comment() {
        let python_source = "# Explains the limit.\n# Kept small on purpose.\n\nLIMIT = 4\n";
        let python = make_block(python_source, BlockKind::Code);
        let python_units = split_result_for_child_navigation(&python, Language::Python)
            .unwrap()
            .blocks;
        assert_eq!(merge_blocks(python_units.clone()), python_source);
        assert_eq!(python_units[0].kind, BlockKind::Comment);
        assert_eq!(python_units[2].kind, BlockKind::CodeParagraph);
    }
}
