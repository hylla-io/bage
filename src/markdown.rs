//! Markdown links and code: every link and image of a Markdown (or MDX) file
//! with the destination it names, and every code span and fenced code block,
//! each with the heading section it sits in. A host reads them to follow and
//! check the links of a document without a Markdown parser of its own.
//!
//! The block tree [`open_bytes`](crate::inspect::open_bytes) made gives the
//! code blocks, the link definitions and the inline content; each piece of
//! inline content is parsed here with the Markdown inline grammar, over the
//! file's own bytes, so every offset is a byte offset in the whole file.
//! Nothing outside the file's bytes is read: no file system, no network.
//!
//! Not listed: indented code blocks (four spaces in), inline HTML such as
//! `<a href="…">`, a link's title (`"Title"` after its destination), bare
//! URLs (`https://…` outside angle brackets), GFM footnote references
//! (`[^1]`), and a shortcut or collapsed reference (`[x]`, `[x][]`) that
//! no definition matches, which CommonMark reads as plain text.

use std::collections::HashMap;

use serde::{Deserialize, Serialize};
use tree_sitter as ts;

use crate::inspect::{Block, InspectError, OpenedFile, md_unit_end, read_blocks};
use crate::parser::{ByteRange, Lang, Node, ParseError, native_parse};

/// The links and the code of one Markdown file, each list in document order.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MarkdownSpans {
    /// Every link, image and autolink.
    pub links: Vec<Link>,
    /// Every code span and fenced code block.
    pub code: Vec<Code>,
}

/// How a [`Link`] is written.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LinkKind {
    /// `[text](destination)`.
    Inline,
    /// `[text][label]`, `[text][]` or `[text]`: the destination comes from
    /// the definition `[label]: destination`. `[text][]` and `[text]` are
    /// links only when a definition matches.
    Reference,
    /// `<https://…>` or `<name@host>`.
    Autolink,
    /// `![alt](destination)`, or an image by reference (`![alt][label]`).
    Image,
}

/// One link of a Markdown file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Link {
    /// How the link is written.
    pub kind: LinkKind,
    /// Inclusive start byte of the whole link.
    pub start_byte: usize,
    /// Exclusive end byte of the whole link.
    pub end_byte: usize,
    /// The link text as written, without its brackets and without the
    /// container prefix (a quote's `>`, a list item's indent) of each line
    /// after its first; an image's alt text; an autolink's address.
    pub text: String,
    /// The destination as written (no escape or percent decoding), without
    /// the angle brackets that may enclose it. `None` only for a full
    /// reference (`[text][label]`) whose label no definition in the file
    /// matches.
    pub destination: Option<String>,
    /// The destination before its first `#`; empty for a link to a
    /// fragment of the same file, and when there is no destination.
    pub path: String,
    /// The destination after its first `#` (a heading's anchor); `None`
    /// when the destination has no `#`.
    pub fragment: Option<String>,
    /// The label and its definition, for a link or image by reference.
    pub reference: Option<Reference>,
    /// The outline block of the heading whose section holds the link, as
    /// [`read_blocks`] lists it; `None` before the first heading. A section
    /// opens at an ATX or setext heading and runs to the next heading of the
    /// same or a higher level; a heading inside a block quote or a list item
    /// opens none.
    pub section: Option<Block>,
}

/// The reference part of a link or image by reference.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Reference {
    /// The label as written, without its brackets and the container prefix
    /// of each line after its first. For `[text][]` and `[text]` it is the
    /// link text.
    pub label: String,
    /// The bytes of the first definition whose label matches (labels match
    /// in any case, with runs of white space as one space); `None` when no
    /// definition matches: the link is unresolved.
    pub definition: Option<ByteRange>,
}

/// How a piece of [`Code`] is written.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CodeKind {
    /// Inline code between backticks.
    Span,
    /// A fenced code block, between backtick or tilde fences.
    Fenced,
}

/// One code span or fenced code block of a Markdown file. No link is read
/// inside code.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Code {
    /// How the code is written.
    pub kind: CodeKind,
    /// Inclusive start byte, at the opening backticks or fence.
    pub start_byte: usize,
    /// Exclusive end byte. A fenced block ends where its outline block does.
    pub end_byte: usize,
    /// The code as written between the delimiters. A fenced block's lines
    /// keep their line breaks and any container prefix (a quote's `>`).
    pub text: String,
    /// The first word of a fenced block's info string (`rust` after the
    /// opening fence); `None` for a code span and a block without one.
    pub language: Option<String>,
    /// The outline block of the heading whose section holds the code, as
    /// [`read_blocks`] lists it; `None` before the first heading.
    pub section: Option<Block>,
}

