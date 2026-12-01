//! Engine-agnostic parsing port, the concrete syntax tree (CST) DTOs Båge
//! uses to locate byte ranges, and the tree-sitter adapter implementing the
//! port with the native Rust bindings (no FFI shim of our own — the grammar C
//! sources are compiled by each grammar crate).
//!
//! Lifecycle: [`Tree`] owns its native engine tree; dropping the `Tree` frees
//! it (RAII replaces the Go side's idempotent `Close`).

use std::collections::HashMap;
use std::fmt;
use std::path::Path;

use serde::{Deserialize, Serialize};
use tree_sitter as ts;

mod just;

/// Enumerates the source languages the parser may parse.
///
/// There is no `Unknown` variant: an unset language is unrepresentable, and
/// [`Lang::for_path`] is total — anything without a registered grammar
/// resolves to [`Lang::Text`], the grammar-free fallback.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Lang {
    Go,
    TypeScript,
    Tsx,
    JavaScript,
    Python,
    Rust,
    Json,
    Html,
    Css,
    Yaml,
    Toml,
    Xml,
    Makefile,
    Bash,
    Markdown,
    Ruby,
    Dockerfile,
    Sql,
    Ini,
    /// A pip requirements file.
    Requirements,
    Zsh,
    PowerShell,
    /// A Go module file, `go.mod`.
    GoMod,
    /// Protocol Buffers.
    Proto,
    /// reStructuredText.
    Rst,
    /// A justfile, read by bage's own line-based parser: no grammar crate
    /// fits this build.
    Just,
    /// A Svelte component: its scripts and styles are parsed again with
    /// their own grammars.
    Svelte,
    /// A Vue single-file component.
    Vue,
    /// An Astro component or page.
    Astro,
    /// The grammar-free text fallback: the whole file is one node (with line
    /// children). It guarantees any file type (SCSS, .txt, …)
    /// round-trips losslessly and is byte-anchorable even with no registered
    /// grammar.
    Text,
}

impl Lang {
    /// Every language, in the order the enum declares them.
    pub const ALL: [Lang; 30] = [
        Lang::Go,
        Lang::TypeScript,
        Lang::Tsx,
        Lang::JavaScript,
        Lang::Python,
        Lang::Rust,
        Lang::Json,
        Lang::Html,
        Lang::Css,
        Lang::Yaml,
        Lang::Toml,
        Lang::Xml,
        Lang::Makefile,
        Lang::Bash,
        Lang::Markdown,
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
        Lang::Just,
        Lang::Svelte,
        Lang::Vue,
        Lang::Astro,
        Lang::Text,
    ];

    /// Returns the lowercase canonical name of the language.
    pub fn name(self) -> &'static str {
        match self {
            Lang::Go => "go",
            Lang::TypeScript => "typescript",
            Lang::Tsx => "tsx",
            Lang::JavaScript => "javascript",
            Lang::Python => "python",
            Lang::Rust => "rust",
            Lang::Json => "json",
            Lang::Html => "html",
            Lang::Css => "css",
            Lang::Yaml => "yaml",
            Lang::Toml => "toml",
            Lang::Xml => "xml",
            Lang::Makefile => "makefile",
            Lang::Bash => "bash",
            Lang::Markdown => "markdown",
            Lang::Ruby => "ruby",
            Lang::Dockerfile => "dockerfile",
            Lang::Sql => "sql",
            Lang::Ini => "ini",
            Lang::Requirements => "requirements",
            Lang::Zsh => "zsh",
            Lang::PowerShell => "powershell",
            Lang::GoMod => "gomod",
            Lang::Proto => "proto",
            Lang::Rst => "rst",
            Lang::Just => "just",
            Lang::Svelte => "svelte",
            Lang::Vue => "vue",
            Lang::Astro => "astro",
            Lang::Text => "text",
        }
    }

    /// Parses a canonical lowercase language name; `None` when unrecognized.
    pub fn from_name(name: &str) -> Option<Lang> {
        Lang::ALL.into_iter().find(|l| l.name() == name)
    }

    /// Selects a `Lang` from a file path by extension, with build and
    /// config files keyed by basename (Makefile, Dockerfile, Gemfile, go.mod,
    /// .zshrc, requirements files, …). Unknown or grammar-less types resolve
    /// to [`Lang::Text`], so any file can always be opened and losslessly
    /// round-tripped — the function is total. Matching is case-insensitive
    /// on the extension; other dotfiles (".env") are text.
    pub fn for_path(path: &str) -> Lang {
        let base = Path::new(path)
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        match base.as_str() {
            "Makefile" | "makefile" | "GNUmakefile" => return Lang::Makefile,
            "Rakefile" | "Gemfile" | "Podfile" | "Fastfile" | "Brewfile" | "Vagrantfile"
            | "config.ru" => return Lang::Ruby,
            ".zshrc" | ".zshenv" | ".zprofile" => return Lang::Zsh,
            "go.mod" => return Lang::GoMod,
            "justfile" | "Justfile" | ".justfile" => return Lang::Just,
            _ => {}
        }
        if is_requirements_file(path, &base) {
            return Lang::Requirements;
        }
        let ext = extension(&base);
        let by_ext = Lang::for_extension(&ext);
        if by_ext == Lang::Text && is_dockerfile_name(&base, &ext) {
            return Lang::Dockerfile;
        }
        by_ext
    }

    /// The language of a lowercase extension with its dot (`.rs`);
    /// [`Lang::Text`] when none is registered.
    fn for_extension(ext: &str) -> Lang {
        match ext {
            ".go" => Lang::Go,
            ".ts" | ".mts" | ".cts" => Lang::TypeScript,
            ".tsx" => Lang::Tsx,
            ".js" | ".jsx" | ".mjs" | ".cjs" => Lang::JavaScript,
            ".py" | ".pyi" => Lang::Python,
            ".rs" => Lang::Rust,
            ".json" | ".jsonc" | ".webmanifest" => Lang::Json,
            ".html" | ".htm" => Lang::Html,
            ".css" => Lang::Css,
            ".yaml" | ".yml" | ".cff" => Lang::Yaml,
            ".toml" => Lang::Toml,
            ".xml" | ".plist" | ".svg" | ".wxs" | ".wxl" | ".manifest" | ".xsl" => Lang::Xml,
            ".mk" => Lang::Makefile,
            ".sh" | ".bash" => Lang::Bash,
            ".md" | ".markdown" | ".mdx" => Lang::Markdown,
            ".rb" | ".gemspec" | ".rake" | ".podspec" => Lang::Ruby,
            ".dockerfile" => Lang::Dockerfile,
            ".sql" => Lang::Sql,
            ".ini" | ".cfg" => Lang::Ini,
            ".zsh" => Lang::Zsh,
            ".ps1" | ".psm1" | ".psd1" => Lang::PowerShell,
            ".proto" => Lang::Proto,
            ".rst" => Lang::Rst,
            ".just" => Lang::Just,
            ".svelte" => Lang::Svelte,
            ".vue" => Lang::Vue,
            ".astro" => Lang::Astro,
            _ => Lang::Text,
        }
    }

    /// [`Lang::for_path`], checked against the file's bytes where an
    /// extension names several formats: a `.cfg` file is INI only when its
    /// first line that is neither blank nor a comment opens a `[section]`
    /// (HAProxy and GRUB configs do not), and a `.manifest` is XML only when
    /// its first byte past a byte-order mark and white space is `<` (an
    /// AppCache manifest is a list of lines). A file that does not fit is
    /// [`Lang::Text`], so it never parses to a tree of errors.
    pub fn for_file(path: &str, src: &[u8]) -> Lang {
        let lang = Lang::for_path(path);
        let base = Path::new(path)
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let fits = match (lang, extension(&base).as_str()) {
            (Lang::Ini, ".cfg") => opens_an_ini_section(src),
            (Lang::Xml, ".manifest") => starts_with_a_tag(src),
            _ => true,
        };
        if fits { lang } else { Lang::Text }
    }
}

