#!/usr/bin/env python3
"""Linux release-process benchmark. Pass exact baseline and feature CLI binaries."""

import argparse
import contextlib
import json
import os
from pathlib import Path
import signal
import socket
import subprocess
import tempfile
import time


def cli(binary, env, cwd, *args, input=None):
    return subprocess.run([binary, *map(str, args)], env=env, cwd=cwd,
                          input=input, text=True, capture_output=True, check=True,
                          timeout=30).stdout


def run_until(test):
    deadline = time.monotonic() + 30
    while time.monotonic() < deadline:
        value = test()
        if value:
            return value
        time.sleep(0.05)
    raise TimeoutError("workspace sync benchmark condition not reached")


@contextlib.contextmanager
def process(binary, env, cwd, *args):
    with subprocess.Popen([binary, *map(str, args)], env=env, cwd=cwd,
                          stdout=subprocess.DEVNULL) as child:
        try:
            yield child
        finally:
            if child.poll() is None:
                child.send_signal(signal.SIGINT)
                try:
                    child.wait(timeout=5)
                except subprocess.TimeoutExpired:
                    child.kill()


def sample(pid):
    if pid is None:
        return 0, 0, 0
    proc = Path("/proc") / str(pid)
    stat = (proc / "stat").read_text().rsplit(")", 1)[1].split()
    cpu = (int(stat[11]) + int(stat[12])) / os.sysconf("SC_CLK_TCK")
    schedules = 0
    for task in (proc / "task").glob("*/schedstat"):
        try:
            schedules += int(task.read_text().split()[2])
        except FileNotFoundError:
            pass
    rss = next(int(line.split()[1]) for line in (proc / "status").read_text().splitlines()
               if line.startswith("VmRSS:"))
    return cpu, schedules, rss


def loopback_bytes():
    for line in Path("/proc/net/dev").read_text().splitlines():
        if line.strip().startswith("lo:"):
            return int(line.split(":")[1].split()[8])
    raise RuntimeError("no loopback interface")


def idle(pid, seconds):
    cpu, schedules, rss = sample(pid)
    start, sent = time.monotonic(), loopback_bytes()
    while (left := seconds - (time.monotonic() - start)) > 0:
        time.sleep(min(1, left))
        rss = max(rss, sample(pid)[2])
    elapsed = time.monotonic() - start
    end_cpu, end_schedules, _ = sample(pid)
    return dict(cpu_pct=100 * (end_cpu - cpu) / elapsed, peak_rss_mib=rss / 1024,
                schedules_per_min=60 * (end_schedules - schedules) / elapsed,
                loopback_bytes_per_min=60 * (loopback_bytes() - sent) / elapsed)


