use super::{Error, Library, Result, Value, json, mp4, split, validate};
use rustix::fs::{self, AtFlags, Dir, FileType};
use std::{
    collections::HashMap,
    time::{Duration, Instant},
};

use unicode_casefold::UnicodeCaseFold;

fn fold(s: &str) -> String {
    s.case_fold().collect()
}

impl Library {
    pub fn browse(&self, params: HashMap<String, String>) -> Result<Value> {
        let start = Instant::now();
        let get = |k: &str| params.get(k).map(String::as_str).unwrap_or("");
        let dir = get("dir");
        if !dir.is_empty() {
            validate(dir)?;
        }
        let q = get("q");
        if q.chars().count() > 256 {
            return Err(Error::Invalid);
        }
        let search = fold(q.trim());
        let recursive = match get("recursive").to_ascii_lowercase().as_str() {
            "1" | "true" => true,
            "0" | "false" | "" => false,
            _ => return Err(Error::Invalid),
        };
        let sort = params.get("sort").map_or("mtime", String::as_str);
        if !matches!(sort, "name" | "mtime" | "size" | "dir") {
            return Err(Error::Invalid);
        }
        let numeric = matches!(sort, "mtime" | "size");
        let order = match get("order") {
            "" if numeric => "desc",
            "" => "asc",
            o @ ("asc" | "desc") => o,
            _ => return Err(Error::Invalid),
        };
        let number = |key: &str, default: i64| {
            params
                .get(key)
                .map_or(Ok(default), |v| {
                    v.parse::<i64>().map_err(|_| Error::Invalid)
                })
                .map(|n| n.max(1) as usize)
        };
        let requested = number("page", 1)?;
        let size = number("page_size", 50)?.min(200);
        let mut crumbs = vec![json!({"name":"公開ルート","rel_dir":""})];
        let mut path = String::new();
        for name in dir.split('/').filter(|s| !s.is_empty()) {
            if !path.is_empty() {
                path.push('/');
            }
            path.push_str(name);
            crumbs.push(json!({"name":name,"rel_dir":path}));
        }
        let mut folders = vec![];
        let mut items = Vec::new();
        let mut stack = vec![(dir.to_owned(), 0)];
        let mut seen = 0;
        let mut truncated = false;
        let mut skipped = 0;
        'scan: while let Some((current, depth)) = stack.pop() {
            let fd = match self.open(&current, true) {
                Ok(f) => f,
                Err(e) if depth == 0 => return Err(e),
                Err(_) => {
                    skipped += 1;
                    continue;
                }
            };
            let mut children = vec![];
            for entry in Dir::read_from(&fd)? {
                let entry = entry?;
                let Ok(name) = entry.file_name().to_str() else {
                    continue;
                };
                if matches!(name, "." | "..") {
                    continue;
                }
                seen += 1;
                if seen > 10000 || start.elapsed() >= Duration::from_secs(3) {
                    truncated = true;
                    break 'scan;
                }
                let path = if current.is_empty() {
                    name.to_owned()
                } else {
                    format!("{current}/{name}")
                };
                if validate(&path).is_err() {
                    continue;
                }
                let Ok(st) = fs::statat(&fd, name, AtFlags::SYMLINK_NOFOLLOW) else {
                    continue;
                };
                match FileType::from_raw_mode(st.st_mode) {
                    FileType::Directory => {
                        if depth == 0 {
                            folders.push(json!({"name":name,"rel_dir":path}));
                        }
                        if recursive {
                            if depth >= 16 {
                                truncated = true
                            } else {
                                children.push((path, depth + 1));
                            }
                        }
                    }
                    FileType::RegularFile
                        if st.st_nlink == 1
                            && st.st_size > 0
                            && mp4(name)
                            && fold(name).contains(&search) =>
                    {
                        let ms = i128::from(st.st_mtime) * 1000
                            + i128::from(st.st_mtime_nsec) / 1_000_000;
                        items.push(json!({"name":name,"rel_dir":current,"rel_path":path,"size":st.st_size,"mtime_ms":ms as i64}));
                        if items.len() >= 5000 {
                            truncated = true;
                            break 'scan;
                        }
                    }
                    _ => {}
                }
            }
            children.sort_by_cached_key(|x| std::cmp::Reverse(fold(&x.0)));
            stack.extend(children);
        }
        folders.sort_by_cached_key(|v| {
            (
                fold(v["name"].as_str().unwrap()),
                v["name"].as_str().unwrap().to_owned(),
            )
        });
        items.sort_by_cached_key(|v| {
            let path = v["rel_path"].as_str().unwrap();
            let (parent, name) = split(path);
            let (a, b) = match sort {
                "dir" => (parent, name),
                "name" => (name, parent),
                _ => ("", ""),
            };
            (fold(a), fold(b), fold(path), path.to_owned())
        });
        if numeric {
            let key = if sort == "mtime" { "mtime_ms" } else { "size" };
            items.sort_by_key(|v| {
                let n = i128::from(v[key].as_i64().unwrap());
                if order == "desc" { -n } else { n }
            });
        } else if order == "desc" {
            items.reverse();
        }
        let total = items.len();
        let pages = total.div_ceil(size).max(1);
        let page = requested.min(pages);
        let items = &items[(page - 1) * size..(page * size).min(total)];
        Ok(json!({
            "current_dir": dir,
            "parent_dir": (!dir.is_empty()).then(|| split(dir).0),
            "breadcrumbs": crumbs,
            "folders": folders,
            "items": items,
            "total": total,
            "page": page,
            "page_size": size,
            "total_pages": pages,
            "sort": sort,
            "order": order,
            "recursive": recursive,
            "query": q,
            "truncated": truncated,
            "skipped_dirs": skipped,
            "elapsed_ms": start.elapsed().as_millis() as u64
        }))
    }
}