/// The lowercase extension of the file name `base`, with its dot; empty
/// for none. A dotfile (".env") has none.
fn extension(base: &str) -> String {
    match base.rfind('.') {
        Some(i) if i > 0 => base[i..].to_ascii_lowercase(),
        _ => String::new(),
    }
}

/// Whether `base`, whose extension `ext` names no registered format, is a
/// Dockerfile: `Dockerfile` or `Containerfile` in any case, alone or with a
/// further extension (`Dockerfile.dev`). Docker's ignore list and a backup
/// or editor copy (`.bak`, `.orig`, `.rej`, `.swp`, `.swo`, a trailing
/// `~`) are not.
fn is_dockerfile_name(base: &str, ext: &str) -> bool {
    let lower = base.to_ascii_lowercase();
    let named = ["dockerfile", "containerfile"]
        .iter()
        .any(|n| lower == *n || lower.strip_prefix(n).is_some_and(|r| r.starts_with('.')));
    let skipped = matches!(
        ext,
        ".dockerignore" | ".bak" | ".orig" | ".rej" | ".swp" | ".swo"
    ) || lower.ends_with('~');
    named && !skipped
}

/// Whether the first line of `src` that is neither blank nor a comment
/// (`;` or `#`) opens an INI `[section]`.
fn opens_an_ini_section(src: &[u8]) -> bool {
    src.split(|&b| b == b'\n')
        .map(|line| line.trim_ascii())
        .find(|line| !line.is_empty() && !line.starts_with(b";") && !line.starts_with(b"#"))
        .is_some_and(|line| line.starts_with(b"["))
}

/// Whether `src`, past a UTF-8 byte-order mark and white space, starts with
/// `<`.
fn starts_with_a_tag(src: &[u8]) -> bool {
    let src = src.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(src);
    src.trim_ascii_start().starts_with(b"<")
}

/// Whether `path`, whose file name is `base`, is a pip requirements file:
/// `requirements.txt`, `requirements-*.txt`, `requirements_*.txt`, or a
/// `.txt` directly inside a folder named `requirements`, all in any case.
/// Any other `.txt` is prose.
fn is_requirements_file(path: &str, base: &str) -> bool {
    let base = base.to_ascii_lowercase();
    let Some(stem) = base.strip_suffix(".txt") else {
        return false;
    };
    let in_folder = Path::new(path)
        .parent()
        .and_then(Path::file_name)
        .is_some_and(|dir| dir.eq_ignore_ascii_case("requirements"));
    stem == "requirements"
        || stem.starts_with("requirements-")
        || stem.starts_with("requirements_")
        || in_folder
}

impl fmt::Display for Lang {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

/// A zero-based row/column position within a source file. `col` is a byte
/// offset within the row, consistent with tree-sitter's point semantics.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Point {
    /// Zero-based line number.
    pub row: usize,
    /// Zero-based byte offset within the row.
    pub col: usize,
}

/// A half-open `[start, end)` span of byte offsets within a source file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ByteRange {
    /// Inclusive starting byte offset.
    pub start: usize,
    /// Exclusive ending byte offset.
    pub end: usize,
}

/// A single concrete-syntax-tree node addressed by byte range and point.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Node {
    /// The grammar node type (e.g. "function_declaration").
    pub kind: String,
    /// Inclusive starting byte offset of the node.
    pub start_byte: usize,
    /// Exclusive ending byte offset of the node.
    pub end_byte: usize,
    /// Row/column position of `start_byte`.
    pub start_point: Point,
    /// Row/column position of `end_byte`.
    pub end_point: Point,
    /// Whether the node is a named node (vs. an anonymous token).
    pub named: bool,
    /// Whether the node is a MISSING node — a zero-width node the parser
    /// inserts to recover from a syntax error (e.g. an absent closing brace).
    /// A MISSING node has a normal `kind`, so this flag is the only way to
    /// distinguish it from a genuine token; parse-health diagnostics surface
    /// it alongside ERROR-kind nodes (SPEC §10.5).
    pub missing: bool,
    /// Direct child nodes in source order.
    pub children: Vec<Node>,
}

impl Node {
    /// Visits the node and every descendant in depth-first source order.
    pub fn walk(&self, f: &mut impl FnMut(&Node)) {
        f(self);
        for c in &self.children {
            c.walk(f);
        }
    }
}

