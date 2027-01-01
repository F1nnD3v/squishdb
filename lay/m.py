"""Every query in new processes, all layouts in turns. Then where the time goes in the queries that move."""
import collections, hashlib, json, math, os, random, re, statistics as st, subprocess, sys, time
def digest(rows, sql):
    """Bit for bit. The order counts only if the outer query has an ORDER BY."""
    rows = [repr([x.hex() if isinstance(x, float) else x for x in row]) for row in rows]
    return hashlib.sha1("\n".join(rows if sql.rfind(" ORDER BY ") > sql.rfind(" FROM ") else sorted(rows)).encode()).hexdigest()
WIN = os.name == "nt"; FILE = "squishdb.dll" if WIN else "libsquishdb.so"
ROUNDS, SAMPLES = int(os.environ.get("ROUNDS", 7)), 8
FOCUS = [("clickbench", q) for q in ("Q3", "Q7", "Q21", "Q22", "Q24")] + [("nyc-taxi", "text equality on store_and_fwd_flag"), ("flights", "text equality on dest"), ("tpch", "Q1")]
if sys.argv[1:2] == ["w"]:
    sys.path[:0] = ["benchmarks", "bindings/python"]; from latency import open_engine
    _, execute, fetch, *_ = open_engine("squishdb", sys.argv[2])
    from squishdb import _ffi; print(json.dumps([os.getpid(), _ffi.load_library()._handle if WIN else 0]), flush=True)
    for line in sys.stdin:
        q = json.loads(line); end = time.perf_counter() + q.get("for", 0); n = 0
        while True:
            t = time.perf_counter(); r = execute(q["sql"]); rows = fetch(r); now = time.perf_counter(); ms = (now - t) * 1e3; del r; n += 1
            if now >= end: break
        print(json.dumps([ms, digest(rows, q["sql"]), n]), flush=True)
    sys.exit()
def start(v, db):
    p = subprocess.Popen([sys.executable, "lay/m.py", "w", db], stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True, env={**os.environ, "SQUISHDB_LIB_PATH": os.path.abspath(f"out/{v}/{FILE}")})
    p.pid_, p.base = json.loads(p.stdout.readline()); return p
def send(p, q): p.stdin.write(json.dumps(q) + "\n"); p.stdin.flush()
def ask(p, q): send(p, q); return json.loads(p.stdout.readline())
def stop(p): p.stdin.close(); p.wait()
names = sorted(v for v in os.listdir("out") if os.path.exists(f"out/{v}/{FILE}")); Q = json.load(open("st/q.json")); random.seed(1)
os.makedirs("res", exist_ok=True)

def measure():
    raw = {}; same = 0; spread = []
    for p, name, sql in Q:
        R = {v: [] for v in names}; h = set()
        for _ in range(ROUNDS):
            P = {v: start(v, f"st/{p}.db") for v in random.sample(names, len(names))}; T = {v: [] for v in names}
            for _ in range(SAMPLES):
                for v in random.sample(names, len(names)): x = ask(P[v], {"sql": sql}); T[v].append(x[0]); h.add(x[1])
            for v in names: R[v].append(T[v]); stop(P[v])
        raw[f"{p} {name}"] = R; same += len(h) == 1; late = {v: [st.median(t[4:]) for t in R[v]] for v in names}
        ratio = {v: st.median(y / x for x, y in zip(late["main"], late[v])) - 1 for v in names}; spread.append((p, name, ratio))
        print(f"RES {p} {name} | {st.median(late['main']):.2f} ms{'' if len(h) == 1 else ' ROWS DIFFER'} | " + " ".join(f"{v} {ratio[v]*100:+.1f}" for v in names if v != "main"), flush=True)
    json.dump(raw, open("res/raw.json", "w")); print("SUM equal rows:", same, "of", len(Q))
    for v in names: print("SUM", v, f"{(math.exp(st.mean(math.log(1 + r[v]) for *_, r in spread)) - 1) * 100:+.2f}%")

