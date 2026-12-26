//! The settings file. Read once at start and checked before anything runs: a wrong entry ends
//! the start and never falls back to something else.
use crate::audio;
use rustix::fs::{Access, access, major};
use serde::Deserialize;
use std::{
    env,
    ffi::{OsStr, OsString},
    fmt, fs, io,
    net::Ipv4Addr,
    os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt},
    path::{Path, PathBuf},
};

pub const FILE: &str = "config.toml";
pub const USAGE: &str = "theater-core [--config FILE]
All settings are read from FILE, by default from config.toml beside this program.
config.example.toml explains them.";
/// Of the SDK. Its programs find it by the same rule.
const SOCKET: &str = "/run/musegadget/musegadget.sock";
/// Of the direct rendering devices.
const DRM: u32 = 226;

#[derive(Debug, PartialEq, Eq)]
pub struct Error(String);
impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for Error {}
type Result<T> = std::result::Result<T, Error>;
/// About one entry or program: what it is, its value, and what is wrong.
fn bad<T>(what: &str, value: impl fmt::Display, why: impl fmt::Display) -> Result<T> {
    Err(Error(format!("{what}: {value}: {why}")))
}

/// What the file says.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Entries {
    media_dir: PathBuf,
    #[serde(default = "state")]
    state_dir: PathBuf,
    #[serde(default)]
    server: Server,
    joint: Option<Joint>,
    #[serde(default)]
    gpu: Gpu,
    #[serde(default)]
    muse: Muse,
    #[serde(default)]
    governor: Governor,
}
#[derive(Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Server {
    port: u16,
    lan_address: Option<String>,
}
impl Default for Server {
    fn default() -> Self {
        Self {
            port: 18763,
            lan_address: None,
        }
    }
}
#[derive(Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Joint {
    pub asr_model_dir: PathBuf,
    pub vad_model: PathBuf,
    #[serde(default = "threads")]
    pub asr_threads: u32,
}
#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Gpu {
    device: Option<PathBuf>,
}
#[derive(Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Muse {
    enabled: bool,
    program: PathBuf,
}
impl Default for Muse {
    fn default() -> Self {
        Self {
            enabled: false,
            program: crate::delivery::PROGRAM.into(),
        }
    }
}
#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Governor {
    watch_services: Vec<String>,
}
fn state() -> PathBuf {
    "state".into()
}
fn threads() -> u32 {
    4
}

/// Checked entries with absolute paths.
#[derive(Debug, PartialEq, Eq)]
pub struct Config {
    pub media_dir: PathBuf,
    pub state_dir: PathBuf,
    pub address: Ipv4Addr,
    pub port: u16,
    /// None is the player alone.
    pub joint: Option<Joint>,
    pub gpu: PathBuf,
    /// The default may be missing, a device that was asked for may not.
    pub gpu_chosen: bool,
    /// The program of the SDK. None leaves joint viewing with the mock.
    pub muse: Option<PathBuf>,
    pub watch_services: Vec<String>,
}

/// The file given on the command line, or the one beside the program. None when only the
/// usage was asked for.
pub fn file(args: impl Iterator<Item = OsString>, program: &Path) -> Result<Option<PathBuf>> {
    let mut given = None;
    let mut args = args;
    while let Some(arg) = args.next() {
        match arg.to_str() {
            Some("--help" | "-h") => return Ok(None),
            Some("--config") if given.is_none() => match args.next().filter(|f| !f.is_empty()) {
                Some(file) => given = Some(PathBuf::from(file)),
                None => return Err(Error("--config needs a file".into())),
            },
            Some("--config") => return Err(Error("--config was given twice".into())),
            _ => {
                let arg = arg.display();
                return Err(Error(format!("unknown argument {arg}\n{USAGE}")));
            }
        }
    }
    Ok(Some(given.unwrap_or_else(|| program.with_file_name(FILE))))
}
/// Only a network that is not reachable from outside, and only one address of it: there are
/// no user accounts.
fn address(lan: Option<&str>) -> Result<Ipv4Addr> {
    let Some(text) = lan else {
        return Ok(Ipv4Addr::LOCALHOST);
    };
    match text.parse::<Ipv4Addr>() {
        Ok(ip) if ip.is_private() => Ok(ip),
        _ => bad(
            "server.lan_address",
            format_args!("{text:?}"),
            "not a private IPv4 address (10.x, 172.16.x to 172.31.x, 192.168.x)",
        ),
    }
}
/// The name of a unit, which becomes a part of a path.
fn valid_service(name: &str) -> bool {
    name.strip_suffix(".service").is_some_and(|stem| {
        !stem.is_empty() && !stem.starts_with('.') && name.len() <= 255 && {
            let fits = |c: char| c.is_ascii_alphanumeric() || ":-_.\\@".contains(c);
            stem.chars().all(fits)
        }
    })
}

