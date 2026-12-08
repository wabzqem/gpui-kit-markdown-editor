//! `markdown::parse` output (`BlockNode`) into the editor model.

use std::collections::HashMap;
use std::ops::Range;
use std::sync::Arc;

use gpui::SharedString;

use super::{
    document::{AtomData, BlockContent, EditorDocument},
    inline::{InlineAtom, InlineText},
    kind::BlockKindData,
    step::DetachedBlock,
    transaction::TransactionBuilder,
};
use gpui_kit::base::text::{
    MarkdownExtensions, MarkdownNode,
    editor_host::{BlockNode, InlineNode, LinkMark, Paragraph, Span, TextMark, parse_markdown},
};

pub(crate) fn parse_document(
    source: &str,
    extensions: Arc<MarkdownExtensions>,
) -> Result<EditorDocument, SharedString> {
    let parsed = parse_markdown(source, extensions.clone())?;
    let mut doc = EditorDocument::empty(extensions);
    let root = doc.root;
    // Drop the placeholder paragraph of the empty document.
    doc.detach(root, 0);
    let (blocks, content_end) = import_blocks(&parsed, source);
    for (ix, block) in blocks.into_iter().enumerate() {
        doc.attach(root, ix, block);
    }
    // Same structural rules as after every transaction (empty list items
    // get a paragraph, an empty document gets one leaf). The steps of this
    // pass are not history.
    let mut tx = TransactionBuilder::new(&mut doc);
    tx.normalize()
        .map_err(|e| SharedString::from(format!("{e:?}")))?;
    drop(tx);
    doc.structure_dirty = true;
    doc.refresh_order();
    // Markdown parsers omit final blank paragraphs. Reconstruct that editable
    // boundary as real document nodes, never a mutable raw-source shadow.
    // Primary AST spans distinguish exterior footer trivia from line endings
    // owned by an unterminated code fence/body.
    let exterior = source.get(content_end..).unwrap_or_default();
    let trimmed_spaces = exterior.trim_end_matches([' ', '\t']);
    let stripped = trimmed_spaces.trim_end_matches(['\r', '\n']);
    let line_ends = &trimmed_spaces[stripped.len()..];
    let ending_count = if line_ends.contains('\n') {
        line_ends.bytes().filter(|b| *b == b'\n').count()
    } else {
        line_ends.len()
    };
    for _ in 0..ending_count.div_ceil(2) {
        let index = doc.children(root).len();
        doc.attach(
            root,
            index,
            DetachedBlock::leaf(
                BlockKindData::Paragraph,
                BlockContent::Inline(InlineText::default()),
            ),
        );
    }
    doc.refresh_order();

    // CommonMark ignores terminal paragraph spaces, but in a live editing
    // buffer they separate the next typed/dictated word. Restore that trivia
    // into the document, not a second mutable source buffer. Code retains its
    // exact own body and must not inherit trivia after its closing fence.
    let trimmed = source.trim_end_matches([' ', '\t']);
    let mut tail = &source[trimmed.len()..];
    let last = *doc.leaves().last().unwrap();
    if (matches!(doc.kind(last), Some(BlockKindData::Heading { .. }))
        || doc.index_in_parent(last).is_some_and(|(parent, _)| {
            matches!(doc.kind(parent), Some(BlockKindData::ListItem { .. }))
        }))
        && doc.inline(last).is_some_and(|inline| inline.is_empty())
    {
        // One space is the empty heading's structural marker separator.
        tail = tail.strip_prefix(' ').unwrap_or(tail);
    }
    if !tail.is_empty()
        && let Some(entry) = doc.get_mut(last)
        && let BlockContent::Inline(inline) = &mut entry.content
    {
        inline.push(InlineText::plain(tail, TextMark::default()));
    }
    doc.revision = 0;
    Ok(doc)
}

fn leaf(kind: BlockKindData, content: BlockContent) -> DetachedBlock {
    DetachedBlock::leaf(kind, content)
}

