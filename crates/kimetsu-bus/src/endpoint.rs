//! iroh endpoint: direct QUIC, mDNS, hole-punch, encrypted relay.
//!
//! Hole-punch is iroh's path selection. It runs when a relay is configured
//! and [`BusEndpoint::online`] has observed a relay connection. The relay
//! sees ciphertext. Pack bytes are verified with the F1 verifier and then
//! imported by [`kimetsu_brain::mount::import_signed_pack`], the same
//! function `kimetsu_sdk::import_signed_pack` forwards to. A directory
//! sync batch is not a pack and is not accepted on this socket.

use std::collections::{BTreeMap, BTreeSet};
use std::net::SocketAddrV4;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::presence::PresenceStore;
use crate::protocol::{self, Announcement, FrameError, FrameKind};
use crate::roster::{RosterSupersede, SignedRoster};
use iroh::endpoint::PortmapperConfig;
use iroh::endpoint::presets;
use iroh::protocol::{AcceptError, ProtocolHandler, Router};
use iroh::{Endpoint, EndpointAddr, EndpointId, RelayMode, SecretKey};
use iroh_mdns_address_lookup::MdnsAddressLookup;
use kimetsu_brain::mount::MountGrants;
use kimetsu_brain::packs::ImportSummary;
use kimetsu_brain::signed_pack::{self, PackManifest, PackSigner, TrustStore};
use kimetsu_core::memory::MountLevel;
use tokio::sync::Semaphore;

const MAX_PENDING_HANDSHAKES: usize = 32;
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);

/// Where this endpoint sends relayed ciphertext.
///
/// [`BusRelay::Disabled`] is the stock default: no public relay list.
#[derive(Debug, Clone)]
pub enum BusRelay {
    Disabled,
    /// Operator relay map. QUIC stays encrypted end to end.
    Custom(iroh::RelayMap),
}

impl BusRelay {
    fn mode(&self) -> RelayMode {
        match self {
            Self::Disabled => RelayMode::Disabled,
            Self::Custom(map) => RelayMode::Custom(map.clone()),
        }
    }
}

#[derive(Clone)]
pub struct EndpointConfig {
    pub secret_key: SecretKey,
    pub roster: SignedRoster,
    pub relay: BusRelay,
    /// Attach mDNS. The published user-data is `r:<roster id>` only.
    pub mdns: bool,
    /// Test and operator relays that use a private certificate.
    pub insecure_relay_tls: bool,
    pub presence_path: PathBuf,
    /// When set, a newer admin-signed roster adopted from a peer is written
    /// here and preferred over [`Self::roster`] on the next bind.
    pub roster_path: Option<PathBuf>,
    /// IPv4 socket to bind instead of iroh's default `0.0.0.0:0`.
    ///
    /// `None` keeps that default. [`BusEndpoint::direct_addr`] rewrites an
    /// unspecified address to loopback so two endpoints in one process can
    /// dial each other. `Some` binds this address only, and `direct_addr`
    /// advertises it as given when it is a specific address.
    pub bind_v4: Option<SocketAddrV4>,
    /// UPnP / NAT-PMP / PCP. Off unless the operator opts in. iroh's builder
    /// default is on, which probes the gateway as soon as the socket binds.
    pub map_ports: bool,
}

pub struct PackRequest {
    pub peer: EndpointAddr,
    pub digest: String,
    pub destination: MountLevel,
    pub grants: MountGrants,
    pub trust: TrustStore,
    pub brain: PathBuf,
}

/// Signed pack bytes after QUIC delivery and in-memory verification.
/// Import has not run.
#[derive(Debug, Clone)]
pub struct FetchedPack {
    pub gzip: Vec<u8>,
    pub digest_hex: String,
    pub signer_hex: String,
    pub scopes: Vec<String>,
    /// QUIC smoothed RTT from iroh's selected direct IP path after this fetch.
    /// `None` when that path has no estimate. This is not the caller's elapsed time.
    pub quic_path_rtt: Option<Duration>,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct BusStats {
    pub non_member_drops: u64,
    pub protocol_drops: u64,
}

struct StagedPack {
    gzip: Vec<u8>,
    announcement: Announcement,
}

struct RosterState {
    roster: SignedRoster,
    path: Option<PathBuf>,
}

impl RosterState {
    fn reload_saved_roster(&mut self) {
        if let Some(path) = &self.path
            && let Ok(raw) = std::fs::read_to_string(path)
            && raw != self.roster.document()
            && let Ok(saved) = SignedRoster::open(&raw, self.roster.admin_hex())
            && matches!(self.roster.compare(&saved), RosterSupersede::IncomingWins)
        {
            self.roster = saved;
        }
    }
}

struct Inner {
    roster: Mutex<RosterState>,
    packs: Mutex<BTreeMap<String, StagedPack>>,
    allowed_recipients: Mutex<Option<BTreeSet<EndpointId>>>,
    presence: PresenceStore,
    non_member_drops: AtomicU64,
    protocol_drops: AtomicU64,
    endpoint_id: EndpointId,
}

#[derive(Clone)]
struct Handler {
    inner: Arc<Inner>,
    pending_handshakes: Arc<Semaphore>,
}

impl std::fmt::Debug for Handler {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("kimetsu bus handler")
    }
}

pub struct BusEndpoint {
    router: Router,
    inner: Arc<Inner>,
    presence_task: tokio::task::JoinHandle<()>,
}

