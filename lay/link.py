"""Stands between rustc and the linker. Links the library once as usual, then again with the functions in other orders."""
import os, random, re, subprocess, sys
WIN = os.name == "nt"; a = sys.argv[1:]; real = [os.environ["REAL_LINK"]] if WIN else ["cc"]
text = " ".join(a)
if a and a[0].startswith("@") and len(a) == 1:
    raw = open(a[0][1:], "rb").read(); text = raw.decode("utf-16" if raw[:2] in (b"\xff\xfe", b"\xfe\xff") else "utf8")
lib = re.search(r"[^\s\"]*(?:squishdb\.dll\b|libsquishdb\.so\b)", text); dest = os.environ["LAY_OUT"]
r = subprocess.run(real + a)
if r.returncode or not lib or ("/DLL" if WIN else "-shared") not in text: sys.exit(r.returncode)
def link(name, extra, tool=real):
    d = f"{dest}/{name}"; os.makedirs(d, exist_ok=True)
    out = [f"/OUT:{d}/squishdb.dll", f"/IMPLIB:{d}/i.lib", f"/MAP:{d}/map.txt"] if WIN else None
    if WIN: cmd = tool + a + out + extra
    else: cmd = tool + [f"{d}/libsquishdb.so" if x.endswith("libsquishdb.so") else x for x in a] + extra
    p = subprocess.run(cmd, capture_output=True, text=True)
    if p.returncode: print(name, p.stdout[-3000:], p.stderr[-3000:], file=sys.stderr); sys.exit(1)
name = os.environ["LAY_NAME"]; pre = os.environ.get("PRE", "s"); link(name, [])
if os.environ.get("SEEDS"):
    if WIN:
        # Any function can be named: the linker of Rust takes an order file with local names too.
        lld = [os.environ["LLD"], "-flavor", "link"]; link(f"{pre}0", [], lld)
        names = sorted({m[1] for m in re.finditer(r"^\s*0001:[0-9a-f]{8}\s+(\S+)", open(f"{dest}/{name}/map.txt").read(), re.M)})
        for s in range(1, int(os.environ["SEEDS"]) + 1):
            random.Random(s).shuffle(names); o = f"{dest}/order{pre}{s}.txt"; open(o, "w").write("\n".join(names)); link(f"{pre}{s}", [f"/ORDER:@{o}", "/ignore:4037"], lld)
    else:
        for s in range(1, int(os.environ["SEEDS"]) + 1): link(f"{pre}{s}", [f"-Wl,--shuffle-sections=.text*={s}"])
