use std::cell::Cell;
use std::time::{Duration, Instant};

use kimetsu_brain::mount::MountGrants;
use kimetsu_brain::packs::MemoryExport;
use kimetsu_brain::signed_pack::{self, PackManifest, PackSigner, TrustStore};
use kimetsu_core::memory::MountLevel;
use serde_json::json;

use crate::{
    BusEndpoint, BusRelay, EndpointConfig, PackRequest, RosterAdmin, RosterEndpoint, SecretKey,
    SignedRoster,
};

#[derive(Clone, Copy, Default)]
pub(super) struct Stages {
    pub(super) fetch_hello: Duration,
    pub(super) transfer_with_verify: Duration,
    pub(super) sender_verify: Duration,
    pub(super) receiver_verify: Duration,
    pub(super) signed_import: Duration,
}

thread_local! {
    static STAGES: Cell<Option<Stages>> = const { Cell::new(None) };
}

pub(super) fn record(update: impl FnOnce(&mut Stages)) {
    STAGES.with(|slot| {
        if let Some(mut stages) = slot.get() {
            update(&mut stages);
            slot.set(Some(stages));
        }
    });
}

pub(super) struct Timer {
    start: Instant,
    store: fn(&mut Stages, Duration),
}

impl Timer {
    pub(super) fn start(store: fn(&mut Stages, Duration)) -> Self {
        Self {
            start: Instant::now(),
            store,
        }
    }
}

impl Drop for Timer {
    fn drop(&mut self) {
        record(|stages| (self.store)(stages, self.start.elapsed()));
    }
}

const TRIALS: usize = 5;

#[test]
#[ignore = "manual signed-pack stage profile on QUIC loopback"]
fn profile_signed_loopback_pull() {
    kimetsu_brain::user_brain::with_user_brain_disabled(|| {
        // The runtime drives both endpoints on one thread, so the test-only
        // timing slot sees the server and client for the same request.
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async {
                let sizes: &[usize] =
                    if std::env::var_os("KIMETSU_PULL_PROFILE_LARGE_ONLY").is_some() {
                        &[1_000, 5_000]
                    } else {
                        &[10, 100, 1_000, 5_000]
                    };
                for &facts in sizes {
                    profile_size(facts).await;
                }
            });
    });
}

async fn profile_size(facts: usize) {
    let root = tempfile::tempdir().unwrap();
    let sender_key = SecretKey::generate();
    let receiver_key = SecretKey::generate();
    let signer = PackSigner::generate().unwrap();
    let admin = RosterAdmin::generate().unwrap();
    let level = MountLevel::Repo;
    let members = [
        RosterEndpoint::new(sender_key.public(), &[level], [signer.public_key_hex()]).unwrap(),
        RosterEndpoint::new(receiver_key.public(), &[level], None::<&str>).unwrap(),
    ];
    let roster = SignedRoster::open(
        &admin.sign("pull-profile", &members).unwrap(),
        &admin.public_key_hex(),
    )
    .unwrap();
    let config = |secret_key, label: &str| EndpointConfig {
        secret_key,
        roster: roster.clone(),
        relay: BusRelay::Disabled,
        mdns: false,
        insecure_relay_tls: false,
        presence_path: root.path().join(format!("{label}.json")),
        roster_path: None,
        bind_v4: Some("127.0.0.1:0".parse().unwrap()),
        map_ports: false,
    };
    let sender = BusEndpoint::bind(config(sender_key, "sender"))
        .await
        .unwrap();
    let peer = sender.direct_addr().await.unwrap();
    let memories: Vec<_> = (0..facts)
        .map(|i| MemoryExport {
            text: format!(
                "Station {i:05} stores its calibration log in cabinet {}",
                i % 139
            ),
            scope: "repo".into(),
            kind: "fact".into(),
            confidence: 0.95,
            created_at: None,
        })
        .collect();
    let manifest = PackManifest {
        name: Some("pull-profile".into()),
        version: None,
        description: None,
        exported_at: None,
    };
    let json = signer
        .seal_json(&manifest, &["repo".into()], &memories)
        .unwrap();
    let gzip = signed_pack::encode_gzip(&json).unwrap();
    let announcement = sender.publish_pack(&gzip, &signer).unwrap();
    let mut grants = MountGrants::default();
    grants.allow_write(level);
    let mut trust = TrustStore::empty();
    trust.allow(&signer.public_key_hex(), &[level]).unwrap();
    let mut samples = [Vec::new(), Vec::new()];
    for trial in 0..TRIALS {
        let brain = root.path().join(format!("brain-{trial}"));
        std::fs::create_dir(&brain).unwrap();
        kimetsu_core::paths::git_init_boundary(&brain);
        kimetsu_brain::project::init_project_at_root(&brain, true).unwrap();
        for (mode, samples) in samples.iter_mut().enumerate() {
            let receiver = BusEndpoint::bind(config(receiver_key.clone(), "receiver"))
                .await
                .unwrap();
            STAGES.set(Some(Stages::default()));
            let start = Instant::now();
            let announcements = receiver.exchange_announcements(peer.clone()).await.unwrap();
            let exchange = start.elapsed();
            assert_eq!(announcements[0].digest, announcement.digest);
            let summary = receiver
                .request_pack(PackRequest {
                    peer: peer.clone(),
                    digest: announcements[0].digest.clone(),
                    destination: level,
                    grants: grants.clone(),
                    trust: trust.clone(),
                    brain: brain.clone(),
                })
                .await
                .unwrap();
            let total = start.elapsed();
            let stages = STAGES.replace(None).unwrap();
            assert_eq!(
                (summary.imported, summary.deduped),
                if mode == 0 { (facts, 0) } else { (0, facts) }
            );
            assert!(stages.sender_verify > Duration::ZERO);
            assert!(stages.receiver_verify > Duration::ZERO);

            let verify = Instant::now();
            let decoded = signed_pack::decode_pack_bytes(&gzip).unwrap();
            let verified = signed_pack::verify_pack_json(&decoded).unwrap();
            let import_verify_est = verify.elapsed();
            assert_eq!(verified.digest_hex, announcement.digest);
            samples.push([
                total,
                exchange,
                stages.fetch_hello,
                stages
                    .transfer_with_verify
                    .saturating_sub(stages.sender_verify),
                stages.sender_verify,
                stages.receiver_verify,
                stages.signed_import,
                import_verify_est,
                stages.signed_import.saturating_sub(import_verify_est),
            ]);
            receiver.close().await;
        }
    }
    for (mode, samples) in ["new", "dedup"].into_iter().zip(samples) {
        let median = |index: usize| {
            let mut values: Vec<_> = samples.iter().map(|row| row[index]).collect();
            values.sort_unstable();
            values[TRIALS / 2].as_secs_f64() * 1_000.0
        };
        println!(
            "{}",
            json!({
                "facts": facts, "gzip_bytes": gzip.len(), "mode": mode, "trials": TRIALS,
                "profile": if cfg!(debug_assertions) { "debug" } else { "release" },
                "total_ms": median(0), "announcements_ms": median(1), "fetch_hello_ms": median(2),
                "transfer_without_sender_verify_ms": median(3), "sender_verify_ms": median(4),
                "receiver_verify_ms": median(5), "signed_import_ms": median(6),
                "import_verify_est_ms": median(7), "import_rest_est_ms": median(8)
            })
        );
    }
    sender.close().await;
}
