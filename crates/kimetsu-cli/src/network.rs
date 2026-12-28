//! User-facing session for the memory bus.
//!
//! Invite, join, status, leave, and remove touch only files. [`open_endpoint`] is the
//! only call to [`kimetsu_bus::BusEndpoint::bind`], and only `share`,
//! `request`, and `sync` use it. Relays and port mapping stay off unless opted in.

use std::collections::{BTreeSet, HashSet};
use std::fs;
use std::io::{self, BufRead, IsTerminal};
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use base64::Engine;
use kimetsu_brain::mount::{SignedPackContents, prepare_signed_pack};
use kimetsu_brain::packs::ImportSummary;
use kimetsu_brain::signed_pack::{PackManifest, PackSigner, TrustStore};
use kimetsu_brain::sync::{SyncConflict, list_sync_conflicts};
use kimetsu_bus::{
    Announcement, BusEndpoint, BusRelay, EndpointAddr, EndpointConfig, EndpointId, PackRequest,
    RelayUrl, RosterAdmin, RosterEndpoint, SignedRoster,
};
use kimetsu_core::memory::MountLevel;
use kimetsu_sdk::MountGrants;
use serde_json::{Value, json};

use crate::{
    NetworkCommand, NetworkConflictsArgs, NetworkInviteArgs, NetworkJoinArgs, NetworkRemoveArgs,
    NetworkRequestArgs, NetworkShareArgs, NetworkStateArgs, NetworkStatusArgs,
};

mod sync;

/// How many times this process has bound a bus socket. Membership commands
/// leave it unchanged.
static ENDPOINT_BINDS: AtomicU64 = AtomicU64::new(0);
const PEER_TIMEOUT: Duration = Duration::from_secs(20);

struct Issued {
    code: String,
    group: String,
}

struct StatusReport {
    joined: bool,
    group: Option<String>,
    role: Option<String>,
    generation: Option<u64>,
    endpoint_id: Option<String>,
}

struct ShareInfo {
    endpoint_id: String,
    dial: String,
    peer: String,
    digest: String,
}

struct RequestInfo {
    digest: String,
    counts: ImportCounts,
    peers: Vec<PeerResult>,
}

impl RequestInfo {
    fn count_peers(&self, status: PeerStatus) -> usize {
        self.peers
            .iter()
            .filter(|peer| peer.status == status)
            .count()
    }
}

#[derive(Default, serde::Serialize)]
struct ImportCounts {
    imported: usize,
    deduped: usize,
    quarantined: usize,
    superseded: usize,
    conflicts: usize,
}

impl ImportCounts {
    fn add(&mut self, counts: &Self) {
        self.imported += counts.imported;
        self.deduped += counts.deduped;
        self.quarantined += counts.quarantined;
        self.superseded += counts.superseded;
        self.conflicts += counts.conflicts;
    }

    fn is_empty(&self) -> bool {
        self.imported == 0
            && self.deduped == 0
            && self.quarantined == 0
            && self.superseded == 0
            && self.conflicts == 0
    }
}

impl From<ImportSummary> for ImportCounts {
    fn from(summary: ImportSummary) -> Self {
        Self {
            imported: summary.imported,
            deduped: summary.deduped,
            quarantined: summary.quarantined,
            superseded: summary.superseded,
            conflicts: summary.conflicts,
        }
    }
}

#[derive(PartialEq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
enum PeerStatus {
    Ok,
    Empty,
    Error,
}

#[derive(serde::Serialize)]
struct PeerResult {
    endpoint_id: String,
    status: PeerStatus,
    #[serde(flatten)]
    counts: ImportCounts,
    #[serde(skip_serializing_if = "Option::is_none")]
    digest: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

impl PeerResult {
    fn new(target: &EndpointAddr) -> Self {
        Self {
            endpoint_id: target.id.to_string(),
            status: PeerStatus::Empty,
            counts: ImportCounts::default(),
            digest: None,
            error: None,
        }
    }

    fn fail(&mut self, error: String) {
        self.status = PeerStatus::Error;
        self.error = Some(error);
    }
}

struct SessionOpts {
    bind: Option<SocketAddrV4>,
    mdns: bool,
    map_ports: bool,
    relays: Vec<RelayUrl>,
}

impl SessionOpts {
    fn relay_mode(&self) -> BusRelay {
        if self.relays.is_empty() {
            BusRelay::Disabled
        } else {
            BusRelay::Custom(self.relays.iter().cloned().collect())
        }
    }
}

#[derive(serde::Serialize, serde::Deserialize)]
struct StateFile {
    kimetsu_network: u32,
    role: String,
    group: String,
    admin_public: String,
    #[serde(default)]
    admin_secret: Option<String>,
    endpoint_secret: String,
    signer_secret: String,
    roster: String,
}

pub(crate) fn run(command: NetworkCommand) -> Result<(), String> {
    match command {
        NetworkCommand::Invite(args) => cmd_invite(args),
        NetworkCommand::Join(args) => cmd_join(args),
        NetworkCommand::Status(args) => cmd_status(args),
        NetworkCommand::Leave(args) => cmd_leave(args),
        NetworkCommand::Remove(args) => cmd_remove(args),
        NetworkCommand::Share(args) => cmd_share(args),
        NetworkCommand::Sync(args) => sync::run(args),
        NetworkCommand::Request(args) => cmd_request(args),
        NetworkCommand::Conflicts(args) => cmd_conflicts(args),
    }
}

pub(crate) fn mcp_tools() -> Vec<kimetsu_chat::mcp_server::McpToolExtension> {
    vec![
        kimetsu_chat::mcp_server::McpToolExtension {
            name: "kimetsu_network_status",
            writes: false,
            definition: json!({
                "name": "kimetsu_network_status",
                "description": "Local network membership and the workspace's last automatic sync results. Does not listen, discover peers, or contact a relay.",
                "inputSchema": { "type": "object", "properties": {} }
            }),
            call: mcp_status,
        },
        kimetsu_chat::mcp_server::McpToolExtension {
            name: "kimetsu_network_conflicts",
            writes: false,
            definition: json!({
                "name": "kimetsu_network_conflicts",
                "description": "Inspect recorded competing memory replacements, their authors, and the current winner. Does not contact peers.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "limit": { "type": "integer", "minimum": 0, "default": 50 }
                    }
                }
            }),
            call: mcp_conflicts,
        },
        kimetsu_chat::mcp_server::McpToolExtension {
            name: "kimetsu_network_request",
            writes: true,
            definition: json!({
                "name": "kimetsu_network_request",
                "description": "Fetch repo memories a peer is sharing. Verifies the pack signature before any write. Refuses packs that are not scoped to repo. Does nothing and opens no socket when this machine has not joined. Router port mapping stays off unless map_ports is true.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "peer": { "type": "string", "description": "endpoint-id@host:port from kimetsu network share (or endpoint-id when a relay is configured)" },
                        "peers": { "type": "array", "items": { "type": "string" }, "description": "List of peers in the same format as peer" },
                        "relay": { "type": "string", "description": "Operator-managed HTTP(S) relay URL for cross-subnet connections. Off by default." },
                        "relays": { "type": "array", "items": { "type": "string" }, "description": "List of operator-managed HTTP(S) relay URLs." },
                        "all_peers": { "type": "boolean", "description": "Pull from all eligible peers and report each result. Default false." },
                        "discover": { "type": "boolean", "description": "Look for roster peers on the local network. Default false." },
                        "map_ports": { "type": "boolean", "description": "Ask the router to open a UDP port. Default false." }
                    }
                }
            }),
            call: mcp_request,
        },
    ]
}

fn mcp_status(workspace: &Path, _arguments: &Value) -> Result<Value, String> {
    let dir = state_dir(None)?;
    let report = status_of(&dir)?;
    Ok(workspace_status_json(&report, workspace))
}

