"""R6B browser integration tests: real Rust theater-core (MockAdapter) + R6A contract scenarios."""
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
RUST_BIN = ROOT / os.environ.get("CARGO_TARGET_DIR", "target") / "release/theater-core"
# The ASR model directory and the VAD file, as for the Rust tests with real models.
MODEL_DIR = Path(os.environ["AT_ASR"])
VAD_PATH = Path(os.environ["AT_VAD"])
SHOT_DIR = Path(os.environ.get("R6B_SHOT_DIR", ROOT / "target/r6b-shots"))


def free_port():
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


def make_clip(path: Path, duration: int, freq: int = 440):
    subprocess.run(
        [
            "ffmpeg", "-nostdin", "-v", "error", "-y",
            "-f", "lavfi", "-i", f"testsrc2=size=320x180:rate=24:duration={duration}",
            "-f", "lavfi", "-i", f"sine=frequency={freq}:sample_rate=16000:duration={duration}",
            "-c:v", "libx264", "-pix_fmt", "yuv420p", "-g", "24",
            "-c:a", "aac", "-ar", "16000", "-ac", "1",
            "-movflags", "+faststart", str(path),
        ],
        check=True,
        timeout=30,
    )


def wait_health(port: int, proc=None, timeout: float = 15.0):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        if proc is not None and proc.poll() is not None:
            raise RuntimeError(f"server exited early rc={proc.returncode}")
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
    raise TimeoutError("server did not start in time")


def run_rust_suite(base: Path):
    media_root = base / "films"
    media_root.mkdir()
    folder = media_root / "番組"
    folder.mkdir()
    make_clip(folder / "テスト作品A.mp4", 22, 440)
    make_clip(folder / "テスト作品B.mp4", 8, 520)

    port = free_port()
    config = base / "test.toml"
    # JSON strings are TOML strings too.
    config.write_text(
        f'media_dir = "films"\n[server]\nport = {port}\n'
        f"[joint]\nasr_model_dir = {json.dumps(str(MODEL_DIR.resolve()))}\n"
        f"vad_model = {json.dumps(str(VAD_PATH.resolve()))}\n"
    )
    cmd = [str(RUST_BIN), "--config", str(config)]
    proc = subprocess.Popen(cmd, stdout=subprocess.DEVNULL, stderr=subprocess.PIPE)
    try:
        wait_health(port, proc=proc)
        subprocess.run(
            ["node", str(ROOT / "scripts/r6b_browser.cjs"), "rust", f"http://127.0.0.1:{port}/", str(SHOT_DIR)],
            check=True, timeout=120,
        )
    finally:
        if proc.poll() is None:
            proc.terminate()
            try:
                proc.wait(timeout=10)
            except subprocess.TimeoutExpired:
                proc.kill()
                proc.wait()


