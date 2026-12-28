//! Portable brain packs: security-scrubbed export, merge/replace import,
//! and the gzip'd pack envelope. Split out of `project.rs` (v2.5.1); the
//! public API is unchanged — everything here is re-exported by [`crate::project`].

use std::path::Path;
use std::time::{Duration, Instant};

use kimetsu_core::KimetsuResult;
use kimetsu_core::ids::RunId;
use kimetsu_core::memory::{MemoryKind, MemoryScope, mount_stored_scopes};
use rusqlite::params;

use crate::lock::ProjectLock;
use crate::project::{
    PackWriter, add_memory, invalidate_memory, load_project, load_project_readonly,
};

// ── Q5: portable memory export / import ──────────────────────────────────────

/// A single memory in the portable JSON exchange format.
///
/// Carries only the fields needed to reconstruct the memory in another brain —
/// instance-specific data (`memory_id`, `usefulness_score`, `use_count`) is
/// intentionally excluded so importing always creates a fresh row with clean
/// stats.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct MemoryExport {
    pub text: String,
    pub scope: String,
    pub kind: String,
    pub confidence: f32,
    pub created_at: Option<String>,
}

/// v2.6 #4: a shareable brain PACK — a self-describing envelope (manifest +
/// memories) for distribution via the marketplace. Serialized to JSON then
/// gzip-compressed by the CLI. A bare `Vec<MemoryExport>` (the pre-pack export
/// format) also imports, for back-compat — see [`parse_pack_or_array`].
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct Pack {
    /// Pack format version (currently 1).
    pub kimetsu_pack: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exported_at: Option<String>,
    #[serde(default)]
    pub memory_count: usize,
    pub memories: Vec<MemoryExport>,
}

/// Identity of an installed pack, stamped into each imported memory's provenance
/// so it can later be listed / updated / uninstalled.
#[derive(Debug, Clone, Default)]
pub struct PackRef {
    pub name: Option<String>,
    pub version: Option<String>,
    pub signer: Option<String>,
    pub peer: Option<String>,
}

/// Parse a pack file body: a [`Pack`] envelope OR a bare `Vec<MemoryExport>`
/// (back-compat with pre-pack exports). Returns the manifest [`PackRef`] (empty
/// for a bare array) and the memory entries.
pub fn parse_pack_or_array(json: &str) -> KimetsuResult<(PackRef, Vec<MemoryExport>)> {
    // A Pack is a JSON object with `kimetsu_pack` + `memories`; a bare array is
    // a JSON array. Version 2 is signed and must not fall through this unsigned
    // parser (see `signed_pack`). A directory sync batch is not either shape.
    if crate::replica::classify_replica_text(json) == crate::replica::ReplicaClass::DirectoryBatch {
        return Err(crate::replica::BATCH_AS_PACK.into());
    }
    let trimmed = json.trim_start();
    if trimmed.starts_with('{') {
        let value: serde_json::Value = serde_json::from_str(json)
            .map_err(|e| format!("pack: not a Pack envelope or a memory array: {e}"))?;
        if let Some(version) = value.get("kimetsu_pack").and_then(|v| v.as_u64()) {
            if version == 2 {
                return Err("kimetsu_pack 2 is signed; refusing an unsigned import".into());
            }
            if version != 1 {
                return Err(format!("unknown kimetsu_pack version {version}").into());
            }
        }
        let pack: Pack = serde_json::from_value(value)
            .map_err(|e| format!("pack: not a Pack envelope or a memory array: {e}"))?;
        return Ok((
            PackRef {
                name: pack.name,
                version: pack.version,
                ..PackRef::default()
            },
            pack.memories,
        ));
    }
    let entries: Vec<MemoryExport> = serde_json::from_str(json)
        .map_err(|e| format!("pack: not a Pack envelope or a memory array: {e}"))?;
    Ok((PackRef::default(), entries))
}

