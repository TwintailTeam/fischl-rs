use crate::engine::{FetchSpec, JobContext};
use crate::games::GameModule;
use crate::utils::checksum::Checksum;
use crate::utils::downloader::fetch_bytes;
use crate::utils::error::Result;
use crate::utils::{encode_path, join_url, safe_relative_path};
use serde::Deserialize;
use std::collections::HashSet;
use std::path::Path;

#[derive(Deserialize)]
struct YostarIndex {
    file: Vec<YostarResource>,
}

#[derive(Deserialize)]
struct YostarResource {
    path: String,
    hash: String,
    size: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Yostar {
    pub manifest_url: String,
    pub base_url: String,
}

impl Yostar {
    async fn specs(&self, ctx: &JobContext, root: &Path) -> Result<(HashSet<String>, Vec<FetchSpec>)> {
        if self.manifest_url.is_empty() || self.base_url.is_empty() {
            return Err("yostar manifest_url or base_url is empty".into());
        }
        let index: YostarIndex = serde_json::from_slice(&fetch_bytes(&ctx.client, &self.manifest_url, Some(&ctx.options.cancel_token)).await?)?;
        let mut specs = Vec::with_capacity(index.file.len());
        for resource in index.file {
            let key = safe_relative_path(&resource.path)?;
            let crc = resource.hash.trim().parse().map_err(|_| format!("invalid crc64 {:?}", resource.hash))?;
            let size = resource.size.trim().parse().ok();
            specs.push(FetchSpec { url: join_url(&self.base_url, &encode_path(&key)), dest: root.join(&key), key, size, checksum: Some(Checksum::Crc64(crc)), install_credit: size.unwrap_or(0), ranges: Vec::new() });
        }
        let keep = specs.iter().map(|spec| spec.key.clone()).collect();
        if let Some(only) = &ctx.options.only_files {
            specs.retain(|spec| only.contains(&spec.key));
        }
        let total = specs.iter().filter_map(|spec| spec.size).sum();
        ctx.progress.set_totals(total, total);
        Ok((keep, specs))
    }
}

impl GameModule for Yostar {
    async fn download(&self, ctx: &JobContext) -> Result<()> {
        ctx.prepare_dirs().await?;
        let staging = ctx.staging();
        let (_, specs) = self.specs(ctx, &staging).await?;
        tokio::fs::create_dir_all(&staging).await?;
        ctx.fetch_all(specs).await?;
        ctx.move_staging().await?;
        ctx.cleanup_dirs().await
    }

    async fn repair(&self, ctx: &JobContext) -> Result<()> {
        ctx.prepare_dirs().await?;
        let (keep, specs) = self.specs(ctx, &ctx.options.game_path).await?;
        ctx.fetch_all(specs).await?;
        ctx.finish_repair(keep).await
    }
}
