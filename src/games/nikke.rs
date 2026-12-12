use crate::engine::{CancelPolicy, FetchSpec, JobContext, Parallelism, ParallelismOptions, Phase, VerifyMode};
use crate::games::{GameModule, Operation};
use crate::utils::checksum::Checksum;
use crate::utils::downloader::fetch_bytes;
use crate::utils::error::{FischlError, Result};
use crate::utils::nikke_proto::{Chunk, EncryptInfo, File, Manifest, Repository};
use crate::utils::{join_url, safe_relative_path, tea_decrypt};
use prost::Message;
use std::collections::{HashMap, HashSet};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use ttarchive::codecs::lzma::lzma2::{Lzma2Decoder, dictionary_size};
use ttarchive::crypto::sevenz_aes::cbc_decrypt_pkcs7;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Nikke {
    pub manifest_url: String,
    pub cdn_root: String,
    pub manifest_key: String,
}

fn chunk_name(chunk: &Chunk) -> String { format!("{}{:x}.wgc", chunk.md5().iter().map(|byte| format!("{byte:02x}")).collect::<String>(), chunk.size()) }

async fn release(ctx: &JobContext, file: &File, uses: &Mutex<HashMap<String, usize>>) {
    for chunk in &file.chunks {
        let name = chunk_name(chunk);
        let unused = {
            let mut uses = uses.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            let count = uses.entry(name.clone()).or_default();
            *count = count.saturating_sub(1);
            *count == 0
        };
        if unused {
            let _ = tokio::fs::remove_file(ctx.chunks().join(name)).await;
        }
    }
}

async fn changed(ctx: &JobContext, files: Vec<(String, File)>) -> (Vec<(String, File)>, HashMap<String, Chunk>) {
    let pending: Arc<Mutex<Vec<(String, File)>>> = Arc::default();
    let job = (ctx.clone(), pending.clone());
    ctx.pool(ctx.parallelism.files)
        .run(files, move |(name, file)| {
            let (ctx, pending) = job.clone();
            async move {
                let target = ctx.options.game_path.join(&name);
                let unchanged = file.attribute() & 16 == 0 && {
                    let _verifying = ctx.progress.enter(Phase::Verifying);
                    let verified = ctx.verified.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).contains(&name);
                    let md5 = Checksum::Md5(file.md5().try_into().unwrap_or_default());
                    tokio::fs::metadata(&target).await.is_ok_and(|metadata| metadata.is_file() && metadata.len() == file.size())
                        && (verified
                            || match ctx.verify(md5, &target).await {
                                Ok(valid) => valid,
                                Err(_) => return,
                            })
                };
                if unchanged {
                    return;
                }
                match file.chunks.iter().find(|chunk| ![0, 1, 3].contains(&chunk.compress_method_id())) {
                    Some(chunk) => ctx.fail(&name, &chunk_name(chunk), format!("unsupported compress method {}", chunk.compress_method_id())),
                    None => pending.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).push((name, file)),
                }
            }
        })
        .await;
    let files = std::mem::take(&mut *pending.lock().unwrap_or_else(|poisoned| poisoned.into_inner()));
    let chunks = files.iter().flat_map(|(_, file)| &file.chunks).map(|chunk| (chunk_name(chunk), chunk.clone())).collect();
    (files, chunks)
}

async fn stage(ctx: &JobContext, base: &str, chunks: HashMap<String, Chunk>, download: bool) -> HashMap<String, String> {
    let failed: Arc<Mutex<HashMap<String, String>>> = Arc::default();
    let job = (ctx.clone(), base.to_owned(), failed.clone());
    ctx.pool(ctx.parallelism.files)
        .run(chunks, move |(name, chunk)| {
            let (ctx, base, failed) = job.clone();
            async move {
                let (dest, checksum) = (ctx.chunks().join(&name), Checksum::Md5(chunk.compressed_md5().try_into().unwrap_or_default()));
                let error = if download {
                    let spec = FetchSpec {
                        url: join_url(&base, &format!("chunksv2/{}/{name}", &name[..2])),
                        dest,
                        key: name.clone(),
                        size: Some(u64::from(chunk.compressed_size())),
                        checksum: Some(checksum),
                        install_credit: if ctx.operation == Operation::Preload { u64::from(chunk.compressed_size()) } else { 0 },
                        ranges: Vec::new(),
                    };
                    ctx.fetch(spec, false).await.err().map(|error| error.to_string())
                } else {
                    let _verifying = ctx.progress.enter(Phase::Verifying);
                    match ctx.verify(checksum, &dest).await {
                        Ok(valid) => (!valid).then(|| "chunk is missing or invalid".to_owned()),
                        Err(_) => return,
                    }
                };
                if let Some(error) = error {
                    failed.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).insert(name, error);
                }
            }
        })
        .await;
    std::mem::take(&mut *failed.lock().unwrap_or_else(|poisoned| poisoned.into_inner()))
}

