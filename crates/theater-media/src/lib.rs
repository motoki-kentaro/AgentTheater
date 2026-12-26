#![forbid(unsafe_code)]
pub mod audio;
mod browse;
mod patience;
mod probe;
mod timeline;
pub mod visual;
use rustix::{
    fs::{self, Mode, OFlags, ResolveFlags},
    io::Errno,
};
use serde_json::{Value, json};
use std::{collections::VecDeque, fs::File, os::unix::fs::MetadataExt, path::Path, sync::Mutex};
pub use timeline::{Span, Timeline};

#[derive(Debug, Clone, Copy)]
pub enum Error {
    Invalid,
    Forbidden,
    Missing,
    Unsupported,
    Internal,
}
type Result<T> = std::result::Result<T, Error>;
impl From<Errno> for Error {
    fn from(e: Errno) -> Self {
        if e == Errno::NOENT {
            Self::Missing
        } else {
            Self::Forbidden
        }
    }
}

pub fn opaque<const N: usize>() -> Result<String> {
    let mut bytes = [0; N];
    getrandom::fill(&mut bytes).map_err(|_| Error::Internal)?;
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

fn validate(path: &str) -> Result<()> {
    if path.chars().count() > 1024
        || path.contains('\\')
        || path.chars().any(char::is_control)
        || path.split('/').any(|x| matches!(x, "" | "." | ".."))
    {
        return Err(Error::Invalid);
    }
    Ok(())
}
fn mp4(name: &str) -> bool {
    Path::new(name)
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("mp4"))
}
fn split(path: &str) -> (&str, &str) {
    path.rsplit_once('/').unwrap_or(("", path))
}

#[derive(Clone, PartialEq, Eq)]
struct Identity(u64, u64, u64, i64, i64);
fn identity(file: &File) -> Result<Identity> {
    let m = file.metadata().map_err(|_| Error::Missing)?;
    if !m.is_file() || m.nlink() != 1 || m.len() == 0 {
        return Err(Error::Forbidden);
    }
    let ns = |s: i64, n: i64| {
        s.checked_mul(1_000_000_000)
            .and_then(|v| v.checked_add(n))
            .ok_or(Error::Forbidden)
    };
    Ok(Identity(
        m.dev(),
        m.ino(),
        m.len(),
        ns(m.mtime(), m.mtime_nsec())?,
        ns(m.ctime(), m.ctime_nsec())?,
    ))
}

/// The file a joint viewing was started with. Holds it open.
pub struct Pin {
    file: File,
    path: String,
    identity: Identity,
}
#[derive(Clone)]
struct Entry {
    id: String,
    path: String,
    identity: Identity,
    meta: Value,
    video: Option<Value>,
    audio: Option<Vec<Value>>,
}
pub struct Library {
    root: File,
    entries: Mutex<VecDeque<Entry>>,
}
impl Library {
    pub fn new(root: &Path) -> Result<Self> {
        let fd = fs::openat2(
            fs::CWD,
            root,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
            ResolveFlags::NO_SYMLINKS,
        )?;
        Ok(Self {
            root: fd.into(),
            entries: Mutex::default(),
        })
    }
    fn open(&self, rel: &str, directory: bool) -> Result<File> {
        if !directory || !rel.is_empty() {
            validate(rel)?
        }
        if !directory && !mp4(rel) {
            return Err(Error::Unsupported);
        }
        let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
        let flags = if directory {
            flags | OFlags::DIRECTORY
        } else {
            flags
        };
        let open = |flags| {
            fs::openat2(
                &self.root,
                if rel.is_empty() { "." } else { rel },
                flags,
                Mode::empty(),
                ResolveFlags::BENEATH | ResolveFlags::NO_SYMLINKS,
            )
        };
        let fd = match open(flags | OFlags::NOATIME) {
            Err(Errno::PERM) => open(flags),
            other => other,
        }?;
        Ok(fd.into())
    }
    pub async fn select(&self, path: String) -> Result<Value> {
        let file = self.open(&path, false)?;
        let key = identity(&file)?;
        let (mut meta, video, audio) =
            probe::probe(file.try_clone().map_err(|_| Error::Internal)?).await?;
        if identity(&file)? != key {
            return Err(Error::Missing);
        }
        let (dir, name) = split(&path);
        let mut entries = self.entries.lock().map_err(|_| Error::Internal)?;
        let id = if let Some(index) = entries
            .iter()
            .position(|e| e.path == path && e.identity == key)
        {
            entries.remove(index).ok_or(Error::Internal)?.id
        } else {
            let id = format!("v_{}", opaque::<8>()?);
            if entries.iter().any(|e| e.id == id) {
                return Err(Error::Internal);
            }
            id
        };
        meta["media_id"] = json!(id);
        meta["name"] = json!(name);
        meta["rel_dir"] = json!(dir);
        meta["size"] = json!(key.2);
        meta["mtime_ms"] = json!(key.3.div_euclid(1_000_000));
        entries.push_back(Entry {
            id,
            path,
            identity: key,
            meta: meta.clone(),
            video: Some(video),
            audio: Some(audio),
        });
        if entries.len() > 256 {
            entries.pop_front();
        }
        Ok(meta)
    }

