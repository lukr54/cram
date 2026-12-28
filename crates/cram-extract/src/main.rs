//! `cram-extract <archive.cram> <dest-dir> [-p <password>]`, a **standalone** extractor for the
//! `.cram` v1 format (see docs/CRAM_FORMAT.md).
//!
//! This binary shares **no code** with `cram-core`. It is an independent, from-the-spec reader whose
//! whole job is to get your files back out of a `.cram` with the smallest possible trusted surface:
//! four pure-Rust decode crates (XZ, zstd, AES-GCM, Argon2) and the standard library, nothing else;
//! no chunker, no hasher, no parallel engine, no writer. That makes it (a) a second, independent
//! implementation that validates the frozen format really is implementable from the document alone,
//! and (b) a tiny auditable recovery tool you can build and run even if the main Cram tool is gone.
//!
//! It enforces every mandatory reader check from spec §9 (bounds by subtraction, exact `raw_len`,
//! `size == Σ chunk length`, KDF caps, the anti-amplification budget, no allocation from untrusted
//! counts) and refuses unsafe entry paths, so pointing it at a hostile archive is safe.
//!
//! It also doubles as the **self-extractor toolkit**: `--make-sfx <archive.cram> <out.exe>` appends a
//! `.cram` payload to a copy of this binary, producing a standalone `.exe` that extracts itself on any
//! Windows machine with nothing installed, the interop escape hatch that keeps `.cram` from ever
//! being a dead end. When run with an embedded payload it self-extracts through this same safe reader.

use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use aes_gcm::aead::{Aead, KeyInit, Payload};
use aes_gcm::{Aes256Gcm, Key, Nonce};
use argon2::{Algorithm, Argon2, Params, Version};

// ---- format constants (docs/CRAM_FORMAT.md §2–§11) ----
const MAGIC: &[u8; 6] = b"CRAM\x1b\x01";
const VERSION: u8 = 1;
/// Archives that contain a per-entry transform (see `XFORM_LEPTON`). The entry record then carries a
/// trailing transform byte; everything else is identical to v1.
const VERSION_XFORM: u8 = 2;
/// Entry stored exactly as read.
const XFORM_NONE: u8 = 0;
/// Entry stored as a Lepton stream, the original JPEG is reconstructed byte-for-byte on the way out.
/// This reader must be able to reverse anything the writer does, or a photo archive would not be
/// recoverable with the very tool that exists to recover it.
const XFORM_LEPTON: u8 = 1;
/// Bounds a transformed entry's declared size against the stream actually stored (see the reference
/// reader): stops a hostile index inflating the anti-amplification budget.
const MAX_XFORM_EXPANSION: u64 = 64;
const HEADER_LEN: u64 = 8;
const TRAILER_LEN: u64 = 22;
const CRYPTO_BLOCK_LEN: u64 = 28; // salt(16) + m/t/p (u32 each)
const FLAG_ENCRYPTED: u8 = 0x01;
const SALT_LEN: usize = 16;
const NONCE_LEN: usize = 12;
const TAG_LEN: usize = 16;

const CODEC_STORE: u8 = 0;
const CODEC_XZ: u8 = 1;
const CODEC_ZSTD: u8 = 2;

const MAX_PACK_RAW: u64 = 64 * 1024 * 1024;
// Caps on the Argon2 params READ from an untrusted archive. Enforced before the KDF allocates, these
// bound both the memory AND the CPU a single password attempt can cost. Kept comfortably above the
// only writer's fixed 19 MiB / t=2 (see cram-core), but far below the old 1 GiB / t=64 ceiling, which
// let a hostile header demand ~64 GiB of memory traffic per "wrong password", a nuisance DoS.
const MAX_ARGON_M: u32 = 262_144; // 256 MiB (in KiB)
const MAX_ARGON_T: u32 = 8;
const MAX_ARGON_P: u32 = 16;
const INDEX_AAD: &[u8] = b"cram-index";
/// Total decompression WORK may be at most `RE_DECODE_FACTOR × total output` (see `Archive::budget`).
const RE_DECODE_FACTOR: u64 = 16;
const MIN_DECOMP_BUDGET: u64 = 256 * 1024 * 1024;
/// Bound the decompressed-pack cache; dedup means packs are reused across entries, but a recovery
/// tool must stay memory-bounded on a large archive.
const CACHE_CAP: usize = 256 * 1024 * 1024;
/// Reject entry paths deeper than this many components (matches the reference reader's hostile-archive
/// depth guard, so a crafted deep path can't drive pathological per-component work).
const MAX_PATH_DEPTH: usize = 4096;

// ---- self-extracting (SFX) trailer ----
// An SFX executable is `<cram-extract stub bytes> ++ <.cram payload> ++ trailer`. The 24-byte trailer
// at EOF lets the stub find its own embedded payload: payload_offset(u64 LE) | payload_len(u64 LE) |
// magic(8). A plain `cram-extract` has no trailer, so it runs as the ordinary extractor.
const SFX_MAGIC: &[u8; 8] = b"CRAMSFX1";
const SFX_TRAILER_LEN: u64 = 24;

type R<T> = Result<T, String>;

fn err<T>(msg: impl Into<String>) -> R<T> {
    Err(msg.into())
}

// ---- bounds-checked cursor over the (decrypted) index bytes ----
struct Cur<'a> {
    b: &'a [u8],
    p: usize,
}
impl<'a> Cur<'a> {
    fn new(b: &'a [u8]) -> Self {
        Cur { b, p: 0 }
    }
    fn take(&mut self, n: usize) -> R<&'a [u8]> {
        let end = self.p.checked_add(n).ok_or("index overflow")?;
        let s = self.b.get(self.p..end).ok_or("index truncated")?;
        self.p = end;
        Ok(s)
    }
    fn u8(&mut self) -> R<u8> {
        Ok(self.take(1)?[0])
    }
    fn u32(&mut self) -> R<u32> {
        Ok(u32::from_le_bytes(self.take(4)?.try_into().unwrap()))
    }
    fn u64(&mut self) -> R<u64> {
        Ok(u64::from_le_bytes(self.take(8)?.try_into().unwrap()))
    }
}

#[derive(Clone, Copy)]
struct PackLoc {
    file_offset: u64,
    comp_len: u64,
    raw_len: u32,
    codec: u8,
}
#[derive(Clone, Copy)]
struct ChunkLoc {
    pack_id: u32,
    offset: u32,
    length: u32,
}
struct EntryMeta {
    /// Sanitized, forward-slash display path (set after `sanitize`); the raw index name before that.
    name: String,
    /// Safe relative filesystem path (set once the entry passes sanitization). Unsafe entries are
    /// dropped in `Archive::open`, so every retained entry has a real path here.
    safe: PathBuf,
    is_dir: bool,
    size: u64,
    chunk_ids: Vec<u32>,
    /// Reversible transform applied to the stored bytes (`XFORM_NONE` / `XFORM_LEPTON`).
    transform: u8,
}

/// Parse the plaintext index (§6). Counts are never used to pre-size an allocation (§9.11).
fn deserialize_index(buf: &[u8], version: u8) -> R<(Vec<PackLoc>, Vec<ChunkLoc>, Vec<EntryMeta>)> {
    let mut c = Cur::new(buf);
    let np = c.u32()?;
    let mut packs = Vec::new();
    for _ in 0..np {
        packs.push(PackLoc {
            file_offset: c.u64()?,
            comp_len: c.u64()?,
            raw_len: c.u32()?,
            codec: c.u8()?,
        });
    }
    let nc = c.u32()?;
    let mut chunks = Vec::new();
    for _ in 0..nc {
        chunks.push(ChunkLoc {
            pack_id: c.u32()?,
            offset: c.u32()?,
            length: c.u32()?,
        });
    }
    let ne = c.u32()?;
    let mut entries = Vec::new();
    for _ in 0..ne {
        let is_dir = c.u8()? != 0;
        let name_len = c.u32()? as usize;
        let name =
            String::from_utf8(c.take(name_len)?.to_vec()).map_err(|_| "entry name is not utf-8")?;
        let size = c.u64()?;
        let _mode = c.u32()?; // permissions, not applied by this minimal extractor
        let nci = c.u32()?;
        let mut chunk_ids = Vec::new();
        for _ in 0..nci {
            chunk_ids.push(c.u32()?);
        }
        let transform = if version >= VERSION_XFORM {
            let t = c.u8()?;
            if t != XFORM_NONE && t != XFORM_LEPTON {
                return err(format!("unknown entry transform {t}"));
            }
            t
        } else {
            XFORM_NONE
        };
        entries.push(EntryMeta {
            name,
            safe: PathBuf::new(), // filled in Archive::open after sanitization
            is_dir,
            size,
            chunk_ids,
            transform,
        });
    }
    Ok((packs, chunks, entries))
}