impl Nikke {
    async fn manifest(&self, ctx: &JobContext) -> Result<(Vec<(String, File)>, HashSet<String>)> {
        let Checksum::Md5(key) = Checksum::parse(&self.manifest_key)? else { return Err("nikke manifest_key is not 32 hex digits".into()) };
        let blob = fetch_bytes(&ctx.client, &self.manifest_url, Some(&ctx.options.cancel_token)).await?;
        tokio::task::spawn_blocking(move || -> Result<_> {
            let body = tea_decrypt(&blob, b"3.14159265358979")?;
            let manifest = Manifest::decode(body.as_slice()).map_err(|error| format!("nikke manifest: {error}"))?;
            let raw = ttarchive::codecs::zstd::decompress(manifest.body(), manifest.header.map_or(0, |header| header.body_size()) as usize)?;
            let repository = Repository::decode(raw.as_slice()).map_err(|error| format!("nikke repository: {error}"))?;
            let paths = EncryptInfo::decode(cbc_decrypt_pkcs7(repository.encrypt_info(), &key, [0; 16])?.as_slice()).map_err(|error| format!("nikke encrypt_info: {error}"))?.paths;
            if paths.len() != repository.files.len() {
                return Err(format!("nikke manifest has {} paths for {} files", paths.len(), repository.files.len()).into());
            }
            if repository.files.iter().any(|file| ![0, 16].contains(&file.md5().len()) || file.chunks.iter().any(|chunk| chunk.compressed_md5().len() != 16)) {
                return Err("nikke manifest has a malformed md5".into());
            }
            let entries = paths.iter().zip(repository.files).map(|(path, file)| Ok((safe_relative_path(&String::from_utf8_lossy(path))?, file))).collect::<Result<Vec<(String, File)>>>()?;
            let listed = entries.iter().filter(|(_, file)| file.attribute() & 16 == 0).map(|(name, _)| name.clone()).collect();
            Ok((entries.into_iter().filter(|(_, file)| file.attribute() & 16 != 0 || !file.md5().is_empty()).collect(), listed))
        })
        .await?
    }

