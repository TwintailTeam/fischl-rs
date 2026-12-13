pub mod checksum;
pub mod downloader;
pub(crate) mod error;
pub mod files;
pub mod github;
#[allow(clippy::enum_variant_names)]
pub(crate) mod nikke_proto;
pub(crate) mod sophon_proto;
pub mod vdf_parser;

use crate::utils::downloader::{AsyncDownloader, DEFAULT_USER_AGENT, fetch_bytes};
use crate::utils::error::Result;
use crate::utils::files::FileManager;
use crate::utils::github::GithubRelease;
use reqwest::header::{ACCEPT, HeaderMap, HeaderName, HeaderValue};
use std::collections::HashSet;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::Duration;
use ttarchive::crypto::sevenz_aes::cbc_decrypt_pkcs7;
use ttarchive::{Archive, ProgressUpdate, UnsafeEntries};

pub fn prettify_bytes(bytes: u64) -> String {
    if bytes > 1000 * 1000 * 1000 {
        format!("{:.2} GB", bytes as f64 / 1000.0 / 1000.0 / 1000.0)
    } else if bytes > 1000 * 1000 {
        format!("{:.2} MB", bytes as f64 / 1000.0 / 1000.0)
    } else if bytes > 1000 {
        format!("{:.2} KB", bytes as f64 / 1000.0)
    } else {
        format!("{:.2} B", bytes)
    }
}

pub(crate) fn join_url(base: &str, relative: &str) -> String { format!("{}/{}", base.trim_end_matches('/'), relative.trim_start_matches('/')) }

pub(crate) fn encode_path(path: &str) -> String { path.replace('%', "%25").replace('#', "%23").replace('?', "%3F") }

pub async fn get_github_release(repository: &str) -> Result<GithubRelease> {
    let repository = repository.trim().trim_matches('/');
    if repository.is_empty() {
        return Err("repository name is empty".into());
    }
    let headers = HeaderMap::from_iter([(ACCEPT, HeaderValue::from_static("application/vnd.github+json")), (HeaderName::from_static("x-github-api-version"), HeaderValue::from_static("2022-11-28"))]);
    let client = AsyncDownloader::setup_client(false, headers).await;
    Ok(serde_json::from_slice(&fetch_bytes(&client, &format!("https://api.github.com/repos/{repository}/releases/latest"), None).await?)?)
}

pub fn decrypt_game_files(data: &[u8]) -> Result<String> {
    let plain = cbc_decrypt_pkcs7(data, &[0xC0, 0xF3, 0x0E, 0x1C, 0xE7, 0x63, 0xBB, 0xC2, 0x1C, 0xC3, 0x55, 0xA3, 0x43, 0x03, 0xAC, 0x50, 0x39, 0x94, 0x44, 0xBF, 0xF6, 0x8C, 0x4A, 0x22, 0xAF, 0x39, 0x8C, 0x0A, 0x16, 0x6E, 0xE1, 0x43], [
        0x33, 0x46, 0x78, 0x61, 0x19, 0x27, 0x50, 0x64, 0x95, 0x01, 0x93, 0x72, 0x64, 0x60, 0x84, 0x00,
    ])
    .map_err(|error| format!("game_files: {error}"))?;
    String::from_utf8(plain).map_err(|error| format!("game_files is not utf-8: {error}").into())
}

pub(crate) fn tea_decrypt(data: &[u8], key: &[u8; 16]) -> Result<Vec<u8>> {
    if !data.len().is_multiple_of(8) || data.len() < 16 {
        return Err(format!("tea input of {} bytes is not whole blocks", data.len()).into());
    }
    let key: Vec<u32> = key.as_chunks::<4>().0.iter().map(|word| u32::from_be_bytes(*word)).collect();
    let (mut plain, mut previous, mut out) = (0u64, 0u64, Vec::with_capacity(data.len()));
    for block in data.as_chunks::<8>().0 {
        let block = u64::from_be_bytes(*block);
        let mixed = block ^ plain;
        let (mut v0, mut v1, mut sum) = ((mixed >> 32) as u32, mixed as u32, 0xE377_9B90u32);
        for _ in 0..16 {
            v1 = v1.wrapping_sub((v0 << 4).wrapping_add(key[2]) ^ v0.wrapping_add(sum) ^ (v0 >> 5).wrapping_add(key[3]));
            v0 = v0.wrapping_sub((v1 << 4).wrapping_add(key[0]) ^ v1.wrapping_add(sum) ^ (v1 >> 5).wrapping_add(key[1]));
            sum = sum.wrapping_sub(0x9E37_79B9);
        }
        plain = (u64::from(v0) << 32) | u64::from(v1);
        out.extend_from_slice(&(plain ^ previous).to_be_bytes());
        previous = block;
    }
    Ok(out.get(3 + usize::from(out[0] & 7)..out.len() - 7).ok_or("tea plaintext has invalid padding")?.to_vec())
}