/// Strip the trailing `(context: …)` segment from a memory text produced by
/// the distiller / `brain record` workflow, leaving only the lesson body.
///
/// Matches the literal pattern ` (context: <anything>)` at the very end of
/// the trimmed string. The match is case-sensitive to avoid false positives.
///
/// Returns the original `text` unchanged when:
///   - the pattern is absent, or
///   - stripping would leave an empty or whitespace-only string (safety
///     fallback: a blank lesson is worse than a slightly noisy one).
///
/// # Examples
/// ```
/// # use kimetsu_brain::project::redact_context_suffix;
/// assert_eq!(
///     redact_context_suffix("always use --locked (context: cargo build)"),
///     "always use --locked"
/// );
/// assert_eq!(
///     redact_context_suffix("bare lesson"),
///     "bare lesson"
/// );
/// ```
pub fn redact_context_suffix(text: &str) -> &str {
    let trimmed = text.trim_end();
    // Pattern: " (context: …)" where the parenthesised segment is at the end.
    // Walk backwards to find the matching open-paren for a ` (context: ` prefix.
    if let Some(pos) = find_trailing_context_paren(trimmed) {
        let candidate = trimmed[..pos].trim_end();
        if !candidate.is_empty() {
            return candidate;
        }
    }
    text
}

/// Strip the leading `[tags: …]` prefix from a memory text, leaving only the
/// lesson body (and any trailing context segment unless that is separately
/// stripped by [`redact_context_suffix`]).
///
/// Matches `[tags: …] ` at the very start of the trimmed string.
/// Returns the original `text` when:
///   - the pattern is absent, or
///   - stripping would leave an empty or whitespace-only string.
///
/// # Examples
/// ```
/// # use kimetsu_brain::project::redact_tags_prefix;
/// assert_eq!(
///     redact_tags_prefix("[tags: rust, cargo] always use --locked"),
///     "always use --locked"
/// );
/// assert_eq!(
///     redact_tags_prefix("no tags here"),
///     "no tags here"
/// );
/// ```
pub fn redact_tags_prefix(text: &str) -> &str {
    let trimmed = text.trim_start();
    if let Some(rest) = trimmed.strip_prefix("[tags: ")
        && let Some(close) = rest.find(']')
    {
        let after = rest[close + 1..].trim_start();
        if !after.is_empty() {
            return after;
        }
    }
    text
}

/// Apply export-time redaction to a single `MemoryExport`'s text field
/// according to the requested flags. Returns a new `MemoryExport` with the
/// text replaced (or the original when no patterns match and the safety
/// fallback applies).
///
/// The two-step order matters: strip tags first, then context, so that a
/// memory like `[tags: rust] lesson body (context: foo)` becomes
/// `lesson body` when both flags are active.
pub fn apply_export_redaction(
    entry: MemoryExport,
    redact: bool,
    redact_tags: bool,
) -> MemoryExport {
    if !redact && !redact_tags {
        return entry;
    }
    let mut text: &str = &entry.text;
    // Temporary storage so we can chain borrows without lifetime woes.
    let after_tags: String;
    let after_ctx: String;
    if redact_tags {
        let stripped = redact_tags_prefix(text);
        after_tags = stripped.to_string();
        text = &after_tags;
    }
    if redact {
        let stripped = redact_context_suffix(text);
        after_ctx = stripped.to_string();
        text = &after_ctx;
    }
    MemoryExport {
        text: text.to_string(),
        ..entry
    }
}

