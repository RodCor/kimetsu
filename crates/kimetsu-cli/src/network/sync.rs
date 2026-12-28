use std::collections::BTreeMap;
use std::fs::OpenOptions;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use kimetsu_core::paths::ProjectPaths;
use serde::{Deserialize, Serialize};
use tokio::time::Instant;

use super::{
    BusEndpoint, EndpointAddr, MountGrants, MountLevel, PeerResult, PeerStatus, PullDestination,
    block_on, load_trust, open_endpoint, parse_peer, pull_batch, session_opts, state_dir,
    wait_for_stop, write_atomic,
};
use crate::NetworkSyncArgs;

const MAX_BACKOFF: u64 = 900;

#[derive(Deserialize, Serialize)]
pub(super) struct Status {
    endpoint_id: String,
    interval_seconds: u64,
    peers: BTreeMap<String, Freshness>,
}

#[derive(Default, Deserialize, Serialize)]
struct Freshness {
    last_attempt: Option<i64>,
    last_success: Option<i64>,
    last_error: Option<String>,
    records_imported: usize,
    pending_review: usize,
    consecutive_failures: u32,
    next_attempt: i64,
    stale: bool,
}

impl Freshness {
    fn complete(&mut self, result: PeerResult, attempted: i64, now: i64) {
        self.last_attempt = Some(attempted);
        self.last_error = result.error;
        self.records_imported = result.counts.imported;
        self.pending_review = result.counts.quarantined;
        if result.status == PeerStatus::Error {
            self.consecutive_failures = self.consecutive_failures.saturating_add(1);
        } else {
            self.last_success = Some(now);
            self.consecutive_failures = 0;
        }
    }

    fn refresh_stale(&mut self, now: i64, interval: u64) {
        self.stale = self.last_error.is_some()
            || self
                .last_success
                .is_none_or(|success| now.saturating_sub(success) > (3 * interval.min(300)) as i64);
    }
}

impl Status {
    pub(super) fn print(&self) {
        println!("Workspace sync history (timestamps are Unix seconds):");
        for (id, peer) in &self.peers {
            println!(
                "  {id}: {} | last attempt: {} | last success: {} | imported this attempt: {} | quarantined this attempt: {}",
                if peer.stale { "stale" } else { "fresh" },
                peer.last_attempt
                    .map_or("-".into(), |time| time.to_string()),
                peer.last_success
                    .map_or("-".into(), |time| time.to_string()),
                peer.records_imported,
                peer.pending_review,
            );
            if let Some(error) = &peer.last_error {
                println!("    Error: {error}");
            }
        }
    }
}

fn status_path(paths: &ProjectPaths, endpoint_id: &str) -> PathBuf {
    paths
        .kimetsu_dir
        .join(format!("network-sync-{endpoint_id}.json"))
}

fn load(path: &Path, endpoint_id: &str) -> Option<Status> {
    let raw = std::fs::read(path).ok()?;
    let status: Status = serde_json::from_slice(&raw).ok()?;
    (status.endpoint_id == endpoint_id).then_some(status)
}

pub(super) fn status(workspace: &Path, endpoint_id: Option<&str>) -> Option<Status> {
    let endpoint_id = endpoint_id?;
    let paths = ProjectPaths::discover(workspace).ok()?;
    paths.validate_state_dir().ok()?;
    let mut status = load(&status_path(&paths, endpoint_id), endpoint_id)?;
    for peer in status.peers.values_mut() {
        peer.refresh_stale(now(), status.interval_seconds);
    }
    Some(status)
}

pub(super) fn run(args: NetworkSyncArgs) -> Result<(), String> {
    let dir = state_dir(args.state_dir.as_deref())?;
    let workspace = args.workspace.as_deref().unwrap_or_else(|| Path::new("."));
    let explicit = args
        .peer
        .iter()
        .map(|value| parse_peer(value))
        .collect::<Result<BTreeMap<_, _>, _>>()?;
    let session = session_opts(args.bind.as_deref(), args.no_mdns, false)?;
    let (paths, _, _) =
        kimetsu_brain::project::load_project_readonly(workspace).map_err(|err| err.to_string())?;
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(paths.kimetsu_dir.join("network-sync.lock"))
        .map_err(|err| format!("open workspace sync lock: {err}"))?;
    lock.try_lock()
        .map_err(|err| format!("lock workspace sync (is another sync running?): {err}"))?;
    block_on(async {
        let endpoint = Arc::new(open_endpoint(&dir, &session).await?.endpoint);
        let result = tokio::select! {
            result = sync_loop(&dir, &paths, &endpoint, &explicit, !args.no_mdns, u64::from(args.interval)) => result,
            _ = wait_for_stop() => Ok(()),
        };
        if let Some(endpoint) = Arc::into_inner(endpoint) {
            endpoint.close().await;
        }
        result
    })
}