/// A parsed concrete syntax tree together with the source bytes it was
/// parsed from.
///
/// `root` and `source` are fully materialized and engine-independent.
/// `native` is the engine's tree, retained so the adapter can reuse it for
/// incremental reparsing and changed-range queries; it is `None` for
/// grammar-free text trees. Dropping the `Tree` frees the native tree.
#[derive(Debug)]
pub struct Tree {
    /// Root node of the tree.
    pub root: Node,
    /// The byte slice the tree was parsed from.
    pub source: Vec<u8>,
    /// Engine-owned native tree, when one exists.
    native: Option<ts::Tree>,
    /// The regions of a component file parsed with another grammar.
    embedded: Vec<Embedded>,
}

/// A region of a component file (a script, a style, Astro's frontmatter)
/// written in another language and parsed with that language's grammar, on
/// its own bytes.
#[derive(Debug)]
pub(crate) struct Embedded {
    /// The region's language.
    pub(crate) lang: Lang,
    /// Where the region starts in the whole file.
    pub(crate) start_byte: usize,
    /// The row and byte column of `start_byte` in the whole file.
    pub(crate) start_point: Point,
    /// The region parsed alone: its offsets count from `start_byte`.
    pub(crate) tree: Tree,
}

impl Tree {
    /// Whether the tree carries an engine tree. `false` identifies the
    /// grammar-free text fallback and a justfile, which bage's own parser
    /// reads (some real grammars also use a "document" root, so root kind
    /// tells none of them apart).
    pub fn has_native(&self) -> bool {
        self.native.is_some()
    }

    /// The engine's root node, when a native tree exists. Crate-internal
    /// read-only passes use it for what the materialized [`Node`] does not
    /// carry — the grammar's FIELD names, which say which child is a
    /// declaration's name and which is its return type.
    pub(crate) fn native_root(&self) -> Option<ts::Node<'_>> {
        self.native.as_ref().map(ts::Tree::root_node)
    }

    /// The regions of a component file that were parsed with another
    /// grammar; empty for every other file.
    pub(crate) fn embedded(&self) -> &[Embedded] {
        &self.embedded
    }
}

/// Describes a single text edit for incremental reparsing, in the shape
/// tree-sitter expects: byte offsets plus the corresponding points. Offsets
/// are `usize`, so the Go side's negative-offset validation is
/// unrepresentable here.
#[derive(Debug, Clone, Copy, Default)]
pub struct InputEdit {
    pub start_byte: usize,
    pub old_end_byte: usize,
    pub new_end_byte: usize,
    pub start_point: Point,
    pub old_end_point: Point,
    pub new_end_point: Point,
}

/// Errors from the parsing port.
#[derive(Debug, thiserror::Error)]
pub enum ParseError {
    #[error("treesitter: unsupported language: {lang}")]
    UnsupportedLang { lang: Lang },
    #[error("treesitter: set language {lang}: {message}")]
    SetLanguage { lang: Lang, message: String },
    #[error("treesitter: parse {lang} returned no tree")]
    NoTree { lang: Lang },
    #[error("treesitter: old tree has no native handle")]
    NoNativeHandle,
}

/// The engine-agnostic contract for parsing source into a [`Tree`] and
/// reparsing incrementally. The rest of Båge depends only on this trait.
pub trait ParserPort: Send + Sync {
    /// Parses `src` under `lang` into a fresh tree.
    fn parse(&self, lang: Lang, src: &[u8]) -> Result<Tree, ParseError>;
    /// Reparses `src` under `lang`, reusing `old` after applying `edit`.
    fn parse_incremental(
        &self,
        lang: Lang,
        src: &[u8],
        old: &mut Tree,
        edit: InputEdit,
    ) -> Result<Tree, ParseError>;
    /// Reports the byte ranges that differ between `old` and `new`; empty
    /// when either tree has no native handle (callers fall back to a full
    /// reparse).
    fn changed_ranges(&self, old: &Tree, new: &Tree) -> Vec<ByteRange>;
}

/// A [`ParserPort`] backed by the native tree-sitter bindings. It caches one
/// `ts::Language` per supported language for its lifetime.
pub struct Adapter {
    langs: HashMap<Lang, ts::Language>,
}

impl Default for Adapter {
    fn default() -> Self {
        Self::new()
    }
}

impl Adapter {
    /// Constructs an adapter with every resolved grammar registered, making
    /// it polyglot. TypeScript and TSX both come from the
    /// tree-sitter-typescript crate via its two distinct language constants.
    pub fn new() -> Adapter {
        let langs: [(Lang, ts::Language); 28] = [
            (Lang::Go, tree_sitter_go::LANGUAGE.into()),
            (
                Lang::TypeScript,
                tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into(),
            ),
            (Lang::Tsx, tree_sitter_typescript::LANGUAGE_TSX.into()),
            (Lang::JavaScript, tree_sitter_javascript::LANGUAGE.into()),
            (Lang::Python, tree_sitter_python::LANGUAGE.into()),
            (Lang::Rust, tree_sitter_rust::LANGUAGE.into()),
            (Lang::Json, tree_sitter_json::LANGUAGE.into()),
            (Lang::Html, tree_sitter_html::LANGUAGE.into()),
            (Lang::Css, tree_sitter_css::LANGUAGE.into()),
            (Lang::Yaml, tree_sitter_yaml::LANGUAGE.into()),
            (Lang::Toml, tree_sitter_toml_ng::LANGUAGE.into()),
            (Lang::Xml, tree_sitter_xml::LANGUAGE_XML.into()),
            (Lang::Makefile, tree_sitter_make::LANGUAGE.into()),
            (Lang::Bash, tree_sitter_bash::LANGUAGE.into()),
            (Lang::Markdown, tree_sitter_md::LANGUAGE.into()),
            (Lang::Ruby, tree_sitter_ruby::LANGUAGE.into()),
            (Lang::Dockerfile, tree_sitter_containerfile::LANGUAGE.into()),
            (Lang::Sql, tree_sitter_sequel::LANGUAGE.into()),
            (Lang::Ini, tree_sitter_ini::LANGUAGE.into()),
            (
                Lang::Requirements,
                tree_sitter_requirements::LANGUAGE.into(),
            ),
            (Lang::Zsh, tree_sitter_zsh::LANGUAGE.into()),
            (Lang::PowerShell, tree_sitter_powershell::LANGUAGE.into()),
            (Lang::GoMod, tree_sitter_gomod_orchard::LANGUAGE.into()),
            (Lang::Proto, tree_sitter_proto::LANGUAGE.into()),
            (Lang::Rst, tree_sitter_rst::LANGUAGE.into()),
            (Lang::Svelte, tree_sitter_svelte_ng::LANGUAGE.into()),
            (Lang::Vue, tree_sitter_vue_next::LANGUAGE.into()),
            (Lang::Astro, tree_sitter_astro_next::LANGUAGE.into()),
        ];
        Adapter {
            langs: langs.into_iter().collect(),
        }
    }

