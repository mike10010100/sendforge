//! Pure-Rust Git Packfile v2 (`.idx` + `.pack`) reader and delta reconstruction engine.
//!
//! Supports `.idx` v2 fanout binary search, 32-bit and 64-bit large offsets,
//! `OBJ_COMMIT`/`OBJ_TREE`/`OBJ_BLOB`/`OBJ_TAG`, `OBJ_OFS_DELTA`, and `OBJ_REF_DELTA`
//! (including cross-pack and loose-object delta bases), with full SHA-1 verification.

use std::collections::HashSet;
use std::fs::{self, File};
use std::io::{BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use flate2::bufread::ZlibDecoder;

use crate::error::{Result, SendforgeError};
use crate::repo::objects::{compute_object_sha, read_object_with_depth, ObjectType, RawObject};

const IDX_V2_MAGIC: [u8; 4] = [0xff, 0x74, 0x4f, 0x63];
const PACK_MAGIC: [u8; 4] = *b"PACK";
const FANOUT_ENTRIES: usize = 256;
const IDX_HEADER_SIZE: usize = 8;
const FANOUT_TABLE_SIZE: usize = FANOUT_ENTRIES * 4;
const IDX_TRAILER_SIZE: usize = 40; // 20-byte pack checksum + 20-byte idx checksum
const MAX_DELTA_DEPTH: usize = 64;
const MAX_OBJECT_BYTES: usize = 128 * 1024 * 1024; // 128 MiB safety cap

/// Parsed Git `.idx` v2 packfile index.
#[derive(Debug, Clone)]
pub struct PackIndex {
    fanout: [u32; FANOUT_ENTRIES],
    object_count: usize,
    raw: Vec<u8>,
}

impl PackIndex {
    /// Parses a Git `.idx` v2 byte buffer with full structural and bounds validation.
    ///
    /// # Errors
    /// Returns `SendforgeError::InvalidObject` if the index header, version, fanout table,
    /// or byte length is malformed.
    pub fn parse(raw: Vec<u8>) -> Result<Self> {
        let min_size = IDX_HEADER_SIZE + FANOUT_TABLE_SIZE + IDX_TRAILER_SIZE;
        if raw.len() < min_size {
            return Err(SendforgeError::InvalidObject(format!(
                "Pack index too small: {} bytes",
                raw.len()
            )));
        }

        if raw[..4] != IDX_V2_MAGIC {
            return Err(SendforgeError::InvalidObject(
                "Unsupported pack index format (expected v2 magic)".into(),
            ));
        }

        let version = read_be_u32(&raw, 4)?;
        if version != 2 {
            return Err(SendforgeError::InvalidObject(format!(
                "Unsupported pack index version: {version}"
            )));
        }

        let mut fanout = [0u32; FANOUT_ENTRIES];
        let mut prev = 0u32;
        for (i, slot) in fanout.iter_mut().enumerate() {
            let val = read_be_u32(&raw, IDX_HEADER_SIZE + i * 4)?;
            if val < prev {
                return Err(SendforgeError::InvalidObject(format!(
                    "Non-monotonic pack index fanout table at index {i}"
                )));
            }
            *slot = val;
            prev = val;
        }

        let object_count = usize::try_from(fanout[FANOUT_ENTRIES - 1]).map_err(|_| {
            SendforgeError::InvalidObject("Pack index object count overflows usize".into())
        })?;

        // Layout: header(8) + fanout(1024) + oids(20*N) + crc32(4*N) + offsets32(4*N) + large_offsets(8*M) + trailer(40)
        let fixed_tables = object_count
            .checked_mul(28)
            .and_then(|n| n.checked_add(min_size))
            .ok_or_else(|| {
                SendforgeError::InvalidObject("Pack index table size overflow".into())
            })?;

        if raw.len() < fixed_tables {
            return Err(SendforgeError::InvalidObject(format!(
                "Truncated pack index: expected at least {fixed_tables} bytes, got {}",
                raw.len()
            )));
        }

        Ok(Self {
            fanout,
            object_count,
            raw,
        })
    }

    /// Returns the total number of objects indexed by this `.idx` file.
    #[must_use]
    pub const fn object_count(&self) -> usize {
        self.object_count
    }

    /// Looks up a 20-byte binary SHA-1 OID and returns its byte offset in the companion `.pack` file.
    ///
    /// # Errors
    /// Returns `SendforgeError::InvalidObject` if an 8-byte large offset table entry is out of bounds.
    pub fn find_offset(&self, sha_bytes: &[u8; 20]) -> Result<Option<u64>> {
        let first_byte = usize::from(sha_bytes[0]);
        let start = if first_byte == 0 {
            0usize
        } else {
            usize::try_from(self.fanout[first_byte - 1]).map_err(|_| {
                SendforgeError::InvalidObject("Pack index fanout bound overflow".into())
            })?
        };
        let end = usize::try_from(self.fanout[first_byte]).map_err(|_| {
            SendforgeError::InvalidObject("Pack index fanout bound overflow".into())
        })?;

        if start >= end {
            return Ok(None);
        }

        let oids_base = IDX_HEADER_SIZE + FANOUT_TABLE_SIZE;
        let mut lo = start;
        let mut hi = end;

        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            let entry_pos = oids_base + mid * 20;
            let candidate = self.raw.get(entry_pos..entry_pos + 20).ok_or_else(|| {
                SendforgeError::InvalidObject("Pack index OID out of bounds".into())
            })?;

            match candidate.cmp(sha_bytes.as_slice()) {
                std::cmp::Ordering::Equal => {
                    let offset = self.read_offset_for_index(mid)?;
                    return Ok(Some(offset));
                }
                std::cmp::Ordering::Less => lo = mid + 1,
                std::cmp::Ordering::Greater => hi = mid,
            }
        }

        Ok(None)
    }

    fn read_offset_for_index(&self, index: usize) -> Result<u64> {
        let offsets32_base =
            IDX_HEADER_SIZE + FANOUT_TABLE_SIZE + self.object_count * 20 + self.object_count * 4;
        let raw_off = read_be_u32(&self.raw, offsets32_base + index * 4)?;

        if (raw_off & 0x8000_0000) == 0 {
            return Ok(u64::from(raw_off));
        }

        let large_idx = usize::try_from(raw_off & 0x7fff_ffff).map_err(|_| {
            SendforgeError::InvalidObject("Pack index 64-bit offset index overflow".into())
        })?;
        let large_table_base = offsets32_base + self.object_count * 4;
        let large_entry_pos = large_idx
            .checked_mul(8)
            .and_then(|n| large_table_base.checked_add(n))
            .ok_or_else(|| {
                SendforgeError::InvalidObject("Pack index 64-bit offset table overflow".into())
            })?;

        let data_limit = self.raw.len().saturating_sub(IDX_TRAILER_SIZE);
        if large_entry_pos + 8 > data_limit {
            return Err(SendforgeError::InvalidObject(
                "Pack index 64-bit offset entry out of bounds".into(),
            ));
        }

        read_be_u64(&self.raw, large_entry_pos)
    }
}

