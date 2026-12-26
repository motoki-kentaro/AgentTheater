//! The program itself: where it finds its settings, what it writes, and when it refuses to start.
//! Nothing here reaches the SDK, only stand-ins for its program and its socket.
use rustix::process::{Pid, Signal, kill_process};
use std::{
    fs,
    io::{BufRead, BufReader, Read, Write},
    net::{TcpListener, TcpStream},
    os::unix::{
        fs::{PermissionsExt, symlink},
        net::UnixListener,
    },
    path::{Path, PathBuf},
    process::{Child, Command, Output, Stdio},
};
use theater_core::delivery::{Journal, Sending};

const TARGET: &str = "01234567-89ab-cdef-0123-456789abcdef";
struct Place(PathBuf);
impl Place {
    /// The program in `app`, away from where it was built, and a directory of films.
    fn new() -> Self {
        let dir = std::env::temp_dir().join(theater_media::opaque::<16>().unwrap());
        for name in ["app", "films", "elsewhere"] {
            fs::create_dir_all(dir.join(name)).unwrap();
        }
        fs::copy(env!("CARGO_BIN_EXE_theater-core"), dir.join("app/core")).unwrap();
        Self(dir.canonicalize().unwrap())
    }
    fn at(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }
    fn write(&self, name: &str, text: &str) {
        fs::write(self.at(name), text).unwrap();
    }
    /// Files that look like models and a worker, and a mock for the rest.
    fn joint(&self) -> String {
        fs::create_dir_all(self.at("app/m")).unwrap();
        for name in ["model.int8.onnx", "model.int8.weights", "tokens.txt", "vad"] {
            self.write(&format!("app/m/{name}"), "x");
        }
        self.write("app/audio-worker", "x");
        "[joint]\nasr_model_dir = 'm'\nvad_model = 'm/vad'\n".into()
    }
    fn command(&self, args: &[&str]) -> Command {
        let mut c = Command::new(self.at("app/core"));
        c.args(args).current_dir(self.at("elsewhere"));
        c.env("MUSEGADGET_SOCKET", self.at("socket"));
        // Settings of earlier versions.
        c.env("AGENTTHEATER_PORT", "1");
        c.env("AGENTTHEATER_LAN_IP", "10.0.0.1");
        c.env("AGENTTHEATER_MEDIA_ROOT", "/nonexistent");
        c.stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        c
    }
    fn refused(&self, args: &[&str], what: &str) -> String {
        let Output { status, stderr, .. } = self.command(args).output().unwrap();
        let text = String::from_utf8(stderr).unwrap();
        assert_eq!(status.code(), Some(1), "{text}");
        assert!(text.contains(what), "{what}: {text}");
        text
    }
    fn start(&self, args: &[&str], port: u16) -> Core {
        let mut child = self.command(args).spawn().unwrap();
        let mut line = String::new();
        let mut out = BufReader::new(child.stdout.take().unwrap());
        out.read_line(&mut line).unwrap();
        let core = Core(child, port);
        assert_eq!(line, format!("http://127.0.0.1:{port}\n"));
        core
    }
}
impl Drop for Place {
    fn drop(&mut self) {
        let _ = fs::set_permissions(self.at("app"), fs::Permissions::from_mode(0o700));
        fs::remove_dir_all(&self.0).unwrap();
    }
}
struct Core(Child, u16);
impl Core {
    fn get(&self, path: &str, host: &str) -> String {
        let mut s = TcpStream::connect(("127.0.0.1", self.1)).unwrap();
        write!(s, "GET {path} HTTP/1.0\r\nHost: {host}\r\n\r\n").unwrap();
        let mut text = String::new();
        s.read_to_string(&mut text).unwrap();
        text
    }
    /// What it said on standard error until it ended as asked.
    fn stop(mut self) -> String {
        kill_process(Pid::from_child(&self.0), Signal::TERM).unwrap();
        let mut text = String::new();
        let mut errors = self.0.stderr.take().unwrap();
        errors.read_to_string(&mut text).unwrap();
        assert!(self.0.wait().unwrap().success(), "{text}");
        text
    }
}
impl Drop for Core {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}
fn port() -> u16 {
    let socket = TcpListener::bind("127.0.0.1:0").unwrap();
    socket.local_addr().unwrap().port()
}
fn films(port: u16) -> String {
    format!("media_dir = '../films'\n[server]\nport = {port}\n")
}