/// Windows reserved device names, matches the reference `is_reserved_dos_name`: the device is
/// matched on the stem before the first '.', ignoring the trailing spaces/dots that Win32 also
/// ignores (so `CON`, `CON.`, `CON ` and `CON.txt` all match), and covers `CONIN$`/`CONOUT$`,
/// `COM0-9`/`LPT0-9`, and the superscript `COM¹/²/³` forms newer Windows reserves.
fn is_reserved_dos(comp: &str) -> bool {
    let trimmed = comp.trim_end_matches([' ', '.']);
    let stem = trimmed.split('.').next().unwrap_or(trimmed);
    let upper = stem.to_ascii_uppercase();
    if matches!(
        upper.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    ) {
        return true;
    }
    let rest = upper
        .strip_prefix("COM")
        .or_else(|| upper.strip_prefix("LPT"));
    matches!(
        rest,
        Some(
            "0" | "1"
                | "2"
                | "3"
                | "4"
                | "5"
                | "6"
                | "7"
                | "8"
                | "9"
                | "\u{00B9}"
                | "\u{00B2}"
                | "\u{00B3}"
        )
    )
}

/// Normalize an archive entry name into a SAFE RELATIVE path, or `None` if it is unsafe. Mirrors the
/// reference reader's `EntryPath::from_raw`: rejects `..`, absolute/drive (`:`) and NUL, caps path
/// depth ([`MAX_PATH_DEPTH`]), and mangles Windows reserved device names (prefixing `_`) so the file
/// is kept under a safe name rather than opening a device. The caller joins the result under `dest`.
fn sanitize(name: &str) -> Option<PathBuf> {
    let mut out = PathBuf::new();
    let mut depth = 0usize;
    for comp in name.replace('\\', "/").split('/') {
        let c = match comp {
            "" | "." => continue,
            ".." => return None,
            c if c.contains(':') || c.contains('\0') => return None,
            c => c,
        };
        depth += 1;
        if depth > MAX_PATH_DEPTH {
            return None;
        }
        if is_reserved_dos(c) {
            out.push(format!("_{c}"));
        } else {
            out.push(c);
        }
    }
    if out.as_os_str().is_empty() {
        None
    } else {
        Some(out)
    }
}

fn derive_key(password: &str, salt: &[u8], m: u32, t: u32, p: u32) -> R<[u8; 32]> {
    if m > MAX_ARGON_M || t > MAX_ARGON_T || p > MAX_ARGON_P {
        return err("unreasonable KDF parameters");
    }
    let params = Params::new(m, t, p, Some(32)).map_err(|e| format!("argon2 params: {e}"))?;
    let a2 = Argon2::new(Algorithm::Argon2id, Version::V0x13, params);
    let mut key = [0u8; 32];
    a2.hash_password_into(password.as_bytes(), salt, &mut key)
        .map_err(|e| format!("argon2: {e}"))?;
    Ok(key)
}

/// Open a sealed blob `nonce(12) | ct | tag(16)` with AAD; a GCM failure is a wrong password / tamper.
fn gcm_open(cipher: &Aes256Gcm, blob: &[u8], aad: &[u8]) -> R<Vec<u8>> {
    if blob.len() < NONCE_LEN + TAG_LEN {
        return err("encrypted blob too short");
    }
    let (nonce, ct) = blob.split_at(NONCE_LEN);
    cipher
        .decrypt(Nonce::from_slice(nonce), Payload { msg: ct, aad })
        .map_err(|_| "wrong password or corrupt/tampered archive".to_string())
}

/// Read exactly `len` bytes at `offset`.
fn read_at(file: &mut File, offset: u64, len: usize) -> R<Vec<u8>> {
    file.seek(SeekFrom::Start(offset)).map_err(io_err)?;
    let mut buf = vec![0u8; len];
    file.read_exact(&mut buf).map_err(io_err)?;
    Ok(buf)
}

fn io_err(e: io::Error) -> String {
    format!("io error: {e}")
}

/// Decode one pack's raw bytes: decrypt (if encrypted), then decompress to EXACTLY `raw_len` (§9.8).
fn decode_pack(
    file: &mut File,
    p: &PackLoc,
    pack_id: u32,
    cipher: Option<&Aes256Gcm>,
) -> R<Vec<u8>> {
    let on_disk = read_at(file, p.file_offset, p.comp_len as usize)?;
    let comp = match cipher {
        Some(c) => gcm_open(c, &on_disk, &pack_id.to_le_bytes())?,
        None => on_disk,
    };
    let raw_len = p.raw_len as usize;
    let raw = match p.codec {
        CODEC_STORE => comp,
        CODEC_XZ => {
            // Bound to raw_len + 1: a stream decoding to MORE than raw_len yields raw_len+1 bytes and
            // is rejected by the exact-length check below (never silently truncated).
            let mut raw = Vec::with_capacity(raw_len);
            lzma_rust2::XzReader::new(comp.as_slice(), false)
                .take(p.raw_len as u64 + 1)
                .read_to_end(&mut raw)
                .map_err(|e| format!("xz decode: {e}"))?;
            raw
        }
        CODEC_ZSTD => zstd_decode(&comp, p.raw_len)?,
        other => return err(format!("unknown pack codec {other}")),
    };
    if raw.len() != raw_len {
        return err("pack decompressed to unexpected length");
    }
    Ok(raw)
}

/// Decode one zstd pack (§11), bounded to `raw_len + 1` like XZ so the exact-length check in
/// `decode_pack` sees an over-long frame instead of a truncated one.
///
/// A frame that carries a content checksum (§11: the writer sets it from this release on) has it
/// verified: the low 32 bits of the XXH64 of the decoded bytes must equal the four bytes stored at
/// the end of the frame. A frame without one, which is every zstd pack written before, decodes as it
/// always has. The frame must also end exactly at the end of the pack, or a flipped checksum flag
/// would turn the stored checksum into ignored trailing bytes.
fn zstd_decode(comp: &[u8], raw_len: u32) -> R<Vec<u8>> {
    let mut raw = Vec::with_capacity(raw_len as usize);
    let mut limited = ruzstd::decoding::StreamingDecoder::new(comp)
        .map_err(|e| format!("zstd init: {e}"))?
        .take(raw_len as u64 + 1);
    limited
        .read_to_end(&mut raw)
        .map_err(|e| format!("zstd decode: {e}"))?;
    if raw.len() != raw_len as usize {
        // `decode_pack` reports a wrong length for every codec alike. The checksum is only complete
        // once the whole frame has been drained, which an over-long frame never is.
        return Ok(raw);
    }
    let (rest, frame) = limited.into_inner().into_parts();
    if !rest.is_empty() {
        return err("zstd pack has bytes after its frame");
    }
    if let Some(stored) = frame.get_checksum_from_data() {
        if frame.get_calculated_checksum() != Some(stored) {
            return err("zstd pack content checksum mismatch");
        }
    }
    Ok(raw)
}

/// A byte-bounded FIFO cache of decompressed packs (dedup reuses packs across entries).
struct PackCache {
    map: HashMap<u32, std::rc::Rc<Vec<u8>>>,
    order: std::collections::VecDeque<u32>,
    bytes: usize,
}
impl PackCache {
    fn new() -> Self {
        PackCache {
            map: HashMap::new(),
            order: std::collections::VecDeque::new(),
            bytes: 0,
        }
    }
    fn insert(&mut self, id: u32, data: std::rc::Rc<Vec<u8>>) {
        if self.map.contains_key(&id) {
            return;
        }
        self.bytes = self.bytes.saturating_add(data.len());
        self.order.push_back(id);
        self.map.insert(id, data);
        while self.bytes > CACHE_CAP && self.order.len() > 1 {
            if let Some(old) = self.order.pop_front() {
                if let Some(d) = self.map.remove(&old) {
                    self.bytes -= d.len();
                }
            }
        }
    }
}

struct Archive {
    file: File,
    packs: Vec<PackLoc>,
    chunks: Vec<ChunkLoc>,
    entries: Vec<EntryMeta>,
    cipher: Option<Aes256Gcm>,
    /// Σ of the entries' declared sizes = the bytes extraction will write; the budget scales off this.
    total_out: u64,
    cache: PackCache,
    /// Cumulative decompressed bytes across the WHOLE run. Metering per entry (the old scheme)
    /// let an archive whose entries each stay under the budget, but which evict each other's
    /// packs from the cache, multiply total decompression without bound: N entries × budget of
    /// CPU work from a sub-megabyte file. The anti-bomb budget must cover the whole extraction.
    decompressed: u64,
}