impl BusEndpoint {
    pub async fn bind(config: EndpointConfig) -> Result<Self, String> {
        let mut roster = config.roster;
        if let Some(path) = &config.roster_path
            && let Ok(raw) = std::fs::read_to_string(path)
            && let Ok(saved) = SignedRoster::open(&raw, roster.admin_hex())
            && matches!(roster.compare(&saved), RosterSupersede::IncomingWins)
        {
            roster = saved;
        }
        if !roster.allows(config.secret_key.public()) {
            return Err("local endpoint is not on the roster".into());
        }
        let user_data = protocol::discovery_user_data(roster.id());
        if user_data.len() > iroh::address_lookup::UserData::MAX_LENGTH {
            return Err("discovery user-data exceeds the mDNS budget".into());
        }
        let mut builder = Endpoint::builder(presets::Minimal)
            .secret_key(config.secret_key.clone())
            .relay_mode(config.relay.mode())
            .portmapper_config(if config.map_ports {
                // `Enabled` is a non-exhaustive struct variant. `Default` is
                // that variant, which is what iroh uses when nobody sets this.
                PortmapperConfig::default()
            } else {
                PortmapperConfig::Disabled
            })
            .user_data_for_address_lookup(
                iroh::address_lookup::UserData::from_str(&user_data)
                    .map_err(|err| format!("discovery user-data: {err}"))?,
            );
        if config.mdns {
            builder =
                builder.address_lookup(MdnsAddressLookup::builder().service_name("kimetsuv1"));
        }
        if config.insecure_relay_tls {
            builder = enable_insecure_relay_tls(builder)?;
        }
        if let Some(addr) = config.bind_v4 {
            // Drop the default `0.0.0.0` / `[::]` sockets. A specific address
            // has to be the one `direct_addr` advertises, or a peer on another
            // interface is handed `127.0.0.1`.
            builder = builder
                .clear_ip_transports()
                .bind_addr(addr)
                .map_err(|err| format!("bind address: {err}"))?;
        }
        let endpoint = builder
            .bind()
            .await
            .map_err(|err| format!("bind endpoint: {err}"))?;
        let presence = PresenceStore::open(config.presence_path)?;
        let inner = Arc::new(Inner {
            roster: Mutex::new(RosterState {
                roster,
                path: config.roster_path,
            }),
            packs: Mutex::new(BTreeMap::new()),
            allowed_recipients: Mutex::new(None),
            presence: presence.clone(),
            non_member_drops: AtomicU64::new(0),
            protocol_drops: AtomicU64::new(0),
            endpoint_id: endpoint.id(),
        });
        let router = Router::builder(endpoint)
            .accept(
                protocol::ALPN,
                Handler {
                    inner: Arc::clone(&inner),
                    pending_handshakes: Arc::new(Semaphore::new(MAX_PENDING_HANDSHAKES)),
                },
            )
            .spawn();
        let expirer = presence.clone();
        let presence_task = tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_secs(15)).await;
                let _ = expirer.expire();
            }
        });
        Ok(Self {
            router,
            inner,
            presence_task,
        })
    }

    pub fn id(&self) -> EndpointId {
        self.router.endpoint().id()
    }

    /// Limit pack announcements and serving to these roster members.
    /// None allows all roster members; an empty set allows none.
    pub fn set_allowed_recipients(&self, recipients: Option<BTreeSet<EndpointId>>) {
        *self.inner.allowed_recipients.lock().unwrap() = recipients;
    }

    pub fn stats(&self) -> BusStats {
        BusStats {
            non_member_drops: self.inner.non_member_drops.load(Ordering::Relaxed),
            protocol_drops: self.inner.protocol_drops.load(Ordering::Relaxed),
        }
    }

    pub fn presence(&self) -> &PresenceStore {
        &self.inner.presence
    }

    /// Sockets the endpoint bound, including an unspecified address.
    /// [`Self::direct_addr`] is the dial form of the preferred socket.
    pub fn bound_sockets(&self) -> Vec<std::net::SocketAddr> {
        self.router.endpoint().bound_sockets()
    }

    /// Direct socket addresses for a same-machine or LAN dial.
    pub async fn direct_addr(&self) -> Result<EndpointAddr, String> {
        for _ in 0..50 {
            if let Ok(addr) = direct_addr(self.router.endpoint()) {
                return Ok(addr);
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        direct_addr(self.router.endpoint())
    }

    /// Relay-only address. iroh hole-punches after the relay path is up.
    pub fn relay_addr(&self, relay: impl Into<iroh::RelayUrl>) -> EndpointAddr {
        EndpointAddr::new(self.id()).with_relay_url(relay.into())
    }

    /// Resolves when a configured relay is connected. Hole-punch needs that.
    /// Do not call this on [`BusRelay::Disabled`]: there is no relay to wait for,
    /// and the local store must not wait either.
    pub async fn online(&self) {
        self.router.endpoint().online().await;
    }

    pub fn address_lookup_enabled(&self) -> bool {
        self.router.endpoint().address_lookup().is_ok()
    }

    pub fn roster_generation(&self) -> u64 {
        self.roster_state().roster.generation()
    }

    pub fn roster_id(&self) -> String {
        self.roster_state().roster.id().to_string()
    }

    pub fn roster_allows(&self, endpoint_id: EndpointId) -> bool {
        self.roster_state().roster.allows(endpoint_id)
    }

    /// Current roster peers that may serve Repo packs to this endpoint.
    pub fn repo_peers(&self) -> Vec<EndpointId> {
        let state = self.roster_state();
        if !state
            .roster
            .may_use_mount(self.inner.endpoint_id, MountLevel::Repo)
        {
            return Vec::new();
        }
        state
            .roster
            .endpoints()
            .iter()
            .filter(|entry| {
                entry.endpoint_id != self.inner.endpoint_id
                    && entry.mounts.contains(&MountLevel::Repo)
            })
            .map(|entry| entry.endpoint_id)
            .collect()
    }

    /// Adopt `json` when it is a newer roster from the pinned admin and the
    /// same group. A same-generation fork is refused and left unmerged.
    pub fn install_roster(&self, json: &str) -> Result<(), String> {
        let mut state = self
            .inner
            .roster
            .lock()
            .map_err(|_| "roster lock poisoned".to_string())?;
        match apply_signed_roster(&mut state, json)? {
            ApplyRoster::Adopted | ApplyRoster::Kept => Ok(()),
            ApplyRoster::Conflict => Err("roster generation conflict".into()),
            ApplyRoster::Foreign => Err("roster group does not match".into()),
        }
    }

    /// Dial `peer` and adopt whichever admin-signed roster has the higher
    /// generation. Does not import a pack.
    pub async fn converge(&self, peer: EndpointAddr) -> Result<(), String> {
        self.ensure_member(peer.id)?;
        self.round_trip(peer, None).await.map(|_| ())
    }

    fn roster_state(&self) -> std::sync::MutexGuard<'_, RosterState> {
        self.inner.roster.lock().expect("roster lock poisoned")
    }

    /// Publish a verified v2 pack. v1 and unsigned bytes are refused, so
    /// this process does not put them on the wire.
    pub fn publish_pack(&self, gzip: &[u8], signer: &PackSigner) -> Result<Announcement, String> {
        self.stage_pack(gzip, signer, false)
    }

    /// Publish the only current snapshot for a single-pack endpoint.
    pub fn replace_published_pack(
        &self,
        gzip: &[u8],
        signer: &PackSigner,
    ) -> Result<Announcement, String> {
        self.stage_pack(gzip, signer, true)
    }

    fn stage_pack(
        &self,
        gzip: &[u8],
        signer: &PackSigner,
        replace: bool,
    ) -> Result<Announcement, String> {
        let json = signed_pack::decode_network_pack_bytes(gzip)?;
        let verified = signed_pack::verify_pack_json(&json)?;
        if verified.signer_hex != signer.public_key_hex() {
            return Err("pack signer does not match the publishing key".into());
        }
        if !self
            .roster_state()
            .roster
            .may_publish_signer(self.inner.endpoint_id, &verified.signer_hex)
        {
            return Err("roster does not let this endpoint publish that signer".into());
        }
        let announcement = Announcement {
            endpoint_id: self.inner.endpoint_id.to_string(),
            digest: verified.digest_hex.clone(),
            byte_length: u64::try_from(gzip.len()).unwrap_or(u64::MAX),
            scopes: verified.scopes.clone(),
            signer: verified.signer_hex,
            ttl_secs: 60,
        };
        announcement.validate()?;
        let mut packs = self
            .inner
            .packs
            .lock()
            .map_err(|_| "pack lock poisoned".to_string())?;
        if replace {
            self.inner.presence.record_latest(announcement.clone())?;
            packs.clear();
        } else {
            self.inner.presence.record(announcement.clone())?;
        }
        packs.insert(
            verified.digest_hex,
            StagedPack {
                gzip: gzip.to_vec(),
                announcement: announcement.clone(),
            },
        );
        Ok(announcement)
    }

    /// Build a v2 pack from rows and publish it. Signing happens before the
    /// bytes are eligible for the wire.
    pub fn publish_memories(
        &self,
        manifest: &PackManifest,
        scopes: &[String],
        memories: &[kimetsu_brain::packs::MemoryExport],
        signer: &PackSigner,
    ) -> Result<Announcement, String> {
        let json = signer.seal_json(manifest, scopes, memories)?;
        let gzip = signed_pack::encode_gzip(&json)?;
        self.publish_pack(&gzip, signer)
    }

    /// Hello plus announcements. Does not import.
    pub async fn exchange_announcements(
        &self,
        peer: EndpointAddr,
    ) -> Result<Vec<Announcement>, String> {
        self.ensure_member(peer.id)?;
        let dialed = self.round_trip(peer, None).await?;
        Ok(dialed.announcements)
    }

    /// Dial a roster member, require an announcement for `digest`, and verify
    /// the pack in memory. Does not import and does not rebuild FTS.
    pub async fn fetch_verified(
        &self,
        peer: EndpointAddr,
        digest: &str,
    ) -> Result<FetchedPack, String> {
        self.ensure_member(peer.id)?;
        let digest = digest.trim().to_ascii_lowercase();
        if digest.len() != 64 {
            return Err("digest is not 64 hex chars".into());
        }
        let peer_id = peer.id;
        let dialed = self.round_trip(peer, Some(digest.clone())).await?;
        let announced = dialed
            .announcements
            .iter()
            .find(|item| item.digest == digest);
        let Some(announced) = announced else {
            return Err("peer did not announce that digest".into());
        };
        let Some(gzip) = dialed.pack else {
            return Err("peer sent no pack".into());
        };
        // Verify before any store call. A signer the roster did not publish
        // still does not reach import_signed_pack (that would quarantine).
        #[cfg(test)]
        let verification_started = std::time::Instant::now();
        let json = signed_pack::decode_network_pack_bytes(&gzip)?;
        let verified = signed_pack::verify_pack_json(&json)?;
        #[cfg(test)]
        pull_profile::record(|stages| stages.receiver_verify = verification_started.elapsed());
        if verified.digest_hex != digest {
            return Err("pack digest does not match the announcement".into());
        }
        if verified.signer_hex != announced.signer.to_ascii_lowercase() {
            return Err("pack signer does not match the announcement".into());
        }
        if !self
            .roster_state()
            .roster
            .may_publish_signer(peer_id, &verified.signer_hex)
        {
            return Err("pack signer is not published by that endpoint".into());
        }
        Ok(FetchedPack {
            gzip,
            digest_hex: verified.digest_hex,
            signer_hex: verified.signer_hex,
            scopes: verified.scopes,
            quic_path_rtt: dialed.quic_path_rtt,
        })
    }

    /// Dial a roster member, verify, then [`kimetsu_brain::mount::import_signed_pack`].
    pub async fn request_pack(&self, request: PackRequest) -> Result<ImportSummary, String> {
        self.request_pack_inner(request, None).await
    }

    /// Import a Repo announcement, reusing a receipt from this destination
    /// only after checking current roster authorization.
    pub async fn request_announced_repo_pack(
        &self,
        request: PackRequest,
        announcement: &Announcement,
    ) -> Result<ImportSummary, String> {
        if request.destination != MountLevel::Repo
            || announcement.digest != request.digest
            || announcement.endpoint_id != request.peer.id.to_string()
        {
            return Err("announcement does not match the repo pack request".into());
        }
        self.request_pack_inner(request, Some(announcement)).await
    }

    fn check_pack_request(&self, request: &PackRequest) -> Result<(), String> {
        self.ensure_member(request.peer.id)?;
        {
            let roster = self.roster_state();
            if !roster
                .roster
                .may_use_mount(self.inner.endpoint_id, request.destination)
            {
                return Err(format!(
                    "roster does not let this endpoint request {}",
                    request.destination
                ));
            }
            if !roster
                .roster
                .may_use_mount(request.peer.id, request.destination)
            {
                return Err(format!(
                    "roster does not let the peer serve {}",
                    request.destination
                ));
            }
        }
        if !request.grants.can_write(request.destination) {
            return Err(format!("import requires write on {}", request.destination));
        }
        Ok(())
    }

    fn receipt_context(&self, peer: EndpointId, signer: &str) -> Option<String> {
        let state = self.roster_state();
        let local = self.inner.endpoint_id;
        let roster = &state.roster;
        (roster.may_use_mount(local, MountLevel::Repo)
            && roster.may_use_mount(peer, MountLevel::Repo)
            && roster.may_publish_signer(peer, signer))
        .then(|| format!("{}:{local}:{peer}", roster.id()))
    }

    async fn request_pack_inner(
        &self,
        request: PackRequest,
        announcement: Option<&Announcement>,
    ) -> Result<ImportSummary, String> {
        self.check_pack_request(&request)?;
        let peer = request.peer.id;
        if let Some(item) = announcement
            && let Some(context) = self.receipt_context(peer, &item.signer)
            && let Some(deduped) = kimetsu_brain::mount::network_repo_pack_receipt(
                &request.brain,
                &context,
                &request.trust,
                &item.signer,
                &item.digest,
            )
            && self.receipt_context(peer, &item.signer).as_ref() == Some(&context)
        {
            return Ok(ImportSummary {
                deduped,
                ..ImportSummary::default()
            });
        }
        let fetched = self
            .fetch_verified(request.peer.clone(), &request.digest)
            .await?;
        self.check_pack_request(&request)?;
        // Signature and scope checks finish inside import_signed_pack, before SQL.
        #[cfg(test)]
        let _import_timer =
            pull_profile::Timer::start(|stages, elapsed| stages.signed_import = elapsed);
        let context = if announcement.is_some() {
            Some(
                self.receipt_context(peer, &fetched.signer_hex)
                    .ok_or("roster does not let the peer serve that repo pack signer")?,
            )
        } else {
            None
        };
        kimetsu_brain::mount::import_network_pack(
            &request.brain,
            &request.grants,
            &fetched.gzip,
            request.destination,
            &request.trust,
            &peer.to_string(),
            context.as_deref(),
        )
        .map_err(|err| err.to_string())
    }

    pub async fn close(self) {
        self.presence_task.abort();
        let _ = self.router.shutdown().await;
        self.router.endpoint().close().await;
    }

    fn ensure_member(&self, endpoint_id: EndpointId) -> Result<(), String> {
        if !self.roster_state().roster.allows(endpoint_id) {
            return Err("non-member handshake refused before dial".into());
        }
        Ok(())
    }

    async fn round_trip(
        &self,
        peer: EndpointAddr,
        digest: Option<String>,
    ) -> Result<Dialed, String> {
        #[cfg(test)]
        let hello_started = std::time::Instant::now();
        let endpoint = self.router.endpoint();
        let connection = endpoint
            .connect(peer, protocol::ALPN)
            .await
            .map_err(|err| format!("dial: {err}"))?;
        let (mut send, mut recv) = connection
            .open_bi()
            .await
            .map_err(|err| format!("open stream: {err}"))?;
        let hello_id = self.roster_state().roster.id().to_string();
        let hello = protocol::encode_hello(&hello_id)?;
        protocol::write_frame(&mut send, protocol::FRAME_HELLO, &hello).await?;

        let (kind, body) = read_peer(&mut recv).await?;
        let hello_body = if kind == FrameKind::RosterSync {
            let document = self.roster_state().roster.document().to_string();
            protocol::write_frame(&mut send, protocol::FRAME_ROSTER, document.as_bytes()).await?;
            let (kind, body) = read_peer(&mut recv).await?;
            match kind {
                FrameKind::Reject => {
                    let reject = protocol::decode_reject(&body)?;
                    return Err(format!("peer rejected roster sync: {}", reject.reason));
                }
                FrameKind::Roster => {
                    let json = std::str::from_utf8(&body)
                        .map_err(|_| "roster frame is not utf-8".to_string())?;
                    self.install_roster(json)?;
                    match read_peer(&mut recv).await {
                        Ok((FrameKind::Hello, body)) => body,
                        Ok((FrameKind::Reject, body)) => {
                            let reject = protocol::decode_reject(&body)?;
                            if !self.roster_state().roster.allows(self.inner.endpoint_id) {
                                return Err("local endpoint was removed from the roster".into());
                            }
                            return Err(format!("peer rejected roster sync: {}", reject.reason));
                        }
                        Ok(_) => return Err("peer did not hello after roster sync".into()),
                        Err(err) => {
                            let removed =
                                !self.roster_state().roster.allows(self.inner.endpoint_id);
                            if removed {
                                return Err("local endpoint was removed from the roster".into());
                            }
                            return Err(err);
                        }
                    }
                }
                _ => return Err("peer did not offer a signed roster".into()),
            }
        } else if kind == FrameKind::Hello {
            body
        } else {
            connection.close(2u32.into(), b"dropped");
            return Err("peer did not hello".into());
        };
        let remote_hello = protocol::decode_hello(&hello_body)?;
        if remote_hello.roster_id != self.roster_state().roster.id() {
            connection.close(1u32.into(), b"non-member");
            return Err("peer roster id does not match".into());
        }

        let (kind, body) = read_peer(&mut recv).await?;
        if kind != FrameKind::Announce {
            connection.close(2u32.into(), b"dropped");
            return Err("peer did not announce".into());
        }
        let announcements = protocol::decode_announcements(&body).inspect_err(|_| {
            connection.close(2u32.into(), b"dropped");
        })?;
        for announcement in &announcements {
            // Presence only. No import.
            self.inner.presence.record(announcement.clone())?;
        }

        let mut payload = None;
        if let Some(digest) = digest {
            #[cfg(test)]
            let transfer_started = {
                pull_profile::record(|stages| stages.fetch_hello = hello_started.elapsed());
                std::time::Instant::now()
            };
            let request = protocol::encode_digest(&digest)?;
            protocol::write_frame(&mut send, protocol::FRAME_REQUEST_PACK, &request).await?;
            let (kind, body) = read_peer(&mut recv).await?;
            match kind {
                FrameKind::Pack => {
                    let (got, gzip) = protocol::decode_pack_body(&body)?;
                    if got.to_ascii_lowercase() != digest {
                        return Err("pack frame digest does not match the request".into());
                    }
                    payload = Some(gzip);
                }
                FrameKind::Reject => {
                    let reject = protocol::decode_reject(&body)?;
                    return Err(format!("peer rejected request_pack: {}", reject.reason));
                }
                _ => {
                    connection.close(2u32.into(), b"dropped");
                    return Err("peer response is not a pack".into());
                }
            }
            #[cfg(test)]
            pull_profile::record(|stages| stages.transfer_with_verify = transfer_started.elapsed());
        }
        send.finish().map_err(|err| format!("finish: {err}"))?;
        Ok(Dialed {
            announcements,
            pack: payload,
            quic_path_rtt: direct_path_rtt(&connection),
        })
    }
}