/// Imports the top-level blocks `parse_markdown` made of `source`, keeping
/// any source it projected into no block (see [`dropped_source`]). Also
/// returns where the last imported source ends; what follows is trailing
/// trivia.
pub(crate) fn import_blocks(parsed: &[BlockNode], source: &str) -> (Vec<DetachedBlock>, usize) {
    let mut defs = Defs::new();
    collect_definitions(parsed, &mut defs);
    let source = Source {
        text: source,
        continuation: String::new(),
    };
    let mut out = Vec::new();
    let end = source.import_spanned(parsed, &defs, 0..source.text.len(), false, &mut out);
    let end = end.unwrap_or_else(|| {
        parsed
            .last()
            .and_then(BlockNode::span)
            .map_or(0, |span| span.end)
    });
    (out, end)
}

/// Imports one block without its source, so source dropped inside it is not
/// recovered. Use [`import_blocks`] for a whole parsed document.
#[cfg(test)]
pub(crate) fn import_block(node: &BlockNode, defs: &Defs, out: &mut Vec<DetachedBlock>) {
    import_node(node, defs, None, out);
}

/// The Markdown source being imported, inside the containers that hold the
/// blocks at hand.
struct Source<'a> {
    text: &'a str,
    /// The prefix every line inside those containers starts with (`> `, or
    /// the spaces of a list item's content indent).
    continuation: String,
}

impl Source<'_> {
    /// Imports `nodes`, the children written in `outer`, together with any
    /// non-blank source between them. Returns where the last imported source
    /// ends, or `None` when a child has no span, so gaps can't be found.
    fn import_spanned(
        &self,
        nodes: &[BlockNode],
        defs: &Defs,
        outer: Range<usize>,
        skip_first_line: bool,
        out: &mut Vec<DetachedBlock>,
    ) -> Option<usize> {
        if nodes.iter().any(|node| node.span().is_none()) {
            for node in nodes {
                import_node(node, defs, None, out);
            }
            return None;
        }
        let mut cursor = outer.start;
        let mut end = outer.start;
        for (ix, node) in nodes.iter().enumerate() {
            let span = node.span()?;
            let gap = cursor..span.start.max(cursor);
            if let Some((block, gap_end)) = self.dropped_source(gap, ix == 0 && skip_first_line) {
                out.push(block);
                end = gap_end;
            }
            import_node(node, defs, Some(self), out);
            cursor = cursor.max(span.end);
            end = end.max(span.end);
        }
        let gap = cursor..outer.end.max(cursor);
        if let Some((block, gap_end)) =
            self.dropped_source(gap, nodes.is_empty() && skip_first_line)
        {
            out.push(block);
            end = gap_end;
        }
        Some(end)
    }

    /// Non-blank source in `gap`, between sibling blocks, that the parser
    /// projected into no block. gpui-kit 0.13 takes footnote definitions out
    /// of the syntax tree before plugins see them, to draw its own footnote
    /// list, so this is where they are found. Keep that source verbatim in
    /// the same opaque block [`preserve_source_extensions`] makes, with the
    /// containers' prefixes removed: the serializer adds them back once.
    /// Also returns where its last non-blank source ends.
    ///
    /// The first line of `gap` continues the line before it, so it carries no
    /// prefix; `skip_first_line` drops it (the rest of a list item's marker
    /// line, such as a task box).
    fn dropped_source(
        &self,
        gap: Range<usize>,
        skip_first_line: bool,
    ) -> Option<(DetachedBlock, usize)> {
        let raw = self.text.get(gap.clone())?;
        let end = gap.start + raw.trim_end().len();
        let continuation = self.continuation.as_str();
        let lines = raw
            .split('\n')
            .enumerate()
            .filter(|(ix, _)| *ix > 0 || !skip_first_line)
            .map(|(ix, line)| {
                if ix == 0 || continuation.is_empty() {
                    line
                } else if line.trim_end() == continuation.trim_end() {
                    ""
                } else {
                    // A lazy continuation line keeps what it has.
                    line.strip_prefix(continuation).unwrap_or(line)
                }
            })
            .collect::<Vec<_>>();
        let first = lines.iter().position(|line| !line.trim().is_empty())?;
        let last = lines.iter().rposition(|line| !line.trim().is_empty())?;
        let text = lines[first..=last].join("\n");
        let text = text.trim_end();
        let node = MarkdownNode::new(SOURCE_BLOCK, ())
            .text(text.to_owned())
            .markdown(text.to_owned());
        Some((
            leaf(
                BlockKindData::Custom,
                BlockContent::Atom(AtomData::Custom(node)),
            ),
            end,
        ))
    }

    /// The source inside the container whose span is `span`, with its
    /// marker (`>`, `-`, `1.`) at `span.start`: where its content starts,
    /// and the source as seen by its children.
    fn enter(&self, span: Span, quote: bool) -> Option<(usize, Self)> {
        let line_start = self.text[..span.start].rfind('\n').map_or(0, |ix| ix + 1);
        let mut continuation = self.text[line_start..span.start]
            .chars()
            .map(|ch| if ch == '>' { '>' } else { ' ' })
            .collect::<String>();
        // A span may start at the line's indentation rather than the marker.
        let indent = self.text[span.start..]
            .chars()
            .take_while(|ch| *ch == ' ')
            .count();
        continuation.push_str(&" ".repeat(indent));
        let start = span.start + indent;
        let rest = &self.text[start..];
        let (marker, width) = if quote {
            let marker = rest.strip_prefix('>')?;
            let space = usize::from(marker.starts_with(' '));
            continuation.push('>');
            continuation.push_str(&" ".repeat(space));
            (1 + space, 0)
        } else {
            let len = rest.find(|ch: char| !(ch.is_ascii_digit() || "-*+.)".contains(ch)))?;
            let spaces = rest[len..].chars().take_while(|ch| *ch == ' ').count();
            // CommonMark: more than four spaces (or none, before a line
            // break) after the marker leave the content one space in.
            let indent = if (1..=4).contains(&spaces) { spaces } else { 1 };
            (len + spaces.min(indent), len + indent)
        };
        continuation.push_str(&" ".repeat(width));
        Some((
            start + marker,
            Source {
                text: self.text,
                continuation,
            },
        ))
    }

    /// Imports the children of a container written at `span`.
    fn import_container(
        &self,
        children: &[BlockNode],
        defs: &Defs,
        span: Option<Span>,
        quote: bool,
        skip_first_line: bool,
    ) -> Vec<DetachedBlock> {
        let mut out = Vec::new();
        match span.and_then(|span| Some((span, self.enter(span, quote)?))) {
            Some((span, (start, inner))) => {
                inner.import_spanned(
                    children,
                    defs,
                    start..span.end.max(start),
                    skip_first_line,
                    &mut out,
                );
            }
            None => {
                for child in children {
                    import_node(child, defs, None, &mut out);
                }
            }
        }
        out
    }
}

