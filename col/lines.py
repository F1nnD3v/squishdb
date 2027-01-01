import struct
exec(open("col/cmp.py").read().split("def functions")[0])
for f in ("squishdb", "libsquishdb.so"):
    (_, a), (_, b) = sections(f"out/old/{f}"), sections(f"out/new/{f}"); a, b = a[".data.rel.ro"], b[".data.rel.ro"]
    d = [(struct.unpack_from("<I", a, i)[0], struct.unpack_from("<I", b, i)[0]) for i in range(0, len(a), 4) if a[i:i + 4] != b[i:i + 4]]
    print("LINES", f, len(d), d)