/// One observation of an open iroh path. `selected` is iroh's `Path::is_selected`:
/// true only when the snapshot's selected id equals this path. A missing
/// selection leaves every path unselected.
#[derive(Clone)]
struct ObservedPath {
    selected: bool,
    direct_ip: bool,
    relay: bool,
    rtt: Duration,
}

/// RTT only from the single selected direct IP path. An unselected path is
/// not a substitute, and neither is a selected relay path. Zero means iroh
/// has no estimate yet.
fn selected_direct_rtt(paths: &[ObservedPath]) -> Option<Duration> {
    let mut matched = paths
        .iter()
        .filter(|path| path.selected && path.direct_ip && !path.relay);
    let path = matched.next()?;
    if matched.next().is_some() {
        return None;
    }
    if path.rtt.is_zero() {
        None
    } else {
        Some(path.rtt)
    }
}

fn direct_path_rtt(connection: &iroh::endpoint::Connection) -> Option<Duration> {
    let paths = connection.paths();
    let observed: Vec<ObservedPath> = paths
        .iter()
        .map(|path| ObservedPath {
            selected: path.is_selected(),
            direct_ip: path.is_ip(),
            relay: path.is_relay(),
            rtt: path.rtt(),
        })
        .collect();
    selected_direct_rtt(&observed)
}

