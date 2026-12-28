<div align="center">

<img src="https://kimetsu.dev/kimetsu-logo.png" alt="Kimetsu logo" width="200" />

# Kimetsu

### Give your coding agent a memory that gets sharper every run.

*Kimetsu* (鬼滅), "demon slayer." It slays the demon every agent fights: amnesia.

[![crates.io](https://img.shields.io/badge/crates.io-kimetsu--cli-orange)](https://crates.io/crates/kimetsu-cli)
[![license](https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-blue)](#license)
[![rust](https://img.shields.io/badge/rust-1.94.1%2B-informational)](https://www.rust-lang.org)

<img src="https://kimetsu.dev/demo.gif" alt="Kimetsu demo: one-command setup, selftest, record a lesson, retrieve it by meaning" width="720" />

</div>

---

## What is Kimetsu

Coding agents are brilliant and forgetful. Every session starts from zero: the
same wrong turns, the same re-explained conventions, the same exploration you
already paid for last week.

Kimetsu is a sidecar brain for your agent. One Rust binary and one SQLite file
per project, wired into Claude Code, Codex, Cursor, Grok Bot, Pi, or OpenClaw over MCP
([host adapters](docs/host-adapters.md)),
or driven from its own terminal chat. It captures the lessons an agent earns,
learns which ones actually help, and hands them back before the next task. The
default memory pipeline calls no LLM: storage and retrieval are local, free, and
offline-capable.

An [experimental decision-provider pass](examples/decisions/README.md) is available
for explicit `brain context --decisions` calls using TypeSafe Jev, OpenAI
Decisions, or Perplexity Decisions. It sends selected evidence to the chosen
service, requires an existing API key and a user-chosen threshold, and can incur
charges. Configuring it does not change Pi, MCP, hooks, or default retrieval.

| | |
|---:|---|
| **89.4%** | LoCoMo, the long-conversation memory benchmark, full 1,540-question set |
| **73.3%** | BEAM 100K memory benchmark, matching the prior public state of the art, model-free |
| **66.0%** | BEAM 1M, ahead of mem0's self-reported 62% at the same bucket |
| **83.0%** | LongMemEval, the public long-term-memory benchmark |
| **13x** | cheaper per solved task: $0.19 vs $2.47 on a 16-task Terminal-Bench slice |
| **~1M** | memories held in ~3 GB RAM with sub-2s retrieval, one SQLite file |
| **$0** | Default API cost to store and recall: zero LLM calls in the default memory pipeline |

---

## Quickstart

```bash
npm install -g kimetsu-ai
kimetsu npm-flavor embeddings        # one-time: enable semantic retrieval
cd /your/project
kimetsu setup --host claude-code     # or: codex | openclaw | pi
kimetsu doctor --selftest            # records a memory and retrieves it
```

Other install paths (cargo, prebuilt archives) and host-wiring details are in
**[the install guide](https://kimetsu.dev/docs/install)**.

---

## What it does

- **Remembers what matters.** Project conventions, failure patterns, the exact
  command that regenerates your schema. Captured once, retrieved by meaning,
  even when you phrase it differently.
- **Speaks first.** Most memory waits to be asked. Kimetsu is proactive: a
  session-start digest, an episodic resume, and pre-task context mean the
  agent's first turn already knows the repo, your conventions, and what you
  were doing last time.
- **Learns what helps.** Memories the model cites before solving a problem get
  promoted. Stale advice and silent passengers decay and get pruned.
- **Answers, not just injects.** `kimetsu ask` composes a grounded, cited
  answer from memory using a local model: zero frontier tokens, works offline.
  Lessons cited often enough graduate into runnable skills.
- **Pays for itself.** ~13x cheaper per solved task than a no-brain baseline on
  a recorded Terminal-Bench slice, and the ROI ledger shows the savings on your
  own work.
- **Stays yours.** The whole brain is one SQLite file per project. No external
  vector DB, no cloud, no telemetry. Back it up with `cp`.

---

## How it works

<img src="https://kimetsu.dev/how-it-works.svg" alt="How Kimetsu works: the host agent asks the broker for context, the broker scores candidates from brain.db by relevance, usefulness, freshness, and scope, injects the top memories into the agent run, and the run cites what helped so cited memories rise and stale ones decay" width="960" />

1. **Before a task**, the broker walks your project brain and your
   cross-project user brain, scores every candidate, and injects the top few
   inside an adaptive token budget.
2. **While it works**, Kimetsu surfaces known pitfalls before the first
   attempt, and the model cites the memories that actually help.
3. **After the task**, cited memories get promoted, unused advice decays on a
   half-life curve, and non-trivial sessions auto-harvest their lessons.

Full mechanics: scoring, citations, decay, conflict detection, retrieval
levels, and the daemon, in
**[How Kimetsu Works](https://kimetsu.dev/docs/how-kimetsu-works)**.

---

## Share your brain

A brain is a portable file. Export it as a pack, hand it to a teammate, merge
theirs into yours, or swap a whole brain in and out. Onboard a new machine or a
new hire with one import.

```bash
# export a shareable pack (always gzip-compressed, always security-scrubbed)
kimetsu brain export onboarding.json.gz --name rust-conventions --version 1.0.0

# merge a pack into your brain (additive, dedups against what you already know)
kimetsu brain import onboarding.json.gz

# install straight from a URL
kimetsu brain import https://example.com/packs/rust-conventions.json.gz

# swap: replace your current memories in the pack's scope (reversible)
kimetsu brain import other-brain.json.gz --mode replace --yes
```

Every export is scrubbed before it leaves your machine: credentials and PII
are redacted automatically, and `--strict` aborts the export if anything was
found. `kimetsu brain export --scope repo --sign-key signer.json` writes
`kimetsu_pack` 2. The signature is Ed25519 over a BLAKE3 digest of the
scrubbed canonical body (`kimetsu-canon-json/1`). `~/.kimetsu/trust.json`
lists the public keys allowed to merge into a mount. A valid signature from
an unlisted key is quarantined. A scope outside the signed list is rejected
and does not touch the database. Unsigned v1 packs still import into the
mount you name. Merge is idempotent, so re-importing is safe. Replace supersedes rather
than deletes, so a swap can always be undone. Roster members share that signed
pack on the bus. Release builds include it as `kimetsu network` (it stays
quiet until you invite or join). `kimetsu brain sync` is the offline complement: a directory of
allowlisted event-log batches, not an unsigned pack import, and it does not dial
the bus. **[Kimetsu Remote](https://kimetsu.dev/docs/remote)** stays an HTTP
checkpoint server and does not dial the bus either.

After joining, run `kimetsu network sync --workspace /path/to/repo` to opt
that workspace into automatic pulls while the command is running. It does
not publish; use `network share` separately on publishing peers. Sync polls
roster peers about every 30 seconds by default and backs off when a peer is
unreachable. `network status --workspace /path/to/repo --json` and MCP's
`kimetsu_network_status` report the workspace's last attempt, last success,
errors, and that attempt's imported and quarantined counts per peer. Status
and ordinary recall do not contact peers. A peer is stale after an error or
if it has not synced successfully within three configured intervals.

---

## Benchmarks vs other memory systems

Kimetsu's memory pipeline (ingest, store, retrieve, rerank) makes **zero LLM
calls**: FTS5 + local embeddings + a local cross-encoder. mem0 / Cognee / Zep /
Letta call a model to distill memories at write time **and** keep an LLM in the
retrieval loop (mem0's own 2026 figures report ~7,000 tokens per retrieval
call, a metered cost on every question). Kimetsu lands in the same accuracy
band without the LLM, the bill, or the cloud.

| benchmark | Kimetsu (local, model-free) | mem0 | Cognee |
|-----------|-----------------------------|------|--------|
| **BEAM 1M** (matched bucket) | **66.0%** | 62% | not reported |
| BEAM 100K | **73.3%** | n/a | 79% |
| BEAM 10M | future work | 48.6% | 67% |
| LongMemEval (`_s`) | **83.0%** (200-q) · ~80.9% weighted | 94.4% (full set, their reader) | not reported |

Honest, not cherry-picked: our LongMemEval is a 200-question slice (not the
full 500), our BEAM-1M is 15 of 35 conversations with a Codex reader vs mem0's
full set on their own harness, Cognee (a knowledge-graph system with an LLM in
the loop) leads at 100K/10M, and vendor numbers are self-reported. We ship the
exact harness, reader, and settings so ours can be checked. Per-ability tables,
caveats, and reproduction steps:
**[the memory benchmark](https://kimetsu.dev/docs/memory-benchmark)**.

Retrieval itself is benchmarked too: recall@4 0.949 and MRR 0.914 at ~138 ms
with the default reranker (up to 0.975 / 0.933 with the quality-best one), on a
210-case dataset of real exported memories. Reproduce or re-tune on your own
corpus with `kimetsu brain bench`.

`scripts/retrieval_eval.py` reruns lexical, vector, fused, and fused+reranker
(floor 0 and 0.3) on one binary. It accepts a LongMemEval oracle file, a LoCoMo
export, or the bundled fixture at `scripts/fixtures/retrieval_eval.json`. The
fixture run is a smoke measurement, not a LoCoMo or LongMemEval score. One ONNX
thread is pinned and peak RSS is logged.

```bash
python3 scripts/retrieval_eval.py --self-test
python3 scripts/retrieval_eval.py \
  --dataset scripts/fixtures/retrieval_eval.json \
  --bin target/debug/kimetsu \
  --out retrieval-eval.jsonl
```

---

## Experiment E0

Experiment E0 runs that harness on the settings a fresh `kimetsu init` writes. `--profile bench` keeps `retrieval.level` at `deep` and omits `min_semantic_score` from the MCP call, so the binary keeps the config auto floor (0.35 for bge). The bench base also turns off `kimetsu.use_user_brain`, `broker.session_dedupe`, and `broker.warm_start`. Lexical and fused set `embedder.reranker` to `off`, because the MCP server loads TinyBERT whenever that field names a model. The two rerank arms set TinyBERT explicitly, one with `broker.rerank_min_score` 0 and one with the shipped 0.3.

`--profile script` (the default) is the base printed above: `retrieval.level` `custom` and every floor at 0, including `min_semantic_score`. `python3 scripts/retrieval_eval.py --self-test` checks that default and checks the bench profile against `scripts/fixtures/retrieval_eval.json`.

Point the adapter at a LoCoMo bench export and a LongMemEval oracle file. `full-dataset.json` supplies conv-26 history lines (the chunk text) and questions. `locomo10.json` is the LoCoMo file used to check that question text. `longmemeval_oracle.json` is the oracle file. The default conversation is `conv-26`.

```bash
python3 scripts/prepare_e0_data.py \
  --full-dataset /path/to/full-dataset.json \
  --locomo /path/to/locomo10.json \
  --longmemeval /path/to/longmemeval_oracle.json \
  --out /path/to/e0-data

scripts/experiments/e0/run_e0.sh --data-dir /path/to/e0-data --out /path/to/e0-results
```

`run_e0.sh` waits for free RAM, builds a release binary with embeddings, runs both passes, and diffs them. One dataset on a binary you already built:

```bash
python3 scripts/e0_eval.py \
  --bin target/release/kimetsu \
  --profile bench \
  --dataset /path/to/e0-data/locomo-conv26.json \
  --name locomo-conv26 \
  --out /path/to/e0-results/run1/locomo-conv26.jsonl

python3 scripts/experiments/e0/summarize_e0.py summary /path/to/e0-results/run1
python3 scripts/experiments/e0/summarize_e0.py diff \
  /path/to/e0-results/run1 /path/to/e0-results/run2 \
  /path/to/e0-results/determinism-diff.md
```

Questions with no gold turn in the haystack stay in the fixture with `scored` false. Recall and MRR use the scored questions. Empty rate and capsule counts use every question. The vector arm is still cosine over the blobs that binary stored.

The files `scripts/experiments/e0/prepare_data.py`, `e0_eval.py`, and `summarize_e0.py` are the copies from the pinned run, with checksums in [scripts/experiments/e0/README.md](scripts/experiments/e0/README.md).

---

## Command reference

| Command | What it does |
|---------|--------------|
| `kimetsu setup --host <h>` | Wire the brain into a host agent (init + install + selftest) |
| `kimetsu chat` | Standalone terminal coding assistant with the same brain |
| `kimetsu brain memory add` | Record a durable lesson by hand |
| `kimetsu brain context "<q>"` | Broker-ranked context bundle for a query |
| `kimetsu ask "<q>"` | Grounded, cited answer from memory (local model) |
| `kimetsu resume` / `kimetsu checkpoint` | Pick up where the last session left off |
| `kimetsu brain export` / `import` | Share brains: scrubbed packs, merge or replace, file or URL |
| `kimetsu brain sync` | Offline directory replica of the allowlisted event log |
| `kimetsu network` | Invite, join, share, request, or opt in to workspace sync for signed repo packs |
| `kimetsu brain skills` | Turn often-cited lessons into runnable skills |
| `kimetsu brain insights` / `roi` | Is the brain helping, and did it pay for itself |
| `kimetsu brain tune` | Self-tune retrieval against your own query history |
| `kimetsu brain bench` | Benchmark retrieval on your own corpus |

The full command surface, configuration keys, and maintenance commands are in
**[How Kimetsu Works](https://kimetsu.dev/docs/how-kimetsu-works)** and
**[the install guide](https://kimetsu.dev/docs/install)**.

---

## Kimetsu Remote (beta)

Share one brain per repository from a server over HTTP MCP, for a team or for
yourself across machines:

```bash
# server
export KIMETSU_MCP_ENABLE_WRITE_TOOLS=1  # opt in to authenticated memory writes
kimetsu-remote serve --addr 127.0.0.1:8787 --data /srv/kimetsu-brains --token <secret>
# each client
kimetsu plugin install claude-code --remote https://kimetsu.example.com:8787
```

Bearer auth, per-repo brains, an optional shared org-brain, server-side repo
ingest, TLS, Prometheus metrics, and a server-side reranker. Full setup in
**[the Kimetsu Remote guide](https://kimetsu.dev/docs/remote)**.
Write tools are disabled by default; omit the opt-in above for read-only use.

For disposable containers or Lambda, select an external durable checkpoint store
with `--storage postgres|redis|dynamodb`. Each request rebuilds a private SQLite
retrieval projection and publishes changes atomically before replying. Instances
share state and rate limits through the store. `--storage sqlite` also supports
checkpoints on a persistent filesystem; existing `--data` mode remains available.
See [storage configuration and limits](docs/remote-storage.md) and
[HTTP Compose / Lambda SAM examples](deploy/remote-stateless/README.md).

---

## Docs

- **[v2.8.0 answerability and metrics](docs/answerability.md#v280-metrics)**: opt-in scoped facts,
  partial/conflicting evidence, configuration and limits. On the new 45-query
  synthetic fixture, unwanted injections fell **15/18 → 3/18**, with **24/27 hits
  retained**; this is not a new overall benchmark score. [Measured report](docs/audits/2026-09-07-structured-facts.md).

- **[Install & host wiring](https://kimetsu.dev/docs/install)**: every install path, host
  wiring, auto-harvest and distiller setup, maintenance commands.
- **[How Kimetsu Works](https://kimetsu.dev/docs/how-kimetsu-works)**: the brain, the broker,
  citations, decay, conflict detection, the MCP surface, retrieval models and
  benchmarking, configuration, the bridge, and doctor.
- **[Local models](https://kimetsu.dev/docs/local-models)**: run fully local with Ollama.
- **[Kimetsu Remote](https://kimetsu.dev/docs/remote)**: server setup, org brain, TLS, clients.
- **[CHANGELOG](https://kimetsu.dev/docs/changelog)**: what shipped in each release.

---

## License

Dual-licensed under [MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE),
your choice.
