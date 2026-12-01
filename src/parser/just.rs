//! A line-based parser for justfiles. No grammar crate fits this build (the
//! one published grammar needs another tree-sitter release), and a justfile's
//! items are line-shaped: a recipe is a header line and its indented body,
//! every other item is one logical line. The parser lists the items as
//! [`Node`]s with exact byte ranges and no engine tree, behind the same
//! [`super::ParserPort`] as the tree-sitter grammars.
//!
//! Item kinds follow the tree-sitter-just grammar: `recipe`, `alias`,
//! `assignment`, `export`, `import`, `module` and `setting`. Each item holds
//! one `name` child. A recipe starts at the comment lines directly above it,
//! else at its attribute lines; any other item starts at its attribute
//! lines, else at its own line. An item ends on its last byte before the
//! line break: a recipe on its last body line, an assignment on the line
//! that closes its last string, backtick or bracket.

use super::{Node, Point, Tree};

/// Parses a justfile into a tree of its items. Every input parses.
pub(super) fn parse(src: &[u8]) -> Tree {
    let lines = Lines::new(src);
    let mut items = Vec::new();
    // The first comment or attribute line of the run directly above the
    // current line, and the first attribute line of that run.
    let mut lead: Option<usize> = None;
    let mut attrs: Option<usize> = None;
    let mut i = 0;
    while i < lines.count() {
        let text = lines.text(i);
        let first = text.first().copied();
        if (i == 0 && text.starts_with(b"#!")) || text.iter().all(u8::is_ascii_whitespace) {
            (lead, attrs) = (None, None);
        } else if first == Some(b'#') {
            lead.get_or_insert(i);
        } else if first == Some(b'[') {
            lead.get_or_insert(i);
            attrs.get_or_insert(i);
        } else if matches!(first, Some(b' ' | b'\t')) {
            (lead, attrs) = (None, None);
        } else {
            let at = lines.start(i);
            let (colon, end) = scan(src, at);
            if let Some((kind, name)) = classify(src, at, colon) {
                let (start, end) = if kind == "recipe" {
                    let start = lines.start(lead.unwrap_or(i));
                    (start, lines.body_end(lines.line_of(end), end))
                } else {
                    (lines.start(attrs.unwrap_or(i)), end)
                };
                let mut item = lines.node(kind, start, end);
                item.children.push(lines.node("name", name.0, name.1));
                items.push(item);
                i = lines.line_of(end);
            }
            (lead, attrs) = (None, None);
        }
        i += 1;
    }
    let mut root = lines.node("source_file", 0, src.len());
    root.children = items;
    Tree {
        root,
        source: src.to_vec(),
        native: None,
        embedded: Vec::new(),
    }
}

/// What the item starting at `at` is, and its name's bytes. `colon` is the
/// item's first `:` outside strings and brackets. `None` for a line no item
/// starts on.
fn classify(src: &[u8], at: usize, colon: Option<usize>) -> Option<(&'static str, (usize, usize))> {
    let word = ident(src, at);
    let after = skip_blank(src, word.1);
    let keyword = |kw: &str| &src[word.0..word.1] == kw.as_bytes() && after > word.1;
    let optional = |at: usize| skip_blank(src, at + usize::from(src.get(at) == Some(&b'?')));
    match colon {
        Some(c) if src.get(c + 1) == Some(&b'=') => {
            for (kw, kind) in [("alias", "alias"), ("export", "export"), ("set", "setting")] {
                if keyword(kw) {
                    return Some((kind, nonempty(ident(src, after))?));
                }
            }
            Some(("assignment", nonempty(word)?))
        }
        Some(_) => {
            let name = ident(src, at + usize::from(src[at] == b'@'));
            Some(("recipe", nonempty(name)?))
        }
        None if keyword("set") => Some(("setting", nonempty(ident(src, after))?)),
        None if keyword("mod") => Some(("module", nonempty(ident(src, optional(after)))?)),
        None if &src[word.0..word.1] == b"import" => {
            let at = optional(after);
            let quote = *src.get(at).filter(|q| matches!(q, b'\'' | b'"'))?;
            let close = src[at + 1..].iter().position(|&b| b == quote)?;
            Some(("import", (at + 1, at + 1 + close)))
        }
        None => None,
    }
}

