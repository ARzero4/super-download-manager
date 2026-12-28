"""End-to-end: fake browser -> sdm-host (native messaging framing) -> sdm service -> download.

Usage: python -I tests/native_host_e2e.py <target-dir> <scratch-dir>
Runs everything in an isolated data dir / pipe name; touches no browser or registry.
"""
import json, os, struct, subprocess, sys, time, urllib.request

target, scratch = sys.argv[1], sys.argv[2]
# Isolate data dir, pipe name AND the default download folder (USERPROFILE\Downloads).
env = dict(os.environ, LOCALAPPDATA=os.path.join(scratch, "data"), USERNAME="sdmhoste2e", USERPROFILE=scratch)
dl = os.path.join(scratch, "dl")
os.makedirs(dl, exist_ok=True)
exe = lambda n: os.path.join(target, n + ".exe")

ts = subprocess.Popen([exe("sdm-testserver"), "8791"], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
time.sleep(0.5)
# The host must launch the service by itself (it isn't running yet).
host = subprocess.Popen([exe("sdm-host"), "chrome-extension://jafgcnajinookbkefbbigagcjmphhhec/"],
                        stdin=subprocess.PIPE, stdout=subprocess.PIPE, env=env)

def call(msg):
    body = json.dumps(msg).encode()
    host.stdin.write(struct.pack("<I", len(body)) + body); host.stdin.flush()
    n = struct.unpack("<I", host.stdout.read(4))[0]
    return json.loads(host.stdout.read(n))

try:
    r = call({"type": "ping", "corr": 1}); print("ping   ->", r); assert r["type"] == "pong" and r["service"] and r["corr"] == 1
    r = call({"type": "config", "corr": 2}); print("config ->", {k: (v if k != "extensions" else len(v)) for k, v in r.items()}); assert r["type"] == "config"
    # Point the default download dir at scratch via the CLI so files land there.
    subprocess.run([exe("sdm-cli"), "ls"], env=env, check=True, capture_output=True)
    url = "http://127.0.0.1:8791/f/7340032?cd=from-browser.zip"
    r = call({"type": "download", "corr": 3, "url": url, "referrer": "https://example.test/page",
              "cookies": "session=abc", "userAgent": "Mozilla/5.0 test", "headers": [["X-Test", "1"]]})
    print("dl     ->", r); assert r["ok"] and r["corr"] == 3
    items = [{"url": f"http://127.0.0.1:8791/f/{1000+i}?cd=grab{i}.bin"} for i in range(3)]
    r = call({"type": "batch", "corr": 4, "items": items}); print("batch  ->", r); assert r["ok"] and len(r["ids"]) == 3
    r = call({"type": "download", "corr": 5, "url": "javascript:alert(1)"}); print("bad    ->", r); assert not r["ok"]
    r = call({"type": "download", "corr": 6, "kind": "hls", "url": "http://127.0.0.1:8791/hls/aes/master.m3u8", "filename": "Sniffed Stream"})
    print("hls    ->", r); assert r["ok"]
    # Video page via yt-dlp (its generic extractor handles a direct media URL; stays on localhost).
    r = call({"type": "download", "corr": 7, "kind": "media", "url": "http://127.0.0.1:8791/f/2000000?cd=clip.mp4"})
    print("media  ->", r); assert r["ok"]
    for _ in range(240):
        out = subprocess.run([exe("sdm-cli"), "ls"], env=env, capture_output=True, text=True).stdout
        if out.count("completed") >= 6 or "failed" in out: break
        time.sleep(0.5)
    print(out)
    assert out.count("completed") >= 6, out
    files = sorted(os.listdir(os.path.join(scratch, "Downloads", "Video")))
    print("video folder:", ascii(files))
    assert any(f.startswith("Sniffed Stream") for f in files), files
    print("E2E OK")
finally:
    host.stdin.close(); host.wait(5)
    subprocess.run([exe("sdm-cli"), "quit"], env=env, capture_output=True)
    ts.kill()
