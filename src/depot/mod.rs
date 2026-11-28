pub mod cdn;
pub mod install;

use aes::Aes256;
use aes::cipher::{BlockDecryptMut, KeyInit, KeyIvInit, block_padding::Pkcs7, generic_array::GenericArray};
use anyhow::{Context, Result, bail, ensure};
use base64::Engine;
use protobuf::Message;
use std::io::{Cursor, Read};
use steam_vent_proto::content_manifest::{ContentManifestMetadata, ContentManifestPayload};

const PAYLOAD_MAGIC: u32 = 0x71F6_17D0;
const METADATA_MAGIC: u32 = 0x1F48_12BE;
const SIGNATURE_MAGIC: u32 = 0x1B81_B817;
const END_MAGIC: u32 = 0x32C4_15AB;

pub const FLAG_EXECUTABLE: u32 = 0x20;
pub const FLAG_DIRECTORY: u32 = 0x40;
pub const FLAG_SYMLINK: u32 = 0x200;

pub type DepotKey = [u8; 32];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Chunk {
    pub sha: Vec<u8>,
    pub checksum: u32,
    pub offset: u64,
    pub original: u32,
    pub compressed: u32,
}

impl Chunk {
    pub fn id(&self) -> String {
        hex::encode(&self.sha)
    }
}

#[derive(Debug, Clone)]
pub struct FileEntry {
    pub name: String,
    pub size: u64,
    pub flags: u32,
    pub sha_content: Vec<u8>,
    pub chunks: Vec<Chunk>,
    pub link_target: Option<String>,
}

impl FileEntry {
    pub fn is_dir(&self) -> bool {
        self.flags & FLAG_DIRECTORY != 0
    }

    pub fn is_symlink(&self) -> bool {
        self.flags & FLAG_SYMLINK != 0 || self.link_target.as_deref().is_some_and(|t| !t.is_empty())
    }

    /// Manifests always use Windows separators; installs live on Linux.
    pub fn unix_path(&self) -> String {
        self.name.replace('\\', "/")
    }
}

#[derive(Debug, Clone)]
pub struct Manifest {
    pub depot_id: u32,
    pub gid: u64,
    pub original_size: u64,
    pub files: Vec<FileEntry>,
}

impl Manifest {
    /// Parses a manifest as served by the CDN: a zip holding the sectioned protobuf stream.
    pub fn from_cdn_zip(bytes: &[u8], key: Option<&DepotKey>) -> Result<Self> {
        let raw = unzip_single(bytes).context("manifest is not a zip")?;
        Self::from_sections(&raw, key)
    }

    pub fn from_sections(raw: &[u8], key: Option<&DepotKey>) -> Result<Self> {
        let mut cur = Cursor::new(raw);
        let mut payload = None;
        let mut metadata = None;
        loop {
            let magic = read_u32(&mut cur)?;
            if magic == END_MAGIC {
                break;
            }
            let len = read_u32(&mut cur)? as usize;
            let mut buf = vec![0; len];
            cur.read_exact(&mut buf)?;
            match magic {
                PAYLOAD_MAGIC => payload = Some(ContentManifestPayload::parse_from_bytes(&buf)?),
                METADATA_MAGIC => metadata = Some(ContentManifestMetadata::parse_from_bytes(&buf)?),
                SIGNATURE_MAGIC => {}
                other => bail!("unknown manifest section {other:#x}"),
            }
            if payload.is_some() && metadata.is_some() && cur.position() as usize >= raw.len() {
                break;
            }
        }
        let payload = payload.context("manifest has no payload")?;
        let metadata = metadata.context("manifest has no metadata")?;
        let encrypted = metadata.filenames_encrypted();
        let mut files = Vec::with_capacity(payload.mappings.len());
        for m in payload.mappings {
            let decode = |s: &str| -> Result<String> {
                if !encrypted {
                    return Ok(s.to_string());
                }
                let key = key.context("manifest filenames are encrypted and no depot key is known")?;
                decrypt_name(key, s)
            };
            let link_target = match m.linktarget.as_deref() {
                Some(t) if !t.is_empty() => Some(decode(t)?),
                _ => None,
            };
            let mut chunks: Vec<Chunk> = m
                .chunks
                .iter()
                .map(|c| Chunk {
                    sha: c.sha().to_vec(),
                    checksum: c.crc(),
                    offset: c.offset(),
                    original: c.cb_original(),
                    compressed: c.cb_compressed(),
                })
                .collect();
            chunks.sort_by_key(|c| c.offset);
            files.push(FileEntry {
                name: decode(m.filename())?,
                size: m.size(),
                flags: m.flags(),
                sha_content: m.sha_content().to_vec(),
                chunks,
                link_target,
            });
        }
        files.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()));
        Ok(Self {
            depot_id: metadata.depot_id(),
            gid: metadata.gid_manifest(),
            original_size: metadata.cb_disk_original(),
            files,
        })
    }
}

fn read_u32(cur: &mut Cursor<&[u8]>) -> Result<u32> {
    let mut b = [0; 4];
    cur.read_exact(&mut b).context("truncated manifest")?;
    Ok(u32::from_le_bytes(b))
}

