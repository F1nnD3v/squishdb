"""Memory of a process with 1 and 8 open connections that ran every TPC-H query twice."""
import ctypes, gc, json, os, re, subprocess, sys
if sys.argv[1:2] != ["w"]:
    for n in (1, 8):
        for v in ("base", "join", "base", "join"):
            subprocess.run([sys.executable, __file__, "w", v, str(n)], check=True, env={**os.environ, "SQUISHDB_LIB_PATH": os.path.abspath(f"out/{v}")})
    sys.exit()
sys.path.insert(0, "bindings/python"); import squishdb
def now():
    gc.collect()
    if os.name == "nt":
        class PMC(ctypes.Structure): _fields_ = [("cb", ctypes.c_uint32), ("faults", ctypes.c_uint32)] + [(f"x{i}", ctypes.c_size_t) for i in range(8)]
        k = ctypes.WinDLL("kernel32"); k.GetCurrentProcess.restype = ctypes.c_void_p; k.K32GetProcessMemoryInfo.argtypes = [ctypes.c_void_p, ctypes.c_void_p, ctypes.c_uint32]
        c = PMC(); c.cb = ctypes.sizeof(c); assert k.K32GetProcessMemoryInfo(k.GetCurrentProcess(), ctypes.byref(c), c.cb); return c.x6 / 2**20
    if sys.platform == "linux": return int(re.search(r"RssAnon:\s*(\d+)", open("/proc/self/status").read())[1]) / 1024
    return int(subprocess.check_output(["ps", "-o", "rss=", "-p", str(os.getpid())])) / 1024
v, n = sys.argv[2], int(sys.argv[3]); Q = [q[2] for q in json.load(open("st/q.json")) if q[0] == "tpch"]
C = [squishdb.connect("st/tpch.db", read_only=True) for _ in range(n)]; opened = now()
for c in C:
    for sql in Q * 2: c.execute(sql).fetchall()
idle = now(); [c.close() for c in C]; C.clear()
print(f"IDLE {v} {n} connections: open {opened:.1f} MiB, after the queries {idle:.1f} MiB, closed {now():.1f} MiB", flush=True)