/// The name of the opaque block holding source the editor keeps verbatim.
const SOURCE_BLOCK: &str = "editor-source-block";

fn import_children(
    nodes: &[BlockNode],
    defs: &Defs,
    source: Option<&Source>,
    span: Option<Span>,
    quote: bool,
    skip_first_line: bool,
) -> Vec<DetachedBlock> {
    match source {
        Some(source) => source.import_container(nodes, defs, span, quote, skip_first_line),
        None => {
            let mut out = Vec::new();
            for node in nodes {
                import_node(node, defs, None, &mut out);
            }
            out
        }
    }
}

fn import_node(
    node: &BlockNode,
    defs: &Defs,
    source: Option<&Source>,
    out: &mut Vec<DetachedBlock>,
) {
    let block = match node {
        // An HTML container: splice its children in place. Their spans may
        // be relative to the HTML, so gaps between them are not searched.
        BlockNode::Root { children, .. } => {
            for child in children {
                import_node(child, defs, None, out);
            }
            return;
        }
        BlockNode::Paragraph(paragraph) => leaf(
            BlockKindData::Paragraph,
            BlockContent::Inline(import_inline(paragraph, defs)),
        ),
        BlockNode::Heading {
            level, children, ..
        } => leaf(
            BlockKindData::Heading { level: *level },
            BlockContent::Inline(import_inline(children, defs)),
        ),
        BlockNode::Blockquote { children, span } => DetachedBlock::container(
            BlockKindData::Blockquote,
            import_children(children, defs, source, *span, true, false),
        ),
        BlockNode::List {
            children,
            ordered,
            start,
            ..
        } => DetachedBlock::container(
            BlockKindData::List {
                ordered: *ordered,
                start: *start,
            },
            children
                .iter()
                .flat_map(|item| {
                    let mut out = Vec::new();
                    import_node(item, defs, source, &mut out);
                    out
                })
                .collect(),
        ),
        BlockNode::ListItem {
            children,
            spread,
            checked,
            span,
            ..
        } => {
            let mut children =
                import_children(children, defs, source, *span, false, checked.is_some());
            // A parsed bare marker is an editable empty item, not an empty
            // container to prune during normalization.
            if children.is_empty() {
                children.push(DetachedBlock::paragraph(InlineText::new()));
            }
            DetachedBlock::container(
                BlockKindData::ListItem {
                    checked: *checked,
                    spread: *spread,
                },
                children,
            )
        }
        BlockNode::CodeBlock(code) => {
            let text = code.code().to_string();
            leaf(
                BlockKindData::CodeBlock {
                    lang: code.lang(),
                    meta: code.meta(),
                },
                BlockContent::Plain(text),
            )
        }
        BlockNode::Custom { node, .. } => leaf(
            BlockKindData::Custom,
            BlockContent::Atom(AtomData::Custom(node.clone())),
        ),
        BlockNode::Table(table) => {
            let rows = table
                .rows()
                .map(|row| {
                    DetachedBlock::container(
                        BlockKindData::TableRow,
                        row.map(|cell| {
                            leaf(
                                BlockKindData::TableCell,
                                BlockContent::Inline(import_inline(cell, defs)),
                            )
                        })
                        .collect(),
                    )
                })
                .collect();
            DetachedBlock::container(
                BlockKindData::Table {
                    aligns: table.column_aligns().to_vec(),
                },
                rows,
            )
        }
        BlockNode::Break { html, .. } => leaf(
            BlockKindData::Break { html: *html },
            BlockContent::Atom(AtomData::None),
        ),
        BlockNode::HorizontalRule { .. } => leaf(
            BlockKindData::HorizontalRule,
            BlockContent::Atom(AtomData::None),
        ),
        BlockNode::Definition {
            identifier,
            url,
            title,
            ..
        } => leaf(
            BlockKindData::Definition {
                identifier: identifier.clone(),
                url: url.clone(),
                title: title.clone(),
            },
            BlockContent::Atom(AtomData::None),
        ),
        BlockNode::Unknown | _ => leaf(BlockKindData::Unknown, BlockContent::Atom(AtomData::None)),
    };
    out.push(block);
}

