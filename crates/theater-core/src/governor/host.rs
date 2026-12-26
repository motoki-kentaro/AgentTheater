//! Cheap, read-only look at the host: a handful of small kernel files, no processes.
use std::{
    collections::BTreeSet,
    fs,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

/// One look. None means not available, which is never the same as good.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Sample {
    /// Busy share of all CPUs since the previous sample, 0 to 1. Waiting for disks is idle.
    pub cpu: Option<f64>,
    /// One-minute load average per CPU.
    pub load: Option<f64>,
    pub memory_kib: Option<u64>,
    /// CPU temperature in degrees Celsius.
    pub celsius: Option<f64>,
    /// Information only, not every GPU reports it.
    pub gpu: Option<f64>,
    /// Every watched service, and what tells its present run from others. None: not running.
    pub services: Vec<(String, Option<u64>)>,
}
/// Replaceable, so that tests can simulate a host.
#[derive(Clone)]
pub struct Probe(pub Arc<dyn Fn() -> Sample + Send + Sync>);
impl std::fmt::Debug for Probe {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Probe")
    }
}
impl Probe {
    /// `services` are control groups below /sys/fs/cgroup, see `groups`. The Muse Gadget SDK
    /// and containers running now are added. `gpu` is the device whose load counts.
    pub fn host(services: &[String], gpu: &Path) -> Self {
        let sdk = [format!("{SYSTEM}/musegadget.service")];
        let services = [services, &sdk].concat();
        let host = Mutex::new(Host::new(Path::new("/"), &services, gpu));
        Self(Arc::new(move || {
            host.lock().map(|mut h| h.sample()).unwrap_or_default()
        }))
    }
}

const SYSTEM: &str = "system.slice";
/// Control groups of the service `name`, of the system or of this user. Found is whether it runs
/// now. If not, it is watched in both places from the moment it does.
pub fn groups(name: &str) -> (Vec<String>, bool) {
    let uid = rustix::process::getuid().as_raw();
    find(Path::new("/"), uid, name)
}
fn find(root: &Path, uid: u32, name: &str) -> (Vec<String>, bool) {
    let user = format!("user.slice/user-{uid}.slice/user@{uid}.service/app.slice");
    let all = vec![format!("{SYSTEM}/{name}"), format!("{user}/{name}")];
    let runs = |g: &&String| root.join("sys/fs/cgroup").join(g).is_dir();
    match all.iter().find(runs) {
        Some(group) => (vec![group.clone()], true),
        None => (all, false),
    }
}