impl Archive {
    fn open(path: &Path, password: Option<&str>) -> R<Archive> {
        let mut file = File::open(path).map_err(io_err)?;
        let file_len = file.metadata().map_err(io_err)?.len();
        if file_len < HEADER_LEN + TRAILER_LEN {
            return err("file too small to be a .cram archive");
        }

        // Header (§2).
        let head = read_at(&mut file, 0, HEADER_LEN as usize)?;
        if &head[..6] != MAGIC {
            return err("bad .cram header magic");
        }
        let version = head[6];
        if version != VERSION && version != VERSION_XFORM {
            return err(format!("unsupported .cram version {}", version));
        }
        if head[7] & !FLAG_ENCRYPTED != 0 {
            return err("unknown .cram header flags");
        }
        let encrypted = head[7] & FLAG_ENCRYPTED != 0;

        // Trailer (§7) → index location. Validate its magic BEFORE deriving any key: this proves the
        // file really is a .cram, so a forged header prefix can't force an (expensive) Argon2 pass on
        // an interactive open. The size gate above guarantees file_len >= HEADER_LEN + TRAILER_LEN.
        let trailer = read_at(&mut file, file_len - TRAILER_LEN, TRAILER_LEN as usize)?;
        if &trailer[16..22] != MAGIC {
            return err("bad .cram trailer magic");
        }

        // Crypto block (§3) + derive the cipher.
        let (cipher, packs_start) = if encrypted {
            if file_len < HEADER_LEN + CRYPTO_BLOCK_LEN + TRAILER_LEN {
                return err("encrypted .cram too small");
            }
            let cb = read_at(&mut file, HEADER_LEN, CRYPTO_BLOCK_LEN as usize)?;
            let salt = &cb[..SALT_LEN];
            let g = |i: usize| u32::from_le_bytes(cb[i..i + 4].try_into().unwrap());
            let (m, t, p) = (g(SALT_LEN), g(SALT_LEN + 4), g(SALT_LEN + 8));
            let password = password.ok_or("archive is encrypted; a password is required (-p)")?;
            let key = derive_key(password, salt, m, t, p)?;
            let cipher = Aes256Gcm::new(Key::<Aes256Gcm>::from_slice(&key));
            (Some(cipher), HEADER_LEN + CRYPTO_BLOCK_LEN)
        } else {
            (None, HEADER_LEN)
        };

        let index_offset = u64::from_le_bytes(trailer[0..8].try_into().unwrap());
        let index_len = u64::from_le_bytes(trailer[8..16].try_into().unwrap());
        let packs_end = file_len - TRAILER_LEN;
        // Overflow-safe range check by subtraction (§9.4).
        if index_offset < packs_start
            || index_len > packs_end
            || index_offset > packs_end - index_len
        {
            return err("index location out of range");
        }

        // Read + (if encrypted) decrypt the index (§5, §8). The GCM tag is the password verifier.
        let index_blob = read_at(&mut file, index_offset, index_len as usize)?;
        let index_bytes = match &cipher {
            Some(c) => gcm_open(c, &index_blob, INDEX_AAD)?,
            None => index_blob,
        };

        let (packs, chunks, entries) = deserialize_index(&index_bytes, version)?;

        // Cross-reference validation (§9.5–§9.7).
        for p in &packs {
            if p.file_offset < packs_start
                || p.comp_len > index_offset
                || p.file_offset > index_offset - p.comp_len
                || p.raw_len as u64 > MAX_PACK_RAW
            {
                return err("pack location out of range");
            }
        }
        for c in &chunks {
            let pack = packs
                .get(c.pack_id as usize)
                .ok_or("chunk references unknown pack")?;
            if c.offset as u64 + c.length as u64 > pack.raw_len as u64 {
                return err("chunk out of pack bounds");
            }
        }
        for e in &entries {
            let mut sum = 0u64;
            for &id in &e.chunk_ids {
                let c = chunks
                    .get(id as usize)
                    .ok_or("entry references unknown chunk")?;
                sum = sum.saturating_add(c.length as u64);
            }
            if e.transform != XFORM_NONE {
                // A transformed entry stores a smaller stream than the file it reconstructs, so the
                // equality cannot hold; the exact length is checked against the reconstruction below.
                if sum == 0 || e.size > sum.saturating_mul(MAX_XFORM_EXPANSION) {
                    return err("implausible size for a recompressed entry");
                }
            } else if sum != e.size {
                return err("entry size does not match its chunk lengths");
            }
        }

        // Sanitize names and DROP any entry whose path is unsafe (traversal / device / too deep), so a
        // hostile name is never listed and never extracted, matching the reference reader. Retained
        // entries carry their safe path. A safe path is still an arbitrary string: ESC and CR survive
        // sanitization, so anything that prints a name goes through `printable` as well.
        let total = entries.len();
        let entries: Vec<EntryMeta> = entries
            .into_iter()
            .filter_map(|m| {
                let safe = sanitize(&m.name)?;
                let name = safe.to_string_lossy().replace('\\', "/");
                Some(EntryMeta { name, safe, ..m })
            })
            .collect();
        let dropped = total - entries.len();
        if dropped > 0 {
            eprintln!(
                "warning: dropped {dropped} entr{} with unsafe path(s)",
                if dropped == 1 { "y" } else { "ies" }
            );
        }

        let total_out = entries
            .iter()
            .map(|e| e.size)
            .fold(0u64, u64::saturating_add);

        Ok(Archive {
            file,
            packs,
            chunks,
            entries,
            cipher,
            total_out,
            cache: PackCache::new(),
            decompressed: 0,
        })
    }

    /// Anti-bomb ceiling on total decompression WORK for the whole extraction: `RE_DECODE_FACTOR ×
    /// the bytes extraction will actually write` (Σ entry sizes, each already checked == Σ its chunk
    /// lengths). Bounds work-vs-output amplification without rejecting a legitimately large,
    /// highly-compressible archive, basing it on `file_len × ratio` wrongly refused a sparse /
    /// low-entropy archive compressing >1000:1.
    fn budget(&self) -> u64 {
        self.total_out
            .saturating_mul(RE_DECODE_FACTOR)
            .max(MIN_DECOMP_BUDGET)
    }

    fn get_pack(&mut self, id: u32) -> R<std::rc::Rc<Vec<u8>>> {
        if let Some(hit) = self.cache.map.get(&id) {
            return Ok(hit.clone());
        }
        let p = *self.packs.get(id as usize).ok_or("bad pack id")?;
        let raw = std::rc::Rc::new(decode_pack(&mut self.file, &p, id, self.cipher.as_ref())?);
        self.decompressed = self.decompressed.saturating_add(raw.len() as u64);
        self.cache.insert(id, raw.clone());
        Ok(raw)
    }

    /// Reconstruct one entry's body into `out`, metering decompression against the anti-bomb budget
    /// (cumulative across the whole run, see `Archive::decompressed`).
    fn write_entry(&mut self, idx: usize, out: &mut dyn Write) -> R<()> {
        // A recompressed JPEG is reassembled in full and then reversed, because a Lepton stream is one
        // arithmetic-coded unit and cannot be written out piecewise. The reconstructed length is
        // checked against the size the index declared, so this tool either hands back the exact
        // original file or says plainly that it could not.
        if self.entries[idx].transform == XFORM_LEPTON {
            let expected = self.entries[idx].size;
            let mut stored = Vec::new();
            self.write_raw(idx, &mut stored)?;
            let feats = lepton_jpeg::EnabledFeatures::compat_lepton_vector_write();
            let pool = lepton_jpeg::SingleThreadPool {};
            let mut restored = Vec::new();
            lepton_jpeg::decode_lepton(
                &mut std::io::Cursor::new(&stored[..]),
                &mut restored,
                &feats,
                &pool,
            )
            .map_err(|e| format!("could not reconstruct a recompressed JPEG: {e}"))?;
            if restored.len() as u64 != expected {
                return err(format!(
                    "recompressed entry reconstructed to {} bytes, expected {expected}",
                    restored.len()
                ));
            }
            return out.write_all(&restored).map_err(io_err);
        }
        self.write_raw(idx, out)
    }

    /// Write an entry's stored bytes verbatim (no transform reversal).
    fn write_raw(&mut self, idx: usize, out: &mut dyn Write) -> R<()> {
        let ids = std::mem::take(&mut self.entries[idx].chunk_ids);
        let budget = self.budget();
        let mut result = Ok(());
        for &cid in &ids {
            let c = self.chunks[cid as usize]; // validated in open()
            let raw = match self.get_pack(c.pack_id) {
                Ok(r) => r,
                Err(e) => {
                    result = Err(e);
                    break;
                }
            };
            if self.decompressed > budget {
                result = err("excessive decompression (possible bomb)");
                break;
            }
            let (s, e) = (c.offset as usize, c.offset as usize + c.length as usize);
            match raw.get(s..e) {
                Some(slice) => {
                    if let Err(err) = out.write_all(slice) {
                        result = Err(io_err(err));
                        break;
                    }
                }
                None => {
                    result = err("chunk out of pack bounds");
                    break;
                }
            }
        }
        self.entries[idx].chunk_ids = ids; // restore
        result
    }

    /// Extract every entry under `dest`. Unsafe entries were already dropped at open, so every entry
    /// here carries a validated relative `safe` path; just join it under `dest`.
    ///
    /// A decode failure removes the partial file and continues to the next entry, matching the
    /// reference engine. Returning at the first bad entry left a truncated file sitting on disk at a
    /// fraction of its real length and never attempted the rest, which matters most here: this is
    /// the self-extractor, and its recipient has no second tool to check the result with.
    ///
    /// `mark` is the download quarantine of the archive (or of the self-extractor), copied onto every
    /// file and every directory this run makes. See [`quarantine`].
    fn extract_all(&mut self, dest: &Path, mark: &quarantine::Mark) -> R<Extracted> {
        fs::create_dir_all(dest).map_err(io_err)?;
        let mut out = Extracted::default();
        for i in 0..self.entries.len() {
            let path = dest.join(&self.entries[i].safe);
            if self.entries[i].is_dir {
                mark.make_dirs(&path).map_err(io_err)?;
                out.dirs += 1;
                continue;
            }
            if let Some(parent) = path.parent() {
                mark.make_dirs(parent).map_err(io_err)?;
            }
            let f = match create_dest(&path) {
                Ok(f) => f,
                Err(e) => {
                    out.failures.push((self.entries[i].name.clone(), io_err(e)));
                    continue;
                }
            };
            mark.apply_open(&f, &path);
            let mut w = io::BufWriter::new(f);
            let mut outcome = self.write_entry(i, &mut w);
            if outcome.is_ok() {
                outcome = w.flush().map_err(io_err);
            }
            drop(w);
            match outcome {
                Ok(()) => out.files += 1,
                Err(e) => {
                    // Whatever reached the disk is a fragment, not a file. Leaving it behind hands
                    // the recipient a plausible-looking short file with no way to tell.
                    let _ = fs::remove_file(&path);
                    out.failures.push((self.entries[i].name.clone(), e));
                }
            }
        }
        Ok(out)
    }