// Helper: find the byte offset of the opening ` (context: ` run that closes
// at the very end of `s` (which must already be trimmed of trailing
// whitespace). Returns `None` when no such suffix is present.
fn find_trailing_context_paren(s: &str) -> Option<usize> {
    // We look for a closing `)` at the end, then walk left to find ` (context: `.
    if !s.ends_with(')') {
        return None;
    }
    // The minimum suffix is ` (context: x)` — 13 chars.
    let bytes = s.as_bytes();
    // Find the matching open paren by scanning backwards from the terminal `)`.
    let close = s.len() - 1;
    // We need at least " (context: " before the close paren, so start scanning
    // no further than close - len(" (context: ") = close - 11.
    // Use a simple prefix search scanning from the right.
    let prefix = b" (context: ";
    for start in (0..close).rev() {
        if start + prefix.len() > close {
            continue;
        }
        if &bytes[start..start + prefix.len()] == prefix {
            // Found the open sequence; the segment is s[start..=close].
            return Some(start);
        }
    }
    None
}

/// Summary returned by [`import_memories`] / [`import_pack`].
#[derive(Debug, Clone, Default)]
pub struct ImportSummary {
    /// Memories that were actually written (new rows).
    pub imported: usize,
    /// Entries that were skipped because an identical memory already existed
    /// (detected by `add_memory`'s normalized-text dedup) or because the
    /// scope/kind was malformed.
    pub deduped: usize,
    /// v2.6 #4: memories superseded by a `replace`-mode pack install (existing
    /// active memories in the pack's scope(s), invalidated before the load).
    pub superseded: usize,
    /// v2.6: entries routed into the review queue instead of the retrieval
    /// pool. See [`quarantine_memories`].
    pub quarantined: usize,
    /// Federated supersede links in this import that named a different
    /// successor from one already on the predecessor. The events stay; replay
    /// picks one survivor. Zero when the pack had no disagreement.
    pub conflicts: usize,
}

thread_local! {
    /// v2.6 #4: provenance source stamped onto memories written during a pack
    /// install (e.g. `{source:"pack", pack_name, pack_version}`). When unset,
    /// `add_memory` uses its default `manual_cli` provenance. RAII-scoped by
    /// [`ImportProvenanceScope`] so it never leaks past the import.
    static IMPORT_PROVENANCE: std::cell::RefCell<Option<serde_json::Value>> =
        const { std::cell::RefCell::new(None) };
}

pub(crate) struct ImportProvenanceScope;
impl ImportProvenanceScope {
    pub(crate) fn new(v: serde_json::Value) -> Self {
        IMPORT_PROVENANCE.with(|c| *c.borrow_mut() = Some(v));
        ImportProvenanceScope
    }
}
impl Drop for ImportProvenanceScope {
    fn drop(&mut self) {
        IMPORT_PROVENANCE.with(|c| *c.borrow_mut() = None);
    }
}

/// Build a memory's `provenance_snapshot`. Uses the thread-local pack source
/// (set during a pack install) when present, else the default `manual_cli`.
pub(crate) fn build_provenance(run_id: RunId, text: &str) -> serde_json::Value {
    IMPORT_PROVENANCE.with(|c| {
        if let Some(src) = c.borrow().as_ref() {
            let mut v = src.clone();
            if let Some(obj) = v.as_object_mut() {
                obj.insert("run_id".into(), serde_json::json!(run_id.to_string()));
                obj.insert("text".into(), serde_json::json!(text));
            }
            v
        } else {
            serde_json::json!({
                "source": "manual_cli",
                "run_id": run_id.to_string(),
                "text": text,
            })
        }
    })
}

/// Export active memories as a vec of portable records.
///
/// `scope` and `kind` are optional filters; `None` means "all".
/// `redact` strips the trailing `(context: …)` segment from each text.
/// `redact_tags` additionally strips the leading `[tags: …]` prefix.
/// Aggregate security-scrub findings across an export (no credentials / PII may
/// ship in a shareable pack). `kinds` maps each redaction kind to its count.
#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct ScrubReport {
    pub total: usize,
    pub kinds: std::collections::BTreeMap<String, usize>,
}