/// Lists every link and every piece of code of a Markdown (or MDX) file,
/// each in document order, with the heading section it sits in.
///
/// It reads the block tree `opened` was parsed into and parses each piece of
/// inline content once more with the inline grammar; nothing else is read.
/// A link inside code is no link. A full reference (`[text][label]`) whose
/// label no definition matches is listed, unresolved; a shortcut or
/// collapsed one is plain text and is not listed, nor is a footnote
/// reference (`[^1]`). The module documentation names what else is not
/// listed.
///
/// # Errors
///
/// [`InspectError::Usage`] when `opened` is not Markdown, and
/// [`InspectError::Parse`] when the inline grammar cannot be loaded or
/// returns no tree.
pub fn extract_markdown_spans(opened: &OpenedFile) -> Result<MarkdownSpans, InspectError> {
    if opened.lang != Lang::Markdown {
        return Err(InspectError::Usage(format!(
            "markdown spans: {:?} is {}, not markdown",
            opened.path, opened.lang
        )));
    }
    let src = opened.tree.source.as_slice();
    let mut blocks = BlockWalk {
        src,
        heading_starts: Vec::new(),
        inlines: Vec::new(),
        definitions: HashMap::new(),
        code: Vec::new(),
    };
    blocks.visit(&opened.tree.root, false);
    // The headings that open a section, as the outline lists them, in
    // document order. A section runs to the next heading of the same or a
    // higher level, and every heading between opens a deeper one, so the
    // section of an item is the last of these that starts at or before it.
    let headings: Vec<Block> = read_blocks(opened, false)
        .into_iter()
        .filter(|b| {
            HEADING_KINDS.contains(&b.kind.as_str())
                && blocks.heading_starts.binary_search(&b.start_byte).is_ok()
        })
        .collect();
    let section = |at: usize| {
        let after = headings.partition_point(|b| b.start_byte <= at);
        after.checked_sub(1).map(|i| headings[i].clone())
    };

    let failed = |source| InspectError::Parse {
        path: opened.path.clone(),
        lang: Lang::Markdown,
        source,
    };
    let mut parser = ts::Parser::new();
    parser
        .set_language(&tree_sitter_md::INLINE_LANGUAGE.into())
        .map_err(|e| {
            failed(ParseError::SetLanguage {
                lang: Lang::Markdown,
                message: e.to_string(),
            })
        })?;
    let mut inline = InlineWalk {
        src,
        definitions: &blocks.definitions,
        kept: Vec::new(),
        links: Vec::new(),
        code: Vec::new(),
    };
    for &node in &blocks.inlines {
        let ranges = inline_ranges(node);
        if ranges.is_empty() {
            continue;
        }
        let no_tree = || {
            failed(ParseError::NoTree {
                lang: Lang::Markdown,
            })
        };
        parser.set_included_ranges(&ranges).map_err(|_| no_tree())?;
        let tree = native_parse(&mut parser, src, None).ok_or_else(no_tree)?;
        inline.kept = ranges.iter().map(|r| (r.start_byte, r.end_byte)).collect();
        inline.visit(tree.root_node());
    }

    let mut links = inline.links;
    for link in &mut links {
        link.section = section(link.start_byte);
    }
    let mut code: Vec<Code> = blocks.code.into_iter().chain(inline.code).collect();
    for c in &mut code {
        c.section = section(c.start_byte);
    }
    links.sort_by_key(|l| (l.start_byte, std::cmp::Reverse(l.end_byte)));
    code.sort_by_key(|c| c.start_byte);
    Ok(MarkdownSpans { links, code })
}

/// The outline kinds of a heading, which opens a section.
const HEADING_KINDS: [&str; 2] = ["atx_heading", "setext_heading"];

/// The block kinds that hold other blocks; a heading inside one opens no
/// section of the document.
const CONTAINER_KINDS: [&str; 2] = ["block_quote", "list_item"];

/// A link definition, `[label]: destination`.
struct Definition {
    destination: String,
    bytes: ByteRange,
}

/// What a walk of the block tree gathers: the start of each heading that
/// opens a section, each piece of inline content, the link definitions by
/// their folded label (the first one of each label) and the fenced code
/// blocks.
struct BlockWalk<'t> {
    src: &'t [u8],
    heading_starts: Vec<usize>,
    inlines: Vec<&'t Node>,
    definitions: HashMap<String, Definition>,
    code: Vec<Code>,
}