struct Dialed {
    announcements: Vec<Announcement>,
    pack: Option<Vec<u8>>,
    quic_path_rtt: Option<Duration>,
}

/// Private relay certificates. The constructor exists only when this crate
/// is built with `insecure-relay` (its default for tests and the measurement
/// example). Release binaries turn that feature off.
#[cfg(feature = "insecure-relay")]
fn enable_insecure_relay_tls(
    builder: iroh::endpoint::Builder,
) -> Result<iroh::endpoint::Builder, String> {
    Ok(builder.ca_tls_config(iroh_relay::tls::CaTlsConfig::insecure_skip_verify()))
}

#[cfg(not(feature = "insecure-relay"))]
fn enable_insecure_relay_tls(
    _builder: iroh::endpoint::Builder,
) -> Result<iroh::endpoint::Builder, String> {
    Err("insecure relay TLS is not compiled into this build".into())
}

fn direct_addr(endpoint: &Endpoint) -> Result<EndpointAddr, String> {
    let socket = advertise_socket(&endpoint.bound_sockets())?;
    Ok(EndpointAddr::new(endpoint.id()).with_ip_addr(dialable(socket)))
}

/// Prefer a specific address over `0.0.0.0` / `::`. The first unspecified
/// socket is only the fallback when nothing else is bound.
fn advertise_socket(sockets: &[std::net::SocketAddr]) -> Result<std::net::SocketAddr, String> {
    sockets
        .iter()
        .copied()
        .find(|socket| socket.is_ipv4() && !socket.ip().is_unspecified())
        .or_else(|| {
            sockets
                .iter()
                .copied()
                .find(|socket| !socket.ip().is_unspecified())
        })
        .or_else(|| sockets.iter().copied().find(|socket| socket.is_ipv4()))
        .or_else(|| sockets.first().copied())
        .ok_or_else(|| "endpoint has no bound socket".to_string())
}