impl ScrubReport {
    pub fn is_clean(&self) -> bool {
        self.total == 0
    }
    /// One-liner like `"scrubbed 4: email×2, anthropic_oauth×1, ssn×1"`.
    pub fn summary(&self) -> String {
        if self.total == 0 {
            return "no credentials or PII found".to_string();
        }
        let parts: Vec<String> = self.kinds.iter().map(|(k, n)| format!("{k}×{n}")).collect();
        format!("scrubbed {}: {}", self.total, parts.join(", "))
    }
}

pub fn export_memories(
    start: &Path,
    scope: Option<MemoryScope>,
    kind: Option<MemoryKind>,
    redact: bool,
    redact_tags: bool,
) -> KimetsuResult<(Vec<MemoryExport>, ScrubReport)> {
    if matches!(scope, Some(MemoryScope::Run) | Some(MemoryScope::Session)) {
        return Err("export_pack refuses run and session mounts".into());
    }
    let (_, _, conn) = load_project(start)?;
    export_memories_with_conn(&conn, scope, kind, redact, redact_tags)
}

pub(crate) fn export_memories_with_conn(
    conn: &rusqlite::Connection,
    scope: Option<MemoryScope>,
    kind: Option<MemoryKind>,
    redact: bool,
    redact_tags: bool,
) -> KimetsuResult<(Vec<MemoryExport>, ScrubReport)> {
    // `created_at` rides in the JSON so an import can keep origin order.
    // Unfiltered export still drops run telemetry and session resume text.
    // A named repo mount also reads alias-window `project` rows, and the
    // exported `scope` string stays the stored value.
    let mut params_vec: Vec<String> = Vec::new();
    let mut sql = String::from(
        "SELECT scope, kind, text, confidence, created_at
         FROM memories
         WHERE invalidated_at IS NULL
           AND superseded_by IS NULL",
    );
    if let Some(scope) = scope {
        let stored = mount_stored_scopes(scope.mount());
        let marks = (0..stored.len())
            .map(|index| {
                params_vec.push(stored[index].to_string());
                format!("?{}", params_vec.len())
            })
            .collect::<Vec<_>>()
            .join(", ");
        sql.push_str(&format!(" AND lower(scope) IN ({marks})"));
    } else {
        sql.push_str(" AND lower(scope) NOT IN ('run', 'session')");
    }
    if let Some(kind) = kind {
        params_vec.push(kind.to_string());
        sql.push_str(&format!(" AND lower(kind) = lower(?{})", params_vec.len()));
    }
    sql.push_str(" ORDER BY created_at DESC, memory_id");

    // Project-level memories only (user brain memories live in a separate DB;
    // callers wanting the user brain should call with scope=GlobalUser on the
    // user-brain path, or simply use list_memories which merges both).
    let mut stmt = conn.prepare(&sql)?;
    let refs: Vec<&dyn rusqlite::ToSql> = params_vec
        .iter()
        .map(|s| s as &dyn rusqlite::ToSql)
        .collect();
    let rows = stmt.query_map(refs.as_slice(), |row| {
        Ok(MemoryExport {
            scope: row.get(0)?,
            kind: row.get(1)?,
            text: row.get(2)?,
            confidence: row.get::<_, f64>(3)? as f32,
            created_at: row.get(4)?,
        })
    })?;

    // Security scrub (v2.6 #4): every exported memory passes through the
    // credential + PII scrubber so a shareable pack can never ship secrets or
    // personal data. The scrub is on the EXPORT COPY only — the source DB is
    // untouched. Findings are tallied for the caller to report (and --strict).
    let mut out = Vec::new();
    let mut report = ScrubReport::default();
    for row in rows {
        let mut entry = apply_export_redaction(row?, redact, redact_tags);
        let scrubbed = crate::redact::scrub_for_export(&entry.text);
        for m in &scrubbed.matches {
            *report.kinds.entry(m.kind.to_string()).or_insert(0) += 1;
            report.total += 1;
        }
        entry.text = scrubbed.text;
        out.push(entry);
    }
    Ok((out, report))
}

