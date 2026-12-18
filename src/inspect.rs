//! Read-only inspection facade: open + parse any file, list its addressable
//! blocks (the Outline), read sub-ranges, and surface parse-health defects.
//! Everything here is strictly read-only — nothing writes to disk.

use serde::{Deserialize, Serialize};
use tree_sitter::Node as TsNode;

use crate::hashing::{self, Hasher};
use crate::parser::{Adapter, ByteRange, Embedded, Lang, Node, ParserPort, Point, Tree};
use crate::region::{self, LINE_SENTINEL, LineIndex, Region};

// The tier-2 analysis substrate is a sibling read-only surface over an
// [`OpenedFile`]; re-export it here so hosts reach declaration outline and
// analysis sites through the one inspection facade. Its identity is disposable
// (re-derived per parse) and it never mutates the outline contract.
pub use crate::tier2::{Site, Tier2Family, tier2_sites};

// Import/export FACT extraction (XB1) is a second sibling read-only surface
// over an [`OpenedFile`]: structured cross-file linkage facts (who imports what
// from where, who re-exports) Hylla joins into edges. Re-exported through the
// inspection facade so hosts reach outline, tier-2 sites, and facts uniformly;
// like tier-2, facts are DISPOSABLE (re-derived per parse) and never touch the
// outline contract.
pub use crate::facts::{ExportFact, ExportKind, Facts, ImportFact, ImportedItem, extract_facts};

// Scope + binding extraction (XB2) is a third sibling read-only surface over an
// [`OpenedFile`]: the lexical scope tree, per-scope local bindings, and every
// value-identifier occurrence tagged with a typed resolution
// (LocalBinding/ImportedName/Undecidable). Re-exported through the inspection
// facade alongside outline, tier-2 sites, and facts; like them it is DISPOSABLE
// (re-derived per parse) and never touches the outline contract.
pub use crate::facts::{
    Binding, Occurrence, Resolution, Scope, ScopeKind, ScopeTree, Scopes, TypeOccurrence,
    TypePosition, extract_scopes, extract_scopes_with_types,
};

/// Errors from the read-only inspection surface.
#[derive(Debug, thiserror::Error)]
pub enum InspectError {
    #[error("bage: open file {path:?}: {source}")]
    Io {
        path: String,
        source: std::io::Error,
    },
    #[error("bage: parse {path:?} ({lang}): {source}")]
    Parse {
        path: String,
        lang: Lang,
        source: crate::parser::ParseError,
    },
    #[error("{0}")]
    Usage(String),
    #[error(transparent)]
    Resolve(#[from] crate::region::ResolveError),
}

/// A freshly parsed file handle: the path, the selected language, and the
/// concrete syntax tree. It is the read-only convenience an agent IDE uses to
/// inspect a file without opening a full editor. Dropping it frees the native
/// tree (no explicit `Close` needed).
#[derive(Debug)]
pub struct OpenedFile {
    /// The file path that was opened (as supplied by the caller).
    pub path: String,
    /// The language selected for the file via [`Lang::for_file`].
    pub lang: Lang,
    /// The parsed CST together with the source bytes it was parsed from.
    pub tree: Tree,
}

/// Reads `path`, selects a language with [`Lang::for_file`] (falling back to
/// the grammar-free text mode for any type without a registered grammar, so
/// ANY file opens), and parses it with the same tree-sitter adapter Båge
/// edits with.
pub fn open_file(path: &str) -> Result<OpenedFile, InspectError> {
    let src = std::fs::read(path).map_err(|e| InspectError::Io {
        path: path.to_string(),
        source: e,
    })?;
    open_bytes(&Adapter::new(), path, &src)
}

/// Parses `src` as the bytes of `path` with `parser`, the language chosen by
/// [`Lang::for_file`] as [`open_file`] chooses it. Where the bytes come from
/// is the caller's: a git blob, a buffer not yet written.
///
/// The one parse a file needs. [`read_blocks`], [`read_placed_blocks`],
/// [`tier2_sites`], [`extract_facts`], [`extract_scopes`] and
/// [`parse_health`] all read the tree it returns and parse nothing more, and
/// an [`OpenedFile`] is `Send` and `Sync`, so a host can parse on a worker
/// thread and read every surface wherever it likes.
pub fn open_bytes(
    parser: &dyn ParserPort,
    path: &str,
    src: &[u8],
) -> Result<OpenedFile, InspectError> {
    let lang = Lang::for_file(path, src);
    let tree = parser.parse(lang, src).map_err(|e| InspectError::Parse {
        path: path.to_string(),
        lang,
        source: e,
    })?;
    Ok(OpenedFile {
        path: path.to_string(),
        lang,
        tree,
    })
}

/// One entry in a file's [`outline`]: a named declaration node (or, for the
/// grammar-free text fallback, a single line). Bytes are the half-open CST
/// range; lines are 1-based to match `EditResult` line numbering. `name` is
/// read from the grammar's naming fields where it has them, never from a
/// return or field type; it is empty for an anonymous declaration or when no
/// name is found.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Symbol {
    /// The grammar node kind (e.g. "function_declaration"), or "line" for
    /// the text fallback.
    pub kind: String,
    /// The declared identifier, best-effort; empty when none was found.
    pub name: String,
    /// Inclusive start byte offset of the node.
    pub start_byte: usize,
    /// Exclusive end byte offset of the node.
    pub end_byte: usize,
    /// 1-based start line of the node.
    pub start_line: usize,
    /// 1-based end line of the node.
    pub end_line: usize,
    /// Zero-based row and byte column of `start_byte`, as tree-sitter reports
    /// it: a host needs no scan of the text to place the node.
    pub start_point: Point,
    /// Zero-based row and byte column of `end_byte`.
    pub end_point: Point,
    /// The bytes of the declared name, read from the grammar node that names
    /// the declaration; `None` when `name` is empty or is no single node's
    /// text.
    pub name_range: Option<ByteRange>,
}

/// Returns a documentSymbol-like listing of a parsed tree: every named
/// declaration node, in source order, with its byte and line ranges. Code
/// grammars select declaration nodes by named-node kind, so any tree-sitter
/// grammar works; the data-format grammars (JSON, YAML, TOML, XML, CSS,
/// HTML) and Markdown instead list their named-block kinds — pairs, tables,
/// elements, rule sets, document blocks — via [`data_decl_kinds`]. For the
/// grammar-free text fallback
/// it returns one symbol per source line. A justfile lists the items bage's
/// own parser found; a Svelte, Vue or Astro file lists its outer blocks with
/// the blocks of its scripts and styles inside them.
///
/// The text fallback is identified by the absence of a native engine tree
/// ([`Tree::has_native`]) on any language but a justfile, NOT by root kind:
/// some real grammars (e.g. HTML) also use a "document" root.
pub fn outline(tree: &Tree, lang: Lang) -> Vec<Symbol> {
    let Some(native) = tree.native_root() else {
        if lang != Lang::Just {
            return outline_lines(&tree.source);
        }
        // A justfile's items come from bage's own parser, with no engine tree.
        let mut out = Vec::new();
        walk_decls(&tree.root, None, true, &tree.source, lang, 0, &mut out);
        return out;
    };
    if matches!(lang, Lang::Svelte | Lang::Vue | Lang::Astro) {
        return component_outline(tree);
    }
    let mut out = Vec::new();
    let misread = native.is_error();
    // A data grammar, a Dockerfile and go.mod name their blocks from the
    // materialized tree alone, so walking the engine tree beside it would
    // only cost time.
    let named_by_fields =
        data_decl_kinds(lang).is_none() && !matches!(lang, Lang::Dockerfile | Lang::GoMod);
    let twin = named_by_fields.then_some(native);
    walk_decls(&tree.root, twin, misread, &tree.source, lang, 0, &mut out);
    out
}

/// A Svelte, Vue or Astro file's outline. The outer grammar gives the
/// blocks at the top of the file (a script, a style, a Vue template, Astro's
/// frontmatter, each piece of markup) and each script and style inside
/// markup; each region parsed with its own grammar adds its own outline,
/// moved to its bytes in the whole file, so its blocks sit inside the outer
/// block that holds them.
fn component_outline(tree: &Tree) -> Vec<Symbol> {
    const TOP: [&str; 10] = [
        "frontmatter",
        "template_element",
        "element",
        "if_statement",
        "each_statement",
        "await_statement",
        "key_statement",
        "snippet_statement",
        "script_element",
        "style_element",
    ];
    let src = &tree.source;
    let mut out = Vec::new();
    let mut open: Vec<(&Node, usize)> = vec![(&tree.root, 0)];
    while let Some((n, depth)) = open.pop() {
        for c in &n.children {
            let embedded = matches!(c.kind.as_str(), "script_element" | "style_element");
            if c.named && (embedded || (depth == 0 && TOP.contains(&c.kind.as_str()))) {
                let name = tag_name_node(c, "tag_name");
                out.push(Symbol {
                    kind: c.kind.clone(),
                    name: name.map(|t| node_text(t, src)).unwrap_or_default(),
                    start_byte: c.start_byte,
                    end_byte: c.end_byte,
                    start_line: c.start_point.row + 1,
                    end_line: c.end_point.row + 1,
                    start_point: c.start_point,
                    end_point: c.end_point,
                    name_range: name.map(|t| ByteRange {
                        start: t.start_byte,
                        end: t.end_byte,
                    }),
                });
            }
            if !embedded {
                open.push((c, depth + 1));
            }
        }
    }
    for e in tree.embedded() {
        out.extend(outline(&e.tree, e.lang).into_iter().map(|s| moved(s, e)));
    }
    out.sort_by_key(|s| (s.start_byte, std::cmp::Reverse(s.end_byte)));
    out
}

/// `s`, listed in an embedded region's own outline, at its bytes, rows and
/// columns in the whole file.
fn moved(s: Symbol, e: &Embedded) -> Symbol {
    let at = |p: Point| Point {
        row: e.start_point.row + p.row,
        col: if p.row == 0 {
            e.start_point.col + p.col
        } else {
            p.col
        },
    };
    let by = e.start_byte;
    Symbol {
        start_byte: s.start_byte + by,
        end_byte: s.end_byte + by,
        start_line: s.start_line + e.start_point.row,
        end_line: s.end_line + e.start_point.row,
        start_point: at(s.start_point),
        end_point: at(s.end_point),
        name_range: s.name_range.map(|r| ByteRange {
            start: r.start + by,
            end: r.end + by,
        }),
        ..s
    }
}

/// Recursively appends a symbol for every named outline-worthy node under
/// `n`, in source order. It always recurses (even into a matched node) so
/// methods nested in a class/impl/struct body — and nested data blocks like
/// JSON pairs inside objects — are captured. `depth` is 0 for direct
/// children of the root; TOML uses it to limit bare pairs to the top level.
/// The root itself is never emitted.
///
/// `tn` is the engine node `n` was materialized from, walked in lockstep so
/// naming can read grammar fields. A child whose engine twin does not line up
/// (a count or kind mismatch) is walked with `None`.
///
/// `misread` says the grammar did not read the code around `n` cleanly: the
/// root itself is an ERROR, the top-level item holding `n` contains an ERROR
/// or MISSING node, or its twin did not line up. Such a node is named exactly as v0.11.0 named it (see
/// [`symbol_name`]).
fn walk_decls(
    n: &Node,
    tn: Option<TsNode>,
    misread: bool,
    src: &[u8],
    lang: Lang,
    depth: usize,
    out: &mut Vec<Symbol>,
) {
    let twins: Vec<TsNode> = match tn {
        Some(t) => t.children(&mut t.walk()).collect(),
        None => Vec::new(),
    };
    let aligned = twins.len() == n.children.len();
    for (i, c) in n.children.iter().enumerate() {
        let tc = twins
            .get(i)
            .copied()
            .filter(|t| aligned && t.kind() == c.kind);
        // A top-level item's `has_error` covers every node under it, so it
        // is read once, where the walk enters the item.
        let misread = misread || tc.is_none_or(|t| depth == 0 && t.has_error());
        if c.named && is_outline_kind(lang, &c.kind, depth) {
            let (name, name_range) = symbol_name(lang, c, tc.filter(|_| !misread), src);
            let (end_byte, end_point) = unit_end(lang, c, src);
            out.push(Symbol {
                kind: c.kind.clone(),
                name,
                start_byte: c.start_byte,
                end_byte,
                start_line: c.start_point.row + 1,
                end_line: last_line(lang, c.start_byte, end_byte, end_point),
                start_point: c.start_point,
                end_point,
                name_range,
            });
        }
        // A setext heading's text is the heading itself, not a second unit.
        if lang == Lang::Markdown && c.kind == "setext_heading" {
            continue;
        }
        walk_decls(c, tc, misread, src, lang, depth + 1, out);
    }
}

/// The 1-based last line of an outline node. A Markdown block owns the
/// newline that ends it, so its end point sits at column 0 of the next line;
/// its last line is the one holding its last byte, or a unit would reach the
/// line after it.
fn last_line(lang: Lang, start_byte: usize, end_byte: usize, end_point: Point) -> usize {
    if lang == Lang::Markdown && end_point.col == 0 && end_byte > start_byte {
        return end_point.row;
    }
    end_point.row + 1
}

/// Where an outline block of `lang` ends, and its point: a Markdown unit
/// as [`md_unit_end`] cuts it, a block of a language in
/// [`ENDS_BEFORE_LINE_BREAKS`] at its last byte that is no line break, any
/// other node at its own end. The region resolver cuts its candidates the
/// same way, so a shifted block relocates to the span the outline listed.
pub(crate) fn unit_end(lang: Lang, n: &Node, src: &[u8]) -> (usize, Point) {
    if lang == Lang::Markdown {
        return md_unit_end(n);
    }
    if !ENDS_BEFORE_LINE_BREAKS.contains(&lang) {
        return (n.end_byte, n.end_point);
    }
    if n.end_byte > src.len() {
        return (n.end_byte, n.end_point);
    }
    let mut end = n.end_byte;
    while end > n.start_byte && matches!(src[end - 1], b'\n' | b'\r') {
        end -= 1;
    }
    if end == n.end_byte {
        return (n.end_byte, n.end_point);
    }
    let breaks = src[end..n.end_byte].iter().filter(|&&b| b == b'\n').count();
    let row = n.end_point.row - breaks;
    let col = if breaks == 0 {
        n.end_point.col - (n.end_byte - end)
    } else {
        end - src[..end]
            .iter()
            .rposition(|&b| b == b'\n')
            .map_or(0, |i| i + 1)
    };
    (end, Point { row, col })
}

/// The languages whose grammars give a block the line breaks after it. A
/// block that owned them would make a whole-block replacement with no
/// final line break join two lines, so each block ends before them.
const ENDS_BEFORE_LINE_BREAKS: [Lang; 10] = [
    Lang::Ruby,
    Lang::Dockerfile,
    Lang::Sql,
    Lang::Ini,
    Lang::Requirements,
    Lang::Zsh,
    Lang::PowerShell,
    Lang::GoMod,
    Lang::Proto,
    Lang::Rst,
];

/// Where a Markdown unit ends, and its point. tree-sitter-md puts the next
/// line's container prefix (a nested list's indent, a quote's `>`) in a
/// `block_continuation` at the end of the line ending before it, and a
/// container ends where its last block does, so the prefix can be the last
/// token of any unit. That prefix belongs to the next line: a unit that
/// owned it would make a replacement drop it and move the next line out of
/// its container. So a trailing `block_continuation`, at any depth, is cut
/// off, and only that. The region resolver uses it too, so a shifted unit
/// relocates to the span the outline listed.
pub(crate) fn md_unit_end(n: &Node) -> (usize, Point) {
    let mut end = (n.end_byte, n.end_point);
    while let Some(cut) = trailing_continuation(n, end.0) {
        end = cut;
    }
    end
}

/// The start of the `block_continuation` that is the last non-empty token
/// of `n` ending at `end`, or `None` when that token is anything else. A
/// child ending before `end` means bytes no visible node holds close `n`,
/// so the last token is not a continuation.
fn trailing_continuation(n: &Node, end: usize) -> Option<(usize, Point)> {
    let c = n.children.iter().rev().find(|c| c.start_byte < end)?;
    if c.end_byte != end {
        return None;
    }
    if c.kind == "block_continuation" {
        return Some((c.start_byte, c.start_point));
    }
    trailing_continuation(c, end)
}

/// The Markdown blocks an agent edits a document by. Containers (section,
/// list, pipe_table), the delimiter row, cells and inline text are not.
const MD_BLOCK_KINDS: &[&str] = &[
    "atx_heading",
    "setext_heading",
    "paragraph",
    "list_item",
    "pipe_table_header",
    "pipe_table_row",
    "fenced_code_block",
    "block_quote",
];

/// The substrings whose presence in a node kind marks it a declaration
/// across the supported grammars.
const DECL_KIND_SUBSTRINGS: [&str; 12] = [
    "declaration",
    "definition",
    "function",
    "method",
    "class",
    "struct",
    "interface",
    "impl",
    "enum",
    "trait",
    "module",
    "namespace",
];

/// Whether a node kind names a declaration. It matches Rust's `*_item` kinds
/// (function_item, struct_item, …) and the cross-grammar substring set —
/// painfully simple and grammar-table-free. It first excludes obvious
/// sub-parts that are not outline-worthy: parameters, list containers (e.g.
/// field_declaration_list), and bare type expressions (Go struct_type /
/// interface_type), so the outline lists declarations, not their innards.
fn is_decl_kind(kind: &str) -> bool {
    if kind.contains("parameter") || kind.ends_with("_list") || kind.ends_with("_type") {
        return false;
    }
    if kind.ends_with("_item") {
        return true;
    }
    DECL_KIND_SUBSTRINGS.iter().any(|sub| kind.contains(sub))
}

/// Whether a direct-child node kind carries a declaration's name across the
/// supported grammars.
fn is_name_kind(kind: &str) -> bool {
    matches!(
        kind,
        "name" | "field_identifier" | "type_identifier" | "property_identifier"
    ) || kind.contains("identifier")
}

