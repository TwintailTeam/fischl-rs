use crate::utils::error::{FischlError, Result};
use std::collections::HashSet;
use std::ffi::OsString;
use std::fs::FileType;
use std::io::ErrorKind;
use std::path::{Component, Path, PathBuf};

macro_rules! io {
    ($manager:expr, $call:ident($path:expr $(, $arg:expr)*)) => {
        (if $manager.async_mode { tokio::fs::$call($path $(, $arg)*).await } else { std::fs::$call($path $(, $arg)*) }).map_err(|error| FischlError::Io { path: AsRef::<Path>::as_ref($path).to_path_buf(), error })
    };
}

#[derive(Debug, Clone)]
pub struct FileManager {
    root: PathBuf,
    entries: Vec<String>,
    blacklist_mode: bool,
    strict_mode: bool,
    async_mode: bool,
}

impl FileManager {
    pub fn new(root: impl AsRef<Path>, list: &[impl AsRef<str>], blacklist_mode: bool, strict_mode: bool, async_mode: bool) -> Result<FileManager> {
        let mut root = root.as_ref().to_path_buf();
        if strict_mode {
            if !root.is_absolute() {
                return Err(FischlError::InvalidPath(root));
            }
            root = std::fs::canonicalize(&root).map_err(|error| FischlError::Io { path: root.clone(), error })?;
            if !root.is_dir() {
                return Err(FischlError::Io { path: root, error: ErrorKind::NotADirectory.into() });
            }
            let system = ["/usr", "/etc", "/bin", "/sbin", "/lib", "/lib64", "/boot", "/var", "/opt", "/home", "/root", "/dev", "/proc", "/sys", "/tmp", "/System", "/Library", "/Applications", "/Users", "/Volumes", "/private", "/private/var", "/private/etc", "/private/tmp"];
            let env = ["HOME", "USERPROFILE", "SystemRoot", "ProgramFiles", "ProgramFiles(x86)", "ProgramData", "APPDATA", "LOCALAPPDATA"].into_iter().filter_map(std::env::var_os);
            if root.parent().is_none() || system.into_iter().map(PathBuf::from).chain(env.map(PathBuf::from)).any(|dir| dir == root || std::fs::canonicalize(&dir).is_ok_and(|real| real == root)) {
                return Err(FischlError::RefusedRoot(root));
            }
        }
        let mut manager = FileManager { root, entries: Vec::new(), blacklist_mode: true, strict_mode, async_mode };
        if let Some(entry) = list.iter().map(AsRef::as_ref).find(|entry| !manager.is_allowed(entry)) {
            return Err(FischlError::InvalidPath(entry.into()));
        }
        let fold = blacklist_mode && cfg!(any(windows, target_os = "macos"));
        manager.entries = list.iter().map(|entry| if fold { entry.as_ref().to_lowercase() } else { entry.as_ref().to_owned() }).collect();
        manager.blacklist_mode = blacklist_mode;
        Ok(manager)
    }

    pub fn is_allowed(&self, path: &str) -> bool {
        let (key, dir) = path.strip_suffix('/').map_or((path, false), |key| (key, true));
        let valid = !key.contains('\\')
            && key.split('/').all(|part| {
                let mut components = Path::new(part).components();
                matches!((components.next(), components.next()), (Some(Component::Normal(name)), None) if name == part)
            });
        let probe = if self.blacklist_mode && cfg!(any(windows, target_os = "macos")) { path.to_lowercase() } else { path.to_owned() };
        let matched = self.entries.iter().any(|entry| if entry.ends_with('/') { probe.starts_with(entry.as_str()) } else { *entry == probe });
        let nested = dir && self.entries.iter().any(|entry| entry.len() > probe.len() && entry.starts_with(&probe));
        valid && if self.blacklist_mode { !matched && !nested } else { matched }
    }