fn mcp_conflicts(workspace: &Path, arguments: &Value) -> Result<Value, String> {
    let limit = match arguments.get("limit") {
        None => 50,
        Some(value) => value
            .as_u64()
            .and_then(|limit| usize::try_from(limit).ok())
            .ok_or("limit must be a non-negative integer")?,
    };
    Ok(conflicts_json(&read_conflicts(workspace, limit)?))
}

fn mcp_request(workspace: &Path, arguments: &Value) -> Result<Value, String> {
    let mut peers: Vec<_> = arguments
        .get("peer")
        .and_then(Value::as_str)
        .map(str::to_string)
        .into_iter()
        .collect();
    if let Some(value) = arguments.get("peers") {
        let values = value
            .as_array()
            .ok_or("peers must be an array of strings")?;
        for value in values {
            peers.push(
                value
                    .as_str()
                    .ok_or("peers must be an array of strings")?
                    .to_string(),
            );
        }
    }
    let all_peers = arguments
        .get("all_peers")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let discover = arguments
        .get("discover")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let map_ports = arguments
        .get("map_ports")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let relays = mcp_relays(arguments)?;
    if peers.is_empty() && !discover && relays.is_empty() {
        return Err(
            "pass peer (endpoint-id@host:port) or discover:true. Nothing was contacted.".into(),
        );
    }
    let dir = state_dir(None)?;
    if !state_path(&dir).exists() {
        return Err("not on a network. Run `kimetsu network join`. Nothing was contacted.".into());
    }
    let info = block_on(request(
        &dir,
        workspace,
        &peers,
        all_peers,
        &SessionOpts {
            bind: None,
            mdns: discover,
            map_ports,
            relays,
        },
    ))?;
    Ok(request_json(&info))
}

fn mcp_relays(arguments: &Value) -> Result<Vec<RelayUrl>, String> {
    let mut relays = Vec::new();
    if let Some(value) = arguments.get("relay") {
        relays.push(parse_relay_url(
            value.as_str().ok_or("relay must be a string")?,
        )?);
    }
    if let Some(value) = arguments.get("relays") {
        for value in value
            .as_array()
            .ok_or("relays must be an array of strings")?
        {
            relays.push(parse_relay_url(
                value.as_str().ok_or("relays must be an array of strings")?,
            )?);
        }
    }
    Ok(relays)
}

fn cmd_invite(args: NetworkInviteArgs) -> Result<(), String> {
    let dir = state_dir(args.state_dir.as_deref())?;
    let issued = invite(&dir, &args.name)?;
    if args.json {
        println!(
            "{}",
            json!({
                "code": issued.code,
                "group": issued.group,
                "listening": false,
            })
        );
    } else {
        eprintln!("Anyone with this code can join and exchange repo memories.");
        eprintln!("It does not include your admin key. Kimetsu is not listening.");
        eprintln!("When you want to send memories, run: kimetsu network share");
        println!("{}", issued.code);
    }
    Ok(())
}

fn cmd_join(args: NetworkJoinArgs) -> Result<(), String> {
    let dir = state_dir(args.state_dir.as_deref())?;
    let code = match args.code {
        Some(code) => code,
        None => {
            let stdin = io::stdin();
            let prompted = stdin
                .is_terminal()
                .then(|| rpassword::prompt_password("Network join code: "));
            read_join_code(prompted, stdin.lock())?
        }
    };
    let group = join(&dir, code.trim())?;
    if args.json {
        println!(
            "{}",
            json!({ "joined": true, "group": group, "listening": false })
        );
    } else {
        println!("Joined \"{group}\". Repo memories only. Kimetsu is not listening.");
        println!("Run `kimetsu network share` to send, or `kimetsu network request` to fetch.");
    }
    Ok(())
}

fn read_join_code(
    prompted: Option<io::Result<String>>,
    input: impl BufRead,
) -> Result<String, String> {
    if let Some(result) = prompted {
        match result {
            Ok(code) => return Ok(code),
            Err(err) if hidden_join_input_unavailable(&err) => eprintln!(
                "Hidden input unavailable. Enter the network join code (input may be visible):"
            ),
            Err(err) if err.kind() == io::ErrorKind::UnexpectedEof => {
                return Err("network join code input canceled".into());
            }
            Err(err) => return Err(format!("could not read the network join code: {err}")),
        }
    }
    const MAX_JOIN_CODE_BYTES: u64 = 256 * 1024;
    let mut code = String::new();
    input
        .take(MAX_JOIN_CODE_BYTES + 1)
        .read_line(&mut code)
        .map_err(|err| format!("could not read the network join code: {err}"))?;
    if code.len() as u64 > MAX_JOIN_CODE_BYTES {
        return Err("network join code is too long".into());
    }
    Ok(code)
}

fn hidden_join_input_unavailable(err: &io::Error) -> bool {
    if matches!(
        err.kind(),
        io::ErrorKind::NotFound | io::ErrorKind::Unsupported
    ) {
        return true;
    }
    #[cfg(unix)]
    if err.raw_os_error() == Some(libc::ENXIO) {
        return true;
    }
    #[cfg(windows)]
    if err.raw_os_error() == Some(windows_sys::Win32::Foundation::ERROR_INVALID_HANDLE as i32) {
        return true;
    }
    false
}

fn cmd_status(args: NetworkStatusArgs) -> Result<(), String> {
    let dir = state_dir(args.state_dir.as_deref())?;
    let report = status_of(&dir)?;
    let workspace = args.workspace.as_deref().unwrap_or_else(|| Path::new("."));
    if args.json {
        println!("{}", workspace_status_json(&report, workspace));
    } else if report.joined {
        println!(
            "Peer network: joined \"{}\" ({}). This command does not use the network.",
            report.group.as_deref().unwrap_or("network"),
            report.role.as_deref().unwrap_or("member"),
        );
        println!(
            "Run `kimetsu network share` to send repo memories, or `kimetsu network request` to fetch them."
        );
        if let Some(sync) = sync::status(workspace, report.endpoint_id.as_deref()) {
            sync.print();
        } else {
            println!("No workspace sync history. Run `kimetsu network sync` to opt in.");
        }
    } else {
        println!("Peer network: not joined. Nothing is listening.");
        println!(
            "Create a code with `kimetsu network invite`, or join one with `kimetsu network join`."
        );
    }
    Ok(())
}

fn cmd_leave(args: NetworkStateArgs) -> Result<(), String> {
    let dir = state_dir(args.state_dir.as_deref())?;
    let removed = leave(&dir)?;
    if removed {
        println!("Left the network. Nothing is listening.");
    } else {
        println!("Not on a network. Nothing is listening.");
    }
    Ok(())
}

fn cmd_remove(args: NetworkRemoveArgs) -> Result<(), String> {
    let dir = state_dir(args.state_dir.as_deref())?;
    let endpoint_id = args
        .endpoint_id
        .parse()
        .map_err(|err| format!("invalid endpoint ID {:?}: {err}", args.endpoint_id))?;
    let roster = remove(&dir, endpoint_id)?;
    if args.json {
        println!(
            "{}",
            json!({
                "removed": endpoint_id.to_string(),
                "group": roster.group(),
                "generation": roster.generation(),
                "remaining": roster.endpoints().len(),
                "listening": false,
            })
        );
    } else {
        println!(
            "Removed {endpoint_id} from \"{}\" (generation {}, {} remaining). Nothing was contacted.",
            roster.group(),
            roster.generation(),
            roster.endpoints().len()
        );
    }
    Ok(())
}

fn cmd_share(args: NetworkShareArgs) -> Result<(), String> {
    let dir = state_dir(args.state_dir.as_deref())?;
    let workspace = args.workspace.unwrap_or_else(|| PathBuf::from("."));
    let session = session_opts(
        args.bind.as_deref(),
        args.no_mdns,
        args.map_ports,
        &args.relay,
    )?;
    block_on(share(
        &dir,
        &workspace,
        &session,
        &args.recipient,
        args.ready_file.as_deref(),
        Duration::from_secs(u64::from(args.refresh_interval)),
    ))
}