/// Convert a paragraph's inline nodes into normalized runs. `InlineNode.marks`
/// may overlap (`**b*c*d**` gives bold 0..3 and italic 1..2), so split at
/// every boundary and merge the marks covering each piece.
///
/// Reference links (`[text][id]`) arrive with an empty url and an
/// identifier; they are resolved against the document's definitions so the
/// canonical output is an inline link. Unresolved references (and footnote
/// links) lose their link mark: documented lossiness.
pub(crate) fn import_inline(paragraph: &Paragraph, defs: &Defs) -> InlineText {
    let mut out = InlineText::new();
    for node in paragraph.children() {
        out.push(import_inline_node(node));
    }
    let len = out.len();
    out.map_marks(0..len, |mark| match &mark.link {
        Some(link) if link.url.is_empty() => {
            let link = link
                .identifier
                .as_ref()
                .and_then(|id| defs.get(&SharedString::from(id.to_lowercase())))
                .map(|(url, title)| LinkMark {
                    url: url.clone(),
                    identifier: None,
                    title: title.clone(),
                });
            TextMark {
                link,
                ..mark.clone()
            }
        }
        _ => mark.clone(),
    });
    out
}

pub(crate) type Defs = HashMap<SharedString, (SharedString, Option<SharedString>)>;

pub(crate) fn collect_definitions(nodes: &[BlockNode], defs: &mut Defs) {
    for node in nodes {
        match node {
            BlockNode::Definition {
                identifier,
                url,
                title,
                ..
            } => {
                defs.insert(
                    identifier.to_lowercase().into(),
                    (url.clone(), title.clone()),
                );
            }
            BlockNode::Root { children, .. }
            | BlockNode::Blockquote { children, .. }
            | BlockNode::List { children, .. }
            | BlockNode::ListItem { children, .. } => collect_definitions(children, defs),
            _ => {}
        }
    }
}