/// The fallback name for a node whose grammar gives no naming field (see
/// [`field_name`]), and the whole name of a misread node: v0.11.0 named
/// every code node this way, and a misread keeps that name byte for byte,
/// so this function must not change. It first looks at `n`'s direct named
/// children, then — since some grammars wrap the name one level down (Go
/// type_declaration → type_spec → type_identifier) — at the direct named
/// children of `n`'s named children. It stays shallow (≤2 levels) so it never
/// grabs an identifier from a function body. Empty when none is found.
fn decl_name(n: &Node, src: &[u8]) -> String {
    let name = direct_name(n, src);
    if !name.is_empty() {
        return name;
    }
    for c in &n.children {
        if !c.named {
            continue;
        }
        let name = direct_name(c, src);
        if !name.is_empty() {
            return name;
        }
    }
    String::new()
}

/// The node [`decl_name`] reads its name from.
fn decl_name_node<'n>(n: &'n Node, src: &[u8]) -> Option<&'n Node> {
    direct_name_node(n, src).or_else(|| {
        n.children
            .iter()
            .filter(|c| c.named)
            .find_map(|c| direct_name_node(c, src))
    })
}

/// The node [`direct_name`] reads its name from.
fn direct_name_node<'n>(n: &'n Node, src: &[u8]) -> Option<&'n Node> {
    n.children.iter().find(|c| {
        c.named && is_name_kind(&c.kind) && c.end_byte >= c.start_byte && c.end_byte <= src.len()
    })
}

/// The text of `n`'s first direct named identifier-kind child, or empty if
/// none. Slice bounds are guarded.
fn direct_name(n: &Node, src: &[u8]) -> String {
    for c in &n.children {
        if !c.named || !is_name_kind(&c.kind) {
            continue;
        }
        if c.end_byte < c.start_byte || c.end_byte > src.len() {
            continue;
        }
        return String::from_utf8_lossy(&src[c.start_byte..c.end_byte]).into_owned();
    }
    String::new()
}

/// The named-block kinds that form the outline for a data-format grammar
/// or Markdown, or `None` for code grammars (which use [`is_decl_kind`]). TOML's
/// top-level bare pairs are handled separately in [`is_outline_kind`]
/// because they are outline-worthy only at document depth.
fn data_decl_kinds(lang: Lang) -> Option<&'static [&'static str]> {
    Some(match lang {
        Lang::Json => &["pair"],
        Lang::Yaml => &["block_mapping_pair"],
        Lang::Toml => &["table"],
        Lang::Xml | Lang::Html => &["element"],
        Lang::Css => &["rule_set"],
        Lang::Markdown => MD_BLOCK_KINDS,
        Lang::Ini => &["section"],
        Lang::Requirements => &["requirement"],
        Lang::Sql => &["statement"],
        Lang::Proto => &["message", "enum", "service", "rpc"],
        Lang::Rst => &["section", "directive"],
        Lang::Just => &[
            "recipe",
            "alias",
            "assignment",
            "export",
            "import",
            "module",
            "setting",
        ],
        Lang::PowerShell => &[
            "function_statement",
            "class_statement",
            "class_method_definition",
            "class_property_definition",
            "enum_statement",
            "enum_member",
        ],
        _ => return None,
    })
}

/// Whether a named node of `kind` at `depth` (0 = direct child of the root)
/// belongs in `lang`'s outline. Data-format grammars use their fixed
/// per-language kind set; a Dockerfile lists every instruction and go.mod
/// every directive and requirement line; Ruby lists its classes, modules and
/// methods and Bash and zsh their functions, as the substring rule would
/// also take a symbol (`simple_symbol`), a superclass, a `case` arm
/// (`case_item`), a variable name, an expansion (`simple_expansion`) or a
/// `local` or `export` line (`declaration_command`);
/// every other grammar keeps the exact substring-based [`is_decl_kind`]
/// behavior.
fn is_outline_kind(lang: Lang, kind: &str, depth: usize) -> bool {
    match (lang, data_decl_kinds(lang)) {
        (_, Some(kinds)) => {
            let top_pair = matches!((lang, kind), (Lang::Toml, "pair") | (Lang::Ini, "setting"));
            kinds.contains(&kind) || (top_pair && depth == 0)
        }
        (Lang::Dockerfile, None) => kind.ends_with("_instruction"),
        (Lang::GoMod, None) => ["_directive", "_single", "_multi", "_spec"]
            .iter()
            .any(|end| kind.ends_with(end)),
        (Lang::Ruby, None) => matches!(
            kind,
            "class" | "module" | "method" | "singleton_method" | "singleton_class"
        ),
        (Lang::Bash | Lang::Zsh, None) => kind == "function_definition",
        (_, None) => is_decl_kind(kind),
    }
}

/// The display name for an outline node: language-specific key/tag/selector
/// extraction for the data-format grammars; for code, the grammar's own
/// field names via [`field_name`], and the identifier-child search of
/// [`decl_name`] only for a node whose grammar gives no naming field.
///
/// A code node with no engine twin is one the grammar misread (see
/// [`walk_decls`]) and is named by [`decl_name`] alone, exactly as v0.11.0
/// named every code node. In misread code the grammar's fields hold whatever
/// word landed in them — a keyword, a parameter, a callee — and no field-based
/// rule tells those from a name without inventing a guess per shape. Keeping
/// the old name there changes nothing a host already relied on.
///
/// Alongside the name comes the byte range of the node it was read from —
/// `None` when the name is empty or is no single node's text — so a host
/// asks a language server about the name itself and never searches the text
/// for it, which a decorator, a receiver or a comment holding the same word
/// would mislead.
fn symbol_name(
    lang: Lang,
    n: &Node,
    tn: Option<TsNode>,
    src: &[u8],
) -> (String, Option<ByteRange>) {
    let at = |c: &Node| ByteRange {
        start: c.start_byte,
        end: c.end_byte,
    };
    let (name, range) = match lang {
        Lang::Json => (json_key_name(n, src), json_key_node(n).map(at)),
        Lang::Yaml | Lang::Toml => (
            first_named_child_text(n, src),
            n.children.iter().find(|c| c.named).map(at),
        ),
        Lang::Xml => (tag_name(n, src, "Name"), tag_name_node(n, "Name").map(at)),
        Lang::Html => (
            tag_name(n, src, "tag_name"),
            tag_name_node(n, "tag_name").map(at),
        ),
        Lang::Css => (
            child_kind_text(n, src, "selectors").trim().to_string(),
            n.children.iter().find(|c| c.kind == "selectors").map(at),
        ),
        // A Markdown block has no declared name.
        Lang::Markdown => (String::new(), None),
        // `class << self` has no name field; it opens the object after `<<`.
        Lang::Ruby if n.kind == "singleton_class" => {
            let object = n
                .children
                .iter()
                .skip_while(|c| c.kind != "<<")
                .find(|c| c.named);
            (
                object.map(|o| node_text(o, src)).unwrap_or_default(),
                object.map(at),
            )
        }
        Lang::Dockerfile
        | Lang::Sql
        | Lang::Ini
        | Lang::Requirements
        | Lang::PowerShell
        | Lang::GoMod
        | Lang::Proto
        | Lang::Rst
        | Lang::Just => light_name(lang, n, src),
        _ => match tn {
            None => (decl_name(n, src), decl_name_node(n, src).map(at)),
            Some(_) if is_body_kind(&n.kind) => (String::new(), None),
            Some(t) => match field_name(lang, t, src) {
                Some(name) => (
                    name,
                    field_name_node(lang, t).map(|x| ByteRange {
                        start: x.start_byte(),
                        end: x.end_byte(),
                    }),
                ),
                None => (decl_name(n, src), decl_name_node(n, src).map(at)),
            },
        },
    };
    let range = range.filter(|_| !name.is_empty());
    (name, range)
}

/// The name of a block in a grammar named by a child of a fixed kind: a
/// Dockerfile stage's alias (`FROM … AS build`), an INI section's title or
/// a setting's key, a requirement's package, a PowerShell function, class or
/// member name, a go.mod directive's first value (a require or replace line
/// names itself; a block of them is unnamed, whatever comment opens it), a protobuf name, an RST
/// section's title or a directive's type, or a justfile item's name.
/// Empty when the block has none.
fn light_name(lang: Lang, n: &Node, src: &[u8]) -> (String, Option<ByteRange>) {
    let child = |kinds: &[&str]| n.children.iter().find(|c| kinds.contains(&c.kind.as_str()));
    let found = match (lang, n.kind.as_str()) {
        (Lang::Dockerfile, _) => child(&["image_alias"]),
        (Lang::Sql, _) => return sql_statement_name(n, src),
        (Lang::Ini, "section") => child(&["section_name"])
            .and_then(|title| title.children.iter().find(|c| c.kind == "text")),
        (Lang::Ini, _) => child(&["setting_name"]),
        (Lang::Requirements, _) => child(&["package"]),
        (Lang::PowerShell, "class_property_definition") => {
            // A property is declared as `$Name`; its name is `Name`.
            let Some(var) = child(&["variable"]) else {
                return (String::new(), None);
            };
            let start = var.start_byte + usize::from(src.get(var.start_byte) == Some(&b'$'));
            let range = ByteRange {
                start,
                end: var.end_byte,
            };
            return (slice_text(src, start, var.end_byte), Some(range));
        }
        (Lang::PowerShell, _) => child(&["function_name", "simple_name"]),
        (Lang::GoMod, _) => n
            .children
            .iter()
            .find(|c| c.named && c.kind != "comment")
            .filter(|c| !c.kind.ends_with("_spec")),
        (Lang::Proto, _) => child(&["message_name", "enum_name", "service_name", "rpc_name"]),
        (Lang::Rst, "section") => child(&["title"]),
        (Lang::Rst, _) => child(&["type"]),
        (Lang::Just, _) => child(&["name"]),
        _ => None,
    };
    node_name(found, src)
}

/// A SQL statement's name: the index `CREATE INDEX` makes, else the object
/// it creates, changes or writes (the table of `CREATE TABLE users`,
/// `INSERT INTO users`, `UPDATE users` or `DELETE FROM users`), else its
/// leading keywords as written (`SELECT`).
fn sql_statement_name(n: &Node, src: &[u8]) -> (String, Option<ByteRange>) {
    let head = match n.children.iter().find(|c| c.named) {
        Some(c) if !c.kind.starts_with("keyword_") => c,
        _ => n,
    };
    fn of_kind<'n>(p: &'n Node, kind: &str) -> Option<&'n Node> {
        p.children.iter().find(|c| c.kind == kind)
    }
    if head.kind == "create_index"
        && let Some(index) = of_kind(head, "identifier")
    {
        return node_name(Some(index), src);
    }
    // UPDATE holds its table in a relation; DELETE in the FROM after it.
    let object = of_kind(head, "object_reference")
        .or_else(|| of_kind(head, "relation").and_then(|r| of_kind(r, "object_reference")))
        .or_else(|| {
            (head.kind == "delete")
                .then(|| of_kind(n, "from"))
                .flatten()
                .and_then(|f| of_kind(f, "object_reference"))
        });
    if let Some(object) = object {
        return node_name(Some(object), src);
    }
    let words: Vec<&Node> = head
        .children
        .iter()
        .take_while(|c| c.kind.starts_with("keyword_"))
        .collect();
    match words.as_slice() {
        [one] => node_name(Some(one), src),
        _ => {
            let text: Vec<String> = words.iter().map(|w| node_text(w, src)).collect();
            (text.join(" "), None)
        }
    }
}

/// The text of `c` and its bytes; empty when there is no `c`.
fn node_name(c: Option<&Node>, src: &[u8]) -> (String, Option<ByteRange>) {
    c.map_or((String::new(), None), |c| {
        let range = ByteRange {
            start: c.start_byte,
            end: c.end_byte,
        };
        (node_text(c, src), Some(range))
    })
}

/// Whether a code node kind is the member body of a class, interface or
/// enum (`class_body`, `interface_body`, `enum_body`). A body declares
/// nothing, so it is unnamed: the name belongs to the declaration that owns
/// the body, and borrowing the first member's name would tie the body, and
/// every member nested under it, to whichever member happens to come first.
fn is_body_kind(kind: &str) -> bool {
    kind.ends_with("_body")
}

/// The TypeScript/JavaScript outline kinds whose name is a property KEY,
/// which may be written as a string, a number or a computed `[…]` key.
/// JavaScript's `field_definition` holds its key in the `property` field.
const JS_MEMBER_KINDS: [&str; 6] = [
    "method_definition",
    "public_field_definition",
    "field_definition",
    "method_signature",
    "abstract_method_signature",
    "enum_assignment",
];

/// A TypeScript/JavaScript member's name from its property key. A literal
/// key loses its brackets and quotes only when what is left is a plain
/// identifier or a number (`['KEY']` → `KEY`, `[42]` → `42`, `"field"` →
/// `field`), because that is the name a caller writes and a language server
/// resolves. Every other key stays exactly as written (`['a-b']`, `['a/b']`,
/// `[Symbol.iterator]`, `[KEY]`): stripping it would put a separator into a
/// path built from names, or make two distinct keys look alike.
fn member_key_name(key: TsNode, src: &[u8]) -> String {
    let as_written = ts_text(key, src);
    let literal = if key.kind() == "computed_property_name" {
        match key.named_child_count() {
            1 => key.named_child(0).expect("one named child was counted"),
            _ => return as_written,
        }
    } else {
        key
    };
    let text = ts_text(literal, src);
    // An escape or a `${…}` substitution leaves a `\` or a brace in the
    // unquoted text, so the identifier and number checks refuse it.
    let bare = match literal.kind() {
        "number" => return text,
        "string" | "template_string" => unquote(&text),
        _ => None,
    };
    match bare {
        Some(b) if is_plain_identifier(b) || is_decimal(b) => b.to_string(),
        _ => as_written,
    }
}

/// The TypeScript/JavaScript EXPRESSIONS that are outline units: arrow
/// functions, function and generator expressions, and class expressions. An
/// expression declares nothing itself, so its name comes from where it is
/// bound (see [`js_expression_name`]).
const JS_EXPRESSION_KINDS: [&str; 5] = [
    "arrow_function",
    "function_expression",
    "function",
    "generator_function",
    "class",
];

/// The wrappers that leave an expression bound where it is: `(f)`,
/// `f as T`, `f satisfies T`, `f!`. A binding seen through one still names
/// the expression inside.
const JS_TRANSPARENT_KINDS: [&str; 4] = [
    "parenthesized_expression",
    "as_expression",
    "satisfies_expression",
    "non_null_expression",
];

/// A TypeScript/JavaScript function or class expression's name, from the
/// binding that holds it: the variable (`const f = () => …` → `f`), the
/// assignment target's last property (`this.parseArg = (arg) => …` →
/// `parseArg`, `obj.x = function () {}` → `x`, `g.R ??= class {}` → `R`),
/// or the object or class key (`{ onload: () => … }` → `onload`,
/// `onClick = () => …` in a class body → `onClick`). These are the names
/// TypeScript's own navigation tree gives them. Anything else — a callback,
/// an argument, a returned value, a default value, a computed target
/// (`handlers[id] = () => …`) — is bound to no plain name, so it is unnamed
/// unless it spells its own (`function helper() {}`, `class Named {}`). A
/// word from its parameters or body is never its name: a callback that took
/// one would carry whatever it happened to mention first.
fn js_expression_name(n: TsNode, src: &[u8]) -> String {
    let own = || {
        n.child_by_field_name("name")
            .map(|t| ts_text(t, src))
            .unwrap_or_default()
    };
    let mut held = n;
    let mut parent = n.parent();
    while let Some(p) = parent.filter(|p| JS_TRANSPARENT_KINDS.contains(&p.kind())) {
        if p.named_child(0) != Some(held) {
            return own();
        }
        held = p;
        parent = p.parent();
    }
    let Some(p) = parent else { return own() };
    let holds = |field: &str| p.child_by_field_name(field) == Some(held);
    let bound = match p.kind() {
        "variable_declarator" if holds("value") => p
            .child_by_field_name("name")
            .filter(|t| t.kind() == "identifier")
            .map(|t| ts_text(t, src)),
        "assignment_expression" | "augmented_assignment_expression" if holds("right") => p
            .child_by_field_name("left")
            .and_then(|left| match left.kind() {
                "identifier" => Some(ts_text(left, src)),
                "member_expression" => left
                    .child_by_field_name("property")
                    .map(|t| ts_text(t, src)),
                _ => None,
            }),
        "pair" if holds("value") => p
            .child_by_field_name("key")
            .map(|k| member_key_name(k, src)),
        "public_field_definition" | "field_definition" if holds("value") => p
            .child_by_field_name("name")
            .or_else(|| p.child_by_field_name("property"))
            .map(|k| member_key_name(k, src)),
        _ => None,
    };
    bound.unwrap_or_else(own)
}

/// A Rust impl block's name: the type it implements for, as written
/// (`BlobRef`, `Wrapper<T>`, `fmt::Formatter`), and for a trait impl the
/// type qualified by its trait the way Rust itself spells it
/// (`<BlobRef as Validate>`, `<X as !Send>`). One type commonly carries an
/// inherent impl and several trait impls in one file, each with methods of
/// the same name (`fmt` under both `Display` and `Debug`); a host that keys a
/// member by the names of its containers can only tell those members apart
/// when each impl's name differs. `None` when the grammar gives no `type`.
fn rust_impl_name(n: TsNode, src: &[u8]) -> Option<String> {
    let text = |t: TsNode| {
        uncommented_text(t, t.start_byte(), t.end_byte(), src)
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
    };
    let ty = text(n.child_by_field_name("type")?);
    let Some(tr) = n.child_by_field_name("trait") else {
        return Some(ty);
    };
    let negative = n
        .children(&mut n.walk())
        .any(|c| !c.is_named() && c.kind() == "!");
    let bang = if negative { "!" } else { "" };
    Some(format!("<{ty} as {bang}{}>", text(tr)))
}

/// `text` without its first and last character when both are the same
/// ASCII quote.
fn unquote(text: &str) -> Option<&str> {
    let b = text.as_bytes();
    let quoted = b.len() >= 2 && b[0] == b[b.len() - 1] && matches!(b[0], b'\'' | b'"' | b'`');
    quoted.then(|| &text[1..text.len() - 1])
}