    /// Returns the cached grammar for `lang`; `Lang::Text` has none.
    fn language(&self, lang: Lang) -> Option<&ts::Language> {
        self.langs.get(&lang)
    }

    fn new_parser(&self, lang: Lang) -> Result<ts::Parser, ParseError> {
        let l = self
            .language(lang)
            .ok_or(ParseError::UnsupportedLang { lang })?;
        let mut p = ts::Parser::new();
        p.set_language(l).map_err(|e| ParseError::SetLanguage {
            lang,
            message: e.to_string(),
        })?;
        Ok(p)
    }
}

impl Adapter {
    /// Builds the [`Tree`] of a native parse of `src`. A component file's
    /// embedded regions are parsed afresh with their own grammars; they are
    /// small, so an edit reparses them whole.
    fn finish(&self, lang: Lang, src: &[u8], tree: ts::Tree) -> Result<Tree, ParseError> {
        let root = convert(tree.root_node());
        let mut embedded = Vec::new();
        for (inner, region) in embedded_regions(lang, &root, src) {
            embedded.push(Embedded {
                lang: inner,
                start_byte: region.start_byte,
                start_point: region.start_point,
                tree: self.parse(inner, &src[region.start_byte..region.end_byte])?,
            });
        }
        Ok(Tree {
            root,
            source: src.to_vec(),
            native: Some(tree),
            embedded,
        })
    }
}

/// The regions of a Svelte, Vue or Astro file that bage parses with another
/// grammar, and that grammar: each script in JavaScript or TypeScript, each
/// style in plain CSS, and Astro's frontmatter, which is TypeScript. A
/// script's `lang` attribute names its language (`ts` is TypeScript; none
/// is JavaScript, and TypeScript in Astro). A script or style in any other
/// language (`lang="coffee"`, `lang="scss"`), and a script whose `type` is
/// no JavaScript type (`application/ld+json`, a template), is parsed by
/// nothing more.
fn embedded_regions<'n>(lang: Lang, root: &'n Node, src: &[u8]) -> Vec<(Lang, &'n Node)> {
    let mut out = Vec::new();
    if !matches!(lang, Lang::Svelte | Lang::Vue | Lang::Astro) {
        return out;
    }
    let mut open = vec![root];
    while let Some(n) = open.pop() {
        for c in n.children.iter().rev() {
            let inner = match c.kind.as_str() {
                "frontmatter" => Some(Lang::TypeScript),
                "script_element" if !is_script_type(attribute(c, src, "type")) => None,
                "script_element" => match attribute(c, src, "lang") {
                    Some("ts" | "typescript") => Some(Lang::TypeScript),
                    Some("tsx") => Some(Lang::Tsx),
                    Some("js" | "javascript" | "jsx") => Some(Lang::JavaScript),
                    None if lang == Lang::Astro => Some(Lang::TypeScript),
                    None => Some(Lang::JavaScript),
                    Some(_) => None,
                },
                "style_element" => {
                    matches!(attribute(c, src, "lang"), None | Some("css")).then_some(Lang::Css)
                }
                _ => {
                    open.push(c);
                    continue;
                }
            };
            let body = c
                .children
                .iter()
                .find(|b| matches!(b.kind.as_str(), "raw_text" | "frontmatter_js_block"));
            if let (Some(inner), Some(body)) = (inner, body) {
                out.push((inner, body));
            }
        }
    }
    out.sort_by_key(|(_, body)| body.start_byte);
    out
}

/// Whether a script's `type` attribute, when it has one, names JavaScript:
/// a JavaScript MIME type, `module`, or empty, in any case.
fn is_script_type(ty: Option<&str>) -> bool {
    let Some(ty) = ty else { return true };
    let ty = ty.trim().to_ascii_lowercase();
    matches!(
        ty.as_str(),
        "" | "module"
            | "text/javascript"
            | "application/javascript"
            | "text/ecmascript"
            | "application/ecmascript"
            | "application/x-javascript"
            | "text/jsx"
            | "text/typescript"
            | "application/typescript"
    )
}

/// The value of the attribute `name` on element `el`'s start tag.
fn attribute<'s>(el: &Node, src: &'s [u8], name: &str) -> Option<&'s str> {
    let text = |n: &Node| std::str::from_utf8(&src[n.start_byte..n.end_byte]).ok();
    let tag = el.children.iter().find(|c| c.kind == "start_tag")?;
    tag.children
        .iter()
        .filter(|a| a.kind == "attribute")
        .find(|a| {
            a.children
                .iter()
                .any(|k| k.kind == "attribute_name" && text(k) == Some(name))
        })
        .and_then(|a| {
            a.children.iter().find_map(|v| match v.kind.as_str() {
                "attribute_value" => text(v),
                "quoted_attribute_value" => v
                    .children
                    .iter()
                    .find(|x| x.kind == "attribute_value")
                    .and_then(text),
                _ => None,
            })
        })
}

/// Every tree-sitter parse in the crate goes through here, so a test can count
/// them: a file is parsed once and every read-only surface reads that tree.
pub(crate) fn native_parse(
    p: &mut ts::Parser,
    src: &[u8],
    old: Option<&ts::Tree>,
) -> Option<ts::Tree> {
    #[cfg(test)]
    parse_count::bump();
    p.parse(src, old)
}

/// Native parses made on the current thread. Tests run one per thread, so a
/// test reads only its own parses.
#[cfg(test)]
pub(crate) mod parse_count {
    use std::cell::Cell;

    thread_local! {
        static PARSES: Cell<usize> = const { Cell::new(0) };
    }

    pub(crate) fn bump() {
        PARSES.with(|n| n.set(n.get() + 1));
    }