fn read_be_u32(buf: &[u8], offset: usize) -> Result<u32> {
    let slice = buf
        .get(offset..offset + 4)
        .ok_or_else(|| SendforgeError::InvalidObject("Unexpected EOF reading u32".into()))?;
    let bytes: [u8; 4] = slice
        .try_into()
        .map_err(|_| SendforgeError::InvalidObject("Invalid u32 slice length".into()))?;
    Ok(u32::from_be_bytes(bytes))
}

fn read_be_u64(buf: &[u8], offset: usize) -> Result<u64> {
    let slice = buf
        .get(offset..offset + 8)
        .ok_or_else(|| SendforgeError::InvalidObject("Unexpected EOF reading u64".into()))?;
    let bytes: [u8; 8] = slice
        .try_into()
        .map_err(|_| SendforgeError::InvalidObject("Invalid u64 slice length".into()))?;
    Ok(u64::from_be_bytes(bytes))
}

fn read_delta_varint(delta: &[u8], pos: &mut usize) -> Result<usize> {
    let mut size: usize = 0;
    let mut shift: u32 = 0;

    loop {
        let byte = *delta.get(*pos).ok_or_else(|| {
            SendforgeError::InvalidObject("Truncated LEB128 varint in Git delta stream".into())
        })?;
        *pos += 1;

        if shift >= usize::BITS {
            return Err(SendforgeError::InvalidObject(
                "Git delta varint shift overflow".into(),
            ));
        }

        let part = usize::from(byte & 0x7f)
            .checked_shl(shift)
            .ok_or_else(|| SendforgeError::InvalidObject("Git delta size overflow".into()))?;
        size = size
            .checked_add(part)
            .ok_or_else(|| SendforgeError::InvalidObject("Git delta size overflow".into()))?;

        if (byte & 0x80) == 0 {
            break;
        }
        shift += 7;
    }

    Ok(size)
}