fn unzip_single(bytes: &[u8]) -> Result<Vec<u8>> {
    let mut archive = zip::ZipArchive::new(Cursor::new(bytes))?;
    let mut file = archive.by_index(0)?;
    let mut out = Vec::with_capacity(file.size() as usize);
    file.read_to_end(&mut out)?;
    Ok(out)
}

fn decrypt_name(key: &DepotKey, b64: &str) -> Result<String> {
    let data = base64::engine::general_purpose::STANDARD.decode(b64.trim())?;
    let plain = symmetric_decrypt(key, &data)?;
    let end = plain.iter().position(|&b| b == 0).unwrap_or(plain.len());
    Ok(String::from_utf8_lossy(&plain[..end]).into_owned())
}

/// Steam's symmetric scheme: a 16-byte AES-ECB-encrypted IV, then AES-256-CBC with PKCS7.
pub fn symmetric_decrypt(key: &DepotKey, data: &[u8]) -> Result<Vec<u8>> {
    ensure!(data.len() >= 32 && data.len() % 16 == 0, "ciphertext has a bad length");
    let mut iv = GenericArray::clone_from_slice(&data[..16]);
    ecb::Decryptor::<Aes256>::new(key.into()).decrypt_block_mut(&mut iv);
    let mut body = data[16..].to_vec();
    let len = cbc::Decryptor::<Aes256>::new(key.into(), &iv)
        .decrypt_padded_mut::<Pkcs7>(&mut body)
        .map_err(|_| anyhow::anyhow!("bad padding: wrong depot key?"))?
        .len();
    body.truncate(len);
    Ok(body)
}

/// Decrypts, decompresses and verifies one downloaded chunk.
pub fn process_chunk(key: &DepotKey, data: &[u8], chunk: &Chunk) -> Result<Vec<u8>> {
    let plain = symmetric_decrypt(key, data)?;
    let out = decompress(&plain, chunk.original as usize)?;
    ensure!(
        out.len() == chunk.original as usize,
        "chunk {} decompressed to {} bytes, expected {}",
        chunk.id(),
        out.len(),
        chunk.original
    );
    ensure!(adler32_zero(&out) == chunk.checksum, "chunk {} failed its checksum", chunk.id());
    Ok(out)
}

fn decompress(data: &[u8], expected: usize) -> Result<Vec<u8>> {
    if data.starts_with(b"VSZa") {
        ensure!(data.len() > 8 + 15, "VZstd chunk too short");
        let body = &data[8..data.len() - 15];
        let mut out = Vec::with_capacity(expected);
        zstd::stream::copy_decode(body, &mut out)?;
        Ok(out)
    } else if data.starts_with(b"VZa") {
        ensure!(data.len() > 7 + 5 + 10, "VZip chunk too short");
        let footer = &data[data.len() - 10..];
        let size = u32::from_le_bytes(footer[4..8].try_into()?) as u64;
        let mut stream = Vec::with_capacity(data.len() + 8);
        stream.extend_from_slice(&data[7..12]);
        stream.extend_from_slice(&size.to_le_bytes());
        stream.extend_from_slice(&data[12..data.len() - 10]);
        let mut out = Vec::with_capacity(expected);
        lzma_rs::lzma_decompress(&mut Cursor::new(stream), &mut out)
            .map_err(|e| anyhow::anyhow!("lzma: {e:?}"))?;
        Ok(out)
    } else if data.starts_with(b"PK\x03\x04") {
        unzip_single(data)
    } else {
        bail!("unknown chunk compression {:02x?}", &data[..4.min(data.len())])
    }
}

/// Adler-32 seeded with zero instead of one, which is what Steam stores per chunk.
pub fn adler32_zero(data: &[u8]) -> u32 {
    const MOD: u32 = 65521;
    let (mut a, mut b) = (0u32, 0u32);
    for block in data.chunks(5552) {
        for &byte in block {
            a += byte as u32;
            b += a;
        }
        a %= MOD;
        b %= MOD;
    }
    (b << 16) | a
}

#[cfg(test)]
mod tests {
    use super::*;
    use aes::cipher::{BlockEncryptMut, block_padding::Pkcs7};

    #[test]
    fn decrypts_steam_symmetric_scheme() {
        let key = [7u8; 32];
        let iv = [3u8; 16];
        let msg = b"hello depot filenames\0\0";
        let mut buf = vec![0u8; msg.len() + 16];
        buf[..msg.len()].copy_from_slice(msg);
        let ct = cbc::Encryptor::<Aes256>::new(&key.into(), &iv.into())
            .encrypt_padded_mut::<Pkcs7>(&mut buf, msg.len())
            .unwrap()
            .to_vec();
        let mut enc_iv = GenericArray::clone_from_slice(&iv);
        ecb::Encryptor::<Aes256>::new(&key.into()).encrypt_block_mut(&mut enc_iv);
        let mut data = enc_iv.to_vec();
        data.extend(ct);
        assert_eq!(symmetric_decrypt(&key, &data).unwrap(), msg);
    }

    #[test]
    fn adler_seeded_with_zero() {
        assert_eq!(adler32_zero(b""), 0);
        assert_eq!(adler32_zero(b"a"), (97 << 16) | 97);
    }
}
