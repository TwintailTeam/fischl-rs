use crate::engine::{CancelPolicy, FetchSpec, JobContext, Parallelism, ParallelismOptions, Phase, VerifyMode};
use crate::games::{GameModule, Operation};
use crate::utils::checksum::Checksum;
use crate::utils::downloader::fetch_bytes;
use crate::utils::error::{FischlError, Result};
use crate::utils::rail_proto::{EncryptInfo, Manifest, Repository};
use crate::utils::{join_url, safe_relative_path, tea_decrypt};
use prost::Message;
use std::collections::{HashMap, HashSet};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use ttarchive::crypto::sevenz_aes::cbc_decrypt_pkcs7;
use ttarchive::utils::xxhash::XxHash64;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Rail {
    pub manifest_url: String,
    pub cdn_root: String,
    pub manifest_key: String,
}

#[derive(Clone)]
struct Piece {
    blob: String,
    offset: u64,
    start: u64,
    compressed: u64,
    size: u64,
    method: u32,
    hash: Option<u64>,
}

struct Entry {
    name: String,
    size: u64,
    md5: Option<Checksum>,
    dir: bool,
    pieces: Vec<Piece>,
}

struct Blob {
    url: String,
    size: u64,
    md5: Option<Checksum>,
    parts: Vec<(u64, u64)>,
}