/// `0.0.0.0` / `::` is a bind address. Dial loopback with the same port.
fn dialable(socket: std::net::SocketAddr) -> std::net::SocketAddr {
    use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};
    match socket {
        SocketAddr::V4(addr) if addr.ip().is_unspecified() => {
            SocketAddr::from((Ipv4Addr::LOCALHOST, addr.port()))
        }
        SocketAddr::V6(addr) if addr.ip().is_unspecified() => {
            SocketAddr::from((Ipv6Addr::LOCALHOST, addr.port()))
        }
        other => other,
    }
}

async fn read_peer(
    recv: &mut (impl tokio::io::AsyncRead + Unpin),
) -> Result<(FrameKind, Vec<u8>), String> {
    let (kind, body) = protocol::read_frame(recv)
        .await
        .map_err(|err| err.to_string())?;
    let Some(kind) = protocol::parse_frame_kind(kind) else {
        return Err("peer sent a frame this protocol does not define".into());
    };
    Ok((kind, body))
}

impl ProtocolHandler for Handler {
    async fn accept(&self, connection: iroh::endpoint::Connection) -> Result<(), AcceptError> {
        if let Err(class) = self.serve(&connection).await {
            match class {
                ServeClass::NonMember => {
                    self.inner.non_member_drops.fetch_add(1, Ordering::Relaxed);
                    connection.close(1u32.into(), b"non-member");
                }
                ServeClass::Protocol => {
                    self.inner.protocol_drops.fetch_add(1, Ordering::Relaxed);
                    connection.close(2u32.into(), b"dropped");
                }
                // The removal roster is already on the stream. Closing here
                // resets that stream before the peer reads it.
                ServeClass::Done | ServeClass::Notified => {}
            }
        }
        Ok(())
    }
}

