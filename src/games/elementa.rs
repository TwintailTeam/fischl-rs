use crate::engine::{FetchSpec, JobContext};
use crate::games::{GameModule, zipped};
use crate::utils::checksum::Checksum;
use crate::utils::downloader::fetch_bytes;
use crate::utils::error::Result;
use crate::utils::{join_url, safe_relative_path};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use ttarchive::crypto::sevenz_aes::cbc_decrypt_pkcs7;

#[derive(Deserialize)]
struct Envelope {
    #[serde(rename = "encryptData")]
    encrypt_data: Option<String>,
}

#[derive(Deserialize)]
struct FileList {
    files: Vec<ListedFile>,
}

#[derive(Deserialize)]
struct ListedFile {
    file_path: String,
    size: u64,
    full_md5: Option<String>,
    url: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Elementa {
    pub archives: Vec<(String, String, u64)>,
    pub cdn_root: String,
    pub files_manifest: (String, String),
}

impl Elementa {
    async fn manifest<T: DeserializeOwned>(&self, ctx: &JobContext, (url, md5): &(String, String)) -> Result<T> {
        if self.cdn_root.is_empty() || url.is_empty() {
            return Err("elementa cdn_root or manifest url is empty".into());
        }
        let raw = fetch_bytes(&ctx.client, url, Some(&ctx.options.cancel_token)).await?;
        if !md5.trim().is_empty() && Checksum::parse(md5)? != Checksum::Md5(ttarchive::crypto::md5::digest(&raw)) {
            return Err(format!("manifest {url} failed md5 verification").into());
        }
        let Some(encoded) = serde_json::from_slice::<Envelope>(&raw)?.encrypt_data.filter(|data| !data.is_empty()) else { return Ok(serde_json::from_slice(&raw)?) };
        let (mut cipher, mut acc, mut bits) = (Vec::with_capacity(encoded.len() / 4 * 3), 0u32, 0u32);
        for byte in encoded.bytes().filter(|byte| !byte.is_ascii_whitespace()).take_while(|&byte| byte != b'=') {
            let value = match byte {
                b'A'..=b'Z' => byte - b'A',
                b'a'..=b'z' => byte - b'a' + 26,
                b'0'..=b'9' => byte - b'0' + 52,
                b'+' => 62,
                b'/' => 63,
                _ => return Err(format!("manifest {url} has invalid base64 byte {byte:#04x}").into()),
            };
            acc = (acc << 6) | u32::from(value);
            bits += 6;
            if bits >= 8 {
                bits -= 8;
                cipher.push((acc >> bits) as u8);
            }
        }
        Ok(serde_json::from_slice(&cbc_decrypt_pkcs7(&cipher, b"vs0U9Jo1Iz3TpEfnTORHm7Eh", *b"1aORFg5tC2AT5MBM").map_err(|error| format!("manifest {url}: {error}"))?)?)
    }
}

impl GameModule for Elementa {
    const HTTP1_ONLY: bool = true;

    const HEADERS: &'static [(&'static str, &'static str)] = &[("user-agent", "Mozilla/5.0"), ("sdk-appid", "silver"), ("sdk-platform", "windows_oversea_release"), ("sdk-channelname", ""), ("sdk-udid", "00000000000000000000000000000000"), ("sdk-gameversion", "1.0.0")];

    async fn download(&self, ctx: &JobContext) -> Result<()> { zipped::Zipped { archives: self.archives.clone(), password: None }.download(ctx).await }

    async fn repair(&self, ctx: &JobContext) -> Result<()> {
        ctx.prepare_dirs().await?;
        let list: FileList = self.manifest(ctx, &self.files_manifest).await?;
        if list.files.is_empty() {
            return Err("elementa file list is empty".into());
        }
        let mut specs = Vec::with_capacity(list.files.len());
        for file in list.files {
            let key = safe_relative_path(&file.file_path)?;
            let checksum = file.full_md5.as_deref().filter(|md5| !md5.trim().is_empty()).map(Checksum::parse).transpose()?;
            specs.push(FetchSpec { url: join_url(&self.cdn_root, &file.url), dest: ctx.options.game_path.join(&key), key, size: Some(file.size), checksum, install_credit: file.size, ranges: Vec::new() });
        }
        let keep = specs.iter().map(|spec| spec.key.clone()).chain(["SilverPalace/Saved/".to_owned()]).collect();
        if let Some(only) = &ctx.options.only_files {
            specs.retain(|spec| only.contains(&spec.key));
        }
        let total = specs.iter().map(|spec| spec.install_credit).sum();
        ctx.progress.set_totals(total, total);
        ctx.fetch_all(specs).await?;
        ctx.finish_repair(keep).await
    }
}
