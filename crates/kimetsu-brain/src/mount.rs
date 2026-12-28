//! Mount grants and the seven local store operations.
//!
//! Session rows live in the project SQLite file, keyed by level and
//! `session_id`. Cite outcome is a field on the existing citation event:
//! omitted means `noop`. F1 signatures live in [`crate::signed_pack`].
//! This module still opens no sockets and does not dial a bus.

use std::collections::HashSet;
use std::path::Path;

use kimetsu_core::KimetsuResult;
use kimetsu_core::memory::{MemoryKind, MemoryScope, MountLevel, mount_of_stored};

use crate::context::{ContextBundle, ContextRequest};
use crate::packs::{self, ImportSummary, MemoryExport, PackRef, ScrubReport};
use crate::project::{self, BrainSession, ProposeResult};
use crate::signed_pack::{self, PackManifest, TrustStore};

/// Read and write grants for one handle. Write includes read.
#[derive(Debug, Clone, Default)]
pub struct MountGrants {
    read: HashSet<MountLevel>,
    write: HashSet<MountLevel>,
}

impl MountGrants {
    pub fn allow_read(&mut self, level: MountLevel) {
        self.read.insert(level);
    }

    pub fn allow_write(&mut self, level: MountLevel) {
        self.write.insert(level);
        self.read.insert(level);
    }

    pub fn can_read(&self, level: MountLevel) -> bool {
        self.read.contains(&level)
    }

    pub fn can_write(&self, level: MountLevel) -> bool {
        self.write.contains(&level)
    }

    pub fn repo_read_only() -> Self {
        let mut grants = Self::default();
        grants.allow_read(MountLevel::Repo);
        grants
    }

    /// Local stdio MCP: read repo, read user through the read-only opener,
    /// and write repo only while write tools are on.
    pub fn stdio_mcp(write_tools: bool) -> Self {
        let mut grants = Self::default();
        grants.allow_read(MountLevel::Repo);
        grants.allow_read(MountLevel::User);
        if write_tools {
            grants.allow_write(MountLevel::Repo);
        }
        grants
    }

    pub fn reads(&self) -> Vec<MountLevel> {
        let mut levels: Vec<_> = self.read.iter().copied().collect();
        levels.sort_by_key(|level| level.as_str());
        levels
    }
}

fn scope_for(level: MountLevel) -> MemoryScope {
    match level {
        MountLevel::Run => MemoryScope::Run,
        MountLevel::Session => MemoryScope::Session,
        MountLevel::Repo => MemoryScope::Repo,
        MountLevel::Org => MemoryScope::Org,
        MountLevel::User => MemoryScope::GlobalUser,
        MountLevel::Skill => MemoryScope::Skill,
    }
}

/// `context`: read only the mounts this handle opened.
pub fn context(
    start: &Path,
    grants: &MountGrants,
    query: &str,
    budget_tokens: u32,
) -> KimetsuResult<ContextBundle> {
    let session = BrainSession::open_readonly(start)?;
    let request = ContextRequest {
        stage: "localization".to_string(),
        query: query.to_string(),
        budget_tokens,
        min_score: 0.0,
        readable_mounts: Some(grants.reads()),
        ..Default::default()
    };
    session.retrieve_context_with_request(request)
}

/// `record`: write on the named mount. New repo events store `repo`.
pub fn record(
    start: &Path,
    grants: &MountGrants,
    level: MountLevel,
    kind: MemoryKind,
    text: &str,
    confidence: f32,
    session_id: Option<&str>,
) -> KimetsuResult<ProposeResult> {
    if !grants.can_write(level) {
        return Err(format!("mount {level} is not writable").into());
    }
    if level == MountLevel::Session && session_id.unwrap_or("").is_empty() {
        return Err("session record requires session_id".into());
    }
    let scope = scope_for(level);
    if session_id.is_some() {
        if confidence < 0.7 {
            let id = project::propose_memory(start, scope, kind, text, confidence, "mount record")?;
            return Ok(ProposeResult::Proposed(id));
        }
        let id = project::add_memory_for_lane(start, scope, kind, text, None, None, session_id)?;
        return Ok(ProposeResult::Added(id));
    }
    project::propose_or_merge_memory(start, scope, kind, text, confidence, "mount record")
}

/// `cite`: outcome `helped | noop | harmed`. Omitted is `noop`.
pub fn cite(
    start: &Path,
    grants: &MountGrants,
    exposure_id: &str,
    memory_id: &str,
    outcome: Option<&str>,
    note: Option<&str>,
) -> KimetsuResult<()> {
    let (_, _, conn) = project::load_project_readonly(start)?;
    let stored: String = conn
        .query_row(
            "SELECT scope FROM memories WHERE memory_id = ?1",
            [memory_id],
            |row| row.get(0),
        )
        .map_err(|_| -> Box<dyn std::error::Error + Send + Sync> {
            "memory is not readable under this handle".into()
        })?;
    let level = mount_of_stored(&stored).ok_or("memory is not readable under this handle")?;
    if !grants.can_write(level) {
        return Err(format!("cite requires write on {level}").into());
    }
    drop(conn);
    project::record_exposure_citation(start, exposure_id, memory_id, note, outcome)
}

/// `search`: a level filter may only narrow the open read grants.
pub fn search(
    start: &Path,
    grants: &MountGrants,
    query: &str,
    level_filter: Option<MountLevel>,
) -> KimetsuResult<ContextBundle> {
    let mut levels = grants.reads();
    if let Some(level) = level_filter {
        if !grants.can_read(level) {
            return Err(format!("search filter {level} is not readable").into());
        }
        levels = vec![level];
    }
    let session = BrainSession::open_readonly(start)?;
    let request = ContextRequest {
        stage: "localization".to_string(),
        query: query.to_string(),
        budget_tokens: 4000,
        min_score: 0.0,
        readable_mounts: Some(levels),
        ..Default::default()
    };
    session.retrieve_context_with_request(request)
}

/// `supersede`: one predecessor, one successor, one mount, one durable link.
pub fn supersede(
    start: &Path,
    grants: &MountGrants,
    predecessor: &str,
    successor: &str,
) -> KimetsuResult<()> {
    let (_, _, conn) = project::load_project_readonly(start)?;
    let stored: String = conn
        .query_row(
            "SELECT scope FROM memories WHERE memory_id = ?1",
            [predecessor],
            |row| row.get(0),
        )
        .map_err(|_| -> Box<dyn std::error::Error + Send + Sync> {
            "missing predecessor".into()
        })?;
    let level = mount_of_stored(&stored).ok_or("missing predecessor")?;
    if !grants.can_write(level) {
        return Err(format!("supersede requires write on {level}").into());
    }
    drop(conn);
    project::supersede_memory(start, predecessor, successor)
}