enum ServeClass {
    NonMember,
    Protocol,
    Done,
    /// A signed roster was written for a peer who must not continue.
    Notified,
}

impl Handler {
    async fn serve(&self, connection: &iroh::endpoint::Connection) -> Result<(), ServeClass> {
        let remote = connection.remote_id();
        let permit = self
            .pending_handshakes
            .try_acquire()
            .map_err(|_| ServeClass::Protocol)?;
        let (mut send, mut recv) = tokio::time::timeout(HANDSHAKE_TIMEOUT, async {
            let (mut send, mut recv) =
                connection.accept_bi().await.map_err(|_| ServeClass::Done)?;
            self.reload_saved_roster()?;
            self.handshake(&mut send, &mut recv, remote).await?;
            Ok((send, recv))
        })
        .await
        .map_err(|_| ServeClass::Protocol)??;
        drop(permit);

        self.serve_packs(&mut send, &mut recv, remote).await?;
        let _ = send.finish();
        let _ = recv.read_to_end(1).await;
        Ok(())
    }

    fn reload_saved_roster(&self) -> Result<(), ServeClass> {
        let mut state = self.inner.roster.lock().map_err(|_| ServeClass::Done)?;
        state.reload_saved_roster();
        if !state.roster.allows(self.inner.endpoint_id) {
            return Err(ServeClass::NonMember);
        }
        Ok(())
    }

    async fn handshake(
        &self,
        send: &mut (impl tokio::io::AsyncWrite + Unpin),
        recv: &mut iroh::endpoint::RecvStream,
        remote: EndpointId,
    ) -> Result<(), ServeClass> {
        let body = match protocol::read_expected_frame(recv, FrameKind::Hello).await {
            Ok(body) => body,
            Err(FrameError::Io(_)) => return Err(ServeClass::Done),
            Err(FrameError::Invalid(_)) => return Err(ServeClass::Protocol),
        };
        let member = self
            .inner
            .roster
            .lock()
            .map_err(|_| ServeClass::Done)?
            .roster
            .allows(remote);
        let hello = protocol::decode_hello(&body).map_err(|_| ServeClass::Protocol)?;
        let roster_id = self
            .inner
            .roster
            .lock()
            .map_err(|_| ServeClass::Done)?
            .roster
            .id()
            .to_string();
        // A peer that already speaks this roster id but is not a member learns
        // nothing. A different id may be an invitation, so read their document.
        if !member && hello.roster_id == roster_id {
            return Err(ServeClass::NonMember);
        }
        if (!member || hello.roster_id != roster_id)
            && let Err(class) = self.exchange_roster(send, recv, remote).await
        {
            if matches!(class, ServeClass::Notified) {
                // The peer reads the removal roster, then drops its side.
                let _ = recv.read_to_end(64).await;
            }
            return Err(class);
        }
        let roster = self
            .inner
            .roster
            .lock()
            .map_err(|_| ServeClass::Done)?
            .roster
            .clone();
        if !roster.allows(remote) {
            return Err(ServeClass::NonMember);
        }
        let response = protocol::encode_hello(roster.id()).map_err(|_| ServeClass::Done)?;
        protocol::write_frame(send, protocol::FRAME_HELLO, &response)
            .await
            .map_err(|_| ServeClass::Done)
    }

    fn allows_recipient(&self, remote: EndpointId) -> Result<bool, ServeClass> {
        let recipients = self
            .inner
            .allowed_recipients
            .lock()
            .map_err(|_| ServeClass::Done)?;
        Ok(recipients.as_ref().is_none_or(|ids| ids.contains(&remote)))
    }

