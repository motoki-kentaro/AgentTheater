"""Black-box contract tests. Only generated media and a server started here."""
import argparse
import fcntl
import http.client
import json
import os
from pathlib import Path
import re
import signal
import socket
import subprocess
import tempfile
import time
from urllib.parse import urlencode

ROOT = Path(__file__).resolve().parents[1]
RUST = ROOT / os.environ.get("CARGO_TARGET_DIR", "target") / "release/theater-core"


def build():
    """The launcher builds too. Done beforehand, that takes no time while it is waited for."""
    env = dict(os.environ, PATH=f"{Path.home()}/.cargo/bin:{os.environ['PATH']}")
    subprocess.run(["cargo", "build", "--release", "--locked", "-p", "theater-core"],
                   cwd=ROOT, env=env, check=True, timeout=600)


def exercise(base, browser):
    root = base / "films"
    root.mkdir()
    config = base / "test.toml"
    lock_file = base / "state/player.lock"
    folder = root / "番組"
    folder.mkdir()
    sample = folder / "日本語_Test.mp4"
    subprocess.run(["ffmpeg", "-v", "error", "-f", "lavfi", "-i",
                    "testsrc2=size=320x180:rate=24", "-f", "lavfi", "-i",
                    "sine=frequency=440", "-t", "10", "-threads", "1",
                    "-c:v", "libx264", "-g", "24", "-c:a", "aac",
                    "-movflags", "+faststart", sample], check=True)
    raw = sample.read_bytes()
    (root / "bad.mp4").write_bytes(b"invalid")
    (root / "link.mp4").symlink_to(sample)
    (root / "linkdir").symlink_to(folder)
    os.mkfifo(root / "pipe.mp4")
    os.link(root / "bad.mp4", root / "hard.mp4")
    (root / "broken.mp4").write_bytes(b"bad")
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        port = s.getsockname()[1]
    config.write_text(f'media_dir = "films"\n[server]\nport = {port}\n')
    host = f"127.0.0.1:{port}"

    def req(path, code=200, data=None, headers=None, method="GET", limit=None):
        c = http.client.HTTPConnection("127.0.0.1", port, timeout=8)
        try:
            h = dict(headers or {})
            if data is not None:
                data = json.dumps(data)
                h["Content-Type"] = "application/json"
                method = "POST"
            c.request(method, path, data, h)
            r = c.getresponse()
            body = r.read(limit)
            assert r.status == code, (path, r.status, code, body[:200])
            assert r.getheader("Cross-Origin-Resource-Policy") == "same-origin"
            assert r.getheader("X-Content-Type-Options") == "nosniff"
            assert r.getheader("Cache-Control") == "no-store"
            assert "frame-ancestors 'none'" in r.getheader("Content-Security-Policy")
            return r.headers, body
        finally:
            c.close()

    def api(path, data=None, code=200):
        return json.loads(req(path, code, data)[1])

    p = subprocess.Popen([RUST, "--config", config],
                         cwd=root, stdout=subprocess.DEVNULL)
    try:
        for _ in range(100):
            assert p.poll() is None, "server failed to start"
            try:
                assert api("/health") == {"ok": True}
                break
            except ConnectionRefusedError:
                time.sleep(.05)
        else:
            raise TimeoutError()
        assert api("/api/media") == []
        req("/", 403, headers={"Host": "other"})
        req("/api/media", 403, headers={"Origin": "http://other"})
        req("/health", headers={"Origin": "http://" + host})
        for name in ["index.html", "js/player.js", "js/theater.js", "css/base.css",
                     "css/theater.css", "assets/logo.png"]:
            path = "/" if name == "index.html" else "/" + name
            expected = (ROOT / "web" / name).read_bytes()
            assert req(path)[1] == expected
            head, body = req(path, method="HEAD")
            assert int(head["Content-Length"]) == len(expected) and not body
        for path in ["/app.js", "/style.css"]:
            req(path)
        for path in ["/assets/../index.html", "/assets/%2e%2e/index.html", "/media/m1",
                     "/media/v_0123456789abcdef", "/media/broken.mp4"]:
            req(path, 404)
        print("PASS static, headers, Host/Origin, unregistered IDs", flush=True)
        browse = "/api/media/browse?"
        assert [x["name"] for x in api(browse)["folders"]] == ["番組"]
        assert api(browse + urlencode({"dir": "番組"}))["items"][0]["name"] == sample.name
        rel = "番組/" + sample.name
        result = api(browse + urlencode(dict(recursive=1, q="日本語_test", sort="name")))
        assert [x["rel_path"] for x in result["items"]] == [rel]
        assert api(browse + "recursive=true&page_size=1&page=9")["page"] == 2
        for bad in ["recursive=x", "page=no", "sort=x", "dir=..%2Ftest"]:
            req(browse + bad, 400)
        req(browse + "dir=linkdir", 403)
        select = "/api/media/select"
        for bad in ["/tmp/file.mp4", "../x.mp4", "a//x.mp4", "a\\x.mp4", "./x.mp4"]:
            req(select, 400, {"rel_path": bad})
        for bad in ["linkdir/" + sample.name, "link.mp4", "hard.mp4", "pipe.mp4"]:
            req(select, 403, {"rel_path": bad})
        req(select, 422, {"rel_path": "broken.mp4"})
        meta = api(select, {"rel_path": rel})
        mid = meta["media_id"]
        assert re.fullmatch(r"v_[0-9a-f]{16}", mid)
        assert meta["video_codec"] == "h264" and meta["audio_codecs"] == ["aac"]
        assert api(select, {"rel_path": rel})["media_id"] == mid
        url = "/media/" + mid
        n = len(raw)
        assert req(url)[1] == raw
        for value, a, b in [("0-15", 0, 15), ("-12", n-12, n-1),
                            ("10-", 10, n-1), ("5-99999999", 5, n-1)]:
            h = {"Range": "bytes=" + value}
            head, body = req(url, 206, headers=h)
            assert head["Content-Range"] == f"bytes {a}-{b}/{n}" and body == raw[a:b+1]
            head, body = req(url, 206, headers=h, method="HEAD")
            assert int(head["Content-Length"]) == b-a+1 and not body
        for value in ["-", "-0", "8-2", "0-2,4-5", "x", f"{n}-"]:
            head, _ = req(url, 416, headers={"Range": "bytes=" + value})
            assert head["Content-Range"] == f"bytes */{n}"
        print("PASS browse, search, safety, select, GET/HEAD, Range", flush=True)
        session = api("/api/session", {"media_id": mid}, 201)
        sid = session["session_id"]
        path = "/api/session/" + sid
        assert api(path)["media_name"] == sample.name
        pkt = dict(media_id=mid, session_id=sid, playback_epoch=0, sequence_number=1,
                   event_type="playing", current_time_ms=0, duration_ms=10000,
                   playback_rate=1, paused=False, seeking=False, played_from_ms=0,
                   client_monotonic_time_ms=0)
        post = path + "/playback"
        req(post, 400, pkt | {"media_id": "m2"})
        req(post, 400, pkt | {"session_id": "x"})
        req(post, 400, pkt | {"extra": True})
        assert api(post, pkt)["state"] == "playing"
        req(post, 409, pkt)
        def update(seq, t, **fields):
            pkt.update(sequence_number=seq, current_time_ms=t,
                       client_monotonic_time_ms=seq*50, event_type="heartbeat")
            pkt.update(fields)
            return api(post, pkt)["watched"]
        assert update(2, 50) == [[0, 50]]
        assert update(4, 150) == [[0, 50]]
        assert update(5, 200) == [[0, 50], [150, 200]]
        assert update(6, 5000) == [[0, 50], [150, 200]]
        assert update(7, 5050, played_from_ms=None) == [[0, 50], [150, 200]]
        assert update(8, 6000, event_type="seeking", seeking=True, playback_epoch=1) == []
        req(post, 409, pkt | {"playback_epoch": 0, "sequence_number": 9})
        req("/api/joint", 501, {"action": "start"})
        print("PASS playback, gap, jump, seek", flush=True)
        if browser:
            subprocess.run(["node", ROOT / "scripts/r2_browser.cjs", "http://" + host], check=True, timeout=45)
        many = root / "many"
        many.mkdir()
        for index in range(2500):
            (many / f"番組_{index:04}.mp4").write_bytes(b"x")
        (many / "Straße.mp4").write_bytes(b"y")
        page = api(browse + "dir=many&sort=name&page=2&page_size=50")
        assert page["total"] == 2501 and page["total_pages"] == 51
        assert page["items"][0]["name"] == "番組_0049.mp4"
        assert api(browse + "dir=many&q=STRASSE")["total"] == 1
        print("PASS paging, Unicode case folding", flush=True)
        fd = Path(f"/proc/{p.pid}/fd")
        time.sleep(.2)
        before = len(list(fd.iterdir()))
        for _ in range(30):
            req(browse + "recursive=1&" + urlencode({"dir": "番組"}))
            req(select, 403, {"rel_path": "pipe.mp4"})
            req(url, 206, headers={"Range":"bytes=0-1"})
        time.sleep(.3)
        assert len(list(fd.iterdir())) <= before, (before, len(list(fd.iterdir())))
        sample.rename(folder / "old.mp4")
        sample.write_bytes(raw)
        req(url, 404)
        req("/api/session", 404, {"media_id": mid})
        with sample.open("ab") as f:
            f.truncate(2**32)
        big = "/media/" + api(select, {"rel_path": rel})["media_id"]
        head, part = req(big, limit=4096)
        assert int(head["Content-Length"]) == 2**32 and part == raw[:4096]
        assert req(big, 206, headers={"Range":"bytes=-32"})[1] == bytes(32)
        time.sleep(.25)
        assert not any(f.resolve() == sample for f in fd.iterdir())
        print("PASS FD, replacement, 4 GiB sparse streaming", flush=True)
        with lock_file.open("a") as lock:
            try:
                fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
            except BlockingIOError:
                pass
            else:
                raise AssertionError("missing lock")
        other = subprocess.run([RUST, "--config", config], capture_output=True, timeout=5)
        assert other.returncode and b"player.lock" in other.stderr
    finally:
        if p.poll() is None:
            p.send_signal(signal.SIGTERM)
            try:
                assert p.wait(8) == 0
            except subprocess.TimeoutExpired:
                p.kill()
                p.wait()
                raise
    with lock_file.open("a") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
    with socket.socket() as sock:
        assert sock.connect_ex(("127.0.0.1", port)) != 0
    print("PASS startup exclusion, SIGTERM and lock release")
    # Exercise the documented launcher from outside the repository, with a relative path.
    launch = subprocess.Popen([ROOT / "scripts/run_rust.sh", "--config", "../test.toml"],
                              cwd=root, stdout=subprocess.DEVNULL)
    try:
        for _ in range(200):
            assert launch.poll() is None
            try:
                req("/health")
                break
            except ConnectionRefusedError:
                time.sleep(.05)
        else:
            raise TimeoutError()
        launch.send_signal(signal.SIGINT)
        assert launch.wait(8) == 0
    finally:
        if launch.poll() is None:
            launch.kill()
            launch.wait()
    with lock_file.open("a") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
    print("PASS launcher, SIGINT and lock release")

if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("--browser", action="store_true")
    args = parser.parse_args()
    build()
    with tempfile.TemporaryDirectory() as d:
        exercise(Path(d), args.browser)