/// `export_pack`: v1 gzip-compatible rows. Run and session stay out.
pub fn export_pack(
    start: &Path,
    grants: &MountGrants,
    level: Option<MountLevel>,
) -> KimetsuResult<(Vec<MemoryExport>, ScrubReport)> {
    if let Some(level) = level {
        if !grants.can_read(level) {
            return Err(format!("export requires read on {level}").into());
        }
        if matches!(level, MountLevel::Run | MountLevel::Session) {
            return Err("export_pack refuses run and session mounts".into());
        }
    }
    let scope = level.map(scope_for);
    packs::export_memories(start, scope, None, true, false)
}

/// `import_pack`: v1, no signature. Replace retires only the named mount
/// (repo also retires alias-window `project` rows).
pub fn import_pack(
    start: &Path,
    grants: &MountGrants,
    entries: &[MemoryExport],
    destination: MountLevel,
    replace: bool,
    quarantine: bool,
) -> KimetsuResult<ImportSummary> {
    if !grants.can_write(destination) {
        return Err(format!("import requires write on {destination}").into());
    }
    packs::import_pack(
        start,
        entries,
        Some(scope_for(destination)),
        replace,
        Some(&PackRef {
            name: Some("f0".into()),
            version: Some("1".into()),
            ..PackRef::default()
        }),
        quarantine,
    )
}

/// `export_pack` version 2. Scrub runs before the canonical body is hashed.
/// `--strict` / `strict` aborts when the scrub report is non-empty and does
/// not sign. `run` and `session` are not emitted.
#[allow(clippy::too_many_arguments)]
pub fn export_signed_pack(
    start: &Path,
    grants: &MountGrants,
    level: MountLevel,
    redact: bool,
    redact_tags: bool,
    manifest: &PackManifest,
    strict: bool,
    signer: &signed_pack::PackSigner,
) -> KimetsuResult<(Vec<u8>, ScrubReport)> {
    check_pack_export(grants, level)?;
    let (_, _, conn) = project::load_project(start)?;
    let (contents, scrub) = prepare_signed_pack(&conn, grants, level, redact, redact_tags, strict)?;
    Ok((contents.seal(manifest, signer)?, scrub))
}

#[derive(PartialEq)]
pub struct SignedPackContents {
    level: MountLevel,
    memories: Vec<MemoryExport>,
    links: Vec<signed_pack::SupersedeLink>,
}

impl SignedPackContents {
    pub fn seal(
        &self,
        manifest: &PackManifest,
        signer: &signed_pack::PackSigner,
    ) -> KimetsuResult<Vec<u8>> {
        let scopes = [self.level.as_str().to_string()];
        let json = signer.seal_with_supersedes(manifest, &scopes, &self.memories, &self.links)?;
        Ok(signed_pack::encode_gzip(&json)?)
    }
}

/// Read and scrub the signed pack body independently of signing it.
pub fn prepare_signed_pack(
    conn: &rusqlite::Connection,
    grants: &MountGrants,
    level: MountLevel,
    redact: bool,
    redact_tags: bool,
    strict: bool,
) -> KimetsuResult<(SignedPackContents, ScrubReport)> {
    check_pack_export(grants, level)?;
    let snapshot = conn.unchecked_transaction()?;
    let (memories, mut scrub) = packs::export_memories_with_conn(
        &snapshot,
        Some(scope_for(level)),
        None,
        redact,
        redact_tags,
    )?;
    let (links, link_scrub) =
        crate::federated::collect_links(&snapshot, level, redact, redact_tags)?;
    snapshot.commit()?;
    scrub.total += link_scrub.total;
    for (kind, count) in link_scrub.kinds {
        *scrub.kinds.entry(kind).or_insert(0) += count;
    }
    if strict && !scrub.is_clean() {
        return Err(format!(
            "brain export --strict: {} — fix the source memories or drop --strict",
            scrub.summary()
        )
        .into());
    }
    Ok((
        SignedPackContents {
            level,
            memories,
            links,
        },
        scrub,
    ))
}

fn check_pack_export(grants: &MountGrants, level: MountLevel) -> KimetsuResult<()> {
    if matches!(level, MountLevel::Run | MountLevel::Session) {
        return Err("export_pack refuses run and session mounts".into());
    }
    if !grants.can_read(level) {
        return Err(format!("export requires read on {level}").into());
    }
    Ok(())
}

/// `import_pack` for `kimetsu_pack` 2. Signature and scope checks finish
/// before any SQLite call. An unknown signer is quarantined and does not
/// enter retrieval. `replace` together with that quarantine is a reject.
pub fn import_signed_pack(
    start: &Path,
    grants: &MountGrants,
    bytes: &[u8],
    destination: MountLevel,
    replace: bool,
    quarantine: bool,
    trust: &TrustStore,
) -> KimetsuResult<ImportSummary> {
    import_signed_pack_inner(
        start,
        grants,
        bytes,
        destination,
        replace,
        quarantine,
        trust,
        None,
        None,
    )
}

/// Import a Network delivery and record the authenticated endpoint.
/// A receipt context (`roster_id:local_endpoint:peer_endpoint`) is used only
/// for announced repo packs, so a future pull can reuse the result.
pub fn import_network_pack(
    start: &Path,
    grants: &MountGrants,
    bytes: &[u8],
    destination: MountLevel,
    trust: &TrustStore,
    peer: &str,
    receipt_context: Option<&str>,
) -> KimetsuResult<ImportSummary> {
    import_signed_pack_inner(
        start,
        grants,
        bytes,
        destination,
        false,
        false,
        trust,
        Some(peer),
        receipt_context,
    )
}