fn cmd_request(args: NetworkRequestArgs) -> Result<(), String> {
    let dir = state_dir(args.state_dir.as_deref())?;
    let workspace = args.workspace.unwrap_or_else(|| PathBuf::from("."));
    let session = session_opts(
        args.bind.as_deref(),
        args.no_mdns,
        args.map_ports,
        &args.relay,
    )?;
    let info = block_on(request(
        &dir,
        &workspace,
        &args.peer,
        args.all_peers,
        &session,
    ))?;
    if args.json {
        println!("{}", request_json(&info));
    } else {
        println!(
            "Verified the signature. Imported {}, already had {}, quarantined {}.",
            info.counts.imported, info.counts.deduped, info.counts.quarantined
        );
        if info.peers.len() > 1 {
            let empty = info.count_peers(PeerStatus::Empty);
            let failed = info.count_peers(PeerStatus::Error);
            println!(
                "Peers contacted: {} ({} succeeded, {empty} empty, {failed} failed).",
                info.peers.len(),
                info.count_peers(PeerStatus::Ok)
            );
        }
        if info.counts.quarantined > 0 {
            println!("Quarantined memories stay out of retrieval until you accept them.");
        }
        if info.counts.conflicts > 0 {
            println!("Inspect competing replacements with `kimetsu network conflicts`.");
        }
        println!("Nothing is listening now.");
    }
    Ok(())
}

fn cmd_conflicts(args: NetworkConflictsArgs) -> Result<(), String> {
    let workspace = args.workspace.as_deref().unwrap_or_else(|| Path::new("."));
    let conflicts = read_conflicts(workspace, args.limit)?;
    if args.json {
        println!("{}", conflicts_json(&conflicts));
    } else if conflicts.is_empty() {
        println!("No peer conflicts.");
    } else {
        for conflict in conflicts {
            println!("Competing replacements for: {}", conflict.predecessor_text);
            for replacement in conflict.replacements {
                let author = if let Some(peer) = replacement.peer {
                    format!("peer {peer}")
                } else if let Some(signer) = replacement.signer {
                    let short: String = signer.chars().take(12).collect();
                    format!("signer {short}")
                } else if replacement.origin == "peer" {
                    "unknown peer".to_string()
                } else {
                    "local".to_string()
                };
                let winner = if replacement.won { " (winner)" } else { "" };
                println!(
                    "  - {} — {author}, HLC {}{winner}",
                    replacement
                        .text
                        .as_deref()
                        .unwrap_or(&replacement.memory_id),
                    replacement.hlc.as_deref().unwrap_or("unknown")
                );
            }
        }
    }
    Ok(())
}

fn read_conflicts(workspace: &Path, limit: usize) -> Result<Vec<SyncConflict>, String> {
    let (_, _, conn) =
        kimetsu_brain::project::load_project_readonly(workspace).map_err(|err| err.to_string())?;
    list_sync_conflicts(&conn, limit).map_err(|err| err.to_string())
}

fn conflicts_json(conflicts: &[SyncConflict]) -> Value {
    json!({ "count": conflicts.len(), "conflicts": conflicts })
}

fn session_opts(
    bind: Option<&str>,
    no_mdns: bool,
    map_ports: bool,
    relays: &[String],
) -> Result<SessionOpts, String> {
    Ok(SessionOpts {
        bind: bind.map(parse_bind).transpose()?,
        mdns: !no_mdns,
        map_ports,
        relays: relays
            .iter()
            .map(|raw| parse_relay_url(raw))
            .collect::<Result<_, _>>()?,
    })
}

fn parse_relay_url(raw: &str) -> Result<RelayUrl, String> {
    let url: RelayUrl = raw
        .parse()
        .map_err(|err| format!("invalid relay URL: {err}"))?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err("relay URL must use http or https".into());
    }
    if !matches!(url.path(), "" | "/") || url.query().is_some() || url.fragment().is_some() {
        return Err(
            "relay URL must not include a path prefix, query, or fragment; mount the relay at the origin root"
                .into(),
        );
    }
    Ok(url)
}

fn parse_bind(raw: &str) -> Result<SocketAddrV4, String> {
    let addr: SocketAddr = raw.parse().map_err(|err| format!("--bind {raw}: {err}"))?;
    match addr {
        SocketAddr::V4(v4) => Ok(v4),
        SocketAddr::V6(_) => Err("--bind is an IPv4 address, for example 127.0.0.1:0".into()),
    }
}

fn invite(dir: &Path, name: &str) -> Result<Issued, String> {
    if state_path(dir).exists() {
        let mut state = load_state(dir)?;
        if state.role != "founder" {
            return Err(
                "only the person who created the network can invite. Nothing was contacted.".into(),
            );
        }
        let admin_secret = state
            .admin_secret
            .clone()
            .ok_or("the admin key is missing from this network")?;
        let admin = RosterAdmin::from_secret_bytes(decode_hex_32(&admin_secret)?);
        let current = SignedRoster::open(&state.roster, &state.admin_public)?;
        let issued = issue_slot(&admin, &current, &admin_secret)?;
        state.roster = issued.roster_document.clone();
        save_state(dir, &state)?;
        trust_signer(dir, &issued.signer_public)?;
        return Ok(Issued {
            code: issued.code,
            group: state.group,
        });
    }
    check_name(name)?;
    let admin_secret = random_secret()?;
    let admin = RosterAdmin::from_secret_bytes(admin_secret);
    let founder_key = kimetsu_bus::SecretKey::generate();
    let founder_signer = PackSigner::generate()?;
    let founder = RosterEndpoint::new(
        founder_key.public(),
        &[MountLevel::Repo],
        [founder_signer.public_key_hex()],
    )?;
    let genesis = SignedRoster::open(
        &admin.sign(name.trim(), &[founder])?,
        &admin.public_key_hex(),
    )?;
    let admin_hex_secret = encode_hex(&admin_secret);
    let issued = issue_slot(&admin, &genesis, &admin_hex_secret)?;
    let state = StateFile {
        kimetsu_network: 1,
        role: "founder".into(),
        group: name.trim().to_string(),
        admin_public: admin.public_key_hex(),
        admin_secret: Some(admin_hex_secret),
        endpoint_secret: encode_hex(&founder_key.to_bytes()),
        signer_secret: founder_signer.secret_key_hex(),
        roster: issued.roster_document,
    };
    save_state(dir, &state)?;
    trust_signer(dir, &founder_signer.public_key_hex())?;
    trust_signer(dir, &issued.signer_public)?;
    Ok(Issued {
        code: issued.code,
        group: state.group,
    })
}

struct Slot {
    code: String,
    roster_document: String,
    signer_public: String,
}

fn issue_slot(
    admin: &RosterAdmin,
    current: &SignedRoster,
    admin_secret_hex: &str,
) -> Result<Slot, String> {
    let guest_key = kimetsu_bus::SecretKey::generate();
    let guest_signer = PackSigner::generate()?;
    let guest = RosterEndpoint::new(
        guest_key.public(),
        &[MountLevel::Repo],
        [guest_signer.public_key_hex()],
    )?;
    let document = admin.invite(current, guest)?;
    let roster = SignedRoster::open(&document, &admin.public_key_hex())?;
    refuse_wider_than_repo(&roster)?;
    let code = encode_code(&json!({
        "v": 1,
        "admin": admin.public_key_hex(),
        "roster": roster.document(),
        "endpoint_secret": encode_hex(&guest_key.to_bytes()),
        "signer_secret": guest_signer.secret_key_hex(),
    }))?;
    if code.contains(admin_secret_hex) {
        return Err("refusing to put the admin key in a join code".into());
    }
    Ok(Slot {
        code,
        roster_document: roster.document().to_string(),
        signer_public: guest_signer.public_key_hex(),
    })
}