async fn assemble(ctx: &JobContext, root: &Path, mut files: Vec<Entry>, mut blobs: HashMap<String, Blob>) -> Result<()> {
    if let Some(only) = &ctx.options.only_files {
        files.retain(|file| only.contains(&file.name));
    }
    ctx.progress.set_totals(0, files.iter().map(|file| file.size).sum());
    let pending: Arc<Mutex<Vec<Entry>>> = Arc::default();
    let job = (ctx.clone(), root.to_path_buf(), pending.clone());
    ctx.pool(ctx.parallelism.files)
        .run(files, move |file| {
            let (ctx, root, pending) = job.clone();
            async move {
                let target = root.join(&file.name);
                let fast = ctx.operation == Operation::Repair && ctx.options.verify_mode == VerifyMode::SizeOnly;
                let present = !file.dir && {
                    let _verifying = ctx.progress.enter(Phase::Verifying);
                    let verified = ctx.verified.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).contains(&file.name);
                    tokio::fs::metadata(&target).await.is_ok_and(|metadata| metadata.is_file() && metadata.len() == file.size)
                        && match file.md5.filter(|_| !verified && !fast) {
                            Some(md5) => match ctx.verify(md5, &target).await {
                                Ok(valid) => valid,
                                Err(_) => return,
                            },
                            None => true,
                        }
                };
                if present {
                    ctx.progress.credit_install(file.size);
                    ctx.verified.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).insert(file.name);
                    return;
                }
                match file.pieces.iter().find(|piece| piece.method > 3) {
                    Some(piece) => ctx.fail(&file.name, &piece.blob, format!("unsupported compress method {}", piece.method)),
                    None => pending.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).push(file),
                }
            }
        })
        .await;
    ctx.check_cancelled()?;
    let files = std::mem::take(&mut *pending.lock().unwrap_or_else(|poisoned| poisoned.into_inner()));

    let blobs: HashMap<String, Blob> = files.iter().flat_map(|file| &file.pieces).filter_map(|piece| blobs.remove_entry(&piece.blob)).collect();
    ctx.progress.add_to_totals(blobs.values().map(|blob| blob.size).sum(), 0);
    let failed: Arc<Mutex<HashMap<String, String>>> = Arc::default();
    let job = (ctx.clone(), failed.clone());
    ctx.pool(ctx.parallelism.chunks)
        .run(blobs, move |(name, blob)| {
            let (ctx, failed) = job.clone();
            async move {
                let dest = ctx.chunks().join(&name);
                let mut error = String::new();
                for _ in 0..=ctx.options.retries {
                    let spec = FetchSpec { url: blob.url.clone(), dest: dest.clone(), key: name.clone(), size: Some(blob.size), checksum: blob.md5, install_credit: 0, ranges: Vec::new() };
                    if let Err(fetched) = ctx.fetch(spec, false).await {
                        error = fetched.to_string();
                        break;
                    }
                    let valid = {
                        let _verifying = ctx.progress.enter(Phase::Verifying);
                        let (path, size, parts) = (dest.clone(), blob.size, blob.parts.clone());
                        let intact = tokio::task::spawn_blocking(move || -> std::io::Result<bool> {
                            let mut file = std::fs::File::open(&path)?;
                            let mut buffer = Vec::new();
                            Ok(file.metadata()?.len() == size
                                && parts.into_iter().all(|(length, hash)| {
                                    buffer.resize(length as usize, 0);
                                    file.read_exact(&mut buffer).is_ok() && XxHash64::hash(&buffer) == hash
                                }))
                        });
                        matches!(intact.await, Ok(Ok(true)))
                    };
                    if valid {
                        return;
                    }
                    error = "bundle chunk xxh64 mismatch".to_owned();
                    let _ = tokio::fs::remove_file(&dest).await;
                    ctx.progress.uncredit_download(blob.size);
                }
                failed.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).insert(name, error);
            }
        })
        .await;
    let staged = Arc::new(std::mem::take(&mut *failed.lock().unwrap_or_else(|poisoned| poisoned.into_inner())));
    ctx.check_cancelled()?;
    let mut uses: HashMap<String, usize> = HashMap::new();
    for piece in files.iter().flat_map(|file| &file.pieces) {
        *uses.entry(piece.blob.clone()).or_default() += 1;
    }
    tokio::fs::create_dir_all(root).await?;

    let job = (ctx.clone(), root.to_path_buf(), Arc::new(Mutex::new(uses)), staged);
    ctx.pool(ctx.parallelism.files)
        .run(files, move |file| {
            let (ctx, root, uses, staged) = job.clone();
            async move {
                let target = root.join(&file.name);
                if file.dir {
                    if let Err(error) = tokio::fs::create_dir_all(&target).await {
                        ctx.fail(&file.name, "", error);
                    }
                    return;
                }
                let broken: HashMap<&String, &String> = file.pieces.iter().filter_map(|piece| staged.get_key_value(&piece.blob)).collect();
                if !broken.is_empty() {
                    for (blob, error) in broken {
                        ctx.fail(&file.name, blob, error);
                    }
                    return;
                }

                let failed: Arc<Mutex<Vec<(String, String)>>> = Arc::default();
                for round in 0..4 {
                    if round > 0 {
                        let _ = tokio::fs::remove_file(&target).await;
                    }
                    failed.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).clear();
                    let created = async {
                        if let Some(parent) = target.parent() {
                            tokio::fs::create_dir_all(parent).await?;
                        }
                        tokio::fs::OpenOptions::new().create(true).truncate(false).write(true).open(&target).await?.set_len(file.size).await
                    };
                    if let Err(error) = created.await {
                        failed.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).push((String::new(), error.to_string()));
                        continue;
                    }

                    let job = (ctx.clone(), target.clone(), failed.clone());
                    ctx.pool(ctx.parallelism.chunks)
                        .run(file.pieces.clone(), move |piece| {
                            let (ctx, target, failed) = job.clone();
                            async move {
                                let name = piece.blob.clone();
                                let placed = async {
                                    let blob = ctx.chunks().join(&piece.blob);
                                    let written = tokio::task::spawn_blocking(move || -> Result<u64> {
                                        let mut data = vec![0; piece.compressed as usize];
                                        let mut reader = std::fs::File::open(&blob)?;
                                        reader.seek(SeekFrom::Start(piece.start))?;
                                        reader.read_exact(&mut data)?;
                                        let plain = match piece.method {
                                            0 => data,
                                            1 => {
                                                let (prop, stream) = data.split_first().ok_or("empty lzma2 chunk")?;
                                                ttarchive::codecs::lzma::lzma2::decompress(stream, *prop, piece.size as usize)?
                                            }
                                            2 => ttarchive::codecs::lz4::decompress_block(&data, piece.size as usize)?,
                                            3 => ttarchive::codecs::zstd::decompress_within(&data, piece.size as usize, 128 * 1024 * 1024)?,
                                            method => return Err(format!("unsupported compress method {method}").into()),
                                        };
                                        if plain.len() as u64 != piece.size {
                                            return Err(format!("chunk decoded to {} bytes instead of {}", plain.len(), piece.size).into());
                                        }
                                        if piece.hash.is_some_and(|hash| XxHash64::hash(&plain) != hash) {
                                            return Err("chunk xxh64 mismatch".into());
                                        }
                                        let mut out = std::fs::OpenOptions::new().write(true).open(&target)?;
                                        out.seek(SeekFrom::Start(piece.offset))?;
                                        out.write_all(&plain)?;
                                        Ok(piece.size)
                                    })
                                    .await??;
                                    ctx.progress.disk.add_bytes(written);
                                    Ok::<(), FischlError>(())
                                };
                                if let Err(error) = placed.await {
                                    failed.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).push((name, error.to_string()));
                                }
                            }
                        })
                        .await;
                    if ctx.options.cancel_token.load(Ordering::SeqCst) {
                        return;
                    }

                    let Ok(valid) = ({
                        let _validating = ctx.progress.enter(Phase::Validating);
                        match file.md5 {
                            Some(md5) => ctx.verify(md5, &target).await,
                            None => Ok(true),
                        }
                    }) else {
                        return;
                    };
                    if valid {
                        ctx.progress.credit_install(file.size);
                        ctx.verified.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).insert(file.name.clone());
                        for piece in &file.pieces {
                            let unused = {
                                let mut uses = uses.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                                let count = uses.entry(piece.blob.clone()).or_default();
                                *count = count.saturating_sub(1);
                                *count == 0
                            };
                            if unused {
                                let _ = tokio::fs::remove_file(ctx.chunks().join(&piece.blob)).await;
                            }
                        }
                        return;
                    }
                }

                if ctx.operation != Operation::Repair {
                    let _ = tokio::fs::remove_file(&target).await;
                }
                let failed = std::mem::take(&mut *failed.lock().unwrap_or_else(|poisoned| poisoned.into_inner()));
                if failed.is_empty() {
                    ctx.fail(&file.name, "", "md5 mismatch after 4 attempts");
                }
                for (blob, error) in failed {
                    ctx.fail(&file.name, &blob, error);
                }
            }
        })
        .await;
    ctx.check_cancelled()
}

