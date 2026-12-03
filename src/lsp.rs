//! LSP bridge — a synchronous JSON-RPC client over a language server's stdio
//! plus the pure conversion from LSP positions to Båge's byte-range edit model.
//!
//! Port of Go `internal/lsp`. The load-bearing part is [`byte_offset`] (LSP
//! UTF-16 code-unit positions → UTF-8 byte offsets, surrogate-pair aware) and
//! [`workspace_edit_to_file_edits`] (a `WorkspaceEdit` flattened to
//! [`FileEdit`]s), centralizing the UTF-16↔UTF-8 conversion at the single LSP
//! boundary so the rest of Båge stays byte-addressed. [`Client`] is glue: it
//! runs on std threads (no async runtime), with a reader thread that parses
//! Content-Length framing and routes responses to pending calls and
//! `textDocument/publishDiagnostics` notifications into a bounded queue that
//! DROPS on overflow rather than ever blocking the read loop.
//!
//! CAUSALITY LIMIT of warm-pool push diagnostics (ruled DL-64/DL-65, accepted).
//! The push model ([`textDocument/publishDiagnostics`]) carries no token tying a
//! publish to the edit that caused it. The [ordering barrier][`BARRIER_METHOD`]
//! guarantees ARRIVAL order — every publish the server emitted BEFORE answering
//! the barrier lands ahead of the marker — but NOT CAUSALITY: a spec-legal
//! debounced server may flush a publish CAUSED by a pre-barrier edit AFTER it
//! answers the barrier, so [`Client::diagnostics`] can return that later
//! (possibly stale-clean) round as authoritative. This is best-effort by
//! construction; there is no push-side fix. The STRUCTURAL close is the
//! PULL-based [`textDocument/diagnostic`] request (LSP 3.17) — the caller pulls
//! and the server answers WITH a result-id, making the round causally bound —
//! routed to the B2 request-leg work. Servers lacking pull support keep the
//! arrival-ordered best-effort behavior here.
//!
//! WHAT A SERVER SAYS ABOUT A PROJECT IS KEPT, NOT ONLY HANDED TO ONE WAITING
//! CALL. The read loop stores the latest diagnostics per document (a later
//! publish for a document replaces them, an empty one clears them), so
//! [`Client::published_diagnostics`] reads them at any time and a declared
//! [`DiagnosticFailure`] turns one of them into a located
//! [`LspError::ServerReported`] or, under a matching declared pattern,
//! [`LspError::MissingExecutable`]. A server that answers only when asked is
//! reached with [`Client::pull_diagnostics`], whose answer lands in the same
//! store.

use crate::lsp_trace::{RequestTrace, SharedTrace, emit as emit_trace};
pub use crate::lsp_trace::{RequestTraceEvent, RequestTraceHop, RequestTraceSink};

use std::collections::{BTreeMap, HashMap};
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, SyncSender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use lsp_types as lt;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use thiserror::Error;

use crate::edit::FileEdit;

/// Max `publishDiagnostics` rounds buffered for a pending `diagnostics` call.
/// A server may publish several rounds (initial + refined, plus a warm-reuse
/// `didClose` "clear") before the call collects; this bounds the buffer so the
/// read loop neither blocks nor grows unboundedly.
///
/// RESERVED BARRIER SLOT (DL-65 item 2). The diagnostics `sync_channel` is
/// sized `DIAG_BUFFER + 1`, and publishes are accounted SEPARATELY (see
/// [`Client::diag_publishes`]) and capped at `DIAG_BUFFER`, so the extra slot is
/// ALWAYS free for the single in-band [`DiagMsg::Barrier`] marker. A publish
/// flood can therefore never occupy the marker's capacity: dropping the marker
/// on a full buffer used to drain the authoritative post-barrier publish and
/// raise a false [`LspError::DiagnosticsTimeout`] on a HEALTHY warm server.
/// [`read_loop`] stays strictly non-blocking (`try_send`).
///
/// DROP-NEWEST reality for PUBLISHES: once `DIAG_BUFFER` publishes are
/// outstanding the read loop drops the NEWEST arriving publish rather than
/// block; older buffered rounds linger and [`Client::diagnostics`] drains them
/// by ORDER — the barrier marker, NOT version tags, splits stale from
/// authoritative (see [`Client::drain_to_barrier`]). NOTE (B2): a drop-OLDEST
/// ring (retain the freshest publishes) is the smarter policy, deferred to the
/// B2 readiness/observability work.
const DIAG_BUFFER: usize = 8;

/// Bounds how long `rename` waits for a still-indexing language server to
/// become ready before giving up.
const DEFAULT_RENAME_DEADLINE: Duration = Duration::from_secs(30);

/// Pause between rename attempts while waiting for the server to become ready.
const DEFAULT_RENAME_RETRY: Duration = Duration::from_millis(300);

/// Per-request bound on waiting for a JSON-RPC response, so a dead server
/// surfaces as a timeout rather than a hang (the Go client relies on a
/// caller-supplied context for the same purpose).
const DEFAULT_CALL_TIMEOUT: Duration = Duration::from_secs(30);

/// Bounds how long a code-navigation query ([`Client::definition`] and
/// friends) retries a server that refuses the request because it is still
/// building its index.
const DEFAULT_QUERY_DEADLINE: Duration = Duration::from_secs(30);

/// Pause between query attempts while waiting for the server to become ready.
const DEFAULT_QUERY_RETRY: Duration = Duration::from_millis(300);

/// Bounds how long [`Client::await_ready`] keeps probing before declaring the
/// server not ready. Generous because it covers a cold index build, and the
/// alternative — proceeding anyway — silently yields empty answers for every
/// query the caller then makes.
const DEFAULT_READY_DEADLINE: Duration = Duration::from_secs(120);

/// Pause between readiness probes.
const DEFAULT_READY_RETRY: Duration = Duration::from_millis(500);

/// Bounds the `shutdown` request in [`Client::close`]; short because close is
/// best-effort and the child is killed regardless.
const DEFAULT_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(2);

/// Bounds how long [`Client::close`] waits for the child to exit after `exit`
/// before killing it.
const DEFAULT_EXIT_DEADLINE: Duration = Duration::from_secs(3);

/// Pause between child-exit checks inside the exit deadline.
const DEFAULT_EXIT_POLL: Duration = Duration::from_millis(50);

/// Server stderr kept for error reports. A server that fails often says why
/// only there, and the tail — not the head — holds the failure.
const DEFAULT_STDERR_TAIL_BYTES: usize = 16 * 1024;

/// How what a server said counts toward a declared rule.
///
/// Servers speak in two ways and a rule must say which it listens to. A STATE
/// is re-sent whenever it changes, so only its latest value is true:
/// rust-analyzer's `experimental/serverStatus`. An EVENT is said once and
/// never withdrawn, and the method that carried it goes on to carry unrelated
/// things: gopls announces a finished load with one `window/showMessage`, and
/// its next `showMessage` is about something else. Read as a state, that
/// event is un-met by the first unrelated message, and a loaded server times
/// out.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReadyMode {
    /// State-like: the rule holds only while the LATEST notification of its
    /// method (or, for a [`DiagnosticFailure`], a diagnostic the server
    /// CURRENTLY holds published) matches.
    #[default]
    Latest,
    /// Event-like: the rule holds once ANY notification (or diagnostic)
    /// matched, whatever the server says afterwards, for as long as that exact
    /// rule stays declared.
    Once,
}

/// A server notification that means "not functional and done trying":
/// [`Client::await_ready`] stops at once with [`LspError::ServerReported`]
/// (or [`LspError::MissingExecutable`] under a matching declared pattern)
/// while it holds, instead of probing a server that has already said it will
/// never answer; [`Client::check_failures`] reports it after the gate too.
///
/// Status notifications are server extensions with no common shape, so the
/// caller declares the method, the members that mark failure, and where the
/// message lives; bage knows no server. rust-analyzer, once the caller also
/// declares `{"serverStatusNotification": true}` in
/// [`ClientConfig::experimental_capabilities`], is
/// `method: "experimental/serverStatus"`,
/// `when: {"health": "error", "quiescent": true}`,
/// `message_pointer: Some("/message")`, `mode: ReadyMode::Latest`. pyright
/// reports an unparsable configuration file only as one
/// `window/logMessage` of `{"type": 1}`, an event: `mode: ReadyMode::Once`.
///
/// As data it is `{"method": …, "when": …, "message_pointer": …, "mode": …}`,
/// the last two optional. A member it does not know is refused: a misspelt
/// `mode` read as absent would be `latest`, and an event-like failure would
/// be forgotten at the server's next message on that method.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReadyFailure {
    /// The notification method to watch.
    pub method: String,
    /// Members the notification's params must carry, compared recursively: an
    /// object matches when every member named here matches; any other value
    /// must be equal.
    pub when: Value,
    /// RFC 6901 pointer into the params to the server's human-readable
    /// message; `None`, or a pointer that finds no string, reports the whole
    /// params instead.
    #[serde(default)]
    pub message_pointer: Option<String>,
    /// Whether the latest notification or any notification counts. A
    /// declaration silent about it is [`ReadyMode::Latest`]. Under
    /// [`ReadyMode::Once`] the FIRST matching notification is the one
    /// reported.
    #[serde(default)]
    pub mode: ReadyMode,
}

/// A server notification that means "done loading": [`Client::await_ready`]
/// does not probe, and so cannot pass, until it holds.
///
/// A probe alone cannot tell a loaded server from one mid-load: rust-analyzer
/// resolves a declaration to itself while its crate graph is still being
/// rebuilt, then answers `outgoingCalls` and cross-crate `definition` empty
/// until the load ends. Only the server's own statement closes that window.
/// bage knows no server: rust-analyzer, once the caller also declares
/// `{"serverStatusNotification": true}` in
/// [`ClientConfig::experimental_capabilities`], is
/// `method: "experimental/serverStatus"`, `when: {"quiescent": true}`,
/// `mode: ReadyMode::Latest`; gopls is `method: "window/showMessage"`,
/// `when: {"message": "Finished loading packages."}`, `mode: ReadyMode::Once`.
/// A server that never sends it fails the wait at `ready_deadline` with
/// [`LspError::ReadySignalDeadline`], carrying the signal and the last params
/// seen for its method.
///
/// A met signal says the server stopped loading, NOT that the load succeeded:
/// gopls sends "Finished loading packages." for a module whose `go.mod` does
/// not parse. Failure is a separate declaration ([`ReadyFailure`],
/// [`DiagnosticFailure`]).
///
/// As data it is `{"method": …, "when": …, "mode": "latest" | "once"}`. A
/// member it does not know is refused: a misspelt `mode` read as absent
/// would be `latest`, and the server would time out with nothing to say why.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReadySignal {
    /// The notification method to watch.
    pub method: String,
    /// Members the notification's params must carry, matched as
    /// [`ReadyFailure::when`] is.
    pub when: Value,
    /// Whether the latest notification or any notification counts. A
    /// declaration silent about it is [`ReadyMode::Latest`]. A `Once` signal
    /// stays met for as long as this exact declaration is made, across
    /// [`Client::configure`] calls; any change to it starts over from the
    /// latest notification kept for its method.
    #[serde(default)]
    pub mode: ReadyMode,
}

/// The method a server publishes diagnostics with, and the one a
/// diagnostic-matched [`LspError::ServerReported`] names.
pub const PUBLISH_DIAGNOSTICS_METHOD: &str = "textDocument/publishDiagnostics";

/// ONE diagnostic that means the project did not load, or loaded wrong:
/// [`Client::await_ready`] and [`Client::check_failures`] fail with
/// [`LspError::ServerReported`], carrying every matching diagnostic's
/// location, while it holds.
///
/// A whole-notification match cannot say this. A publish carries a document
/// and all of its diagnostics, so a [`ReadyFailure`] on the publish method
/// sees only the last document published and must equal its whole list. This
/// rule looks at each diagnostic of every document instead. gopls marks a
/// module it could not load with a diagnostic of `{"source": "go list"}`;
/// which diagnostics stop a caller's work is the caller's declaration, and
/// bage picks none.
///
/// Diagnostics reach the store by push (`publishDiagnostics`, whenever the
/// server sends one) and by [`Client::pull_diagnostics`]. A server that only
/// answers a pull is judged on nothing until the caller pulls.
///
/// As data it is `{"when": …, "file_name": …, "mode": …}`, the last two
/// optional. A member it does not know is refused: a misspelt `file_name`
/// read as absent would apply the rule to every document.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DiagnosticFailure {
    /// Members the diagnostic must carry, exactly as the server sent it (an
    /// LSP `Diagnostic`: `severity` is the number, `code` the server's number
    /// or string), matched as [`ReadyFailure::when`] is. `{}` matches every
    /// diagnostic.
    pub when: Value,
    /// Restricts the rule to documents whose FILE NAME (the last path
    /// segment) matches: `*` stands for any run of characters, every other
    /// character for itself. `None` is every document. `"go.mod"` is every
    /// `go.mod` the server reports on, in any directory; `"*.go"` every Go
    /// file.
    #[serde(default)]
    pub file_name: Option<String>,
    /// [`ReadyMode::Latest`]: only diagnostics the server currently holds
    /// published count, so one the server withdrew no longer fails.
    /// [`ReadyMode::Once`]: a match holds the rule for as long as that exact
    /// rule stays declared, whatever the server or another rule does after.
    /// The diagnostics it matched in a document keep being reported after
    /// the server withdraws them, until a later publish for that document
    /// holds a match of THIS rule and replaces them. A declaration silent
    /// about it is `Latest`.
    ///
    /// The choice matters more than it looks: [`Client::diagnostics`], and a
    /// query sent with new text, re-open their document; a server that
    /// diagnoses only open documents then withdraws and later re-sends that
    /// document's diagnostics, and a `Latest` rule read inside that gap sees
    /// none.
    #[serde(default)]
    pub mode: ReadyMode,
}

/// The last bytes a server wrote to stderr. Readiness errors carry it; after
/// any other failure — a handshake that timed out, say — read it with
/// [`Client::stderr_tail`], which leaves those errors' shape untouched. Holds
/// at most [`ClientConfig::stderr_tail_bytes`]; `dropped_bytes` says how much
/// older output was discarded, so a cut is never silent.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct StderrTail {
    /// The kept bytes, lossily decoded (a cut may split a character).
    pub text: String,
    /// Older bytes discarded to stay within the bound.
    pub dropped_bytes: u64,
    /// False when the transport has no stderr (a [`Client::from_conn`] client).
    pub captured: bool,
}

impl std::fmt::Display for StderrTail {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if !self.captured || (self.text.is_empty() && self.dropped_bytes == 0) {
            return Ok(());
        }
        write!(f, "\nserver stderr")?;
        if self.dropped_bytes > 0 {
            write!(
                f,
                " (last {} bytes; {} earlier bytes dropped)",
                self.text.len(),
                self.dropped_bytes
            )?;
        }
        write!(f, ":\n{}", self.text.trim_end())
    }
}

/// Bounded FIFO of a server's stderr bytes, fed by a drain thread for the
/// child's whole life — an undrained pipe would block the server on write.
#[derive(Default)]
struct StderrRing {
    buf: std::collections::VecDeque<u8>,
    cap: usize,
    dropped: u64,
    captured: bool,
}

impl StderrRing {
    fn push(&mut self, bytes: &[u8]) {
        self.buf.extend(bytes);
        self.trim();
    }

    fn set_cap(&mut self, cap: usize) {
        self.cap = cap;
        self.trim();
    }

    fn trim(&mut self) {
        let excess = self.buf.len().saturating_sub(self.cap);
        if excess > 0 {
            self.buf.drain(..excess);
            self.dropped += excess as u64;
        }
    }

    fn snapshot(&self) -> StderrTail {
        let bytes: Vec<u8> = self.buf.iter().copied().collect();
        StderrTail {
            text: String::from_utf8_lossy(&bytes).into_owned(),
            dropped_bytes: self.dropped,
            captured: self.captured,
        }
    }
}

/// The declared rules plus everything the server has said that they are
/// judged on, shared with the read loop.
///
/// Notifications are stored only for watched methods, so that part is bounded
/// by the declaration. Diagnostics are stored for every document the server
/// reports on, declared or not, because [`Client::published_diagnostics`]
/// reads them: that part is bounded by the server's own view of the
/// workspace, one entry per document that currently has a diagnostic.
///
/// What [`ReadyMode::Once`] diagnostic rules remember is bounded
/// differently: for EACH such rule, one publish's worth of its own matches
/// per document it has EVER matched in. A withdrawal does not shrink it, so
/// a document the server stopped reporting on, or one since deleted, keeps
/// its entry for as long as that exact rule stays declared. It grows with
/// the number of `Once` rules times the distinct documents each failed in,
/// never with how often a document was republished.
#[derive(Default)]
struct StatusWatch {
    rules: Vec<ReadyFailure>,
    signals: Vec<ReadySignal>,
    diagnostic_rules: Vec<DiagnosticFailure>,
    latest: HashMap<String, Value>,
    /// Per entry of `signals`: whether a [`ReadyMode::Once`] signal has been
    /// met.
    met: Vec<bool>,
    /// Per entry of `rules`: the params that first matched a
    /// [`ReadyMode::Once`] rule.
    fired: Vec<Option<Value>>,
    /// Per document URI, the diagnostics the server currently holds for it.
    /// Ordered so a report lists documents the same way every time.
    diagnostics: BTreeMap<String, Vec<PublishedDiagnostic>>,
    /// Per entry of `diagnostic_rules`, then per document URI: the
    /// diagnostics that [`ReadyMode::Once`] rule matched in the latest
    /// publish for the document that held a match of its own. Empty for a
    /// `Latest` rule. Kept per rule because one rule's later match must not
    /// displace what another rule matched in the same document. Replaced
    /// rather than appended to: the rule needs to know that it matched and
    /// where the document last failed, and a list of every diagnostic ever
    /// matched would grow for as long as the session lived.
    seen: Vec<BTreeMap<String, Vec<PublishedDiagnostic>>>,
    /// The workspace root as declared and as the filesystem spells it, for
    /// naming documents relative to it.
    root: Option<(PathBuf, Option<PathBuf>)>,
    /// Whether some declared signal does not hold now. Kept rather than
    /// worked out on demand because the read loop stamps every response with
    /// it; false by default because no signal declared is no signal unmet.
    unmet: bool,
    /// How many times every signal holding gave way to one not holding.
    /// Readiness read at two moments cannot see a withdrawal that was
    /// restored in between; a count can.
    withdrawals: u64,
}

/// Whether a server's declared ready signals held at one moment, and how
/// many times they had been withdrawn by then. Compared across a request's
/// life, it says whether the server stayed ready from the question to the
/// answer.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct ReadyStamp {
    holds: bool,
    withdrawals: u64,
}

impl ReadyStamp {
    /// Whether an answer stamped `answered` to a question stamped `self` was
    /// given by a server that stayed ready the whole time.
    fn ready_throughout(self, answered: ReadyStamp) -> bool {
        self.holds && answered.holds && self.withdrawals == answered.withdrawals
    }
}

/// What a declared failure rule found: the method that carried it, the
/// server's own message, and every diagnostic a declared
/// [`DiagnosticFailure`] matches.
#[derive(Debug, PartialEq)]
struct Reported {
    method: String,
    message: String,
    locations: Vec<PublishedDiagnostic>,
}

impl StatusWatch {
    /// Forgets the status of any method no longer watched: notifications for
    /// it are dropped from here on, so a value kept now would be stale if the
    /// method were watched again. What a `Once` declaration already saw is
    /// kept only while that exact declaration is still made.
    fn set_watch(
        &mut self,
        rules: Vec<ReadyFailure>,
        signals: Vec<ReadySignal>,
        diagnostic_rules: Vec<DiagnosticFailure>,
    ) {
        let met = signals
            .iter()
            .map(|new| {
                // A method watched all along still has its latest status: a
                // `Once` signal declared after its event arrived, with no
                // later notification behind it, is met by that.
                let kept = self.latest.get(&new.method);
                new.mode == ReadyMode::Once
                    && (kept.is_some_and(|params| value_contains(params, &new.when))
                        || self
                            .signals
                            .iter()
                            .zip(&self.met)
                            .any(|(old, met)| *met && old == new))
            })
            .collect();
        let fired = rules
            .iter()
            .map(|new| {
                self.rules
                    .iter()
                    .zip(&self.fired)
                    .find(|(old, fired)| fired.is_some() && *old == new)
                    .and_then(|(_, fired)| fired.clone())
            })
            .collect();
        let seen = diagnostic_rules
            .iter()
            .map(|new| {
                let mut memory = self
                    .diagnostic_rules
                    .iter()
                    .zip(&self.seen)
                    .find(|(old, _)| new.mode == ReadyMode::Once && *old == new)
                    .map(|(_, memory)| memory.clone())
                    .unwrap_or_default();
                // A rule declared after its diagnostic arrived still
                // remembers it.
                for (uri, current) in &self.diagnostics {
                    remember_matches(new, &mut memory, uri, current);
                }
                memory
            })
            .collect();
        self.rules = rules;
        self.signals = signals;
        self.diagnostic_rules = diagnostic_rules;
        self.met = met;
        self.fired = fired;
        self.seen = seen;
        let (rules, signals) = (&self.rules, &self.signals);
        self.latest.retain(|method, _| {
            rules.iter().any(|r| &r.method == method) || signals.iter().any(|s| &s.method == method)
        });
        // A declaration is not the server withdrawing anything, so it is not
        // counted; the count carries over, so a stamp taken before stays
        // comparable.
        self.unmet = self.unmet_signal_at().is_some();
    }

    /// Re-reads whether every signal holds, counting a change from holding
    /// to not holding as one withdrawal.
    fn refresh_holds(&mut self) {
        let unmet = self.unmet_signal_at().is_some();
        if !self.unmet && unmet {
            self.withdrawals += 1;
        }
        self.unmet = unmet;
    }

    /// Whether the declared signals hold now, and how often they were
    /// withdrawn before.
    fn stamp(&self) -> ReadyStamp {
        ReadyStamp {
            holds: !self.unmet,
            withdrawals: self.withdrawals,
        }
    }

    fn watches(&self, method: &str) -> bool {
        self.rules.iter().any(|rule| rule.method == method)
            || self.signals.iter().any(|signal| signal.method == method)
    }

    /// Keeps `params` as `method`'s latest status only when a rule or signal
    /// watches it, and records every `Once` declaration it meets.
    fn observe(&mut self, method: &str, params: Option<&Value>) {
        if !self.watches(method) {
            return;
        }
        let params = params.cloned().unwrap_or(Value::Null);
        for (signal, met) in self.signals.iter().zip(self.met.iter_mut()) {
            if signal.mode == ReadyMode::Once
                && signal.method == method
                && value_contains(&params, &signal.when)
            {
                *met = true;
            }
        }
        for (rule, fired) in self.rules.iter().zip(self.fired.iter_mut()) {
            if rule.mode == ReadyMode::Once
                && fired.is_none()
                && rule.method == method
                && value_contains(&params, &rule.when)
            {
                *fired = Some(params.clone());
            }
        }
        self.latest.insert(method.to_string(), params);
        self.refresh_holds();
    }

    /// The first declared signal that does not hold, with the latest params
    /// seen for its method.
    fn unmet_signal(&self) -> Option<(ReadySignal, Option<Value>)> {
        self.unmet_signal_at().map(|i| {
            (
                self.signals[i].clone(),
                self.latest.get(&self.signals[i].method).cloned(),
            )
        })
    }

    /// The index of the first declared signal that does not hold.
    fn unmet_signal_at(&self) -> Option<usize> {
        self.signals
            .iter()
            .zip(&self.met)
            .position(|(signal, met)| match signal.mode {
                ReadyMode::Latest => self
                    .latest
                    .get(&signal.method)
                    .is_none_or(|params| !value_contains(params, &signal.when)),
                ReadyMode::Once => !*met,
            })
    }

    /// Records the workspace root documents are named relative to.
    fn set_root(&mut self, root: &Path) {
        self.root = Some((root.to_path_buf(), fs::canonicalize(root).ok()));
    }

    /// `uri`'s path relative to the root when it lies under it, else its
    /// absolute path. A server may spell the same file differently from the
    /// declared root (a symlinked temp directory, another letter case on a
    /// case-insensitive volume), so a path that does not sit under the root
    /// as written is asked of the filesystem before it is called outside.
    fn document_path(&self, uri: &str) -> String {
        let absolute = uri_str_to_path(uri);
        let Some((declared, canonical)) = &self.root else {
            return absolute;
        };
        let under = |path: &Path| {
            [Some(declared), canonical.as_ref()]
                .into_iter()
                .flatten()
                .find_map(|root| path.strip_prefix(root).ok())
                .filter(|rel| !rel.as_os_str().is_empty())
                .map(|rel| rel.to_string_lossy().into_owned())
        };
        under(Path::new(&absolute))
            .or_else(|| under(&fs::canonicalize(&absolute).ok()?))
            .unwrap_or(absolute)
    }

    /// Replaces `uri`'s diagnostics with `raw` (an empty list clears them);
    /// the ones a `Once` rule matches, when there are any, replace what THAT
    /// rule remembered for that document, and no other rule's memory. `None`
    /// when an element is not an LSP `Diagnostic`: the publish is malformed
    /// and nothing changes.
    fn store_diagnostics(&mut self, uri: &str, raw: &[Value]) -> Option<()> {
        let path = self.document_path(uri);
        let decoded = raw
            .iter()
            .map(|d| PublishedDiagnostic::decode(uri, &path, d))
            .collect::<Option<Vec<_>>>()?;
        for (rule, memory) in self.diagnostic_rules.iter().zip(self.seen.iter_mut()) {
            remember_matches(rule, memory, uri, &decoded);
        }
        if decoded.is_empty() {
            self.diagnostics.remove(uri);
        } else {
            self.diagnostics.insert(uri.to_string(), decoded);
        }
        Some(())
    }

    /// A `publishDiagnostics` notification's params, stored per document.
    fn publish(&mut self, params: &Value) {
        if let (Some(uri), Some(raw)) = (
            params.get("uri").and_then(Value::as_str),
            params.get("diagnostics").and_then(Value::as_array),
        ) {
            // A malformed publish is skipped like any other malformed message.
            let _ = self.store_diagnostics(uri, raw);
        }
    }

    /// Every diagnostic the server currently holds, by document then in the
    /// server's own order.
    fn published(&self) -> Vec<PublishedDiagnostic> {
        self.diagnostics.values().flatten().cloned().collect()
    }

    /// Every diagnostic a declared [`DiagnosticFailure`] holds on: the
    /// current ones a rule matches, then, by document, the ones each `Once`
    /// rule last matched in a document that no longer carries them.
    fn failing_diagnostics(&self) -> Vec<PublishedDiagnostic> {
        let mut out: Vec<PublishedDiagnostic> = self
            .diagnostics
            .values()
            .flatten()
            .filter(|d| {
                self.diagnostic_rules
                    .iter()
                    .any(|rule| diagnostic_matches(rule, d))
            })
            .cloned()
            .collect();
        let mut remembered: Vec<&PublishedDiagnostic> = self
            .seen
            .iter()
            .flat_map(|memory| memory.values().flatten())
            .collect();
        // Stable, so a report lists documents the same way whichever rule
        // remembered them.
        remembered.sort_by(|a, b| a.uri.cmp(&b.uri));
        for d in remembered {
            if !out.contains(d) {
                out.push(d.clone());
            }
        }
        out
    }

    /// What the declared failure rules find in everything observed so far. A
    /// notification rule names its own method and message; with none
    /// matching, the first failing diagnostic's message stands for the
    /// report. Either way every failing diagnostic rides along.
    fn failure(&self) -> Option<Reported> {
        let locations = self.failing_diagnostics();
        let notified = self
            .rules
            .iter()
            .zip(&self.fired)
            .find_map(|(rule, fired)| {
                let params = match rule.mode {
                    ReadyMode::Latest => self
                        .latest
                        .get(&rule.method)
                        .filter(|params| value_contains(params, &rule.when))?,
                    ReadyMode::Once => fired.as_ref()?,
                };
                let message = rule
                    .message_pointer
                    .as_deref()
                    .and_then(|p| params.pointer(p))
                    .and_then(Value::as_str)
                    .map(str::to_string)
                    .unwrap_or_else(|| params.to_string());
                Some((rule.method.clone(), message))
            });
        let (method, message) = match notified {
            Some(found) => found,
            None => (
                PUBLISH_DIAGNOSTICS_METHOD.to_string(),
                locations.first()?.message.clone(),
            ),
        };
        Some(Reported {
            method,
            message,
            locations,
        })
    }
}

/// Whether `rule` selects `diagnostic`.
fn diagnostic_matches(rule: &DiagnosticFailure, diagnostic: &PublishedDiagnostic) -> bool {
    let named = rule.file_name.as_deref().is_none_or(|pattern| {
        let name = diagnostic
            .path
            .rsplit(['/', '\\'])
            .next()
            .unwrap_or(&diagnostic.path);
        wildcard_match(pattern, name)
    });
    named && value_contains(&diagnostic.raw, &rule.when)
}

/// Records in `memory` what `rule`, when it is a [`ReadyMode::Once`] rule,
/// selects in one document's publish. A publish it selects nothing in leaves
/// the memory alone: an empty or unrelated publish must not unsay the event.
fn remember_matches(
    rule: &DiagnosticFailure,
    memory: &mut BTreeMap<String, Vec<PublishedDiagnostic>>,
    uri: &str,
    published: &[PublishedDiagnostic],
) {
    if rule.mode != ReadyMode::Once {
        return;
    }
    let matched: Vec<PublishedDiagnostic> = published
        .iter()
        .filter(|d| diagnostic_matches(rule, d))
        .cloned()
        .collect();
    if !matched.is_empty() {
        memory.insert(uri.to_string(), matched);
    }
}

/// Whether `text` matches `pattern`, where `*` stands for any run of
/// characters (none included) and every other character for itself.
fn wildcard_match(pattern: &str, text: &str) -> bool {
    let (p, t): (Vec<char>, Vec<char>) = (pattern.chars().collect(), text.chars().collect());
    let (mut pi, mut ti) = (0, 0);
    // Where the last `*` sits and how much text it has swallowed so far: on a
    // mismatch the star takes one more character and matching resumes there.
    let mut star: Option<(usize, usize)> = None;
    while ti < t.len() {
        if pi < p.len() && p[pi] == '*' {
            star = Some((pi, ti));
            pi += 1;
        } else if pi < p.len() && p[pi] == t[ti] {
            pi += 1;
            ti += 1;
        } else if let Some((star_p, star_t)) = star {
            star = Some((star_p, star_t + 1));
            pi = star_p + 1;
            ti = star_t + 1;
        } else {
            return false;
        }
    }
    p[pi..].iter().all(|c| *c == '*')
}

/// Recursive subset match: every member `want` names must match in `have`.
fn value_contains(have: &Value, want: &Value) -> bool {
    match (have, want) {
        (Value::Object(h), Value::Object(w)) => w
            .iter()
            .all(|(k, wv)| h.get(k).is_some_and(|hv| value_contains(hv, wv))),
        _ => have == want,
    }
}

/// Every time bound a [`Client`] observes, plus what it declares in the
/// handshake, as one value so a consumer can fix all of them BEFORE
/// [`Client::initialize`] — including through an [`LspPool`], which
/// initializes right after spawning and never hands the client out first.
///
/// [`Default`] carries bage's own values, stated per field. Fields are public
/// and the struct is deliberately NOT `#[non_exhaustive]`: a consumer that
/// must declare every bound writes the full struct literal, and a bound added
/// later then fails that consumer's build instead of silently taking a default
/// (such an addition ships as a minor-version bump while bage is pre-1.0).
///
/// A zero bound is legal and fails at once as the typed timeout of whatever
/// it bounds. Missing-executable patterns are validated before requests.
#[derive(Clone, Debug, PartialEq)]
pub struct ClientConfig {
    /// Bounds the `initialize` request. Default 30 s. Separate from
    /// `call_timeout` because a cold server's handshake can legitimately take
    /// far longer than any later request should.
    pub initialize_timeout: Duration,
    /// Bounds every other request's wait for its response. Default 30 s.
    pub call_timeout: Duration,
    /// Bounds [`Client::rename`]'s retries against a not-ready server.
    /// Default 30 s.
    pub rename_deadline: Duration,
    /// Pause between rename attempts. Default 300 ms.
    pub rename_retry: Duration,
    /// Bounds a code-navigation query's retries against a refusing server,
    /// and its wait for a server whose declared `ready_signals` do not hold:
    /// counted from the query's first send, or, for one not yet sent, from
    /// when the server stopped being ready. Default 30 s. A server that
    /// reloads for longer than this fails the query with
    /// [`LspError::NotReadyDeadline`] rather than answering it from a
    /// half-loaded workspace, so declare one that covers the longest reload
    /// the caller will wait out.
    pub query_deadline: Duration,
    /// Pause between query attempts. Default 300 ms.
    pub query_retry: Duration,
    /// Bounds [`Client::await_ready`]. Default 120 s.
    pub ready_deadline: Duration,
    /// Pause between readiness probes. Default 500 ms.
    pub ready_retry: Duration,
    /// Bounds the `shutdown` request in [`Client::close`]. Default 2 s.
    pub shutdown_timeout: Duration,
    /// How long [`Client::close`] waits for the child to exit after `exit`
    /// before killing it. Default 3 s.
    pub exit_deadline: Duration,
    /// Pause between child-exit checks within `exit_deadline`. Default 50 ms.
    pub exit_poll: Duration,
    /// The `processId` sent in `initialize`; `None` sends `null`. Default:
    /// this process's id. A server exits when the pid it was given stops
    /// being alive, and a server in another pid namespace (a container) sees
    /// the host's pid as dead from the start — such a server needs `None`.
    pub process_id: Option<u32>,
    /// The `initializationOptions` member of `initialize`, passed through
    /// VERBATIM; `None` omits the member entirely (a declared [`Value::Null`]
    /// still sends `null`). Default: `None`.
    ///
    /// Server behaviour bage cannot reach any other way is declared here — a
    /// TypeScript server's automatic type acquisition, which otherwise runs a
    /// package manager and reaches the network, is one. The shape is the
    /// SERVER's, so bage defines none of it and encodes no policy: the caller
    /// owns what its servers do.
    pub initialization_options: Option<Value>,
    /// The `capabilities.experimental` member of `initialize`, passed through
    /// VERBATIM; `None` omits it. Default: `None`. Server extensions a client
    /// must opt into — rust-analyzer's `serverStatusNotification` is one — are
    /// declared here; see [`ReadyFailure`].
    pub experimental_capabilities: Option<Value>,
    /// Server status notifications that end [`Client::await_ready`] at once
    /// with [`LspError::ServerReported`] or a declared-pattern
    /// [`LspError::MissingExecutable`]. Default: none, so readiness is
    /// decided by probing alone.
    pub ready_failures: Vec<ReadyFailure>,
    /// Literal diagnostic patterns whose captured executable must be installed.
    /// Empty by default; malformed patterns refuse before any request is sent.
    pub missing_executable_patterns: Vec<MissingExecutablePattern>,
    /// Server status notifications that must ALL match before
    /// [`Client::await_ready`] probes, and while every code-navigation query
    /// is asked and answered: an answer given while one does not hold is
    /// asked again (see [`LspError::NotReadyDeadline`]). Default: none, so
    /// readiness is decided by probing alone and every answer is taken.
    pub ready_signals: Vec<ReadySignal>,
    /// Diagnostics that end [`Client::await_ready`] at once, and fail
    /// [`Client::check_failures`], with a located
    /// [`LspError::ServerReported`]. Default: none, so no diagnostic stops
    /// anything.
    pub diagnostic_failures: Vec<DiagnosticFailure>,
    /// The `textDocument.hover.contentFormat` capability of `initialize`: the
    /// formats [`Client::hover`] accepts, most wanted first. Default:
    /// markdown, then plain text.
    ///
    /// WHY MARKDOWN FIRST: it is the one format in which every server keeps
    /// a symbol's signature apart from its documentation, in a code fence.
    /// Asked for plain text, rust-analyzer runs a heading into the code
    /// that follows it and drops code spans, and TypeScript's server joins
    /// the signature to the first sentence with nothing between. Plain text
    /// stays declared as the fallback for a server with no markdown.
    ///
    /// Empty omits the member, and the server then chooses for itself: gopls
    /// answers markdown; rust-analyzer, TypeScript's server and pyright
    /// answer plain text.
    pub hover_content_format: Vec<MarkupKind>,
    /// Bytes of server stderr kept for [`StderrTail`]. Default 16 KiB. Zero
    /// keeps nothing but still counts what was dropped.
    pub stderr_tail_bytes: usize,
}

impl Default for ClientConfig {
    fn default() -> Self {
        ClientConfig {
            initialize_timeout: DEFAULT_CALL_TIMEOUT,
            call_timeout: DEFAULT_CALL_TIMEOUT,
            rename_deadline: DEFAULT_RENAME_DEADLINE,
            rename_retry: DEFAULT_RENAME_RETRY,
            query_deadline: DEFAULT_QUERY_DEADLINE,
            query_retry: DEFAULT_QUERY_RETRY,
            ready_deadline: DEFAULT_READY_DEADLINE,
            ready_retry: DEFAULT_READY_RETRY,
            shutdown_timeout: DEFAULT_SHUTDOWN_TIMEOUT,
            exit_deadline: DEFAULT_EXIT_DEADLINE,
            exit_poll: DEFAULT_EXIT_POLL,
            process_id: Some(std::process::id()),
            initialization_options: None,
            experimental_capabilities: None,
            ready_failures: Vec::new(),
            missing_executable_patterns: Vec::new(),
            ready_signals: Vec::new(),
            diagnostic_failures: Vec::new(),
            hover_content_format: vec![MarkupKind::Markdown, MarkupKind::PlainText],
            stderr_tail_bytes: DEFAULT_STDERR_TAIL_BYTES,
        }
    }
}

/// What a readiness probe came back with, kept as data so a caller can tell a
/// server that answered nothing from one that refused or stayed silent.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProbeAnswer {
    /// The server answered, with no location: what a server still loading
    /// returns, and what a position that resolves to nothing returns.
    Empty,
    /// The server refused the request with a JSON-RPC error.
    Refused {
        /// The server's error message, verbatim.
        message: String,
    },
    /// No response arrived within the per-call bound.
    NoResponse {
        /// How long the probe waited.
        after: Duration,
    },
    /// The server answered with locations, every one in the probed file: a
    /// server still loading the rest of the workspace answers so, so it is
    /// no evidence the server can see past that file.
    SameFile {
        /// How many locations it gave.
        locations: usize,
    },
}

impl std::fmt::Display for ProbeAnswer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ProbeAnswer::Empty => f.write_str("empty result"),
            ProbeAnswer::Refused { message } => write!(f, "refused: {message}"),
            ProbeAnswer::NoResponse { after } => write!(f, "no response after {after:?}"),
            ProbeAnswer::SameFile { locations } => {
                write!(f, "{locations} location(s), all in the probed file")
            }
        }
    }
}

/// One position [`Client::await_ready_by`] may probe: a use, in `path`, of a
/// name the workspace defines in ANOTHER file — an import's use, a call into
/// another module. `line` and `character` are zero-based, the character in
/// UTF-16 code units; `content` is the document's authoritative text.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ReadyProbe<'a> {
    /// The probed document.
    pub path: &'a str,
    /// Its text, sent to the server when it does not already hold it.
    pub content: &'a str,
    /// Zero-based line.
    pub line: u32,
    /// Zero-based character, in UTF-16 code units.
    pub character: u32,
}

/// A candidate of a readiness wait that ran out, with the server's last
/// answer to it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProbeTried {
    /// The probed document.
    pub path: String,
    /// Zero-based line.
    pub line: u32,
    /// Zero-based character, in UTF-16 code units.
    pub character: u32,
    /// What the last probe at this position came back with.
    pub last: ProbeAnswer,
}

/// Prints each candidate on its own line, positions zero-based as sent.
struct Tried<'a>(&'a [ProbeTried]);

impl std::fmt::Display for Tried<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        for t in self.0 {
            write!(f, "\n  {}:{}:{}: {}", t.path, t.line, t.character, t.last)?;
        }
        Ok(())
    }
}

/// Prints each failing diagnostic on its own line, positions one-based as an
/// editor shows them.
struct Located<'a>(&'a [PublishedDiagnostic]);

impl std::fmt::Display for Located<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        for d in self.0 {
            write!(
                f,
                "\n  at {}:{}:{}: {}",
                d.path,
                d.start_line + 1,
                d.start_char + 1,
                d.message
            )?;
            match (&d.source, &d.code) {
                (Some(source), Some(code)) => write!(f, " [{source} {code}]")?,
                (Some(tag), None) | (None, Some(tag)) => write!(f, " [{tag}]")?,
                (None, None) => {}
            }
        }
        Ok(())
    }
}

/// A caller-declared diagnostic with an executable between two literal delimiters.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MissingExecutablePattern {
    /// Literal text immediately before the executable.
    pub prefix: String,
    /// Literal text immediately after the executable.
    pub suffix: String,
}

impl MissingExecutablePattern {
    fn validate(&self) -> Result<(), LspError> {
        if self.prefix.is_empty()
            || self.suffix.is_empty()
            || self.prefix.chars().any(char::is_control)
            || self.suffix.chars().any(char::is_control)
        {
            return Err(LspError::InvalidMissingExecutablePattern);
        }
        Ok(())
    }

    fn extract<'a>(&self, message: &'a str) -> Option<&'a str> {
        let (_, tail) = message.split_once(&self.prefix)?;
        let (executable, _) = tail.split_once(&self.suffix)?;
        (!executable.is_empty()
            && !executable
                .chars()
                .any(|c| c.is_control() || c == '"' || c == '\\'))
        .then_some(executable)
    }
}

#[cfg(test)]
mod missing_executable_tests {
    use super::MissingExecutablePattern;

    #[test]
    fn only_an_explicit_missing_executable_diagnostic_is_terminal() {
        let pattern = MissingExecutablePattern {
            prefix: "exec: \"".into(),
            suffix: "\": executable file not found in $PATH".into(),
        };
        for executable in ["go", "cargo", "tool-name", "/tools/my tool"] {
            let message = format!(
                "load failed: exec: \"{executable}\": executable file not found in $PATH: stderr:"
            );
            assert_eq!(pattern.extract(&message), Some(executable));
        }
        for message in [
            "no views",
            "still loading",
            "go command required",
            "file not found",
            "exec: \"go\": permission denied",
            "exec: \"a\": permission denied; exec: \"b\": executable file not found in $PATH",
            "exec: \"\": executable file not found in $PATH",
            "exec: \"go\nother\": executable file not found in $PATH",
            "exec: \"go\\other\": executable file not found in $PATH",
            "exec: \"go\"other\": executable file not found in $PATH",
            "exec: \"go\": executable file not found in project",
        ] {
            assert_eq!(pattern.extract(message), None, "{message:?}");
        }
    }
}

/// Errors surfaced by the LSP boundary.
#[derive(Debug, Error)]
pub enum LspError {
    /// An executable diagnostic cannot be matched without valid literal delimiters.
    #[error(
        "lsp: missing-executable pattern requires nonempty prefix and suffix without control characters"
    )]
    InvalidMissingExecutablePattern,
    /// The source contains an invalid UTF-8 sequence at the given byte.
    #[error("lsp: malformed UTF-8 at byte {0}")]
    MalformedUtf8(usize),
    /// Reading a file referenced by a WorkspaceEdit failed.
    #[error("lsp: read {path:?}: {source}")]
    Read {
        /// The file that could not be read.
        path: String,
        /// The underlying I/O error.
        source: io::Error,
    },
    /// `new_stdio` was given an empty server command.
    #[error("lsp: empty server command")]
    EmptyCommand,
    /// Spawning the language-server subprocess failed.
    #[error("lsp: start {command:?}: {source}")]
    Spawn {
        /// The program that failed to start.
        command: String,
        /// The underlying spawn error.
        source: io::Error,
    },
    /// The directory [`Client::new_stdio_in`] was asked to start the server
    /// in is not a readable directory. Separate from [`LspError::Spawn`],
    /// whose "not found" means the server program itself is missing.
    #[error("lsp: start in {dir:?}: {source}")]
    WorkingDir {
        /// The directory the server was to start in.
        dir: PathBuf,
        /// Why it cannot be used.
        source: io::Error,
    },
    /// The server answered a request with a JSON-RPC error.
    #[error("lsp: {method}: {message}")]
    Rpc {
        /// The request method.
        method: String,
        /// The server's error message.
        message: String,
    },
    /// A server whose declared [`ClientConfig::ready_signals`] held from
    /// question to answer refused a code-navigation query with a JSON-RPC
    /// error LSP does not mark as worth asking again. That is the server's
    /// answer, the same however often it is asked: gopls refuses a use of a
    /// package it cannot find this way, where other servers answer empty.
    ///
    /// Returned at once and never retried. A server that declares no signal
    /// cannot say it is loaded, so, unless a declared missing-executable
    /// pattern matches, its refusals stay "not yet" and end as
    /// [`LspError::QueryDeadline`]; so do the codes LSP gives for asking
    /// again (`RequestCancelled`, `ContentModified`, `ServerCancelled`,
    /// `ServerNotInitialized`).
    #[error("lsp: {method}: refused: {message}")]
    Refused {
        /// The request method.
        method: String,
        /// The server's `error.code`; `None` when it sent no number.
        code: Option<i64>,
        /// The server's `error.message`.
        message: String,
    },
    /// The server cannot run a tool its workspace requires.
    #[error(
        "lsp: {method}: required executable `{executable}` was not found; put `{executable}` on PATH. Server said: {message}{}{stderr}",
        Located(.locations)
    )]
    MissingExecutable {
        /// The request or notification that carried the failure.
        method: String,
        /// The executable named by the server.
        executable: String,
        /// The server's complete diagnostic.
        message: String,
        /// Locations retained from a declared diagnostic failure.
        locations: Vec<PublishedDiagnostic>,
        /// Captured server stderr at refusal.
        stderr: Box<StderrTail>,
    },
    /// The connection closed while a request was outstanding.
    #[error("lsp: {method}: connection closed")]
    Closed {
        /// The request method.
        method: String,
    },
    /// No response arrived within the per-call bound.
    #[error("lsp: {method}: no response after {after:?}{context}", context = request.as_ref().map(|event| format!(" ({event})")).unwrap_or_default())]
    Timeout {
        /// The request method.
        method: String,
        /// How long the call waited.
        after: Duration,
        /// Correlation metadata when request tracing was enabled.
        request: Option<Box<RequestTraceEvent>>,
    },
    /// The rename retry loop exhausted its deadline against a server that
    /// never became ready.
    #[error("lsp: rename {path:?}: not ready after {after:?}: {last}")]
    RenameDeadline {
        /// The file the rename targeted.
        path: String,
        /// The configured rename deadline.
        after: Duration,
        /// The last not-ready error observed.
        last: String,
    },
    /// A code-navigation query kept being REFUSED (JSON-RPC error) by a server
    /// that never became ready within its deadline.
    ///
    /// Only refusals that may mean "not yet" get here: from a server that
    /// declares no [`ClientConfig::ready_signals`], given while a declared
    /// signal did not hold, or with a code LSP marks retryable. A ready
    /// server's other refusals are [`LspError::Refused`] at once.
    ///
    /// This covers only the refusing server. A server that is still indexing
    /// far more often ANSWERS with an empty result, which is indistinguishable
    /// on the wire from a genuine no-result and therefore never reaches this
    /// variant — see [`LspError::ReadyProbeDeadline`] and
    /// [`Client::await_ready`] for the outcome that does carry readiness, and
    /// [`LspError::NotReadyDeadline`] for a query answered only while a
    /// declared ready signal did not hold.
    #[error("lsp: {method} {path:?}: not ready after {after:?}: {last}")]
    QueryDeadline {
        /// The request method.
        method: String,
        /// The file the query targeted.
        path: String,
        /// The configured query deadline.
        after: Duration,
        /// The last not-ready error observed.
        last: String,
    },
    /// A batch call gave this ask up unanswered because the server went
    /// silent: another ask of the same batch ran out its `query_deadline`
    /// with no answer while the server was ready, and the server had
    /// answered nothing sent at or after that ask's last request. Waiting
    /// longer would only make every later ask run out its own deadline in
    /// turn. A server that answers in arrival order and is stuck on one
    /// request past its deadline is judged silent too, so this ask might have
    /// been answered had the batch waited.
    ///
    /// The ask that ran out keeps its own [`LspError::QueryDeadline`], here
    /// as `cause`. Every ask not yet sent, waiting to be sent again, or still
    /// in flight ends with this; each request still in flight was cancelled
    /// with `$/cancelRequest`. Not fatal to the transport: every cancel was
    /// written, so the connection is still open, and whether to ask the
    /// server again is the caller's choice. When a cancel cannot be written,
    /// these asks get that transport error instead.
    ///
    /// The batch ends about one `query_deadline` after the server's last
    /// answer when `call_timeout` is at least `query_deadline`; up to
    /// `query_deadline` + `call_timeout` + `query_retry` after it when a
    /// shorter `call_timeout` retries first; up to two `query_deadline`s
    /// when the batch must first change the text of an open document.
    #[error(
        "lsp: {method} {path:?}: not answered: the batch stopped when the server stayed silent: {cause}"
    )]
    BatchStopped {
        /// The request method.
        method: String,
        /// The file the query targeted.
        path: String,
        /// Whether this ask's request was ever written to the server.
        sent: bool,
        /// The index, in the batch, of the ask whose deadline stopped it.
        at: usize,
        /// That ask's own outcome, a [`LspError::QueryDeadline`].
        cause: Box<LspError>,
    },
    /// A code-navigation query found no moment, within its deadline, when
    /// the server was ready from question to answer: every declared
    /// [`ReadySignal`] held when it was asked AND when it answered, with no
    /// withdrawal in between.
    ///
    /// A server that withdraws its signal is loading again, and what it
    /// answers meanwhile may be incomplete: rust-analyzer answers
    /// `prepareCallHierarchy` and `outgoingCalls` EMPTY while it is not
    /// quiescent. Such an answer is never returned. The query waits for the
    /// signal to hold again and asks again, until `query_deadline` from its
    /// first send (or, for a query never sent, until the signal has stayed
    /// withdrawn that long), and then fails with this.
    ///
    /// Only a declared signal can tell: with none declared every answer is
    /// taken. A [`ReadyMode::Once`] signal is never withdrawn once met, so
    /// it holds back answers only until then. The server's stderr is not
    /// carried, because one stalled batch fails every query in it at once;
    /// read it with [`Client::stderr_tail`].
    #[error(
        "lsp: {method} {path:?}: never answered while ready within {after:?} ({withdrawals} withdrawal(s) of the ready signal meanwhile); waiting on: {}; latest: {}",
        .signal.as_ref().map_or_else(
            || "none now, but one was withdrawn while the answer was on its way".to_string(),
            |s| format!("{} {}", s.method, s.when)
        ),
        .latest.as_ref().map_or_else(|| "none".to_string(), |params| params.to_string())
    )]
    NotReadyDeadline {
        /// The request method.
        method: String,
        /// The file the query targeted.
        path: String,
        /// The configured query deadline.
        after: Duration,
        /// The declared signal that did not hold when the query gave up;
        /// `None` when every signal held then, and the last answer was
        /// refused only because a withdrawal fell while it was on its way.
        /// Boxed, as `latest` is, because both hold JSON of any size.
        signal: Option<Box<ReadySignal>>,
        /// The latest params the server sent for that signal's method;
        /// `None` when it sent none, or when `signal` is `None`.
        latest: Option<Box<Value>>,
        /// How many times the server withdrew its signal while the batch
        /// this query belongs to ran.
        withdrawals: u64,
    },
    /// [`Client::await_ready`] waited its whole deadline for a declared
    /// [`ReadySignal`] the server never sent (or sent and withdrew), so the
    /// server never said it had finished loading and was not probed past
    /// that. A caller that gets it must not proceed to query.
    #[error(
        "lsp: not ready: {} did not report {} within {after:?}; latest: {}{stderr}",
        .signal.method,
        .signal.when,
        .latest.as_ref().map_or_else(|| "none".to_string(), |params| params.to_string())
    )]
    ReadySignalDeadline {
        /// The declared signal that did not hold when the deadline passed.
        /// Boxed, as `latest` is, because both hold JSON of any size and
        /// every fallible call here returns this enum by value.
        signal: Box<ReadySignal>,
        /// The latest params the server sent for the signal's method; `None`
        /// when it never sent that method at all.
        latest: Option<Box<Value>>,
        /// The configured readiness deadline.
        after: Duration,
        /// The server's recent stderr.
        stderr: StderrTail,
    },
    /// [`Client::await_ready`] probed for its whole deadline, every declared
    /// signal holding, and the probe position never produced a location, so
    /// the server is not ready to be queried. A caller that gets it must not
    /// proceed to query, because every answer it would receive is an empty
    /// result it cannot interpret.
    #[error(
        "lsp: not ready: {path:?}:{line}:{character} unresolved after {after:?}: {last}{stderr}"
    )]
    ReadyProbeDeadline {
        /// The file the probe targeted.
        path: String,
        /// Zero-based probe line.
        line: u32,
        /// Zero-based probe character, in UTF-16 code units.
        character: u32,
        /// The configured readiness deadline.
        after: Duration,
        /// What the last probe came back with.
        last: ProbeAnswer,
        /// The server's recent stderr.
        stderr: StderrTail,
    },
    /// [`Client::await_ready_by`] probed for its whole deadline, every
    /// declared signal holding, and no candidate was ever answered with a
    /// definition in another file (nor, under a declared signal, with any
    /// location), so the server is not ready to be queried.
    #[error(
        "lsp: not ready: no probe resolved past its own file within {after:?}:{}{stderr}",
        Tried(.probes)
    )]
    ReadyProbesDeadline {
        /// Every candidate and the server's last answer to it, in the order
        /// given.
        probes: Vec<ProbeTried>,
        /// The configured readiness deadline.
        after: Duration,
        /// The server's recent stderr.
        stderr: StderrTail,
    },
    /// [`Client::await_ready_by`] was given no candidate, so nothing could
    /// ever show the server ready.
    #[error("lsp: not ready: no readiness probe was given")]
    NoReadyProbe,
    /// A readiness candidate sits on the blank name `_`, which names nothing
    /// a server can resolve (`use T as _`, Go's `import _`, the lifetime
    /// `'_`): probing it would wait out the whole deadline. Refused before
    /// anything is sent.
    #[error("lsp: readiness probe {path:?}:{line}:{character} is on `_`, which names nothing")]
    BlankProbe {
        /// The probed document.
        path: String,
        /// Zero-based line.
        line: u32,
        /// Zero-based character, in UTF-16 code units.
        character: u32,
    },
    /// The server said the project did not load: a declared [`ReadyFailure`]
    /// or [`DiagnosticFailure`] holds. Returned by [`Client::await_ready`],
    /// which stops at once rather than probing a server that has given up,
    /// and by [`Client::check_failures`]. A matching declared executable pattern
    /// instead returns [`LspError::MissingExecutable`] with the same context.
    #[error(
        "lsp: not ready: server reported failure via {method}: {message}{}{stderr}",
        Located(.locations)
    )]
    ServerReported {
        /// The notification method that carried the failure;
        /// [`PUBLISH_DIAGNOSTICS_METHOD`] when only a diagnostic rule held.
        method: String,
        /// The server's own message: the matched notification's, or the
        /// first failing diagnostic's when only a diagnostic rule held.
        message: String,
        /// Every diagnostic a declared [`DiagnosticFailure`] holds on, each
        /// with its document, range, source and code. Empty when the server
        /// located nothing in a diagnostic, or when no diagnostic rule is
        /// declared: a server may name the place only in `message` or on
        /// `stderr`.
        locations: Vec<PublishedDiagnostic>,
        /// The server's recent stderr.
        stderr: StderrTail,
    },
    /// The server's `initialize` answer did not advertise the capability a
    /// request needs, so the request was never sent. Distinct from an empty
    /// result: a server that cannot answer must not be read as one that looked
    /// and found nothing.
    #[error("lsp: {method}: server does not advertise {capability}")]
    Unsupported {
        /// The request that was refused.
        method: String,
        /// The `ServerCapabilities` member that is absent, `null` or `false`.
        capability: String,
    },
    /// The server never published diagnostics within the timeout.
    #[error("lsp: awaiting diagnostics for {path:?}: no publish after {after:?}")]
    DiagnosticsTimeout {
        /// The file diagnostics were awaited for.
        path: String,
        /// How long the wait lasted.
        after: Duration,
    },
    /// Writing to or managing the transport failed.
    #[error("lsp: {0}")]
    Io(#[from] io::Error),
    /// A request was issued after [`LspPool::shutdown`]; the pool is terminal
    /// and never silently respawns a server once closed.
    #[error("lsp: pool shut down")]
    PoolShutdown,
    /// A pooled server cell was invalidated (concurrently evicted/removed)
    /// while the pool is still LIVE — DISTINCT from [`LspError::PoolShutdown`]
    /// (which is reserved for a terminally-closed pool). [`LspPool::with_client`]
    /// retries this against a fresh reservation; it is an internal retry signal,
    /// never surfaced to callers on the happy path.
    #[error("lsp: pooled server cell invalidated; retrying")]
    CellInvalidated,
}

/// Classifies a transport-fatal error: the connection is gone, so a pooled
/// server can never serve again and its entry must be invalidated (next
/// acquire respawns). `Closed` = read loop hit EOF; `Io` = a write failed
/// (e.g. `BrokenPipe` to a killed child). `Timeout`/`Rpc`/`RenameDeadline`
/// are NOT fatal — the server is alive, just slow or refusing one request.
fn is_fatal_transport(e: &LspError) -> bool {
    matches!(e, LspError::Closed { .. } | LspError::Io(_))
}

// ---------------------------------------------------------------------------
// Pure conversion (Go convert.go)
// ---------------------------------------------------------------------------

/// Maps a zero-based LSP position to a UTF-8 byte offset within `src`.
///
/// An LSP position is (line, character) where `line` counts '\n'-terminated
/// lines from zero and `character` counts UTF-16 code units from the line
/// start: an astral rune (> U+FFFF) is a surrogate pair and counts as TWO
/// units, everything else as one. The walk advances whole chars, debiting the
/// UTF-16 budget, so a budget landing inside a surrogate pair clamps forward
/// to the char's end.
///
/// Clamping follows the LSP spec: a line beyond the last resolves to the end
/// of `src`; a character beyond the line's content resolves to the line end
/// (the terminating '\n' is never crossed). The only rejected input is a
/// malformed UTF-8 sequence encountered while consuming characters on the
/// target line.
///
/// Each call walks the text from its start: it converts ONE position. A
/// caller converting several positions in one file builds one [`TextIndex`]
/// and asks it, or the walks add up to the square of the file's size.
pub fn byte_offset(src: &[u8], line: u32, character: u32) -> Result<usize, LspError> {
    // Phase 1: walk to the start byte of the target line by counting newlines.
    let mut line_start = 0usize;
    let mut ln = 0u32;
    while ln < line {
        match src[line_start..].iter().position(|&b| b == b'\n') {
            // Line beyond EOF: clamp to end of src.
            None => return Ok(src.len()),
            Some(nl) => {
                line_start += nl + 1;
                ln += 1;
            }
        }
    }

    // Phase 2: consume `character` UTF-16 code units along this line,
    // advancing one char at a time. Stop at the terminating '\n' or EOF.
    let mut offset = line_start;
    let mut consumed = 0u32;
    while consumed < character && offset < src.len() {
        if src[offset] == b'\n' {
            // Character index past the line's content: clamp to line end.
            return Ok(offset);
        }
        let (c, size) = decode_char(&src[offset..]).ok_or(LspError::MalformedUtf8(offset))?;
        consumed += c.len_utf16() as u32;
        offset += size;
    }
    Ok(offset)
}

/// Maps a UTF-8 byte offset within `src` to the zero-based LSP position
/// (line, UTF-16 character) naming it — the inverse of [`byte_offset`], and
/// the entry point for a byte-addressed caller asking a query method about a
/// span it already holds.
///
/// An offset past the end of `src` clamps to the end. An offset landing INSIDE
/// a multi-byte char rounds DOWN to that char's position: a position must name
/// a whole character, and rounding down keeps a symbol's start byte naming the
/// symbol rather than the character after it.
///
/// Each call walks the text from its start: it converts ONE position; see
/// [`TextIndex`] for many.
pub fn position_at(src: &[u8], byte: usize) -> Result<(u32, u32), LspError> {
    let target = byte.min(src.len());
    let mut line = 0u32;
    let mut line_start = 0usize;
    for (i, &b) in src[..target].iter().enumerate() {
        if b == b'\n' {
            line += 1;
            line_start = i + 1;
        }
    }
    let mut character = 0u32;
    let mut offset = line_start;
    while offset < target {
        let (c, size) = decode_char(&src[offset..]).ok_or(LspError::MalformedUtf8(offset))?;
        // A target inside this char rounds down: stop before counting it.
        if offset + size > target {
            break;
        }
        character += c.len_utf16() as u32;
        offset += size;
    }
    Ok((line, character))
}

/// One file's text indexed for LSP positions, built in one pass: where each
/// line starts, every char whose UTF-16 width differs from its UTF-8 width,
/// and every malformed UTF-8 sequence. [`TextIndex::position_at`] and
/// [`TextIndex::byte_offset`] then answer by binary search and agree exactly
/// with [`position_at`] and [`byte_offset`], which walk the text for each call
/// — a cost a caller converting many positions in one file pays once here
/// instead. A long line costs no more than a short one, so a minified file
/// with millions of positions on its single line stays linear.
#[derive(Debug, Clone)]
pub struct TextIndex {
    /// Byte offset where each zero-based line starts; `[0]` is 0.
    line_starts: Vec<usize>,
    /// Every non-ASCII char in source order: its UTF-8 bytes always outnumber
    /// its UTF-16 units.
    wide: Vec<WideChar>,
    /// Where each malformed UTF-8 sequence starts, in source order.
    malformed: Vec<usize>,
    /// The text's length in bytes.
    len: usize,
}

/// A non-ASCII char of a [`TextIndex`]ed text.
#[derive(Debug, Clone, Copy)]
struct WideChar {
    /// Its first byte.
    start: usize,
    /// Its width in UTF-8 bytes (2 to 4).
    bytes: u8,
    /// Its width in UTF-16 code units (1 or 2).
    units: u8,
    /// Bytes minus units over every wide char before this one.
    excess_before: usize,
}

impl TextIndex {
    /// Indexes `src`. Never fails: a malformed sequence is recorded, and the
    /// queries that would have to read through it report it as
    /// [`LspError::MalformedUtf8`], as the walking functions do.
    pub fn new(src: &[u8]) -> TextIndex {
        let mut line_starts = vec![0];
        line_starts.extend(
            src.iter()
                .enumerate()
                .filter(|(_, b)| **b == b'\n')
                .map(|(i, _)| i + 1),
        );
        let mut wide = Vec::new();
        let mut malformed = Vec::new();
        let mut excess = 0usize;
        let mut at = 0usize;
        for chunk in src.utf8_chunks() {
            let valid = chunk.valid();
            for (i, c) in valid.char_indices().filter(|(_, c)| !c.is_ascii()) {
                let (bytes, units) = (c.len_utf8(), c.len_utf16());
                wide.push(WideChar {
                    start: at + i,
                    bytes: bytes as u8,
                    units: units as u8,
                    excess_before: excess,
                });
                excess += bytes - units;
            }
            at += valid.len();
            if !chunk.invalid().is_empty() {
                malformed.push(at);
                at += chunk.invalid().len();
            }
        }
        TextIndex {
            line_starts,
            wide,
            malformed,
            len: src.len(),
        }
    }

    /// [`position_at`] by binary search.
    pub fn position_at(&self, byte: usize) -> Result<(u32, u32), LspError> {
        let target = byte.min(self.len);
        let line = self.line_starts.partition_point(|&s| s <= target) - 1;
        let base = self.line_starts[line];
        if let Some(m) = self.first_malformed_from(base).filter(|&m| m < target) {
            return Err(LspError::MalformedUtf8(m));
        }
        // An offset inside a char names that char: round down to its start.
        let k = self.wide.partition_point(|w| w.start < target);
        let target = match k.checked_sub(1).map(|i| self.wide[i]) {
            Some(w) if w.start >= base && w.start + usize::from(w.bytes) > target => w.start,
            _ => target,
        };
        Ok((line as u32, self.units_between(base, target) as u32))
    }

    /// [`byte_offset`] by binary search.
    pub fn byte_offset(&self, line: u32, character: u32) -> Result<usize, LspError> {
        let line = line as usize;
        let Some(&base) = self.line_starts.get(line) else {
            return Ok(self.len);
        };
        // The line's own end: its `\n`, or the end of the text.
        let end = self
            .line_starts
            .get(line + 1)
            .map_or(self.len, |next| next - 1);
        let character = character as usize;
        let mut limit = end;
        if let Some(m) = self.first_malformed_from(base).filter(|&m| m < end) {
            if self.units_between(base, m) < character {
                return Err(LspError::MalformedUtf8(m));
            }
            limit = m;
        }
        // The wide chars of this line ahead of `limit`; the walk consumes
        // every one that starts before `character` units are spent.
        let first = self.wide.partition_point(|w| w.start < base);
        let last = self.wide.partition_point(|w| w.start < limit);
        let consumed = self.wide[first..last]
            .partition_point(|w| self.units_between(base, w.start) < character);
        let Some(w) = consumed.checked_sub(1).map(|i| self.wide[first + i]) else {
            return Ok((base + character).min(limit));
        };
        let after = w.start + usize::from(w.bytes);
        let spent = self.units_between(base, w.start) + usize::from(w.units);
        if spent >= character {
            return Ok(after);
        }
        Ok((after + (character - spent)).min(limit))
    }

    /// UTF-16 units between two char boundaries of one line, `from <= to`,
    /// with no malformed sequence between them.
    fn units_between(&self, from: usize, to: usize) -> usize {
        let excess_at = |at: usize| {
            let k = self.wide.partition_point(|w| w.start < at);
            match k.checked_sub(1).map(|i| self.wide[i]) {
                Some(w) => w.excess_before + usize::from(w.bytes - w.units),
                None => 0,
            }
        };
        (to - from) - (excess_at(to) - excess_at(from))
    }

    /// The first malformed sequence starting at or after `from`.
    fn first_malformed_from(&self, from: usize) -> Option<usize> {
        let k = self.malformed.partition_point(|&m| m < from);
        self.malformed.get(k).copied()
    }
}

/// Whether the word at `probe`'s position is the blank name `_`: the run of
/// identifier characters around it is exactly one underscore.
fn on_blank_name(probe: &ReadyProbe<'_>) -> bool {
    let text = probe.content.as_bytes();
    let Ok(at) = TextIndex::new(text).byte_offset(probe.line, probe.character) else {
        return false;
    };
    let word = |b: &u8| b.is_ascii_alphanumeric() || *b == b'_' || !b.is_ascii();
    let start = text[..at]
        .iter()
        .rposition(|b| !word(b))
        .map_or(0, |i| i + 1);
    let end = text[at..]
        .iter()
        .position(|b| !word(b))
        .map_or(text.len(), |i| at + i);
    &text[start..end] == b"_"
}

/// Whether a location's `path` names the same file as `probed`: equal as
/// written once both are spelled as a URI would spell them, or equal once
/// the filesystem resolves both (a symlinked root, another letter case).
fn same_file(path: &str, probed: &str) -> bool {
    let probed = uri_to_path(&file_uri(probed));
    path == probed
        || matches!(
            (fs::canonicalize(path), fs::canonicalize(&probed)),
            (Ok(a), Ok(b)) if a == b
        )
}

/// Decodes the first UTF-8 char in `bytes`, returning it with its byte width,
/// or `None` for an invalid or truncated sequence (the Rust shape of Go's
/// `utf8.DecodeRune` returning `(RuneError, 1)`).
fn decode_char(bytes: &[u8]) -> Option<(char, usize)> {
    let take = bytes.len().min(4);
    let valid = match std::str::from_utf8(&bytes[..take]) {
        Ok(s) => s,
        Err(e) if e.valid_up_to() > 0 => {
            std::str::from_utf8(&bytes[..e.valid_up_to()]).expect("validated prefix")
        }
        Err(_) => return None,
    };
    valid.chars().next().map(|c| (c, c.len_utf8()))
}

/// Flattens a `WorkspaceEdit` into [`FileEdit`]s. Both representations are
/// honored: the legacy `changes` map and the versioned `document_changes`
/// (resource operations inside `DocumentChanges::Operations` carry no text
/// edits and are skipped). For each text edit the file's current bytes are
/// obtained via the injected `read` function (invoked at most once per
/// distinct file) and the edit's UTF-16 range is converted to byte offsets via
/// [`byte_offset`]. URIs resolve to filesystem paths with percent-decoding.
/// Order mirrors Go: `changes` first (map iteration order — downstream
/// `splice_edits` sorts per file), then `document_changes`.
pub fn workspace_edit_to_file_edits(
    we: &lt::WorkspaceEdit,
    mut read: impl FnMut(&str) -> io::Result<Vec<u8>>,
) -> Result<Vec<FileEdit>, LspError> {
    let mut out: Vec<FileEdit> = Vec::new();
    // One position index per file: a rename can touch a file in thousands of
    // places, and each edit converts two positions.
    let mut cache: HashMap<String, TextIndex> = HashMap::new();

    let mut convert =
        |path: &str, edits: &[lt::TextEdit], out: &mut Vec<FileEdit>| -> Result<(), LspError> {
            if !cache.contains_key(path) {
                let bytes = read(path).map_err(|source| LspError::Read {
                    path: path.to_string(),
                    source,
                })?;
                cache.insert(path.to_string(), TextIndex::new(&bytes));
            }
            let index = &cache[path];
            for e in edits {
                let start = index.byte_offset(e.range.start.line, e.range.start.character)?;
                let end = index.byte_offset(e.range.end.line, e.range.end.character)?;
                out.push(FileEdit {
                    path: path.to_string(),
                    start_byte: start,
                    end_byte: end,
                    new_text: e.new_text.clone(),
                });
            }
            Ok(())
        };

    if let Some(changes) = &we.changes {
        for (uri, edits) in changes {
            convert(&uri_to_path(uri), edits, &mut out)?;
        }
    }
    if let Some(doc_changes) = &we.document_changes {
        let tdes: Vec<&lt::TextDocumentEdit> = match doc_changes {
            lt::DocumentChanges::Edits(edits) => edits.iter().collect(),
            lt::DocumentChanges::Operations(ops) => ops
                .iter()
                .filter_map(|op| match op {
                    lt::DocumentChangeOperation::Edit(tde) => Some(tde),
                    lt::DocumentChangeOperation::Op(_) => None,
                })
                .collect(),
        };
        for tde in tdes {
            let edits: Vec<lt::TextEdit> = tde
                .edits
                .iter()
                .map(|e| match e {
                    lt::OneOf::Left(te) => te.clone(),
                    lt::OneOf::Right(annotated) => annotated.text_edit.clone(),
                })
                .collect();
            convert(&uri_to_path(&tde.text_document.uri), &edits, &mut out)?;
        }
    }
    Ok(out)
}

/// Reports whether `we` carries at least one edit. An empty `WorkspaceEdit`
/// from a rename means the server has not yet resolved the symbol's
/// references (still indexing); [`Client::rename`] treats that as not-ready
/// and retries.
fn workspace_edit_has_changes(we: &lt::WorkspaceEdit) -> bool {
    if we.changes.as_ref().is_some_and(|m| !m.is_empty()) {
        return true;
    }
    match &we.document_changes {
        Some(lt::DocumentChanges::Edits(v)) => !v.is_empty(),
        Some(lt::DocumentChanges::Operations(v)) => !v.is_empty(),
        None => false,
    }
}

// ---------------------------------------------------------------------------
// URI helpers (Go go.lsp.dev/uri equivalents)
// ---------------------------------------------------------------------------

/// Builds a `file://` URI for `path`, percent-encoding bytes outside the URI
/// path-safe set (mirrors Go `uri.File`: a space becomes `%20`, `#` becomes
/// `%23`, while `/`, `+`, `=`, `:` and friends stay literal).
pub fn file_uri(path: &str) -> lt::Uri {
    let mut out = String::with_capacity(path.len() + 7);
    out.push_str("file://");
    for &b in path.as_bytes() {
        let keep = b.is_ascii_alphanumeric()
            || matches!(
                b,
                b'-' | b'.'
                    | b'_'
                    | b'~'
                    | b'/'
                    | b'$'
                    | b'&'
                    | b'+'
                    | b','
                    | b';'
                    | b'='
                    | b':'
                    | b'@'
                    | b'!'
                    | b'\''
                    | b'('
                    | b')'
                    | b'*'
            );
        if keep {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out.parse().expect("percent-encoded file URI is valid")
}

/// Resolves a `file://` URI back to a filesystem path, percent-decoding the
/// escaped bytes (mirrors Go `DocumentURI.Filename`). A non-file URI is
/// returned as-is minus its scheme, best-effort.
pub fn uri_to_path(uri: &lt::Uri) -> String {
    uri_str_to_path(uri.as_str())
}

/// String-level body of [`uri_to_path`], usable where only the raw URI text
/// is at hand (the initialize root URI).
fn uri_str_to_path(s: &str) -> String {
    let rest = s.strip_prefix("file://").unwrap_or(s);
    // Strip a non-empty authority (file://host/path); file:///path has an
    // empty authority and starts directly with '/'.
    let path = if rest.starts_with('/') {
        rest
    } else {
        match rest.find('/') {
            Some(i) => &rest[i..],
            None => rest,
        }
    };
    let mut bytes = Vec::with_capacity(path.len());
    let raw = path.as_bytes();
    let mut i = 0;
    while i < raw.len() {
        if raw[i] == b'%' && i + 2 < raw.len() {
            let hex = std::str::from_utf8(&raw[i + 1..i + 3]).ok();
            if let Some(b) = hex.and_then(|h| u8::from_str_radix(h, 16).ok()) {
                bytes.push(b);
                i += 3;
                continue;
            }
        }
        bytes.push(raw[i]);
        i += 1;
    }
    String::from_utf8_lossy(&bytes).into_owned()
}

/// Maps a file path's extension to the LSP `textDocument` languageId the
/// server expects in didOpen. A wrong languageId makes a server skip
/// analysis; unknown extensions fall back to "plaintext".
fn language_id_for_path(path: &str) -> &'static str {
    let ext = path.rsplit_once('.').map(|(_, e)| e).unwrap_or("");
    match ext {
        "go" => "go",
        "py" => "python",
        "ts" => "typescript",
        "tsx" => "typescriptreact",
        "js" | "jsx" => "javascript",
        "rs" => "rust",
        "swift" => "swift",
        "json" => "json",
        "html" => "html",
        "css" => "css",
        _ => "plaintext",
    }
}

// ---------------------------------------------------------------------------
// Workspace priming
// ---------------------------------------------------------------------------

/// Cap on how many same-language sibling files workspace priming will
/// `didOpen` before a rename, bounding both the filesystem walk and the
/// number of notifications sent to the server.
const PRIME_FILE_CAP: usize = 200;

/// Environment variable that disables workspace priming when set to `"1"`.
pub const NO_PRIME_ENV: &str = "BAGE_LSP_NO_PRIME";

/// Walks `root` depth-first collecting the files `keep` accepts, capped at
/// `cap` results. Hidden (dot-prefixed) directories plus `target/` and
/// `node_modules/` are skipped, entries are visited in sorted order for
/// determinism, and unreadable directories are silently ignored.
fn walk_files(root: &Path, cap: usize, keep: &dyn Fn(&Path) -> bool) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(rd) = fs::read_dir(&dir) else { continue };
        let mut entries: Vec<PathBuf> = rd.filter_map(|e| e.ok().map(|e| e.path())).collect();
        entries.sort();
        for p in entries {
            let name = p.file_name().and_then(|n| n.to_str()).unwrap_or_default();
            if p.is_dir() {
                if name.starts_with('.') || name == "target" || name == "node_modules" {
                    continue;
                }
                stack.push(p);
            } else if keep(&p) {
                out.push(p);
                if out.len() >= cap {
                    return out;
                }
            }
        }
    }
    out
}

/// Discovers source files under `root` whose extension maps to the given LSP
/// `languageId`, bounded by `cap` — the candidate set workspace priming
/// `didOpen`s before a rename.
fn discover_same_language_files(root: &Path, language_id: &str, cap: usize) -> Vec<PathBuf> {
    walk_files(root, cap, &|p| {
        language_id_for_path(&p.to_string_lossy()) == language_id
    })
}

// ---------------------------------------------------------------------------
// Diagnostics reporting shape (Go diagnostics.go)
// ---------------------------------------------------------------------------

/// One server-reported problem, flattened into Båge's reporting shape: a
/// human severity string, the 1-based line/col range of the offending span,
/// the message, and the diagnostic source (e.g. "compiler"). Lines and
/// columns are 1-based, converted from the LSP wire protocol's 0-based
/// positions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Diagnostic {
    /// Human severity label ("Error", "Warning", "Information", "Hint", or a
    /// numeric fallback for an unknown code; empty when the server omits it).
    pub severity: String,
    /// The diagnostic's origin (server-provided; may be empty).
    pub source: String,
    /// The diagnostic text.
    pub message: String,
    /// 1-based start line of the diagnostic range.
    pub start_line: usize,
    /// 1-based start column of the diagnostic range.
    pub start_col: usize,
    /// 1-based end line of the diagnostic range.
    pub end_line: usize,
    /// 1-based end column of the diagnostic range.
    pub end_col: usize,
}

/// Flattens an LSP diagnostic into Båge's reporting shape, converting the
/// 0-based wire positions to 1-based line/col.
fn to_diagnostic(d: &lt::Diagnostic) -> Diagnostic {
    Diagnostic {
        severity: severity_label(d.severity),
        source: d.source.clone().unwrap_or_default(),
        message: d.message.clone(),
        start_line: d.range.start.line as usize + 1,
        start_col: d.range.start.character as usize + 1,
        end_line: d.range.end.line as usize + 1,
        end_col: d.range.end.character as usize + 1,
    }
}

/// Maps an LSP severity to its human label, with a numeric fallback for
/// unknown codes and an empty string when the server omitted it.
fn severity_label(sev: Option<lt::DiagnosticSeverity>) -> String {
    let Some(sev) = sev else {
        return String::new();
    };
    match sev {
        lt::DiagnosticSeverity::ERROR => "Error".to_string(),
        lt::DiagnosticSeverity::WARNING => "Warning".to_string(),
        lt::DiagnosticSeverity::INFORMATION => "Information".to_string(),
        lt::DiagnosticSeverity::HINT => "Hint".to_string(),
        other => serde_json::to_value(other)
            .map(|v| v.to_string())
            .unwrap_or_default(),
    }
}

/// How serious a server says a diagnostic is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Severity {
    /// LSP severity 1.
    Error,
    /// LSP severity 2.
    Warning,
    /// LSP severity 3.
    Information,
    /// LSP severity 4.
    Hint,
    /// A number the protocol does not define, as the server sent it.
    Other(i64),
}

impl Severity {
    fn from_wire(n: i64) -> Severity {
        match n {
            1 => Severity::Error,
            2 => Severity::Warning,
            3 => Severity::Information,
            4 => Severity::Hint,
            other => Severity::Other(other),
        }
    }
}

/// One diagnostic a server holds for a document, with where it is.
///
/// Read from [`Client::published_diagnostics`] and
/// [`Client::pull_diagnostics`], and carried by
/// [`LspError::ServerReported`]. Positions are zero-based UTF-16 code units,
/// as [`SymbolLocation`]'s are; convert with [`byte_offset`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PublishedDiagnostic {
    /// The document's URI exactly as the server sent it.
    pub uri: String,
    /// The document's path: relative to the workspace root when the document
    /// lies under it, otherwise absolute.
    pub path: String,
    /// Zero-based start line.
    pub start_line: u32,
    /// Zero-based start character, in UTF-16 code units.
    pub start_char: u32,
    /// Zero-based end line.
    pub end_line: u32,
    /// Zero-based end character, in UTF-16 code units.
    pub end_char: u32,
    /// The server's severity; `None` when it sent none.
    pub severity: Option<Severity>,
    /// Who produced it, in the server's words (`"compiler"`, `"go list"`,
    /// `"rustc"`); `None` when it sent none.
    pub source: Option<String>,
    /// The server's code, a number rendered in decimal or a string as sent;
    /// `None` when it sent none.
    pub code: Option<String>,
    /// The server's message, verbatim.
    pub message: String,
    /// The whole diagnostic as the server sent it, for the members bage does
    /// not name (`relatedInformation`, `tags`, `data`, `codeDescription`) and
    /// for [`DiagnosticFailure::when`] to match against.
    pub raw: Value,
}

impl PublishedDiagnostic {
    /// Reads one LSP `Diagnostic`. `None` when it lacks what the protocol
    /// requires of every diagnostic: a range and a message.
    fn decode(uri: &str, path: &str, raw: &Value) -> Option<PublishedDiagnostic> {
        let range = serde_json::from_value::<lt::Range>(raw.get("range")?.clone()).ok()?;
        let text = |member: &str| raw.get(member).and_then(Value::as_str).map(str::to_string);
        Some(PublishedDiagnostic {
            uri: uri.to_string(),
            path: path.to_string(),
            start_line: range.start.line,
            start_char: range.start.character,
            end_line: range.end.line,
            end_char: range.end.character,
            severity: raw
                .get("severity")
                .and_then(Value::as_i64)
                .map(Severity::from_wire),
            source: text("source"),
            code: match raw.get("code") {
                Some(Value::String(code)) => Some(code.clone()),
                Some(Value::Number(code)) => Some(code.to_string()),
                _ => None,
            },
            message: text("message")?,
            raw: raw.clone(),
        })
    }
}

/// The text formats the protocol knows for hover content.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum MarkupKind {
    /// Text with no markup; wire name `plaintext`.
    #[serde(rename = "plaintext")]
    PlainText,
    /// GitHub-flavoured markdown; wire name `markdown`.
    #[serde(rename = "markdown")]
    Markdown,
}

/// What a server shows for the symbol at a position, from [`Client::hover`]:
/// its signature and documentation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hover {
    /// The content. A `MarkupContent` answer is passed through verbatim; the
    /// protocol's older `MarkedString` shapes are rendered to the markdown
    /// the protocol defines them as.
    pub text: String,
    /// Which format `text` is in — the server's choice among the declared
    /// [`ClientConfig::hover_content_format`], stated by the server rather
    /// than assumed from the request.
    pub kind: MarkupKind,
    /// The span the hover describes, when the server names one. Zero-based
    /// UTF-16 code units, in the queried file.
    pub range: Option<SymbolLocation>,
}

/// Decodes a `Hover | null` response. The protocol's older content shapes are
/// markdown by definition: a bare string is markdown, a `{language, value}`
/// pair is that value in a fenced code block, and a list is its entries in
/// order, so they are returned as markdown rather than relabelled. An answer
/// whose content is empty is `None`, as `null` is.
fn decode_hover(method: &str, path: &str, v: Value) -> Result<Option<Hover>, LspError> {
    let hover = serde_json::from_value::<Option<lt::Hover>>(v).map_err(|e| LspError::Rpc {
        method: method.to_string(),
        message: format!("decode response: {e}"),
    })?;
    let Some(hover) = hover else {
        return Ok(None);
    };
    let marked = |m: lt::MarkedString| match m {
        lt::MarkedString::String(markdown) => markdown,
        lt::MarkedString::LanguageString(code) => {
            format!("```{}\n{}\n```", code.language, code.value)
        }
    };
    let (text, kind) = match hover.contents {
        lt::HoverContents::Markup(content) => (
            content.value,
            match content.kind {
                lt::MarkupKind::PlainText => MarkupKind::PlainText,
                lt::MarkupKind::Markdown => MarkupKind::Markdown,
            },
        ),
        lt::HoverContents::Scalar(one) => (marked(one), MarkupKind::Markdown),
        lt::HoverContents::Array(many) => (
            many.into_iter()
                .map(marked)
                .collect::<Vec<_>>()
                .join("\n\n"),
            MarkupKind::Markdown,
        ),
    };
    // The protocol's own "nothing here" is `null`, but its content types
    // admit an empty answer too, and a hover with no text shows nothing.
    if text.is_empty() {
        return Ok(None);
    }
    Ok(Some(Hover {
        text,
        kind,
        range: hover.range.map(|r| SymbolLocation {
            path: path.to_string(),
            start_line: r.start.line,
            start_char: r.start.character,
            end_line: r.end.line,
            end_char: r.end.character,
        }),
    }))
}

// ---------------------------------------------------------------------------
// Code-navigation query results
// ---------------------------------------------------------------------------

/// A span a code-navigation query resolved to: a filesystem path plus the
/// zero-based range naming the symbol.
///
/// Positions are UTF-16 code units, the LSP default that [`Client::initialize`]
/// deliberately leaves un-negotiated, so a byte-addressed caller converts them
/// with [`byte_offset`] against the target file's bytes (and builds request
/// positions with [`position_at`]). Keeping the wire units here means the
/// conversion stays at the single boundary the module already owns instead of
/// this type reading files behind the caller's back.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SymbolLocation {
    /// Filesystem path, percent-decoded from the server's `file://` URI.
    pub path: String,
    /// Zero-based start line.
    pub start_line: u32,
    /// Zero-based start character, in UTF-16 code units.
    pub start_char: u32,
    /// Zero-based end line.
    pub end_line: u32,
    /// Zero-based end character, in UTF-16 code units.
    pub end_char: u32,
}

/// A symbol the server admits to a call hierarchy, as returned by
/// [`Client::prepare_call_hierarchy`] and required, unmodified, by
/// [`Client::outgoing_calls`].
///
/// The server's own item — including its opaque `data` member, which a server
/// may use to carry resolution state between the two requests — is retained
/// privately and echoed back verbatim, so only a server can mint a target and
/// a caller can never corrupt one.
#[derive(Debug, Clone)]
pub struct CallTarget {
    /// The symbol's name.
    pub name: String,
    /// Server-supplied extra detail (e.g. a signature); empty when omitted.
    pub detail: String,
    /// The symbol's NAME span (the item's `selectionRange`), which is what a
    /// cross-file edge should anchor to — the enclosing body range is not.
    pub location: SymbolLocation,
    /// The server's verbatim `CallHierarchyItem`, echoed back on follow-up
    /// requests.
    item: Value,
}

/// One callee of a [`CallTarget`], from [`Client::outgoing_calls`].
#[derive(Debug, Clone)]
pub struct OutgoingCall {
    /// The symbol being called.
    pub to: CallTarget,
    /// Where the call appears — spans in the CALLER's file, not the callee's,
    /// which is what makes an edge attributable to a source position.
    pub call_sites: Vec<SymbolLocation>,
}

/// A type the server admits to a type hierarchy, as returned by
/// [`Client::prepare_type_hierarchy`], [`Client::supertypes`] and
/// [`Client::subtypes`], and required, unmodified, by the latter two.
///
/// Like [`CallTarget`], the server's own item — including its opaque `data` —
/// is retained privately and echoed back verbatim, so only a server can mint
/// one.
#[derive(Debug, Clone)]
pub struct TypeTarget {
    /// The type's name.
    pub name: String,
    /// Server-supplied extra detail; empty when omitted.
    pub detail: String,
    /// The type's NAME span (the item's `selectionRange`).
    pub location: SymbolLocation,
    /// The server's verbatim `TypeHierarchyItem`, echoed back on follow-up
    /// requests.
    item: Value,
}

/// The `TypeHierarchyItem` members bage reads. Decoded here rather than via
/// `lsp_types::TypeHierarchyItem`, which types `tags` as a single tag where the
/// 3.17 spec sends an array, so a server's tagged item would fail to decode.
#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct WireTypeItem {
    name: String,
    #[serde(default)]
    detail: Option<String>,
    uri: lt::Uri,
    selection_range: lt::Range,
}

/// Decodes a `TypeHierarchyItem[] | null` response, keeping each raw item.
fn decode_type_items(method: &str, v: Value) -> Result<Vec<TypeTarget>, LspError> {
    let decode_err = |e: serde_json::Error| LspError::Rpc {
        method: method.to_string(),
        message: format!("decode response: {e}"),
    };
    let items = serde_json::from_value::<Option<Vec<Value>>>(v).map_err(decode_err)?;
    items
        .unwrap_or_default()
        .into_iter()
        .map(|raw| {
            let w = serde_json::from_value::<WireTypeItem>(raw.clone()).map_err(decode_err)?;
            Ok(TypeTarget {
                name: w.name,
                detail: w.detail.unwrap_or_default(),
                location: to_symbol_location(&w.uri, &w.selection_range),
                item: raw,
            })
        })
        .collect()
}

/// Flattens a server URI + range into [`SymbolLocation`].
fn to_symbol_location(uri: &lt::Uri, range: &lt::Range) -> SymbolLocation {
    SymbolLocation {
        path: uri_to_path(uri),
        start_line: range.start.line,
        start_char: range.start.character,
        end_line: range.end.line,
        end_char: range.end.character,
    }
}

/// Decodes a raw goto-style response body into locations, absorbing the
/// spec-legal `null` as the empty answer. Shared so the readiness probe reads
/// a response exactly as the query methods do — a probe that decoded
/// differently could call a server ready on a shape the queries then reject.
fn decode_goto(method: &str, v: Value) -> Result<Vec<SymbolLocation>, LspError> {
    match serde_json::from_value::<Option<lt::GotoDefinitionResponse>>(v) {
        Ok(Some(resp)) => Ok(goto_locations(resp)),
        Ok(None) => Ok(Vec::new()),
        Err(e) => Err(LspError::Rpc {
            method: method.to_string(),
            message: format!("decode response: {e}"),
        }),
    }
}

/// Flattens a goto-style response into locations. A `LocationLink` resolves to
/// its `targetSelectionRange` (the callee's NAME span) rather than
/// `targetRange` (the whole declaration body), since a cross-file reference
/// edge points at the name.
fn goto_locations(resp: lt::GotoDefinitionResponse) -> Vec<SymbolLocation> {
    match resp {
        lt::GotoDefinitionResponse::Scalar(l) => vec![to_symbol_location(&l.uri, &l.range)],
        lt::GotoDefinitionResponse::Array(ls) => ls
            .iter()
            .map(|l| to_symbol_location(&l.uri, &l.range))
            .collect(),
        lt::GotoDefinitionResponse::Link(links) => links
            .iter()
            .map(|l| to_symbol_location(&l.target_uri, &l.target_selection_range))
            .collect(),
    }
}

const PREPARE_CALL_HIERARCHY: &str = "textDocument/prepareCallHierarchy";
const OUTGOING_CALLS: &str = "callHierarchy/outgoingCalls";
const DEFINITION: &str = "textDocument/definition";
const IMPLEMENTATION: &str = "textDocument/implementation";
const IMPLEMENTATION_CAPABILITY: &str = "implementationProvider";

/// One position question in a batch: the arguments the single-position
/// query takes, for [`Client::prepare_call_hierarchy_many`],
/// [`Client::definition_many`] and [`Client::implementation_many`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PositionQuery<'a> {
    /// The document's path.
    pub path: &'a str,
    /// The document's authoritative text, sent via didOpen.
    pub content: &'a str,
    /// Zero-based line.
    pub line: u32,
    /// Zero-based character, in UTF-16 code units.
    pub character: u32,
}

/// The `TextDocumentPositionParams` for a zero-based (line, UTF-16 col).
fn position_params(path: &str, line: u32, col: u32) -> Value {
    json!({
        "textDocument": {"uri": file_uri(path)},
        "position": {"line": line, "character": col},
    })
}

/// Decodes a `CallHierarchyItem[] | null` response.
fn decode_call_targets(v: Value) -> Result<Vec<CallTarget>, LspError> {
    let items = serde_json::from_value::<Option<Vec<lt::CallHierarchyItem>>>(v).map_err(|e| {
        LspError::Rpc {
            method: PREPARE_CALL_HIERARCHY.to_string(),
            message: format!("decode response: {e}"),
        }
    })?;
    items
        .unwrap_or_default()
        .iter()
        .map(to_call_target)
        .collect()
}

/// Decodes a `CallHierarchyOutgoingCall[] | null` response to `target`.
fn decode_outgoing_calls(target: &CallTarget, v: Value) -> Result<Vec<OutgoingCall>, LspError> {
    let calls =
        serde_json::from_value::<Option<Vec<lt::CallHierarchyOutgoingCall>>>(v).map_err(|e| {
            LspError::Rpc {
                method: OUTGOING_CALLS.to_string(),
                message: format!("decode response: {e}"),
            }
        })?;
    calls
        .unwrap_or_default()
        .iter()
        .map(|c| {
            Ok(OutgoingCall {
                to: to_call_target(&c.to)?,
                // `fromRanges` are spans in the CALLER's file, so they take
                // the caller's path — the callee's would misattribute them.
                call_sites: c
                    .from_ranges
                    .iter()
                    .map(|r| SymbolLocation {
                        path: target.location.path.clone(),
                        start_line: r.start.line,
                        start_char: r.start.character,
                        end_line: r.end.line,
                        end_char: r.end.character,
                    })
                    .collect(),
            })
        })
        .collect()
}

/// Flattens a `CallHierarchyItem` into a [`CallTarget`], retaining the raw
/// item for the follow-up request.
fn to_call_target(item: &lt::CallHierarchyItem) -> Result<CallTarget, LspError> {
    Ok(CallTarget {
        name: item.name.clone(),
        detail: item.detail.clone().unwrap_or_default(),
        location: to_symbol_location(&item.uri, &item.selection_range),
        item: serde_json::to_value(item)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?,
    })
}

// ---------------------------------------------------------------------------
// JSON-RPC framing
// ---------------------------------------------------------------------------

/// Builds a request (`id` set) or a notification. A `null` params is sent as
/// NO `params` member: JSON-RPC allows the member only as an object or an
/// array, and a server that checks — TypeScript's — rejects
/// `"params": null` on `shutdown` and `exit` and then never exits.
fn rpc_message(id: Option<u64>, method: &str, params: Value) -> Value {
    let mut msg = json!({"jsonrpc": "2.0", "method": method});
    if let Some(id) = id {
        msg["id"] = json!(id);
    }
    if !params.is_null() {
        msg["params"] = params;
    }
    msg
}

/// Writes one Content-Length-framed JSON-RPC message.
fn write_frame(w: &mut dyn Write, msg: &Value) -> io::Result<()> {
    let body =
        serde_json::to_vec(msg).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    write!(w, "Content-Length: {}\r\n\r\n", body.len())?;
    w.write_all(&body)?;
    w.flush()
}

/// Reads one Content-Length-framed message body. Returns `Ok(None)` on clean
/// EOF. A frame without a parseable Content-Length yields an empty body,
/// which the caller's JSON parse rejects and skips — the read loop never
/// panics on a malformed peer.
fn read_frame(r: &mut impl BufRead) -> io::Result<Option<Vec<u8>>> {
    let mut content_length: Option<usize> = None;
    loop {
        let mut line = Vec::new();
        let n = r.read_until(b'\n', &mut line)?;
        if n == 0 {
            return Ok(None); // EOF
        }
        let text = String::from_utf8_lossy(&line);
        let trimmed = text.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            break; // end of headers
        }
        if let Some(rest) = trimmed.to_ascii_lowercase().strip_prefix("content-length:") {
            content_length = rest.trim().parse().ok();
        }
    }
    let Some(len) = content_length else {
        return Ok(Some(Vec::new()));
    };
    let mut body = vec![0u8; len];
    r.read_exact(&mut body)?;
    Ok(Some(body))
}

// ---------------------------------------------------------------------------
// Client (Go client.go)
// ---------------------------------------------------------------------------

/// Method of the diagnostics ORDERING BARRIER request (DL-64 #1). A `$/`-prefixed
/// request the LSP spec lets a server answer with `MethodNotFound` — a
/// side-effect-free ping every server MUST answer IN ORDER after the didOpen (and
/// any warm-reuse didClose "clear") it just processed. Its response is the FIFO
/// point that splits stale/clear publishes (pre-barrier) from the authoritative
/// one (post-barrier), so `diagnostics` never counts clears or guesses versions.
const BARRIER_METHOD: &str = "$/bage/barrier";

/// LSP's notification asking a server to stop work on a request it has not
/// answered; it still answers, with a result or `RequestCancelled`.
const CANCEL_REQUEST_METHOD: &str = "$/cancelRequest";

/// A message routed from [`read_loop`] to [`Client::diagnostics`] over the
/// bounded diagnostics channel, in strict server FIFO order.
enum DiagMsg {
    /// A `textDocument/publishDiagnostics` params payload (uri + version +
    /// diagnostics).
    Publish(lt::PublishDiagnosticsParams),
    /// In-band ORDERING BARRIER marker (DL-64 #1): emitted the instant the read
    /// loop routes the response to the barrier request whose id equals the armed
    /// [`Client::barrier_arm`]. Forwarded on the SAME FIFO channel as publishes,
    /// so every publish the server emitted BEFORE answering the barrier is
    /// enqueued ahead of it and every one AFTER lands behind — the order-based
    /// split `diagnostics` uses to drain stale/clear rounds and return the
    /// authoritative publish. Carries the id so a marker from a prior
    /// (timed-out) barrier is ignored, never mistaken for this call's.
    Barrier(u64),
}

/// A JSON-RPC response payload routed from the read loop to a waiting call.
enum RpcOutcome {
    /// The `result` member (possibly `Value::Null`).
    Ok(Value),
    /// The server's `error`: its `code` when that is a number, and its
    /// `message`. The code is kept because it alone says whether LSP wants
    /// the request asked again.
    Err {
        /// `error.code`, when a number.
        code: Option<i64>,
        /// `error.message`, or the whole error when it has none.
        message: String,
    },
    /// The connection closed before a response arrived.
    Closed,
}

/// Whether a JSON-RPC error `code` is one LSP gives for asking again: the
/// client or the server cancelled the request (`RequestCancelled` -32800,
/// `ServerCancelled` -32802), the text changed under it (`ContentModified`
/// -32801), or the server is not initialized yet (`ServerNotInitialized`
/// -32002). LSP 3.17, "Response Message", `ErrorCodes`.
fn is_retryable_refusal(code: Option<i64>) -> bool {
    matches!(code, Some(-32800 | -32801 | -32802 | -32002))
}

/// One request of a pipelined batch (see `Client::query_many`).
struct Ask<'a> {
    /// The file a [`LspError::QueryDeadline`] names.
    path: &'a str,
    /// The document (path, text) held open before the request is written.
    open: Option<(&'a str, &'a str)>,
    params: Value,
}

/// The typed result a waiting call reports for `outcome`.
fn outcome_result(method: &str, outcome: RpcOutcome) -> Result<Value, LspError> {
    match outcome {
        RpcOutcome::Ok(v) => Ok(v),
        RpcOutcome::Err { message, .. } => Err(LspError::Rpc {
            method: method.to_string(),
            message,
        }),
        RpcOutcome::Closed => Err(LspError::Closed {
            method: method.to_string(),
        }),
    }
}

/// A response as the read loop routes it: the request id, the outcome, and
/// the server's readiness when the response arrived. The read loop takes
/// each frame in the order the server wrote it, so the stamp counts every
/// status the server sent ahead of the response and none it sent after.
type Answered = (u64, RpcOutcome, ReadyStamp);

/// The table of in-flight requests, keyed by request id. Each outcome is sent
/// with its id, so several requests can share one channel and a pipelined
/// batch still knows which question an answer belongs to.
type PendingMap = Arc<Mutex<HashMap<u64, Sender<Answered>>>>;

/// A thin synchronous LSP client over a spawned language-server subprocess
/// (or any Read/Write pair via [`Client::from_conn`]). It exposes only the
/// minimal surface Båge needs: lifecycle (`initialize`/`close`), symbol
/// `rename` with a still-indexing retry loop, and `diagnostics`. All
/// byte-offset conversion lives in the pure functions above; this type is
/// glue. A `Client` is not safe for concurrent use.
pub struct Client {
    writer: Arc<Mutex<Box<dyn Write + Send>>>,
    pending: PendingMap,
    trace: SharedTrace,
    /// Bounded FIFO of [`DiagMsg`] — `publishDiagnostics` params (uri + version +
    /// diagnostics) interleaved with the in-band barrier marker. Carrying the uri
    /// lets [`Client::diagnostics`] match the requested file and drain a warm
    /// server's stale publishes for others; the marker splits pre- from
    /// post-barrier rounds.
    diags: Receiver<DiagMsg>,
    /// Count of [`DiagMsg::Publish`] messages currently in `diags`, the budget
    /// that reserves the barrier slot (see [`DIAG_BUFFER`]). [`read_loop`] (the
    /// SOLE producer) increments only after a successful `try_send` and refuses
    /// to send a publish once this reaches `DIAG_BUFFER`; [`Client::diagnostics`]
    /// (via [`Client::drain_to_barrier`], the sole publish consumer) decrements
    /// on every publish it drains. Single-producer + subtract-only-consumer, and
    /// the channel itself orders the messages, so `Relaxed` suffices.
    diag_publishes: Arc<AtomicUsize>,
    /// Request id of the diagnostics ORDERING BARRIER currently awaited (0 =
    /// none). Set by [`Client::diagnostics`] before it issues the barrier ping;
    /// [`read_loop`] forwards a [`DiagMsg::Barrier`] onto `diags` when it routes
    /// the matching response. Shared with the read loop; ids are monotonic so a
    /// stale arm never matches a future response, and the read loop only ever
    /// `try_send`s the marker (never blocks — the DROP-on-overflow invariant).
    barrier_arm: Arc<AtomicU64>,
    /// Persistent reader-death flag, set true by [`read_loop`] the instant it
    /// exits (EOF or transport error). Observed at the top of `call` AND
    /// `diagnostics` so a request issued AFTER the read side died fails FATAL
    /// (`Closed`) immediately instead of writing into a corpse and blocking the
    /// full call/rename deadline — the half-dead escape (stdout EOF while the
    /// pending map is empty) that let `rename` burn 30s and return a non-fatal
    /// `Timeout`/`RenameDeadline`, leaving the pooled cell `Ready` forever.
    dead: Arc<AtomicBool>,
    next_id: u64,
    ver: i32,
    child: Option<Child>,
    /// Workspace root recorded at initialize — the base directory workspace
    /// priming walks before a rename.
    root: Option<PathBuf>,
    /// Documents currently `didOpen` on the server, by URI, with the text
    /// each was opened with. A query on a document already open with the same
    /// text sends nothing; a re-open `didClose`s first, so a pooled server
    /// never receives a spec-illegal duplicate `didOpen`.
    open_docs: HashMap<String, String>,
    /// The `capabilities` member of the server's `initialize` answer; `None`
    /// until a handshake succeeds. Bage advertises no dynamic registration for
    /// the gated methods, so this static set is authoritative.
    server_capabilities: Option<Value>,
    /// Bounds how long `rename` retries a still-indexing server (overridable
    /// in tests).
    pub rename_deadline: Duration,
    /// Pause between rename attempts (overridable in tests).
    pub rename_retry: Duration,
    /// Per-request response bound.
    pub call_timeout: Duration,
    /// Bounds how long a code-navigation query retries a not-ready server
    /// (overridable in tests).
    pub query_deadline: Duration,
    /// Pause between query attempts (overridable in tests).
    pub query_retry: Duration,
    /// Bounds how long [`Client::await_ready`] probes (overridable in tests).
    pub ready_deadline: Duration,
    /// Pause between readiness probes (overridable in tests).
    pub ready_retry: Duration,
    /// Bounds the `initialize` request; see [`ClientConfig::initialize_timeout`].
    pub initialize_timeout: Duration,
    /// Bounds the `shutdown` request in [`Client::close`].
    pub shutdown_timeout: Duration,
    /// How long [`Client::close`] waits for the child to exit before killing it.
    pub exit_deadline: Duration,
    /// Pause between child-exit checks within `exit_deadline`.
    pub exit_poll: Duration,
    /// The `processId` sent in `initialize`; see [`ClientConfig::process_id`].
    pub process_id: Option<u32>,
    /// The `initializationOptions` sent in `initialize`; see
    /// [`ClientConfig::initialization_options`].
    pub initialization_options: Option<Value>,
    /// The `capabilities.experimental` sent in `initialize`; see
    /// [`ClientConfig::experimental_capabilities`].
    pub experimental_capabilities: Option<Value>,
    /// The hover formats declared in `initialize`; see
    /// [`ClientConfig::hover_content_format`].
    pub hover_content_format: Vec<MarkupKind>,
    /// The declared failure rules and ready signals, and what the server has
    /// said that they are judged on, shared with the read loop.
    status: Arc<Mutex<StatusWatch>>,
    missing_executable_patterns: Vec<MissingExecutablePattern>,
    /// Server stderr tail, fed by the drain thread `new_stdio` starts.
    stderr: Arc<Mutex<StderrRing>>,
}

impl Client {
    /// Spawns the LSP server described by `command` (e.g. `["gopls"]`) and
    /// wires the client over its stdio. The read loop starts immediately;
    /// incoming server-to-client requests are answered with method-not-found,
    /// sufficient for the rename path. Call [`Client::close`] to release the
    /// subprocess (Drop kills it as a backstop).
    ///
    /// The server inherits this process's working directory; see
    /// [`Client::new_stdio_in`] to start it in the workspace instead.
    pub fn new_stdio(command: &[String]) -> Result<Client, LspError> {
        Client::spawn(command, None, &[])
    }

    /// [`Client::new_stdio`], with the server started in `dir` — normally the
    /// workspace root it will be initialized on.
    ///
    /// A toolchain manager's proxy chooses its toolchain from the directory
    /// it starts in: rustup reads the nearest `rust-toolchain.toml` upward
    /// from there and hands that choice to every cargo the server runs.
    /// Started elsewhere, the server builds the workspace with whatever
    /// toolchain the caller's directory names, and a project that toolchain
    /// cannot build answers with edges missing rather than an error.
    ///
    /// So the server inherits this process's environment WITHOUT
    /// `RUSTUP_TOOLCHAIN`: rustup ranks that variable above every toolchain
    /// file, and rustup's cargo proxy sets it for each process cargo runs, so
    /// a caller started by `cargo run` or `cargo test` would otherwise hand
    /// the server cargo's toolchain instead of the workspace's.
    ///
    /// A `dir` that is not a directory is refused with
    /// [`LspError::WorkingDir`] before anything is started.
    pub fn new_stdio_in(command: &[String], dir: &Path) -> Result<Client, LspError> {
        Client::new_stdio_in_with_env(command, dir, std::iter::empty::<(&OsStr, &OsStr)>())
    }

    /// [`Client::new_stdio_in`], with each of `envs` set in the server's
    /// environment on top of what it inherits — for a server whose per-user
    /// state, such as a cache under its home directory, the caller decides.
    /// A `RUSTUP_TOOLCHAIN` named here is set: only an inherited one is
    /// dropped.
    ///
    /// A `dir` that is not a directory is refused with
    /// [`LspError::WorkingDir`] before anything is started.
    pub fn new_stdio_in_with_env<I, K, V>(
        command: &[String],
        dir: &Path,
        envs: I,
    ) -> Result<Client, LspError>
    where
        I: IntoIterator<Item = (K, V)>,
        K: AsRef<OsStr>,
        V: AsRef<OsStr>,
    {
        let not_dir = || io::Error::new(io::ErrorKind::NotADirectory, "not a directory");
        match fs::metadata(dir) {
            Ok(meta) if meta.is_dir() => {}
            Ok(_) => {
                return Err(LspError::WorkingDir {
                    dir: dir.to_path_buf(),
                    source: not_dir(),
                });
            }
            Err(source) => {
                return Err(LspError::WorkingDir {
                    dir: dir.to_path_buf(),
                    source,
                });
            }
        }
        let envs: Vec<(OsString, OsString)> = envs
            .into_iter()
            .map(|(k, v)| (k.as_ref().to_owned(), v.as_ref().to_owned()))
            .collect();
        Client::spawn(command, Some(dir), &envs)
    }

    fn spawn(
        command: &[String],
        dir: Option<&Path>,
        envs: &[(OsString, OsString)],
    ) -> Result<Client, LspError> {
        let (program, args) = command.split_first().ok_or(LspError::EmptyCommand)?;
        let mut cmd = Command::new(program);
        if let Some(dir) = dir {
            // The directory decides the toolchain only when nothing outranks
            // it; see `new_stdio_in`.
            cmd.current_dir(dir).env_remove("RUSTUP_TOOLCHAIN");
        }
        cmd.envs(envs.iter().map(|(k, v)| (k, v)));
        let mut child = cmd
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|source| LspError::Spawn {
                command: program.clone(),
                source,
            })?;
        let stdin = child.stdin.take().expect("piped stdin");
        let stdout = child.stdout.take().expect("piped stdout");
        let mut stderr = child.stderr.take().expect("piped stderr");
        let mut client = Client::from_conn(stdout, stdin);
        lock(&client.stderr).captured = true;
        let ring = Arc::clone(&client.stderr);
        // Drains for the child's whole life: a full, unread pipe would block
        // the server on its next stderr write. EOF needs every holder of the
        // pipe gone, so a surviving grandchild (cargo, proc-macro-srv) keeps
        // this thread parked, never the client.
        thread::spawn(move || {
            let mut chunk = [0u8; 4096];
            loop {
                match stderr.read(&mut chunk) {
                    Ok(0) => break,
                    Ok(n) => lock(&ring).push(&chunk[..n]),
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                    Err(_) => break,
                }
            }
        });
        client.child = Some(child);
        Ok(client)
    }

    /// Wires a client over an arbitrary bidirectional transport — the single
    /// transport seam: `new_stdio` supplies a subprocess's stdio while tests
    /// (or a socket caller) supply any Read/Write pair. The read loop starts
    /// immediately on its own thread.
    pub fn from_conn(
        reader: impl Read + Send + 'static,
        writer: impl Write + Send + 'static,
    ) -> Client {
        let writer: Arc<Mutex<Box<dyn Write + Send>>> = Arc::new(Mutex::new(Box::new(writer)));
        let pending: PendingMap = Arc::new(Mutex::new(HashMap::new()));
        let trace = Arc::new(Mutex::new(RequestTrace::default()));
        // `+ 1` reserves a slot that the publish accounting (`diag_publishes`,
        // capped at DIAG_BUFFER) can never claim, so the barrier marker is never
        // dropped on a full buffer (DL-65 item 2).
        let (diag_tx, diag_rx) = mpsc::sync_channel(DIAG_BUFFER + 1);
        let diag_publishes = Arc::new(AtomicUsize::new(0));
        let dead = Arc::new(AtomicBool::new(false));
        let barrier_arm = Arc::new(AtomicU64::new(0));
        let status = Arc::new(Mutex::new(StatusWatch::default()));
        {
            let writer = Arc::clone(&writer);
            let pending = Arc::clone(&pending);
            let dead = Arc::clone(&dead);
            let barrier_arm = Arc::clone(&barrier_arm);
            let diag_publishes = Arc::clone(&diag_publishes);
            let status = Arc::clone(&status);
            let trace = Arc::clone(&trace);
            thread::spawn(move || {
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    read_loop(
                        Box::new(reader),
                        writer,
                        pending.clone(),
                        diag_tx,
                        diag_publishes,
                        dead.clone(),
                        barrier_arm,
                        status.clone(),
                        trace.clone(),
                    )
                }));
                if result.is_err() {
                    dead.store(true, Ordering::Release);
                    let discarded = lock(&trace).clear();
                    let stamp = lock(&status).stamp();
                    for (id, tx) in lock(&pending).drain() {
                        // A caller may already have reached its own bound.
                        let _ = tx.send((id, RpcOutcome::Closed, stamp));
                    }
                    // A broken sink must not interrupt failure delivery to callers.
                    for event in discarded {
                        emit_trace(Some(event));
                    }
                }
            });
        }
        Client {
            writer,
            pending,
            trace,
            diags: diag_rx,
            diag_publishes,
            barrier_arm,
            dead,
            next_id: 0,
            ver: 0,
            child: None,
            root: None,
            open_docs: HashMap::new(),
            server_capabilities: None,
            rename_deadline: DEFAULT_RENAME_DEADLINE,
            rename_retry: DEFAULT_RENAME_RETRY,
            call_timeout: DEFAULT_CALL_TIMEOUT,
            query_deadline: DEFAULT_QUERY_DEADLINE,
            query_retry: DEFAULT_QUERY_RETRY,
            ready_deadline: DEFAULT_READY_DEADLINE,
            ready_retry: DEFAULT_READY_RETRY,
            initialize_timeout: DEFAULT_CALL_TIMEOUT,
            shutdown_timeout: DEFAULT_SHUTDOWN_TIMEOUT,
            exit_deadline: DEFAULT_EXIT_DEADLINE,
            exit_poll: DEFAULT_EXIT_POLL,
            process_id: Some(std::process::id()),
            initialization_options: None,
            experimental_capabilities: None,
            hover_content_format: vec![MarkupKind::Markdown, MarkupKind::PlainText],
            status,
            missing_executable_patterns: Vec::new(),
            stderr: Arc::new(Mutex::new(StderrRing {
                cap: DEFAULT_STDERR_TAIL_BYTES,
                ..StderrRing::default()
            })),
        }
    }

    /// Applies every bound in `cfg`. Call before [`Client::initialize`] so the
    /// handshake itself runs under the declared `initialize_timeout`.
    ///
    /// Invalid missing-executable patterns return
    /// [`LspError::InvalidMissingExecutablePattern`] without changing any configuration.
    pub fn configure(&mut self, cfg: ClientConfig) -> Result<(), LspError> {
        for pattern in &cfg.missing_executable_patterns {
            pattern.validate()?;
        }
        let ClientConfig {
            initialize_timeout,
            call_timeout,
            rename_deadline,
            rename_retry,
            query_deadline,
            query_retry,
            ready_deadline,
            ready_retry,
            shutdown_timeout,
            exit_deadline,
            exit_poll,
            process_id,
            initialization_options,
            experimental_capabilities,
            ready_failures,
            missing_executable_patterns,
            ready_signals,
            diagnostic_failures,
            hover_content_format,
            stderr_tail_bytes,
        } = cfg;
        self.initialize_timeout = initialize_timeout;
        self.call_timeout = call_timeout;
        self.rename_deadline = rename_deadline;
        self.rename_retry = rename_retry;
        self.query_deadline = query_deadline;
        self.query_retry = query_retry;
        self.ready_deadline = ready_deadline;
        self.ready_retry = ready_retry;
        self.shutdown_timeout = shutdown_timeout;
        self.exit_deadline = exit_deadline;
        self.exit_poll = exit_poll;
        self.process_id = process_id;
        self.initialization_options = initialization_options;
        self.experimental_capabilities = experimental_capabilities;
        self.hover_content_format = hover_content_format;
        self.missing_executable_patterns = missing_executable_patterns;
        lock(&self.status).set_watch(ready_failures, ready_signals, diagnostic_failures);
        lock(&self.stderr).set_cap(stderr_tail_bytes);
        Ok(())
    }

    /// The server's recent stderr; empty and uncaptured for a
    /// [`Client::from_conn`] client.
    pub fn stderr_tail(&self) -> StderrTail {
        lock(&self.stderr).snapshot()
    }

    /// How many times the declared [`ClientConfig::ready_signals`] went from
    /// all holding to one not holding, over this client's life. Each one is
    /// the server saying it is loading again; a query answered across one is
    /// asked again (see [`LspError::NotReadyDeadline`]). A caller can report
    /// it, or compare it across a step to learn whether the server reloaded.
    pub fn ready_withdrawals(&self) -> u64 {
        lock(&self.status).stamp().withdrawals
    }

    /// The bounds currently in force, including any set field by field.
    pub fn config(&self) -> ClientConfig {
        let (ready_failures, ready_signals, diagnostic_failures) = {
            let status = lock(&self.status);
            (
                status.rules.clone(),
                status.signals.clone(),
                status.diagnostic_rules.clone(),
            )
        };
        ClientConfig {
            initialize_timeout: self.initialize_timeout,
            call_timeout: self.call_timeout,
            rename_deadline: self.rename_deadline,
            rename_retry: self.rename_retry,
            query_deadline: self.query_deadline,
            query_retry: self.query_retry,
            ready_deadline: self.ready_deadline,
            ready_retry: self.ready_retry,
            shutdown_timeout: self.shutdown_timeout,
            exit_deadline: self.exit_deadline,
            exit_poll: self.exit_poll,
            process_id: self.process_id,
            initialization_options: self.initialization_options.clone(),
            experimental_capabilities: self.experimental_capabilities.clone(),
            ready_failures,
            missing_executable_patterns: self.missing_executable_patterns.clone(),
            ready_signals,
            diagnostic_failures,
            hover_content_format: self.hover_content_format.clone(),
            stderr_tail_bytes: lock(&self.stderr).cap,
        }
    }

    /// Enables metadata-only request tracing for this session, or disables it with `None`.
    /// Changing the destination forgets correlation for requests already in flight.
    /// A callback already captured by the reader may finish after this returns.
    /// No new callback captures the previous destination after this returns.
    pub fn set_request_trace(&mut self, session: String, sink: Option<Arc<dyn RequestTraceSink>>) {
        let discarded = lock(&self.trace).configure(session, sink);
        for event in discarded {
            emit_trace(Some(event));
        }
    }

    fn missing_executable(&self, message: &str) -> Option<String> {
        self.missing_executable_patterns
            .iter()
            .find_map(|pattern| pattern.extract(message).map(str::to_owned))
    }

    /// Sends one request and blocks for its response (bounded by `timeout`).
    fn call(&mut self, method: &str, params: Value, timeout: Duration) -> Result<Value, LspError> {
        let (tx, rx) = mpsc::channel();
        let (id, request) = self.send_request(method, params, tx)?;
        match rx.recv_timeout(timeout) {
            Ok((_, outcome, _)) => {
                let event = lock(&self.trace).discard(id);
                emit_trace(event);
                outcome_result(method, outcome)
            }
            Err(RecvTimeoutError::Disconnected) => {
                let event = lock(&self.trace).discard(id);
                emit_trace(event);
                Err(LspError::Closed {
                    method: method.to_string(),
                })
            }
            Err(RecvTimeoutError::Timeout) => {
                lock(&self.pending).remove(&id);
                let event = lock(&self.trace).end(id, RequestTraceHop::Timeout);
                let request = request.map(|mut event| {
                    event.hop = RequestTraceHop::Timeout;
                    event.observed_at = std::time::SystemTime::now();
                    event
                });
                emit_trace(event);
                Err(LspError::Timeout {
                    method: method.to_string(),
                    after: timeout,
                    request,
                })
            }
        }
    }

    /// Writes one request whose outcome will arrive on `tx`, tagged with the
    /// returned id. Fails without writing when the connection is gone.
    fn send_request(
        &mut self,
        method: &str,
        params: Value,
        tx: Sender<Answered>,
    ) -> Result<(u64, Option<Box<RequestTraceEvent>>), LspError> {
        for pattern in &self.missing_executable_patterns {
            pattern.validate()?;
        }
        // Reader dead: the read loop already exited, so no response can ever
        // arrive. Writing + blocking would burn the full `timeout` and return a
        // non-fatal `Timeout` (the half-dead escape). Fail FATAL now so the
        // pool invalidates + respawns the corpse.
        if self.dead.load(Ordering::Acquire) {
            return Err(LspError::Closed {
                method: method.to_string(),
            });
        }
        self.next_id += 1;
        let id = self.next_id;
        lock(&self.pending).insert(id, tx);
        // TOCTOU re-check (DL-64 #2): the reader may have hit EOF — setting `dead`
        // and DRAINING the pending map — AFTER the top-of-fn check but BEFORE this
        // insert, leaving our freshly-inserted waiter unreachable by that drain.
        // A write + block would then burn the full `timeout` and return a
        // non-fatal `Timeout` (the half-dead escape). Re-checking the flag under
        // the just-inserted entry closes the window: `Release`/`Acquire` ordering
        // means observing `dead == false` here guarantees the reader's drain has
        // not run yet and WILL fail our waiter; observing `true` means we self-
        // remove and fail FATAL now, never writing into a corpse.
        if self.dead.load(Ordering::Acquire) {
            lock(&self.pending).remove(&id);
            return Err(LspError::Closed {
                method: method.to_string(),
            });
        }

        let event = lock(&self.trace).send(id, method, &params);
        let request = event.as_ref().map(|(_, event)| Box::new(event.clone()));
        emit_trace(event);
        if self.dead.load(Ordering::Acquire) {
            lock(&self.pending).remove(&id);
            let event = lock(&self.trace).discard(id);
            emit_trace(event);
            return Err(LspError::Closed {
                method: method.to_string(),
            });
        }
        let req = rpc_message(Some(id), method, params);
        if let Err(e) = write_frame(lock(&self.writer).as_mut(), &req) {
            lock(&self.pending).remove(&id);
            let event = lock(&self.trace).discard(id);
            emit_trace(event);
            return Err(LspError::Io(e));
        }
        Ok((id, request))
    }

    /// Sends one notification (no response expected).
    fn notify(&self, method: &str, params: Value) -> Result<(), LspError> {
        let msg = rpc_message(None, method, params);
        write_frame(lock(&self.writer).as_mut(), &msg).map_err(LspError::Io)
    }

    /// Performs the LSP initialize/initialized handshake rooted at `root_uri`
    /// (a `file://` URI for the workspace root). The root path is recorded
    /// as the base for workspace priming. A declared
    /// [`Client::initialization_options`] rides along verbatim.
    pub fn initialize(&mut self, root_uri: &str) -> Result<(), LspError> {
        let root = PathBuf::from(uri_str_to_path(root_uri));
        let folder_name = root
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| root.to_string_lossy().into_owned());
        lock(&self.status).set_root(&root);
        self.root = Some(root);
        let mut params = json!({
            "processId": self.process_id,
            // `rootUri` is deprecated in favour of `workspaceFolders`, and
            // pyright ignores it outright: with only `rootUri` it analyses a
            // nonexistent default root and a rename never leaves the target
            // file. The `workspace.workspaceFolders` capability stays
            // unclaimed: it announces folder-change support bage lacks, and
            // pyright stops answering rename when it is claimed.
            "rootUri": root_uri,
            "workspaceFolders": [{"uri": root_uri, "name": folder_name}],
            "capabilities": {
                "workspace": {"workspaceEdit": {"documentChanges": true}},
                // Servers gate features on what the client claims to
                // understand: without `callHierarchy` a prepare is refused
                // outright, and without `linkSupport` a definition comes back
                // as a bare Location, losing the target's NAME span.
                // `positionEncoding` is deliberately NOT negotiated — the
                // UTF-16 default is the one `byte_offset`/`position_at` implement.
                "textDocument": {
                    "definition": {"linkSupport": true},
                    "typeDefinition": {"linkSupport": true},
                    "callHierarchy": {"dynamicRegistration": false},
                    "implementation": {"linkSupport": true},
                    "typeHierarchy": {"dynamicRegistration": false},
                },
            },
        });
        // Verbatim, and only when declared: an omitted member and a declared
        // `null` are different requests to a server, and bage invents neither.
        if let Some(options) = &self.initialization_options {
            params["initializationOptions"] = options.clone();
        }
        if let Some(experimental) = &self.experimental_capabilities {
            params["capabilities"]["experimental"] = experimental.clone();
        }
        // The pull-diagnostics capability (`textDocument.diagnostic`) is
        // deliberately NOT claimed: a server that sees it may stop pushing
        // diagnostics altogether, and `pull_diagnostics` needs only the
        // server's own `diagnosticProvider`.
        if !self.hover_content_format.is_empty() {
            params["capabilities"]["textDocument"]["hover"] =
                json!({"contentFormat": self.hover_content_format});
        }
        let result = self.call("initialize", params, self.initialize_timeout)?;
        self.server_capabilities = Some(
            result
                .get("capabilities")
                .cloned()
                .unwrap_or_else(|| json!({})),
        );
        self.notify("initialized", json!({}))
    }

    /// Refuses `method` with [`LspError::Unsupported`] when the handshake's
    /// capabilities leave `capability` absent, `null` or `false` — every other
    /// spec shape (`true`, an options or registration-options object) admits
    /// it. Before a handshake nothing is known, so the request goes out and
    /// the server answers for itself.
    fn require_capability(&self, method: &str, capability: &str) -> Result<(), LspError> {
        let Some(caps) = &self.server_capabilities else {
            return Ok(());
        };
        match caps.get(capability) {
            None | Some(Value::Null) | Some(Value::Bool(false)) => Err(LspError::Unsupported {
                method: method.to_string(),
                capability: capability.to_string(),
            }),
            Some(_) => Ok(()),
        }
    }

    /// Opens `path` in the server via `textDocument/didOpen` with the given
    /// authoritative content. On a warm server that already holds this doc
    /// open (pooled reuse), a `textDocument/didClose` is sent first: the LSP
    /// spec forbids a duplicate `didOpen`, so re-open = close-then-open.
    ///
    /// Public so a consumer drives document sync itself — e.g. opening the
    /// files a server only considers once open, or serving content that is not
    /// on disk. The query methods open their own file only when it is not
    /// already open with the query's content (see [`Client::ensure_open`]).
    pub fn did_open(&mut self, path: &str, content: &str) -> Result<(), LspError> {
        let uri = file_uri(path).to_string();
        if self.open_docs.contains_key(&uri) {
            self.did_close_uri(&uri)?;
        }
        self.ver += 1;
        self.notify(
            "textDocument/didOpen",
            json!({
                "textDocument": {
                    "uri": uri,
                    "languageId": language_id_for_path(path),
                    "version": self.ver,
                    "text": content,
                },
            }),
        )?;
        self.open_docs.insert(uri, content.to_string());
        Ok(())
    }

    /// Makes the server hold `path` open with exactly `content`: sends
    /// nothing when it already does, and otherwise opens it, closing a stale
    /// copy first. Every query goes through here, so a session opens each
    /// document once however many questions it asks about it; re-opening
    /// before each one made a server re-read, and for some re-analyse, the
    /// whole document per question.
    pub fn ensure_open(&mut self, path: &str, content: &str) -> Result<(), LspError> {
        let uri = file_uri(path).to_string();
        if self.open_docs.get(&uri).is_some_and(|held| held == content) {
            return Ok(());
        }
        self.did_open(path, content)
    }

    /// Closes `path` via `textDocument/didClose`, handing the document's truth
    /// back to the file on disk. Returns `Ok(false)` and sends NOTHING when
    /// this client does not hold `path` open: the spec requires a close to
    /// follow an open, so a stray close would be a protocol violation, and the
    /// `false` tells the caller its own bookkeeping disagreed.
    pub fn did_close(&mut self, path: &str) -> Result<bool, LspError> {
        let uri = file_uri(path).to_string();
        if !self.open_docs.contains_key(&uri) {
            return Ok(false);
        }
        self.did_close_uri(&uri)?;
        Ok(true)
    }

    /// Sends `textDocument/didClose` for an already-open `uri` and forgets it,
    /// so the next `did_open` of the same doc is a fresh open (the warm-reuse
    /// duplicate-`didOpen` fix).
    fn did_close_uri(&mut self, uri: &str) -> Result<(), LspError> {
        self.notify(
            "textDocument/didClose",
            json!({ "textDocument": { "uri": uri } }),
        )?;
        self.open_docs.remove(uri);
        Ok(())
    }

    /// Opens the file at `path` (sending `content` via didOpen so the server
    /// has an authoritative view), primes the server with the target's
    /// same-language sibling files (see [`Client::prime_workspace`]),
    /// requests a `textDocument/rename` of the symbol at the zero-based
    /// (line, col) UTF-16 position, and returns the server's `WorkspaceEdit`
    /// — convert it to byte offsets with [`workspace_edit_to_file_edits`].
    ///
    /// A language server still building its index (e.g. rust-analyzer on a
    /// cold crate) answers a rename before it can resolve references — either
    /// with an error or with an empty edit. Neither is a real "no references"
    /// verdict, so this retries until the server is ready or
    /// `rename_deadline` is spent, pausing `rename_retry` between attempts.
    ///
    /// A NON-EMPTY EDIT CARRIES NO READINESS INFORMATION EITHER. A server
    /// whose index has not yet reached a referencing file answers with the
    /// edits it can already see — a cold server can return the target file
    /// alone — and that partial edit is indistinguishable on the wire from a
    /// complete one. A caller needing every reference first passes
    /// [`Client::await_ready`] at a position inside a referencing file.
    pub fn rename(
        &mut self,
        path: &str,
        content: &str,
        line: u32,
        col: u32,
        new_name: &str,
    ) -> Result<lt::WorkspaceEdit, LspError> {
        self.ensure_open(path, content)?;
        self.prime_workspace(path);
        let params = json!({
            "textDocument": {"uri": file_uri(path)},
            "position": {"line": line, "character": col},
            "newName": new_name,
        });

        let deadline = Instant::now() + self.rename_deadline;
        let mut last: String;
        loop {
            match self.call("textDocument/rename", params.clone(), self.call_timeout) {
                // Fatal transport (connection gone / write failed): the server
                // is DEAD, not merely still-indexing. Break the retry loop
                // immediately with the TYPED error — never stringify a corpse
                // into `last` and burn the full 30s rename deadline retrying it
                // (MIN-1). `with_client` then invalidates + respawns.
                Err(e) if is_fatal_transport(&e) => return Err(e),
                Err(e) => last = e.to_string(),
                Ok(v) => match serde_json::from_value::<Option<lt::WorkspaceEdit>>(v) {
                    Ok(Some(we)) if workspace_edit_has_changes(&we) => return Ok(we),
                    Ok(_) => last = "server returned no edits (still indexing?)".to_string(),
                    Err(e) => last = format!("decode WorkspaceEdit: {e}"),
                },
            }
            if Instant::now() > deadline {
                return Err(LspError::RenameDeadline {
                    path: path.to_string(),
                    after: self.rename_deadline,
                    last,
                });
            }
            thread::sleep(self.rename_retry);
        }
    }

    /// Primes the server with the rename target's same-language sibling
    /// files under the workspace root recorded at initialize, `didOpen`ing
    /// each with its disk content. Servers that only consider OPEN documents
    /// need this for a rename to reach cross-file references (pyright does not
    /// — it needs the workspace folder [`Client::initialize`] declares);
    /// full-workspace servers (gopls, rust-analyzer) simply ignore the
    /// redundant opens, so priming runs unconditionally — bounded by
    /// [`PRIME_FILE_CAP`], skipping hidden dirs, `target/` and
    /// `node_modules/` — unless [`NO_PRIME_ENV`]=1 disables it. Best-effort:
    /// unreadable files and notify failures are skipped (a dead transport
    /// still surfaces on the rename request itself).
    fn prime_workspace(&mut self, target: &str) {
        if std::env::var(NO_PRIME_ENV).is_ok_and(|v| v == "1") {
            return;
        }
        let Some(root) = self.root.clone() else {
            return;
        };
        let lang = language_id_for_path(target);
        if lang == "plaintext" {
            return;
        }
        for p in discover_same_language_files(&root, lang, PRIME_FILE_CAP) {
            let ps = p.to_string_lossy().into_owned();
            if ps == target {
                continue;
            }
            let Ok(text) = fs::read_to_string(&p) else {
                continue;
            };
            let _ = self.ensure_open(&ps, &text);
        }
    }

    /// Opens `path` in the server (didOpen with `content`) and collects the
    /// `textDocument/publishDiagnostics` notification FOR `path`, mapping each
    /// entry into Båge's reporting shape. The result arrives as a
    /// server→client NOTIFICATION (not a request response), gathered from the
    /// read loop via the bounded diagnostics queue. Blocks until the
    /// authoritative publish for `path` arrives or `timeout` elapses; an empty
    /// publish (a clean file) returns an empty vec.
    ///
    /// ORDERING BARRIER (DL-64 #1). After the (possibly warm) `did_open`, a
    /// synchronous [`BARRIER_METHOD`] round-trip is issued; [`read_loop`] marks
    /// its response in-band on the FIFO diagnostics channel. Every publish
    /// enqueued BEFORE that marker is stale by construction — a prior file's, a
    /// superseded round, or the version-less "clear" a warm re-open's `didClose`
    /// emits (possibly SEVERAL, e.g. an interleaved rename's `didClose` plus this
    /// call's) — and is drained. The FIRST same-uri publish AFTER the marker is
    /// this file's answer. Order-based only: never counting clears nor guessing
    /// versions (the lazy 1-clear counter this replaces missed a second
    /// outstanding clear — false-clean `[]` — and misdrained a version-less clean
    /// publish as a "clear" — false [`LspError::DiagnosticsTimeout`]).
    ///
    /// CAUSALITY LIMIT (accepted, ruled DL-65). The barrier proves ARRIVAL
    /// order, not CAUSALITY: a debounced server may flush a pre-barrier-caused
    /// publish AFTER answering the barrier, so a returned round can be
    /// stale-clean on a warm server (module docs). Best-effort by construction;
    /// the causal close is the pull-based [`textDocument/diagnostic`] request
    /// (LSP 3.17), routed to B2. The inline-publisher path (a server that
    /// publishes SYNCHRONOUSLY on `didOpen`, before answering the barrier) has no
    /// post-barrier round to return here and degrades to an HONEST
    /// [`LspError::DiagnosticsTimeout`] (PR-B shape) rather than a false-clean —
    /// the retry-safe, never-silently-wrong outcome.
    pub fn diagnostics(
        &mut self,
        path: &str,
        content: &str,
        timeout: Duration,
    ) -> Result<Vec<Diagnostic>, LspError> {
        // Reader dead: fail FATAL rather than block for `timeout` (parity with
        // `call`). The diagnostics sender is also dropped when the read loop
        // exits, but the explicit flag check makes the fatal outcome immediate
        // even before a `didOpen` write is attempted into the corpse.
        if self.dead.load(Ordering::Acquire) {
            return Err(LspError::Closed {
                method: "textDocument/publishDiagnostics".to_string(),
            });
        }
        let want = file_uri(path).as_str().to_string();
        self.did_open(path, content)?;
        // Arm + issue the barrier. The read loop stamps a `DiagMsg::Barrier` at
        // the exact FIFO point this response occupies among the publishes.
        self.next_id += 1;
        let barrier_id = self.next_id;
        self.barrier_arm.store(barrier_id, Ordering::Release);
        let event = lock(&self.trace).send(barrier_id, BARRIER_METHOD, &Value::Null);
        emit_trace(event);
        let req = rpc_message(Some(barrier_id), BARRIER_METHOD, Value::Null);
        let write_res = write_frame(lock(&self.writer).as_mut(), &req);
        let out = match write_res {
            // Write failed: the transport is gone. FATAL (parity with `call`).
            Err(e) => Err(LspError::Io(e)),
            Ok(()) => self.drain_to_barrier(&want, path, barrier_id, timeout),
        };
        // Disarm unconditionally so a late barrier response cannot stamp a stale
        // marker against a FUTURE call's channel.
        self.barrier_arm.store(0, Ordering::Release);
        let event = match &out {
            Err(LspError::DiagnosticsTimeout { .. }) => {
                lock(&self.trace).end(barrier_id, RequestTraceHop::Timeout)
            }
            _ => lock(&self.trace).discard(barrier_id),
        };
        emit_trace(event);
        out
    }

    /// Drains the diagnostics FIFO for the barrier awaited under `barrier_id`:
    /// discards every message ahead of the [`DiagMsg::Barrier`] marker (stale
    /// rounds, other files, warm-reuse clears) and returns the FIRST `uri`-match
    /// publish AFTER it. A marker for a DIFFERENT (prior, timed-out) barrier is
    /// ignored. `Disconnected` = read loop hit EOF → FATAL `Closed` (so
    /// `with_client` invalidates + respawns the corpse, never a non-fatal
    /// timeout that leaves it pooled `Ready`); exhausting `timeout` = a live but
    /// quiet server → non-fatal, retry-safe `DiagnosticsTimeout`.
    fn drain_to_barrier(
        &self,
        want: &str,
        path: &str,
        barrier_id: u64,
        timeout: Duration,
    ) -> Result<Vec<Diagnostic>, LspError> {
        let deadline = Instant::now() + timeout;
        let mut past_barrier = false;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(LspError::DiagnosticsTimeout {
                    path: path.to_string(),
                    after: timeout,
                });
            }
            match self.diags.recv_timeout(remaining) {
                Ok(DiagMsg::Barrier(id)) => {
                    // Our barrier reached: everything ahead was pre-barrier and
                    // already drained; the next uri-match publish is the answer.
                    if id == barrier_id {
                        past_barrier = true;
                    }
                    continue;
                }
                // Pre-barrier (stale/other-file/clear) OR a post-barrier publish
                // for a DIFFERENT file: drain and keep waiting. Only a post-
                // barrier same-uri publish is authoritative — including an empty
                // one (a genuinely clean file → `Ok([])`).
                Ok(DiagMsg::Publish(p)) => {
                    // Consumed a publish from the channel: free its slot in the
                    // accounting so the read loop can buffer another (and the
                    // reserved barrier slot stays reserved). See `diag_publishes`.
                    self.diag_publishes.fetch_sub(1, Ordering::Relaxed);
                    if !past_barrier || p.uri.as_str() != want {
                        continue;
                    }
                    return Ok(p.diagnostics.iter().map(to_diagnostic).collect());
                }
                Err(RecvTimeoutError::Timeout) => {
                    return Err(LspError::DiagnosticsTimeout {
                        path: path.to_string(),
                        after: timeout,
                    });
                }
                Err(RecvTimeoutError::Disconnected) => {
                    return Err(LspError::Closed {
                        method: "textDocument/publishDiagnostics".to_string(),
                    });
                }
            }
        }
    }

    /// Issues `method` with `params`, retrying while the server REFUSES the
    /// request — the shared engine behind the code-navigation queries.
    ///
    /// A JSON-RPC error is how a server still building its index says "not
    /// yet" (the same not-ready shape [`Client::rename`] retries), so it is
    /// retried until the server answers or `query_deadline` is spent, pausing
    /// `query_retry` between attempts; exhaustion is a typed
    /// [`LspError::QueryDeadline`], never an empty result. A fatal transport
    /// error breaks out immediately with its own typed error, so the pool
    /// invalidates and respawns a corpse instead of retrying it for the full
    /// deadline.
    ///
    /// A SUCCESSFUL response given by a READY server is final, including
    /// `null` and `[]`: the spec's way of saying the server looked and found
    /// nothing. Retrying it would turn every genuine no-result — the common
    /// case when a graph builder probes every identifier — into a
    /// deadline-long stall.
    ///
    /// Ready means every declared [`ClientConfig::ready_signals`] held when
    /// the request was sent and when its answer arrived, with no withdrawal
    /// between. Nothing is sent while a signal does not hold, and an answer
    /// that arrives across a withdrawal is asked again once the signals
    /// hold. A query that never gets a ready answer ends in
    /// [`LspError::NotReadyDeadline`]. With no signal declared every answer
    /// counts, as before: bage has nothing to tell a loading server by.
    ///
    /// A REFUSAL FROM A READY SERVER IS FINAL TOO: with a signal declared and
    /// holding from request to answer, a JSON-RPC error whose code LSP does
    /// not mark retryable is [`LspError::Refused`] at once. With no signal
    /// declared, a refusal cannot be told from "not yet" and is retried.
    fn query_with_retry(
        &mut self,
        method: &str,
        path: &str,
        params: Value,
    ) -> Result<Value, LspError> {
        let ask = Ask {
            path,
            open: None,
            params,
        };
        let mut answers = self.query_many(method, vec![ask], NonZeroUsize::MIN);
        answers.pop().expect("one outcome per ask")
    }

    /// [`Client::query_with_retry`] for many requests of one `method`, with up
    /// to `in_flight` of them sent and unanswered at once. Returns one outcome
    /// per ask, in the order given.
    ///
    /// LSP lets a client send a request before the previous one is answered,
    /// and a server free to work on several at once then does; one at a time
    /// leaves it idle for a round trip per question. Each answer is matched to
    /// its question by request id, never by arrival order, which a server may
    /// change.
    ///
    /// Each ask keeps the single query's discipline: a refusal or an
    /// unanswered request (after `call_timeout`, counted from when it was
    /// sent) is retried, without holding up the others, until
    /// `query_deadline` from its first send; a fatal transport error is that
    /// ask's final outcome, and every ask still to be sent then fails fast on
    /// the dead connection with its own error. A refusal from a server whose
    /// declared signals held from question to answer, with a code LSP does
    /// not mark retryable, is final: [`LspError::Refused`], never retried.
    /// A refusal matching a declared missing-executable pattern is terminal
    /// regardless of readiness and returns [`LspError::MissingExecutable`].
    ///
    /// Readiness is checked per answer, not per batch. The read loop stamps
    /// each response with the declared signals' state as it routes it, so a
    /// status the server sent ahead of the response is always counted and
    /// one sent after never is. An answer is taken only if the signals held
    /// when its request went out and when it came back, with no withdrawal
    /// in between; otherwise it is asked again. While a signal does not hold
    /// nothing is sent, new or again, and the loop looks again every
    /// `query_retry`. An ask already sent ends at `query_deadline` from its
    /// first send; one never sent ends once the server has stayed unready
    /// for a whole `query_deadline`; both as [`LspError::NotReadyDeadline`].
    ///
    /// Document sync stays in request order. An ask's document is opened just
    /// before its request is written, so the server sees every question after
    /// the text it asks about. Changing the text of a document the server
    /// already holds waits until nothing is outstanding or due a retry, so no
    /// earlier question is answered — or retried — against text it did not
    /// ask about.
    ///
    /// A server that stays silent stops the batch. When an ask's request
    /// runs out its `call_timeout` past the ask's `query_deadline`, the
    /// server is ready, and no response has come to any request sent at or
    /// after it, the server is taken to have stopped answering: that ask
    /// ends as [`LspError::QueryDeadline`]; every request still in flight is
    /// cancelled and removed from `pending`; and every ask not finished ends
    /// as [`LspError::BatchStopped`], or with the transport error when a
    /// cancel cannot be written. Without this, each window of a silent but
    /// ready server would wait out a whole deadline in turn. A refusal is an
    /// answer, and an ask the server skips while answering later ones leaves
    /// it plainly alive, so neither stops anything. Silence while the server
    /// is not ready stops nothing: the not-ready deadlines judge it.
    ///
    /// The rule judges by request id, not by time. A server that answers in
    /// arrival order and is stuck on one request past its deadline stops the
    /// batch too: the asks behind that request end as `BatchStopped` where
    /// they would have been answered later.
    ///
    /// The batch ends about one `query_deadline` after the server's last
    /// answer when `call_timeout` is at least `query_deadline`. A shorter
    /// `call_timeout` retries an ask first, so the end comes up to
    /// `query_deadline` + `call_timeout` + `query_retry` after that answer.
    /// A batch that must first change the text of an open document waits for
    /// its window to empty, so it can take up to two `query_deadline`s.
    fn query_many(
        &mut self,
        method: &str,
        asks: Vec<Ask<'_>>,
        in_flight: NonZeroUsize,
    ) -> Vec<Result<Value, LspError>> {
        let (tx, rx) = mpsc::channel();
        let mut answers: Vec<Option<Result<Value, LspError>>> = asks.iter().map(|_| None).collect();
        // When each ask was first sent: the start of its `query_deadline`.
        let mut first_sent: Vec<Option<Instant>> = vec![None; asks.len()];
        let mut request_context: HashMap<u64, Box<RequestTraceEvent>> = HashMap::new();
        // Request id → (ask index, when its `call_timeout` runs out, the
        // server's readiness when it was sent).
        let mut outstanding: HashMap<u64, (usize, Instant, ReadyStamp)> = HashMap::new();
        // (when it may go again, ask index), for asks a server refused or
        // answered while not ready.
        let mut retries: Vec<(Instant, usize)> = Vec::new();
        // So an error counts only the withdrawals its own batch saw.
        let withdrawn_before = lock(&self.status).stamp().withdrawals;
        // Only a server that can say it is loaded gives a refusal that is an
        // answer; one that declares no signal may be refusing while it loads.
        let signalled = !lock(&self.status).signals.is_empty();
        // Since when the declared signals have not held, while they do not.
        let mut unready_since: Option<Instant> = None;
        // The newest request id any response to this batch answered. Ids
        // rise with each send, so an ask whose last request id is above it
        // has seen the server answer nothing sent since.
        let mut newest_answered: Option<u64> = None;
        let mut next = 0;
        loop {
            // Fill the window: a due retry first, then the next unsent ask.
            while outstanding.len() < in_flight.get() {
                // A server that is not ready is asked nothing, new or again:
                // it may answer from a half-loaded workspace. A dead one is
                // asked anyway, so each ask fails fast on the closed
                // connection.
                let stamp = lock(&self.status).stamp();
                if !stamp.holds && !self.dead.load(Ordering::Acquire) {
                    break;
                }
                let now = Instant::now();
                let idx = if let Some(pos) = retries.iter().position(|(due, _)| *due <= now) {
                    retries.swap_remove(pos).1
                } else if next < asks.len()
                    && !(self.would_change_open_text(&asks[next])
                        && (!outstanding.is_empty() || !retries.is_empty()))
                {
                    next += 1;
                    next - 1
                } else {
                    break;
                };
                let ask = &asks[idx];
                let sent = match ask.open {
                    Some((path, content)) => self.ensure_open(path, content),
                    None => Ok(()),
                }
                .and_then(|()| self.send_request(method, ask.params.clone(), tx.clone()));
                match sent {
                    Ok((id, request)) => {
                        if let Some(request) = request {
                            request_context.insert(id, request);
                        }
                        let at = Instant::now();
                        first_sent[idx].get_or_insert(at);
                        outstanding.insert(id, (idx, at + self.call_timeout, stamp));
                    }
                    Err(e) => answers[idx] = Some(Err(e)),
                }
            }
            if outstanding.is_empty() && retries.is_empty() && next >= asks.len() {
                break;
            }
            // The status watch cannot wake this loop, so while the server is
            // not ready it looks again every `query_retry`.
            let unready = self.is_unready();
            if unready {
                unready_since.get_or_insert_with(Instant::now);
            }
            // Sleep until the next answer, the next request to run out, or —
            // when the window has room for it and the server is ready — the
            // next retry falls due.
            let room = outstanding.len() < in_flight.get() && !unready;
            let wake = outstanding
                .values()
                .map(|(_, expires, _)| *expires)
                .chain(retries.iter().filter(|_| room).map(|(due, _)| *due))
                .chain(unready.then(|| Instant::now() + self.query_retry))
                .min();
            let wait = wake.map_or(Duration::ZERO, |at| {
                at.saturating_duration_since(Instant::now())
            });
            // `None` is an answer given while the server was not ready
            // throughout. The id is the request that ran out its
            // `call_timeout`, for an ask that did.
            let received = rx.recv_timeout(wait);
            if let Ok((id, _, _)) = &received {
                newest_answered = newest_answered.max(Some(*id));
            }
            let mut failed: Vec<(usize, Option<LspError>, Option<u64>)> = match received {
                Ok((id, outcome, answered)) => match outstanding.remove(&id) {
                    Some((idx, _, asked)) => {
                        request_context.remove(&id);
                        let ready = asked.ready_throughout(answered);
                        let missing = match &outcome {
                            RpcOutcome::Err { message, .. } => self.missing_executable(message),
                            _ => None,
                        };
                        match (outcome, missing) {
                            (RpcOutcome::Err { message, .. }, Some(executable)) => {
                                answers[idx] = Some(Err(LspError::MissingExecutable {
                                    method: method.to_owned(),
                                    executable,
                                    message,
                                    locations: Vec::new(),
                                    stderr: Box::new(self.stderr_tail()),
                                }));
                                Vec::new()
                            }
                            (RpcOutcome::Err { code, message }, _)
                                if ready && signalled && !is_retryable_refusal(code) =>
                            {
                                answers[idx] = Some(Err(LspError::Refused {
                                    method: method.to_string(),
                                    code,
                                    message,
                                }));
                                Vec::new()
                            }
                            (outcome, _) => match outcome_result(method, outcome) {
                                Ok(v) if ready => {
                                    answers[idx] = Some(Ok(v));
                                    Vec::new()
                                }
                                Ok(_) => vec![(idx, None, None)],
                                Err(e) => vec![(idx, Some(e), None)],
                            },
                        }
                    }
                    // The answer to a request already given up on.
                    None => Vec::new(),
                },
                Err(_) => {
                    let now = Instant::now();
                    let expired: Vec<u64> = outstanding
                        .iter()
                        .filter(|(_, (_, expires, _))| *expires <= now)
                        .map(|(id, _)| *id)
                        .collect();
                    expired
                        .into_iter()
                        .filter_map(|id| {
                            lock(&self.pending).remove(&id);
                            let event = lock(&self.trace).end(id, RequestTraceHop::Timeout);
                            let request = request_context.remove(&id).map(|mut request| {
                                request.hop = RequestTraceHop::Timeout;
                                request.observed_at = std::time::SystemTime::now();
                                request
                            });
                            emit_trace(event);
                            outstanding.remove(&id).map(|entry| (id, entry, request))
                        })
                        .map(|(id, (idx, _, _), request)| {
                            let e = LspError::Timeout {
                                method: method.to_string(),
                                after: self.call_timeout,
                                request,
                            };
                            (idx, Some(e), Some(id))
                        })
                        .collect()
                }
            };
            // In ask order, so the first ask to find the server silent is the
            // one that stops the batch.
            failed.sort_by_key(|(idx, _, _)| *idx);
            // (request id, ask index) of each request the stop cancels.
            let mut cancelled: Vec<(u64, usize)> = Vec::new();
            // The ask whose deadline stopped the batch, and why it ran out.
            let mut stopped: Option<(usize, String)> = None;
            // A server that is not ready may be silent while it loads; the
            // not-ready deadlines below judge that, not the stop.
            let ready = !self.is_unready();
            for (idx, e, ran_out) in failed {
                let e = match e {
                    Some(e) if is_fatal_transport(&e) => {
                        answers[idx] = Some(Err(e));
                        continue;
                    }
                    e => e,
                };
                let started = first_sent[idx].unwrap_or_else(Instant::now);
                let past = Instant::now() > started + self.query_deadline;
                let silent = ran_out.is_some_and(|id| newest_answered < Some(id));
                let after_stop = stopped.is_some();
                match e {
                    Some(e) if past && silent && ready && !after_stop => {
                        stopped = Some((idx, e.to_string()));
                    }
                    // Ran out in the same instant as the ask that stopped the
                    // batch, with nothing newer answered: still in flight
                    // when it stopped. One the server answered past keeps
                    // its own deadline below.
                    Some(_) if after_stop && (!past || silent) => match ran_out {
                        Some(id) => cancelled.push((id, idx)),
                        None => retries.push((Instant::now(), idx)),
                    },
                    Some(e) if past => {
                        answers[idx] = Some(Err(LspError::QueryDeadline {
                            method: method.to_string(),
                            path: asks[idx].path.to_string(),
                            after: self.query_deadline,
                            last: e.to_string(),
                        }));
                    }
                    Some(_) => retries.push((Instant::now() + self.query_retry, idx)),
                    None if past => {
                        let e = self.not_ready_deadline(method, asks[idx].path, withdrawn_before);
                        answers[idx] = Some(Err(e));
                    }
                    // Asked again as soon as the server is ready; waiting for
                    // that is the pause.
                    None => retries.push((Instant::now(), idx)),
                }
            }
            if let Some((at, last)) = stopped {
                let ran_out = || LspError::QueryDeadline {
                    method: method.to_string(),
                    path: asks[at].path.to_string(),
                    after: self.query_deadline,
                    last: last.clone(),
                };
                let stop = |idx: usize| LspError::BatchStopped {
                    method: method.to_string(),
                    path: asks[idx].path.to_string(),
                    sent: first_sent[idx].is_some(),
                    at,
                    cause: Box::new(ran_out()),
                };
                answers[at] = Some(Err(ran_out()));
                // The server may still be working on what is in flight:
                // cancel it rather than wait out another `call_timeout`.
                for (id, (idx, _, _)) in outstanding.drain() {
                    lock(&self.pending).remove(&id);
                    request_context.remove(&id);
                    let event = lock(&self.trace).discard(id);
                    emit_trace(event);
                    cancelled.push((id, idx));
                }
                // A cancel that cannot be written means the connection is
                // gone: that, not the stop, is what the caller must act on,
                // for every ask the batch did not finish.
                let gone = cancelled.iter().find_map(|(id, _)| {
                    match self.notify(CANCEL_REQUEST_METHOD, json!({ "id": id })) {
                        Ok(()) => None,
                        Err(LspError::Io(e)) => Some(e),
                        Err(e) => Some(io::Error::other(e.to_string())),
                    }
                });
                let end = |idx: usize| match &gone {
                    Some(e) => LspError::Io(io::Error::new(e.kind(), e.to_string())),
                    None => stop(idx),
                };
                let unfinished = cancelled.iter().map(|(_, idx)| *idx);
                let unfinished = unfinished.chain(retries.drain(..).map(|(_, idx)| idx));
                for idx in unfinished.chain(next..asks.len()).collect::<Vec<_>>() {
                    answers[idx] = Some(Err(end(idx)));
                }
                break;
            }
            if !self.is_unready() {
                unready_since = None;
                continue;
            }
            // Nothing goes out while the server is not ready, so the
            // deadlines of what waits to go out are kept here: an ask
            // already sent counts from its first send, as a refused one
            // does; one never sent ends once the server has stayed unready
            // a whole `query_deadline`.
            let now = Instant::now();
            retries.retain(|&(_, idx)| {
                let started = first_sent[idx].unwrap_or(now);
                if now <= started + self.query_deadline {
                    return true;
                }
                let e = self.not_ready_deadline(method, asks[idx].path, withdrawn_before);
                answers[idx] = Some(Err(e));
                false
            });
            if unready_since.is_some_and(|since| now > since + self.query_deadline) {
                for idx in next..asks.len() {
                    let e = self.not_ready_deadline(method, asks[idx].path, withdrawn_before);
                    answers[idx] = Some(Err(e));
                }
                next = asks.len();
            }
        }
        // The loop ends only once every ask is sent and none is outstanding or
        // due a retry, and each of those ends with its answer recorded.
        answers
            .into_iter()
            .map(|answer| answer.expect("every ask ends with an outcome"))
            .collect()
    }

    /// Whether a declared ready signal does not hold on a live connection. A
    /// dead connection is never waited on: nothing would ever restore it.
    fn is_unready(&self) -> bool {
        !self.dead.load(Ordering::Acquire) && !lock(&self.status).stamp().holds
    }

    /// The error for a query of `method` on `path` that was never answered
    /// while the server was ready, naming the signal that does not hold now.
    fn not_ready_deadline(&self, method: &str, path: &str, withdrawn_before: u64) -> LspError {
        let status = lock(&self.status);
        let (signal, latest) = match status.unmet_signal() {
            Some((signal, latest)) => (Some(Box::new(signal)), latest.map(Box::new)),
            None => (None, None),
        };
        LspError::NotReadyDeadline {
            method: method.to_string(),
            path: path.to_string(),
            after: self.query_deadline,
            signal,
            latest,
            withdrawals: status.stamp().withdrawals.saturating_sub(withdrawn_before),
        }
    }

    /// Whether opening `ask`'s document would replace text the server
    /// already holds for it.
    fn would_change_open_text(&self, ask: &Ask<'_>) -> bool {
        ask.open.is_some_and(|(path, content)| {
            self.open_docs
                .get(&file_uri(path).to_string())
                .is_some_and(|held| held != content)
        })
    }

    /// Holds `path` open with `content` ([`Client::ensure_open`], so the
    /// server reads the authoritative text) and runs a goto-style query at the zero-based
    /// (line, UTF-16 col) position, decoding the three spec-legal response
    /// shapes into locations.
    fn goto(
        &mut self,
        method: &str,
        path: &str,
        content: &str,
        line: u32,
        col: u32,
    ) -> Result<Vec<SymbolLocation>, LspError> {
        self.ensure_open(path, content)?;
        let params = json!({
            "textDocument": {"uri": file_uri(path)},
            "position": {"line": line, "character": col},
        });
        let v = self.query_with_retry(method, path, params)?;
        decode_goto(method, v)
    }

    /// Blocks until the server can actually answer code-navigation queries,
    /// or fails saying which half never came: [`LspError::ReadySignalDeadline`]
    /// (a declared signal the server never sent) or
    /// [`LspError::ReadyProbeDeadline`] (the probe never resolved) — THE
    /// readiness gate every consumer must pass before reading an empty result
    /// as "found nothing".
    ///
    /// Probing is the only mechanism that works. A successful response with an
    /// empty result is what a still-indexing server returns, and it is
    /// indistinguishable from a genuine no-result; no `$/progress` token
    /// substitutes, being neither necessary (a server can answer before
    /// priming starts) nor sufficient (queries still come back empty at
    /// priming's end). So this issues `textDocument/definition` at the
    /// caller's position and polls every `ready_retry` until a location comes
    /// back or `ready_deadline` is spent.
    ///
    /// THE CALLER SUPPLIES THE POSITION because only the caller knows a
    /// location whose answer MUST be non-empty; a position picked here would
    /// be a language-specific guess, and a probe that can legitimately answer
    /// empty can never terminate. Point it at a reference the workspace
    /// resolves — an import, a call to a declared function.
    ///
    /// A refusal matching a declared missing-executable pattern returns
    /// [`LspError::MissingExecutable`] at once; other JSON-RPC errors keep polling. A fatal
    /// transport error aborts at once so the pool respawns the corpse rather
    /// than probing a dead process for the full deadline. Readiness is a
    /// property of the SERVER, not of the probe position, but it is NOT
    /// monotonic while the server is still loading its workspace:
    /// rust-analyzer can resolve the probe, then answer the same query empty
    /// until its load finishes. A probe alone does not cover that window; a
    /// declared [`ClientConfig::ready_signals`] narrows it — no probe is sent
    /// until every declared signal holds, and an answer counts only if they
    /// all still hold when it arrives. A server probed on a met signal it has
    /// not yet withdrawn can still answer stale; no client-side gate sees a
    /// reload the server has not announced.
    ///
    /// A server that SAYS it has failed stops the wait at once: when a
    /// declared [`ClientConfig::ready_failures`] or
    /// [`ClientConfig::diagnostic_failures`] rule holds, this returns
    /// [`LspError::ServerReported`] (or [`LspError::MissingExecutable`] when
    /// a declared pattern matches), carrying the server's message and the
    /// failing diagnostics' locations rather than probing a server that will
    /// never answer until the deadline. A failure the server reports only
    /// AFTER this returns is caught by [`Client::check_failures`].
    pub fn await_ready(
        &mut self,
        path: &str,
        content: &str,
        line: u32,
        col: u32,
    ) -> Result<(), LspError> {
        const METHOD: &str = "textDocument/definition";
        self.ensure_open(path, content)?;
        let params = json!({
            "textDocument": {"uri": file_uri(path)},
            "position": {"line": line, "character": col},
        });
        /// Why the wait has not ended yet.
        enum Waiting {
            Signal(ReadySignal, Option<Value>),
            Probe(ProbeAnswer),
        }
        let deadline = Instant::now() + self.ready_deadline;
        let mut last;
        loop {
            self.check_failures()?;
            let unmet = lock(&self.status).unmet_signal();
            if let Some((signal, latest)) = unmet {
                // A dead server sends no further status: fail as a probe would.
                if self.dead.load(Ordering::Acquire) {
                    return Err(LspError::Closed {
                        method: METHOD.to_string(),
                    });
                }
                last = Waiting::Signal(signal, latest);
            } else {
                match self.call(METHOD, params.clone(), self.call_timeout) {
                    Ok(v) => {
                        if decode_goto(METHOD, v)?.is_empty() {
                            last = Waiting::Probe(ProbeAnswer::Empty);
                        } else {
                            // The reader stores a status sent ahead of this
                            // answer before delivering it: a reload the server
                            // announced mid-probe voids the answer.
                            match lock(&self.status).unmet_signal() {
                                None => return Ok(()),
                                Some((signal, latest)) => last = Waiting::Signal(signal, latest),
                            }
                        }
                    }
                    Err(LspError::Rpc { message, .. }) => {
                        if let Some(executable) = self.missing_executable(&message) {
                            return Err(LspError::MissingExecutable {
                                method: METHOD.to_owned(),
                                executable,
                                message,
                                locations: Vec::new(),
                                stderr: Box::new(self.stderr_tail()),
                            });
                        }
                        last = Waiting::Probe(ProbeAnswer::Refused { message });
                    }
                    Err(LspError::Timeout { after, .. }) => {
                        last = Waiting::Probe(ProbeAnswer::NoResponse { after });
                    }
                    // Anything else means the transport is gone: probing a
                    // dead process to the deadline would only delay the
                    // pool's respawn.
                    Err(e) => return Err(e),
                }
            }
            self.check_failures()?;
            if Instant::now() > deadline {
                let (after, stderr) = (self.ready_deadline, self.stderr_tail());
                return Err(match last {
                    Waiting::Signal(signal, latest) => LspError::ReadySignalDeadline {
                        signal: Box::new(signal),
                        latest: latest.map(Box::new),
                        after,
                        stderr,
                    },
                    Waiting::Probe(last) => LspError::ReadyProbeDeadline {
                        path: path.to_string(),
                        line,
                        character: col,
                        after,
                        last,
                        stderr,
                    },
                });
            }
            thread::sleep(self.ready_retry);
        }
    }

    /// [`Client::await_ready`] with a stricter rule for when an answer shows
    /// the server ready, over several candidates. Returns the index of the
    /// candidate whose answer passed.
    ///
    /// AN ANSWER INSIDE THE PROBED FILE PROVES NOTHING. A server resolves a
    /// name to its own file long before it has loaded the rest of the
    /// workspace: rust-analyzer answers a local name at once and every
    /// cross-crate one empty for tens of seconds after. So an answer counts
    /// only when it carries a location in ANOTHER file, or — when the caller
    /// declared [`ClientConfig::ready_signals`] and every one holds — when it
    /// carries any location at all: the server's own word that it is loaded,
    /// backed by a name it resolved.
    ///
    /// Each round, once every declared signal holds, asks `textDocument/definition`
    /// at every candidate in order, and stops at the first that passes; the
    /// rounds repeat every `ready_retry` until `ready_deadline`. On running out,
    /// [`LspError::ReadyProbesDeadline`] names every candidate with the
    /// server's last answer to it, or [`LspError::ReadySignalDeadline`] the
    /// signal that never held. Declared failures end the wait at once, as in
    /// [`Client::await_ready`].
    ///
    /// A candidate on the blank name `_` is refused before anything is sent
    /// ([`LspError::BlankProbe`]), and an empty list is [`LspError::NoReadyProbe`]:
    /// neither could ever pass. Every candidate's document is held open with
    /// its content ([`Client::ensure_open`]).
    pub fn await_ready_by(&mut self, probes: &[ReadyProbe<'_>]) -> Result<usize, LspError> {
        const METHOD: &str = "textDocument/definition";
        if probes.is_empty() {
            return Err(LspError::NoReadyProbe);
        }
        if let Some(p) = probes.iter().find(|p| on_blank_name(p)) {
            return Err(LspError::BlankProbe {
                path: p.path.to_string(),
                line: p.line,
                character: p.character,
            });
        }
        for p in probes {
            self.ensure_open(p.path, p.content)?;
        }
        let signalled = !lock(&self.status).signals.is_empty();
        let deadline = Instant::now() + self.ready_deadline;
        let mut last: Vec<Option<ProbeAnswer>> = vec![None; probes.len()];
        loop {
            self.check_failures()?;
            let mut unmet = lock(&self.status).unmet_signal();
            if unmet.is_some() && self.dead.load(Ordering::Acquire) {
                return Err(LspError::Closed {
                    method: METHOD.to_string(),
                });
            }
            if unmet.is_none() {
                for (i, p) in probes.iter().enumerate() {
                    let params = json!({
                        "textDocument": {"uri": file_uri(p.path)},
                        "position": {"line": p.line, "character": p.character},
                    });
                    let answer = match self.call(METHOD, params, self.call_timeout) {
                        Ok(v) => {
                            let found = decode_goto(METHOD, v)?;
                            let elsewhere = found.iter().any(|l| !same_file(&l.path, p.path));
                            if elsewhere || (signalled && !found.is_empty()) {
                                // The reader stores a status sent ahead of this
                                // answer before delivering it: a reload the
                                // server announced mid-probe voids the answer.
                                unmet = lock(&self.status).unmet_signal();
                                if unmet.is_none() {
                                    return Ok(i);
                                }
                                break;
                            }
                            match found.len() {
                                0 => ProbeAnswer::Empty,
                                locations => ProbeAnswer::SameFile { locations },
                            }
                        }
                        Err(LspError::Rpc { message, .. }) => {
                            if let Some(executable) = self.missing_executable(&message) {
                                return Err(LspError::MissingExecutable {
                                    method: METHOD.to_owned(),
                                    executable,
                                    message,
                                    locations: Vec::new(),
                                    stderr: Box::new(self.stderr_tail()),
                                });
                            }
                            ProbeAnswer::Refused { message }
                        }
                        Err(LspError::Timeout { after, .. }) => ProbeAnswer::NoResponse { after },
                        // Anything else means the transport is gone.
                        Err(e) => return Err(e),
                    };
                    last[i] = Some(answer);
                }
            }
            self.check_failures()?;
            if Instant::now() > deadline {
                let (after, stderr) = (self.ready_deadline, self.stderr_tail());
                // A round that ran without a signal turning un-met asked every
                // candidate, so each has an answer.
                let tried = || {
                    probes
                        .iter()
                        .zip(&last)
                        .map(|(p, a)| {
                            Some(ProbeTried {
                                path: p.path.to_string(),
                                line: p.line,
                                character: p.character,
                                last: a.clone()?,
                            })
                        })
                        .collect::<Option<Vec<_>>>()
                };
                return Err(match (unmet, tried()) {
                    (None, Some(probes)) => LspError::ReadyProbesDeadline {
                        probes,
                        after,
                        stderr,
                    },
                    (Some((signal, latest)), _) => LspError::ReadySignalDeadline {
                        signal: Box::new(signal),
                        latest: latest.map(Box::new),
                        after,
                        stderr,
                    },
                    (None, None) => unreachable!("an unbroken round answers every candidate"),
                });
            }
            thread::sleep(self.ready_retry);
        }
    }

    /// Judges the declared [`ClientConfig::ready_failures`] and
    /// [`ClientConfig::diagnostic_failures`] against everything the server
    /// has said SO FAR, and returns [`LspError::ServerReported`] when one
    /// holds, or [`LspError::MissingExecutable`] when a declared pattern matches.
    /// Malformed patterns return [`LspError::InvalidMissingExecutablePattern`]. Sends nothing and waits for nothing, so a caller can ask after
    /// its queries as well as before them.
    ///
    /// WHY AFTER: a server keeps talking once it has answered. Measured:
    /// gopls answers a readiness probe, then publishes the `go list`
    /// diagnostic that says the module never loaded about a second later,
    /// its own diagnostics delay; rust-analyzer reports quiescent and sends
    /// its `cargo check` diagnostics some 0.3 s after on an idle machine,
    /// later on a loaded one. [`Client::await_ready`] can pass before either
    /// arrives.
    ///
    /// WHAT THIS CANNOT PROMISE: `Ok` means no declared failure has ARRIVED,
    /// never that none will. No message says "that was every diagnostic", so
    /// nothing here or in the protocol's push model can wait for the last
    /// one; a caller that must cover a server's delay waits that long itself
    /// before asking. A server that publishes nothing unasked is judged on
    /// nothing until [`Client::pull_diagnostics`] has been called for the
    /// documents that matter.
    pub fn check_failures(&self) -> Result<(), LspError> {
        for pattern in &self.missing_executable_patterns {
            pattern.validate()?;
        }
        let failure = lock(&self.status).failure();
        match failure {
            Some(reported) => {
                if let Some(executable) = self.missing_executable(&reported.message) {
                    return Err(LspError::MissingExecutable {
                        method: reported.method,
                        executable,
                        message: reported.message,
                        locations: reported.locations,
                        stderr: Box::new(self.stderr_tail()),
                    });
                }
                Err(LspError::ServerReported {
                    method: reported.method,
                    message: reported.message,
                    locations: reported.locations,
                    stderr: self.stderr_tail(),
                })
            }
            None => Ok(()),
        }
    }

    /// Every diagnostic the server currently holds, across all documents:
    /// for each document the latest publish (or pull), sorted by document
    /// URI and then in the server's own order. A document whose latest
    /// publish was empty has none.
    ///
    /// This is a reading of what has ARRIVED, with the timing limits of
    /// [`Client::check_failures`]: a server diagnoses on its own schedule,
    /// many only for documents that are open, and re-opening a document (as
    /// [`Client::diagnostics`] does) can make a server withdraw and later re-send that
    /// document's diagnostics.
    pub fn published_diagnostics(&self) -> Vec<PublishedDiagnostic> {
        lock(&self.status).published()
    }

    /// Holds `path` open with `content` and ASKS the server for that
    /// document's diagnostics with `textDocument/diagnostic` (LSP 3.17),
    /// returning them and storing them as that document's current
    /// diagnostics, exactly as a publish would.
    ///
    /// For a server that does not push: TypeScript's server publishes
    /// diagnostics for `tsconfig.json` only, and reports a syntax error, a
    /// type error or an unresolved import in a source file to nobody until
    /// asked. The answer is also causally bound to the request, which no
    /// pushed publish is.
    ///
    /// Refused with [`LspError::Unsupported`], nothing sent, when the server
    /// did not advertise `diagnosticProvider`. A report that says the
    /// diagnostics are unchanged returns what is stored. Diagnostics the
    /// server reports for related documents are stored under their own URIs.
    pub fn pull_diagnostics(
        &mut self,
        path: &str,
        content: &str,
    ) -> Result<Vec<PublishedDiagnostic>, LspError> {
        const METHOD: &str = "textDocument/diagnostic";
        self.require_capability(METHOD, "diagnosticProvider")?;
        self.ensure_open(path, content)?;
        let uri = file_uri(path).to_string();
        let params = json!({"textDocument": {"uri": uri}});
        let report = self.query_with_retry(METHOD, path, params)?;
        let malformed = || LspError::Rpc {
            method: METHOD.to_string(),
            message: format!("decode response: not a document diagnostic report: {report}"),
        };
        let mut status = lock(&self.status);
        if let Some(related) = report.get("relatedDocuments").and_then(Value::as_object) {
            for (related_uri, related_report) in related {
                if let Some(items) = related_report.get("items").and_then(Value::as_array) {
                    status
                        .store_diagnostics(related_uri, items)
                        .ok_or_else(malformed)?;
                }
            }
        }
        match report.get("items").and_then(Value::as_array) {
            Some(items) => status
                .store_diagnostics(&uri, items)
                .ok_or_else(malformed)?,
            None if report.get("kind").and_then(Value::as_str) == Some("unchanged") => {}
            None => return Err(malformed()),
        }
        Ok(status.diagnostics.get(&uri).cloned().unwrap_or_default())
    }

    /// What the server shows for the symbol at the zero-based (line, UTF-16
    /// character) position in `path`: its signature and its documentation,
    /// including for a symbol defined OUTSIDE the workspace — the standard
    /// library, a dependency. `content` is the authoritative text sent via
    /// didOpen. `Ok(None)` when the server has nothing for the position: it
    /// answered `null`, or with empty content.
    ///
    /// The text is the server's, in one of the formats declared in
    /// [`ClientConfig::hover_content_format`], and [`Hover::kind`] says
    /// which. What it contains is the server's choice and differs by server:
    /// a signature in a code fence, then prose, sometimes a link.
    ///
    /// Refused with [`LspError::Unsupported`], nothing sent, when the server
    /// did not advertise `hoverProvider`. Otherwise the outcome discipline is
    /// that of [`Client::definition`]: `None` does NOT distinguish "nothing
    /// to show" from "not ready", so gate with [`Client::await_ready`] first.
    /// A server can only show documentation it can read: the dependency's
    /// source or declarations must be where the server looks for them.
    ///
    /// A REFUSAL IS AN ANSWER ONLY FROM A SERVER THAT SAID IT WAS READY.
    /// Measured: gopls refuses a column past the end of its line and a line
    /// past the end of the file; rust-analyzer refuses the line and answers
    /// the column with `None`. With a declared
    /// [`ClientConfig::ready_signals`] holding from question to answer, such
    /// a refusal is [`LspError::Refused`] at once. With none declared, a
    /// refusal is also how a loading server says "not yet", the two cannot
    /// be told apart, and it is retried until `query_deadline`, ending as
    /// [`LspError::QueryDeadline`] with the refusal as `last`; a caller in
    /// that case that cannot rule such positions out declares a
    /// `query_deadline` it can afford. [`Client::definition`] behaves the
    /// same. A matching declared executable pattern instead returns
    /// [`LspError::MissingExecutable`] at once, with or without a ready signal.
    pub fn hover(
        &mut self,
        path: &str,
        content: &str,
        line: u32,
        character: u32,
    ) -> Result<Option<Hover>, LspError> {
        const METHOD: &str = "textDocument/hover";
        self.require_capability(METHOD, "hoverProvider")?;
        self.ensure_open(path, content)?;
        let params = json!({
            "textDocument": {"uri": file_uri(path)},
            "position": {"line": line, "character": character},
        });
        let v = self.query_with_retry(METHOD, path, params)?;
        decode_hover(METHOD, path, v)
    }

    /// Resolves where the symbol at the zero-based (line, UTF-16 col) position
    /// in `path` is DEFINED — the query that turns a reference into a
    /// cross-file edge. `content` is the authoritative text sent via didOpen.
    ///
    /// ON ITS OWN, AN EMPTY VEC CARRIES NO READINESS INFORMATION. A server still building
    /// its index answers successfully with an empty result, byte-identical to
    /// the answer for a symbol that genuinely has no definition; `null` versus
    /// `[]` does not separate them either, and neither does latency. The
    /// caller must establish readiness ITSELF — see [`Client::await_ready`].
    /// Passing its probe is necessary, NOT sufficient: while a server is still
    /// loading its workspace, readiness is not monotonic — rust-analyzer can
    /// resolve the probe and then answer this query empty until its load
    /// finishes. Only a declared [`ClientConfig::ready_signals`] the server
    /// reports separates that empty from "no definition": with one declared,
    /// an answer given while it did not hold is never returned (see
    /// [`LspError::NotReadyDeadline`]), so an empty vec is the answer of a
    /// server that said it was loaded. A server that answers before it has
    /// finished, without saying so, is beyond any client's view.
    ///
    /// [`LspError::Timeout`] (no answer) and [`LspError::Closed`] (server
    /// gone) remain distinct outcomes. Positions in and out are UTF-16 code
    /// units; see [`SymbolLocation`]. A refusal is [`LspError::Refused`] from
    /// a server whose declared signal held, and is retried to
    /// [`LspError::QueryDeadline`] otherwise, as [`Client::hover`] describes.
    /// A matching declared executable pattern returns [`LspError::MissingExecutable`]
    /// at once instead.
    ///
    /// Unlike `rename` this does NOT prime the workspace: priming re-opens
    /// every sibling file, which is amortizable across one rename but not
    /// across the per-reference call rate a graph build produces. Against a
    /// server that only considers OPEN documents, open the relevant files
    /// first.
    pub fn definition(
        &mut self,
        path: &str,
        content: &str,
        line: u32,
        col: u32,
    ) -> Result<Vec<SymbolLocation>, LspError> {
        self.goto("textDocument/definition", path, content, line, col)
    }

    /// [`Client::definition`] for the TYPE of the symbol at the position —
    /// what resolves a variable or field reference to the declaration of its
    /// type rather than to the variable itself. Same outcome discipline: an
    /// empty vec does NOT distinguish "no type definition" from "not ready",
    /// so gate with [`Client::await_ready`] first.
    pub fn type_definition(
        &mut self,
        path: &str,
        content: &str,
        line: u32,
        col: u32,
    ) -> Result<Vec<SymbolLocation>, LspError> {
        self.goto("textDocument/typeDefinition", path, content, line, col)
    }

    /// Resolves the symbol at the zero-based (line, UTF-16 col) position in
    /// `path` into call-hierarchy targets, the handle
    /// [`Client::outgoing_calls`] needs.
    ///
    /// This is the entry point when the caller has a CONTAINING function but
    /// not the position of each call site inside it — the case a plain
    /// `definition` cannot serve. Without a declared
    /// [`ClientConfig::ready_signals`], an empty vec does NOT distinguish
    /// "the position names no call-hierarchy symbol" from "the server is not
    /// ready to say"; gate with [`Client::await_ready`] first. With one, an
    /// answer given while it did not hold is asked again, as
    /// [`Client::definition`] says. The error taxonomy is that of
    /// [`Client::definition`].
    pub fn prepare_call_hierarchy(
        &mut self,
        path: &str,
        content: &str,
        line: u32,
        col: u32,
    ) -> Result<Vec<CallTarget>, LspError> {
        self.ensure_open(path, content)?;
        let v = self.query_with_retry(
            PREPARE_CALL_HIERARCHY,
            path,
            position_params(path, line, col),
        )?;
        decode_call_targets(v)
    }

    /// [`Client::prepare_call_hierarchy`] for every query in `queries`, with up
    /// to `in_flight` requests sent and unanswered at once. Returns one
    /// outcome per query, in the order given; each is the outcome the single
    /// call gives for that query, its retries and error taxonomy included.
    ///
    /// The server answers in its own order and each answer is matched to its
    /// query by request id. A query's document is opened just before its
    /// request goes out; a query that would change the text of a document
    /// already open waits until every earlier request is answered, so no
    /// answer is given against text its query did not name. `in_flight` of
    /// one is the single call, one query after another.
    ///
    /// A server that goes silent stops the batch: once one query runs out its
    /// `query_deadline` unanswered while the server is ready and has
    /// answered nothing sent at or after that query's request, that query gets
    /// [`LspError::QueryDeadline`]; every query still in flight is cancelled
    /// with `$/cancelRequest`, and each of those, any due a retry and every
    /// query not yet sent get [`LspError::BatchStopped`] at once, or the
    /// transport error when a cancel cannot be written. A query the server
    /// keeps refusing, or leaves unanswered while it answers the others,
    /// ends alone and stops nothing. A server that answers in arrival order
    /// and is stuck on one request past its deadline does stop the batch:
    /// the queries behind that request get `BatchStopped` where they would
    /// have been answered later.
    ///
    /// The batch ends about one `query_deadline` after the server's last
    /// answer when `call_timeout` is at least `query_deadline`; up to
    /// `query_deadline` + `call_timeout` + `query_retry` after it when a
    /// shorter `call_timeout` retries first; up to two `query_deadline`s
    /// when the batch must first change the text of an open document.
    pub fn prepare_call_hierarchy_many(
        &mut self,
        queries: &[PositionQuery<'_>],
        in_flight: NonZeroUsize,
    ) -> Vec<Result<Vec<CallTarget>, LspError>> {
        let asks = queries
            .iter()
            .map(|q| Ask {
                path: q.path,
                open: Some((q.path, q.content)),
                params: position_params(q.path, q.line, q.character),
            })
            .collect();
        self.query_many(PREPARE_CALL_HIERARCHY, asks, in_flight)
            .into_iter()
            .map(|answer| answer.and_then(decode_call_targets))
            .collect()
    }

    /// Lists what `target` calls: every callee with the spans in `target`'s own
    /// file where the call appears, which is exactly one code-graph edge each.
    ///
    /// `target` must come from [`Client::prepare_call_hierarchy`] against this
    /// server — its opaque item is echoed back unmodified. Without a declared
    /// [`ClientConfig::ready_signals`], an empty vec does NOT distinguish
    /// "the symbol calls nothing" from "the server is not ready to say"; gate
    /// with [`Client::await_ready`] first. With one, an answer given while it
    /// did not hold is asked again, as [`Client::definition`] says — a
    /// partial list as much as an empty one.
    pub fn outgoing_calls(&mut self, target: &CallTarget) -> Result<Vec<OutgoingCall>, LspError> {
        let params = json!({"item": target.item});
        let v = self.query_with_retry(OUTGOING_CALLS, &target.location.path, params)?;
        decode_outgoing_calls(target, v)
    }

    /// [`Client::outgoing_calls`] for every target in `targets`, with up to
    /// `in_flight` requests sent and unanswered at once. Returns one outcome
    /// per target, in the order given; each is the outcome the single call
    /// gives for that target. Answers are matched to targets by request id,
    /// whatever order the server sends them in. `in_flight` of one is the
    /// single call, one target after another.
    ///
    /// A server that goes silent stops the batch: once one target runs out its
    /// `query_deadline` unanswered while the server is ready and has
    /// answered nothing sent at or after that target's request, that target gets
    /// [`LspError::QueryDeadline`]; every target still in flight is cancelled
    /// with `$/cancelRequest`, and each of those, any due a retry and every
    /// target not yet sent get [`LspError::BatchStopped`] at once, or the
    /// transport error when a cancel cannot be written. A target the server
    /// keeps refusing, or leaves unanswered while it answers the others,
    /// ends alone and stops nothing. A server that answers in arrival order
    /// and is stuck on one request past its deadline does stop the batch:
    /// the targets behind that request get `BatchStopped` where they would
    /// have been answered later.
    ///
    /// The batch ends about one `query_deadline` after the server's last
    /// answer when `call_timeout` is at least `query_deadline`; up to
    /// `query_deadline` + `call_timeout` + `query_retry` after it when a
    /// shorter `call_timeout` retries first; up to two `query_deadline`s
    /// when the batch must first change the text of an open document.
    pub fn outgoing_calls_many(
        &mut self,
        targets: &[CallTarget],
        in_flight: NonZeroUsize,
    ) -> Vec<Result<Vec<OutgoingCall>, LspError>> {
        let asks = targets
            .iter()
            .map(|t| Ask {
                path: &t.location.path,
                open: None,
                params: json!({"item": t.item}),
            })
            .collect();
        self.query_many(OUTGOING_CALLS, asks, in_flight)
            .into_iter()
            .zip(targets)
            .map(|(answer, target)| answer.and_then(|v| decode_outgoing_calls(target, v)))
            .collect()
    }

    /// [`Client::definition`] for every query in `queries`, with up to
    /// `in_flight` requests sent and unanswered at once. Returns one outcome
    /// per query, in the order given; each is the outcome the single call
    /// gives for that query, its retries and error taxonomy included. A batch
    /// exists so a graph build pays the server's answer time once per window
    /// of questions rather than once per question.
    ///
    /// The server answers in its own order and each answer is matched to its
    /// query by request id. A query's document is opened just before its
    /// request goes out; a query that would change the text of a document
    /// already open waits until every earlier request is answered.
    /// `in_flight` of one is the single call, one query after another.
    ///
    /// A server that goes silent stops the batch: once one query runs out its
    /// `query_deadline` unanswered while the server is ready and has
    /// answered nothing sent at or after that query's request, that query gets
    /// [`LspError::QueryDeadline`]; every query still in flight is cancelled
    /// with `$/cancelRequest`, and each of those, any due a retry and every
    /// query not yet sent get [`LspError::BatchStopped`] at once, or the
    /// transport error when a cancel cannot be written. A query the server
    /// keeps refusing, or leaves unanswered while it answers the others,
    /// ends alone and stops nothing. A server that answers in arrival order
    /// and is stuck on one request past its deadline does stop the batch:
    /// the queries behind that request get `BatchStopped` where they would
    /// have been answered later.
    ///
    /// The batch ends about one `query_deadline` after the server's last
    /// answer when `call_timeout` is at least `query_deadline`; up to
    /// `query_deadline` + `call_timeout` + `query_retry` after it when a
    /// shorter `call_timeout` retries first; up to two `query_deadline`s
    /// when the batch must first change the text of an open document.
    pub fn definition_many(
        &mut self,
        queries: &[PositionQuery<'_>],
        in_flight: NonZeroUsize,
    ) -> Vec<Result<Vec<SymbolLocation>, LspError>> {
        self.goto_many(DEFINITION, queries, in_flight)
    }

    /// [`Client::implementation`] for every query in `queries`, with up to
    /// `in_flight` requests sent and unanswered at once; the batch form of
    /// [`Client::definition_many`], with the same ordering and retry
    /// discipline.
    ///
    /// The capability is checked once, before anything is sent: a server that
    /// did not advertise `implementationProvider` is asked nothing, no
    /// document is opened, and every query gets [`LspError::Unsupported`].
    ///
    /// A server that goes silent stops the batch: once one query runs out its
    /// `query_deadline` unanswered while the server is ready and has
    /// answered nothing sent at or after that query's request, that query gets
    /// [`LspError::QueryDeadline`]; every query still in flight is cancelled
    /// with `$/cancelRequest`, and each of those, any due a retry and every
    /// query not yet sent get [`LspError::BatchStopped`] at once, or the
    /// transport error when a cancel cannot be written. A query the server
    /// keeps refusing, or leaves unanswered while it answers the others,
    /// ends alone and stops nothing. A server that answers in arrival order
    /// and is stuck on one request past its deadline does stop the batch:
    /// the queries behind that request get `BatchStopped` where they would
    /// have been answered later.
    ///
    /// The batch ends about one `query_deadline` after the server's last
    /// answer when `call_timeout` is at least `query_deadline`; up to
    /// `query_deadline` + `call_timeout` + `query_retry` after it when a
    /// shorter `call_timeout` retries first; up to two `query_deadline`s
    /// when the batch must first change the text of an open document.
    pub fn implementation_many(
        &mut self,
        queries: &[PositionQuery<'_>],
        in_flight: NonZeroUsize,
    ) -> Vec<Result<Vec<SymbolLocation>, LspError>> {
        if self
            .require_capability(IMPLEMENTATION, IMPLEMENTATION_CAPABILITY)
            .is_err()
        {
            return queries
                .iter()
                .map(|_| {
                    Err(LspError::Unsupported {
                        method: IMPLEMENTATION.to_string(),
                        capability: IMPLEMENTATION_CAPABILITY.to_string(),
                    })
                })
                .collect();
        }
        self.goto_many(IMPLEMENTATION, queries, in_flight)
    }

    /// The pipelined form of [`Client::goto`]: one `method` request per query,
    /// each answer decoded as a goto-style response.
    fn goto_many(
        &mut self,
        method: &str,
        queries: &[PositionQuery<'_>],
        in_flight: NonZeroUsize,
    ) -> Vec<Result<Vec<SymbolLocation>, LspError>> {
        let asks = queries
            .iter()
            .map(|q| Ask {
                path: q.path,
                open: Some((q.path, q.content)),
                params: position_params(q.path, q.line, q.character),
            })
            .collect();
        self.query_many(method, asks, in_flight)
            .into_iter()
            .map(|answer| answer.and_then(|v| decode_goto(method, v)))
            .collect()
    }

    /// Resolves the IMPLEMENTATIONS of the symbol at the zero-based (line,
    /// UTF-16 col) position in `path` — a trait/interface method to each
    /// implementing method, a trait/interface to each implementing type.
    ///
    /// Refused with [`LspError::Unsupported`], nothing sent, when the server
    /// did not advertise `implementationProvider`. Otherwise the outcome
    /// discipline is that of [`Client::definition`]: an empty vec does NOT
    /// distinguish "nothing implements this" from "not ready", so gate with
    /// [`Client::await_ready`] first.
    pub fn implementation(
        &mut self,
        path: &str,
        content: &str,
        line: u32,
        col: u32,
    ) -> Result<Vec<SymbolLocation>, LspError> {
        const METHOD: &str = "textDocument/implementation";
        self.require_capability(METHOD, "implementationProvider")?;
        self.goto(METHOD, path, content, line, col)
    }

    /// Resolves the type at the zero-based (line, UTF-16 col) position in
    /// `path` into type-hierarchy targets, the handle [`Client::supertypes`]
    /// and [`Client::subtypes`] need.
    ///
    /// Refused with [`LspError::Unsupported`], nothing sent, when the server
    /// did not advertise `typeHierarchyProvider`. An empty vec does NOT
    /// distinguish "no type here" from "not ready"; gate with
    /// [`Client::await_ready`] first.
    pub fn prepare_type_hierarchy(
        &mut self,
        path: &str,
        content: &str,
        line: u32,
        col: u32,
    ) -> Result<Vec<TypeTarget>, LspError> {
        const METHOD: &str = "textDocument/prepareTypeHierarchy";
        self.require_capability(METHOD, "typeHierarchyProvider")?;
        self.ensure_open(path, content)?;
        let params = json!({
            "textDocument": {"uri": file_uri(path)},
            "position": {"line": line, "character": col},
        });
        let v = self.query_with_retry(METHOD, path, params)?;
        decode_type_items(METHOD, v)
    }

    /// The direct supertypes of `target` — what it extends or implements.
    /// `target` must come from this server; its opaque item is echoed back
    /// unmodified. Same refusal and readiness discipline as
    /// [`Client::prepare_type_hierarchy`].
    pub fn supertypes(&mut self, target: &TypeTarget) -> Result<Vec<TypeTarget>, LspError> {
        self.type_hierarchy_step("typeHierarchy/supertypes", target)
    }

    /// The direct subtypes of `target` — what extends or implements it. See
    /// [`Client::supertypes`].
    pub fn subtypes(&mut self, target: &TypeTarget) -> Result<Vec<TypeTarget>, LspError> {
        self.type_hierarchy_step("typeHierarchy/subtypes", target)
    }

    fn type_hierarchy_step(
        &mut self,
        method: &str,
        target: &TypeTarget,
    ) -> Result<Vec<TypeTarget>, LspError> {
        self.require_capability(method, "typeHierarchyProvider")?;
        let params = json!({"item": target.item});
        let v = self.query_with_retry(method, &target.location.path, params)?;
        decode_type_items(method, v)
    }

    /// Requests an orderly LSP shutdown (shutdown + exit) and reaps the
    /// subprocess, killing it if it does not exit promptly. Best-effort: a
    /// failed shutdown still proceeds to exit and reaping, and the first
    /// error encountered is returned. Worst case blocks
    /// `shutdown_timeout + exit_deadline`.
    pub fn close(&mut self) -> Result<(), LspError> {
        let shutdown = self.call("shutdown", Value::Null, self.shutdown_timeout);
        let exit = self.notify("exit", Value::Null);
        if let Some(mut child) = self.child.take() {
            let deadline = Instant::now() + self.exit_deadline;
            loop {
                match child.try_wait() {
                    Ok(Some(_)) => break,
                    Ok(None) if Instant::now() < deadline => {
                        thread::sleep(
                            self.exit_poll
                                .min(deadline.saturating_duration_since(Instant::now())),
                        );
                    }
                    _ => {
                        let _ = child.kill();
                        let _ = child.wait();
                        break;
                    }
                }
            }
        }
        match (shutdown, exit) {
            (Err(e), _) => Err(e),
            (_, Err(e)) => Err(e),
            _ => Ok(()),
        }
    }

    /// OS process id of the spawned server, or `None` for a `from_conn`
    /// client (no owned subprocess). Lets the pool / an observability layer
    /// identify and verify reaping of the server child — the orphan-prevention
    /// invariant the pool leans on.
    pub fn server_pid(&self) -> Option<u32> {
        self.child.as_ref().map(Child::id)
    }
}

impl Drop for Client {
    /// Backstop: kill and reap the server subprocess if `close` was skipped.
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

// ---------------------------------------------------------------------------
// Persistent server pool (B1)
// ---------------------------------------------------------------------------

/// Default idle window before [`LspPool::evict_idle`] tears a warm server
/// down: long enough to keep a server hot across a burst of edits, short
/// enough not to strand a language server indefinitely.
pub const DEFAULT_POOL_IDLE_TTL: Duration = Duration::from_secs(300);

/// Default cap on concurrently-live servers — bounds spawned subprocesses so
/// a many-root session never fans out unboundedly; at cap the least-recently
/// -used server is evicted to make room.
pub const DEFAULT_POOL_MAX_SERVERS: usize = 8;

/// Whether a pooled server is usable yet. The readiness signal B2 (hover /
/// goto-def / find-refs) gates on: `Starting` = reserved and the initialize
/// handshake is in flight (spawned OUTSIDE the pool map lock so it is
/// observable), so NO request is legal; `Ready` = initialized, requests may be
/// issued (a server may still be warming its cross-file index past this point
/// — `rename` already retries that still-indexing window, and B2 will treat
/// `Ready` as the floor past which a request is worth making); `Shutdown` =
/// terminal, the server was evicted/closed and is never reused.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Readiness {
    /// Reserved; initialize in flight (not yet acknowledged). No request legal.
    Starting,
    /// Initialize acknowledged; the server is serving requests.
    Ready,
    /// Evicted/closed; terminal. A cell in this state is never handed out.
    Shutdown,
}

/// Identity of a pooled server: one language server per (workspace root,
/// language). Distinct roots or languages get distinct servers; repeat
/// callers on the same pair reuse the one warm server.
#[derive(Clone, PartialEq, Eq, Hash, Debug)]
struct PoolKey {
    /// Workspace root the server was initialized at.
    root: PathBuf,
    /// LSP `languageId` (from [`language_id_for_path`]).
    language: String,
}

/// One pooled server plus its bookkeeping. `client` is `Mutex<Option<Client>>`
/// so concurrent requests to the same key SERIALIZE onto the single connection
/// (a [`Client`] is not safe for concurrent use) AND the lock doubles as the
/// once-only init guard: spawn+initialize run under it OUTSIDE the pool map
/// lock (`None` until the handshake completes), so a slow handshake blocks
/// neither other keys nor a `readiness` observer. `readiness` is the B2
/// gating signal; `last_used` drives idle + LRU eviction; `leases` COUNTS
/// in-flight requests so a busy server is never evicted out from under one.
struct PooledServer {
    /// The live connection, `None` between reservation and a completed
    /// handshake; the mutex is the single-server serialization + init guard.
    client: Mutex<Option<Client>>,
    /// B2-facing readiness signal (observable as `Starting` during init).
    readiness: Mutex<Readiness>,
    /// Last time a request ran against this server (idle/LRU input).
    last_used: Mutex<Instant>,
    /// Count of in-flight requests holding this server. A COUNTER, not a bool,
    /// and incremented UNDER the map lock at acquire time (MIN-4/DL-63 #4): a
    /// bool set post-acquire left a window where a just-returned `Ready` cell
    /// was still evictable, and — worse — a same-key handoff (T1 drop clearing
    /// T2's lease) stomped a live lease to `false`, un-pinning a busy server.
    /// A per-request increment/decrement pair keeps concurrent leases on one
    /// key independent; `> 0` == leased == never LRU/idle-evicted.
    leases: Mutex<u32>,
}

impl PooledServer {
    /// A fresh reservation: no client yet, `Starting`, unleased (0 in-flight).
    fn reserved() -> PooledServer {
        PooledServer {
            client: Mutex::new(None),
            readiness: Mutex::new(Readiness::Starting),
            last_used: Mutex::new(Instant::now()),
            leases: Mutex::new(0),
        }
    }
}

/// Whether a pooled cell may be evicted RIGHT NOW: NO in-flight lease (`leases
/// == 0` — no request would be stranded) AND fully `Ready` (a `Starting`
/// reservation is mid-handshake — evicting it strands the spawn and
/// double-spawns the key; a `Shutdown` cell is already terminal). Shared by
/// [`evict_lru`] and [`LspPool::evict_idle`] so the exemption set stays
/// identical (MIN-4/DL-63 #4).
fn evictable(s: &PooledServer) -> bool {
    *lock(&s.leases) == 0 && *lock(&s.readiness) == Readiness::Ready
}

/// RAII release for ONE lease previously taken under the map lock (in
/// [`LspPool::acquire`]). Drop decrements the lease count and stamps last-used,
/// so a panic unwinding out of a request closure cannot leak a lease and pin
/// the entry unevictable forever (MIN-4). The INCREMENT is deliberately NOT
/// here — it happens under the map lock at acquire time (DL-63 #4) to close the
/// acquire→guard window; this guard owns only the paired decrement.
struct LeaseGuard(Arc<PooledServer>);

impl Drop for LeaseGuard {
    fn drop(&mut self) {
        *lock(&self.0.last_used) = Instant::now();
        let mut n = lock(&self.0.leases);
        // Fail LOUD in debug on a double-release (DL-64 #5): every increment
        // (under the map lock in `acquire`) is paired with exactly ONE decrement,
        // so reaching 0 here means a leak/double-release bug — assert rather than
        // silently `saturating_sub` past it. Release builds trust the invariant.
        debug_assert!(*n > 0, "lease double-release: decrement at zero");
        *n -= 1;
    }
}

/// A persistent language-server pool keyed by (root, language): it replaces
/// the old spawn-per-call model, keeping servers warm across requests while
/// guaranteeing every spawned child is reaped on drop/shutdown (no orphans),
/// bounding concurrently-live servers, and evicting idle ones. Requests run
/// through [`LspPool::with_client`] / [`LspPool::with_client_for_file`] under
/// the per-server lock. `Send`+`Sync` (the spawn factory is `Send`+`Sync`,
/// every field is a `Mutex`), so a pool is shareable across threads — the
/// substrate a future persistent MCP/GDD-IDE session drives.
pub struct LspPool {
    /// Spawns one fresh (un-initialized) server connection. The production
    /// factory is `Client::new_stdio(command)`; tests inject an in-memory
    /// transport. Boxed `Fn` so the pool stays a concrete type.
    spawn: Box<dyn Fn() -> Result<Client, LspError> + Send + Sync>,
    /// Idle window for [`LspPool::evict_idle`].
    idle_ttl: Duration,
    /// Hard cap on concurrently-live servers (>= 1). At cap a new key evicts LRU
    /// EVICTABLE (idle, `Ready`) servers in a LOOP until strictly under the cap
    /// BEFORE inserting (DL-63 #1) — so a pool that once overshot really shrinks
    /// back on the next new-key acquire (the prior evict-one-insert-one was
    /// net-zero and pinned the pool at the overshoot). When EVERY pooled server
    /// is leased/handshaking the loop finds no victim and the pool transiently
    /// overshoots the cap by this one reservation; that overshoot is NOT
    /// reclaimed the instant a lease frees — it shrinks at the NEXT eviction
    /// pass that finds a free victim (a subsequent new-key acquire once a lease
    /// freed, or [`LspPool::evict_idle`] after `idle_ttl`). See [`evict_lru`].
    max_servers: usize,
    /// The warm servers, keyed by identity.
    servers: Mutex<HashMap<PoolKey, Arc<PooledServer>>>,
    /// Set by [`LspPool::shutdown`]: terminal. Once closed, `acquire` returns
    /// [`LspError::PoolShutdown`] instead of silently respawning.
    closed: AtomicBool,
}

impl LspPool {
    /// Production pool: servers spawned via [`Client::new_stdio`] with
    /// `command`, default idle TTL and server cap.
    pub fn new(command: Vec<String>) -> LspPool {
        LspPool::with_config(command, DEFAULT_POOL_IDLE_TTL, DEFAULT_POOL_MAX_SERVERS)
    }

    /// Production pool with an explicit idle window and server cap; every
    /// server takes [`ClientConfig::default`].
    pub fn with_config(command: Vec<String>, idle_ttl: Duration, max_servers: usize) -> LspPool {
        LspPool::with_client_config(command, idle_ttl, max_servers, ClientConfig::default())
    }

    /// Production pool whose every server runs under `client` from spawn on.
    /// The pool initializes a server immediately after spawning it, so this is
    /// the only way a pooled server's handshake honours a declared
    /// `initialize_timeout` or carries declared `initialization_options`; the
    /// same bounds govern its requests and its close on eviction or shutdown.
    pub fn with_client_config(
        command: Vec<String>,
        idle_ttl: Duration,
        max_servers: usize,
        client: ClientConfig,
    ) -> LspPool {
        let spawn = move || {
            let mut c = Client::new_stdio(&command)?;
            c.configure(client.clone())?;
            Ok(c)
        };
        LspPool::from_spawn(Box::new(spawn), idle_ttl, max_servers)
    }

    /// Pool with a caller-owned client factory, invoked before initialization.
    /// Configure each client's bounds and optional request trace in the factory
    /// so the handshake uses them too. Return an uninitialized client; the pool
    /// owns its initialization and close. The factory can run again after eviction
    /// or a fatal transport failure, so each invocation must create a fresh client.
    /// The cap is floored at 1 so the pool can hold the server it just spawned.
    pub fn from_spawn(
        spawn: Box<dyn Fn() -> Result<Client, LspError> + Send + Sync>,
        idle_ttl: Duration,
        max_servers: usize,
    ) -> LspPool {
        LspPool {
            spawn,
            idle_ttl,
            max_servers: max_servers.max(1),
            servers: Mutex::new(HashMap::new()),
            closed: AtomicBool::new(false),
        }
    }

    /// Acquires (or spawns+initializes, once) the server for (`root`,
    /// `language`) and runs `f` against it under the per-server lock, so
    /// concurrent callers on the same key serialize onto ONE server. The
    /// spawn+initialize happens OUTSIDE the map lock (only the reservation is
    /// under it), so a key is spawned at most once under a stampede without
    /// blocking other keys.
    ///
    /// Self-healing: if `f` fails with a fatal transport error (the pooled
    /// connection died — e.g. the server was killed), the dead entry is
    /// invalidated and `f` is retried ONCE against a freshly respawned server.
    /// This restores the old spawn-per-call resilience — a dead server never
    /// poisons the key for the pool's lifetime — hence `f: Fn` (may run
    /// twice). `rename`/`diagnostics` are idempotent, so a retry is safe.
    pub fn with_client<T>(
        &self,
        root: &Path,
        language: &str,
        f: impl Fn(&mut Client) -> Result<T, LspError>,
    ) -> Result<T, LspError> {
        let key = PoolKey {
            root: root.to_path_buf(),
            language: language.to_string(),
        };
        // Bounded self-healing (DL-63 #6). Two transient faults each cost one
        // respawn+retry: a live-pool cell invalidation (a concurrent evict
        // marked this reservation `Shutdown` — [`LspError::CellInvalidated`],
        // an INTERNAL retry signal) and a fatal transport error (the pooled
        // connection died). `MAX_ATTEMPTS = 2` heals a single concurrent
        // invalidation/death, bounded so a pathological storm cannot loop.
        // `CellInvalidated` NEVER escapes on the happy path: it retries. On
        // exhaustion the surfaced error is HONEST (DL-64 #4): `PoolShutdown` ONLY
        // when the pool actually closed under us; on a still-LIVE pool the
        // UNDERLYING fatal transport error that drove the invalidation (remembered
        // in `last_fatal`), else the retry signal itself — never a lying
        // `PoolShutdown` on a live pool. A fatal transport error on the LAST
        // attempt surfaces AS itself.
        const MAX_ATTEMPTS: u32 = 2;
        let mut last_fatal: Option<LspError> = None;
        for attempt in 1..=MAX_ATTEMPTS {
            let (result, server) = match self.run_once(&key, &f) {
                Ok(rs) => rs,
                Err(LspError::CellInvalidated) => {
                    // A live-pool evict race. Terminal ONLY if the pool closed;
                    // otherwise retry against a fresh reservation.
                    if self.closed.load(Ordering::Acquire) {
                        return Err(LspError::PoolShutdown);
                    }
                    if attempt == MAX_ATTEMPTS {
                        // Retries spent on a LIVE pool: surface the underlying
                        // fatal error if the invalidation was death-driven, else
                        // the honest retry signal — never a false `PoolShutdown`.
                        return Err(last_fatal.take().unwrap_or(LspError::CellInvalidated));
                    }
                    continue;
                }
                // A typed spawn/handshake error (incl. terminal `PoolShutdown`)
                // is authoritative — never retried, never masked.
                Err(e) => return Err(e),
            };
            match result {
                Err(e) if is_fatal_transport(&e) => {
                    // Dead connection: invalidate so no later caller reuses it.
                    self.remove_cell(&key, &server);
                    if attempt == MAX_ATTEMPTS {
                        // Retries spent: surface the fatal transport error.
                        return Err(e);
                    }
                    // Remember it: a following-attempt `CellInvalidated` exhaustion
                    // then surfaces THIS real cause instead of a bare signal.
                    last_fatal = Some(e);
                    drop(server);
                    // else loop: respawn + retry once.
                }
                other => return other,
            }
        }
        // Every `attempt == MAX_ATTEMPTS` arm above returns; unreachable.
        unreachable!("with_client retry loop returns on the final attempt")
    }

    /// [`LspPool::with_client`] with the key derived from a file the way the
    /// old spawn-per-call paths did: root = the file's parent (or "."),
    /// language = [`language_id_for_path`]. The single migration entrypoint
    /// for `rename` and `diagnostics`.
    pub fn with_client_for_file<T>(
        &self,
        file: &Path,
        f: impl Fn(&mut Client) -> Result<T, LspError>,
    ) -> Result<T, LspError> {
        let root = file
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from("."));
        let language = language_id_for_path(&file.to_string_lossy()).to_string();
        self.with_client(&root, &language, f)
    }

    /// One acquire+run pass: acquires the (initialized) server — ALREADY leased
    /// (the lease was taken under the map lock inside [`LspPool::acquire`], so
    /// there is no evictable window between selecting the cell and pinning it) —
    /// runs `f`, stamps last-used, and releases the lease. Returns `f`'s result
    /// plus the server Arc so the caller can invalidate it on a fatal transport
    /// error.
    fn run_once<T>(
        &self,
        key: &PoolKey,
        f: &impl Fn(&mut Client) -> Result<T, LspError>,
    ) -> Result<(Result<T, LspError>, Arc<PooledServer>), LspError> {
        let server = self.acquire(key)?;
        // RAII release for the lease `acquire` already took under the map lock:
        // the guard decrements it (and stamps last-used) on drop — including an
        // UNWINDING PANIC out of `f`, which must never leak a lease and pin the
        // entry unevictable forever (MIN-4). `f`'s panic still propagates.
        let guard = LeaseGuard(Arc::clone(&server));
        let result = {
            let mut slot = lock(&server.client);
            let client = slot
                .as_mut()
                .expect("acquire guarantees an initialized client");
            f(client)
        };
        drop(guard);
        Ok((result, server))
    }

    /// The B2 readiness signal for a key, or `None` when no server is pooled
    /// for it yet.
    pub fn readiness(&self, root: &Path, language: &str) -> Option<Readiness> {
        let key = PoolKey {
            root: root.to_path_buf(),
            language: language.to_string(),
        };
        lock(&self.servers).get(&key).map(|s| *lock(&s.readiness))
    }

    /// Number of warm servers currently pooled.
    pub fn len(&self) -> usize {
        lock(&self.servers).len()
    }

    /// Whether the pool holds no warm servers.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Explicit maintenance entrypoint (NOT auto-scheduled — the pool runs no
    /// background reaper; a future B2/GDD session loop drives it, and `Drop`
    /// reaps everything regardless): closes and removes every server idle for
    /// at least `idle_ttl`, returning how many were evicted. In-flight (leased)
    /// servers are skipped — never torn down under an active request.
    pub fn evict_idle(&self) -> usize {
        let now = Instant::now();
        // Drain the stale entries UNDER the map lock, then release it before
        // closing: `close_server` blocks up to `shutdown_timeout + exit_deadline`
        // (shutdown RPC + child reap)
        // and holding the global map lock across it stalled every other key's
        // acquire (MIN-3).
        let drained: Vec<Arc<PooledServer>> = {
            let mut map = lock(&self.servers);
            let stale: Vec<PoolKey> = map
                .iter()
                .filter(|(_, s)| {
                    evictable(s) && now.duration_since(*lock(&s.last_used)) >= self.idle_ttl
                })
                .map(|(k, _)| k.clone())
                .collect();
            let mut out = Vec::with_capacity(stale.len());
            for k in &stale {
                if let Some(s) = map.remove(k) {
                    *lock(&s.readiness) = Readiness::Shutdown;
                    out.push(s);
                }
            }
            out
        };
        let n = drained.len();
        for s in drained {
            close_server(s);
        }
        n
    }

    /// Orderly teardown: mark the pool closed (terminal — `acquire` then
    /// returns [`LspError::PoolShutdown`] rather than silently respawning) and
    /// close+remove every pooled server. Called by `Drop`; also an explicit
    /// shutdown API.
    ///
    /// In-flight handshake (DL-63 #5): a reservation whose spawn+initialize is
    /// still running when shutdown drains the map keeps its own client `Arc`, so
    /// `close_server` here no-ops on it (not the last ref); [`ensure_ready`]
    /// then observes the `closed` flag it set, closes its freshly-spawned client
    /// itself, and surfaces `PoolShutdown` — never installing a live server into
    /// the now-terminal pool.
    pub fn shutdown(&self) {
        self.closed.store(true, Ordering::Release);
        // Drain under the lock, close AFTER releasing it (MIN-3): a
        // per-server teardown (up to `shutdown_timeout + exit_deadline`) must not hold the global map lock and stall a
        // concurrent `readiness`/`acquire`.
        let drained: Vec<Arc<PooledServer>> = {
            let mut map = lock(&self.servers);
            map.drain()
                .map(|(_, s)| {
                    *lock(&s.readiness) = Readiness::Shutdown;
                    s
                })
                .collect()
        };
        for s in drained {
            close_server(s);
        }
    }

    /// Acquires the initialized server for `key`, reserving+spawning one when
    /// absent, and LEASES it (increment under the map lock) before returning so
    /// there is no evictable window between selecting the cell and pinning it
    /// (DL-63 #4). Phase 1 (map lock): find-or-reserve the cell (a `Starting`
    /// placeholder) and take the lease, evicting LRU idle servers to make room
    /// at cap. Phase 2 (per-cell lock, map lock RELEASED): spawn+initialize
    /// exactly once — so a slow handshake blocks neither other keys nor a
    /// `readiness` observer, and a concurrent stampede on one key still spawns a
    /// single server. A failed handshake releases the lease and removes the
    /// poisoned reservation so the cap is not consumed. The caller
    /// ([`LspPool::run_once`]) owns the paired lease RELEASE via [`LeaseGuard`].
    fn acquire(&self, key: &PoolKey) -> Result<Arc<PooledServer>, LspError> {
        if self.closed.load(Ordering::Acquire) {
            return Err(LspError::PoolShutdown);
        }
        let (cell, evicted) = {
            let mut map = lock(&self.servers);
            // Re-check under the lock: shutdown may have raced in.
            if self.closed.load(Ordering::Acquire) {
                return Err(LspError::PoolShutdown);
            }
            let (cell, evicted) = if let Some(s) = map.get(key) {
                (Arc::clone(s), Vec::new())
            } else {
                // At cap, evict evictable servers in a LOOP until strictly under
                // the cap BEFORE inserting (DL-63 #1). The prior evict-ONE
                // -insert-one was net-zero: once the pool overshot to N it stayed
                // at N forever (each new-key acquire evicted 1 and added 1). When
                // EVERY server is leased there is no victim and the loop stops,
                // so a fully-busy pool still transiently overshoots by this one
                // reservation — reclaimed at the NEXT acquire once a lease frees.
                let mut evicted = Vec::new();
                while map.len() >= self.max_servers {
                    match evict_lru(&mut map) {
                        Some(victim) => evicted.push(victim),
                        None => break, // all leased/handshaking → transient overshoot
                    }
                }
                let s = Arc::new(PooledServer::reserved());
                map.insert(key.clone(), Arc::clone(&s));
                (s, evicted)
            };
            // Take the lease WHILE still holding the map lock: a concurrent
            // `evict_lru` in another acquire now sees `leases > 0` and skips it.
            *lock(&cell.leases) += 1;
            (cell, evicted)
        };
        // Close LRU victims AFTER releasing the map lock (MIN-3): each teardown
        // must not block every other key spawning here.
        //
        // RECLAIM-LATENCY (DL-64 #6, honest note): the close is SERIAL, so a
        // loop-evict of several victims charges the sum of their teardowns to
        // THIS acquire — up to `shutdown_timeout + exit_deadline` per
        // UNRESPONSIVE victim (`close_server` waits
        // out the shutdown RPC + child reap). Acceptable for the MVP (eviction is
        // rare and off the warm-hit path); deferring the teardown to a background
        // reaper + surfacing reclaim latency is B2 observability work.
        for victim in evicted {
            close_server(victim);
        }
        if let Err(e) = self.ensure_ready(&cell, key) {
            // Release the lease we took, then invalidate the poisoned/terminal
            // reservation so the cap is not consumed by a dead cell.
            {
                let mut n = lock(&cell.leases);
                // Paired with the increment above under the map lock; fail LOUD
                // in debug on an unbalanced release (DL-64 #5).
                debug_assert!(*n > 0, "lease double-release: decrement at zero");
                *n -= 1;
            }
            self.remove_cell(key, &cell);
            return Err(e);
        }
        Ok(cell)
    }

    /// Spawns+initializes `cell`'s connection exactly once, under the per-cell
    /// client lock (map lock already released). A concurrent caller holding
    /// the same `Arc` blocks here until the first finishes, then observes
    /// `Ready` and reuses the connection. A `Shutdown` cell is refused.
    ///
    /// Post-handshake shutdown re-check (DL-63 #5): the handshake can be slow,
    /// and [`LspPool::shutdown`] may flip the pool terminal WHILE it runs. If it
    /// did, installing the freshly-spawned client would resurrect a live server
    /// into a closed pool AND overwrite readiness to `Ready` on a cell shutdown
    /// already drained from the map. So the pool's `closed` flag is re-checked
    /// under the cell lock before install: on a race, the new client is closed
    /// and `PoolShutdown` surfaced instead.
    fn ensure_ready(&self, cell: &Arc<PooledServer>, key: &PoolKey) -> Result<(), LspError> {
        let mut slot = lock(&cell.client);
        match *lock(&cell.readiness) {
            Readiness::Ready => return Ok(()),
            // A `Shutdown` cell here means a concurrent evict/remove invalidated
            // THIS reservation while the pool is live (NOT a pool shutdown):
            // signal a retryable cell-invalidation so `with_client` respawns,
            // never a spurious terminal `PoolShutdown` on a live pool (MIN-2).
            Readiness::Shutdown => return Err(LspError::CellInvalidated),
            Readiness::Starting => {}
        }
        let mut client = (self.spawn)()?;
        client.initialize(&file_uri(&key.root.to_string_lossy()).to_string())?;
        // Install UNDER the map lock, re-checking `closed` AND cell membership
        // together (DL-64 #3): the handshake is slow, and between the old bare
        // `closed`-load and the install a concurrent `shutdown` (drains the map,
        // sets `closed`) OR an evict/`remove_cell` (unmaps this very Arc) could
        // land — stranding a live client on a terminal-or-orphaned cell that a
        // request then runs against. Serializing the checks with the install on
        // the one lock `shutdown`/evict must also take closes the window:
        //   - pool closed  → close the fresh client, surface `PoolShutdown`;
        //   - cell unmapped (a concurrent evict replaced/removed it while live)
        //                   → orderly-close the fresh client, surface the
        //                     retryable `CellInvalidated` so `with_client`
        //                     respawns — never a spurious terminal `PoolShutdown`.
        {
            let map = lock(&self.servers);
            if self.closed.load(Ordering::Acquire) {
                drop(map);
                let _ = client.close();
                return Err(LspError::PoolShutdown);
            }
            match map.get(key) {
                Some(existing) if Arc::ptr_eq(existing, cell) => {}
                _ => {
                    drop(map);
                    let _ = client.close();
                    return Err(LspError::CellInvalidated);
                }
            }
            *slot = Some(client);
            *lock(&cell.readiness) = Readiness::Ready;
        }
        Ok(())
    }

    /// Invalidates `cell` for `key`: marks it `Shutdown` and removes it from
    /// the map, but ONLY when it is still the mapped Arc (a concurrent respawn
    /// may have replaced it — never evict the fresh one). Used on a fatal
    /// transport error and on a failed handshake; the next acquire respawns.
    fn remove_cell(&self, key: &PoolKey, cell: &Arc<PooledServer>) {
        let removed = {
            let mut map = lock(&self.servers);
            match map.get(key) {
                Some(existing) if Arc::ptr_eq(existing, cell) => {
                    *lock(&cell.readiness) = Readiness::Shutdown;
                    map.remove(key)
                }
                _ => None,
            }
        };
        if let Some(s) = removed {
            close_server(s);
        }
    }
}

impl Drop for LspPool {
    /// Reap every warm server so no language-server child outlives the pool.
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// Removes the least-recently-used EVICTABLE server from `map` (marking it
/// `Shutdown`) and returns the drained `Arc` for the caller to close OUTSIDE
/// the map lock (MIN-3) — never closes under the lock itself. Leased
/// (`leases > 0`) and non-`Ready` (`Starting` mid-handshake / `Shutdown`) cells
/// are exempt via [`evictable`]: evicting one strands its connection/handshake
/// and double-spawns the key.
///
/// Called in a LOOP by [`LspPool::acquire`] at cap (DL-63 #1), draining victims
/// until the map is under the cap. When every server is exempt there is no
/// victim (`None`) and the caller's new reservation transiently overshoots the
/// cap; that overshoot shrinks at a LATER eviction pass that finds a free
/// victim: a subsequent new-key acquire once a lease freed, or
/// [`LspPool::evict_idle`] once a server has been idle `idle_ttl`. A no-op
/// (`None`) on an empty map or an all-exempt map.
fn evict_lru(map: &mut HashMap<PoolKey, Arc<PooledServer>>) -> Option<Arc<PooledServer>> {
    let victim = map
        .iter()
        .filter(|(_, s)| evictable(s))
        .min_by_key(|(_, s)| *lock(&s.last_used))
        .map(|(k, _)| k.clone())?;
    let s = map.remove(&victim)?;
    *lock(&s.readiness) = Readiness::Shutdown;
    Some(s)
}

/// Closes the server behind `server` when this is its last reference (an
/// in-flight request holding another Arc reaps it via `Client`'s Drop
/// backstop on return). A never-initialized reservation (`None` client) has
/// nothing to close. Best-effort: a shutdown error is swallowed — the OS
/// child is still killed+reaped by [`Client::close`]/Drop, which is the
/// no-orphan guarantee that matters.
fn close_server(server: Arc<PooledServer>) {
    if let Some(inner) = Arc::into_inner(server)
        && let Some(mut client) = inner
            .client
            .into_inner()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    {
        let _ = client.close();
    }
}

/// Locks a mutex, recovering the guard from a poisoned lock — a panicked
/// sibling thread must not cascade panics through the client.
fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// The connection's read loop: parses Content-Length frames and routes each
/// message. Responses are matched to pending requests by id;
/// `textDocument/publishDiagnostics` notifications are stored per document
/// in the shared [`StatusWatch`] and then forwarded into the
/// bounded diagnostics queue with `try_send` so a full buffer DROPS the
/// message and never blocks the loop; other server→client requests are
/// answered with method-not-found; malformed messages are skipped. On
/// connection loss every pending call is failed with `Closed` AND the shared
/// `dead` flag is set so a LATER request (issued when the pending map is empty,
/// so nothing would disconnect its channel) fails fast in `call`/`diagnostics`
/// instead of blocking the full deadline against a corpse.
// Each argument is a separate handle the client shares with this thread; a
// bundling struct would only be unpacked again on the first line.
#[allow(clippy::too_many_arguments)]
fn read_loop(
    reader: Box<dyn Read + Send>,
    writer: Arc<Mutex<Box<dyn Write + Send>>>,
    pending: PendingMap,
    diags: SyncSender<DiagMsg>,
    diag_publishes: Arc<AtomicUsize>,
    dead: Arc<AtomicBool>,
    barrier_arm: Arc<AtomicU64>,
    status: Arc<Mutex<StatusWatch>>,
    trace: SharedTrace,
) {
    let mut r = BufReader::new(reader);
    // Run until EOF or a transport error: the connection is gone.
    while let Ok(Some(body)) = read_frame(&mut r) {
        let Ok(msg) = serde_json::from_slice::<Value>(&body) else {
            continue; // Malformed body: skip, never stall the loop.
        };
        let Some(obj) = msg.as_object() else { continue };

        if let Some(method) = obj.get("method").and_then(Value::as_str) {
            if method == PUBLISH_DIAGNOSTICS_METHOD {
                if let Some(params) = obj.get("params") {
                    // Kept before it is offered to a waiting `diagnostics`
                    // call: that queue drops on overflow and is read by one
                    // call for one document, while the store answers for
                    // every document at any time.
                    let mut watch = lock(&status);
                    watch.observe(method, Some(params));
                    watch.publish(params);
                }
                if let Some(params) = obj.get("params")
                    && let Ok(p) =
                        serde_json::from_value::<lt::PublishDiagnosticsParams>(params.clone())
                {
                    // Forward the whole params (uri + version + diagnostics) so
                    // the consumer can match the requested file. Publishes are
                    // capped at DIAG_BUFFER (separate from the reserved barrier
                    // slot): at the cap, DROP the newest rather than block OR
                    // steal the marker's capacity. Increment only on a real send
                    // so the count mirrors the channel (see `diag_publishes`).
                    if diag_publishes.load(Ordering::Relaxed) < DIAG_BUFFER
                        && diags.try_send(DiagMsg::Publish(p)).is_ok()
                    {
                        diag_publishes.fetch_add(1, Ordering::Relaxed);
                    }
                }
                continue;
            }
            // A server→client REQUEST (has an id) gets method-not-found; a
            // notification is dropped unless a declared `ReadyFailure` or
            // `ReadySignal` watches it.
            if let Some(id) = obj.get("id") {
                let resp = json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "error": {"code": -32601, "message": format!("method not found: {method}")},
                });
                let _ = write_frame(lock(&writer).as_mut(), &resp);
            } else {
                lock(&status).observe(method, obj.get("params"));
                let event = lock(&trace).status(method, obj.get("params"));
                emit_trace(event);
            }
            continue;
        }

        // A response: route to the waiting call by id, and — if it answers the
        // armed diagnostics barrier — stamp an in-band `DiagMsg::Barrier` marker
        // at this exact FIFO point (DL-64 #1). `try_send` never blocks the read
        // loop, and the RESERVED slot (channel sized DIAG_BUFFER + 1, publishes
        // capped at DIAG_BUFFER) guarantees room for the single outstanding
        // marker even under a publish flood (DL-65 item 2) — no false
        // `DiagnosticsTimeout` on a healthy warm server. The `arm != 0` guard
        // avoids matching the never-issued request id 0.
        if let Some(id) = obj.get("id").and_then(Value::as_u64) {
            let event = lock(&trace).end(id, RequestTraceHop::Reply);
            emit_trace(event);
            let arm = barrier_arm.load(Ordering::Acquire);
            if arm != 0 && arm == id {
                let _ = diags.try_send(DiagMsg::Barrier(id));
            }
            // Bind before matching: a guard held across the `if let` body would
            // keep the map locked while the waiter is woken.
            let waiter = lock(&pending).remove(&id);
            if let Some(tx) = waiter {
                let outcome = match obj.get("error") {
                    Some(e) if !e.is_null() => RpcOutcome::Err {
                        code: e.get("code").and_then(Value::as_i64),
                        message: e
                            .get("message")
                            .and_then(Value::as_str)
                            .map(str::to_string)
                            .unwrap_or_else(|| e.to_string()),
                    },
                    _ => RpcOutcome::Ok(obj.get("result").cloned().unwrap_or(Value::Null)),
                };
                // Stamped here, not by the waiter: a status the server sends
                // after this response must not be read as preceding it.
                let stamp = lock(&status).stamp();
                // A waiter that gave up has dropped its receiver; nothing to tell.
                let _ = tx.send((id, outcome, stamp));
            }
        }
    }
    // Connection gone: mark the reader dead BEFORE failing waiters, so a
    // request racing in right now observes the flag rather than writing into a
    // corpse. `Release` pairs with the `Acquire` loads in `call`/`diagnostics`.
    dead.store(true, Ordering::Release);
    let discarded = lock(&trace).clear();
    let stamp = lock(&status).stamp();
    // A broken or slow sink must not delay failure delivery to callers.
    for (id, tx) in lock(&pending).drain() {
        let _ = tx.send((id, RpcOutcome::Closed, stamp));
    }
    for event in discarded {
        emit_trace(Some(event));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::edit::splice_edits;
    use std::collections::HashSet;
    use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};

    // ---- byte_offset (Go convert_test.go TestByteOffset) ----

    #[test]
    fn byte_offset_table() {
        let cases: &[(&str, &str, u32, u32, usize)] = &[
            // ASCII, single line.
            ("ascii start", "hello", 0, 0, 0),
            ("ascii mid", "hello", 0, 3, 3),
            ("ascii end", "hello", 0, 5, 5),
            // Multi-byte UTF-8: "é" is 2 bytes, 1 UTF-16 unit.
            ("utf8 before accent", "café", 0, 3, 3),
            ("utf8 after accent", "café", 0, 4, 5),
            ("utf8 accent first", "é=2", 0, 1, 2),
            // Astral rune: "𝛂" U+1D6C2 is 4 UTF-8 bytes, 2 UTF-16 units.
            ("astral past pair", "𝛂x", 0, 2, 4),
            // A budget of 1 unit cannot split the surrogate pair: the walk
            // advances the whole rune, clamping forward to byte 4.
            ("astral inside pair clamps forward", "𝛂x", 0, 1, 4),
            ("emoji past pair", "😀!", 0, 2, 4),
            // Multi-line.
            ("line 1 start", "ab\ncd\nef", 1, 0, 3),
            ("line 1 mid", "ab\ncd\nef", 1, 1, 4),
            ("line 2 start", "ab\ncd\nef", 2, 0, 6),
            ("line 2 end", "ab\ncd\nef", 2, 2, 8),
            ("multibyte on line 1", "x\né!", 1, 1, 4),
            // Clamping.
            ("char past line end mid-file", "ab\ncd", 0, 99, 2),
            ("char past line end last line", "ab\ncd", 1, 99, 5),
            ("line past EOF", "ab\ncd", 9, 0, 5),
            ("line just past EOF no trailing nl", "ab", 1, 0, 2),
            ("empty trailing line", "ab\n", 1, 0, 3),
            // Edge: empty src.
            ("empty src zero pos", "", 0, 0, 0),
            ("empty src line past", "", 3, 0, 0),
        ];
        for &(name, src, line, ch, want) in cases {
            let got = byte_offset(src.as_bytes(), line, ch)
                .unwrap_or_else(|e| panic!("{name}: unexpected error {e}"));
            assert_eq!(got, want, "{name}: byte_offset({src:?}, {line}, {ch})");
        }
    }

    #[test]
    fn byte_offset_malformed_utf8() {
        // 0xFF is never a valid UTF-8 lead byte: walking onto it on the
        // target line must be rejected rather than silently mis-counted.
        let src = [b'a', 0xFF, b'b'];
        assert!(matches!(
            byte_offset(&src, 0, 2),
            Err(LspError::MalformedUtf8(1))
        ));
        // A position that stops before the bad byte is fine.
        assert_eq!(byte_offset(&src, 0, 1).unwrap(), 1);
    }

    // ---- edge cases (Go edge_test.go) ----

    #[test]
    fn byte_offset_crlf() {
        // "ab\r\ncd" — the '\r' is ordinary one-unit one-byte content; only
        // the '\n' terminates the line.
        let src = b"ab\r\ncd";
        for &(name, line, ch, want) in &[
            ("before cr", 0u32, 2u32, 2usize),
            ("cr counts as one unit", 0, 3, 3),
            // Past the content clamps to the terminating '\n' (byte 3).
            ("past content clamps to nl", 0, 99, 3),
            ("next line start", 1, 0, 4),
            ("next line mid", 1, 1, 5),
        ] {
            assert_eq!(byte_offset(src, line, ch).unwrap(), want, "{name}");
        }
    }

    #[test]
    fn byte_offset_leading_bom() {
        // A leading UTF-8 BOM (EF BB BF, U+FEFF) is one UTF-16 code unit
        // occupying three bytes.
        let mut src = vec![0xEF, 0xBB, 0xBF];
        src.extend_from_slice(b"xy");
        assert_eq!(src.len(), 5, "fixture sanity");
        for &(name, ch, want) in &[
            ("at bom", 0u32, 0usize),
            ("after bom (one unit, three bytes)", 1, 3),
            ("after x", 2, 4),
            ("after y", 3, 5),
        ] {
            assert_eq!(byte_offset(&src, 0, ch).unwrap(), want, "{name}");
        }
    }

    #[test]
    fn byte_offset_astral_boundary() {
        // "😀😁" — each emoji is 4 bytes / 2 units; the only rune boundaries
        // are at char 0, 2, and 4. Char 2 lands exactly on the seam.
        let src = "😀😁".as_bytes();
        assert_eq!(src.len(), 8, "fixture sanity");
        assert_eq!(byte_offset(src, 0, 0).unwrap(), 0);
        assert_eq!(byte_offset(src, 0, 2).unwrap(), 4);
        assert_eq!(byte_offset(src, 0, 4).unwrap(), 8);
    }

    // ---- workspace_edit_to_file_edits (Go convert_test.go) ----

    fn range(sl: u32, sc: u32, el: u32, ec: u32) -> lt::Range {
        lt::Range {
            start: lt::Position {
                line: sl,
                character: sc,
            },
            end: lt::Position {
                line: el,
                character: ec,
            },
        }
    }

    fn text_edit(sl: u32, sc: u32, el: u32, ec: u32, new_text: &str) -> lt::TextEdit {
        lt::TextEdit {
            range: range(sl, sc, el, ec),
            new_text: new_text.to_string(),
        }
    }

    fn doc_edit(uri: &lt::Uri, edits: Vec<lt::TextEdit>) -> lt::TextDocumentEdit {
        lt::TextDocumentEdit {
            text_document: lt::OptionalVersionedTextDocumentIdentifier {
                uri: uri.clone(),
                version: None,
            },
            edits: edits.into_iter().map(lt::OneOf::Left).collect(),
        }
    }

    /// Deterministic order for comparing flattened edits regardless of the
    /// changes map's iteration order.
    fn sort_edits(edits: &mut [FileEdit]) {
        edits.sort_by(|a, b| {
            (&a.path, a.start_byte, &a.new_text).cmp(&(&b.path, b.start_byte, &b.new_text))
        });
    }

    fn fixture_read(path: &str) -> io::Result<Vec<u8>> {
        match path {
            // "func café()" — é is 2 bytes (8–9), so char 9 is past it.
            "/tmp/foo.go" => Ok(b"func caf\xc3\xa9()\n".to_vec()),
            // "x := 𝛂" — 𝛂 is bytes 5..9, chars 5..7.
            "/tmp/bar.go" => Ok("x := 𝛂\n".as_bytes().to_vec()),
            _ => Err(io::Error::new(io::ErrorKind::NotFound, "not found")),
        }
    }

    fn edit(path: &str, start: usize, end: usize, new_text: &str) -> FileEdit {
        FileEdit {
            path: path.to_string(),
            start_byte: start,
            end_byte: end,
            new_text: new_text.to_string(),
        }
    }

    #[test]
    fn workspace_edit_changes_map_single_file_multiple_edits() {
        let foo = file_uri("/tmp/foo.go");
        let we = lt::WorkspaceEdit {
            changes: Some(HashMap::from([(
                foo,
                vec![text_edit(0, 0, 0, 4, "FUNC"), text_edit(0, 5, 0, 9, "cafe")],
            )])),
            ..Default::default()
        };
        let mut got = workspace_edit_to_file_edits(&we, fixture_read).unwrap();
        sort_edits(&mut got);
        assert_eq!(
            got,
            vec![
                edit("/tmp/foo.go", 0, 4, "FUNC"),
                // char 5..9 spans "café" → bytes 5..10.
                edit("/tmp/foo.go", 5, 10, "cafe"),
            ]
        );
    }

    #[test]
    fn workspace_edit_multiple_files_in_changes() {
        let we = lt::WorkspaceEdit {
            changes: Some(HashMap::from([
                (file_uri("/tmp/foo.go"), vec![text_edit(0, 0, 0, 4, "F")]),
                (file_uri("/tmp/bar.go"), vec![text_edit(0, 0, 0, 1, "y")]),
            ])),
            ..Default::default()
        };
        let mut got = workspace_edit_to_file_edits(&we, fixture_read).unwrap();
        sort_edits(&mut got);
        assert_eq!(
            got,
            vec![
                edit("/tmp/bar.go", 0, 1, "y"),
                edit("/tmp/foo.go", 0, 4, "F")
            ]
        );
    }

    #[test]
    fn workspace_edit_astral_range() {
        let we = lt::WorkspaceEdit {
            changes: Some(HashMap::from([(
                file_uri("/tmp/bar.go"),
                vec![text_edit(0, 5, 0, 7, "Z")],
            )])),
            ..Default::default()
        };
        let got = workspace_edit_to_file_edits(&we, fixture_read).unwrap();
        assert_eq!(got, vec![edit("/tmp/bar.go", 5, 9, "Z")]);
    }

    #[test]
    fn workspace_edit_document_changes_form() {
        let foo = file_uri("/tmp/foo.go");
        let we = lt::WorkspaceEdit {
            document_changes: Some(lt::DocumentChanges::Edits(vec![doc_edit(
                &foo,
                vec![text_edit(0, 5, 0, 9, "cafe")],
            )])),
            ..Default::default()
        };
        let got = workspace_edit_to_file_edits(&we, fixture_read).unwrap();
        assert_eq!(got, vec![edit("/tmp/foo.go", 5, 10, "cafe")]);
    }

    #[test]
    fn workspace_edit_changes_and_document_changes_combined() {
        let bar = file_uri("/tmp/bar.go");
        let we = lt::WorkspaceEdit {
            changes: Some(HashMap::from([(
                file_uri("/tmp/foo.go"),
                vec![text_edit(0, 0, 0, 4, "F")],
            )])),
            document_changes: Some(lt::DocumentChanges::Edits(vec![doc_edit(
                &bar,
                vec![text_edit(0, 0, 0, 1, "y")],
            )])),
            ..Default::default()
        };
        let mut got = workspace_edit_to_file_edits(&we, fixture_read).unwrap();
        sort_edits(&mut got);
        assert_eq!(
            got,
            vec![
                edit("/tmp/bar.go", 0, 1, "y"),
                edit("/tmp/foo.go", 0, 4, "F")
            ]
        );
    }

    #[test]
    fn workspace_edit_read_error_is_wrapped() {
        let we = lt::WorkspaceEdit {
            changes: Some(HashMap::from([(
                file_uri("/tmp/missing.go"),
                vec![text_edit(0, 0, 0, 1, "z")],
            )])),
            ..Default::default()
        };
        let err = workspace_edit_to_file_edits(&we, fixture_read).unwrap_err();
        assert!(matches!(err, LspError::Read { .. }), "got {err}");
    }

    // Go edge_test.go TestWorkspaceEditDualSourceOverlapRejected: the same
    // URI in BOTH changes AND document_changes emits duplicate FileEdits (no
    // dedupe here — that is a downstream apply concern), and the splice layer
    // REJECTS the overlap rather than applying it twice.
    #[test]
    fn workspace_edit_dual_source_overlap_rejected() {
        let uri = file_uri("/tmp/dup.go");
        let src = b"func old() {}\n";
        let read = |path: &str| -> io::Result<Vec<u8>> {
            assert_eq!(path, "/tmp/dup.go", "unexpected read");
            Ok(src.to_vec())
        };
        let edits = vec![text_edit(0, 5, 0, 8, "new")]; // "old"
        let we = lt::WorkspaceEdit {
            changes: Some(HashMap::from([(uri.clone(), edits.clone())])),
            document_changes: Some(lt::DocumentChanges::Edits(vec![doc_edit(&uri, edits)])),
            ..Default::default()
        };
        let got = workspace_edit_to_file_edits(&we, read).unwrap();
        assert_eq!(got.len(), 2, "expected duplicate edits from dual source");
        assert_eq!(got[0], got[1]);
        // The load-bearing guarantee: splice rejects the overlap.
        let err = splice_edits(src, &got).unwrap_err();
        assert!(err.to_string().contains("overlap"), "got {err}");
    }

    // Go edge_test.go TestWorkspaceEditURIDecodesSpecialPath: URI→path
    // decoding round-trips a path with a space and percent-prone characters.
    #[test]
    fn workspace_edit_uri_decodes_special_path() {
        let want_path = "/tmp/my dir/a+b#c.go";
        let uri = file_uri(want_path);
        assert!(
            uri.as_str().contains("%20"),
            "fixture sanity: space percent-encoded in {uri:?}"
        );
        let read_paths = Arc::new(Mutex::new(Vec::<String>::new()));
        let rp = Arc::clone(&read_paths);
        let read = move |path: &str| -> io::Result<Vec<u8>> {
            rp.lock().unwrap().push(path.to_string());
            Ok(b"var x = 1\n".to_vec())
        };
        let we = lt::WorkspaceEdit {
            changes: Some(HashMap::from([(uri, vec![text_edit(0, 4, 0, 5, "y")])])),
            ..Default::default()
        };
        let got = workspace_edit_to_file_edits(&we, read).unwrap();
        assert_eq!(read_paths.lock().unwrap().as_slice(), [want_path]);
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].path, want_path);
    }

    // ---- in-memory duplex transport for client tests ----

    struct PipeWriter {
        tx: Sender<Vec<u8>>,
    }

    impl Write for PipeWriter {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.tx
                .send(buf.to_vec())
                .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "peer gone"))?;
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    struct PipeReader {
        rx: Receiver<Vec<u8>>,
        buf: Vec<u8>,
        pos: usize,
    }

    impl Read for PipeReader {
        fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
            while self.pos >= self.buf.len() {
                match self.rx.recv() {
                    Ok(chunk) => {
                        self.buf = chunk;
                        self.pos = 0;
                    }
                    Err(_) => return Ok(0), // peer gone = EOF
                }
            }
            let n = out.len().min(self.buf.len() - self.pos);
            out[..n].copy_from_slice(&self.buf[self.pos..self.pos + n]);
            self.pos += n;
            Ok(n)
        }
    }

    fn pipe() -> (PipeWriter, PipeReader) {
        let (tx, rx) = mpsc::channel();
        (
            PipeWriter { tx },
            PipeReader {
                rx,
                buf: Vec::new(),
                pos: 0,
            },
        )
    }

    /// Builds an in-memory duplex connection: returns the client's
    /// (reader, writer) and the server's (reader, writer).
    fn conn_pair() -> ((PipeReader, PipeWriter), (PipeReader, PipeWriter)) {
        let (c2s_w, c2s_r) = pipe();
        let (s2c_w, s2c_r) = pipe();
        ((s2c_r, c2s_w), (c2s_r, s2c_w))
    }

    fn reply_ok(w: &mut PipeWriter, id: &Value, result: Value) {
        write_frame(w, &json!({"jsonrpc": "2.0", "id": id, "result": result})).unwrap();
    }

    fn reply_err(w: &mut PipeWriter, id: &Value, message: &str) {
        write_frame(
            w,
            &json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32803, "message": message}}),
        )
        .unwrap();
    }

    /// A `publishDiagnostics` frame tagged with an explicit document `version`
    /// and a single diagnostic carrying `message` — lets version-ordering tests
    /// distinguish a stale prior-version publish from the current one.
    fn publish(uri: &str, version: i64, message: &str) -> Value {
        json!({
            "jsonrpc": "2.0",
            "method": "textDocument/publishDiagnostics",
            "params": {
                "uri": uri,
                "version": version,
                "diagnostics": [{
                    "range": {
                        "start": {"line": 0, "character": 0},
                        "end": {"line": 0, "character": 1},
                    },
                    "message": message,
                }],
            },
        })
    }

    /// A minimal fake LSP server: answers initialize/shutdown, delegates each
    /// textDocument/rename to `on_rename` (`Ok` → result, `Err` → JSON-RPC error,
    /// the not-yet-ready server shape), and — modeling a REAL server's async
    /// diagnostics round — publishes `diags_on_open` only AFTER answering the
    /// ordering-barrier ping ([`BARRIER_METHOD`]), so they land POST-barrier for
    /// [`Client::diagnostics`] (never a synchronous-on-didOpen shortcut real
    /// servers don't take).
    fn spawn_fake_server(
        server_conn: (PipeReader, PipeWriter),
        mut on_rename: impl FnMut() -> Result<Value, String> + Send + 'static,
        diags_on_open: Vec<Value>,
    ) {
        let (reader, mut w) = server_conn;
        thread::spawn(move || {
            let mut r = BufReader::new(reader);
            while let Ok(Some(body)) = read_frame(&mut r) {
                let Ok(msg) = serde_json::from_slice::<Value>(&body) else {
                    continue;
                };
                let id = msg.get("id").cloned().unwrap_or(Value::Null);
                let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
                match method {
                    "initialize" => reply_ok(&mut w, &id, json!({"capabilities": {}})),
                    "initialized" => {}
                    m if m == BARRIER_METHOD => {
                        // Answer the barrier first (method-not-found is spec-legal
                        // for `$/`), THEN emit the diagnostics round so it is
                        // ordered POST-barrier on the FIFO channel.
                        reply_err(&mut w, &id, "method not found");
                        for params in &diags_on_open {
                            write_frame(
                                &mut w,
                                &json!({
                                    "jsonrpc": "2.0",
                                    "method": "textDocument/publishDiagnostics",
                                    "params": params,
                                }),
                            )
                            .unwrap();
                        }
                    }
                    "textDocument/rename" => match on_rename() {
                        Ok(result) => reply_ok(&mut w, &id, result),
                        Err(message) => reply_err(&mut w, &id, &message),
                    },
                    "shutdown" => reply_ok(&mut w, &id, Value::Null),
                    "exit" => break,
                    _ if !id.is_null() => reply_err(&mut w, &id, "method not found"),
                    _ => {}
                }
            }
        });
    }

    /// A minimal non-empty WorkspaceEdit result a ready server returns.
    fn ready_rename_edit() -> Value {
        json!({
            "changes": {
                "file:///work/main.rs": [{
                    "range": {
                        "start": {"line": 0, "character": 3},
                        "end": {"line": 0, "character": 7},
                    },
                    "newText": "renamed",
                }],
            },
        })
    }

    fn test_client(conn: (PipeReader, PipeWriter)) -> Client {
        let (reader, writer) = conn;
        let mut c = Client::from_conn(reader, writer);
        c.rename_retry = Duration::from_millis(5);
        c.rename_deadline = Duration::from_secs(2);
        c.call_timeout = Duration::from_secs(2);
        c
    }

    // ---- rename retry loop (Go rename_retry_test.go) ----

    #[test]
    fn rename_retries_until_server_ready() {
        let (client_conn, server_conn) = conn_pair();
        let calls = Arc::new(AtomicU32::new(0));
        let server_calls = Arc::clone(&calls);
        spawn_fake_server(
            server_conn,
            move || {
                let n = server_calls.fetch_add(1, Ordering::SeqCst) + 1;
                if n <= 2 {
                    Err("server still indexing: no references found".to_string())
                } else {
                    Ok(ready_rename_edit())
                }
            },
            Vec::new(),
        );

        let mut c = test_client(client_conn);
        c.initialize("file:///work").unwrap();
        let we = c
            .rename("/work/main.rs", "fn main() {}\n", 0, 3, "renamed")
            .expect("rename after retries");
        assert!(workspace_edit_has_changes(&we));
        assert!(
            calls.load(Ordering::SeqCst) >= 3,
            "expected >= 3 attempts (2 not-ready + 1 ready), got {}",
            calls.load(Ordering::SeqCst)
        );
        let _ = c.close();
    }

    #[test]
    fn rename_retries_on_empty_edit() {
        // An empty but non-error rename response is also not-ready: some
        // servers answer during indexing with an empty edit, not an error.
        let (client_conn, server_conn) = conn_pair();
        let calls = Arc::new(AtomicU32::new(0));
        let server_calls = Arc::clone(&calls);
        spawn_fake_server(
            server_conn,
            move || {
                let n = server_calls.fetch_add(1, Ordering::SeqCst) + 1;
                if n <= 2 {
                    Ok(json!({}))
                } else {
                    Ok(ready_rename_edit())
                }
            },
            Vec::new(),
        );

        let mut c = test_client(client_conn);
        c.initialize("file:///work").unwrap();
        let we = c
            .rename("/work/main.rs", "fn main() {}\n", 0, 3, "renamed")
            .expect("rename after empty retries");
        assert!(workspace_edit_has_changes(&we));
        assert!(calls.load(Ordering::SeqCst) >= 3);
        let _ = c.close();
    }

    #[test]
    fn rename_deadline_exceeded() {
        // The retry loop is bounded: a server that never becomes ready makes
        // rename fail once the deadline is spent rather than hang.
        let (client_conn, server_conn) = conn_pair();
        spawn_fake_server(
            server_conn,
            || Err("server still indexing".to_string()),
            Vec::new(),
        );

        let mut c = test_client(client_conn);
        c.rename_deadline = Duration::from_millis(80);
        c.initialize("file:///work").unwrap();
        let err = c
            .rename("/work/main.rs", "fn main() {}\n", 0, 3, "renamed")
            .unwrap_err();
        assert!(matches!(err, LspError::RenameDeadline { .. }), "got {err}");
        let _ = c.close();
    }

    #[test]
    fn rename_breaks_deadline_loop_on_fatal_transport() {
        // MIN-1: a server that DIES mid-rename must break the retry loop
        // IMMEDIATELY with the typed fatal transport error — never stringify it
        // into `last` and burn the full rename deadline retrying a corpse.
        // Pre-fix looped until the deadline and returned `RenameDeadline`.
        let (client_conn, server_conn) = conn_pair();
        let (reader, mut w) = server_conn;
        thread::spawn(move || {
            let mut r = BufReader::new(reader);
            while let Ok(Some(body)) = read_frame(&mut r) {
                let Ok(msg) = serde_json::from_slice::<Value>(&body) else {
                    continue;
                };
                let id = msg.get("id").cloned().unwrap_or(Value::Null);
                match msg.get("method").and_then(Value::as_str).unwrap_or("") {
                    "initialize" => reply_ok(&mut w, &id, json!({"capabilities": {}})),
                    // Die mid-rename: drop the write side and exit (no reply),
                    // so the client's outstanding rename call sees `Closed`.
                    "textDocument/rename" => {
                        drop(w);
                        break;
                    }
                    _ => {}
                }
            }
        });
        let mut c = test_client(client_conn); // rename_deadline = 2s
        c.initialize("file:///work").unwrap();
        let started = Instant::now();
        let err = c
            .rename("/work/main.rs", "fn main() {}\n", 0, 3, "renamed")
            .unwrap_err();
        assert!(
            is_fatal_transport(&err),
            "fatal transport surfaced, never RenameDeadline: {err}"
        );
        assert!(
            started.elapsed() < Duration::from_millis(500),
            "must return fast, never burn the rename deadline: {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn rename_returns_every_file_of_a_multi_file_edit() {
        // One server answer spanning three files across BOTH WorkspaceEdit
        // forms: every file must survive rename + conversion, never only the
        // first.
        let (client_conn, server_conn) = conn_pair();
        let edit_at = |uri: &str| {
            json!({
                "textDocument": {"uri": uri, "version": null},
                "edits": [{
                    "range": {"start": {"line": 0, "character": 3}, "end": {"line": 0, "character": 6}},
                    "newText": "new",
                }],
            })
        };
        let result = json!({
            "changes": {
                "file:///work/c.rs": [{
                    "range": {"start": {"line": 0, "character": 3}, "end": {"line": 0, "character": 6}},
                    "newText": "new",
                }],
            },
            "documentChanges": [edit_at("file:///work/a.rs"), edit_at("file:///work/b.rs")],
        });
        spawn_fake_server(server_conn, move || Ok(result.clone()), Vec::new());

        let mut c = test_client(client_conn);
        c.initialize("file:///work").unwrap();
        let we = c
            .rename("/work/a.rs", "fn old() {}\n", 0, 3, "new")
            .expect("rename");
        let edits = workspace_edit_to_file_edits(&we, |_| Ok(b"fn old() {}\n".to_vec())).unwrap();
        let touched: HashSet<&str> = edits.iter().map(|e| e.path.as_str()).collect();
        assert_eq!(
            touched,
            HashSet::from(["/work/a.rs", "/work/b.rs", "/work/c.rs"]),
            "every file of the server's edit must be returned"
        );
        assert!(
            edits.iter().all(|e| (e.start_byte, e.end_byte) == (3, 6)),
            "{edits:?}"
        );
        let _ = c.close();
    }

    /// Runs one handshake against a fake server and returns the params it
    /// received with `initialize`. `declare` stands in for the caller's
    /// pre-handshake declaration.
    fn captured_initialize_params(declare: impl FnOnce(&mut Client)) -> Value {
        let (client_conn, (reader, mut w)) = conn_pair();
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            let mut r = BufReader::new(reader);
            while let Ok(Some(body)) = read_frame(&mut r) {
                let Ok(msg) = serde_json::from_slice::<Value>(&body) else {
                    continue;
                };
                if msg.get("method").and_then(Value::as_str) == Some("initialize") {
                    let _ = tx.send(msg["params"].clone());
                    reply_ok(&mut w, &msg["id"], json!({"capabilities": {}}));
                }
            }
        });
        let mut c = test_client(client_conn);
        declare(&mut c);
        c.initialize("file:///work/proj").unwrap();
        rx.recv_timeout(Duration::from_secs(2))
            .expect("initialize params")
    }

    #[test]
    fn initialize_sends_the_declared_process_id() {
        let default = captured_initialize_params(|_| {});
        assert_eq!(default["processId"], json!(std::process::id()));
        let null = captured_initialize_params(|c| c.process_id = None);
        assert_eq!(null["processId"], Value::Null);
        assert!(
            null.as_object().unwrap().contains_key("processId"),
            "processId is a required member: null, never absent"
        );
        let other = captured_initialize_params(|c| c.process_id = Some(4242));
        assert_eq!(other["processId"], json!(4242));
    }

    #[test]
    fn initialize_sends_the_caller_declared_initialization_options() {
        let undeclared = captured_initialize_params(|_| {});
        assert!(
            undeclared
                .as_object()
                .unwrap()
                .get("initializationOptions")
                .is_none(),
            "an undeclared member must be ABSENT, never an invented default"
        );

        let declared = json!({
            "preferences": {"disableAutomaticTypingAcquisition": true},
            "tsserver": {"logVerbosity": "off"},
        });
        let sent = captured_initialize_params({
            let declared = declared.clone();
            move |c| c.initialization_options = Some(declared)
        });
        assert_eq!(
            sent["initializationOptions"], declared,
            "the declaration must reach the server byte for byte"
        );

        let explicit_null =
            captured_initialize_params(|c| c.initialization_options = Some(Value::Null));
        assert_eq!(explicit_null["initializationOptions"], Value::Null);
        assert!(
            explicit_null
                .as_object()
                .unwrap()
                .contains_key("initializationOptions"),
            "a declared null is a declaration, not an absence"
        );
    }

    #[test]
    fn initialize_declares_the_root_as_a_workspace_folder() {
        let p = captured_initialize_params(|_| {});
        assert_eq!(p["rootUri"], json!("file:///work/proj"));
        assert_eq!(
            p["workspaceFolders"],
            json!([{"uri": "file:///work/proj", "name": "proj"}])
        );
        assert!(
            p["capabilities"]["workspace"]
                .get("workspaceFolders")
                .is_none(),
            "the dynamic workspace-folders capability must not be claimed"
        );
    }

    // ---- diagnostics (Go diagnostics_test.go TestDiagnosticsInMemoryFake) ----

    #[test]
    fn diagnostics_in_memory_fake() {
        let (client_conn, server_conn) = conn_pair();
        let diag = json!({
            "uri": "file:///work/main.go",
            "diagnostics": [{
                "range": {
                    "start": {"line": 2, "character": 5},
                    "end": {"line": 2, "character": 10},
                },
                "severity": 1,
                "source": "fakelint",
                "message": "undefined: wobble",
            }],
        });
        spawn_fake_server(server_conn, || Ok(json!({})), vec![diag]);

        let mut c = test_client(client_conn);
        c.initialize("file:///work").unwrap();
        let got = c
            .diagnostics("/work/main.go", "package main\n", Duration::from_secs(2))
            .unwrap();
        assert_eq!(
            got,
            vec![Diagnostic {
                severity: "Error".to_string(),
                source: "fakelint".to_string(),
                message: "undefined: wobble".to_string(),
                // 1-based reporting positions from 0-based wire positions.
                start_line: 3,
                start_col: 6,
                end_line: 3,
                end_col: 11,
            }]
        );
        let _ = c.close();
    }

    #[test]
    fn diagnostics_buffer_drops_on_full() {
        // The read loop forwards publishDiagnostics with try_send into a
        // queue of depth 8: a server flooding 20 rounds before anyone
        // collects must have the excess DROPPED, never blocking the loop.
        let (client_conn, server_conn) = conn_pair();
        let flood: Vec<Value> = (0..20)
            .map(|i| {
                json!({
                    "uri": "file:///work/main.go",
                    "diagnostics": [{
                        "range": {
                            "start": {"line": i, "character": 0},
                            "end": {"line": i, "character": 1},
                        },
                        "message": format!("round {i}"),
                    }],
                })
            })
            .collect();
        spawn_fake_server(server_conn, || Ok(json!({})), flood);

        let mut c = test_client(client_conn);
        c.initialize("file:///work").unwrap();
        c.did_open("/work/main.go", "package main\n").unwrap();
        // Trigger the async flood: the barrier ping makes the fake emit its 20
        // rounds (post-barrier, as a real server would). Its reply is a spec-legal
        // method-not-found, ignored here.
        let _ = c.call(BARRIER_METHOD, Value::Null, Duration::from_secs(2));
        // Sync point: a second round-trip proves the read loop processed every
        // flood notification the server wrote before this reply.
        c.call("shutdown", Value::Null, Duration::from_secs(2))
            .unwrap();

        let mut received = 0;
        while c.diags.try_recv().is_ok() {
            received += 1;
        }
        assert_eq!(
            received, DIAG_BUFFER,
            "buffer must cap at {DIAG_BUFFER}, dropping the rest"
        );
    }

    #[test]
    fn read_loop_reserves_barrier_slot_under_publish_flood() {
        // DL-65 item 2 DISCRIMINATOR: on a warm server a publish flood can fill
        // the buffer BEFORE the barrier response arrives. The marker must NEVER
        // be dropped while the pool is healthy (a dropped marker → the drain
        // never crosses the barrier → false `DiagnosticsTimeout`). Drives the
        // REAL `read_loop` synchronously (no concurrent drain → deterministic):
        // feed `DIAG_BUFFER + 4` pre-barrier publishes, then the armed barrier
        // response, to EOF; the marker must survive on the reserved slot.
        //
        // Pre-fix (channel sized DIAG_BUFFER, no reservation): the 8 publishes
        // fill the buffer and the marker `try_send` is dropped — this test finds
        // NO barrier and fails.
        let barrier_id: u64 = 7;
        let mut framed: Vec<u8> = Vec::new();
        for i in 0..(DIAG_BUFFER + 4) {
            let p = json!({
                "jsonrpc": "2.0",
                "method": "textDocument/publishDiagnostics",
                "params": {
                    "uri": "file:///work/main.go",
                    "diagnostics": [{
                        "range": {
                            "start": {"line": i, "character": 0},
                            "end": {"line": i, "character": 1},
                        },
                        "message": format!("round {i}"),
                    }],
                },
            });
            write_frame(&mut framed, &p).unwrap();
        }
        // The barrier response lands AFTER the buffer is already full.
        write_frame(
            &mut framed,
            &json!({"jsonrpc": "2.0", "id": barrier_id, "result": Value::Null}),
        )
        .unwrap();

        let reader = std::io::Cursor::new(framed);
        let writer: Arc<Mutex<Box<dyn Write + Send>>> =
            Arc::new(Mutex::new(Box::new(Vec::<u8>::new())));
        let pending: PendingMap = Arc::new(Mutex::new(HashMap::new()));
        let (diag_tx, diag_rx) = mpsc::sync_channel(DIAG_BUFFER + 1);
        let diag_publishes = Arc::new(AtomicUsize::new(0));
        let dead = Arc::new(AtomicBool::new(false));
        let barrier_arm = Arc::new(AtomicU64::new(barrier_id));
        // Runs to EOF (Cursor) then returns; no consumer draining concurrently.
        read_loop(
            Box::new(reader),
            writer,
            pending,
            diag_tx,
            diag_publishes,
            dead,
            barrier_arm,
            Arc::new(Mutex::new(StatusWatch::default())),
            Arc::new(Mutex::new(RequestTrace::default())),
        );

        let mut publishes = 0;
        let mut markers = Vec::new();
        while let Ok(msg) = diag_rx.try_recv() {
            match msg {
                DiagMsg::Publish(_) => publishes += 1,
                DiagMsg::Barrier(id) => markers.push(id),
            }
        }
        assert_eq!(
            markers,
            vec![barrier_id],
            "the barrier marker must survive the flood on its reserved slot"
        );
        assert_eq!(
            publishes, DIAG_BUFFER,
            "publishes stay capped at {DIAG_BUFFER}, never stealing the reserved slot"
        );
    }

    #[test]
    fn client_connection_reserves_barrier_slot_under_publish_flood() {
        struct GatedReader {
            release: mpsc::Receiver<()>,
            bytes: std::io::Cursor<Vec<u8>>,
            started: bool,
        }
        impl Read for GatedReader {
            fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
                if !self.started {
                    self.release.recv().unwrap();
                    self.started = true;
                }
                self.bytes.read(buffer)
            }
        }
        let mut frames = Vec::new();
        for _ in 0..DIAG_BUFFER {
            write_frame(
                &mut frames,
                &json!({"jsonrpc": "2.0", "method": "textDocument/publishDiagnostics",
                    "params": {"uri": "file:///work/main.rs", "diagnostics": []}}),
            )
            .unwrap();
        }
        write_frame(
            &mut frames,
            &json!({"jsonrpc": "2.0", "id": 7, "result": null}),
        )
        .unwrap();
        let (release_tx, release_rx) = mpsc::channel();
        let client = Client::from_conn(
            GatedReader {
                release: release_rx,
                bytes: std::io::Cursor::new(frames),
                started: false,
            },
            io::sink(),
        );
        client.barrier_arm.store(7, Ordering::Release);
        let (closed_tx, closed_rx) = mpsc::channel();
        lock(&client.pending).insert(99, closed_tx);
        release_tx.send(()).unwrap();
        let (_, outcome, _) = closed_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(matches!(outcome, RpcOutcome::Closed));
        let mut publishes = 0;
        let mut barriers = Vec::new();
        for message in client.diags.try_iter() {
            match message {
                DiagMsg::Publish(_) => publishes += 1,
                DiagMsg::Barrier(id) => barriers.push(id),
            }
        }
        assert_eq!(publishes, DIAG_BUFFER);
        assert_eq!(barriers, vec![7], "connection must reserve a barrier slot");
    }

    #[test]
    fn diagnostics_matches_requested_file_draining_stale() {
        // MIN (uri mismatch): a warm server may have a prior file's
        // diagnostics still queued; `diagnostics(fileB)` must drain the stale
        // fileA publish and return fileB's, never another file's. Pre-fix
        // returned the first publish regardless of uri.
        //
        // The fake publishes TWO copies (tagged with the opened uri) POST-barrier
        // per open, so after reading fileA one stale A-publish remains queued
        // when fileB is requested.
        let (client_conn, server_conn) = conn_pair();
        let (reader, mut w) = server_conn;
        thread::spawn(move || {
            let mut r = BufReader::new(reader);
            let mut last_uri = String::new();
            while let Ok(Some(body)) = read_frame(&mut r) {
                let Ok(msg) = serde_json::from_slice::<Value>(&body) else {
                    continue;
                };
                let id = msg.get("id").cloned().unwrap_or(Value::Null);
                match msg.get("method").and_then(Value::as_str).unwrap_or("") {
                    "initialize" => reply_ok(&mut w, &id, json!({"capabilities": {}})),
                    "textDocument/didOpen" => {
                        last_uri = msg
                            .pointer("/params/textDocument/uri")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string();
                    }
                    m if m == BARRIER_METHOD => {
                        reply_err(&mut w, &id, "method not found");
                        for _ in 0..2 {
                            write_frame(
                                &mut w,
                                &json!({
                                    "jsonrpc": "2.0",
                                    "method": "textDocument/publishDiagnostics",
                                    "params": {
                                        "uri": last_uri,
                                        "diagnostics": [{
                                            "range": {
                                                "start": {"line": 0, "character": 0},
                                                "end": {"line": 0, "character": 1},
                                            },
                                            "message": last_uri,
                                        }],
                                    },
                                }),
                            )
                            .unwrap();
                        }
                    }
                    "shutdown" => reply_ok(&mut w, &id, Value::Null),
                    "exit" => break,
                    _ if !id.is_null() => reply_err(&mut w, &id, "method not found"),
                    _ => {}
                }
            }
        });

        let mut c = test_client(client_conn);
        c.initialize("file:///work").unwrap();
        // fileA: consume one of its two publishes; one stale A-publish remains.
        let a = c
            .diagnostics("/work/a.rs", "x\n", Duration::from_secs(2))
            .unwrap();
        let want_a = file_uri("/work/a.rs").as_str().to_string();
        assert!(a.iter().all(|d| d.message == want_a), "fileA diags: {a:?}");
        // fileB: the queue now holds [A(stale), B, B]; must skip A, return B.
        let b = c
            .diagnostics("/work/b.rs", "x\n", Duration::from_secs(2))
            .unwrap();
        let want_b = file_uri("/work/b.rs").as_str().to_string();
        assert!(!b.is_empty(), "fileB must yield its own diagnostics");
        assert!(
            b.iter().all(|d| d.message == want_b),
            "must return fileB's diagnostics, not the stale fileA publish: {b:?}"
        );
        let _ = c.close();
    }

    #[test]
    fn diagnostics_drains_pre_barrier_stale_same_uri_publish() {
        // Order-based staleness (DL-64 #1, was MIN-6 version-aware): a SAME-uri
        // publish emitted BEFORE the barrier is stale by construction and drained,
        // regardless of version; only the FIRST same-uri publish AFTER the barrier
        // is returned. The fake emits a "STALE" round on didOpen (pre-barrier) and
        // the "CURRENT" round on the barrier (post-barrier) — no version guessing.
        let (client_conn, server_conn) = conn_pair();
        let (reader, mut w) = server_conn;
        thread::spawn(move || {
            let mut r = BufReader::new(reader);
            let mut last_uri = String::new();
            while let Ok(Some(body)) = read_frame(&mut r) {
                let Ok(msg) = serde_json::from_slice::<Value>(&body) else {
                    continue;
                };
                let id = msg.get("id").cloned().unwrap_or(Value::Null);
                match msg.get("method").and_then(Value::as_str).unwrap_or("") {
                    "initialize" => reply_ok(&mut w, &id, json!({"capabilities": {}})),
                    "textDocument/didOpen" => {
                        let uri = msg
                            .pointer("/params/textDocument/uri")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string();
                        // Pre-barrier stale round.
                        write_frame(&mut w, &publish(&uri, 1, "STALE")).unwrap();
                        last_uri = uri;
                    }
                    m if m == BARRIER_METHOD => {
                        reply_err(&mut w, &id, "method not found");
                        // Post-barrier authoritative round.
                        write_frame(&mut w, &publish(&last_uri, 2, "CURRENT")).unwrap();
                    }
                    "shutdown" => reply_ok(&mut w, &id, Value::Null),
                    "exit" => break,
                    _ if !id.is_null() => reply_err(&mut w, &id, "method not found"),
                    _ => {}
                }
            }
        });

        let mut c = test_client(client_conn);
        c.initialize("file:///work").unwrap();
        let got = c
            .diagnostics("/work/main.rs", "x\n", Duration::from_secs(2))
            .unwrap();
        assert!(!got.is_empty(), "the post-barrier publish is returned");
        assert!(
            got.iter().all(|d| d.message == "CURRENT"),
            "must drain the pre-barrier stale publish, return only current: {got:?}"
        );
        let _ = c.close();
    }

    // ---- resilience ----

    #[test]
    fn malformed_messages_are_skipped() {
        // Garbage frames (invalid JSON, bogus framing) must not kill the read
        // loop: a subsequent well-formed response still routes.
        let (client_conn, server_conn) = conn_pair();
        let (reader, mut w) = server_conn;
        thread::spawn(move || {
            let mut r = BufReader::new(reader);
            while let Ok(Some(body)) = read_frame(&mut r) {
                let Ok(msg) = serde_json::from_slice::<Value>(&body) else {
                    continue;
                };
                let id = msg.get("id").cloned().unwrap_or(Value::Null);
                match msg.get("method").and_then(Value::as_str).unwrap_or("") {
                    "initialize" => {
                        // Invalid JSON body, correctly framed.
                        w.write_all(b"Content-Length: 9\r\n\r\nnot json!").unwrap();
                        // A frame with no Content-Length header at all.
                        w.write_all(b"X-Nonsense: yes\r\n\r\n").unwrap();
                        // A non-object JSON body.
                        write_frame(&mut w, &json!(["array", "not", "object"])).unwrap();
                        // Then the real response.
                        reply_ok(&mut w, &id, json!({"capabilities": {}}));
                    }
                    "exit" => break,
                    _ if !id.is_null() => reply_ok(&mut w, &id, Value::Null),
                    _ => {}
                }
            }
        });

        let mut c = test_client(client_conn);
        c.initialize("file:///work")
            .expect("initialize survives malformed frames");
        let _ = c.close();
    }

    #[test]
    fn call_fails_closed_when_connection_drops() {
        // A server that vanishes mid-request must fail the pending call with
        // Closed, not hang until timeout.
        let (client_conn, server_conn) = conn_pair();
        let (reader, w) = server_conn;
        thread::spawn(move || {
            let mut r = BufReader::new(reader);
            // Read one request then drop both ends.
            let _ = read_frame(&mut r);
            drop(w);
            drop(r);
        });
        let mut c = test_client(client_conn);
        let err = c
            .call("initialize", json!({}), Duration::from_secs(5))
            .unwrap_err();
        assert!(matches!(err, LspError::Closed { .. }), "got {err}");
    }

    // ---- helpers ----

    #[test]
    fn language_id_mapping() {
        for (path, want) in [
            ("/a/b.go", "go"),
            ("x.py", "python"),
            ("x.ts", "typescript"),
            ("x.tsx", "typescriptreact"),
            ("x.js", "javascript"),
            ("x.jsx", "javascript"),
            ("x.rs", "rust"),
            ("x.swift", "swift"),
            ("x.json", "json"),
            ("x.html", "html"),
            ("x.css", "css"),
            // A source language bage has no grammar for is unknown here too.
            ("x.java", "plaintext"),
            ("x.c", "plaintext"),
            ("x.cpp", "plaintext"),
            ("x.cs", "plaintext"),
            ("x.rb", "plaintext"),
            ("x.weird", "plaintext"),
            ("noext", "plaintext"),
        ] {
            assert_eq!(language_id_for_path(path), want, "{path}");
        }
    }

    #[test]
    fn file_uri_round_trip() {
        for path in ["/tmp/a.go", "/tmp/my dir/a+b#c.go", "/tmp/café/λ.rs"] {
            let uri = file_uri(path);
            assert_eq!(uri_to_path(&uri), path, "round-trip {path:?} via {uri:?}");
        }
        assert_eq!(file_uri("/tmp/a b").as_str(), "file:///tmp/a%20b");
        assert_eq!(file_uri("/t/a#b.go").as_str(), "file:///t/a%23b.go");
    }

    // ---- workspace priming ----

    /// Serializes tests that read or write [`NO_PRIME_ENV`] so the process
    /// environment mutation cannot race a concurrent priming rename.
    static PRIME_ENV_LOCK: Mutex<()> = Mutex::new(());

    #[test]
    fn discover_same_language_files_skips_hidden_and_vendor_dirs() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        for d in ["pkg", ".hidden", "target", "node_modules"] {
            std::fs::create_dir_all(root.join(d)).unwrap();
        }
        for f in [
            "a.py",
            "pkg/b.py",
            ".hidden/c.py",
            "target/d.py",
            "node_modules/e.py",
        ] {
            std::fs::write(root.join(f), "x = 1\n").unwrap();
        }
        std::fs::write(root.join("notes.md"), "# not python\n").unwrap();

        let got = discover_same_language_files(root, "python", PRIME_FILE_CAP);
        let mut names: Vec<String> = got
            .iter()
            .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        names.sort();
        assert_eq!(
            names,
            ["a.py", "b.py"],
            "hidden/target/node_modules and other languages must be excluded"
        );
    }

    #[test]
    fn discover_same_language_files_caps_result_count() {
        let dir = tempfile::tempdir().unwrap();
        for i in 0..5 {
            std::fs::write(dir.path().join(format!("f{i}.py")), "x = 1\n").unwrap();
        }
        let got = discover_same_language_files(dir.path(), "python", 3);
        assert_eq!(got.len(), 3, "discovery must stop at the cap");
    }

    /// A fake server that records every didOpen URI, for priming assertions.
    fn spawn_recording_server(
        server_conn: (PipeReader, PipeWriter),
        opened: Arc<Mutex<Vec<String>>>,
    ) {
        let (reader, mut w) = server_conn;
        thread::spawn(move || {
            let mut r = BufReader::new(reader);
            while let Ok(Some(body)) = read_frame(&mut r) {
                let Ok(msg) = serde_json::from_slice::<Value>(&body) else {
                    continue;
                };
                let id = msg.get("id").cloned().unwrap_or(Value::Null);
                match msg.get("method").and_then(Value::as_str).unwrap_or("") {
                    "initialize" => reply_ok(&mut w, &id, json!({"capabilities": {}})),
                    "textDocument/didOpen" => {
                        if let Some(uri) = msg
                            .pointer("/params/textDocument/uri")
                            .and_then(Value::as_str)
                        {
                            opened.lock().unwrap().push(uri.to_string());
                        }
                    }
                    "textDocument/rename" => reply_ok(&mut w, &id, ready_rename_edit()),
                    "shutdown" => reply_ok(&mut w, &id, Value::Null),
                    "exit" => break,
                    _ if !id.is_null() => reply_err(&mut w, &id, "method not found"),
                    _ => {}
                }
            }
        });
    }

    /// Shared fixture for the priming tests: a root with the rename target,
    /// one same-language sibling, and one other-language file. Returns the
    /// didOpen URIs recorded across one full rename.
    fn prime_fixture_opened_uris() -> (tempfile::TempDir, Vec<String>) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let target = root.join("lib.py");
        std::fs::write(&target, "def greet():\n    return 1\n").unwrap();
        std::fs::write(root.join("other.py"), "from lib import greet\n").unwrap();
        std::fs::write(root.join("notes.md"), "# not python\n").unwrap();

        let (client_conn, server_conn) = conn_pair();
        let opened = Arc::new(Mutex::new(Vec::new()));
        spawn_recording_server(server_conn, Arc::clone(&opened));
        let mut c = test_client(client_conn);
        c.initialize(&file_uri(root.to_str().unwrap()).to_string())
            .unwrap();
        c.rename(
            target.to_str().unwrap(),
            "def greet():\n    return 1\n",
            0,
            4,
            "hello",
        )
        .expect("rename against recording fake");
        // The rename response is a sync point: every didOpen notification was
        // written to the pipe before the rename request, so the server has
        // recorded them all by the time it answers.
        let _ = c.close();
        let uris = opened.lock().unwrap().clone();
        (dir, uris)
    }

    #[test]
    fn rename_primes_same_language_siblings() {
        let _guard = PRIME_ENV_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        let (dir, opened) = prime_fixture_opened_uris();
        let root = dir.path();
        let target_uri = file_uri(root.join("lib.py").to_str().unwrap()).to_string();
        let sibling_uri = file_uri(root.join("other.py").to_str().unwrap()).to_string();
        let md_uri = file_uri(root.join("notes.md").to_str().unwrap()).to_string();

        assert_eq!(
            opened.first(),
            Some(&target_uri),
            "target must be opened first with authoritative content"
        );
        assert!(
            opened.contains(&sibling_uri),
            "same-language sibling must be primed, got {opened:?}"
        );
        assert!(
            !opened.contains(&md_uri),
            "other-language files must not be primed, got {opened:?}"
        );
        assert_eq!(
            opened.iter().filter(|u| **u == target_uri).count(),
            1,
            "target must not be re-opened by priming"
        );
    }

    #[test]
    fn rename_priming_disabled_by_env() {
        let _guard = PRIME_ENV_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        // SAFETY: single-threaded with respect to this variable — every test
        // touching NO_PRIME_ENV holds PRIME_ENV_LOCK.
        unsafe { std::env::set_var(NO_PRIME_ENV, "1") };
        let (dir, opened) = prime_fixture_opened_uris();
        unsafe { std::env::remove_var(NO_PRIME_ENV) };
        let target_uri = file_uri(dir.path().join("lib.py").to_str().unwrap()).to_string();
        assert_eq!(
            opened,
            vec![target_uri],
            "with {NO_PRIME_ENV}=1 only the rename target may be opened"
        );
    }

    // ---- persistent server pool (B1) ----

    /// A pool whose spawn factory hands out in-memory fake servers (each a
    /// fresh `conn_pair` + `spawn_fake_server` answering initialize/rename),
    /// plus the spawn counter so tests can assert once-per-key spawning. Idle
    /// TTL is short so `evict_idle` is testable without long waits.
    fn fake_pool() -> (LspPool, Arc<AtomicUsize>) {
        let spawns = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&spawns);
        let spawn = move || -> Result<Client, LspError> {
            counter.fetch_add(1, Ordering::SeqCst);
            let (client_conn, server_conn) = conn_pair();
            spawn_fake_server(server_conn, || Ok(ready_rename_edit()), Vec::new());
            Ok(test_client(client_conn))
        };
        let pool = LspPool::from_spawn(Box::new(spawn), Duration::from_millis(50), 8);
        (pool, spawns)
    }

    /// Drives one rename against the pool for `root`/`file` — the ready fake
    /// server always returns a non-empty edit, so this asserts success.
    fn pool_rename(pool: &LspPool, root: &str, file: &str) {
        pool.with_client(Path::new(root), "rust", |c| {
            c.rename(file, "fn main() {}\n", 0, 3, "renamed")
        })
        .expect("pool rename");
    }

    #[test]
    fn pool_spawns_once_per_key() {
        let (pool, spawns) = fake_pool();
        for _ in 0..3 {
            pool_rename(&pool, "/work", "/work/main.rs");
        }
        assert_eq!(
            spawns.load(Ordering::SeqCst),
            1,
            "same key reuses the one warm server"
        );
        assert_eq!(pool.len(), 1);
        // A distinct key spawns a second, independent server.
        pool_rename(&pool, "/other", "/other/main.rs");
        assert_eq!(spawns.load(Ordering::SeqCst), 2);
        assert_eq!(pool.len(), 2);
    }

    #[test]
    fn pool_concurrent_requests_share_one_server() {
        let (pool, spawns) = fake_pool();
        let pool = Arc::new(pool);
        let mut handles = Vec::new();
        for _ in 0..8 {
            let p = Arc::clone(&pool);
            handles.push(thread::spawn(move || {
                pool_rename(&p, "/work", "/work/main.rs");
            }));
        }
        for h in handles {
            h.join().expect("worker thread");
        }
        assert_eq!(
            spawns.load(Ordering::SeqCst),
            1,
            "concurrent same-key requests spawn exactly one server"
        );
        assert_eq!(pool.len(), 1);
    }

    #[test]
    fn pool_readiness_ready_after_acquire() {
        let (pool, _) = fake_pool();
        let root = Path::new("/work");
        assert_eq!(
            pool.readiness(root, "rust"),
            None,
            "no readiness before a server is pooled"
        );
        pool_rename(&pool, "/work", "/work/main.rs");
        assert_eq!(pool.readiness(root, "rust"), Some(Readiness::Ready));
    }

    #[test]
    fn pool_drop_reaps_server() {
        // Observation spy: the fake server flips `alive` false when its
        // connection tears down, proving the pool releases the server on drop.
        let alive = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&alive);
        let spawn = move || -> Result<Client, LspError> {
            let (client_conn, server_conn) = conn_pair();
            let (reader, mut w) = server_conn;
            let live = Arc::clone(&flag);
            live.store(true, Ordering::SeqCst);
            thread::spawn(move || {
                let mut r = BufReader::new(reader);
                while let Ok(Some(body)) = read_frame(&mut r) {
                    let Ok(msg) = serde_json::from_slice::<Value>(&body) else {
                        continue;
                    };
                    let id = msg.get("id").cloned().unwrap_or(Value::Null);
                    match msg.get("method").and_then(Value::as_str).unwrap_or("") {
                        "initialize" => reply_ok(&mut w, &id, json!({"capabilities": {}})),
                        "shutdown" => reply_ok(&mut w, &id, Value::Null),
                        "exit" => break,
                        _ if !id.is_null() => reply_err(&mut w, &id, "method not found"),
                        _ => {}
                    }
                }
                live.store(false, Ordering::SeqCst); // connection gone = torn down
            });
            Ok(test_client(client_conn))
        };
        let pool = LspPool::from_spawn(Box::new(spawn), Duration::from_secs(60), 8);
        pool.with_client(Path::new("/work"), "rust", |_c| Ok(()))
            .expect("acquire server");
        assert!(alive.load(Ordering::SeqCst), "server up after acquire");
        drop(pool);
        for _ in 0..200 {
            if !alive.load(Ordering::SeqCst) {
                break;
            }
            thread::sleep(Duration::from_millis(5));
        }
        assert!(
            !alive.load(Ordering::SeqCst),
            "server torn down when the pool drops"
        );
    }

    #[test]
    fn client_drop_reaps_subprocess() {
        // The OS-level no-orphan guarantee the pool leans on: a real spawned
        // child is killed+reaped on `Client` drop. `sleep` is a cheap
        // long-lived process; the pre-drop liveness assert also guards against
        // `kill` being unavailable (it would fail loudly, never false-pass).
        let client = match Client::new_stdio(&["sleep".to_string(), "30".to_string()]) {
            Ok(c) => c,
            Err(e) => {
                // Loud SKIP (never a silent false pass): `sleep` unavailable.
                eprintln!("SKIP client_drop_reaps_subprocess: `sleep` unavailable: {e}");
                return;
            }
        };
        let pid = client.server_pid().expect("spawned child has a pid");
        assert!(pid_alive(pid), "child running before drop");
        drop(client);
        let mut gone = false;
        for _ in 0..200 {
            if !pid_alive(pid) {
                gone = true;
                break;
            }
            thread::sleep(Duration::from_millis(5));
        }
        assert!(gone, "child {pid} reaped after Client drop");
    }

    #[test]
    fn pool_evict_idle_closes_stale_servers() {
        let (pool, spawns) = fake_pool(); // 50ms idle TTL
        pool_rename(&pool, "/work", "/work/main.rs");
        assert_eq!(pool.len(), 1);
        thread::sleep(Duration::from_millis(80));
        assert_eq!(pool.evict_idle(), 1, "stale server evicted");
        assert_eq!(pool.len(), 0);
        // Re-acquire spawns a fresh server (the old one is gone).
        pool_rename(&pool, "/work", "/work/main.rs");
        assert_eq!(spawns.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn pool_bounded_evicts_lru_at_capacity() {
        let spawns = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&spawns);
        let spawn = move || -> Result<Client, LspError> {
            counter.fetch_add(1, Ordering::SeqCst);
            let (client_conn, server_conn) = conn_pair();
            spawn_fake_server(server_conn, || Ok(ready_rename_edit()), Vec::new());
            Ok(test_client(client_conn))
        };
        let pool = LspPool::from_spawn(Box::new(spawn), Duration::from_secs(60), 2);
        pool_rename(&pool, "/a", "/a/main.rs");
        pool_rename(&pool, "/b", "/b/main.rs");
        assert_eq!(pool.len(), 2);
        thread::sleep(Duration::from_millis(2)); // make /a strictly newer than /b
        pool_rename(&pool, "/a", "/a/main.rs"); // /b is now the LRU
        pool_rename(&pool, "/c", "/c/main.rs"); // at cap → evicts LRU (/b)
        assert_eq!(pool.len(), 2, "server count stays bounded at the cap");
        assert!(
            pool.readiness(Path::new("/b"), "rust").is_none(),
            "LRU server /b was evicted"
        );
        assert!(pool.readiness(Path::new("/a"), "rust").is_some());
        assert!(pool.readiness(Path::new("/c"), "rust").is_some());
    }

    #[test]
    fn pool_respawns_after_server_dies_midlife() {
        // MAJOR (dead-server key poisoning): a pooled server that dies after
        // its first request must NOT poison the key. The next request through
        // the same key transparently respawns and succeeds, and readiness is
        // truthful (never stuck `Ready` on a corpse). Pre-fix: the second
        // request hit a broken pipe with no respawn and readiness stayed
        // `Ready` forever, so `pool_rename` would panic here.
        let spawns = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&spawns);
        // Each spawned fake answers exactly ONE rename, then exits — the
        // connection tears down, modeling a killed language server.
        let spawn = move || -> Result<Client, LspError> {
            counter.fetch_add(1, Ordering::SeqCst);
            let (client_conn, server_conn) = conn_pair();
            let (reader, mut w) = server_conn;
            thread::spawn(move || {
                let mut r = BufReader::new(reader);
                while let Ok(Some(body)) = read_frame(&mut r) {
                    let Ok(msg) = serde_json::from_slice::<Value>(&body) else {
                        continue;
                    };
                    let id = msg.get("id").cloned().unwrap_or(Value::Null);
                    match msg.get("method").and_then(Value::as_str).unwrap_or("") {
                        "initialize" => reply_ok(&mut w, &id, json!({"capabilities": {}})),
                        "textDocument/rename" => {
                            reply_ok(&mut w, &id, ready_rename_edit());
                            break; // die after the first rename
                        }
                        "shutdown" => reply_ok(&mut w, &id, Value::Null),
                        "exit" => break,
                        _ if !id.is_null() => reply_err(&mut w, &id, "method not found"),
                        _ => {}
                    }
                }
            });
            Ok(test_client(client_conn))
        };
        let pool = LspPool::from_spawn(Box::new(spawn), Duration::from_secs(60), 8);
        pool_rename(&pool, "/work", "/work/main.rs"); // spawn #1, then it dies
        pool_rename(&pool, "/work", "/work/main.rs"); // must respawn+succeed
        assert_eq!(
            spawns.load(Ordering::SeqCst),
            2,
            "dead server invalidated and respawned exactly once"
        );
        assert_eq!(
            pool.readiness(Path::new("/work"), "rust"),
            Some(Readiness::Ready),
            "readiness reflects the live respawned server"
        );
    }

    #[test]
    fn pool_readiness_starting_observable_during_init() {
        // Init runs OUTSIDE the map lock, so a concurrent observer sees
        // `Starting` while a server is handshaking. Pre-fix set `Ready` under
        // the map lock, making `Starting` structurally unobservable (a dead
        // variant) — `readiness` would block on the held map lock, then only
        // ever return `Ready`.
        let started = Arc::new(AtomicBool::new(false));
        let release = Arc::new(AtomicBool::new(false));
        let s = Arc::clone(&started);
        let rel = Arc::clone(&release);
        let spawn = move || -> Result<Client, LspError> {
            let (client_conn, server_conn) = conn_pair();
            let (reader, mut w) = server_conn;
            let s = Arc::clone(&s);
            let rel = Arc::clone(&rel);
            thread::spawn(move || {
                let mut r = BufReader::new(reader);
                while let Ok(Some(body)) = read_frame(&mut r) {
                    let Ok(msg) = serde_json::from_slice::<Value>(&body) else {
                        continue;
                    };
                    let id = msg.get("id").cloned().unwrap_or(Value::Null);
                    match msg.get("method").and_then(Value::as_str).unwrap_or("") {
                        "initialize" => {
                            // Announce mid-handshake, then stall until released.
                            s.store(true, Ordering::SeqCst);
                            while !rel.load(Ordering::SeqCst) {
                                thread::sleep(Duration::from_millis(1));
                            }
                            reply_ok(&mut w, &id, json!({"capabilities": {}}));
                        }
                        "shutdown" => reply_ok(&mut w, &id, Value::Null),
                        "exit" => break,
                        _ if !id.is_null() => reply_err(&mut w, &id, "method not found"),
                        _ => {}
                    }
                }
            });
            Ok(test_client(client_conn))
        };
        let pool = Arc::new(LspPool::from_spawn(
            Box::new(spawn),
            Duration::from_secs(60),
            8,
        ));
        let p = Arc::clone(&pool);
        let h = thread::spawn(move || {
            p.with_client(Path::new("/work"), "rust", |_c| Ok(()))
                .expect("acquire");
        });
        while !started.load(Ordering::SeqCst) {
            thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(
            pool.readiness(Path::new("/work"), "rust"),
            Some(Readiness::Starting),
            "Starting must be observable while the handshake runs"
        );
        release.store(true, Ordering::SeqCst);
        h.join().unwrap();
        assert_eq!(
            pool.readiness(Path::new("/work"), "rust"),
            Some(Readiness::Ready),
            "handshake completion flips to Ready"
        );
    }

    #[test]
    fn pool_acquire_after_shutdown_is_typed_error() {
        // Shutdown is terminal: a post-shutdown acquire returns a typed error,
        // never a silent respawn. Pre-fix `shutdown` only drained the map, so
        // the next `with_client` respawned and returned Ok.
        let (pool, _) = fake_pool();
        pool_rename(&pool, "/work", "/work/main.rs");
        pool.shutdown();
        let err = pool
            .with_client(Path::new("/work"), "rust", |_c| Ok::<(), LspError>(()))
            .unwrap_err();
        assert!(matches!(err, LspError::PoolShutdown), "got {err}");
    }

    #[test]
    fn pool_never_evicts_in_flight_server() {
        // At cap, an at-capacity eviction must skip a leased (in-flight)
        // server — evicting a busy entry stranded its connection and let the
        // same key respawn a second live server. Pre-fix: `/a` (busy) was the
        // LRU victim and vanished from the map, so `readiness(/a)` went `None`.
        let spawns = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&spawns);
        let spawn = move || -> Result<Client, LspError> {
            counter.fetch_add(1, Ordering::SeqCst);
            let (client_conn, server_conn) = conn_pair();
            spawn_fake_server(server_conn, || Ok(ready_rename_edit()), Vec::new());
            Ok(test_client(client_conn))
        };
        // Cap 1: acquiring a second key forces an eviction attempt.
        let pool = Arc::new(LspPool::from_spawn(
            Box::new(spawn),
            Duration::from_secs(60),
            1,
        ));
        let running = Arc::new(AtomicBool::new(false));
        let (release_tx, release_rx) = mpsc::channel::<()>();

        let p = Arc::clone(&pool);
        let run = Arc::clone(&running);
        let h = thread::spawn(move || {
            p.with_client(Path::new("/a"), "rust", |_c| {
                run.store(true, Ordering::SeqCst);
                let _ = release_rx.recv(); // hold the lease until released
                Ok::<(), LspError>(())
            })
            .expect("/a request");
        });
        while !running.load(Ordering::SeqCst) {
            thread::sleep(Duration::from_millis(1));
        }
        // /b at cap → eviction attempt must NOT evict the leased /a.
        pool.with_client(Path::new("/b"), "rust", |_c| Ok::<(), LspError>(()))
            .expect("/b request");
        assert!(
            pool.readiness(Path::new("/a"), "rust").is_some(),
            "an in-flight server must never be LRU-evicted"
        );
        release_tx.send(()).unwrap();
        h.join().unwrap();
    }

    #[test]
    fn pool_respawns_on_dead_reader_diagnostics() {
        // M (class-escape): a pooled server whose READ side is dead (read loop
        // hit EOF → diagnostics sender dropped) must surface as FATAL `Closed`,
        // not a non-fatal `DiagnosticsTimeout`. `with_client` then invalidates
        // the corpse and respawns. Pre-fix `diagnostics` mapped the
        // disconnected channel to `DiagnosticsTimeout`, so the dead server
        // stayed pooled `Ready` forever and the request failed with no respawn.
        let spawns = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&spawns);
        let spawn = move || -> Result<Client, LspError> {
            let n = counter.fetch_add(1, Ordering::SeqCst);
            let (client_conn, server_conn) = conn_pair();
            let (reader, mut w) = server_conn;
            thread::spawn(move || {
                let mut r = BufReader::new(reader);
                // Ack initialize.
                if let Ok(Some(body)) = read_frame(&mut r)
                    && let Ok(msg) = serde_json::from_slice::<Value>(&body)
                {
                    let id = msg.get("id").cloned().unwrap_or(Value::Null);
                    reply_ok(&mut w, &id, json!({"capabilities": {}}));
                }
                if n == 0 {
                    // Poisoned server: drop the WRITE side so the client's read
                    // loop hits EOF (dead reader), then keep the READ side alive
                    // draining requests so client writes still succeed.
                    drop(w);
                    while let Ok(Some(_)) = read_frame(&mut r) {}
                } else {
                    // Healthy respawn: serve diagnostics POST-barrier (as a real
                    // server's async round would land).
                    let mut last_uri = String::new();
                    while let Ok(Some(body)) = read_frame(&mut r) {
                        let Ok(msg) = serde_json::from_slice::<Value>(&body) else {
                            continue;
                        };
                        let id = msg.get("id").cloned().unwrap_or(Value::Null);
                        match msg.get("method").and_then(Value::as_str).unwrap_or("") {
                            "textDocument/didOpen" => {
                                last_uri = msg
                                    .pointer("/params/textDocument/uri")
                                    .and_then(Value::as_str)
                                    .unwrap_or("")
                                    .to_string();
                            }
                            m if m == BARRIER_METHOD => {
                                reply_err(&mut w, &id, "method not found");
                                write_frame(&mut w, &publish(&last_uri, 1, "live")).unwrap();
                            }
                            "shutdown" => reply_ok(&mut w, &id, Value::Null),
                            "exit" => break,
                            _ if !id.is_null() => reply_err(&mut w, &id, "method not found"),
                            _ => {}
                        }
                    }
                }
            });
            Ok(test_client(client_conn))
        };
        let pool = LspPool::from_spawn(Box::new(spawn), Duration::from_secs(60), 8);
        let got = pool
            .with_client_for_file(Path::new("/work/main.rs"), |c| {
                c.diagnostics("/work/main.rs", "x\n", Duration::from_secs(2))
            })
            .expect("dead-reader server must be invalidated + respawned, then succeed");
        assert!(
            got.iter().all(|d| d.message == "live"),
            "served by the healthy respawn: {got:?}"
        );
        assert_eq!(
            spawns.load(Ordering::SeqCst),
            2,
            "corpse invalidated + respawned exactly once"
        );
        assert_eq!(
            pool.readiness(Path::new("/work"), "rust"),
            Some(Readiness::Ready)
        );
    }

    #[test]
    fn pool_cell_invalidated_on_live_pool_retries_not_shutdown() {
        // MIN-2: a cell marked `Shutdown` by a concurrent evict/remove while the
        // pool is LIVE must be retried (respawned), never surfaced as the
        // terminal `PoolShutdown`. Pre-fix `ensure_ready` returned `PoolShutdown`
        // for any `Shutdown` cell, so a live-pool race spuriously failed the
        // acquire.
        let (pool, spawns) = fake_pool();
        let key = PoolKey {
            root: PathBuf::from("/work"),
            language: "rust".to_string(),
        };
        // Simulate the race outcome: a `Shutdown` reservation left mapped.
        {
            let cell = Arc::new(PooledServer::reserved());
            *lock(&cell.readiness) = Readiness::Shutdown;
            lock(&pool.servers).insert(key.clone(), cell);
        }
        pool.with_client(Path::new("/work"), "rust", |_c| Ok::<(), LspError>(()))
            .expect("live-pool cell invalidation must retry, not PoolShutdown");
        assert_eq!(
            pool.readiness(Path::new("/work"), "rust"),
            Some(Readiness::Ready)
        );
        assert_eq!(
            spawns.load(Ordering::SeqCst),
            1,
            "respawned exactly one fresh server past the invalidated cell"
        );
    }

    #[test]
    fn pool_lease_cleared_on_panic() {
        // MIN-4 (RAII lease): a panic inside the request closure must still
        // clear the lease, so the entry stays evictable. Pre-fix the lease
        // leaked `true` and pinned the server forever (evict_idle never
        // reclaimed it).
        let (pool, _) = fake_pool(); // 50ms idle TTL
        let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            pool.with_client(Path::new("/work"), "rust", |_c| -> Result<(), LspError> {
                panic!("request closure blew up");
            })
        }));
        assert!(res.is_err(), "the panic propagates out of with_client");
        assert_eq!(pool.len(), 1, "the server is still pooled after the panic");
        thread::sleep(Duration::from_millis(80));
        assert_eq!(
            pool.evict_idle(),
            1,
            "a panic-cleared lease leaves the entry evictable"
        );
    }

    #[test]
    fn evict_lru_exempts_starting_cell() {
        // MIN-4 (Starting exempt): a cell mid-handshake (`Starting`, not yet
        // leased) must be exempt from LRU eviction — evicting it strands the
        // in-flight spawn. Even though the Starting cell is the OLDER (LRU)
        // entry, the only eligible victim is the newer `Ready` one.
        let mut map: HashMap<PoolKey, Arc<PooledServer>> = HashMap::new();
        let starting = Arc::new(PooledServer::reserved()); // Starting, last_used=now
        let ready = Arc::new(PooledServer::reserved());
        *lock(&ready.readiness) = Readiness::Ready;
        *lock(&ready.last_used) = Instant::now() + Duration::from_millis(50); // newer
        let s_key = PoolKey {
            root: PathBuf::from("/s"),
            language: "rust".to_string(),
        };
        let r_key = PoolKey {
            root: PathBuf::from("/r"),
            language: "rust".to_string(),
        };
        map.insert(s_key.clone(), Arc::clone(&starting));
        map.insert(r_key.clone(), Arc::clone(&ready));

        let victim = evict_lru(&mut map).expect("the Ready cell is evictable");
        assert_eq!(
            *lock(&victim.readiness),
            Readiness::Shutdown,
            "the drained victim is marked Shutdown"
        );
        assert!(
            map.contains_key(&s_key),
            "the Starting cell must survive eviction (not stranded mid-handshake)"
        );
        assert!(!map.contains_key(&r_key), "the Ready cell was the victim");
    }

    #[test]
    fn pool_cap_overshoots_when_all_leased_then_reclaims_on_evict() {
        // MIN-5 (cap honesty): with every server leased there is no eviction
        // victim, so a new key transiently overshoots the cap. A freed lease
        // does NOT itself reclaim — the overshoot shrinks only at a later
        // eviction pass (here `evict_idle`). Locks the documented behavior.
        let spawns = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&spawns);
        let spawn = move || -> Result<Client, LspError> {
            counter.fetch_add(1, Ordering::SeqCst);
            let (client_conn, server_conn) = conn_pair();
            spawn_fake_server(server_conn, || Ok(ready_rename_edit()), Vec::new());
            Ok(test_client(client_conn))
        };
        // Cap 1, short idle TTL so evict_idle can reclaim.
        let pool = Arc::new(LspPool::from_spawn(
            Box::new(spawn),
            Duration::from_millis(30),
            1,
        ));
        let running = Arc::new(AtomicBool::new(false));
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let p = Arc::clone(&pool);
        let run = Arc::clone(&running);
        let h = thread::spawn(move || {
            p.with_client(Path::new("/a"), "rust", |_c| {
                run.store(true, Ordering::SeqCst);
                let _ = release_rx.recv(); // hold the lease
                Ok::<(), LspError>(())
            })
            .expect("/a");
        });
        while !running.load(Ordering::SeqCst) {
            thread::sleep(Duration::from_millis(1));
        }
        // /b at cap while /a is leased: no victim → overshoot to 2.
        pool.with_client(Path::new("/b"), "rust", |_c| Ok::<(), LspError>(()))
            .expect("/b");
        assert_eq!(
            pool.len(),
            2,
            "all-leased eviction found no victim → cap overshoot"
        );
        // Free /a's lease — the overshoot is NOT reclaimed by that alone.
        release_tx.send(()).unwrap();
        h.join().unwrap();
        assert_eq!(
            pool.len(),
            2,
            "a freed lease does not itself reclaim the overshoot"
        );
        // A later eviction pass reclaims once servers are idle.
        thread::sleep(Duration::from_millis(50));
        assert!(pool.evict_idle() >= 1, "evict_idle reclaims the overshoot");
        assert!(
            pool.len() <= 1,
            "back within the cap after an eviction pass"
        );
    }

    #[test]
    fn pool_close_runs_outside_map_lock() {
        // MIN-3: `close_server` (up to ~5s: shutdown RPC + child reap) must run
        // OUTSIDE the global map lock. While one server is torn down, a
        // concurrent observer (`len`/`readiness`, both map-locked) must NOT
        // block. Pre-fix closed under the map lock, stalling every observer for
        // the full teardown.
        let spawn = move || -> Result<Client, LspError> {
            let (client_conn, server_conn) = conn_pair();
            let (reader, mut w) = server_conn;
            thread::spawn(move || {
                let mut r = BufReader::new(reader);
                while let Ok(Some(body)) = read_frame(&mut r) {
                    let Ok(msg) = serde_json::from_slice::<Value>(&body) else {
                        continue;
                    };
                    let id = msg.get("id").cloned().unwrap_or(Value::Null);
                    // Only answer initialize; never answer shutdown, so
                    // `Client::close` blocks on its 2s shutdown-call timeout,
                    // modeling a slow teardown.
                    if msg.get("method").and_then(Value::as_str) == Some("initialize") {
                        reply_ok(&mut w, &id, json!({"capabilities": {}}));
                    }
                }
            });
            Ok(test_client(client_conn))
        };
        let pool = Arc::new(LspPool::from_spawn(
            Box::new(spawn),
            Duration::from_secs(60),
            8,
        ));
        pool.with_client(Path::new("/a"), "rust", |_c| Ok::<(), LspError>(()))
            .expect("/a");

        let p = Arc::clone(&pool);
        let closing = thread::spawn(move || p.shutdown()); // blocks ~2s in close
        thread::sleep(Duration::from_millis(50)); // let shutdown reach the close phase
        let probe = Instant::now();
        let _ = pool.len(); // must not block on the map lock held across close
        assert!(
            probe.elapsed() < Duration::from_millis(500),
            "an observer must not block on the map lock during teardown: {:?}",
            probe.elapsed()
        );
        closing.join().unwrap();
    }

    #[test]
    fn warm_reuse_closes_before_reopen() {
        // MIN (duplicate didOpen): a rename of the SAME file with new text
        // through one warm pooled server must `didClose` the target before
        // re-opening it (LSP forbids a duplicate didOpen); a rename with the
        // text the server already holds sends neither.
        let log: Arc<Mutex<Vec<(String, String)>>> = Arc::new(Mutex::new(Vec::new()));
        let l = Arc::clone(&log);
        let spawn = move || -> Result<Client, LspError> {
            let (client_conn, server_conn) = conn_pair();
            spawn_open_close_recorder(server_conn, Arc::clone(&l));
            Ok(test_client(client_conn))
        };
        let pool = LspPool::from_spawn(Box::new(spawn), Duration::from_secs(60), 8);
        // Three renames of the same file → same warm server (/work, rust);
        // the file's text changes once, between the first two.
        for (nn, text) in [
            ("a", "fn main() {}\n"),
            ("b", "fn main() { }\n"),
            ("c", "fn main() { }\n"),
        ] {
            pool.with_client(Path::new("/work"), "rust", |c| {
                c.rename("/work/main.rs", text, 0, 3, nn)
            })
            .expect("warm rename");
        }
        let events = log.lock().unwrap().clone();
        let target = file_uri("/work/main.rs").to_string();
        let opens: Vec<usize> = events
            .iter()
            .enumerate()
            .filter(|(_, (m, u))| m == "didOpen" && *u == target)
            .map(|(i, _)| i)
            .collect();
        let closes: Vec<usize> = events
            .iter()
            .enumerate()
            .filter(|(_, (m, u))| m == "didClose" && *u == target)
            .map(|(i, _)| i)
            .collect();
        assert_eq!(opens.len(), 2, "two texts = two didOpens: {events:?}");
        assert_eq!(closes.len(), 1, "one re-open = one didClose: {events:?}");
        assert!(
            closes.iter().any(|&c| c > opens[0] && c < opens[1]),
            "a didClose must sit between the two didOpens: {events:?}"
        );
    }

    #[test]
    fn a_session_opens_each_document_once_however_many_queries_ask_about_it() {
        // Priming reads NO_PRIME_ENV, which another test sets.
        let _guard = PRIME_ENV_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        // A real root, so a rename primes the siblings on disk: `b.rs` with
        // the text the session already holds, `c.rs` that no query names.
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let (text_a, text_b, text_c) = ("fn a() { b(); }\n", "pub fn b() {}\n", "fn c() {}\n");
        for (name, text) in [("a.rs", text_a), ("b.rs", text_b), ("c.rs", text_c)] {
            std::fs::write(root.join(name), text).unwrap();
        }
        let (a, b, c_rs) = (
            root.join("a.rs").to_string_lossy().into_owned(),
            root.join("b.rs").to_string_lossy().into_owned(),
            root.join("c.rs").to_string_lossy().into_owned(),
        );
        let (a, b) = (a.as_str(), b.as_str());

        let (client_conn, server_conn) = conn_pair();
        let log = Arc::new(Mutex::new(Vec::new()));
        spawn_open_close_recorder(server_conn, Arc::clone(&log));
        let mut c = test_client(client_conn);
        c.initialize(&file_uri(root.to_str().unwrap()).to_string())
            .unwrap();
        let probe = ReadyProbe {
            path: a,
            content: text_a,
            line: 0,
            character: 9,
        };
        for _ in 0..3 {
            c.definition(a, text_a, 0, 9).unwrap();
            c.type_definition(a, text_a, 0, 9).unwrap();
            c.prepare_call_hierarchy(a, text_a, 0, 3).unwrap();
            c.prepare_type_hierarchy(a, text_a, 0, 3).unwrap();
            c.await_ready(a, text_a, 0, 9).unwrap();
            assert_eq!(c.await_ready_by(&[probe]).unwrap(), 0);
            c.hover(b, text_b, 0, 7).unwrap();
            c.implementation(b, text_b, 0, 7).unwrap();
            c.definition(b, text_b, 0, 7).unwrap();
            // Pull diagnostics HOLD the document open: the answer is bound to
            // the request, so no fresh publish is needed and none is sent.
            c.pull_diagnostics(b, text_b).unwrap();
            // Priming opens `c.rs` once; `b.rs` is already held with its disk
            // text, so priming sends nothing for it.
            c.rename(a, text_a, 0, 3, "renamed").unwrap();
        }
        // The shutdown round-trip orders after every notification above.
        c.close().unwrap();
        let events = log.lock().unwrap().clone();
        assert_eq!(
            events,
            vec![
                ("didOpen".to_string(), file_uri(a).to_string()),
                ("didOpen".to_string(), file_uri(b).to_string()),
                ("didOpen".to_string(), file_uri(&c_rs).to_string()),
            ],
            "one didOpen per document per session, and no didClose"
        );
    }

    #[test]
    #[ignore = "real language servers: BAGE_LSP_REAL_TEST=1 cargo test --lib -- --ignored"]
    fn warm_real_server_double_rename() {
        // Real-server tier (rust-analyzer): render two renames through ONE
        // pooled server, proving the warm-reuse didOpen/didClose handshake
        // keeps a real server usable. `#[ignore]`d, so a default run reports
        // it as ignored; selected, a missing opt-in or server FAILS.
        assert!(
            std::env::var("BAGE_LSP_REAL_TEST").ok().as_deref() == Some("1"),
            "the real-server tier needs BAGE_LSP_REAL_TEST=1 (and rust-analyzer on PATH)"
        );
        assert!(
            command_on_path("rust-analyzer"),
            "the real-server tier needs rust-analyzer on PATH"
        );
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(
            root.join("Cargo.toml"),
            "[package]\nname=\"t\"\nversion=\"0.0.0\"\nedition=\"2021\"\n",
        )
        .unwrap();
        std::fs::create_dir_all(root.join("src")).unwrap();
        let main_rs = root.join("src/main.rs");
        std::fs::write(
            &main_rs,
            "fn helper() -> i32 { 1 }\nfn main() { let _ = helper(); }\n",
        )
        .unwrap();

        let pool = LspPool::new(vec!["rust-analyzer".to_string()]);
        let root_key = root.join("src");
        let content = std::fs::read_to_string(&main_rs).unwrap();
        // Two renames of `helper` through one warm server (same root+lang).
        for new_name in ["renamed_one", "renamed_two"] {
            let we = pool
                .with_client(&root_key, "rust", |c| {
                    c.rename(main_rs.to_str().unwrap(), &content, 0, 3, new_name)
                })
                .expect("warm real rename");
            assert!(
                workspace_edit_has_changes(&we),
                "rust-analyzer must resolve the rename"
            );
        }
    }

    /// Records `("didOpen"|"didClose", uri)` for every such notification, plus
    /// answers initialize/rename/shutdown — the observation spy for the
    /// warm-reuse didClose-before-reopen assertion.
    fn spawn_open_close_recorder(
        server_conn: (PipeReader, PipeWriter),
        log: Arc<Mutex<Vec<(String, String)>>>,
    ) {
        let (reader, mut w) = server_conn;
        thread::spawn(move || {
            let mut r = BufReader::new(reader);
            while let Ok(Some(body)) = read_frame(&mut r) {
                let Ok(msg) = serde_json::from_slice::<Value>(&body) else {
                    continue;
                };
                let id = msg.get("id").cloned().unwrap_or(Value::Null);
                let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
                match method {
                    "initialize" => reply_ok(
                        &mut w,
                        &id,
                        json!({"capabilities": {
                            "hoverProvider": true,
                            "implementationProvider": true,
                            "typeHierarchyProvider": true,
                            "diagnosticProvider": {
                                "interFileDependencies": false,
                                "workspaceDiagnostics": false,
                            },
                        }}),
                    ),
                    "textDocument/didOpen" | "textDocument/didClose" => {
                        if let Some(uri) = msg
                            .pointer("/params/textDocument/uri")
                            .and_then(Value::as_str)
                        {
                            let m = method.trim_start_matches("textDocument/").to_string();
                            log.lock().unwrap().push((m, uri.to_string()));
                        }
                    }
                    "textDocument/rename" => reply_ok(&mut w, &id, ready_rename_edit()),
                    // A location in a file no query opens, so a readiness
                    // probe passes on its first answer.
                    "textDocument/definition" => reply_ok(
                        &mut w,
                        &id,
                        json!({
                            "uri": "file:///elsewhere/z.rs",
                            "range": {
                                "start": {"line": 0, "character": 0},
                                "end": {"line": 0, "character": 1},
                            },
                        }),
                    ),
                    "textDocument/diagnostic" => {
                        reply_ok(&mut w, &id, json!({"kind": "full", "items": []}))
                    }
                    "textDocument/typeDefinition"
                    | "textDocument/implementation"
                    | "textDocument/hover"
                    | "textDocument/prepareCallHierarchy"
                    | "textDocument/prepareTypeHierarchy" => reply_ok(&mut w, &id, Value::Null),
                    "shutdown" => reply_ok(&mut w, &id, Value::Null),
                    "exit" => break,
                    _ if !id.is_null() => reply_err(&mut w, &id, "method not found"),
                    _ => {}
                }
            }
        });
    }

    #[test]
    fn did_close_sends_only_for_an_open_document() {
        let (client_conn, server_conn) = conn_pair();
        let log = Arc::new(Mutex::new(Vec::new()));
        spawn_open_close_recorder(server_conn, Arc::clone(&log));
        let mut c = test_client(client_conn);
        assert!(
            !c.did_close("/work/a.rs").unwrap(),
            "never opened: nothing to close"
        );
        c.did_open("/work/a.rs", "fn a() {}").unwrap();
        assert!(c.did_close("/work/a.rs").unwrap());
        assert!(!c.did_close("/work/a.rs").unwrap(), "already closed");
        // The shutdown round-trip orders after every notification above, so the
        // recorder has seen them all once it returns.
        c.close().unwrap();
        let uri = file_uri("/work/a.rs").to_string();
        assert_eq!(
            *log.lock().unwrap(),
            vec![
                ("didOpen".to_string(), uri.clone()),
                ("didClose".to_string(), uri)
            ],
            "exactly one balanced open/close pair on the wire"
        );
    }

    /// Whether `program` resolves on `PATH` (real-server test gating).
    fn command_on_path(program: &str) -> bool {
        std::process::Command::new(program)
            .arg("--version")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok()
    }

    #[test]
    fn pool_is_send_and_sync() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<LspPool>();
    }

    /// Reports whether `pid` is a live process, via `kill -0` (POSIX; no extra
    /// dependency). A missing `kill` yields `false`, which the caller's
    /// pre-drop assert converts into a loud failure rather than a false pass.
    fn pid_alive(pid: u32) -> bool {
        std::process::Command::new("kill")
            .args(["-0", &pid.to_string()])
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
    }

    // ---- DL-63 round-4 rulings ----

    #[test]
    fn rename_fatal_fast_on_dead_reader() {
        // DL-63 #2: a HALF-DEAD server (stdout EOF while the pending map is
        // empty) must make the next rename fail FATAL (`Closed`) immediately via
        // the persistent reader-dead flag — never write into the corpse and burn
        // the rename deadline returning a non-fatal `RenameDeadline`.
        let (client_conn, server_conn) = conn_pair();
        let (reader, mut w) = server_conn;
        thread::spawn(move || {
            let mut r = BufReader::new(reader);
            // Ack initialize, then DROP the write side (client read loop hits EOF
            // = half-dead) while still draining reads so client writes succeed.
            if let Ok(Some(body)) = read_frame(&mut r)
                && let Ok(msg) = serde_json::from_slice::<Value>(&body)
            {
                let id = msg.get("id").cloned().unwrap_or(Value::Null);
                reply_ok(&mut w, &id, json!({"capabilities": {}}));
            }
            drop(w);
            while let Ok(Some(_)) = read_frame(&mut r) {}
        });
        let mut c = test_client(client_conn);
        c.call_timeout = Duration::from_millis(50);
        c.initialize("file:///work").unwrap();
        // Deterministic: wait until the read loop observed EOF and set `dead`.
        for _ in 0..2000 {
            if c.dead.load(Ordering::Acquire) {
                break;
            }
            thread::sleep(Duration::from_millis(1));
        }
        assert!(
            c.dead.load(Ordering::Acquire),
            "reader-dead flag set on EOF"
        );
        let started = Instant::now();
        let err = c
            .rename("/work/main.rs", "fn main() {}\n", 0, 3, "renamed")
            .unwrap_err();
        assert!(
            is_fatal_transport(&err),
            "half-dead rename surfaces FATAL, never RenameDeadline: {err}"
        );
        assert!(
            started.elapsed() < Duration::from_millis(500),
            "must fail fast via the dead flag, never burn the deadline: {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn pool_respawns_on_dead_reader_rename() {
        // DL-63 #2 (pool leg): a warm server whose READ side died (half-dead)
        // must make the next rename FATAL so `with_client` invalidates + respawns
        // — never a non-fatal RenameDeadline leaving the corpse pooled `Ready`.
        let spawns = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&spawns);
        let spawn = move || -> Result<Client, LspError> {
            let n = counter.fetch_add(1, Ordering::SeqCst);
            let (client_conn, server_conn) = conn_pair();
            let (reader, mut w) = server_conn;
            thread::spawn(move || {
                let mut r = BufReader::new(reader);
                if let Ok(Some(body)) = read_frame(&mut r)
                    && let Ok(msg) = serde_json::from_slice::<Value>(&body)
                {
                    let id = msg.get("id").cloned().unwrap_or(Value::Null);
                    reply_ok(&mut w, &id, json!({"capabilities": {}}));
                }
                if n == 0 {
                    drop(w); // half-dead: read loop hits EOF
                    while let Ok(Some(_)) = read_frame(&mut r) {}
                } else {
                    while let Ok(Some(body)) = read_frame(&mut r) {
                        let Ok(msg) = serde_json::from_slice::<Value>(&body) else {
                            continue;
                        };
                        let id = msg.get("id").cloned().unwrap_or(Value::Null);
                        match msg.get("method").and_then(Value::as_str).unwrap_or("") {
                            "textDocument/rename" => reply_ok(&mut w, &id, ready_rename_edit()),
                            "shutdown" => reply_ok(&mut w, &id, Value::Null),
                            "exit" => break,
                            _ if !id.is_null() => reply_err(&mut w, &id, "method not found"),
                            _ => {}
                        }
                    }
                }
            });
            let mut c = test_client(client_conn);
            c.call_timeout = Duration::from_millis(50); // bound the racy first call
            Ok(c)
        };
        let pool = LspPool::from_spawn(Box::new(spawn), Duration::from_secs(60), 8);
        let we = pool
            .with_client_for_file(Path::new("/work/main.rs"), |c| {
                c.rename("/work/main.rs", "fn main() {}\n", 0, 3, "renamed")
            })
            .expect("dead-reader rename invalidated + respawned, then succeeds");
        assert!(workspace_edit_has_changes(&we));
        assert_eq!(
            spawns.load(Ordering::SeqCst),
            2,
            "corpse invalidated + respawned exactly once"
        );
    }

    /// Emits a version-LESS empty "clear" publish for `uri` — the spec-shaped
    /// notification a server sends on `didClose`, ordered ahead of a warm
    /// re-open's real round on the FIFO channel.
    fn clear_publish(w: &mut PipeWriter, uri: &str) {
        write_frame(
            w,
            &json!({
                "jsonrpc": "2.0",
                "method": "textDocument/publishDiagnostics",
                "params": { "uri": uri, "diagnostics": [] },
            }),
        )
        .unwrap();
    }

    #[test]
    fn diagnostics_probe_s2_rename_interleaved_warm_false_clean() {
        // PROBE S2 (DL-64 #1) — the shape the botched lazy 1-clear counter left
        // ALIVE: diagnostics → rename → diagnostics. Both the rename's didClose
        // AND the second diagnostics' didClose emit a version-less "clear", so TWO
        // clears are outstanding ahead of the re-open's real "boom" round. The
        // barrier drains ALL pre-barrier publishes (both clears) by ORDER and
        // returns the post-barrier "boom". Pre-fix drained exactly ONE clear and
        // returned the second as a false-clean `[]` — this test would FAIL then.
        let (client_conn, server_conn) = conn_pair();
        let (reader, mut w) = server_conn;
        thread::spawn(move || {
            let mut r = BufReader::new(reader);
            let mut last_uri = String::new();
            while let Ok(Some(body)) = read_frame(&mut r) {
                let Ok(msg) = serde_json::from_slice::<Value>(&body) else {
                    continue;
                };
                let id = msg.get("id").cloned().unwrap_or(Value::Null);
                match msg.get("method").and_then(Value::as_str).unwrap_or("") {
                    "initialize" => reply_ok(&mut w, &id, json!({"capabilities": {}})),
                    "textDocument/didClose" => {
                        if let Some(uri) = msg
                            .pointer("/params/textDocument/uri")
                            .and_then(Value::as_str)
                        {
                            clear_publish(&mut w, uri);
                        }
                    }
                    "textDocument/didOpen" => {
                        last_uri = msg
                            .pointer("/params/textDocument/uri")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string();
                    }
                    "textDocument/rename" => reply_ok(&mut w, &id, ready_rename_edit()),
                    m if m == BARRIER_METHOD => {
                        reply_err(&mut w, &id, "method not found");
                        // Authoritative round lands POST-barrier.
                        write_frame(&mut w, &publish(&last_uri, 1, "boom")).unwrap();
                    }
                    "shutdown" => reply_ok(&mut w, &id, Value::Null),
                    "exit" => break,
                    _ if !id.is_null() => reply_err(&mut w, &id, "method not found"),
                    _ => {}
                }
            }
        });
        let mut c = test_client(client_conn);
        c.initialize("file:///work").unwrap();
        // Cold: no prior didClose → no clear → post-barrier "boom".
        let cold = c
            .diagnostics("/work/main.rs", "x\n", Duration::from_secs(2))
            .unwrap();
        assert_eq!(
            cold.iter().map(|d| d.message.as_str()).collect::<Vec<_>>(),
            vec!["boom"],
            "cold open returns the real error"
        );
        // Interleaved rename with new text re-opens (its didClose emits
        // clear #1).
        let _ = c.rename("/work/main.rs", "y\n", 0, 0, "renamed").unwrap();
        // Warm re-open: its didClose emits clear #2. TWO clears now precede
        // "boom". Order-based drain must return "boom", never a false-clean [].
        let warm = c
            .diagnostics("/work/main.rs", "x\n", Duration::from_secs(2))
            .unwrap();
        assert_eq!(
            warm.iter().map(|d| d.message.as_str()).collect::<Vec<_>>(),
            vec!["boom"],
            "warm re-open past a rename must drain BOTH clears and return boom, not a false-clean []"
        );
        let _ = c.close();
    }

    #[test]
    fn diagnostics_probe_s1_no_clear_versionless_clean() {
        // PROBE S1 (DL-64 #1) — the shape the botched counter REGRESSED: a server
        // that sends NO didClose clear and publishes a genuinely clean file as a
        // version-LESS empty round. That clean publish arrives POST-barrier and
        // must return `Ok([])`. Pre-fix mis-drained the version-less empty publish
        // as if it were a "clear" on the warm path → false `DiagnosticsTimeout`.
        let (client_conn, server_conn) = conn_pair();
        let (reader, mut w) = server_conn;
        thread::spawn(move || {
            let mut r = BufReader::new(reader);
            let mut last_uri = String::new();
            while let Ok(Some(body)) = read_frame(&mut r) {
                let Ok(msg) = serde_json::from_slice::<Value>(&body) else {
                    continue;
                };
                let id = msg.get("id").cloned().unwrap_or(Value::Null);
                match msg.get("method").and_then(Value::as_str).unwrap_or("") {
                    "initialize" => reply_ok(&mut w, &id, json!({"capabilities": {}})),
                    // No didClose clear: this server simply never emits one.
                    "textDocument/didOpen" => {
                        last_uri = msg
                            .pointer("/params/textDocument/uri")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string();
                    }
                    m if m == BARRIER_METHOD => {
                        reply_err(&mut w, &id, "method not found");
                        // Genuinely clean file: version-LESS empty round, post-barrier.
                        clear_publish(&mut w, &last_uri);
                    }
                    "shutdown" => reply_ok(&mut w, &id, Value::Null),
                    "exit" => break,
                    _ if !id.is_null() => reply_err(&mut w, &id, "method not found"),
                    _ => {}
                }
            }
        });
        let mut c = test_client(client_conn);
        c.initialize("file:///work").unwrap();
        // Cold: the version-less clean publish is post-barrier → Ok([]).
        let cold = c
            .diagnostics("/work/main.rs", "x\n", Duration::from_secs(2))
            .unwrap();
        assert!(cold.is_empty(), "cold clean file returns Ok([]): {cold:?}");
        // Warm re-open: still Ok([]) — the version-less empty publish is the
        // authoritative post-barrier answer, never mis-drained into a timeout.
        let warm = c
            .diagnostics("/work/main.rs", "x\n", Duration::from_secs(2))
            .unwrap();
        assert!(
            warm.is_empty(),
            "warm clean file returns Ok([]), never a false DiagnosticsTimeout: {warm:?}"
        );
        let _ = c.close();
    }

    #[test]
    fn pool_reclaims_overshoot_on_next_new_key_acquire() {
        // DL-63 #1 (MIN-5 real eviction): after an all-leased overshoot (cap 1 →
        // len 2), the NEXT new-key acquire must LOOP-evict back under the cap.
        // The prior evict-one-insert-one was net-zero and pinned the pool at 2.
        let spawns = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&spawns);
        let spawn = move || -> Result<Client, LspError> {
            counter.fetch_add(1, Ordering::SeqCst);
            let (client_conn, server_conn) = conn_pair();
            spawn_fake_server(server_conn, || Ok(ready_rename_edit()), Vec::new());
            Ok(test_client(client_conn))
        };
        // Long idle TTL so evict_idle is NOT what reclaims (isolate the
        // new-key-acquire reclaim path).
        let pool = Arc::new(LspPool::from_spawn(
            Box::new(spawn),
            Duration::from_secs(60),
            1,
        ));
        let running = Arc::new(AtomicBool::new(false));
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let p = Arc::clone(&pool);
        let run = Arc::clone(&running);
        let h = thread::spawn(move || {
            p.with_client(Path::new("/a"), "rust", |_c| {
                run.store(true, Ordering::SeqCst);
                let _ = release_rx.recv(); // hold the lease
                Ok::<(), LspError>(())
            })
            .expect("/a");
        });
        while !running.load(Ordering::SeqCst) {
            thread::sleep(Duration::from_millis(1));
        }
        // /b at cap while /a leased → no victim → overshoot to 2.
        pool.with_client(Path::new("/b"), "rust", |_c| Ok::<(), LspError>(()))
            .expect("/b");
        assert_eq!(pool.len(), 2, "all-leased overshoot");
        // Free /a's lease; both /a and /b now idle+Ready+unleased.
        release_tx.send(()).unwrap();
        h.join().unwrap();
        assert_eq!(pool.len(), 2, "a freed lease alone does not reclaim");
        // A new-key acquire at cap must loop-evict BOTH stale servers → len 1.
        pool.with_client(Path::new("/c"), "rust", |_c| Ok::<(), LspError>(()))
            .expect("/c");
        assert_eq!(
            pool.len(),
            1,
            "new-key acquire loop-evicts the overshoot back under the cap"
        );
        assert!(pool.readiness(Path::new("/c"), "rust").is_some());
    }

    #[test]
    fn lease_counter_survives_same_key_handoff() {
        // DL-63 #4: the lease is a COUNTER, so one request's release cannot
        // un-pin another's in-flight lease on the SAME cell (the bool-stomp: T1
        // drop clearing T2's lease and letting a busy server be evicted).
        let (pool, _) = fake_pool();
        pool_rename(&pool, "/a", "/a/main.rs"); // establish the /a cell
        let key = PoolKey {
            root: PathBuf::from("/a"),
            language: "rust".to_string(),
        };
        let cell = lock(&pool.servers).get(&key).cloned().unwrap();
        // Two overlapping leases (a same-key handoff): T1 and T2.
        *lock(&cell.leases) += 1;
        *lock(&cell.leases) += 1;
        assert!(!evictable(&cell), "two leases pin the cell");
        // T1 releases via a guard drop — must NOT un-pin T2.
        drop(LeaseGuard(Arc::clone(&cell)));
        assert_eq!(
            *lock(&cell.leases),
            1,
            "T1's release leaves T2's lease intact (counter, not a stomped bool)"
        );
        assert!(
            !evictable(&cell),
            "still leased by T2 — never un-pinned by T1"
        );
        {
            let mut map = lock(&pool.servers);
            assert!(
                evict_lru(&mut map).is_none(),
                "a still-leased cell is never an LRU victim"
            );
        }
        // T2 releases — now fully idle and evictable.
        drop(LeaseGuard(Arc::clone(&cell)));
        assert_eq!(*lock(&cell.leases), 0);
        assert!(evictable(&cell), "both released → evictable");
    }

    #[test]
    fn pool_shutdown_during_init_surfaces_poolshutdown() {
        // DL-63 #5: shutdown racing in DURING a slow handshake must not resurrect
        // a live server into a terminal pool. ensure_ready re-checks `closed`
        // after init: it closes the freshly-spawned client and surfaces
        // PoolShutdown, never installing it `Ready`.
        let alive = Arc::new(AtomicBool::new(false));
        let started = Arc::new(AtomicBool::new(false));
        let release = Arc::new(AtomicBool::new(false));
        let av = Arc::clone(&alive);
        let st = Arc::clone(&started);
        let rl = Arc::clone(&release);
        let spawn = move || -> Result<Client, LspError> {
            let (client_conn, server_conn) = conn_pair();
            let (reader, mut w) = server_conn;
            let av = Arc::clone(&av);
            let st = Arc::clone(&st);
            let rl = Arc::clone(&rl);
            av.store(true, Ordering::SeqCst);
            thread::spawn(move || {
                let mut r = BufReader::new(reader);
                while let Ok(Some(body)) = read_frame(&mut r) {
                    let Ok(msg) = serde_json::from_slice::<Value>(&body) else {
                        continue;
                    };
                    let id = msg.get("id").cloned().unwrap_or(Value::Null);
                    match msg.get("method").and_then(Value::as_str).unwrap_or("") {
                        "initialize" => {
                            st.store(true, Ordering::SeqCst); // announce mid-handshake
                            while !rl.load(Ordering::SeqCst) {
                                thread::sleep(Duration::from_millis(1));
                            }
                            reply_ok(&mut w, &id, json!({"capabilities": {}}));
                        }
                        "shutdown" => reply_ok(&mut w, &id, Value::Null),
                        "exit" => break,
                        _ if !id.is_null() => reply_err(&mut w, &id, "method not found"),
                        _ => {}
                    }
                }
                av.store(false, Ordering::SeqCst); // torn down (client closed it)
            });
            Ok(test_client(client_conn))
        };
        let pool = Arc::new(LspPool::from_spawn(
            Box::new(spawn),
            Duration::from_secs(60),
            8,
        ));
        let p = Arc::clone(&pool);
        let h = thread::spawn(move || {
            p.with_client(Path::new("/work"), "rust", |_c| Ok::<(), LspError>(()))
        });
        while !started.load(Ordering::SeqCst) {
            thread::sleep(Duration::from_millis(1));
        }
        pool.shutdown(); // terminal WHILE init is stalled
        release.store(true, Ordering::SeqCst); // let init complete
        let res = h.join().unwrap();
        assert!(
            matches!(res, Err(LspError::PoolShutdown)),
            "install into a terminal pool must surface PoolShutdown, got {res:?}"
        );
        for _ in 0..400 {
            if !alive.load(Ordering::SeqCst) {
                break;
            }
            thread::sleep(Duration::from_millis(5));
        }
        assert!(
            !alive.load(Ordering::SeqCst),
            "the mid-handshake client is closed, never resurrected into the terminal pool"
        );
        assert!(
            pool.readiness(Path::new("/work"), "rust").is_none(),
            "no Ready cell survives in the terminal pool"
        );
    }

    #[test]
    fn pool_cell_invalidated_on_live_pool_never_lies_poolshutdown() {
        // DL-64 #4: a poisoner keeps a `Shutdown` cell mapped so every acquire
        // sees an invalidated reservation; the pool is NEVER closed. On retry
        // exhaustion the honest outcome is the retry signal itself
        // (`CellInvalidated`) — there is no underlying fatal transport error to
        // surface here — and NEVER `PoolShutdown`, which would falsely claim a
        // LIVE pool is terminal (the lie the old code codified). `Ok` when a
        // window let the install land.
        let (pool, _) = fake_pool();
        let pool = Arc::new(pool);
        let key = PoolKey {
            root: PathBuf::from("/work"),
            language: "rust".to_string(),
        };
        let stop = Arc::new(AtomicBool::new(false));
        let p = Arc::clone(&pool);
        let k = key.clone();
        let sp = Arc::clone(&stop);
        let poisoner = thread::spawn(move || {
            while !sp.load(Ordering::SeqCst) {
                {
                    let mut map = lock(&p.servers);
                    let needs = match map.get(&k) {
                        Some(c) => *lock(&c.readiness) != Readiness::Shutdown,
                        None => true,
                    };
                    if needs {
                        let cell = Arc::new(PooledServer::reserved());
                        *lock(&cell.readiness) = Readiness::Shutdown;
                        map.insert(k.clone(), cell);
                    }
                }
                thread::yield_now();
            }
        });
        for _ in 0..200 {
            match pool.with_client(Path::new("/work"), "rust", |_c| Ok::<(), LspError>(())) {
                Ok(()) | Err(LspError::CellInvalidated) => {}
                Err(LspError::PoolShutdown) => {
                    panic!("live pool must never surface PoolShutdown (the lie DL-64 #4 fixes)")
                }
                Err(e) => panic!("unexpected error surfaced: {e}"),
            }
        }
        stop.store(true, Ordering::SeqCst);
        poisoner.join().unwrap();
    }

    #[test]
    fn call_after_reader_eof_never_burns_timeout() {
        // DL-64 #2 (dead-flag TOCTOU): if the read loop sets `dead` and DRAINS the
        // pending map between call's top-of-fn check and its pending-insert, the
        // freshly-inserted waiter is unreachable by that drain. Against a HALF-dead
        // transport (read side EOF, write side still accepting) the write then
        // succeeds and a bare `recv_timeout` would burn the FULL call timeout and
        // return a non-fatal `Timeout`. The post-insert re-check must fail FATAL
        // fast. Stressed to hit the narrow window.
        for _ in 0..300 {
            let (client_conn, server_conn) = conn_pair();
            let (reader, w) = server_conn;
            // Half-dead server: keep the READ side draining (client writes still
            // succeed) but drop the WRITE side so the client read loop hits EOF.
            let sr = thread::spawn(move || {
                let mut r = BufReader::new(reader);
                drop(w);
                while let Ok(Some(_)) = read_frame(&mut r) {}
            });
            let mut c = test_client(client_conn); // call_timeout = 2s
            // Bias toward the TOCTOU ordering: let the read loop process EOF
            // (set dead + drain) before the insert lands.
            thread::yield_now();
            let start = Instant::now();
            let err = c
                .call("ping", Value::Null, Duration::from_secs(2))
                .unwrap_err();
            assert!(
                matches!(err, LspError::Closed { .. } | LspError::Io(_)),
                "half-dead transport must fail FATAL, got {err}"
            );
            assert!(
                start.elapsed() < Duration::from_millis(500),
                "must fail fast, never burn the call timeout: {:?}",
                start.elapsed()
            );
            drop(c); // closes the write side → server read loop EOFs → thread exits
            sr.join().unwrap();
        }
    }

    #[test]
    fn ensure_ready_rechecks_membership_before_install() {
        // DL-64 #3: a concurrent evict/remove that UNMAPS this reservation during
        // a slow handshake must make ensure_ready surface the retryable
        // `CellInvalidated` and orderly-close the fresh client — never install a
        // live client into a cell absent from the map (a stranded/orphaned server
        // a request would then run against). `with_client` heals via a respawn;
        // the second (uninterfered) handshake installs and serves. Pre-fix (bare
        // closed-check, no membership check) installed the orphan → ONE spawn and
        // no Ready cell left mapped.
        let spawns = Arc::new(AtomicUsize::new(0));
        let started = Arc::new(AtomicBool::new(false));
        let release = Arc::new(AtomicBool::new(false));
        let sc = Arc::clone(&spawns);
        let st = Arc::clone(&started);
        let rl = Arc::clone(&release);
        let spawn = move || -> Result<Client, LspError> {
            let n = sc.fetch_add(1, Ordering::SeqCst);
            let (client_conn, server_conn) = conn_pair();
            spawn_fake_server(server_conn, || Ok(ready_rename_edit()), Vec::new());
            if n == 0 {
                // First handshake: announce, then stall so the test can unmap the
                // reservation before the install.
                st.store(true, Ordering::SeqCst);
                while !rl.load(Ordering::SeqCst) {
                    thread::sleep(Duration::from_millis(1));
                }
            }
            Ok(test_client(client_conn))
        };
        let pool = Arc::new(LspPool::from_spawn(
            Box::new(spawn),
            Duration::from_secs(60),
            8,
        ));
        let key = PoolKey {
            root: PathBuf::from("/work"),
            language: "rust".to_string(),
        };
        let p = Arc::clone(&pool);
        let h = thread::spawn(move || {
            p.with_client(Path::new("/work"), "rust", |_c| Ok::<(), LspError>(()))
        });
        while !started.load(Ordering::SeqCst) {
            thread::sleep(Duration::from_millis(1));
        }
        // Unmap the reservation mid-handshake (a concurrent evict/remove on a
        // still-LIVE pool).
        {
            let mut map = lock(&pool.servers);
            map.remove(&key);
        }
        release.store(true, Ordering::SeqCst);
        let res = h.join().unwrap();
        assert!(res.is_ok(), "with_client heals via respawn: {res:?}");
        assert_eq!(
            spawns.load(Ordering::SeqCst),
            2,
            "the unmapped first handshake must NOT install; a respawn serves"
        );
        assert_eq!(
            pool.readiness(Path::new("/work"), "rust"),
            Some(Readiness::Ready),
            "the healed respawn is installed Ready and mapped"
        );
    }

    // ---- code-navigation query surface ----

    /// A scripted server for the query methods: `on_request` answers a
    /// (method, params) pair with `Some(Ok(result))` / `Some(Err(message))`, or
    /// `None` to fall through to the built-in lifecycle replies. Requests are
    /// recorded so a test can assert HOW MANY attempts a query made — the
    /// evidence that a no-result answer is taken at face value instead of
    /// retried as not-ready.
    fn spawn_query_server(
        server_conn: (PipeReader, PipeWriter),
        mut on_request: impl FnMut(&str, &Value) -> Option<Result<Value, String>> + Send + 'static,
    ) -> Arc<Mutex<Vec<String>>> {
        let log = Arc::new(Mutex::new(Vec::<String>::new()));
        let sink = Arc::clone(&log);
        let (reader, mut w) = server_conn;
        thread::spawn(move || {
            let mut r = BufReader::new(reader);
            while let Ok(Some(body)) = read_frame(&mut r) {
                let Ok(msg) = serde_json::from_slice::<Value>(&body) else {
                    continue;
                };
                let id = msg.get("id").cloned().unwrap_or(Value::Null);
                let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
                let params = msg.get("params").cloned().unwrap_or(Value::Null);
                lock(&sink).push(method.to_string());
                match on_request(method, &params) {
                    Some(Ok(result)) => reply_ok(&mut w, &id, result),
                    Some(Err(message)) => reply_err(&mut w, &id, &message),
                    None => match method {
                        "initialize" => reply_ok(&mut w, &id, json!({"capabilities": {}})),
                        "shutdown" => reply_ok(&mut w, &id, Value::Null),
                        "exit" => break,
                        _ if !id.is_null() => reply_err(&mut w, &id, "method not found"),
                        _ => {}
                    },
                }
            }
        });
        log
    }

    fn query_client(conn: (PipeReader, PipeWriter)) -> Client {
        let mut c = test_client(conn);
        c.query_retry = Duration::from_millis(5);
        c.query_deadline = Duration::from_millis(200);
        c
    }

    fn count(log: &Arc<Mutex<Vec<String>>>, method: &str) -> usize {
        lock(log).iter().filter(|m| m.as_str() == method).count()
    }

    #[test]
    fn position_at_inverts_byte_offset() {
        // (name, src, byte, want line, want character)
        let cases: &[(&str, &str, usize, u32, u32)] = &[
            ("line start", "abc\ndef\n", 4, 1, 0),
            ("mid line", "abc\ndef\n", 6, 1, 2),
            ("line end", "abc\ndef\n", 3, 0, 3),
            ("eof", "abc\ndef\n", 8, 2, 0),
            ("past eof clamps", "abc\n", 99, 1, 0),
            ("astral pair counts two", "a😀b", 5, 0, 3),
            ("before astral", "a😀b", 1, 0, 1),
            ("inside astral rounds down", "a😀b", 3, 0, 1),
            ("bmp multibyte", "aéb", 3, 0, 2),
        ];
        for (name, src, byte, want_line, want_ch) in cases {
            let got = position_at(src.as_bytes(), *byte).unwrap_or_else(|e| panic!("{name}: {e}"));
            assert_eq!(got, (*want_line, *want_ch), "{name}");
        }
    }

    #[test]
    fn position_at_round_trips_through_byte_offset() {
        let src = "fn main() {\n    let 😀 = héllo;\n}\n";
        for byte in 0..=src.len() {
            if !src.is_char_boundary(byte) {
                continue;
            }
            let (line, ch) = position_at(src.as_bytes(), byte).unwrap();
            assert_eq!(
                byte_offset(src.as_bytes(), line, ch).unwrap(),
                byte,
                "byte {byte} → ({line},{ch}) → back"
            );
        }
    }

    /// Both answers as comparable text: a value, or the malformed byte.
    fn shown<T: std::fmt::Debug>(r: Result<T, LspError>) -> String {
        match r {
            Ok(v) => format!("{v:?}"),
            Err(LspError::MalformedUtf8(at)) => format!("malformed@{at}"),
            Err(e) => panic!("unexpected error {e}"),
        }
    }

    #[test]
    fn text_index_agrees_with_the_walking_conversions_on_any_bytes() {
        // Pieces covering every width a position counts differently in UTF-8
        // and UTF-16, line breaks, and the malformed shapes: a lone
        // continuation byte, a truncated sequence, a byte UTF-8 never uses.
        let pieces: [&[u8]; 9] = [
            b"a",
            b"xyz",
            b"\n",
            "é".as_bytes(),
            "中".as_bytes(),
            "😀".as_bytes(),
            b"\x80",
            b"\xE2\x82",
            b"\xFF",
        ];
        let mut state = 0x9E37_79B9_7F4A_7C15u64;
        let mut next = || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        for round in 0..400 {
            let mut src = Vec::new();
            for _ in 0..next() % 24 {
                src.extend_from_slice(pieces[(next() % pieces.len() as u64) as usize]);
            }
            // Half the rounds stay valid UTF-8, so the error-free paths are
            // exercised as often as the error paths.
            if round % 2 == 0 {
                src = String::from_utf8_lossy(&src).into_owned().into_bytes();
            }
            let index = TextIndex::new(&src);
            for byte in 0..=src.len() + 2 {
                assert_eq!(
                    shown(index.position_at(byte)),
                    shown(position_at(&src, byte)),
                    "position_at({byte}) over {src:?}"
                );
            }
            let lines = src.iter().filter(|b| **b == b'\n').count() as u32;
            for line in 0..=lines + 1 {
                for character in 0..=src.len() as u32 + 3 {
                    assert_eq!(
                        shown(index.byte_offset(line, character)),
                        shown(byte_offset(&src, line, character)),
                        "byte_offset({line}, {character}) over {src:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn text_index_places_every_position_of_a_long_line_in_linear_time() {
        // One 5 MB line with a wide char every 64 bytes: the walking
        // conversion would read up to the whole line per position.
        let unit = format!("{}é", "x".repeat(62));
        let line = unit.repeat(5_000_000 / unit.len());
        let started = std::time::Instant::now();
        let index = TextIndex::new(line.as_bytes());
        let mut last = 0;
        for byte in (0..line.len()).step_by(61) {
            let (row, character) = index.position_at(byte).unwrap();
            assert_eq!(row, 0);
            assert!(character >= last);
            last = character;
            assert_eq!(
                index.byte_offset(row, character).unwrap(),
                if line.is_char_boundary(byte) {
                    byte
                } else {
                    byte - 1
                }
            );
        }
        let took = started.elapsed();
        assert!(
            took < std::time::Duration::from_secs(1),
            "{} positions on one 5 MB line took {took:?}",
            line.len() / 61
        );
    }

    #[test]
    fn definition_returns_array_locations() {
        let (client_conn, server_conn) = conn_pair();
        spawn_query_server(server_conn, |method, _| match method {
            "textDocument/definition" => Some(Ok(json!([{
                "uri": "file:///work/other%20dir/dep.rs",
                "range": {
                    "start": {"line": 4, "character": 3},
                    "end": {"line": 4, "character": 9},
                },
            }]))),
            _ => None,
        });
        let mut c = query_client(client_conn);
        let got = c
            .definition("/work/main.rs", "fn main() {}\n", 0, 3)
            .unwrap();
        assert_eq!(
            got,
            vec![SymbolLocation {
                path: "/work/other dir/dep.rs".to_string(),
                start_line: 4,
                start_char: 3,
                end_line: 4,
                end_char: 9,
            }],
            "percent-decoded path plus the UTF-16 range verbatim"
        );
    }

    #[test]
    fn definition_scalar_location_response() {
        let (client_conn, server_conn) = conn_pair();
        spawn_query_server(server_conn, |method, _| match method {
            "textDocument/definition" => Some(Ok(json!({
                "uri": "file:///work/dep.rs",
                "range": {
                    "start": {"line": 1, "character": 0},
                    "end": {"line": 1, "character": 4},
                },
            }))),
            _ => None,
        });
        let mut c = query_client(client_conn);
        let got = c
            .definition("/work/main.rs", "fn main() {}\n", 0, 3)
            .unwrap();
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].path, "/work/dep.rs");
        assert_eq!(got[0].start_line, 1);
    }

    #[test]
    fn definition_link_response_uses_selection_range() {
        let (client_conn, server_conn) = conn_pair();
        spawn_query_server(server_conn, |method, _| match method {
            "textDocument/definition" => Some(Ok(json!([{
                "targetUri": "file:///work/dep.rs",
                "targetRange": {
                    "start": {"line": 9, "character": 0},
                    "end": {"line": 20, "character": 1},
                },
                "targetSelectionRange": {
                    "start": {"line": 9, "character": 7},
                    "end": {"line": 9, "character": 11},
                },
            }]))),
            _ => None,
        });
        let mut c = query_client(client_conn);
        let got = c
            .definition("/work/main.rs", "fn main() {}\n", 0, 3)
            .unwrap();
        assert_eq!(
            got,
            vec![SymbolLocation {
                path: "/work/dep.rs".to_string(),
                start_line: 9,
                start_char: 7,
                end_line: 9,
                end_char: 11,
            }],
            "a link resolves to the NAME span, not the whole body range"
        );
    }

    #[test]
    fn definition_null_is_empty_result_not_retried() {
        let (client_conn, server_conn) = conn_pair();
        let log = spawn_query_server(server_conn, |method, _| match method {
            "textDocument/definition" => Some(Ok(Value::Null)),
            _ => None,
        });
        let mut c = query_client(client_conn);
        let got = c
            .definition("/work/main.rs", "fn main() {}\n", 0, 3)
            .unwrap();
        assert!(
            got.is_empty(),
            "a null answer is 'no definition', got {got:?}"
        );
        assert_eq!(
            count(&log, "textDocument/definition"),
            1,
            "a successful no-result answer is final: never retried as not-ready"
        );
    }

    #[test]
    fn definition_empty_array_is_empty_result() {
        let (client_conn, server_conn) = conn_pair();
        let log = spawn_query_server(server_conn, |method, _| match method {
            "textDocument/definition" => Some(Ok(json!([]))),
            _ => None,
        });
        let mut c = query_client(client_conn);
        assert!(
            c.definition("/work/main.rs", "fn main() {}\n", 0, 3)
                .unwrap()
                .is_empty()
        );
        assert_eq!(count(&log, "textDocument/definition"), 1);
    }

    #[test]
    fn definition_retries_while_server_not_ready() {
        let (client_conn, server_conn) = conn_pair();
        let calls = Arc::new(AtomicU32::new(0));
        let server_calls = Arc::clone(&calls);
        spawn_query_server(server_conn, move |method, _| match method {
            "textDocument/definition" => {
                if server_calls.fetch_add(1, Ordering::SeqCst) < 2 {
                    Some(Err("waiting for cargo metadata".to_string()))
                } else {
                    Some(Ok(json!([{
                        "uri": "file:///work/dep.rs",
                        "range": {
                            "start": {"line": 0, "character": 0},
                            "end": {"line": 0, "character": 2},
                        },
                    }])))
                }
            }
            _ => None,
        });
        let mut c = query_client(client_conn);
        let got = c
            .definition("/work/main.rs", "fn main() {}\n", 0, 3)
            .unwrap();
        assert_eq!(got.len(), 1);
        assert_eq!(calls.load(Ordering::SeqCst), 3, "two not-ready then ready");
    }

    #[test]
    fn definition_deadline_when_server_never_ready() {
        let (client_conn, server_conn) = conn_pair();
        spawn_query_server(server_conn, |method, _| match method {
            "textDocument/definition" => Some(Err("still indexing".to_string())),
            _ => None,
        });
        let mut c = query_client(client_conn);
        let err = c
            .definition("/work/main.rs", "fn main() {}\n", 0, 3)
            .unwrap_err();
        match err {
            LspError::QueryDeadline {
                ref method,
                ref path,
                ref last,
                ..
            } => {
                assert_eq!(method, "textDocument/definition");
                assert_eq!(path, "/work/main.rs");
                assert!(last.contains("still indexing"), "last: {last}");
            }
            other => panic!("want QueryDeadline, got {other:?}"),
        }
    }

    #[test]
    fn request_trace_reports_the_timed_out_request_position() {
        #[derive(Default)]
        struct Events(Mutex<Vec<RequestTraceEvent>>);
        impl RequestTraceSink for Events {
            fn record(&self, event: &RequestTraceEvent) {
                lock(&self.0).push(event.clone());
            }
        }
        let (client_conn, server_conn) = conn_pair();
        let (reader, mut writer) = server_conn;
        thread::spawn(move || {
            let mut reader = BufReader::new(reader);
            while let Ok(Some(body)) = read_frame(&mut reader) {
                let message: Value = serde_json::from_slice(&body).unwrap();
                match message.get("method").and_then(Value::as_str) {
                    Some("shutdown") => reply_ok(&mut writer, &message["id"], Value::Null),
                    Some("exit") => break,
                    _ => {}
                }
            }
        });
        let mut client = query_client(client_conn);
        let events = Arc::new(Events::default());
        client.set_request_trace("timeout-session".into(), Some(events.clone()));
        let outcome = client.call(
            "textDocument/definition",
            json!({
                "textDocument": {"uri": "file:///work/slow.rs"},
                "position": {"line": 7, "character": 11}
            }),
            Duration::from_millis(20),
        );
        client.set_request_trace("timeout-session".into(), None);
        let closed = client.close();
        assert!(matches!(outcome, Err(LspError::Timeout { .. })));
        let events = lock(&events.0);
        assert_eq!(events.len(), 2, "{events:?}");
        assert_eq!(events[1].hop, RequestTraceHop::Timeout);
        assert_eq!(events[0].request_id, events[1].request_id);
        assert_eq!(events[1].path.as_deref(), Some("file:///work/slow.rs"));
        assert_eq!((events[1].line, events[1].character), (Some(7), Some(11)));
        let error = outcome.unwrap_err().to_string();
        assert!(error.contains("file:///work/slow.rs"), "{error}");
        assert!(error.contains("timeout-session"), "{error}");
        assert!(
            error.contains("line 7") && error.contains("character 11"),
            "{error}"
        );
        closed.expect("close");
    }

    #[test]
    fn request_trace_timeout_keeps_context_when_reply_delivery_is_paused() {
        struct PausedReply {
            entered: Sender<()>,
            release: Mutex<mpsc::Receiver<()>>,
            replies: Arc<AtomicUsize>,
        }
        impl RequestTraceSink for PausedReply {
            fn record(&self, event: &RequestTraceEvent) {
                if event.hop == RequestTraceHop::Reply {
                    self.replies.fetch_add(1, Ordering::SeqCst);
                    self.entered.send(()).unwrap();
                    self.release
                        .lock()
                        .unwrap()
                        .recv_timeout(Duration::from_secs(2))
                        .unwrap();
                }
            }
        }
        let (client_conn, server_conn) = conn_pair();
        spawn_query_server(server_conn, |method, _| match method {
            "textDocument/definition" => Some(Ok(json!([]))),
            _ => None,
        });
        let mut client = query_client(client_conn);
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let replies = Arc::new(AtomicUsize::new(0));
        client.set_request_trace(
            "reply-race".into(),
            Some(Arc::new(PausedReply {
                entered: entered_tx,
                release: Mutex::new(release_rx),
                replies: replies.clone(),
            })),
        );
        // The latch models reader preemption after capturing Reply, before delivery.
        let started = std::time::SystemTime::now();
        let outcome = client.call(
            "textDocument/definition",
            json!({
                "textDocument": {"uri": "file:///work/race.rs"},
                "position": {"line": 13, "character": 17}
            }),
            Duration::from_millis(50),
        );
        let timeout_returned = std::time::SystemTime::now();
        let entered = entered_rx.recv_timeout(Duration::from_secs(2));
        client.set_request_trace(String::new(), None);
        release_tx.send(()).unwrap();
        client
            .call(
                "textDocument/definition",
                json!({
                    "textDocument": {"uri": "file:///work/after-disable.rs"},
                    "position": {"line": 0, "character": 0}
                }),
                Duration::from_secs(2),
            )
            .expect("untraced response after captured callback");
        client.close().expect("close");
        entered.expect("reply reached the delivery pause");
        assert_eq!(
            replies.load(Ordering::SeqCst),
            1,
            "old sink received a new reply after disable"
        );
        match outcome {
            Err(LspError::Timeout { request, .. }) => {
                let request = request.expect("enabled tracing retains timeout attribution");
                assert!(
                    request.observed_at.duration_since(started).unwrap()
                        >= Duration::from_millis(50),
                    "timeout context retained send timestamp"
                );
                assert!(request.observed_at <= timeout_returned);
                assert_eq!(request.session, "reply-race");
                assert_eq!(request.path.as_deref(), Some("file:///work/race.rs"));
                assert_eq!((request.line, request.character), (Some(13), Some(17)));
            }
            other => panic!("want attributed timeout, got {other:?}"),
        }
    }

    #[test]
    fn request_trace_status_observation_omits_message_text() {
        #[derive(Default)]
        struct Events(Mutex<Vec<RequestTraceEvent>>);
        impl RequestTraceSink for Events {
            fn record(&self, event: &RequestTraceEvent) {
                lock(&self.0).push(event.clone());
            }
        }
        let (client_conn, server_conn) = conn_pair();
        let (reader, mut writer) = server_conn;
        thread::spawn(move || {
            let mut reader = BufReader::new(reader);
            while let Ok(Some(body)) = read_frame(&mut reader) {
                let message: Value = serde_json::from_slice(&body).unwrap();
                match message["method"].as_str() {
                    Some("textDocument/definition") => {
                        write_frame(&mut writer, &rpc_message(None, "experimental/serverStatus", json!({
                            "health": "ok", "quiescent": false, "message": "private_status_canary"
                        }))).unwrap();
                        reply_ok(&mut writer, &message["id"], json!([]));
                    }
                    Some("shutdown") => reply_ok(&mut writer, &message["id"], Value::Null),
                    Some("exit") => break,
                    _ => {}
                }
            }
        });
        let mut client = query_client(client_conn);
        let events = Arc::new(Events::default());
        client.set_request_trace("status-session".into(), Some(events.clone()));
        client
            .call("textDocument/definition", json!({}), Duration::from_secs(2))
            .unwrap();
        client.set_request_trace(String::new(), None);
        client.close().unwrap();
        let events = lock(&events.0);
        let status: Vec<_> = events
            .iter()
            .filter(|event| event.method == "experimental/serverStatus")
            .collect();
        assert_eq!(status.len(), 1, "{events:?}");
        assert_eq!(status[0].session, "status-session");
        assert_eq!(status[0].request_id, None);
        assert_eq!(status[0].hop, RequestTraceHop::Status);
        assert_eq!(status[0].health.as_deref(), Some("ok"));
        assert_eq!(status[0].quiescent, Some(false));
        assert!(status[0].observed_at <= std::time::SystemTime::now());
        assert!(!format!("{events:?}").contains("private_status_canary"));
    }

    #[test]
    fn request_trace_diagnostics_barrier_is_correlated() {
        #[derive(Default)]
        struct Events(Mutex<Vec<RequestTraceEvent>>);
        impl RequestTraceSink for Events {
            fn record(&self, event: &RequestTraceEvent) {
                lock(&self.0).push(event.clone());
            }
        }
        let (client_conn, server_conn) = conn_pair();
        spawn_query_server(server_conn, |_, _| None);
        let mut client = query_client(client_conn);
        let events = Arc::new(Events::default());
        client.next_id = 41;
        client.set_request_trace("diagnostics-session".into(), Some(events.clone()));
        let outcome =
            client.diagnostics("/work/main.rs", "fn main() {}", Duration::from_millis(20));
        assert!(
            matches!(outcome, Err(LspError::DiagnosticsTimeout { .. })),
            "{outcome:?}"
        );
        client.set_request_trace(String::new(), None);
        client.close().expect("close");
        let events = lock(&events.0);
        assert_eq!(events.len(), 2, "{events:?}");
        assert_eq!(events[0].request_id, Some(42));
        assert_eq!(events[0].method, BARRIER_METHOD);
        assert_eq!(events[0].hop, RequestTraceHop::Send);
        assert_eq!(events[1].hop, RequestTraceHop::Reply);
        assert_eq!(events[0].request_id, events[1].request_id);
    }

    #[test]
    fn request_trace_unanswered_barrier_emits_timeout() {
        #[derive(Default)]
        struct Events(Mutex<Vec<RequestTraceEvent>>);
        impl RequestTraceSink for Events {
            fn record(&self, event: &RequestTraceEvent) {
                lock(&self.0).push(event.clone());
            }
        }
        let (client_conn, server_conn) = conn_pair();
        let (reader, mut writer) = server_conn;
        thread::spawn(move || {
            let mut reader = BufReader::new(reader);
            while let Ok(Some(body)) = read_frame(&mut reader) {
                let message: Value = serde_json::from_slice(&body).unwrap();
                match message["method"].as_str() {
                    Some("shutdown") => reply_ok(&mut writer, &message["id"], Value::Null),
                    Some("exit") => break,
                    _ => {}
                }
            }
        });
        let mut client = query_client(client_conn);
        let events = Arc::new(Events::default());
        client.set_request_trace("barrier-timeout".into(), Some(events.clone()));
        let outcome =
            client.diagnostics("/work/main.rs", "fn main() {}", Duration::from_millis(20));
        assert!(
            matches!(outcome, Err(LspError::DiagnosticsTimeout { .. })),
            "{outcome:?}"
        );
        client.set_request_trace(String::new(), None);
        client.close().unwrap();
        let events = lock(&events.0);
        assert_eq!(events.len(), 2, "{events:?}");
        assert_eq!(events[0].hop, RequestTraceHop::Send);
        assert_eq!(events[1].hop, RequestTraceHop::Timeout);
        assert_eq!(events[0].request_id, events[1].request_id);
    }

    #[test]
    fn malformed_missing_executable_config_is_atomic() {
        let mut client = Client::from_conn(std::io::empty(), std::io::sink());
        let before = client.config();
        let mut invalid = before.clone();
        invalid.call_timeout = Duration::from_secs(123);
        invalid.missing_executable_patterns = vec![MissingExecutablePattern {
            prefix: String::new(),
            suffix: "missing".into(),
        }];
        let outcome = client.configure(invalid);
        assert!(matches!(
            outcome,
            Err(LspError::InvalidMissingExecutablePattern)
        ));
        assert_eq!(client.config(), before);
    }

    #[test]
    fn request_trace_sink_panic_fails_the_client_closed() {
        struct PanicReply;
        impl RequestTraceSink for PanicReply {
            fn record(&self, event: &RequestTraceEvent) {
                if event.hop == RequestTraceHop::Reply {
                    panic!("trace sink panic canary");
                }
            }
        }
        let (client_conn, server_conn) = conn_pair();
        spawn_query_server(server_conn, |method, _| match method {
            "textDocument/definition" => Some(Ok(json!([]))),
            _ => None,
        });
        let mut client = query_client(client_conn);
        client.set_request_trace("panic-session".into(), Some(Arc::new(PanicReply)));
        let first = client.call(
            "textDocument/definition",
            json!({}),
            Duration::from_millis(20),
        );
        client.set_request_trace(String::new(), None);
        let second = client.call(
            "textDocument/definition",
            json!({}),
            Duration::from_millis(20),
        );
        assert!(matches!(first, Err(LspError::Closed { .. })), "{first:?}");
        assert!(matches!(second, Err(LspError::Closed { .. })), "{second:?}");
        assert!(client.dead.load(Ordering::Acquire));
        assert!(lock(&client.pending).is_empty());
    }

    #[test]
    fn reader_null_error_is_a_result_without_an_unarmed_barrier() {
        let (client_conn, server_conn) = conn_pair();
        let (reader, mut writer) = server_conn;
        let (release_tx, release_rx) = mpsc::channel();
        let peer = thread::spawn(move || {
            let mut reader = BufReader::new(reader);
            let frame = read_frame(&mut reader).unwrap().expect("request");
            let request: Value = serde_json::from_slice(&frame).unwrap();
            write_frame(
                &mut writer,
                &json!({"jsonrpc": "2.0", "id": request["id"], "error": null, "result": 42}),
            )
            .unwrap();
            release_rx.recv().unwrap();
        });
        let mut client = query_client(client_conn);
        client.barrier_arm.store(7, Ordering::Release);
        let result = client.call("test/null-error", json!({}), Duration::from_secs(2));
        let diagnostics = client.diags.try_recv();
        release_tx.send(()).unwrap();
        peer.join().unwrap();
        assert_eq!(result.unwrap(), json!(42));
        assert!(matches!(diagnostics, Err(mpsc::TryRecvError::Empty)));
    }

    #[test]
    fn request_trace_failure_paths_emit_discarded() {
        struct FailWrite;
        impl Write for FailWrite {
            fn write(&mut self, _: &[u8]) -> io::Result<usize> {
                Err(io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    "write failure control",
                ))
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        struct Events {
            events: Mutex<Vec<RequestTraceEvent>>,
            on_send: Box<dyn Fn() + Send + Sync>,
        }
        impl RequestTraceSink for Events {
            fn record(&self, event: &RequestTraceEvent) {
                lock(&self.events).push(event.clone());
                if event.hop == RequestTraceHop::Send {
                    (self.on_send)();
                }
            }
        }
        for scenario in ["write", "dead", "disconnected", "barrier"] {
            let (client_conn, _server_conn) = conn_pair();
            let mut client = query_client(client_conn);
            if scenario == "barrier" {
                client.did_open("/work/main.rs", "fn main() {}").unwrap();
            }
            if scenario == "write" {
                *lock(&client.writer) = Box::new(FailWrite);
            }
            let dead = client.dead.clone();
            let pending = client.pending.clone();
            let writer = client.writer.clone();
            let events = Arc::new(Events {
                events: Mutex::new(Vec::new()),
                on_send: Box::new(move || match scenario {
                    "dead" => dead.store(true, Ordering::Release),
                    "disconnected" => lock(&pending).clear(),
                    "barrier" => *lock(&writer) = Box::new(FailWrite),
                    _ => {}
                }),
            });
            client.set_request_trace(scenario.into(), Some(events.clone()));
            let outcome = if scenario == "barrier" {
                client
                    .diagnostics("/work/main.rs", "fn main() {}", Duration::from_secs(2))
                    .map(|_| ())
            } else {
                client
                    .call("test/request", json!({}), Duration::from_secs(2))
                    .map(|_| ())
            };
            if matches!(scenario, "write" | "barrier") {
                assert!(
                    matches!(outcome, Err(LspError::Io(_))),
                    "{scenario}: {outcome:?}"
                );
            } else {
                assert!(
                    matches!(outcome, Err(LspError::Closed { .. })),
                    "{scenario}: {outcome:?}"
                );
            }
            let events = lock(&events.events);
            assert_eq!(events.len(), 2, "{scenario}: {events:?}");
            assert_eq!(events[0].hop, RequestTraceHop::Send, "{scenario}");
            assert_eq!(events[1].hop, RequestTraceHop::Discarded, "{scenario}");
            assert_eq!(events[0].request_id, events[1].request_id, "{scenario}");
        }
    }

    #[test]
    fn request_trace_terminal_panic_still_drains_waiters() {
        struct PanicDiscard;
        impl RequestTraceSink for PanicDiscard {
            fn record(&self, event: &RequestTraceEvent) {
                if event.hop == RequestTraceHop::Discarded {
                    panic!("terminal sink panic canary");
                }
            }
        }
        let (client_conn, server_conn) = conn_pair();
        let (reader, writer) = server_conn;
        thread::spawn(move || {
            let mut reader = BufReader::new(reader);
            read_frame(&mut reader).unwrap().expect("request");
            drop(writer);
        });
        let mut client = query_client(client_conn);
        client.set_request_trace("terminal-panic".into(), Some(Arc::new(PanicDiscard)));
        let outcome = client.call(
            "textDocument/definition",
            json!({}),
            Duration::from_millis(20),
        );
        assert!(
            matches!(outcome, Err(LspError::Closed { .. })),
            "{outcome:?}"
        );
        assert!(lock(&client.pending).is_empty());
        assert!(client.dead.load(Ordering::Acquire));
    }

    #[test]
    fn request_trace_eof_closes_waiters_before_terminal_callback() {
        struct PausedDiscard {
            entered: Sender<()>,
            release: Mutex<mpsc::Receiver<()>>,
        }
        impl RequestTraceSink for PausedDiscard {
            fn record(&self, event: &RequestTraceEvent) {
                if event.hop == RequestTraceHop::Discarded {
                    self.entered.send(()).unwrap();
                    lock(&self.release).recv().unwrap();
                    panic!("EOF terminal sink panic canary");
                }
            }
        }
        let (client_conn, server_conn) = conn_pair();
        let (reader, writer) = server_conn;
        thread::spawn(move || {
            let mut reader = BufReader::new(reader);
            for _ in 0..2 {
                read_frame(&mut reader).unwrap().expect("request");
            }
            drop(writer);
        });
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let mut client = query_client(client_conn);
        client.set_request_trace(
            "eof-order".into(),
            Some(Arc::new(PausedDiscard {
                entered: entered_tx,
                release: Mutex::new(release_rx),
            })),
        );
        let (tx, rx) = mpsc::channel();
        client.send_request("first", json!({}), tx.clone()).unwrap();
        client.send_request("second", json!({}), tx).unwrap();
        entered_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        let outcomes: Vec<_> = rx.try_iter().collect();
        let pending_empty = lock(&client.pending).is_empty();
        release_tx.send(()).unwrap();
        assert_eq!(outcomes.len(), 2, "EOF callback delayed Closed delivery");
        assert!(
            outcomes
                .iter()
                .all(|(_, outcome, _)| matches!(outcome, RpcOutcome::Closed))
        );
        assert!(pending_empty);
    }

    #[test]
    fn request_trace_repeated_sink_panic_still_drains_waiters() {
        struct PanicTerminal;
        impl RequestTraceSink for PanicTerminal {
            fn record(&self, event: &RequestTraceEvent) {
                if event.hop != RequestTraceHop::Send {
                    panic!("repeated terminal sink panic canary");
                }
            }
        }
        let (client_conn, server_conn) = conn_pair();
        let (reader, mut writer) = server_conn;
        thread::spawn(move || {
            let mut reader = BufReader::new(reader);
            let first = read_frame(&mut reader).unwrap().expect("first request");
            let first: Value = serde_json::from_slice(&first).unwrap();
            read_frame(&mut reader).unwrap().expect("second request");
            write_frame(
                &mut writer,
                &json!({"jsonrpc": "2.0", "id": first["id"], "result": []}),
            )
            .unwrap();
        });
        let mut client = query_client(client_conn);
        client.set_request_trace("repeated-panic".into(), Some(Arc::new(PanicTerminal)));
        let (tx, rx) = mpsc::channel();
        let (first, _) = client.send_request("first", json!({}), tx.clone()).unwrap();
        let (second, _) = client.send_request("second", json!({}), tx).unwrap();
        let mut closed = Vec::new();
        for _ in 0..2 {
            let (id, outcome, _) = rx
                .recv_timeout(Duration::from_secs(2))
                .expect("reader panic must close every waiter");
            assert!(matches!(outcome, RpcOutcome::Closed));
            closed.push(id);
        }
        closed.sort_unstable();
        assert_eq!(closed, vec![first, second]);
        assert!(lock(&client.pending).is_empty());
        assert!(client.dead.load(Ordering::Acquire));
    }

    #[test]
    fn request_trace_connection_close_releases_correlation() {
        #[derive(Default)]
        struct Events(Mutex<Vec<RequestTraceEvent>>);
        impl RequestTraceSink for Events {
            fn record(&self, event: &RequestTraceEvent) {
                lock(&self.0).push(event.clone());
            }
        }
        let (client_conn, server_conn) = conn_pair();
        let (reader, writer) = server_conn;
        thread::spawn(move || {
            let mut reader = BufReader::new(reader);
            read_frame(&mut reader).unwrap().expect("request");
            drop(writer);
        });
        let mut client = query_client(client_conn);
        let events = Arc::new(Events::default());
        client.set_request_trace("closed-session".into(), Some(events.clone()));
        let outcome = client.call(
            "textDocument/definition",
            json!({
                "textDocument": {"uri": "file:///work/closed.rs"},
                "position": {"line": 2, "character": 5}
            }),
            Duration::from_secs(2),
        );
        assert!(
            matches!(outcome, Err(LspError::Closed { .. })),
            "{outcome:?}"
        );
        let events = lock(&events.0);
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].hop, RequestTraceHop::Send);
        assert_eq!(events[1].hop, RequestTraceHop::Discarded);
        assert_eq!(events[0].request_id, events[1].request_id);
        assert!(
            lock(&client.trace)
                .end(events[0].request_id.unwrap(), RequestTraceHop::Reply)
                .is_none(),
            "closed connection retained request correlation"
        );
    }

    #[test]
    fn request_trace_factory_captures_initialization_and_warm_reuse() {
        #[derive(Default)]
        struct Events(Mutex<Vec<RequestTraceEvent>>);
        impl RequestTraceSink for Events {
            fn record(&self, event: &RequestTraceEvent) {
                lock(&self.0).push(event.clone());
            }
        }
        let events = Arc::new(Events::default());
        let sink = events.clone();
        let spawned = Arc::new(AtomicUsize::new(0));
        let count = spawned.clone();
        let pool = LspPool::from_spawn(
            Box::new(move || {
                let session = count.fetch_add(1, Ordering::SeqCst);
                let (client_conn, server_conn) = conn_pair();
                spawn_query_server(server_conn, |_, _| None);
                let mut client = query_client(client_conn);
                client.set_request_trace(format!("factory-{session}"), Some(sink.clone()));
                Ok(client)
            }),
            Duration::from_secs(60),
            1,
        );
        for _ in 0..2 {
            pool.with_client(Path::new("/work"), "rust", |_| Ok(()))
                .unwrap();
        }
        assert_eq!(spawned.load(Ordering::SeqCst), 1);
        {
            let events = lock(&events.0);
            assert_eq!(events.len(), 2, "{events:?}");
            assert_eq!(events[0].method, "initialize");
            assert_eq!(events[0].session, "factory-0");
            assert_eq!(events[0].hop, RequestTraceHop::Send);
            assert_eq!(events[1].hop, RequestTraceHop::Reply);
            assert_eq!(events[0].request_id, events[1].request_id);
        }
        pool.shutdown();
    }

    #[test]
    fn request_trace_pipeline_timeout_releases_correlation() {
        #[derive(Default)]
        struct Events(Mutex<Vec<RequestTraceEvent>>);
        impl RequestTraceSink for Events {
            fn record(&self, event: &RequestTraceEvent) {
                lock(&self.0).push(event.clone());
            }
        }
        let (client_conn, server_conn) = conn_pair();
        let (reader, mut writer) = server_conn;
        thread::spawn(move || {
            let mut reader = BufReader::new(reader);
            while let Ok(Some(body)) = read_frame(&mut reader) {
                let message: Value = serde_json::from_slice(&body).unwrap();
                match message.get("method").and_then(Value::as_str) {
                    Some("shutdown") => reply_ok(&mut writer, &message["id"], Value::Null),
                    Some("exit") => break,
                    _ => {}
                }
            }
        });
        let mut client = query_client(client_conn);
        client.call_timeout = Duration::from_millis(20);
        client.query_deadline = Duration::from_millis(1);
        let events = Arc::new(Events::default());
        client.set_request_trace("pipeline-session".into(), Some(events.clone()));
        let outcome = client.definition("/work/slow.rs", "fn slow() {}", 0, 3);
        assert!(
            matches!(outcome, Err(LspError::QueryDeadline { .. })),
            "{outcome:?}"
        );
        {
            let events = lock(&events.0);
            assert_eq!(events.len(), 2, "{events:?}");
            assert_eq!(events[1].hop, RequestTraceHop::Timeout);
            assert_eq!(events[0].request_id, events[1].request_id);
            assert_eq!((events[1].line, events[1].character), (Some(0), Some(3)));
            assert!(
                lock(&client.trace)
                    .end(events[0].request_id.unwrap(), RequestTraceHop::Reply)
                    .is_none()
            );
        }
        client.set_request_trace(String::new(), None);
        client.close().expect("close");
    }

    #[test]
    fn request_trace_correlates_send_reply_and_omits_source() {
        #[derive(Default)]
        struct Events(Mutex<Vec<RequestTraceEvent>>);
        impl RequestTraceSink for Events {
            fn record(&self, event: &RequestTraceEvent) {
                lock(&self.0).push(event.clone());
            }
        }
        let (client_conn, server_conn) = conn_pair();
        spawn_query_server(server_conn, |method, _| match method {
            "textDocument/definition" => Some(Ok(json!([]))),
            _ => None,
        });
        let mut client = query_client(client_conn);
        let events = Arc::new(Events::default());
        client.next_id = 41;
        client.set_request_trace("trace-session".into(), Some(events.clone()));
        client
            .definition("/work/main.rs", "fn source_content_canary() {}", 0, 3)
            .expect("answer");
        client.set_request_trace("trace-session".into(), None);
        client
            .definition("/work/main.rs", "fn source_content_canary() {}", 0, 3)
            .expect("untraced answer");
        client.close().expect("close");
        let events = lock(&events.0);
        assert_eq!(events.len(), 2, "{events:?}");
        assert_eq!(events[0].hop, RequestTraceHop::Send);
        assert_eq!(events[1].hop, RequestTraceHop::Reply);
        assert_eq!(events[0].request_id, Some(42));
        assert_eq!(events[0].request_id, events[1].request_id);
        for event in events.iter() {
            assert_eq!(event.session, "trace-session");
            assert_eq!(event.method, "textDocument/definition");
            assert_eq!(event.path.as_deref(), Some("file:///work/main.rs"));
            assert_eq!((event.line, event.character), (Some(0), Some(3)));
        }
    }

    #[test]
    fn missing_executable_rpc_ends_both_readiness_waits() {
        for multiple in [false, true] {
            let (client_conn, server_conn) = conn_pair();
            spawn_query_server(server_conn, |method, _| match method {
                "textDocument/definition" => Some(Err(
                    "exec: \"compiler-tool\": executable file not found in $PATH".to_owned(),
                )),
                _ => None,
            });
            let mut client = ready_client(client_conn);
            client.missing_executable_patterns = vec![MissingExecutablePattern {
                prefix: "exec: \"".into(),
                suffix: "\": executable file not found in $PATH".into(),
            }];
            let path = "/work/main.rs";
            let content = "fn main() {}\n";
            let started = Instant::now();
            let outcome = if multiple {
                client
                    .await_ready_by(&[ReadyProbe {
                        path,
                        content,
                        line: 0,
                        character: 3,
                    }])
                    .map(|_| ())
            } else {
                client.await_ready(path, content, 0, 3)
            };
            let elapsed = started.elapsed();
            let closed = client.close();
            assert!(
                matches!(outcome, Err(LspError::MissingExecutable { executable, .. }) if executable == "compiler-tool")
            );
            assert!(elapsed < Duration::from_secs(1), "{elapsed:?}");
            closed.expect("close server");
        }
    }

    #[test]
    fn an_undeclared_missing_executable_message_keeps_the_existing_refusal() {
        let (client_conn, server_conn) = conn_pair();
        spawn_query_server(server_conn, |method, _| match method {
            "textDocument/definition" => Some(Err(
                "exec: \"compiler\": executable file not found in $PATH".into(),
            )),
            _ => None,
        });
        let mut client = query_client(client_conn);
        assert!(client.config().missing_executable_patterns.is_empty());
        let outcome = client.definition("/work/main.rs", "fn main() {}", 0, 3);
        let closed = client.close();
        assert!(
            matches!(outcome, Err(LspError::QueryDeadline { .. })),
            "{outcome:?}"
        );
        closed.expect("close");
    }

    #[test]
    fn missing_executable_after_readiness_is_terminal_without_a_signal() {
        let (client_conn, server_conn) = conn_pair();
        spawn_query_server(server_conn, |method, _| match method {
            "textDocument/definition" => Some(Err("tool [compiler] is unavailable".into())),
            _ => None,
        });
        let mut client = query_client(client_conn);
        client.missing_executable_patterns = vec![MissingExecutablePattern {
            prefix: "tool [".into(),
            suffix: "] is unavailable".into(),
        }];
        let outcome = client.definition("/work/main.rs", "fn main() {}", 0, 3);
        let closed = client.close();
        assert!(
            matches!(outcome, Err(LspError::MissingExecutable { executable, .. }) if executable == "compiler")
        );
        closed.expect("close");
    }

    #[test]
    fn missing_executable_status_preserves_the_declared_failure() {
        let (client_conn, server_conn) = conn_pair();
        spawn_located_server(server_conn, vec![]);
        let mut client = ready_client(client_conn);
        client
            .configure(ClientConfig {
                ready_failures: vec![ReadyFailure {
                    method: "test/status".into(),
                    when: json!({"failed": true}),
                    message_pointer: Some("/message".into()),
                    mode: ReadyMode::Once,
                }],
                missing_executable_patterns: vec![MissingExecutablePattern {
                    prefix: "missing [".into(),
                    suffix: "]".into(),
                }],
                ..client.config()
            })
            .expect("valid configuration");
        lock(&client.status).observe(
            "test/status",
            Some(&json!({"failed": true, "message": "missing [builder]"})),
        );
        let error = client.check_failures().expect_err("terminal status");
        let closed = client.close();
        assert!(
            matches!(error, LspError::MissingExecutable { executable, message, stderr, .. }
            if executable == "builder" && message == "missing [builder]" && !stderr.captured)
        );
        closed.expect("close");
    }

    #[test]
    fn missing_executable_keeps_diagnostic_locations_and_stderr() {
        let (client_conn, server_conn) = conn_pair();
        spawn_located_server(server_conn, vec![]);
        let mut client = ready_client(client_conn);
        client
            .configure(ClientConfig {
                diagnostic_failures: vec![DiagnosticFailure {
                    when: json!({"severity": 1}),
                    file_name: None,
                    mode: ReadyMode::Once,
                }],
                missing_executable_patterns: vec![MissingExecutablePattern {
                    prefix: "missing [".into(),
                    suffix: "]".into(),
                }],
                ..client.config()
            })
            .expect("valid configuration");
        lock(&client.status).publish(&json!({"uri": "file:///work/go.mod", "diagnostics": [wire_diagnostic(4, 1, "test", "missing [builder]")]}));
        lock(&client.stderr).push(b"server details\n");
        let error = client.check_failures().expect_err("missing tool");
        let closed = client.close();
        let LspError::MissingExecutable {
            locations, stderr, ..
        } = error
        else {
            panic!("{error:?}")
        };
        assert_eq!(locations.len(), 1);
        assert_eq!(locations[0].message, "missing [builder]");
        assert_eq!(stderr.text, "server details\n");
        closed.expect("close");
    }

    #[test]
    fn malformed_missing_executable_patterns_refuse_before_a_request() {
        let (client_conn, server_conn) = conn_pair();
        spawn_located_server(server_conn, vec![]);
        let mut client = ready_client(client_conn);
        for (prefix, suffix) in [("", "]"), ("[", ""), ("\n", "]"), ("[", "\0")] {
            client.missing_executable_patterns = vec![MissingExecutablePattern {
                prefix: prefix.into(),
                suffix: suffix.into(),
            }];
            assert!(matches!(
                client.check_failures(),
                Err(LspError::InvalidMissingExecutablePattern)
            ));
            let before = client.next_id;
            assert!(matches!(
                client.call("test/request", Value::Null, Duration::from_secs(1)),
                Err(LspError::InvalidMissingExecutablePattern)
            ));
            assert_eq!(client.next_id, before);
        }
        client.missing_executable_patterns.clear();
        client.close().expect("close");
    }

    /// A client whose readiness polling is slow enough that a single extra
    /// poll is unmistakable in the elapsed time.
    fn ready_client(conn: (PipeReader, PipeWriter)) -> Client {
        let mut c = query_client(conn);
        c.ready_retry = Duration::from_secs(2);
        c.ready_deadline = Duration::from_secs(10);
        c
    }

    /// A server whose `textDocument/definition` answers by the probed line: 0
    /// with a location in the probed file, 1 with one in another file, any
    /// other with `[]`. Sends `statuses` once initialized. Returns how many
    /// definitions it was asked.
    fn spawn_located_server(
        server_conn: (PipeReader, PipeWriter),
        statuses: Vec<(String, Value)>,
    ) -> Arc<AtomicUsize> {
        let asked = Arc::new(AtomicUsize::new(0));
        let seen = Arc::clone(&asked);
        let (reader, mut w) = server_conn;
        thread::spawn(move || {
            let mut r = BufReader::new(reader);
            let at = |uri: &str| {
                json!([{
                    "uri": uri,
                    "range": {
                        "start": {"line": 0, "character": 3},
                        "end": {"line": 0, "character": 7},
                    },
                }])
            };
            while let Ok(Some(body)) = read_frame(&mut r) {
                let Ok(msg) = serde_json::from_slice::<Value>(&body) else {
                    continue;
                };
                let id = msg.get("id").cloned().unwrap_or(Value::Null);
                match msg.get("method").and_then(Value::as_str).unwrap_or("") {
                    "initialize" => reply_ok(&mut w, &id, json!({"capabilities": {}})),
                    "initialized" => {
                        for (method, params) in &statuses {
                            write_frame(
                                &mut w,
                                &json!({"jsonrpc": "2.0", "method": method, "params": params}),
                            )
                            .unwrap();
                        }
                    }
                    "textDocument/definition" => {
                        seen.fetch_add(1, Ordering::SeqCst);
                        let probed = msg
                            .pointer("/params/textDocument/uri")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string();
                        let answer =
                            match msg.pointer("/params/position/line").and_then(Value::as_u64) {
                                Some(0) => at(&probed),
                                Some(1) => at("file:///work/dep.rs"),
                                _ => json!([]),
                            };
                        reply_ok(&mut w, &id, answer);
                    }
                    "shutdown" => reply_ok(&mut w, &id, Value::Null),
                    "exit" => break,
                    _ if !id.is_null() => reply_err(&mut w, &id, "method not found"),
                    _ => {}
                }
            }
        });
        asked
    }

    const PROBED: &str = "use dep::helper;\nfn main() { helper(); }\nfn idle() {}\n";

    fn probe_at(line: u32) -> ReadyProbe<'static> {
        ReadyProbe {
            path: "/work/main.rs",
            content: PROBED,
            line,
            character: 3,
        }
    }

    /// A client gated by `signals`, with a short readiness deadline, against
    /// a [`spawn_located_server`] sending `statuses`.
    fn located_client(
        statuses: Vec<(String, Value)>,
        signals: Vec<ReadySignal>,
    ) -> (Client, Arc<AtomicUsize>) {
        let (client_conn, server_conn) = conn_pair();
        let asked = spawn_located_server(server_conn, statuses);
        let mut c = ready_client(client_conn);
        c.ready_retry = Duration::from_millis(5);
        c.ready_deadline = Duration::from_millis(150);
        let mut cfg = c.config();
        cfg.ready_signals = signals;
        c.configure(cfg).expect("valid configuration");
        c.initialize("file:///work").unwrap();
        round_trip(&mut c);
        (c, asked)
    }

    #[test]
    fn an_answer_only_inside_the_probed_file_never_shows_the_server_ready() {
        let (mut c, asked) = located_client(Vec::new(), Vec::new());
        let got = c.await_ready_by(&[probe_at(0), probe_at(2)]);
        match &got {
            Err(LspError::ReadyProbesDeadline { probes, after, .. }) => {
                assert_eq!(*after, Duration::from_millis(150));
                let lasts: Vec<_> = probes.iter().map(|p| (p.line, p.last.clone())).collect();
                assert_eq!(
                    lasts,
                    [
                        (0, ProbeAnswer::SameFile { locations: 1 }),
                        (2, ProbeAnswer::Empty),
                    ]
                );
                let shown = got.as_ref().unwrap_err().to_string();
                assert!(
                    shown.contains("/work/main.rs:0:3: 1 location(s), all in the probed file")
                        && shown.contains("/work/main.rs:2:3: empty result"),
                    "the refusal names every candidate and its last answer: {shown}"
                );
            }
            other => panic!("an in-file answer was taken as ready: {other:?}"),
        }
        assert!(
            asked.load(Ordering::SeqCst) > 2,
            "it kept asking until the deadline"
        );
        // The old gate takes the same in-file answer as ready.
        c.await_ready("/work/main.rs", PROBED, 0, 3).unwrap();
    }

    #[test]
    fn an_answer_in_another_file_shows_the_server_ready() {
        let (mut c, _) = located_client(Vec::new(), Vec::new());
        assert_eq!(
            c.await_ready_by(&[probe_at(0), probe_at(2), probe_at(1)])
                .unwrap(),
            2,
            "the candidate that resolved elsewhere is named"
        );
    }

    #[test]
    fn under_a_met_ready_signal_any_location_shows_the_server_ready() {
        let (mut c, _) = located_client(
            vec![server_status("ok", true, "")],
            vec![quiescent_signal()],
        );
        assert_eq!(c.await_ready_by(&[probe_at(2), probe_at(0)]).unwrap(), 1);
        // The signal alone, with only empty answers, is not enough.
        let (mut c, _) = located_client(
            vec![server_status("ok", true, "")],
            vec![quiescent_signal()],
        );
        assert!(matches!(
            c.await_ready_by(&[probe_at(2)]),
            Err(LspError::ReadyProbesDeadline { .. })
        ));
        // An un-met signal still holds every probe.
        let (mut c, asked) = located_client(
            vec![server_status("ok", false, "loading")],
            vec![quiescent_signal()],
        );
        assert!(matches!(
            c.await_ready_by(&[probe_at(1)]),
            Err(LspError::ReadySignalDeadline { .. })
        ));
        round_trip(&mut c);
        assert_eq!(asked.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn a_blank_name_or_no_candidate_is_refused_before_anything_is_sent() {
        let (mut c, asked) = located_client(Vec::new(), Vec::new());
        let text = "use std::fmt::Write as _;\nfn f(s: &'_ str) {}\nfn g() { let _ = 1; }\n";
        for (line, character) in [(0, 23), (1, 10), (2, 13)] {
            let probe = ReadyProbe {
                path: "/work/lib.rs",
                content: text,
                line,
                character,
            };
            assert!(
                matches!(
                    c.await_ready_by(&[probe_at(1), probe]),
                    Err(LspError::BlankProbe { line: l, character: ch, .. }) if l == line && ch == character
                ),
                "({line}, {character}) is on `_`"
            );
        }
        assert!(matches!(c.await_ready_by(&[]), Err(LspError::NoReadyProbe)));
        round_trip(&mut c);
        assert_eq!(asked.load(Ordering::SeqCst), 0, "nothing was probed");
        // A name that merely contains `_` is a name.
        let named = ReadyProbe {
            path: "/work/main.rs",
            content: "fn a_b() {}\n",
            line: 0,
            character: 4,
        };
        assert!(!on_blank_name(&named));
    }

    #[test]
    fn await_ready_short_circuits_on_first_non_empty_answer() {
        let (client_conn, server_conn) = conn_pair();
        let log = spawn_query_server(server_conn, |method, _| match method {
            "textDocument/definition" => Some(Ok(json!([{
                "uri": "file:///work/dep.rs",
                "range": {
                    "start": {"line": 0, "character": 0},
                    "end": {"line": 0, "character": 2},
                },
            }]))),
            _ => None,
        });
        let mut c = ready_client(client_conn);
        let start = Instant::now();
        c.await_ready("/work/main.rs", "fn main() {}\n", 0, 3)
            .unwrap();
        assert!(
            start.elapsed() < Duration::from_millis(500),
            "an already-ready server must not cost a poll interval, took {:?}",
            start.elapsed()
        );
        assert_eq!(count(&log, "textDocument/definition"), 1);
    }

    #[test]
    fn await_ready_polls_until_server_answers() {
        let (client_conn, server_conn) = conn_pair();
        let calls = Arc::new(AtomicU32::new(0));
        let server_calls = Arc::clone(&calls);
        // The cold shapes measured against real servers: a successful response
        // carrying `[]`, then one carrying `null`, then the real answer.
        spawn_query_server(server_conn, move |method, _| match method {
            "textDocument/definition" => match server_calls.fetch_add(1, Ordering::SeqCst) {
                0 => Some(Ok(json!([]))),
                1 => Some(Ok(Value::Null)),
                _ => Some(Ok(json!([{
                    "uri": "file:///work/dep.rs",
                    "range": {
                        "start": {"line": 7, "character": 4},
                        "end": {"line": 7, "character": 9},
                    },
                }]))),
            },
            _ => None,
        });
        let mut c = ready_client(client_conn);
        c.ready_retry = Duration::from_millis(5);
        c.await_ready("/work/main.rs", "fn main() {}\n", 0, 3)
            .unwrap();
        assert_eq!(
            calls.load(Ordering::SeqCst),
            3,
            "must keep probing through the empty answers, not trust the first"
        );
    }

    #[test]
    fn await_ready_polls_through_a_refusal() {
        let (client_conn, server_conn) = conn_pair();
        let calls = Arc::new(AtomicU32::new(0));
        let server_calls = Arc::clone(&calls);
        spawn_query_server(server_conn, move |method, _| match method {
            "textDocument/definition" => {
                if server_calls.fetch_add(1, Ordering::SeqCst) == 0 {
                    Some(Err("waiting for cargo metadata".to_string()))
                } else {
                    Some(Ok(json!([{
                        "uri": "file:///work/dep.rs",
                        "range": {
                            "start": {"line": 0, "character": 0},
                            "end": {"line": 0, "character": 2},
                        },
                    }])))
                }
            }
            _ => None,
        });
        let mut c = ready_client(client_conn);
        c.ready_retry = Duration::from_millis(5);
        c.await_ready("/work/main.rs", "fn main() {}\n", 0, 3)
            .unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 2, "a refusal is not-ready");
    }

    #[test]
    fn await_ready_deadline_when_answers_stay_empty() {
        let (client_conn, server_conn) = conn_pair();
        spawn_query_server(server_conn, |method, _| match method {
            "textDocument/definition" => Some(Ok(json!([]))),
            _ => None,
        });
        let mut c = ready_client(client_conn);
        c.ready_retry = Duration::from_millis(5);
        c.ready_deadline = Duration::from_millis(120);
        let err = c
            .await_ready("/work/main.rs", "fn main() {}\n", 4, 11)
            .unwrap_err();
        match err {
            LspError::ReadyProbeDeadline {
                ref path,
                line,
                character,
                ref last,
                ..
            } => {
                assert_eq!(path, "/work/main.rs");
                assert_eq!((line, character), (4, 11));
                assert_eq!(*last, ProbeAnswer::Empty);
            }
            other => panic!("want ReadyProbeDeadline, got {other:?}"),
        }
    }

    /// The last probe's outcome is data, one variant per way a probe can
    /// fail to resolve, so a caller never reads it out of a sentence.
    #[test]
    fn a_probe_deadline_says_how_the_last_probe_ended() {
        let probe_under = |answer: fn() -> Option<Result<Value, String>>, call_timeout| {
            let (client_conn, server_conn) = conn_pair();
            spawn_query_server(server_conn, move |method, _| match method {
                "textDocument/definition" => answer(),
                _ => None,
            });
            let mut c = ready_client(client_conn);
            c.ready_retry = Duration::from_millis(5);
            c.ready_deadline = Duration::from_millis(60);
            c.call_timeout = call_timeout;
            match c.await_ready("/work/main.rs", "fn main() {}\n", 0, 3) {
                Err(LspError::ReadyProbeDeadline { last, .. }) => last,
                other => panic!("want ReadyProbeDeadline, got {other:?}"),
            }
        };
        assert_eq!(
            probe_under(
                || Some(Err("waiting for cargo metadata".to_string())),
                Duration::from_secs(2)
            ),
            ProbeAnswer::Refused {
                message: "waiting for cargo metadata".to_string()
            }
        );
        assert_eq!(
            probe_under(|| Some(Ok(Value::Null)), Duration::from_secs(2)),
            ProbeAnswer::Empty
        );

        // A server that takes the probe and never answers it.
        let (client_conn, server_conn) = conn_pair();
        let (reader, mut w) = server_conn;
        thread::spawn(move || {
            let mut r = BufReader::new(reader);
            while let Ok(Some(body)) = read_frame(&mut r) {
                let Ok(msg) = serde_json::from_slice::<Value>(&body) else {
                    continue;
                };
                if msg.get("method").and_then(Value::as_str) == Some("initialize") {
                    reply_ok(&mut w, &msg["id"], json!({"capabilities": {}}));
                }
            }
        });
        let mut c = ready_client(client_conn);
        c.ready_deadline = Duration::ZERO;
        c.call_timeout = Duration::from_millis(40);
        match c.await_ready("/work/main.rs", "fn main() {}\n", 0, 3) {
            Err(LspError::ReadyProbeDeadline { last, .. }) => assert_eq!(
                last,
                ProbeAnswer::NoResponse {
                    after: Duration::from_millis(40)
                }
            ),
            other => panic!("want ReadyProbeDeadline, got {other:?}"),
        }
    }

    /// When a status server pushes its statuses.
    #[derive(Clone, Copy)]
    enum StatusAt {
        /// Right after the handshake.
        Initialized,
        /// Inside the first definition probe, ahead of its `[]` answer: the
        /// failure that lands during a probe.
        FirstProbe,
    }

    /// A server that pushes each of `statuses` as a status notification at
    /// `at`, then answers every definition with `[]` — the server that has
    /// given up and says so only out of band. Returns the definition count.
    fn spawn_status_server(
        server_conn: (PipeReader, PipeWriter),
        statuses: Vec<(String, Value)>,
        at: StatusAt,
    ) -> Arc<AtomicUsize> {
        let probes = Arc::new(AtomicUsize::new(0));
        let seen = Arc::clone(&probes);
        let (reader, mut w) = server_conn;
        thread::spawn(move || {
            let mut r = BufReader::new(reader);
            let push = |w: &mut PipeWriter| {
                for (method, params) in &statuses {
                    write_frame(
                        w,
                        &json!({"jsonrpc": "2.0", "method": method, "params": params}),
                    )
                    .unwrap();
                }
            };
            while let Ok(Some(body)) = read_frame(&mut r) {
                let Ok(msg) = serde_json::from_slice::<Value>(&body) else {
                    continue;
                };
                let id = msg.get("id").cloned().unwrap_or(Value::Null);
                match msg.get("method").and_then(Value::as_str).unwrap_or("") {
                    "initialize" => reply_ok(&mut w, &id, json!({"capabilities": {}})),
                    "initialized" if matches!(at, StatusAt::Initialized) => push(&mut w),
                    "textDocument/definition" => {
                        let n = seen.fetch_add(1, Ordering::SeqCst);
                        if n == 0 && matches!(at, StatusAt::FirstProbe) {
                            push(&mut w);
                        }
                        reply_ok(&mut w, &id, json!([]))
                    }
                    "shutdown" => reply_ok(&mut w, &id, Value::Null),
                    "exit" => break,
                    _ if !id.is_null() => reply_err(&mut w, &id, "method not found"),
                    _ => {}
                }
            }
        });
        probes
    }

    fn server_status(health: &str, quiescent: bool, message: &str) -> (String, Value) {
        (
            "experimental/serverStatus".to_string(),
            json!({"health": health, "quiescent": quiescent, "message": message}),
        )
    }

    fn status_rule() -> ReadyFailure {
        ReadyFailure {
            method: "experimental/serverStatus".to_string(),
            when: json!({"health": "error", "quiescent": true}),
            message_pointer: Some("/message".to_string()),
            mode: ReadyMode::Latest,
        }
    }

    #[test]
    fn the_read_loop_stores_only_declared_methods() {
        let mut statuses: Vec<(String, Value)> = (0..50)
            .map(|i| (format!("$/noise{i}"), json!({"i": i})))
            .collect();
        statuses.push(server_status("ok", true, "fine"));
        let (client_conn, server_conn) = conn_pair();
        spawn_status_server(server_conn, statuses, StatusAt::Initialized);
        let mut c = status_client(client_conn, vec![status_rule()], Duration::from_secs(10));
        round_trip(&mut c);
        let watch = lock(&c.status);
        let kept: Vec<&String> = watch.latest.keys().collect();
        assert_eq!(kept, vec!["experimental/serverStatus"]);
    }

    /// Handshakes against a status server, then gates. The statuses are sent
    /// on `initialized`; the round trip stores ALL of them before the
    /// pre-probe check, which could otherwise see only a prefix.
    fn await_ready_under(
        statuses: Vec<(String, Value)>,
        rules: Vec<ReadyFailure>,
        deadline: Duration,
    ) -> (Result<(), LspError>, Duration) {
        let (client_conn, server_conn) = conn_pair();
        spawn_status_server(server_conn, statuses, StatusAt::Initialized);
        let mut c = status_client(client_conn, rules, deadline);
        round_trip(&mut c);
        let start = Instant::now();
        let got = c.await_ready("/work/main.rs", "fn main() {}\n", 0, 3);
        (got, start.elapsed())
    }

    fn status_client(
        conn: (PipeReader, PipeWriter),
        rules: Vec<ReadyFailure>,
        deadline: Duration,
    ) -> Client {
        let mut c = ready_client(conn);
        c.ready_retry = Duration::from_millis(5);
        c.ready_deadline = deadline;
        let mut cfg = c.config();
        cfg.ready_failures = rules;
        c.configure(cfg).expect("valid configuration");
        c.initialize("file:///work").unwrap();
        c
    }

    /// A status the server sent before a round trip's answer is stored before
    /// that answer is delivered, so after this returns the check sees it.
    fn round_trip(c: &mut Client) {
        let _refused = c.call("bage/barrier", json!({}), Duration::from_secs(5));
    }

    #[test]
    fn a_failure_already_reported_sends_no_probe() {
        let (client_conn, server_conn) = conn_pair();
        let probes = spawn_status_server(
            server_conn,
            vec![server_status("error", true, "Failed to load workspaces.")],
            StatusAt::Initialized,
        );
        let mut c = status_client(client_conn, vec![status_rule()], Duration::from_secs(10));
        round_trip(&mut c);
        let got = c.await_ready("/work/main.rs", "fn main() {}\n", 0, 3);
        assert!(
            matches!(got, Err(LspError::ServerReported { .. })),
            "got {got:?}"
        );
        round_trip(&mut c);
        assert_eq!(
            probes.load(Ordering::SeqCst),
            0,
            "a server that already said it failed must not be probed"
        );
    }

    #[test]
    fn a_failure_reported_during_the_last_probe_is_not_a_deadline() {
        let (client_conn, server_conn) = conn_pair();
        let probes = spawn_status_server(
            server_conn,
            vec![server_status("error", true, "Failed to load workspaces.")],
            StatusAt::FirstProbe,
        );
        // A zero deadline makes the first probe the last one.
        let mut c = status_client(client_conn, vec![status_rule()], Duration::ZERO);
        let got = c.await_ready("/work/main.rs", "fn main() {}\n", 0, 3);
        match got {
            Err(LspError::ServerReported { ref message, .. }) => {
                assert_eq!(message, "Failed to load workspaces.");
            }
            other => panic!("want ServerReported, got {other:?}"),
        }
        assert_eq!(probes.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn readiness_errors_print_the_server_stderr() {
        let stderr_of =
            |c: &Client| lock(&c.stderr).push(b"cargo: failed to find a workspace root\n");
        let (client_conn, server_conn) = conn_pair();
        spawn_status_server(
            server_conn,
            vec![server_status("error", true, "Failed to load workspaces.")],
            StatusAt::FirstProbe,
        );
        let mut c = status_client(client_conn, vec![status_rule()], Duration::from_secs(10));
        lock(&c.stderr).captured = true;
        stderr_of(&c);
        let reported = c
            .await_ready("/work/main.rs", "fn main() {}\n", 0, 3)
            .unwrap_err();

        let (client_conn, server_conn) = conn_pair();
        spawn_status_server(server_conn, Vec::new(), StatusAt::Initialized);
        let mut c = status_client(client_conn, Vec::new(), Duration::from_millis(20));
        lock(&c.stderr).captured = true;
        stderr_of(&c);
        let deadline = c
            .await_ready("/work/main.rs", "fn main() {}\n", 0, 3)
            .unwrap_err();

        for err in [reported, deadline] {
            assert!(
                matches!(
                    err,
                    LspError::ServerReported { .. } | LspError::ReadyProbeDeadline { .. }
                ),
                "{err:?}"
            );
            let shown = err.to_string();
            assert!(
                shown.contains("server stderr:\ncargo: failed to find a workspace root"),
                "the printed error must carry the server's stderr: {shown}"
            );
        }
    }

    #[test]
    fn await_ready_stops_at_once_on_a_declared_failure_status() {
        let (got, took) = await_ready_under(
            vec![server_status("error", true, "Failed to load workspaces.")],
            vec![status_rule()],
            Duration::from_secs(10),
        );
        match got {
            Err(LspError::ServerReported {
                ref method,
                ref message,
                ref locations,
                ref stderr,
            }) => {
                assert_eq!(method, "experimental/serverStatus");
                assert_eq!(message, "Failed to load workspaces.");
                assert!(locations.is_empty(), "no diagnostic rule was declared");
                assert!(!stderr.captured, "an in-memory transport has no stderr");
            }
            other => panic!("want ServerReported, got {other:?}"),
        }
        assert!(
            took < Duration::from_secs(2),
            "must not wait out the deadline: {took:?}"
        );
    }

    fn quiescent_signal() -> ReadySignal {
        ReadySignal {
            method: "experimental/serverStatus".to_string(),
            when: json!({"quiescent": true}),
            mode: ReadyMode::Latest,
        }
    }

    /// Gates under `signals`, returning the outcome and how many probes the
    /// server saw.
    fn await_ready_signalled(
        statuses: Vec<(String, Value)>,
        signals: Vec<ReadySignal>,
    ) -> (Result<(), LspError>, usize) {
        let (client_conn, server_conn) = conn_pair();
        let probes = spawn_status_server(server_conn, statuses, StatusAt::Initialized);
        let mut c = ready_client(client_conn);
        c.ready_retry = Duration::from_millis(5);
        c.ready_deadline = Duration::from_millis(120);
        let mut cfg = c.config();
        cfg.ready_signals = signals;
        c.configure(cfg).expect("valid configuration");
        c.initialize("file:///work").unwrap();
        round_trip(&mut c);
        let got = c.await_ready("/work/main.rs", "fn main() {}\n", 0, 3);
        round_trip(&mut c);
        (got, probes.load(Ordering::SeqCst))
    }

    #[test]
    fn a_declared_ready_signal_not_yet_sent_holds_every_probe_and_names_itself() {
        // (statuses sent, the latest params the error must carry)
        let cases = [
            (Vec::new(), None),
            (
                vec![server_status("ok", false, "loading")],
                Some(server_status("ok", false, "loading").1),
            ),
            (
                vec![
                    server_status("ok", true, ""),
                    server_status("ok", false, "reloading"),
                ],
                Some(server_status("ok", false, "reloading").1),
            ),
        ];
        for (statuses, want_latest) in cases {
            let (got, probes) = await_ready_signalled(statuses.clone(), vec![quiescent_signal()]);
            assert_eq!(probes, 0, "{statuses:?}: probed a server still loading");
            match got {
                Err(LspError::ReadySignalDeadline {
                    ref signal,
                    ref latest,
                    after,
                    ..
                }) => {
                    assert_eq!(**signal, quiescent_signal(), "{statuses:?}");
                    assert_eq!(latest.as_deref(), want_latest.as_ref(), "{statuses:?}");
                    assert_eq!(after, Duration::from_millis(120));
                    let shown = got.as_ref().unwrap_err().to_string();
                    assert!(
                        shown.starts_with(
                            "lsp: not ready: experimental/serverStatus did not report \
                             {\"quiescent\":true} within 120ms; latest: "
                        ),
                        "{statuses:?}: {shown}"
                    );
                }
                other => panic!("{statuses:?}: want ReadySignalDeadline, got {other:?}"),
            }
        }
    }

    #[test]
    fn every_declared_signal_must_match_before_a_probe() {
        let other = ReadySignal {
            method: "$/loaded".to_string(),
            when: json!({"done": true}),
            mode: ReadyMode::Latest,
        };
        let (got, probes) = await_ready_signalled(
            vec![server_status("ok", true, "")],
            vec![quiescent_signal(), other.clone()],
        );
        assert_eq!(probes, 0, "one met signal of two let a probe through");
        assert!(
            matches!(got, Err(LspError::ReadySignalDeadline { ref signal, latest: None, .. })
                if **signal == other),
            "{got:?}"
        );
    }

    #[test]
    fn with_no_signal_declared_a_loading_status_does_not_hold_the_probe() {
        let (got, probes) =
            await_ready_signalled(vec![server_status("ok", false, "loading")], Vec::new());
        assert!(probes > 0, "undeclared, probing alone decides");
        assert!(
            matches!(
                got,
                Err(LspError::ReadyProbeDeadline {
                    last: ProbeAnswer::Empty,
                    ..
                })
            ),
            "{got:?}"
        );
    }

    #[test]
    fn a_dead_server_under_an_unmet_signal_fails_closed_at_once() {
        let (client_conn, server_conn) = conn_pair();
        let (reader, mut w) = server_conn;
        // Answers the handshake, then exits on the gate's didOpen having sent
        // no status at all.
        thread::spawn(move || {
            let mut r = BufReader::new(reader);
            while let Ok(Some(body)) = read_frame(&mut r) {
                let Ok(msg) = serde_json::from_slice::<Value>(&body) else {
                    continue;
                };
                let id = msg.get("id").cloned().unwrap_or(Value::Null);
                match msg.get("method").and_then(Value::as_str).unwrap_or("") {
                    "initialize" => reply_ok(&mut w, &id, json!({"capabilities": {}})),
                    "textDocument/didOpen" => break,
                    _ => {}
                }
            }
        });
        let mut c = ready_client(client_conn);
        c.ready_retry = Duration::from_millis(5);
        let mut cfg = c.config();
        cfg.ready_signals = vec![quiescent_signal()];
        c.configure(cfg).expect("valid configuration");
        c.initialize("file:///work").unwrap();
        let start = Instant::now();
        let got = c.await_ready("/work/main.rs", "fn main() {}\n", 0, 3);
        assert!(
            matches!(got, Err(LspError::Closed { ref method }) if method == "textDocument/definition"),
            "{got:?}"
        );
        assert!(
            start.elapsed() < Duration::from_secs(2),
            "a dead server must not wait out the {:?} deadline: {:?}",
            c.ready_deadline,
            start.elapsed()
        );
    }

    #[test]
    fn a_signal_alone_keeps_its_status_and_unwatching_it_forgets() {
        let mut watch = StatusWatch::default();
        watch.set_watch(Vec::new(), vec![quiescent_signal()], Vec::new());
        let (method, quiescent) = server_status("ok", true, "");
        watch.observe(&method, Some(&quiescent));
        assert_eq!(watch.unmet_signal(), None);
        assert_eq!(watch.failure(), None, "a signal is not a failure rule");
        watch.set_watch(Vec::new(), Vec::new(), Vec::new());
        watch.set_watch(Vec::new(), vec![quiescent_signal()], Vec::new());
        let unmet = watch.unmet_signal().expect("forgotten status cannot meet");
        assert_eq!(unmet, (quiescent_signal(), None));
    }

    #[test]
    fn a_paramless_notification_never_meets_an_empty_object() {
        let mut watch = StatusWatch::default();
        let signal = |when| ReadySignal {
            method: "$/loaded".to_string(),
            when,
            mode: ReadyMode::Latest,
        };
        watch.set_watch(Vec::new(), vec![signal(json!({}))], Vec::new());
        watch.observe("$/loaded", None);
        let unmet = watch.unmet_signal().expect("null is not an object");
        assert_eq!(unmet.1, Some(Value::Null));
        watch.set_watch(Vec::new(), vec![signal(Value::Null)], Vec::new());
        assert_eq!(watch.unmet_signal(), None, "null matches null");
    }

    #[test]
    fn a_met_ready_signal_lets_the_probe_decide() {
        let (got, probes) = await_ready_signalled(
            vec![
                server_status("ok", false, "loading"),
                server_status("ok", true, ""),
            ],
            vec![quiescent_signal()],
        );
        assert!(probes > 0, "a quiescent server must be probed");
        assert!(
            matches!(
                got,
                Err(LspError::ReadyProbeDeadline {
                    last: ProbeAnswer::Empty,
                    ..
                })
            ),
            "the probe, not the signal, decides once the signal is met: {got:?}"
        );
    }

    /// gopls's "done loading": one `window/showMessage`, on a method that
    /// goes on to carry unrelated messages.
    fn finished_loading(mode: ReadyMode) -> ReadySignal {
        ReadySignal {
            method: "window/showMessage".to_string(),
            when: json!({"message": "Finished loading packages."}),
            mode,
        }
    }

    fn show_message(kind: u8, message: &str) -> (String, Value) {
        (
            "window/showMessage".to_string(),
            json!({"type": kind, "message": message}),
        )
    }

    #[test]
    fn a_later_notification_withdraws_a_latest_signal_and_never_a_once_signal() {
        for mode in [ReadyMode::Latest, ReadyMode::Once] {
            let signal = finished_loading(mode);
            let mut watch = StatusWatch::default();
            watch.set_watch(Vec::new(), vec![signal.clone()], Vec::new());
            assert_eq!(
                watch.unmet_signal(),
                Some((signal.clone(), None)),
                "{mode:?}: nothing sent yet"
            );
            let (method, loading) = show_message(4, "Loading packages...");
            watch.observe(&method, Some(&loading));
            assert_eq!(
                watch.unmet_signal(),
                Some((signal.clone(), Some(loading))),
                "{mode:?}: another message on the method is not the signal"
            );
            let (_, finished) = show_message(3, "Finished loading packages.");
            watch.observe(&method, Some(&finished));
            assert_eq!(watch.unmet_signal(), None, "{mode:?}: the signal itself");
            let (_, later) = show_message(4, "Calculating file diagnostics...");
            watch.observe(&method, Some(&later));
            let want = match mode {
                ReadyMode::Latest => Some((signal.clone(), Some(later))),
                ReadyMode::Once => None,
            };
            assert_eq!(
                watch.unmet_signal(),
                want,
                "{mode:?}: after an unrelated message on the same method"
            );
        }
    }

    #[test]
    fn a_once_signal_is_kept_only_while_that_exact_declaration_stands() {
        let once = finished_loading(ReadyMode::Once);
        let (method, finished) = show_message(3, "Finished loading packages.");
        let (_, later) = show_message(3, "Done.");
        let mut watch = StatusWatch::default();
        watch.set_watch(Vec::new(), vec![once.clone()], Vec::new());
        watch.observe(&method, Some(&finished));
        watch.observe(&method, Some(&later));
        assert_eq!(watch.unmet_signal(), None);

        // Declared again, at another position: a warm server never repeats
        // the event, so what was seen must follow the declaration.
        watch.set_watch(
            Vec::new(),
            vec![quiescent_signal(), once.clone()],
            Vec::new(),
        );
        assert_eq!(watch.unmet_signal(), Some((quiescent_signal(), None)));
        let (status, quiescent) = server_status("ok", true, "");
        watch.observe(&status, Some(&quiescent));
        assert_eq!(
            watch.unmet_signal(),
            None,
            "the once signal moved, still met"
        );

        // Any other declaration starts from what is kept: the latest status.
        let other_text = ReadySignal {
            when: json!({"message": "Loaded."}),
            ..once.clone()
        };
        let as_state = finished_loading(ReadyMode::Latest);
        for changed in [other_text, as_state, once.clone()] {
            watch.set_watch(Vec::new(), vec![changed.clone()], Vec::new());
            assert_eq!(
                watch.unmet_signal(),
                Some((changed.clone(), Some(later.clone()))),
                "{changed:?} inherited another declaration's event"
            );
        }

        watch.observe(&method, Some(&finished));
        watch.observe(&method, Some(&later));
        assert_eq!(watch.unmet_signal(), None, "precondition: met again");
        watch.set_watch(Vec::new(), Vec::new(), Vec::new());
        watch.set_watch(Vec::new(), vec![once.clone()], Vec::new());
        assert_eq!(
            watch.unmet_signal(),
            Some((once, None)),
            "an unwatched method forgets, events included"
        );
    }

    #[test]
    fn a_once_signal_declared_after_its_event_is_met_by_the_kept_status() {
        let (method, finished) = show_message(3, "Finished loading packages.");
        let (_, later) = show_message(3, "Done.");
        let once = finished_loading(ReadyMode::Once);

        let mut watch = StatusWatch::default();
        watch.set_watch(
            Vec::new(),
            vec![finished_loading(ReadyMode::Latest)],
            Vec::new(),
        );
        watch.observe(&method, Some(&finished));
        watch.set_watch(Vec::new(), vec![once.clone()], Vec::new());
        assert_eq!(watch.unmet_signal(), None, "the kept status is the event");
        watch.observe(&method, Some(&later));
        assert_eq!(watch.unmet_signal(), None, "and it stays met");

        // Only the latest status of a watched method is kept, so an event
        // already superseded when the signal is declared was never seen.
        let mut watch = StatusWatch::default();
        watch.set_watch(
            Vec::new(),
            vec![finished_loading(ReadyMode::Latest)],
            Vec::new(),
        );
        watch.observe(&method, Some(&finished));
        watch.observe(&method, Some(&later));
        watch.set_watch(Vec::new(), vec![once.clone()], Vec::new());
        assert_eq!(watch.unmet_signal(), Some((once, Some(later))));
    }

    #[test]
    fn await_ready_probes_past_later_messages_under_once_and_holds_under_latest() {
        let loaded_then_busy = vec![
            show_message(4, "Loading packages..."),
            show_message(3, "Finished loading packages."),
            show_message(4, "Calculating file diagnostics..."),
            show_message(3, "Done."),
        ];
        let done = show_message(3, "Done.").1;

        let (got, probes) = await_ready_signalled(
            loaded_then_busy.clone(),
            vec![finished_loading(ReadyMode::Once)],
        );
        assert!(probes > 0, "a server that said it loaded must be probed");
        assert!(
            matches!(
                got,
                Err(LspError::ReadyProbeDeadline {
                    last: ProbeAnswer::Empty,
                    ..
                })
            ),
            "the probe decides once the event was seen: {got:?}"
        );

        let latest = finished_loading(ReadyMode::Latest);
        let (got, probes) = await_ready_signalled(loaded_then_busy, vec![latest.clone()]);
        assert_eq!(probes, 0, "read as a state, the event was withdrawn");
        assert!(
            matches!(got, Err(LspError::ReadySignalDeadline { ref signal, latest: Some(ref said), .. })
                if **signal == latest && **said == done),
            "{got:?}"
        );

        // The event never sent: a once signal holds the gate like any other.
        let once = finished_loading(ReadyMode::Once);
        let (got, probes) = await_ready_signalled(
            vec![
                show_message(4, "Loading packages..."),
                show_message(3, "Done."),
            ],
            vec![once.clone()],
        );
        assert_eq!(probes, 0, "probed a server that never said it loaded");
        assert!(
            matches!(got, Err(LspError::ReadySignalDeadline { ref signal, latest: Some(ref said), .. })
                if **signal == once && **said == done),
            "{got:?}"
        );
    }

    #[test]
    fn a_signal_declaration_silent_about_mode_is_latest_and_a_wrong_one_is_refused() {
        let declare = |extra: Value| {
            let mut declared = json!({
                "method": "window/showMessage",
                "when": {"message": "Finished loading packages."},
            });
            for (member, value) in extra.as_object().expect("an object of extra members") {
                declared[member] = value.clone();
            }
            serde_json::from_value::<ReadySignal>(declared)
        };
        assert_eq!(
            declare(json!({})).expect("the two-member form"),
            finished_loading(ReadyMode::Latest)
        );
        for (name, mode) in [("latest", ReadyMode::Latest), ("once", ReadyMode::Once)] {
            let declared = declare(json!({"mode": name})).expect(name);
            assert_eq!(declared, finished_loading(mode));
            assert_eq!(
                serde_json::to_value(&declared).expect("serializes")["mode"],
                json!(name)
            );
        }
        // Either mistake read as `latest` would be the hang the mode exists
        // to prevent, with nothing to say why.
        for wrong in [
            json!({"mode": "sticky"}),
            json!({"mode": "Once"}),
            json!({"mod": "once"}),
        ] {
            assert!(
                declare(wrong.clone()).is_err(),
                "{wrong} must be refused, never defaulted"
            );
        }
    }

    #[test]
    fn a_reload_announced_ahead_of_an_answer_voids_it() {
        const HOLD: Duration = Duration::from_millis(150);
        let (client_conn, server_conn) = conn_pair();
        let probes = Arc::new(AtomicUsize::new(0));
        let seen = Arc::clone(&probes);
        let (reader, mut w) = server_conn;
        thread::spawn(move || {
            let mut r = BufReader::new(reader);
            let status = |w: &mut PipeWriter, quiescent: bool| {
                let (method, params) = server_status("ok", quiescent, "");
                write_frame(
                    w,
                    &json!({"jsonrpc": "2.0", "method": method, "params": params}),
                )
                .unwrap();
            };
            let location = json!([{
                "uri": "file:///work/dep.rs",
                "range": {
                    "start": {"line": 0, "character": 0},
                    "end": {"line": 0, "character": 2},
                },
            }]);
            while let Ok(Some(body)) = read_frame(&mut r) {
                let Ok(msg) = serde_json::from_slice::<Value>(&body) else {
                    continue;
                };
                let id = msg.get("id").cloned().unwrap_or(Value::Null);
                match msg.get("method").and_then(Value::as_str).unwrap_or("") {
                    "initialize" => reply_ok(&mut w, &id, json!({"capabilities": {}})),
                    "initialized" => status(&mut w, true),
                    "textDocument/definition" => {
                        if seen.fetch_add(1, Ordering::SeqCst) == 0 {
                            status(&mut w, false);
                            reply_ok(&mut w, &id, location.clone());
                            thread::sleep(HOLD);
                            status(&mut w, true);
                        } else {
                            reply_ok(&mut w, &id, location.clone());
                        }
                    }
                    "shutdown" => reply_ok(&mut w, &id, Value::Null),
                    "exit" => break,
                    _ if !id.is_null() => reply_err(&mut w, &id, "method not found"),
                    _ => {}
                }
            }
        });
        let mut c = ready_client(client_conn);
        c.ready_retry = Duration::from_millis(5);
        let mut cfg = c.config();
        cfg.ready_signals = vec![quiescent_signal()];
        c.configure(cfg).expect("valid configuration");
        c.initialize("file:///work").unwrap();
        round_trip(&mut c);
        let start = Instant::now();
        c.await_ready("/work/main.rs", "fn main() {}\n", 0, 3)
            .unwrap();
        assert!(
            start.elapsed() >= HOLD,
            "returned on an answer the server voided: {:?}",
            start.elapsed()
        );
        assert_eq!(
            probes.load(Ordering::SeqCst),
            2,
            "the answer sent under quiescent:false must not end the wait"
        );
    }

    #[test]
    fn await_ready_ignores_a_failure_status_nobody_declared() {
        let (got, _) = await_ready_under(
            vec![server_status("error", true, "Failed to load workspaces.")],
            Vec::new(),
            Duration::from_millis(150),
        );
        assert!(
            matches!(got, Err(LspError::ReadyProbeDeadline { .. })),
            "undeclared: probing alone decides, got {got:?}"
        );
    }

    #[test]
    fn await_ready_keeps_probing_while_the_status_does_not_match() {
        // Still working (not quiescent), and a later recovery supersedes an
        // earlier failure: only the LATEST status counts.
        for statuses in [
            vec![server_status("error", false, "loading")],
            vec![
                server_status("error", true, "Failed to load workspaces."),
                server_status("ok", true, ""),
            ],
        ] {
            let (got, _) = await_ready_under(
                statuses.clone(),
                vec![status_rule()],
                Duration::from_millis(150),
            );
            assert!(
                matches!(got, Err(LspError::ReadyProbeDeadline { .. })),
                "{statuses:?}: want ReadyProbeDeadline, got {got:?}"
            );
        }
    }

    #[test]
    fn ready_failure_without_a_message_reports_the_whole_status() {
        let rule = ReadyFailure {
            message_pointer: None,
            ..status_rule()
        };
        let (got, _) = await_ready_under(
            vec![server_status("error", true, "boom")],
            vec![rule],
            Duration::from_secs(10),
        );
        match got {
            Err(LspError::ServerReported { ref message, .. }) => {
                assert!(
                    message.contains("\"health\":\"error\""),
                    "message: {message}"
                );
                assert!(message.contains("boom"), "message: {message}");
            }
            other => panic!("want ServerReported, got {other:?}"),
        }
    }

    #[test]
    fn value_contains_is_a_recursive_subset_match() {
        let have = json!({"health": "error", "quiescent": true, "extra": {"a": 1, "b": 2}});
        assert!(value_contains(&have, &json!({})));
        assert!(value_contains(&have, &json!({"health": "error"})));
        assert!(value_contains(&have, &json!({"extra": {"a": 1}})));
        assert!(!value_contains(&have, &json!({"extra": {"a": 2}})));
        assert!(!value_contains(&have, &json!({"missing": null})));
        assert!(!value_contains(&have, &json!({"quiescent": false})));
        assert!(!value_contains(
            &json!("error"),
            &json!({"health": "error"})
        ));
    }

    #[test]
    fn unwatching_a_status_forgets_it() {
        let mut watch = StatusWatch::default();
        watch.set_watch(vec![status_rule()], Vec::new(), Vec::new());
        let (method, failed) = server_status("error", true, "old failure");
        watch.latest.insert(method, failed);
        assert!(watch.failure().is_some());
        // Unwatched, a recovery notification would be dropped; re-watching
        // must not resurrect the failure it superseded.
        watch.set_watch(Vec::new(), Vec::new(), Vec::new());
        watch.set_watch(vec![status_rule()], Vec::new(), Vec::new());
        assert_eq!(watch.failure(), None);
    }

    #[test]
    fn a_once_failure_is_kept_only_while_its_exact_rule_stays_declared() {
        let once = ReadyFailure {
            mode: ReadyMode::Once,
            ..status_rule()
        };
        let message = |watch: &StatusWatch| watch.failure().map(|reported| reported.message);
        let mut watch = StatusWatch::default();
        watch.set_watch(vec![once.clone()], Vec::new(), Vec::new());
        // Two matches, so the one held is told apart from the latest one kept
        // for the method.
        let (method, first) = server_status("error", true, "first failure");
        let (_, second) = server_status("error", true, "second failure");
        watch.observe(&method, Some(&first));
        watch.observe(&method, Some(&second));

        // A caller that configures again without touching the rule must not
        // lose a failure the server will never repeat.
        watch.set_watch(vec![once.clone()], Vec::new(), Vec::new());
        assert_eq!(message(&watch), Some("first failure".to_string()));

        // A changed rule is a different question: what the old one saw does
        // not answer it, and neither does the notification still kept for
        // the method, though it matches.
        let changed = ReadyFailure {
            when: json!({"health": "error"}),
            ..once
        };
        watch.set_watch(vec![changed], Vec::new(), Vec::new());
        assert_eq!(watch.failure(), None);
        let (_, third) = server_status("error", false, "third failure");
        watch.observe(&method, Some(&third));
        assert_eq!(message(&watch), Some("third failure".to_string()));
    }

    // ---- diagnostics kept per document, and the rules judged on them ----

    /// One LSP `Diagnostic` as a server sends it, spanning columns 2 to 9 of
    /// `line`.
    fn wire_diagnostic(line: u32, severity: u8, source: &str, message: &str) -> Value {
        json!({
            "range": {
                "start": {"line": line, "character": 2},
                "end": {"line": line, "character": 9},
            },
            "severity": severity,
            "source": source,
            "message": message,
        })
    }

    fn publish_params(uri: &str, diagnostics: Vec<Value>) -> Value {
        json!({"uri": uri, "diagnostics": diagnostics})
    }

    /// A publish as a status server pushes it.
    fn published(uri: &str, diagnostics: Vec<Value>) -> (String, Value) {
        (
            PUBLISH_DIAGNOSTICS_METHOD.to_string(),
            publish_params(uri, diagnostics),
        )
    }

    fn diagnostic_rule(when: Value, file_name: Option<&str>, mode: ReadyMode) -> DiagnosticFailure {
        DiagnosticFailure {
            when,
            file_name: file_name.map(str::to_string),
            mode,
        }
    }

    /// A watch rooted at `/work` under `rules`.
    fn diagnostic_watch(rules: Vec<DiagnosticFailure>) -> StatusWatch {
        let mut watch = StatusWatch::default();
        watch.set_root(Path::new("/work"));
        watch.set_watch(Vec::new(), Vec::new(), rules);
        watch
    }

    /// (path, message) of each diagnostic, in the order given.
    fn summary(diagnostics: &[PublishedDiagnostic]) -> Vec<(&str, &str)> {
        diagnostics
            .iter()
            .map(|d| (d.path.as_str(), d.message.as_str()))
            .collect()
    }

    #[test]
    fn a_later_publish_replaces_a_documents_diagnostics_and_an_empty_one_clears_them() {
        let (a, go_mod) = ("file:///work/a.go", "file:///work/go.mod");
        let mut watch = diagnostic_watch(Vec::new());
        assert!(watch.published().is_empty());

        watch.publish(&publish_params(
            a,
            vec![
                wire_diagnostic(0, 1, "compiler", "first"),
                wire_diagnostic(3, 2, "compiler", "second"),
            ],
        ));
        watch.publish(&publish_params(
            go_mod,
            vec![wire_diagnostic(5, 1, "syntax", "unterminated")],
        ));
        assert_eq!(
            summary(&watch.published()),
            [
                ("a.go", "first"),
                ("a.go", "second"),
                ("go.mod", "unterminated")
            ],
            "by document, then in the server's order"
        );

        watch.publish(&publish_params(
            a,
            vec![wire_diagnostic(7, 1, "compiler", "third")],
        ));
        assert_eq!(
            summary(&watch.published()),
            [("a.go", "third"), ("go.mod", "unterminated")],
            "a later publish replaces that document's list and no other's"
        );

        watch.publish(&publish_params(a, Vec::new()));
        assert_eq!(
            summary(&watch.published()),
            [("go.mod", "unterminated")],
            "an empty publish clears that document and no other"
        );

        watch.publish(&publish_params(go_mod, Vec::new()));
        assert!(watch.published().is_empty());
        assert!(
            watch.diagnostics.is_empty(),
            "a cleared document leaves no entry behind"
        );
    }

    #[test]
    fn the_read_loop_keeps_each_documents_latest_diagnostics_with_no_rule_declared() {
        let import = json!({
            "range": {
                "start": {"line": 2, "character": 7},
                "end": {"line": 2, "character": 32},
            },
            "severity": 1,
            "source": "compiler",
            "code": "BrokenImport",
            "message": "could not import example.com/missing/pkg",
            "tags": [1],
        });
        let (client_conn, server_conn) = conn_pair();
        spawn_status_server(
            server_conn,
            vec![
                published(
                    "file:///work/a.go",
                    vec![wire_diagnostic(0, 1, "compiler", "superseded")],
                ),
                published(
                    "file:///work/go.mod",
                    vec![wire_diagnostic(5, 1, "syntax", "unterminated")],
                ),
                published("file:///work/a.go", vec![import.clone()]),
                published(
                    "file:///work/b.go",
                    vec![wire_diagnostic(1, 2, "compiler", "withdrawn")],
                ),
                published("file:///work/b.go", Vec::new()),
            ],
            StatusAt::Initialized,
        );
        let mut c = status_client(client_conn, Vec::new(), Duration::from_secs(10));
        round_trip(&mut c);
        assert_eq!(
            c.published_diagnostics(),
            vec![
                PublishedDiagnostic {
                    uri: "file:///work/a.go".to_string(),
                    path: "a.go".to_string(),
                    start_line: 2,
                    start_char: 7,
                    end_line: 2,
                    end_char: 32,
                    severity: Some(Severity::Error),
                    source: Some("compiler".to_string()),
                    code: Some("BrokenImport".to_string()),
                    message: "could not import example.com/missing/pkg".to_string(),
                    raw: import,
                },
                PublishedDiagnostic {
                    uri: "file:///work/go.mod".to_string(),
                    path: "go.mod".to_string(),
                    start_line: 5,
                    start_char: 2,
                    end_line: 5,
                    end_char: 9,
                    severity: Some(Severity::Error),
                    source: Some("syntax".to_string()),
                    code: None,
                    message: "unterminated".to_string(),
                    raw: wire_diagnostic(5, 1, "syntax", "unterminated"),
                },
            ]
        );
        c.check_failures()
            .expect("with no rule declared no diagnostic is a failure");
    }

    #[test]
    fn a_diagnostic_is_read_with_what_the_server_sent_and_nothing_it_did_not() {
        // (members beside range and message, severity, source, code)
        let cases = [
            (json!({}), None, None, None),
            (
                json!({"severity": 1, "source": "compiler", "code": "BrokenImport"}),
                Some(Severity::Error),
                Some("compiler"),
                Some("BrokenImport"),
            ),
            (
                json!({"severity": 2, "code": 5023}),
                Some(Severity::Warning),
                None,
                Some("5023"),
            ),
            (
                json!({"severity": 3, "source": "ts"}),
                Some(Severity::Information),
                Some("ts"),
                None,
            ),
            (json!({"severity": 4}), Some(Severity::Hint), None, None),
            (json!({"severity": 9}), Some(Severity::Other(9)), None, None),
        ];
        for (extra, severity, source, code) in cases {
            let mut raw = json!({
                "range": {
                    "start": {"line": 4, "character": 13},
                    "end": {"line": 5, "character": 1},
                },
                "message": "said",
            });
            for (member, value) in extra.as_object().expect("an object of extra members") {
                raw[member] = value.clone();
            }
            let got = PublishedDiagnostic::decode("file:///work/a.go", "a.go", &raw)
                .unwrap_or_else(|| panic!("{raw} is a well-formed diagnostic"));
            assert_eq!(
                (got.start_line, got.start_char, got.end_line, got.end_char),
                (4, 13, 5, 1),
                "{raw}"
            );
            assert_eq!(got.severity, severity, "{raw}");
            assert_eq!(got.source.as_deref(), source, "{raw}");
            assert_eq!(got.code.as_deref(), code, "{raw}");
            assert_eq!(
                (got.uri.as_str(), got.path.as_str()),
                ("file:///work/a.go", "a.go")
            );
            assert_eq!(got.message, "said");
            assert_eq!(got.raw, raw);
        }
    }

    #[test]
    fn a_malformed_publish_changes_nothing() {
        let a = "file:///work/a.go";
        let mut watch = diagnostic_watch(Vec::new());
        watch.publish(&publish_params(
            a,
            vec![wire_diagnostic(0, 1, "compiler", "kept")],
        ));
        let before = watch.published();
        assert_eq!(summary(&before), [("a.go", "kept")]);

        let range = wire_diagnostic(1, 1, "compiler", "new")["range"].clone();
        for broken in [
            json!({"message": "no range"}),
            json!({"range": range}),
            json!({"range": "0:0", "message": "a range that is not one"}),
            json!("not an object"),
        ] {
            watch.publish(&publish_params(
                a,
                vec![wire_diagnostic(1, 1, "compiler", "new"), broken.clone()],
            ));
            assert_eq!(watch.published(), before, "{broken}");
        }
        for params in [
            json!({"uri": a}),
            json!({"diagnostics": []}),
            json!({"uri": 7, "diagnostics": []}),
            json!({"uri": a, "diagnostics": {}}),
            Value::Null,
        ] {
            watch.publish(&params);
            assert_eq!(watch.published(), before, "{params}");
        }
    }

    #[test]
    fn a_rule_selects_one_diagnostic_by_its_declared_fields_and_file_name() {
        let coded = |line, source: &str, code: Value, message: &str| {
            let mut d = wire_diagnostic(line, 1, source, message);
            d["code"] = code;
            d
        };
        let mut watch = diagnostic_watch(Vec::new());
        watch.publish(&publish_params(
            "file:///work/a.go",
            vec![
                wire_diagnostic(0, 2, "go list", "initialization failed"),
                coded(2, "compiler", json!("BrokenImport"), "could not import"),
            ],
        ));
        watch.publish(&publish_params(
            "file:///work/go.mod",
            vec![
                wire_diagnostic(5, 1, "syntax", "unterminated block"),
                wire_diagnostic(2, 2, "go mod tidy", "unused requirement"),
            ],
        ));
        watch.publish(&publish_params(
            "file:///work/sub/b.go",
            vec![coded(
                3,
                "compiler",
                json!("IncompatibleAssign"),
                "cannot use",
            )],
        ));
        watch.publish(&publish_params(
            "file:///work/tsconfig.json",
            vec![coded(1, "ts", json!(5023), "unknown compiler option")],
        ));

        // (when, file name pattern, the messages it must select)
        let cases: Vec<(Value, Option<&str>, Vec<&str>)> = vec![
            (
                json!({"source": "go list"}),
                None,
                vec!["initialization failed"],
            ),
            (
                json!({"severity": 1}),
                Some("go.mod"),
                vec!["unterminated block"],
            ),
            (
                json!({"severity": 1}),
                Some("*.go"),
                vec!["could not import", "cannot use"],
            ),
            (
                json!({}),
                Some("go.mod"),
                vec!["unterminated block", "unused requirement"],
            ),
            (
                json!({"code": "BrokenImport"}),
                None,
                vec!["could not import"],
            ),
            (json!({"code": 5023}), None, vec!["unknown compiler option"]),
            // Matched as the server sent it: a number is not its digits.
            (json!({"code": "5023"}), None, vec![]),
            (
                json!({"severity": 1, "source": "compiler"}),
                Some("a.*"),
                vec!["could not import"],
            ),
            (json!({"source": "nobody"}), None, vec![]),
            // The pattern is the whole file name, and only the file name.
            (json!({"severity": 1}), Some("mod"), vec![]),
            (json!({"severity": 1}), Some("sub"), vec![]),
            (json!({"severity": 1}), Some("sub/*"), vec![]),
        ];
        for (when, file_name, want) in cases {
            let rule = diagnostic_rule(when, file_name, ReadyMode::Latest);
            watch.set_watch(Vec::new(), Vec::new(), vec![rule.clone()]);
            let failing = watch.failing_diagnostics();
            let got: Vec<&str> = failing.iter().map(|d| d.message.as_str()).collect();
            assert_eq!(got, want, "{rule:?}");
            assert_eq!(
                watch.failure().is_some(),
                !want.is_empty(),
                "{rule:?}: a rule fails exactly when it selects a diagnostic"
            );
        }
    }

    #[test]
    fn a_file_name_pattern_matches_whole_names_with_a_star_for_any_run() {
        // (pattern, name, whether it matches)
        let cases = [
            ("go.mod", "go.mod", true),
            ("go.mod", "go.modx", false),
            ("go.mod", "xgo.mod", false),
            ("Go.mod", "go.mod", false),
            ("*.go", "a.go", true),
            ("*.go", ".go", true),
            ("*.go", "a.go.bak", false),
            ("*", "", true),
            ("*", "anything", true),
            ("", "", true),
            ("", "a", false),
            ("a*b*c", "abc", true),
            ("a*b*c", "aXbYc", true),
            ("a*b*c", "aXbYcZ", false),
            ("a*b*c", "abcbc", true),
            ("a**b", "ab", true),
            ("*.d.ts", "lib.dom.d.ts", true),
            ("tsconfig*.json", "tsconfig.build.json", true),
            ("tsconfig*.json", "tsconfig.json", true),
            // Only `*` is special.
            ("?.go", "a.go", false),
            ("[ab].go", "a.go", false),
            ("*é", "café", true),
        ];
        for (pattern, name, want) in cases {
            assert_eq!(
                wildcard_match(pattern, name),
                want,
                "{pattern:?} on {name:?}"
            );
        }
    }

    #[test]
    fn a_declared_diagnostic_stops_readiness_at_once_with_every_location() {
        let import = {
            let mut d = wire_diagnostic(2, 1, "compiler", "could not import example.com/x");
            d["code"] = json!("BrokenImport");
            d
        };
        let (client_conn, server_conn) = conn_pair();
        let probes = spawn_status_server(
            server_conn,
            vec![
                published(
                    "file:///work/go.mod",
                    vec![wire_diagnostic(5, 1, "syntax", "unterminated block")],
                ),
                published(
                    "file:///work/a.go",
                    vec![
                        wire_diagnostic(0, 2, "go list", "initialization failed"),
                        wire_diagnostic(4, 2, "compiler", "unused variable"),
                    ],
                ),
                published("file:///work/b.go", vec![import]),
            ],
            StatusAt::Initialized,
        );
        let mut c = ready_client(client_conn);
        c.ready_retry = Duration::from_millis(5);
        let mut cfg = c.config();
        cfg.diagnostic_failures = vec![
            diagnostic_rule(json!({"source": "go list"}), None, ReadyMode::Latest),
            diagnostic_rule(json!({"severity": 1}), None, ReadyMode::Latest),
        ];
        c.configure(cfg).expect("valid configuration");
        c.initialize("file:///work").unwrap();
        round_trip(&mut c);

        let start = Instant::now();
        let got = c.await_ready("/work/a.go", "package t\n", 0, 3);
        assert!(
            start.elapsed() < Duration::from_secs(2),
            "must not wait out the deadline: {:?}",
            start.elapsed()
        );
        match got {
            Err(LspError::ServerReported {
                ref method,
                ref message,
                ref locations,
                ..
            }) => {
                assert_eq!(method, PUBLISH_DIAGNOSTICS_METHOD);
                assert_eq!(
                    message, "initialization failed",
                    "the first failing diagnostic's message stands for the report"
                );
                assert_eq!(
                    summary(locations),
                    [
                        ("a.go", "initialization failed"),
                        ("b.go", "could not import example.com/x"),
                        ("go.mod", "unterminated block"),
                    ],
                    "every diagnostic a rule selects, and none it does not"
                );
                let go_mod = &locations[2];
                assert_eq!(go_mod.uri, "file:///work/go.mod");
                assert_eq!(
                    (
                        go_mod.start_line,
                        go_mod.start_char,
                        go_mod.end_line,
                        go_mod.end_char
                    ),
                    (5, 2, 5, 9)
                );
                assert_eq!(go_mod.severity, Some(Severity::Error));
                assert_eq!(go_mod.source.as_deref(), Some("syntax"));
                assert_eq!(locations[1].code.as_deref(), Some("BrokenImport"));
            }
            ref other => panic!("want ServerReported, got {other:?}"),
        }
        assert_eq!(
            got.unwrap_err().to_string(),
            "lsp: not ready: server reported failure via textDocument/publishDiagnostics: \
             initialization failed\
             \n  at a.go:1:3: initialization failed [go list]\
             \n  at b.go:3:3: could not import example.com/x [compiler BrokenImport]\
             \n  at go.mod:6:3: unterminated block [syntax]"
        );
        round_trip(&mut c);
        assert_eq!(
            probes.load(Ordering::SeqCst),
            0,
            "a server that already reported the failure must not be probed"
        );
    }

    #[test]
    fn a_withdrawn_diagnostic_stops_failing_under_latest_and_keeps_failing_under_once() {
        let a = "file:///work/a.go";
        let failing = wire_diagnostic(0, 2, "go list", "initialization failed");
        for mode in [ReadyMode::Latest, ReadyMode::Once] {
            let rule = diagnostic_rule(json!({"source": "go list"}), None, mode);
            let mut watch = diagnostic_watch(vec![rule]);
            assert_eq!(watch.failure(), None, "{mode:?}: nothing published yet");

            watch.publish(&publish_params(
                a,
                vec![
                    failing.clone(),
                    wire_diagnostic(4, 1, "compiler", "another matter"),
                ],
            ));
            let reported = watch.failure().expect("the rule selects a diagnostic");
            assert_eq!(reported.method, PUBLISH_DIAGNOSTICS_METHOD);
            assert_eq!(reported.message, "initialization failed");
            assert_eq!(
                summary(&reported.locations),
                [("a.go", "initialization failed")]
            );

            // What a server does when the document is re-opened or repaired.
            watch.publish(&publish_params(a, Vec::new()));
            let after = watch.failure();
            match mode {
                ReadyMode::Latest => assert_eq!(after, None, "withdrawn, so no longer held"),
                ReadyMode::Once => assert_eq!(
                    after,
                    Some(reported),
                    "an event is not unsaid by a later publish"
                ),
            }

            watch.publish(&publish_params(a, vec![failing.clone()]));
            let again = watch
                .failure()
                .unwrap_or_else(|| panic!("{mode:?}: published again, so held again"));
            assert_eq!(
                summary(&again.locations),
                [("a.go", "initialization failed")],
                "{mode:?}: the same diagnostic sent twice is one location"
            );
        }
    }

    #[test]
    fn what_a_once_diagnostic_rule_saw_lasts_as_long_as_that_rule_is_declared() {
        let a = "file:///work/a.go";
        let once = diagnostic_rule(json!({"source": "go list"}), None, ReadyMode::Once);
        let mut watch = diagnostic_watch(Vec::new());
        watch.publish(&publish_params(
            a,
            vec![wire_diagnostic(0, 2, "go list", "initialization failed")],
        ));
        assert_eq!(watch.failure(), None, "no rule declared yet");

        watch.set_watch(Vec::new(), Vec::new(), vec![once.clone()]);
        watch.publish(&publish_params(a, Vec::new()));
        assert!(
            watch.failure().is_some(),
            "a rule declared while its diagnostic was published remembers it"
        );

        watch.set_watch(Vec::new(), Vec::new(), Vec::new());
        watch.set_watch(Vec::new(), Vec::new(), vec![once]);
        assert_eq!(
            watch.failure(),
            None,
            "an undeclared rule forgets what it saw"
        );
    }

    #[test]
    fn a_once_rule_remembers_per_document_only_what_it_last_matched_there() {
        let (a, b) = ("file:///work/a.go", "file:///work/b.go");
        let rule = diagnostic_rule(json!({"source": "compiler"}), None, ReadyMode::Once);
        let mut watch = diagnostic_watch(vec![rule]);
        // A document edited over a long session: every publish a new error.
        for n in 0..50 {
            watch.publish(&publish_params(
                a,
                vec![wire_diagnostic(n, 1, "compiler", &format!("error {n}"))],
            ));
        }
        watch.publish(&publish_params(
            b,
            vec![wire_diagnostic(1, 1, "compiler", "other document")],
        ));
        // Neither a publish the rule selects nothing in nor a withdrawal
        // replaces what the rule last matched in that document.
        watch.publish(&publish_params(
            a,
            vec![wire_diagnostic(0, 2, "lint", "not selected")],
        ));
        watch.publish(&publish_params(a, Vec::new()));
        watch.publish(&publish_params(b, Vec::new()));

        let reported = watch.failure().expect("a declared once rule keeps holding");
        assert_eq!(
            summary(&reported.locations),
            [("a.go", "error 49"), ("b.go", "other document")],
            "one publish's matches per document, however many came before"
        );
        assert_eq!(
            watch
                .seen
                .iter()
                .flat_map(BTreeMap::values)
                .map(Vec::len)
                .sum::<usize>(),
            2,
            "the store holds what is reported and nothing older"
        );
    }

    #[test]
    fn one_once_rules_match_never_displaces_what_another_once_rule_matched() {
        let a = "file:///work/a.go";
        let first = diagnostic_rule(json!({"source": "go list"}), None, ReadyMode::Once);
        let second = diagnostic_rule(json!({"source": "compiler"}), None, ReadyMode::Once);
        let mut watch = diagnostic_watch(vec![first.clone(), second.clone()]);
        watch.publish(&publish_params(
            a,
            vec![wire_diagnostic(0, 2, "go list", "initialization failed")],
        ));
        // The same document, now failing only the other rule, then repaired.
        watch.publish(&publish_params(
            a,
            vec![wire_diagnostic(4, 1, "compiler", "other")],
        ));
        watch.publish(&publish_params(a, Vec::new()));

        let both = watch.failure().expect("both rules matched");
        assert_eq!(
            summary(&both.locations),
            [("a.go", "initialization failed"), ("a.go", "other")],
            "each rule reports what it matched, in rule order within a document"
        );

        for (kept, message) in [(first, "initialization failed"), (second, "other")] {
            let mut alone = diagnostic_watch(vec![
                diagnostic_rule(json!({"source": "go list"}), None, ReadyMode::Once),
                diagnostic_rule(json!({"source": "compiler"}), None, ReadyMode::Once),
            ]);
            alone.publish(&publish_params(
                a,
                vec![wire_diagnostic(0, 2, "go list", "initialization failed")],
            ));
            alone.publish(&publish_params(
                a,
                vec![wire_diagnostic(4, 1, "compiler", "other")],
            ));
            alone.publish(&publish_params(a, Vec::new()));
            alone.set_watch(Vec::new(), Vec::new(), vec![kept]);
            let reported = alone
                .failure()
                .unwrap_or_else(|| panic!("the rule that matched {message:?} still holds"));
            assert_eq!(summary(&reported.locations), [("a.go", message)]);
        }
    }

    #[test]
    fn remembered_diagnostics_are_listed_by_document_not_by_rule() {
        let (a, b) = ("file:///work/a.go", "file:///work/b.go");
        // Rule order and document order disagree: the first rule remembers
        // the later document.
        let mut watch = diagnostic_watch(vec![
            diagnostic_rule(json!({"source": "go list"}), None, ReadyMode::Once),
            diagnostic_rule(json!({"source": "compiler"}), None, ReadyMode::Once),
        ]);
        watch.publish(&publish_params(
            b,
            vec![wire_diagnostic(0, 2, "go list", "initialization failed")],
        ));
        watch.publish(&publish_params(
            a,
            vec![wire_diagnostic(4, 1, "compiler", "other")],
        ));
        watch.publish(&publish_params(a, Vec::new()));
        watch.publish(&publish_params(b, Vec::new()));

        let reported = watch.failure().expect("both rules matched");
        assert_eq!(
            summary(&reported.locations),
            [("a.go", "other"), ("b.go", "initialization failed")],
            "withdrawn diagnostics are listed by document, whichever rule remembered them"
        );
    }

    #[test]
    fn a_once_rule_keeps_its_memory_only_under_that_exact_declaration() {
        let a = "file:///work/a.go";
        let rule = diagnostic_rule(json!({"source": "go list"}), None, ReadyMode::Once);
        let mut watch = diagnostic_watch(vec![rule.clone()]);
        watch.publish(&publish_params(
            a,
            vec![wire_diagnostic(0, 2, "go list", "initialization failed")],
        ));
        watch.publish(&publish_params(a, Vec::new()));

        // Declared again beside a new rule: the memory follows the rule.
        let other = diagnostic_rule(json!({"severity": 1}), None, ReadyMode::Latest);
        watch.set_watch(Vec::new(), Vec::new(), vec![other, rule]);
        assert_eq!(
            summary(&watch.failure().expect("still declared").locations),
            [("a.go", "initialization failed")]
        );

        // A different rule selecting the same withdrawn diagnostic never saw
        // it, and the latest mode of the same rule reads only what is held.
        for changed in [
            diagnostic_rule(json!({}), None, ReadyMode::Once),
            diagnostic_rule(json!({"source": "go list"}), Some("*.go"), ReadyMode::Once),
            diagnostic_rule(json!({"source": "go list"}), None, ReadyMode::Latest),
        ] {
            let mut redeclared = diagnostic_watch(vec![diagnostic_rule(
                json!({"source": "go list"}),
                None,
                ReadyMode::Once,
            )]);
            redeclared.publish(&publish_params(
                a,
                vec![wire_diagnostic(0, 2, "go list", "initialization failed")],
            ));
            redeclared.publish(&publish_params(a, Vec::new()));
            redeclared.set_watch(Vec::new(), Vec::new(), vec![changed.clone()]);
            assert_eq!(redeclared.failure(), None, "{changed:?}");
        }
    }

    #[test]
    fn a_notification_failure_names_itself_and_carries_the_located_diagnostics() {
        let raw = wire_diagnostic(0, 1, "rustc", "unresolved import");
        let mut watch = StatusWatch::default();
        watch.set_root(Path::new("/work"));
        watch.set_watch(
            vec![status_rule()],
            Vec::new(),
            vec![diagnostic_rule(
                json!({"source": "rustc"}),
                None,
                ReadyMode::Latest,
            )],
        );
        let (method, failed) = server_status("error", true, "Failed to load workspaces.");
        watch.observe(&method, Some(&failed));
        watch.publish(&publish_params(
            "file:///work/src/lib.rs",
            vec![raw.clone()],
        ));
        let located =
            PublishedDiagnostic::decode("file:///work/src/lib.rs", "src/lib.rs", &raw).unwrap();
        assert_eq!(
            watch.failure(),
            Some(Reported {
                method,
                message: "Failed to load workspaces.".to_string(),
                locations: vec![located],
            })
        );
    }

    #[test]
    fn a_whole_notification_rule_on_the_publish_method_sees_only_the_last_document() {
        let whole = ReadyFailure {
            method: PUBLISH_DIAGNOSTICS_METHOD.to_string(),
            when: json!({"uri": "file:///work/go.mod"}),
            message_pointer: Some("/diagnostics/0/message".to_string()),
            mode: ReadyMode::Latest,
        };
        let go_mod = published(
            "file:///work/go.mod",
            vec![wire_diagnostic(5, 1, "syntax", "unterminated block")],
        );
        let (got, _) = await_ready_under(
            vec![go_mod.clone()],
            vec![whole.clone()],
            Duration::from_secs(10),
        );
        match got {
            Err(LspError::ServerReported {
                ref method,
                ref message,
                ref locations,
                ..
            }) => {
                assert_eq!(method, PUBLISH_DIAGNOSTICS_METHOD);
                assert_eq!(message, "unterminated block");
                assert!(locations.is_empty(), "no diagnostic rule was declared");
            }
            other => panic!("want ServerReported, got {other:?}"),
        }

        // The same failure, still published, hidden by another document's
        // publish: what a per-diagnostic rule exists to see past.
        let then_another = vec![go_mod, published("file:///work/a.go", Vec::new())];
        let (got, _) = await_ready_under(
            then_another.clone(),
            vec![whole],
            Duration::from_millis(150),
        );
        assert!(
            matches!(got, Err(LspError::ReadyProbeDeadline { .. })),
            "{got:?}"
        );

        let (client_conn, server_conn) = conn_pair();
        spawn_status_server(server_conn, then_another, StatusAt::Initialized);
        let mut c = ready_client(client_conn);
        let mut cfg = c.config();
        cfg.diagnostic_failures = vec![diagnostic_rule(
            json!({"source": "syntax"}),
            Some("go.mod"),
            ReadyMode::Latest,
        )];
        c.configure(cfg).expect("valid configuration");
        c.initialize("file:///work").unwrap();
        round_trip(&mut c);
        match c.check_failures() {
            Err(LspError::ServerReported { ref locations, .. }) => {
                assert_eq!(summary(locations), [("go.mod", "unterminated block")]);
            }
            other => panic!("want ServerReported, got {other:?}"),
        }
    }

    #[test]
    fn check_failures_reports_what_arrived_after_the_gate_passed() {
        let (client_conn, server_conn) = conn_pair();
        let (reader, mut w) = server_conn;
        thread::spawn(move || {
            let mut r = BufReader::new(reader);
            let (method, late) = published("file:///work/src/lib.rs", {
                let mut d = wire_diagnostic(0, 1, "rustc", "unresolved import `missing_crate`");
                d["code"] = json!("E0432");
                vec![d]
            });
            while let Ok(Some(body)) = read_frame(&mut r) {
                let Ok(msg) = serde_json::from_slice::<Value>(&body) else {
                    continue;
                };
                let id = msg.get("id").cloned().unwrap_or(Value::Null);
                match msg.get("method").and_then(Value::as_str).unwrap_or("") {
                    "initialize" => reply_ok(&mut w, &id, json!({"capabilities": {}})),
                    "textDocument/definition" => reply_ok(
                        &mut w,
                        &id,
                        json!([{
                            "uri": "file:///work/src/util.rs",
                            "range": {
                                "start": {"line": 0, "character": 7},
                                "end": {"line": 0, "character": 13},
                            },
                        }]),
                    ),
                    // The server's own later work, on the test's cue: sent
                    // ahead of the answer, so it is stored once the call
                    // returns.
                    "test/checked" => {
                        write_frame(
                            &mut w,
                            &json!({"jsonrpc": "2.0", "method": method, "params": late}),
                        )
                        .unwrap();
                        reply_ok(&mut w, &id, Value::Null);
                    }
                    "shutdown" => reply_ok(&mut w, &id, Value::Null),
                    "exit" => break,
                    _ if !id.is_null() => reply_err(&mut w, &id, "method not found"),
                    _ => {}
                }
            }
        });
        let mut c = ready_client(client_conn);
        let mut cfg = c.config();
        cfg.diagnostic_failures = vec![diagnostic_rule(
            json!({"source": "rustc", "severity": 1}),
            None,
            ReadyMode::Latest,
        )];
        c.configure(cfg).expect("valid configuration");
        c.initialize("file:///work").unwrap();

        c.await_ready("/work/src/lib.rs", "use missing_crate::Thing;\n", 0, 3)
            .expect("the probe resolves and nothing has been reported yet");
        c.check_failures()
            .expect("Ok says only that no declared failure has arrived");
        assert!(c.published_diagnostics().is_empty());

        c.call("test/checked", json!({}), Duration::from_secs(5))
            .unwrap();
        for ask in 0..2 {
            match c.check_failures() {
                Err(LspError::ServerReported {
                    ref method,
                    ref message,
                    ref locations,
                    ..
                }) => {
                    assert_eq!(method, PUBLISH_DIAGNOSTICS_METHOD);
                    assert_eq!(message, "unresolved import `missing_crate`");
                    assert_eq!(
                        summary(locations),
                        [("src/lib.rs", "unresolved import `missing_crate`")]
                    );
                    assert_eq!(locations[0].code.as_deref(), Some("E0432"));
                }
                other => panic!("ask {ask}: want ServerReported, got {other:?}"),
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_document_is_named_relative_to_the_root_however_the_server_spells_it() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().canonicalize().unwrap();
        let (real, link) = (base.join("real"), base.join("link"));
        fs::create_dir_all(real.join("src")).unwrap();
        fs::write(real.join("src/lib.rs"), "").unwrap();
        fs::write(real.join("a b.rs"), "").unwrap();
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let uri = |root: &Path, rel: &str| file_uri(root.join(rel).to_str().unwrap()).to_string();

        // (the root as declared, the root as the server spells it)
        for (declared, served) in [(&real, &real), (&link, &real), (&real, &link)] {
            let mut watch = StatusWatch::default();
            watch.set_root(declared);
            let case = format!("declared {declared:?}, served {served:?}");
            assert_eq!(
                watch.document_path(&uri(served, "src/lib.rs")),
                "src/lib.rs",
                "{case}"
            );
            assert_eq!(
                watch.document_path(&uri(served, "a b.rs")),
                "a b.rs",
                "{case}"
            );
            assert_eq!(
                watch.document_path("file:///elsewhere/x.rs"),
                "/elsewhere/x.rs",
                "{case}: outside the root a document keeps its absolute path"
            );
            assert_eq!(
                watch.document_path(file_uri(served.to_str().unwrap()).as_str()),
                served.to_str().unwrap(),
                "{case}: the root itself has no relative name"
            );
        }

        let rootless = StatusWatch::default();
        assert_eq!(
            rootless.document_path("file:///work/a.go"),
            "/work/a.go",
            "before a handshake there is no root to be relative to"
        );
    }

    #[test]
    fn a_failure_rule_as_data_defaults_what_it_omits_and_refuses_what_it_does_not_know() {
        let short: DiagnosticFailure =
            serde_json::from_value(json!({"when": {"source": "go list"}})).expect("when alone");
        assert_eq!(
            short,
            diagnostic_rule(json!({"source": "go list"}), None, ReadyMode::Latest)
        );
        let full = diagnostic_rule(json!({"severity": 1}), Some("go.mod"), ReadyMode::Once);
        let as_data = json!({"when": {"severity": 1}, "file_name": "go.mod", "mode": "once"});
        assert_eq!(serde_json::to_value(&full).expect("serializes"), as_data);
        assert_eq!(
            serde_json::from_value::<DiagnosticFailure>(as_data).expect("the full form"),
            full
        );
        // Each mistake read as absent would widen or weaken the rule.
        for wrong in [
            json!({"when": {}, "filename": "go.mod"}),
            json!({"when": {}, "mode": "sticky"}),
            json!({"when": {}, "mod": "once"}),
            json!({"file_name": "go.mod"}),
        ] {
            assert!(
                serde_json::from_value::<DiagnosticFailure>(wrong.clone()).is_err(),
                "{wrong} must be refused, never defaulted"
            );
        }

        let short: ReadyFailure =
            serde_json::from_value(json!({"method": "window/logMessage", "when": {"type": 1}}))
                .expect("method and when alone");
        assert_eq!(
            short,
            ReadyFailure {
                method: "window/logMessage".to_string(),
                when: json!({"type": 1}),
                message_pointer: None,
                mode: ReadyMode::Latest,
            }
        );
        for wrong in [
            json!({"method": "m", "when": {}, "mod": "once"}),
            json!({"method": "m", "when": {}, "mode": "Once"}),
            json!({"method": "m", "when": {}, "message": "/message"}),
        ] {
            assert!(
                serde_json::from_value::<ReadyFailure>(wrong.clone()).is_err(),
                "{wrong} must be refused, never defaulted"
            );
        }
    }

    #[test]
    fn initialize_sends_the_caller_declared_experimental_capabilities() {
        let undeclared = captured_initialize_params(|_| {});
        assert!(
            undeclared["capabilities"].get("experimental").is_none(),
            "an undeclared member must be ABSENT"
        );
        let declared = json!({"serverStatusNotification": true});
        let sent = captured_initialize_params({
            let declared = declared.clone();
            move |c| c.experimental_capabilities = Some(declared)
        });
        assert_eq!(sent["capabilities"]["experimental"], declared);
        assert_eq!(
            sent["capabilities"]["textDocument"]["definition"]["linkSupport"],
            json!(true),
            "declaring experimental capabilities must not displace bage's own"
        );
    }

    #[test]
    fn stderr_ring_keeps_the_newest_bytes_and_counts_the_rest() {
        let mut ring = StderrRing {
            cap: 4,
            captured: true,
            ..StderrRing::default()
        };
        ring.push(b"abcdef");
        ring.push(b"gh");
        let tail = ring.snapshot();
        assert_eq!(tail.text, "efgh");
        assert_eq!(tail.dropped_bytes, 4);
        ring.set_cap(1);
        assert_eq!(ring.snapshot().text, "h");
        assert_eq!(ring.snapshot().dropped_bytes, 7);
        assert_eq!(
            StderrTail::default().to_string(),
            "",
            "no stderr adds nothing to an error message"
        );
    }

    #[test]
    fn await_ready_fatal_transport_is_not_polled_to_deadline() {
        let (client_conn, server_conn) = conn_pair();
        spawn_query_server(server_conn, |method, _| match method {
            "textDocument/definition" => Some(Ok(json!([]))),
            _ => None,
        });
        let mut c = ready_client(client_conn);
        let _ = c.notify("exit", Value::Null);
        let start = Instant::now();
        let err = c
            .await_ready("/work/main.rs", "fn main() {}\n", 0, 3)
            .unwrap_err();
        assert!(
            is_fatal_transport(&err),
            "want a fatal transport error the pool respawns on, got {err:?}"
        );
        assert!(start.elapsed() < Duration::from_secs(5), "failed fast");
    }

    #[test]
    fn definition_fatal_transport_is_not_retried_to_deadline() {
        let (client_conn, server_conn) = conn_pair();
        // Server answers the handshake then hangs up: the read loop hits EOF, so
        // the query must fail FATAL at once (the pool invalidates + respawns)
        // rather than burn the whole not-ready deadline.
        spawn_query_server(server_conn, |method, _| match method {
            "textDocument/definition" => Some(Ok(Value::Null)),
            _ => None,
        });
        let mut c = query_client(client_conn);
        c.query_deadline = Duration::from_secs(30);
        let _ = c.notify("exit", Value::Null);
        let start = Instant::now();
        let err = c
            .definition("/work/main.rs", "fn main() {}\n", 0, 3)
            .unwrap_err();
        assert!(
            is_fatal_transport(&err),
            "want a fatal transport error the pool respawns on, got {err:?}"
        );
        assert!(start.elapsed() < Duration::from_secs(5), "failed fast");
    }

    #[test]
    fn type_definition_returns_locations() {
        let (client_conn, server_conn) = conn_pair();
        let log = spawn_query_server(server_conn, |method, _| match method {
            "textDocument/typeDefinition" => Some(Ok(json!([{
                "uri": "file:///work/types.rs",
                "range": {
                    "start": {"line": 2, "character": 11},
                    "end": {"line": 2, "character": 14},
                },
            }]))),
            _ => None,
        });
        let mut c = query_client(client_conn);
        let got = c
            .type_definition("/work/main.rs", "let x = Foo;\n", 0, 8)
            .unwrap();
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].path, "/work/types.rs");
        assert_eq!(count(&log, "textDocument/typeDefinition"), 1);
    }

    #[test]
    fn prepare_call_hierarchy_then_outgoing_calls() {
        let (client_conn, server_conn) = conn_pair();
        let seen_item = Arc::new(Mutex::new(Value::Null));
        let sink = Arc::clone(&seen_item);
        spawn_query_server(server_conn, move |method, params| match method {
            "textDocument/prepareCallHierarchy" => Some(Ok(json!([{
                "name": "main",
                "kind": 12,
                "detail": "fn main()",
                "uri": "file:///work/main.rs",
                "range": {
                    "start": {"line": 0, "character": 0},
                    "end": {"line": 3, "character": 1},
                },
                "selectionRange": {
                    "start": {"line": 0, "character": 3},
                    "end": {"line": 0, "character": 7},
                },
                "data": {"opaque": 42},
            }]))),
            "callHierarchy/outgoingCalls" => {
                *lock(&sink) = params.get("item").cloned().unwrap_or(Value::Null);
                Some(Ok(json!([{
                    "to": {
                        "name": "helper",
                        "kind": 12,
                        "uri": "file:///work/dep.rs",
                        "range": {
                            "start": {"line": 10, "character": 0},
                            "end": {"line": 12, "character": 1},
                        },
                        "selectionRange": {
                            "start": {"line": 10, "character": 3},
                            "end": {"line": 10, "character": 9},
                        },
                    },
                    "fromRanges": [{
                        "start": {"line": 1, "character": 4},
                        "end": {"line": 1, "character": 10},
                    }],
                }])))
            }
            _ => None,
        });
        let mut c = query_client(client_conn);
        let targets = c
            .prepare_call_hierarchy("/work/main.rs", "fn main() {\n  helper();\n}\n", 0, 3)
            .unwrap();
        assert_eq!(targets.len(), 1);
        assert_eq!(targets[0].name, "main");
        assert_eq!(targets[0].detail, "fn main()");
        assert_eq!(targets[0].location.path, "/work/main.rs");
        assert_eq!(targets[0].location.start_char, 3, "the NAME span");

        let calls = c.outgoing_calls(&targets[0]).unwrap();
        assert_eq!(
            lock(&seen_item).get("data"),
            Some(&json!({"opaque": 42})),
            "the server's opaque item round-trips verbatim"
        );
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].to.name, "helper");
        assert_eq!(calls[0].to.location.path, "/work/dep.rs");
        assert_eq!(
            calls[0].call_sites,
            vec![SymbolLocation {
                path: "/work/main.rs".to_string(),
                start_line: 1,
                start_char: 4,
                end_line: 1,
                end_char: 10,
            }],
            "call sites are spans in the CALLER's file"
        );
    }

    #[test]
    fn prepare_call_hierarchy_null_is_empty_result() {
        let (client_conn, server_conn) = conn_pair();
        let log = spawn_query_server(server_conn, |method, _| match method {
            "textDocument/prepareCallHierarchy" => Some(Ok(Value::Null)),
            _ => None,
        });
        let mut c = query_client(client_conn);
        assert!(
            c.prepare_call_hierarchy("/work/main.rs", "fn main() {}\n", 0, 3)
                .unwrap()
                .is_empty(),
            "no call-hierarchy symbol here is an answer, not a failure"
        );
        assert_eq!(count(&log, "textDocument/prepareCallHierarchy"), 1);
    }

    // ---- pipelined call-hierarchy batches ----

    /// What a reordering server saw: each message's method and params, and
    /// how many requests it was holding unanswered when the message arrived.
    type Seen = Arc<Mutex<Vec<(String, Value, usize)>>>;

    /// A server that answers OUT OF ORDER: it holds requests until `hold`
    /// are waiting, or until no message has come for 50 ms, then answers the
    /// held ones newest first. `answer` gives a request's outcome; `None`
    /// leaves it unanswered. Returns what it saw and the most requests it
    /// ever held at once — the evidence that the client kept several in
    /// flight.
    fn spawn_reordering_server(
        server_conn: (PipeReader, PipeWriter),
        hold: usize,
        mut answer: impl FnMut(&str, &Value) -> Option<Result<Value, String>> + Send + 'static,
    ) -> (Seen, Arc<AtomicUsize>) {
        let seen: Seen = Arc::new(Mutex::new(Vec::new()));
        let peak = Arc::new(AtomicUsize::new(0));
        let (reader, mut w) = server_conn;
        let (msg_tx, msg_rx) = mpsc::channel::<Value>();
        thread::spawn(move || {
            let mut r = BufReader::new(reader);
            while let Ok(Some(body)) = read_frame(&mut r) {
                if let Ok(msg) = serde_json::from_slice::<Value>(&body)
                    && msg_tx.send(msg).is_err()
                {
                    break;
                }
            }
        });
        let (sink, high) = (Arc::clone(&seen), Arc::clone(&peak));
        thread::spawn(move || {
            let mut held: Vec<(Value, String, Value)> = Vec::new();
            loop {
                match msg_rx.recv_timeout(Duration::from_millis(50)) {
                    Ok(msg) => {
                        let id = msg.get("id").cloned().unwrap_or(Value::Null);
                        let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
                        let params = msg.get("params").cloned().unwrap_or(Value::Null);
                        lock(&sink).push((method.to_string(), params.clone(), held.len()));
                        match method {
                            "initialize" => {
                                reply_ok(&mut w, &id, json!({"capabilities": {}}));
                                continue;
                            }
                            "shutdown" => {
                                reply_ok(&mut w, &id, Value::Null);
                                continue;
                            }
                            "exit" => break,
                            _ if id.is_null() => continue,
                            _ => {
                                held.push((id, method.to_string(), params));
                                high.fetch_max(held.len(), Ordering::SeqCst);
                                if held.len() < hold {
                                    continue;
                                }
                            }
                        }
                    }
                    Err(RecvTimeoutError::Timeout) => {}
                    Err(RecvTimeoutError::Disconnected) => break,
                }
                while let Some((id, method, params)) = held.pop() {
                    match answer(&method, &params) {
                        Some(Ok(result)) => reply_ok(&mut w, &id, result),
                        Some(Err(message)) => reply_err(&mut w, &id, &message),
                        None => {}
                    }
                }
            }
        });
        (seen, peak)
    }

    /// A `CallHierarchyItem` named `name` on line `line` of `path`.
    fn call_item(name: &str, path: &str, line: u32) -> Value {
        json!({
            "name": name,
            "kind": 12,
            "uri": file_uri(path).to_string(),
            "range": {
                "start": {"line": line, "character": 0},
                "end": {"line": line, "character": 20},
            },
            "selectionRange": {
                "start": {"line": line, "character": 3},
                "end": {"line": line, "character": 3 + name.len()},
            },
        })
    }

    fn call_target(name: &str, path: &str, line: u32) -> CallTarget {
        let item: lt::CallHierarchyItem = serde_json::from_value(call_item(name, path, line))
            .expect("a well-formed call hierarchy item");
        to_call_target(&item).expect("target")
    }

    /// The one callee a reordering server reports for the target `params`
    /// asks about: named after the caller, so a mismatched answer shows.
    fn callee_of(params: &Value) -> Value {
        let name = params["item"]["name"].as_str().unwrap_or("?");
        json!([{
            "to": call_item(&format!("callee_of_{name}"), "/work/dep.rs", 0),
            "fromRanges": [],
        }])
    }

    fn in_flight(n: usize) -> NonZeroUsize {
        NonZeroUsize::new(n).expect("nonzero")
    }

    #[test]
    fn outgoing_calls_many_matches_each_answer_to_its_target_when_replies_reorder() {
        let (client_conn, server_conn) = conn_pair();
        // Holds more than the limit, so a client that sent more would show.
        let (_, peak) = spawn_reordering_server(server_conn, 6, |method, params| {
            (method == OUTGOING_CALLS).then(|| Ok(callee_of(params)))
        });
        let mut c = query_client(client_conn);
        let targets: Vec<CallTarget> = (0..10)
            .map(|i| call_target(&format!("t{i}"), "/work/main.rs", i))
            .collect();
        let answers = c.outgoing_calls_many(&targets, in_flight(4));
        assert_eq!(answers.len(), targets.len(), "one outcome per target");
        for (i, answer) in answers.into_iter().enumerate() {
            let calls = answer.unwrap_or_else(|e| panic!("t{i}: {e}"));
            let names: Vec<&str> = calls.iter().map(|c| c.to.name.as_str()).collect();
            assert_eq!(
                names,
                [format!("callee_of_t{i}")],
                "answer {i} is t{i}'s own"
            );
        }
        assert_eq!(
            peak.load(Ordering::SeqCst),
            4,
            "the server held four requests at once: the client pipelined up to its limit, no further"
        );
    }

    #[test]
    fn prepare_call_hierarchy_many_opens_each_document_once_before_its_questions() {
        let (client_conn, server_conn) = conn_pair();
        let (seen, peak) = spawn_reordering_server(server_conn, 5, |method, params| {
            (method == PREPARE_CALL_HIERARCHY).then(|| {
                let uri = params["textDocument"]["uri"].as_str().unwrap_or("?");
                let path = uri_str_to_path(uri);
                let line = params["position"]["line"].as_u64().unwrap_or(0) as u32;
                let name = format!("{}@{line}", path.rsplit('/').next().unwrap_or("?"));
                Ok(json!([call_item(&name, &path, line)]))
            })
        });
        let mut c = query_client(client_conn);
        let files = [
            ("/work/a.rs", "fn a0() {}\nfn a1() {}\nfn a2() {}\n"),
            ("/work/b.rs", "fn b0() {}\nfn b1() {}\nfn b2() {}\n"),
            ("/work/c.rs", "fn c0() {}\nfn c1() {}\nfn c2() {}\n"),
        ];
        let queries: Vec<PositionQuery<'_>> = files
            .iter()
            .flat_map(|(path, content)| {
                (0..3).map(move |line| PositionQuery {
                    path,
                    content,
                    line,
                    character: 3,
                })
            })
            .collect();
        let answers = c.prepare_call_hierarchy_many(&queries, in_flight(3));
        for (q, answer) in queries.iter().zip(answers) {
            let targets = answer.unwrap_or_else(|e| panic!("{}:{}: {e}", q.path, q.line));
            let file = q.path.rsplit('/').next().unwrap_or("?");
            assert_eq!(targets.len(), 1);
            assert_eq!(targets[0].name, format!("{file}@{}", q.line));
            assert_eq!(targets[0].location.path, q.path);
        }
        let seen = lock(&seen).clone();
        for (path, _) in files {
            let uri = file_uri(path).to_string();
            let about = |params: &Value| params["textDocument"]["uri"] == json!(uri);
            let opens: Vec<usize> = (0..seen.len())
                .filter(|&i| seen[i].0 == "textDocument/didOpen" && about(&seen[i].1))
                .collect();
            let first_question = (0..seen.len())
                .find(|&i| seen[i].0 == PREPARE_CALL_HIERARCHY && about(&seen[i].1))
                .expect("asked");
            assert_eq!(opens.len(), 1, "{path} opened once for three questions");
            assert!(
                opens[0] < first_question,
                "{path} opened before it is asked about"
            );
        }
        assert_eq!(peak.load(Ordering::SeqCst), 3, "pipelined up to the limit");
    }

    #[test]
    fn in_flight_one_sends_one_request_at_a_time() {
        let (client_conn, server_conn) = conn_pair();
        let (_, peak) = spawn_reordering_server(server_conn, 8, |method, params| {
            (method == OUTGOING_CALLS).then(|| Ok(callee_of(params)))
        });
        let mut c = query_client(client_conn);
        let targets: Vec<CallTarget> = (0..4)
            .map(|i| call_target(&format!("t{i}"), "/work/main.rs", i))
            .collect();
        for answer in c.outgoing_calls_many(&targets, NonZeroUsize::MIN) {
            answer.expect("answered");
        }
        assert_eq!(
            peak.load(Ordering::SeqCst),
            1,
            "never two unanswered at once"
        );
    }

    #[test]
    fn a_refused_request_in_a_batch_is_retried_without_holding_up_the_rest() {
        let (client_conn, server_conn) = conn_pair();
        let asked = Arc::new(Mutex::new(HashMap::<String, usize>::new()));
        let tally = Arc::clone(&asked);
        spawn_reordering_server(server_conn, 4, move |method, params| {
            if method != OUTGOING_CALLS {
                return None;
            }
            let name = params["item"]["name"].as_str().unwrap_or("?").to_string();
            let n = {
                let mut tally = lock(&tally);
                let n = tally.entry(name.clone()).or_default();
                *n += 1;
                *n
            };
            Some(match name.as_str() {
                "t3" if n == 1 => Err("content modified".to_string()),
                "t5" => Err("still indexing".to_string()),
                _ => Ok(callee_of(params)),
            })
        });
        let mut c = query_client(client_conn);
        let targets: Vec<CallTarget> = (0..8)
            .map(|i| call_target(&format!("t{i}"), "/work/main.rs", i))
            .collect();
        let answers = c.outgoing_calls_many(&targets, in_flight(4));
        for (i, answer) in answers.into_iter().enumerate() {
            if i == 5 {
                match answer {
                    Err(LspError::QueryDeadline {
                        method, path, last, ..
                    }) => {
                        assert_eq!(method, OUTGOING_CALLS);
                        assert_eq!(path, "/work/main.rs");
                        assert!(last.contains("still indexing"), "{last}");
                    }
                    other => panic!("t5 is refused forever: want QueryDeadline, got {other:?}"),
                }
                continue;
            }
            let calls = answer.unwrap_or_else(|e| panic!("t{i}: {e}"));
            assert_eq!(calls[0].to.name, format!("callee_of_t{i}"));
        }
        let asked = lock(&asked).clone();
        assert_eq!(asked["t3"], 2, "a refusal is retried once it is answered");
        assert!(asked["t5"] > 1, "a refusal is retried until the deadline");
        for i in [0, 1, 2, 4, 6, 7] {
            assert_eq!(
                asked[&format!("t{i}")],
                1,
                "t{i} answered first time, asked once"
            );
        }
    }

    #[test]
    fn a_late_answer_to_an_abandoned_request_is_never_taken_for_its_retry() {
        let (client_conn, server_conn) = conn_pair();
        let (reader, mut w) = server_conn;
        // Holds t1's first request unanswered past the client's call timeout,
        // then answers it WRONGLY just before answering t1's retry rightly.
        thread::spawn(move || {
            let mut r = BufReader::new(reader);
            let mut abandoned: Option<Value> = None;
            while let Ok(Some(body)) = read_frame(&mut r) {
                let Ok(msg) = serde_json::from_slice::<Value>(&body) else {
                    continue;
                };
                let id = msg.get("id").cloned().unwrap_or(Value::Null);
                let params = msg.get("params").cloned().unwrap_or(Value::Null);
                if msg.get("method").and_then(Value::as_str) != Some(OUTGOING_CALLS) {
                    continue;
                }
                if params["item"]["name"] == json!("t1") {
                    match abandoned.take() {
                        None => {
                            abandoned = Some(id);
                            continue;
                        }
                        Some(old) => {
                            let wrong = json!({"item": {"name": "stale"}});
                            reply_ok(&mut w, &old, callee_of(&wrong));
                        }
                    }
                }
                reply_ok(&mut w, &id, callee_of(&params));
            }
        });
        let mut c = query_client(client_conn);
        c.call_timeout = Duration::from_millis(100);
        c.query_deadline = Duration::from_secs(5);
        let targets: Vec<CallTarget> = (0..3)
            .map(|i| call_target(&format!("t{i}"), "/work/main.rs", i))
            .collect();
        let answers = c.outgoing_calls_many(&targets, in_flight(3));
        for (i, answer) in answers.into_iter().enumerate() {
            let calls = answer.unwrap_or_else(|e| panic!("t{i}: {e}"));
            assert_eq!(
                calls[0].to.name,
                format!("callee_of_t{i}"),
                "the answer to the request given up on must not stand in for the retry's"
            );
        }
    }

    #[test]
    fn changing_an_open_document_waits_for_every_earlier_question() {
        let (client_conn, server_conn) = conn_pair();
        let (seen, _) = spawn_reordering_server(server_conn, 4, |method, params| {
            (method == PREPARE_CALL_HIERARCHY).then(|| {
                let line = params["position"]["line"].as_u64().unwrap_or(0) as u32;
                Ok(json!([call_item(&format!("f{line}"), "/work/a.rs", line)]))
            })
        });
        let mut c = query_client(client_conn);
        let queries = [
            PositionQuery {
                path: "/work/a.rs",
                content: "fn f0() {}\n",
                line: 0,
                character: 3,
            },
            PositionQuery {
                path: "/work/a.rs",
                content: "fn f0() {}\nfn f1() {}\n",
                line: 1,
                character: 3,
            },
        ];
        let answers = c.prepare_call_hierarchy_many(&queries, in_flight(4));
        assert_eq!(answers[0].as_ref().expect("first")[0].name, "f0");
        assert_eq!(answers[1].as_ref().expect("second")[0].name, "f1");
        let seen = lock(&seen).clone();
        let opens: Vec<&(String, Value, usize)> = seen
            .iter()
            .filter(|(m, _, _)| m == "textDocument/didOpen")
            .collect();
        assert_eq!(opens.len(), 2, "the second text replaces the first");
        assert_eq!(
            opens[1].2, 0,
            "the new text went out only once the question about the old text was answered"
        );
        assert_eq!(
            opens[1].1["textDocument"]["text"],
            json!("fn f0() {}\nfn f1() {}\n")
        );
    }

    #[test]
    fn a_lost_connection_fails_the_rest_of_a_batch_fast_and_fatally() {
        let (client_conn, server_conn) = conn_pair();
        let (reader, mut w) = server_conn;
        // Answers two questions, then goes away mid-batch.
        thread::spawn(move || {
            let mut r = BufReader::new(reader);
            let mut answered = 0;
            while let Ok(Some(body)) = read_frame(&mut r) {
                let Ok(msg) = serde_json::from_slice::<Value>(&body) else {
                    continue;
                };
                if msg.get("method").and_then(Value::as_str) != Some(OUTGOING_CALLS) {
                    continue;
                }
                if answered == 2 {
                    return;
                }
                let id = msg.get("id").cloned().unwrap_or(Value::Null);
                reply_ok(&mut w, &id, callee_of(&msg["params"]));
                answered += 1;
            }
        });
        let mut c = query_client(client_conn);
        c.query_deadline = Duration::from_secs(30);
        let targets: Vec<CallTarget> = (0..8)
            .map(|i| call_target(&format!("t{i}"), "/work/main.rs", i))
            .collect();
        let start = Instant::now();
        let answers = c.outgoing_calls_many(&targets, in_flight(4));
        assert!(start.elapsed() < Duration::from_secs(5), "failed fast");
        let mut answers = answers.into_iter();
        for i in 0..2 {
            let calls = answers
                .next()
                .expect("answer")
                .expect("answered before the loss");
            assert_eq!(calls[0].to.name, format!("callee_of_t{i}"));
        }
        for (i, answer) in answers.enumerate() {
            let err = answer.expect_err("no server to answer");
            assert!(
                is_fatal_transport(&err),
                "t{}: want a fatal transport error the pool respawns on, got {err:?}",
                i + 2
            );
        }
    }

    /// A server for `outgoingCalls` batches that answers in arrival order:
    /// `answer` gets how many such requests came before this one and the
    /// target's name, and says how long to wait before answering, or `None`
    /// for never. Reports each request it reads as (target name, id), and the
    /// id of each `$/cancelRequest`.
    fn spawn_batch_server(
        server_conn: (PipeReader, PipeWriter),
        mut answer: impl FnMut(usize, &str) -> Option<Duration> + Send + 'static,
    ) -> (mpsc::Receiver<(String, u64)>, mpsc::Receiver<u64>) {
        let (asked_tx, asked_rx) = mpsc::channel();
        let (cancel_tx, cancel_rx) = mpsc::channel();
        let (reader, mut w) = server_conn;
        thread::spawn(move || {
            let mut r = BufReader::new(reader);
            let mut asked = 0;
            while let Ok(Some(body)) = read_frame(&mut r) {
                let Ok(msg) = serde_json::from_slice::<Value>(&body) else {
                    continue;
                };
                let id = msg.get("id").cloned().unwrap_or(Value::Null);
                match msg.get("method").and_then(Value::as_str) {
                    Some("$/cancelRequest") => {
                        let _ = cancel_tx.send(msg["params"]["id"].as_u64().unwrap_or(0));
                    }
                    Some(OUTGOING_CALLS) => {
                        let name = msg["params"]["item"]["name"].as_str().unwrap_or("?");
                        let _ = asked_tx.send((name.to_string(), id.as_u64().unwrap_or(0)));
                        if let Some(delay) = answer(asked, name) {
                            thread::sleep(delay);
                            reply_ok(&mut w, &id, callee_of(&msg["params"]));
                        }
                        asked += 1;
                    }
                    _ => {}
                }
            }
        });
        (asked_rx, cancel_rx)
    }

    /// A client whose asks are past `query_deadline` once `call_timeout`
    /// runs out, so an unanswered ask ends without a retry, as with equal
    /// bounds. The bounds are wide beside the test servers' own delays, so a
    /// busy machine cannot make an answered ask run out.
    fn silence_client(conn: (PipeReader, PipeWriter)) -> Client {
        let mut c = query_client(conn);
        c.call_timeout = Duration::from_millis(500);
        c.query_deadline = Duration::from_millis(400);
        c
    }

    #[test]
    fn a_batch_stops_once_an_ask_runs_out_on_a_silent_server() {
        let (client_conn, server_conn) = conn_pair();
        // Answers the first two requests 50 ms apart, then reads on and
        // answers nothing of this batch; answers every ask of the next one.
        // The asks sent on those answers are still in flight, short of their
        // `call_timeout`, when t2 stops the batch.
        let (asked, cancelled) = spawn_batch_server(server_conn, |n, name| {
            if name.starts_with('u') {
                Some(Duration::ZERO)
            } else {
                (n < 2).then_some(Duration::from_millis(50))
            }
        });
        let mut c = silence_client(client_conn);
        let targets: Vec<CallTarget> = (0..200)
            .map(|i| call_target(&format!("t{i}"), "/work/main.rs", i))
            .collect();
        let answers = c.outgoing_calls_many(&targets, in_flight(4));
        assert_eq!(answers.len(), targets.len(), "one outcome per ask");
        let mut answers = answers.into_iter();
        for i in 0..2 {
            let calls = answers.next().expect("answer").expect("answered");
            assert_eq!(calls[0].to.name, format!("callee_of_t{i}"));
        }
        match answers.next().expect("answer") {
            Err(LspError::QueryDeadline { method, path, .. }) => {
                assert_eq!(method, OUTGOING_CALLS);
                assert_eq!(path, "/work/main.rs");
            }
            other => panic!("t2 ran out: want QueryDeadline, got {other:?}"),
        }
        for (i, answer) in answers.enumerate().map(|(i, a)| (i + 3, a)) {
            match answer {
                Err(LspError::BatchStopped {
                    method,
                    path,
                    sent,
                    at,
                    cause,
                }) => {
                    assert_eq!(method, OUTGOING_CALLS, "t{i}");
                    assert_eq!(path, "/work/main.rs", "t{i}");
                    assert_eq!(sent, i < 6, "t{i}: in flight when the batch stopped");
                    assert_eq!(at, 2, "t{i}: stopped by t2");
                    assert!(
                        matches!(*cause, LspError::QueryDeadline { .. }),
                        "t{i}: {cause:?}"
                    );
                }
                other => panic!("t{i}: want BatchStopped, got {other:?}"),
            }
        }
        // The cancels follow the requests on the wire, so once all have
        // arrived the server has read every request it will ever see.
        let cancels: HashSet<u64> = (0..3)
            .map(|_| {
                cancelled
                    .recv_timeout(Duration::from_secs(1))
                    .expect("a $/cancelRequest per ask in flight")
            })
            .collect();
        let asked: Vec<(String, u64)> = asked.try_iter().collect();
        let names: Vec<&str> = asked.iter().map(|(name, _)| name.as_str()).collect();
        assert_eq!(
            names,
            ["t0", "t1", "t2", "t3", "t4", "t5"],
            "the server got the two it answered and one window, nothing more"
        );
        let in_flight_ids: HashSet<u64> = asked[3..].iter().map(|(_, id)| *id).collect();
        assert_eq!(
            cancels, in_flight_ids,
            "each request in flight was cancelled"
        );
        assert!(
            lock(&c.pending).is_empty(),
            "no cancelled request is still awaited"
        );
        // The client is still good for the next batch.
        let next: Vec<CallTarget> = (0..3)
            .map(|i| call_target(&format!("u{i}"), "/work/main.rs", i))
            .collect();
        for (i, answer) in c
            .outgoing_calls_many(&next, in_flight(4))
            .into_iter()
            .enumerate()
        {
            let calls = answer.unwrap_or_else(|e| panic!("u{i}: {e}"));
            assert_eq!(calls[0].to.name, format!("callee_of_u{i}"));
        }
    }

    #[test]
    fn a_slow_answer_inside_its_deadline_stops_no_batch() {
        let (client_conn, server_conn) = conn_pair();
        let (asked, _) = spawn_batch_server(server_conn, |_, name| {
            Some(if name == "t3" {
                Duration::from_millis(20)
            } else {
                Duration::ZERO
            })
        });
        let mut c = silence_client(client_conn);
        let targets: Vec<CallTarget> = (0..8)
            .map(|i| call_target(&format!("t{i}"), "/work/main.rs", i))
            .collect();
        for (i, answer) in c
            .outgoing_calls_many(&targets, in_flight(4))
            .into_iter()
            .enumerate()
        {
            let calls = answer.unwrap_or_else(|e| panic!("t{i}: {e}"));
            assert_eq!(calls[0].to.name, format!("callee_of_t{i}"));
        }
        let mut names: Vec<String> = asked.try_iter().map(|(name, _)| name).collect();
        names.sort();
        let want: Vec<String> = (0..8).map(|i| format!("t{i}")).collect();
        assert_eq!(names, want, "each ask sent once");
    }

    #[test]
    fn an_ask_unanswered_while_the_server_answers_the_rest_ends_alone() {
        let (client_conn, server_conn) = conn_pair();
        // Slow enough that the batch is still running when t2 runs out: 39
        // answers at 20 ms each outlast its 500 ms `call_timeout`.
        let (asked, _) = spawn_batch_server(server_conn, |_, name| {
            (name != "t2").then_some(Duration::from_millis(20))
        });
        let mut c = silence_client(client_conn);
        let targets: Vec<CallTarget> = (0..40)
            .map(|i| call_target(&format!("t{i}"), "/work/main.rs", i))
            .collect();
        for (i, answer) in c
            .outgoing_calls_many(&targets, in_flight(4))
            .into_iter()
            .enumerate()
        {
            if i == 2 {
                assert!(
                    matches!(answer, Err(LspError::QueryDeadline { .. })),
                    "t2 is never answered: {answer:?}"
                );
                continue;
            }
            let calls = answer.unwrap_or_else(|e| panic!("t{i}: {e}"));
            assert_eq!(calls[0].to.name, format!("callee_of_t{i}"));
        }
        let mut names: Vec<String> = asked.try_iter().map(|(name, _)| name).collect();
        names.sort();
        let mut want: Vec<String> = (0..40).map(|i| format!("t{i}")).collect();
        want.sort();
        assert_eq!(names, want, "each ask sent once");
    }

    #[test]
    fn a_batch_does_not_stop_while_the_server_is_not_ready() {
        let (client_conn, server_conn) = conn_pair();
        let (reader, mut w) = server_conn;
        thread::spawn(move || {
            let _ = write_frame(&mut w, &quiescent_frame(true));
            let mut r = BufReader::new(reader);
            while let Ok(Some(body)) = read_frame(&mut r) {
                let Ok(msg) = serde_json::from_slice::<Value>(&body) else {
                    continue;
                };
                let id = msg.get("id").cloned().unwrap_or(Value::Null);
                if id.is_null() {
                    continue;
                }
                if msg.get("method").and_then(Value::as_str) != Some(OUTGOING_CALLS) {
                    reply_err(&mut w, &id, "method not found");
                    continue;
                }
                // Starts loading while the request waits, and never answers
                // it or says it is ready again.
                thread::sleep(Duration::from_millis(30));
                let _ = write_frame(&mut w, &quiescent_frame(false));
            }
        });
        let mut c = quiescent_client(client_conn);
        c.call_timeout = Duration::from_millis(300);
        c.query_deadline = Duration::from_millis(200);
        round_trip(&mut c);
        let targets: Vec<CallTarget> = (0..3)
            .map(|i| call_target(&format!("t{i}"), "/work/main.rs", i))
            .collect();
        let answers = within(Duration::from_secs(10), move || {
            c.outgoing_calls_many(&targets, in_flight(1))
        });
        let mut answers = answers.into_iter();
        let first = answers.next().expect("answer");
        assert!(
            matches!(first, Err(LspError::QueryDeadline { .. })),
            "t0 ran out: {first:?}"
        );
        for (i, answer) in answers.enumerate().map(|(i, a)| (i + 1, a)) {
            assert!(
                matches!(answer, Err(LspError::NotReadyDeadline { .. })),
                "t{i} waits for a loading server as before, never BatchStopped: {answer:?}"
            );
        }
    }

    #[test]
    fn a_cancel_that_cannot_be_written_gives_every_remaining_ask_the_transport_error() {
        let (client_conn, server_conn) = conn_pair();
        let (reader, w) = server_conn;
        let (done_tx, done_rx) = mpsc::channel::<()>();
        thread::spawn(move || {
            let mut r = BufReader::new(reader);
            let mut asked = 0;
            while asked < 4 {
                let Ok(Some(body)) = read_frame(&mut r) else {
                    break;
                };
                let Ok(msg) = serde_json::from_slice::<Value>(&body) else {
                    continue;
                };
                if msg.get("method").and_then(Value::as_str) == Some(OUTGOING_CALLS) {
                    asked += 1;
                }
            }
            // Stops reading, so the client's next write finds the pipe
            // closed; its own end stays open, so the read loop goes on.
            drop(r);
            let _ = done_rx.recv();
            drop(w);
        });
        let mut c = silence_client(client_conn);
        let targets: Vec<CallTarget> = (0..8)
            .map(|i| call_target(&format!("t{i}"), "/work/main.rs", i))
            .collect();
        let answers = c.outgoing_calls_many(&targets, in_flight(4));
        drop(done_tx);
        let mut answers = answers.into_iter();
        let first = answers.next().expect("answer");
        assert!(
            matches!(first, Err(LspError::QueryDeadline { .. })),
            "t0 ran out: {first:?}"
        );
        for (i, answer) in answers.enumerate().map(|(i, a)| (i + 1, a)) {
            assert!(
                matches!(&answer, Err(e) if is_fatal_transport(e)),
                "t{i}: the cancel found the pipe closed, so a dead server: {answer:?}"
            );
        }
    }

    /// The one location a reordering server reports for the position `params`
    /// asks about: on the asked file, a hundred lines below the asked line, so
    /// an answer matched to the wrong query shows.
    fn location_of(params: &Value) -> Value {
        let line = params["position"]["line"].as_u64().unwrap_or(0) + 100;
        json!([{
            "uri": params["textDocument"]["uri"].clone(),
            "range": {
                "start": {"line": line, "character": 0},
                "end": {"line": line, "character": 4},
            },
        }])
    }

    fn line_queries(path: &'static str, count: u32) -> Vec<PositionQuery<'static>> {
        (0..count)
            .map(|line| PositionQuery {
                path,
                content: "fn a() {}\n",
                line,
                character: 3,
            })
            .collect()
    }

    #[test]
    fn definition_many_matches_each_answer_to_its_position_when_replies_reorder() {
        let (client_conn, server_conn) = conn_pair();
        // Holds more than the limit, so a client that sent more would show.
        let (_, peak) = spawn_reordering_server(server_conn, 6, |method, params| {
            (method == DEFINITION).then(|| Ok(location_of(params)))
        });
        let mut c = query_client(client_conn);
        let queries = line_queries("/work/main.rs", 10);
        let answers = c.definition_many(&queries, in_flight(4));
        assert_eq!(answers.len(), queries.len(), "one outcome per query");
        for (i, answer) in answers.into_iter().enumerate() {
            let found = answer.unwrap_or_else(|e| panic!("q{i}: {e}"));
            assert_eq!(found.len(), 1, "q{i}");
            assert_eq!(found[0].path, "/work/main.rs", "q{i}");
            assert_eq!(
                found[0].start_line,
                i as u32 + 100,
                "answer {i} is query {i}'s own"
            );
        }
        assert_eq!(
            peak.load(Ordering::SeqCst),
            4,
            "the server held four requests at once: the client pipelined up to its limit, no further"
        );
    }

    #[test]
    fn definition_many_opens_each_document_once_before_its_questions() {
        let (client_conn, server_conn) = conn_pair();
        let (seen, peak) = spawn_reordering_server(server_conn, 5, |method, params| {
            (method == DEFINITION).then(|| Ok(location_of(params)))
        });
        let mut c = query_client(client_conn);
        let files = [
            ("/work/a.rs", "fn a0() {}\nfn a1() {}\nfn a2() {}\n"),
            ("/work/b.rs", "fn b0() {}\nfn b1() {}\nfn b2() {}\n"),
            ("/work/c.rs", "fn c0() {}\nfn c1() {}\nfn c2() {}\n"),
        ];
        let queries: Vec<PositionQuery<'_>> = files
            .iter()
            .flat_map(|(path, content)| {
                (0..3).map(move |line| PositionQuery {
                    path,
                    content,
                    line,
                    character: 3,
                })
            })
            .collect();
        let answers = c.definition_many(&queries, in_flight(3));
        for (q, answer) in queries.iter().zip(answers) {
            let found = answer.unwrap_or_else(|e| panic!("{}:{}: {e}", q.path, q.line));
            assert_eq!(found.len(), 1);
            assert_eq!(found[0].path, q.path);
            assert_eq!(found[0].start_line, q.line + 100);
        }
        let seen = lock(&seen).clone();
        for (path, _) in files {
            let uri = file_uri(path).to_string();
            let about = |params: &Value| params["textDocument"]["uri"] == json!(uri);
            let opens: Vec<usize> = (0..seen.len())
                .filter(|&i| seen[i].0 == "textDocument/didOpen" && about(&seen[i].1))
                .collect();
            let first_question = (0..seen.len())
                .find(|&i| seen[i].0 == DEFINITION && about(&seen[i].1))
                .expect("asked");
            assert_eq!(opens.len(), 1, "{path} opened once for three questions");
            assert!(
                opens[0] < first_question,
                "{path} opened before it is asked about"
            );
        }
        assert_eq!(peak.load(Ordering::SeqCst), 3, "pipelined up to the limit");
    }

    #[test]
    fn definition_many_in_flight_one_sends_one_request_at_a_time() {
        let (client_conn, server_conn) = conn_pair();
        let (_, peak) = spawn_reordering_server(server_conn, 8, |method, params| {
            (method == DEFINITION).then(|| Ok(location_of(params)))
        });
        let mut c = query_client(client_conn);
        let queries = line_queries("/work/main.rs", 4);
        for answer in c.definition_many(&queries, NonZeroUsize::MIN) {
            answer.expect("answered");
        }
        assert_eq!(
            peak.load(Ordering::SeqCst),
            1,
            "never two unanswered at once"
        );
    }

    #[test]
    fn a_refused_definition_in_a_batch_is_retried_without_holding_up_the_rest() {
        let (client_conn, server_conn) = conn_pair();
        let asked = Arc::new(Mutex::new(HashMap::<u64, usize>::new()));
        let tally = Arc::clone(&asked);
        let (seen, _) = spawn_reordering_server(server_conn, 4, move |method, params| {
            if method != DEFINITION {
                return None;
            }
            let line = params["position"]["line"].as_u64().unwrap_or(0);
            let n = {
                let mut tally = lock(&tally);
                let n = tally.entry(line).or_default();
                *n += 1;
                *n
            };
            Some(match line {
                3 if n == 1 => Err("content modified".to_string()),
                5 => Err("still indexing".to_string()),
                _ => Ok(location_of(params)),
            })
        });
        let mut c = query_client(client_conn);
        let queries = line_queries("/work/main.rs", 8);
        let answers = c.definition_many(&queries, in_flight(4));
        for (i, answer) in answers.into_iter().enumerate() {
            if i == 5 {
                match answer {
                    Err(LspError::QueryDeadline {
                        method, path, last, ..
                    }) => {
                        assert_eq!(method, DEFINITION);
                        assert_eq!(path, "/work/main.rs");
                        assert!(last.contains("still indexing"), "{last}");
                    }
                    other => panic!("line 5 refused forever: want QueryDeadline, got {other:?}"),
                }
                continue;
            }
            let found = answer.unwrap_or_else(|e| panic!("q{i}: {e}"));
            assert_eq!(found[0].start_line, i as u32 + 100);
        }
        let asked = lock(&asked).clone();
        assert_eq!(asked[&3], 2, "a refusal is retried once it is answered");
        assert!(asked[&5] > 1, "a refusal is retried until the deadline");
        for i in [0, 1, 2, 4, 6, 7] {
            assert_eq!(asked[&i], 1, "line {i} answered first time, asked once");
        }
        // The refused line's tries span the others' requests: they were not held back.
        let seen = lock(&seen).clone();
        let line_of = |params: &Value| params["position"]["line"].as_u64();
        let sent: Vec<u64> = seen
            .iter()
            .filter(|(method, _, _)| method == DEFINITION)
            .filter_map(|(_, params, _)| line_of(params))
            .collect();
        let first = sent.iter().position(|&l| l == 5).expect("line 5 asked");
        let last = sent.iter().rposition(|&l| l == 5).expect("line 5 asked");
        assert!(first < last, "line 5 was asked again after its refusal");
        assert!(
            sent[first + 1..last].iter().any(|&l| l != 5),
            "another line was asked while line 5 was being retried: {sent:?}"
        );
    }

    // ---- answers given while the ready signal is withdrawn ----

    /// rust-analyzer's status notification, `health: ok`.
    fn quiescent_frame(quiescent: bool) -> Value {
        json!({
            "jsonrpc": "2.0",
            "method": "experimental/serverStatus",
            "params": {"health": "ok", "quiescent": quiescent},
        })
    }

    /// A query client that waits on rust-analyzer's quiescent signal.
    fn quiescent_client(conn: (PipeReader, PipeWriter)) -> Client {
        let mut c = query_client(conn);
        let mut cfg = c.config();
        cfg.ready_signals = vec![quiescent_signal()];
        c.configure(cfg).expect("valid configuration");
        c
    }

    /// What a withdrawing server does once it has answered the held requests
    /// empty.
    #[derive(Clone, Copy)]
    enum Restore {
        /// Says it is quiescent again after the pause, then answers rightly.
        After(Duration),
        /// Stays loading, answering every further question empty.
        Never,
        /// Goes away.
        Hangup,
    }

    /// Every request a withdrawing server received: method, params, and
    /// whether it had withdrawn its ready signal when the request arrived.
    type Arrivals = Arc<Mutex<Vec<(String, Value, bool)>>>;

    /// A rust-analyzer-shaped server that reloads in the middle of a batch.
    /// It says `quiescent: true` at once, holds the first `hold` requests of
    /// `method` unanswered, then says `quiescent: false` and answers each of
    /// them with `empty` — what rust-analyzer does while it loads — and goes
    /// on as `restore` says. Once restored it answers through `answer`.
    fn spawn_withdrawing_server(
        server_conn: (PipeReader, PipeWriter),
        method: &'static str,
        hold: usize,
        empty: Value,
        restore: Restore,
        mut answer: impl FnMut(&Value) -> Value + Send + 'static,
    ) -> Arrivals {
        let arrivals: Arrivals = Arc::new(Mutex::new(Vec::new()));
        let withdrawn = Arc::new(AtomicBool::new(false));
        let (reader, mut w) = server_conn;
        let (msg_tx, msg_rx) = mpsc::channel::<Value>();
        {
            let (log, withdrawn) = (Arc::clone(&arrivals), Arc::clone(&withdrawn));
            // Logged as it arrives, so a request the client sent while the
            // server was paused is seen as sent then.
            thread::spawn(move || {
                let mut r = BufReader::new(reader);
                while let Ok(Some(body)) = read_frame(&mut r) {
                    let Ok(msg) = serde_json::from_slice::<Value>(&body) else {
                        continue;
                    };
                    if msg.get("id").is_some() {
                        let m = msg.get("method").and_then(Value::as_str).unwrap_or("");
                        let params = msg.get("params").cloned().unwrap_or(Value::Null);
                        let now = withdrawn.load(Ordering::SeqCst);
                        lock(&log).push((m.to_string(), params, now));
                    }
                    if msg_tx.send(msg).is_err() {
                        break;
                    }
                }
            });
        }
        thread::spawn(move || {
            write_frame(&mut w, &quiescent_frame(true)).unwrap();
            let mut held: Vec<Value> = Vec::new();
            let mut ready_again = false;
            while let Ok(msg) = msg_rx.recv() {
                let id = msg.get("id").cloned().unwrap_or(Value::Null);
                if id.is_null() {
                    continue;
                }
                if msg.get("method").and_then(Value::as_str) != Some(method) {
                    reply_err(&mut w, &id, "method not found");
                    continue;
                }
                if ready_again {
                    reply_ok(&mut w, &id, answer(&msg["params"]));
                    continue;
                }
                if !held.is_empty() && held.len() >= hold {
                    // Still loading: everything is answered empty.
                    reply_ok(&mut w, &id, empty.clone());
                    continue;
                }
                held.push(id);
                if held.len() < hold {
                    continue;
                }
                withdrawn.store(true, Ordering::SeqCst);
                write_frame(&mut w, &quiescent_frame(false)).unwrap();
                for id in &held {
                    reply_ok(&mut w, id, empty.clone());
                }
                match restore {
                    Restore::After(pause) => thread::sleep(pause),
                    Restore::Never => continue,
                    Restore::Hangup => return,
                }
                withdrawn.store(false, Ordering::SeqCst);
                write_frame(&mut w, &quiescent_frame(true)).unwrap();
                ready_again = true;
            }
        });
        arrivals
    }

    /// The requests of `method` a withdrawing server received, each with
    /// whether the server was withdrawn when it arrived.
    fn asked_about(arrivals: &Arrivals, method: &str) -> Vec<(Value, bool)> {
        lock(arrivals)
            .iter()
            .filter(|(m, _, _)| m == method)
            .map(|(_, params, withdrawn)| (params.clone(), *withdrawn))
            .collect()
    }

    /// One document of `n` functions, `f0` on line 0 onward, and a
    /// call-hierarchy question at each.
    fn function_file(n: u32) -> String {
        (0..n).map(|i| format!("fn f{i}() {{}}\n")).collect()
    }

    fn function_queries(content: &str, n: u32) -> Vec<PositionQuery<'_>> {
        (0..n)
            .map(|line| PositionQuery {
                path: "/work/a.rs",
                content,
                line,
                character: 3,
            })
            .collect()
    }

    /// Runs `work` on its own thread and fails the test if it has not ended
    /// within `bound`: a query that never ends must be a red, not a hang.
    fn within<T: Send + 'static>(bound: Duration, work: impl FnOnce() -> T + Send + 'static) -> T {
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            let _ = tx.send(work());
        });
        rx.recv_timeout(bound)
            .unwrap_or_else(|e| panic!("still running after {bound:?}: {e}"))
    }

    /// The one call-hierarchy target a ready server finds at a question.
    fn function_at(params: &Value) -> Value {
        let line = params["position"]["line"].as_u64().unwrap_or(0) as u32;
        json!([call_item(&format!("f{line}"), "/work/a.rs", line)])
    }

    /// A location in another file: what a ready server answers once it
    /// stops refusing.
    fn elsewhere() -> Value {
        json!([{"uri": "file:///work/dep.go",
            "range": {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 1}}}])
    }

    /// A server that says it is quiescent, then answers the `n`th definition
    /// request (from 0) through `answer`, which writes whatever frames it
    /// likes. Returns how many definition requests arrived.
    fn spawn_definition_server(
        server_conn: (PipeReader, PipeWriter),
        mut answer: impl FnMut(usize, &mut PipeWriter, &Value) + Send + 'static,
    ) -> Arc<AtomicUsize> {
        let asked = Arc::new(AtomicUsize::new(0));
        let tally = Arc::clone(&asked);
        let (reader, mut w) = server_conn;
        thread::spawn(move || {
            write_frame(&mut w, &quiescent_frame(true)).unwrap();
            let mut r = BufReader::new(reader);
            while let Ok(Some(body)) = read_frame(&mut r) {
                let Ok(msg) = serde_json::from_slice::<Value>(&body) else {
                    continue;
                };
                let id = msg.get("id").cloned().unwrap_or(Value::Null);
                if id.is_null() {
                    continue;
                }
                if msg.get("method").and_then(Value::as_str) != Some("textDocument/definition") {
                    reply_err(&mut w, &id, "method not found");
                    continue;
                }
                answer(tally.fetch_add(1, Ordering::SeqCst), &mut w, &id);
            }
        });
        asked
    }

    fn reply_error(w: &mut PipeWriter, id: &Value, error: &Value) {
        write_frame(w, &json!({"jsonrpc": "2.0", "id": id, "error": error})).unwrap();
    }

    /// gopls refuses a use of a package it cannot find, every time it is
    /// asked, with code 0. From a server whose signal held throughout that is
    /// its answer: returned at once, and never asked again.
    #[test]
    fn a_ready_servers_refusal_is_its_answer_and_is_asked_once() {
        let (client_conn, server_conn) = conn_pair();
        let mut c = quiescent_client(client_conn);
        c.query_deadline = Duration::from_secs(5);
        let error =
            json!({"code": 0, "message": "failed to resolve import \"thirdparty.example/lib\""});
        let asked =
            spawn_definition_server(server_conn, move |_, w, id| reply_error(w, id, &error));
        round_trip(&mut c);
        let started = Instant::now();
        let got = within(Duration::from_secs(10), move || {
            c.definition("/work/a.go", "package a\n", 0, 0)
        });
        match got {
            Err(LspError::Refused {
                ref method,
                code: Some(0),
                ref message,
            }) => {
                assert_eq!(method, "textDocument/definition");
                assert!(message.contains("failed to resolve import"), "{message}");
            }
            other => panic!("want Refused, got {other:?}"),
        }
        assert_eq!(
            asked.load(Ordering::SeqCst),
            1,
            "a final refusal is never asked again"
        );
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "{:?}",
            started.elapsed()
        );
    }

    /// The codes LSP gives for "ask again" — cancelled by the client or the
    /// server, the text changed under the request, not initialized yet — are
    /// retried even from a ready server.
    #[test]
    fn a_ready_servers_retryable_refusal_is_asked_again() {
        for code in [-32800, -32801, -32802, -32002] {
            let (client_conn, server_conn) = conn_pair();
            let mut c = quiescent_client(client_conn);
            c.query_deadline = Duration::from_secs(5);
            let asked = spawn_definition_server(server_conn, move |n, w, id| {
                if n == 0 {
                    reply_error(w, id, &json!({"code": code, "message": "ask again"}));
                } else {
                    reply_ok(w, id, elsewhere());
                }
            });
            round_trip(&mut c);
            let got = within(Duration::from_secs(10), move || {
                c.definition("/work/a.go", "package a\n", 0, 0)
            });
            let found = got.unwrap_or_else(|e| panic!("code {code}: {e}"));
            assert_eq!(found.len(), 1, "code {code}");
            assert_eq!(asked.load(Ordering::SeqCst), 2, "code {code}");
        }
    }

    /// A refusal that arrives after the server withdrew its signal may be
    /// the loading server's "not yet", so it is asked again once ready.
    #[test]
    fn a_refusal_given_while_the_server_reloads_is_asked_again() {
        let (client_conn, server_conn) = conn_pair();
        let mut c = quiescent_client(client_conn);
        c.query_deadline = Duration::from_secs(5);
        let asked = spawn_definition_server(server_conn, |n, w, id| {
            if n == 0 {
                write_frame(w, &quiescent_frame(false)).unwrap();
                reply_error(w, id, &json!({"code": 0, "message": "no package yet"}));
                thread::sleep(Duration::from_millis(100));
                write_frame(w, &quiescent_frame(true)).unwrap();
            } else {
                reply_ok(w, id, elsewhere());
            }
        });
        round_trip(&mut c);
        let got = within(Duration::from_secs(10), move || {
            c.definition("/work/a.go", "package a\n", 0, 0)
        });
        assert_eq!(got.expect("answered once ready again").len(), 1);
        assert_eq!(asked.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn a_withdrawal_is_counted_once_per_change_from_holding_to_not() {
        let mut watch = StatusWatch::default();
        let stamp = |w: &StatusWatch| (w.stamp().holds, w.stamp().withdrawals);
        assert_eq!(stamp(&watch), (true, 0), "no signal declared holds");
        watch.set_watch(Vec::new(), vec![quiescent_signal()], Vec::new());
        assert_eq!(
            stamp(&watch),
            (false, 0),
            "declaring a signal not yet sent is not a withdrawal"
        );
        let status = |q: bool| json!({"health": "ok", "quiescent": q});
        let method = "experimental/serverStatus";
        // (quiescent sent, want holds, want withdrawals)
        let steps = [
            (true, true, 0),
            (true, true, 0),
            (false, false, 1),
            (false, false, 1),
            (true, true, 1),
            (false, false, 2),
            (true, true, 2),
        ];
        for (i, (quiescent, holds, withdrawals)) in steps.into_iter().enumerate() {
            watch.observe(method, Some(&status(quiescent)));
            assert_eq!(stamp(&watch), (holds, withdrawals), "step {i}");
        }
        watch.set_watch(Vec::new(), vec![quiescent_signal()], Vec::new());
        assert_eq!(
            stamp(&watch),
            (true, 2),
            "re-declaring keeps the count, and the status kept for the method"
        );
        watch.observe(method, Some(&status(false)));
        watch.set_watch(Vec::new(), Vec::new(), Vec::new());
        assert_eq!(
            stamp(&watch),
            (true, 3),
            "no signal left holds, and the count stays"
        );
    }

    #[test]
    fn a_batch_answered_while_the_server_reloads_is_asked_again_once_it_is_ready() {
        let (client_conn, server_conn) = conn_pair();
        let mut c = quiescent_client(client_conn);
        c.query_deadline = Duration::from_secs(5);
        let arrivals = spawn_withdrawing_server(
            server_conn,
            PREPARE_CALL_HIERARCHY,
            4,
            json!([]),
            Restore::After(Duration::from_millis(150)),
            function_at,
        );
        round_trip(&mut c);
        let content = function_file(8);
        let queries = function_queries(&content, 8);
        let answers = c.prepare_call_hierarchy_many(&queries, in_flight(4));
        for (line, answer) in answers.into_iter().enumerate() {
            let targets = answer.unwrap_or_else(|e| panic!("f{line}: {e}"));
            let names: Vec<&str> = targets.iter().map(|t| t.name.as_str()).collect();
            assert_eq!(
                names,
                [format!("f{line}")],
                "f{line}: the answer given while ready, never the empty one given while loading"
            );
        }
        let asked = asked_about(&arrivals, PREPARE_CALL_HIERARCHY);
        let while_loading: Vec<&(Value, bool)> = asked.iter().filter(|(_, w)| *w).collect();
        assert!(
            while_loading.is_empty(),
            "nothing is asked while the server is loading: {while_loading:?}"
        );
        assert_eq!(
            asked.len(),
            12,
            "the four answered while loading were asked again, the rest once"
        );
    }

    #[test]
    fn an_answer_given_across_a_withdrawal_and_its_restore_is_asked_again() {
        let (client_conn, server_conn) = conn_pair();
        let mut c = quiescent_client(client_conn);
        c.query_deadline = Duration::from_secs(5);
        let asked = Arc::new(AtomicUsize::new(0));
        let tally = Arc::clone(&asked);
        let (reader, mut w) = server_conn;
        thread::spawn(move || {
            write_frame(&mut w, &quiescent_frame(true)).unwrap();
            let mut r = BufReader::new(reader);
            while let Ok(Some(body)) = read_frame(&mut r) {
                let Ok(msg) = serde_json::from_slice::<Value>(&body) else {
                    continue;
                };
                let id = msg.get("id").cloned().unwrap_or(Value::Null);
                if id.is_null() {
                    continue;
                }
                if msg.get("method").and_then(Value::as_str) != Some(OUTGOING_CALLS) {
                    reply_err(&mut w, &id, "method not found");
                    continue;
                }
                let name = if tally.fetch_add(1, Ordering::SeqCst) == 0 {
                    // A reload starts and ends while the question is out:
                    // both readings of the signal hold, and the answer still
                    // came from a server that was loading.
                    write_frame(&mut w, &quiescent_frame(false)).unwrap();
                    write_frame(&mut w, &quiescent_frame(true)).unwrap();
                    "stale"
                } else {
                    "fresh"
                };
                reply_ok(&mut w, &id, callee_of(&json!({"item": {"name": name}})));
            }
        });
        round_trip(&mut c);
        let target = call_target("t0", "/work/main.rs", 0);
        let mut answers = c.outgoing_calls_many(std::slice::from_ref(&target), in_flight(1));
        let calls = answers.remove(0).expect("answered once ready");
        assert_eq!(calls[0].to.name, "callee_of_fresh");
        assert_eq!(asked.load(Ordering::SeqCst), 2, "asked again once");
    }

    #[test]
    fn a_server_that_reloads_around_every_answer_fails_loudly_at_the_deadline() {
        let (client_conn, server_conn) = conn_pair();
        let mut c = quiescent_client(client_conn);
        c.query_deadline = Duration::from_millis(200);
        let asked = Arc::new(AtomicUsize::new(0));
        let tally = Arc::clone(&asked);
        let (reader, mut w) = server_conn;
        thread::spawn(move || {
            write_frame(&mut w, &quiescent_frame(true)).unwrap();
            let mut r = BufReader::new(reader);
            while let Ok(Some(body)) = read_frame(&mut r) {
                let Ok(msg) = serde_json::from_slice::<Value>(&body) else {
                    continue;
                };
                let id = msg.get("id").cloned().unwrap_or(Value::Null);
                if id.is_null() {
                    continue;
                }
                if msg.get("method").and_then(Value::as_str) != Some(OUTGOING_CALLS) {
                    reply_err(&mut w, &id, "method not found");
                    continue;
                }
                tally.fetch_add(1, Ordering::SeqCst);
                // Never ready from question to answer, though ready at each.
                write_frame(&mut w, &quiescent_frame(false)).unwrap();
                write_frame(&mut w, &quiescent_frame(true)).unwrap();
                reply_ok(&mut w, &id, json!([]));
            }
        });
        round_trip(&mut c);
        let target = call_target("t0", "/work/main.rs", 0);
        let mut answers = within(Duration::from_secs(10), move || {
            c.outgoing_calls_many(std::slice::from_ref(&target), in_flight(1))
        });
        match answers.remove(0) {
            Err(LspError::NotReadyDeadline {
                signal,
                latest,
                withdrawals,
                ..
            }) => {
                assert_eq!(signal, None, "every signal holds now");
                assert_eq!(latest, None);
                assert!(withdrawals > 1, "asked again across each: {withdrawals}");
            }
            other => panic!("want NotReadyDeadline, got {other:?}"),
        }
        assert!(
            asked.load(Ordering::SeqCst) > 1,
            "asked again until the deadline"
        );
    }

    #[test]
    fn a_server_that_stays_withdrawn_fails_every_query_loudly_at_the_deadline() {
        let (client_conn, server_conn) = conn_pair();
        let mut c = quiescent_client(client_conn);
        c.query_deadline = Duration::from_millis(300);
        let arrivals = spawn_withdrawing_server(
            server_conn,
            PREPARE_CALL_HIERARCHY,
            2,
            json!([]),
            Restore::Never,
            function_at,
        );
        round_trip(&mut c);
        let start = Instant::now();
        let answers = within(Duration::from_secs(10), move || {
            let content = function_file(4);
            c.prepare_call_hierarchy_many(&function_queries(&content, 4), in_flight(2))
        });
        let took = start.elapsed();
        for (line, answer) in answers.into_iter().enumerate() {
            match answer {
                Err(LspError::NotReadyDeadline {
                    method,
                    path,
                    after,
                    signal,
                    latest,
                    withdrawals,
                    ..
                }) => {
                    assert_eq!(method, PREPARE_CALL_HIERARCHY);
                    assert_eq!(path, "/work/a.rs");
                    assert_eq!(after, Duration::from_millis(300));
                    assert_eq!(signal.as_deref(), Some(&quiescent_signal()));
                    assert_eq!(
                        latest.as_deref(),
                        Some(&json!({"health": "ok", "quiescent": false}))
                    );
                    assert_eq!(withdrawals, 1, "f{line}");
                }
                other => panic!(
                    "f{line}: want NotReadyDeadline, never the answer given while loading; got {other:?}"
                ),
            }
        }
        assert!(
            took >= Duration::from_millis(300),
            "held until the deadline: {took:?}"
        );
        assert!(
            took < Duration::from_secs(3),
            "and not much past it: {took:?}"
        );
        assert_eq!(
            asked_about(&arrivals, PREPARE_CALL_HIERARCHY).len(),
            2,
            "nothing is asked again, and nothing new, while the server stays withdrawn"
        );
    }

    #[test]
    fn an_empty_answer_is_final_only_while_every_declared_signal_holds() {
        let ok = |q: bool| server_status("ok", q, "");
        // (case, signals, statuses, want definitions asked, want an answer)
        type Case = (
            &'static str,
            Vec<ReadySignal>,
            Vec<(String, Value)>,
            usize,
            bool,
        );
        let cases: Vec<Case> = vec![
            ("no signal declared", Vec::new(), Vec::new(), 1, true),
            (
                "a latest signal holding",
                vec![quiescent_signal()],
                vec![ok(true)],
                1,
                true,
            ),
            (
                "a once signal met, then other messages",
                vec![finished_loading(ReadyMode::Once)],
                vec![
                    show_message(3, "Finished loading packages."),
                    show_message(3, "something else"),
                ],
                1,
                true,
            ),
            (
                "a latest signal never sent",
                vec![quiescent_signal()],
                Vec::new(),
                0,
                false,
            ),
            (
                "a latest signal withdrawn",
                vec![quiescent_signal()],
                vec![ok(true), ok(false)],
                0,
                false,
            ),
        ];
        for (case, signals, statuses, want_asked, want_answer) in cases {
            let (client_conn, server_conn) = conn_pair();
            let asked = spawn_status_server(server_conn, statuses, StatusAt::Initialized);
            let mut c = query_client(client_conn);
            let mut cfg = c.config();
            cfg.ready_signals = signals;
            c.configure(cfg).expect("valid configuration");
            c.initialize("file:///work").unwrap();
            round_trip(&mut c);
            let got = within(Duration::from_secs(10), move || {
                c.definition("/work/main.rs", "fn main() {}\n", 0, 3)
            });
            match (want_answer, got) {
                (true, Ok(found)) => assert!(found.is_empty(), "{case}: {found:?}"),
                (false, Err(LspError::NotReadyDeadline { .. })) => {}
                (_, other) => panic!("{case}: want an answer: {want_answer}; got {other:?}"),
            }
            assert_eq!(asked.load(Ordering::SeqCst), want_asked, "{case}");
        }
    }

    #[test]
    fn a_server_that_dies_while_answers_are_held_fails_the_batch_fast_and_fatally() {
        let (client_conn, server_conn) = conn_pair();
        let mut c = quiescent_client(client_conn);
        c.query_deadline = Duration::from_secs(30);
        spawn_withdrawing_server(
            server_conn,
            PREPARE_CALL_HIERARCHY,
            2,
            json!([]),
            Restore::Hangup,
            function_at,
        );
        round_trip(&mut c);
        let content = function_file(4);
        let queries = function_queries(&content, 4);
        let start = Instant::now();
        let answers = c.prepare_call_hierarchy_many(&queries, in_flight(2));
        assert!(start.elapsed() < Duration::from_secs(5), "failed fast");
        for (line, answer) in answers.into_iter().enumerate() {
            let err = answer.expect_err("no server to answer");
            assert!(
                is_fatal_transport(&err),
                "f{line}: want a fatal transport error the pool respawns on, got {err:?}"
            );
        }
    }

    #[test]
    fn outgoing_calls_and_definition_answered_while_loading_are_asked_again() {
        let (client_conn, server_conn) = conn_pair();
        let mut c = quiescent_client(client_conn);
        c.query_deadline = Duration::from_secs(5);
        let arrivals = spawn_withdrawing_server(
            server_conn,
            OUTGOING_CALLS,
            3,
            json!([]),
            Restore::After(Duration::from_millis(100)),
            callee_of,
        );
        round_trip(&mut c);
        let targets: Vec<CallTarget> = (0..6)
            .map(|i| call_target(&format!("t{i}"), "/work/main.rs", i))
            .collect();
        for (i, answer) in c
            .outgoing_calls_many(&targets, in_flight(3))
            .into_iter()
            .enumerate()
        {
            let calls = answer.unwrap_or_else(|e| panic!("t{i}: {e}"));
            assert_eq!(
                calls.len(),
                1,
                "t{i}: never the empty answer given while loading"
            );
            assert_eq!(calls[0].to.name, format!("callee_of_t{i}"));
        }
        assert_eq!(asked_about(&arrivals, OUTGOING_CALLS).len(), 9);

        let (client_conn, server_conn) = conn_pair();
        let mut c = quiescent_client(client_conn);
        c.query_deadline = Duration::from_secs(5);
        let dep = file_uri("/work/dep.rs").to_string();
        let arrivals = spawn_withdrawing_server(
            server_conn,
            "textDocument/definition",
            1,
            Value::Null,
            Restore::After(Duration::from_millis(100)),
            move |_| {
                json!([{
                    "uri": dep,
                    "range": {
                        "start": {"line": 4, "character": 3},
                        "end": {"line": 4, "character": 6},
                    },
                }])
            },
        );
        round_trip(&mut c);
        let found = c
            .definition("/work/main.rs", "fn main() { dep(); }\n", 0, 12)
            .expect("answered once ready");
        assert_eq!(found.len(), 1, "never the null answer given while loading");
        assert_eq!(found[0].path, "/work/dep.rs");
        assert_eq!(asked_about(&arrivals, "textDocument/definition").len(), 2);
    }

    /// A query server whose `initialize` advertises `caps`, then answers the
    /// query methods through `on_request`.
    fn spawn_capable_server(
        server_conn: (PipeReader, PipeWriter),
        caps: Value,
        mut on_request: impl FnMut(&str, &Value) -> Option<Result<Value, String>> + Send + 'static,
    ) -> Arc<Mutex<Vec<String>>> {
        spawn_query_server(server_conn, move |method, params| {
            if method == "initialize" {
                return Some(Ok(json!({"capabilities": caps.clone()})));
            }
            on_request(method, params)
        })
    }

    fn capable_client(conn: (PipeReader, PipeWriter)) -> Client {
        let mut c = query_client(conn);
        c.initialize("file:///work").unwrap();
        c
    }

    fn type_item(name: &str, uri: &str, line: u32, data: Value) -> Value {
        json!({
            "name": name,
            "kind": 23,
            "tags": [1],
            "uri": uri,
            "range": {
                "start": {"line": line, "character": 0},
                "end": {"line": line + 2, "character": 1},
            },
            "selectionRange": {
                "start": {"line": line, "character": 7},
                "end": {"line": line, "character": 13},
            },
            "data": data,
        })
    }

    #[test]
    fn implementation_returns_locations_when_advertised() {
        let (client_conn, server_conn) = conn_pair();
        let log = spawn_capable_server(
            server_conn,
            json!({"implementationProvider": true}),
            |method, _| match method {
                "textDocument/implementation" => Some(Ok(json!([{
                    "targetUri": "file:///work/square.rs",
                    "targetRange": {
                        "start": {"line": 3, "character": 4},
                        "end": {"line": 5, "character": 5},
                    },
                    "targetSelectionRange": {
                        "start": {"line": 3, "character": 7},
                        "end": {"line": 3, "character": 11},
                    },
                }]))),
                _ => None,
            },
        );
        let mut c = capable_client(client_conn);
        let got = c
            .implementation("/work/shape.rs", "trait S { fn area(&self); }\n", 0, 13)
            .unwrap();
        assert_eq!(
            got,
            vec![SymbolLocation {
                path: "/work/square.rs".to_string(),
                start_line: 3,
                start_char: 7,
                end_line: 3,
                end_char: 11,
            }],
            "a link resolves to the implementing NAME span"
        );
        assert_eq!(count(&log, "textDocument/implementation"), 1);
    }

    #[test]
    fn implementation_many_without_the_capability_sends_nothing_and_says_unsupported() {
        let (client_conn, server_conn) = conn_pair();
        let log = spawn_capable_server(server_conn, json!({}), |method, _| match method {
            "textDocument/implementation" => Some(Ok(json!([]))),
            _ => None,
        });
        let mut c = capable_client(client_conn);
        let queries = line_queries("/work/a.rs", 3);
        let answers = c.implementation_many(&queries, in_flight(2));
        assert_eq!(answers.len(), queries.len(), "one outcome per query");
        for (i, answer) in answers.into_iter().enumerate() {
            match answer {
                Err(LspError::Unsupported { method, capability }) => {
                    assert_eq!(method, "textDocument/implementation", "q{i}");
                    assert_eq!(capability, "implementationProvider", "q{i}");
                }
                other => panic!("q{i}: want Unsupported, got {other:?}"),
            }
        }
        assert_eq!(
            count(&log, "textDocument/implementation"),
            0,
            "an unsupported batch never asks"
        );
        assert_eq!(
            count(&log, "textDocument/didOpen"),
            0,
            "an unsupported batch opens nothing"
        );
    }

    #[test]
    fn implementation_many_with_the_capability_matches_each_answer_to_its_position() {
        let (client_conn, server_conn) = conn_pair();
        let log = spawn_capable_server(
            server_conn,
            json!({"implementationProvider": true}),
            |method, params| {
                (method == "textDocument/implementation").then(|| Ok(location_of(params)))
            },
        );
        let mut c = capable_client(client_conn);
        let queries = line_queries("/work/a.rs", 6);
        let answers = c.implementation_many(&queries, in_flight(3));
        assert_eq!(answers.len(), queries.len(), "one outcome per query");
        for (i, answer) in answers.into_iter().enumerate() {
            let found = answer.unwrap_or_else(|e| panic!("q{i}: {e}"));
            assert_eq!(found.len(), 1, "q{i}");
            assert_eq!(found[0].path, "/work/a.rs", "q{i}");
            assert_eq!(
                found[0].start_line,
                i as u32 + 100,
                "answer {i} is query {i}'s own"
            );
        }
        assert_eq!(
            count(&log, "textDocument/implementation"),
            queries.len(),
            "one implementation request per query went out"
        );
    }

    #[test]
    fn capability_gate_reads_every_spec_shape() {
        // (name, advertised value or None for absent, whether the request goes out)
        let cases: &[(&str, Option<Value>, bool)] = &[
            ("absent", None, false),
            ("null", Some(Value::Null), false),
            ("false", Some(json!(false)), false),
            ("true", Some(json!(true)), true),
            (
                "options object",
                Some(json!({"workDoneProgress": true})),
                true,
            ),
            (
                "registration options",
                Some(json!({"id": "impl", "documentSelector": null})),
                true,
            ),
        ];
        for (name, advertised, sent) in cases {
            let mut caps = json!({});
            if let Some(v) = advertised {
                caps["implementationProvider"] = v.clone();
            }
            let (client_conn, server_conn) = conn_pair();
            let log = spawn_capable_server(server_conn, caps, |method, _| match method {
                "textDocument/implementation" => Some(Ok(json!([]))),
                _ => None,
            });
            let mut c = capable_client(client_conn);
            let got = c.implementation("/work/a.rs", "fn a() {}\n", 0, 3);
            if *sent {
                assert!(got.unwrap().is_empty(), "{name}: the server's answer");
                assert_eq!(count(&log, "textDocument/implementation"), 1, "{name}");
            } else {
                match got {
                    Err(LspError::Unsupported {
                        ref method,
                        ref capability,
                    }) => {
                        assert_eq!(method, "textDocument/implementation", "{name}");
                        assert_eq!(capability, "implementationProvider", "{name}");
                    }
                    other => panic!("{name}: want Unsupported, got {other:?}"),
                }
                assert_eq!(
                    count(&log, "textDocument/implementation"),
                    0,
                    "{name}: an unsupported request never reaches the wire"
                );
            }
        }
    }

    #[test]
    fn type_hierarchy_prepare_then_supertypes_and_subtypes() {
        let (client_conn, server_conn) = conn_pair();
        let seen = Arc::new(Mutex::new(Vec::<(String, Value)>::new()));
        let sink = Arc::clone(&seen);
        spawn_capable_server(
            server_conn,
            json!({"typeHierarchyProvider": {}}),
            move |method, params| match method {
                "textDocument/prepareTypeHierarchy" => Some(Ok(json!([type_item(
                    "Square",
                    "file:///work/square.rs",
                    1,
                    json!({"opaque": 7}),
                )]))),
                "typeHierarchy/supertypes" | "typeHierarchy/subtypes" => {
                    let item = params.get("item").cloned().unwrap_or(Value::Null);
                    lock(&sink).push((method.to_string(), item));
                    if method == "typeHierarchy/supertypes" {
                        Some(Ok(json!([type_item(
                            "Shape",
                            "file:///work/shape.rs",
                            0,
                            Value::Null
                        )])))
                    } else {
                        Some(Ok(Value::Null))
                    }
                }
                _ => None,
            },
        );
        let mut c = capable_client(client_conn);
        let targets = c
            .prepare_type_hierarchy("/work/square.rs", "struct Square;\n", 1, 8)
            .unwrap();
        assert_eq!(targets.len(), 1);
        assert_eq!(targets[0].name, "Square");
        assert_eq!(targets[0].location.path, "/work/square.rs");
        assert_eq!(targets[0].location.start_char, 7, "the NAME span");

        let supers = c.supertypes(&targets[0]).unwrap();
        assert_eq!(supers.len(), 1);
        assert_eq!(supers[0].name, "Shape");
        assert_eq!(supers[0].location.path, "/work/shape.rs");
        assert!(
            c.subtypes(&targets[0]).unwrap().is_empty(),
            "null subtypes is an answer, not a failure"
        );
        let seen = lock(&seen).clone();
        assert_eq!(seen.len(), 2);
        for (method, item) in &seen {
            assert_eq!(
                item.get("data"),
                Some(&json!({"opaque": 7})),
                "{method}: the server's opaque item round-trips verbatim"
            );
        }
    }

    #[test]
    fn type_hierarchy_unsupported_is_typed_and_never_sent() {
        let (client_conn, server_conn) = conn_pair();
        let log = spawn_capable_server(
            server_conn,
            json!({"typeHierarchyProvider": false}),
            |_, _| None,
        );
        let mut c = capable_client(client_conn);
        let target = TypeTarget {
            name: "Square".to_string(),
            detail: String::new(),
            location: SymbolLocation {
                path: "/work/square.rs".to_string(),
                start_line: 1,
                start_char: 7,
                end_line: 1,
                end_char: 13,
            },
            item: type_item("Square", "file:///work/square.rs", 1, Value::Null),
        };
        let outcomes = [
            (
                "textDocument/prepareTypeHierarchy",
                c.prepare_type_hierarchy("/work/square.rs", "struct Square;\n", 1, 8)
                    .map(|v| v.len()),
            ),
            (
                "typeHierarchy/supertypes",
                c.supertypes(&target).map(|v| v.len()),
            ),
            (
                "typeHierarchy/subtypes",
                c.subtypes(&target).map(|v| v.len()),
            ),
        ];
        for (want, got) in outcomes {
            match got {
                Err(LspError::Unsupported {
                    ref method,
                    ref capability,
                }) => {
                    assert_eq!(method, want);
                    assert_eq!(capability, "typeHierarchyProvider");
                }
                other => panic!("{want}: want Unsupported, got {other:?}"),
            }
            assert_eq!(count(&log, want), 0, "{want} never reaches the wire");
        }
    }

    #[test]
    fn hover_decodes_every_content_shape() {
        let span = json!({
            "start": {"line": 2, "character": 4},
            "end": {"line": 2, "character": 9},
        });
        let shown = |text: &str, kind: MarkupKind, ranged: bool| {
            Some(Hover {
                text: text.to_string(),
                kind,
                range: ranged.then(|| SymbolLocation {
                    path: "/work/a.rs".to_string(),
                    start_line: 2,
                    start_char: 4,
                    end_line: 2,
                    end_char: 9,
                }),
            })
        };
        // (name, the server's answer, what the caller reads)
        let cases: &[(&str, Value, Option<Hover>)] = &[
            ("null", Value::Null, None),
            (
                "markdown content with its span",
                json!({"contents": {"kind": "markdown", "value": "# f\n\ndocs"}, "range": span}),
                shown("# f\n\ndocs", MarkupKind::Markdown, true),
            ),
            (
                "plain text content",
                json!({"contents": {"kind": "plaintext", "value": "fn f()"}}),
                shown("fn f()", MarkupKind::PlainText, false),
            ),
            (
                "a bare string is markdown",
                json!({"contents": "**docs**"}),
                shown("**docs**", MarkupKind::Markdown, false),
            ),
            (
                "a language string is a fenced block",
                json!({"contents": {"language": "rust", "value": "fn f()"}}),
                shown("```rust\nfn f()\n```", MarkupKind::Markdown, false),
            ),
            (
                "a list keeps its order",
                json!({"contents": [{"language": "go", "value": "func F()"}, "F does."]}),
                shown(
                    "```go\nfunc F()\n```\n\nF does.",
                    MarkupKind::Markdown,
                    false,
                ),
            ),
            ("an empty list shows nothing", json!({"contents": []}), None),
            (
                "empty content shows nothing",
                json!({"contents": {"kind": "markdown", "value": ""}, "range": span}),
                None,
            ),
        ];
        for (name, answer, want) in cases {
            let (client_conn, server_conn) = conn_pair();
            let seen = Arc::new(Mutex::new(Value::Null));
            let sink = Arc::clone(&seen);
            let answer = answer.clone();
            let log = spawn_capable_server(
                server_conn,
                json!({"hoverProvider": true}),
                move |method, params| match method {
                    "textDocument/hover" => {
                        *lock(&sink) = params.clone();
                        Some(Ok(answer.clone()))
                    }
                    _ => None,
                },
            );
            let mut c = capable_client(client_conn);
            let got = c.hover("/work/a.rs", "fn f() {}\n", 2, 6);
            assert_eq!(got.unwrap(), *want, "{name}");
            assert_eq!(
                *lock(&seen),
                json!({
                    "textDocument": {"uri": "file:///work/a.rs"},
                    "position": {"line": 2, "character": 6},
                }),
                "{name}"
            );
            assert_eq!(
                count(&log, "textDocument/didOpen"),
                1,
                "{name}: the server is given the text before it is asked about it"
            );
            assert_eq!(
                count(&log, "textDocument/hover"),
                1,
                "{name}: an answer is final, never retried"
            );
        }
    }

    #[test]
    fn hover_that_is_not_a_hover_is_a_typed_error() {
        let (client_conn, server_conn) = conn_pair();
        spawn_capable_server(
            server_conn,
            json!({"hoverProvider": true}),
            |method, _| match method {
                "textDocument/hover" => Some(Ok(json!({"contents": 7}))),
                _ => None,
            },
        );
        let mut c = capable_client(client_conn);
        match c.hover("/work/a.rs", "fn f() {}\n", 0, 3) {
            Err(LspError::Rpc { ref method, .. }) => assert_eq!(method, "textDocument/hover"),
            other => panic!("want Rpc, never a silent None: {other:?}"),
        }
    }

    #[test]
    fn hover_unsupported_is_typed_and_never_sent() {
        let (client_conn, server_conn) = conn_pair();
        let log = spawn_capable_server(server_conn, json!({"hoverProvider": false}), |_, _| None);
        let mut c = capable_client(client_conn);
        match c.hover("/work/a.rs", "fn f() {}\n", 0, 3) {
            Err(LspError::Unsupported {
                ref method,
                ref capability,
            }) => {
                assert_eq!(method, "textDocument/hover");
                assert_eq!(capability, "hoverProvider");
            }
            other => panic!("want Unsupported, got {other:?}"),
        }
        assert_eq!(count(&log, "textDocument/hover"), 0);
        assert_eq!(
            count(&log, "textDocument/didOpen"),
            0,
            "a refused query opens nothing"
        );
    }

    #[test]
    fn initialize_declares_the_hover_content_format() {
        let hover = |sent: &Value| sent.pointer("/capabilities/textDocument/hover").cloned();
        assert_eq!(
            hover(&captured_initialize_params(|_| {})),
            Some(json!({"contentFormat": ["markdown", "plaintext"]})),
            "undeclared, markdown is asked for first"
        );
        assert_eq!(
            hover(&captured_initialize_params(|c| {
                c.hover_content_format = vec![MarkupKind::PlainText]
            })),
            Some(json!({"contentFormat": ["plaintext"]}))
        );
        let none = captured_initialize_params(|c| c.hover_content_format = Vec::new());
        assert_eq!(hover(&none), None, "an empty declaration omits the member");
        assert_eq!(
            none["capabilities"]["textDocument"]["definition"]["linkSupport"],
            json!(true),
            "omitting hover must not displace bage's other capabilities"
        );
    }

    #[test]
    fn initialize_advertises_query_capabilities() {
        let (client_conn, server_conn) = conn_pair();
        let seen = Arc::new(Mutex::new(Value::Null));
        let sink = Arc::clone(&seen);
        spawn_query_server(server_conn, move |method, params| {
            if method == "initialize" {
                *lock(&sink) = params.clone();
                return Some(Ok(json!({"capabilities": {}})));
            }
            None
        });
        let mut c = query_client(client_conn);
        c.initialize("file:///work").unwrap();
        let params = lock(&seen).clone();
        let td = params
            .pointer("/capabilities/textDocument")
            .cloned()
            .unwrap_or(Value::Null);
        assert_eq!(
            td.pointer("/definition/linkSupport"),
            Some(&json!(true)),
            "link support unlocks the target NAME span; params: {params}"
        );
        assert!(
            td.get("typeDefinition").is_some() && td.get("callHierarchy").is_some(),
            "servers gate these on the client advertising them; got {td}"
        );
        assert_eq!(
            td.pointer("/implementation/linkSupport"),
            Some(&json!(true)),
            "link support unlocks the implementing NAME span; got {td}"
        );
        assert!(
            td.get("typeHierarchy").is_some(),
            "servers gate type hierarchy on the client advertising it; got {td}"
        );
        assert!(
            params
                .pointer("/capabilities/general/positionEncoding")
                .is_none(),
            "no negotiation: the UTF-16 default is what byte_offset/position_at assume"
        );
    }
}
