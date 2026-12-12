use crate::utils::downloader::{AsyncDownloader, fetch_bytes};
use crate::utils::error::{FischlError, Result};
use crate::utils::extract_archive;
use crate::utils::files::FileManager;
use reqwest::header::HeaderMap;
use serde::{Deserialize, Serialize};
use std::path::Path;
use std::sync::Arc;

const TTL_MANIFEST_BASE: &str = "https://dl-public.twintaillauncher.app/launcher_app/manifests";

#[derive(Debug, Deserialize, Serialize, Clone, PartialEq, Eq, Hash)]
pub(crate) struct TTLManifest {
    pub(crate) retcode: i32,
    pub(crate) message: String,
    pub(crate) data: Option<ManifestFile>,
}

#[derive(Debug, Deserialize, Serialize, Clone, PartialEq, Eq, Hash)]
pub(crate) struct ManifestFile {
    pub(crate) packages: Vec<ManifestPackage>,
}

#[derive(Debug, Deserialize, Serialize, Clone, PartialEq, Eq, Hash)]
pub(crate) struct ManifestPackage {
    pub(crate) git_url: String,
    pub(crate) version: String,
    pub(crate) zip_sha256: String,
    pub(crate) size: u64,
    pub(crate) package_name: String,
    pub(crate) raw_url: String,
    pub(crate) default_download_mode: String,
    pub(crate) file_list: Vec<String>,
}

pub async fn download_extra_package(package_id: &str, package_type: &str, extract_mode: bool, move_subdirs: bool, append_package_to_dest: bool, dest: &Path, progress: impl Fn(u64, u64) + Send + Sync + 'static) -> Result<()> {
    if !tokio::fs::try_exists(dest).await.unwrap_or(false) {
        return Err(format!("destination {} does not exist", dest.display()).into());
    }
    if package_id.is_empty() {
        return Err("package name is empty".into());
    }
    let client = Arc::new(AsyncDownloader::setup_client(false, HeaderMap::new()).await);
    let manifest: TTLManifest = serde_json::from_slice(&fetch_bytes(&client, &format!("{TTL_MANIFEST_BASE}/{package_id}.json"), None).await?)?;
    if manifest.retcode != 0 {
        return Err(format!("manifest for {package_id} returned retcode {}: {}", manifest.retcode, manifest.message).into());
    }
    let data = manifest.data.ok_or_else(|| format!("manifest for {package_id} has no data"))?;
    let pkg = data.packages.iter().find(|e| e.package_name.to_ascii_lowercase().contains(package_type)).ok_or_else(|| format!("no {package_type} package in manifest for {package_id}"))?;
    match pkg.default_download_mode.as_str() {
        "DOWNLOAD_MODE_FILE" => {
            let archive = dest.join(&pkg.package_name);
            AsyncDownloader::new(client, &pkg.git_url, None).await?.download(&archive, move |current, total, _, _| progress(current, total)).await?;
            let name = if package_id == "keqingunlock" { package_id } else { package_type };
            tokio::fs::write(dest.join("VERSION.txt"), format!("{}={}", name.to_ascii_uppercase(), pkg.version)).await?;
            if extract_mode {
                extract_archive(archive, dest.to_path_buf(), move_subdirs, None, None, |_, _| {}).await?;
            }
            Ok(())
        }
        "DOWNLOAD_MODE_RAW" => {
            if pkg.file_list.is_empty() {
                return Err(format!("package {} has an empty file list", pkg.package_name).into());
            }
            let progress = Arc::new(progress);
            let root = if append_package_to_dest { dest.join(package_type) } else { dest.to_path_buf() };
            tokio::fs::create_dir_all(&root).await?;
            let manager = FileManager::new(&root, &[] as &[&str], true, false, true)?;
            if let Some(denied) = pkg.file_list.iter().find(|file| !manager.is_allowed(file)) {
                return Err(FischlError::NotPermitted(denied.into()));
            }
            for file in &pkg.file_list {
                if file.ends_with('/') {
                    manager.create_dir(file).await?;
                    continue;
                }
                if let Some((parent, _)) = file.rsplit_once('/') {
                    manager.create_dir(parent).await?;
                }
                let target = root.join(file);
                let url = format!("{}/{file}", pkg.raw_url.trim_end_matches('/'));
                let progress = progress.clone();
                AsyncDownloader::new(client.clone(), url, None).await?.download(&target, move |current, total, _, _| progress(current, total)).await?;
            }
            Ok(())
        }
        other => Err(format!("unknown download mode {other:?} for {}", pkg.package_name).into()),
    }
}