    pub async fn create_dir(&self, path: &str) -> Result<bool> {
        let dir = format!("{}/", path.strip_suffix('/').unwrap_or(path));
        if !self.is_allowed(&dir) && !self.entries.iter().any(|entry| entry.len() > dir.len() && entry.starts_with(&dir)) {
            return Err(FischlError::NotPermitted(path.into()));
        }
        let (mut target, mut created) = (self.root.clone(), false);
        for part in dir.split('/').filter(|part| !part.is_empty()) {
            target.push(part);
            match io!(self, symlink_metadata(&target)) {
                Ok(meta) if meta.is_dir() || (!self.strict_mode && meta.file_type().is_symlink()) => (),
                Ok(meta) if meta.file_type().is_symlink() => return Err(FischlError::Link(target)),
                Ok(_) => return Err(FischlError::Io { path: target, error: ErrorKind::NotADirectory.into() }),
                Err(FischlError::Io { error, .. }) if error.kind() == ErrorKind::NotFound => match io!(self, create_dir(&target)) {
                    Ok(()) => created = true,
                    Err(FischlError::Io { error, .. }) if error.kind() == ErrorKind::AlreadyExists => (),
                    Err(error) => return Err(error),
                },
                Err(error) => return Err(error),
            }
        }
        Ok(created)
    }

    pub async fn write(&self, path: &str, contents: impl AsRef<[u8]>) -> Result<bool> {
        if path.ends_with('/') || !self.is_allowed(path) {
            return Err(FischlError::NotPermitted(path.into()));
        }
        if let Some((parent, _)) = path.rsplit_once('/') {
            self.create_dir(parent).await?;
        }
        let target = self.root.join(path.split('/').collect::<PathBuf>());
        let created = match io!(self, symlink_metadata(&target)) {
            Ok(meta) if self.strict_mode && meta.file_type().is_symlink() => return Err(FischlError::Link(target)),
            Ok(_) => false,
            Err(FischlError::Io { error, .. }) if error.kind() == ErrorKind::NotFound => true,
            Err(error) => return Err(error),
        };
        io!(self, write(&target, contents))?;
        Ok(created)
    }

    pub async fn rename(&self, from: &str, to: &str) -> Result<bool> {
        if let Some(denied) = [from, to].into_iter().find(|path| !self.is_allowed(path)) {
            return Err(FischlError::NotPermitted(denied.into()));
        }
        let paths = [from, to].map(|path| path.strip_suffix('/').unwrap_or(path));
        let [source, target] = paths.map(|path| self.root.join(path.split('/').collect::<PathBuf>()));
        let kind = io!(self, symlink_metadata(&source))?.file_type();
        let dir = kind.is_dir() || (!self.strict_mode && kind.is_symlink() && io!(self, metadata(&source)).is_ok_and(|meta| meta.is_dir()));
        if dir != from.ends_with('/') || dir != to.ends_with('/') {
            return Err(FischlError::Io { path: source, error: if dir { ErrorKind::IsADirectory } else { ErrorKind::NotADirectory }.into() });
        }
        for path in paths {
            if let Some((parent, _)) = path.rsplit_once('/') {
                self.create_dir(parent).await?;
            }
        }
        let created = match io!(self, symlink_metadata(&target)) {
            Ok(_) => false,
            Err(FischlError::Io { error, .. }) if error.kind() == ErrorKind::NotFound => true,
            Err(error) => return Err(error),
        };
        match io!(self, rename(&source, &target)) {
            Err(FischlError::Io { error, .. }) if !dir && error.kind() == ErrorKind::CrossesDevices => {
                io!(self, copy(&source, &target))?;
                io!(self, remove_file(&source))?;
            }
            result => result?,
        }
        Ok(created)
    }