fn join(dir: &Path, code: &str) -> Result<String, String> {
    if state_path(dir).exists() {
        return Err("already on a network. Run `kimetsu network leave` first.".into());
    }
    let value = decode_code(code)?;
    if value.get("v").and_then(Value::as_u64) != Some(1) {
        return Err("this join code is from a newer kimetsu".into());
    }
    let admin = value
        .get("admin")
        .and_then(Value::as_str)
        .ok_or("join code is missing the admin key")?
        .to_string();
    let roster_json = value
        .get("roster")
        .and_then(Value::as_str)
        .ok_or("join code is missing the roster")?;
    let endpoint_secret = value
        .get("endpoint_secret")
        .and_then(Value::as_str)
        .ok_or("join code is missing the machine key")?
        .to_string();
    let signer_secret = value
        .get("signer_secret")
        .and_then(Value::as_str)
        .ok_or("join code is missing the signing key")?
        .to_string();
    let roster = SignedRoster::open(roster_json, &admin)?;
    if roster.admin_hex() != admin.to_ascii_lowercase() {
        return Err("join code admin key does not match the roster".into());
    }
    refuse_wider_than_repo(&roster)?;
    let endpoint_key = kimetsu_bus::SecretKey::from_bytes(&decode_hex_32(&endpoint_secret)?);
    if !roster.allows(endpoint_key.public()) {
        return Err("this code is not a member of its own roster".into());
    }
    let signer = PackSigner::from_secret_hex(&signer_secret)?;
    if !roster.may_publish_signer(endpoint_key.public(), &signer.public_key_hex()) {
        return Err("this code's signing key is not on the roster".into());
    }
    let state = StateFile {
        kimetsu_network: 1,
        role: "member".into(),
        group: roster.group().to_string(),
        admin_public: admin,
        admin_secret: None,
        endpoint_secret,
        signer_secret,
        roster: roster.document().to_string(),
    };
    save_state(dir, &state)?;
    for entry in roster.endpoints() {
        if entry.mounts == [MountLevel::Repo] {
            for public in &entry.signers {
                trust_signer(dir, public)?;
            }
        }
    }
    Ok(state.group)
}

fn status_of(dir: &Path) -> Result<StatusReport, String> {
    if !state_path(dir).exists() {
        return Ok(StatusReport {
            joined: false,
            group: None,
            role: None,
            generation: None,
            endpoint_id: None,
        });
    }
    let state = load_state(dir)?;
    let roster = SignedRoster::open(&state.roster, &state.admin_public)?;
    let endpoint_id = kimetsu_bus::SecretKey::from_bytes(&decode_hex_32(&state.endpoint_secret)?)
        .public()
        .to_string();
    Ok(StatusReport {
        joined: true,
        group: Some(state.group),
        role: Some(state.role),
        generation: Some(roster.generation()),
        endpoint_id: Some(endpoint_id),
    })
}

fn remove(dir: &Path, endpoint_id: EndpointId) -> Result<SignedRoster, String> {
    let mut state = load_state(dir)?;
    if state.role != "founder" {
        return Err("only the person who created the network can remove members".into());
    }
    let admin_secret = state
        .admin_secret
        .as_deref()
        .ok_or("the admin key is missing from this network")?;
    let local_id =
        kimetsu_bus::SecretKey::from_bytes(&decode_hex_32(&state.endpoint_secret)?).public();
    if endpoint_id == local_id {
        return Err("the founder cannot remove their own endpoint".into());
    }
    let admin = RosterAdmin::from_secret_bytes(decode_hex_32(admin_secret)?);
    let current = SignedRoster::open(&state.roster, &state.admin_public)?;
    let document = admin.remove(&current, endpoint_id)?;
    let roster = SignedRoster::open(&document, &state.admin_public)?;
    rebuild_roster_trust(dir, &roster)?;
    state.roster = document;
    save_state(dir, &state)?;
    write_secret_file(&dir.join("roster.json"), state.roster.as_bytes())?;
    Ok(roster)
}

fn leave(dir: &Path) -> Result<bool, String> {
    let existed = state_path(dir).exists();
    for name in ["state.json", "trust.json", "roster.json", "presence.json"] {
        let path = dir.join(name);
        if path.exists() {
            fs::remove_file(&path).map_err(|err| format!("remove {}: {err}", path.display()))?;
        }
    }
    if dir.exists()
        && dir
            .read_dir()
            .map(|mut d| d.next().is_none())
            .unwrap_or(false)
    {
        let _ = fs::remove_dir(dir);
    }
    Ok(existed)
}

async fn share(
    dir: &Path,
    workspace: &Path,
    session: &SessionOpts,
    recipients: &[String],
    ready_file: Option<&Path>,
    refresh_interval: Duration,
) -> Result<(), String> {
    let (_, config, conn) =
        kimetsu_brain::project::load_project(workspace).map_err(|err| err.to_string())?;
    let allowed_recipients = if recipients.is_empty() {
        config
            .network
            .recipients
            .as_deref()
            .map(|ids| parse_recipients(ids, "network.recipients"))
            .transpose()?
    } else {
        Some(parse_recipients(recipients, "--recipient")?)
    };
    let online = open_endpoint(dir, session).await?;
    online.endpoint.set_allowed_recipients(allowed_recipients);
    let mmap_size = conn
        .pragma_query_value(None, "mmap_size", |row| row.get::<_, i64>(0))
        .unwrap_or(0);
    let version = if refresh_interval.is_zero() {
        None
    } else {
        Some(repo_data_version(&conn)?)
    };
    let manifest = PackManifest {
        name: Some(online.state.group.clone()),
        version: Some("1".into()),
        description: Some("repo memories shared with the kimetsu network".into()),
        exported_at: None,
    };
    let mut contents = export_repo(&conn, mmap_size)?;
    let announcement = publish_repo(&online, &manifest, &contents)?;
    let dial = dial_socket(&online.endpoint)?;
    let mut info = ShareInfo {
        endpoint_id: online.endpoint.id().to_string(),
        dial: dial.to_string(),
        peer: format!("{}@{dial}", online.endpoint.id()),
        digest: announcement.digest,
    };
    if let Some(path) = ready_file {
        write_ready(path, &info, &session.relays)?;
    }
    println!("Sharing repo memories.");
    println!("peer: {}", info.peer);
    println!("digest: {}", info.digest);
    if session.relays.is_empty() {
        println!("Relay: off");
    } else {
        println!("endpoint-id: {}", info.endpoint_id);
        println!(
            "Relay: {}",
            session
                .relays
                .iter()
                .map(|url| url.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        );
    }
    println!(
        "Port mapping: {}. Press Ctrl-C to stop. Nothing listens after that.",
        if session.map_ports { "on" } else { "off" }
    );
    let _ = std::io::Write::flush(&mut std::io::stdout());
    if let Some(mut version) = version {
        let mut ready_needs_update = false;
        let stop = wait_for_stop();
        tokio::pin!(stop);
        let mut ticks = tokio::time::interval_at(
            tokio::time::Instant::now() + refresh_interval,
            refresh_interval,
        );
        ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                _ = &mut stop => break,
                _ = ticks.tick() => {
                    let updated = (|| -> Result<(), String> {
                        let next_version = repo_data_version(&conn)?;
                        if next_version != version {
                            let next = export_repo(&conn, mmap_size)?;
                            if next != contents {
                                let announcement = publish_repo(&online, &manifest, &next)?;
                                info.digest = announcement.digest;
                                contents = next;
                                ready_needs_update = ready_file.is_some();
                            }
                            version = next_version;
                        }
                        if ready_needs_update && let Some(path) = ready_file {
                            write_ready(path, &info, &session.relays)?;
                            ready_needs_update = false;
                        }
                        Ok(())
                    })();
                    if let Err(err) = updated {
                        eprintln!("Could not refresh shared repo memories: {err}");
                    }
                }
            }
        }
    } else {
        wait_for_stop().await;
    }
    let _ = absorb_roster_file(dir);
    online.endpoint.close().await;
    Ok(())
}