/// Import a slice of [`MemoryExport`] records into the brain at `start`.
///
/// For each entry:
/// - Parse scope + kind from the string fields (with optional `scope_override`).
/// - Call `add_memory`, which dedups by normalized text. Dedup is detected by
///   comparing the set of active memory IDs in the project DB before vs after
///   each `add_memory` call — if the returned ID was already in the DB at
///   the start of this import batch, it counts as deduped.
/// - Malformed entries (bad scope/kind string) are skipped with a warning;
///   they do NOT abort the whole import.
///
/// Returns an [`ImportSummary`] with `imported` (new rows) and `deduped`
/// (entries that collapsed to an existing row or were skipped).
pub fn import_memories(
    start: &Path,
    entries: &[MemoryExport],
    scope_override: Option<MemoryScope>,
) -> KimetsuResult<ImportSummary> {
    let writer = open_pack_writer(start, entries, scope_override, false)?;
    import_memories_with_writer(start, entries, scope_override, writer.as_ref())
}

fn open_pack_writer(
    start: &Path,
    entries: &[MemoryExport],
    scope_override: Option<MemoryScope>,
    quarantine: bool,
) -> KimetsuResult<Option<PackWriter>> {
    // GlobalUser writes can route to a separate brain. Keep their existing
    // per-record routing, including the fallback to the project brain.
    let project_only = quarantine
        || scope_override.map_or_else(
            || {
                !entries
                    .iter()
                    .any(|entry| entry.scope.parse() == Ok(MemoryScope::GlobalUser))
            },
            |scope| scope != MemoryScope::GlobalUser,
        );
    if entries.is_empty() || !project_only {
        return Ok(None);
    }
    PackWriter::open(start).map(Some)
}

#[derive(Default)]
struct PackChunk {
    held: Option<(ProjectLock, Instant)>,
    records: usize,
}

impl PackChunk {
    fn before_write(&mut self, writer: &PackWriter) -> KimetsuResult<()> {
        if self.held.as_ref().is_some_and(|(_, since)| {
            self.records >= 64 || since.elapsed() >= Duration::from_millis(250)
        }) {
            self.held.take();
            // Leave an acquisition window for competing writers.
            std::thread::sleep(Duration::from_millis(5));
        }
        if self.held.is_none() {
            self.held = Some((writer.lock()?, Instant::now()));
            self.records = 0;
        }
        self.records += 1;
        Ok(())
    }
}

fn import_memories_with_writer(
    start: &Path,
    entries: &[MemoryExport],
    scope_override: Option<MemoryScope>,
    writer: Option<&PackWriter>,
) -> KimetsuResult<ImportSummary> {
    let mut summary = ImportSummary::default();

    let pre_existing_ids = if writer.is_some() {
        Default::default()
    } else {
        pack_snapshot(start, None, |conn| {
            let mut stmt = conn
                .prepare("SELECT memory_id FROM memories WHERE invalidated_at IS NULL")
                .unwrap_or_else(|_| conn.prepare("SELECT memory_id FROM memories").unwrap());
            stmt.query_map([], |row| row.get::<_, String>(0))
                .map(|rows| rows.filter_map(|r| r.ok()).collect())
                .unwrap_or_default()
        })
    };

    // Also track IDs minted during THIS batch so we can detect within-batch
    // duplicates (e.g. two identical entries in the import file).
    let mut this_batch_ids: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut chunk = PackChunk::default();
    let mut failure = None;

    for entry in entries {
        // Resolve scope: prefer override, then parse from the entry.
        let scope = if let Some(ref ov) = scope_override {
            *ov
        } else {
            match entry.scope.parse::<MemoryScope>() {
                Ok(s) => s,
                Err(_) => {
                    eprintln!(
                        "kimetsu-brain import: skipping entry with unknown scope `{}`",
                        entry.scope
                    );
                    summary.deduped += 1;
                    continue;
                }
            }
        };

        // Resolve kind.
        let kind = match entry.kind.parse::<MemoryKind>() {
            Ok(k) => k,
            Err(_) => {
                eprintln!(
                    "kimetsu-brain import: skipping entry with unknown kind `{}`",
                    entry.kind
                );
                summary.deduped += 1;
                continue;
            }
        };

        let added = match writer {
            Some(writer) => {
                chunk.before_write(writer)?;
                writer
                    .add(scope, kind, &entry.text)
                    .map(|(_, inserted)| inserted)
            }
            None => add_memory(start, scope, kind, &entry.text)
                .map(|id| !pre_existing_ids.contains(&id) && this_batch_ids.insert(id)),
        };
        match added {
            Ok(true) => summary.imported += 1,
            Ok(false) => summary.deduped += 1,
            Err(e) => {
                eprintln!("kimetsu-brain import: failed to add memory: {e}");
                failure.get_or_insert(e);
            }
        }
    }

    failure.map_or(Ok(summary), Err)
}