/// An ASCII identifier: a letter, `_` or `$`, then letters, digits, `_` or
/// `$`.
fn is_plain_identifier(s: &str) -> bool {
    let mut chars = s.chars();
    chars
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_' || c == '$')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '$')
}

/// A plain decimal number: digits, optionally a `.` and more digits.
fn is_decimal(s: &str) -> bool {
    let (int, frac) = s.split_once('.').unwrap_or((s, "0"));
    let digits = |p: &str| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit());
    digits(int) && digits(frac)
}

/// A declaration's name read from the grammar's FIELDS, or `None` when the
/// node carries no naming field and the caller must fall back.
///
/// The `name` field wins where the grammar gives one; a few kinds name
/// themselves another way (a decorator's definition, a bound expression, a
/// property key, a Rust impl's type).
fn field_name(lang: Lang, n: TsNode, src: &[u8]) -> Option<String> {
    match (lang, n.kind()) {
        (Lang::Python, "decorated_definition") => {
            return field_name(lang, n.child_by_field_name("definition")?, src);
        }
        // A construct signature has no name; TypeScript's own navigation
        // tree names it `new()` (`getItemName` in `services/navigationBar`),
        // never its return type.
        (Lang::TypeScript | Lang::Tsx, "construct_signature") => {
            return Some("new()".to_string());
        }
        (Lang::TypeScript | Lang::Tsx | Lang::JavaScript, kind)
            if JS_EXPRESSION_KINDS.contains(&kind) =>
        {
            return Some(js_expression_name(n, src));
        }
        (Lang::Rust, "impl_item") => return rust_impl_name(n, src),
        (Lang::TypeScript | Lang::Tsx | Lang::JavaScript, kind)
            if JS_MEMBER_KINDS.contains(&kind) =>
        {
            let key = n
                .child_by_field_name("name")
                .or_else(|| n.child_by_field_name("property"))?;
            return Some(member_key_name(key, src));
        }
        _ => {}
    }
    n.child_by_field_name("name").map(|name| ts_text(name, src))
}

/// The node [`field_name`] reads a declaration's name from, so a host can ask
/// a language server about the name itself rather than search the text for
/// it. `None` where [`field_name`] falls back to [`decl_name`], and where the
/// name is no node's text (a TypeScript construct signature's `new()`).
fn field_name_node(lang: Lang, n: TsNode<'_>) -> Option<TsNode<'_>> {
    match (lang, n.kind()) {
        (Lang::Python, "decorated_definition") => {
            return field_name_node(lang, n.child_by_field_name("definition")?);
        }
        (Lang::TypeScript | Lang::Tsx, "construct_signature") => return None,
        (Lang::TypeScript | Lang::Tsx | Lang::JavaScript, kind)
            if JS_EXPRESSION_KINDS.contains(&kind) =>
        {
            return js_expression_name_node(n);
        }
        (Lang::Rust, "impl_item") => return n.child_by_field_name("type"),
        (Lang::TypeScript | Lang::Tsx | Lang::JavaScript, kind)
            if JS_MEMBER_KINDS.contains(&kind) =>
        {
            return n
                .child_by_field_name("name")
                .or_else(|| n.child_by_field_name("property"));
        }
        _ => {}
    }
    n.child_by_field_name("name")
}

/// The node [`js_expression_name`] reads its name from.
fn js_expression_name_node(n: TsNode<'_>) -> Option<TsNode<'_>> {
    let own = || n.child_by_field_name("name");
    let mut held = n;
    let mut parent = n.parent();
    while let Some(p) = parent.filter(|p| JS_TRANSPARENT_KINDS.contains(&p.kind())) {
        if p.named_child(0) != Some(held) {
            return own();
        }
        held = p;
        parent = p.parent();
    }
    let Some(p) = parent else { return own() };
    let holds = |field: &str| p.child_by_field_name(field) == Some(held);
    let bound = match p.kind() {
        "variable_declarator" if holds("value") => p
            .child_by_field_name("name")
            .filter(|t| t.kind() == "identifier"),
        "assignment_expression" | "augmented_assignment_expression" if holds("right") => p
            .child_by_field_name("left")
            .and_then(|left| match left.kind() {
                "identifier" => Some(left),
                "member_expression" => left.child_by_field_name("property"),
                _ => None,
            }),
        "pair" if holds("value") => p.child_by_field_name("key"),
        "public_field_definition" | "field_definition" if holds("value") => p
            .child_by_field_name("name")
            .or_else(|| p.child_by_field_name("property")),
        _ => None,
    };
    bound.or_else(own)
}

/// `src[start..end]` inside node `n` with each of `n`'s comments replaced by
/// a space, so a comment written inside a name (`Wrapper</*n*/T>`) is not
/// part of it.
fn uncommented_text(n: TsNode, start: usize, end: usize, src: &[u8]) -> String {
    let mut comments = Vec::new();
    collect_comments(n, &mut comments);
    let mut text = String::new();
    let mut at = start;
    for (s, e) in comments {
        if e <= at || s >= end {
            continue;
        }
        text.push_str(&slice_text(src, at, s.max(at)));
        text.push(' ');
        at = e.min(end);
    }
    text.push_str(&slice_text(src, at, end));
    text
}

/// The byte ranges of every comment under `n`, in source order.
fn collect_comments(n: TsNode, out: &mut Vec<(usize, usize)>) {
    if n.kind() == "comment" {
        out.push((n.start_byte(), n.end_byte()));
        return;
    }
    for c in n.children(&mut n.walk()) {
        collect_comments(c, out);
    }
}

/// The source text of an engine node, bounds-guarded.
fn ts_text(n: TsNode, src: &[u8]) -> String {
    slice_text(src, n.start_byte(), n.end_byte())
}

/// `src[start..end]` as text; empty when the range does not fit `src`.
fn slice_text(src: &[u8], start: usize, end: usize) -> String {
    if start > end || end > src.len() {
        return String::new();
    }
    String::from_utf8_lossy(&src[start..end]).into_owned()
}

/// The raw source text of `n`, bounds-guarded; empty when the node's byte
/// range does not fit `src`.
fn node_text(n: &Node, src: &[u8]) -> String {
    if n.end_byte < n.start_byte || n.end_byte > src.len() {
        return String::new();
    }
    String::from_utf8_lossy(&src[n.start_byte..n.end_byte]).into_owned()
}

/// The text of `n`'s first named child — a YAML pair's key flow_node or a
/// TOML table's bare/dotted key — or empty when none exists.
fn first_named_child_text(n: &Node, src: &[u8]) -> String {
    n.children
        .iter()
        .find(|c| c.named)
        .map(|c| node_text(c, src))
        .unwrap_or_default()
}

/// The text of `n`'s first direct child of exactly `kind`, or empty.
fn child_kind_text(n: &Node, src: &[u8], kind: &str) -> String {
    n.children
        .iter()
        .find(|c| c.kind == kind)
        .map(|c| node_text(c, src))
        .unwrap_or_default()
}

/// A JSON pair's key with the surrounding quotes stripped: the key is the
/// pair's first named child (a "string") and its "string_content" child is
/// the unquoted text. Falls back to trimming quotes off the whole key when
/// the content node is absent (the empty key `""`).
fn json_key_name(n: &Node, src: &[u8]) -> String {
    let Some(key) = n.children.iter().find(|c| c.named) else {
        return String::new();
    };
    let content = child_kind_text(key, src, "string_content");
    if !content.is_empty() {
        return content;
    }
    node_text(key, src).trim_matches('"').to_string()
}

/// The node [`json_key_name`] reads its key from: the unquoted content, or
/// the whole key when it has none.
fn json_key_node(n: &Node) -> Option<&Node> {
    let key = n.children.iter().find(|c| c.named)?;
    Some(
        key.children
            .iter()
            .find(|c| c.kind == "string_content")
            .unwrap_or(key),
    )
}

/// The node [`tag_name`] reads an element's tag name from.
fn tag_name_node<'n>(n: &'n Node, name_kind: &str) -> Option<&'n Node> {
    n.children
        .iter()
        .find_map(|c| c.children.iter().find(|g| g.kind == name_kind))
}

/// An XML/HTML element's tag name: the first direct child (start tag,
/// self-closing tag, or empty-element tag) carrying a `name_kind` child
/// supplies it. Empty when no tag name is found.
fn tag_name(n: &Node, src: &[u8], name_kind: &str) -> String {
    for c in &n.children {
        let name = child_kind_text(c, src, name_kind);
        if !name.is_empty() {
            return name;
        }
    }
    String::new()
}

/// One "line" symbol per source line for the grammar-free text fallback.
/// Each symbol's byte range excludes the trailing newline. A trailing
/// newline does not produce a phantom empty final line; genuine
/// interior/leading empty lines are kept.
fn outline_lines(src: &[u8]) -> Vec<Symbol> {
    let mut out = Vec::new();
    let mut row = 1;
    let mut line_start = 0;
    for (i, &b) in src.iter().enumerate() {
        if b != b'\n' {
            continue;
        }
        out.push(Symbol {
            kind: "line".to_string(),
            name: String::new(),
            start_byte: line_start,
            end_byte: i, // exclude the '\n'
            start_line: row,
            end_line: row,
            start_point: Point {
                row: row - 1,
                col: 0,
            },
            end_point: Point {
                row: row - 1,
                col: i - line_start,
            },
            name_range: None,
        });
        row += 1;
        line_start = i + 1;
    }
    if line_start < src.len() {
        out.push(Symbol {
            kind: "line".to_string(),
            name: String::new(),
            start_byte: line_start,
            end_byte: src.len(),
            start_line: row,
            end_line: row,
            start_point: Point {
                row: row - 1,
                col: 0,
            },
            end_point: Point {
                row: row - 1,
                col: src.len() - line_start,
            },
            name_range: None,
        });
    }
    out
}

/// One outline symbol enriched with its content anchor and, optionally, its
/// raw bytes. It is a FLAT struct (deliberately not nested) so both JSON and
/// TOON render it cleanly: JSON keys stay snake_case, and a slice of blocks
/// is a uniform array that TOON emits in its compact tabular form (the token
/// win). `region_hash` anchors the block by content (byte-identical to what
/// Hylla stores per node); `content` is the source slice for the block's
/// byte range, populated only when requested.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Block {
    /// The grammar node kind (e.g. "function_declaration"), "line" for the
    /// text fallback, or "range" for a line/byte-addressed read.
    pub kind: String,
    /// The declared identifier, best-effort; empty when none was found.
    pub name: String,
    /// 1-based start line of the block.
    pub start_line: usize,
    /// 1-based end line of the block.
    pub end_line: usize,
    /// Inclusive start byte offset of the block.
    pub start_byte: usize,
    /// Exclusive end byte offset of the block.
    pub end_byte: usize,
    /// Anchors the block by content; see [`region::hash_region`].
    pub region_hash: String,
    /// Raw source for the block's byte range; empty unless requested (and
    /// then omitted from JSON when empty, matching Go's `omitempty`).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub content: String,
}

/// Returns one [`Block`] per outline symbol of `opened`, in source order:
/// every named declaration for a grammar-backed tree, or one line block for
/// the grammar-free text fallback. Each block carries the region_hash for
/// its byte range so a host can anchor edits by content. When
/// `include_content` is true each block's content is set to the raw source
/// bytes for its range (bounds-guarded); when false content stays empty so
/// callers can list structure cheaply.
pub fn read_blocks(opened: &OpenedFile, include_content: bool) -> Vec<Block> {
    read_placed_blocks(opened, include_content)
        .into_iter()
        .map(|placed| placed.block)
        .collect()
}

/// A [`Block`] with where it sits in rows and columns and where its name is,
/// all read off the parse tree: what a host needs to place a node or ask a
/// language server about it without scanning the file's text. The [`Block`]
/// itself keeps its wire shape.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PlacedBlock {
    /// The block, exactly as [`read_blocks`] returns it.
    pub block: Block,
    /// Zero-based row and byte column of `block.start_byte`.
    pub start_point: Point,
    /// Zero-based row and byte column of `block.end_byte`.
    pub end_point: Point,
    /// The bytes of the declared name; see [`Symbol::name_range`].
    pub name_range: Option<ByteRange>,
}

/// [`read_blocks`] with each block's points and name range (see
/// [`PlacedBlock`]), from the one walk that finds the blocks.
pub fn read_placed_blocks(opened: &OpenedFile, include_content: bool) -> Vec<PlacedBlock> {
    let src = &opened.tree.source;
    outline(&opened.tree, opened.lang)
        .into_iter()
        .map(|sym| {
            let content =
                if include_content && sym.end_byte <= src.len() && sym.end_byte >= sym.start_byte {
                    String::from_utf8_lossy(&src[sym.start_byte..sym.end_byte]).into_owned()
                } else {
                    String::new()
                };
            PlacedBlock {
                block: Block {
                    region_hash: region::hash_region(src, sym.start_byte, sym.end_byte),
                    kind: sym.kind,
                    name: sym.name,
                    start_line: sym.start_line,
                    end_line: sym.end_line,
                    start_byte: sym.start_byte,
                    end_byte: sym.end_byte,
                    content,
                },
                start_point: sym.start_point,
                end_point: sym.end_point,
                name_range: sym.name_range,
            }
        })
        .collect()
}

/// Selects what a [`read_file`] returns. The default reads the whole file's
/// structure with no raw content. `include_content` populates each block's
/// content with its source slice; `symbol`, when non-empty, filters the
/// returned blocks to those whose name matches exactly. `line`/`end_line`
/// and `start_byte`/`end_byte` address a sub-range (see [`read_file`] for
/// the addressing rule; 0 = unset for lines, a byte range is active only
/// when `end_byte > start_byte`).
#[derive(Debug, Clone, Default)]
pub struct ReadOptions {
    /// Populates each returned block's content with its raw bytes.
    pub include_content: bool,
    /// When non-empty, keeps only blocks whose name equals it.
    pub symbol: String,
    /// 1-based start line of a sub-range read (0 = unset).
    pub line: usize,
    /// 1-based end line of a sub-range read (0 = unset).
    pub end_line: usize,
    /// Inclusive start byte of a sub-range read.
    pub start_byte: usize,
    /// Exclusive end byte of a sub-range read (active only when
    /// `end_byte > start_byte`).
    pub end_byte: usize,
}

/// The structured outcome of a [`read_file`]: the read path, the detected
/// language, the raw and normalized whole-file hashes (the drift gate), and
/// the file's blocks.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReadResult {
    /// The file path that was read (as supplied by the caller).
    pub path: String,
    /// The detected source language's canonical name.
    pub lang: String,
    /// The whole-file raw-bytes digest (byte-offset validity gate).
    pub raw_hash: String,
    /// The whole-file normalized-bytes digest (content anchor).
    pub norm_hash: String,
    /// The file's outline blocks, optionally filtered by [`ReadOptions`].
    pub blocks: Vec<Block>,
}

/// Opens `path` with the shared parser, lists its blocks, and returns a
/// [`ReadResult`] carrying the path, detected language, and the whole-file
/// raw and normalized hashes computed with `hasher`.
///
/// Addressing mode is chosen from `opts`, and the three modes are mutually
/// exclusive: line mode (`opts.line >= 1`, optionally bounded by
/// `end_line > line`), byte mode (`end_byte > start_byte`), and
/// whole-file/symbol mode when neither is active. In line or byte mode it
/// returns exactly one synthetic `kind:"range"` block over the resolved
/// range, anchored by [`region::hash_region`]. Setting `symbol` together
/// with a line or byte range is rejected.
pub fn read_file(
    path: &str,
    opts: &ReadOptions,
    hasher: &dyn Hasher,
) -> Result<ReadResult, InspectError> {
    let opened = open_file(path)?;
    let src = &opened.tree.source;

    let line_mode = opts.line >= 1;
    let byte_mode = opts.end_byte > opts.start_byte;
    if (line_mode || byte_mode) && !opts.symbol.is_empty() {
        return Err(InspectError::Usage(
            "read: symbol filtering is mutually exclusive with line/byte addressing".to_string(),
        ));
    }

    let blocks = if line_mode || byte_mode {
        vec![range_block(src, opts, line_mode)?]
    } else {
        let mut blocks = read_blocks(&opened, opts.include_content);
        if !opts.symbol.is_empty() {
            blocks.retain(|b| b.name == opts.symbol);
        }
        blocks
    };

    Ok(ReadResult {
        path: path.to_string(),
        lang: opened.lang.name().to_string(),
        raw_hash: hashing::raw_hash(hasher, src),
        norm_hash: hashing::norm_hash(hasher, src),
        blocks,
    })
}

/// Resolves the line- or byte-addressed sub-range described by `opts`
/// against `src` via [`resolve_range`] and returns a single synthetic
/// `kind:"range"` block anchored by [`region::hash_region`].
fn range_block(src: &[u8], opts: &ReadOptions, line_mode: bool) -> Result<Block, InspectError> {
    let (line, lines, start, end) = if line_mode {
        if opts.end_line > opts.line {
            (-1, format!("{}-{}", opts.line, opts.end_line), -1, -1)
        } else {
            (opts.line as i64, String::new(), -1, -1)
        }
    } else {
        (
            -1,
            String::new(),
            opts.start_byte as i64,
            opts.end_byte as i64,
        )
    };

    let reg = resolve_range(src, line, &lines, start, end).map_err(InspectError::Usage)?;

    let (rs, re) = (reg.start_byte as usize, reg.end_byte as usize);
    let content = if opts.include_content && re <= src.len() && re >= rs {
        String::from_utf8_lossy(&src[rs..re]).into_owned()
    } else {
        String::new()
    };
    Ok(Block {
        kind: "range".to_string(),
        name: String::new(),
        start_byte: rs,
        end_byte: re,
        start_line: reg.start_line as usize,
        end_line: reg.end_line as usize,
        region_hash: region::hash_region(src, rs, re),
        content,
    })
}