    async fn serve_packs(
        &self,
        send: &mut (impl tokio::io::AsyncWrite + Unpin),
        recv: &mut (impl tokio::io::AsyncRead + Unpin),
        remote: EndpointId,
    ) -> Result<(), ServeClass> {
        let allowed = self.allows_recipient(remote)?;
        let announcements = if allowed {
            let guard = self.inner.packs.lock().map_err(|_| ServeClass::Done)?;
            guard
                .values()
                .map(|staged| staged.announcement.clone())
                .collect::<Vec<_>>()
        } else {
            Vec::new()
        };
        let encoded =
            protocol::encode_announcements(&announcements).map_err(|_| ServeClass::Done)?;
        protocol::write_frame(send, protocol::FRAME_ANNOUNCE, &encoded)
            .await
            .map_err(|_| ServeClass::Done)?;

        let body = match protocol::read_expected_frame(recv, FrameKind::RequestPack).await {
            Ok(body) => body,
            Err(FrameError::Io(_)) => return Ok(()),
            Err(FrameError::Invalid(_)) => return Err(ServeClass::Protocol),
        };
        let digest = protocol::decode_digest(&body).map_err(|_| ServeClass::Protocol)?;
        self.reload_saved_roster()?;
        if !self
            .inner
            .roster
            .lock()
            .map_err(|_| ServeClass::Done)?
            .roster
            .allows(remote)
        {
            return Err(ServeClass::NonMember);
        }
        if !allowed || !self.allows_recipient(remote)? {
            let reject = protocol::encode_reject("peer is not an allowed recipient for this repo")
                .map_err(|_| ServeClass::Done)?;
            protocol::write_frame(send, protocol::FRAME_REJECT, &reject)
                .await
                .map_err(|_| ServeClass::Done)?;
            return Ok(());
        }
        let gzip = {
            let guard = self.inner.packs.lock().map_err(|_| ServeClass::Done)?;
            guard.get(&digest).map(|staged| staged.gzip.clone())
        };
        if let Some(gzip) = gzip {
            // Refuse to transmit anything publish_pack did not verify as v2.
            #[cfg(test)]
            let verification_started = std::time::Instant::now();
            let invalid = signed_pack::decode_pack_bytes(&gzip)
                .ok()
                .and_then(|json| signed_pack::verify_pack_json(&json).ok())
                .is_none();
            #[cfg(test)]
            pull_profile::record(|stages| stages.sender_verify = verification_started.elapsed());
            if invalid {
                let reject = protocol::encode_reject("only kimetsu_pack 2 is accepted on the bus")
                    .map_err(|_| ServeClass::Done)?;
                protocol::write_frame(send, protocol::FRAME_REJECT, &reject)
                    .await
                    .map_err(|_| ServeClass::Done)?;
                return Ok(());
            }
            let body = protocol::encode_pack_body(&digest, &gzip).map_err(|_| ServeClass::Done)?;
            protocol::write_frame(send, protocol::FRAME_PACK, &body)
                .await
                .map_err(|_| ServeClass::Done)?;
        } else {
            let reject =
                protocol::encode_reject("digest is not announced").map_err(|_| ServeClass::Done)?;
            protocol::write_frame(send, protocol::FRAME_REJECT, &reject)
                .await
                .map_err(|_| ServeClass::Done)?;
        }
        Ok(())
    }

    /// Ask for the peer's signed roster, adopt a higher generation, and reply
    /// with ours when the peer is still a member or needs the newer document.
    /// A same-generation fork is rejected and not merged.
    async fn exchange_roster(
        &self,
        send: &mut (impl tokio::io::AsyncWrite + Unpin),
        recv: &mut (impl tokio::io::AsyncRead + Unpin),
        remote: EndpointId,
    ) -> Result<(), ServeClass> {
        protocol::write_frame(send, protocol::FRAME_ROSTER_SYNC, b"")
            .await
            .map_err(|_| ServeClass::Done)?;
        let body = match protocol::read_expected_frame(recv, FrameKind::Roster).await {
            Ok(body) => body,
            Err(FrameError::Io(_)) => return Err(ServeClass::NonMember),
            Err(FrameError::Invalid(_)) => return Err(ServeClass::Protocol),
        };
        let json = std::str::from_utf8(&body).map_err(|_| ServeClass::NonMember)?;
        let decision = {
            let mut state = self.inner.roster.lock().map_err(|_| ServeClass::Done)?;
            match apply_signed_roster(&mut state, json) {
                Ok(decision) => decision,
                Err(_) => return Err(ServeClass::NonMember),
            }
        };
        match decision {
            ApplyRoster::Conflict => {
                let reject = protocol::encode_reject("roster generation conflict")
                    .map_err(|_| ServeClass::Done)?;
                protocol::write_frame(send, protocol::FRAME_REJECT, &reject)
                    .await
                    .map_err(|_| ServeClass::Done)?;
                Err(ServeClass::NonMember)
            }
            ApplyRoster::Foreign => Err(ServeClass::NonMember),
            ApplyRoster::Kept | ApplyRoster::Adopted => {
                let (allows, document) = {
                    let state = self.inner.roster.lock().map_err(|_| ServeClass::Done)?;
                    (
                        state.roster.allows(remote),
                        state.roster.document().to_string(),
                    )
                };
                if !allows {
                    // Their document was older. Send the one that removed them
                    // and do not continue into announce or request_pack.
                    if matches!(decision, ApplyRoster::Kept) {
                        protocol::write_frame(send, protocol::FRAME_ROSTER, document.as_bytes())
                            .await
                            .map_err(|_| ServeClass::Done)?;
                        let reject = protocol::encode_reject("removed from the roster")
                            .map_err(|_| ServeClass::Done)?;
                        protocol::write_frame(send, protocol::FRAME_REJECT, &reject)
                            .await
                            .map_err(|_| ServeClass::Done)?;
                        return Err(ServeClass::Notified);
                    }
                    return Err(ServeClass::NonMember);
                }
                protocol::write_frame(send, protocol::FRAME_ROSTER, document.as_bytes())
                    .await
                    .map_err(|_| ServeClass::Done)?;
                Ok(())
            }
        }
    }
}

