//! A minimal, dependency-free ZIP container: **stored** (uncompressed)
//! entries only. Backs `mtfixture.rs`'s `*.mtfixture` bundle (spec/08
//! §8.6: "a single zip written to a user-chosen location").
//!
//! No new Cargo dependency was pulled in for this — the workspace has no
//! zip-writing crate anywhere in its dependency graph (checked
//! `Cargo.lock`), and adding one just to write a handful of small files
//! (a few KB of JSON plus, at most, a few MB of `audio.wav`) would be a
//! disproportionate addition for a crate whose whole point (like
//! `mictrace_engine::fixture`'s hand-rolled RIFF/WAVE reader, or
//! `mictrace-desktop::app`'s hand-rolled WAV header writer) is staying
//! dependency-light. Storing rather than deflating sidesteps needing a
//! compressor too — audio is already near-incompressible PCM and the JSON
//! sidecars are tiny, so there's little to gain from compression anyway.
//!
//! This only supports what it needs to round-trip its own output:
//! - **Writing**: always method 0 (stored), one entry per call to [`pack`].
//! - **Reading**: [`unpack`] walks the end-of-central-directory record and
//!   central directory like a real unzip tool would (rather than just
//!   replaying its own writer's layout blindly), so it can also open a
//!   *stored-only* zip built by another tool (e.g. `zip -0`). A
//!   deflate-compressed entry (method 8, the default most zip tools use) is
//!   rejected with a clear [`ZipError::UnsupportedCompression`] rather than
//!   silently misreading it.
//!
//! No Zip64, no per-entry timestamps/attributes/comments — none of that is
//! needed for a container whose only readers are this module and (for the
//! exported file itself) whatever archive tool a maintainer double-clicks
//! to sanity-check a contribution before opening the fixtures-repo PR.

const LOCAL_FILE_SIGNATURE: u32 = 0x0403_4b50;
const CENTRAL_DIR_SIGNATURE: u32 = 0x0201_4b50;
const EOCD_SIGNATURE: u32 = 0x0605_4b50;
const EOCD_FIXED_LEN: usize = 22;
const METHOD_STORED: u16 = 0;

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum ZipError {
    #[error("not a valid zip: no end-of-central-directory record found")]
    NoEocd,
    #[error("zip data truncated or malformed: {0}")]
    Malformed(&'static str),
    #[error("zip entry {name:?} uses unsupported compression method {method} (only stored/0 is supported)")]
    UnsupportedCompression { name: String, method: u16 },
    #[error("zip entry {name:?} failed its CRC-32 check (corrupt file)")]
    CrcMismatch { name: String },
}

/// IEEE 802.3 CRC-32 (the zip spec's checksum), bitwise rather than
/// table-driven — simpler to keep correct without embedding a 256-entry
/// table, and this only ever runs on small offline-tool inputs (bundle
/// assembly / import), never the audio callback.
fn crc32(data: &[u8]) -> u32 {
    let mut crc: u32 = 0xFFFF_FFFF;
    for &byte in data {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            let mask = 0u32.wrapping_sub(crc & 1);
            crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
        }
    }
    !crc
}

/// Packs `entries` (name, contents) into a complete zip file's bytes, one
/// stored entry per pair, in the given order.
pub fn pack(entries: &[(&str, &[u8])]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut offsets = Vec::with_capacity(entries.len());

    for (name, data) in entries {
        offsets.push(out.len() as u32);
        let crc = crc32(data);
        out.extend_from_slice(&LOCAL_FILE_SIGNATURE.to_le_bytes());
        out.extend_from_slice(&20u16.to_le_bytes()); // version needed
        out.extend_from_slice(&0u16.to_le_bytes()); // flags
        out.extend_from_slice(&METHOD_STORED.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes()); // mod time
        out.extend_from_slice(&0u16.to_le_bytes()); // mod date
        out.extend_from_slice(&crc.to_le_bytes());
        out.extend_from_slice(&(data.len() as u32).to_le_bytes()); // compressed size
        out.extend_from_slice(&(data.len() as u32).to_le_bytes()); // uncompressed size
        out.extend_from_slice(&(name.len() as u16).to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes()); // extra len
        out.extend_from_slice(name.as_bytes());
        out.extend_from_slice(data);
    }

    let central_start = out.len();
    for ((name, data), offset) in entries.iter().zip(&offsets) {
        let crc = crc32(data);
        out.extend_from_slice(&CENTRAL_DIR_SIGNATURE.to_le_bytes());
        out.extend_from_slice(&20u16.to_le_bytes()); // version made by
        out.extend_from_slice(&20u16.to_le_bytes()); // version needed
        out.extend_from_slice(&0u16.to_le_bytes()); // flags
        out.extend_from_slice(&METHOD_STORED.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes()); // mod time
        out.extend_from_slice(&0u16.to_le_bytes()); // mod date
        out.extend_from_slice(&crc.to_le_bytes());
        out.extend_from_slice(&(data.len() as u32).to_le_bytes());
        out.extend_from_slice(&(data.len() as u32).to_le_bytes());
        out.extend_from_slice(&(name.len() as u16).to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes()); // extra len
        out.extend_from_slice(&0u16.to_le_bytes()); // comment len
        out.extend_from_slice(&0u16.to_le_bytes()); // disk number start
        out.extend_from_slice(&0u16.to_le_bytes()); // internal attrs
        out.extend_from_slice(&0u32.to_le_bytes()); // external attrs
        out.extend_from_slice(&offset.to_le_bytes());
        out.extend_from_slice(name.as_bytes());
    }
    let central_len = out.len() - central_start;

    out.extend_from_slice(&EOCD_SIGNATURE.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes()); // this disk
    out.extend_from_slice(&0u16.to_le_bytes()); // central dir start disk
    out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
    out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
    out.extend_from_slice(&(central_len as u32).to_le_bytes());
    out.extend_from_slice(&(central_start as u32).to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes()); // comment len

    out
}