def trial(args, root, number):
    home = root / "home"
    home.mkdir()
    env = dict(PATH=os.environ["PATH"], HOME=str(home), KIMETSU_USER_BRAIN="0")
    if "RAYON_NUM_THREADS" in os.environ:
        env["RAYON_NUM_THREADS"] = os.environ["RAYON_NUM_THREADS"]
    base, branch = args.main, args.branch

    def workspace(name):
        path = root / name
        path.mkdir()
        subprocess.run(["git", "init", "-q", path], env=env, check=True)
        cli(base, env, path, "init")
        return path, root / (name + "-network")

    def invite(admin, member):
        code = json.loads(cli(base, env, root, "network", "invite", "--json",
                              "--state-dir", admin))["code"]
        cli(base, env, root, "network", "join", "--state-dir", member, input=code + "\n")

    def remember(workspace, text):
        cli(branch, env, workspace, "brain", "memory", "add", "--scope", "repo", text)

    def recall(binary, workspace, query):
        bundle = json.loads(cli(binary, env, workspace, "brain", "context", "--json",
                                "--no-ambient", query))
        return any(query in capsule["summary"] for capsule in bundle["capsules"])

    def emit(case, **metrics):
        print(json.dumps(dict(trial=number, case=case, **metrics)), flush=True)

    def status(workspace, state):
        return json.loads(cli(branch, env, workspace, "network", "status", "--json",
                              "--state-dir", state))

    publishers = [workspace(f"publisher-{index}") for index in range(args.peers)]
    receiver, receiver_state = workspace("receiver")
    env["KIMETSU_NETWORK_DIR"] = str(receiver_state)
    zero, zero_state = workspace("zero")
    cli(base, env, zero, "network", "invite", "--state-dir", zero_state)
    for _, member in publishers[1:] + [(receiver, receiver_state)]:
        invite(publishers[0][1], member)

    with contextlib.ExitStack() as stack:
        peers = []
        for index, (ws, state) in enumerate(publishers):
            remember(ws, f"Survey station {index} stores calibration cards beside the oaks")
            ready = state / "ready.json"
            stack.enter_context(process(base, env, ws, "network", "share", "--state-dir",
                                        state, "--ready-file", ready, "--no-mdns",
                                        "--bind", "127.0.0.1:0"))
            peers.append(run_until(lambda: ready.exists() and json.loads(ready.read_text()))["peer"])
        # Share is the existing running-node baseline. A separate pull-only
        # sync process is measurable directly and does not publish this brain.
        with process(base, env, receiver, "network", "share", "--state-dir", receiver_state,
                     "--ready-file", (ready := root / "off.json"), "--no-mdns",
                     "--bind", "127.0.0.1:0") as off:
            run_until(ready.exists)
            emit("off", **idle(off.pid, args.seconds))
        with process(branch, env, zero, "network", "sync", "--state-dir", zero_state,
                     "--bind", "127.0.0.1:0", "--no-mdns", "--interval", args.interval) as sync:
            run_until(lambda: status(zero, zero_state)["workspace_sync"])
            emit("sync-zero", **idle(sync.pid, args.seconds))
        flags = [item for peer in peers for item in ("--peer", peer)]
        with process(branch, env, receiver, "network", "sync", "--state-dir", receiver_state,
                     "--bind", "127.0.0.1:0", "--no-mdns", "--interval", args.interval,
                     *flags) as sync:
            def ready_peers():
                view = status(receiver, receiver_state)["workspace_sync"]
                return view and len(view["peers"]) == args.peers and all(
                    not peer["stale"] for peer in view["peers"].values()
                )

            run_until(ready_peers)
            emit("sync-unchanged", **idle(sync.pid, args.seconds))
            text = "Willow markers identify the west trail beyond the orchard"
            remember(publishers[0][0], text)
            start = time.monotonic()
            run_until(lambda: recall(branch, receiver, text))
            emit("propagation", seconds=time.monotonic() - start)

    with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as offline:
        offline.bind(("127.0.0.1", 0))
        offline_peer = peers[0].split("@")[0] + "@" + ":".join(map(str, offline.getsockname()))

        def measure(binary, name):
            start = time.monotonic()
            assert recall(binary, receiver, text)
            emit(name, seconds=time.monotonic() - start)

        if number % 2:
            measure(base, "offline-main")
        with process(branch, env, receiver, "network", "sync", "--state-dir", receiver_state,
                     "--bind", "127.0.0.1:0", "--no-mdns", "--interval", args.interval,
                     "--peer", offline_peer):
            # The sender has no listener. Measure while its receiver is
            # attempting network I/O rather than after shutting down sync.
            offline.settimeout(30)
            offline.recv(65535)
            measure(branch, "offline-branch")
        if number % 2 == 0:
            measure(base, "offline-main")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("main", type=lambda path: Path(path).resolve(strict=True))
    parser.add_argument("branch", type=lambda path: Path(path).resolve(strict=True))
    parser.add_argument("--trials", type=int, default=5)
    parser.add_argument("--seconds", type=float, default=60)
    parser.add_argument("--peers", type=int, default=3)
    parser.add_argument("--interval", type=int, default=5)
    parser.add_argument("--scratch", type=Path, default=Path.home())
    args = parser.parse_args()
    if min(args.trials, args.seconds, args.peers) <= 0:
        parser.error("trials, seconds, and peers must be positive")
    for number in range(1, args.trials + 1):
        with tempfile.TemporaryDirectory(prefix="kimetsu-sync-benchmark-", dir=args.scratch) as root:
            trial(args, Path(root), number)


if __name__ == "__main__":
    main()
