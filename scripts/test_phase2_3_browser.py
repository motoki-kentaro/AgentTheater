"""Phase 2-3 browser verification: W01-W12 contract suite + real theater-core binary (player-only, mock, fake SDK)."""
import http.client
import json
import os
import shutil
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
MODEL_DIR = Path(os.environ["AT_ASR"])
VAD_PATH = Path(os.environ["AT_VAD"])
SHOT_DIR_ENV = os.environ.get("P23_SHOT_DIR")
SHOT_DIR: Path | None = None
FAKE_SDK = ROOT / "crates/theater-core/tests/data/fake-musegadget"


def free_port():
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


def make_clip(path: Path, duration: int = 16):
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


def wait_health(port: int, proc=None, timeout: float = 15.0):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        if proc is not None and proc.poll() is not None:
            err = proc.stderr.read().decode(errors="replace") if proc.stderr else ""
            raise RuntimeError(f"server exited early rc={proc.returncode}: {err}")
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


def run_browser(mode: str, url: str, sdk_dir: Path | None = None):
    args = ["node", str(ROOT / "scripts/phase2_3_browser.cjs"), mode, url, str(SHOT_DIR)]
    if sdk_dir is not None:
        args.append(str(sdk_dir))
    subprocess.run(args, check=True, timeout=120)


