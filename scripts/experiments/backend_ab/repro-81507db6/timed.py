import runpy, sys, time
sys.path.insert(0, "/workspace/fuse/e0s/kimetsu/scripts")
import retrieval_eval as rs
orig_ctx, orig_init = rs.MCP.context, rs.MCP.__init__
def init(self, *a, **k):
    t = time.monotonic(); orig_init(self, *a, **k)
    print(f"TIMING mcp_start {time.monotonic()-t:.2f}s log={(a[3] if len(a)>3 else k.get("log_path")).name}", flush=True)
def ctx(self, q):
    t = time.monotonic(); r = orig_ctx(self, q)
    print(f"TIMING brain_context {time.monotonic()-t:.2f}s capsules={len(r.get('capsules') or [])}", flush=True)
    return r
rs.MCP.__init__, rs.MCP.context = init, ctx
sys.argv = ["backend_ab_eval.py"] + sys.argv[1:]
runpy.run_path("/workspace/fuse/backend-ab/as-run/backend_ab_eval.py.dbdb3ecc", run_name="__main__")