pub(crate) fn safe_relative_path(path: &str) -> Result<String> {
    let normalized = path.replace('\\', "/");
    let mut parts = Vec::new();
    for component in Path::new(normalized.trim_start_matches('/')).components() {
        match component {
            Component::Normal(part) => parts.push(part.to_string_lossy()),
            Component::CurDir => (),
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => return Err(format!("unsafe path {path:?}").into()),
        }
    }
    if parts.is_empty() { Err(format!("unsafe path {path:?}").into()) } else { Ok(parts.join("/")) }
}

pub async fn check_network_status(endpoint: String) -> std::result::Result<reqwest::Response, reqwest::Error> {
    let client = reqwest::Client::builder().timeout(Duration::from_secs(10)).user_agent(DEFAULT_USER_AGENT).tls_backend_native().build().unwrap_or_else(|_| reqwest::Client::new());
    client.head(endpoint).send().await
}

pub fn parse_url(url: String) -> std::result::Result<reqwest::Url, String> { reqwest::Url::parse(&url).map_err(|_| "Unable to parse url!".to_string()) }

pub(crate) fn error_chain(error: &dyn std::error::Error) -> String {
    let mut text = error.to_string();
    for cause in std::iter::successors(error.source(), |cause| cause.source()).map(ToString::to_string) {
        if !text.contains(&cause) {
            text = format!("{text}: {cause}");
        }
    }
    text
}

pub(crate) const OPERATION_DIRS: [&str; 3] = [".downloading/", ".patching/", ".repairing/"];

pub async fn prune_unlisted(root: &Path, keep: &HashSet<String>) -> Result<Vec<String>> {
    let protected: Vec<&str> = OPERATION_DIRS.into_iter().chain(keep.iter().map(String::as_str).filter(|key| safe_relative_path(key).is_ok_and(|clean| clean == *key))).collect();
    let manager = FileManager::new(root, &protected, true, true, true)?;
    let (mut stack, mut removed) = (vec![root.to_path_buf()], Vec::new());
    while let Some(dir) = stack.pop() {
        let Ok(mut entries) = tokio::fs::read_dir(&dir).await else { continue };
        while let Ok(Some(entry)) = entries.next_entry().await {
            let path = entry.path();
            let Ok(relative) = path.strip_prefix(root) else { continue };
            let key = relative.components().map(|c| c.as_os_str().to_string_lossy()).collect::<Vec<_>>().join("/");
            if OPERATION_DIRS.iter().any(|operation| operation.strip_suffix('/') == Some(key.as_str())) {
                continue;
            }
            if entry.file_type().await.is_ok_and(|kind| kind.is_dir()) {
                stack.push(path);
            } else if !keep.contains(&key)
                && let Ok(Some((files, _))) = manager.remove(&key).await
            {
                removed.extend(files);
            }
        }
    }
    Ok(removed)
}

pub(crate) fn url_file_name(url: &str) -> &str { url.split('?').next().unwrap_or_default().rsplit(['/', '\\']).next().unwrap_or_default() }

pub(crate) fn strip_volume(name: &str) -> &str {
    match name.rsplit_once('.') {
        Some((stem, digits)) if !stem.is_empty() && !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()) => stem,
        _ => name,
    }
}

