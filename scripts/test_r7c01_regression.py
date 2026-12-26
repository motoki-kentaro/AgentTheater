"""R7C-01 browser regression runner using an isolated loopback contract server."""
import http.client
import json
import os
import socket
import subprocess
import tempfile
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from urllib.parse import urlsplit

ROOT = Path(__file__).resolve().parents[1]
WEB = ROOT / "web"
FAKE_UUID_A = "00000000-0000-4000-8000-000000000002"
FAKE_UUID_B = "00000000-0000-4000-8000-000000000003"


def free_port():
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


def make_clip(path: Path, duration: int = 8):
    subprocess.run(
        [
            "ffmpeg", "-nostdin", "-v", "error", "-y",
            "-f", "lavfi", "-i", f"testsrc2=size=320x180:rate=24:duration={duration}",
            "-f", "lavfi", "-i", f"sine=frequency=440:sample_rate=16000:duration={duration}",
            "-c:v", "libx264", "-pix_fmt", "yuv420p", "-g", "24",
            "-c:a", "aac", "-ar", "16000", "-ac", "1",
            "-movflags", "+faststart", str(path),
        ],
        check=True,
        timeout=30,
    )


def wait_health(port: int, timeout: float = 10.0):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        try:
            c = http.client.HTTPConnection("127.0.0.1", port, timeout=2)
            c.request("GET", "/health")
            r = c.getresponse()
            r.read()
            c.close()
            if r.status == 200:
                return
        except OSError:
            time.sleep(0.05)
    raise TimeoutError("contract server did not start")