def run_contract_suite():
    with tempfile.TemporaryDirectory() as tmp:
        sample = Path(tmp) / "p23_synthetic.mp4"
        make_clip(sample, 16)
        raw = sample.read_bytes()
        lock = threading.Lock()
        sessions = {}
        seq_sid = {"n": 0}
        flags = {"race_next": False, "accept_then_drop": False, "force_sid": None}

        def normalize_text(text: str) -> str:
            t = text.replace("\r\n", "\n").replace("\r", "\n")
            t = "".join(ch for ch in t if ch in ("\n", "\t") or ord(ch) >= 0x20 and ord(ch) != 0x7F and not (0x80 <= ord(ch) <= 0x9F))
            return t.strip()

        def ensure_session(sid: str):
            return sessions[sid]

        def add_comment(st, author, text, request_id=None, state=None, delivery=None, batch_id=None):
            st["next_id"] += 1
            st["rev"] += 1
            cid = st["next_id"]
            c = {
                "comment_id": cid,
                "session_id": st["view"]["session_id"],
                "author": author,
                "state": state,
                "request_id": request_id,
                "revision": st["rev"],
                "batch_id": batch_id,
                "delivery": delivery,
                "media_start_ms": cid * 100,
                "media_end_ms": cid * 100,
                "received_at": "2026-12-27T08:00:00Z",
                "text": text,
                "truncated": False,
            }
            st["comments"].append(c)
            if len(st["comments"]) > 500:
                st["comments"] = st["comments"][-500:]
            st["joint"]["comments"]["count"] = len(st["comments"])
            st["joint"]["comments"]["latest_id"] = cid
            return c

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
                            "user_comment_chars": 500, "user_comment_queue": 10,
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
                    return self.send_json(200, {"target": uid, "state": "open", "quarantine": None, "releasable": False, "journal_usable": True})
                if p.startswith("/api/joint/") and p.endswith("/comments"):
                    sid = p.split("/")[3]
                    qs = parse_qs(u.query)
                    after = int(qs.get("after", ["0"])[0])
                    since = int(qs["since"][0]) if "since" in qs else None
                    with lock:
                        st = ensure_session(sid)
                        all_c = st["comments"]
                        new_c = [c for c in all_c if c["comment_id"] > after]
                        updates = [
                            {
                                "comment_id": c["comment_id"], "state": c["state"],
                                "revision": c["revision"], "batch_id": c["batch_id"],
                                "delivery": c["delivery"],
                            }
                            for c in all_c
                            if since is not None and c["author"] == "user" and c["comment_id"] <= after and c["revision"] > since
                        ]
                        oldest = all_c[0]["comment_id"] if all_c else 0
                        latest = all_c[-1]["comment_id"] if all_c else None
                        return self.send_json(200, {
                            "session_id": sid, "revision": st["rev"],
                            "comments": new_c, "updates": updates,
                            "missed": max(0, oldest - (after + 1)) if all_c else 0,
                            "oldest_id": all_c[0]["comment_id"] if all_c else None,
                            "latest_id": latest,
                        })
                if p.startswith("/api/joint/") and p.endswith("/diagnostics"):
                    sid = p.split("/")[3]
                    return self.send_json(200, {"session_id": sid, "entries": []})
                if p.startswith("/api/joint/"):
                    sid = p.split("/")[3]
                    with lock:
                        return self.send_json(200, ensure_session(sid)["joint"])
                if p.startswith("/media/"):
                    rng = self.headers.get("Range")
                    if rng and rng.startswith("bytes="):
                        s, _, e = rng[6:].partition("-")
                        start = int(s or 0)
                        end = int(e) if e else len(raw) - 1
                        end = min(end, len(raw) - 1)
                        chunk = raw[start:end + 1]
                        self.send_response(206)
                        self.send_header("Content-Type", "video/mp4")
                        self.send_header("Accept-Ranges", "bytes")
                        self.send_header("Content-Range", f"bytes {start}-{end}/{len(raw)}")
                        self.send_header("Content-Length", str(len(chunk)))
                        self.end_headers()
                        self.wfile.write(chunk)
                        return
                    self.send_response(200)
                    self.send_header("Content-Type", "video/mp4")
                    self.send_header("Content-Length", str(len(raw)))
                    self.end_headers()
                    self.wfile.write(raw)
                    return
                assets = {
                    "/": ("text/html; charset=utf-8", WEB / "index.html"),
                    "/css/base.css": ("text/css; charset=utf-8", WEB / "css/base.css"),
                    "/css/theater.css": ("text/css; charset=utf-8", WEB / "css/theater.css"),
                    "/js/player.js": ("text/javascript; charset=utf-8", WEB / "js/player.js"),
                    "/js/theater.js": ("text/javascript; charset=utf-8", WEB / "js/theater.js"),
                    "/assets/logo.png": ("image/png", WEB / "assets/logo.png"),
                }
                if p in assets:
                    ctype, path = assets[p]
                    data = path.read_bytes()
                    self.send_response(200)
                    self.send_header("Content-Type", ctype)
                    self.send_header("Content-Length", str(len(data)))
                    self.end_headers()
                    self.wfile.write(data)
                    return
                self.send_json(404, {"error": "not found"})

            def do_POST(self):
                length = int(self.headers.get("Content-Length", "0"))
                body = json.loads(self.rfile.read(length).decode()) if length else {}
                p = urlsplit(self.path).path
                if p == "/api/media/select":
                    return self.send_json(200, {
                        "media_id": "v_0123456789abcdef", "name": sample.name, "rel_dir": "",
                        "audio_tracks": 1, "duration_ms": 16000, "width": 320, "height": 180,
                    })
                if p == "/api/session":
                    with lock:
                        forced = flags["force_sid"]
                        flags["force_sid"] = None
                        if forced and forced in sessions:
                            sid = forced
                            sessions[sid]["view"]["state"] = "created"
                            sessions[sid]["view"]["last"] = {"sequence_number": 0}
                            sessions[sid]["comments"] = []
                            sessions[sid]["next_id"] = 0
                            sessions[sid]["rev"] = 0
                            sessions[sid]["joint"]["state"] = "active"
                            sessions[sid]["joint"]["comments"] = {"count": 0, "queued": 0, "latest_id": None}
                            return self.send_json(201, sessions[sid]["view"])
                        seq_sid["n"] += 1
                        sid = f"{seq_sid['n']:032x}"
                        sessions[sid] = {
                            "next_id": 0, "rev": 0, "comments": [],
                            "view": {
                                "session_id": sid, "media_id": body["media_id"], "state": "created",
                                "last": {"sequence_number": 0}, "watched": [], "media_name": sample.name,
                                "media_dir": "", "audio_tracks": 1, "generation": 0, "phase": "待機中",
                                "perception": None, "can_live": True, "approved_side": None, "joint_available": True,
                            },
                            "joint": {
                                "session_id": sid, "media_id": body["media_id"], "state": "off", "stopped": None,
                                "adapter": None, "target": None, "header": None, "header_state": "not_sent",
                                "delivery": {"state": "idle", "waiting_ms": None, "last": None, "started": 0, "acknowledged": 0, "accepted": 0, "pending": 0, "oldest_ms": 0, "dropped": {}},
                                "perception": {"position_ms": 0, "released_ms": 0, "video": {"state": "idle"}, "audio": {"state": "idle"}, "behind_s": 0},
                                "governor": {"level": "normal", "cause": None, "cpu": 0.1, "memory_kib": 8000000, "celsius": 45.0},
                                "comments": {"count": 0, "queued": 0, "latest_id": None},
                            },
                        }
                        return self.send_json(201, sessions[sid]["view"])
                if p.endswith("/playback"):
                    sid = p.split("/")[3]
                    with lock:
                        st = ensure_session(sid)
                        st["view"]["last"] = body
                        st["view"]["state"] = "pause" if body.get("paused") else "playing"
                        return self.send_json(200, st["view"])
                if p == "/api/joint":
                    sid = body["session_id"]
                    with lock:
                        st = ensure_session(sid)
                        if body["action"] == "stop":
                            st["joint"]["state"] = "stopped"
                            st["joint"]["stopped"] = {"code": "requested", "message": "停止しました"}
                            for c in st["comments"]:
                                if c["author"] == "user" and c["state"] == "queued":
                                    st["rev"] += 1
                                    c["state"] = "not_sent"
                                    c["revision"] = st["rev"]
                            st["joint"]["comments"]["queued"] = 0
                            return self.send_json(200, st["view"])
                        st["joint"]["state"] = "active"
                        st["joint"]["adapter"] = "muse" if body.get("live") else "mock"
                        st["joint"]["target"] = body.get("side") if body.get("live") else None
                        st["joint"]["header_state"] = "acknowledged"
                        return self.send_json(202, st["view"])
                if p == "/api/joint/comment":
                    required = {"session_id", "target", "request_id", "text"}
                    if set(body.keys()) != required:
                        return self.send_json(400, {"error": "要求の形式が不正です", "code": "malformed"})
                    with lock:
                        st = ensure_session(body["session_id"])
                        norm = normalize_text(body["text"])
                        for c in st["comments"]:
                            if c["request_id"] == body["request_id"]:
                                if c["text"] == norm:
                                    return self.send_json(200, {"comment": c, "duplicate": True})
                                return self.send_json(409, {"error": "要求ID衝突", "code": "request_conflict"})
                        if not norm:
                            return self.send_json(400, {"error": "コメントを入力してください", "code": "comment_empty"})
                        if len(norm) > 500:
                            return self.send_json(400, {"error": "500文字以内", "code": "comment_too_long"})
                        if flags["race_next"]:
                            flags["race_next"] = False
                            add_comment(st, "muse", "割り込みMuse感想", delivery=9, batch_id="b-9")
                        c = add_comment(st, "user", norm, request_id=body["request_id"], state="queued")
                        if flags["accept_then_drop"]:
                            flags["accept_then_drop"] = False
                            self.close_connection = True
                            self.connection.close()
                            return
                        return self.send_json(202, {"comment": c, "duplicate": False})
                if p == "/__scenario/push_muse":
                    with lock:
                        st = list(sessions.values())[-1]
                        add_comment(st, "muse", body["text"], delivery=2, batch_id="b-2")
                        return self.send_json(200, {"ok": True})
                if p == "/__scenario/update_comment":
                    with lock:
                        st = list(sessions.values())[-1]
                        for c in st["comments"]:
                            if c["comment_id"] == body["comment_id"]:
                                st["rev"] += 1
                                c["state"] = body["state"]
                                c["delivery"] = body.get("delivery")
                                c["batch_id"] = body.get("batch_id")
                                c["revision"] = st["rev"]
                                break
                        return self.send_json(200, {"ok": True})
                if p == "/__scenario/force_next_sid":
                    with lock:
                        flags["force_sid"] = body.get("session_id")
                        return self.send_json(200, {"ok": True})
                if p == "/__scenario/race_next_comment":
                    with lock:
                        flags["race_next"] = True
                        return self.send_json(200, {"ok": True})
                if p == "/__scenario/accept_then_drop":
                    with lock:
                        flags["accept_then_drop"] = True
                        return self.send_json(200, {"ok": True})
                if p == "/__scenario/set_joint":
                    with lock:
                        st = list(sessions.values())[-1]
                        if "state" in body:
                            st["joint"]["state"] = body["state"]
                        if "queued" in body:
                            st["joint"]["comments"]["queued"] = body["queued"]
                        if "gov" in body:
                            st["joint"]["governor"]["level"] = body["gov"]
                        if "blocked" in body:
                            st["joint"]["delivery"]["state"] = "blocked" if body["blocked"] else "idle"
                            st["joint"]["stopped"] = (
                                {"code": "delivery_unknown", "message": "配送結果不明"}
                                if body["blocked"] else None
                            )
                        if "adapter" in body:
                            st["joint"]["adapter"] = body["adapter"]
                        if "target" in body:
                            st["joint"]["target"] = body["target"]
                        if "stopped" in body:
                            st["joint"]["stopped"] = body["stopped"]
                        return self.send_json(200, {"ok": True})
                if p == "/__scenario/push_bulk":
                    with lock:
                        st = list(sessions.values())[-1]
                        for i in range(body["count"]):
                            if i % 3 == 0:
                                add_comment(st, "user", f"バルクユーザー #{st['next_id'] + 1}", request_id=f"{st['next_id'] + 1:032x}", state="accepted", delivery=1, batch_id="b-bulk")
                            else:
                                add_comment(st, "muse", f"バルクMuse #{st['next_id'] + 1}", delivery=1, batch_id="b-bulk")
                        return self.send_json(200, {"ok": True})
                self.send_json(404, {"error": "not found"})

        port = free_port()
        srv = ThreadingHTTPServer(("127.0.0.1", port), Handler)
        t = threading.Thread(target=srv.serve_forever, daemon=True)
        t.start()
        try:
            wait_health(port)
            run_browser("contract", f"http://127.0.0.1:{port}/")
        finally:
            srv.shutdown()
            srv.server_close()
            t.join(timeout=5)