/// Locates the EOCD record by scanning backward from the end for its
/// signature — the standard way real zip readers find it, since a comment
/// field (0-65535 bytes) can sit after the fixed part. Our own writer
/// always emits a zero-length comment, so in practice this only ever has to
/// look at the last 22 bytes of our own output, but scanning further makes
/// this tolerant of a zip built by another tool too.
fn find_eocd(bytes: &[u8]) -> Result<usize, ZipError> {
    if bytes.len() < EOCD_FIXED_LEN {
        return Err(ZipError::NoEocd);
    }
    let max_comment = 65_535usize.min(bytes.len() - EOCD_FIXED_LEN);
    for back in 0..=max_comment {
        let start = bytes.len() - EOCD_FIXED_LEN - back;
        if bytes[start..start + 4] == EOCD_SIGNATURE.to_le_bytes() {
            return Ok(start);
        }
    }
    Err(ZipError::NoEocd)
}

fn u16_at(bytes: &[u8], offset: usize) -> Result<u16, ZipError> {
    bytes
        .get(offset..offset + 2)
        .map(|s| u16::from_le_bytes([s[0], s[1]]))
        .ok_or(ZipError::Malformed("truncated while reading a u16 field"))
}

fn u32_at(bytes: &[u8], offset: usize) -> Result<u32, ZipError> {
    bytes
        .get(offset..offset + 4)
        .map(|s| u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
        .ok_or(ZipError::Malformed("truncated while reading a u32 field"))
}

/// Unpacks a stored-only zip's entries as `(name, contents)` pairs, in
/// central-directory order, verifying each entry's CRC-32.
pub fn unpack(bytes: &[u8]) -> Result<Vec<(String, Vec<u8>)>, ZipError> {
    let eocd = find_eocd(bytes)?;
    let count = u16_at(bytes, eocd + 10)? as usize;
    let central_size = u32_at(bytes, eocd + 12)? as usize;
    let central_start = u32_at(bytes, eocd + 16)? as usize;
    let central_end = central_start
        .checked_add(central_size)
        .ok_or(ZipError::Malformed("central directory size overflows"))?;
    if central_end > bytes.len() {
        return Err(ZipError::Malformed(
            "central directory extends past end of file",
        ));
    }

    let mut entries = Vec::with_capacity(count);
    let mut cursor = central_start;
    for _ in 0..count {
        if u32_at(bytes, cursor)? != CENTRAL_DIR_SIGNATURE {
            return Err(ZipError::Malformed(
                "central directory entry has a bad signature",
            ));
        }
        let method = u16_at(bytes, cursor + 10)?;
        let crc_expected = u32_at(bytes, cursor + 16)?;
        let compressed_size = u32_at(bytes, cursor + 20)? as usize;
        let name_len = u16_at(bytes, cursor + 28)? as usize;
        let extra_len = u16_at(bytes, cursor + 30)? as usize;
        let comment_len = u16_at(bytes, cursor + 32)? as usize;
        let local_offset = u32_at(bytes, cursor + 42)? as usize;
        let name_start = cursor + 46;
        let name_bytes = bytes
            .get(name_start..name_start + name_len)
            .ok_or(ZipError::Malformed("truncated central directory filename"))?;
        let name = String::from_utf8_lossy(name_bytes).into_owned();

        if method != METHOD_STORED {
            return Err(ZipError::UnsupportedCompression { name, method });
        }

        // Read the local header to find where the actual data starts —
        // its name/extra field lengths can in principle differ from the
        // central directory's own copy, so this doesn't just trust the
        // central directory's sizes for the data offset.
        if u32_at(bytes, local_offset)? != LOCAL_FILE_SIGNATURE {
            return Err(ZipError::Malformed("local file header has a bad signature"));
        }
        let local_name_len = u16_at(bytes, local_offset + 26)? as usize;
        let local_extra_len = u16_at(bytes, local_offset + 28)? as usize;
        let data_start = local_offset + 30 + local_name_len + local_extra_len;
        let data_end = data_start
            .checked_add(compressed_size)
            .ok_or(ZipError::Malformed("entry data size overflows"))?;
        let data = bytes
            .get(data_start..data_end)
            .ok_or(ZipError::Malformed("entry data extends past end of file"))?
            .to_vec();

        if crc32(&data) != crc_expected {
            return Err(ZipError::CrcMismatch { name });
        }

        entries.push((name, data));
        cursor = name_start + name_len + extra_len + comment_len;
    }

    Ok(entries)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pack_unpack_round_trips_multiple_entries() {
        let bytes = pack(&[
            ("manifest.json", b"{\"a\":1}"),
            ("audio.wav", &[0u8, 1, 2, 3, 255, 254]),
            ("empty.json", b""),
        ]);
        let entries = unpack(&bytes).unwrap();
        assert_eq!(entries.len(), 3);
        assert_eq!(
            entries[0],
            ("manifest.json".to_string(), b"{\"a\":1}".to_vec())
        );
        assert_eq!(
            entries[1],
            ("audio.wav".to_string(), vec![0u8, 1, 2, 3, 255, 254])
        );
        assert_eq!(entries[2], ("empty.json".to_string(), Vec::new()));
    }

    #[test]
    fn pack_output_is_a_well_formed_zip_with_correct_offsets() {
        // Sanity-check the byte layout itself, not just that our own
        // reader can undo it -- a bad offset that both pack/unpack agree
        // on wouldn't be caught by the round-trip test above alone.
        let bytes = pack(&[("a.txt", b"hello"), ("b.txt", b"world!")]);
        assert_eq!(&bytes[0..4], &LOCAL_FILE_SIGNATURE.to_le_bytes());
        let eocd = find_eocd(&bytes).unwrap();
        assert_eq!(eocd, bytes.len() - EOCD_FIXED_LEN);
        assert_eq!(u16_at(&bytes, eocd + 10).unwrap(), 2);
    }

    #[test]
    fn unpack_rejects_data_with_no_eocd() {
        let err = unpack(b"not a zip file at all").unwrap_err();
        assert_eq!(err, ZipError::NoEocd);
    }

    #[test]
    fn unpack_rejects_a_corrupted_entry_by_crc() {
        let mut bytes = pack(&[("a.txt", b"hello")]);
        // Flip a byte inside the (stored, so uncompressed) entry payload,
        // leaving every offset/length field untouched.
        let idx = bytes
            .windows(5)
            .position(|w| w == b"hello")
            .expect("payload bytes present verbatim (stored)");
        bytes[idx] ^= 0xFF;
        let err = unpack(&bytes).unwrap_err();
        assert_eq!(
            err,
            ZipError::CrcMismatch {
                name: "a.txt".to_string()
            }
        );
    }

    #[test]
    fn unpack_rejects_unsupported_compression_method() {
        let mut bytes = pack(&[("a.txt", b"hello")]);
        // Local header method field at offset 8, central directory's copy
        // at (central_start + 10) -- flip both to "deflate" (8).
        bytes[8..10].copy_from_slice(&8u16.to_le_bytes());
        let central_start = {
            let eocd = find_eocd(&bytes).unwrap();
            u32_at(&bytes, eocd + 16).unwrap() as usize
        };
        bytes[central_start + 10..central_start + 12].copy_from_slice(&8u16.to_le_bytes());
        let err = unpack(&bytes).unwrap_err();
        assert_eq!(
            err,
            ZipError::UnsupportedCompression {
                name: "a.txt".to_string(),
                method: 8
            }
        );
    }

    #[test]
    fn crc32_matches_a_known_test_vector() {
        // "123456789" -> 0xCBF43926 is the standard CRC-32/ISO-HDLC check
        // value quoted by every CRC-32 reference implementation.
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
    }

    #[test]
    fn pack_of_no_entries_still_produces_a_readable_empty_zip() {
        let bytes = pack(&[]);
        let entries = unpack(&bytes).unwrap();
        assert!(entries.is_empty());
    }
}