    /// The parses made on this thread so far.
    pub(crate) fn get() -> usize {
        PARSES.with(Cell::get)
    }
}

impl ParserPort for Adapter {
    fn parse(&self, lang: Lang, src: &[u8]) -> Result<Tree, ParseError> {
        match lang {
            Lang::Text => return Ok(text_tree(src)),
            Lang::Just => return Ok(just::parse(src)),
            _ => {}
        }
        let mut p = self.new_parser(lang)?;
        let tree = native_parse(&mut p, src, None).ok_or(ParseError::NoTree { lang })?;
        self.finish(lang, src, tree)
    }

    fn parse_incremental(
        &self,
        lang: Lang,
        src: &[u8],
        old: &mut Tree,
        edit: InputEdit,
    ) -> Result<Tree, ParseError> {
        // No native tree to reuse; a fresh parse is correct (just not
        // incrementally optimized) for grammar-free text and a justfile.
        if matches!(lang, Lang::Text | Lang::Just) {
            return self.parse(lang, src);
        }
        let mut p = self.new_parser(lang)?;
        let old_ts = old.native.as_mut().ok_or(ParseError::NoNativeHandle)?;
        old_ts.edit(&to_ts_input_edit(edit));
        let tree = native_parse(&mut p, src, Some(old_ts)).ok_or(ParseError::NoTree { lang })?;
        self.finish(lang, src, tree)
    }

    fn changed_ranges(&self, old: &Tree, new: &Tree) -> Vec<ByteRange> {
        match (&old.native, &new.native) {
            (Some(o), Some(n)) => o
                .changed_ranges(n)
                .map(|r| ByteRange {
                    start: r.start_byte,
                    end: r.end_byte,
                })
                .collect(),
            _ => Vec::new(),
        }
    }
}

/// Builds a grammar-free tree: a named "document" node spanning the whole
/// source, with one named "line" child per source line. Each line node
/// includes its terminating `\n` (the newline is kept WITH the line it ends),
/// so concatenating the children's byte ranges reproduces the source EXACTLY
/// — gap-free and overlap-free. This gives coarse-but-useful, byte-anchorable
/// nodes for any file type with no registered grammar while still
/// round-tripping losslessly. An empty file yields a document node with no
/// children. `native` is `None`, so `changed_ranges` degrades to empty
/// (callers fall back to a full reparse) — correct, not optimized.
fn text_tree(src: &[u8]) -> Tree {
    Tree {
        root: Node {
            kind: "document".to_string(),
            start_byte: 0,
            end_byte: src.len(),
            start_point: Point { row: 0, col: 0 },
            end_point: text_end_point(src),
            named: true,
            missing: false,
            children: text_lines(src),
        },
        source: src.to_vec(),
        native: None,
        embedded: Vec::new(),
    }
}

/// Splits `src` into one "line" node per source line. A line spans from its
/// first byte through and INCLUDING its terminating `\n`; trailing content
/// with no final newline becomes a final line node without one. A source that
/// ends on `\n` (or is empty) produces NO phantom empty trailing line. The
/// returned nodes partition `[0, src.len())` contiguously, so concatenating
/// their byte ranges is lossless.
fn text_lines(src: &[u8]) -> Vec<Node> {
    let mut lines = Vec::new();
    let mut line_start = 0;
    let mut row = 0;
    for (i, &b) in src.iter().enumerate() {
        if b != b'\n' {
            continue;
        }
        lines.push(Node {
            kind: "line".to_string(),
            start_byte: line_start,
            end_byte: i + 1,
            start_point: Point { row, col: 0 },
            end_point: Point {
                row: row + 1,
                col: 0,
            },
            named: true,
            missing: false,
            children: Vec::new(),
        });
        line_start = i + 1;
        row += 1;
    }
    if line_start < src.len() {
        lines.push(Node {
            kind: "line".to_string(),
            start_byte: line_start,
            end_byte: src.len(),
            start_point: Point { row, col: 0 },
            end_point: Point {
                row,
                col: src.len() - line_start,
            },
            named: true,
            missing: false,
            children: Vec::new(),
        });
    }
    lines
}

/// Returns the row/col one past the last byte of `src`, matching tree-sitter
/// point semantics (row = newline count, col = bytes after the last newline).
fn text_end_point(src: &[u8]) -> Point {
    let mut p = Point { row: 0, col: 0 };
    for &b in src {
        if b == b'\n' {
            p.row += 1;
            p.col = 0;
        } else {
            p.col += 1;
        }
    }
    p
}

/// Eagerly materializes a native node and its descendants into the
/// engine-independent [`Node`] DTO so the result outlives the native tree.
///
/// One pre-order pass with a tree cursor, which steps to a first child, a
/// next sibling or a parent in constant time; indexing children by position
/// would cost a walk along the siblings per child, quadratic in a wide node
/// such as a long JSON array. `open` holds the nodes whose children are still
/// being read, so depth costs heap, never thread stack.
fn convert(root: ts::Node<'_>) -> Node {
    let mut cursor = root.walk();
    let mut open = vec![new_node(&root)];
    let mut descend = true;
    loop {
        if descend && cursor.goto_first_child() {
            open.push(new_node(&cursor.node()));
            continue;
        }
        // The cursor's node is complete: a leaf, or every child attached.
        if open.len() == 1 {
            break;
        }
        let done = open.pop().expect("a child is open");
        open.last_mut()
            .expect("its parent is open")
            .children
            .push(done);
        descend = cursor.goto_next_sibling();
        if descend {
            open.push(new_node(&cursor.node()));
        } else {
            cursor.goto_parent();
        }
    }
    open.pop().expect("the root stays open")
}

/// Builds a childless [`Node`] DTO from a native node.
fn new_node(n: &ts::Node<'_>) -> Node {
    Node {
        kind: n.kind().to_string(),
        start_byte: n.start_byte(),
        end_byte: n.end_byte(),
        start_point: to_point(n.start_position()),
        end_point: to_point(n.end_position()),
        named: n.is_named(),
        missing: n.is_missing(),
        children: Vec::with_capacity(n.child_count() as usize),
    }
}

/// Converts a native point to the DTO point.
fn to_point(p: ts::Point) -> Point {
    Point {
        row: p.row,
        col: p.column,
    }
}