pub async fn extract_archive(archive: PathBuf, dest: PathBuf, strip_root: bool, password: Option<String>, cancel: Option<Arc<AtomicBool>>, progress: impl Fn(u64, u64) + Send + Sync + 'static) -> Result<()> {
    let (parent, volumes) = tokio::task::spawn_blocking(move || -> Result<(PathBuf, Vec<String>)> {
        std::fs::create_dir_all(&dest)?;
        let mut extractor = Archive::new(&archive).set_strip_root(strip_root).set_unsafe_entries(UnsafeEntries::Skip);
        if let Some(password) = password {
            extractor = extractor.set_password(password);
        }
        if let Some(cancel) = cancel {
            extractor = extractor.with_cancel(cancel);
        }
        let progress = Arc::new(progress);
        let reporter = progress.clone();
        let summary = extractor.on_progress(move |update: &ProgressUpdate<'_>| reporter(update.processed_bytes, update.total_bytes)).extract_to(&dest)?;
        progress(summary.bytes, summary.bytes);

        let name = archive.file_name().and_then(|n| n.to_str()).unwrap_or_default();
        let base = strip_volume(name);
        let zip_stem = base.strip_suffix(".zip");
        let parent = archive.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
        let mut volumes = vec![name.to_owned(), base.to_owned()];
        for entry in std::fs::read_dir(parent)?.flatten() {
            let file_name = entry.file_name();
            let Some(file_name) = file_name.to_str() else { continue };
            let numbered = file_name.strip_prefix(base).and_then(|rest| rest.strip_prefix('.'));
            let zip_split = zip_stem.and_then(|stem| file_name.strip_prefix(stem)).and_then(|rest| rest.strip_prefix(".z"));
            if [numbered, zip_split].into_iter().flatten().any(|digits| !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit())) {
                volumes.push(file_name.to_owned());
            }
        }
        volumes.retain(|volume| !volume.is_empty());
        Ok((parent.to_path_buf(), volumes))
    })
    .await??;
    let parent = std::path::absolute(&parent)?;
    let manager = FileManager::new(&parent, &volumes, false, true, true)?;
    for volume in &volumes {
        manager.remove(volume).await?;
    }
    Ok(())
}

#[cfg(all(target_os = "linux", target_pointer_width = "64"))]
#[derive(Default)]
#[repr(C)]
struct StatVfs {
    f_bsize: u64,
    f_frsize: u64,
    f_blocks: u64,
    f_bfree: u64,
    f_bavail: u64,
    f_files: u64,
    f_ffree: u64,
    f_favail: u64,
    f_fsid: u64,
    f_flag: u64,
    f_namemax: u64,
    f_type: u32,
    f_spare: [i32; 5],
}

#[cfg(target_os = "macos")]
#[repr(C)]
struct StatFs {
    f_bsize: u32,
    f_iosize: i32,
    f_blocks: u64,
    f_bfree: u64,
    f_bavail: u64,
    f_files: u64,
    f_ffree: u64,
    f_fsid: [i32; 2],
    f_owner: u32,
    f_type: u32,
    f_flags: u32,
    f_fssubtype: u32,
    f_fstypename: [u8; 16],
    f_mntonname: [u8; 1024],
    f_mntfromname: [u8; 1024],
    f_flags_ext: u32,
    f_reserved: [u32; 7],
}

#[cfg(windows)]
#[repr(C)]
struct ProcessEntry32W {
    dw_size: u32,
    cnt_usage: u32,
    th32_process_id: u32,
    th32_default_heap_id: usize,
    th32_module_id: u32,
    cnt_threads: u32,
    th32_parent_process_id: u32,
    pc_pri_class_base: i32,
    dw_flags: u32,
    sz_exe_file: [u16; 260],
}

pub fn get_disk_space(path: impl AsRef<Path>) -> (u64, u64) {
    let Some(dir) = path.as_ref().ancestors().find(|dir| dir.exists()) else { return (0, 0) };
    #[cfg(all(target_os = "linux", target_pointer_width = "64"))]
    {
        use std::os::unix::ffi::OsStrExt;
        unsafe extern "C" {
            fn statvfs(path: *const std::ffi::c_char, buf: *mut StatVfs) -> i32;
        }
        let Ok(path) = std::ffi::CString::new(dir.as_os_str().as_bytes()) else { return (0, 0) };
        let mut stat = StatVfs::default();
        if unsafe { statvfs(path.as_ptr(), &mut stat) } == 0 {
            return (stat.f_frsize.saturating_mul(stat.f_bavail), stat.f_frsize.saturating_mul(stat.f_blocks));
        }
    }
    #[cfg(target_os = "macos")]
    {
        use std::os::unix::ffi::OsStrExt;
        unsafe extern "C" {
            #[cfg_attr(target_arch = "x86_64", link_name = "statfs$INODE64")]
            fn statfs(path: *const std::ffi::c_char, buf: *mut StatFs) -> i32;
        }
        let Ok(path) = std::ffi::CString::new(dir.as_os_str().as_bytes()) else { return (0, 0) };
        let mut stat = unsafe { std::mem::zeroed::<StatFs>() };
        if unsafe { statfs(path.as_ptr(), &mut stat) } == 0 {
            return (u64::from(stat.f_bsize).saturating_mul(stat.f_bavail), u64::from(stat.f_bsize).saturating_mul(stat.f_blocks));
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn GetDiskFreeSpaceExW(directory: *const u16, available: *mut u64, total: *mut u64, free: *mut u64) -> i32;
        }
        let path: Vec<u16> = dir.as_os_str().encode_wide().chain([0]).collect();
        let (mut available, mut total) = (0, 0);
        if unsafe { GetDiskFreeSpaceExW(path.as_ptr(), &mut available, &mut total, std::ptr::null_mut()) } != 0 {
            return (available, total);
        }
    }
    let _ = dir;
    (0, 0)
}