def run_mock_contract_suite(media_root: Path):
    sample = media_root / "契約検証用.mp4"
    make_clip(sample, 12, 440)
    raw = sample.read_bytes()
    fake_uuid = "00000000-0000-4000-8000-000000000002"
    state_lock = threading.Lock()
    sessions = {}
    target_state = {"state": "open", "quarantine": None, "releasable": False, "journal_usable": True}
    seq_sid = {"n": 0}

    def make_comments(sid: str):
        items = []
        for i in range(1, 511):
            txt = f"人工コメント #{i}"
            if i == 10:
                txt = '<img src=x onerror="window.__xss=1"> テスト'
            if i == 11:
                txt = "ACK sess-b11 11"
            items.append({
                "comment_id": i,
                "session_id": sid,
                "batch_id": f"b-{i}",
                "delivery": i,
                "media_start_ms": i * 10,
                "media_end_ms": i * 10 + 5,
                "received_at": "2026-12-26T12:00:00Z",
                "text": txt,
                "truncated": False,
            })
        # Include a duplicate id intentionally to verify client-side dedup
        items.append(dict(items[-1]))
        return items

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
                    "limits": {"viewing_id": 120, "title": 120, "episode": 40, "genre": 40,
                               "request_bytes": 4096, "comments": 500, "comment_chars": 1000},
                })
            if p == "/api/media/browse":
                return self.send_json(200, {
                    "current_dir": "", "parent_dir": None,
                    "breadcrumbs": [{"name": "公開ルート", "rel_dir": ""}],
                    "folders": [],
                    "items": [{"name": sample.name, "rel_dir": "", "rel_path": sample.name, "size": len(raw), "mtime_ms": 1700000000000}],
                    "total": 1, "page": 1, "page_size": 50, "total_pages": 1,
                    "sort": "mtime", "order": "desc", "truncated": False, "skipped_dirs": 0,
                })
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
            if p == f"/api/joint/targets/{fake_uuid}":
                with state_lock:
                    return self.send_json(200, {"target": fake_uuid, **target_state})
            if p.startswith("/api/joint/") and p.endswith("/comments"):
                sid = p.split("/")[3]
                qs = parse_qs(u.query)
                after = int(qs.get("after", ["0"])[0])
                with state_lock:
                    st = sessions.get(sid)
                    if not st:
                        return self.send_json(404, {"error": "not found", "code": "unknown_session"})
                    all_c = st["comments"]
                    new_c = [c for c in all_c if c["comment_id"] > after]
                    oldest = all_c[0]["comment_id"] if all_c else 0
                    missed = max(0, oldest - (after + 1)) if all_c else 0
                    return self.send_json(200, {
                        "session_id": sid, "comments": new_c, "missed": missed,
                        "oldest_id": all_c[0]["comment_id"] if all_c else None,
                        "latest_id": all_c[-1]["comment_id"] if all_c else None,
                    })
            if p.startswith("/api/joint/") and p.endswith("/diagnostics"):
                return self.send_json(200, {"session_id": p.split("/")[3], "entries": [{"at_ms": 100, "kind": "backend", "detail": "vaapi"}]})
            if p.startswith("/api/joint/"):
                sid = p.split("/")[3]
                with state_lock:
                    st = sessions.get(sid)
                    if not st:
                        return self.send_json(404, {"error": "not found", "code": "unknown_session"})
                    return self.send_json(200, st["joint"])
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
            if p == "/__scenario/missed_batch":
                with state_lock:
                    sid = list(sessions)[-1]
                    st = sessions[sid]
                    st["comments"] = [{
                        "comment_id": 516, "session_id": sid, "batch_id": "b-516", "delivery": 516,
                        "media_start_ms": 5160, "media_end_ms": 5165, "received_at": "2026-12-26T12:01:00Z",
                        "text": "欠落後の新着コメント", "truncated": False,
                    }]
                return self.send_json(200, {"ok": True})
            if p == "/__scenario/degraded":
                with state_lock:
                    sid = list(sessions)[-1]
                    sessions[sid]["joint"]["governor"]["level"] = "degraded"
                    sessions[sid]["joint"]["perception"]["behind_s"] = 6.2
                return self.send_json(200, {"ok": True})
            if p == "/__scenario/reset_target":
                with state_lock:
                    target_state.update(state="open", quarantine=None, releasable=False, journal_usable=True)
                return self.send_json(200, {"ok": True})
            if p == "/__scenario/delivery_unknown":
                with state_lock:
                    sid = list(sessions)[-1]
                    st = sessions[sid]["joint"]
                    st["state"] = "stopped"
                    st["stopped"] = {"code": "delivery_unknown", "message": "配送結果を確認できないため停止しました。自動では再送しません"}
                    st["delivery"]["state"] = "blocked"
                    st["delivery"]["last"] = {"batch_id": "fake-b4", "kinds": ["PERCEPTION_BATCH"], "state": "unknown", "fault": "timeout"}
                    target_state.update(
                        state="quarantined",
                        releasable=True,
                        journal_usable=True,
                        quarantine={"batch_id": "fake-b4", "session_id": sid, "kinds": ["PERCEPTION_BATCH"],
                                    "started_at": "2026-12-26T12:00:00Z", "may_have_arrived": True, "wait_ms": 0},
                    )
                return self.send_json(200, {"ok": True})
            if p == "/api/media/select":
                return self.send_json(200, {"media_id": "v_0123456789abcdef", "name": sample.name, "rel_dir": "",
                                            "audio_tracks": 1, "duration_ms": 12000, "width": 320, "height": 180})
            if p == "/api/session":
                with state_lock:
                    seq_sid["n"] += 1
                    sid = f"{seq_sid['n']:032x}"
                    sessions[sid] = {
                        "view": {"session_id": sid, "media_id": body["media_id"], "state": "created",
                                 "last": {"sequence_number": 0}, "watched": [], "media_name": sample.name,
                                 "media_dir": "", "audio_tracks": 1, "generation": 0, "phase": "待機中",
                                 "perception": None, "can_live": True, "approved_side": None, "joint_available": True},
                        "comments": [],
                        "joint": {
                            "session_id": sid, "media_id": body["media_id"], "state": "off", "stopped": None,
                            "adapter": None, "target": None, "header": None, "header_state": "not_sent",
                            "delivery": {"state": "idle", "waiting_ms": None, "last": None, "started": 0, "acknowledged": 0, "pending": 0, "oldest_ms": 0, "dropped": {}},
                            "perception": {"position_ms": 0, "released_ms": 0, "video": {"state": "idle"}, "audio": {"state": "idle"}, "behind_s": 0},
                            "governor": {"level": "normal", "cause": None, "cpu": 0.2, "memory_kib": 8000000, "celsius": 45.0},
                            "comments": {"count": 0, "latest_id": None},
                        },
                    }
                    return self.send_json(201, sessions[sid]["view"])
            if p.endswith("/playback"):
                sid = p.split("/")[3]
                with state_lock:
                    st = sessions[sid]["view"]
                    st["last"] = body
                    st["state"] = "playing"
                    return self.send_json(200, st)
            if p == "/api/joint":
                sid = body["session_id"]
                with state_lock:
                    st = sessions[sid]
                    if body["action"] == "stop":
                        st["joint"]["state"] = "stopped"
                        st["joint"]["stopped"] = {"code": "requested", "message": "停止しました"}
                        return self.send_json(200, st["view"])
                    live = bool(body.get("live"))
                    if live and not body.get("approved"):
                        return self.send_json(403, {"error": "承認が必要です", "code": "approval"})
                    st["joint"]["state"] = "active"
                    st["joint"]["stopped"] = None
                    st["joint"]["adapter"] = "muse" if live else "mock"
                    st["joint"]["target"] = body.get("side") if live else None
                    st["joint"]["header_state"] = "acknowledged"
                    st["joint"]["delivery"]["state"] = "awaiting_ack" if live else "idle"
                    if not live:
                        st["comments"] = make_comments(sid)
                    return self.send_json(202, st["view"])
            if p == "/api/joint/targets/release":
                if not body.get("acknowledged"):
                    return self.send_json(403, {"error": "確認が必要です", "code": "acknowledgement"})
                with state_lock:
                    target_state.update(state="open", quarantine=None, releasable=False, journal_usable=True)
                    return self.send_json(200, {"target": fake_uuid, **target_state})
            self.send_json(404, {"error": "not found"})

    port = free_port()
    srv = ThreadingHTTPServer(("127.0.0.1", port), Handler)
    t = threading.Thread(target=srv.serve_forever, daemon=True)
    t.start()
    try:
        wait_health(port)
        env = dict(os.environ)
        subprocess.run(
            ["node", str(ROOT / "scripts/r6b_browser.cjs"), "mock", f"http://127.0.0.1:{port}/", str(SHOT_DIR)],
            env=env, check=True, timeout=90,
        )
    finally:
        srv.shutdown()
        srv.server_close()
        t.join(timeout=5)


if __name__ == "__main__":
    SHOT_DIR.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory() as tmp:
        d1 = Path(tmp) / "rust"
        d2 = Path(tmp) / "mock"
        d1.mkdir()
        d2.mkdir()
        run_rust_suite(d1)
        run_mock_contract_suite(d2)
    print("ALL R6B BROWSER SUITES PASSED")