def run_player_only_suite():
    with tempfile.TemporaryDirectory() as tmp:
        base = Path(tmp)
        media = base / "films"
        media.mkdir()
        make_clip(media / "sample.mp4", 12)
        port = free_port()
        cfg = base / "config.toml"
        cfg.write_text(f'media_dir = "films"\nstate_dir = "state"\n[server]\nport = {port}\n')
        proc = subprocess.Popen([str(RUST_BIN), "--config", str(cfg)], stdout=subprocess.DEVNULL, stderr=subprocess.PIPE)
        try:
            wait_health(port, proc=proc)
            run_browser("player-only", f"http://127.0.0.1:{port}/")
        finally:
            proc.terminate()
            proc.wait(timeout=10)


def run_mock_binary_suite():
    with tempfile.TemporaryDirectory() as tmp:
        base = Path(tmp)
        media = base / "films"
        media.mkdir()
        make_clip(media / "sample.mp4", 12)
        port = free_port()
        cfg = base / "config.toml"
        cfg.write_text(
            f'media_dir = "films"\nstate_dir = "state"\n[server]\nport = {port}\n'
            f"[joint]\nasr_model_dir = {json.dumps(str(MODEL_DIR.resolve()))}\n"
            f"vad_model = {json.dumps(str(VAD_PATH.resolve()))}\n"
        )
        proc = subprocess.Popen([str(RUST_BIN), "--config", str(cfg)], stdout=subprocess.DEVNULL, stderr=subprocess.PIPE)
        try:
            wait_health(port, proc=proc)
            run_browser("mock", f"http://127.0.0.1:{port}/")
        finally:
            proc.terminate()
            proc.wait(timeout=10)


