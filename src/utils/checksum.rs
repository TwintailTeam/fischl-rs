use crate::utils::error::{FischlError, Result};
use std::io::{Read, Seek, SeekFrom};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Checksum {
    Md5([u8; 16]),
    Crc64(u64),
    Sha1([u8; 20]),
    Sha256([u8; 32]),
    Sha512([u8; 64]),
}

fn decode_hex<const N: usize>(hex: &str) -> Option<[u8; N]> {
    if hex.len() != N * 2 {
        return None;
    }
    let mut out = [0u8; N];
    for (slot, pair) in out.iter_mut().zip(hex.as_bytes().as_chunks::<2>().0) {
        *slot = (char::from(pair[0]).to_digit(16)? * 16 + char::from(pair[1]).to_digit(16)?) as u8;
    }
    Some(out)
}

impl Checksum {
    pub fn parse(value: &str) -> Result<Self> {
        let value = value.trim();
        let (kind, body) = match value.split_once(':') {
            Some((kind, body)) => (kind.trim().to_ascii_lowercase(), body.trim()),
            None => match value.len() {
                32 => ("md5".to_owned(), value),
                40 => ("sha1".to_owned(), value),
                64 => ("sha256".to_owned(), value),
                128 => ("sha512".to_owned(), value),
                _ => return Err(format!("unrecognised checksum {value:?}: expected md5/sha1/sha256/sha512 hex or a type prefix").into()),
            },
        };
        let (parsed, expected) = match kind.as_str() {
            "crc64" => (body.parse().ok().map(Checksum::Crc64), "a decimal number"),
            "md5" => (decode_hex(body).map(Checksum::Md5), "32 hex digits"),
            "sha1" => (decode_hex(body).map(Checksum::Sha1), "40 hex digits"),
            "sha256" => (decode_hex(body).map(Checksum::Sha256), "64 hex digits"),
            "sha512" => (decode_hex(body).map(Checksum::Sha512), "128 hex digits"),
            _ => return Err(format!("unknown checksum type {kind:?}").into()),
        };
        parsed.ok_or_else(|| format!("invalid {kind} checksum {body:?}: expected {expected}").into())
    }

    pub async fn verify_file(&self, path: impl Into<PathBuf>) -> Result<bool> { self.verify_range(path, 0, u64::MAX, None).await }

    pub(crate) async fn verify_range(&self, path: impl Into<PathBuf>, start: u64, len: u64, cancel: Option<Arc<AtomicBool>>) -> Result<bool> {
        let path = path.into();
        let expected = *self;
        let actual = tokio::task::spawn_blocking(move || -> std::io::Result<Option<Checksum>> {
            let mut file = std::fs::File::open(&path)?;
            file.seek(SeekFrom::Start(start))?;
            let mut file = file.take(len);
            let mut buffer = vec![0u8; 1024 * 1024];
            let (mut md5, mut sha1, mut sha256, mut sha512, mut crc64) = (ttarchive::crypto::md5::Md5::new(), ttarchive::crypto::sha1::Sha1::new(), ttarchive::crypto::sha256::Sha256::new(), ttarchive::crypto::sha512::Sha512::new(), ttarchive::utils::crc64::Crc64::new());
            loop {
                if cancel.as_ref().is_some_and(|cancel| cancel.load(Ordering::SeqCst)) {
                    return Ok(None);
                }
                let n = match file.read(&mut buffer) {
                    Ok(0) => break,
                    Ok(n) => n,
                    Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(error) => return Err(error),
                };
                match expected {
                    Checksum::Md5(_) => md5.update(&buffer[..n]),
                    Checksum::Crc64(_) => crc64.update(&buffer[..n]),
                    Checksum::Sha1(_) => sha1.update(&buffer[..n]),
                    Checksum::Sha256(_) => sha256.update(&buffer[..n]),
                    Checksum::Sha512(_) => sha512.update(&buffer[..n]),
                }
            }
            Ok(Some(match expected {
                Checksum::Md5(_) => Checksum::Md5(md5.finish()),
                Checksum::Crc64(_) => Checksum::Crc64(crc64.finish()),
                Checksum::Sha1(_) => Checksum::Sha1(sha1.finish()),
                Checksum::Sha256(_) => Checksum::Sha256(sha256.finish()),
                Checksum::Sha512(_) => Checksum::Sha512(sha512.finish()),
            }))
        })
        .await?;
        match actual {
            Ok(Some(actual)) => Ok(actual == expected),
            Ok(None) => Err(FischlError::Cancelled),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(error) => Err(error.into()),
        }
    }
}
