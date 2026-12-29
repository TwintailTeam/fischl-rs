use crate::download::game::{Elementa, Game};
use crate::utils::downloader::AsyncDownloader;
use crate::utils::{move_all, prune_unlisted, validate_checksum, FailedChunk, SpeedTracker};
use aes::Aes192;
use base64::{engine::general_purpose::STANDARD, Engine as _};
use cbc::cipher::{block_padding::Pkcs7, BlockDecryptMut, KeyIvInit};
use serde::Deserialize;
use std::collections::HashSet;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::AsyncReadExt;

type Aes192CbcDec = cbc::Decryptor<Aes192>;

const MANIFEST_KEY: [u8; 24] = *b"vs0U9Jo1Iz3TpEfnTORHm7Eh";
const MANIFEST_IV: [u8; 16] = *b"1aORFg5tC2AT5MBM";

#[derive(Deserialize)]
struct EncryptedManifest {
    #[serde(rename = "encryptData")]
    encrypt_data: String,
}

#[derive(Deserialize)]
struct ElementaIndex {
    #[serde(default)]
    version: String,
    files: Vec<ElementaFile>,
}

#[derive(Deserialize, Clone)]
struct ElementaFile {
    #[serde(rename = "file_path")]
    dest: String,
    url: String,
    size: u64,
    #[serde(rename = "full_md5")]
    md5: String,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Download,
    Patch,
    Repair,
}

fn safe_relative(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with('/')
        && name.split('/').all(|p| !p.is_empty() && p != "." && p != ".." && !p.contains(['\\', ':']))
}

fn version_gt(disk: &str, manifest: &str) -> bool {
    let parse = |s: &str| s.split('.').map(str::parse::<u64>).collect::<std::result::Result<Vec<_>, _>>().ok();
    let (Some(a), Some(b)) = (parse(disk.trim()), parse(manifest.trim())) else { return false };
    (0..a.len().max(b.len())).find_map(|i| match a.get(i).copied().unwrap_or(0).cmp(&b.get(i).copied().unwrap_or(0)) {
        std::cmp::Ordering::Equal => None,
        ord => Some(ord.is_gt()),
    }).unwrap_or(false)
}

// Keep all of Saved once the client hotpatches past the manifest version, otherwise only non-pak user files
async fn collect_preserved(root: &Path, keep: &mut HashSet<String>, preserve_saved: bool) {
    let paks = root.join("SilverPalace/Saved/PersistentDownloadDir/Paks");
    let mut stack = vec![root.join("SilverPalace/Saved"), root.join("SDKGamedata")];
    while let Some(dir) = stack.pop() {
        if !preserve_saved && dir == paks { continue; }
        let Ok(mut entries) = tokio::fs::read_dir(&dir).await else { continue; };
        while let Ok(Some(entry)) = entries.next_entry().await {
            let path = entry.path();
            if entry.file_type().await.is_ok_and(|t| t.is_dir()) {
                stack.push(path);
            } else if let Ok(rel) = path.strip_prefix(root) {
                keep.insert(rel.to_string_lossy().replace('\\', "/"));
            }
        }
    }
}

async fn prune_paks(root: &Path, keep: &HashSet<String>, preserve_saved: bool) {
    let prefixes: &[&str] = if preserve_saved {
        &["SilverPalace/Content/Paks"]
    } else {
        &["SilverPalace/Content/Paks", "SilverPalace/Saved/PersistentDownloadDir/Paks"]
    };
    for prefix in prefixes {
        let dir = root.join(prefix);
        if !dir.exists() { continue; }
        let sub = format!("{prefix}/");
        let sub_keep: HashSet<String> = keep.iter().filter_map(|k| k.strip_prefix(&sub).map(str::to_owned)).collect();
        let pruned = prune_unlisted(&dir, &sub_keep).await;
        if pruned > 0 { println!("Removed {pruned} outdated pak file(s) from {prefix}"); }
    }
}

fn parse_manifest(raw: &str) -> Option<(String, Vec<ElementaFile>)> {
    let outer: EncryptedManifest = serde_json::from_str(raw).ok()?;
    let cipher = STANDARD.decode(outer.encrypt_data.trim()).ok()?;
    let plain = Aes192CbcDec::new(&MANIFEST_KEY.into(), &MANIFEST_IV.into())
        .decrypt_padded_vec_mut::<Pkcs7>(&cipher).ok()?;
    let index: ElementaIndex = serde_json::from_slice(&plain).ok()?;
    if index.files.is_empty() { return None; }
    let mut files = Vec::with_capacity(index.files.len());
    for mut f in index.files {
        f.dest = f.dest.replace('\\', "/").trim_start_matches('/').to_string();
        if !safe_relative(&f.dest) || f.url.is_empty() || f.md5.len() != 32 { return None; }
        files.push(f);
    }
    Some((index.version, files))
}