    fn list(&self) {
        for e in &self.entries {
            let name = printable(&e.name);
            if e.is_dir {
                println!("  [d] {name}");
            } else {
                println!("  [f] {name} ({} bytes)", e.size);
            }
        }
    }
}

/// Entry names come out of the archive and are attacker-controlled: an ESC starts an ANSI sequence
/// the terminal obeys, and a newline forges a whole listing row. Render control characters visibly
/// rather than emitting them. Sanitization is not a substitute, a safe *path* still keeps ESC/CR/LF.
fn printable(name: &str) -> String {
    if !name.chars().any(char::is_control) {
        return name.to_string();
    }
    let mut out = String::with_capacity(name.len() + 8);
    for c in name.chars() {
        if c.is_control() {
            out.push_str(&format!("\\u{{{:04x}}}", c as u32));
        } else {
            out.push(c);
        }
    }
    out
}

/// Create an entry's file, or truncate the one already there, refusing anything at the path that is
/// not a regular file.
///
/// `File::create` follows a symbolic link and truncates its target, so a link planted at
/// `dest/name` turned an extraction into a write outside `dest` (reported against 1.3.1). The same
/// guard as cram-core's `engine::overwrite`, written again here because this crate shares no code
/// with it: `create_new` cannot follow a link, and the overwrite arm opens without following and
/// checks the open handle before truncating. A directory link above the final component is still
/// followed; cram never creates one, so one inside the destination is the user's own arrangement.
fn create_dest(p: &Path) -> io::Result<File> {
    match File::create_new(p) {
        Ok(f) => return Ok(f),
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e),
    }
    let f = open_regular(p).map_err(|e| {
        let what = match fs::symlink_metadata(p) {
            Ok(m) if m.file_type().is_symlink() => "a symbolic link",
            Ok(m) if !m.is_file() => "not a regular file",
            _ => return e,
        };
        io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!("refusing to write through {what} already at this path ({e})"),
        )
    })?;
    f.set_len(0)?;
    Ok(f)
}

/// macOS's download quarantine (`com.apple.quarantine`), passed from the archive to what comes out of
/// it, as `unzip`, `ditto` and `bsdtar` do: the archive's value, byte for byte, on every file and on
/// every directory this run makes. Without it Gatekeeper never sees a program that arrived inside a
/// downloaded archive. The same rule as cram-core's `engine::quarantine`, written again here because
/// this crate shares no code with it.
///
/// On Windows the mark is the `Zone.Identifier` stream, from which Windows and Office decide how
/// far to trust a file. Here the archive's zone is written on every file and on no directory, as
/// Explorer's zip folder does, and nothing else from the archive's stream is carried over: where a
/// download came from is the user's own history. Without it, what came out of a downloaded archive
/// or a downloaded self-extractor looked like a file made on this machine (GHSA-7234-4wfv-ppp6).
///
/// A no-op on other platforms and for an unmarked archive.
mod quarantine {
    use std::path::Path;

    #[derive(Default)]
    pub struct Mark(Option<Vec<u8>>);

    impl Mark {
        pub fn of(path: &Path) -> Self {
            Mark(imp::read(path))
        }

        /// `f` is open at `path`. macOS writes through the handle, Windows by the name.
        pub fn apply_open(&self, f: &std::fs::File, path: &Path) {
            if let Some(v) = &self.0 {
                imp::write_open(f, path, v);
            }
        }

        /// `create_dir_all`, marking each level it makes. Levels that already existed are not ours
        /// and are left alone.
        pub fn make_dirs(&self, p: &Path) -> std::io::Result<()> {
            let Some(v) = &self.0 else {
                return std::fs::create_dir_all(p);
            };
            let mut new_levels = Vec::new();
            let mut q = Some(p);
            while let Some(d) = q.filter(|d| !d.exists()) {
                new_levels.push(d);
                q = d.parent();
            }
            std::fs::create_dir_all(p)?;
            for d in new_levels {
                imp::write_path(d, v);
            }
            Ok(())
        }
    }

    #[cfg(target_os = "macos")]
    mod imp {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;
        use std::os::unix::io::AsRawFd;
        use std::path::Path;

        const NAME: &[u8] = b"com.apple.quarantine\0";

        pub fn read(path: &Path) -> Option<Vec<u8>> {
            let p = CString::new(path.as_os_str().as_bytes()).ok()?;
            let mut buf = vec![0u8; 4096];
            // SAFETY: NUL-terminated strings; `buf` is valid for `buf.len()` bytes.
            let n = unsafe {
                libc::getxattr(
                    p.as_ptr(),
                    NAME.as_ptr().cast(),
                    buf.as_mut_ptr().cast(),
                    buf.len(),
                    0,
                    0,
                )
            };
            if n < 0 {
                return None;
            }
            buf.truncate(n as usize);
            Some(buf)
        }

        pub fn write_open(f: &std::fs::File, _path: &Path, v: &[u8]) {
            // SAFETY: the descriptor lives as long as `f`; `v` is valid for its length.
            unsafe {
                libc::fsetxattr(
                    f.as_raw_fd(),
                    NAME.as_ptr().cast(),
                    v.as_ptr().cast(),
                    v.len(),
                    0,
                    0,
                );
            }
        }

        pub fn write_path(path: &Path, v: &[u8]) {
            let Ok(p) = CString::new(path.as_os_str().as_bytes()) else {
                return;
            };
            // SAFETY: as above.
            unsafe {
                libc::setxattr(
                    p.as_ptr(),
                    NAME.as_ptr().cast(),
                    v.as_ptr().cast(),
                    v.len(),
                    0,
                    libc::XATTR_NOFOLLOW,
                );
            }
        }
    }

    #[cfg(windows)]
    mod imp {
        use std::ffi::OsString;
        use std::fs::{File, OpenOptions};
        use std::io::{Read, Write};
        use std::os::windows::fs::OpenOptionsExt;
        use std::path::Path;

        /// Open a link itself rather than what it names, should the path have become one since the
        /// file was created.
        const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
        const READ_CAP: u64 = 64 << 10;
        /// The Internet zone: what a browser writes on a download.
        const INTERNET: u8 = 3;

        /// A bare one-letter name gets `.\` in front: `a:Zone.Identifier` alone names a file on
        /// drive A.
        fn stream_of(path: &Path) -> OsString {
            let bare = path.parent().is_none_or(|d| d.as_os_str().is_empty());
            let mut s = OsString::new();
            if bare {
                s.push(".\\");
            }
            s.push(path.as_os_str());
            s.push(":Zone.Identifier");
            s
        }

        /// The zone the stream names, 0 to 4. No `ZoneId` line, or a number that is not a zone,
        /// counts as the Internet: the archive was marked, and a more trusted guess would drop the
        /// warning. NUL bytes are skipped so a UTF-16 stream reads like an ANSI one.
        fn zone_of(raw: &[u8]) -> u8 {
            let text: Vec<u8> = raw.iter().copied().filter(|b| *b != 0).collect();
            String::from_utf8_lossy(&text)
                .lines()
                .find_map(|line| {
                    let (key, value) = line.split_once('=')?;
                    if !key.trim().eq_ignore_ascii_case("ZoneId") {
                        return None;
                    }
                    value.trim().parse::<u8>().ok()
                })
                .filter(|zone| *zone <= 4)
                .unwrap_or(INTERNET)
        }

        /// Any failure to open or read the stream is "no mark", whatever the error.
        pub fn read(path: &Path) -> Option<Vec<u8>> {
            let mut raw = Vec::new();
            File::open(stream_of(path))
                .ok()?
                .take(READ_CAP)
                .read_to_end(&mut raw)
                .ok()?;
            Some(format!("[ZoneTransfer]\r\nZoneId={}\r\n", zone_of(&raw)).into_bytes())
        }

        pub fn write_open(_f: &File, path: &Path, v: &[u8]) {
            let _ = OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
                .open(stream_of(path))
                .and_then(|mut stream| stream.write_all(v));
        }

        pub fn write_path(_: &Path, _: &[u8]) {}

        #[cfg(test)]
        mod tests {
            use super::*;

            #[test]
            fn the_zone_is_read_and_anything_unclear_is_the_internet() {
                let rows: [(&[u8], u8); 6] = [
                    (
                        b"[ZoneTransfer]\r\nZoneId=3\r\nHostUrl=https://a/b.cram\r\n",
                        3,
                    ),
                    (b"[ZoneTransfer]\nzoneid = 4\n", 4),
                    (b"[ZoneTransfer]\r\nZoneId=0\r\n", 0),
                    (b"[ZoneTransfer]\r\n", 3),
                    (b"[ZoneTransfer]\r\nZoneId=9\r\n", 3),
                    (b"", 3),
                ];
                for (raw, zone) in rows {
                    assert_eq!(zone_of(raw), zone, "{:?}", String::from_utf8_lossy(raw));
                }
                assert_eq!(stream_of(Path::new("a")), ".\\a:Zone.Identifier");
            }

