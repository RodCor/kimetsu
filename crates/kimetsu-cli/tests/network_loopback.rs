//! Two processes on loopback: invite, join, share, request, check the
//! signature by importing into the repo mount, then leave. Built only
//! with `--features network`.

#![cfg(feature = "network")]

use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::net::{Ipv4Addr, UdpSocket};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use iroh_relay::server::{RelayConfig, Server, ServerConfig};
use kimetsu_brain::project;
use kimetsu_core::memory::{MemoryKind, MemoryScope, MountLevel, mount_stored_scopes};
use serde_json::{Value, json};

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_kimetsu")
}

fn scratch(label: &str) -> PathBuf {
    let path = std::env::temp_dir().join(format!(
        "kimetsu-loop-{label}-{}-{}",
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

fn init_brain(root: &Path) {
    kimetsu_core::paths::git_init_boundary(root);
    project::init_project_at_root(root, true).unwrap();
}

fn record(root: &Path, text: &str) {
    let mut grants = kimetsu_brain::mount::MountGrants::default();
    grants.allow_write(MountLevel::Repo);
    kimetsu_brain::mount::record(
        root,
        &grants,
        MountLevel::Repo,
        MemoryKind::Fact,
        text,
        0.95,
        None,
    )
    .unwrap();
}

fn active(root: &Path, text: &str) -> i64 {
    let (_, _, conn) = project::load_project_readonly(root).unwrap();
    conn.query_row(
        "SELECT COUNT(*) FROM memories WHERE text = ?1 AND invalidated_at IS NULL",
        [text],
        |row| row.get(0),
    )
    .unwrap()
}

fn count_scope(root: &Path, sql: &str, scope: &str) -> i64 {
    let (_, _, conn) = project::load_project_readonly(root).unwrap();
    conn.query_row(sql, [scope], |row| row.get(0)).unwrap()
}

/// Active rows of `text` whose stored scope belongs to `level`.
fn active_on(root: &Path, text: &str, level: MountLevel) -> i64 {
    let (_, _, conn) = project::load_project_readonly(root).unwrap();
    mount_stored_scopes(level)
        .iter()
        .map(|scope| {
            conn.query_row(
                "SELECT COUNT(*) FROM memories
                 WHERE text = ?1 AND scope = ?2 AND invalidated_at IS NULL",
                (text, *scope),
                |row| row.get::<_, i64>(0),
            )
            .unwrap()
        })
        .sum()
}

/// Memories and proposals stored on `level`, including invalidated rows.
fn rows_on(root: &Path, level: MountLevel) -> i64 {
    mount_stored_scopes(level)
        .iter()
        .map(|scope| {
            count_scope(
                root,
                "SELECT COUNT(*) FROM memories WHERE scope = ?1",
                scope,
            ) + count_scope(
                root,
                "SELECT COUNT(*) FROM memory_proposals WHERE scope = ?1",
                scope,
            )
        })
        .sum()
}

fn run(args: &[&str]) -> std::process::Output {
    Command::new(bin())
        .args(args)
        .env("KIMETSU_USER_BRAIN", "0")
        .output()
        .expect("spawn kimetsu")
}

fn stdout_text(output: &std::process::Output) -> String {
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

#[test]
fn mcp_status_is_quiet_until_a_request_names_a_peer() {
    unsafe { std::env::set_var("KIMETSU_USER_BRAIN", "0") };
    let workspace = scratch("mcp-ws");
    init_brain(&workspace);
    let state = scratch("mcp-state");
    let mut child = Command::new(bin())
        .args(["mcp", "serve", "--workspace", workspace.to_str().unwrap()])
        .env("KIMETSU_USER_BRAIN", "0")
        .env("KIMETSU_NETWORK_DIR", &state)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("mcp serve");
    let mut stdin = child.stdin.take().unwrap();
    let requests = [
        r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}"#,
        r#"{"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}"#,
        r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"kimetsu_network_status","arguments":{}}}"#,
        r#"{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"kimetsu_network_request","arguments":{}}}"#,
    ];
    for request in requests {
        writeln!(stdin, "{request}").unwrap();
    }
    drop(stdin);
    let output = child.wait_with_output().expect("mcp serve output");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let mut saw_tools = false;
    let mut saw_status = false;
    let mut saw_refusal = false;
    for line in stdout.lines() {
        let Ok(value) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        match value.get("id").and_then(|id| id.as_u64()) {
            Some(2) => {
                let tools = value["result"]["tools"].to_string();
                assert!(tools.contains("kimetsu_network_status"), "{tools}");
                assert!(tools.contains("kimetsu_network_request"), "{tools}");
                assert!(tools.contains("kimetsu_network_conflicts"), "{tools}");
                saw_tools = true;
            }
            Some(3) => {
                let text = value["result"]["content"][0]["text"]
                    .as_str()
                    .expect("status text");
                let body: serde_json::Value = serde_json::from_str(text).expect(text);
                assert_eq!(body["joined"], false, "{body}");
                assert_eq!(body["listening"], false, "{body}");
                saw_status = true;
            }
            Some(4) => {
                let message = value["error"]["message"].as_str().unwrap_or("");
                assert!(
                    message.contains("Nothing was contacted"),
                    "request without a peer must not dial: {message}"
                );
                saw_refusal = true;
            }
            _ => {}
        }
    }
    assert!(
        saw_tools && saw_status && saw_refusal,
        "missing MCP replies. stdout={stdout}\nstderr={}",
        String::from_utf8_lossy(&output.stderr)
    );
    let _ = fs::remove_dir_all(&workspace);
    let _ = fs::remove_dir_all(&state);
}

#[test]
fn join_accepts_a_code_from_stdin_without_passing_it_in_argv() {
    let founder_state = scratch("stdin-founder");
    let member_state = scratch("stdin-member");
    let invited = run(&[
        "network",
        "invite",
        "--json",
        "--state-dir",
        founder_state.to_str().unwrap(),
    ]);
    assert!(invited.status.success());
    let invite: serde_json::Value = serde_json::from_slice(&invited.stdout).unwrap();
    let mut child = Command::new(bin())
        .args(["network", "join", "--json", "--state-dir"])
        .arg(&member_state)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    writeln!(
        child.stdin.take().unwrap(),
        "{}",
        invite["code"].as_str().unwrap()
    )
    .unwrap();
    let joined = child.wait_with_output().unwrap();
    assert!(
        joined.status.success(),
        "{}",
        String::from_utf8_lossy(&joined.stderr)
    );
    let result: serde_json::Value = serde_json::from_slice(&joined.stdout).unwrap();
    assert_eq!(result["joined"], true);
    assert_eq!(result["listening"], false);
    fs::remove_dir_all(founder_state).unwrap();
    fs::remove_dir_all(member_state).unwrap();
}

#[test]
fn two_nodes_invite_join_share_request_then_leave() {
    unsafe { std::env::set_var("KIMETSU_USER_BRAIN", "0") };
    let lesson = "LOOPBACK_PACK_LESSON signed repo fact for the network test";
    let alice_ws = scratch("alice-ws");
    let bob_ws = scratch("bob-ws");
    let alice_state = scratch("alice-state");
    let bob_state = scratch("bob-state");
    init_brain(&alice_ws);
    init_brain(&bob_ws);
    record(&alice_ws, lesson);

    let invited = run(&[
        "network",
        "invite",
        "--name",
        "loopback",
        "--json",
        "--state-dir",
        alice_state.to_str().unwrap(),
    ]);
    assert!(
        invited.status.success(),
        "invite failed: {}",
        String::from_utf8_lossy(&invited.stderr)
    );
    let invited_json: serde_json::Value =
        serde_json::from_str(&stdout_text(&invited)).expect("invite json");
    let code = invited_json["code"].as_str().expect("code").to_string();
    assert!(code.starts_with("knet1."), "{code}");
    assert!(
        !code.contains(lesson),
        "join code must not carry memory text"
    );
    assert_eq!(invited_json["listening"], false);
    let alice_saved = fs::read_to_string(alice_state.join("state.json")).unwrap();
    let admin_secret =
        serde_json::from_str::<serde_json::Value>(&alice_saved).unwrap()["admin_secret"]
            .as_str()
            .unwrap()
            .to_string();
    assert!(!code.contains(&admin_secret));

    let joined = run(&[
        "network",
        "join",
        &code,
        "--json",
        "--state-dir",
        bob_state.to_str().unwrap(),
    ]);
    assert!(
        joined.status.success(),
        "join failed: {}\n{}",
        String::from_utf8_lossy(&joined.stderr),
        stdout_text(&joined)
    );
    let joined_json: serde_json::Value =
        serde_json::from_str(&stdout_text(&joined)).expect("join json");
    assert_eq!(joined_json["joined"], true);
    assert_eq!(joined_json["listening"], false);
    assert_eq!(active(&bob_ws, lesson), 0, "join must not import a pack");

    let ready = scratch("ready").join("ready.json");
    let logs = Arc::new(Mutex::new(String::new()));
    let mut share = Command::new(bin())
        .args([
            "network",
            "share",
            "--workspace",
            alice_ws.to_str().unwrap(),
            "--state-dir",
            alice_state.to_str().unwrap(),
            "--bind",
            "127.0.0.1:0",
            "--no-mdns",
            "--ready-file",
            ready.to_str().unwrap(),
        ])
        .env("KIMETSU_USER_BRAIN", "0")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("share");
    let share_logs = Arc::clone(&logs);
    let stdout = share.stdout.take().unwrap();
    let stderr = share.stderr.take().unwrap();
    std::thread::spawn(move || {
        let mut buf = String::new();
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            buf.push_str(&line);
            buf.push('\n');
        }
        for line in BufReader::new(stderr).lines().map_while(Result::ok) {
            buf.push_str(&line);
            buf.push('\n');
        }
        *share_logs.lock().unwrap() = buf;
    });

    let deadline = Instant::now() + Duration::from_secs(60);
    while !ready.exists() && Instant::now() < deadline {
        if let Some(status) = share.try_wait().unwrap() {
            panic!(
                "share exited {status} before the ready file. {}",
                logs.lock().unwrap()
            );
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(
        ready.exists(),
        "share did not publish: {}",
        logs.lock().unwrap()
    );
    let ready_json: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&ready).unwrap()).unwrap();
    let peer = ready_json["peer"].as_str().expect("peer").to_string();
    assert_eq!(ready_json["listening"], true);
    assert!(ready_json.get("relays").is_none(), "{ready_json}");

    let fetched = run(&[
        "network",
        "request",
        "--json",
        "--workspace",
        bob_ws.to_str().unwrap(),
        "--state-dir",
        bob_state.to_str().unwrap(),
        "--bind",
        "127.0.0.1:0",
        "--no-mdns",
        "--peer",
        &peer,
    ]);
    let _ = share.kill();
    let _ = share.wait();
    assert!(
        fetched.status.success(),
        "request failed: {}\nstdout={}\nshare={}",
        String::from_utf8_lossy(&fetched.stderr),
        stdout_text(&fetched),
        logs.lock().unwrap()
    );
    let fetched_json: serde_json::Value =
        serde_json::from_str(&stdout_text(&fetched)).expect("request json");
    assert_eq!(fetched_json["verified"], true, "{fetched_json}");
    assert_eq!(fetched_json["imported"], 1, "{fetched_json}");
    assert_eq!(fetched_json["quarantined"], 0, "{fetched_json}");
    assert_eq!(fetched_json["listening"], false);
    assert_eq!(
        fetched_json["digest"], ready_json["digest"],
        "the imported pack is the one that was announced"
    );
    assert_eq!(active(&bob_ws, lesson), 1);
    assert_eq!(
        active_on(&bob_ws, lesson, MountLevel::Repo),
        1,
        "the requested entry must land on the repo mount"
    );
    assert_eq!(
        rows_on(&bob_ws, MountLevel::User),
        0,
        "a repo request must not write the user mount"
    );
    assert_eq!(
        rows_on(&bob_ws, MountLevel::Org),
        0,
        "a repo request must not write the org mount"
    );

    for state in [&alice_state, &bob_state] {
        let left = run(&["network", "leave", "--state-dir", state.to_str().unwrap()]);
        assert!(
            left.status.success(),
            "{}",
            String::from_utf8_lossy(&left.stderr)
        );
        let status = run(&[
            "network",
            "status",
            "--json",
            "--state-dir",
            state.to_str().unwrap(),
        ]);
        let body: serde_json::Value = serde_json::from_str(&stdout_text(&status)).unwrap();
        assert_eq!(body["joined"], false, "{body}");
        assert_eq!(body["listening"], false, "{body}");
    }

    let _ = fs::remove_dir_all(&alice_ws);
    let _ = fs::remove_dir_all(&bob_ws);
    let _ = fs::remove_dir_all(&alice_state);
    let _ = fs::remove_dir_all(&bob_state);
}