    pub async fn remove(&self, path: &str) -> Result<Option<(Vec<String>, Vec<String>)>> {
        let reachable = |dir: &str| self.is_allowed(dir) || self.entries.iter().any(|entry| entry.len() > dir.len() && entry.starts_with(dir));
        let key = path.strip_suffix('/').unwrap_or(path);
        let dir_key = format!("{key}/");
        if !self.is_allowed(key) && !reachable(&dir_key) {
            return Err(FischlError::NotPermitted(path.into()));
        }
        let target = self.root.join(key.split('/').collect::<PathBuf>());
        let kind = match io!(self, symlink_metadata(&target)) {
            Ok(meta) => meta.file_type(),
            Err(FischlError::Io { error, .. }) if error.kind() == ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        };
        let dir = kind.is_dir() || (!self.strict_mode && kind.is_symlink() && io!(self, metadata(&target)).is_ok_and(|meta| meta.is_dir()));
        if path.ends_with('/') && !dir {
            return Err(FischlError::Io { path: target, error: ErrorKind::NotADirectory.into() });
        }
        if !(if dir { reachable(&dir_key) } else { self.is_allowed(key) }) {
            return Err(FischlError::NotPermitted(path.into()));
        }
        if let Some((parent, _)) = key.rsplit_once('/') {
            self.create_dir(parent).await?;
        }
        let mut visited: HashSet<PathBuf> = if self.strict_mode { HashSet::new() } else { io!(self, canonicalize(target.parent().unwrap_or(&self.root)))?.ancestors().map(Path::to_path_buf).collect() };
        let (mut pending, mut dirs, mut removed, mut kept) = (vec![(if dir { dir_key } else { key.to_owned() }, target, kind, dir)], Vec::new(), Vec::new(), Vec::new());
        while let Some((key, path, kind, dir)) = pending.pop() {
            #[cfg(windows)]
            let link_dir = std::os::windows::fs::FileTypeExt::is_symlink_dir(&kind);
            #[cfg(not(windows))]
            let link_dir = false;
            if !dir {
                if !self.is_allowed(&key) {
                    kept.push(key);
                    continue;
                }
                match if link_dir { io!(self, remove_dir(&path)) } else { io!(self, remove_file(&path)) } {
                    Ok(()) => removed.push(key),
                    Err(FischlError::Io { error, .. }) if error.kind() == ErrorKind::NotFound => (),
                    Err(error) => return Err(error),
                }
                continue;
            }
            if !reachable(&key) || (!self.strict_mode && !visited.insert(io!(self, canonicalize(&path))?)) {
                kept.push(key);
                continue;
            }
            let listing: std::io::Result<Vec<(OsString, FileType)>> = if self.async_mode {
                async {
                    let (mut reader, mut listing) = (tokio::fs::read_dir(&path).await?, Vec::new());
                    while let Some(entry) = reader.next_entry().await? {
                        listing.push((entry.file_name(), entry.file_type().await?));
                    }
                    Ok(listing)
                }
                .await
            } else {
                std::fs::read_dir(&path).and_then(|reader| reader.map(|entry| entry.and_then(|entry| Ok((entry.file_name(), entry.file_type()?)))).collect())
            };
            let listing = match listing {
                Ok(listing) => listing,
                Err(error) if error.kind() == ErrorKind::NotFound => continue,
                Err(error) => return Err(FischlError::Io { path, error }),
            };
            let children = listing.len();
            for (name, kind) in listing {
                let Some(name) = name.to_str() else {
                    kept.push(format!("{key}{}", name.to_string_lossy()));
                    continue;
                };
                let child = path.join(name);
                let dir = kind.is_dir() || (!self.strict_mode && kind.is_symlink() && io!(self, metadata(&child)).is_ok_and(|meta| meta.is_dir()));
                pending.push((format!("{key}{name}{}", if dir { "/" } else { "" }), child, kind, dir));
            }
            dirs.push((key, path, kind.is_symlink().then_some(link_dir), children));
        }
        for (key, path, link, children) in dirs.into_iter().rev() {
            if !self.is_allowed(&key) {
                kept.push(key);
                continue;
            }
            let result = match link {
                Some(link_dir) if removed.iter().filter(|done: &&String| done.strip_prefix(key.as_str()).is_some_and(|rest| !rest.trim_end_matches('/').contains('/'))).count() == children => {
                    if link_dir {
                        io!(self, remove_dir(&path))
                    } else {
                        io!(self, remove_file(&path))
                    }
                }
                Some(_) => {
                    kept.push(key);
                    continue;
                }
                None => io!(self, remove_dir(&path)),
            };
            match result {
                Ok(()) => removed.push(key),
                Err(FischlError::Io { error, .. }) if error.kind() == ErrorKind::DirectoryNotEmpty => kept.push(key),
                Err(FischlError::Io { error, .. }) if error.kind() == ErrorKind::NotFound => (),
                Err(error) => return Err(error),
            }
        }
        Ok(Some((removed, kept)))
    }
}