fn parse_recipients(ids: &[String], source: &str) -> Result<BTreeSet<EndpointId>, String> {
    ids.iter()
        .map(|id| {
            id.parse()
                .map_err(|err| format!("{source}: invalid endpoint ID {id:?}: {err}"))
        })
        .collect()
}

async fn request(
    dir: &Path,
    workspace: &Path,
    peers: &[String],
    all_peers: bool,
    session: &SessionOpts,
) -> Result<RequestInfo, String> {
    let online = open_endpoint(dir, session).await?;
    let targets = dial_targets(online.endpoint.id(), &online.state, peers, session)?;
    let multi = all_peers || peers.len() > 1;
    let mut grants = MountGrants::default();
    grants.allow_write(MountLevel::Repo);
    let destination = PullDestination {
        workspace,
        grants,
        trust: load_trust(dir)?,
    };
    let (endpoint, results) = if multi {
        request_many(online.endpoint, targets, &destination).await
    } else {
        let mut results = Vec::new();
        for target in targets {
            let announcements = exchange_announcements(&online.endpoint, &target).await;
            let result = destination
                .import_peer(&online.endpoint, &target, announcements, false)
                .await;
            let succeeded = result.status == PeerStatus::Ok;
            results.push(result);
            if succeeded {
                break;
            }
        }
        (online.endpoint, results)
    };
    let _ = absorb_roster_file(dir);
    endpoint.close().await;

    if !results.iter().any(|peer| peer.status == PeerStatus::Ok) {
        if !multi {
            return Err(results
                .into_iter()
                .next_back()
                .and_then(|peer| peer.error)
                .unwrap_or_else(|| "peer is not sharing a repo pack".into()));
        }
        let details = results
            .iter()
            .map(|peer| {
                format!(
                    "{}: {}",
                    peer.endpoint_id,
                    peer.error
                        .as_deref()
                        .unwrap_or("peer is not sharing any repo memories")
                )
            })
            .collect::<Vec<_>>()
            .join("; ");
        return Err(format!("no peer supplied a repo pack: {details}"));
    }

    let mut counts = ImportCounts::default();
    let mut digest = String::new();
    for peer in &results {
        counts.add(&peer.counts);
        if let Some(value) = &peer.digest {
            digest = value.clone();
        }
    }
    Ok(RequestInfo {
        digest,
        counts,
        peers: results,
    })
}

struct PullDestination<'a> {
    workspace: &'a Path,
    grants: MountGrants,
    trust: TrustStore,
}

impl PullDestination<'_> {
    async fn import_peer(
        &self,
        endpoint: &BusEndpoint,
        target: &EndpointAddr,
        announcements: Result<Vec<Announcement>, String>,
        multi: bool,
    ) -> PeerResult {
        let mut result = PeerResult::new(target);
        let mut announcements = match announcements {
            Ok(announcements) => announcements,
            Err(error) => {
                result.fail(error);
                return result;
            }
        };
        let mut retry = true;
        'announcements: loop {
            for item in std::mem::take(&mut announcements)
                .into_iter()
                .filter(|item| repo_only(&item.scopes))
            {
                let fetch = endpoint.request_announced_repo_pack(
                    PackRequest {
                        peer: target.clone(),
                        digest: item.digest.clone(),
                        destination: MountLevel::Repo,
                        grants: self.grants.clone(),
                        trust: self.trust.clone(),
                        brain: self.workspace.to_path_buf(),
                    },
                    &item,
                );
                let imported = if multi {
                    tokio::time::timeout(PEER_TIMEOUT, fetch)
                        .await
                        .unwrap_or_else(
                            |_| Err("timed out requesting a pack from that peer".into()),
                        )
                } else {
                    fetch.await
                };
                match imported {
                    Ok(summary) => {
                        let counts = ImportCounts::from(summary);
                        if !multi || !counts.is_empty() {
                            result.status = PeerStatus::Ok;
                            result.digest = Some(item.digest);
                        }
                        result.counts.add(&counts);
                    }
                    Err(error) => {
                        // A live publisher can replace its snapshot between the
                        // announcement and fetch streams. Retry only before import.
                        if retry
                            && result.status == PeerStatus::Empty
                            && error == "peer rejected request_pack: digest is not announced"
                        {
                            retry = false;
                            match exchange_announcements(endpoint, target).await {
                                Ok(updated)
                                    if updated.iter().any(|next| {
                                        repo_only(&next.scopes) && next.digest != item.digest
                                    }) =>
                                {
                                    announcements = updated;
                                    continue 'announcements;
                                }
                                _ => {}
                            }
                        }
                        result.fail(error);
                        break;
                    }
                }
            }
            break;
        }
        result
    }
}

async fn exchange_announcements(
    endpoint: &BusEndpoint,
    target: &EndpointAddr,
) -> Result<Vec<Announcement>, String> {
    tokio::time::timeout(
        PEER_TIMEOUT,
        endpoint.exchange_announcements(target.clone()),
    )
    .await
    .unwrap_or_else(|_| Err("timed out contacting that peer".into()))
}

async fn request_many(
    endpoint: BusEndpoint,
    targets: Vec<EndpointAddr>,
    destination: &PullDestination<'_>,
) -> (BusEndpoint, Vec<PeerResult>) {
    let endpoint = Arc::new(endpoint);
    let mut results: Vec<_> = targets.iter().map(|_| None).collect();
    let _: Result<(), std::convert::Infallible> = pull_batch(
        &endpoint,
        &targets,
        destination,
        PEER_TIMEOUT,
        |index, result| {
            results[index] = Some(result);
            Ok(())
        },
    )
    .await;
    (
        Arc::into_inner(endpoint).expect("all announcement tasks have joined"),
        results
            .into_iter()
            .zip(&targets)
            .map(|(result, target)| {
                result.unwrap_or_else(|| {
                    let mut peer = PeerResult::new(target);
                    peer.fail("announcement task did not finish".into());
                    peer
                })
            })
            .collect(),
    )
}

async fn pull_batch<E>(
    endpoint: &Arc<BusEndpoint>,
    targets: &[EndpointAddr],
    destination: &PullDestination<'_>,
    contact_timeout: Duration,
    mut complete: impl FnMut(usize, PeerResult) -> Result<(), E>,
) -> Result<(), E> {
    let mut tasks = tokio::task::JoinSet::new();
    for (index, target) in targets.iter().cloned().enumerate() {
        let endpoint = Arc::clone(endpoint);
        tasks.spawn(async move {
            let announcements =
                tokio::time::timeout(contact_timeout, endpoint.exchange_announcements(target))
                    .await
                    .unwrap_or_else(|_| Err("timed out contacting that peer".into()));
            (index, announcements)
        });
    }

    while let Some(task) = tasks.join_next().await {
        if let Ok((index, announcements)) = task {
            complete(
                index,
                destination
                    .import_peer(endpoint, &targets[index], announcements, true)
                    .await,
            )?;
        }
    }
    Ok(())
}

fn repo_only(scopes: &[String]) -> bool {
    !scopes.is_empty() && scopes.iter().all(|scope| scope == "repo")
}

fn dial_targets(
    me: EndpointId,
    state: &StateFile,
    peers: &[String],
    session: &SessionOpts,
) -> Result<Vec<EndpointAddr>, String> {
    if !peers.is_empty() {
        let mut seen = HashSet::new();
        let mut targets = Vec::new();
        for peer in peers {
            let target = parse_peer(peer, &session.relays)?;
            if seen.insert(target.id) {
                targets.push(target);
            }
        }
        return Ok(targets);
    }
    if !session.mdns && session.relays.is_empty() {
        return Err(
            "pass --peer <endpoint-id>@host:port. Discovery is off, and nothing was contacted before this check."
                .into(),
        );
    }
    let roster = SignedRoster::open(&state.roster, &state.admin_public)?;
    let others: Vec<_> = roster
        .endpoints()
        .iter()
        .map(|entry| entry.endpoint_id)
        .filter(|id| *id != me)
        .map(|id| with_relays(EndpointAddr::new(id), &session.relays))
        .collect();
    if others.is_empty() {
        return Err("nobody else is on this network yet".into());
    }
    Ok(others)
}