fn import_inline_node(node: &InlineNode) -> InlineText {
    let merged_marks = || {
        let mut mark = TextMark::default();
        for (_, layer) in node.mark_runs() {
            mark.merge(layer.clone());
        }
        mark
    };
    if let Some(custom) = node.as_custom() {
        return InlineText::atom(InlineAtom::Custom(custom.clone()), merged_marks());
    }
    if let Some(image) = node.as_image() {
        return InlineText::atom(InlineAtom::Image(image.clone()), merged_marks());
    }
    let text: &str = node.text();
    let mut cuts = vec![0, text.len()];
    for (range, _) in node.mark_runs() {
        cuts.push(range.start.min(text.len()));
        cuts.push(range.end.min(text.len()));
    }
    cuts.sort_unstable();
    cuts.dedup();
    let mut out = InlineText::new();
    for pair in cuts.windows(2) {
        let (lo, hi) = (pair[0], pair[1]);
        if lo >= hi || !text.is_char_boundary(lo) || !text.is_char_boundary(hi) {
            continue;
        }
        let mut mark = TextMark::default();
        for (range, layer) in node.mark_runs() {
            if range.start <= lo && hi <= range.end {
                mark.merge(layer.clone());
            }
        }
        out.push(InlineText::plain(&text[lo..hi], mark));
    }
    out
}

/// Footnote references and unsupported HTML are outside the editable vocabulary. Keep their original
/// source in opaque, selectable atoms rather than accepting the display
/// parser's decorated-prose projection. Uses the same AST/parser pipeline as
/// every other editor node; no second parser or mutable source mirror.
pub(crate) fn preserve_source_extensions(extensions: MarkdownExtensions) -> MarkdownExtensions {
    use ::markdown::mdast::Node;
    use gpui_kit::base::text::{MarkdownParseContext, MarkdownPlugin};

    struct SourceAtom {
        block: bool,
    }
    impl MarkdownPlugin for SourceAtom {
        fn name(&self) -> &str {
            if self.block {
                SOURCE_BLOCK
            } else {
                "editor-source-inline"
            }
        }
        fn is_block(&self) -> bool {
            self.block
        }
        fn parse(&self, node: &Node, cx: &MarkdownParseContext<'_>) -> Option<MarkdownNode> {
            let known_html = if let Node::Html(html) = node {
                let lower = html.value.to_ascii_lowercase();
                let tag = lower
                    .trim_start_matches('<')
                    .trim_start_matches('/')
                    .split(|ch: char| !ch.is_ascii_alphabetic())
                    .next()
                    .unwrap_or_default();
                matches!(tag, "u" | "mark" | "em" | "strong" | "s" | "del" | "br")
            } else {
                false
            };
            let accepts = if self.block {
                // Footnote definitions never reach plugins; the importer
                // keeps their source (`Source::dropped_source`).
                matches!(node, Node::Html(_)) && !known_html
            } else {
                matches!(node, Node::FootnoteReference(_))
                    || (matches!(node, Node::Html(_)) && !known_html)
            };
            if !accepts {
                return None;
            }
            let source = cx.node_source(node)?;
            // Block spans may include separator line endings. The root owns
            // those boundaries; retaining them here adds a blank line on every
            // export/import cycle. Internal content remains verbatim.
            let source = if self.block {
                source.trim_end_matches(['\r', '\n'])
            } else {
                source
            };
            let source = if self.block {
                // The AST span starts after the first container marker, but
                // later source lines still include it. Strip only matching
                // continuation prefixes, preserving body indentation and lazy
                // lines. The root serializer will add the containers once.
                let start = node.position()?.start.offset;
                let line_start = cx.source()[..start].rfind('\n').map_or(0, |ix| ix + 1);
                let prefix = &cx.source()[line_start..start];
                let continuation = prefix
                    .chars()
                    .map(|ch| if ch == '>' { '>' } else { ' ' })
                    .collect::<String>();
                source
                    .split('\n')
                    .enumerate()
                    .map(|(ix, line)| {
                        if ix == 0 || continuation.is_empty() {
                            line
                        } else if line.trim_end() == continuation.trim_end() {
                            ""
                        } else {
                            line.strip_prefix(&continuation).unwrap_or(line)
                        }
                    })
                    .collect::<Vec<_>>()
                    .join("\n")
            } else {
                source.to_owned()
            };
            Some(
                MarkdownNode::new(self.name(), ())
                    .text(source.clone())
                    .markdown(source),
            )
        }
    }
    extensions
        .plugin(SourceAtom { block: true })
        .plugin(SourceAtom { block: false })
}
