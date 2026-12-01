# Båge

> **Båge** (Swedish for *bow / arc*) — a bidirectional code-graph round-trip file editor.

Status: v0.8.6 — **Rust implementation** (the original Go implementation is archived on the
[`go-legacy`](https://github.com/hylla-io/bage/tree/go-legacy) branch; Go module consumers
keep resolving the existing `v0.4.x`/`v0.5.x` tags). Agent-IDE polyglot lib: surgical edits +
whole-file replace + insertion primitives, cut / copy / paste over a file clipboard,
file-lifecycle ops (create / delete / move / batch), structured read (read / show / diagnose)
with `--format text|json|toon`, and a public, machine-branchable error taxonomy.

Båge edits source files **surgically and losslessly**. An agent (or a host like
[Hylla](https://github.com/hylla-io)) targets a content-anchored *region* of a file, sends
only the replacement text, and Båge resolves the region under a per-file lock, applies the
edit through a parse/format/lint gate, and writes it back atomically — or rejects it. It
never corrupts: an edit that does not cleanly resolve is refused, not misapplied.

It is a **library first** (the `bage` crate) and ships a thin standalone **CLI** (the `bage`
binary). Standalone it is an IDE-style edit engine; integrated, a host drives the library so
a single agent-facing edit lands in both a graph and the files with no possible drift.

## Why

- **Lossless round-trip.** Every file type opens and round-trips byte-for-byte — 20 real
  tree-sitter grammars, with a grammar-free text fallback for everything else. Verified by
  property tests.
- **Reject, never corrupt.** Region edits are anchored by a content hash (`region_hash`,
  omp-style); a drifted or ambiguous target is rejected. Proven under concurrent commits.
- **Minimal context.** The model is shown a region and echoes its hash — it never resends
  the old text or computes a hash. Smallest possible edit payload.
- **Concurrency-safe.** Per-file lock with resolve-under-lock at commit: concurrent edits to
  the same file serialize (no lost update); different files run in parallel.
- **Cross-system hash contract.** `normalize` + xxHash64 `{:016x}` digests are byte-identical
  with Hylla (and with the archived Go implementation) — pinned by parity-vector tests.

## Install

**Build from source** (no CGO, no C toolchain gymnastics):

```sh
cargo build --release        # → target/release/bage
```

**Install the CLI** from the repo at a released tag:

```sh
cargo install --git https://github.com/hylla-io/bage --tag v0.8.6
```

**Use as a library** — add the crate as a git dependency pinned to a tag:

```toml
[dependencies]
bage = { git = "https://github.com/hylla-io/bage", tag = "v0.8.6" }
```

Prebuilt per-OS binaries (linux x64/arm64, macOS arm/intel, windows msvc) are also attached to
each [GitHub release](https://github.com/hylla-io/bage/releases).

## Library

```rust
use bage::editor::{Config, Editor};

let ed = Editor::open(Config { wal_dir: dir.into(), ..Default::default() })?; // lang optional → auto-detect per file
let plan = ed.prepare(&edits, &anchors)?;
let results = ed.commit(&plan)?;             // Vec<EditResult>: new hashes + line spans
```

Read-only inspection without opening an editor:

```rust
let of = bage::inspect::open_file("main.go")?;   // auto-detects language, parses
let syms = bage::inspect::outline(&of.tree, of.lang); // declarations with byte + line ranges
let blocks = bage::inspect::read_blocks(&of, true); // blocks + region_hash + content
```

Structured read through an editor — whole-file, by symbol, by line, or by byte range:

```rust
let res = ed.read("main.go", &ReadOptions { symbol: "Greet".into(), include_content: true, ..Default::default() })?;
// res.blocks[i] = {kind, name, start_line, end_line, start_byte, end_byte, region_hash, content}
```

Every link and every piece of code of a Markdown or MDX file, from the bytes alone:

```rust
let of = bage::inspect::open_file("README.md")?;
let spans = bage::markdown::extract_markdown_spans(&of)?; // Err(Usage) for a file in another language
// spans.links[i] = {kind: inline|reference|autolink|image, start_byte, end_byte, text,
//                   destination, path, fragment, reference: {label, definition}, section}
// spans.code[i]  = {kind: span|fenced, start_byte, end_byte, text, language, section}
```

`section` is the outline `Block` of the heading (ATX or setext) whose section holds the
link or code. A full reference `[text][label]` whose label no definition matches is listed
with no destination and no definition; a shortcut or collapsed reference (`[x]`, `[x][]`)
with no definition is plain text and is not listed. A link inside code is no link.

Not listed: indented code blocks, inline HTML such as `<a href="…">`, link titles, bare
URLs (`https://…` outside angle brackets) and GFM footnote references (`[^1]`).

The hash primitives a host mirrors for cross-system agreement are exported:
`bage::normalize::normalize`, `bage::hashing::{raw_hash, norm_hash}`,
`bage::region::hash_region`, `bage::parser::Lang::for_path`.

An LSP session is declared, not assumed. Every time bound the client observes — the
`initialize` handshake, each request, rename/query/readiness retries, and the `shutdown` +
exit waits on close — lives in `bage::lsp::ClientConfig` and is set before `initialize`,
directly or through a pool that initializes on spawn. `ClientConfig::default()` carries
bage's own values (30 s initialize and per-request, 2 s shutdown, 3 s exit wait); write the
full struct literal to declare every bound yourself. What the handshake SAYS is declared
there too: `initialization_options` is passed through VERBATIM and omitted when unset, so
server behaviour reachable no other way — a TypeScript server's automatic type acquisition,
which otherwise runs a package manager and reaches the network — is the caller's to switch.
bage defines none of that shape and encodes no policy. So is `experimental_capabilities`, and
with it `ready_failures`: a declared status notification — rust-analyzer's
`experimental/serverStatus` with `health: "error"`, `quiescent: true` — ends `await_ready` at
once with `LspError::ServerReported` and the server's own message, instead of probing a server
that has given up until the deadline. `ready_signals` is the other half: a declared
"done loading" status — rust-analyzer's `experimental/serverStatus` with `quiescent: true` —
must match before `await_ready` sends any probe, because a probe alone passes a server that
is still loading and will answer empty until it finishes. Undeclared, probing alone decides.
Readiness errors also carry the last
`stderr_tail_bytes` (16 KiB) of server stderr, cut reported; `stderr_tail()` reads it after any
other failure (SPEC §12.6). Document sync is the caller's too:
`did_open(path, text)` and `did_close(path)` (which returns `false` and sends nothing for a
document this client never opened).

```rust
use bage::lsp::{Client, ClientConfig, LspPool};

let cfg = ClientConfig {
    initialize_timeout: Duration::from_secs(120),
    initialization_options: Some(json!({"disableAutomaticTypingAcquisition": true})),
    ..ClientConfig::default()
};
let mut c = Client::new_stdio(&["rust-analyzer".into()])?;
c.configure(cfg.clone());                  // before initialize
c.initialize(&root_uri)?;
c.did_open("/abs/src/util.rs", &text)?;    // the server now resolves against `text`
let pool = LspPool::with_client_config(command, idle_ttl, max_servers, cfg); // same, pooled
```

Beyond definition and call hierarchy, the client resolves implementations and the type hierarchy:
`implementation(path, text, line, col)`, then `prepare_type_hierarchy(..)` → `supertypes(&t)` /
`subtypes(&t)`. A server that does not advertise the capability yields
`LspError::Unsupported { method, capability }` with nothing sent — never an empty answer, which
would read as "nothing implements this". rust-analyzer advertises no type hierarchy; gopls
does (SPEC §12.7).

Errors carry a machine-branchable kind so a wrapper never parses English:
`SessionError::kind()` → `conflict | drift | exists | not-found | usage | io`, and
`session::envelope(&err)` → `ErrorEnvelope { kind, path, message }` (JSON/TOON-serializable).

## CLI

```sh
bage apply    --file path (--lines A-B | --all | --append | --before-line N | --after-line N) --text "…" [--text-file F] [--lang go] [--region-hash HASH] [--format text|json|toon]
bage create   --file path --text "..." [--lang go] [--format text|json|toon]       # new file (rejects if exists)
bage delete   --file path [--raw-hash HASH] [--format text|json|toon]              # delete, gated on raw_hash
bage move     --from path --to path2 [--raw-hash HASH] [--format text|json|toon]   # relocate (drift + no-clobber)
bage copy     --file path (--symbol N | --line L | --lines A-B | --start S --end E) [--region-hash H] [--clip] [--format …]  # read-only extract
bage cut      --file path (--symbol N | --line L | --lines A-B | --start S --end E) [--region-hash H] [--clip] [--format …]  # remove region (WAL-backed)
bage paste    --file path (--at-byte B | --append | --before-line N | --after-line N) (--text "…" | --text-file F | --clip) [--format …]
bage read     --file path [--symbol NAME | --line L | --lines A-B | --start S --end E] [--content] [--format text|json|toon]
bage show     --file path [--format text|json|toon]             # read view: blocks + region_hash map
bage diagnose --file path [--lsp CMD] [--format text|json|toon] # parse-health (+ optional LSP diagnostics)
bage rename   --file path --line L --col C --new newName [--format text|json|toon] # LSP-driven (needs a server)
```

`--lang` is optional; empty auto-detects from the file path. `--format` (every verb, default
`text`) selects the output encoding: `text` (human), `json` (interop), or `toon` (compact
tabular, fewest tokens). On failure it encodes a `{kind, path, message}` error envelope
(`kind` ∈ `conflict | drift | exists | not-found | usage | io`), so a wrapper branches on
`kind` instead of parsing text.

`cut` and `copy` extract a region (by `--symbol`, `--line`/`--lines`, or `--start`/`--end`);
`cut` also removes it (WAL-backed, `region_hash`-gated). `--clip` stashes the bytes in a
single-slot **file clipboard** (`$BAGE_CLIPBOARD`, default `~/.bage/clipboard.json`) so a later
`bage paste --clip` drops them into another file — a cross-file, cross-process move. `paste`
inserts at `--at-byte`, `--append` (EOF), or `--before-line` / `--after-line`, sourced from
`--text`, `--text-file`, or `--clip`.

## Languages

- **Code grammars:** Go, TypeScript, TSX, JavaScript, Python, Rust — Hylla's MVP code
  languages.
- **Data and document grammars:** JSON, HTML, CSS, YAML, TOML, XML, Makefile, Bash, Markdown.
- **Light grammars** (blocks come from the grammar; no language-server work): Ruby, zsh,
  PowerShell, Dockerfile, SQL, INI, pip requirements, go.mod, Protocol Buffers,
  reStructuredText.
- **Component files** (Svelte `.svelte`, Vue `.vue`, Astro `.astro`): the outer grammar gives
  the script, style, Vue template, Astro frontmatter and top-level markup blocks; each script
  is parsed again as JavaScript or TypeScript (`lang="ts"`; Astro frontmatter and scripts are
  TypeScript) and each plain-CSS style as CSS, and their blocks are listed inside, at their bytes
  in the whole file. A style or script in another language (`lang="scss"`), or a script whose
  `type` is no JavaScript type (`application/ld+json`), stays one block.
- Every grammar above (28) parses and round-trips; Båge parses, outlines and edits each one.
- **Justfiles** (`justfile`, `Justfile`, `.justfile`, `*.just`) are read by Båge's own
  line-based parser: recipes (with the comment and attribute lines above them), assignments,
  aliases, settings, imports, modules and exports.
- **Other names mapped to a grammar:** `.jsonc` and `.webmanifest` are JSON; `.cff` is YAML;
  `.plist`, `.svg`, `.wxs`, `.wxl`, `.manifest` (when it starts with `<`) and `.xsl` are XML;
  `.mdx` is Markdown. A `.cfg` is INI only when its first line that is neither blank nor a
  comment opens a `[section]`; any other is text.
- **Outline names are verified** against each code language's own server.
- **Outline names** come from the grammar's own fields (`name`), never from a return or field
  type. A Python decorated definition takes the name of what it decorates. A TypeScript/JavaScript member key
  loses its brackets and quotes only when a plain identifier or number is left (`['KEY']` →
  `KEY`); others stay as written (`['a-b']`). A TypeScript/JavaScript arrow, function or class
  expression takes the name it is bound to (`const f = () => …` → `f`,
  `this.parseArg = (arg) => …` → `parseArg`, `{ onload: () => … }` → `onload`); a callback is unnamed. A
  Rust impl is named by its type (`BlobRef`), a trait impl as `<BlobRef as Validate>`. A class,
  interface or enum body is unnamed. These
  rules apply to a clean parse: a block whose top-level item holds a parse ERROR, or whose whole
  file parses to an ERROR root, keeps exactly its v0.11.0 name. Full rule: SPEC §9.4.
- **Text fallback (lossless, no grammar):** SCSS, `.txt`, dotfiles, and any
  file whose language has no grammar here (C, C++, C# and Java sources included): the
  file is one `document` of `line` blocks, and `Lang::for_path` returns `Lang::Text`.
- **LSP rename:** UTF-16-aware client driving any stdio language server. gopls and
  rust-analyzer do full cross-file rename natively, and pyright across files because the
  handshake declares the root as a workspace folder (pyright ignores the deprecated
  `rootUri`). A rename also primes the workspace by opening same-language siblings
  first, for servers that only see open files. A server still indexing can answer with
  a partial edit (only the target file), so a caller needing every
  reference passes `Client::await_ready` inside a referencing file first. That gate is
  necessary, not sufficient: while rust-analyzer is still loading its workspace it can
  pass the probe and then answer empty, so an empty result is not proof of "none". Cross-file
  rename is container-verified for gopls and pyright (`BAGE_DOCKER_LSP=1`).

## Build gates

All via cargo:

```sh
cargo fmt --check                          # formatting
cargo clippy --all-targets -- -D warnings  # lints
cargo test                                 # unit + property + concurrency + TOON goldens
BAGE_LSP_REAL_TEST=1 cargo test            # + real-server tier (rust-analyzer, gopls, pyright on PATH)
```

## Dogfooding

Båge edits Båge. Every change to a file in this repo is made **through Båge itself** —
`bage apply` for edits, `bage create` for new files, `bage delete` / `bage move` for
lifecycle, `bage rename` for symbols — not an external editor, so the project is its own
first integration test. `bage show` exposes a file's addressable blocks + `region_hash` map
(the read view an agent edits against), and `bage diagnose` surfaces parse/LSP problems. The
built-in editor of your agent harness is now a **fallback only** for one thing:

- **Raw whole-file reading** — Båge has no `cat` that dumps raw bytes (`bage show` gives the
  structured block + hash view); use the harness's reader when you need the raw content.

Everything else — surgical edits to existing source, docs, config, even this README — goes
through `bage apply` with a byte/line region and a `--text` / `--text-file` replacement, so
the round-trip and region-anchor machinery is exercised on real content on every commit.

Friction or bugs found while dogfooding are logged in
[`BAGE_DOGFOOD_FINDINGS.md`](BAGE_DOGFOOD_FINDINGS.md) and fixed test-first. This loop has
already caught a line-newline edit bug, a missing `--text-file` flag, and (during the Rust
rewrite) a Go-side TOON envelope bug. When dogfooding sharpens one language, the fix lands
with test parity across the other file types so the rest never falls behind.

## License

**MIT** — see [LICENSE](LICENSE). Permissive: use, modify, and distribute freely (including
commercially) with attribution; provided as-is, no warranty.