impl Config {
    /// Reads and checks the entries themselves. Nothing they point to is looked at.
    pub fn read(file: &Path) -> Result<Self> {
        let shown = file.display();
        let text = fs::read_to_string(file).map_err(|e| match e.kind() {
            io::ErrorKind::NotFound => Error(format!(
                "no settings file at {shown}\nCreate it, or name another one with --config FILE."
            )),
            _ => Error(format!("settings file {shown}: {e}")),
        })?;
        // Paths are relative to the directory of the file, wherever this was started.
        let dir = std::path::absolute(file)
            .and_then(|f| f.parent().unwrap_or(Path::new("/")).canonicalize())
            .map_err(|e| Error(format!("settings file {shown}: {e}")))?;
        toml::from_str(&text)
            .map_err(|e| Error(e.to_string()))
            .and_then(|entries| Self::new(entries, &dir))
            .map_err(|e| Error(format!("settings file {shown}: {e}")))
    }
    fn new(e: Entries, dir: &Path) -> Result<Self> {
        let path = |name: &str, path: PathBuf| match path.as_os_str().is_empty() {
            true => bad(name, "\"\"", "empty"),
            false => Ok(dir.join(path)),
        };
        if e.server.port == 0 {
            return bad("server.port", 0, "not within 1 to 65535");
        }
        let joint = match e.joint {
            Some(j) if !(1..=64).contains(&j.asr_threads) => {
                return bad("joint.asr_threads", j.asr_threads, "not within 1 to 64");
            }
            Some(j) => Some(Joint {
                asr_model_dir: path("joint.asr_model_dir", j.asr_model_dir)?,
                vad_model: path("joint.vad_model", j.vad_model)?,
                asr_threads: j.asr_threads,
            }),
            None if e.muse.enabled => return bad("muse.enabled", true, "needs [joint]"),
            None => None,
        };
        for name in &e.governor.watch_services {
            if !valid_service(name) {
                let why = "not the name of a service, such as \"example.service\"";
                return bad("governor.watch_services", format_args!("{name:?}"), why);
            }
        }
        let program = path("muse.program", e.muse.program)?;
        Ok(Self {
            media_dir: path("media_dir", e.media_dir)?,
            state_dir: path("state_dir", e.state_dir)?,
            address: address(e.server.lan_address.as_deref())?,
            port: e.server.port,
            joint,
            gpu_chosen: e.gpu.device.is_some(),
            gpu: match e.gpu.device {
                Some(device) => path("gpu.device", device)?,
                None => theater_media::visual::DEVICE.into(),
            },
            muse: e.muse.enabled.then_some(program),
            watch_services: e.governor.watch_services,
        })
    }
    /// Whether everything this mode needs is there. Nothing is started, and nothing is sent.
    /// Returns what the user should know although it does not prevent the start.
    pub fn check(&self) -> Result<Vec<String>> {
        let path = env::var_os("PATH").unwrap_or("/bin:/usr/bin".into());
        self.check_with(&path, env::var_os("MUSEGADGET_SOCKET"))
    }
    fn check_with(&self, path: &OsStr, socket: Option<OsString>) -> Result<Vec<String>> {
        let mut notes = vec![];
        let command = |name: &str| {
            let there = env::split_paths(path).any(|dir| runs(&dir.join(name)).is_ok());
            there
                .then_some(())
                .ok_or_else(|| Error(format!("command {name}: not found in PATH")))
        };
        command("ffprobe")?;
        let Some(joint) = &self.joint else {
            return Ok(notes);
        };
        command("ffmpeg")?;
        command("nice")?;
        for name in audio::MODEL_FILES {
            readable("joint.asr_model_dir", &joint.asr_model_dir.join(name))?;
        }
        readable("joint.vad_model", &joint.vad_model)?;
        if let Err(why) = renders(&self.gpu) {
            if self.gpu_chosen {
                return bad("gpu.device", self.gpu.display(), why);
            }
            let gpu = self.gpu.display();
            notes.push(format!(
                "gpu.device: {gpu}: {why}. Without VA-API decoding falls back to the CPU, \
                 which is not a supported way to run this."
            ));
        }
        if let Some(program) = &self.muse {
            if let Err(why) = runs(program) {
                return bad("muse.program", program.display(), why);
            }
            let socket = socket.filter(|s| !s.is_empty()).unwrap_or(SOCKET.into());
            let socket = Path::new(&socket);
            if let Err(why) = connects(socket) {
                return bad("socket of the Muse Gadget SDK", socket.display(), why);
            }
        }
        Ok(notes)
    }
}

