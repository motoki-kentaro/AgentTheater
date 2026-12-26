"""Phase 1-2D deterministic browser regression runner (R7A-02, R7B-08, R7B-09, R7C-02)."""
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
from urllib.parse import parse_qs, urlsplit

ROOT = Path(__file__).resolve().parents[1]
WEB = ROOT / "web"
FAKE_UUID_A = "00000000-0000-4000-8000-000000000002"
FAKE_UUID_B = "00000000-0000-4000-8000-000000000003"


def free_port():
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


def make_clip(path: Path, duration: int = 10):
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
        sample = Path(tmp) / "phase1_2d_synthetic.mp4"
        make_clip(sample, 10)
        raw = sample.read_bytes()
        lock = threading.Lock()
        sessions = {}
        seq = {"n": 0}
        target_state = {
            FAKE_UUID_A: {"state": "open", "quarantine": None, "releasable": False, "journal_usable": True},
            FAKE_UUID_B: {"state": "open", "quarantine": None, "releasable": False, "journal_usable": True},
        }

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
                u = urlsplit(self.path)
                p = u.path
                if p == "/health":
                    return self.send_json(200, {"ok": True})
                if p == "/api/joint/capabilities":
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
                if p.startswith("/api/joint/targets/"):
                    uid = p.rsplit("/", 1)[-1]
                    with lock:
                        st = target_state.get(uid, {"state": "open", "quarantine": None, "releasable": False, "journal_usable": True})
                        return self.send_json(200, {"target": uid, **st})
                if p.startswith("/api/joint/") and p.endswith("/comments"):
                    sid = p.split("/")[3]
                    qs = parse_qs(u.query)
                    after = int(qs.get("after", ["0"])[0])
                    with lock:
                        st = sessions.get(sid)
                        if not st:
                            return self.send_json(404, {"error": "not found", "code": "unknown_session"})
                        all_c = st["comments"][-500:]
                        new_c = [c for c in all_c if c["comment_id"] > after]
                        oldest = all_c[0]["comment_id"] if all_c else 0
                        missed = max(0, oldest - (after + 1)) if all_c else 0
                        return self.send_json(200, {
                            "session_id": sid, "comments": new_c, "missed": missed,
                            "oldest_id": all_c[0]["comment_id"] if all_c else None,
                            "latest_id": all_c[-1]["comment_id"] if all_c else None,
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
                if p == "/__scenario/safestop":
                    with lock:
                        sid = list(sessions)[-1]
                        sessions[sid]["joint"]["governor"]["level"] = "safestop" if body.get("on") else "normal"
                    return self.send_json(200, {"ok": True})
                if p == "/__scenario/delivery_unknown":
                    with lock:
                        sid = list(sessions)[-1]
                        st = sessions[sid]["joint"]
                        st["state"] = "stopped"
                        st["stopped"] = {"code": "delivery_unknown", "message": "配送結果を確認できないため停止しました。自動では再送しません"}
                        st["delivery"]["state"] = "blocked"
                        st["delivery"]["last"] = {"batch_id": "fake-q1", "kinds": ["PERCEPTION_BATCH"], "state": "unknown", "fault": "timeout"}
                        target_state[FAKE_UUID_A] = {
                            "state": "quarantined",
                            "releasable": True,
                            "journal_usable": True,
                            "quarantine": {
                                "batch_id": "fake-q1", "session_id": sid, "kinds": ["PERCEPTION_BATCH"],
                                "started_at": "2026-12-27T00:00:00Z", "may_have_arrived": True, "wait_ms": 0,
                            },
                        }
                    return self.send_json(200, {"ok": True})
                if p == "/__scenario/push_comments":
                    with lock:
                        sid = list(sessions)[-1]
                        start_id = int(body["start_id"])
                        count = int(body["count"])
                        for i in range(start_id, start_id + count):
                            lines = (i % 5) + 1
                            text = "\n".join([f"コメント #{i} 行{j + 1} " + ("長い文字列" * (j % 3 + 1)) for j in range(lines)])
                            sessions[sid]["comments"].append({
                                "comment_id": i, "session_id": sid, "batch_id": f"b-{i}", "delivery": i,
                                "media_start_ms": i * 10, "media_end_ms": i * 10 + 5,
                                "received_at": "2026-12-27T00:00:00Z", "text": text, "truncated": False,
                            })
                    return self.send_json(200, {"ok": True})
                if p == "/api/media/select":
                    return self.send_json(200, {
                        "media_id": "v_0123456789abcdef", "name": sample.name, "rel_dir": "",
                        "audio_tracks": 1, "duration_ms": 10000, "width": 320, "height": 180,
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
                            "comments": [],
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
                    sid = body["session_id"]
                    with lock:
                        st = sessions[sid]
                        if body["action"] == "stop":
                            st["joint"]["state"] = "stopped"
                            st["joint"]["stopped"] = {"code": "requested", "message": "停止しました"}
                            st["joint"]["delivery"]["state"] = "idle"
                            return self.send_json(200, st["view"])
                        if st["joint"]["governor"]["level"] == "safestop":
                            return self.send_json(503, {"error": "負荷が高いため開始できません", "code": "overloaded"})
                        live = bool(body.get("live"))
                        if live and not body.get("approved"):
                            return self.send_json(403, {"error": "承認が必要です", "code": "approval"})
                        if live and st["joint"]["target"] and st["joint"]["target"] != body.get("side"):
                            return self.send_json(409, {"error": "宛先固定", "code": "target_fixed"})
                        if live and target_state.get(body.get("side"), {}).get("state") == "quarantined":
                            return self.send_json(409, {"error": "隔離中", "code": "target_quarantined"})
                        if st["joint"]["delivery"]["state"] == "blocked":
                            return self.send_json(409, {"error": "配送不明", "code": "delivery_unknown"})
                        st["joint"]["state"] = "active"
                        st["joint"]["stopped"] = None
                        st["joint"]["adapter"] = "muse" if live else "mock"
                        if live:
                            st["joint"]["target"] = body.get("side")
                        st["joint"]["header_state"] = "acknowledged"
                        st["joint"]["delivery"]["state"] = "awaiting_ack" if live else "idle"
                        return self.send_json(202, st["view"])
                if p == "/api/joint/targets/release":
                    if not body.get("acknowledged"):
                        return self.send_json(403, {"error": "確認が必要です", "code": "acknowledgement"})
                    uid = body["target"]
                    with lock:
                        target_state[uid] = {"state": "open", "quarantine": None, "releasable": False, "journal_usable": True}
                        return self.send_json(200, {"target": uid, **target_state[uid]})
                self.send_json(404, {"error": "not found"})

        port = free_port()
        srv = ThreadingHTTPServer(("127.0.0.1", port), Handler)
        t = threading.Thread(target=srv.serve_forever, daemon=True)
        t.start()
        try:
            wait_health(port)
            subprocess.run(
                ["node", str(ROOT / "scripts/phase1_2d_browser.cjs"), f"http://127.0.0.1:{port}/"],
                check=True, timeout=120,
            )
        finally:
            srv.shutdown()
            srv.server_close()
            t.join(timeout=5)


if __name__ == "__main__":
    main()