impl Rail {
    async fn manifest(&self, ctx: &JobContext) -> Result<(Vec<Entry>, HashMap<String, Blob>, HashSet<String>)> {
        let Checksum::Md5(key) = Checksum::parse(&self.manifest_key)? else { return Err("rail manifest_key is not 32 hex digits".into()) };
        let blob = fetch_bytes(&ctx.client, &self.manifest_url, Some(&ctx.options.cancel_token)).await?;
        let base = self.cdn_root.clone();
        tokio::task::spawn_blocking(move || -> Result<_> {
            let body = tea_decrypt(&blob, b"3.14159265358979")?;
            let manifest = Manifest::decode(body.as_slice()).map_err(|error| format!("rail manifest: {error}"))?;
            let raw = ttarchive::codecs::zstd::decompress_within(manifest.body(), manifest.header.map_or(0, |header| header.body_size()) as usize, 128 * 1024 * 1024)?;
            let repository = Repository::decode(raw.as_slice()).map_err(|error| format!("rail repository: {error}"))?;
            let paths = EncryptInfo::decode(cbc_decrypt_pkcs7(repository.encrypt_info(), &key, [0; 16])?.as_slice()).map_err(|error| format!("rail encrypt_info: {error}"))?.paths;
            let v3 = !repository.bundles.is_empty() || !repository.cdc_files.is_empty();
            let entry = |size: u64, md5: &[u8], attribute: u32, pieces: Vec<Piece>| Entry { name: String::new(), size: if attribute & 16 == 0 { size } else { 0 }, md5: md5.try_into().ok().map(Checksum::Md5), dir: attribute & 16 != 0, pieces };
            let mut blobs = HashMap::new();
            let mut entries: Vec<Entry> = if v3 {
                if repository.cdc_files.iter().any(|file| file.attribute() & 16 == 0 && file.md5().len() != 16 && !(file.md5().is_empty() && file.size() == 0)) {
                    return Err("rail manifest has a malformed md5".into());
                }
                let mut chunks = HashMap::new();
                for bundle in &repository.bundles {
                    let hash = format!("{:016x}", bundle.hash());
                    let name = format!("{hash}{:08x}.bundle", bundle.compressed_size());
                    let mut start = 0;
                    for chunk in &bundle.chunks {
                        chunks.entry(chunk.hash()).or_insert((name.clone(), start, chunk));
                        start += u64::from(chunk.compressed_size());
                    }
                    if start != bundle.compressed_size() {
                        return Err(format!("rail bundle {name} has {start} chunk bytes instead of {}", bundle.compressed_size()).into());
                    }
                    let parts = bundle.chunks.iter().map(|chunk| (u64::from(chunk.compressed_size()), chunk.compressed_hash())).collect();
                    blobs.insert(name.clone(), Blob { url: join_url(&base, &format!("bundles/{}/{name}", &hash[..2])), size: start, md5: None, parts });
                }
                repository
                    .cdc_files
                    .iter()
                    .map(|file| {
                        let mut offset = 0;
                        let pieces = file
                            .chunks
                            .iter()
                            .map(|reference| {
                                let (blob, start, chunk) = chunks.get(&reference.hash()).ok_or_else(|| format!("rail chunk {:016x} is in no bundle", reference.hash()))?;
                                if chunk.size() != reference.size() {
                                    return Err(format!("rail chunk {:016x} is {} bytes but referenced as {}", reference.hash(), chunk.size(), reference.size()).into());
                                }
                                offset += u64::from(chunk.size());
                                Ok(Piece { blob: blob.clone(), offset: offset - u64::from(chunk.size()), start: *start, compressed: u64::from(chunk.compressed_size()), size: u64::from(chunk.size()), method: chunk.compress_method_id(), hash: Some(chunk.hash()) })
                            })
                            .collect::<Result<Vec<Piece>>>()?;
                        if file.attribute() & 16 == 0 && offset != file.size() {
                            return Err(format!("rail file of {} bytes has {offset} chunk bytes", file.size()).into());
                        }
                        Ok(entry(file.size(), file.md5(), file.attribute(), pieces))
                    })
                    .collect::<Result<_>>()?
            } else {
                if repository.files.iter().any(|file| ![0, 16].contains(&file.md5().len()) || file.chunks.iter().any(|chunk| chunk.compressed_md5().len() != 16)) {
                    return Err("rail manifest has a malformed md5".into());
                }
                repository
                    .files
                    .iter()
                    .map(|file| {
                        let mut offset = 0;
                        let pieces = file
                            .chunks
                            .iter()
                            .map(|chunk| {
                                let blob = format!("{}{:x}.wgc", chunk.md5().iter().map(|byte| format!("{byte:02x}")).collect::<String>(), chunk.size());
                                blobs.entry(blob.clone()).or_insert_with(|| Blob { url: join_url(&base, &format!("chunksv2/{}/{blob}", &blob[..2])), size: u64::from(chunk.compressed_size()), md5: Some(Checksum::Md5(chunk.compressed_md5().try_into().unwrap_or_default())), parts: Vec::new() });
                                offset += u64::from(chunk.size());
                                Piece { blob, offset: offset - u64::from(chunk.size()), start: 0, compressed: u64::from(chunk.compressed_size()), size: u64::from(chunk.size()), method: chunk.compress_method_id(), hash: None }
                            })
                            .collect();
                        entry(file.size(), file.md5(), file.attribute(), pieces)
                    })
                    .collect()
            };
            if paths.len() != entries.len() {
                return Err(format!("rail manifest has {} paths for {} files", paths.len(), entries.len()).into());
            }
            for (entry, path) in entries.iter_mut().zip(&paths) {
                entry.name = safe_relative_path(&String::from_utf8_lossy(path))?;
            }
            let listed = entries.iter().filter(|entry| !entry.dir).map(|entry| entry.name.clone()).collect();
            Ok((entries.into_iter().filter(|entry| v3 || entry.dir || entry.md5.is_some()).collect(), blobs, listed))
        })
        .await?
    }
}

impl GameModule for Rail {
    async fn download(&self, ctx: &JobContext) -> Result<()> {
        ctx.prepare_dirs().await?;
        let (files, blobs, _) = self.manifest(ctx).await?;
        assemble(ctx, &ctx.staging(), files, blobs).await?;
        ctx.move_staging().await?;
        ctx.cleanup_dirs().await
    }

    async fn repair(&self, ctx: &JobContext) -> Result<()> {
        ctx.prepare_dirs().await?;
        let (files, blobs, keep) = self.manifest(ctx).await?;
        assemble(ctx, &ctx.options.game_path, files, blobs).await?;
        ctx.finish_repair(keep).await
    }

    const PARALLELISM: ParallelismOptions = ParallelismOptions { files: Parallelism::Fixed(5), chunks: Parallelism::Fixed(24), install: Parallelism::Fixed(5) };

    fn cancel_policy(_operation: Operation) -> CancelPolicy { CancelPolicy::Immediate }
}