/// Applies a Git binary delta stream to a base object payload, returning the reconstructed bytes.
///
/// # Errors
/// Returns `SendforgeError::InvalidObject` if sizes mismatch, opcodes are invalid (`0x00`),
/// or any COPY/INSERT instruction exceeds source or destination bounds.
pub fn apply_git_delta(base: &[u8], delta: &[u8]) -> Result<Vec<u8>> {
    let mut pos = 0;
    let expected_base_len = read_delta_varint(delta, &mut pos)?;
    if expected_base_len != base.len() {
        return Err(SendforgeError::InvalidObject(format!(
            "Git delta base size mismatch: expected {expected_base_len}, got {}",
            base.len()
        )));
    }

    let target_len = read_delta_varint(delta, &mut pos)?;
    if target_len > MAX_OBJECT_BYTES {
        return Err(SendforgeError::InvalidObject(format!(
            "Git delta target size {target_len} exceeds safety limit"
        )));
    }

    let mut out = Vec::with_capacity(target_len);

    while pos < delta.len() {
        let cmd = delta[pos];
        pos += 1;

        if (cmd & 0x80) != 0 {
            // COPY instruction from base buffer
            let mut copy_offset: usize = 0;
            let mut copy_size: usize = 0;

            for bit in 0..4u32 {
                if (cmd & (1 << bit)) != 0 {
                    let b = *delta.get(pos).ok_or_else(|| {
                        SendforgeError::InvalidObject("Truncated delta COPY offset".into())
                    })?;
                    pos += 1;
                    copy_offset |= usize::from(b) << (bit * 8);
                }
            }

            for bit in 0..3u32 {
                if (cmd & (1 << (bit + 4))) != 0 {
                    let b = *delta.get(pos).ok_or_else(|| {
                        SendforgeError::InvalidObject("Truncated delta COPY size".into())
                    })?;
                    pos += 1;
                    copy_size |= usize::from(b) << (bit * 8);
                }
            }

            if copy_size == 0 {
                copy_size = 0x10000;
            }

            let copy_end = copy_offset.checked_add(copy_size).ok_or_else(|| {
                SendforgeError::InvalidObject("Delta COPY range arithmetic overflow".into())
            })?;
            let slice = base.get(copy_offset..copy_end).ok_or_else(|| {
                SendforgeError::InvalidObject(format!(
                    "Delta COPY out of bounds: {copy_offset}..{copy_end} (base len {})",
                    base.len()
                ))
            })?;

            if out.len() + slice.len() > target_len {
                return Err(SendforgeError::InvalidObject(
                    "Delta COPY exceeds declared target size".into(),
                ));
            }
            out.extend_from_slice(slice);
        } else if cmd > 0 {
            // INSERT literal bytes from delta stream
            let insert_len = usize::from(cmd);
            let insert_end = pos + insert_len;
            let literal = delta.get(pos..insert_end).ok_or_else(|| {
                SendforgeError::InvalidObject("Truncated delta INSERT payload".into())
            })?;
            pos = insert_end;

            if out.len() + literal.len() > target_len {
                return Err(SendforgeError::InvalidObject(
                    "Delta INSERT exceeds declared target size".into(),
                ));
            }
            out.extend_from_slice(literal);
        } else {
            return Err(SendforgeError::InvalidObject(
                "Invalid reserved Git delta opcode 0x00".into(),
            ));
        }
    }

    if out.len() != target_len {
        return Err(SendforgeError::InvalidObject(format!(
            "Git delta output size mismatch: expected {target_len}, got {}",
            out.len()
        )));
    }

    Ok(out)
}

fn read_byte<R: Read>(reader: &mut R) -> Result<u8> {
    let mut b = [0u8; 1];
    reader.read_exact(&mut b).map_err(|e| {
        SendforgeError::InvalidObject(format!("Unexpected EOF reading packfile stream: {e}"))
    })?;
    Ok(b[0])
}

fn read_pack_entry_header<R: Read>(reader: &mut R) -> Result<(u8, usize)> {
    let first = read_byte(reader)?;
    let raw_type = (first >> 4) & 0x07;
    let mut size = usize::from(first & 0x0f);
    let mut shift: u32 = 4;
    let mut b = first;

    while (b & 0x80) != 0 {
        b = read_byte(reader)?;
        if shift >= usize::BITS {
            return Err(SendforgeError::InvalidObject(
                "Pack object header size overflow".into(),
            ));
        }
        let part = usize::from(b & 0x7f)
            .checked_shl(shift)
            .ok_or_else(|| SendforgeError::InvalidObject("Pack object size overflow".into()))?;
        size = size
            .checked_add(part)
            .ok_or_else(|| SendforgeError::InvalidObject("Pack object size overflow".into()))?;
        shift += 7;
    }

    if size > MAX_OBJECT_BYTES {
        return Err(SendforgeError::InvalidObject(format!(
            "Pack object size {size} exceeds safety limit"
        )));
    }

    Ok((raw_type, size))
}