struct TestNode {
    state: PathBuf,
    workspace: PathBuf,
}

impl TestNode {
    fn new(root: &Path, name: &str) -> Self {
        let workspace = root.join(name);
        fs::create_dir(&workspace).unwrap();
        init_brain(&workspace);
        Self {
            state: root.join(format!("{name}-state")),
            workspace,
        }
    }

    fn status(&self) -> Value {
        json_output(run(&[
            "network",
            "status",
            "--json",
            "--workspace",
            self.workspace.to_str().unwrap(),
            "--state-dir",
            self.state.to_str().unwrap(),
        ]))
    }

    fn share(&self) -> RunningShare {
        self.share_with_args(&[])
    }

    fn share_with_args(&self, extra_args: &[&str]) -> RunningShare {
        let ready = self.state.join("ready.json");
        if ready.exists() {
            fs::remove_file(&ready).unwrap();
        }
        let child = Command::new(bin())
            .args([
                "network",
                "share",
                "--workspace",
                self.workspace.to_str().unwrap(),
                "--state-dir",
                self.state.to_str().unwrap(),
                "--bind",
                "127.0.0.1:0",
                "--no-mdns",
                "--ready-file",
                ready.to_str().unwrap(),
            ])
            .args(extra_args)
            .env("KIMETSU_USER_BRAIN", "0")
            .stdout(Stdio::null())
            .spawn()
            .expect("share");
        let mut share = RunningShare {
            child,
            peer: String::new(),
        };
        let deadline = Instant::now() + Duration::from_secs(15);
        while !ready.exists() {
            assert!(
                share.child.try_wait().unwrap().is_none(),
                "share exited before {ready:?}"
            );
            assert!(Instant::now() < deadline, "share did not create {ready:?}");
            std::thread::sleep(Duration::from_millis(10));
        }
        let info: Value = serde_json::from_slice(&fs::read(ready).unwrap()).unwrap();
        share.peer = info["peer"].as_str().unwrap().to_string();
        share
    }