async fn run_elementa<F>(
    mode: Mode,
    manifest: String,
    base_url: String,
    game_path: String,
    is_fast: bool,
    progress: F,
    cancel_token: Option<Arc<AtomicBool>>,
    verified_files: Option<Arc<Mutex<HashSet<String>>>>,
) -> bool
where
    F: Fn(u64, u64, u64, u64, u64, u64, u8) + Send + Sync + 'static,
{
    if manifest.is_empty() || game_path.is_empty() || base_url.is_empty() { return false; }

    let mainp = Path::new(game_path.as_str()).to_path_buf();
    let (own_name, others) = match mode {
        Mode::Download => ("downloading", ["repairing", "patching"]),
        Mode::Patch => ("patching", ["downloading", "repairing"]),
        Mode::Repair => ("repairing", ["downloading", "patching"]),
    };
    let work_dir = mainp.join(own_name);
    for other in others {
        let p = mainp.join(other);
        if p.exists() { let _ = tokio::fs::remove_dir_all(&p).await; }
    }

    let manifest_file = work_dir.join("manifest.json");
    if manifest_file.exists() { let _ = tokio::fs::remove_file(&manifest_file).await; }
    let client = Arc::new(AsyncDownloader::setup_client(true).await);
    let dl_result = AsyncDownloader::new(client.clone(), manifest).await;
    if dl_result.is_err() { eprintln!("Failed to connect for Elementa manifest: {:?}", dl_result.err()); return false; }
    let mut dl = dl_result.unwrap().with_cancel_token(cancel_token.clone());
    if dl.download(manifest_file.clone(), |_, _, _, _| {}).await.is_err() { return false; }

    let mut f = match tokio::fs::File::open(&manifest_file).await {
        Ok(f) => f,
        Err(_) => return false,
    };
    let mut reader = String::new();
    if f.read_to_string(&mut reader).await.is_err() { return false; }
    let Some((version, mut files)) = parse_manifest(&reader) else {
        eprintln!("Failed to parse Elementa manifest");
        return false;
    };
    let preserve_saved = mode != Mode::Download
        && tokio::fs::read_to_string(mainp.join("SilverPalace/Saved/Version/Version.txt"))
            .await
            .ok()
            .is_some_and(|v| version_gt(&v, &version));
    if preserve_saved {
        files.retain(|f| !f.dest.starts_with("SilverPalace/Saved/"));
    }
    files.sort_by(|a, b| b.size.cmp(&a.size));

    let mut keep: HashSet<String> = files.iter().map(|f| f.dest.clone()).collect();

    let target_root = if mode == Mode::Repair {
        mainp.clone()
    } else {
        let staging = work_dir.join("staging");
        if !staging.exists() && tokio::fs::create_dir_all(&staging).await.is_err() { return false; }
        staging
    };

    let total_bytes: u64 = files.iter().map(|f| f.size).sum();
    let download_counter = Arc::new(AtomicU64::new(0));
    let install_counter = Arc::new(AtomicU64::new(0));
    let active_verifications = Arc::new(AtomicU64::new(0));
    let active_downloads = Arc::new(AtomicU64::new(0));
    let net_tracker = Arc::new(SpeedTracker::new());
    let disk_tracker = Arc::new(SpeedTracker::new());
    let progress = Arc::new(progress);
    let failed_chunks: Arc<Mutex<Vec<FailedChunk>>> = Arc::new(Mutex::new(Vec::new()));

    let monitor_handle = tokio::spawn({
        let download_counter = download_counter.clone();
        let install_counter = install_counter.clone();
        let active_verifications = active_verifications.clone();
        let active_downloads = active_downloads.clone();
        let net_tracker = net_tracker.clone();
        let disk_tracker = disk_tracker.clone();
        let progress = progress.clone();
        async move {
            loop {
                tokio::time::sleep(Duration::from_millis(500)).await;
                let on_disk = download_counter.load(Ordering::SeqCst);
                let active_dl = net_tracker.get_total();
                let download_current = on_disk.saturating_add(active_dl).min(total_bytes);
                let install_current = install_counter.load(Ordering::SeqCst);
                let net_speed = net_tracker.update();
                let disk_speed = disk_tracker.update();
                let verifying = active_verifications.load(Ordering::SeqCst);
                let downloading = active_downloads.load(Ordering::SeqCst);
                let phase = if downloading > 0 { 2 } else if verifying > 0 { 4 } else { 0 };
                progress(download_current, total_bytes, install_current, total_bytes, net_speed, disk_speed, phase);
            }
        }
    });

    let workers = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(8).clamp(6, 16);
    let file_sem = Arc::new(tokio::sync::Semaphore::new(workers));
    let base_trimmed = Arc::new(base_url.trim_end_matches('/').to_string());
    let mut handles = Vec::with_capacity(files.len());

    for task in files {
        if cancel_token.as_ref().is_some_and(|t| t.load(Ordering::Relaxed)) {
            break;
        }
        let Ok(permit) = file_sem.clone().acquire_owned().await else { break; };
        if cancel_token.as_ref().is_some_and(|t| t.load(Ordering::Relaxed)) {
            drop(permit);
            break;
        }

        let download_counter = download_counter.clone();
        let install_counter = install_counter.clone();
        let active_verifications = active_verifications.clone();
        let active_downloads = active_downloads.clone();
        let net_tracker = net_tracker.clone();
        let disk_tracker = disk_tracker.clone();
        let base_trimmed = base_trimmed.clone();
        let target_root = target_root.clone();
        let mainp = mainp.clone();
        let client = client.clone();
        let cancel_token = cancel_token.clone();
        let verified_files = verified_files.clone();
        let failed_chunks = failed_chunks.clone();

        handles.push(tokio::spawn(async move {
            let _permit = permit;
            let dest_path = target_root.join(&task.dest);
            let expected = format!("md5:{}", task.md5.to_ascii_lowercase());

            if mode == Mode::Patch {
                let installed = mainp.join(&task.dest);
                active_verifications.fetch_add(1, Ordering::SeqCst);
                let unchanged = installed.exists()
                    && installed.metadata().map(|m| m.len() == task.size).unwrap_or(false)
                    && validate_checksum(&installed, expected.clone()).await;
                active_verifications.fetch_sub(1, Ordering::SeqCst);
                if unchanged {
                    download_counter.fetch_add(task.size, Ordering::SeqCst);
                    install_counter.fetch_add(task.size, Ordering::SeqCst);
                    return;
                }
            }

            // Skip verified_files on patch, entries can be from the previous version
            let already_verified = mode != Mode::Patch
                && verified_files.as_ref().is_some_and(|vf| vf.lock().unwrap().contains(&task.dest));

            let existing_size = if mode != Mode::Repair && dest_path.exists() {
                dest_path.metadata().map(|m| m.len()).unwrap_or(0)
            } else { 0 };
            let resume_bytes = if existing_size > 0 && existing_size < task.size { existing_size } else { 0 };
            if resume_bytes > 0 { download_counter.fetch_add(resume_bytes, Ordering::SeqCst); }

            active_verifications.fetch_add(1, Ordering::SeqCst);
            let valid = if already_verified {
                true
            } else if mode == Mode::Repair && is_fast {
                dest_path.metadata().map(|m| m.len() == task.size).unwrap_or(false)
            } else {
                dest_path.exists() && validate_checksum(&dest_path, expected.clone()).await
            };
            active_verifications.fetch_sub(1, Ordering::SeqCst);

            if dest_path.exists() && valid {
                if !already_verified && mode != Mode::Patch {
                    if let Some(vf) = &verified_files { vf.lock().unwrap().insert(task.dest.clone()); }
                }
                let rem = task.size.saturating_sub(resume_bytes);
                if rem > 0 { download_counter.fetch_add(rem, Ordering::SeqCst); }
                install_counter.fetch_add(task.size, Ordering::SeqCst);
                return;
            }

            if dest_path.exists() && (mode == Mode::Repair || existing_size >= task.size) {
                let _ = tokio::fs::remove_file(&dest_path).await;
            }
            if let Some(parent) = dest_path.parent() {
                if !parent.exists() { let _ = tokio::fs::create_dir_all(parent).await; }
            }

            let rel_url = task.url.trim_start_matches('/');
            let url = format!("{base_trimmed}/{rel_url}");
            active_downloads.fetch_add(1, Ordering::SeqCst);
            let mut success = false;
            let mut last_error = String::new();
            let mut cancelled = false;

            for attempt in 0..3 {
                if cancel_token.as_ref().is_some_and(|t| t.load(Ordering::Relaxed)) {
                    cancelled = true;
                    break;
                }
                let dl_result = AsyncDownloader::new(client.clone(), url.clone()).await;
                if let Err(e) = dl_result { last_error = e.to_string(); continue; }
                let mut dl = dl_result.unwrap().with_cancel_token(cancel_token.clone());
                let net_t = net_tracker.clone();
                let disk_t = disk_tracker.clone();
                let mut last_written = dest_path.metadata().map(|m| m.len()).unwrap_or(0);
                let dlf = dl.download(dest_path.clone(), move |current, _total, _ns, _ds| {
                    let diff = current.saturating_sub(last_written);
                    if diff > 0 { net_t.add_bytes(diff); disk_t.add_bytes(diff); }
                    last_written = current;
                }).await;
                if let Err(e) = &dlf {
                    last_error = e.to_string();
                    if cancel_token.as_ref().is_some_and(|t| t.load(Ordering::Relaxed)) {
                        cancelled = true;
                        break;
                    }
                    continue;
                }
                let ok = if mode == Mode::Repair && is_fast {
                    dest_path.metadata().map(|m| m.len() == task.size).unwrap_or(false)
                } else {
                    validate_checksum(&dest_path, expected.clone()).await
                };
                if ok {
                    if !already_verified && mode != Mode::Patch {
                        if let Some(vf) = &verified_files { vf.lock().unwrap().insert(task.dest.clone()); }
                    }
                    install_counter.fetch_add(task.size, Ordering::SeqCst);
                    success = true;
                    break;
                } else {
                    let _ = tokio::fs::remove_file(&dest_path).await;
                    last_error = format!("Checksum mismatch on attempt {}", attempt + 1);
                }
            }
            active_downloads.fetch_sub(1, Ordering::SeqCst);

            if !success && !cancelled {
                eprintln!("Failed to download file {} after 3 retries: {}", task.dest, last_error);
                failed_chunks.lock().unwrap().push(FailedChunk { file_name: task.dest.clone(), chunk_name: task.dest.clone(), error: last_error });
            }
        }));
    }

    if mode == Mode::Repair && cancel_token.as_ref().is_some_and(|t| t.load(Ordering::Relaxed)) {
        for h in &handles { h.abort(); }
    }
    for handle in handles { let _ = handle.await; }

    monitor_handle.abort();
    if cancel_token.as_ref().is_some_and(|t| t.load(Ordering::Relaxed)) {
        return false;
    }

    let failures = failed_chunks.lock().unwrap();
    if !failures.is_empty() {
        eprintln!("\n=== Elementa operation completed with {} failed file(s) ===", failures.len());
        for fc in failures.iter() { eprintln!("  - File: {}, Error: {}", fc.file_name, fc.error); }
        return false;
    }
    drop(failures);

    if mode == Mode::Repair {
        progress(total_bytes, total_bytes, total_bytes, total_bytes, 0, 0, 0);
        if work_dir.exists() { let _ = tokio::fs::remove_dir_all(&work_dir).await; }
        collect_preserved(&mainp, &mut keep, preserve_saved).await;
        let pruned = prune_unlisted(&mainp, &keep).await;
        if pruned > 0 { println!("Removed {pruned} outdated file(s) not listed in the manifest"); }
    } else {
        progress(total_bytes, total_bytes, total_bytes, total_bytes, 0, 0, 5);
        if move_all(&target_root, &mainp).await.is_err() { return false; }
        if work_dir.exists() { let _ = tokio::fs::remove_dir_all(&work_dir).await; }
        if mode == Mode::Patch {
            prune_paks(&mainp, &keep, preserve_saved).await;
        }
    }
    true
}

