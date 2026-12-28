use crate::engine::{FetchSpec, JobContext};
use crate::games::GameModule;
use crate::games::kuro::pending;
use crate::utils::checksum::Checksum;
use crate::utils::downloader::fetch_bytes;
use crate::utils::error::Result;
use crate::utils::{join_url, prune_unlisted, safe_relative_path};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use serde::Deserialize;
use std::collections::HashSet;
use std::path::Path;
use ttarchive::crypto::sevenz_aes::cbc_decrypt_pkcs7;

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
    files: Vec<ElementaResource>,
}

#[derive(Deserialize)]
struct ElementaResource {
    #[serde(rename = "file_path")]
    path: String,
    url: String,
    size: u64,
    #[serde(rename = "full_md5")]
    md5: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Elementa {
    pub manifest_url: String,
    pub base_url: String,
}

fn version_gt(disk: &str, manifest: &str) -> bool {
    let parse = |s: &str| s.split('.').map(str::parse::<u64>).collect::<std::result::Result<Vec<_>, _>>().ok();
    let (Some(a), Some(b)) = (parse(disk.trim()), parse(manifest.trim())) else { return false };
    (0..a.len().max(b.len())).find_map(|i| match a.get(i).copied().unwrap_or(0).cmp(&b.get(i).copied().unwrap_or(0)) {
        std::cmp::Ordering::Equal => None,
        ord => Some(ord.is_gt()),
    }).unwrap_or(false)
}

async fn collect_preserved(root: &Path, keep: &mut HashSet<String>, preserve_saved: bool) {
    let paks = root.join("SilverPalace/Saved/PersistentDownloadDir/Paks");
    let mut stack = vec![root.join("SilverPalace/Saved"), root.join("SDKGamedata")];
    while let Some(dir) = stack.pop() {
        if !preserve_saved && dir == paks {
            continue;
        }
        let Ok(mut entries) = tokio::fs::read_dir(&dir).await else { continue };
        while let Ok(Some(entry)) = entries.next_entry().await {
            let path = entry.path();
            if entry.file_type().await.is_ok_and(|t| t.is_dir()) {
                stack.push(path);
            } else if let Ok(rel) = path.strip_prefix(root) {
                keep.insert(rel.components().map(|c| c.as_os_str().to_string_lossy()).collect::<Vec<_>>().join("/"));
            }
        }
    }
}

async fn prune_paks(root: &Path, keep: &HashSet<String>, preserve_saved: bool) -> Result<()> {
    let prefixes: &[&str] = if preserve_saved {
        &["SilverPalace/Content/Paks"]
    } else {
        &["SilverPalace/Content/Paks", "SilverPalace/Saved/PersistentDownloadDir/Paks"]
    };
    for prefix in prefixes {
        let dir = root.join(prefix);
        if !tokio::fs::try_exists(&dir).await.unwrap_or(false) {
            continue;
        }
        let sub = format!("{prefix}/");
        let sub_keep: HashSet<String> = keep.iter().filter_map(|k| k.strip_prefix(&sub).map(str::to_owned)).collect();
        prune_unlisted(&dir, &sub_keep).await?;
    }
    Ok(())
}

impl Elementa {
    async fn specs(&self, ctx: &JobContext, root: &Path, check_newer: bool) -> Result<(Vec<FetchSpec>, HashSet<String>, bool)> {
        if self.manifest_url.is_empty() || self.base_url.is_empty() {
            return Err("elementa manifest_url or base_url is empty".into());
        }
        let raw = fetch_bytes(&ctx.client, &self.manifest_url, Some(&ctx.options.cancel_token)).await?;
        let outer: EncryptedManifest = serde_json::from_slice(&raw)?;
        let cipher = STANDARD.decode(outer.encrypt_data.trim()).map_err(|e| format!("elementa manifest encoding: {e}"))?;
        let plain = cbc_decrypt_pkcs7(&cipher, &MANIFEST_KEY, MANIFEST_IV).map_err(|e| format!("elementa manifest: {e}"))?;
        let index: ElementaIndex = serde_json::from_slice(&plain)?;
        let preserve_saved = check_newer
            && tokio::fs::read_to_string(ctx.options.game_path.join("SilverPalace/Saved/Version/Version.txt"))
                .await
                .ok()
                .is_some_and(|v| version_gt(&v, &index.version));

        let mut specs = Vec::with_capacity(index.files.len());
        let mut keep = HashSet::with_capacity(index.files.len());
        for resource in index.files {
            let key = safe_relative_path(&resource.path)?;
            if preserve_saved && key.starts_with("SilverPalace/Saved/") {
                continue;
            }
            keep.insert(key.clone());
            if ctx.options.only_files.as_ref().is_some_and(|only| !only.contains(&key)) {
                continue;
            }
            let checksum = Checksum::parse(&format!("md5:{}", resource.md5.trim()))?;
            let url = join_url(&self.base_url, &resource.url);
            specs.push(FetchSpec { url, dest: root.join(&key), key, size: Some(resource.size), checksum: Some(checksum), install_credit: resource.size, ranges: Vec::new() });
        }
        let total = specs.iter().filter_map(|s| s.size).sum();
        ctx.progress.set_totals(total, total);
        Ok((specs, keep, preserve_saved))
    }
}

impl GameModule for Elementa {
    const HTTP1_ONLY: bool = true;

    async fn download(&self, ctx: &JobContext) -> Result<()> {
        ctx.prepare_dirs().await?;
        let staging = ctx.staging();
        let (specs, _, _) = self.specs(ctx, &staging, false).await?;
        tokio::fs::create_dir_all(&staging).await?;
        ctx.fetch_all(specs).await?;
        ctx.move_staging().await?;
        ctx.cleanup_dirs().await
    }

    async fn patch(&self, ctx: &JobContext) -> Result<()> {
        ctx.prepare_dirs().await?;
        let staging = ctx.staging();
        let (specs, keep, preserve_saved) = self.specs(ctx, &staging, true).await?;
        let specs = pending(ctx, specs).await;
        ctx.check_cancelled()?;
        if !specs.is_empty() {
            tokio::fs::create_dir_all(&staging).await?;
            ctx.fetch_all(specs).await?;
            ctx.move_staging().await?;
        }
        if ctx.options.only_files.is_none() {
            prune_paks(&ctx.options.game_path, &keep, preserve_saved).await?;
        }
        ctx.cleanup_dirs().await
    }

    async fn repair(&self, ctx: &JobContext) -> Result<()> {
        ctx.prepare_dirs().await?;
        let (specs, mut keep, preserve_saved) = self.specs(ctx, &ctx.options.game_path, true).await?;
        collect_preserved(&ctx.options.game_path, &mut keep, preserve_saved).await;
        ctx.fetch_all(specs).await?;
        ctx.finish_repair(keep).await
    }
}