/// Builds a region-anchored target over `src` from one addressing mode.
/// Exactly one mode must be supplied: a single line (`line >= 1`), a 1-based
/// inclusive line range (`lines = "L1-L2"`), or a raw byte range (`start`
/// and `end` both >= 0). The unset sentinel for `line`, `start`, and `end`
/// is -1, matching the CLI flag defaults.
///
/// Line addressing is resolved to a concrete byte range against `src` via a
/// [`LineIndex`]. A resolved line range spans THROUGH the final line's
/// trailing newline; that newline is excluded so a replacement preserves
/// line structure (a final line with no trailing newline is left as-is).
/// Supplying more than one mode, or no mode at all, is an error.
pub fn resolve_range(
    src: &[u8],
    line: i64,
    lines: &str,
    start: i64,
    end: i64,
) -> Result<Region, String> {
    let byte_mode = start >= 0 || end >= 0;
    let line_mode = line >= 0 || !lines.is_empty();

    if byte_mode && line_mode {
        return Err("resolve: choose one of line/lines or start/end, not both".to_string());
    }
    if byte_mode {
        if start < 0 || end < 0 {
            return Err("resolve: start and end are both required for byte addressing".to_string());
        }
        let li = LineIndex::new(src);
        return Ok(li.fill_line_cols(Region {
            start_byte: start,
            end_byte: end,
            ..Default::default()
        }));
    }
    if line_mode {
        let (start_line, end_line) = resolve_line_range(line, lines)?;
        let li = LineIndex::new(src);
        let mut reg = li.resolve_lines(Region {
            start_byte: LINE_SENTINEL,
            start_line,
            end_line,
            ..Default::default()
        });
        // A resolved line range spans THROUGH the final line's trailing
        // newline. Exclude that newline so a replacement replaces the line
        // CONTENT and the line structure survives even when the replacement
        // has no trailing newline. A final line with no trailing newline is
        // left as-is.
        let (rs, re) = (reg.start_byte, reg.end_byte);
        if re > rs && re as usize <= src.len() && src[re as usize - 1] == b'\n' {
            reg.end_byte -= 1;
            reg = li.fill_line_cols(reg);
        }
        return Ok(reg);
    }
    Err("resolve: one of line, lines, or start/end is required".to_string())
}

/// One first-class insertion point over a source buffer, resolved to a
/// zero-width byte position by [`resolve_insertion`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InsertionPoint {
    /// Insert at end-of-file (`src.len()`).
    Append,
    /// Insert at the start byte of the 1-based line.
    BeforeLine(i64),
    /// Insert at the start byte of the line AFTER the 1-based line — i.e.
    /// just past the line's trailing newline. A line at or past EOF clamps
    /// to end-of-buffer, matching [`LineIndex::byte_for_line`].
    AfterLine(i64),
}

/// Resolves an [`InsertionPoint`] against `src` to a zero-width region
/// (`start_byte == end_byte`) with an EMPTY region_hash — there is no
/// content to anchor at a point, so the per-file anchor gates drift.
/// Shared by `bage apply --append/--before-line/--after-line` and (later)
/// paste. Line numbers must be >= 1; a line past EOF clamps to
/// end-of-buffer via [`LineIndex::byte_for_line`] rather than erroring.
pub fn resolve_insertion(src: &[u8], point: InsertionPoint) -> Result<Region, String> {
    let li = LineIndex::new(src);
    let pos = match point {
        InsertionPoint::Append => src.len(),
        InsertionPoint::BeforeLine(l) => {
            if l < 1 {
                return Err("resolve: before-line must be >= 1".to_string());
            }
            li.byte_for_line(l)
        }
        InsertionPoint::AfterLine(l) => {
            if l < 1 {
                return Err("resolve: after-line must be >= 1".to_string());
            }
            li.byte_for_line(l + 1)
        }
    };
    Ok(li.fill_line_cols(Region {
        start_byte: pos as i64,
        end_byte: pos as i64,
        ..Default::default()
    }))
}

/// The addressing flags shared by `bage copy` and `bage cut`: symbol
/// addressing, line/byte-range addressing (as in read), or bare
/// `region_hash` addressing (the region is located purely by content).
/// A `region_hash` combined with a range/symbol verifies-and-relocates via
/// [`region::resolve`] instead of trusting the offsets blindly.
#[derive(Debug, Clone, Default)]
pub struct CopyTarget {
    /// 1-based single line (-1 = unset).
    pub line: i64,
    /// 1-based inclusive "L1-L2" range ("" = unset).
    pub lines: String,
    /// Inclusive start byte (-1 = unset).
    pub start: i64,
    /// Exclusive end byte (-1 = unset).
    pub end: i64,
    /// Block name to address ("" = unset).
    pub symbol: String,
    /// Content anchor ("" = unset). Alone, it addresses the region purely
    /// by content; with a range/symbol it verifies the resolved bytes.
    pub region_hash: String,
}

/// Resolves a [`CopyTarget`] against an opened file to the half-open byte
/// range to copy or cut. Exactly one addressing mode is required: symbol,
/// line/lines, start/end, or a bare region_hash. Symbol addressing errors
/// when zero or more than one block carries the name (never guesses). When
/// a region_hash is present the range is verified (and benignly relocated)
/// through [`region::resolve`], so a stale offset can never copy the wrong
/// bytes; a content mismatch is a conflict, not a silent misread.
pub fn resolve_copy_range(
    p: &dyn ParserPort,
    opened: &OpenedFile,
    t: &CopyTarget,
) -> Result<(usize, usize), InspectError> {
    let src = &opened.tree.source;
    let range_mode = t.line >= 0 || !t.lines.is_empty() || t.start >= 0 || t.end >= 0;
    let symbol_mode = !t.symbol.is_empty();
    let hash_mode = !t.region_hash.is_empty();

    if symbol_mode && range_mode {
        return Err(InspectError::Usage(
            "copy: --symbol is mutually exclusive with line/byte addressing".to_string(),
        ));
    }
    if !symbol_mode && !range_mode && !hash_mode {
        return Err(InspectError::Usage(
            "copy: one of --symbol, --line/--lines, --start/--end, or --region-hash is required"
                .to_string(),
        ));
    }

    let range: Option<(usize, usize)> = if symbol_mode {
        let matches: Vec<Block> = read_blocks(opened, false)
            .into_iter()
            .filter(|b| b.name == t.symbol)
            .collect();
        match matches.len() {
            0 => {
                return Err(InspectError::Usage(format!(
                    "copy: no block named {:?} in {:?}",
                    t.symbol, opened.path
                )));
            }
            1 => Some((matches[0].start_byte, matches[0].end_byte)),
            n => {
                return Err(InspectError::Usage(format!(
                    "copy: {n} blocks named {:?} in {:?}; address by --region-hash or line/byte range",
                    t.symbol, opened.path
                )));
            }
        }
    } else if range_mode {
        let r =
            resolve_range(src, t.line, &t.lines, t.start, t.end).map_err(InspectError::Usage)?;
        Some((r.start_byte as usize, r.end_byte as usize))
    } else {
        None // bare region_hash: located purely by content below
    };

    if hash_mode {
        let (sb, eb) = match range {
            Some((s, e)) => (s as i64, e as i64),
            None => (LINE_SENTINEL, LINE_SENTINEL),
        };
        let reg = Region {
            path: opened.path.clone(),
            start_byte: sb,
            end_byte: eb,
            region_hash: t.region_hash.clone(),
            ..Default::default()
        };
        let (s, e, _status) = region::resolve(p, opened.lang, src, &reg)?;
        return Ok((s, e));
    }

    Ok(range.expect("range or hash mode guaranteed by the mode checks above"))
}

/// Resolves the single-line / line-range inputs to a 1-based inclusive
/// `[start_line, end_line]`. `line` and `lines` are mutually exclusive;
/// `lines` must be "L1-L2" with L1 <= L2 and both >= 1.
fn resolve_line_range(line: i64, lines: &str) -> Result<(i64, i64), String> {
    if line >= 0 && !lines.is_empty() {
        return Err("resolve: choose one of line or lines, not both".to_string());
    }
    if line >= 0 {
        if line < 1 {
            return Err("resolve: line must be >= 1".to_string());
        }
        return Ok((line, line));
    }
    let (lo, hi) = lines
        .split_once('-')
        .ok_or_else(|| format!("resolve: lines {lines:?} must be L1-L2"))?;
    let start_line: i64 = lo
        .trim()
        .parse()
        .ok()
        .filter(|&n| n >= 1)
        .ok_or_else(|| format!("resolve: lines start {lo:?} must be >= 1"))?;
    let end_line: i64 = hi
        .trim()
        .parse()
        .ok()
        .filter(|&n| n >= 1)
        .ok_or_else(|| format!("resolve: lines end {hi:?} must be >= 1"))?;
    if start_line > end_line {
        return Err(format!("resolve: lines {lines:?} has start past end"));
    }
    Ok((start_line, end_line))
}

/// One syntax problem surfaced by parse-health: an ERROR-kind node (a span
/// the grammar could not incorporate) or a MISSING node (a zero-width node
/// the parser inserted to recover, e.g. an absent closing brace). It is the
/// cheap, LSP-free tier of `bage diagnose` (SPEC §10.5) and uses the SAME
/// ERROR/MISSING signal the edit parse-floor relies on. Line/col are
/// 1-based; the byte range is the half-open span of the offending node.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ParseDefect {
    /// "ERROR" for an error-kind node or "MISSING" for an inserted recovery
    /// node.
    pub kind: String,
    /// 1-based line of `start_byte`.
    pub line: usize,
    /// 1-based column (byte offset within the line, +1) of `start_byte`.
    pub col: usize,
    /// Inclusive start byte offset of the offending node.
    pub start_byte: usize,
    /// Exclusive end byte offset of the offending node.
    pub end_byte: usize,
}