impl Elementa for Game {
    async fn download<F>(manifest: String, base_url: String, game_path: String, progress: F, cancel_token: Option<Arc<AtomicBool>>, verified_files: Option<Arc<Mutex<HashSet<String>>>>) -> bool where F: Fn(u64, u64, u64, u64, u64, u64, u8) + Send + Sync + 'static {
        run_elementa(Mode::Download, manifest, base_url, game_path, false, progress, cancel_token, verified_files).await
    }

    async fn patch<F>(manifest: String, base_url: String, game_path: String, _preloaded: bool, progress: F, cancel_token: Option<Arc<AtomicBool>>, verified_files: Option<Arc<Mutex<HashSet<String>>>>) -> bool where F: Fn(u64, u64, u64, u64, u64, u64, u8) + Send + Sync + 'static {
        run_elementa(Mode::Patch, manifest, base_url, game_path, false, progress, cancel_token, verified_files).await
    }

    async fn repair_game<F>(manifest: String, base_url: String, game_path: String, is_fast: bool, progress: F, cancel_token: Option<Arc<AtomicBool>>, verified_files: Option<Arc<Mutex<HashSet<String>>>>) -> bool where F: Fn(u64, u64, u64, u64, u64, u64, u8) + Send + Sync + 'static {
        run_elementa(Mode::Repair, manifest, base_url, game_path, is_fast, progress, cancel_token, verified_files).await
    }

    async fn preload<F>(_manifest: String, _base_url: String, _game_path: String, _progress: F, _cancel_token: Option<Arc<AtomicBool>>, _verified_files: Option<Arc<Mutex<HashSet<String>>>>) -> bool where F: Fn(u64, u64, u64, u64, u64, u64, u8) + Send + Sync + 'static {
        false
    }
}
