use crate::utils::checksum::Checksum;
use crate::utils::downloader::{AsyncDownloader, fetch_bytes};
use crate::utils::error::Result;
use crate::utils::{extract_archive, strip_volume, url_file_name};
use reqwest::header::{ACCEPT, HeaderMap, HeaderValue};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

const STEAMRT_REPO: &str = "https://repo.steampowered.com";
const MAX_ATTEMPTS: u8 = 3;

pub async fn download_steamrt(path: PathBuf, dest: PathBuf, edition: String, branch: String, progress: impl FnMut(u64, u64, u64, u64) + Send + Sync + 'static, extract_progress: impl Fn(u64, u64) + Send + Sync + 'static) -> Result<()> {
    if !tokio::fs::try_exists(&path).await.unwrap_or(false) || edition.is_empty() || branch.is_empty() {
        return Err("steamrt path is missing or edition/branch is empty".into());
    }
    if steamrt_up_to_date(&dest, &branch).await.unwrap_or(false) {
        return Ok(());
    }

    let code = match edition.as_str() {
        "steamrt3" => "sniper",
        "steamrt4" => "4",
        _ => return Err(format!("unknown steamrt edition {edition:?}").into()),
    };
    let archive = if cfg!(target_arch = "aarch64") {
        format!("SteamLinuxRuntime_{code}-arm64.tar.xz")
    } else if cfg!(target_arch = "x86_64") {
        format!("SteamLinuxRuntime_{code}.tar.xz")
    } else {
        return Err("steamrt is only available for x86_64 and aarch64".into());
    };

    let client = AsyncDownloader::setup_client(true, HeaderMap::from_iter([(ACCEPT, HeaderValue::from_static("text/plain"))])).await;
    let sums = String::from_utf8_lossy(&fetch_bytes(&client, &format!("{STEAMRT_REPO}/{edition}/images/{branch}/SHA256SUMS"), None).await?).into_owned();
    let hash = sums.lines().filter_map(|line| line.trim().split_once('*')).map(|(hash, file)| (hash.trim(), file.trim())).find(|(hash, file)| hash.len() == 64 && hash.chars().all(|c| c.is_ascii_hexdigit()) && *file == archive).ok_or_else(|| format!("{edition}/{branch} has no {archive}"))?.0;
    let checksum = Checksum::parse(hash)?;

    let (file, url) = (path.join(&archive), format!("{STEAMRT_REPO}/{edition}/images/{branch}/{archive}"));
    let (client, progress) = (Arc::new(AsyncDownloader::setup_client(true, HeaderMap::new()).await), Arc::new(Mutex::new(progress)));
    for attempt in 1..=MAX_ATTEMPTS {
        let shared = progress.clone();
        let downloaded = match AsyncDownloader::new(client.clone(), &url, None).await {
            Ok(mut downloader) => downloader.download(&file, move |a, b, c, d| (shared.lock().unwrap_or_else(|p| p.into_inner()))(a, b, c, d)).await,
            Err(error) => Err(error),
        };
        let error = match downloaded {
            Ok(()) if checksum.verify_file(&file).await.unwrap_or(false) => break,
            Ok(()) => "checksum mismatch".to_owned(),
            Err(error) => error.to_string(),
        };
        let _ = tokio::fs::remove_file(&file).await;
        if attempt == MAX_ATTEMPTS {
            return Err(format!("failed to download {url} after {MAX_ATTEMPTS} attempts: {error}").into());
        }
    }
    extract_archive(file, dest, true, None, None, extract_progress).await
}

pub async fn download_runner(url: String, dest: String, checksum: String, extract: bool, progress: impl FnMut(u64, u64, u64, u64) + Send + Sync + 'static, extract_progress: impl Fn(u64, u64) + Send + Sync + 'static) -> Result<()> {
    let dest = PathBuf::from(dest);
    tokio::fs::create_dir_all(&dest).await?;
    let checksum = Checksum::parse(&checksum)?;

    let file = url_file_name(&url);
    let ext = ["tar.gz", "tar.xz"].into_iter().find(|ext| file.ends_with(ext)).or_else(|| strip_volume(file).rsplit_once('.').map(|(_, ext)| ext)).ok_or_else(|| format!("no file extension in {url:?}"))?;
    let archive = dest.join(format!("runner.{ext}"));

    let (client, progress) = (Arc::new(AsyncDownloader::setup_client(true, HeaderMap::new()).await), Arc::new(Mutex::new(progress)));
    for attempt in 1..=MAX_ATTEMPTS {
        let shared = progress.clone();
        let downloaded = match AsyncDownloader::new(client.clone(), &url, None).await {
            Ok(mut downloader) => downloader.download(&archive, move |a, b, c, d| (shared.lock().unwrap_or_else(|p| p.into_inner()))(a, b, c, d)).await,
            Err(error) => Err(error),
        };
        let error = match downloaded {
            Ok(()) if checksum.verify_file(&archive).await.unwrap_or(false) => break,
            Ok(()) => "checksum mismatch".to_owned(),
            Err(error) => error.to_string(),
        };
        let _ = tokio::fs::remove_file(&archive).await;
        if attempt == MAX_ATTEMPTS {
            return Err(format!("failed to download {url} after {MAX_ATTEMPTS} attempts: {error}").into());
        }
    }
    if extract {
        extract_archive(archive, dest, true, None, None, extract_progress).await?;
    }
    Ok(())
}

pub async fn steamrt_up_to_date(base_path: &Path, remote_version: &str) -> Result<bool> {
    fn parse_version(version: &str) -> Option<(u64, u64, u64, u64)> {
        let mut parts = version.trim().splitn(4, '.');
        Some((parts.next()?.parse().ok()?, parts.next()?.parse().ok()?, parts.next()?.parse().ok()?, parts.next()?.parse().ok()?))
    }

    let content = tokio::fs::read_to_string(base_path.join("VERSIONS.txt")).await?;
    let local = content.lines().map(str::trim).filter(|line| line.starts_with("depot")).find_map(|line| line.split_once('\t').and_then(|(_, rest)| rest.split('\t').next()).map(str::trim).filter(|version| !version.is_empty())).ok_or("no depot version in VERSIONS.txt")?;
    let local = parse_version(local).ok_or_else(|| format!("invalid local steamrt version {local:?}"))?;
    let remote = parse_version(remote_version).ok_or_else(|| format!("invalid remote steamrt version {remote_version:?}"))?;
    Ok(local >= remote)
}

pub async fn get_steamrt_version(edition: String, branch: String) -> Result<String> {
    if edition.is_empty() || branch.is_empty() {
        return Err("steamrt edition or branch is empty".into());
    }
    let client = AsyncDownloader::setup_client(true, HeaderMap::new()).await;
    Ok(String::from_utf8_lossy(&fetch_bytes(&client, &format!("{STEAMRT_REPO}/{edition}/images/{branch}.txt"), None).await?).into_owned())
}