    /// The caller must stream this descriptor, never resolve a path after validation.
    pub fn verified(&self, id: &str) -> Result<(File, u64, Value)> {
        let (file, entry) = self.open_entry(id)?;
        Ok((file, entry.identity.2, entry.meta))
    }
    /// Verified file and its clock, for a joint viewing.
    pub async fn prepare(&self, id: &str) -> Result<(Timeline, Pin)> {
        let (file, entry) = self.open_entry(id)?;
        let copy = file.try_clone().map_err(|_| Error::Internal)?;
        let (video, audio) = match (entry.video, entry.audio) {
            (Some(video), Some(audio)) => (video, audio),
            _ => {
                let (_, video, audio) = probe::probe(copy).await?;
                (video, audio)
            }
        };
        let pin = Pin {
            file,
            path: entry.path,
            identity: entry.identity,
        };
        tokio::task::spawn_blocking(move || {
            timeline::check_edits(&pin.file)?;
            Ok((Timeline::new(&video, &audio)?, pin))
        })
        .await
        .map_err(|_| Error::Internal)?
    }
    /// Compares the open file and what the path leads to now. Blocking.
    /// Detects changes after the fact. It cannot prevent them.
    pub fn unchanged(&self, pin: &Pin) -> bool {
        let same = |f: &File| identity(f).is_ok_and(|i| i == pin.identity);
        same(&pin.file) && self.open(&pin.path, false).is_ok_and(|f| same(&f))
    }
    fn open_entry(&self, id: &str) -> Result<(File, Entry)> {
        let entry = self
            .entries
            .lock()
            .map_err(|_| Error::Internal)?
            .iter()
            .find(|e| e.id == id)
            .cloned()
            .ok_or(Error::Missing)?;
        let f = self.open(&entry.path, false).map_err(|_| Error::Missing)?;
        if identity(&f).map_err(|_| Error::Missing)? != entry.identity {
            return Err(Error::Missing);
        }
        Ok((f, entry))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, io::Read};
    #[test]
    fn pinned_root_and_descriptor_survive_replacement() {
        let base = std::env::temp_dir().join(opaque::<16>().unwrap());
        let root = base.join("root");
        fs::create_dir_all(&root).unwrap();
        let path = root.join("test.mp4");
        fs::write(&path, b"original").unwrap();
        let lib = Library::new(&root).unwrap();
        let key = identity(&lib.open("test.mp4", false).unwrap()).unwrap();
        lib.entries.lock().unwrap().push_back(Entry {
            id: "m1".into(),
            path: "test.mp4".into(),
            identity: key,
            meta: Value::Null,
            video: None,
            audio: None,
        });
        assert!(lib.verified("m2").is_err());
        fs::rename(&root, base.join("moved")).unwrap();
        fs::create_dir(&root).unwrap();
        fs::write(path, b"other").unwrap();
        let (mut file, _, _) = lib.verified("m1").unwrap();
        fs::rename(base.join("moved/test.mp4"), base.join("saved")).unwrap();
        fs::write(base.join("moved/test.mp4"), b"replaced").unwrap();
        assert!(lib.verified("m1").is_err());
        let mut data = String::new();
        file.read_to_string(&mut data).unwrap();
        assert_eq!(data, "original");
        fs::remove_dir_all(base).unwrap();
    }
}