struct Host {
    root: PathBuf,
    cpus: f64,
    before: Option<(u64, u64)>,
    temperature: Option<PathBuf>,
    gpu: Option<PathBuf>,
    services: BTreeSet<String>,
}
fn read(path: &Path) -> Option<String> {
    fs::read_to_string(path).ok()
}
fn number(path: &Path) -> Option<f64> {
    read(path)?.trim().parse().ok()
}
fn entries(dir: &Path) -> Vec<PathBuf> {
    let mut all: Vec<_> = fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .collect();
    all.sort();
    all
}
impl Host {
    fn new(root: &Path, services: &[String], gpu: &Path) -> Self {
        // Numbers of hwmon change between boots, names do not.
        let temperature = entries(&root.join("sys/class/hwmon"))
            .into_iter()
            .find(|d| {
                read(&d.join("name")).is_some_and(|n| {
                    matches!(
                        n.trim(),
                        "k10temp" | "coretemp" | "zenpower" | "cpu_thermal"
                    )
                })
            })
            .map(|d| d.join("temp1_input"));
        // Of the decoding GPU or of none. The device may be named by a link.
        let gpu = gpu.canonicalize().unwrap_or_else(|_| gpu.into());
        let gpu = gpu.file_name().map(|name| {
            let card = root.join("sys/class/drm").join(name);
            card.join("device/gpu_busy_percent")
        });
        let slice = entries(&root.join("sys/fs/cgroup").join(SYSTEM));
        let containers = slice.iter().filter_map(|d| {
            let name = d.file_name()?.to_str()?;
            (name.starts_with("docker-") && name.ends_with(".scope"))
                .then(|| format!("{SYSTEM}/{name}"))
        });
        let mut host = Self {
            root: root.into(),
            cpus: 1.,
            before: None,
            temperature,
            gpu,
            services: BTreeSet::new(),
        };
        host.services = services.iter().cloned().chain(containers).collect();
        host.cpu();
        host
    }
    /// The system makes a new group for every run, so a quick restart shows as well.
    fn instance(&self, service: &str) -> Option<u64> {
        let group = self.root.join("sys/fs/cgroup").join(service);
        let running = read(&group.join("cgroup.events"))?.contains("populated 1");
        running.then(|| fs::metadata(&group).ok().map(|m| m.ino()))?
    }
    fn cpu(&mut self) -> Option<f64> {
        let text = read(&self.root.join("proc/stat"))?;
        self.cpus = text
            .lines()
            .filter(|l| l.starts_with("cpu") && !l.starts_with("cpu "))
            .count()
            .max(1) as f64;
        // user nice system idle iowait irq softirq steal
        let times: Vec<u64> = text
            .lines()
            .next()?
            .split_whitespace()
            .skip(1)
            .take(8)
            .filter_map(|n| n.parse().ok())
            .collect();
        let total: u64 = times.iter().sum();
        let idle = times.get(3)? + times.get(4)?;
        let (old_total, old_idle) = self.before.replace((total, idle))?;
        let span = total.checked_sub(old_total).filter(|s| *s > 0)?;
        Some(1. - idle.saturating_sub(old_idle).min(span) as f64 / span as f64)
    }
    fn sample(&mut self) -> Sample {
        let memory = read(&self.root.join("proc/meminfo")).and_then(|t| {
            let line = t.lines().find(|l| l.starts_with("MemAvailable:"))?;
            line.split_whitespace().nth(1)?.parse().ok()
        });
        let load = read(&self.root.join("proc/loadavg"))
            .and_then(|t| t.split(' ').next()?.parse::<f64>().ok());
        Sample {
            cpu: self.cpu(),
            load: load.map(|l| l / self.cpus),
            memory_kib: memory,
            celsius: self
                .temperature
                .as_deref()
                .and_then(number)
                .map(|t| t / 1000.),
            gpu: self.gpu.as_deref().and_then(number).map(|g| g / 100.),
            services: self
                .services
                .iter()
                .map(|s| (s.clone(), self.instance(s)))
                .collect(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_made_up_host() {
        let root = std::env::temp_dir().join(theater_media::opaque::<16>().unwrap());
        let put = |path: &str, text: &str| {
            let path = root.join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, text).unwrap();
        };
        put(
            "proc/stat",
            "cpu  100 0 0 100 0 0 0 0 0 0\ncpu0 1\ncpu1 1\n",
        );
        put("proc/loadavg", "3.00 1 1 1/2 3\n");
        put("proc/meminfo", "MemTotal: 9 kB\nMemAvailable:  5000 kB\n");
        put("sys/class/hwmon/hwmon0/name", "nvme\n");
        put("sys/class/hwmon/hwmon0/temp1_input", "99000\n");
        put("sys/class/hwmon/hwmon7/name", "k10temp\n");
        put("sys/class/hwmon/hwmon7/temp1_input", "51500\n");
        for name in ["a.service", "docker-1.scope"] {
            let file = format!("sys/fs/cgroup/system.slice/{name}/cgroup.events");
            put(&file, "populated 1\nfrozen 0\n");
        }
        put("sys/class/drm/renderD128/device/gpu_busy_percent", "90\n");
        put("sys/class/drm/renderD129/device/gpu_busy_percent", "20\n");
        let own = "user.slice/user-7.slice/user@7.service/app.slice/b.service";
        fs::create_dir_all(root.join("sys/fs/cgroup").join(own)).unwrap();
        assert_eq!(find(&root, 7, "b.service"), (vec![own.into()], true));
        let (a, never) = (find(&root, 7, "a.service"), find(&root, 7, "never.service"));
        assert_eq!(
            (a.1, a.0.len(), never.1, never.0.len()),
            (true, 1, false, 2)
        );
        let named = [a.0[0].clone(), never.0[0].clone()];
        // Another GPU than the first one, or one that reports nothing.
        let gpu = |name| Host::new(&root, &[], Path::new(name)).sample().gpu;
        assert_eq!(gpu("/dev/dri/renderD130"), None);
        assert_eq!(gpu("/dev/dri/renderD128"), Some(0.9));
        let mut host = Host::new(&root, &named, Path::new("/dev/dri/renderD129"));
        put(
            "proc/stat",
            "cpu  130 0 0 140 30 0 0 0 0 0\ncpu0 1\ncpu1 1\n",
        );
        let s = host.sample();
        assert_eq!((s.load, s.memory_kib), (Some(1.5), Some(5000)));
        assert_eq!((s.celsius, s.gpu), (Some(51.5), Some(0.2)));
        assert!((s.cpu.unwrap() - 0.3).abs() < 1e-9);
        let up = |s: &Sample| s.services.iter().map(|s| s.1.is_some()).collect::<Vec<_>>();
        assert_eq!(up(&s), [true, true, false]);
        put(
            "sys/fs/cgroup/system.slice/a.service/cgroup.events",
            "populated 0\n",
        );
        fs::remove_dir_all(root.join("sys/fs/cgroup/system.slice/docker-1.scope")).unwrap();
        fs::remove_file(root.join("proc/meminfo")).unwrap();
        let s = host.sample();
        assert_eq!(up(&s), [false; 3]);
        assert_eq!(s.memory_kib, None);
        fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn this_host() {
        let probe = Probe::host(&[], Path::new("/dev/dri/renderD128"));
        std::thread::sleep(std::time::Duration::from_millis(50));
        let s = (probe.0)();
        assert!(s.load.is_some() && s.memory_kib.is_some_and(|m| m > 0));
        assert!(s.cpu.is_none_or(|c| (0. ..=1.).contains(&c)), "{s:?}");
    }
}