#[allow(clippy::too_many_arguments)]
fn import_signed_pack_inner(
    start: &Path,
    grants: &MountGrants,
    bytes: &[u8],
    destination: MountLevel,
    replace: bool,
    quarantine: bool,
    trust: &TrustStore,
    peer: Option<&str>,
    receipt_context: Option<&str>,
) -> KimetsuResult<ImportSummary> {
    let json = signed_pack::decode_pack_bytes(bytes)?;
    let verified = signed_pack::verify_pack_json(&json)?;
    signed_pack::reject_scope_mismatch(&verified, destination)?;
    signed_pack::reject_supersede_links(&verified, destination)?;
    if !grants.can_write(destination) {
        return Err(format!("import requires write on {destination}").into());
    }
    let trusted = trust.trusts(&verified.signer_hex, destination);
    let quarantine = if trusted { quarantine } else { true };
    if replace && quarantine {
        return Err("replace and quarantine cannot be combined".into());
    }
    let scope = scope_for(destination);
    let writer = if !replace
        && (quarantine || scope != MemoryScope::GlobalUser)
        && (!verified.memories.is_empty() || (!quarantine && !verified.supersedes.is_empty()))
    {
        Some(project::PackWriter::open(start)?)
    } else {
        None
    };
    let mut summary = packs::import_pack_with_writer(
        start,
        &verified.memories,
        Some(scope),
        replace,
        Some(&PackRef {
            name: verified.name.clone(),
            version: verified.version.clone(),
            signer: Some(verified.signer_hex.clone()),
            peer: peer.map(str::to_owned),
        }),
        quarantine,
        writer.as_ref(),
    )?;
    // Replace already retires the mount by invalidation. Quarantine must not
    // retire a local row on a signer the operator has not trusted.
    if !replace && !quarantine {
        let applied = crate::federated::apply_links(
            start,
            destination,
            &verified.supersedes,
            Some(&verified.signer_hex),
            peer,
            writer.as_ref(),
        )?;
        summary.superseded += applied.superseded;
        summary.conflicts = applied.conflicts;
    }
    // Supersede links can be no-ops until another pack installs a missing
    // predecessor. Quarantined packs have not entered the destination corpus.
    if let Some(context) = receipt_context
        && destination == MountLevel::Repo
        && let Some(writer) = &writer
        && !quarantine
        && verified.supersedes.is_empty()
    {
        let _ = store_repo_pack_receipt(&writer.conn, context, trust, &verified);
    }
    Ok(summary)
}

fn store_repo_pack_receipt(
    conn: &rusqlite::Connection,
    context: &str,
    trust: &TrustStore,
    verified: &signed_pack::VerifiedPack,
) -> KimetsuResult<()> {
    let records: Vec<_> = verified
        .memories
        .iter()
        .filter_map(|entry| {
            let kind = entry.kind.parse::<MemoryKind>().ok()?;
            let scrubbed = crate::redact::scrub_for_export(&entry.text);
            let redacted = crate::redact::redact_secrets(&scrubbed.text);
            Some((
                kind.to_string(),
                kimetsu_core::memory::normalize_memory_text(&redacted.text),
            ))
        })
        .collect();
    let records = serde_json::to_string(&records)?;
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS network_repo_pack_receipts (
            context TEXT NOT NULL,
            signer TEXT NOT NULL,
            trust TEXT NOT NULL,
            digest TEXT NOT NULL,
            records TEXT NOT NULL,
            entries INTEGER NOT NULL,
            PRIMARY KEY (context, signer)
        )",
    )?;
    let trust = trust.policy_fingerprint();
    crate::projector::with_write_txn(conn, |conn| {
        conn.execute(
            "INSERT OR REPLACE INTO network_repo_pack_receipts
             (context, signer, trust, digest, records, entries) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            rusqlite::params![
                context,
                verified.signer_hex,
                trust,
                verified.digest_hex,
                records,
                verified.memories.len()
            ],
        )?;
        if let Some((_, endpoints)) = context.split_once(':') {
            conn.execute(
                "DELETE FROM network_repo_pack_receipts
                 WHERE signer = ?1 AND context <> ?2 AND instr(context, ':') > 0
                   AND substr(context, instr(context, ':') + 1) = ?3",
                rusqlite::params![verified.signer_hex, context, endpoints],
            )?;
        }
        Ok(())
    })
}