async fn sync_loop(
    dir: &Path,
    paths: &ProjectPaths,
    endpoint: &Arc<BusEndpoint>,
    explicit: &BTreeMap<kimetsu_bus::EndpointId, std::net::SocketAddr>,
    discover: bool,
    interval: u64,
) -> Result<(), String> {
    let id = endpoint.id().to_string();
    let path = status_path(paths, &id);
    let mut status = load(&path, &id).unwrap_or(Status {
        endpoint_id: id,
        interval_seconds: interval,
        peers: BTreeMap::new(),
    });
    let mut changed = status.interval_seconds != interval || !path.exists();
    status.interval_seconds = interval;
    let mut deadlines = BTreeMap::new();
    let mut grants = MountGrants::default();
    grants.allow_write(MountLevel::Repo);
    loop {
        let targets: Vec<_> = endpoint
            .repo_peers()
            .into_iter()
            .filter_map(|id| {
                let addr = EndpointAddr::new(id);
                if explicit.is_empty() && discover {
                    Some(addr)
                } else {
                    explicit.get(&id).map(|ip| addr.with_ip_addr(*ip))
                }
            })
            .collect();
        let old_len = status.peers.len();
        let targets: BTreeMap<_, _> = targets
            .into_iter()
            .map(|target| (target.id.to_string(), target))
            .collect();
        status.peers.retain(|id, _| targets.contains_key(id));
        deadlines.retain(|id, _| targets.contains_key(id));
        let attempt = now();
        changed |= status.peers.len() != old_len;
        let due: Vec<_> = targets
            .into_iter()
            .filter_map(|(id, target)| {
                if !status.peers.contains_key(&id) {
                    changed = true;
                }
                let peer = status.peers.entry(id.clone()).or_default();
                let deadline = deadlines.entry(id).or_insert_with(|| {
                    let remaining = peer
                        .next_attempt
                        .saturating_sub(attempt)
                        .clamp(0, MAX_BACKOFF as i64);
                    Instant::now() + Duration::from_secs(remaining as u64)
                });
                (*deadline <= Instant::now()).then_some(target)
            })
            .collect();
        if !due.is_empty() {
            let destination = PullDestination {
                workspace: &paths.repo_root,
                grants: grants.clone(),
                trust: load_trust(dir)?,
            };
            pull_batch(
                endpoint,
                &due,
                &destination,
                Duration::from_secs(interval.clamp(2, 5)),
                |_, result| {
                    let completed = now();
                    let id = result.endpoint_id.clone();
                    let peer = status
                        .peers
                        .get_mut(&result.endpoint_id)
                        .expect("scheduled peer");
                    peer.complete(result, attempt, completed);
                    let delay = delay(interval, peer.consecutive_failures);
                    peer.next_attempt = completed.saturating_add(delay as i64);
                    deadlines.insert(id, Instant::now() + Duration::from_secs(delay));
                    persist(&path, &mut status)
                },
            )
            .await?;
            super::absorb_roster_file(dir, &super::load_state(dir)?)?;
        } else if changed {
            persist(&path, &mut status)?;
        }
        changed = false;
        let deadline = deadlines
            .values()
            .min()
            .copied()
            .unwrap_or_else(|| Instant::now() + Duration::from_secs(interval))
            .min(Instant::now() + Duration::from_secs(interval));
        tokio::time::sleep_until(deadline).await;
    }
}

fn persist(path: &Path, status: &mut Status) -> Result<(), String> {
    for peer in status.peers.values_mut() {
        peer.refresh_stale(now(), status.interval_seconds);
    }
    let body = serde_json::to_vec(status).map_err(|err| err.to_string())?;
    write_atomic(path, &body)
}

fn now() -> i64 {
    time::OffsetDateTime::now_utc().unix_timestamp()
}

fn delay(interval: u64, failures: u32) -> u64 {
    let base = (interval * (1 << failures.min(10))).min(MAX_BACKOFF);
    let jitter = ulid::Ulid::new().random() as u64 % (base.div_ceil(5) + 1);
    (base + jitter).min(MAX_BACKOFF)
}