            #[test]
            fn a_mark_is_read_from_one_file_and_written_to_another() {
                let d = std::env::temp_dir().join(format!("cramx-zone-{}", std::process::id()));
                let _ = std::fs::remove_dir_all(&d);
                std::fs::create_dir_all(&d).unwrap();
                let archive = d.join("a.cram");
                std::fs::write(&archive, b"x").unwrap();
                assert_eq!(read(&archive), None, "no stream, no mark");
                std::fs::write(
                    stream_of(&archive),
                    b"[ZoneTransfer]\r\nZoneId=3\r\nHostUrl=https://a/b.cram\r\n",
                )
                .unwrap();
                let mark = read(&archive).expect("the stream is there");
                assert_eq!(mark, b"[ZoneTransfer]\r\nZoneId=3\r\n");
                let out = d.join("out.bat");
                let f = File::create(&out).unwrap();
                write_open(&f, &out, &mark);
                drop(f);
                assert_eq!(std::fs::read(stream_of(&out)).unwrap(), mark);
                let _ = std::fs::remove_dir_all(&d);
            }
        }
    }

    #[cfg(not(any(target_os = "macos", windows)))]
    mod imp {
        use std::path::Path;
        pub fn read(_: &Path) -> Option<Vec<u8>> {
            None
        }
        pub fn write_open(_: &std::fs::File, _: &Path, _: &[u8]) {}
        pub fn write_path(_: &Path, _: &[u8]) {}
    }
}

/// `O_NOFOLLOW` fails the open on a link; `O_NONBLOCK` fails it on a FIFO with no reader instead of
/// hanging, and is cleared once the descriptor is known to be a regular file.
#[cfg(unix)]
fn open_regular(p: &Path) -> io::Result<File> {
    use std::os::unix::fs::OpenOptionsExt;
    use std::os::unix::io::AsRawFd;
    let f = fs::OpenOptions::new()
        .write(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(p)?;
    if !f.metadata()?.is_file() {
        return Err(io::Error::other("not a regular file"));
    }
    let fd = f.as_raw_fd();
    // SAFETY: `fd` is a valid descriptor owned by `f` for the duration of both calls.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 || unsafe { libc::fcntl(fd, libc::F_SETFL, flags & !libc::O_NONBLOCK) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(f)
}

/// Opens the reparse point itself. Links and junctions are refused; any other reparse point (a
/// OneDrive placeholder) is reopened normally so its filter driver sees an ordinary write.
#[cfg(windows)]
fn open_regular(p: &Path) -> io::Result<File> {
    use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
    const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
    let f = fs::OpenOptions::new()
        .write(true)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(p)?;
    let meta = f.metadata()?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Err(io::Error::other("not a regular file"));
    }
    if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0 {
        return Ok(f);
    }
    drop(f);
    fs::OpenOptions::new().write(true).open(p)
}

#[cfg(not(any(unix, windows)))]
fn open_regular(p: &Path) -> io::Result<File> {
    if !fs::symlink_metadata(p)?.is_file() {
        return Err(io::Error::other("not a regular file"));
    }
    fs::OpenOptions::new().write(true).open(p)
}

/// What one extraction produced. A per-entry failure is non-fatal (the run continues past it), so
/// what succeeded and what did not are both needed to report the outcome honestly.
#[derive(Default)]
struct Extracted {
    files: u64,
    dirs: u64,
    failures: Vec<(String, String)>,
}

/// Report an extraction and pick its exit code. Per-entry failures are named (escaped, like the
/// listing) and make the run fail, so a partial extraction can never read as a complete one.
fn finish(out: &Extracted, dest: &Path) -> ExitCode {
    println!(
        "extracted {} files, {} dirs to {}",
        out.files,
        out.dirs,
        dest.display()
    );
    if out.failures.is_empty() {
        return ExitCode::SUCCESS;
    }
    eprintln!("{} failures:", out.failures.len());
    for (name, why) in &out.failures {
        eprintln!("  {}: {why}", printable(name));
    }
    ExitCode::FAILURE
}

fn usage() -> ExitCode {
    eprintln!("usage: cram-extract [-p <password>] [--list] <archive.cram> <dest-dir>");
    eprintln!("       cram-extract [-p <password>] --list <archive.cram>");
    eprintln!("       cram-extract --make-sfx <archive.cram> <out.exe>   build a self-extractor");
    ExitCode::from(2)
}

fn fail(msg: &str) -> ExitCode {
    eprintln!("error: {msg}");
    ExitCode::FAILURE
}

/// Given a whole executable's bytes, return the embedded `.cram` payload slice iff a valid SFX trailer
/// is present at EOF. Pure + bounds-checked so it can be unit-tested and can never panic on junk input.
/// The runtime path is the streaming `embedded_payload` (same validity rule, without loading the whole
/// exe); this in-memory form remains as the unit-testable specification of the trailer parse.
#[cfg(test)]
fn payload_in(bytes: &[u8]) -> Option<&[u8]> {
    let total = bytes.len() as u64;
    if total < SFX_TRAILER_LEN {
        return None;
    }
    let t = &bytes[bytes.len() - SFX_TRAILER_LEN as usize..];
    if &t[16..24] != SFX_MAGIC {
        return None;
    }
    let offset = u64::from_le_bytes(t[0..8].try_into().unwrap());
    let len = u64::from_le_bytes(t[8..16].try_into().unwrap());
    // The payload must sit entirely between the stub and the trailer.
    if len == 0 || offset.checked_add(len)?.checked_add(SFX_TRAILER_LEN)? != total {
        return None;
    }
    bytes.get(offset as usize..(offset + len) as usize)
}

/// If this executable carries an appended `.cram` payload (built with `--make-sfx`), return its bytes.
/// A plain `cram-extract` has no trailer → `None` → it behaves as the ordinary extractor. Any read
/// failure is treated as "no payload" so a normal invocation can never be derailed by this probe.
///
/// Reads ONLY the 24-byte trailer and then exactly the payload range, the old `fs::read` of the
/// whole exe plus a `to_vec` of the payload slice held ~2× the payload in RAM at peak (a 2 GiB SFX
/// transiently needed ~4 GiB).
fn embedded_payload() -> Option<Vec<u8>> {
    let exe = std::env::current_exe().ok()?;
    let mut f = File::open(&exe).ok()?;
    let total = f.metadata().ok()?.len();
    if total < SFX_TRAILER_LEN {
        return None;
    }
    let mut t = [0u8; SFX_TRAILER_LEN as usize];
    f.seek(SeekFrom::Start(total - SFX_TRAILER_LEN)).ok()?;
    f.read_exact(&mut t).ok()?;
    if &t[16..24] != SFX_MAGIC {
        return None;
    }
    let offset = u64::from_le_bytes(t[0..8].try_into().unwrap());
    let len = u64::from_le_bytes(t[8..16].try_into().unwrap());
    // Same validity rule as `payload_in`: the payload sits entirely between stub and trailer.
    if len == 0 || offset.checked_add(len)?.checked_add(SFX_TRAILER_LEN)? != total {
        return None;
    }
    let mut payload = vec![0u8; len as usize];
    f.seek(SeekFrom::Start(offset)).ok()?;
    f.read_exact(&mut payload).ok()?;
    Some(payload)
}

/// If `bytes` is already an SFX (stub+payload+trailer), return just the stub, so re-wrapping doesn't
/// nest payloads. Otherwise return it unchanged.
fn stub_only(mut bytes: Vec<u8>) -> Vec<u8> {
    let total = bytes.len() as u64;
    if total >= SFX_TRAILER_LEN {
        let t = &bytes[bytes.len() - SFX_TRAILER_LEN as usize..];
        if &t[16..24] == SFX_MAGIC {
            let offset = u64::from_le_bytes(t[0..8].try_into().unwrap());
            let len = u64::from_le_bytes(t[8..16].try_into().unwrap());
            if offset
                .checked_add(len)
                .and_then(|s| s.checked_add(SFX_TRAILER_LEN))
                == Some(total)
            {
                bytes.truncate(offset as usize);
            }
        }
    }
    bytes
}

/// Build a self-extracting `.exe`: this tool's own bytes ++ the `.cram` payload ++ the trailer. The
/// result runs anywhere with neither Cram nor this tool installed.
fn run_make_sfx(payload_path: &Path, out_path: &Path) -> ExitCode {
    let exe = match std::env::current_exe() {
        Ok(p) => p,
        Err(e) => return fail(&format!("cannot locate own executable: {e}")),
    };
    let stub = match fs::read(&exe) {
        Ok(b) => stub_only(b),
        Err(e) => return fail(&format!("read stub {}: {e}", exe.display())),
    };
    let payload = match fs::read(payload_path) {
        Ok(b) => b,
        Err(e) => return fail(&format!("read {}: {e}", payload_path.display())),
    };
    // The self-extractor only understands `.cram`, so refuse to embed anything else.
    if payload.len() < 6 || &payload[..6] != MAGIC {
        return fail("payload is not a .cram archive");
    }
    let mut out = stub;
    let offset = out.len() as u64;
    out.extend_from_slice(&payload);
    out.extend_from_slice(&offset.to_le_bytes());
    out.extend_from_slice(&(payload.len() as u64).to_le_bytes());
    out.extend_from_slice(SFX_MAGIC);
    if let Err(e) = fs::write(out_path, &out) {
        return fail(&format!("write {}: {e}", out_path.display()));
    }
    // A self-extractor is a program: written with `fs::write` it came out 0644 on macOS and Linux
    // and could not be run without a `chmod`. rwxr-xr-x, what a linker leaves under the usual umask.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Err(e) = fs::set_permissions(out_path, fs::Permissions::from_mode(0o755)) {
            return fail(&format!("make {} executable: {e}", out_path.display()));
        }
    }
    println!(
        "wrote self-extractor {} ({} bytes = {offset}-byte stub + {}-byte payload)",
        out_path.display(),
        out.len(),
        payload.len()
    );
    ExitCode::SUCCESS
}