type Reason = std::result::Result<(), String>;
fn runs(path: &Path) -> Reason {
    if !fs::metadata(path).map_err(|e| e.to_string())?.is_file() {
        return Err("not a file".into());
    }
    access(path, Access::EXEC_OK).map_err(|_| "not executable by this user".into())
}
fn connects(path: &Path) -> Reason {
    let kind = fs::metadata(path).map_err(|e| e.to_string())?.file_type();
    if !kind.is_socket() {
        return Err("not a socket".into());
    }
    let both = Access::READ_OK | Access::WRITE_OK;
    access(path, both).map_err(|_| "this user may not use it".into())
}
fn renders(path: &Path) -> Reason {
    let meta = fs::metadata(path).map_err(|e| e.to_string())?;
    if !meta.file_type().is_char_device() || major(meta.rdev()) != DRM {
        return Err("not a rendering device".into());
    }
    let both = Access::READ_OK | Access::WRITE_OK;
    access(path, both).map_err(|_| "this user may not use it".into())
}
fn readable(name: &str, path: &Path) -> Result<()> {
    let meta = fs::File::open(path).and_then(|f| f.metadata());
    match meta {
        Err(e) => bad(name, path.display(), e),
        Ok(m) if !m.is_file() || m.len() == 0 => bad(name, path.display(), "not a file, or empty"),
        Ok(_) => Ok(()),
    }
}

