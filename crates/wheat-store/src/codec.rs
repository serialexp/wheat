//! Deterministic physical compression shared by packed and standalone records.

use std::io::{self, Read};

use thiserror::Error;
use wheat_core::{
    CHUNKED_CONTENT_THRESHOLD, CONTENT_CHUNK_MANIFEST_FIXED_ENCODED_SIZE,
    CONTENT_ENVELOPE_HEADER_ENCODED_SIZE, ContentChunkManifestRecord, ContentEnvelopeHeaderRecord,
    ContentId, MAX_CHUNKED_CONTENT_BYTES, MAX_CONTENT_CHUNK_MANIFEST_BYTES,
    decode_content_chunk_manifest, decode_content_envelope_header, encode_content_chunk_manifest,
    encode_content_envelope_header,
};

pub(crate) const RAW_THRESHOLD: usize = 1024;
pub(crate) const ZSTD_LEVEL: i32 = 3;
/// The largest logical record (one content blob, one object) the store will
/// write or read back.
pub const HARD_LOGICAL_RECORD_BYTES: usize = 1024 * 1024 * 1024;
/// Authenticated aggregate logical-size ceiling for one compressed block.
///
/// Current writers target 64 KiB blocks. Keeping the decode ceiling at 1 MiB
/// preserves those blocks while leaving room for a future 256 KiB policy.
pub(crate) const MAX_BLOCK_LOGICAL_BYTES: usize = 1024 * 1024;
pub(crate) const ENVELOPE_HEADER_LEN: usize = CONTENT_ENVELOPE_HEADER_ENCODED_SIZE;
/// The longest manifest a `Chunked` envelope stores, about 144 KiB.
pub(crate) const MAX_CHUNK_MANIFEST_BYTES: u64 = MAX_CONTENT_CHUNK_MANIFEST_BYTES as u64;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
pub(crate) enum Codec {
    Raw = 0,
    Zstd = 1,
    Delta = 2,
    DeltaZstd = 3,
    /// Multiple records grouped into one zstd frame. Each entry's
    /// `stored_length` is the compressed block size (shared by all entries in
    /// the block); `logical_length` is this record's decompressed size. The
    /// reader decompresses the block and extracts the record at its precomputed
    /// within-block byte offset.
    ZstdBlock = 4,
    /// A blob over [`CHUNKED_CONTENT_THRESHOLD`], stored as content-defined chunks:
    /// the payload is the chunk manifest, each chunk an envelope under its own ID.
    /// `logical_length` is the whole blob's, up to [`MAX_CHUNKED_CONTENT_BYTES`]
    /// and so beyond [`HARD_LOGICAL_RECORD_BYTES`]: only the manifest is ever one
    /// record.
    Chunked = 5,
}

impl Codec {
    pub(crate) fn from_byte(value: u8) -> Result<Self, CodecError> {
        match value {
            0 => Ok(Self::Raw),
            1 => Ok(Self::Zstd),
            2 => Ok(Self::Delta),
            3 => Ok(Self::DeltaZstd),
            4 => Ok(Self::ZstdBlock),
            5 => Ok(Self::Chunked),
            other => Err(CodecError::Unknown(other)),
        }
    }

    pub(crate) const fn to_byte(self) -> u8 {
        self as u8
    }

    /// Whether this codec stores content as a delta against a base.
    pub(crate) const fn is_delta(self) -> bool {
        matches!(self, Self::Delta | Self::DeltaZstd)
    }
}

#[derive(Debug, Error)]
pub(crate) enum CodecError {
    #[error("logical record exceeds the hard {HARD_LOGICAL_RECORD_BYTES} byte limit")]
    HardLimit,
    #[error("logical record requires {logical} bytes, exceeding the {max} byte caller limit")]
    ReadLimit { logical: usize, max: usize },
    #[error("invalid codec-tagged record: {0}")]
    Format(&'static str),
    #[error("unknown physical codec {0}")]
    Unknown(u8),
    #[error("zstd codec failed: {0}")]
    Zstd(#[source] io::Error),
    #[error("delta codec failed: {0}")]
    #[expect(
        dead_code,
        reason = "reserved for future delta error propagation paths"
    )]
    Delta(#[source] crate::delta::DeltaError),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct EnvelopeHeader {
    pub codec: Codec,
    pub stored_length: u64,
    pub logical_length: u64,
}

impl EnvelopeHeader {
    pub(crate) fn physical_length(self) -> Result<u64, CodecError> {
        (ENVELOPE_HEADER_LEN as u64)
            .checked_add(self.stored_length)
            .ok_or(CodecError::Format("envelope physical length overflows"))
    }