def run_fake_sdk_suite():
    with tempfile.TemporaryDirectory() as tmp:
        base = Path(tmp)
        media = base / "films"
        media.mkdir()
        make_clip(media / "sample.mp4", 60)
        sdk_dir = base / "fake"
        sdk_dir.mkdir()
        os.symlink(FAKE_SDK, sdk_dir / "sdk")
        (sdk_dir / "mode").write_text("ack")
        (sdk_dir / "comment-mode").write_text("reply")
        # Dummy Unix domain socket strictly for config::check(); fake-musegadget never connects to it.
        sock_path = base / "fake-muse.sock"
        srv_sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        srv_sock.bind(str(sock_path))
        srv_sock.listen(1)

        port = free_port()
        cfg = base / "config.toml"
        cfg.write_text(
            f'media_dir = "films"\nstate_dir = "state"\n[server]\nport = {port}\n'
            f"[joint]\nasr_model_dir = {json.dumps(str(MODEL_DIR.resolve()))}\n"
            f"vad_model = {json.dumps(str(VAD_PATH.resolve()))}\n"
            f'[muse]\nenabled = true\nprogram = {json.dumps(str(sdk_dir / "sdk"))}\n'
        )
        env = dict(os.environ)
        env["MUSEGADGET_SOCKET"] = str(sock_path)
        proc = subprocess.Popen([str(RUST_BIN), "--config", str(cfg)], env=env, stdout=subprocess.DEVNULL, stderr=subprocess.PIPE)
        try:
            wait_health(port, proc=proc)
            run_browser("fake-sdk", f"http://127.0.0.1:{port}/", sdk_dir=sdk_dir)
        finally:
            proc.terminate()
            try:
                proc.wait(timeout=10)
            except subprocess.TimeoutExpired:
                proc.kill()
                proc.wait()
            srv_sock.close()


if __name__ == "__main__":
    if SHOT_DIR_ENV:
        SHOT_DIR = Path(SHOT_DIR_ENV)
        SHOT_DIR.mkdir(parents=True, exist_ok=True)
        run_contract_suite()
        run_player_only_suite()
        run_mock_binary_suite()
        run_fake_sdk_suite()
    else:
        with tempfile.TemporaryDirectory(prefix="at-p23-shots-") as shot_tmp:
            SHOT_DIR = Path(shot_tmp)
            run_contract_suite()
            run_player_only_suite()
            run_mock_binary_suite()
            run_fake_sdk_suite()
    print("ALL PHASE 2-3 BROWSER SUITES PASSED")
