"""Time MCP start and brain_context around backend_ab_eval.py.

The committed timed.log was produced on the box by wrapping the as-run eval
dbdb3ecc three times, with the scorer loaded from
/workspace/fuse/e0s/kimetsu/scripts. This copy defaults to repo-relative
paths. Override with KIMETSU_SCRIPTS_DIR and EVAL.
"""
import os, runpy, sys, time
from pathlib import Path

HERE = Path(__file__).resolve().parent
REPO = HERE.parents[3]
SCRIPTS = Path(os.environ.get("KIMETSU_SCRIPTS_DIR", REPO / "scripts"))
EVAL = os.environ.get("EVAL", str(HERE.parent / "backend_ab_eval.py"))

sys.path.insert(0, str(SCRIPTS))
import retrieval_eval as rs

orig_ctx, orig_init = rs.MCP.context, rs.MCP.__init__

def init(self, *a, **k):
    t = time.monotonic(); orig_init(self, *a, **k)
    log = (a[3] if len(a) > 3 else k.get("log_path"))
    name = getattr(log, "name", log)
    print(f"TIMING mcp_start {time.monotonic()-t:.2f}s log={name}", flush=True)

def ctx(self, q):
    t = time.monotonic(); r = orig_ctx(self, q)
    print(f"TIMING brain_context {time.monotonic()-t:.2f}s capsules={len(r.get('capsules') or [])}", flush=True)
    return r

rs.MCP.__init__, rs.MCP.context = init, ctx
sys.argv = [EVAL] + sys.argv[1:]
runpy.run_path(EVAL, run_name="__main__")