fn read_ofs_delta_distance<R: Read>(reader: &mut R) -> Result<u64> {
    let mut b = read_byte(reader)?;
    let mut ofs = u64::from(b & 0x7f);

    while (b & 0x80) != 0 {
        b = read_byte(reader)?;
        ofs = ofs
            .checked_add(1)
            .and_then(|v| v.checked_shl(7))
            .map(|v| v | u64::from(b & 0x7f))
            .ok_or_else(|| {
                SendforgeError::InvalidObject("OFS_DELTA negative offset overflow".into())
            })?;
    }

    Ok(ofs)
}

fn inflate_exact_pack_stream(
    reader: &mut BufReader<File>,
    expected_size: usize,
) -> Result<Vec<u8>> {
    let mut decoder = ZlibDecoder::new(reader);
    let mut payload = Vec::with_capacity(expected_size.min(65536));
    let mut buf = [0u8; 8192];

    loop {
        let n = decoder.read(&mut buf).map_err(|e| {
            SendforgeError::Decompression(format!("Failed to inflate packed object stream: {e}"))
        })?;
        if n == 0 {
            break;
        }
        if payload.len() + n > MAX_OBJECT_BYTES {
            return Err(SendforgeError::InvalidObject(
                "Inflated pack object exceeds safety limit".into(),
            ));
        }
        payload.extend_from_slice(&buf[..n]);
    }

    if payload.len() != expected_size {
        return Err(SendforgeError::InvalidObject(format!(
            "Packed object size mismatch: header declared {expected_size}, inflated {}",
            payload.len()
        )));
    }

    Ok(payload)
}

fn verify_pack_header(file: &mut File) -> Result<()> {
    let mut header = [0u8; 12];
    file.seek(SeekFrom::Start(0))?;
    file.read_exact(&mut header)
        .map_err(|e| SendforgeError::InvalidObject(format!("Truncated packfile header: {e}")))?;
    if header[..4] != PACK_MAGIC {
        return Err(SendforgeError::InvalidObject(
            "Invalid packfile magic (expected PACK)".into(),
        ));
    }
    let version = read_be_u32(&header, 4)?;
    if version != 2 && version != 3 {
        return Err(SendforgeError::InvalidObject(format!(
            "Unsupported packfile version: {version}"
        )));
    }
    Ok(())
}

fn read_pack_object_at_offset(
    repo_path: &Path,
    pack_path: &Path,
    offset: u64,
    visited_offsets: &mut HashSet<u64>,
    depth: usize,
) -> Result<RawObject> {
    if depth > MAX_DELTA_DEPTH {
        return Err(SendforgeError::InvalidObject(format!(
            "Packfile delta recursion depth exceeded limit of {MAX_DELTA_DEPTH}"
        )));
    }
    if !visited_offsets.insert(offset) {
        return Err(SendforgeError::InvalidObject(format!(
            "Circular OFS_DELTA cycle detected at pack offset {offset}"
        )));
    }

    let mut file = File::open(pack_path)?;
    if depth == 0 {
        verify_pack_header(&mut file)?;
    }

    let file_len = file.metadata()?.len();
    if offset < 12 || offset >= file_len.saturating_sub(20) {
        return Err(SendforgeError::InvalidObject(format!(
            "Pack offset {offset} out of bounds for pack length {file_len}"
        )));
    }

    file.seek(SeekFrom::Start(offset))?;
    let mut reader = BufReader::new(file);
    let (raw_type, expected_size) = read_pack_entry_header(&mut reader)?;

    match raw_type {
        1..=4 => {
            let obj_type = match raw_type {
                1 => ObjectType::Commit,
                2 => ObjectType::Tree,
                3 => ObjectType::Blob,
                _ => ObjectType::Tag,
            };
            let data = inflate_exact_pack_stream(&mut reader, expected_size)?;
            Ok(RawObject {
                object_type: obj_type,
                size: data.len(),
                data,
            })
        }
        6 => {
            // OBJ_OFS_DELTA
            let distance = read_ofs_delta_distance(&mut reader)?;
            if distance == 0 || distance >= offset {
                return Err(SendforgeError::InvalidObject(format!(
                    "Invalid OFS_DELTA distance {distance} at offset {offset}"
                )));
            }
            let base_offset = offset - distance;
            let delta = inflate_exact_pack_stream(&mut reader, expected_size)?;
            let base = read_pack_object_at_offset(
                repo_path,
                pack_path,
                base_offset,
                visited_offsets,
                depth + 1,
            )?;
            let data = apply_git_delta(&base.data, &delta)?;
            Ok(RawObject {
                object_type: base.object_type,
                size: data.len(),
                data,
            })
        }
        7 => {
            // OBJ_REF_DELTA
            let mut base_sha_bytes = [0u8; 20];
            reader.read_exact(&mut base_sha_bytes).map_err(|e| {
                SendforgeError::InvalidObject(format!("Truncated REF_DELTA base SHA-1: {e}"))
            })?;
            let base_sha = hex::encode(base_sha_bytes);
            let delta = inflate_exact_pack_stream(&mut reader, expected_size)?;
            let base = read_object_with_depth(repo_path, &base_sha, depth + 1)?;
            let data = apply_git_delta(&base.data, &delta)?;
            Ok(RawObject {
                object_type: base.object_type,
                size: data.len(),
                data,
            })
        }
        other => Err(SendforgeError::InvalidObject(format!(
            "Unsupported Git pack object type: {other}"
        ))),
    }
}