fn parse_peer(raw: &str, relays: &[RelayUrl]) -> Result<EndpointAddr, String> {
    let raw = raw.trim();
    let (id, addr) = match raw.rsplit_once('@') {
        Some((id, addr)) => (id, Some(addr)),
        None if !relays.is_empty() => (raw, None),
        None => return Err(
            "peer should look like <endpoint-id>@host:port, the line `kimetsu network share` prints"
                .into(),
        ),
    };
    let id = id.parse().map_err(|err| format!("endpoint id: {err}"))?;
    let mut target = EndpointAddr::new(id);
    if let Some(addr) = addr {
        target = target.with_ip_addr(addr.parse().map_err(|err| format!("peer address: {err}"))?);
    }
    Ok(with_relays(target, relays))
}

fn with_relays(target: EndpointAddr, relays: &[RelayUrl]) -> EndpointAddr {
    relays
        .iter()
        .fold(target, |target, url| target.with_relay_url(url.clone()))
}

struct Online {
    endpoint: BusEndpoint,
    state: StateFile,
    signer: PackSigner,
}

async fn open_endpoint(dir: &Path, session: &SessionOpts) -> Result<Online, String> {
    absorb_roster_file(dir)?;
    let state = load_state(dir)?;
    let secret = kimetsu_bus::SecretKey::from_bytes(&decode_hex_32(&state.endpoint_secret)?);
    let roster = SignedRoster::open(&state.roster, &state.admin_public)?;
    if !roster.allows(secret.public()) {
        return Err("this machine was removed from the network".into());
    }
    write_secret_file(&dir.join("roster.json"), state.roster.as_bytes())?;
    ENDPOINT_BINDS.fetch_add(1, Ordering::SeqCst);
    let endpoint = BusEndpoint::bind(EndpointConfig {
        secret_key: secret,
        roster,
        relay: session.relay_mode(),
        mdns: session.mdns,
        insecure_relay_tls: false,
        presence_path: dir.join("presence.json"),
        roster_path: Some(dir.join("roster.json")),
        bind_v4: session.bind,
        map_ports: session.map_ports,
    })
    .await?;
    if !session.relays.is_empty()
        && tokio::time::timeout(PEER_TIMEOUT, endpoint.online())
            .await
            .is_err()
    {
        endpoint.close().await;
        return Err("timed out waiting for a connection to a configured relay".into());
    }
    let signer = PackSigner::from_secret_hex(&state.signer_secret)?;
    Ok(Online {
        endpoint,
        state,
        signer,
    })
}

fn repo_data_version(conn: &rusqlite::Connection) -> Result<i64, String> {
    conn.query_row("PRAGMA data_version", [], |row| row.get(0))
        .map_err(|err| err.to_string())
}

fn export_repo(conn: &rusqlite::Connection, mmap_size: i64) -> Result<SignedPackContents, String> {
    let _ = conn.pragma_update(None, "mmap_size", mmap_size);
    let export = prepare_signed_pack(
        conn,
        &MountGrants::repo_read_only(),
        MountLevel::Repo,
        false,
        false,
        true,
    );
    // The connection stays open for data_version, not for its snapshot pages.
    let _ = conn.pragma_update(None, "mmap_size", 0);
    let _ = conn.release_memory();
    let (contents, scrub) = export.map_err(|err| err.to_string())?;
    if !scrub.is_clean() {
        return Err(format!(
            "refusing to share: the security scrub found {}. Fix those memories, then try again.",
            scrub.summary()
        ));
    }
    Ok(contents)
}

fn publish_repo(
    online: &Online,
    manifest: &PackManifest,
    contents: &SignedPackContents,
) -> Result<Announcement, String> {
    let gzip = contents
        .seal(manifest, &online.signer)
        .map_err(|err| err.to_string())?;
    online
        .endpoint
        .replace_published_pack(&gzip, &online.signer)
}

fn dial_socket(endpoint: &BusEndpoint) -> Result<SocketAddr, String> {
    let sockets = endpoint.bound_sockets();
    let socket = sockets
        .iter()
        .copied()
        .find(|socket| socket.is_ipv4() && !socket.ip().is_unspecified())
        .or_else(|| sockets.iter().copied().find(|socket| socket.is_ipv4()))
        .ok_or_else(|| "endpoint has no IPv4 socket".to_string())?;
    Ok(match socket {
        SocketAddr::V4(addr) if addr.ip().is_unspecified() => {
            SocketAddr::from((Ipv4Addr::LOCALHOST, addr.port()))
        }
        other => other,
    })
}

fn write_ready(path: &Path, info: &ShareInfo, relays: &[RelayUrl]) -> Result<(), String> {
    let mut ready = json!({
        "endpoint_id": info.endpoint_id,
        "dial": info.dial,
        "peer": info.peer,
        "digest": info.digest,
        "listening": true,
    });
    if !relays.is_empty() {
        ready["relays"] = json!(relays);
    }
    let body = serde_json::to_vec_pretty(&ready).map_err(|err| err.to_string())?;
    if let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        fs::create_dir_all(parent).map_err(|err| format!("{}: {err}", parent.display()))?;
        tighten(parent.to_path_buf())?;
    }
    write_atomic(path, &body)
}

fn write_atomic(path: &Path, body: &[u8]) -> Result<(), String> {
    use std::io::Write;

    let tmp = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
        .join(format!(".kimetsu-network-{}.tmp", ulid::Ulid::new()));
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options
        .open(&tmp)
        .map_err(|err| format!("{}: {err}", tmp.display()))?;
    let written = file
        .write_all(body)
        .and_then(|()| file.flush())
        .and_then(|()| file.sync_all());
    drop(file);
    let result = written.and_then(|()| fs::rename(&tmp, path));
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result.map_err(|err| format!("{}: {err}", path.display()))
}

fn absorb_roster_file(dir: &Path) -> Result<(), String> {
    let path = dir.join("roster.json");
    let Ok(raw) = fs::read_to_string(&path) else {
        return Ok(());
    };
    let mut state = load_state(dir)?;
    let current = SignedRoster::open(&state.roster, &state.admin_public)?;
    let Ok(incoming) = SignedRoster::open(&raw, &state.admin_public) else {
        return Ok(());
    };
    if !matches!(
        current.compare(&incoming),
        kimetsu_bus::RosterSupersede::IncomingWins
    ) {
        return Ok(());
    }
    refuse_wider_than_repo(&incoming)?;
    state.roster = incoming.document().to_string();
    state.group = incoming.group().to_string();
    if current
        .endpoints()
        .iter()
        .any(|entry| !incoming.allows(entry.endpoint_id))
    {
        rebuild_roster_trust(dir, &incoming)?;
        return save_state(dir, &state);
    }
    save_state(dir, &state)?;
    for entry in incoming.endpoints() {
        if entry.mounts.iter().all(|mount| *mount == MountLevel::Repo) {
            for public in &entry.signers {
                trust_signer(dir, public)?;
            }
        }
    }
    Ok(())
}

async fn wait_for_stop() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        if let Ok(mut terminate) = signal(SignalKind::terminate()) {
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {}
                _ = terminate.recv() => {}
            }
            return;
        }
    }
    let _ = tokio::signal::ctrl_c().await;
}

fn refuse_wider_than_repo(roster: &SignedRoster) -> Result<(), String> {
    for entry in roster.endpoints() {
        if entry.mounts.iter().any(|mount| *mount != MountLevel::Repo) {
            return Err(
                "this network shares more than the repo brain. Kimetsu will not join it.".into(),
            );
        }
    }
    Ok(())
}