    fn request(&self, workspace: &Path, peers: &[&str], all_peers: bool) -> Output {
        let mut args = vec![
            "network",
            "request",
            "--json",
            "--workspace",
            workspace.to_str().unwrap(),
            "--state-dir",
            self.state.to_str().unwrap(),
            "--bind",
            "127.0.0.1:0",
            "--no-mdns",
        ];
        if all_peers {
            args.push("--all-peers");
        }
        for peer in peers {
            args.extend(["--peer", peer]);
        }
        run(&args)
    }

    fn mcp_request(&self, workspace: &Path, arguments: Value) -> Value {
        self.mcp_call(workspace, "kimetsu_network_request", arguments)
    }

    fn mcp_call(&self, workspace: &Path, name: &str, arguments: Value) -> Value {
        let mut child = Command::new(bin())
            .args(["mcp", "serve", "--workspace", workspace.to_str().unwrap()])
            .env("KIMETSU_USER_BRAIN", "0")
            .env("KIMETSU_NETWORK_DIR", &self.state)
            .env("KIMETSU_LOG", "info")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("mcp serve");
        let mut stdin = child.stdin.take().unwrap();
        for message in [
            json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}),
            json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{
                "name":name,"arguments":arguments
            }}),
        ] {
            writeln!(stdin, "{message}").unwrap();
        }
        drop(stdin);
        let output = child.wait_with_output().unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let stdout = stdout_text(&output);
        stdout
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .find(|message| message["id"] == 2)
            .unwrap_or_else(|| panic!("missing MCP reply: {stdout}"))
    }
}