impl<'t> BlockWalk<'t> {
    fn visit(&mut self, n: &'t Node, contained: bool) {
        match n.kind.as_str() {
            kind if HEADING_KINDS.contains(&kind) && !contained => {
                self.heading_starts.push(n.start_byte);
            }
            // A table cell holds its inline content directly.
            "inline" | "pipe_table_cell" => {
                self.inlines.push(n);
                return;
            }
            "fenced_code_block" => {
                self.code.push(self.fenced(n));
                return;
            }
            "link_reference_definition" => {
                if let Some((key, definition)) = self.definition(n) {
                    self.definitions.entry(key).or_insert(definition);
                }
                return;
            }
            _ => {}
        }
        let contained = contained || CONTAINER_KINDS.contains(&n.kind.as_str());
        for c in &n.children {
            self.visit(c, contained);
        }
    }

    fn fenced(&self, n: &Node) -> Code {
        let language = child(n, "info_string")
            .and_then(|info| child(info, "language"))
            .map(|l| text(self.src, l.start_byte, l.end_byte));
        Code {
            kind: CodeKind::Fenced,
            start_byte: n.start_byte,
            end_byte: md_unit_end(n).0,
            text: child(n, "code_fence_content")
                .map(|c| text(self.src, c.start_byte, c.end_byte))
                .unwrap_or_default(),
            language,
            section: None,
        }
    }

    /// The definition `n` is, keyed by its folded label; `None` for one
    /// with no label, an empty one, or a footnote's (`[^x]`).
    fn definition(&self, n: &Node) -> Option<(String, Definition)> {
        let child = |kind: &str| n.children.iter().find(|c| c.kind == kind);
        let label = child("link_label")?;
        let mut cuts = Vec::new();
        continuations(n, &mut cuts);
        let label = text_without(self.src, label.start_byte, label.end_byte, &cuts);
        let label = unwrap(&label, '[', ']');
        if label.starts_with('^') {
            return None;
        }
        let key = label_key(label);
        if key.is_empty() {
            return None;
        }
        let destination = child("link_destination")
            .map(|d| text(self.src, d.start_byte, d.end_byte))
            .unwrap_or_default();
        Some((
            key,
            Definition {
                destination: unwrap(&destination, '<', '>').to_string(),
                bytes: ByteRange {
                    start: n.start_byte,
                    end: md_unit_end(n).0,
                },
            },
        ))
    }
}

/// The byte ranges of every `block_continuation` under `n` (a container's
/// line prefix), in document order.
fn continuations(n: &Node, out: &mut Vec<(usize, usize)>) {
    for c in &n.children {
        if c.kind == "block_continuation" {
            out.push((c.start_byte, c.end_byte));
        } else {
            continuations(c, out);
        }
    }
}

/// The bytes `start..end` of `src` as [`text`] reads them, without the
/// sorted ranges `cuts`.
fn text_without(src: &[u8], start: usize, end: usize, cuts: &[(usize, usize)]) -> String {
    let mut kept = Vec::new();
    let mut at = start;
    for &(cut_start, cut_end) in cuts {
        if cut_end <= at || cut_start >= end {
            continue;
        }
        kept.push((at, cut_start.max(at)));
        at = cut_end.min(end);
    }
    kept.push((at, end));
    kept.into_iter().map(|(s, e)| text(src, s, e)).collect()
}

/// The byte ranges of one piece of inline content: its bytes without the
/// container prefixes (a quote's `>`, a list item's indent) the block grammar
/// gives each of its lines after the first.
fn inline_ranges(n: &Node) -> Vec<ts::Range> {
    let point = |p: crate::parser::Point| ts::Point {
        row: p.row,
        column: p.col,
    };
    let mut out = Vec::new();
    let mut push = |start: usize, start_point, end: usize, end_point| {
        if end > start {
            out.push(ts::Range {
                start_byte: start,
                end_byte: end,
                start_point: point(start_point),
                end_point: point(end_point),
            });
        }
    };
    let (mut start, mut start_point) = (n.start_byte, n.start_point);
    for c in n.children.iter().filter(|c| c.named) {
        push(start, start_point, c.start_byte, c.start_point);
        (start, start_point) = (c.end_byte, c.end_point);
    }
    push(start, start_point, n.end_byte, n.end_point);
    out
}

/// What the walks of the inline trees gather.
struct InlineWalk<'t> {
    src: &'t [u8],
    definitions: &'t HashMap<String, Definition>,
    /// The byte ranges of the inline content being walked: its bytes
    /// without the container prefixes.
    kept: Vec<(usize, usize)>,
    links: Vec<Link>,
    code: Vec<Code>,
}