enum ApplyRoster {
    Adopted,
    Kept,
    Conflict,
    Foreign,
}

fn apply_signed_roster(state: &mut RosterState, json: &str) -> Result<ApplyRoster, String> {
    let incoming = SignedRoster::open(json, state.roster.admin_hex())?;
    state.reload_saved_roster();
    match state.roster.compare(&incoming) {
        RosterSupersede::ForeignGroup => Ok(ApplyRoster::Foreign),
        RosterSupersede::Conflict => Ok(ApplyRoster::Conflict),
        RosterSupersede::Same | RosterSupersede::CurrentWins => Ok(ApplyRoster::Kept),
        RosterSupersede::IncomingWins => {
            if let Some(path) = state.path.clone() {
                persist_roster(&path, incoming.document())?;
            }
            state.roster = incoming;
            Ok(ApplyRoster::Adopted)
        }
    }
}

fn persist_roster(path: &Path, document: &str) -> Result<(), String> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent).map_err(|err| format!("roster dir: {err}"))?;
    }
    let temporary = path.with_extension("tmp");
    std::fs::write(&temporary, document).map_err(|err| format!("roster write: {err}"))?;
    std::fs::rename(&temporary, path).map_err(|err| format!("roster rename: {err}"))?;
    Ok(())
}

#[cfg(test)]
#[path = "pull_profile.rs"]
mod pull_profile;

#[cfg(test)]
mod tests {
    use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};

    use super::{ApplyRoster, RosterState, advertise_socket, apply_signed_roster, dialable};

    #[test]
    fn roster_exchange_keeps_a_newer_removal_saved_after_the_handshake_started() {
        use crate::roster::{RosterAdmin, RosterEndpoint, SignedRoster};
        use iroh::SecretKey;
        use kimetsu_core::memory::MountLevel;

        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("roster.json");
        let admin = RosterAdmin::generate().unwrap();
        let entry = || {
            RosterEndpoint::new(
                SecretKey::generate().public(),
                &[MountLevel::Repo],
                None::<&str>,
            )
            .unwrap()
        };
        let founder = entry();
        let member = entry();
        let member_id = member.endpoint_id;
        let base = SignedRoster::open(
            &admin.sign("lab", &[founder, member]).unwrap(),
            &admin.public_key_hex(),
        )
        .unwrap();
        let invitation = admin.invite(&base, entry()).unwrap();
        let invited = SignedRoster::open(&invitation, &admin.public_key_hex()).unwrap();
        let removal = admin.remove(&invited, member_id).unwrap();
        let mut state = RosterState {
            roster: base,
            path: Some(path.clone()),
        };
        std::fs::write(&path, &removal).unwrap();

        let result = apply_signed_roster(&mut state, &invitation).unwrap();

        assert!(matches!(result, ApplyRoster::Kept));
        assert_eq!(state.roster.document(), removal);
        assert!(!state.roster.allows(member_id));
        assert_eq!(std::fs::read_to_string(path).unwrap(), removal);
    }

    #[test]
    fn unspecified_ipv4_is_dialed_as_loopback() {
        let bound = SocketAddr::from((Ipv4Addr::UNSPECIFIED, 9));
        assert_eq!(dialable(bound), SocketAddr::from((Ipv4Addr::LOCALHOST, 9)));
        assert_eq!(advertise_socket(&[bound]).unwrap(), bound);
    }

    #[test]
    fn specific_ipv4_is_not_rewritten_to_loopback() {
        let specific = SocketAddr::from((Ipv4Addr::new(10, 200, 0, 1), 9));
        assert_eq!(dialable(specific), specific);
        let sockets = [
            SocketAddr::from((Ipv4Addr::UNSPECIFIED, 1)),
            specific,
            SocketAddr::from((Ipv6Addr::UNSPECIFIED, 1)),
        ];
        assert_eq!(advertise_socket(&sockets).unwrap(), specific);
        assert_eq!(dialable(advertise_socket(&sockets).unwrap()), specific);
    }

    #[test]
    fn unselected_direct_path_cannot_supply_selected_rtt() {
        use std::time::Duration;

        use super::{ObservedPath, selected_direct_rtt};

        let unselected = ObservedPath {
            selected: false,
            direct_ip: true,
            relay: false,
            rtt: Duration::from_millis(12),
        };
        assert_eq!(selected_direct_rtt(std::slice::from_ref(&unselected)), None);

        let selected_relay = ObservedPath {
            selected: true,
            direct_ip: false,
            relay: true,
            rtt: Duration::from_millis(40),
        };
        assert_eq!(
            selected_direct_rtt(&[unselected.clone(), selected_relay]),
            None
        );

        let selected = ObservedPath {
            selected: true,
            direct_ip: true,
            relay: false,
            rtt: Duration::from_millis(3),
        };
        assert_eq!(
            selected_direct_rtt(&[unselected, selected.clone()]),
            Some(Duration::from_millis(3))
        );

        let zero = ObservedPath {
            rtt: Duration::ZERO,
            ..selected.clone()
        };
        assert_eq!(selected_direct_rtt(&[zero]), None);

        let also_selected = ObservedPath {
            rtt: Duration::from_millis(9),
            ..selected.clone()
        };
        assert_eq!(selected_direct_rtt(&[selected, also_selected]), None);
    }
}