fn check_name(name: &str) -> Result<(), String> {
    let name = name.trim();
    if name.is_empty() || name.len() > 64 {
        return Err("network name must be 1 to 64 characters".into());
    }
    if !name
        .chars()
        .all(|ch| ch.is_ascii_alphanumeric() || ch == '-' || ch == '_')
    {
        return Err("network name can use letters, numbers, '-' and '_'".into());
    }
    Ok(())
}

fn trust_signer(dir: &Path, public_hex: &str) -> Result<(), String> {
    let path = dir.join("trust.json");
    let mut store = if path.exists() {
        TrustStore::load(&path)?
    } else {
        TrustStore::empty()
    };
    store.allow(public_hex, &[MountLevel::Repo])?;
    store.save(&path)?;
    tighten(path)
}

fn rebuild_roster_trust(dir: &Path, roster: &SignedRoster) -> Result<(), String> {
    refuse_wider_than_repo(roster)?;
    let mut store = TrustStore::empty();
    for entry in roster.endpoints() {
        for public in &entry.signers {
            store.allow(public, &[MountLevel::Repo])?;
        }
    }
    let path = dir.join("trust.json");
    store.save(&path)?;
    tighten(path)
}

fn load_trust(dir: &Path) -> Result<TrustStore, String> {
    let path = dir.join("trust.json");
    if path.exists() {
        TrustStore::load(&path)
    } else {
        Ok(TrustStore::empty())
    }
}

fn state_dir(flag: Option<&Path>) -> Result<PathBuf, String> {
    if let Some(path) = flag {
        return Ok(path.to_path_buf());
    }
    if let Some(env) = std::env::var_os("KIMETSU_NETWORK_DIR")
        && !env.is_empty()
    {
        return Ok(PathBuf::from(env));
    }
    kimetsu_core::paths::user_kimetsu_dir()
        .map(|dir| dir.join("network"))
        .ok_or_else(|| "no home directory for network state. Pass --state-dir.".into())
}

fn state_path(dir: &Path) -> PathBuf {
    dir.join("state.json")
}

fn load_state(dir: &Path) -> Result<StateFile, String> {
    let raw = fs::read_to_string(state_path(dir))
        .map_err(|err| format!("not on a network ({err}). Run `kimetsu network join` first."))?;
    let state: StateFile =
        serde_json::from_str(&raw).map_err(|err| format!("network state: {err}"))?;
    if state.kimetsu_network != 1 {
        return Err("this network state is from a newer kimetsu".into());
    }
    Ok(state)
}

fn save_state(dir: &Path, state: &StateFile) -> Result<(), String> {
    let body = serde_json::to_vec_pretty(state).map_err(|err| err.to_string())?;
    write_secret_file(&state_path(dir), &body)
}

fn write_secret_file(path: &Path, bytes: &[u8]) -> Result<(), String> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent).map_err(|err| format!("{}: {err}", parent.display()))?;
        tighten(parent.to_path_buf())?;
    }
    write_atomic(path, bytes)
}

fn tighten(path: PathBuf) -> Result<(), String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = if path.is_dir() { 0o700 } else { 0o600 };
        fs::set_permissions(&path, fs::Permissions::from_mode(mode))
            .map_err(|err| format!("{}: {err}", path.display()))?;
    }
    #[cfg(not(unix))]
    {
        let _ = path;
    }
    Ok(())
}

fn encode_code(value: &Value) -> Result<String, String> {
    let json = serde_json::to_vec(value).map_err(|err| err.to_string())?;
    Ok(format!(
        "knet1.{}",
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(json)
    ))
}

fn decode_code(code: &str) -> Result<Value, String> {
    let payload = code
        .trim()
        .strip_prefix("knet1.")
        .ok_or("join code should start with knet1.")?;
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(payload)
        .map_err(|_| "join code is not valid. Copy the whole line.".to_string())?;
    serde_json::from_slice(&bytes)
        .map_err(|_| "join code is not valid. Copy the whole line.".to_string())
}

fn random_secret() -> Result<[u8; 32], String> {
    decode_hex_32(&PackSigner::generate()?.secret_key_hex())
}

fn encode_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0xf) as usize] as char);
    }
    out
}

fn decode_hex_32(text: &str) -> Result<[u8; 32], String> {
    let text = text.trim();
    if text.len() != 64 || !text.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err("expected 64 hex characters".into());
    }
    let mut out = [0u8; 32];
    for (index, chunk) in text.as_bytes().chunks(2).enumerate() {
        let digits = std::str::from_utf8(chunk).map_err(|_| "invalid hex")?;
        out[index] = u8::from_str_radix(digits, 16).map_err(|_| "invalid hex")?;
    }
    Ok(out)
}

fn status_json(report: &StatusReport) -> Value {
    json!({
        "compiled": true,
        "joined": report.joined,
        "listening": false,
        "group": report.group,
        "role": report.role,
        "generation": report.generation,
        "endpoint_id": report.endpoint_id,
    })
}

fn workspace_status_json(report: &StatusReport, workspace: &Path) -> Value {
    let mut status = status_json(report);
    status["workspace_sync"] = json!(sync::status(workspace, report.endpoint_id.as_deref()));
    status
}

fn request_json(info: &RequestInfo) -> Value {
    json!({
        "verified": true,
        "digest": info.digest,
        "imported": info.counts.imported,
        "deduped": info.counts.deduped,
        "quarantined": info.counts.quarantined,
        "superseded": info.counts.superseded,
        "conflicts": info.counts.conflicts,
        "listening": false,
        "peers_contacted": info.peers.len(),
        "peers_succeeded": info.count_peers(PeerStatus::Ok),
        "peers_failed": info.count_peers(PeerStatus::Error),
        "peers_empty": info.count_peers(PeerStatus::Empty),
        "peers": info.peers,
    })
}