fn discover_pack_pairs(repo_path: &Path) -> Result<Vec<(PathBuf, PathBuf)>> {
    let pack_dir = repo_path.join("objects").join("pack");
    if !pack_dir.is_dir() {
        return Ok(Vec::new());
    }

    let mut pairs = Vec::new();
    for entry_res in fs::read_dir(&pack_dir)? {
        let entry = entry_res?;
        let idx_path = entry.path();
        if idx_path
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("idx"))
        {
            let pack_path = idx_path.with_extension("pack");
            if pack_path.is_file() {
                pairs.push((idx_path, pack_path));
            }
        }
    }

    pairs.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(pairs)
}

/// Reads and verifies a Git object from `<repo>/objects/pack/*.{idx,pack}`.
///
/// # Errors
/// Returns `SendforgeError::ObjectNotFound` if the SHA is not indexed in any packfile,
/// `SendforgeError::InvalidRef` if `sha` is not a valid 40-char hex SHA-1, or
/// `SendforgeError::InvalidObject` / `SendforgeError::Decompression` on corrupt pack data.
pub fn read_packed_object(repo_path: &Path, sha: &str) -> Result<RawObject> {
    read_packed_object_with_depth(repo_path, sha, 0)
}

pub(crate) fn read_packed_object_with_depth(
    repo_path: &Path,
    sha: &str,
    depth: usize,
) -> Result<RawObject> {
    if depth > MAX_DELTA_DEPTH {
        return Err(SendforgeError::InvalidObject(format!(
            "Packfile delta recursion depth exceeded limit of {MAX_DELTA_DEPTH}"
        )));
    }
    if sha.len() != 40 || !sha.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(SendforgeError::InvalidRef(format!(
            "Object SHA must be 40 hex characters: {sha}"
        )));
    }

    let sha_lower = sha.to_ascii_lowercase();
    let decoded = hex::decode(&sha_lower)
        .map_err(|e| SendforgeError::InvalidRef(format!("Invalid hex SHA {sha}: {e}")))?;
    let sha_bytes: [u8; 20] = decoded
        .try_into()
        .map_err(|_| SendforgeError::InvalidRef(format!("Invalid SHA byte length: {sha}")))?;

    let pairs = discover_pack_pairs(repo_path)?;
    for (idx_path, pack_path) in pairs {
        let idx_bytes = fs::read(&idx_path)?;
        let index = PackIndex::parse(idx_bytes)?;
        if let Some(offset) = index.find_offset(&sha_bytes)? {
            let mut visited_offsets = HashSet::new();
            let raw = read_pack_object_at_offset(
                repo_path,
                &pack_path,
                offset,
                &mut visited_offsets,
                depth,
            )?;

            let computed = compute_object_sha(raw.object_type, &raw.data);
            if computed != sha_lower {
                return Err(SendforgeError::InvalidObject(format!(
                    "Packed object SHA-1 mismatch for {sha}: computed {computed}"
                )));
            }

            return Ok(raw);
        }
    }

    Err(SendforgeError::ObjectNotFound(sha.to_string()))
}
