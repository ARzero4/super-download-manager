"""Render the SDM icon (same design as sdm-platform/src/icon.rs) to PNGs. Stdlib only."""
import math, struct, sys, zlib, pathlib

def lerp(a, b, t): return a + (b - a) * t

def in_arrow(x, y):
    shaft = abs(x - 0.5) < 0.085 and 0.2 < y < 0.56
    head = 0.46 <= y <= 0.72 and abs(x - 0.5) < (0.72 - y) * 0.95
    base = 0.76 < y < 0.83 and abs(x - 0.5) < 0.24
    return shaft or head or base

def render(size, ss=4):
    rows = []
    for y in range(size):
        row = bytearray([0])
        for x in range(size):
            acc = [0.0, 0.0, 0.0, 0.0]
            for sy in range(ss):
                for sx in range(ss):
                    fx = (x + (sx + 0.5) / ss) / size
                    fy = (y + (sy + 0.5) / ss) / size
                    if math.hypot(fx - 0.5, fy - 0.5) > 0.47:
                        continue
                    if in_arrow(fx, fy):
                        c = (255, 255, 255)
                    else:
                        c = (lerp(0x2f, 0x15, fy), lerp(0x8c, 0x5e, fy), lerp(0xff, 0xd8, fy))
                    acc[0] += c[0]; acc[1] += c[1]; acc[2] += c[2]; acc[3] += 1
            n = ss * ss
            a = acc[3] / n
            if acc[3]:
                row += bytes([int(acc[0] / acc[3]), int(acc[1] / acc[3]), int(acc[2] / acc[3]), int(a * 255)])
            else:
                row += bytes([0, 0, 0, 0])
        rows.append(bytes(row))
    raw = b"".join(rows)
    def chunk(t, d): return struct.pack(">I", len(d)) + t + d + struct.pack(">I", zlib.crc32(t + d) & 0xffffffff)
    return b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", struct.pack(">IIBBBBB", size, size, 8, 6, 0, 0, 0)) + chunk(b"IDAT", zlib.compress(raw, 9)) + chunk(b"IEND", b"")

out = pathlib.Path(sys.argv[1] if len(sys.argv) > 1 else ".")
out.mkdir(parents=True, exist_ok=True)
for s in (16, 32, 48, 128):
    (out / f"icon{s}.png").write_bytes(render(s))
print("icons written to", out)