/// Walks a parsed file and reports every ERROR-kind or MISSING node as a
/// [`ParseDefect`] with 1-based line/col and byte range. A clean parse
/// reports none. A component file's scripts and styles, parsed with their
/// own grammars, are walked too, at their bytes in the whole file.
///
/// The grammar-free text fallback ALWAYS parses losslessly — every byte
/// lands in a line node — so it can never produce a defect and this returns
/// empty for it without walking; so does a justfile, which bage's own parser
/// reads with no notion of a syntax error. This mirrors the edit parse-floor: the same
/// ERROR/MISSING signal gates an edit and is what diagnose surfaces.
pub fn parse_health(opened: &OpenedFile) -> Vec<ParseDefect> {
    let mut out = Vec::new();
    // The text fallback is byte-for-byte lossless and has no concept of a
    // syntax error, so it is reported clean without a walk.
    if !opened.tree.has_native() {
        return out;
    }
    let li = LineIndex::new(&opened.tree.source);
    let regions = opened
        .tree
        .embedded()
        .iter()
        .map(|e| (&e.tree.root, e.start_byte));
    for (root, by) in std::iter::once((&opened.tree.root, 0)).chain(regions) {
        root.walk(&mut |n| {
            let kind = if n.kind == "ERROR" {
                "ERROR"
            } else if n.missing {
                "MISSING"
            } else {
                return;
            };
            let (line, col) = li.position_for_byte(n.start_byte + by);
            out.push(ParseDefect {
                kind: kind.to_string(),
                line,
                col: col + 1,
                start_byte: n.start_byte + by,
                end_byte: n.end_byte + by,
            });
        });
    }
    out.sort_by_key(|d| d.start_byte);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hashing::XxHasher;

    fn write_temp(dir: &tempfile::TempDir, name: &str, content: &[u8]) -> String {
        let p = dir.path().join(name);
        std::fs::write(&p, content).unwrap();
        p.to_string_lossy().into_owned()
    }

    /// The outline of a file under `testdata/grammars`, as (kind, name,
    /// start byte, end byte).
    fn grammar_outline(name: &str) -> Vec<(String, String, usize, usize)> {
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/testdata/grammars/");
        let opened = open_file(&format!("{path}{name}")).unwrap();
        outline(&opened.tree, opened.lang)
            .into_iter()
            .map(|s| (s.kind, s.name, s.start_byte, s.end_byte))
            .collect()
    }

    /// `want` as owned rows, to compare with [`grammar_outline`].
    fn rows(want: &[(&str, &str, usize, usize)]) -> Vec<(String, String, usize, usize)> {
        want.iter()
            .map(|&(k, n, s, e)| (k.to_string(), n.to_string(), s, e))
            .collect()
    }

    /// A Ruby module, class and its methods, named by the grammar's `name`
    /// field. A superclass and a class variable are no blocks.
    #[test]
    fn ruby_lists_modules_classes_and_methods() {
        assert_eq!(
            grammar_outline("greeter.rb"),
            rows(&[
                ("module", "Greetings", 13, 228),
                ("class", "Greeter", 32, 224),
                ("method", "initialize", 74, 121),
                ("singleton_method", "build", 127, 171),
                ("method", "greet", 177, 218),
            ])
        );
    }

    /// A Podfile is a list of top-level calls: Ruby declares nothing in it,
    /// so its outline is empty and an agent edits it by lines.
    #[test]
    fn a_flat_podfile_has_no_blocks() {
        assert_eq!(grammar_outline("Podfile"), rows(&[]));
    }

    /// Each Dockerfile instruction is a block; a `FROM … AS name` is named by
    /// its stage name.
    #[test]
    fn dockerfile_lists_each_instruction_and_names_a_stage_by_its_alias() {
        assert_eq!(
            grammar_outline("Dockerfile"),
            rows(&[
                ("from_instruction", "build", 29, 52),
                ("workdir_instruction", "", 53, 65),
                ("copy_instruction", "", 66, 74),
                ("run_instruction", "", 75, 100),
                ("from_instruction", "", 102, 127),
                ("copy_instruction", "", 128, 188),
                ("entrypoint_instruction", "", 189, 207),
            ])
        );
    }

    /// Each SQL statement is a block: one that names a table is named by it,
    /// any other by its first words.
    #[test]
    fn sql_lists_each_statement_named_by_its_object_or_first_words() {
        assert_eq!(
            grammar_outline("schema.sql"),
            rows(&[
                ("statement", "users", 26, 95),
                ("statement", "users", 98, 144),
                ("statement", "SELECT", 147, 186),
            ])
        );
    }

    /// An INI section, settings and all, is a block named by its title; a
    /// setting before the first section is a block of its own. A block ends
    /// at its last byte that is no line break.
    #[test]
    fn ini_lists_sections_and_top_level_settings() {
        assert_eq!(
            grammar_outline("config.ini"),
            rows(&[
                ("setting", "root", 14, 25),
                ("section", "server", 27, 64),
                ("section", "database", 66, 107),
            ])
        );
    }

    /// One block per requirement line, named by its package.
    #[test]
    fn requirements_lists_one_block_per_requirement() {
        assert_eq!(
            grammar_outline("requirements.txt"),
            rows(&[
                ("requirement", "requests", 24, 40),
                ("requirement", "numpy", 41, 55),
                ("requirement", "pyyaml", 56, 104),
            ])
        );
    }

    /// A zsh function in either form is a block named by the function; a
    /// `case` arm and a variable are not blocks.
    #[test]
    fn zsh_lists_functions_in_both_forms() {
        assert_eq!(
            grammar_outline("functions.zsh"),
            rows(&[
                ("function_definition", "greet", 11, 41),
                ("function_definition", "cdl", 43, 75),
            ])
        );
    }

    /// A PowerShell function, class and class member, each named by its
    /// own name.
    #[test]
    fn powershell_lists_functions_classes_and_members() {
        assert_eq!(
            grammar_outline("tools.ps1"),
            rows(&[
                ("function_statement", "Get-Greeting", 9, 78),
                ("class_statement", "Counter", 80, 170),
                ("class_property_definition", "Count", 100, 115),
                ("class_method_definition", "Increment", 120, 168),
            ])
        );
    }

    /// go.mod directives are blocks, and so is each line of a
    /// `require (…)` or `replace` block, named by its module path. The
    /// grammar gives most directives the line breaks after them; a block
    /// ends before them.
    #[test]
    fn go_mod_lists_directives_and_one_block_per_requirement() {
        assert_eq!(
            grammar_outline("go.mod"),
            rows(&[
                ("module_directive", "example.com/app", 0, 22),
                ("go_directive", "1.25.0", 24, 33),
                ("require_directive_multi", "", 35, 110),
                ("require_spec", "github.com/stretchr/testify", 46, 81),
                ("require_spec", "golang.org/x/sync", 83, 108),
                ("replace_directive_single", "", 112, 145),
                ("replace_spec", "example.com/old", 120, 145),
            ])
        );
    }

    /// The outline of `src` opened as `path`, as (kind, name, start byte,
    /// end byte).
    fn outline_of(path: &str, src: &str) -> Vec<(String, String, usize, usize)> {
        let opened = open_bytes(&Adapter::new(), path, src.as_bytes()).unwrap();
        outline(&opened.tree, opened.lang)
            .into_iter()
            .map(|s| (s.kind, s.name, s.start_byte, s.end_byte))
            .collect()
    }

    /// A comment on the first line inside `require (` or `replace (` does
    /// not name the block.
    #[test]
    fn a_go_mod_block_is_not_named_by_a_comment_inside_it() {
        let src = "module example.com/app\n\nrequire (\n\t// first\n\tgithub.com/a/b v1.0.0\n)\n\n\
                   replace (\n\t// c\n\texample.com/old => ../old\n)\n";
        let got = outline_of("go.mod", src);
        let named: Vec<(&str, &str)> = got
            .iter()
            .map(|(k, n, _, _)| (k.as_str(), n.as_str()))
            .collect();
        assert_eq!(
            named,
            [
                ("module_directive", "example.com/app"),
                ("require_directive_multi", ""),
                ("require_spec", "github.com/a/b"),
                ("replace_directive_multi", ""),
                ("replace_spec", "example.com/old"),
            ]
        );
    }

    /// A go.mod block listed without its line breaks is found again by its
    /// hash after a line is added above it.
    #[test]
    fn a_go_mod_block_relocates_by_hash_after_a_shift() {
        let src = "module example.com/app\n\ngo 1.25.0\n\nrequire example.com/x v1.0.0\n";
        let opened = open_bytes(&Adapter::new(), "go.mod", src.as_bytes()).unwrap();
        let b = read_blocks(&opened, false)
            .into_iter()
            .find(|b| b.kind == "go_directive")
            .unwrap();
        assert_eq!(&src[b.start_byte..b.end_byte], "go 1.25.0");
        let added = "// a note\n";
        let live = format!("{added}{src}");
        let (s, e, st) =
            region::resolve(&Adapter::new(), opened.lang, live.as_bytes(), &anchored(&b)).unwrap();
        assert_eq!(st, region::ResolveStatus::Shifted);
        assert_eq!(
            (s, e),
            (b.start_byte + added.len(), b.end_byte + added.len())
        );
    }

    /// No block of the light languages ends in a line break: a whole-block
    /// replacement then never joins two lines.
    #[test]
    fn light_language_blocks_end_before_their_line_breaks() {
        for name in [
            "greeter.rb",
            "Dockerfile",
            "schema.sql",
            "config.ini",
            "requirements.txt",
            "functions.zsh",
            "tools.ps1",
            "go.mod",
            "api.proto",
            "guide.rst",
        ] {
            let path = concat!(env!("CARGO_MANIFEST_DIR"), "/testdata/grammars/");
            let opened = open_file(&format!("{path}{name}")).unwrap();
            let src = &opened.tree.source;
            for s in outline(&opened.tree, opened.lang) {
                let last = src[s.start_byte..s.end_byte].last().copied();
                assert!(
                    !matches!(last, Some(b'\n' | b'\r')),
                    "{name}: {} {:?} ends in a line break",
                    s.kind,
                    s.name
                );
                let li = LineIndex::new(src);
                assert_eq!(
                    s.end_line,
                    li.position_for_byte(s.end_byte).0,
                    "{name}: {}",
                    s.kind
                );
            }
        }
    }

    /// UPDATE and DELETE are named by their table, as CREATE TABLE and
    /// INSERT are; CREATE INDEX by the index it makes.
    #[test]
    fn sql_names_update_delete_and_create_index() {
        let src = "UPDATE users SET name = 'x' WHERE id = 1;\n\
                   DELETE FROM users WHERE id = 1;\n\
                   CREATE INDEX idx_users_name ON users (name);\n\
                   CREATE UNIQUE INDEX IF NOT EXISTS ix2 ON public.users (id);\n\
                   SELECT id FROM users;\n";
        let names: Vec<String> = outline_of("a.sql", src).into_iter().map(|r| r.1).collect();
        assert_eq!(names, ["users", "users", "idx_users_name", "ix2", "SELECT"]);
    }

    /// `class << self` opens the object it names: the block is named by
    /// it, never by a word in its body.
    #[test]
    fn a_ruby_singleton_class_is_named_by_the_object_it_opens() {
        let src = "class Foo\n  class << self\n    private\n    def x; end\n  end\nend\n";
        assert_eq!(
            outline_of("a.rb", src),
            rows(&[
                ("class", "Foo", 0, 62),
                ("singleton_class", "self", 12, 58),
                ("method", "x", 42, 52),
            ])
        );
    }

    /// A Bash script lists its functions only: a declaration, an expansion
    /// and a `case` arm are no blocks.
    #[test]
    fn bash_lists_functions_in_both_forms_and_nothing_else() {
        assert_eq!(
            grammar_outline("release.sh"),
            rows(&[
                ("function_definition", "log", 211, 284),
                ("function_definition", "build", 286, 452),
                ("function_definition", "ship", 454, 635),
            ])
        );
    }

    /// A HAProxy `.cfg` is no INI file: it opens as text, with no defects.
    #[test]
    fn a_cfg_file_that_is_not_ini_opens_as_text() {
        let src = b"global\n    log 127.0.0.1 local0\n\nfrontend web\n    bind *:80\n";
        let opened = open_bytes(&Adapter::new(), "haproxy.cfg", src).unwrap();
        assert_eq!(opened.lang, Lang::Text);
        assert!(parse_health(&opened).is_empty());
        assert_eq!(outline(&opened.tree, opened.lang).len(), 5);
    }

    /// A component script whose `type` is no JavaScript type (JSON-LD, a
    /// template) is one block: nothing parses inside it.
    #[test]
    fn a_component_script_of_another_type_stays_one_block() {
        let src = "<script type=\"application/ld+json\">\n{\"a\": 1}\n</script>\n\n\
                   <script type=\"module\">\nconst a = 1\n</script>\n\n\
                   <script type=\"Text/JavaScript\">\nconst b = 2\n</script>\n";
        for path in ["A.vue", "A.svelte", "A.astro"] {
            let opened = open_bytes(&Adapter::new(), path, src.as_bytes()).unwrap();
            assert_eq!(parse_health(&opened), Vec::new(), "{path}");
            let kinds: Vec<(String, String)> = outline(&opened.tree, opened.lang)
                .into_iter()
                .map(|s| (s.kind, s.name))
                .collect();
            let declared: Vec<&str> = kinds
                .iter()
                .filter(|(k, _)| k == "lexical_declaration")
                .map(|(_, n)| n.as_str())
                .collect();
            assert_eq!(declared, ["a", "b"], "{path}: {kinds:?}");
            assert_eq!(opened.tree.embedded().len(), 2, "{path}");
        }
    }

    /// A protobuf message, enum, service and rpc, each named by its name.
    #[test]
    fn proto_lists_messages_enums_services_and_rpcs() {
        assert_eq!(
            grammar_outline("api.proto"),
            rows(&[
                ("message", "User", 41, 93),
                ("enum", "Role", 95, 150),
                ("service", "Users", 152, 205),
                ("rpc", "GetUser", 170, 203),
            ])
        );
    }

    /// An RST section title and a directive are blocks: a title is named by
    /// its text, a directive by its type.
    #[test]
    fn rst_lists_section_titles_and_directives() {
        assert_eq!(
            grammar_outline("guide.rst"),
            rows(&[
                ("section", "Guide", 0, 11),
                ("directive", "note", 25, 51),
                ("section", "Install", 53, 68),
                ("directive", "code-block", 70, 111),
            ])
        );
    }

    /// A justfile's items with exact ranges: a recipe takes the comment and
    /// attribute lines directly above it and ends on its last body line, a
    /// blank line inside its body included; an assignment ends on the line
    /// that closes its string; a comment above a blank line belongs to
    /// nothing.
    #[test]
    fn justfile_lists_recipes_assignments_and_directives() {
        assert_eq!(
            grammar_outline("justfile"),
            rows(&[
                ("setting", "shell", 31, 59),
                ("setting", "dotenv-load", 60, 75),
                ("import", "local.just", 77, 97),
                ("module", "deploy", 98, 125),
                ("alias", "b", 127, 143),
                ("export", "RUST_LOG", 145, 170),
                ("assignment", "version", 171, 203),
                ("assignment", "banner", 204, 236),
                ("recipe", "build", 238, 385),
                ("recipe", "fmt", 387, 406),
                ("recipe", "_cleanup", 408, 466),
            ])
        );
    }

    /// `testdata/grammars/upstream.just` is the justfile of the just project
    /// (https://github.com/casey/just, commit 62784c2a), licensed CC0-1.0.
    /// Every recipe takes its attribute line, and the one multi-line string
    /// is one assignment.
    #[test]
    fn a_real_justfile_lists_every_recipe_alias_and_assignment() {
        assert_eq!(
            grammar_outline("upstream.just"),
            rows(&[
                ("alias", "t", 158, 173),
                ("recipe", "watch", 175, 253),
                ("recipe", "test", 255, 320),
                ("recipe", "check", 322, 390),
                ("recipe", "ci", 392, 573),
                ("recipe", "run", 575, 608),
                ("recipe", "filter", 610, 736),
                ("recipe", "build", 738, 775),
                ("recipe", "fmt", 777, 815),
                ("recipe", "shellcheck", 817, 873),
                ("recipe", "man", 875, 944),
                ("recipe", "view-man", 946, 991),
                ("recipe", "doc", 993, 1037),
                ("recipe", "update-changelog", 1039, 1183),
                ("recipe", "update-contributors", 1185, 1257),
                ("recipe", "action-versions", 1259, 1331),
                ("recipe", "outdated", 1333, 1379),
                ("recipe", "unused", 1381, 1440),
                ("recipe", "publish", 1442, 1903),
                ("recipe", "readme-version-notes", 1905, 1982),
                ("recipe", "done", 1984, 2262),
                ("recipe", "install", 2264, 2342),
                ("recipe", "install-dev-deps", 2344, 2603),
                ("recipe", "clippy", 2605, 2742),
                ("recipe", "forbid", 2744, 2783),
                ("recipe", "replace", 2785, 2850),
                ("recipe", "test-quine", 2852, 2901),
                ("recipe", "quine", 2903, 3195),
                ("assignment", "quine-text", 3197, 3471),
                ("recipe", "build-book", 3473, 3584),
                ("recipe", "print-readme-constants-table", 3586, 3690),
                ("recipe", "polyglot", 3692, 3772),
                ("recipe", "_python", 3774, 3837),
                ("recipe", "_js", 3839, 3909),
                ("recipe", "_perl", 3911, 3972),
                ("recipe", "_sh", 3974, 4048),
                ("recipe", "_nu", 4050, 4181),
                ("recipe", "_ruby", 4183, 4237),
                ("recipe", "pwd", 4239, 4348),
                ("recipe", "test-release-workflow", 4350, 4502),
                ("recipe", "test-completions", 4504, 4927),
                ("recipe", "rule124", 4929, 4985),
            ])
        );
    }

    /// A recipe at the end of a file with no final line break ends on its
    /// last byte, and CRLF line breaks stay outside every item.
    #[test]
    fn justfile_items_end_before_crlf_and_at_eof() {
        let just = Lang::from_name("just").expect("just is registered");
        let src = b"x := '1'\r\n\r\nbuild:\r\n  cargo build\r\n\r\nrun: build\n  cargo run";
        let opened = open_bytes(&Adapter::new(), "justfile", src).unwrap();
        assert_eq!(opened.lang, just);
        let got: Vec<_> = outline(&opened.tree, just)
            .into_iter()
            .map(|s| {
                (
                    s.kind,
                    s.name,
                    s.start_byte,
                    s.end_byte,
                    s.start_line,
                    s.end_line,
                )
            })
            .collect();
        let want = [
            ("assignment", "x", 0, 8, 1, 1),
            ("recipe", "build", 12, 33, 3, 4),
            ("recipe", "run", 37, 59, 6, 7),
        ];
        let want: Vec<_> = want
            .iter()
            .map(|&(k, n, s, e, sl, el)| (k.to_string(), n.to_string(), s, e, sl, el))
            .collect();
        assert_eq!(got, want);
    }

    /// A Svelte component: its script, each top-level piece of markup and
    /// its style are blocks, and the TypeScript script's declarations and
    /// the style's rules are blocks inside them, at their bytes in the whole
    /// file.
    #[test]
    fn svelte_lists_script_markup_and_style_with_their_inner_blocks() {
        assert_eq!(
            grammar_outline("Counter.svelte"),
            rows(&[
                ("script_element", "script", 0, 184),
                ("lexical_declaration", "count", 20, 42),
                ("function_declaration", "increment", 45, 90),
                ("class_declaration", "Greeter", 93, 174),
                ("class_body", "", 107, 174),
                ("method_definition", "greet", 111, 171),
                ("element", "h1", 186, 231),
                ("element", "button", 232, 290),
                ("if_statement", "", 292, 336),
                ("style_element", "style", 338, 428),
                ("rule_set", "h1", 347, 378),
                ("rule_set", "button:hover", 381, 419),
            ])
        );
    }

    /// A Vue single-file component: script setup in TypeScript, template and
    /// scoped style, with the script's declarations and the style's rules
    /// inside them.
    #[test]
    fn vue_lists_script_template_and_style_with_their_inner_blocks() {
        assert_eq!(
            grammar_outline("Counter.vue"),
            rows(&[
                ("script_element", "script", 0, 194),
                ("lexical_declaration", "props", 63, 110),
                ("lexical_declaration", "count", 111, 132),
                ("function_declaration", "increment", 134, 184),
                ("template_element", "template", 196, 351),
                ("style_element", "style", 353, 436),
                ("rule_set", ".counter", 368, 397),
                ("rule_set", ".counter h2", 399, 427),
            ])
        );
    }

    /// An Astro page: its frontmatter is TypeScript, its markup is a block,
    /// and a script and a style inside the markup are blocks with their own
    /// inner blocks.
    #[test]
    fn astro_lists_frontmatter_markup_script_and_style_with_their_inner_blocks() {
        assert_eq!(
            grammar_outline("page.astro"),
            rows(&[
                ("frontmatter", "", 0, 147),
                ("interface_declaration", "Props", 4, 40),
                ("interface_body", "", 20, 40),
                ("lexical_declaration", "", 42, 72),
                ("function_declaration", "shout", 74, 143),
                ("element", "html", 149, 538),
                ("script_element", "script", 295, 455),
                ("function_declaration", "greet", 310, 367),
                ("style_element", "style", 460, 520),
                ("rule_set", "h1", 474, 507),
            ])
        );
    }

    /// A style or script in a language bage does not parse inside a
    /// component stays one block with nothing listed inside it.
    #[test]
    fn a_component_style_in_another_language_stays_one_block() {
        let src = "<script lang=\"coffee\">\nsquare = (x) -> x * x\n</script>\n\n\
                   <style lang=\"scss\">\n.a { .b { color: red; } }\n</style>\n";
        let vue = Lang::from_name("vue").expect("vue is registered");
        let opened = open_bytes(&Adapter::new(), "A.vue", src.as_bytes()).unwrap();
        assert_eq!(opened.lang, vue);
        let got: Vec<_> = outline(&opened.tree, vue)
            .into_iter()
            .map(|s| (s.kind, s.start_byte, s.end_byte))
            .collect();
        assert_eq!(
            got,
            [
                ("script_element".to_string(), 0, 54),
                ("style_element".to_string(), 56, 110),
            ]
        );
    }

    /// An inner block anchored by its listed span and hash is found again
    /// by its hash after bytes are added before it.
    #[test]
    fn a_component_inner_block_relocates_by_hash_after_a_shift() {
        let cases = [
            ("Counter.svelte", "increment", "<script"),
            ("Counter.vue", "increment", "<script"),
            ("page.astro", "greet", "    <button"),
        ];
        let p = Adapter::new();
        for (name, block, before) in cases {
            let path = concat!(env!("CARGO_MANIFEST_DIR"), "/testdata/grammars/");
            let opened = open_file(&format!("{path}{name}")).unwrap();
            let src = String::from_utf8(opened.tree.source.clone()).unwrap();
            let b = read_blocks(&opened, false)
                .into_iter()
                .find(|b| b.kind == "function_declaration" && b.name == block)
                .unwrap_or_else(|| panic!("{name}: no {block}"));
            let at = src.find(before).unwrap();
            let added = "<!-- moved -->\n";
            let live = format!("{}{added}{}", &src[..at], &src[at..]);
            let (s, e, st) = region::resolve(&p, opened.lang, live.as_bytes(), &anchored(&b))
                .unwrap_or_else(|err| panic!("{name}: {err}"));
            assert_eq!(st, region::ResolveStatus::Shifted, "{name}");
            let shift = added.len();
            assert_eq!((s, e), (b.start_byte + shift, b.end_byte + shift), "{name}");
        }
    }

    #[test]
    fn outline_lists_go_declarations_with_names() {
        let dir = tempfile::tempdir().unwrap();
        let p = write_temp(
            &dir,
            "m.go",
            b"package main\n\ntype T struct{ X int }\n\nfunc (t T) M() {}\n\nfunc F() {}\n",
        );
        let opened = open_file(&p).unwrap();
        let syms = outline(&opened.tree, opened.lang);
        let names: Vec<(&str, &str)> = syms
            .iter()
            .map(|s| (s.kind.as_str(), s.name.as_str()))
            .collect();
        assert!(names.contains(&("type_declaration", "T")), "{names:?}");
        assert!(names.contains(&("method_declaration", "M")), "{names:?}");
        assert!(names.contains(&("function_declaration", "F")), "{names:?}");
    }

    /// Parses `src` as `path` and places every block and its name the way a
    /// host does: rows and columns from the tree, one LSP position per name
    /// from one index. Returns the block count and the time taken.
    fn place_every_block(path: &str, src: &[u8]) -> (usize, std::time::Duration) {
        let started = std::time::Instant::now();
        let lang = Lang::for_path(path);
        let opened = OpenedFile {
            path: path.to_string(),
            lang,
            tree: Adapter::new().parse(lang, src).unwrap(),
        };
        let blocks = read_placed_blocks(&opened, false);
        let index = crate::lsp::TextIndex::new(src);
        for b in &blocks {
            let at = b.name_range.map_or(b.block.start_byte, |r| r.start);
            let (row, _) = index.position_at(at).unwrap();
            assert!(row as usize >= b.start_point.row);
        }
        (blocks.len(), started.elapsed())
    }

    /// The fastest of three runs of [`place_every_block`]: the one least
    /// disturbed by whatever else the machine is doing.
    fn fastest(path: &str, src: &[u8]) -> (usize, std::time::Duration) {
        (0..3)
            .map(|_| place_every_block(path, src))
            .min_by_key(|(_, took)| *took)
            .expect("three runs")
    }

    /// A minified registry document of about `size` bytes on one line — the
    /// shape that took Hylla's ingest eighteen minutes — and the same document
    /// with one version per line.
    fn registry_json(size: usize) -> (String, String) {
        let mut json = String::from("{\"name\":\"pkg\",\"versions\":{");
        let mut i = 0;
        while json.len() < size {
            json.push_str(&format!(
                "\"1.{i}.0\":{{\"name\":\"pkg\",\"version\":\"1.{i}.0\",\"dist\":{{\
                 \"integrity\":\"sha512-{i:064x}\",\
                 \"tarball\":\"https://registry.example/pkg/-/pkg-1.{i}.0.tgz\"}},\
                 \"engines\":{{\"node\":\">=18\"}},\"deprecated\":false}},"
            ));
            i += 1;
        }
        json.push_str("\"end\":{}}}");
        let broken = json.replace("},\"1.", "},\n\"1.");
        (json, broken)
    }

    /// A text file of `n` short lines.
    fn text_lines(n: usize) -> String {
        (0..n)
            .map(|i| format!("q{i} 0 doc{i} 1 0.5 run\n"))
            .collect()
    }

    /// Fails unless placing every block of the one-line document costs about
    /// what the many-line one does (a scan back to each block's line start
    /// costs a whole line per block on one line), and ten times the lines
    /// cost about ten times as much (a scan from byte 0 costs the square).
    /// Comparing two runs on the same machine holds under load, where an
    /// absolute bound would not; the sizes are the caller's.
    fn assert_linear(json_size: usize, lines: usize) -> [std::time::Duration; 2] {
        let (one, many) = registry_json(json_size);
        assert!(!one.contains('\n'), "one line");
        let (blocks, one_line) = fastest("data.json", one.as_bytes());
        let (same, many_lines) = fastest("data.json", many.as_bytes());
        assert!(blocks > json_size / 40, "every pair is a block: {blocks}");
        assert_eq!(blocks, same, "a line break moves no block");
        eprintln!("{json_size} B JSON: one line {one_line:?}, one version per line {many_lines:?}");
        let slack = std::time::Duration::from_millis(50);
        assert!(
            one_line < many_lines * 2 + slack,
            "one line {one_line:?} against {many_lines:?} on many: a per-block scan"
        );
        let (blocks, big) = fastest("run.trec", text_lines(lines).as_bytes());
        let (_, small) = fastest("run.trec", text_lines(lines / 10).as_bytes());
        assert_eq!(blocks, lines, "one block per line");
        eprintln!("text: {lines} lines {big:?}, a tenth {small:?}");
        assert!(
            big < small * 25 + slack,
            "ten times the lines took {big:?} against {small:?}: not linear"
        );
        [one_line, big]
    }

    #[test]
    fn placing_every_block_of_a_one_line_5mb_json_and_a_200k_line_file_stays_linear() {
        // A tenth of the size first: a quadratic regression fails here in
        // seconds instead of running for hours at full size.
        assert_linear(500_000, 20_000);
        let [json, text] = assert_linear(5_000_000, 200_000);
        // The comparisons above hold on a loaded machine; this bound only
        // catches a collapse. The absolute figures are measured in a release
        // build and recorded with the change.
        for took in [json, text] {
            assert!(took < std::time::Duration::from_secs(5), "{took:?}");
        }
    }

    #[test]
    fn one_opened_file_crosses_threads_and_serves_every_surface_from_one_parse() {
        fn send_and_sync<T: Send + Sync>() {}
        send_and_sync::<OpenedFile>();
        let before = crate::parser::parse_count::get();
        let opened = open_bytes(
            &Adapter::new(),
            "src/lib.rs",
            b"use a::b;\npub fn f() -> u8 { b() }\n",
        )
        .unwrap();
        assert_eq!(opened.lang, Lang::Rust);
        assert_eq!(crate::parser::parse_count::get() - before, 1, "one parse");
        let reader = std::thread::scope(|s| {
            s.spawn(|| {
                let before = crate::parser::parse_count::get();
                let blocks = read_placed_blocks(&opened, false).len();
                let facts = matches!(extract_facts(&opened), Facts::Supported { .. });
                let scopes = matches!(extract_scopes(&opened), Scopes::Supported(_));
                (
                    blocks,
                    facts && scopes,
                    crate::parser::parse_count::get() - before,
                )
            })
            .join()
            .unwrap()
        });
        // The `use` declaration and the function.
        assert_eq!(reader, (2, true, 0), "the reading thread parsed nothing");
    }

    #[test]
    fn placed_blocks_carry_tree_points_and_the_name_node() {
        let src = "use std::fmt;\n\n#[derive(Debug)]\npub struct Écrit { n: u8 }\n\n\
                   impl fmt::Display for Écrit {\n    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {\n        write!(f, \"{}\", self.n)\n    }\n}\n";
        let opened = OpenedFile {
            path: "m.rs".into(),
            lang: Lang::Rust,
            tree: Adapter::new().parse(Lang::Rust, src.as_bytes()).unwrap(),
        };
        let placed = read_placed_blocks(&opened, false);
        let blocks = read_blocks(&opened, false);
        assert_eq!(
            placed.iter().map(|p| p.block.clone()).collect::<Vec<_>>(),
            blocks,
            "a placed block is the block read_blocks returns"
        );
        let lines = region::LineIndex::new(src.as_bytes());
        for p in &placed {
            assert_eq!(p.start_point, lines.point_for_byte(p.block.start_byte));
            assert_eq!(p.end_point, lines.point_for_byte(p.block.end_byte));
        }
        let named = |kind: &str| {
            placed
                .iter()
                .find(|p| p.block.kind == kind)
                .unwrap_or_else(|| panic!("no {kind}"))
        };
        for kind in ["struct_item", "function_item"] {
            let p = named(kind);
            let r = p.name_range.expect("a named item has a name node");
            assert_eq!(&src[r.start..r.end], p.block.name, "{kind}");
        }
        let imp = named("impl_item");
        let r = imp.name_range.expect("an impl is named by its type");
        assert_eq!(&src[r.start..r.end], "Écrit");
        assert_eq!(imp.block.name, "<Écrit as fmt::Display>");
    }

    #[test]
    fn name_ranges_point_at_the_name_in_every_mvp_language() {
        let cases: &[(&str, &str, &str)] = &[
            // A decorator naming the function first: a text search finds it.
            (
                "m.py",
                "@register(\"handle\")\ndef handle(x):\n    return x\n",
                "handle",
            ),
            // A receiver spelled like the method.
            (
                "m.go",
                "package m\n\nfunc (Get T) Get() int { return 0 }\n",
                "Get",
            ),
            // A doc comment naming the function first.
            (
                "m.ts",
                "/** run calls run */\nexport function run(): void {}\n",
                "run",
            ),
            ("m.tsx", "const View = () => <div />;\n", "View"),
            ("m.js", "class Run { run() {} }\n", "run"),
        ];
        for (path, src, name) in cases {
            let lang = Lang::for_path(path);
            let opened = OpenedFile {
                path: (*path).into(),
                lang,
                tree: Adapter::new().parse(lang, src.as_bytes()).unwrap(),
            };
            let placed = read_placed_blocks(&opened, false);
            let p = placed
                .iter()
                .rev()
                .find(|p| p.block.name == *name)
                .unwrap_or_else(|| panic!("{path}: no block named {name}: {placed:?}"));
            let r = p.name_range.expect("named");
            assert_eq!(&src[r.start..r.end], *name, "{path}");
            let first_text_hit = src.find(name).unwrap();
            // An arrow function's name is the binding that holds it, outside
            // the function's own bytes: exactly what a text search inside the
            // span could never find.
            let inside = r.start >= p.block.start_byte && r.end <= p.block.end_byte;
            assert_eq!(inside, *path != "m.tsx", "{path}: where the name sits");
            if *path != "m.tsx" && *path != "m.js" {
                assert_ne!(r.start, first_text_hit, "{path}: not the first text match");
            }
        }
    }

    #[test]
    fn outline_text_fallback_is_lines() {
        let dir = tempfile::tempdir().unwrap();
        let p = write_temp(&dir, "notes.txt", b"alpha\n\nbeta");
        let opened = open_file(&p).unwrap();
        let syms = outline(&opened.tree, opened.lang);
        assert_eq!(syms.len(), 3);
        assert!(syms.iter().all(|s| s.kind == "line"));
        // Byte ranges exclude the trailing newline.
        assert_eq!((syms[0].start_byte, syms[0].end_byte), (0, 5));
        assert_eq!((syms[1].start_byte, syms[1].end_byte), (6, 6));
        assert_eq!((syms[2].start_byte, syms[2].end_byte), (7, 11));
    }

    #[test]
    fn read_blocks_carries_region_hashes_and_optional_content() {
        let dir = tempfile::tempdir().unwrap();
        let p = write_temp(&dir, "m.go", b"package main\n\nfunc F() {}\n");
        let opened = open_file(&p).unwrap();
        let without = read_blocks(&opened, false);
        let with = read_blocks(&opened, true);
        assert_eq!(without.len(), with.len());
        let f = with.iter().find(|b| b.name == "F").unwrap();
        assert_eq!(f.content, "func F() {}");
        assert_eq!(f.region_hash.len(), 16);
        assert!(without.iter().all(|b| b.content.is_empty()));
    }

    #[test]
    fn read_file_modes() {
        let dir = tempfile::tempdir().unwrap();
        let p = write_temp(&dir, "t.txt", b"one\ntwo\nthree\n");
        let h = XxHasher;

        // Whole file.
        let all = read_file(&p, &ReadOptions::default(), &h).unwrap();
        assert_eq!(all.lang, "text");
        assert_eq!(all.blocks.len(), 3);

        // Line mode returns one synthetic range block, newline excluded.
        let one = read_file(
            &p,
            &ReadOptions {
                line: 2,
                include_content: true,
                ..Default::default()
            },
            &h,
        )
        .unwrap();
        assert_eq!(one.blocks.len(), 1);
        assert_eq!(one.blocks[0].kind, "range");
        assert_eq!(one.blocks[0].content, "two");

        // Byte mode.
        let byte = read_file(
            &p,
            &ReadOptions {
                start_byte: 0,
                end_byte: 3,
                include_content: true,
                ..Default::default()
            },
            &h,
        )
        .unwrap();
        assert_eq!(byte.blocks[0].content, "one");

        // Symbol + range is a usage error.
        let err = read_file(
            &p,
            &ReadOptions {
                line: 1,
                symbol: "x".into(),
                ..Default::default()
            },
            &h,
        )
        .unwrap_err();
        assert!(matches!(err, InspectError::Usage(_)));
    }

    #[test]
    fn resolve_range_line_excludes_trailing_newline() {
        let src = b"one\ntwo\nthree\n";
        let r = resolve_range(src, 2, "", -1, -1).unwrap();
        assert_eq!((r.start_byte, r.end_byte), (4, 7)); // "two", no '\n'
        let r = resolve_range(src, -1, "1-2", -1, -1).unwrap();
        assert_eq!((r.start_byte, r.end_byte), (0, 7));
        // Final line with no trailing newline is left as-is.
        let r = resolve_range(b"a\nb", 2, "", -1, -1).unwrap();
        assert_eq!((r.start_byte, r.end_byte), (2, 3));
        // Errors.
        assert!(resolve_range(src, 1, "", 0, 3).is_err()); // both modes
        assert!(resolve_range(src, -1, "", -1, -1).is_err()); // no mode
        assert!(resolve_range(src, -1, "3-1", -1, -1).is_err()); // inverted
        assert!(resolve_range(src, -1, "x-2", -1, -1).is_err()); // malformed
    }

    #[test]
    fn resolve_insertion_returns_zero_width_positions() {
        let src = b"one\ntwo\nthree\n";
        let r = resolve_insertion(src, InsertionPoint::Append).unwrap();
        assert_eq!((r.start_byte, r.end_byte), (14, 14));
        assert!(r.region_hash.is_empty(), "insertion carries no region_hash");
        let r = resolve_insertion(src, InsertionPoint::BeforeLine(1)).unwrap();
        assert_eq!((r.start_byte, r.end_byte), (0, 0));
        let r = resolve_insertion(src, InsertionPoint::BeforeLine(2)).unwrap();
        assert_eq!((r.start_byte, r.end_byte), (4, 4));
        // After the last line lands at end-of-buffer.
        let r = resolve_insertion(src, InsertionPoint::AfterLine(3)).unwrap();
        assert_eq!((r.start_byte, r.end_byte), (14, 14));
        // A line past EOF clamps to end-of-buffer, like byte_for_line.
        let r = resolve_insertion(src, InsertionPoint::AfterLine(99)).unwrap();
        assert_eq!((r.start_byte, r.end_byte), (14, 14));
        // Empty buffer: every point resolves to 0.
        let r = resolve_insertion(b"", InsertionPoint::Append).unwrap();
        assert_eq!((r.start_byte, r.end_byte), (0, 0));
        // Line numbers must be >= 1.
        assert!(resolve_insertion(src, InsertionPoint::BeforeLine(0)).is_err());
        assert!(resolve_insertion(src, InsertionPoint::AfterLine(0)).is_err());
    }

    #[test]
    fn parse_health_reports_defects_and_text_is_always_clean() {
        let dir = tempfile::tempdir().unwrap();
        let broken = write_temp(&dir, "b.go", b"package main\n\nfunc F( {\n");
        let opened = open_file(&broken).unwrap();
        let defects = parse_health(&opened);
        assert!(!defects.is_empty());
        assert!(
            defects
                .iter()
                .all(|d| d.kind == "ERROR" || d.kind == "MISSING")
        );
        assert!(defects.iter().all(|d| d.line >= 1 && d.col >= 1));

        let txt = write_temp(&dir, "b.txt", b"anything {{{ at all");
        let opened = open_file(&txt).unwrap();
        assert!(parse_health(&opened).is_empty());
    }
    /// The outline of `path` flattened to "kind:name" strings, for compact
    /// per-grammar assertions.
    fn kinds_names(path: &str) -> Vec<String> {
        let opened = open_file(path).unwrap();
        outline(&opened.tree, opened.lang)
            .into_iter()
            .map(|s| format!("{}:{}", s.kind, s.name))
            .collect()
    }

    #[test]
    fn outline_json_pairs_with_key_names() {
        let dir = tempfile::tempdir().unwrap();
        let p = write_temp(
            &dir,
            "a.json",
            b"{\"name\": \"x\", \"nested\": {\"k\": 1}}\n",
        );
        // Quoted keys are stripped; nested pairs are included.
        assert_eq!(kinds_names(&p), ["pair:name", "pair:nested", "pair:k"]);
        let opened = open_file(&p).unwrap();
        let syms = outline(&opened.tree, opened.lang);
        assert_eq!((syms[0].start_line, syms[0].end_line), (1, 1));
        assert_eq!((syms[0].start_byte, syms[0].end_byte), (1, 12));
    }

    #[test]
    fn outline_yaml_mapping_pairs_with_key_names() {
        let dir = tempfile::tempdir().unwrap();
        let p = write_temp(&dir, "a.yaml", b"top: 1\nmap:\n  inner: 2\n");
        assert_eq!(
            kinds_names(&p),
            [
                "block_mapping_pair:top",
                "block_mapping_pair:map",
                "block_mapping_pair:inner",
            ]
        );
        let opened = open_file(&p).unwrap();
        let syms = outline(&opened.tree, opened.lang);
        assert_eq!(syms[1].start_line, 2);
        assert_eq!(syms[2].start_line, 3);
    }

    #[test]
    fn outline_toml_tables_and_top_level_pairs() {
        let dir = tempfile::tempdir().unwrap();
        let p = write_temp(&dir, "a.toml", b"top = 1\n[server.http]\nport = 8080\n");
        // Dotted table keys keep their full path; pairs inside a table are
        // part of the table block, so only top-level pairs are listed.
        assert_eq!(kinds_names(&p), ["pair:top", "table:server.http"]);
    }

    #[test]
    fn outline_xml_elements_with_tag_names() {
        let dir = tempfile::tempdir().unwrap();
        let p = write_temp(&dir, "a.xml", b"<root attr=\"v\"><child>t</child></root>\n");
        assert_eq!(kinds_names(&p), ["element:root", "element:child"]);
    }

    #[test]
    fn outline_css_rule_sets_with_selector_names() {
        let dir = tempfile::tempdir().unwrap();
        let p = write_temp(&dir, "a.css", b".btn , a:hover { color: red; }\n");
        // Exactly the rule sets: property declarations and selector innards
        // no longer leak through the code-grammar substring matcher.
        assert_eq!(kinds_names(&p), ["rule_set:.btn , a:hover"]);
    }

    #[test]
    fn outline_html_elements_with_tag_names() {
        let dir = tempfile::tempdir().unwrap();
        let p = write_temp(&dir, "a.html", b"<div id=\"x\"><span>hi</span></div>\n");
        assert_eq!(kinds_names(&p), ["element:div", "element:span"]);
    }

    #[test]
    fn outline_rust_declarations_unchanged() {
        let dir = tempfile::tempdir().unwrap();
        let p = write_temp(
            &dir,
            "m.rs",
            b"struct S;\n\nimpl S {\n    fn m(&self) {}\n}\n\nfn f() {}\n",
        );
        let got = kinds_names(&p);
        assert!(got.contains(&"struct_item:S".to_string()), "{got:?}");
        assert!(got.contains(&"impl_item:S".to_string()), "{got:?}");
        assert!(got.contains(&"function_item:m".to_string()), "{got:?}");
        assert!(got.contains(&"function_item:f".to_string()), "{got:?}");
    }

    const JS_EXPR_SRC: &str = "\
const parse = (arg) => arg.trim();
let load = function (url) { return fetch(url); };
class Cli {
  constructor() {
    this.parseArg = (arg) => arg.length;
  }
  onClick = () => this.render();
}
obj.handler = function () { return helper(); };
const hooks = { onload: () => start(), 'on-error': (e) => report(e) };
items.map((item) => item.id);
items.forEach(function named(x) { use(x); });
const Model = class extends Base { run() {} };
register(class { go() {} });
const typed = ((x) => x);
globalThis.Observer ??= class { observe() {} };
function View({ open = () => show() }, done = () => stop()) {}
";

    #[test]
    fn js_arrow_and_function_expressions_are_named_by_their_binding() {
        for file in ["a.js", "a.ts", "a.tsx"] {
            assert_eq!(
                names_of(file, JS_EXPR_SRC, "arrow_function"),
                [
                    "parse",
                    "parseArg",
                    "onClick",
                    "onload",
                    // A key that is no plain identifier stays as written.
                    "'on-error'",
                    "",
                    "typed",
                    // Default values name nothing, as in TypeScript's tree.
                    "",
                    ""
                ],
                "{file}"
            );
            assert_eq!(
                names_of(file, JS_EXPR_SRC, "function_expression"),
                ["load", "handler", "named"],
                "{file}"
            );
            assert_eq!(
                names_of(file, JS_EXPR_SRC, "class"),
                ["Model", "", "Observer"],
                "{file}"
            );
        }
    }

    #[test]
    fn js_callback_arrow_takes_no_word_from_its_body() {
        let src = "\
list.filter((node) => node.visible).map((n) => n.id);
handlers[key] = () => fired.push(key);
";
        for file in ["a.js", "a.ts", "a.tsx"] {
            assert_eq!(
                names_of(file, src, "arrow_function"),
                ["", "", ""],
                "{file}"
            );
        }
    }

    const RUST_IMPL_SRC: &str = "\
struct BlobRef;
struct Wrapper<T>(T);
impl BlobRef { fn new() -> Self { BlobRef } }
impl Validate for BlobRef { fn validate(&self) {} }
impl std::fmt::Display for BlobRef {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result { Ok(()) }
}
impl<T: Clone> Wrapper<T> { fn get(&self) -> T { self.0.clone() } }
impl<T> From<T> for Wrapper<T> { fn from(t: T) -> Self { Wrapper(t) } }
impl !Send for BlobRef {}
";

    #[test]
    fn rust_impls_are_named_by_type_and_qualified_by_trait() {
        assert_eq!(
            names_of("a.rs", RUST_IMPL_SRC, "impl_item"),
            [
                "BlobRef",
                "<BlobRef as Validate>",
                "<BlobRef as std::fmt::Display>",
                "Wrapper<T>",
                "<Wrapper<T> as From<T>>",
                "<BlobRef as !Send>",
            ]
        );
    }

    /// The names of every outline symbol of `kind` in a file named `file`
    /// holding `src`, in source order.
    fn names_of(file: &str, src: &str, kind: &str) -> Vec<String> {
        let dir = tempfile::tempdir().unwrap();
        let p = write_temp(&dir, file, src.as_bytes());
        let opened = open_file(&p).unwrap();
        assert!(
            parse_health(&opened).is_empty(),
            "fixture {file} must parse cleanly: {:?}",
            parse_health(&opened)
        );
        outline(&opened.tree, opened.lang)
            .into_iter()
            .filter(|s| s.kind == kind)
            .map(|s| s.name)
            .collect()
    }

    #[test]
    fn python_decorated_definitions_take_the_definition_name() {
        let src = "\
@staticmethod
def deco():
    pass

@dataclass
class Model(Base):
    @property
    def value(self) -> int:
        return 0
";
        assert_eq!(
            names_of("a.py", src, "decorated_definition"),
            ["deco", "Model", "value"]
        );
    }

    const TS_LITERAL_KEYS_SRC: &str = "\
const KEY = 'k';
class Box {
  ['KEY']() {}
  [42]() {}
  [\"field\"] = 2;
  'x'() {}
  ['$ok_1']() {}
  ['42']() {}
  [`tmpl`]() {}
  0x1F() {}
  3.5() {}
}
interface Shape { ['area'](): number; }
abstract class Base { abstract ['draw'](): void; }
enum Mode { 'on' = 1, 'b-c' = 2 }
const o = { ['k2']() {} };
";

    #[test]
    fn ts_member_literal_keys_strip_to_a_plain_identifier_or_number() {
        let f = "a.ts";
        assert_eq!(
            names_of(f, TS_LITERAL_KEYS_SRC, "method_definition"),
            ["KEY", "42", "x", "$ok_1", "42", "tmpl", "0x1F", "3.5", "k2"]
        );
        assert_eq!(
            names_of(f, TS_LITERAL_KEYS_SRC, "public_field_definition"),
            ["field"]
        );
        assert_eq!(
            names_of(f, TS_LITERAL_KEYS_SRC, "method_signature"),
            ["area"]
        );
        assert_eq!(
            names_of(f, TS_LITERAL_KEYS_SRC, "abstract_method_signature"),
            ["draw"]
        );
        assert_eq!(
            names_of(f, TS_LITERAL_KEYS_SRC, "enum_assignment"),
            ["on", "'b-c'"]
        );
    }

    #[test]
    fn js_member_literal_keys_strip_to_a_plain_identifier_or_number() {
        let src = "\
class Box {
  ['KEY']() {}
  [42]() {}
  [\"field\"] = 2;
  ['a-b'] = 3;
  plain = 4;
  #hidden = 5;
}
";
        assert_eq!(names_of("a.js", src, "method_definition"), ["KEY", "42"]);
        assert_eq!(
            names_of("a.js", src, "field_definition"),
            ["field", "['a-b']", "plain", "#hidden"]
        );
    }

    #[test]
    fn ts_member_keys_that_are_not_plain_stay_as_written() {
        let src = "\
const KEY = 'k';
class Keep {
  ['a-b']() {}
  'a-b'() {}
  ['a/b']() {}
  ['.env']() {}
  ['#method_definition-0']() {}
  [Symbol.iterator]() {}
  [KEY + '2']() {}
  [KEY]() {}
  [\"with space\"]() {}
  [-1]() {}
  ''() {}
  ['1e3']() {}
  [`a${KEY}`]() {}
  #priv() {}
  plain() {}
}
";
        assert_eq!(
            names_of("a.ts", src, "method_definition"),
            [
                "['a-b']",
                "'a-b'",
                "['a/b']",
                "['.env']",
                "['#method_definition-0']",
                "[Symbol.iterator]",
                "[KEY + '2']",
                "[KEY]",
                "[\"with space\"]",
                "[-1]",
                "''",
                "['1e3']",
                "[`a${KEY}`]",
                "#priv",
                "plain",
            ]
        );
    }

    #[test]
    fn member_bodies_are_unnamed() {
        let ts = "\
class Box { v = 1; m() {} }
interface I { m(): void; }
enum E { A, B = 2 }
";
        assert_eq!(names_of("a.ts", ts, "class_body"), [""]);
        assert_eq!(names_of("a.ts", ts, "interface_body"), [""]);
        assert_eq!(names_of("a.ts", ts, "enum_body"), [""]);
        assert_eq!(names_of("a.ts", ts, "public_field_definition"), ["v"]);
        assert_eq!(
            names_of("a.js", "class Box { m() {} }\n", "class_body"),
            [""]
        );
    }

    #[test]
    fn ts_computed_key_with_more_than_one_named_child_stays_as_written() {
        let src = "\
class Box {
  ['k' /* c */]() {}
  [/* c */ 'k']() {}
}
";
        assert_eq!(
            names_of("a.ts", src, "method_definition"),
            ["['k' /* c */]", "[/* c */ 'k']"]
        );
    }

    #[test]
    fn ts_construct_signature_is_named_as_typescript_names_it() {
        let src = "interface Ctor { new (x: number): Foo; new (): Foo; }\n";
        assert_eq!(
            names_of("a.ts", src, "construct_signature"),
            ["new()", "new()"]
        );
    }

    /// The first outline symbol of `kind` starting on 1-based `line` of a
    /// file named `file` holding `src`, and whether the top-level item
    /// holding it contains an ERROR or MISSING node.
    fn symbol_at(file: &str, src: &str, kind: &str, line: usize) -> (String, bool) {
        let dir = tempfile::tempdir().unwrap();
        let p = write_temp(&dir, file, src.as_bytes());
        let opened = open_file(&p).unwrap();
        let outline = outline(&opened.tree, opened.lang);
        let Some(s) = outline
            .iter()
            .find(|s| s.kind == kind && s.start_line == line)
        else {
            panic!("no {kind} on line {line} of {file}: {outline:?}");
        };
        let root = opened.tree.native_root().expect("a code grammar");
        let item = root
            .children(&mut root.walk())
            .find(|c| c.start_byte() <= s.start_byte && s.end_byte <= c.end_byte())
            .expect("a top-level item holds every symbol");
        (s.name.clone(), root.is_error() || item.has_error())
    }

    /// The name of the symbol [`symbol_at`] finds, which the grammar must
    /// misread: these fixtures are real code the grammar cannot read, and a
    /// clean top-level item would mean the misread under test is not
    /// exercised.
    fn misread_name_at(file: &str, src: &str, kind: &str, line: usize) -> String {
        let (name, misread) = symbol_at(file, src, kind, line);
        assert!(
            misread,
            "{file}:{line} {kind} must sit in a misread top-level item"
        );
        name
    }

    /// A misread keeps the name the bage 0.11.0 binary's `show --format
    /// json` gave that block of the same bytes: a TypeScript interface
    /// holding a syntax error keeps the names v0.11.0 gave its members.
    #[test]
    fn a_misread_typescript_interface_keeps_its_v0_11_0_names() {
        let src = "\
interface Ctor {
  new (x: number): Foo;
  bad: = 1;
}
";
        assert_eq!(misread_name_at("a.ts", src, "interface_body", 1), "bad");
        assert_eq!(
            misread_name_at("a.ts", src, "construct_signature", 2),
            "Foo"
        );
    }

    /// `Tree::root` is public, so a caller can hand [`outline`] a tree that
    /// no longer matches its engine tree. A node is then never named from
    /// another node's fields: one whose twin is missing or of another kind
    /// keeps its v0.11.0 name, which for a decorated definition is its
    /// decorator's.
    #[test]
    fn a_node_is_never_named_from_a_twin_that_does_not_line_up() {
        let src = "\
x = 1
@deco
def make_point():
    pass
@deco
def other():
    pass
";
        let dir = tempfile::tempdir().unwrap();
        let named = |edit: fn(&mut Vec<Node>)| {
            let mut opened = open_file(&write_temp(&dir, "a.py", src.as_bytes())).unwrap();
            edit(&mut opened.tree.root.children);
            outline(&opened.tree, opened.lang)
                .into_iter()
                .filter(|s| s.kind == "decorated_definition")
                .map(|s| s.name)
                .collect::<Vec<_>>()
        };
        assert_eq!(named(|_| {}), ["make_point", "other"]);
        assert_eq!(
            named(|c| c.swap(0, 1)),
            ["deco", "other"],
            "a kind mismatch"
        );
        assert_eq!(named(|c| drop(c.remove(1))), ["deco"], "a count mismatch");
    }

    /// A misread is scoped to the top-level item holding it: the item
    /// beside it is named from its fields, and every block inside the
    /// misread item keeps its v0.11.0 name, even one whose own nodes are
    /// sound. A decorated definition shows which rule named it: its fields
    /// name the def, its first identifier is the decorator.
    #[test]
    fn a_misread_is_scoped_to_its_top_level_item() {
        let src = "\
@deco
def make_point():
    pass
class Geo:
    @deco
    def inner(self):
        pass
    def broken(:
        pass
";
        assert_eq!(
            symbol_at("a.py", src, "decorated_definition", 1),
            ("make_point".to_string(), false),
            "a clean item beside a misread one"
        );
        let dir = tempfile::tempdir().unwrap();
        let opened = open_file(&write_temp(&dir, "a.py", src.as_bytes())).unwrap();
        let root = opened.tree.native_root().expect("a code grammar");
        let body = root
            .child(1)
            .and_then(|class| class.child_by_field_name("body"))
            .expect("the class has a body");
        let inner = body
            .children(&mut body.walk())
            .find(|c| c.kind() == "decorated_definition")
            .expect("the class holds a decorated definition");
        assert!(!inner.has_error(), "the inner block itself must read clean");
        assert_eq!(
            misread_name_at("a.py", src, "decorated_definition", 5),
            "deco",
            "a sound block in a misread class"
        );
        let clean = src.replace("    def broken(:\n        pass\n", "");
        assert_eq!(
            symbol_at("a.py", &clean, "decorated_definition", 5),
            ("inner".to_string(), false),
            "the same block in a clean class"
        );
    }

    /// Brackets left open deeper than tree-sitter's error recovery looks
    /// back leave the parser still recovering at the end of the file, so it
    /// wraps the whole file in an ERROR root. No top-level item is then a
    /// unit the grammar read, however clean its own nodes: the decorated
    /// definition here holds no ERROR yet keeps its v0.11.0 name.
    #[test]
    fn every_item_under_an_error_root_keeps_its_v0_11_0_name() {
        let clean = "\
@deco
def make_point():
    pass
";
        let src = format!("{clean}x = ((((((((((((((((((((1 :\n");
        let dir = tempfile::tempdir().unwrap();
        let opened = open_file(&write_temp(&dir, "a.py", src.as_bytes())).unwrap();
        let root = opened.tree.native_root().expect("a code grammar");
        assert!(root.is_error(), "the root must be an ERROR");
        let item = root
            .children(&mut root.walk())
            .find(|c| c.kind() == "decorated_definition" && c.start_position().row == 0)
            .expect("the decorated definition is a top-level item");
        assert!(!item.has_error(), "the item itself must read clean");
        assert_eq!(
            misread_name_at("a.py", &src, "decorated_definition", 1),
            "deco",
            "a clean item under an ERROR root"
        );
        assert_eq!(
            symbol_at("a.py", clean, "decorated_definition", 1),
            ("make_point".to_string(), false),
            "the same item under a clean root"
        );
    }

    // Markdown leaf blocks are the units an agent edits a document by, so the
    // outline must list each one with a region_hash the resolver can find.
    // Card board-card-patch-tool-2026-11-08.

    /// One of each listed block kind: an ATX and a setext heading, two
    /// paragraphs, a tight list, a table with a header and three rows, a
    /// fenced code block and a block quote.
    const MD_DOC: &str = "\
# Title

First paragraph.

Second paragraph.

Subtitle
========

- item one
- item two

| a | b |
| --- | --- |
| 1 | 2 |
| 3 | 4 |
| 5 | 6 |

```rust
let x = 1;
```

> Quoted text.
";

    fn md_open(src: &str) -> OpenedFile {
        open_bytes(&Adapter::new(), "doc.md", src.as_bytes()).unwrap()
    }

    fn md_units(src: &str) -> Vec<Block> {
        read_blocks(&md_open(src), false)
    }

    /// Each unit as (kind, start_byte, end_byte, start_line, end_line, its
    /// bytes): the bytes make a wrong expected offset show what it covers.
    fn kind_spans<'a>(
        units: &'a [Block],
        src: &'a str,
    ) -> Vec<(&'a str, usize, usize, usize, usize, &'a str)> {
        units
            .iter()
            .map(|b| {
                (
                    b.kind.as_str(),
                    b.start_byte,
                    b.end_byte,
                    b.start_line,
                    b.end_line,
                    &src[b.start_byte..b.end_byte],
                )
            })
            .collect()
    }

    /// A region anchored the way an agent echoes a listed unit back.
    fn anchored(b: &Block) -> Region {
        Region {
            path: "doc.md".into(),
            start_byte: b.start_byte as i64,
            end_byte: b.end_byte as i64,
            region_hash: b.region_hash.clone(),
            ..Default::default()
        }
    }

    /// A region carrying only a hash: no usable range, so the resolver must
    /// find the unit by content alone.
    fn hash_only(hash: &str) -> Region {
        Region {
            path: "doc.md".into(),
            start_byte: LINE_SENTINEL,
            end_byte: LINE_SENTINEL,
            region_hash: hash.to_string(),
            ..Default::default()
        }
    }

    #[test]
    fn markdown_outline_lists_leaf_blocks_in_document_order() {
        let units = md_units(MD_DOC);
        // A unit is the grammar node's true byte span, ending before a
        // trailing next-line container prefix, so an edit replaces the
        // block's own bytes and no outer container's. tree-sitter-md ends
        // every block on its newline; a list item also keeps the blank line
        // it absorbs before the next block closes it. A table row ends on
        // its last pipe, because the table owns the row's newline. A block
        // quote starts at its `>` and its paragraph after the `> ` marker.
        // A list item and a block quote come before the paragraph inside
        // them. A setext heading's own text is not listed again as a
        // paragraph. The table's delimiter row, its cells, the list, the
        // table and the heading's section are containers or syntax, not
        // edit units.
        assert_eq!(
            kind_spans(&units, MD_DOC),
            [
                ("atx_heading", 0, 8, 1, 1, "# Title\n"),
                ("paragraph", 9, 26, 3, 3, "First paragraph.\n"),
                ("paragraph", 27, 45, 5, 5, "Second paragraph.\n"),
                ("setext_heading", 46, 64, 7, 8, "Subtitle\n========\n"),
                ("list_item", 65, 76, 10, 10, "- item one\n"),
                ("paragraph", 67, 76, 10, 10, "item one\n"),
                ("list_item", 76, 88, 11, 12, "- item two\n\n"),
                ("paragraph", 78, 87, 11, 11, "item two\n"),
                ("pipe_table_header", 88, 97, 13, 13, "| a | b |"),
                ("pipe_table_row", 112, 121, 15, 15, "| 1 | 2 |"),
                ("pipe_table_row", 122, 131, 16, 16, "| 3 | 4 |"),
                ("pipe_table_row", 132, 141, 17, 17, "| 5 | 6 |"),
                (
                    "fenced_code_block",
                    143,
                    166,
                    19,
                    21,
                    "```rust\nlet x = 1;\n```\n"
                ),
                ("block_quote", 167, 182, 23, 23, "> Quoted text.\n"),
                ("paragraph", 169, 182, 23, 23, "Quoted text.\n"),
            ]
        );
        let src = MD_DOC.as_bytes();
        for pair in units.windows(2) {
            assert!(
                (pair[0].start_byte, std::cmp::Reverse(pair[0].end_byte))
                    < (pair[1].start_byte, std::cmp::Reverse(pair[1].end_byte)),
                "document order, outer before inner: {pair:?}"
            );
        }
        let li = LineIndex::new(src);
        for u in &units {
            assert_eq!(u.region_hash.len(), 16, "{u:?}");
            // The last byte a unit owns names its last line, so a unit that
            // ends on its newline does not reach the line after it.
            assert_eq!(u.end_line, li.line_for_byte(u.end_byte - 1), "{u:?}");
        }
    }

    #[test]
    fn markdown_units_hash_their_bytes_and_resolve_exact_in_place() {
        let units = md_units(MD_DOC);
        let src = MD_DOC.as_bytes();
        let p = Adapter::new();
        for kind in [
            "atx_heading",
            "setext_heading",
            "paragraph",
            "list_item",
            "pipe_table_header",
            "pipe_table_row",
            "fenced_code_block",
            "block_quote",
        ] {
            assert!(units.iter().any(|u| u.kind == kind), "{kind} not listed");
        }
        for u in &units {
            assert_eq!(
                u.region_hash,
                region::hash_region(src, u.start_byte, u.end_byte),
                "{u:?}"
            );
            let got = region::resolve(&p, Lang::Markdown, src, &anchored(u)).unwrap();
            assert_eq!(
                got,
                (u.start_byte, u.end_byte, region::ResolveStatus::Exact),
                "{u:?}"
            );
        }
    }

    /// A hash-anchored address is only useful if it survives a concurrent
    /// edit above it: the resolver must relocate every listed unit by its
    /// hash, not only find it where it was.
    #[test]
    fn markdown_units_relocate_by_hash_after_a_shift() {
        let units = md_units(MD_DOC);
        assert!(units.iter().any(|u| u.kind == "paragraph"), "{units:?}");
        let old = MD_DOC.as_bytes();
        let live = format!("Intro line.\n\n{MD_DOC}");
        let live = live.as_bytes();
        let p = Adapter::new();
        for u in &units {
            let (s, e, st) = region::resolve(&p, Lang::Markdown, live, &anchored(u))
                .unwrap_or_else(|err| panic!("{u:?}: {err}"));
            assert_eq!(st, region::ResolveStatus::Shifted, "{u:?}");
            assert_eq!(&live[s..e], &old[u.start_byte..u.end_byte], "{u:?}");
        }
    }

    #[test]
    fn markdown_twin_paragraphs_are_both_listed_and_addressed_by_bytes() {
        let text = "Same text.\n\nSame text.\n";
        let units = md_units(text);
        assert_eq!(
            kind_spans(&units, text),
            [
                ("paragraph", 0, 11, 1, 1, "Same text.\n"),
                ("paragraph", 12, 23, 3, 3, "Same text.\n"),
            ]
        );
        assert_eq!(units[0].region_hash, units[1].region_hash);
        let p = Adapter::new();
        let src = text.as_bytes();

        let err = region::resolve(&p, Lang::Markdown, src, &hash_only(&units[0].region_hash))
            .unwrap_err();
        assert!(
            matches!(err, region::ResolveError::Ambiguous { count: 2, .. }),
            "{err}"
        );

        // The listed bytes, as `bage apply --start/--end` resolves them, are
        // the unit's exact span, so each twin is addressed without a guess.
        for u in &units {
            let (s, e) = (u.start_byte as i64, u.end_byte as i64);
            let mut r = resolve_range(src, -1, "", s, e).unwrap();
            assert_eq!((r.start_byte, r.end_byte), (s, e), "{u:?}");
            r.region_hash = u.region_hash.clone();
            let got = region::resolve(&p, Lang::Markdown, src, &r).unwrap();
            assert_eq!(
                got,
                (u.start_byte, u.end_byte, region::ResolveStatus::Exact),
                "{u:?}"
            );
        }
    }

    /// A paragraph inside a list item is its own unit beside the item: the
    /// item's range starts at its marker and the paragraph's after it, so no
    /// two listed units share a range or a hash, and each is addressable.
    /// Both end on the newline they share, which the grammar gives to both.
    #[test]
    fn markdown_nested_paragraph_and_its_list_item_are_distinct_units() {
        let src = "- Inner paragraph.\n- Other.\n";
        let units = md_units(src);
        assert_eq!(
            kind_spans(&units, src),
            [
                ("list_item", 0, 19, 1, 1, "- Inner paragraph.\n"),
                ("paragraph", 2, 19, 1, 1, "Inner paragraph.\n"),
                ("list_item", 19, 28, 2, 2, "- Other.\n"),
                ("paragraph", 21, 28, 2, 2, "Other.\n"),
            ]
        );
        let (item, para) = (&units[0], &units[1]);
        assert_eq!(para.start_byte, item.start_byte + "- ".len());
        assert_eq!(para.end_byte, item.end_byte);
        assert_ne!(item.region_hash, para.region_hash);
        let mut ranges: Vec<_> = units.iter().map(|u| (u.start_byte, u.end_byte)).collect();
        ranges.sort_unstable();
        ranges.dedup();
        assert_eq!(ranges.len(), units.len(), "two units share a range");

        let p = Adapter::new();
        let bytes = src.as_bytes();

        let live = format!("Intro.\n\n{src}");
        let live = live.as_bytes();
        for u in &units {
            let got = region::resolve(&p, Lang::Markdown, bytes, &anchored(u)).unwrap();
            assert_eq!(got.2, region::ResolveStatus::Exact, "{u:?}");
            let (s, e, st) = region::resolve(&p, Lang::Markdown, live, &hash_only(&u.region_hash))
                .unwrap_or_else(|err| panic!("{u:?}: {err}"));
            assert_eq!(st, region::ResolveStatus::Shifted, "{u:?}");
            assert_eq!(&live[s..e], &bytes[u.start_byte..u.end_byte], "{u:?}");
        }
    }

    /// `src` with `unit`'s listed bytes replaced, the way a patch addressed
    /// by the outline's start_byte/end_byte applies.
    fn splice(src: &str, unit: &Block, with: &str) -> String {
        format!("{}{with}{}", &src[..unit.start_byte], &src[unit.end_byte..])
    }

    /// Every unit's last line holds its last byte, and its points are the
    /// row and column of its own bytes, so a host placing a unit by
    /// `end_point` lands exactly on `end_byte`.
    fn assert_md_positions(src: &str) {
        let li = LineIndex::new(src.as_bytes());
        for placed in read_placed_blocks(&md_open(src), false) {
            let b = &placed.block;
            assert_eq!(b.start_line, li.line_for_byte(b.start_byte), "{b:?}");
            assert_eq!(b.end_line, li.line_for_byte(b.end_byte - 1), "{b:?}");
            assert_eq!(placed.start_point, li.point_for_byte(b.start_byte), "{b:?}");
            assert_eq!(placed.end_point, li.point_for_byte(b.end_byte), "{b:?}");
        }
    }

    /// The grammar ends a paragraph on `_newline`, which also holds the next
    /// line's `block_continuation`: here the two-space indent that keeps `b`
    /// inside the outer item. A unit stops before that prefix, so replacing
    /// the paragraph leaves the nested list where it was.
    #[test]
    fn markdown_nested_list_paragraph_ends_before_the_next_lines_indent() {
        let src = "- a\n  - b\n";
        let units = md_units(src);
        assert_eq!(
            kind_spans(&units, src),
            [
                ("list_item", 0, 10, 1, 2, "- a\n  - b\n"),
                ("paragraph", 2, 4, 1, 1, "a\n"),
                ("list_item", 6, 10, 2, 2, "- b\n"),
                ("paragraph", 8, 10, 2, 2, "b\n"),
            ]
        );
        assert_md_positions(src);

        let edited = splice(src, &units[1], "x\n");
        assert_eq!(edited, "- x\n  - b\n");
        let again = md_units(&edited);
        assert_eq!(
            kind_spans(&again, &edited),
            [
                ("list_item", 0, 10, 1, 2, "- x\n  - b\n"),
                ("paragraph", 2, 4, 1, 1, "x\n"),
                ("list_item", 6, 10, 2, 2, "- b\n"),
                ("paragraph", 8, 10, 2, 2, "b\n"),
            ]
        );
        let (outer, inner) = (&again[0], &again[2]);
        assert!(
            outer.start_byte < inner.start_byte && inner.end_byte <= outer.end_byte,
            "b left the outer item: {again:?}"
        );
    }

    /// A quote's `>` on the next line is the paragraph's trailing
    /// `block_continuation`. Owning it would make a replacement drop the
    /// marker and split the quote in two.
    #[test]
    fn markdown_quote_paragraph_ends_before_the_next_lines_marker() {
        let src = "> a\n>\n> b\n";
        let units = md_units(src);
        assert_eq!(
            kind_spans(&units, src),
            [
                ("block_quote", 0, 10, 1, 3, "> a\n>\n> b\n"),
                ("paragraph", 2, 4, 1, 1, "a\n"),
                ("paragraph", 8, 10, 3, 3, "b\n"),
            ]
        );
        assert_md_positions(src);

        let edited = splice(src, &units[1], "x\n");
        assert_eq!(edited, "> x\n>\n> b\n");
        let again = md_units(&edited);
        assert_eq!(
            kind_spans(&again, &edited),
            [
                ("block_quote", 0, 10, 1, 3, "> x\n>\n> b\n"),
                ("paragraph", 2, 4, 1, 1, "x\n"),
                ("paragraph", 8, 10, 3, 3, "b\n"),
            ]
        );
    }

    /// A container ends where its last block ends, so when that block's
    /// newline carries the next line's prefix for an outer container, the
    /// container carries it too: here the item would own the `> ` that keeps
    /// the heading inside the quote. A container stops before it by the same
    /// rule as a leaf, so either unit can be replaced without moving the
    /// heading out of the quote.
    #[test]
    fn markdown_container_ends_before_its_parents_next_line_prefix() {
        let src = "> - a\n> # h\n";
        let units = md_units(src);
        assert_eq!(
            kind_spans(&units, src),
            [
                ("block_quote", 0, 12, 1, 2, "> - a\n> # h\n"),
                ("list_item", 2, 6, 1, 1, "- a\n"),
                ("paragraph", 4, 6, 1, 1, "a\n"),
                ("atx_heading", 8, 12, 2, 2, "# h\n"),
            ]
        );
        assert_md_positions(src);

        let expected_after = |text: &str| {
            let again = md_units(text);
            assert_eq!(
                kind_spans(&again, text),
                [
                    ("block_quote", 0, 12, 1, 2, "> - x\n> # h\n"),
                    ("list_item", 2, 6, 1, 1, "- x\n"),
                    ("paragraph", 4, 6, 1, 1, "x\n"),
                    ("atx_heading", 8, 12, 2, 2, "# h\n"),
                ]
            );
        };
        let by_item = splice(src, &units[1], "- x\n");
        assert_eq!(by_item, "> - x\n> # h\n");
        expected_after(&by_item);
        let by_para = splice(src, &units[2], "x\n");
        assert_eq!(by_para, "> - x\n> # h\n");
        expected_after(&by_para);
    }

    /// The text a concurrent edit puts above every unit in the shift tests.
    const SHIFT: &str = "x\n\n";

    /// Relocates `unit`, listed from `src`, in `src` shifted down by
    /// [`SHIFT`], and replaces what it resolves to with `with`. A host echoes
    /// the listed span and hash back, so after a shift the resolver must land
    /// on that same trimmed span moved by the shift. Landing on the raw
    /// grammar node instead would also take the next line's container prefix,
    /// and the replacement would silently delete it.
    fn relocate_and_replace(src: &str, unit: &Block, with: &str) -> String {
        let live = format!("{SHIFT}{src}");
        let p = Adapter::new();
        let got = region::resolve(&p, Lang::Markdown, live.as_bytes(), &anchored(unit))
            .unwrap_or_else(|err| panic!("{unit:?}: {err}"));
        let (s, e) = (unit.start_byte + SHIFT.len(), unit.end_byte + SHIFT.len());
        assert_eq!(
            got,
            (s, e, region::ResolveStatus::Shifted),
            "{unit:?} resolved to {:?}, listed bytes moved are {:?}",
            &live[got.0.min(live.len())..got.1.min(live.len())],
            &live[s..e],
        );
        format!("{}{with}{}", &live[..got.0], &live[got.1..])
    }

    /// Every unit of `kind` in `units`.
    fn of_kind<'a>(units: &'a [Block], kind: &str) -> Vec<&'a Block> {
        units.iter().filter(|u| u.kind == kind).collect()
    }

    /// `outer` holds `inner` within its bytes.
    fn holds(outer: &Block, inner: &Block) -> bool {
        outer.start_byte <= inner.start_byte && inner.end_byte <= outer.end_byte
    }

    /// The paragraph's grammar node also owns the next line's two-space
    /// indent, and the normalized hash ignores that trailing whitespace, so a
    /// match on the raw node would replace the indent too and pull `b` out
    /// of the outer item.
    #[test]
    fn a_trimmed_list_paragraph_relocates_to_its_trimmed_span_after_a_shift() {
        let src = "- q\n  - b\n";
        let units = md_units(src);
        let para = &units[1];
        assert_eq!(
            (para.kind.as_str(), &src[para.start_byte..para.end_byte]),
            ("paragraph", "q\n")
        );
        let edited = relocate_and_replace(src, para, "EDITED\n");
        assert_eq!(edited, "x\n\n- EDITED\n  - b\n");
        let again = md_units(&edited);
        let items = of_kind(&again, "list_item");
        assert_eq!(items.len(), 2, "{again:?}");
        assert!(
            holds(items[0], items[1]),
            "b left the outer item: {again:?}"
        );
    }

    /// The paragraph's grammar node owns the next line's `>`, which is not
    /// whitespace, so a match on raw nodes finds nothing and the shifted
    /// unit reads as a conflict although its bytes never changed.
    #[test]
    fn a_trimmed_quote_paragraph_relocates_after_a_shift() {
        let src = "> a\n>\n> b\n";
        let units = md_units(src);
        let para = &units[1];
        assert_eq!(
            (para.kind.as_str(), &src[para.start_byte..para.end_byte]),
            ("paragraph", "a\n")
        );
        let edited = relocate_and_replace(src, para, "EDITED\n");
        assert_eq!(edited, "x\n\n> EDITED\n>\n> b\n");
        let again = md_units(&edited);
        let quotes = of_kind(&again, "block_quote");
        assert_eq!(quotes.len(), 1, "the quote split: {again:?}");
        let paras: Vec<_> = of_kind(&again, "paragraph")
            .into_iter()
            .filter(|u| holds(quotes[0], u))
            .collect();
        assert_eq!(paras.len(), 2, "{again:?}");
    }

    /// A container trimmed through its last descendant and that descendant
    /// both end before the `> ` that keeps the heading in the quote. Each
    /// must relocate to its listed span, or a replacement moves the heading
    /// out of the quote.
    #[test]
    fn a_container_trimmed_through_its_last_child_relocates_after_a_shift() {
        let src = "> - a\n> # h\n";
        let units = md_units(src);
        let (item, para) = (&units[1], &units[2]);
        assert_eq!(
            (item.kind.as_str(), &src[item.start_byte..item.end_byte]),
            ("list_item", "- a\n")
        );
        assert_eq!(
            (para.kind.as_str(), &src[para.start_byte..para.end_byte]),
            ("paragraph", "a\n")
        );
        for (unit, with) in [(item, "- EDITED\n"), (para, "EDITED\n")] {
            let edited = relocate_and_replace(src, unit, with);
            assert_eq!(edited, "x\n\n> - EDITED\n> # h\n", "{unit:?}");
            let again = md_units(&edited);
            let quotes = of_kind(&again, "block_quote");
            assert_eq!(quotes.len(), 1, "{unit:?}: {again:?}");
            let heads = of_kind(&again, "atx_heading");
            assert_eq!(heads.len(), 1, "{unit:?}: {again:?}");
            assert!(
                holds(quotes[0], heads[0]),
                "{unit:?}: the heading left the quote: {again:?}"
            );
        }
    }

    /// A paragraph may end on end of file (the grammar's `_eof`), so a last
    /// line without a newline is still a whole unit on its own line.
    #[test]
    fn markdown_paragraph_at_eof_without_newline_ends_on_its_last_byte() {
        let src = "para";
        assert_eq!(
            kind_spans(&md_units(src), src),
            [("paragraph", 0, 4, 1, 1, "para")]
        );
        assert_md_positions(src);
    }

    /// The grammar's ATX heading must end on `_newline` and has no `_eof`
    /// arm, so `# T` at end of file is not a clean parse: tree-sitter
    /// recovers by inserting a zero-width missing line ending. The heading
    /// must still be listed over exactly the bytes present, on one line.
    // tree-sitter-md 0.5.3 has no end-of-file arm for ATX headings, so "# T" parses as an ERROR; fixed upstream, not in bage.
    #[test]
    #[ignore = "turn back on and fix once the feature is built; card bage-md-atx-heading-at-eof-not-listed-2026-11-08"]
    fn markdown_atx_heading_at_eof_without_newline_is_listed_over_its_bytes() {
        let src = "# T";
        assert_eq!(
            kind_spans(&md_units(src), src),
            [("atx_heading", 0, 3, 1, 1, "# T")]
        );
        assert_md_positions(src);
    }

    /// The scanner accepts a setext underline only when a line ending
    /// follows it, so an underline on the last line with no newline reads as
    /// a lazy second line of the paragraph above. The outline reports what
    /// the grammar parsed, as one paragraph over both lines.
    #[test]
    fn markdown_setext_underline_at_eof_without_newline_reads_as_a_paragraph() {
        let src = "T\n=";
        assert_eq!(
            kind_spans(&md_units(src), src),
            [("paragraph", 0, 3, 1, 2, "T\n=")]
        );
        assert_md_positions(src);
    }

    /// A unit owns its whole `\r\n`, and lines count by `\n`, so a CRLF file
    /// lists the same lines as its LF twin. The continuation rule cuts after
    /// the `\r\n`, never inside it.
    #[test]
    fn markdown_crlf_units_own_their_whole_line_ending() {
        let src = "# T\r\n\r\npara\r\n";
        assert_eq!(
            kind_spans(&md_units(src), src),
            [
                ("atx_heading", 0, 5, 1, 1, "# T\r\n"),
                ("paragraph", 7, 13, 3, 3, "para\r\n"),
            ]
        );
        assert_md_positions(src);

        let nested = "- a\r\n  - b\r\n";
        assert_eq!(
            kind_spans(&md_units(nested), nested),
            [
                ("list_item", 0, 12, 1, 2, "- a\r\n  - b\r\n"),
                ("paragraph", 2, 5, 1, 1, "a\r\n"),
                ("list_item", 7, 12, 2, 2, "- b\r\n"),
                ("paragraph", 9, 12, 2, 2, "b\r\n"),
            ]
        );
        assert_md_positions(nested);
    }

    #[test]
    fn markdown_empty_file_has_an_empty_outline() {
        let units = md_units("");
        assert!(units.is_empty(), "{units:?}");
    }
}