    async fn assemble(&self, ctx: &JobContext, root: &Path, files: Vec<(String, File)>, staged: Option<Arc<HashMap<String, String>>>) -> Result<()> {
        if staged.is_none() {
            let download_total = files.iter().flat_map(|(_, file)| &file.chunks).map(|chunk| u64::from(chunk.compressed_size())).sum();
            ctx.progress.set_totals(download_total, files.iter().map(|(_, file)| file.size()).sum());
        }
        let mut uses: HashMap<String, usize> = HashMap::new();
        for chunk in files.iter().flat_map(|(_, file)| &file.chunks) {
            *uses.entry(chunk_name(chunk)).or_default() += 1;
        }
        tokio::fs::create_dir_all(root).await?;

        let job = (ctx.clone(), root.to_path_buf(), self.cdn_root.clone(), Arc::new(Mutex::new(uses)), staged);
        ctx.pool(ctx.parallelism.files)
            .run(files, move |(name, file)| {
                let (ctx, root, base, uses, staged) = job.clone();
                async move {
                    let target = root.join(&name);
                    if file.attribute() & 16 != 0 {
                        if let Err(error) = tokio::fs::create_dir_all(&target).await {
                            ctx.fail(&name, "", error);
                        }
                        return;
                    }
                    let compressed: u64 = file.chunks.iter().map(|chunk| u64::from(chunk.compressed_size())).sum();
                    let md5 = Checksum::Md5(file.md5().try_into().unwrap_or_default());
                    let fast = ctx.operation == Operation::Repair && ctx.options.verify_mode == VerifyMode::SizeOnly;
                    let present = {
                        let _verifying = ctx.progress.enter(Phase::Verifying);
                        let verified = ctx.verified.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).contains(&name);
                        match tokio::fs::metadata(&target).await {
                            Ok(metadata) if verified => metadata.is_file(),
                            Ok(metadata) if fast => metadata.is_file() && metadata.len() == file.size(),
                            Ok(metadata) => {
                                metadata.is_file()
                                    && match ctx.verify(md5, &target).await {
                                        Ok(valid) => valid,
                                        Err(_) => return,
                                    }
                            }
                            Err(_) => false,
                        }
                    };
                    if present {
                        if staged.is_none() {
                            ctx.progress.credit_download(compressed);
                        }
                        ctx.progress.credit_install(file.size());
                        ctx.verified.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).insert(name.clone());
                        return release(&ctx, &file, &uses).await;
                    }
                    if let Some(chunk) = file.chunks.iter().find(|chunk| ![0, 1, 3].contains(&chunk.compress_method_id())) {
                        return ctx.fail(&name, &chunk_name(chunk), format!("unsupported compress method {}", chunk.compress_method_id()));
                    }

                    let mut offset = 0;
                    let chunks: Vec<(u64, Chunk)> = file
                        .chunks
                        .iter()
                        .map(|chunk| {
                            offset += u64::from(chunk.size());
                            (offset - u64::from(chunk.size()), chunk.clone())
                        })
                        .collect();
                    let failed: Arc<Mutex<Vec<(String, String)>>> = Arc::default();
                    for round in 0..4 {
                        if round > 0 {
                            let _ = tokio::fs::remove_file(&target).await;
                            for chunk in file.chunks.iter().filter(|_| staged.is_none()) {
                                if let Ok(metadata) = tokio::fs::metadata(ctx.chunks().join(chunk_name(chunk))).await {
                                    ctx.progress.uncredit_download(metadata.len().min(u64::from(chunk.compressed_size())));
                                }
                            }
                        }
                        failed.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).clear();
                        let created = async {
                            if let Some(parent) = target.parent() {
                                tokio::fs::create_dir_all(parent).await?;
                            }
                            tokio::fs::OpenOptions::new().create(true).truncate(false).write(true).open(&target).await?.set_len(file.size()).await
                        };
                        if let Err(error) = created.await {
                            failed.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).push((String::new(), error.to_string()));
                            continue;
                        }

                        let job = (ctx.clone(), target.clone(), base.clone(), failed.clone(), staged.clone());
                        ctx.pool(ctx.parallelism.chunks)
                            .run(chunks.clone(), move |(offset, chunk)| {
                                let (ctx, target, base, failed, staged) = job.clone();
                                async move {
                                    let name = chunk_name(&chunk);
                                    let placed = async {
                                        let failures = match staged {
                                            Some(failures) => failures,
                                            None => Arc::new(stage(&ctx, &base, HashMap::from([(name.clone(), chunk.clone())]), true).await),
                                        };
                                        if let Some(error) = failures.get(&name) {
                                            return Err(error.as_str().into());
                                        }
                                        let blob = ctx.chunks().join(&name);
                                        let written = tokio::task::spawn_blocking(move || -> Result<u64> {
                                            let data = std::fs::read(&blob)?;
                                            let mut plain = Vec::with_capacity(chunk.size() as usize);
                                            match chunk.compress_method_id() {
                                                0 => plain = data,
                                                1 => {
                                                    let (prop, stream) = data.split_first().ok_or("empty lzma2 chunk")?;
                                                    Lzma2Decoder::new(stream, dictionary_size(*prop)?).read_to_end(&mut plain)?;
                                                }
                                                3 => {
                                                    ttarchive::codecs::zstd::Reader::new(data.as_slice(), u64::from(chunk.size())).limit_window(128 * 1024 * 1024).read_to_end(&mut plain)?;
                                                }
                                                method => return Err(format!("unsupported compress method {method}").into()),
                                            }
                                            if plain.len() != chunk.size() as usize {
                                                return Err(format!("chunk decoded to {} bytes instead of {}", plain.len(), chunk.size()).into());
                                            }
                                            let mut out = std::fs::OpenOptions::new().write(true).open(&target)?;
                                            out.seek(SeekFrom::Start(offset))?;
                                            out.write_all(&plain)?;
                                            Ok(plain.len() as u64)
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
                            ctx.verify(md5, &target).await
                        }) else {
                            return;
                        };
                        if valid {
                            ctx.progress.credit_install(file.size());
                            ctx.verified.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).insert(name.clone());
                            return release(&ctx, &file, &uses).await;
                        }
                    }

                    if ctx.operation != Operation::Repair {
                        let _ = tokio::fs::remove_file(&target).await;
                    }
                    let failed = std::mem::take(&mut *failed.lock().unwrap_or_else(|poisoned| poisoned.into_inner()));
                    if failed.is_empty() {
                        ctx.fail(&name, "", "md5 mismatch after 4 attempts");
                    }
                    for (chunk, error) in failed {
                        ctx.fail(&name, &chunk, error);
                    }
                }
            })
            .await;
        ctx.check_cancelled()
    }
}

