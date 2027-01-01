"""Compares the sections and functions of builds of the same source tree in the same path."""
import hashlib, os, re, struct, subprocess, sys
def sections(p):
    b = open(p, "rb").read(); out = {}
    if b[:4] == b"\x7fELF":
        off, = struct.unpack_from("<Q", b, 0x28); size, n, names = struct.unpack_from("<HHH", b, 0x3A)
        h = [struct.unpack_from("<IIQQQQ", b, off + i * size) for i in range(n)]; base = h[names][4]
        for name, kind, _, _, at, length in h: out[b[base + name:b.index(b"\0", base + name)].decode()] = b"" if kind == 8 else b[at:at + length]
    elif b[:2] == b"MZ":
        pe, = struct.unpack_from("<I", b, 0x3C); n, = struct.unpack_from("<H", b, pe + 6); opt, = struct.unpack_from("<H", b, pe + 20)
        for i in range(n):
            s = pe + 24 + opt + i * 40; length, _, raw, at = struct.unpack_from("<IIII", b, s + 8); out[b[s:s + 8].rstrip(b"\0").decode()] = b[at:at + min(length, raw)]
    else:
        n, = struct.unpack_from("<I", b, 16); at = 32
        for _ in range(n):
            cmd, size = struct.unpack_from("<II", b, at)
            if cmd == 0x19:
                for i in range(struct.unpack_from("<I", b, at + 64)[0]):
                    s = at + 72 + i * 80; length, off = struct.unpack_from("<QI", b, s + 40); zero = struct.unpack_from("<I", b, s + 64)[0] & 255 in (1, 12)
                    out[b[s + 16:s + 32].rstrip(b"\0").decode() + "," + b[s:s + 16].rstrip(b"\0").decode()] = b"" if zero else b[off:off + length]
            at += size
    assert out, p; return b, out
def functions(p):
    if os.name == "nt": return {}
    lines = subprocess.run(["nm", "-n", p], capture_output=True, text=True).stdout.splitlines(); s = [l.split(maxsplit=2) for l in lines if len(l.split(maxsplit=2)) == 3]
    s = [(int(a, 16), re.sub(r"17h[0-9a-f]{16}E", "", n)) for a, k, n in s if k in "tT"]; out = {}
    for (a, n), (e, _) in zip(s, s[1:]): out.setdefault(n, []).append((e - a, a))
    return out
ok = True
for f in os.listdir("out/old"):
    b0, s0 = sections(f"out/old/{f}")
    for v in ("old2", "first", "new"):
        b, s = sections(f"out/{v}/{f}"); d = [(n, len(s0.get(n, b"")), len(s.get(n, b"")), sum(x != y for x, y in zip(s0.get(n, b""), s.get(n, b"")))) for n in sorted(s0.keys() | s) if s0.get(n) != s.get(n)]
        code = [n for n in s0 if n.split(",")[-1] in (".text", "__text")]; assert len(code) == 1 and len(s0[code[0]]) > 10**6, (code, list(s0))
        print(f"CMP {f} old {v}: file {'SAME' if b == b0 else 'differs'}, code {'SAME' if s[code[0]] == s0[code[0]] else 'DIFFERS'} ({len(s[code[0]])} bytes), different sections (name, old, new, bytes): {d}")
        F, N = functions(f"out/old/{f}"), functions(f"out/{v}/{f}")
        sizes = lambda g, n: sorted(x for x, _ in g.get(n, []))
        diff = [(n[:110], sizes(F, n), sizes(N, n)) for n in F.keys() | N if sizes(F, n) != sizes(N, n)]; moved = sum([a for _, a in F[n]] != [a for _, a in N[n]] for n in F.keys() & N)
        if F: print(f"    {len(F)} functions, {moved} moved, {len(diff)} with another size: {diff[:12]}")
    b1, s1 = sections(f"out/first/{f}"); b2, s2 = sections(f"out/new/{f}"); c = next(n for n in s1 if n.split(",")[-1] in (".text", "__text"))
    print(f"CMP {f} first new: code {'SAME' if s1[c] == s2[c] else 'DIFFERS'} {len(s1[c])} {len(s2[c])}")