#[test]
fn settings_are_found_from_anywhere() {
    let p = Place::new();
    let text = p.refused(&[], "no settings file");
    let beside = p.at("app/config.toml");
    assert!(text.contains(beside.to_str().unwrap()), "{text}");
    assert!(!beside.exists());
    for args in [&["--help"][..], &["-h"]] {
        let out = p.command(args).output().unwrap();
        assert!(out.status.success() && String::from_utf8_lossy(&out.stdout).contains("--config"));
    }
    // A file in the present directory is not looked for.
    p.write("elsewhere/config.toml", "");
    p.refused(&[], "no settings file");

    let (a, b) = (port(), port());
    p.write("app/config.toml", &films(a));
    fs::create_dir(p.at("other")).unwrap();
    p.write("other/b.toml", &films(b));
    let host = format!("127.0.0.1:{a}");
    let core = p.start(&[], a);
    assert!(core.get("/health", &host).contains("{\"ok\":true}"));
    assert!(core.get("/health", "localhost").starts_with("HTTP/1.0 403"));
    // The player alone says that there is nothing more.
    let caps = core.get("/api/joint/capabilities", &host);
    assert!(caps.contains("\"joint_available\":false"), "{caps}");
    // Another file means another state, and may run at the same time.
    let absolute = p.at("other/b.toml");
    p.start(&["--config", absolute.to_str().unwrap()], b).stop();
    p.start(&["--config", "../other/b.toml"], b).stop();
    p.refused(&[], "player.lock is busy");
    let said = core.stop();
    assert!(said.contains(p.at("app/state").to_str().unwrap()), "{said}");
    assert!(p.at("app/state/player.lock").exists() && p.at("other/state/player.lock").exists());
    assert_eq!(fs::read_dir(p.at("elsewhere")).unwrap().count(), 1);

    // The one that was named is missing, or wrong: the other one is no way out.
    p.refused(&["--config", "missing.toml"], "missing.toml");
    p.refused(&["--config", "config.toml"], "media_dir");
    p.refused(&["--media-root", "/a"], "unknown argument --media-root");

    // Found through a link to the program, and after it was moved.
    symlink(p.at("app/core"), p.at("elsewhere/link")).unwrap();
    let mut link = Command::new(p.at("elsewhere/link"));
    let out = link.arg("--config").arg("nothing").output().unwrap();
    assert!(!out.status.success());
    fs::rename(p.at("app"), p.at("moved")).unwrap();
    fs::create_dir(p.at("app")).unwrap();
    symlink(p.at("moved/core"), p.at("app/core")).unwrap();
    p.start(&[], a).stop();
}
#[test]
fn no_address_but_the_one_that_was_asked_for() {
    let p = Place::new();
    let of = |ip: &str| format!("{}lan_address = '{ip}'\n", films(port()));
    for ip in ["", "0.0.0.0", "8.8.8.8", "fd00::1"] {
        p.write("app/config.toml", &of(ip));
        p.refused(&[], "server.lan_address");
    }
    // Private, but not of this host.
    p.write("app/config.toml", &of("10.255.255.254"));
    p.refused(&[], "server: 10.255.255.254:");
}
#[test]
fn a_program_that_cannot_be_written_next_to() {
    let p = Place::new();
    let port = port();
    let config = |state: &str| format!("state_dir = '{state}'\n{}", films(port));
    p.write("app/config.toml", &config("../kept"));
    p.write("app/lost.toml", &config("../nothing/kept"));
    p.write("app/default.toml", &films(port));
    fs::set_permissions(p.at("app"), fs::Permissions::from_mode(0o500)).unwrap();
    p.start(&[], port).stop();
    assert!(p.at("kept/player.lock").exists());
    // Through a link, the place behind it is used and named.
    symlink(p.at("kept"), p.at("link")).unwrap();
    p.write(
        "elsewhere/link.toml",
        &format!("state_dir = '../link'\n{}", films(port)),
    );
    let said = p.start(&["--config", "link.toml"], port).stop();
    assert!(
        said.contains(&format!("state: {}\n", p.at("kept").display())),
        "{said}"
    );
    // Neither the parent nor another place is made up.
    p.refused(&["--config", "../app/lost.toml"], "state_dir");
    p.refused(&["--config", "../app/default.toml"], "state_dir");
    assert!(!p.at("nothing").exists());
}
#[test]
fn only_a_named_sdk_is_used_and_its_journal_survives() {
    let p = Place::new();
    let port = port();
    let base = films(port) + &p.joint();
    p.write("app/config.toml", &base);
    let host = format!("127.0.0.1:{port}");
    let core = p.start(&[], port);
    let caps = core.get("/api/joint/capabilities", &host);
    assert!(caps.contains("{\"mock\":true,\"muse\":false}"), "{caps}");
    core.stop();
    assert!(!p.at("app/state/muse").exists());

    let muse = format!("{base}[muse]\nenabled = true\nprogram = '../sdk'\n");
    p.write("app/config.toml", &muse);
    p.refused(&[], "muse.program");
    let fake = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/fake-musegadget");
    symlink(fake, p.at("sdk")).unwrap();
    p.refused(&[], "socket of the Muse Gadget SDK");
    assert!(!p.at("app/state/muse").exists());
    let _socket = UnixListener::bind(p.at("socket")).unwrap();
    let notice = "new delivery journal";
    assert!(p.start(&[], port).stop().contains(notice));
    assert!(!p.start(&[], port).stop().contains(notice));

    // A delivery that was under way when the process died.
    let dir = p.at("app/state/muse");
    let sending = Sending {
        at: 1,
        session: "s".into(),
        batch: "s-b1".into(),
        first: 1,
        last: 2,
        target: TARGET.into(),
        media: "m".into(),
        epoch: 0,
        generation: 0,
        kinds: vec![],
        hash: "h".into(),
    };
    Journal::open(&dir, "muse").unwrap().begin(sending).unwrap();
    for _ in 0..2 {
        let core = p.start(&[], port);
        let state = core.get(&format!("/api/joint/targets/{TARGET}"), &host);
        assert!(state.contains("quarantined"), "{state}");
        core.stop();
    }
    assert!(!p.at("calls").exists(), "the program was never started");

    // Damage is neither repaired nor replaced.
    let journal = dir.join("muse.journal");
    let damaged = [b"damaged\n", &fs::read(&journal).unwrap()[..]].concat();
    fs::write(&journal, &damaged).unwrap();
    p.refused(&[], "line 1 of the journal is damaged");
    assert_eq!(fs::read(&journal).unwrap(), damaged);
    // Nor is a directory that leads elsewhere.
    fs::rename(&dir, p.at("away")).unwrap();
    symlink(p.at("away"), &dir).unwrap();
    p.refused(&[], "state_dir");
}
#[test]
fn the_example_is_the_player_on_this_host_alone() {
    let p = Place::new();
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let text = fs::read_to_string(root.join("config.example.toml")).unwrap();
    p.write("app/config.toml", &text);
    let c = theater_core::config::Config::read(&p.at("app/config.toml")).unwrap();
    assert!(c.address.is_loopback() && c.joint.is_none() && c.muse.is_none());
    assert!(c.watch_services.is_empty());
    assert_eq!(text.matches("lan_address = \"\"").count(), 1);
    // What is commented out are the defaults, or places to fill in.
    let all = text.replace("# lan_address = \"\"", "");
    let entry = |l: &str| {
        let key = l.split(" = ").next().unwrap_or_default();
        l.starts_with('[')
            || l.contains(" = ") && key.chars().all(|c| c == '_' || c.is_ascii_lowercase())
    };
    let all: Vec<_> = all
        .lines()
        .map(|l| l.strip_prefix("# ").filter(|l| entry(l)).unwrap_or(l))
        .collect();
    p.write("app/all.toml", &all.join("\n"));
    let all = theater_core::config::Config::read(&p.at("app/all.toml")).unwrap();
    assert_eq!(
        (&all.state_dir, all.port, &all.gpu),
        (&c.state_dir, c.port, &c.gpu)
    );
    assert_eq!(all.joint.unwrap().asr_threads, 4);
}