impl GameModule for Nikke {
    const PARALLELISM: ParallelismOptions = ParallelismOptions { files: Parallelism::Fixed(5), chunks: Parallelism::Fixed(24), install: Parallelism::Fixed(5) };

    fn cancel_policy(operation: Operation) -> CancelPolicy {
        match operation {
            Operation::Download | Operation::Repair => CancelPolicy::Immediate,
            Operation::Patch | Operation::Preload => CancelPolicy::Graceful,
        }
    }

    async fn download(&self, ctx: &JobContext) -> Result<()> {
        ctx.prepare_dirs().await?;
        let (files, _) = self.manifest(ctx).await?;
        self.assemble(ctx, &ctx.staging(), files, None).await?;
        ctx.move_staging().await?;
        ctx.cleanup_dirs().await
    }

    async fn patch(&self, ctx: &JobContext) -> Result<()> {
        ctx.prepare_dirs().await?;
        let (files, chunks) = changed(ctx, self.manifest(ctx).await?.0).await;
        ctx.check_cancelled()?;
        let download_total = chunks.values().map(|chunk| u64::from(chunk.compressed_size())).sum();
        ctx.progress.set_totals(download_total, files.iter().map(|(_, file)| file.size()).sum());
        if ctx.options.preloaded {
            ctx.progress.credit_download(download_total);
        }
        let staged = stage(ctx, &self.cdn_root, chunks, !ctx.options.preloaded).await;
        ctx.check_cancelled()?;
        self.assemble(ctx, &ctx.staging(), files, Some(Arc::new(staged))).await?;
        ctx.move_staging().await?;
        if !ctx.options.preloaded && ctx.failures.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).is_empty() {
            ctx.cleanup_dirs().await?;
        }
        Ok(())
    }

    async fn repair(&self, ctx: &JobContext) -> Result<()> {
        ctx.prepare_dirs().await?;
        let (files, keep) = self.manifest(ctx).await?;
        self.assemble(ctx, &ctx.options.game_path, files, None).await?;
        ctx.finish_repair(keep).await
    }

    async fn preload(&self, ctx: &JobContext) -> Result<()> {
        ctx.prepare_dirs().await?;
        ctx.write_preload_marker().await?;
        let (files, chunks) = changed(ctx, self.manifest(ctx).await?.0).await;
        ctx.check_cancelled()?;
        let total = chunks.values().map(|chunk| u64::from(chunk.compressed_size())).sum();
        ctx.progress.set_totals(total, total);
        let failed = stage(ctx, &self.cdn_root, chunks, true).await;
        ctx.check_cancelled()?;
        for (name, file) in &files {
            if let Some((chunk, error)) = file.chunks.iter().map(chunk_name).find_map(|chunk| failed.get(&chunk).map(|error| (chunk, error))) {
                ctx.fail(name, &chunk, error);
            }
        }
        Ok(())
    }
}
