"""Every query in new processes, all variants in turns. Times, page faults and peak memory."""
import ctypes, hashlib, json, math, os, random, statistics as st, subprocess, sys, time
WIN, LINUX = os.name == "nt", sys.platform == "linux"
KEEP = {"MALLOC_MMAP_THRESHOLD_": "1000000000", "MALLOC_TRIM_THRESHOLD_": "4000000000"}
VAR = {"base": ("base", {}), "copy": ("copy", {}), "keep": ("keep", {}), **({"glibc": ("base", KEEP)} if LINUX else {})}
ROUNDS, SAMPLES = 9, 10
if sys.argv[1:2] == ["w"]:
    sys.path[:0] = ["benchmarks", "bindings/python"]; from latency import open_engine, own_peak_rss
    if WIN:
        class PMC(ctypes.Structure): _fields_ = [("cb", ctypes.c_uint32), ("faults", ctypes.c_uint32)] + [(f"x{i}", ctypes.c_size_t) for i in range(8)]
        k = ctypes.WinDLL("kernel32"); k.GetCurrentProcess.restype = ctypes.c_void_p; k.K32GetProcessMemoryInfo.argtypes = [ctypes.c_void_p, ctypes.c_void_p, ctypes.c_uint32]
        def faults(): c = PMC(); c.cb = ctypes.sizeof(c); assert k.K32GetProcessMemoryInfo(k.GetCurrentProcess(), ctypes.byref(c), c.cb); return c.faults
    else:
        import resource
        def faults(): return resource.getrusage(resource.RUSAGE_SELF).ru_minflt
    _, execute, fetch, *_ = open_engine("squishdb", sys.argv[2])
    from squishdb import _ffi; lib = _ffi.load_library(); trace = getattr(lib, "squishdb_trace", None) if sys.argv[3] == "trace" else None
    kept = getattr(lib, "squishdb_kept", None) if sys.argv[3] == "keep" else None
    if kept: kept.restype = ctypes.c_size_t
    for line in sys.stdin:
        q = json.loads(line)
        if trace: trace(1 if q.get("print") else 0)
        a = faults(); t = time.perf_counter(); r = execute(q["sql"]); rows = fetch(r); ms = (time.perf_counter() - t) * 1e3; b = faults(); del r
        if trace: trace(1 if q.get("trace") else 0)
        print(json.dumps([ms, b - a, hashlib.sha1(repr(rows).encode()).hexdigest(), own_peak_rss() / 2**20, kept() / 2**20 if kept else 0]), flush=True)
    sys.exit()
def start(v, lib, env, db): return subprocess.Popen([sys.executable, "col/m.py", "w", db, v], stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True, env={**os.environ, **env, "SQUISHDB_LIB_PATH": os.path.abspath(f"out/{lib}")})
def ask(p, q): p.stdin.write(json.dumps(q) + "\n"); p.stdin.flush(); return json.loads(p.stdout.readline())
Q = json.load(open("st/q.json"))
if sys.argv[1:] == ["trace"]:
    for p, name, sql in Q:
        w = start("trace", "trace", {}, f"st/{p}.db"); f = []
        for i in range(8): 
            if i == 7: print(f"TRACE {p} {name}", file=sys.stderr, flush=True)
            f.append(ask(w, {"sql": sql, "trace": i == 7})[1])
        w.stdin.close(); w.wait(); print("  faults per run", f, file=sys.stderr, flush=True)
    sys.exit()
random.seed(1); names = list(VAR); G = {}
for p, name, sql in Q:
    R = {v: [] for v in VAR}
    for i in range(ROUNDS):
        P = {v: start(v, *VAR[v], f"st/{p}.db") for v in random.sample(names, len(names))}; T = {v: [] for v in VAR}
        for s in range(SAMPLES):
            for v in random.sample(names, len(names)): T[v].append(ask(P[v], {"sql": sql}))
        for v in VAR: R[v].append(T[v]); P[v].stdin.close(); P[v].wait()
    hs = {x[2] for r in R.values() for t in r for x in t}; out = "" if len(hs) == 1 else f" ROWS DIFFER {len(hs)}"
    for v in VAR:
        for part, (a, b) in {"early": (1, 4), "late": (4, SAMPLES)}.items():
            m = st.median(st.median(x[0] for x in t[a:b]) for t in R[v]); f = st.median(st.median(x[1] for x in t[a:b]) for t in R[v])
            base = [st.median(x[0] for x in t[a:b]) for t in R["base"]]; me = [st.median(x[0] for x in t[a:b]) for t in R[v]]
            ratio = st.median(y / x for x, y in zip(base, me)); G.setdefault((v, part), []).append((p, ratio))
            out += f" | {v} {part} {m:.2f} f{f:.0f}" + ("" if v == "base" else f" {(ratio-1)*100:+.1f}%")
        out += f" peak {max(t[-1][3] for t in R[v]):.0f}" + (f" kept {max(t[-1][4] for t in R[v]):.0f}" if v == "keep" else "")
    print(f"RES {p} {name}{out}", flush=True)
for (v, part), r in G.items():
    g = lambda x: f"{(math.exp(st.mean(math.log(y) for y in x))-1)*100:+.1f}%"
    print("SUM", v, part, "all", g([y for _, y in r]), *(f"{p} {g([y for q, y in r if q == p])}" for p in dict.fromkeys(q for q, _ in r)), flush=True)