#[test]
fn workspace_sync_pulls_live_facts_and_reports_offline_peers_without_dialing_from_recall() {
    let network = TestNetwork::new();
    let offline = network.join("offline");
    let receiver = network.join("receiver");
    let off_id = offline.status()["endpoint_id"].as_str().unwrap().to_owned();
    let offline_socket = UdpSocket::bind("127.0.0.1:0").unwrap();
    let off_peer = format!("{off_id}@{}", offline_socket.local_addr().unwrap());
    let initial = "Birch markers identify the north trail";
    let late = "Willow markers identify the west trail";
    record(&network.alice.workspace, initial);
    let publisher = network.alice.share();
    let receiver_share = receiver.share();
    assert!(receiver.status()["workspace_sync"].is_null());
    std::thread::sleep(Duration::from_millis(2300));
    assert_eq!(active_on(&receiver.workspace, initial, MountLevel::Repo), 0);
    assert!(receiver.status()["workspace_sync"].is_null());
    drop(receiver_share);

    let child = Command::new(bin())
        .args([
            "network",
            "sync",
            "--interval",
            "2",
            "--workspace",
            receiver.workspace.to_str().unwrap(),
            "--state-dir",
            receiver.state.to_str().unwrap(),
            "--bind",
            "127.0.0.1:0",
            "--no-mdns",
            "--peer",
            &publisher.peer,
            "--peer",
            &off_peer,
        ])
        .env("KIMETSU_USER_BRAIN", "0")
        .spawn()
        .unwrap();
    let mut sync = RunningShare {
        child,
        peer: String::new(),
    };
    let wait_for_status = |sync: &mut RunningShare, predicate: &dyn Fn(&Value) -> bool| {
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            assert!(
                sync.child.try_wait().unwrap().is_none(),
                "sync exited early"
            );
            let view = receiver.status()["workspace_sync"].clone();
            if predicate(&view) {
                return view;
            }
            assert!(Instant::now() < deadline, "last sync status: {view}");
            std::thread::sleep(Duration::from_millis(40));
        }
    };
    let publisher_id = publisher.endpoint_id();
    let status = wait_for_status(&mut sync, &|view| {
        view["peers"][publisher_id]["records_imported"] == 1
    });
    let online = &status["peers"][publisher_id];
    assert_eq!(online["stale"], false);
    assert_eq!(online["pending_review"], 0);
    assert!(online["last_error"].is_null());
    assert!(online["last_attempt"].as_i64().unwrap() <= online["last_success"].as_i64().unwrap());
    let status = wait_for_status(&mut sync, &|view| {
        view["peers"][&off_id]["consecutive_failures"] == 1
    });
    let failed = &status["peers"][&off_id];
    assert_eq!(failed["stale"], true);
    assert!(failed["last_success"].is_null());
    assert!(
        failed["last_error"]
            .as_str()
            .is_some_and(|err| !err.is_empty())
    );
    assert!(
        failed["next_attempt"].as_i64().unwrap() - failed["last_attempt"].as_i64().unwrap() >= 4
    );
    assert_eq!(active_on(&receiver.workspace, initial, MountLevel::Repo), 1);

    record(&network.alice.workspace, late);
    wait_for_status(&mut sync, &|view| {
        view["peers"][publisher_id]["records_imported"] == 1
            && active_on(&receiver.workspace, late, MountLevel::Repo) == 1
    });
    let status = wait_for_status(&mut sync, &|view| {
        view["peers"][&off_id]["consecutive_failures"] == 2
    });
    let retry = &status["peers"][&off_id];
    assert!(retry["next_attempt"].as_i64().unwrap() - retry["last_attempt"].as_i64().unwrap() >= 8);
    assert_eq!(status["peers"][publisher_id]["stale"], false);
    drop(sync);
    drop(publisher);
    let sidecar = receiver.state.join("presence.json");
    let presence = fs::read(&sidecar).ok();
    let online = receiver.status()["workspace_sync"].clone();
    let mcp = receiver.mcp_call(&receiver.workspace, "kimetsu_network_status", json!({}));
    let body: Value =
        serde_json::from_str(mcp["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(
        body["workspace_sync"]["peers"][&off_id],
        online["peers"][&off_id]
    );
    let other_workspace = network.workspace("not-synced");
    let mcp = receiver.mcp_call(&other_workspace, "kimetsu_network_status", json!({}));
    let body: Value =
        serde_json::from_str(mcp["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert!(body["workspace_sync"].is_null());

    offline_socket.set_nonblocking(true).unwrap();
    let mut packet = [0; 2048];
    while offline_socket.recv(&mut packet).is_ok() {}
    let recall = Command::new(bin())
        .current_dir(&receiver.workspace)
        .args(["brain", "context", "--json", "--no-ambient", late])
        .env("KIMETSU_NETWORK_DIR", &receiver.state)
        .env("KIMETSU_USER_BRAIN", "0")
        .output()
        .unwrap();
    assert!(
        recall.status.success(),
        "{}",
        String::from_utf8_lossy(&recall.stderr)
    );
    let recall = json_output(recall);
    assert!(
        recall["capsules"].as_array().unwrap().iter().any(|item| {
            item["summary"]
                .as_str()
                .is_some_and(|summary| summary.contains(late))
        }),
        "{recall}"
    );
    assert_eq!(
        offline_socket.recv(&mut packet).unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
    assert_eq!(fs::read(sidecar).ok(), presence);
}

struct RunningShare {
    child: Child,
    peer: String,
}

impl RunningShare {
    fn endpoint_id(&self) -> &str {
        self.peer.split_once('@').unwrap().0
    }
}

impl Drop for RunningShare {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

struct TestNetwork {
    root: PathBuf,
    alice: TestNode,
}

impl TestNetwork {
    fn new() -> Self {
        let root = scratch("multi-peer");
        let alice = TestNode::new(&root, "alice");
        Self { root, alice }
    }

    fn join(&self, name: &str) -> TestNode {
        let member = TestNode::new(&self.root, name);
        let invitation = json_output(run(&[
            "network",
            "invite",
            "--name",
            "loopback",
            "--json",
            "--state-dir",
            self.alice.state.to_str().unwrap(),
        ]));
        json_output(run(&[
            "network",
            "join",
            invitation["code"].as_str().unwrap(),
            "--json",
            "--state-dir",
            member.state.to_str().unwrap(),
        ]));
        member
    }

    fn workspace(&self, name: &str) -> PathBuf {
        TestNode::new(&self.root, name).workspace
    }
}

impl Drop for TestNetwork {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn json_output(output: Output) -> Value {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}

#[tokio::test]
async fn network_relay_only_request_with_cli_and_mcp() {
    let mut config = ServerConfig::default();
    config.relay = Some(RelayConfig::new((Ipv4Addr::LOCALHOST, 0)));
    let relay = Server::spawn(config).await.expect("local HTTP relay");
    let relay_url = format!("http://{}/", relay.http_addr().unwrap());

    tokio::task::spawn_blocking(move || {
        let network = TestNetwork::new();
        let bob = network.join("bob");
        let lesson = "Violet arch cache layout is documented in the repo";
        record(&network.alice.workspace, lesson);
        let share = network.alice.share_with_args(&["--relay", &relay_url]);
        let ready: Value =
            serde_json::from_slice(&fs::read(network.alice.state.join("ready.json")).unwrap())
                .unwrap();
        assert_eq!(ready["relays"], json!([relay_url]));
        let output = Command::new(bin())
            .args(["network", "request", "--json", "--workspace"])
            .arg(&bob.workspace)
            .arg("--state-dir")
            .arg(&bob.state)
            .args([
                "--bind",
                "127.0.0.1:0",
                "--no-mdns",
                "--relay",
                &relay_url,
                "--peer",
                ready["endpoint_id"].as_str().unwrap(),
            ])
            .env("KIMETSU_USER_BRAIN", "0")
            .env("KIMETSU_LOG", "info")
            .output()
            .expect("request");
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let request: Value = serde_json::from_slice(&output.stdout)
            .unwrap_or_else(|err| panic!("{err}: {}", stdout_text(&output)));
        assert_eq!(request["verified"], true, "{request}");
        assert_eq!(request["digest"], ready["digest"], "{request}");
        assert_eq!(active_on(&bob.workspace, lesson, MountLevel::Repo), 1);

        let workspace = network.workspace("mcp");
        let reply = bob.mcp_request(&workspace, json!({"relays":[relay_url],"all_peers":true}));
        let text = reply["result"]["content"][0]["text"]
            .as_str()
            .unwrap_or_else(|| panic!("{reply}"));
        let request: Value = serde_json::from_str(text).unwrap();
        assert_eq!(request["peers_succeeded"], 1, "{request}");
        assert_eq!(active_on(&workspace, lesson, MountLevel::Repo), 1);
        drop(share);
    })
    .await
    .unwrap();
}

#[test]
fn network_conflicts_explains_two_peer_replacements_in_cli_and_mcp() {
    let network = TestNetwork::new();
    let bob = network.join("bob");
    let carol = network.join("carol");
    let predecessor = "The onboarding checklist is stored in the old binder";
    let earlier = "The onboarding checklist is stored in the green binder";
    let later = "The onboarding checklist is stored in the shared handbook";
    let workspace = carol.workspace.to_str().unwrap();
    let conflicts = |extra: &[&str]| {
        let mut args = vec!["network", "conflicts", "--workspace", workspace];
        args.extend_from_slice(extra);
        run(&args)
    };
    let empty = conflicts(&[]);
    assert!(empty.status.success(), "{empty:?}");
    assert_eq!(stdout_text(&empty), "No peer conflicts.");
    assert_eq!(
        json_output(conflicts(&["--json"])),
        json!({"count": 0, "conflicts": []})
    );

    let mut grants = kimetsu_brain::mount::MountGrants::default();
    grants.allow_write(MountLevel::Repo);
    for (root, replacement) in [(&network.alice.workspace, earlier), (&bob.workspace, later)] {
        let add =
            |text| project::add_memory(root, MemoryScope::Repo, MemoryKind::Fact, text).unwrap();
        let pred = add(predecessor);
        let succ = add(replacement);
        kimetsu_brain::mount::supersede(root, &grants, &pred, &succ).unwrap();
    }
    record(&carol.workspace, predecessor);
    let alice = network.alice.share();
    let bob = bob.share();
    let pulled = json_output(carol.request(&carol.workspace, &[&alice.peer, &bob.peer], true));
    assert_eq!(pulled["peers_succeeded"], 2, "{pulled}");
    assert_eq!(pulled["conflicts"], 1, "{pulled}");
    let alice_id = alice.endpoint_id().to_owned();
    let bob_id = bob.endpoint_id().to_owned();
    drop((alice, bob));

    let body = json_output(conflicts(&["--json"]));
    assert_eq!(body["count"], 1, "{body}");
    let conflict = &body["conflicts"][0];
    assert_eq!(conflict["predecessor_text"], predecessor, "{body}");
    let candidates = conflict["replacements"].as_array().unwrap();
    assert_eq!(candidates.len(), 2);
    for (text, peer, won) in [(earlier, &alice_id, false), (later, &bob_id, true)] {
        let replacement = candidates.iter().find(|item| item["text"] == text).unwrap();
        assert_eq!(replacement["peer"], peer.as_str(), "{body}");
        assert!(replacement["signer"].as_str().is_some(), "{body}");
        assert!(replacement["hlc"].as_str().is_some(), "{body}");
        assert_eq!(replacement["origin"], "peer", "{body}");
        assert_eq!(replacement["won"], won, "{body}");
        if won {
            assert_eq!(conflict["winner_id"], replacement["memory_id"], "{body}");
        }
    }
    let human = conflicts(&[]);
    assert!(human.status.success(), "{human:?}");
    let human = stdout_text(&human);
    assert!(human.contains(predecessor), "{human}");
    assert!(
        human.contains(&format!("{earlier} — peer {alice_id}, HLC")),
        "{human}"
    );
    assert!(
        human.lines().any(
            |line| line.contains(&format!("{later} — peer {bob_id}, HLC"))
                && line.ends_with(" (winner)")
        ),
        "{human}"
    );

    let call = |arguments| carol.mcp_call(&carol.workspace, "kimetsu_network_conflicts", arguments);
    let mcp_json = |arguments| {
        let reply = call(arguments);
        serde_json::from_str::<Value>(reply["result"]["content"][0]["text"].as_str().unwrap())
            .unwrap()
    };
    assert_eq!(mcp_json(json!({})), body);
    assert_eq!(
        mcp_json(json!({"limit": 0})),
        json!({"count": 0, "conflicts": []})
    );
    assert_eq!(
        call(json!({"limit": -1}))["error"]["message"],
        "limit must be a non-negative integer"
    );
}

fn assert_network_error(output: Output, expected: &str) {
    assert!(!output.status.success());
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(
        error.contains(expected),
        "expected {expected:?}, got {error}"
    );
}

#[test]
fn repo_share_uses_project_recipients_unless_flags_override_them() {
    let network = TestNetwork::new();
    let alice = &network.alice;
    let bob = network.join("bob");
    let carol = network.join("carol");
    let bob_id = bob.status()["endpoint_id"].as_str().unwrap().to_string();
    let carol_id = carol.status()["endpoint_id"].as_str().unwrap().to_string();
    let workspace = &alice.workspace;
    let fact = "The trail markers are painted blue";
    record(workspace, fact);
    let path = kimetsu_core::paths::ProjectPaths::at_root(workspace).project_toml;
    let original = fs::read_to_string(&path).unwrap();
    let set_recipients = |ids: &[&str]| {
        let list = serde_json::to_string(ids).unwrap();
        fs::write(
            &path,
            format!("{original}\n[network]\nrecipients = {list}\n"),
        )
        .unwrap();
    };
    let fetch = |node: &TestNode, share: &RunningShare| {
        node.request(&node.workspace, &[&share.peer], false)
    };
    set_recipients(&[&bob_id]);
    let share = alice.share();
    assert_eq!(json_output(fetch(&bob, &share))["imported"], 1);
    assert_network_error(fetch(&carol, &share), "not sharing a repo pack");
    drop(share);

    set_recipients(&[]);
    let share = alice.share();
    assert_network_error(fetch(&bob, &share), "not sharing a repo pack");
    assert_network_error(fetch(&carol, &share), "not sharing a repo pack");
    drop(share);

    set_recipients(&[&bob_id]);
    let share = alice.share_with_args(&["--recipient", &carol_id]);
    assert_eq!(json_output(fetch(&carol, &share))["imported"], 1);
    assert_network_error(fetch(&bob, &share), "not sharing a repo pack");
    drop(share);

    set_recipients(&["not-an-endpoint"]);
    let run_share = |extra: &[&str]| {
        let mut args = vec![
            "network",
            "share",
            "--workspace",
            workspace.to_str().unwrap(),
            "--state-dir",
            alice.state.to_str().unwrap(),
            "--no-mdns",
        ];
        args.extend_from_slice(extra);
        run(&args)
    };
    assert_network_error(run_share(&[]), "network.recipients: invalid endpoint ID");
    assert_network_error(
        run_share(&["--recipient", &carol_id, "--recipient", "invalid"]),
        "--recipient: invalid endpoint ID",
    );
    let share = alice.share_with_args(&["--recipient", &bob_id, "--recipient", &carol_id]);
    assert_eq!(json_output(fetch(&bob, &share))["deduped"], 1);
    assert_eq!(json_output(fetch(&carol, &share))["deduped"], 1);
}

#[test]
fn founder_removes_member_and_live_share_delivers_the_removal_roster() {
    let network = TestNetwork::new();
    let alice = &network.alice;
    let bob = network.join("bob");
    let carol = network.join("carol");
    let before = alice.status();
    let alice_id = before["endpoint_id"].as_str().unwrap();
    let bob_id = bob.status()["endpoint_id"].as_str().unwrap().to_string();
    let remove = |node: &TestNode, id: &str| {
        run(&[
            "network",
            "remove",
            id,
            "--json",
            "--state-dir",
            node.state.to_str().unwrap(),
        ])
    };
    assert_network_error(
        remove(&carol, &bob_id),
        "only the person who created the network",
    );
    assert_network_error(remove(alice, alice_id), "cannot remove their own endpoint");
    assert_eq!(alice.status(), before);

    record(&alice.workspace, "The north gate opens at sunrise");
    let share = alice.share();
    assert_eq!(
        json_output(bob.request(&bob.workspace, &[&share.peer], false))["imported"],
        1
    );
    let roster_path = alice.state.join("roster.json");
    let roster_before: Value = serde_json::from_slice(&fs::read(&roster_path).unwrap()).unwrap();
    let bob_signers = roster_before["endpoints"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["endpoint_id"] == bob_id)
        .unwrap()["signers"]
        .as_array()
        .unwrap();
    assert_eq!(bob_signers.len(), 1);
    let bob_signer = bob_signers[0].as_str().unwrap();
    let trust_path = alice.state.join("trust.json");
    let trusts_bob = || {
        kimetsu_brain::signed_pack::TrustStore::load(&trust_path)
            .unwrap()
            .trusts(bob_signer, MountLevel::Repo)
    };
    assert!(trusts_bob());

    let generation = before["generation"].as_u64().unwrap() + 1;
    assert_eq!(
        json_output(remove(alice, &bob_id)),
        json!({
            "removed": bob_id, "group": "loopback", "generation": generation,
            "remaining": 2, "listening": false,
        })
    );
    assert!(!trusts_bob());
    assert_eq!(alice.status()["generation"], generation);
    assert_network_error(
        bob.request(&bob.workspace, &[&share.peer], false),
        "removed from the roster",
    );
    assert_eq!(bob.status()["generation"], generation);
    assert_eq!(
        fs::read(bob.state.join("roster.json")).unwrap(),
        fs::read(roster_path).unwrap()
    );
    assert_network_error(
        bob.request(&bob.workspace, &[&share.peer], false),
        "removed from the network",
    );
    assert_eq!(
        json_output(carol.request(&carol.workspace, &[&share.peer], false))["imported"],
        1
    );
}

#[test]
fn multi_peer_request_reunites_disjoint_memories_for_cli_and_mcp() {
    let network = TestNetwork::new();
    let bob = network.join("bob");
    let carol = network.join("carol");
    let fact_a = "Lanternwick navigation uses a silver compass";
    let fact_b = "Orchardgate audit entries use indigo ink";
    record(&network.alice.workspace, fact_a);
    record(&bob.workspace, fact_b);
    let alice = network.alice.share();
    let bob = bob.share();
    let peers = [alice.peer.as_str(), bob.peer.as_str()];
    let body = json_output(carol.request(&carol.workspace, &peers, true));
    assert_eq!(body["peers_contacted"], 2, "{body}");
    assert_eq!(body["peers_succeeded"], 2, "{body}");
    assert_eq!(body["peers_failed"], 0, "{body}");
    assert_eq!(body["peers_empty"], 0, "{body}");
    assert!(body["imported"].as_u64().unwrap() >= 2, "{body}");
    assert_eq!(
        body["peers"][0]["endpoint_id"],
        alice.endpoint_id(),
        "{body}"
    );
    assert_eq!(body["peers"][1]["endpoint_id"], bob.endpoint_id(), "{body}");
    assert_eq!(body["peers"][0]["status"], "ok", "{body}");
    assert_eq!(body["peers"][1]["status"], "ok", "{body}");

    let implicit = network.workspace("carol-repeat-peer");
    let body = json_output(carol.request(&implicit, &peers, false));
    assert_eq!(body["peers_succeeded"], 2, "{body}");

    let workspace = network.workspace("carol-mcp");
    let reply = carol.mcp_request(
        &workspace,
        json!({
            "peers": [peers[0], peers[1], peers[0]],
            "all_peers": true
        }),
    );
    let body: Value = serde_json::from_str(
        reply["result"]["content"][0]["text"]
            .as_str()
            .unwrap_or_else(|| panic!("{reply}")),
    )
    .unwrap();
    assert_eq!(body["peers_contacted"], 2, "{body}");
    assert_eq!(body["peers_succeeded"], 2, "{body}");
    assert_eq!(
        body["peers"][0]["endpoint_id"],
        alice.endpoint_id(),
        "{body}"
    );
    assert_eq!(body["peers"][1]["endpoint_id"], bob.endpoint_id(), "{body}");

    for root in [&carol.workspace, &implicit, &workspace] {
        assert_eq!(active_on(root, fact_a, MountLevel::Repo), 1);
        assert_eq!(active_on(root, fact_b, MountLevel::Repo), 1);
    }
    let refused = carol.mcp_request(&workspace, json!({"peers":[],"all_peers":true}));
    assert_eq!(
        refused["error"]["message"],
        "pass peer (endpoint-id@host:port) or discover:true. Nothing was contacted."
    );
}

#[test]
fn multi_peer_request_reports_an_empty_publisher_and_an_unreachable_peer() {
    let network = TestNetwork::new();
    let bob = network.join("bob");
    let offline = network.join("offline");
    let carol = network.join("carol");
    let fact = "Millstone quay pilots avoid the eastern channel";
    record(&network.alice.workspace, fact);
    let alice = network.alice.share();
    let bob = bob.share();
    let unreachable_socket = UdpSocket::bind("127.0.0.1:0").unwrap();
    let offline_status = offline.status();
    let offline_id = offline_status["endpoint_id"].as_str().unwrap();
    let unreachable = format!("{offline_id}@{}", unreachable_socket.local_addr().unwrap());
    let body = json_output(carol.request(
        &carol.workspace,
        &[&unreachable, &bob.peer, &alice.peer],
        true,
    ));
    assert_eq!(body["peers_contacted"], 3, "{body}");
    assert_eq!(body["peers_succeeded"], 1, "{body}");
    assert_eq!(body["peers_failed"], 1, "{body}");
    assert_eq!(body["peers_empty"], 1, "{body}");
    assert_eq!(body["peers"][0]["endpoint_id"], offline_id, "{body}");
    assert_eq!(body["peers"][0]["status"], "error", "{body}");
    assert!(body["peers"][0]["error"].is_string(), "{body}");
    assert_eq!(body["peers"][1]["endpoint_id"], bob.endpoint_id(), "{body}");
    assert_eq!(body["peers"][1]["status"], "empty", "{body}");
    assert_eq!(body["peers"][1]["imported"], 0, "{body}");
    assert_eq!(
        body["peers"][2]["endpoint_id"],
        alice.endpoint_id(),
        "{body}"
    );
    assert_eq!(body["peers"][2]["status"], "ok", "{body}");
    assert_eq!(body["imported"], 1, "{body}");
    assert_eq!(active_on(&carol.workspace, fact, MountLevel::Repo), 1);

    let empty_only = carol.request(&carol.workspace, &[&bob.peer], true);
    assert!(!empty_only.status.success());
    let error = String::from_utf8_lossy(&empty_only.stderr);
    assert!(
        error.contains(bob.endpoint_id()) && error.contains("not sharing any repo memories"),
        "{error}"
    );
}

#[test]
#[ignore = "manual loopback benchmark; run with --ignored --nocapture"]
fn benchmark_multi_peer_pull() {
    let network = TestNetwork::new();
    let bob = network.join("bob");
    let carol = network.join("carol");
    let receiver = network.join("receiver");
    let facts = [
        [
            ("amber", "Amber lanterns mark the inlet"),
            ("cedar", "Cedar planks line the dock"),
            ("cobalt", "Cobalt paint protects the bollards"),
        ],
        [
            ("foxglove", "Foxglove grows beside the gateway"),
            ("granite", "Granite blocks buttress the arch"),
            ("indigo", "Indigo ink identifies the ledger"),
        ],
        [
            ("juniper", "Juniper shades the north path"),
            ("lime", "Lime mortar seals the tower"),
            ("maple", "Maple drawers hold the deposit slips"),
        ],
    ];
    for (publisher, entries) in [&network.alice, &bob, &carol].into_iter().zip(&facts) {
        for (_, fact) in entries {
            record(&publisher.workspace, fact);
        }
    }
    let alice = network.alice.share();
    let bob = bob.share();
    let carol = carol.share();
    let peers = [alice.peer.as_str(), bob.peer.as_str(), carol.peer.as_str()];
    let grants = kimetsu_sdk::MountGrants::repo_read_only();
    let scenarios = ["single_peer", "sequential_explicit", "multi_peer"];
    let total = facts.iter().flatten().count();
    let mut samples = [Vec::new(), Vec::new(), Vec::new()];
    for trial in 0..5 {
        for offset in 0..scenarios.len() {
            let scenario = (trial + offset) % scenarios.len();
            let workspace = network.workspace(&format!("bench-{trial}-{scenario}"));
            let start = Instant::now();
            let outputs = match scenario {
                0 => vec![receiver.request(&workspace, &peers[..1], false)],
                1 => peers
                    .iter()
                    .map(|peer| receiver.request(&workspace, &[*peer], false))
                    .collect(),
                _ => vec![receiver.request(&workspace, &peers, true)],
            };
            let elapsed_ms = start.elapsed().as_secs_f64() * 1000.0;
            for output in outputs {
                json_output(output);
            }
            let recalled = facts
                .iter()
                .flatten()
                .filter(|(query, fact)| {
                    kimetsu_sdk::context(&workspace, &grants, query, 800)
                        .unwrap()
                        .capsules
                        .iter()
                        .any(|capsule| capsule.summary.contains(fact))
                })
                .count();
            assert_eq!(recalled, if scenario == 0 { 3 } else { total });
            samples[scenario].push(elapsed_ms);
        }
    }
    let results: Vec<_> = scenarios
        .into_iter()
        .zip(samples)
        .enumerate()
        .map(|(index, (scenario, times))| {
            let mut sorted = times.clone();
            sorted.sort_by(f64::total_cmp);
            let recalled = if index == 0 { 3 } else { total };
            json!({
                "strategy": scenario, "recalled": recalled, "total": total,
                "coverage_percent": recalled as f64 * 100.0 / total as f64,
                "median_wall_ms": sorted[sorted.len()/2], "samples_wall_ms": times,
            })
        })
        .collect();
    println!(
        "{}",
        json!({
            "topology": "single-machine QUIC loopback",
            "profile": if cfg!(debug_assertions) { "debug" } else { "release" },
            "timing": "CLI process startup through request completion; excludes fixture setup and recall probes",
            "strategies": results,
        })
    );
}

#[test]
fn repo_pack_receipts_follow_the_destination_and_trust_policy() {
    let network = TestNetwork::new();
    let receiver = network.join("receiver");
    let initial = "Birch markers identify the north trail";
    let later = "Maple markers identify the south trail";
    record(&network.alice.workspace, initial);
    record(&network.alice.workspace, later);
    let share = network.alice.share();
    let pull = |root: &Path| json_output(receiver.request(root, &[&share.peer], false));
    let workspace = &receiver.workspace;
    let (_, _, conn) = project::load_project(workspace).unwrap();
    conn.execute_batch(
        "CREATE TRIGGER fail_later BEFORE INSERT ON memories
         WHEN new.text = 'Maple markers identify the south trail'
         BEGIN SELECT RAISE(ABORT, 'forced import failure'); END;",
    )
    .unwrap();
    assert!(
        !receiver
            .request(workspace, &[&share.peer], false)
            .status
            .success()
    );
    assert_eq!(active_on(workspace, initial, MountLevel::Repo), 1);
    assert_eq!(active_on(workspace, later, MountLevel::Repo), 0);
    conn.execute_batch("DROP TRIGGER fail_later").unwrap();
    assert_eq!(pull(workspace)["imported"], 1);

    let (context, signer, digest): (String, String, String) = conn
        .query_row(
            "SELECT context, signer, digest FROM network_repo_pack_receipts",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    let trust_path = receiver.state.join("trust.json");
    let mut policy = kimetsu_brain::signed_pack::TrustStore::load(&trust_path).unwrap();
    let receipt = |root: &Path, trust: &kimetsu_brain::signed_pack::TrustStore| {
        kimetsu_brain::mount::network_repo_pack_receipt(root, &context, trust, &signer, &digest)
    };
    assert_eq!(receipt(workspace, &policy), Some(2));
    let paths = kimetsu_core::paths::ProjectPaths::at_root(workspace);
    let lock = kimetsu_brain::lock::ProjectLock::acquire(&paths, "loopback test", None).unwrap();
    assert_eq!(pull(workspace)["deduped"], 2);
    drop(lock);
    let reset = network.workspace("restored-before-import");
    assert_eq!(receipt(&reset, &policy), None);
    assert_eq!(pull(&reset)["imported"], 2);
    policy.allow(&signer, &[MountLevel::Org]).unwrap();
    assert_eq!(receipt(workspace, &policy), None);
    policy.save(&trust_path).unwrap();
    assert_eq!(pull(workspace)["deduped"], 2);
    assert_eq!(receipt(workspace, &policy), Some(2));
    let id: String = conn
        .query_row(
            "SELECT memory_id FROM memories WHERE text = ?1",
            [initial],
            |row| row.get(0),
        )
        .unwrap();
    project::invalidate_memory(workspace, &id, None).unwrap();
    assert_eq!(receipt(workspace, &policy), None);
    assert_eq!(pull(workspace)["imported"], 1);
}

#[test]
fn repo_pack_receipt_replaces_the_previous_roster_generation() {
    let network = TestNetwork::new();
    let receiver = network.join("receiver");
    record(
        &network.alice.workspace,
        "Birch markers identify the north trail",
    );
    let share = network.alice.share();
    let first = json_output(receiver.request(&receiver.workspace, &[&share.peer], false));
    assert_eq!(first["imported"], 1);
    let (_, _, conn) = project::load_project_readonly(&receiver.workspace).unwrap();
    let receipts = || {
        let mut stmt = conn
            .prepare(
                "SELECT context, digest, length(CAST(records AS BLOB))
                      FROM network_repo_pack_receipts ORDER BY context",
            )
            .unwrap();
        stmt.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, usize>(2)?,
            ))
        })
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap()
    };
    let original = receipts();
    assert_eq!(original.len(), 1);
    drop(share);
    fs::remove_file(network.alice.state.join("ready.json")).unwrap();
    let _member = network.join("new-member");
    let share = network.alice.share();
    let second = json_output(receiver.request(&receiver.workspace, &[&share.peer], false));
    assert_eq!(second["digest"], first["digest"]);
    assert_eq!(second["deduped"], 1);
    let updated = receipts();
    assert_eq!(updated.len(), 1, "{updated:?}");
    assert_ne!(updated[0].0, original[0].0);
    assert_eq!(updated[0].1, original[0].1);
    assert_eq!(updated[0].2, original[0].2);
}

#[test]
fn live_share_refreshes_after_recording_a_repo_fact() {
    let network = TestNetwork::new();
    let receiver = network.join("receiver");
    let initial = "Birch markers identify the north trail";
    let late = "Willow markers identify the west trail";
    record(&network.alice.workspace, initial);
    let share = network.alice.share();
    let first = json_output(receiver.request(&receiver.workspace, &[&share.peer], false));
    let ready_file = network.alice.state.join("ready.json");
    let ready = || serde_json::from_slice::<Value>(&fs::read(&ready_file).unwrap()).unwrap();
    assert_eq!(ready()["digest"], first["digest"]);
    assert_eq!(active_on(&receiver.workspace, initial, MountLevel::Repo), 1);

    record(&network.alice.workspace, late);
    let recorded = Instant::now();
    let pulled = loop {
        let pulled = json_output(receiver.request(&receiver.workspace, &[&share.peer], false));
        if active_on(&receiver.workspace, late, MountLevel::Repo) == 1 {
            break pulled;
        }
        assert!(
            recorded.elapsed() < Duration::from_secs(10),
            "late fact did not arrive"
        );
        std::thread::sleep(Duration::from_millis(50));
    };
    let latency = recorded.elapsed();
    assert_ne!(pulled["digest"], first["digest"]);
    let deadline = Instant::now() + Duration::from_secs(1);
    while ready()["digest"] != pulled["digest"] {
        assert!(Instant::now() < deadline, "ready file kept the old digest");
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(ready()["peer"], share.peer);
    assert_eq!(pulled["imported"], 1);
    assert_eq!(pulled["deduped"], 1);
    println!(
        "{}",
        json!({"late_arrived_live": true, "pullable_after_ms": latency.as_secs_f64() * 1_000.0})
    );
}