impl InlineWalk<'_> {
    fn visit(&mut self, root: ts::Node<'_>) {
        let mut open = vec![root];
        while let Some(n) = open.pop() {
            if n.kind() == "code_span" {
                self.code.push(self.code_span(n));
                continue;
            }
            if let Some(link) = self.link(n) {
                self.links.push(link);
            }
            let mut cursor = n.walk();
            let children: Vec<_> = n.children(&mut cursor).collect();
            open.extend(children.into_iter().rev());
        }
    }

    /// The bytes of `n` as text, without the container prefixes of the lines
    /// after its first.
    fn text(&self, n: ts::Node<'_>) -> String {
        let (start, end) = (n.start_byte(), n.end_byte());
        let first = self.kept.partition_point(|&(_, e)| e <= start);
        self.kept[first..]
            .iter()
            .take_while(|&&(s, _)| s < end)
            .map(|&(s, e)| text(self.src, s.max(start), e.min(end)))
            .collect()
    }

    fn code_span(&self, n: ts::Node<'_>) -> Code {
        let mut cursor = n.walk();
        let delimiters: Vec<_> = n
            .children(&mut cursor)
            .filter(|c| c.kind() == "code_span_delimiter")
            .collect();
        let (start, end) = match delimiters.as_slice() {
            [open, .., close] => (open.end_byte(), close.start_byte()),
            _ => (n.start_byte(), n.end_byte()),
        };
        Code {
            kind: CodeKind::Span,
            start_byte: n.start_byte(),
            end_byte: n.end_byte(),
            text: text(self.src, start, end),
            language: None,
            section: None,
        }
    }

    /// The link `n` is, or `None` when it is no link: a shortcut or
    /// collapsed reference (`[x]`, `[x][]`) no definition matches is plain
    /// text, and a footnote reference (`[^x]`) is never a link.
    fn link(&self, n: ts::Node<'_>) -> Option<Link> {
        let child = |kind: &str| {
            let mut cursor = n.walk();
            n.children(&mut cursor).find(|c| c.kind() == kind)
        };
        let words = |kind: &str| child(kind).map(|c| self.text(c)).unwrap_or_default();
        let inline = || {
            let d = words("link_destination");
            Target::Destination(unwrap(&d, '<', '>').to_string())
        };
        let by_label = || Target::Label(unwrap(&words("link_label"), '[', ']').to_string());
        let (kind, text, target) = match n.kind() {
            "inline_link" => (LinkKind::Inline, words("link_text"), inline()),
            "full_reference_link" => (LinkKind::Reference, words("link_text"), by_label()),
            "collapsed_reference_link" | "shortcut_link" => {
                let text = words("link_text");
                (LinkKind::Reference, text.clone(), Target::Text(text))
            }
            "image" => {
                let alt = words("image_description");
                let target = if child("(").is_some() {
                    inline()
                } else if child("link_label").is_some() {
                    by_label()
                } else {
                    Target::Text(alt.clone())
                };
                (LinkKind::Image, alt, target)
            }
            "uri_autolink" | "email_autolink" => {
                let address = unwrap(&self.text(n), '<', '>').to_string();
                (
                    LinkKind::Autolink,
                    address.clone(),
                    Target::Destination(address),
                )
            }
            _ => return None,
        };
        let (destination, reference) = match target {
            Target::Destination(d) => (Some(d), None),
            Target::Label(label) => self.resolve(label),
            // No footnote's label is a definition's, so a footnote
            // reference never resolves.
            Target::Text(label) => {
                let resolved = self.resolve(label);
                resolved.0.as_ref()?;
                resolved
            }
        };
        let (path, fragment) = match destination.as_deref().map(|d| d.split_once('#')) {
            Some(Some((path, fragment))) => (path.to_string(), Some(fragment.to_string())),
            Some(None) => (destination.clone().unwrap_or_default(), None),
            None => (String::new(), None),
        };
        Some(Link {
            kind,
            start_byte: n.start_byte(),
            end_byte: n.end_byte(),
            text,
            destination,
            path,
            fragment,
            reference,
            section: None,
        })
    }

    /// The destination and the reference of a link by `label`.
    fn resolve(&self, label: String) -> (Option<String>, Option<Reference>) {
        let found = self.definitions.get(&label_key(&label));
        (
            found.map(|d| d.destination.clone()),
            Some(Reference {
                label,
                definition: found.map(|d| d.bytes),
            }),
        )
    }
}

/// The first child of `n` of `kind`.
fn child<'n>(n: &'n Node, kind: &str) -> Option<&'n Node> {
    n.children.iter().find(|c| c.kind == kind)
}

/// Where a link points.
enum Target {
    /// A destination written in the link.
    Destination(String),
    /// The label of a full reference: listed even when no definition
    /// resolves it.
    Label(String),
    /// The text of a shortcut or collapsed reference, its label too: a link
    /// only when a definition resolves it.
    Text(String),
}