pub fn is_process_running(process_name: &str) -> bool {
    let wanted = process_name.split('.').next().unwrap_or(process_name);
    let matches = |name: &str| name.split('.').next().unwrap_or(name).contains(wanted);
    #[cfg(target_os = "linux")]
    {
        let Ok(processes) = std::fs::read_dir("/proc") else { return false };
        for task in processes.flatten().filter_map(|process| std::fs::read_dir(process.path().join("task")).ok()).flatten().flatten() {
            let Ok(stat) = std::fs::read_to_string(task.path().join("stat")) else { continue };
            let Some(comm) = stat.split_once('(').and_then(|(_, rest)| rest.rsplit_once(')')).map(|(comm, _)| comm) else { continue };
            let cmdline = std::fs::read(task.path().join("cmdline")).unwrap_or_default();
            let arg0 = String::from_utf8_lossy(cmdline.split(|&b| b == 0).next().unwrap_or_default()).into_owned();
            let full = arg0.rsplit(['/', '\\']).next().filter(|full| comm.len() == 15 && full.starts_with(comm)).unwrap_or(comm);
            if matches(full) {
                return true;
            }
        }
    }
    #[cfg(target_os = "macos")]
    {
        unsafe extern "C" {
            fn proc_listallpids(buffer: *mut std::ffi::c_void, size: i32) -> i32;
            fn proc_name(pid: i32, buffer: *mut std::ffi::c_void, size: u32) -> i32;
        }
        let count = unsafe { proc_listallpids(std::ptr::null_mut(), 0) };
        let mut pids = vec![0i32; usize::try_from(count).unwrap_or(0) + 64];
        let listed = unsafe { proc_listallpids(pids.as_mut_ptr().cast(), i32::try_from(pids.len() * size_of::<i32>()).unwrap_or(0)) };
        for &pid in pids.iter().take(usize::try_from(listed).unwrap_or(0)) {
            let mut name = [0u8; 256];
            let len = unsafe { proc_name(pid, name.as_mut_ptr().cast(), name.len() as u32) };
            if name.get(..usize::try_from(len).unwrap_or(0)).and_then(|name| std::str::from_utf8(name).ok()).is_some_and(|name| !name.is_empty() && matches(name)) {
                return true;
            }
        }
    }
    #[cfg(windows)]
    let found = {
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn CreateToolhelp32Snapshot(flags: u32, process_id: u32) -> isize;
            fn Process32FirstW(snapshot: isize, entry: *mut ProcessEntry32W) -> i32;
            fn Process32NextW(snapshot: isize, entry: *mut ProcessEntry32W) -> i32;
            fn CloseHandle(handle: isize) -> i32;
        }
        let snapshot = unsafe { CreateToolhelp32Snapshot(2, 0) };
        if snapshot == -1 {
            return false;
        }
        let mut entry = ProcessEntry32W { dw_size: size_of::<ProcessEntry32W>() as u32, cnt_usage: 0, th32_process_id: 0, th32_default_heap_id: 0, th32_module_id: 0, cnt_threads: 0, th32_parent_process_id: 0, pc_pri_class_base: 0, dw_flags: 0, sz_exe_file: [0; 260] };
        let mut found = false;
        let mut more = unsafe { Process32FirstW(snapshot, &mut entry) } != 0;
        while more && !found {
            let len = entry.sz_exe_file.iter().position(|&c| c == 0).unwrap_or(entry.sz_exe_file.len());
            found = String::from_utf16(&entry.sz_exe_file[..len]).is_ok_and(|name| matches(&name));
            more = unsafe { Process32NextW(snapshot, &mut entry) } != 0;
        }
        unsafe { CloseHandle(snapshot) };
        found
    };
    #[cfg(not(windows))]
    let found = {
        let _ = matches;
        false
    };
    found
}

pub async fn wait_for_process<F>(process_name: &str, delay_ms: u64, retries: usize, mut callback: F) -> bool
where F: FnMut(bool) -> bool {
    for _ in 0..retries {
        let name = process_name.to_owned();
        let found = tokio::task::spawn_blocking(move || is_process_running(&name)).await.unwrap_or(false);
        if callback(found) {
            return found;
        }
        tokio::time::sleep(Duration::from_millis(delay_ms)).await;
    }
    false
}