/// Makes the directory of everything that has to outlive this process. Its parent has to be
/// there: a mistyped path must not become a new, empty state.
pub fn make_state(dir: &Path) -> Result<()> {
    let made = match fs::DirBuilder::new().mode(0o700).create(dir) {
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists && dir.is_dir() => Ok(()),
        made => made,
    };
    made.or_else(|e| bad("state_dir", dir.display(), e))
}
/// A directory of our own below it, never one that a link leads to.
pub fn make_own(dir: &Path) -> Result<()> {
    let made = match fs::DirBuilder::new().mode(0o700).create(dir) {
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Ok(()),
        made => made,
    };
    match made.and_then(|()| fs::symlink_metadata(dir)) {
        Ok(m) if m.is_dir() => Ok(()),
        Ok(_) => bad("state_dir", dir.display(), "not a directory"),
        Err(e) => bad("state_dir", dir.display(), e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::{
        fs::{PermissionsExt, symlink},
        net::UnixListener,
    };

    const JOINT: &str = "[joint]\nasr_model_dir = 'm'\nvad_model = '/v.onnx'\n";
    fn parse(text: &str) -> Result<Config> {
        let entries = toml::from_str(text).map_err(|e| Error(e.to_string()))?;
        Config::new(entries, Path::new("/etc/x"))
    }
    /// The message names the entry.
    fn refused(text: &str, entry: &str) {
        let message = parse(text).unwrap_err().0;
        assert!(message.contains(entry), "{text}\n{message}");
    }

    #[test]
    fn the_least_and_the_most() {
        let least = parse("media_dir = '/srv/videos'").unwrap();
        let expected = Config {
            media_dir: "/srv/videos".into(),
            state_dir: "/etc/x/state".into(),
            address: Ipv4Addr::LOCALHOST,
            port: 18763,
            joint: None,
            gpu: "/dev/dri/renderD128".into(),
            gpu_chosen: false,
            muse: None,
            watch_services: vec![],
        };
        assert_eq!(least, expected);
        let most = parse(
            "media_dir = 'films'\nstate_dir = '/var/lib/x'\n\
             [server]\nport = 1\nlan_address = '10.1.2.3'\n\
             [joint]\nasr_model_dir = '../m'\nvad_model = '/v.onnx'\nasr_threads = 64\n\
             [gpu]\ndevice = '/dev/dri/renderD129'\n\
             [muse]\nenabled = true\nprogram = '/opt/sdk'\n\
             [governor]\nwatch_services = ['a-b@1.service']",
        );
        let expected = Config {
            media_dir: "/etc/x/films".into(),
            state_dir: "/var/lib/x".into(),
            address: Ipv4Addr::new(10, 1, 2, 3),
            port: 1,
            joint: Some(Joint {
                asr_model_dir: "/etc/x/../m".into(),
                vad_model: "/v.onnx".into(),
                asr_threads: 64,
            }),
            gpu: "/dev/dri/renderD129".into(),
            gpu_chosen: true,
            muse: Some("/opt/sdk".into()),
            watch_services: vec!["a-b@1.service".into()],
        };
        assert_eq!(most.unwrap(), expected);
    }
    #[test]
    fn joint_viewing_uses_the_mock_unless_told_otherwise() {
        let of = |muse: &str| parse(&format!("media_dir = '/a'\n{JOINT}{muse}")).unwrap();
        for c in [of(""), of("[muse]"), of("[muse]\nenabled = false")] {
            assert_eq!((c.joint.unwrap().asr_threads, c.muse), (4, None));
        }
        let muse = of("[muse]\nenabled = true").muse.unwrap();
        assert_eq!(muse, Path::new("/usr/local/bin/musegadget"));
        refused("media_dir = '/a'\n[muse]\nenabled = true", "muse.enabled");
    }
    #[test]
    fn nothing_wrong_is_ignored() {
        refused("", "media_dir");
        refused("media_dir = ''", "media_dir");
        refused("media_dir = 1", "media_dir");
        refused("media_dir = '/a", "media_dir");
        for (rest, entry) in [
            ("media_root = '/b'", "media_root"),
            ("state_dir = ''", "state_dir"),
            ("[logs]", "logs"),
            ("[server]\nadress = '10.0.0.1'", "adress"),
            ("[server]\nport = 0", "server.port"),
            ("[server]\nport = 65536", "port = 65536"),
            ("[server]\nport = -1", "port = -1"),
            ("[server]\nport = '80'", "port = '80'"),
            ("[joint]\nvad_model = '/v'", "asr_model_dir"),
            ("[joint]\nasr_model_dir = '/m'", "vad_model"),
            (
                "[joint]\nasr_model_dir = ''\nvad_model = 'v'",
                "joint.asr_model_dir",
            ),
            ("[gpu]\ndevice = ''", "gpu.device"),
            ("[muse]\nenabled = 'yes'", "enabled"),
            ("[muse]\ntarget = 'x'", "target"),
            ("[governor]\nwatch_services = 'a.service'", "watch_services"),
        ] {
            refused(&format!("media_dir = '/a'\n{rest}"), entry);
        }
        for threads in ["0", "65", "-1", "4.0"] {
            let text = format!("media_dir = '/a'\n{JOINT}asr_threads = {threads}");
            refused(&text, "asr_threads");
        }
        for name in [
            "",
            "a",
            ".service",
            "../a.service",
            "a/b.service",
            "a b.service",
        ] {
            let text = format!("media_dir = '/a'\n[governor]\nwatch_services = ['{name}']");
            refused(&text, "watch_services");
        }
    }
    #[test]
    fn private_only() {
        for text in [
            "",
            "0.0.0.0",
            "::",
            "fd00::1",
            "127.0.0.1",
            "192.0.2.1",
            "172.32.0.1",
            "8.8.8.8",
            "localhost",
            " 10.1.2.3",
        ] {
            assert!(address(Some(text)).is_err(), "{text}");
            let text = format!("media_dir = '/a'\n[server]\nlan_address = '{text}'");
            refused(&text, "server.lan_address");
        }
        for text in ["10.0.0.1", "172.16.0.1", "172.31.255.254", "192.168.1.20"] {
            assert_eq!(address(Some(text)).unwrap().to_string(), text);
        }
        assert_eq!(address(None), Ok(Ipv4Addr::LOCALHOST));
    }
    #[test]
    fn the_file_beside_the_program_unless_another_is_named() {
        let of = |args: &[&str]| file(args.iter().map(Into::into), Path::new("/opt/x/core"));
        assert_eq!(of(&[]), Ok(Some("/opt/x/config.toml".into())));
        assert_eq!(of(&["--config", "a.toml"]), Ok(Some("a.toml".into())));
        assert_eq!(of(&["--help"]), Ok(None));
        assert_eq!(of(&["--config", "missing", "-h"]), Ok(None));
        for args in [
            &["--config"][..],
            &["--config", ""],
            &["--config", "a", "--config", "b"],
            &["--media-root", "/a"],
            &["--lan"],
            &["--muse"],
            &["a.toml"],
        ] {
            assert!(of(args).is_err(), "{args:?}");
        }
    }

    struct Dir(PathBuf);
    impl Dir {
        fn new() -> Self {
            let dir = env::temp_dir().join(theater_media::opaque::<16>().unwrap());
            fs::create_dir(&dir).unwrap();
            Self(dir)
        }
        fn put(&self, name: &str, mode: u32) -> PathBuf {
            let path = self.0.join(name);
            fs::write(&path, "x").unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(mode)).unwrap();
            path
        }
    }
    impl Drop for Dir {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.0).unwrap();
        }
    }
    #[test]
    fn each_mode_needs_only_its_own_things() {
        let d = Dir::new();
        let path = d.0.as_os_str();
        let config = |rest: &str| {
            let entries = toml::from_str(&format!("media_dir = '/a'\n{rest}")).unwrap();
            Config::new(entries, &d.0).unwrap()
        };
        let lacks = |c: &Config, socket: Option<&Path>, what: &str| {
            let message = c.check_with(path, socket.map(Into::into)).unwrap_err().0;
            assert!(message.contains(what), "{what}: {message}");
        };
        let alone = config("[gpu]\ndevice = '/dev/null'");
        lacks(&alone, None, "ffprobe");
        d.put("ffprobe", 0o600);
        lacks(&alone, None, "ffprobe");
        d.put("ffprobe", 0o700);
        assert_eq!(alone.check_with(path, None), Ok(vec![]));

        let entries = "[joint]\nasr_model_dir = '.'\nvad_model = 'vad'\n";
        let mock = config(entries);
        for (what, name) in [
            ("ffmpeg", "ffmpeg"),
            ("nice", "nice"),
            ("joint.asr_model_dir", "model.int8.onnx"),
            ("model.int8.weights", "model.int8.weights"),
            ("tokens.txt", "tokens.txt"),
            ("joint.vad_model", "vad"),
        ] {
            lacks(&mock, None, what);
            d.put(name, 0o700);
        }
        // Without its device the decoder has a way out, which is worth a note at most.
        assert!(mock.check_with(path, None).unwrap().len() <= 1);
        for device in ["/dev/null", "/nonexistent", "vad"] {
            let chosen = config(&format!("{entries}[gpu]\ndevice = '{device}'"));
            lacks(&chosen, None, "gpu.device");
        }

        let muse = config(&format!("{entries}[muse]\nenabled = true\nprogram = 'sdk'"));
        lacks(&muse, None, "muse.program");
        d.put("sdk", 0o600);
        lacks(&muse, None, "muse.program");
        d.put("sdk", 0o700);
        let socket = d.0.join("socket");
        lacks(&muse, Some(&socket), socket.to_str().unwrap());
        lacks(&muse, Some(&d.0.join("vad")), "not a socket");
        let _listener = UnixListener::bind(&socket).unwrap();
        assert!(muse.check_with(path, Some(socket.clone().into())).is_ok());
        fs::set_permissions(&socket, fs::Permissions::from_mode(0o000)).unwrap();
        lacks(&muse, Some(&socket), "may not use it");
    }
    #[test]
    fn a_state_directory_is_made_only_where_one_can_be_meant() {
        let d = Dir::new();
        assert!(make_state(&d.0.join("a/b")).is_err());
        assert!(!d.0.join("a").exists());
        let state = d.0.join("state");
        for _ in 0..2 {
            make_state(&state).unwrap();
            make_own(&state.join("muse")).unwrap();
        }
        assert_eq!(state.metadata().unwrap().mode() & 0o777, 0o700);
        assert!(make_state(&d.put("file", 0o600)).is_err());
        symlink(&state, d.0.join("link")).unwrap();
        make_state(&d.0.join("link")).unwrap();
        assert!(make_own(&d.0.join("link")).is_err());
    }
}