/// v2.6: route a pack's entries into the review queue instead of the brain.
///
/// [`crate::trust`] scores a memory's origin and folds it into the broker
/// score, and says outright what that does not do: a weight makes a poisoned
/// pack rank lower, it does not stop it influencing anything. Memory poisoning
/// (OWASP ASI06) is worth stopping rather than discounting precisely because it
/// persists — MINJA (arXiv 2601.05504) reports >95% success against
/// memory-backed agents, and unlike prompt injection the effect does not end
/// with the session.
///
/// So a quarantined import writes `memory.proposed` events rather than
/// memories. Nothing enters retrieval until a human accepts it through the
/// review queue that already exists (`brain memory proposals`, `--accept`,
/// `--reject`) — no new surface to learn, and no new table.
///
/// The plan called for releasing quarantine on a local citation instead of a
/// human decision. That is not implementable as stated: a memory outside the
/// retrieval pool can never be cited, so the release condition can never fire.
/// A human decision is the smallest thing that actually gates.
///
/// Entries whose normalized text already matches an active memory are counted
/// as deduped rather than proposed. Without that, re-importing a pack you
/// already trust would fill the review queue with copies of your own memories,
/// and a review queue nobody can face is not a safety mechanism.
pub fn quarantine_memories(
    start: &Path,
    entries: &[MemoryExport],
    scope_override: Option<MemoryScope>,
    pack: Option<&PackRef>,
) -> KimetsuResult<ImportSummary> {
    let writer = open_pack_writer(start, entries, scope_override, true)?;
    quarantine_memories_with_writer(start, entries, scope_override, pack, writer.as_ref())
}

fn pack_snapshot(
    start: &Path,
    writer: Option<&PackWriter>,
    read: impl FnOnce(&rusqlite::Connection) -> std::collections::HashSet<String>,
) -> std::collections::HashSet<String> {
    match writer {
        Some(writer) => read(&writer.conn),
        None => load_project_readonly(start)
            .map(|(_, _, conn)| read(&conn))
            .unwrap_or_default(),
    }
}