/// The bytes `start..end` of `src` as text, invalid UTF-8 replaced; empty
/// when the range is not inside `src`.
fn text(src: &[u8], start: usize, end: usize) -> String {
    src.get(start..end)
        .map(|b| String::from_utf8_lossy(b).into_owned())
        .unwrap_or_default()
}

/// `s` without the `open` and `close` that enclose it, or `s` when they do not.
fn unwrap(s: &str, open: char, close: char) -> &str {
    s.strip_prefix(open)
        .and_then(|s| s.strip_suffix(close))
        .unwrap_or(s)
}

/// A label as labels are matched: case folded, runs of white space as one
/// space, none at either end.
fn label_key(label: &str) -> String {
    label
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_uppercase()
        .to_lowercase()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::inspect::open_bytes;
    use crate::parser::Adapter;

    /// Every link form, links inside code, a definition that changes nothing
    /// (the first one wins) and two references with no definition.
    const DOC: &str = "Intro [inline](docs/a.md#setup \"Title\") and ![logo](img/logo.png).\n\
\n\
# Guide\n\
\n\
See [full][ref], [Ref][], and [ref]. Also [missing][nope] and [ghost].\n\
Visit <https://example.com/x#top> or <me@example.com>.\n\
Skip `[not](a link)` here and [`code`](code.md).\n\
Image by ref: ![alt][pic]. Bare https://bare.example.com stays text.\n\
Jump [here](#local).\n\
\n\
## Table\n\
\n\
| a | b |\n\
| --- | --- |\n\
| [cell](cell.md) | `x` |\n\
\n\
```rust\n\
[fenced](not/a/link.md)\n\
```\n\
\n\
[ref]: target.md#part\n\
[REF]: shadowed.md\n\
[pic]: <img/pic one.png>\n";

    fn spans(path: &str, src: &[u8]) -> MarkdownSpans {
        let opened = open_bytes(&Adapter::new(), path, src).unwrap();
        extract_markdown_spans(&opened).unwrap()
    }

    /// A row of the link table: kind, the text before it, the link as written,
    /// text, destination, path, fragment, label, the definition as written,
    /// the heading of its section.
    type LinkRow<'a> = (
        LinkKind,
        &'a str,
        &'a str,
        &'a str,
        Option<&'a str>,
        &'a str,
        Option<&'a str>,
        Option<&'a str>,
        Option<&'a str>,
        Option<&'a str>,
    );

    /// A row of the code table: kind, the text before it, the code as
    /// written, text, language, the heading of its section.
    type CodeRow<'a> = (
        CodeKind,
        &'a str,
        &'a str,
        &'a str,
        Option<&'a str>,
        Option<&'a str>,
    );

    /// The bytes of `lit` where it follows `ctx` in [`DOC`].
    fn at(ctx: &str, lit: &str) -> (usize, usize) {
        let i = DOC
            .find(&format!("{ctx}{lit}"))
            .unwrap_or_else(|| panic!("{ctx:?}{lit:?} not in DOC"))
            + ctx.len();
        (i, i + lit.len())
    }

    /// The outline block of the heading written `heading` in [`DOC`].
    fn section(heading: Option<&str>) -> Option<Block> {
        let heading = heading?;
        let opened = open_bytes(&Adapter::new(), "doc.md", DOC.as_bytes()).unwrap();
        let start = DOC.find(heading).unwrap();
        let block = read_blocks(&opened, false)
            .into_iter()
            .find(|b| b.start_byte == start)
            .unwrap();
        assert_eq!(block.kind, "atx_heading");
        Some(block)
    }

    #[test]
    fn every_link_form_is_listed_with_its_destination_and_section() {
        use LinkKind::*;
        let def_ref = "[ref]: target.md#part\n";
        let def_pic = "[pic]: <img/pic one.png>\n";
        let guide = Some("# Guide");
        #[rustfmt::skip]
        let cases: &[LinkRow] = &[
            // kind, before, as written, text, destination, path, fragment, label, definition, section
            (Inline, "Intro ", "[inline](docs/a.md#setup \"Title\")", "inline", Some("docs/a.md#setup"), "docs/a.md", Some("setup"), None, None, None),
            (Image, "and ", "![logo](img/logo.png)", "logo", Some("img/logo.png"), "img/logo.png", None, None, None, None),
            (Reference, "See ", "[full][ref]", "full", Some("target.md#part"), "target.md", Some("part"), Some("ref"), Some(def_ref), guide),
            (Reference, ", ", "[Ref][]", "Ref", Some("target.md#part"), "target.md", Some("part"), Some("Ref"), Some(def_ref), guide),
            (Reference, "and ", "[ref]", "ref", Some("target.md#part"), "target.md", Some("part"), Some("ref"), Some(def_ref), guide),
            (Reference, "Also ", "[missing][nope]", "missing", None, "", None, Some("nope"), None, guide),
            (Autolink, "Visit ", "<https://example.com/x#top>", "https://example.com/x#top", Some("https://example.com/x#top"), "https://example.com/x", Some("top"), None, None, guide),
            (Autolink, "or ", "<me@example.com>", "me@example.com", Some("me@example.com"), "me@example.com", None, None, None, guide),
            (Inline, "and ", "[`code`](code.md)", "`code`", Some("code.md"), "code.md", None, None, None, guide),
            (Image, "ref: ", "![alt][pic]", "alt", Some("img/pic one.png"), "img/pic one.png", None, Some("pic"), Some(def_pic), guide),
            (Inline, "Jump ", "[here](#local)", "here", Some("#local"), "", Some("local"), None, None, guide),
            (Inline, "| ", "[cell](cell.md)", "cell", Some("cell.md"), "cell.md", None, None, None, Some("## Table")),
        ];
        let mut want = Vec::new();
        for &(kind, ctx, lit, text, dest, path, fragment, label, def, heading) in cases {
            let (start_byte, end_byte) = at(ctx, lit);
            let reference = label.map(|label| super::Reference {
                label: label.to_string(),
                definition: def.map(|d| {
                    let start = DOC.find(d).unwrap();
                    ByteRange {
                        start,
                        end: start + d.len(),
                    }
                }),
            });
            want.push(Link {
                kind,
                start_byte,
                end_byte,
                text: text.to_string(),
                destination: dest.map(str::to_string),
                path: path.to_string(),
                fragment: fragment.map(str::to_string),
                reference,
                section: section(heading),
            });
        }
        let got = spans("doc.md", DOC.as_bytes());
        for (g, w) in got.links.iter().zip(&want) {
            assert_eq!(g, w, "at {}", &DOC[w.start_byte..w.end_byte]);
        }
        assert_eq!(got.links, want);
    }

    #[test]
    fn every_code_span_and_fenced_block_is_listed_with_its_text_and_language() {
        use CodeKind::*;
        let fence = "```rust\n[fenced](not/a/link.md)\n```\n";
        #[rustfmt::skip]
        let cases: &[CodeRow] = &[
            // kind, before, as written, text, language, section
            (Span, "Skip ", "`[not](a link)`", "[not](a link)", None, Some("# Guide")),
            (Span, "[", "`code`", "code", None, Some("# Guide")),
            (Span, "| ", "`x`", "x", None, Some("## Table")),
            (Fenced, "\n", fence, "[fenced](not/a/link.md)\n", Some("rust"), Some("## Table")),
        ];
        let want: Vec<Code> = cases
            .iter()
            .map(|&(kind, ctx, lit, text, language, heading)| {
                let (start_byte, end_byte) = at(ctx, lit);
                Code {
                    kind,
                    start_byte,
                    end_byte,
                    text: text.to_string(),
                    language: language.map(str::to_string),
                    section: section(heading),
                }
            })
            .collect();
        assert_eq!(spans("doc.md", DOC.as_bytes()).code, want);
    }

    #[test]
    fn a_link_inside_code_is_no_link() {
        let src = "`[a](b.md)` and `` [c](d.md) ``\n\n```\n[e](f.md)\n```\n\n~~~md\n<https://g.example>\n~~~\n";
        let got = spans("doc.md", src.as_bytes());
        assert_eq!(got.links, []);
        let kinds: Vec<CodeKind> = got.code.iter().map(|c| c.kind).collect();
        assert_eq!(
            kinds,
            [
                CodeKind::Span,
                CodeKind::Span,
                CodeKind::Fenced,
                CodeKind::Fenced
            ]
        );
        assert_eq!(got.code[3].language.as_deref(), Some("md"));
    }

    /// Under CommonMark a shortcut or collapsed reference with no definition
    /// is plain text, so only full references are listed unresolved; a GFM
    /// footnote reference is never a link, even with its definition.
    #[test]
    fn only_a_full_reference_with_no_definition_is_listed_unresolved() {
        let src = "[a][x] and [y][] and [z] and ![w][v] and ![u] and ![t][]\n\
arr[0] and [1] and [^1] and [^2][] and [n][^1]\n\
\n\
[^1]: a footnote\n";
        let got = spans("doc.md", src.as_bytes());
        let listed: Vec<(LinkKind, &str, &str, Option<&str>)> = got
            .links
            .iter()
            .map(|l| {
                let r = l.reference.as_ref().expect("a link by reference");
                assert_eq!(r.definition, None);
                (
                    l.kind,
                    l.text.as_str(),
                    r.label.as_str(),
                    l.destination.as_deref(),
                )
            })
            .collect();
        assert_eq!(
            listed,
            [
                (LinkKind::Reference, "a", "x", None),
                (LinkKind::Image, "w", "v", None),
                (LinkKind::Reference, "n", "^1", None),
            ]
        );
    }

    #[test]
    fn an_mdx_file_is_read_as_markdown() {
        let md = spans("doc.md", DOC.as_bytes());
        assert_eq!(spans("page.mdx", DOC.as_bytes()), md);
    }

    #[test]
    fn a_file_in_another_language_is_refused() {
        let opened = open_bytes(&Adapter::new(), "m.rs", b"fn main() {}\n").unwrap();
        let err = extract_markdown_spans(&opened).unwrap_err();
        assert!(matches!(err, InspectError::Usage(_)), "{err}");
    }

    /// Every range is inside the bytes and, for UTF-8 input, on character
    /// boundaries; the call ends for each input.
    #[test]
    fn ranges_stay_inside_the_bytes_on_awkward_input() {
        let crlf = DOC.replace('\n', "\r\n");
        let cases: [(&str, Vec<u8>); 6] = [
            ("crlf", crlf.clone().into_bytes()),
            // A tab opening a line opens an indented code block, so these sit inside lines.
            ("tabs", b"[a](b.md)\t`c`\n\n# T\t\n\n- [d]\t(e)\n".to_vec()),
            (
                "unclosed bracket",
                b"[foo](bar\n\n[baz\n\n`open\n\n```\nnever closed [x](y)\n".to_vec(),
            ),
            ("empty", Vec::new()),
            (
                "non-utf8",
                b"# \xff\n\n[a\xfe](b\xff.md#\xfd) `\xff` <http://\xff>\n\n[c]: \xfe\n".to_vec(),
            ),
            (
                "multibyte",
                "# Å\n\n[ö](é.md#ü) `ß` [Straße][STRASSE]\n\n[strasse]: x.md\n"
                    .as_bytes()
                    .to_vec(),
            ),
        ];
        for (name, src) in &cases {
            let got = spans("doc.md", src);
            let text = std::str::from_utf8(src).ok();
            let check = |start: usize, end: usize| {
                assert!(start <= end && end <= src.len(), "{name}: {start}..{end}");
                if let Some(t) = text {
                    assert!(
                        t.is_char_boundary(start) && t.is_char_boundary(end),
                        "{name}: {start}..{end}"
                    );
                }
            };
            for l in &got.links {
                check(l.start_byte, l.end_byte);
                if let Some(d) = l.reference.as_ref().and_then(|r| r.definition) {
                    check(d.start, d.end);
                }
                if let Some(b) = &l.section {
                    check(b.start_byte, b.end_byte);
                }
            }
            for c in &got.code {
                check(c.start_byte, c.end_byte);
            }
        }
        type Seen = (LinkKind, String, Option<String>, Option<String>);
        let read = |src: &[u8]| -> Vec<Seen> {
            spans("doc.md", src)
                .links
                .into_iter()
                .map(|l| (l.kind, l.text, l.destination, l.reference.map(|r| r.label)))
                .collect()
        };
        let seen = |kind, text: &str, dest: Option<&str>, label: Option<&str>| -> Seen {
            (
                kind,
                text.into(),
                dest.map(Into::into),
                label.map(Into::into),
            )
        };
        assert_eq!(read(crlf.as_bytes()), read(DOC.as_bytes()), "crlf");
        assert_eq!(
            read(&cases[1].1),
            [seen(LinkKind::Inline, "a", Some("b.md"), None),],
            "tabs"
        );
        assert_eq!(read(&cases[2].1), [], "unclosed");
        assert_eq!(spans("doc.md", b""), MarkdownSpans::default(), "empty");
        let multibyte = spans("doc.md", &cases[5].1);
        assert_eq!(multibyte.links[0].fragment.as_deref(), Some("ü"));
        assert_eq!(
            multibyte.links[1].destination.as_deref(),
            Some("x.md"),
            "a label matches in any case"
        );
    }
    /// One link as a row: kind, text, destination, label, and the first
    /// line of its section's heading. Each section must be the very block
    /// the outline lists for that heading.
    type Brief = (
        LinkKind,
        String,
        Option<String>,
        Option<String>,
        Option<String>,
    );

    fn brief(src: &str) -> Vec<Brief> {
        let opened = open_bytes(&Adapter::new(), "doc.md", src.as_bytes()).unwrap();
        let outline = read_blocks(&opened, false);
        extract_markdown_spans(&opened)
            .unwrap()
            .links
            .into_iter()
            .map(|l| {
                let heading = l.section.map(|b| {
                    assert!(outline.contains(&b), "{b:?} is no outline block");
                    src[b.start_byte..b.end_byte]
                        .lines()
                        .next()
                        .unwrap()
                        .to_string()
                });
                (
                    l.kind,
                    l.text,
                    l.destination,
                    l.reference.map(|r| r.label),
                    heading,
                )
            })
            .collect()
    }

    fn row(
        kind: LinkKind,
        text: &str,
        dest: Option<&str>,
        label: Option<&str>,
        heading: Option<&str>,
    ) -> Brief {
        (
            kind,
            text.into(),
            dest.map(Into::into),
            label.map(Into::into),
            heading.map(Into::into),
        )
    }

    /// A setext heading opens a section as an ATX heading does, with its
    /// level: a later heading of the same or a higher level closes it.
    #[test]
    fn a_setext_heading_opens_its_own_section() {
        use LinkKind::*;
        let cases: &[(&str, &str, Vec<Brief>)] = &[
            (
                "a file that opens with a setext heading",
                "Lead\n====\n\n[x](x.md)\n\n# Next\n\n[y](y.md)\n",
                vec![
                    row(Inline, "x", Some("x.md"), None, Some("Lead")),
                    row(Inline, "y", Some("y.md"), None, Some("# Next")),
                ],
            ),
            (
                "setext and ATX headings mixed",
                "# Top\n\n[a](a.md)\n\nTitle\n===\n\n[b](b.md)\n\nSub\n---\n\n[c](c.md)\n\n## Deep\n\n[d](d.md)\n\nBack\n---\n\n[e](e.md)\n",
                vec![
                    row(Inline, "a", Some("a.md"), None, Some("# Top")),
                    row(Inline, "b", Some("b.md"), None, Some("Title")),
                    row(Inline, "c", Some("c.md"), None, Some("Sub")),
                    row(Inline, "d", Some("d.md"), None, Some("## Deep")),
                    row(Inline, "e", Some("e.md"), None, Some("Back")),
                ],
            ),
            (
                "a link in a heading's own text",
                "[p](p.md)\n\n# See [h](h.md)\n\n[s](s.md) title\n---\n",
                vec![
                    row(Inline, "p", Some("p.md"), None, None),
                    row(Inline, "h", Some("h.md"), None, Some("# See [h](h.md)")),
                    row(Inline, "s", Some("s.md"), None, Some("[s](s.md) title")),
                ],
            ),
        ];
        for (name, src, want) in cases {
            assert_eq!(&brief(src), want, "{name}");
        }
    }

    /// Text and labels that run over lines lose the container prefix of each
    /// line after the first, so a label matches its definition.
    #[test]
    fn text_and_labels_over_lines_in_containers_drop_the_line_prefixes() {
        use LinkKind::*;
        let cases: &[(&str, &str, Vec<Brief>)] = &[
            (
                "a block quote with its definition inside",
                "> See [a long\n> text][Some\n> Ref] and [two\n> lines](t.md).\n>\n> [some ref]: r.md\n",
                vec![
                    row(
                        Reference,
                        "a long\ntext",
                        Some("r.md"),
                        Some("Some\nRef"),
                        None,
                    ),
                    row(Inline, "two\nlines", Some("t.md"), None, None),
                ],
            ),
            (
                "a definition label over lines in a block quote",
                "> [two\n> words]: w.md\n\n[Two words]\n",
                vec![row(
                    Reference,
                    "Two words",
                    Some("w.md"),
                    Some("Two words"),
                    None,
                )],
            ),
            (
                "a nested list",
                "- item\n  - nested [multi\n    line](n.md) and [Q\n    ref]\n\n[q ref]: q.md\n",
                vec![
                    row(Inline, "multi\nline", Some("n.md"), None, None),
                    row(Reference, "Q\nref", Some("q.md"), Some("Q\nref"), None),
                ],
            ),
            (
                "an image inside a link",
                "# Badges\n\n[![badge](b.svg)](https://ci.example)\n",
                vec![
                    row(
                        Inline,
                        "![badge](b.svg)",
                        Some("https://ci.example"),
                        None,
                        Some("# Badges"),
                    ),
                    row(Image, "badge", Some("b.svg"), None, Some("# Badges")),
                ],
            ),
        ];
        for (name, src, want) in cases {
            assert_eq!(&brief(src), want, "{name}");
        }
    }
}