/// Converts the DTO edit into the native edit shape.
fn to_ts_input_edit(e: InputEdit) -> ts::InputEdit {
    ts::InputEdit {
        start_byte: e.start_byte,
        old_end_byte: e.old_end_byte,
        new_end_byte: e.new_end_byte,
        start_position: ts::Point {
            row: e.start_point.row,
            column: e.start_point.col,
        },
        old_end_position: ts::Point {
            row: e.old_end_point.row,
            column: e.old_end_point.col,
        },
        new_end_position: ts::Point {
            row: e.new_end_point.row,
            column: e.new_end_point.col,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lang_for_path_is_total() {
        let cases: &[(&str, Lang)] = &[
            ("main.go", Lang::Go),
            ("src/app.ts", Lang::TypeScript),
            ("src/App.tsx", Lang::Tsx),
            ("a.mjs", Lang::JavaScript),
            ("x.PY", Lang::Python),
            ("lib.rs", Lang::Rust),
            ("data.json", Lang::Json),
            ("index.html", Lang::Html),
            ("style.css", Lang::Css),
            ("c.yml", Lang::Yaml),
            ("Cargo.toml", Lang::Toml),
            ("pom.xml", Lang::Xml),
            ("Makefile", Lang::Makefile),
            ("rules.mk", Lang::Makefile),
            ("run.sh", Lang::Bash),
            ("README.md", Lang::Markdown),
            // Fallback-to-text cases: dotfiles, no extension, no grammar.
            (".env", Lang::Text),
            ("notes.txt", Lang::Text),
            ("style.scss", Lang::Text),
            // A source language bage has no grammar for is an unknown file,
            // so the caller decides whether to refuse it.
            ("A.java", Lang::Text),
            ("h.h", Lang::Text),
            ("u.c", Lang::Text),
            ("v.hpp", Lang::Text),
            ("w.cpp", Lang::Text),
            ("p.cs", Lang::Text),
            ("noext", Lang::Text),
            ("", Lang::Text),
            ("dir/sub/file.go", Lang::Go),
        ];
        for (path, want) in cases {
            assert_eq!(Lang::for_path(path), *want, "path {path:?}");
        }
    }

    /// Reads a file under `testdata/grammars`.
    fn testdata(name: &str) -> Vec<u8> {
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/testdata/grammars/");
        std::fs::read(format!("{path}{name}")).unwrap_or_else(|e| panic!("{name}: {e}"))
    }

    /// The kinds of every ERROR and MISSING node under `n`.
    fn defects(n: &Node) -> Vec<String> {
        let mut out = Vec::new();
        n.walk(&mut |c| {
            if c.kind == "ERROR" || c.missing {
                out.push(format!("{} at {}..{}", c.kind, c.start_byte, c.end_byte));
            }
        });
        out
    }

    #[test]
    fn known_formats_map_to_the_grammar_they_are_written_in() {
        let cases: &[(&str, Lang)] = &[
            ("settings.jsonc", Lang::Json),
            ("site.webmanifest", Lang::Json),
            ("CITATION.cff", Lang::Yaml),
            ("Info.plist", Lang::Xml),
            ("icon.svg", Lang::Xml),
            ("Product.wxs", Lang::Xml),
            ("Strings.wxl", Lang::Xml),
            ("app.manifest", Lang::Xml),
            ("style.xsl", Lang::Xml),
            ("page.mdx", Lang::Markdown),
        ];
        for (name, want) in cases {
            assert_eq!(Lang::for_path(name), *want, "{name}");
            let src = testdata(name);
            let tree = Adapter::new().parse(*want, &src).unwrap();
            assert_eq!(defects(&tree.root), Vec::<String>::new(), "{name}");
        }
    }

    #[test]
    fn light_language_names_map_to_their_grammars() {
        let cases: &[(&str, &str)] = &[
            ("lib/greeter.rb", "ruby"),
            ("Rakefile", "ruby"),
            ("Gemfile", "ruby"),
            ("ios/Podfile", "ruby"),
            ("fastlane/Fastfile", "ruby"),
            ("Brewfile", "ruby"),
            ("Vagrantfile", "ruby"),
            ("bage.gemspec", "ruby"),
            ("lib/tasks/db.rake", "ruby"),
            ("Pods.podspec", "ruby"),
            ("config.ru", "ruby"),
            ("Dockerfile", "dockerfile"),
            ("Dockerfile.dev", "dockerfile"),
            ("app.Dockerfile", "dockerfile"),
            ("Containerfile", "dockerfile"),
            ("Containerfile.prod", "dockerfile"),
            ("db/schema.sql", "sql"),
            ("php.ini", "ini"),
            ("pip.cfg", "ini"),
            ("setup.cfg", "ini"),
            ("tox.ini", "ini"),
            ("requirements.txt", "requirements"),
            ("requirements-dev.txt", "requirements"),
            ("requirements_test.txt", "requirements"),
            ("requirements/base.txt", "requirements"),
            ("Requirements.txt", "requirements"),
            ("requirements.TXT", "requirements"),
            ("REQUIREMENTS-dev.txt", "requirements"),
            ("prompt.zsh", "zsh"),
            (".zshrc", "zsh"),
            ("home/.zshenv", "zsh"),
            (".zprofile", "zsh"),
            ("build.ps1", "powershell"),
            ("Tools.psm1", "powershell"),
            ("Tools.psd1", "powershell"),
            ("go.mod", "gomod"),
            ("api/v1/user.proto", "proto"),
            ("docs/guide.rst", "rst"),
            ("justfile", "just"),
            ("Justfile", "just"),
            ("tools/.justfile", "just"),
            ("ci/deploy.just", "just"),
            // Near misses stay text.
            (".editorconfig", "text"),
            ("justfile.bak", "text"),
            ("src/lib/Counter.svelte", "svelte"),
            ("src/components/Counter.vue", "vue"),
            ("src/pages/index.astro", "astro"),
            ("notes.txt", "text"),
            ("requirements/sub/base.txt", "text"),
            ("requirements.lock", "text"),
            ("go.work", "text"),
            ("Rakefile.bak", "text"),
        ];
        for (path, want) in cases {
            assert_eq!(Lang::for_path(path).name(), *want, "{path}");
        }
    }

    /// A Dockerfile name with a further extension is a Dockerfile unless
    /// that extension names a known format or a backup, or the file is
    /// docker's ignore list. The base name matches in any case.
    #[test]
    fn a_known_extension_or_a_backup_wins_over_a_dockerfile_name() {
        let cases: &[(&str, &str)] = &[
            ("Dockerfile", "dockerfile"),
            ("dockerfile", "dockerfile"),
            ("containerfile", "dockerfile"),
            ("Dockerfile.dev", "dockerfile"),
            ("dockerfile.prod", "dockerfile"),
            ("Containerfile.arm64", "dockerfile"),
            ("Dockerfile.md", "markdown"),
            ("Dockerfile.json", "json"),
            ("Dockerfile.yaml", "yaml"),
            ("Containerfile.toml", "toml"),
            ("Dockerfile.sh", "bash"),
            ("Dockerfile.dockerignore", "text"),
            ("Dockerfile.bak", "text"),
            ("Dockerfile.orig", "text"),
            ("Dockerfile.rej", "text"),
            ("Dockerfile.swp", "text"),
            ("Dockerfile.dev.bak", "text"),
            ("Dockerfile~", "text"),
            ("Dockerfile.dev~", "text"),
        ];
        for (path, want) in cases {
            assert_eq!(Lang::for_path(path).name(), *want, "{path}");
        }
    }

    /// `.cfg` and `.manifest` name many formats. A `.cfg` is INI only
    /// when its first line that is neither blank nor a comment opens a
    /// section; a `.manifest` is XML only when it starts with `<`. Any
    /// other such file is text, so it does not parse to a tree of errors.
    #[test]
    fn a_broad_extension_takes_its_grammar_only_when_the_content_fits() {
        let haproxy = b"global\n    log 127.0.0.1 local0\n\nfrontend web\n    bind *:80\n";
        let grub = b"set timeout=5\nmenuentry 'Linux' {\n  linux /vmlinuz\n}\n";
        let cases: &[(&str, &[u8], &str)] = &[
            ("haproxy.cfg", haproxy, "text"),
            ("boot/grub/grub.cfg", grub, "text"),
            ("setup.cfg", b"[metadata]\nname = bage\n", "ini"),
            (
                "pip.cfg",
                b"; pip\n# settings\n\n[global]\ntimeout = 60\n",
                "ini",
            ),
            ("empty.cfg", b"", "text"),
            ("tox.ini", b"envlist = py3\n", "ini"),
            (
                "offline.manifest",
                b"CACHE MANIFEST\n# v1\nindex.html\n",
                "text",
            ),
            (
                "app.manifest",
                b"\xEF\xBB\xBF\n  <?xml version=\"1.0\"?>\n<a/>\n",
                "xml",
            ),
            ("main.go", b"package main\n", "go"),
        ];
        for (path, src, want) in cases {
            assert_eq!(Lang::for_file(path, src).name(), *want, "{path}");
        }
        let manifest = testdata("app.manifest");
        assert_eq!(Lang::for_file("app.manifest", &manifest), Lang::Xml);
    }

    #[test]
    fn light_language_testdata_parses_clean() {
        for name in [
            "greeter.rb",
            "Podfile",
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
            let lang = Lang::for_path(name);
            assert_ne!(lang, Lang::Text, "{name}");
            let tree = Adapter::new().parse(lang, &testdata(name)).unwrap();
            assert_eq!(defects(&tree.root), Vec::<String>::new(), "{name}");
        }
    }

    /// go.work shares go.mod's shape but adds `use`, which the go.mod
    /// grammar does not know: a go.work file stays text. The sample is kept
    /// as `go.work.txt`, as the repository ignores every `go.work`.
    #[test]
    fn the_go_mod_grammar_misreads_go_work() {
        let gomod = Lang::from_name("gomod").expect("gomod is registered");
        let tree = Adapter::new()
            .parse(gomod, &testdata("go.work.txt"))
            .unwrap();
        assert_ne!(defects(&tree.root), Vec::<String>::new());
    }

    /// A heredoc whose end word is longer than the scanner's saved state once
    /// wrote past its buffer or aborted. Parsing it, and reparsing it after
    /// an edit (which restores the saved state), must succeed.
    #[test]
    fn a_ruby_heredoc_with_a_300_byte_end_word_parses() {
        let ruby = Lang::from_name("ruby").expect("ruby is registered");
        let word = "E".repeat(300);
        let src = format!("x = <<~{word}\n  body\n{word}\ny = 1\n");
        let a = Adapter::new();
        let mut tree = a.parse(ruby, src.as_bytes()).unwrap();
        assert_eq!(tree.root.end_byte, src.len());
        assert_eq!(defects(&tree.root), Vec::<String>::new());
        let edited = src.replace("y = 1", "y = 22");
        let at = src.find("y = 1").unwrap() + 4;
        let row = src[..at].matches('\n').count();
        let col = at - src[..at].rfind('\n').map_or(0, |i| i + 1);
        let edit = InputEdit {
            start_byte: at,
            old_end_byte: at + 1,
            new_end_byte: at + 2,
            start_point: Point { row, col },
            old_end_point: Point { row, col: col + 1 },
            new_end_point: Point { row, col: col + 2 },
        };
        let again = a
            .parse_incremental(ruby, edited.as_bytes(), &mut tree, edit)
            .unwrap();
        assert_eq!(again.root.end_byte, edited.len());
        assert_eq!(defects(&again.root), Vec::<String>::new());
    }

    #[test]
    fn parse_polyglot_all_grammars() {
        let snippets: &[(Lang, &[u8])] = &[
            (Lang::Go, b"package main\n\nfunc main() {}\n"),
            (Lang::TypeScript, b"const x: number = 1;\n"),
            (Lang::Tsx, b"const e = <div a={1} />;\n"),
            (Lang::JavaScript, b"function f() { return 1; }\n"),
            (Lang::Python, b"def f():\n    return 1\n"),
            (Lang::Rust, b"fn main() { println!(\"hi\"); }\n"),
            (Lang::Json, b"{\"a\": [1, 2]}\n"),
            (Lang::Html, b"<html><body>hi</body></html>\n"),
            (Lang::Css, b"body { color: red; }\n"),
            (Lang::Yaml, b"a: 1\nb:\n  - x\n"),
            (Lang::Toml, b"[a]\nb = 1\n"),
            (Lang::Xml, b"<a><b>x</b></a>\n"),
            (Lang::Makefile, b"all:\n\techo hi\n"),
            (Lang::Bash, b"echo hi\n"),
            (Lang::Markdown, b"# Title\n\nbody\n"),
            (Lang::Ruby, b"def f\n  1\nend\n"),
            (Lang::Dockerfile, b"FROM alpine\nRUN true\n"),
            (Lang::Sql, b"SELECT 1;\n"),
            (Lang::Ini, b"[a]\nb = 1\n"),
            (Lang::Requirements, b"requests==2.32.3\n"),
            (Lang::Zsh, b"f() { print hi }\n"),
            (Lang::PowerShell, b"function F { 1 }\n"),
            (Lang::GoMod, b"module a\n\ngo 1.25\n"),
            (Lang::Proto, b"syntax = \"proto3\";\nmessage M {}\n"),
            (Lang::Rst, b"Title\n=====\n\nbody\n"),
            (Lang::Just, b"build:\n    cargo build\n"),
        ];
        let a = Adapter::new();
        for (lang, src) in snippets {
            let tree = a
                .parse(*lang, src)
                .unwrap_or_else(|e| panic!("{lang}: {e}"));
            assert_eq!(tree.root.start_byte, 0, "{lang}");
            assert_eq!(tree.root.end_byte, src.len(), "{lang} root spans source");
            assert!(!tree.root.children.is_empty(), "{lang} has children");
            assert_eq!(tree.source, *src, "{lang}");
        }
    }

    #[test]
    fn text_fallback_lossless() {
        let a = Adapter::new();
        let inputs: &[&[u8]] = &[
            b"",
            b"one line no newline",
            b"a\nb\n",
            b"a\nb",
            b"\n\n\n",
            b"\xEF\xBB\xBF mixed \r\n bytes \xff\x00\n tail",
        ];
        for src in inputs {
            let tree = a.parse(Lang::Text, src).unwrap();
            assert_eq!(tree.root.kind, "document");
            assert_eq!(tree.root.end_byte, src.len());
            // Children partition [0, len) contiguously — losslessness.
            let mut pos = 0;
            for line in &tree.root.children {
                assert_eq!(line.kind, "line");
                assert_eq!(line.start_byte, pos, "gap-free for {src:?}");
                assert!(line.end_byte > line.start_byte);
                pos = line.end_byte;
            }
            assert_eq!(pos, src.len(), "covers source for {src:?}");
            if src.is_empty() {
                assert!(tree.root.children.is_empty());
            }
        }
    }

    #[test]
    fn incremental_reparse_matches_full() {
        let a = Adapter::new();
        let old_src = b"package main\n\nfunc main() {}\n";
        let new_src = b"package main\n\nfunc mainX() {}\n";
        let mut old = a.parse(Lang::Go, old_src).unwrap();
        // Insert "X" at byte 23 (end of the "main" identifier).
        let edit = InputEdit {
            start_byte: 23,
            old_end_byte: 23,
            new_end_byte: 24,
            start_point: Point { row: 2, col: 9 },
            old_end_point: Point { row: 2, col: 9 },
            new_end_point: Point { row: 2, col: 10 },
        };
        let incr = a
            .parse_incremental(Lang::Go, new_src, &mut old, edit)
            .unwrap();
        let full = a.parse(Lang::Go, new_src).unwrap();
        assert_eq!(incr.root, full.root);
        // A token-only rename may legitimately report no structural
        // changed ranges; just exercise the call.
        let _ = a.changed_ranges(&old, &incr);
    }

    #[test]
    fn error_and_missing_nodes_are_surfaced() {
        let a = Adapter::new();
        let tree = a
            .parse(Lang::Go, b"package main\n\nfunc main() {\n")
            .unwrap();
        let mut found = false;
        tree.root.walk(&mut |n| {
            if n.kind == "ERROR" || n.missing {
                found = true;
            }
        });
        assert!(found, "broken source surfaces ERROR/MISSING nodes");
    }

    /// Reads a native node child by child, recursively: the plain reading
    /// the cursor pass in [`convert`] must reproduce exactly.
    fn read_by_index(n: ts::Node<'_>) -> Node {
        let mut node = new_node(&n);
        node.children = (0..n.child_count())
            .filter_map(|i| n.child(i))
            .map(read_by_index)
            .collect();
        node
    }

    #[test]
    fn cursor_conversion_matches_reading_child_by_child() {
        let a = Adapter::new();
        let cases: &[(Lang, &[u8])] = &[
            (
                Lang::Rust,
                b"fn main() { let v = vec![1, 2]; /* c */ }\nmod m { pub use a::{b, c as d}; }\n",
            ),
            (Lang::Go, b"package main\n\nfunc main() {\n"),
            (
                Lang::Tsx,
                b"const e = <div a={1}>{x ? <b/> : null}</div>;\n",
            ),
            (
                Lang::Python,
                b"@d\ndef f(x, *a, **k):\n    return [y for y in x if y]\n",
            ),
            (Lang::Json, b"[{\"a\": [1, 2, {\"b\": null}]}, true, \"s\"]"),
            (
                Lang::Markdown,
                b"# T\n\n- a\n- b\n\n```rs\nfn x() {}\n```\n",
            ),
            (Lang::Yaml, b"a: [1, 2]\nb:\n  - {c: d}\n"),
        ];
        for (lang, src) in cases {
            let mut p = a.new_parser(*lang).unwrap();
            let tree = p.parse(src, None).unwrap();
            assert_eq!(
                convert(tree.root_node()),
                read_by_index(tree.root_node()),
                "{lang}"
            );
        }
    }

    #[test]
    fn deep_tree_does_not_overflow() {
        let a = Adapter::new();
        let mut src = Vec::new();
        src.extend_from_slice(b"const x = ");
        src.extend(std::iter::repeat_n(b'(', 2000));
        src.push(b'1');
        src.extend(std::iter::repeat_n(b')', 2000));
        let tree = a.parse(Lang::JavaScript, &src).unwrap();
        assert_eq!(tree.root.end_byte, src.len());
    }
}