fn quarantine_memories_with_writer(
    start: &Path,
    entries: &[MemoryExport],
    scope_override: Option<MemoryScope>,
    pack: Option<&PackRef>,
    writer: Option<&PackWriter>,
) -> KimetsuResult<ImportSummary> {
    let mut summary = ImportSummary::default();
    let existing = pack_snapshot(start, writer, |conn| {
        conn.prepare("SELECT normalized_text FROM memories WHERE invalidated_at IS NULL")
            .and_then(|mut stmt| {
                stmt.query_map([], |row| row.get::<_, String>(0))
                    .map(|rows| rows.filter_map(|r| r.ok()).collect())
            })
            .unwrap_or_default()
    });

    let origin = match pack {
        Some(p) => format!(
            "pack {}@{}",
            p.name.as_deref().unwrap_or("unknown"),
            p.version.as_deref().unwrap_or("?")
        ),
        None => "an import".to_string(),
    };
    let rationale = format!(
        "Quarantined on import from {origin}. Imported memories are held for \
         review rather than entering retrieval, because a poisoned memory \
         persists across every future session. Accept only what you would have \
         written yourself."
    );

    let mut seen_in_batch = std::collections::HashSet::new();
    let mut chunk = PackChunk::default();
    let mut failure = None;
    for entry in entries {
        let scope = match scope_override {
            Some(ov) => ov,
            None => match entry.scope.parse::<MemoryScope>() {
                Ok(s) => s,
                Err(_) => {
                    eprintln!(
                        "kimetsu-brain import: skipping entry with unknown scope `{}`",
                        entry.scope
                    );
                    summary.deduped += 1;
                    continue;
                }
            },
        };
        let kind = match entry.kind.parse::<MemoryKind>() {
            Ok(k) => k,
            Err(_) => {
                eprintln!(
                    "kimetsu-brain import: skipping entry with unknown kind `{}`",
                    entry.kind
                );
                summary.deduped += 1;
                continue;
            }
        };

        let normalized = kimetsu_core::memory::normalize_memory_text(&entry.text);
        if existing.contains(&normalized) || !seen_in_batch.insert(normalized) {
            summary.deduped += 1;
            continue;
        }

        // Confidence is the pack author's claim about their own content, which
        // is exactly what quarantine declines to take at face value. It is
        // carried through so the reviewer sees what was asserted.
        let proposed = match writer {
            Some(writer) => {
                chunk.before_write(writer)?;
                writer.propose(scope, kind, &entry.text, entry.confidence, &rationale)
            }
            None => crate::project::propose_memory(
                start,
                scope,
                kind,
                &entry.text,
                entry.confidence,
                &rationale,
            ),
        };
        match proposed {
            Ok(_) => summary.quarantined += 1,
            Err(e) => {
                eprintln!("kimetsu-brain import: failed to quarantine memory: {e}");
                failure.get_or_insert(e);
            }
        }
    }
    failure.map_or(Ok(summary), Err)
}

/// v2.6 #4: install a pack's memories. `merge` adds additively (dedup against
/// existing). `replace` first invalidates active memories in the pack's scope(s)
/// — REVERSIBLE (events kept; rows marked invalidated) — then loads the pack.
/// Each installed memory is stamped with the `pack` provenance.
///
/// v2.6: when `quarantine` is set, entries go to the review queue instead of
/// the retrieval pool — see [`quarantine_memories`]. `replace` and `quarantine`
/// are mutually exclusive by construction at the CLI, since superseding what
/// you have in favour of content you have not reviewed is the worst of both.
pub fn import_pack(
    start: &Path,
    entries: &[MemoryExport],
    scope_override: Option<MemoryScope>,
    replace: bool,
    pack: Option<&PackRef>,
    quarantine: bool,
) -> KimetsuResult<ImportSummary> {
    import_pack_with_writer(
        start,
        entries,
        scope_override,
        replace,
        pack,
        quarantine,
        None,
    )
}