fn block_on<F: std::future::Future>(future: F) -> F::Output {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("tokio runtime");
    runtime.block_on(future)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn relay_urls_are_opt_in_and_require_http_or_https() {
        let default = session_opts(None, false, false, &[]).unwrap();
        assert!(matches!(default.relay_mode(), BusRelay::Disabled));
        let custom = session_opts(
            None,
            false,
            false,
            &[
                "https://relay.example".into(),
                "http://127.0.0.1:9000".into(),
            ],
        )
        .unwrap();
        let BusRelay::Custom(map) = custom.relay_mode() else {
            panic!("expected custom relays");
        };
        assert_eq!(map.len(), 2);
        assert!(custom.relays.iter().all(|url| map.contains(url)));
        for raw in ["", "not a URL", "https://", "ftp://relay.example"] {
            assert!(parse_relay_url(raw).unwrap_err().contains("relay URL"));
        }
    }

    #[test]
    fn relay_urls_must_point_to_the_origin_root() {
        for raw in ["https://relay.example.com", "https://relay.example.com/"] {
            assert!(parse_relay_url(raw).is_ok(), "{raw}");
        }
        for raw in [
            "https://relay.example.com/prefix",
            "https://relay.example.com/?a=1",
            "https://relay.example.com/#frag",
        ] {
            assert!(
                parse_relay_url(raw).unwrap_err().contains("origin root"),
                "{raw}"
            );
        }
    }

    #[test]
    fn mcp_relay_arguments_accept_one_or_many_urls() {
        assert!(mcp_relays(&json!({})).unwrap().is_empty());
        assert!(mcp_relays(&json!({"relays": []})).unwrap().is_empty());
        assert_eq!(
            mcp_relays(&json!({
                "relay": "https://relay.example",
                "relays": ["http://localhost:8000"]
            }))
            .unwrap(),
            [
                parse_relay_url("https://relay.example").unwrap(),
                parse_relay_url("http://localhost:8000").unwrap()
            ]
        );
        for (args, message) in [
            (json!({"relay": 1}), "relay must be a string"),
            (
                json!({"relays": "https://relay.example"}),
                "relays must be an array of strings",
            ),
            (
                json!({"relays": [false]}),
                "relays must be an array of strings",
            ),
            (
                json!({"relays": ["file:///relay"]}),
                "relay URL must use http or https",
            ),
        ] {
            assert_eq!(mcp_relays(&args).unwrap_err(), message);
        }
    }

    #[test]
    fn relay_targets_work_without_discovery_or_direct_addresses() {
        let dir = std::env::temp_dir().join(format!("kimetsu-relay-targets-{}", ulid::Ulid::new()));
        invite(&dir, "relay-targets").unwrap();
        let state = load_state(&dir).unwrap();
        fs::remove_dir_all(&dir).unwrap();
        let me =
            kimetsu_bus::SecretKey::from_bytes(&decode_hex_32(&state.endpoint_secret).unwrap())
                .public();
        let roster = SignedRoster::open(&state.roster, &state.admin_public).unwrap();
        let peer = roster
            .endpoints()
            .iter()
            .find(|entry| entry.endpoint_id != me)
            .unwrap()
            .endpoint_id;
        let peer_id = peer.to_string();
        let direct = format!("{peer}@127.0.0.1:1234");

        let no_relay = session_opts(None, true, false, &[]).unwrap();
        assert!(dial_targets(me, &state, &[], &no_relay).is_err());
        assert!(
            parse_peer(&peer_id, &[])
                .unwrap_err()
                .contains("@host:port")
        );
        let direct_only =
            dial_targets(me, &state, &[direct.clone(), direct.clone()], &no_relay).unwrap();
        assert_eq!(direct_only.len(), 1);
        assert_eq!(direct_only[0].ip_addrs().count(), 1);
        assert_eq!(direct_only[0].relay_urls().count(), 0);

        let session = session_opts(
            None,
            true,
            false,
            &[
                "https://relay.example".into(),
                "http://localhost:9000".into(),
            ],
        )
        .unwrap();
        let explicit = dial_targets(me, &state, &[peer_id], &session).unwrap();
        assert_eq!(explicit, dial_targets(me, &state, &[], &session).unwrap());
        assert_eq!(explicit[0].id, peer);
        assert_eq!(explicit[0].ip_addrs().count(), 0);
        assert!(
            session
                .relays
                .iter()
                .all(|url| explicit[0].relay_urls().any(|candidate| candidate == url))
        );
        let both = parse_peer(&direct, &session.relays).unwrap();
        assert_eq!(both.ip_addrs().count(), 1);
        assert_eq!(both.relay_urls().count(), 2);
        assert!(
            parse_peer("not-an-endpoint", &session.relays)
                .unwrap_err()
                .contains("endpoint id")
        );
        assert!(
            parse_peer(&format!("{peer}@invalid"), &session.relays)
                .unwrap_err()
                .contains("peer address")
        );
    }

    #[test]
    fn join_falls_back_to_stdin_when_hidden_input_fails() {
        let prompt_error = io::Error::new(io::ErrorKind::Unsupported, "no console");
        let stdin = &b"invite-code\nignored\n"[..];
        assert_eq!(
            read_join_code(Some(Err(prompt_error)), stdin).unwrap(),
            "invite-code\n"
        );
    }

    #[test]
    #[cfg(unix)]
    fn join_falls_back_to_stdin_without_a_controlling_terminal() {
        let prompt_error = io::Error::from_raw_os_error(libc::ENXIO);
        let stdin = &b"invite-code\n"[..];
        assert_eq!(
            read_join_code(Some(Err(prompt_error)), stdin).unwrap(),
            "invite-code\n"
        );
    }

    #[test]
    fn join_does_not_read_stdin_after_hidden_input_cancellation_or_io_failure() {
        for (kind, expected) in [
            (
                io::ErrorKind::UnexpectedEof,
                "network join code input canceled",
            ),
            (
                io::ErrorKind::PermissionDenied,
                "could not read the network join code: prompt failure",
            ),
        ] {
            let mut stdin = &b"invite-code\n"[..];
            let prompt_error = io::Error::new(kind, "prompt failure");
            assert_eq!(
                read_join_code(Some(Err(prompt_error)), &mut stdin).unwrap_err(),
                expected
            );
            assert_eq!(stdin, b"invite-code\n");
        }
    }

    fn temp_dir(label: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "kimetsu-net-{label}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).unwrap();
        path
    }

    #[test]
    fn secret_file_replacement_preserves_permissions_and_cleans_up_failed_writes() {
        let root = temp_dir("atomic-write");
        let target = root.join("state.json");
        write_secret_file(&target, b"first").unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"first");
        write_secret_file(&target, b"").unwrap();
        assert!(fs::read(&target).unwrap().is_empty());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(&target).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        let directory = root.join("existing-dir");
        fs::create_dir(&directory).unwrap();
        assert!(write_secret_file(&directory, b"replacement").is_err());
        assert!(directory.is_dir());
        assert_eq!(fs::read_dir(&root).unwrap().count(), 2);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn membership_commands_do_not_bind_a_socket() {
        let before = ENDPOINT_BINDS.load(Ordering::SeqCst);
        let founder = temp_dir("founder");
        let guest = temp_dir("guest");
        let issued = invite(&founder, "lab").unwrap();
        assert!(issued.code.starts_with("knet1."));
        let state = fs::read_to_string(founder.join("state.json")).unwrap();
        let parsed: StateFile = serde_json::from_str(&state).unwrap();
        let secret = parsed.admin_secret.expect("founder keeps the admin key");
        assert!(
            !issued.code.contains(&secret),
            "join code must not carry the admin secret"
        );
        assert!(!issued.code.contains("memory"));
        let group = join(&guest, &issued.code).unwrap();
        assert_eq!(group, "lab");
        let report = status_of(&guest).unwrap();
        assert!(report.joined);
        assert_eq!(report.group.as_deref(), Some("lab"));
        let endpoint_id = report.endpoint_id.unwrap().parse().unwrap();
        remove(&founder, endpoint_id).unwrap();
        assert!(leave(&guest).unwrap());
        assert!(!status_of(&guest).unwrap().joined);
        assert_eq!(
            ENDPOINT_BINDS.load(Ordering::SeqCst),
            before,
            "invite, join, status, remove, and leave must not bind"
        );
        let _ = fs::remove_dir_all(founder);
    }

    #[test]
    fn a_code_that_shares_more_than_repo_is_refused() {
        let before = ENDPOINT_BINDS.load(Ordering::SeqCst);
        let admin_secret = random_secret().unwrap();
        let admin = RosterAdmin::from_secret_bytes(admin_secret);
        let key = kimetsu_bus::SecretKey::generate();
        let signer = PackSigner::generate().unwrap();
        let entry = RosterEndpoint::new(
            key.public(),
            &[MountLevel::Repo, MountLevel::User],
            [signer.public_key_hex()],
        )
        .unwrap();
        let document = admin.sign("wide", &[entry]).unwrap();
        let code = encode_code(&json!({
            "v": 1,
            "admin": admin.public_key_hex(),
            "roster": document,
            "endpoint_secret": encode_hex(&key.to_bytes()),
            "signer_secret": signer.secret_key_hex(),
        }))
        .unwrap();
        let dir = temp_dir("wide");
        let err = join(&dir, &code).unwrap_err();
        assert!(err.contains("more than the repo"), "{err}");
        assert!(!state_path(&dir).exists());
        assert_eq!(ENDPOINT_BINDS.load(Ordering::SeqCst), before);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn status_without_a_network_is_not_listening() {
        let dir = temp_dir("empty");
        let report = status_of(&dir).unwrap();
        let body = status_json(&report);
        assert_eq!(body["joined"], false);
        assert_eq!(body["listening"], false);
        assert_eq!(body["compiled"], true);
        let _ = fs::remove_dir_all(dir);
    }
}