def sampler_windows(p, seconds):
    import ctypes as C; from ctypes import wintypes as W
    k, n = C.WinDLL("kernel32"), C.WinDLL("ntdll"); k.OpenProcess.restype = C.c_void_p; k.GetThreadContext.argtypes = [C.c_void_p, C.c_void_p]
    for f in (k.SuspendThread, k.ResumeThread, k.CloseHandle): f.argtypes = [C.c_void_p]
    n.NtGetNextThread.argtypes = [C.c_void_p, C.c_void_p, W.DWORD, W.DWORD, W.DWORD, C.c_void_p]; n.NtGetNextThread.restype = C.c_uint32
    proc = k.OpenProcess(0x1FFFFF, False, p.pid_); buf = C.create_string_buffer(1232 + 16); at = (C.addressof(buf) + 15) & ~15; hits = collections.Counter(); end = time.perf_counter() + seconds
    while time.perf_counter() < end:
        prev = None
        while True:
            t = C.c_void_p()
            if n.NtGetNextThread(proc, prev, 0x1A, 0, 0, C.byref(t)): break
            if prev: k.CloseHandle(prev)
            prev = t.value
            if k.SuspendThread(prev) != 0xFFFFFFFF:
                C.memset(at, 0, 1232); C.c_uint32.from_address(at + 0x30).value = 0x100001
                if k.GetThreadContext(prev, at): hits[C.c_uint64.from_address(at + 0xF8).value - p.base] += 1
                k.ResumeThread(prev)
        if prev: k.CloseHandle(prev)
        time.sleep(0.0005)
    k.CloseHandle(proc); return hits

def symbols(v):
    if WIN:
        s = [(int(m[2], 16) - 0x180000000, m[1]) for m in re.finditer(r"^\s*0001:[0-9a-f]{8}\s+(\S+)\s+([0-9a-f]{16})", open(f"out/{v}/map.txt").read(), re.M)]
    else:
        s = [(int(a, 16), n) for a, k, n in (l.split(maxsplit=2) for l in subprocess.run(["nm", "-n", f"out/{v}/{FILE}"], capture_output=True, text=True).stdout.splitlines() if l[0] != " ") if k in "tT"]
    return sorted(s)

def profile():
    import bisect; out = {}
    for p, name, sql in [q for q in Q if (q[0], q[1]) in FOCUS]:
        for v in names:
            w = start(v, f"st/{p}.db"); [ask(w, {"sql": sql}) for _ in range(4)]; S = symbols(v); A = [a for a, _ in S]; f = collections.Counter(); total = 0
            send(w, {"sql": sql, "for": 2.4})
            if WIN: hits = sampler_windows(w, 2)
            else:
                e = subprocess.run(["perf", "record", "-q", "-F", "4999", "-e", os.environ.get("EVENT", "cpu-clock:u"), "-p", str(w.pid_), "-o", "p.data", "--", "sleep", "2"], capture_output=True, text=True)
                e = subprocess.run(["perf", "script", "-i", "p.data", "-F", "ip,sym,symoff,dso"], capture_output=True, text=True); hits = collections.Counter(); at = {}
                for a, n in S: at.setdefault(n, a)
                for l in e.stdout.splitlines():
                    m = re.match(r"\s*([0-9a-f]+) (.*?)(?:\+0x([0-9a-f]+))? \((.*)\)$", l)
                    if m: hits[at[m[2]] + int(m[3] or "0", 16) if FILE in m[4] and m[2] in at else -1] += 1
            ms = json.loads(w.stdout.readline())[0]; stop(w)
            for a, c in hits.items():
                i = bisect.bisect_right(A, a) - 1
                if 0 <= i and a < A[-1]: f[f"{S[i][1]}|{S[i][0]:x}|{a - S[i][0]:x}"] += c
            out[f"{p} {name}|{v}"] = f; g = collections.Counter()
            for x, c in f.items(): g[tuple(x.split("|")[:2])] += c
            print(f"PROF {p} {name} {v} {ms:.2f} ms, {sum(f.values())} of {sum(hits.values())} samples:", "; ".join(f"{c*100//max(1,sum(f.values()))}% {n[-60:]} @{int(a,16)%64}" for (n, a), c in g.most_common(3)), flush=True)
    json.dump(out, open("res/prof.json", "w"))
{"measure": measure, "profile": profile}[sys.argv[1]]()