/// The identifier `[A-Za-z_][A-Za-z0-9_-]*` at `at`, as a byte range; empty
/// when none starts there.
fn ident(src: &[u8], at: usize) -> (usize, usize) {
    if !src
        .get(at)
        .is_some_and(|b| b.is_ascii_alphabetic() || *b == b'_')
    {
        return (at, at);
    }
    let len = src[at..]
        .iter()
        .take_while(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
        .count();
    (at, at + len)
}

/// `range`, or `None` when it is empty.
fn nonempty(range: (usize, usize)) -> Option<(usize, usize)> {
    (range.1 > range.0).then_some(range)
}

/// The first byte at or after `at` that is no space or tab.
fn skip_blank(src: &[u8], at: usize) -> usize {
    let at = at.min(src.len());
    at + src[at..]
        .iter()
        .take_while(|b| matches!(b, b' ' | b'\t'))
        .count()
}

/// The delimiters a value can open, longest first: inside one, a line break
/// does not end the item.
const QUOTES: [&[u8]; 6] = [b"```", b"'''", b"\"\"\"", b"`", b"'", b"\""];

/// Reads the logical line starting at `at`: returns its first `:` outside
/// strings, backticks and brackets, and where it ends, before the line break
/// that closes it. A break inside a string, a backtick or a bracket, or after
/// a `\`, does not close it; a `#` outside them starts a comment.
fn scan(src: &[u8], at: usize) -> (Option<usize>, usize) {
    let mut colon = None;
    let mut open: Option<&[u8]> = None;
    let mut depth = 0usize;
    let mut i = at;
    while i < src.len() {
        if let Some(q) = open {
            if src[i] == b'\\' && q[0] == b'"' {
                i += 2;
            } else if src[i..].starts_with(q) {
                open = None;
                i += q.len();
            } else {
                i += 1;
            }
            continue;
        }
        if let Some(q) = QUOTES.iter().find(|q| src[i..].starts_with(q)) {
            open = Some(q);
            i += q.len();
            continue;
        }
        match src[i] {
            b'#' => {
                i += src[i..].iter().take_while(|&&b| b != b'\n').count();
                continue;
            }
            b'(' | b'[' | b'{' => depth += 1,
            b')' | b']' | b'}' => depth = depth.saturating_sub(1),
            b':' if depth == 0 && colon.is_none() => colon = Some(i),
            b'\n' if depth == 0 && !continued(src, at, i) => return (colon, trim_cr(src, i)),
            _ => {}
        }
        i += 1;
    }
    (colon, src.len())
}

/// Whether the line break at `nl` follows a `\` that continues the line.
fn continued(src: &[u8], at: usize, nl: usize) -> bool {
    src[at..trim_cr(src, nl)].last() == Some(&b'\\')
}

/// `end`, moved back over a `\r` just before it.
fn trim_cr(src: &[u8], end: usize) -> usize {
    if end > 0 && src[end - 1] == b'\r' {
        end - 1
    } else {
        end
    }
}

/// The lines of a source: where each starts, and its text without its line
/// break.
struct Lines<'s> {
    src: &'s [u8],
    starts: Vec<usize>,
}

impl<'s> Lines<'s> {
    fn new(src: &'s [u8]) -> Lines<'s> {
        let mut starts = Vec::new();
        if !src.is_empty() {
            starts.push(0);
        }
        starts.extend(
            src.iter()
                .enumerate()
                .filter(|&(i, &b)| b == b'\n' && i + 1 < src.len())
                .map(|(i, _)| i + 1),
        );
        Lines { src, starts }
    }

    fn count(&self) -> usize {
        self.starts.len()
    }

    fn start(&self, line: usize) -> usize {
        self.starts[line]
    }

    /// Line `line`'s bytes, without its line break.
    fn text(&self, line: usize) -> &'s [u8] {
        let end = self.starts.get(line + 1).map_or(self.src.len(), |&s| s - 1);
        let end = if end < self.src.len() || self.src.last() != Some(&b'\n') {
            end
        } else {
            end - 1
        };
        &self.src[self.starts[line]..trim_cr(self.src, end)]
    }

    /// The line holding byte `at`; for a line break, the line it ends.
    fn line_of(&self, at: usize) -> usize {
        self.starts.partition_point(|&s| s <= at).saturating_sub(1)
    }

    /// Where the recipe whose header ends at `end`, on line `header`, ends:
    /// on its last indented body line, or at `end` with no body. A blank line
    /// inside the body does not end it.
    fn body_end(&self, header: usize, end: usize) -> usize {
        let mut last = None;
        for line in header + 1..self.count() {
            let text = self.text(line);
            if text.iter().all(u8::is_ascii_whitespace) {
                continue;
            }
            if !matches!(text[0], b' ' | b'\t') {
                break;
            }
            last = Some(line);
        }
        last.map_or(end, |l| self.starts[l] + self.text(l).len())
    }

    /// The zero-based row and byte column of `at`. The end of a source
    /// that ends on a line break is column 0 of the row after it.
    fn point(&self, at: usize) -> Point {
        if at > 0 && at == self.src.len() && self.src[at - 1] == b'\n' {
            return Point {
                row: self.count(),
                col: 0,
            };
        }
        let row = self.line_of(at);
        let col = at - self.starts.get(row).copied().unwrap_or(0);
        Point { row, col }
    }

    /// A named node of `kind` over `[start, end)`.
    fn node(&self, kind: &str, start: usize, end: usize) -> Node {
        Node {
            kind: kind.to_string(),
            start_byte: start,
            end_byte: end,
            start_point: self.point(start),
            end_point: self.point(end),
            named: true,
            missing: false,
            children: Vec::new(),
        }
    }
}