pub(crate) fn import_pack_with_writer(
    start: &Path,
    entries: &[MemoryExport],
    scope_override: Option<MemoryScope>,
    replace: bool,
    pack: Option<&PackRef>,
    quarantine: bool,
    writer: Option<&PackWriter>,
) -> KimetsuResult<ImportSummary> {
    if replace && quarantine {
        return Err("replace and quarantine cannot be combined".into());
    }
    if let Some(dest) = scope_override {
        for entry in entries {
            let parsed = entry.scope.parse::<MemoryScope>().map_err(
                |err| -> Box<dyn std::error::Error + Send + Sync> {
                    format!("unparsable entry scope: {err}").into()
                },
            )?;
            if parsed.mount() != dest.mount() {
                return Err(format!(
                    "scope mismatch: entry scope {} is outside destination {}",
                    entry.scope,
                    dest.mount()
                )
                .into());
            }
        }
    }
    let mut superseded = 0usize;
    if replace {
        let scopes = pack_target_scopes(entries, scope_override);
        let reason = match pack {
            Some(p) => format!(
                "replaced_by_pack:{}@{}",
                p.name.as_deref().unwrap_or("unknown"),
                p.version.as_deref().unwrap_or("?")
            ),
            None => "replaced_by_import".to_string(),
        };
        for id in active_memory_ids_in_scopes(start, &scopes)? {
            invalidate_memory(start, &id, Some(&reason))?;
            superseded += 1;
        }
    }

    // Defensive scrub: never INGEST a credential/PII from a pack, even if the
    // author bypassed export-time scrubbing. (Export already scrubs; this is
    // belt-and-suspenders on the receiving side.)
    let scrubbed: Vec<MemoryExport> = entries
        .iter()
        .map(|e| {
            let mut e = e.clone();
            e.text = crate::redact::scrub_for_export(&e.text).text;
            e
        })
        .collect();

    // Stamp pack provenance on each installed memory for the duration of the load.
    let _prov = pack.map(|p| {
        let mut provenance = serde_json::json!({
            "source": "pack",
            "pack_name": p.name,
            "pack_version": p.version,
        });
        if let Some(signer) = &p.signer {
            provenance["signer"] = serde_json::json!(signer);
        }
        if let Some(peer) = &p.peer {
            provenance["peer"] = serde_json::json!(peer);
        }
        ImportProvenanceScope::new(provenance)
    });
    let owned_writer = if writer.is_none() {
        open_pack_writer(start, &scrubbed, scope_override, quarantine)?
    } else {
        None
    };
    let writer = writer.or(owned_writer.as_ref());
    let mut summary = if quarantine {
        quarantine_memories_with_writer(start, &scrubbed, scope_override, pack, writer)?
    } else {
        import_memories_with_writer(start, &scrubbed, scope_override, writer)?
    };
    summary.superseded = superseded;
    Ok(summary)
}

/// Distinct scopes a pack will write to (override wins; else parsed per entry).
fn pack_target_scopes(
    entries: &[MemoryExport],
    scope_override: Option<MemoryScope>,
) -> Vec<MemoryScope> {
    if let Some(ov) = scope_override {
        return vec![ov];
    }
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    for e in entries {
        if let Ok(s) = e.scope.parse::<MemoryScope>()
            && seen.insert(s.to_string())
        {
            out.push(s);
        }
    }
    out
}

/// Active (non-invalidated, non-superseded) memory ids in the given scopes.
fn active_memory_ids_in_scopes(start: &Path, scopes: &[MemoryScope]) -> KimetsuResult<Vec<String>> {
    if scopes.is_empty() {
        return Ok(Vec::new());
    }
    let (_p, _c, conn) = load_project_readonly(start)?;
    let mut ids = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for sc in scopes {
        for stored in mount_stored_scopes(sc.mount()) {
            let mut stmt = conn.prepare(
                "SELECT memory_id FROM memories
                 WHERE scope = ?1 AND invalidated_at IS NULL AND superseded_by IS NULL",
            )?;
            let rows = stmt.query_map(params![stored], |r| r.get::<_, String>(0))?;
            for row in rows {
                let id = row?;
                if seen.insert(id.clone()) {
                    ids.push(id);
                }
            }
        }
    }
    Ok(ids)
}

#[cfg(test)]
mod export_tests {
    use super::*;

    #[test]
    fn refuses_ephemeral_export_before_opening_the_brain() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("missing");
        for scope in [MemoryScope::Run, MemoryScope::Session] {
            let err = export_memories(&missing, Some(scope), None, false, false).unwrap_err();
            assert_eq!(
                err.to_string(),
                "export_pack refuses run and session mounts"
            );
        }
        assert!(!missing.exists());
    }
}