/// Returns the dedup count only while every applicable record is still
/// active in this brain. Missing receipts, schema changes, and read errors
/// are cache misses.
pub fn network_repo_pack_receipt(
    start: &Path,
    context: &str,
    trust: &TrustStore,
    signer: &str,
    digest: &str,
) -> Option<usize> {
    if !trust.trusts(signer, MountLevel::Repo) {
        return None;
    }
    let (_, _, conn) = project::load_project_readonly(start).ok()?;
    let scopes = kimetsu_core::memory::mount_stored_scopes(MountLevel::Repo);
    let scopes = serde_json::to_string(scopes).ok()?;
    conn.query_row(
        "SELECT entries FROM network_repo_pack_receipts AS receipt
         WHERE context = ?1 AND signer = ?2 AND trust = ?3 AND digest = ?4
           AND NOT EXISTS (
             SELECT 1 FROM json_each(receipt.records) AS record
             WHERE NOT EXISTS (
               SELECT 1 FROM memories INDEXED BY idx_memories_scope_kind_norm
               WHERE scope IN (SELECT value FROM json_each(?5))
                 AND kind = json_extract(record.value, '$[0]')
                 AND normalized_text = json_extract(record.value, '$[1]')
                 AND invalidated_at IS NULL AND superseded_by IS NULL
             )
           )",
        rusqlite::params![context, signer, trust.policy_fingerprint(), digest, scopes],
        |row| row.get(0),
    )
    .ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::consolidate::{ConsolidateRow, find_merge_clusters};
    use crate::digest::{self, build_or_load_digest};
    use crate::episode::render_resume_context_scoped;
    use crate::projector;
    use crate::sync::is_sync_allowed;
    use crate::user_brain::{self, test_env_lock};
    use kimetsu_core::paths::git_init_boundary;
    use std::path::PathBuf;

    fn temp_project(name: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!(
            "kimetsu-f0-{name}-{}-{}",
            std::process::id(),
            ulid::Ulid::new()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        root
    }

    fn operator_repo() -> MountGrants {
        let mut grants = MountGrants::default();
        grants.allow_write(MountLevel::Repo);
        grants.allow_write(MountLevel::Session);
        grants.allow_write(MountLevel::User);
        grants
    }

    fn row(scope: &str, text: &str) -> ConsolidateRow {
        ConsolidateRow {
            memory_id: format!("{scope}-{text}"),
            scope: scope.to_string(),
            kind: "fact".into(),
            text: text.to_string(),
            use_count: 1,
            usefulness_score: 0.5,
            last_useful_at: None,
            created_at: "2026-01-01T00:00:00Z".into(),
            embedding: vec![1.0, 0.0, 0.0],
            model_id: "test".into(),
        }
    }

    #[test]
    fn merge_refuses_cross_mount_and_alias_collapse() {
        let repo = row("repo", "same claim");
        let user = row("user", "same claim");
        assert!(
            find_merge_clusters(&[repo.clone(), user], 0.92).is_empty(),
            "repo and user must both remain"
        );
        let project = row("project", "same claim");
        assert!(
            find_merge_clusters(&[repo, project], 0.92).is_empty(),
            "alias window must not collapse project into repo"
        );
    }

    #[test]
    fn replace_retires_repo_alias_and_leaves_user() {
        user_brain::with_user_brain_disabled(|| {
            let root = temp_project("replace");
            project::init_project(&root, false).unwrap();
            let repo = project::add_memory(&root, MemoryScope::Repo, MemoryKind::Fact, "repo fact")
                .unwrap();
            let project_row = project::add_memory(
                &root,
                MemoryScope::Project,
                MemoryKind::Fact,
                "legacy project",
            )
            .unwrap();
            // Direct event keeps the stored string `project` (alias window).
            // add_memory(Project) now stores `repo`, so plant the legacy row.
            let legacy = "legacy-project-row";
            {
                let (_, _, conn) = project::load_project(&root).unwrap();
                projector::apply_events(
                    &conn,
                    &[kimetsu_core::event::Event::new(
                        kimetsu_core::ids::RunId::new(),
                        "memory.accepted",
                        serde_json::json!({
                            "memory_id": legacy,
                            "text": "stored project row",
                            "scope": "project",
                            "kind": "fact"
                        }),
                    )],
                )
                .unwrap();
                projector::apply_events(
                    &conn,
                    &[kimetsu_core::event::Event::new(
                        kimetsu_core::ids::RunId::new(),
                        "memory.accepted",
                        serde_json::json!({
                            "memory_id": "user-row",
                            "text": "USER_ROW_STAYS",
                            "scope": "global_user",
                            "kind": "fact"
                        }),
                    )],
                )
                .unwrap();
            }
            let entries = vec![MemoryExport {
                text: "incoming repo pack".into(),
                scope: "repo".into(),
                kind: "fact".into(),
                confidence: 0.9,
                created_at: None,
            }];
            import_pack(
                &root,
                &operator_repo(),
                &entries,
                MountLevel::Repo,
                true,
                false,
            )
            .unwrap();
            let (_, _, conn) = project::load_project_readonly(&root).unwrap();
            let active = |id: &str| -> bool {
                conn.query_row(
                    "SELECT invalidated_at IS NULL AND superseded_by IS NULL FROM memories WHERE memory_id=?1",
                    [id],
                    |row| row.get(0),
                )
                .unwrap()
            };
            assert!(!active(&repo), "repo row should be retired");
            assert!(
                !active(legacy),
                "alias-window project row should be retired"
            );
            assert!(active("user-row"), "user row must stay active");
            let _ = project_row;
            std::fs::remove_dir_all(&root).ok();
        });
    }

    #[test]
    fn replay_preserves_session_level() {
        user_brain::with_user_brain_disabled(|| {
            let root = temp_project("replay");
            project::init_project(&root, false).unwrap();
            let session = record(
                &root,
                &operator_repo(),
                MountLevel::Session,
                MemoryKind::Fact,
                "session task title",
                0.9,
                Some("task-a"),
            )
            .unwrap();
            let session_id = match session {
                ProposeResult::Added(id) | ProposeResult::Duplicate(id) => id,
                other => panic!("expected an accepted session row, got {other:?}"),
            };
            let run = project::add_memory(
                &root,
                MemoryScope::Run,
                MemoryKind::Fact,
                "run telemetry row",
            )
            .unwrap();
            {
                let (_, _, conn) = project::load_project(&root).unwrap();
                projector::rebuild_in_place(&conn).unwrap();
            }
            let (_, _, conn) = project::load_project_readonly(&root).unwrap();
            let scope_of = |id: &str| -> String {
                conn.query_row(
                    "SELECT scope FROM memories WHERE memory_id=?1",
                    [id],
                    |row| row.get(0),
                )
                .unwrap()
            };
            assert_eq!(scope_of(&session_id), "session");
            assert_ne!(scope_of(&run), "session");
            let level_on_event: String = conn
                .query_row(
                    "SELECT json_extract(payload_json, '$.scope') FROM events
                     WHERE kind='memory.accepted' AND json_extract(payload_json, '$.memory_id')=?1",
                    [&session_id],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(level_on_event, "session");
            std::fs::remove_dir_all(&root).ok();
        });
    }

    #[test]
    fn warm_start_keeps_session_off_the_repo_digest() {
        let root = temp_project("warm");
        git_init_boundary(&root);
        let user_dir = root.join("user-brain");
        std::fs::create_dir_all(&user_dir).unwrap();
        let _guard = test_env_lock()
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        let prev_dir = std::env::var("KIMETSU_USER_BRAIN_DIR").ok();
        let prev_enabled = std::env::var("KIMETSU_USER_BRAIN").ok();
        unsafe {
            std::env::set_var("KIMETSU_USER_BRAIN_DIR", &user_dir);
            std::env::remove_var("KIMETSU_USER_BRAIN");
        }
        project::init_project(&root, false).unwrap();
        project::add_memory(
            &root,
            MemoryScope::Repo,
            MemoryKind::Fact,
            "REPO_FACT_ZEBRA port is 4001",
        )
        .unwrap();
        record(
            &root,
            &operator_repo(),
            MountLevel::Session,
            MemoryKind::Fact,
            "SESSION_TITLE_ORCHID",
            0.9,
            Some("lane-1"),
        )
        .unwrap();
        let user = user_brain::open_user_brain().unwrap().unwrap();
        user_brain::add_user_memory(&user, MemoryKind::Preference, "USER_PREF_QUOKKA", 1.0)
            .unwrap();
        let before: i64 = user
            .query_row("SELECT COUNT(*) FROM events", [], |row| row.get(0))
            .unwrap();
        drop(user);
        let digest = build_or_load_digest(&root, true).unwrap_or_default();
        let resume = render_resume_context_scoped(&root, "lane-1").unwrap_or_default();
        let profile = digest::user_profile_block(&root).unwrap_or_default();
        let user = user_brain::open_user_brain().unwrap().unwrap();
        let after: i64 = user
            .query_row("SELECT COUNT(*) FROM events", [], |row| row.get(0))
            .unwrap();
        assert!(digest.contains("REPO_FACT_ZEBRA"), "{digest}");
        assert!(!digest.contains("SESSION_TITLE_ORCHID"), "{digest}");
        assert!(!digest.contains("USER_PREF_QUOKKA"), "{digest}");
        assert!(resume.contains("SESSION_TITLE_ORCHID"), "{resume}");
        assert!(!resume.contains("REPO_FACT_ZEBRA"), "{resume}");
        assert!(profile.contains("USER_PREF_QUOKKA"), "{profile}");
        assert_eq!(before, after, "warm-start user opener must not write");
        drop(user);
        unsafe {
            match prev_dir {
                Some(value) => std::env::set_var("KIMETSU_USER_BRAIN_DIR", value),
                None => std::env::remove_var("KIMETSU_USER_BRAIN_DIR"),
            }
            match prev_enabled {
                Some(value) => std::env::set_var("KIMETSU_USER_BRAIN", value),
                None => std::env::remove_var("KIMETSU_USER_BRAIN"),
            }
        }
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn cite_helped_raises_usefulness_without_changing_level() {
        user_brain::with_user_brain_disabled(|| {
            let root = temp_project("cite");
            project::init_project(&root, false).unwrap();
            let id = project::add_memory(
                &root,
                MemoryScope::Repo,
                MemoryKind::Fact,
                "cite target fact",
            )
            .unwrap();
            let (before, revision): (f64, String) = {
                let (_, _, conn) = project::load_project_readonly(&root).unwrap();
                let score = conn
                    .query_row(
                        "SELECT usefulness_score FROM memories WHERE memory_id=?1",
                        [&id],
                        |row| row.get(0),
                    )
                    .unwrap();
                let revision = projector::claim_revision_at(&conn, &id, None).unwrap();
                (score, revision)
            };
            let exposure = kimetsu_core::event::Event::new(
                kimetsu_core::ids::RunId::new(),
                "context.injected",
                serde_json::json!({
                    "memory_ids": [id],
                    "memory_revisions": { id.clone(): revision.clone() }
                }),
            );
            project::record_context_exposure(&root, &exposure).unwrap();
            cite(
                &root,
                &operator_repo(),
                &exposure.event_id.to_string(),
                &id,
                None,
                None,
            )
            .unwrap();
            let (noop_score, noop_scope): (f64, String) = {
                let (_, _, conn) = project::load_project_readonly(&root).unwrap();
                conn.query_row(
                    "SELECT usefulness_score, scope FROM memories WHERE memory_id=?1",
                    [&id],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .unwrap()
            };
            assert!(
                (noop_score - before).abs() < 1e-9,
                "omitted outcome is noop"
            );
            assert_eq!(noop_scope, "repo");
            let err = cite(
                &root,
                &operator_repo(),
                &exposure.event_id.to_string(),
                &id,
                Some("helped"),
                None,
            )
            .unwrap_err()
            .to_string();
            assert!(err.contains("conflict"), "{err}");
            cite(
                &root,
                &operator_repo(),
                &exposure.event_id.to_string(),
                &id,
                Some("noop"),
                None,
            )
            .unwrap();
            let exposure_helped = kimetsu_core::event::Event::new(
                kimetsu_core::ids::RunId::new(),
                "context.injected",
                serde_json::json!({
                    "memory_ids": [id],
                    "memory_revisions": { id.clone(): revision.clone() }
                }),
            );
            project::record_context_exposure(&root, &exposure_helped).unwrap();
            cite(
                &root,
                &operator_repo(),
                &exposure_helped.event_id.to_string(),
                &id,
                Some("helped"),
                None,
            )
            .unwrap();
            let (score, scope): (f64, String) = {
                let (_, _, conn) = project::load_project_readonly(&root).unwrap();
                conn.query_row(
                    "SELECT usefulness_score, scope FROM memories WHERE memory_id=?1",
                    [&id],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .unwrap()
            };
            assert!(
                score > before,
                "helped may raise usefulness: {before} -> {score}"
            );
            assert_eq!(scope, "repo");
            std::fs::remove_dir_all(&root).ok();
        });
    }

    #[test]
    fn edit_correction_survives_rebuild_and_keeps_level() {
        user_brain::with_user_brain_disabled(|| {
            let root = temp_project("edit");
            project::init_project(&root, false).unwrap();
            let id = project::add_memory(
                &root,
                MemoryScope::Repo,
                MemoryKind::Fact,
                "original claim text",
            )
            .unwrap();
            project::edit_memory(&root, &id, Some("corrected claim text"), None).unwrap();
            {
                let (_, _, conn) = project::load_project(&root).unwrap();
                projector::rebuild_in_place(&conn).unwrap();
            }
            let (_, _, conn) = project::load_project_readonly(&root).unwrap();
            let (text, scope): (String, String) = conn
                .query_row(
                    "SELECT text, scope FROM memories WHERE memory_id=?1",
                    [&id],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .unwrap();
            assert_eq!(text, "corrected claim text");
            assert_eq!(scope, "repo");
            let corrections: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM events WHERE kind='memory.corrected'",
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(corrections, 1);
            std::fs::remove_dir_all(&root).ok();
        });
    }

    #[test]
    fn supersede_links_one_memory_and_refuses_cross_mount() {
        user_brain::with_user_brain_disabled(|| {
            let root = temp_project("supersede");
            project::init_project(&root, false).unwrap();
            let old = project::add_memory(&root, MemoryScope::Repo, MemoryKind::Fact, "old rule")
                .unwrap();
            let new = project::add_memory(&root, MemoryScope::Repo, MemoryKind::Fact, "new rule")
                .unwrap();
            {
                let (_, _, conn) = project::load_project(&root).unwrap();
                projector::apply_events(
                    &conn,
                    &[kimetsu_core::event::Event::new(
                        kimetsu_core::ids::RunId::new(),
                        "memory.accepted",
                        serde_json::json!({
                            "memory_id": "user-keep",
                            "text": "user rule",
                            "scope": "global_user",
                            "kind": "fact"
                        }),
                    )],
                )
                .unwrap();
            }
            supersede(&root, &operator_repo(), &old, &new).unwrap();
            supersede(&root, &operator_repo(), &old, &new).unwrap();
            let err = supersede(&root, &operator_repo(), &new, "user-keep")
                .unwrap_err()
                .to_string();
            assert!(err.contains("one mount"), "{err}");
            let (_, _, conn) = project::load_project_readonly(&root).unwrap();
            let successor: String = conn
                .query_row(
                    "SELECT superseded_by FROM memories WHERE memory_id=?1",
                    [&old],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(successor, new);
            let events: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM events WHERE kind='memory.superseded'",
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(
                events, 1,
                "repeating the pair must not chain a second successor"
            );
            std::fs::remove_dir_all(&root).ok();
        });
    }

    #[test]
    fn sync_still_refuses_run_and_telemetry() {
        assert!(is_sync_allowed("memory.accepted"));
        assert!(is_sync_allowed("memory.cited"));
        assert!(is_sync_allowed("memory.superseded"));
        assert!(!is_sync_allowed("run.started"));
        assert!(!is_sync_allowed("run.finished"));
        assert!(!is_sync_allowed("context.injected"));
        assert!(!is_sync_allowed("work.episode"));
        assert!(!is_sync_allowed("digest_served"));
    }

    #[test]
    fn new_project_input_stores_repo_and_dedups_against_legacy_project() {
        user_brain::with_user_brain_disabled(|| {
            let root = temp_project("alias");
            project::init_project(&root, false).unwrap();
            {
                let (_, _, conn) = project::load_project(&root).unwrap();
                projector::apply_events(
                    &conn,
                    &[kimetsu_core::event::Event::new(
                        kimetsu_core::ids::RunId::new(),
                        "memory.accepted",
                        serde_json::json!({
                            "memory_id": "legacy",
                            "text": "Same normalized claim",
                            "normalized_text": "same normalized claim",
                            "scope": "project",
                            "kind": "fact"
                        }),
                    )],
                )
                .unwrap();
            }
            let id = project::add_memory(
                &root,
                MemoryScope::Project,
                MemoryKind::Fact,
                "Same normalized claim",
            )
            .unwrap();
            assert_eq!(id, "legacy");
            {
                let (_, _, conn) = project::load_project_readonly(&root).unwrap();
                let scope: String = conn
                    .query_row(
                        "SELECT scope FROM memories WHERE memory_id='legacy'",
                        [],
                        |row| row.get(0),
                    )
                    .unwrap();
                assert_eq!(scope, "project", "dedup must not rewrite the stored string");
            }
            let fresh = project::add_memory(
                &root,
                MemoryScope::Project,
                MemoryKind::Fact,
                "A brand new repo fact",
            )
            .unwrap();
            let (_, _, conn) = project::load_project_readonly(&root).unwrap();
            let stored: String = conn
                .query_row(
                    "SELECT scope FROM memories WHERE memory_id=?1",
                    [&fresh],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(stored, "repo");
            std::fs::remove_dir_all(&root).ok();
        });
    }

    #[test]
    fn wal_reader_misses_uncommitted_supersede_and_context_does_not_wait() {
        user_brain::with_user_brain_disabled(|| {
            let root = temp_project("wal");
            project::init_project(&root, false).unwrap();
            let id = project::add_memory(
                &root,
                MemoryScope::Repo,
                MemoryKind::Fact,
                "committed wal lesson",
            )
            .unwrap();
            let (_, _, writer) = project::load_project(&root).unwrap();
            let mode: String = writer
                .query_row("PRAGMA journal_mode", [], |row| row.get(0))
                .unwrap();
            assert_eq!(mode.to_ascii_lowercase(), "wal", "cite and record use WAL");
            writer.execute_batch("BEGIN IMMEDIATE").unwrap();
            writer
                .execute(
                    "UPDATE memories SET superseded_by = 'half-applied' WHERE memory_id = ?1",
                    [&id],
                )
                .unwrap();
            let started = std::time::Instant::now();
            let (_, _, reader) = project::load_project_readonly(&root).unwrap();
            let seen: Option<String> = reader
                .query_row(
                    "SELECT superseded_by FROM memories WHERE memory_id = ?1",
                    [&id],
                    |row| row.get(0),
                )
                .unwrap();
            let mut grants = MountGrants::default();
            grants.allow_read(MountLevel::Repo);
            context(&root, &grants, "committed wal lesson", 400).unwrap();
            assert!(
                started.elapsed() < std::time::Duration::from_secs(2),
                "a reader waited on the open cite/record transaction"
            );
            assert!(
                seen.is_none(),
                "reader observed a half-applied supersede: {seen:?}"
            );
            writer.execute_batch("ROLLBACK").unwrap();
            drop(writer);
            drop(reader);

            let successor = project::add_memory(
                &root,
                MemoryScope::Repo,
                MemoryKind::Fact,
                "successor wal lesson",
            )
            .unwrap();
            grants.allow_write(MountLevel::Repo);
            supersede(&root, &grants, &id, &successor).unwrap();
            let (_, _, conn) = project::load_project_readonly(&root).unwrap();
            let stamp: String = conn
                .query_row(
                    "SELECT superseded_by FROM memories WHERE memory_id = ?1",
                    [&id],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(stamp, successor);
            let fts: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM memories_fts WHERE memory_id = ?1",
                    [&id],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(fts, 0, "supersede must drop FTS in the same transaction");
            std::fs::remove_dir_all(&root).ok();
        });
    }

    fn pack_manifest() -> PackManifest {
        PackManifest {
            name: Some("f5".into()),
            version: Some("1".into()),
            description: Some("federated supersede".into()),
            exported_at: Some("2026-01-01T00:00:00Z".into()),
        }
    }

    fn successor_of(root: &std::path::Path, predecessor: &str) -> Option<String> {
        let (_, _, conn) = project::load_project_readonly(root).unwrap();
        conn.query_row(
            "SELECT succ.text
             FROM memories pred
             JOIN memories succ ON succ.memory_id = pred.superseded_by
             WHERE pred.text = ?1 AND pred.invalidated_at IS NULL",
            [predecessor],
            |row| row.get(0),
        )
        .unwrap()
    }

    fn superseded_events(root: &std::path::Path) -> i64 {
        let (_, _, conn) = project::load_project_readonly(root).unwrap();
        conn.query_row(
            "SELECT COUNT(*) FROM events WHERE kind = 'memory.superseded'",
            [],
            |row| row.get(0),
        )
        .unwrap()
    }

    /// Two peers retire the same text to different successors. Signed packs
    /// carry the links (not memory ids). Import keeps both events, replay
    /// picks the later HLC, and one `sync_conflicts` row records the disagreement.
    #[test]
    fn federated_supersede_converges_on_the_later_hlc_and_records_one_conflict() {
        user_brain::with_user_brain_disabled(|| {
            let predecessor = "F5_PREDECESSOR alpha rule";
            let earlier = "F5_SUCCESSOR earlier";
            let later = "F5_SUCCESSOR later";
            let left = temp_project("f5-left");
            let right = temp_project("f5-right");
            project::init_project(&left, false).unwrap();
            project::init_project(&right, false).unwrap();
            let grants = operator_repo();
            let signer = signed_pack::PackSigner::generate().unwrap();
            let mut trust = TrustStore::empty();
            trust
                .allow(&signer.public_key_hex(), &[MountLevel::Repo])
                .unwrap();

            let seed = |root: &std::path::Path, successor: &str| {
                let pred =
                    project::add_memory(root, MemoryScope::Repo, MemoryKind::Fact, predecessor)
                        .unwrap();
                let succ =
                    project::add_memory(root, MemoryScope::Repo, MemoryKind::Fact, successor)
                        .unwrap();
                supersede(root, &grants, &pred, &succ).unwrap();
            };
            seed(&left, earlier);
            seed(&right, later);

            let export = |root: &std::path::Path| {
                export_signed_pack(
                    root,
                    &grants,
                    MountLevel::Repo,
                    true,
                    false,
                    &pack_manifest(),
                    false,
                    &signer,
                )
                .unwrap()
                .0
            };
            let import = |root: &std::path::Path, bytes: &[u8]| {
                import_signed_pack(root, &grants, bytes, MountLevel::Repo, false, false, &trust)
                    .unwrap()
            };

            let left_pack = export(&left);
            let right_pack = export(&right);
            let verified =
                signed_pack::verify_pack_json(&signed_pack::decode_pack_bytes(&left_pack).unwrap())
                    .unwrap();
            assert!(
                verified
                    .supersedes
                    .iter()
                    .any(|link| link.predecessor.contains("alpha rule")
                        && link.successor.contains("earlier")),
                "the signed pack must name the predecessor text and its successor"
            );
            assert!(
                !verified
                    .memories
                    .iter()
                    .any(|row| row.text.contains("alpha rule")),
                "superseded rows stay out of the memories array"
            );

            let into_right = import(&right, &left_pack);
            let into_left = import_network_pack(
                &left,
                &grants,
                &right_pack,
                MountLevel::Repo,
                &trust,
                "right-peer",
                None,
            )
            .unwrap();
            assert_eq!(into_right.conflicts, 1, "{into_right:?}");
            assert_eq!(into_left.conflicts, 1, "{into_left:?}");
            assert_eq!(successor_of(&left, predecessor).as_deref(), Some(later));
            assert_eq!(successor_of(&right, predecessor).as_deref(), Some(later));
            for root in [&left, &right] {
                let (_, _, conn) = project::load_project_readonly(root).unwrap();
                assert_eq!(crate::sync::sync_conflict_count(&conn).unwrap(), 1);
                assert_eq!(superseded_events(root), 2);
            }
            let signer_hex = signer.public_key_hex();
            let inspect = |root: &Path, remote: &str, peer: Option<&str>| {
                let (_, _, conn) = project::load_project_readonly(root).unwrap();
                let conflicts = crate::sync::list_sync_conflicts(&conn, 50).unwrap();
                assert_eq!(conflicts.len(), 1);
                assert!(
                    crate::sync::list_sync_conflicts(&conn, 0)
                        .unwrap()
                        .is_empty()
                );
                let conflict = &conflicts[0];
                assert_eq!(conflict.predecessor_text, predecessor);
                assert_eq!(conflict.replacements.len(), 2);
                for replacement in &conflict.replacements {
                    let text = replacement.text.as_deref().unwrap();
                    assert_eq!(replacement.won, text == later);
                    assert_eq!(
                        conflict.winner_id.as_deref() == Some(replacement.memory_id.as_str()),
                        replacement.won
                    );
                    assert!(replacement.hlc.is_some());
                    if text == remote {
                        assert_eq!(replacement.origin, "peer");
                        assert_eq!(replacement.signer.as_deref(), Some(signer_hex.as_str()));
                        assert_eq!(replacement.peer.as_deref(), peer);
                        let provenance: String = conn
                            .query_row(
                                "SELECT provenance_snapshot_json FROM memories WHERE memory_id = ?1",
                                [&replacement.memory_id],
                                |row| row.get(0),
                            )
                            .unwrap();
                        let provenance: serde_json::Value =
                            serde_json::from_str(&provenance).unwrap();
                        assert_eq!(provenance["signer"], signer_hex);
                        assert_eq!(provenance["peer"].as_str(), peer);
                    } else {
                        assert_eq!(replacement.origin, "local");
                        assert!(replacement.signer.is_none());
                        assert!(replacement.peer.is_none());
                    }
                }
                serde_json::to_value(conflicts).unwrap()
            };
            let before = inspect(&left, later, Some("right-peer"));
            inspect(&right, earlier, None);

            let again = import(&left, &right_pack);
            assert_eq!(
                again.conflicts, 0,
                "the same pair must not chain another event"
            );
            assert_eq!(superseded_events(&left), 2);
            {
                let (_, _, conn) = project::load_project(&left).unwrap();
                projector::rebuild_in_place(&conn).unwrap();
            }
            assert_eq!(successor_of(&left, predecessor).as_deref(), Some(later));
            let (_, _, conn) = project::load_project_readonly(&left).unwrap();
            assert_eq!(
                crate::sync::sync_conflict_count(&conn).unwrap(),
                1,
                "rebuild must keep the conflict row"
            );
            assert_eq!(inspect(&left, later, Some("right-peer")), before);

            std::fs::remove_dir_all(&left).ok();
            std::fs::remove_dir_all(&right).ok();
        });
    }

    #[test]
    fn concurrent_signed_pack_imports_count_overlapping_records_once() {
        let root = tempfile::tempdir().unwrap();
        git_init_boundary(root.path());
        project::init_project_at_root(root.path(), true).unwrap();
        let grants = operator_repo();
        let level = MountLevel::Repo;
        let signer = signed_pack::PackSigner::generate().unwrap();
        let mut trust = TrustStore::empty();
        trust.allow(&signer.public_key_hex(), &[level]).unwrap();
        let barrier = std::sync::Barrier::new(2);
        let summaries = std::thread::scope(|scope| {
            let import = |name| {
                let entries: Vec<_> = (0..131)
                    .map(|i| MemoryExport {
                        text: if i == 0 {
                            "Both packs share this fact".into()
                        } else {
                            format!("{name} station {i} has an active beacon")
                        },
                        scope: "repo".into(),
                        kind: "fact".into(),
                        confidence: 0.9,
                        created_at: None,
                    })
                    .collect();
                let json = signer
                    .seal_json(&pack_manifest(), &["repo".into()], &entries)
                    .unwrap();
                barrier.wait();
                import_signed_pack(
                    root.path(),
                    &grants,
                    json.as_bytes(),
                    level,
                    false,
                    false,
                    &trust,
                )
                .unwrap()
            };
            let left = scope.spawn(move || import("North"));
            let right = scope.spawn(move || import("South"));
            [left.join().unwrap(), right.join().unwrap()]
        });
        for summary in &summaries {
            assert_eq!(summary.imported + summary.deduped, 131);
            assert_eq!((summary.quarantined, summary.superseded), (0, 0));
        }
        assert_eq!(summaries.iter().map(|s| s.imported).sum::<usize>(), 261);
        assert_eq!(summaries.iter().map(|s| s.deduped).sum::<usize>(), 1);
        let (_, _, conn) = project::load_project_readonly(root.path()).unwrap();
        let count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM memories WHERE scope = 'repo' AND invalidated_at IS NULL",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(count, 261);
    }

    #[test]
    fn pack_import_reports_write_failure_and_still_attempts_later_entries() {
        let root = tempfile::tempdir().unwrap();
        git_init_boundary(root.path());
        project::init_project_at_root(root.path(), true).unwrap();
        let (_, _, conn) = project::load_project(root.path()).unwrap();
        conn.execute_batch(
            "CREATE TRIGGER reject_fixture_memory BEFORE INSERT ON memories
            WHEN NEW.text = 'Rejected row' BEGIN SELECT RAISE(ABORT, 'fixture write failed'); END;",
        )
        .unwrap();
        let entries = ["Rejected row", "Later row"].map(|text| MemoryExport {
            text: text.into(),
            scope: "repo".into(),
            kind: "fact".into(),
            confidence: 0.9,
            created_at: None,
        });
        let err =
            packs::import_memories(root.path(), &entries, Some(MemoryScope::Repo)).unwrap_err();
        assert!(err.to_string().contains("fixture write failed"), "{err}");
        let text: String = conn
            .query_row("SELECT text FROM memories", [], |row| row.get(0))
            .unwrap();
        assert_eq!(text, "Later row");
    }

    #[test]
    fn mixed_signed_pack_preserves_import_counts() {
        let root = tempfile::tempdir().unwrap();
        git_init_boundary(root.path());
        project::init_project_at_root(root.path(), true).unwrap();
        let grants = operator_repo();
        let level = MountLevel::Repo;
        let fact = |text: &str| MemoryExport {
            text: text.into(),
            scope: "repo".into(),
            kind: "fact".into(),
            confidence: 0.9,
            created_at: None,
        };
        let signer = signed_pack::PackSigner::generate().unwrap();
        let mut trust = TrustStore::empty();
        trust.allow(&signer.public_key_hex(), &[level]).unwrap();
        let predecessor = "Use the old parking lot";
        let successor = "Use the north parking lot";
        project::add_memory(
            root.path(),
            MemoryScope::Repo,
            MemoryKind::Fact,
            predecessor,
        )
        .unwrap();
        let link = signed_pack::SupersedeLink {
            predecessor: predecessor.into(),
            predecessor_kind: "fact".into(),
            successor: successor.into(),
            successor_kind: "fact".into(),
            mount: "repo".into(),
            hlc: kimetsu_core::clock::now().to_canonical(),
        };
        let parking = [fact(predecessor), fact(successor), fact(successor)];
        let json = signer
            .seal_with_supersedes(
                &pack_manifest(),
                &["repo".into()],
                &parking,
                std::slice::from_ref(&link),
            )
            .unwrap();
        let trusted = import_signed_pack(
            root.path(),
            &grants,
            json.as_bytes(),
            level,
            false,
            false,
            &trust,
        )
        .unwrap();
        assert_eq!(
            (
                trusted.imported,
                trusted.deduped,
                trusted.quarantined,
                trusted.superseded,
                trusted.conflicts
            ),
            (1, 2, 0, 1, 0)
        );

        let unknown = signed_pack::PackSigner::generate().unwrap();
        let elsewhere = [
            fact(successor),
            fact("Use the east parking lot"),
            fact("Use the east parking lot"),
        ];
        let json = unknown
            .seal_with_supersedes(&pack_manifest(), &["repo".into()], &elsewhere, &[link])
            .unwrap();
        let untrusted = import_signed_pack(
            root.path(),
            &grants,
            json.as_bytes(),
            level,
            false,
            false,
            &trust,
        )
        .unwrap();
        assert_eq!(
            (
                untrusted.imported,
                untrusted.deduped,
                untrusted.quarantined,
                untrusted.superseded,
                untrusted.conflicts
            ),
            (0, 2, 1, 0, 0)
        );
        assert_eq!(superseded_events(root.path()), 1);
    }

    #[test]
    fn untrusted_signer_does_not_move_a_local_supersede() {
        user_brain::with_user_brain_disabled(|| {
            let predecessor = "F5_UNTRUSTED predecessor";
            let local = "F5_UNTRUSTED local successor";
            let remote = "F5_UNTRUSTED remote successor";
            let root = temp_project("f5-untrusted");
            project::init_project(&root, false).unwrap();
            let grants = operator_repo();
            let pred = project::add_memory(&root, MemoryScope::Repo, MemoryKind::Fact, predecessor)
                .unwrap();
            let succ =
                project::add_memory(&root, MemoryScope::Repo, MemoryKind::Fact, local).unwrap();
            supersede(&root, &grants, &pred, &succ).unwrap();

            let other = temp_project("f5-untrusted-src");
            project::init_project(&other, false).unwrap();
            let other_pred =
                project::add_memory(&other, MemoryScope::Repo, MemoryKind::Fact, predecessor)
                    .unwrap();
            let other_succ =
                project::add_memory(&other, MemoryScope::Repo, MemoryKind::Fact, remote).unwrap();
            supersede(&other, &grants, &other_pred, &other_succ).unwrap();
            let signer = signed_pack::PackSigner::generate().unwrap();
            let bytes = export_signed_pack(
                &other,
                &grants,
                MountLevel::Repo,
                true,
                false,
                &pack_manifest(),
                false,
                &signer,
            )
            .unwrap()
            .0;
            let before = superseded_events(&root);
            let summary = import_signed_pack(
                &root,
                &grants,
                &bytes,
                MountLevel::Repo,
                false,
                false,
                &TrustStore::empty(),
            )
            .unwrap();
            assert_eq!(summary.quarantined, 1, "{summary:?}");
            assert_eq!(summary.conflicts, 0);
            assert_eq!(successor_of(&root, predecessor).as_deref(), Some(local));
            assert_eq!(superseded_events(&root), before);
            let (_, _, conn) = project::load_project_readonly(&root).unwrap();
            assert_eq!(crate::sync::sync_conflict_count(&conn).unwrap(), 0);
            std::fs::remove_dir_all(&root).ok();
            std::fs::remove_dir_all(&other).ok();
        });
    }

    #[test]
    fn supersede_link_outside_the_destination_writes_no_sql() {
        user_brain::with_user_brain_disabled(|| {
            let root = temp_project("f5-scope");
            project::init_project(&root, false).unwrap();
            project::add_memory(
                &root,
                MemoryScope::Repo,
                MemoryKind::Fact,
                "F5_SCOPE sentinel",
            )
            .unwrap();
            let before = superseded_events(&root);
            let signer = signed_pack::PackSigner::generate().unwrap();
            let memory = MemoryExport {
                text: "F5_SCOPE successor".into(),
                scope: "repo".into(),
                kind: "fact".into(),
                confidence: 0.9,
                created_at: Some("2026-01-01T00:00:00Z".into()),
            };
            let link = signed_pack::SupersedeLink {
                predecessor: "F5_SCOPE sentinel".into(),
                predecessor_kind: "fact".into(),
                successor: memory.text.clone(),
                successor_kind: "fact".into(),
                mount: "user".into(),
                hlc: "1793992723501.0000000000.local".into(),
            };
            let json = signer
                .seal_with_supersedes(&pack_manifest(), &["repo".into()], &[memory], &[link])
                .unwrap();
            let bytes = signed_pack::encode_gzip(&json).unwrap();
            let err = import_signed_pack(
                &root,
                &operator_repo(),
                &bytes,
                MountLevel::Repo,
                false,
                false,
                &TrustStore::empty(),
            )
            .unwrap_err()
            .to_string();
            assert!(err.contains("scope mismatch"), "{err}");
            assert_eq!(superseded_events(&root), before);
            let (_, _, conn) = project::load_project_readonly(&root).unwrap();
            let memories: i64 = conn
                .query_row("SELECT COUNT(*) FROM memories", [], |row| row.get(0))
                .unwrap();
            assert_eq!(memories, 1, "a bad supersede link must not import the pack");
            std::fs::remove_dir_all(&root).ok();
        });
    }
}