def main():
    with tempfile.TemporaryDirectory() as tmp:
        sample = Path(tmp) / "r7c01_synthetic.mp4"
        make_clip(sample, 8)
        raw = sample.read_bytes()
        lock = threading.Lock()
        sessions = {}
        seq = {"n": 0}
        server_joint_posts = []

        class Handler(BaseHTTPRequestHandler):
            def log_message(self, *args):
                pass

            def send_json(self, code, data):
                body = json.dumps(data).encode()
                self.send_response(code)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                self.wfile.write(body)

            def do_GET(self):
                p = urlsplit(self.path).path
                if p == "/health":
                    return self.send_json(200, {"ok": True})
                if p == "/api/joint/capabilities":
                    # Overridden per scenario in Playwright; default to 200 Muse enabled.
                    return self.send_json(200, {
                        "protocol": "agenttheater/1",
                        "joint_available": True,
                        "adapters": {"mock": True, "muse": True},
                        "commentary_modes": ["lively", "natural", "reserved"],
                        "commentary_styles": ["per_scene", "running"],
                        "kinds": ["recording", "disc", "download", "other"],
                        "limits": {
                            "viewing_id": 120, "title": 120, "episode": 40, "genre": 40,
                            "request_bytes": 4096, "comments": 500, "comment_chars": 1000,
                        },
                    })
                if p == "/api/media/browse":
                    return self.send_json(200, {
                        "current_dir": "", "parent_dir": None,
                        "breadcrumbs": [{"name": "公開ルート", "rel_dir": ""}],
                        "folders": [],
                        "items": [{
                            "name": sample.name, "rel_dir": "", "rel_path": sample.name,
                            "size": len(raw), "mtime_ms": 1700000000000,
                        }],
                        "total": 1, "page": 1, "page_size": 50, "total_pages": 1,
                        "sort": "mtime", "order": "desc", "truncated": False, "skipped_dirs": 0,
                    })
                if p in (f"/api/joint/targets/{FAKE_UUID_A}", f"/api/joint/targets/{FAKE_UUID_B}"):
                    return self.send_json(200, {
                        "target": p.rsplit("/", 1)[-1],
                        "state": "open", "quarantine": None, "releasable": False, "journal_usable": True,
                    })
                if p.startswith("/api/joint/") and p.endswith("/comments"):
                    sid = p.split("/")[3]
                    return self.send_json(200, {
                        "session_id": sid, "comments": [], "missed": 0, "oldest_id": None, "latest_id": None,
                    })
                if p.startswith("/api/joint/") and p.endswith("/diagnostics"):
                    return self.send_json(200, {"session_id": p.split("/")[3], "entries": []})
                if p.startswith("/api/joint/"):
                    sid = p.split("/")[3]
                    with lock:
                        st = sessions.get(sid)
                        if not st:
                            return self.send_json(404, {"error": "not found", "code": "unknown_session"})
                        return self.send_json(200, st["joint"])
                if p.startswith("/media/"):
                    rng = self.headers.get("Range")
                    if rng and rng.startswith("bytes="):
                        a_s, b_s = rng[6:].split("-")
                        a = int(a_s or 0)
                        b = int(b_s) if b_s else len(raw) - 1
                        b = min(b, len(raw) - 1)
                        chunk = raw[a:b + 1]
                        self.send_response(206)
                        self.send_header("Content-Type", "video/mp4")
                        self.send_header("Accept-Ranges", "bytes")
                        self.send_header("Content-Range", f"bytes {a}-{b}/{len(raw)}")
                        self.send_header("Content-Length", str(len(chunk)))
                        self.end_headers()
                        self.wfile.write(chunk)
                        return
                    self.send_response(200)
                    self.send_header("Content-Type", "video/mp4")
                    self.send_header("Accept-Ranges", "bytes")
                    self.send_header("Content-Length", str(len(raw)))
                    self.end_headers()
                    self.wfile.write(raw)
                    return
                assets = {
                    "/": ("index.html", "text/html; charset=utf-8"),
                    "/css/base.css": ("css/base.css", "text/css; charset=utf-8"),
                    "/css/theater.css": ("css/theater.css", "text/css; charset=utf-8"),
                    "/js/player.js": ("js/player.js", "text/javascript; charset=utf-8"),
                    "/js/theater.js": ("js/theater.js", "text/javascript; charset=utf-8"),
                    "/assets/logo.png": ("assets/logo.png", "image/png"),
                }
                if p in assets:
                    rel, mime = assets[p]
                    body = (WEB / rel).read_bytes()
                    self.send_response(200)
                    self.send_header("Content-Type", mime)
                    self.send_header("Content-Length", str(len(body)))
                    self.end_headers()
                    self.wfile.write(body)
                    return
                self.send_json(404, {"error": "not found"})

            def do_POST(self):
                p = urlsplit(self.path).path
                n = int(self.headers.get("Content-Length", "0"))
                body = json.loads(self.rfile.read(n)) if n else {}
                if p == "/api/media/select":
                    return self.send_json(200, {
                        "media_id": "v_0123456789abcdef", "name": sample.name, "rel_dir": "",
                        "audio_tracks": 1, "duration_ms": 8000, "width": 320, "height": 180,
                    })
                if p == "/api/session":
                    with lock:
                        seq["n"] += 1
                        sid = f"{seq['n']:032x}"
                        sessions[sid] = {
                            "view": {
                                "session_id": sid, "media_id": body["media_id"], "state": "created",
                                "last": {"sequence_number": 0}, "watched": [], "media_name": sample.name,
                                "media_dir": "", "audio_tracks": 1, "generation": 0, "phase": "停止",
                                "perception": None, "can_live": True, "approved_side": None,
                                "joint_available": True, "live_limit_reached": False,
                            },
                            "joint": {
                                "session_id": sid, "media_id": body["media_id"], "state": "off", "stopped": None,
                                "adapter": None, "target": None, "header": None, "header_state": "not_sent",
                                "delivery": {
                                    "state": "idle", "waiting_ms": None, "last": None,
                                    "started": 0, "acknowledged": 0, "pending": 0, "oldest_ms": 0, "dropped": {},
                                },
                                "perception": {
                                    "position_ms": 0, "released_ms": 0,
                                    "video": {"state": "idle"}, "audio": {"state": "idle"}, "behind_s": 0,
                                },
                                "governor": {"level": "normal", "cause": None, "cpu": 0.1, "memory_kib": 8000000, "celsius": 45.0},
                                "comments": {"count": 0, "latest_id": None},
                            },
                        }
                        return self.send_json(201, sessions[sid]["view"])
                if p.endswith("/playback"):
                    sid = p.split("/")[3]
                    with lock:
                        st = sessions[sid]["view"]
                        st["last"] = body
                        st["state"] = "pause" if body.get("paused") else "playing"
                        return self.send_json(200, st)
                if p == "/api/joint":
                    with lock:
                        server_joint_posts.append(body)
                        if body.get("live"):
                            return self.send_json(403, {"error": "live blocked in regression server"})
                        sid = body["session_id"]
                        st = sessions[sid]
                        if body.get("action") == "stop":
                            st["view"]["phase"] = "停止"
                            st["view"]["perception"] = None
                            st["joint"]["state"] = "stopped"
                            return self.send_json(200, st["view"])
                        st["view"]["phase"] = "モック稼働中"
                        st["view"]["perception"] = {"active": True, "live": False, "side": None, "comments": []}
                        st["joint"]["state"] = "active"
                        st["joint"]["adapter"] = "mock"
                        return self.send_json(202, st["view"])
                self.send_json(404, {"error": "not found"})

        port = free_port()
        srv = ThreadingHTTPServer(("127.0.0.1", port), Handler)
        t = threading.Thread(target=srv.serve_forever, daemon=True)
        t.start()
        try:
            wait_health(port)
            env = dict(os.environ)
            subprocess.run(
                ["node", str(ROOT / "scripts/r7c01_browser.cjs"), f"http://127.0.0.1:{port}/"],
                env=env, check=True, timeout=120,
            )
            assert not any(p.get("live") for p in server_joint_posts), (
                f"unexpected live POST reached server: {server_joint_posts}"
            )
            print("SERVER_LIVE_POSTS=0")
        finally:
            srv.shutdown()
            srv.server_close()
            t.join(timeout=5)


if __name__ == "__main__":
    main()