    /// Checks a `Chunked` header's lengths: the blob is one the format chunks, and
    /// the manifest could list it. The caller's read limit applies to assembling the
    /// blob, not to its manifest.
    fn validate_chunked(self) -> Result<(), CodecError> {
        if !(CHUNKED_CONTENT_THRESHOLD + 1..=MAX_CHUNKED_CONTENT_BYTES)
            .contains(&self.logical_length)
        {
            return Err(CodecError::Format(
                "chunked logical length is outside the chunked sizes",
            ));
        }
        if !(CONTENT_CHUNK_MANIFEST_FIXED_ENCODED_SIZE as u64..=MAX_CHUNK_MANIFEST_BYTES)
            .contains(&self.stored_length)
        {
            return Err(CodecError::Format("chunk manifest length is out of bounds"));
        }
        Ok(())
    }

    pub(crate) fn validate(self, physical_length: u64, max: usize) -> Result<(), CodecError> {
        if self.physical_length()? != physical_length {
            return Err(CodecError::Format("stored length differs"));
        }
        if self.codec == Codec::Chunked {
            return self.validate_chunked();
        }
        // For delta codecs, the logical_length limit is checked later after
        // reconstruction, not here — the stored payload is a patch, not the
        // final content. We still validate the hard limit.
        if self.codec.is_delta() {
            let logical =
                usize::try_from(self.logical_length).map_err(|_| CodecError::HardLimit)?;
            if logical > HARD_LOGICAL_RECORD_BYTES {
                return Err(CodecError::HardLimit);
            }
        } else {
            validate_logical_length(self.logical_length, max)?;
        }
        match self.codec {
            Codec::Raw if self.stored_length != self.logical_length => {
                Err(CodecError::Format("raw lengths differ"))
            }
            Codec::Zstd if self.stored_length > self.logical_length => Err(CodecError::Format(
                "compressed length exceeds logical length",
            )),
            Codec::Delta | Codec::DeltaZstd => {
                // Delta payloads must have at least the 32-byte base reference.
                if self.stored_length < crate::delta::BASE_REFERENCE_SIZE as u64 {
                    return Err(CodecError::Format(
                        "delta payload too short for base reference",
                    ));
                }
                Ok(())
            }
            _ => Ok(()),
        }
    }
}

#[derive(Debug, Error)]
pub(crate) enum EnvelopeFileError {
    #[error(transparent)]
    Codec(#[from] CodecError),
    #[error("physical envelope changed while it was being read")]
    Changed,
    #[error(transparent)]
    Io(#[from] io::Error),
}

#[derive(Clone, Debug)]
pub(crate) struct PhysicalPayload {
    pub codec: Codec,
    pub logical_length: u64,
    pub bytes: Vec<u8>,
}

pub(crate) fn prepare(logical: &[u8]) -> Result<PhysicalPayload, CodecError> {
    if logical.len() > HARD_LOGICAL_RECORD_BYTES {
        return Err(CodecError::HardLimit);
    }
    let logical_length = logical.len() as u64;
    if logical.len() < RAW_THRESHOLD {
        return Ok(PhysicalPayload {
            codec: Codec::Raw,
            logical_length,
            bytes: logical.to_vec(),
        });
    }
    let compressed = zstd::bulk::compress(logical, ZSTD_LEVEL).map_err(CodecError::Zstd)?;
    let required_saving = 64usize.max(logical.len() / 16);
    if compressed.len().saturating_add(required_saving) <= logical.len() {
        Ok(PhysicalPayload {
            codec: Codec::Zstd,
            logical_length,
            bytes: compressed,
        })
    } else {
        Ok(PhysicalPayload {
            codec: Codec::Raw,
            logical_length,
            bytes: logical.to_vec(),
        })
    }
}

fn validate_logical_length(logical_length: u64, max: usize) -> Result<usize, CodecError> {
    let logical = usize::try_from(logical_length).map_err(|_| CodecError::HardLimit)?;
    if logical > HARD_LOGICAL_RECORD_BYTES {
        return Err(CodecError::HardLimit);
    }
    if logical > max {
        return Err(CodecError::ReadLimit { logical, max });
    }
    Ok(logical)
}

/// Result of decoding an envelope payload. Either final content bytes or a
/// delta reference requiring further resolution.
pub(crate) enum DecodedPayload {
    /// Fully decoded content bytes (Raw or Zstd codec).
    Content(Vec<u8>),
    /// Delta reference: the content is stored as a patch against a base.
    /// The content store must resolve this by fetching the base and applying
    /// the patch.
    Delta { base_id: ContentId, patch: Vec<u8> },
    /// A chunked blob's manifest: its chunks are read from the content store.
    Chunked(ContentChunkManifestRecord),
}

pub(crate) fn decode(
    codec: Codec,
    stored: Vec<u8>,
    logical_length: u64,
    max: usize,
) -> Result<Vec<u8>, CodecError> {
    if codec == Codec::ZstdBlock {
        return Err(CodecError::Format(
            "ZstdBlock codec requires block-level decoding, not per-record decode",
        ));
    }
    #[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
    crate::packed::observe_whole_payload_decode(logical_length);
    match decode_payload(codec, stored, logical_length, max)? {
        DecodedPayload::Content(bytes) => Ok(bytes),
        DecodedPayload::Delta { .. } => Err(CodecError::Format(
            "delta codec in a context that does not support delta resolution",
        )),
        DecodedPayload::Chunked(_) => Err(CodecError::Format(
            "chunked codec in a context that does not read chunks",
        )),
    }
}

/// Decompresses exactly one zstd block payload (codec 4) whose logical size was
/// derived from the authenticated index entries belonging to that block.
pub(crate) fn decode_block(
    compressed: &[u8],
    expected_logical_length: usize,
) -> Result<Vec<u8>, CodecError> {
    if expected_logical_length > MAX_BLOCK_LOGICAL_BYTES {
        return Err(CodecError::ReadLimit {
            logical: expected_logical_length,
            max: MAX_BLOCK_LOGICAL_BYTES,
        });
    }
    let frame_size = zstd::zstd_safe::find_frame_compressed_size(compressed)
        .map_err(|_| CodecError::Format("malformed or truncated zstd block frame"))?;
    if frame_size != compressed.len() {
        return Err(CodecError::Format("trailing zstd block frame bytes"));
    }
    let frame_logical = zstd::zstd_safe::get_frame_content_size(compressed)
        .map_err(|_| CodecError::Format("malformed zstd block frame"))?
        .ok_or(CodecError::Format("zstd block frame omits content size"))?;
    if frame_logical != expected_logical_length as u64 {
        return Err(CodecError::Format(
            "zstd block frame logical length differs",
        ));
    }
    #[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
    crate::packed::observe_metadata_block_decode(expected_logical_length);
    let output =
        zstd::bulk::decompress(compressed, expected_logical_length).map_err(CodecError::Zstd)?;
    if output.len() != expected_logical_length {
        return Err(CodecError::Format("zstd block output length differs"));
    }
    Ok(output)
}

/// Decode a stored payload into either final content or a delta reference.
///
/// For non-delta codecs, validates lengths and returns fully decoded bytes.
/// For delta codecs, extracts the base ContentId and decompresses the patch
/// (if DeltaZstd), but does **not** resolve the delta — that requires access
/// to the content store, which the codec layer does not have.
pub(crate) fn decode_payload(
    codec: Codec,
    stored: Vec<u8>,
    logical_length: u64,
    max: usize,
) -> Result<DecodedPayload, CodecError> {
    match codec {
        Codec::Raw => {
            let logical = validate_logical_length(logical_length, max)?;
            if stored.len() != logical {
                return Err(CodecError::Format("raw lengths differ"));
            }
            Ok(DecodedPayload::Content(stored))
        }
        Codec::Zstd => {
            let logical = validate_logical_length(logical_length, max)?;
            let frame_size = zstd::zstd_safe::find_frame_compressed_size(&stored)
                .map_err(|_| CodecError::Format("malformed or truncated zstd frame"))?;
            if frame_size != stored.len() {
                return Err(CodecError::Format("trailing zstd frame bytes"));
            }
            let frame_logical = zstd::zstd_safe::get_frame_content_size(&stored)
                .map_err(|_| CodecError::Format("malformed zstd frame"))?
                .ok_or(CodecError::Format("zstd frame omits content size"))?;
            if frame_logical != logical_length {
                return Err(CodecError::Format("zstd frame logical length differs"));
            }
            let output = zstd::bulk::decompress(&stored, logical).map_err(CodecError::Zstd)?;
            if output.len() != logical {
                return Err(CodecError::Format("zstd output length differs"));
            }
            Ok(DecodedPayload::Content(output))
        }
        Codec::Delta => {
            let base_ref_size = crate::delta::BASE_REFERENCE_SIZE;
            if stored.len() < base_ref_size {
                return Err(CodecError::Format(
                    "delta payload too short for base reference",
                ));
            }
            let base_digest: [u8; 32] = stored[..base_ref_size].try_into().unwrap();
            let base_id = ContentId::from_digest(base_digest);
            let patch = stored[base_ref_size..].to_vec();
            Ok(DecodedPayload::Delta { base_id, patch })
        }
        Codec::DeltaZstd => {
            let base_ref_size = crate::delta::BASE_REFERENCE_SIZE;
            if stored.len() < base_ref_size {
                return Err(CodecError::Format(
                    "delta payload too short for base reference",
                ));
            }
            let base_digest: [u8; 32] = stored[..base_ref_size].try_into().unwrap();
            let base_id = ContentId::from_digest(base_digest);
            let patch = decompress_delta_patch(&stored[base_ref_size..], logical_length)?;
            Ok(DecodedPayload::Delta { base_id, patch })
        }
        Codec::ZstdBlock => Err(CodecError::Format(
            "ZstdBlock codec requires block-level decoding, not per-record decode",
        )),
        Codec::Chunked => {
            let manifest = decode_content_chunk_manifest(&stored)
                .map_err(|_| CodecError::Format("invalid chunk manifest"))?;
            if manifest.logical_length != logical_length {
                return Err(CodecError::Format(
                    "chunk manifest length differs from its envelope",
                ));
            }
            Ok(DecodedPayload::Chunked(manifest))
        }
    }
}

/// The `Chunked` envelope storing `manifest`.
pub(crate) fn encode_chunked_envelope(
    manifest: &ContentChunkManifestRecord,
) -> Result<Vec<u8>, CodecError> {
    let payload = encode_content_chunk_manifest(manifest)
        .map_err(|_| CodecError::Format("invalid chunk manifest"))?;
    let mut encoded = encode_envelope_header(EnvelopeHeader {
        codec: Codec::Chunked,
        stored_length: payload.len() as u64,
        logical_length: manifest.logical_length,
    })?;
    encoded.extend_from_slice(&payload);
    Ok(encoded)
}

/// Encode content as a delta envelope against a known base.
///
/// The `target_logical_length` is the size of the fully reconstructed content.
/// `base_id` identifies the base content (32-byte BLAKE3 digest).
/// `patch` is the git pack delta payload from `delta::compute_delta`.
///
/// Chooses between Delta (codec 2) and DeltaZstd (codec 3) based on whether
/// zstd compression of the patch saves enough bytes.
pub(crate) fn encode_delta_envelope(
    target_logical_length: usize,
    base_id: ContentId,
    patch: &[u8],
) -> Result<Vec<u8>, CodecError> {
    if target_logical_length > HARD_LOGICAL_RECORD_BYTES {
        return Err(CodecError::HardLimit);
    }
    if patch.len() > target_logical_length {
        return Err(CodecError::Format("delta patch exceeds its target length"));
    }
    let base_ref_size = crate::delta::BASE_REFERENCE_SIZE;
    let logical_length = target_logical_length as u64;

    // Try zstd-compressing the patch if it's large enough.
    let (codec, payload_after_base) = if patch.len() >= RAW_THRESHOLD {
        let compressed = zstd::bulk::compress(patch, ZSTD_LEVEL).map_err(CodecError::Zstd)?;
        let required_saving = 64usize.max(patch.len() / 16);
        if compressed.len().saturating_add(required_saving) <= patch.len() {
            (Codec::DeltaZstd, compressed)
        } else {
            (Codec::Delta, patch.to_vec())
        }
    } else {
        (Codec::Delta, patch.to_vec())
    };

    let stored_length = base_ref_size + payload_after_base.len();
    let mut encoded = encode_envelope_header(EnvelopeHeader {
        codec,
        stored_length: stored_length as u64,
        logical_length,
    })?;
    encoded.reserve_exact(stored_length);
    encoded.extend_from_slice(base_id.as_bytes());
    encoded.extend_from_slice(&payload_after_base);
    Ok(encoded)
}

/// Physical payload of an in-segment metadata delta: the bare git delta patch
/// (`Delta`) or one zstd frame of it (`DeltaZstd`), under the same savings
/// rule as whole records. The base is named by the segment index entry, so,
/// unlike a content envelope, the payload carries no base reference.
pub(crate) fn prepare_segment_delta(
    target_logical_length: usize,
    patch: &[u8],
) -> Result<PhysicalPayload, CodecError> {
    if target_logical_length > HARD_LOGICAL_RECORD_BYTES {
        return Err(CodecError::HardLimit);
    }
    if patch.len() > target_logical_length {
        return Err(CodecError::Format("delta patch exceeds its target length"));
    }
    let logical_length = target_logical_length as u64;
    if patch.len() >= RAW_THRESHOLD {
        let compressed = zstd::bulk::compress(patch, ZSTD_LEVEL).map_err(CodecError::Zstd)?;
        let required_saving = 64usize.max(patch.len() / 16);
        if compressed.len().saturating_add(required_saving) <= patch.len() {
            return Ok(PhysicalPayload {
                codec: Codec::DeltaZstd,
                logical_length,
                bytes: compressed,
            });
        }
    }
    Ok(PhysicalPayload {
        codec: Codec::Delta,
        logical_length,
        bytes: patch.to_vec(),
    })
}

/// Decodes an in-segment delta payload into its git delta patch. Writers only
/// store patches no longer than the target, so the target's authenticated
/// logical length bounds the patch before any allocation.
pub(crate) fn decode_segment_delta_patch(
    codec: Codec,
    stored: Vec<u8>,
    logical_length: u64,
) -> Result<Vec<u8>, CodecError> {
    let bound = usize::try_from(logical_length).map_err(|_| CodecError::HardLimit)?;
    if bound > HARD_LOGICAL_RECORD_BYTES {
        return Err(CodecError::HardLimit);
    }
    match codec {
        Codec::Delta => {
            if stored.len() > bound {
                return Err(CodecError::Format("delta patch exceeds its target length"));
            }
            Ok(stored)
        }
        Codec::DeltaZstd => decompress_delta_patch(&stored, logical_length),
        _ => Err(CodecError::Format("not a delta codec")),
    }
}

/// Decompresses one zstd frame holding a git delta patch. Writers only store
/// patches no longer than their target, so the frame must declare its size and
/// that size must not exceed `bound`, the target's logical length. The claim is
/// checked before anything is reserved: `zstd::bulk::decompress` reserves its
/// whole `capacity` up front.
fn decompress_delta_patch(stored: &[u8], bound: u64) -> Result<Vec<u8>, CodecError> {
    let frame_size = zstd::zstd_safe::find_frame_compressed_size(stored)
        .map_err(|_| CodecError::Format("malformed or truncated zstd delta frame"))?;
    if frame_size != stored.len() {
        return Err(CodecError::Format("trailing zstd delta frame bytes"));
    }
    let patch_length = zstd::zstd_safe::get_frame_content_size(stored)
        .map_err(|_| CodecError::Format("malformed zstd delta frame"))?
        .ok_or(CodecError::Format("zstd delta frame omits content size"))?;
    if patch_length > bound {
        return Err(CodecError::Format("delta patch exceeds its target length"));
    }
    let patch_length = usize::try_from(patch_length).map_err(|_| CodecError::HardLimit)?;
    let patch = zstd::bulk::decompress(stored, patch_length).map_err(CodecError::Zstd)?;
    if patch.len() != patch_length {
        return Err(CodecError::Format("zstd delta output length differs"));
    }
    Ok(patch)
}

pub(crate) fn encode_envelope(logical: &[u8]) -> Result<Vec<u8>, CodecError> {
    let payload = prepare(logical)?;
    let mut encoded = encode_envelope_header(EnvelopeHeader {
        codec: payload.codec,
        stored_length: payload.bytes.len() as u64,
        logical_length: payload.logical_length,
    })?;
    encoded.reserve_exact(payload.bytes.len());
    encoded.extend_from_slice(&payload.bytes);
    Ok(encoded)
}

/// The encoded header alone; the stored payload follows it.
pub(crate) fn encode_envelope_header(header: EnvelopeHeader) -> Result<Vec<u8>, CodecError> {
    encode_content_envelope_header(&ContentEnvelopeHeaderRecord {
        codec: header.codec.to_byte(),
        stored_length: header.stored_length,
        logical_length: header.logical_length,
    })
    .map_err(|_| CodecError::Format("envelope header does not encode"))
}

pub(crate) fn parse_envelope_header(encoded: &[u8]) -> Result<EnvelopeHeader, CodecError> {
    let header = decode_content_envelope_header(encoded)
        .map_err(|_| CodecError::Format("bad envelope prefix"))?;
    Ok(EnvelopeHeader {
        codec: Codec::from_byte(header.codec)?,
        stored_length: header.stored_length,
        logical_length: header.logical_length,
    })
}

pub(crate) fn decode_envelope_payload(
    header: EnvelopeHeader,
    stored: Vec<u8>,
    max: usize,
) -> Result<Vec<u8>, CodecError> {
    header.validate(
        (ENVELOPE_HEADER_LEN as u64).saturating_add(stored.len() as u64),
        max,
    )?;
    decode(header.codec, stored, header.logical_length, max)
}

#[cfg(test)]
pub(crate) fn decode_envelope(encoded: &[u8], max: usize) -> Result<Vec<u8>, CodecError> {
    if encoded.len() < ENVELOPE_HEADER_LEN {
        return Err(CodecError::Format("bad envelope prefix"));
    }
    let header = parse_envelope_header(&encoded[..ENVELOPE_HEADER_LEN])?;
    header.validate(encoded.len() as u64, max)?;
    decode_envelope_payload(header, encoded[ENVELOPE_HEADER_LEN..].to_vec(), max)
}

/// Read only an envelope file's fixed header, after checking the file's exact
/// physical length against it. The stored payload is not read.
pub(crate) fn read_envelope_file_header(
    reader: &mut impl Read,
    physical_length: u64,
) -> Result<EnvelopeHeader, EnvelopeFileError> {
    if physical_length < ENVELOPE_HEADER_LEN as u64 {
        return Err(CodecError::Format("bad envelope prefix").into());
    }
    let mut header_bytes = [0_u8; ENVELOPE_HEADER_LEN];
    reader.read_exact(&mut header_bytes).map_err(|error| {
        if error.kind() == io::ErrorKind::UnexpectedEof {
            EnvelopeFileError::Changed
        } else {
            EnvelopeFileError::Io(error)
        }
    })?;
    let header = parse_envelope_header(&header_bytes)?;
    if header.physical_length()? != physical_length {
        return Err(CodecError::Format("stored length differs").into());
    }
    Ok(header)
}

/// Read an envelope file and return the header + raw stored payload without
/// decoding. Used by the delta-aware content store to inspect the codec before
/// deciding whether to decode directly or follow a delta chain.
pub(crate) fn read_envelope_file_raw(
    reader: &mut impl Read,
    physical_length: u64,
) -> Result<(EnvelopeHeader, Vec<u8>), EnvelopeFileError> {
    // Validates the physical length but not logical limits; the caller handles
    // those after delta resolution.
    let header = read_envelope_file_header(reader, physical_length)?;
    if header.codec == Codec::Chunked {
        // Only the manifest is read, however long the blob.
        header.validate_chunked()?;
    } else {
        let logical = usize::try_from(header.logical_length)
            .map_err(|_| CodecError::Format("logical length does not fit this platform"))?;
        if logical > HARD_LOGICAL_RECORD_BYTES {
            return Err(CodecError::HardLimit.into());
        }
    }
    Ok((header, read_envelope_stored_payload(reader, header)?))
}

/// Reads exactly the stored payload after the caller has checked the header's bounds.
pub(crate) fn read_envelope_stored_payload(
    reader: &mut impl Read,
    header: EnvelopeHeader,
) -> Result<Vec<u8>, EnvelopeFileError> {
    let stored_length = usize::try_from(header.stored_length)
        .map_err(|_| CodecError::Format("stored length does not fit this platform"))?;
    let mut stored = vec![0_u8; stored_length];
    reader.read_exact(&mut stored).map_err(|error| {
        if error.kind() == io::ErrorKind::UnexpectedEof {
            EnvelopeFileError::Changed
        } else {
            EnvelopeFileError::Io(error)
        }
    })?;
    let mut extra = [0_u8; 1];
    if reader.read(&mut extra)? != 0 {
        return Err(EnvelopeFileError::Changed);
    }
    Ok(stored)
}

/// Reads an envelope without allocating for its payload until the fixed header,
/// caller limit, and stat-derived exact physical length have all been validated.
pub(crate) fn read_envelope_file(
    reader: &mut impl Read,
    physical_length: u64,
    max: usize,
) -> Result<Vec<u8>, EnvelopeFileError> {
    if physical_length < ENVELOPE_HEADER_LEN as u64 {
        return Err(CodecError::Format("bad envelope prefix").into());
    }
    let mut header_bytes = [0_u8; ENVELOPE_HEADER_LEN];
    reader.read_exact(&mut header_bytes).map_err(|error| {
        if error.kind() == io::ErrorKind::UnexpectedEof {
            EnvelopeFileError::Changed
        } else {
            EnvelopeFileError::Io(error)
        }
    })?;
    let header = parse_envelope_header(&header_bytes)?;
    header.validate(physical_length, max)?;
    let stored = read_envelope_stored_payload(reader, header)?;
    Ok(decode_envelope_payload(header, stored, max)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deterministic_threshold_and_savings_policy() {
        assert_eq!(prepare(&vec![0; 1023]).unwrap().codec, Codec::Raw);
        assert_eq!(prepare(&vec![0; 1024]).unwrap().codec, Codec::Zstd);
        let mut state = 0x1234_5678_u32;
        let noisy: Vec<_> = (0..4096)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 17;
                state ^= state << 5;
                state as u8
            })
            .collect();
        let first = prepare(&noisy).unwrap();
        let second = prepare(&noisy).unwrap();
        assert_eq!(first.codec, Codec::Raw);
        assert_eq!(first.bytes, second.bytes);
    }

    #[test]
    fn block_decoder_requires_exact_single_frame_and_logical_size() {
        let logical = vec![b'x'; 64 * 1024];
        let compressed = zstd::bulk::compress(&logical, ZSTD_LEVEL).unwrap();
        assert_eq!(decode_block(&compressed, logical.len()).unwrap(), logical);
        assert!(matches!(
            decode_block(&compressed, logical.len() - 1),
            Err(CodecError::Format(
                "zstd block frame logical length differs"
            ))
        ));

        let mut trailing = compressed.clone();
        trailing.push(0);
        assert!(matches!(
            decode_block(&trailing, logical.len()),
            Err(CodecError::Format("trailing zstd block frame bytes"))
        ));

        assert!(matches!(
            decode_block(&compressed, MAX_BLOCK_LOGICAL_BYTES + 1),
            Err(CodecError::ReadLimit { .. })
        ));
    }

    #[test]
    fn delta_patches_are_bounded_by_their_target_before_decompressing() {
        let base = ContentId::from_digest([7; 32]);
        let patch = vec![b'p'; 8192];
        let target = patch.len() as u64;
        let with_base = |payload: &[u8]| [base.as_bytes().as_slice(), payload].concat();
        let compressed = zstd::bulk::compress(&patch, ZSTD_LEVEL).unwrap();

        let Ok(DecodedPayload::Delta {
            base_id,
            patch: decoded,
        }) = decode_payload(Codec::DeltaZstd, with_base(&compressed), target, 0)
        else {
            panic!("a patch as long as its target decodes");
        };
        assert_eq!((base_id, decoded), (base, patch.clone()));

        // A frame claiming more than the target is refused before it is inflated,
        // and so is a frame that does not say how much it holds.
        assert!(matches!(
            decode_payload(Codec::DeltaZstd, with_base(&compressed), target - 1, 0),
            Err(CodecError::Format("delta patch exceeds its target length"))
        ));
        let no_size = zstd::stream::encode_all(&patch[..], ZSTD_LEVEL).unwrap();
        assert_eq!(
            zstd::zstd_safe::get_frame_content_size(&no_size).unwrap(),
            None
        );
        assert!(matches!(
            decode_payload(Codec::DeltaZstd, with_base(&no_size), target, 0),
            Err(CodecError::Format("zstd delta frame omits content size"))
        ));

        // Writers never store a patch the reader would refuse.
        assert!(matches!(
            encode_delta_envelope(patch.len() - 1, base, &patch),
            Err(CodecError::Format("delta patch exceeds its target length"))
        ));
    }

    #[test]
    fn envelope_rejects_bounds_truncation_and_trailing_frames() {
        let logical = vec![b'x'; 4096];
        let encoded = encode_envelope(&logical).unwrap();
        assert_eq!(decode_envelope(&encoded, logical.len()).unwrap(), logical);
        assert!(matches!(
            decode_envelope(&encoded, logical.len() - 1),
            Err(CodecError::ReadLimit { .. })
        ));
        assert!(decode_envelope(&encoded[..encoded.len() - 1], usize::MAX).is_err());
        let mut trailing = encoded;
        trailing.push(0);
        // Repair the envelope stored length so frame-consumption validation sees it.
        let mut header = parse_envelope_header(&trailing[..ENVELOPE_HEADER_LEN]).unwrap();
        header.stored_length = (trailing.len() - ENVELOPE_HEADER_LEN) as u64;
        trailing[..ENVELOPE_HEADER_LEN].copy_from_slice(&encode_envelope_header(header).unwrap());
        assert!(matches!(
            decode_envelope(&trailing, usize::MAX),
            Err(CodecError::Format("trailing zstd frame bytes"))
        ));
    }

    /// A manifest of `count` longest chunks.
    fn chunked_manifest(count: usize) -> ContentChunkManifestRecord {
        ContentChunkManifestRecord {
            logical_length: count as u64 * u64::from(wheat_core::MAX_CONTENT_CHUNK_BYTES),
            entries: wheat_core::ContentManifestEntries::Chunks(
                (0..count)
                    .map(|index| wheat_core::ContentChunkRecord {
                        id: ContentId::of(&index.to_le_bytes()),
                        length: wheat_core::MAX_CONTENT_CHUNK_BYTES,
                    })
                    .collect(),
            ),
        }
    }

    #[test]
    fn a_chunked_envelope_reads_whatever_its_blobs_length() {
        // 2 GiB, past the hard limit on one record: only the manifest is read.
        let manifest = chunked_manifest(512);
        let encoded = encode_chunked_envelope(&manifest).unwrap();
        let mut reader = &encoded[..];
        let (header, payload) = read_envelope_file_raw(&mut reader, encoded.len() as u64).unwrap();
        assert_eq!(header.codec, Codec::Chunked);
        assert_eq!(header.logical_length, 2 << 30);
        header.validate(encoded.len() as u64, 0).unwrap();
        assert!(matches!(
            decode_payload(header.codec, payload.clone(), header.logical_length, 0),
            Ok(DecodedPayload::Chunked(decoded)) if decoded == manifest
        ));
        // Read as plain content, it is refused rather than assembled.
        assert!(decode(header.codec, payload, header.logical_length, usize::MAX).is_err());
    }

    #[test]
    fn a_chunked_header_must_agree_with_its_manifest() {
        let encoded = encode_chunked_envelope(&chunked_manifest(5)).unwrap();
        let header = parse_envelope_header(&encoded[..ENVELOPE_HEADER_LEN]).unwrap();
        let payload = encoded[ENVELOPE_HEADER_LEN..].to_vec();
        for logical_length in [CHUNKED_CONTENT_THRESHOLD, MAX_CHUNKED_CONTENT_BYTES + 1] {
            let forged = EnvelopeHeader {
                logical_length,
                ..header
            };
            assert!(forged.validate(encoded.len() as u64, usize::MAX).is_err());
        }
        assert!(matches!(
            decode_payload(header.codec, payload, header.logical_length + 1, usize::MAX),
            Err(CodecError::Format(
                "chunk manifest length differs from its envelope"
            ))
        ));
        let oversized = EnvelopeHeader {
            stored_length: MAX_CHUNK_MANIFEST_BYTES + 1,
            ..header
        };
        let physical = oversized.physical_length().unwrap();
        assert!(oversized.validate(physical, usize::MAX).is_err());
    }

    #[test]
    fn file_reader_rejects_forged_logical_length_before_payload_read() {
        let encoded = encode_envelope(b"x").unwrap();
        let mut header = parse_envelope_header(&encoded[..ENVELOPE_HEADER_LEN]).unwrap();
        header.logical_length = u64::MAX;
        let header = encode_envelope_header(header).unwrap();
        let mut reader = &header[..];
        assert!(matches!(
            read_envelope_file(&mut reader, (ENVELOPE_HEADER_LEN + 1) as u64, usize::MAX),
            Err(EnvelopeFileError::Codec(CodecError::HardLimit))
        ));
    }

    #[test]
    fn file_reader_requires_exact_stat_size_and_detects_payload_changes() {
        let encoded = encode_envelope(b"payload").unwrap();
        let mut exact = &encoded[..];
        assert_eq!(
            read_envelope_file(&mut exact, encoded.len() as u64, 7).unwrap(),
            b"payload"
        );

        let mut wrong_stat = &encoded[..];
        assert!(matches!(
            read_envelope_file(&mut wrong_stat, encoded.len() as u64 + 1, usize::MAX),
            Err(EnvelopeFileError::Codec(CodecError::Format(
                "stored length differs"
            )))
        ));

        let mut truncated = &encoded[..encoded.len() - 1];
        assert!(matches!(
            read_envelope_file(&mut truncated, encoded.len() as u64, usize::MAX),
            Err(EnvelopeFileError::Changed)
        ));

        let mut trailing = encoded;
        trailing.push(0);
        let physical_length = (trailing.len() - 1) as u64;
        let mut grown = &trailing[..];
        assert!(matches!(
            read_envelope_file(&mut grown, physical_length, usize::MAX),
            Err(EnvelopeFileError::Changed)
        ));
    }
}