/// SFX mode: extract the embedded payload. Stages it as a temp `.cram` and runs the normal reader, so
/// the extractor path (every §9 safety check) is shared verbatim.
fn run_self_extract(payload: Vec<u8>, dest: &Path, password: Option<&str>) -> ExitCode {
    let tmp = std::env::temp_dir().join(format!(
        "cram-sfx-{}-{}.cram",
        std::process::id(),
        payload.len()
    ));
    if let Err(e) = fs::write(&tmp, &payload) {
        return fail(&format!("stage embedded payload: {e}"));
    }
    // The staged copy is a fresh temp file with no mark; the one that came from the browser is this
    // executable.
    let mark = std::env::current_exe()
        .map(|exe| quarantine::Mark::of(&exe))
        .unwrap_or_default();
    let outcome = Archive::open(&tmp, password).and_then(|mut arc| arc.extract_all(dest, &mark));
    let _ = fs::remove_file(&tmp);
    match outcome {
        Ok(out) => finish(&out, dest),
        Err(e) => fail(&e),
    }
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();

    // 1. If we carry an embedded payload, self-extraction IS the job. Optional `[dest] [-p pw]`;
    //    default destination is the current directory (the payload keeps its own root folder).
    if let Some(payload) = embedded_payload() {
        let mut password: Option<String> = None;
        let mut dest: Option<PathBuf> = None;
        let mut i = 0;
        while i < args.len() {
            match args[i].as_str() {
                "-p" | "--password" => {
                    i += 1;
                    match args.get(i) {
                        Some(p) => password = Some(p.clone()),
                        None => {
                            eprintln!("usage: <self-extractor> [<dest-dir>] [-p <password>]");
                            return ExitCode::from(2);
                        }
                    }
                }
                "-h" | "--help" => {
                    eprintln!(
                        "self-extracting archive, run it to extract into the current folder,"
                    );
                    eprintln!("or: <self-extractor> [<dest-dir>] [-p <password>]");
                    return ExitCode::from(2);
                }
                other => dest = Some(PathBuf::from(other)),
            }
            i += 1;
        }
        let dest = dest.unwrap_or_else(|| PathBuf::from("."));
        return run_self_extract(payload, &dest, password.as_deref());
    }

    // 2. Build-SFX mode.
    if let Some(pos) = args.iter().position(|a| a == "--make-sfx") {
        let (Some(payload), Some(out)) = (args.get(pos + 1), args.get(pos + 2)) else {
            eprintln!("usage: cram-extract --make-sfx <archive.cram> <out.exe>");
            return ExitCode::from(2);
        };
        return run_make_sfx(Path::new(payload), Path::new(out));
    }

    // 3. Ordinary extractor CLI.
    let mut password: Option<String> = None;
    let mut list = false;
    let mut positional: Vec<String> = Vec::new();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-p" | "--password" => {
                i += 1;
                match args.get(i) {
                    Some(p) => password = Some(p.clone()),
                    None => return usage(),
                }
            }
            "--list" | "-l" => list = true,
            "-h" | "--help" => return usage(),
            other => positional.push(other.to_string()),
        }
        i += 1;
    }

    // Validate positional arity BEFORE opening the archive, so we never run the (expensive) Argon2
    // KDF on an encrypted archive only to then reject the command line. --list wants exactly the
    // archive; extract wants archive + dest. Extra positionals are an error, not silently ignored.
    let want = if list { 1 } else { 2 };
    if positional.len() != want {
        return usage();
    }
    let archive = PathBuf::from(&positional[0]);
    let dest = (!list).then(|| PathBuf::from(&positional[1]));

    let mut arc = match Archive::open(&archive, password.as_deref()) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("error: {e}");
            return ExitCode::FAILURE;
        }
    };

    if list {
        println!("{}, {} entries", archive.display(), arc.entries.len());
        arc.list();
        return ExitCode::SUCCESS;
    }

    let dest = dest.expect("dest is present in extract mode (arity checked above)");
    match arc.extract_all(&dest, &quarantine::Mark::of(&archive)) {
        Ok(out) => finish(&out, &dest),
        Err(e) => {
            eprintln!("error: {e}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_rejects_traversal_and_absolute() {
        // Traversal, drive-letter, and NUL names are refused outright.
        assert!(sanitize("../escape").is_none());
        assert!(sanitize("a/../../escape").is_none());
        assert!(sanitize("C:/Windows/system32").is_none()); // drive letter has ':'
        assert!(sanitize("a\0b").is_none());
        assert!(sanitize("").is_none()); // no real component
        assert!(sanitize("./.").is_none());
        // A leading slash is NOT traversal: the empty first component is dropped and the rest is a
        // safe relative path (matches the reference reader trimming leading slashes).
        let abs = sanitize("/etc/passwd").expect("leading slash yields a relative path");
        assert!(abs.ends_with("etc/passwd"));
        assert!(abs.is_relative());
    }

    #[test]
    fn sanitize_accepts_normal_nested_paths_and_caps_depth() {
        let p = sanitize("src/inner/file.txt").expect("normal path is safe");
        assert!(p.ends_with("src/inner/file.txt"));
        // Backslashes are normalized to forward slashes before splitting.
        let p2 = sanitize(r"a\b\c.txt").expect("backslash path is safe");
        assert!(p2.ends_with("a/b/c.txt"));
        // A pathologically deep path is rejected (hostile-archive guard).
        let deep = vec!["a"; MAX_PATH_DEPTH + 1].join("/");
        assert!(sanitize(&deep).is_none());
        assert!(sanitize(&vec!["a"; MAX_PATH_DEPTH].join("/")).is_some());
    }

    #[test]
    fn reserved_dos_names_matched_like_reference() {
        // Full parity with the reference matcher: stem-before-dot, trailing space/dot ignored.
        assert!(is_reserved_dos("CON"));
        assert!(is_reserved_dos("nul"));
        assert!(is_reserved_dos("Com1"));
        assert!(is_reserved_dos("LPT9.txt"));
        assert!(is_reserved_dos("com0")); // COM0 IS reserved
        assert!(is_reserved_dos("CON ")); // trailing space is ignored by Win32
        assert!(is_reserved_dos("CON.")); // trailing dot too
        assert!(is_reserved_dos("CONIN$"));
        assert!(!is_reserved_dos("console"));
        assert!(!is_reserved_dos("com10"));
        // Mangled (prefixed) so the file is kept under a safe name, not lost to the device.
        let p = sanitize("CON").unwrap();
        assert!(p.ends_with("_CON"));
    }

    /// The 1.3.1 report: a link planted at an entry's path must not be written through, a FIFO must
    /// not hang the run, and a regular file is still overwritten and truncated.
    #[cfg(unix)]
    #[test]
    fn create_dest_refuses_what_is_not_a_regular_file() {
        let dir = std::env::temp_dir().join(format!("cram-extract-dest-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let marker = dir.join("marker.txt");
        fs::write(&marker, b"ORIGINAL_CONTENT").unwrap();
        let link = dir.join("target.txt");
        std::os::unix::fs::symlink(&marker, &link).unwrap();
        assert!(create_dest(&link).is_err(), "a link is refused");
        assert_eq!(fs::read(&marker).unwrap(), b"ORIGINAL_CONTENT");
        assert!(fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink());

        let dangling = dir.join("dangling.txt");
        std::os::unix::fs::symlink(dir.join("nowhere"), &dangling).unwrap();
        assert!(
            create_dest(&dangling).is_err(),
            "a dangling link is refused"
        );
        assert!(
            !dir.join("nowhere").exists(),
            "and nothing is created behind it"
        );

        let fifo = dir.join("pipe");
        let c = std::ffi::CString::new(fifo.as_os_str().as_encoded_bytes()).unwrap();
        // SAFETY: `c` is a valid NUL-terminated path for the duration of the call.
        assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
        assert!(
            create_dest(&fifo).is_err(),
            "a FIFO is refused, not waited on"
        );

        let plain = dir.join("plain.txt");
        fs::write(&plain, b"old and longer").unwrap();
        create_dest(&plain).unwrap().write_all(b"new").unwrap();
        assert_eq!(fs::read(&plain).unwrap(), b"new");

        let fresh = dir.join("fresh.txt");
        create_dest(&fresh).unwrap().write_all(b"x").unwrap();
        assert_eq!(fs::read(&fresh).unwrap(), b"x");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn deserialize_rejects_truncated_index() {
        // A bogus/short buffer must fail cleanly (Err), never panic or over-read.
        assert!(deserialize_index(&[], VERSION).is_err());
        assert!(deserialize_index(&[1, 0, 0, 0], VERSION).is_err()); // claims 1 pack, no bytes follow
    }

    #[test]
    fn deserialize_index_survives_fuzz() {
        // Thousands of random index buffers: every one must be Ok or Err, never a panic. The
        // bounds-checked `Cur` and "never pre-size from an untrusted count" rule are what guarantee it
        // (a huge declared count just fails on the first missing byte instead of allocating).
        let mut x = 0x1357_9BDF_2468_ACE0u64;
        let mut next = || {
            x ^= x >> 12;
            x ^= x << 25;
            x ^= x >> 27;
            x.wrapping_mul(0x2545_F491_4F6C_DD1D)
        };
        for _ in 0..8000 {
            let len = (next() % 512) as usize;
            let buf: Vec<u8> = (0..len).map(|_| (next() >> 24) as u8).collect();
            let _ = deserialize_index(&buf, VERSION);
        }
    }

    /// Assemble `stub ++ payload ++ trailer` exactly as `run_make_sfx` does.
    fn build_sfx(stub: &[u8], payload: &[u8]) -> Vec<u8> {
        let mut exe = stub.to_vec();
        let offset = exe.len() as u64;
        exe.extend_from_slice(payload);
        exe.extend_from_slice(&offset.to_le_bytes());
        exe.extend_from_slice(&(payload.len() as u64).to_le_bytes());
        exe.extend_from_slice(SFX_MAGIC);
        exe
    }

    #[test]
    fn sfx_payload_is_located_and_junk_is_rejected() {
        let stub = b"MZ...fake windows stub bytes...".to_vec();
        let payload = b"CRAM\x1b\x01 pretend .cram payload bytes".to_vec();
        let exe = build_sfx(&stub, &payload);

        // The embedded payload is recovered exactly.
        assert_eq!(payload_in(&exe), Some(payload.as_slice()));
        // A plain stub (no trailer) carries nothing.
        assert_eq!(payload_in(&stub), None);
        // Too-short input never panics.
        assert_eq!(payload_in(b"short"), None);
        // A corrupt declared length (doesn't line up with the file) is refused.
        let mut bad = exe.clone();
        let n = bad.len();
        bad[n - 16..n - 8].copy_from_slice(&9_999u64.to_le_bytes());
        assert_eq!(payload_in(&bad), None);
    }

    #[test]
    fn stub_only_unwraps_and_is_idempotent() {
        let stub = b"MZ...stub...".to_vec();
        let exe = build_sfx(&stub, b"payload payload payload");
        // Re-wrapping strips the old payload back to the bare stub (no nesting).
        assert_eq!(stub_only(exe), stub);
        // A bare stub is returned unchanged.
        assert_eq!(stub_only(stub.clone()), stub);
    }

    // ---- zstd content checksum (§11) ----
    //
    // The same archive as cram-core's `tests/cram_zstd_checksum.rs`, copied rather than shared so
    // this reader stays independent: written by a `zstd-c` build of cram with the checksum set, one
    // zstd pack of 619 bytes at offset 8 holding `fx/a.txt` and `fx/b.txt` from `zck_files`.

    const ZCK_FIXTURE: &[u8] = &[
        0x43, 0x52, 0x41, 0x4d, 0x1b, 0x01, 0x01, 0x00, 0x28, 0xb5, 0x2f, 0xfd, 0x64, 0xc2, 0x0a,
        0xed, 0x12, 0x00, 0x06, 0xaf, 0x61, 0x14, 0xa0, 0x9b, 0x1b, 0x76, 0x9b, 0xe7, 0x7f, 0x26,
        0xa8, 0x06, 0x6c, 0x77, 0xf7, 0xa6, 0x9d, 0x3c, 0xf8, 0xa1, 0x15, 0x0a, 0x68, 0x00, 0x55,
        0x00, 0x57, 0x00, 0x53, 0xc7, 0x4b, 0x32, 0xca, 0xda, 0x86, 0xd3, 0xf6, 0x57, 0xe5, 0x33,
        0x4f, 0x9d, 0xef, 0x6b, 0x1a, 0xa2, 0x9a, 0x6b, 0xcb, 0x3c, 0x67, 0x22, 0x53, 0x91, 0xae,
        0x8e, 0x34, 0xa5, 0x21, 0xbf, 0x74, 0x79, 0x86, 0x64, 0xd4, 0xa2, 0x11, 0xb5, 0xec, 0x37,
        0x93, 0x3e, 0x17, 0x2d, 0x8d, 0xf2, 0xd9, 0x22, 0xca, 0x62, 0x5f, 0xc7, 0x3c, 0xcd, 0x13,
        0xc9, 0x2c, 0xf3, 0xec, 0x52, 0xb9, 0x64, 0xab, 0x10, 0x28, 0x1c, 0x24, 0xc4, 0x88, 0x03,
        0x41, 0x43, 0x41, 0xc1, 0x82, 0x38, 0x04, 0xc8, 0x08, 0x82, 0xc2, 0x83, 0x81, 0x80, 0x34,
        0x0c, 0x24, 0x2c, 0x18, 0xc8, 0x08, 0x82, 0x40, 0x00, 0x83, 0x00, 0x8c, 0x10, 0x28, 0x1c,
        0x24, 0x04, 0xf7, 0xe9, 0x93, 0x79, 0x98, 0x75, 0xd1, 0xe8, 0x2a, 0x3a, 0x91, 0xdd, 0x78,
        0x4a, 0xb5, 0xc2, 0x72, 0xd9, 0xa8, 0xa8, 0xee, 0xbd, 0x63, 0xad, 0xd6, 0x24, 0x63, 0x09,
        0xe9, 0x77, 0xcb, 0x2e, 0xaf, 0x56, 0x3b, 0x7d, 0x1d, 0x1a, 0x3c, 0x6a, 0xb9, 0x32, 0xef,
        0x8e, 0x0f, 0x91, 0xea, 0x97, 0xcf, 0xe8, 0x76, 0xcc, 0xec, 0x58, 0xa2, 0xca, 0x6a, 0x4f,
        0x26, 0x7a, 0x1e, 0xde, 0x68, 0xf4, 0xdf, 0x76, 0x33, 0xce, 0xbc, 0xda, 0xf7, 0xee, 0x3d,
        0xb2, 0x1b, 0xf7, 0x43, 0xf6, 0xe6, 0xb4, 0xd0, 0x79, 0xfc, 0x8d, 0x03, 0x72, 0x0b, 0x93,
        0x7c, 0x58, 0x8c, 0x22, 0xa5, 0x1c, 0x25, 0xd6, 0xa8, 0x64, 0xa0, 0x3c, 0x2e, 0x8d, 0x91,
        0x69, 0x5a, 0x96, 0xfd, 0xb0, 0xfc, 0x2b, 0xdf, 0x99, 0x6d, 0x5e, 0xad, 0xea, 0xd4, 0xab,
        0x72, 0xa8, 0x90, 0xca, 0xca, 0x26, 0x1b, 0x5d, 0xff, 0x58, 0xa5, 0x34, 0xa2, 0x52, 0x4e,
        0x59, 0x5b, 0x54, 0x4a, 0xf3, 0xf9, 0x66, 0xf8, 0xac, 0xf9, 0x97, 0x75, 0xc5, 0x27, 0xd9,
        0x4d, 0x74, 0xfd, 0x95, 0xf3, 0x92, 0xdc, 0x5f, 0x91, 0xf1, 0x4e, 0x75, 0xd2, 0x90, 0xd1,
        0x93, 0x54, 0xd7, 0xb8, 0xaf, 0x74, 0x5d, 0x35, 0x01, 0x61, 0xa9, 0xab, 0x91, 0xf2, 0xbf,
        0x51, 0x92, 0x46, 0x8d, 0x8a, 0xa5, 0x1b, 0x28, 0x65, 0x37, 0x2e, 0x56, 0x6d, 0x8c, 0x24,
        0xce, 0x6d, 0x19, 0x53, 0x99, 0xc9, 0x30, 0xe9, 0x31, 0x2c, 0xc7, 0x8b, 0x94, 0xf4, 0x45,
        0x89, 0x9d, 0x45, 0xa5, 0x6c, 0x81, 0x62, 0x57, 0x71, 0x49, 0x57, 0x8c, 0x1c, 0x1f, 0x27,
        0xfd, 0x83, 0x64, 0xe6, 0x31, 0x95, 0x1a, 0x85, 0xc9, 0x4d, 0x61, 0x49, 0x74, 0xa4, 0x58,
        0x39, 0x4a, 0xca, 0x8e, 0x8a, 0x65, 0x03, 0x25, 0xad, 0x71, 0xf9, 0x1b, 0x23, 0x75, 0xe3,
        0x64, 0xa6, 0x41, 0x52, 0x8c, 0x69, 0x80, 0xe7, 0xa8, 0x21, 0x48, 0x30, 0x75, 0xff, 0x6b,
        0x0d, 0x40, 0x33, 0x4e, 0x5a, 0x03, 0x11, 0x20, 0x04, 0x14, 0x5c, 0x40, 0x04, 0x5e, 0xf0,
        0xfa, 0xd3, 0x01, 0x8a, 0x0d, 0x46, 0x2c, 0x31, 0x08, 0x02, 0x3d, 0xd3, 0xd0, 0xf5, 0x08,
        0x3c, 0x3a, 0x44, 0x04, 0x75, 0x26, 0x95, 0x6b, 0x0b, 0x88, 0x33, 0x11, 0x19, 0x1b, 0x81,
        0x66, 0x9a, 0x86, 0x07, 0x94, 0x99, 0x54, 0x43, 0xac, 0x95, 0xb9, 0x00, 0xbb, 0xfc, 0xfc,
        0x88, 0xea, 0x8d, 0x14, 0x19, 0xf9, 0xc8, 0x55, 0xd9, 0xe4, 0x87, 0xb3, 0xf7, 0xb7, 0x96,
        0x89, 0xd3, 0x45, 0xba, 0x8e, 0xa6, 0x4e, 0xb4, 0xe5, 0x6b, 0xf9, 0x93, 0x77, 0x23, 0x5d,
        0x1d, 0x99, 0xd0, 0xfa, 0xf5, 0xfc, 0x88, 0xea, 0xf3, 0x51, 0xfa, 0x54, 0x3e, 0xb5, 0xc9,
        0xeb, 0x77, 0x89, 0x1b, 0xd2, 0xf1, 0x7f, 0x95, 0xcd, 0x7a, 0xf5, 0xce, 0xbb, 0x42, 0x90,
        0x11, 0x2a, 0xef, 0xa6, 0x27, 0x47, 0xe8, 0x18, 0x9b, 0x1c, 0x77, 0x24, 0x41, 0xa6, 0x54,
        0xf5, 0xa1, 0xf4, 0xdf, 0x2a, 0x86, 0x26, 0x63, 0xb5, 0xb7, 0x41, 0xa6, 0xbe, 0x7c, 0x66,
        0xe9, 0x8c, 0xd2, 0x19, 0x55, 0x99, 0x28, 0x8a, 0x4f, 0xa5, 0xf1, 0x95, 0x86, 0x32, 0x64,
        0xe3, 0xe3, 0x7a, 0xc9, 0x22, 0x13, 0xbd, 0x2a, 0x6c, 0x95, 0x87, 0x19, 0x85, 0x50, 0xe5,
        0x4d, 0x7d, 0xbb, 0xba, 0x9a, 0x25, 0x4f, 0xe2, 0xb3, 0xf3, 0x4c, 0xa1, 0x5b, 0xab, 0xc7,
        0x8e, 0xeb, 0xb4, 0xfe, 0x9c, 0xc9, 0x4d, 0x0d, 0x50, 0x85, 0x92, 0xcb, 0x01, 0x00, 0x00,
        0x00, 0x08, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x6b, 0x02, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0xc2, 0x0b, 0x00, 0x00, 0x02, 0x02, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0xd5, 0x0a, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xd5, 0x0a, 0x00,
        0x00, 0xed, 0x00, 0x00, 0x00, 0x03, 0x00, 0x00, 0x00, 0x01, 0x02, 0x00, 0x00, 0x00, 0x66,
        0x78, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x08, 0x00, 0x00, 0x00, 0x66, 0x78, 0x2f, 0x61, 0x2e, 0x74, 0x78, 0x74,
        0xd5, 0x0a, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x08, 0x00, 0x00, 0x00, 0x66, 0x78, 0x2f, 0x62, 0x2e,
        0x74, 0x78, 0x74, 0xed, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x01, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x73, 0x02, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x92, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x43, 0x52, 0x41, 0x4d, 0x1b, 0x01,
    ];
    /// Where the fixture's one pack sits, and the byte offset of its `comp_len` in the index.
    const ZCK_PACK_OFFSET: usize = 8;
    const ZCK_PACK_LEN: usize = 619;
    const ZCK_COMP_LEN_AT: usize = 627 + 4 + 8;
    /// Frame header length: magic 4, descriptor 1, 2-byte content size (single segment).
    const ZCK_HEADER_LEN: usize = 7;
    /// Pack positions whose flip (bit `k % 8`) decodes to the original content; the same list
    /// cram-core's test pins, found independently by this reader.
    const ZCK_NEUTRAL: &[usize] = &[4, 5, 6, 412, 428, 429, 432];

    /// The fixture's file bodies, in index order.
    fn zck_files() -> Vec<Vec<u8>> {
        let mut a = String::new();
        for i in 0..60u32 {
            a.push_str(&format!(
                "line {i}: pack {} holds chunk {} at offset {}\n",
                i.wrapping_mul(7_919) % 97,
                i.wrapping_mul(31) % 53,
                i.wrapping_mul(2_654_435_761) >> 20
            ));
        }
        let mut b = String::new();
        for i in 0..40u32 {
            b.push_str(&format!("{} {}\n", i * i, (i * 37) % 11));
        }
        vec![a.into_bytes(), b.into_bytes()]
    }

    /// A fresh directory inside the build tree (`target/tmp`), so the test writes nothing elsewhere.
    fn zck_scratch(tag: &str) -> PathBuf {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../target/tmp")
            .join(format!("cram-extract-zck-{}-{tag}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// Open `arc` and write out every file entry, the path `cram-extract` takes to extract.
    fn zck_read(arc: &[u8], path: &Path) -> R<Vec<Vec<u8>>> {
        fs::write(path, arc).map_err(io_err)?;
        let mut a = Archive::open(path, None)?;
        let mut bodies = Vec::new();
        for i in 0..a.entries.len() {
            if a.entries[i].is_dir {
                continue;
            }
            let mut body = Vec::new();
            a.write_entry(i, &mut body)?;
            bodies.push(body);
        }
        Ok(bodies)
    }

    #[test]
    fn zstd_checksummed_fixture_reads() {
        let dir = zck_scratch("clean");
        let got = zck_read(ZCK_FIXTURE, &dir.join("clean.cram"));
        let _ = fs::remove_dir_all(&dir);
        assert_eq!(ZCK_FIXTURE.len(), 795);
        assert!(
            ZCK_FIXTURE[ZCK_PACK_OFFSET + 4] & 0x04 != 0,
            "the fixture frame carries a checksum"
        );
        assert!(got.unwrap() == zck_files(), "the clean fixture reads back");
    }

    /// One bit flipped at each of the pack's 619 bytes: none extracts wrong content, and every flip
    /// outside the content-neutral positions is refused.
    #[test]
    fn zstd_every_bit_flip_in_a_checksummed_pack_is_refused() {
        let dir = zck_scratch("flips");
        let path = dir.join("flip.cram");
        let want = zck_files();
        let (mut refused, mut neutral, mut wrong) = (0usize, Vec::new(), Vec::new());
        for k in 0..ZCK_PACK_LEN {
            let mut b = ZCK_FIXTURE.to_vec();
            b[ZCK_PACK_OFFSET + k] ^= 1u8 << (k % 8);
            match zck_read(&b, &path) {
                Err(_) => refused += usize::from(k >= ZCK_HEADER_LEN),
                Ok(bodies) if bodies == want => neutral.push(k),
                Ok(_) => wrong.push(k),
            }
        }
        let _ = fs::remove_dir_all(&dir);
        assert!(
            wrong.is_empty(),
            "{} flips extracted wrong content, at pack bytes {wrong:?}",
            wrong.len()
        );
        assert_eq!(
            neutral, ZCK_NEUTRAL,
            "flips that decode to unchanged content"
        );
        assert!(
            refused >= 32,
            "only {refused} block-data flips were refused"
        );
    }

    /// A flipped magic fails to decode; a cleared checksum flag leaves the stored checksum as four
    /// bytes after the frame, which must be refused rather than skipped.
    #[test]
    fn zstd_flipped_magic_or_checksum_flag_is_refused() {
        let dir = zck_scratch("header");
        for (at, bit) in [(0usize, 0x01u8), (4, 0x04)] {
            let mut b = ZCK_FIXTURE.to_vec();
            b[ZCK_PACK_OFFSET + at] ^= bit;
            assert!(
                zck_read(&b, &dir.join("h.cram")).is_err(),
                "frame byte {at} bit {bit:#04x} must be refused"
            );
        }
        let _ = fs::remove_dir_all(&dir);
    }

    /// Control: the same frame without a checksum (flag clear, last four bytes dropped, index and
    /// trailer moved back by four), as every zstd pack written before this change, still extracts.
    #[test]
    fn zstd_pack_without_checksum_still_reads() {
        let f = ZCK_FIXTURE;
        assert_eq!(
            u64::from_le_bytes(f[ZCK_COMP_LEN_AT..ZCK_COMP_LEN_AT + 8].try_into().unwrap()),
            ZCK_PACK_LEN as u64
        );
        let end = ZCK_PACK_OFFSET + ZCK_PACK_LEN;
        let t = f.len() - TRAILER_LEN as usize;
        let mut old = f[..end - 4].to_vec();
        old[ZCK_PACK_OFFSET + 4] &= !0x04;
        let new_index = old.len() as u64;
        let mut idx = f[end..t].to_vec();
        let at = ZCK_COMP_LEN_AT - end;
        idx[at..at + 8].copy_from_slice(&(ZCK_PACK_LEN as u64 - 4).to_le_bytes());
        old.extend_from_slice(&idx);
        old.extend_from_slice(&new_index.to_le_bytes());
        old.extend_from_slice(&(idx.len() as u64).to_le_bytes());
        old.extend_from_slice(&f[f.len() - 6..]);

        let dir = zck_scratch("nochk");
        let got = zck_read(&old, &dir.join("old.cram"));
        let _ = fs::remove_dir_all(&dir);
        assert!(
            got.unwrap() == zck_files(),
            "a frame without a checksum reads back"
        );
    }
}
