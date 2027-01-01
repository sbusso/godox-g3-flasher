use std::fs;
use std::path::Path;

use md5::{Digest, Md5};
use serde::{Deserialize, Serialize};

use crate::error::{G3Error, Result};

/// Maximum supported firmware file size: 1 MiB (0x100000 bytes).
pub const MAX_FIRMWARE_SIZE: usize = 0x10_0000;

/// Minimum supported firmware payload size: 1 KiB (1024 bytes).
pub const MIN_FIRMWARE_SIZE: usize = 1024;

/// 8-byte magic trailer identifying a Godox G3 V2.0 firmware container.
pub const G3_CONTAINER_MAGIC: [u8; 8] = [0xAA, 0x55, 0x66, 0x99, 0x77, 0x88, 0x22, 0x33];

/// Standard G3 block size (1 KiB).
const BLOCK_SIZE: usize = 1024;

/// Detected format of a Godox G3 firmware `.bin` file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FirmwareFormat {
    /// G3 V2.0 container: `payload || md5(16B) || utf8_name(L) || u16le(L) || magic(8B)`.
    /// On typical iT30 Pro files (e.g. `iT30ProS_V1.02.bin`, L = 18), the footer is 44 bytes.
    V2Container,
    /// Raw G3 binary image (e.g. iT32 `.bin` without container trailer).
    RawBin,
}

/// Informational ARM Cortex-M vector table inspection result.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArmVectorTable {
    pub initial_sp: Option<u32>,
    pub reset_handler: Option<u32>,
    pub inferred_base: Option<u32>,
    pub valid: bool,
}

/// Serializable metadata summary of a validated firmware image (without raw payload bytes).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FirmwareSummary {
    pub filename: String,
    pub format: FirmwareFormat,
    pub file_size: usize,
    pub payload_size: usize,
    pub footer_size: usize,
    pub block_count: usize,
    pub embedded_name: Option<String>,
    pub model_hint: String,
    pub md5_hex: String,
    pub md5_verified: bool,
    pub arm_vector: ArmVectorTable,
    pub warnings: Vec<String>,
}

/// Validated Godox G3 firmware image ready for inspection or flashing.
#[derive(Debug, Clone)]
pub struct FirmwareImage {
    pub summary: FirmwareSummary,
    pub payload: Vec<u8>,
}

impl FirmwareImage {
    /// Load and validate a firmware `.bin` file from disk.
    pub fn from_file(path: &Path) -> Result<Self> {
        if !path.is_file() {
            return Err(G3Error::Firmware(format!(
                "Firmware file does not exist: {}",
                path.display()
            )));
        }
        let meta = fs::metadata(path)?;
        if meta.len() as usize > MAX_FIRMWARE_SIZE {
            return Err(G3Error::Firmware(format!(
                "Firmware file size ({} bytes) exceeds 1 MiB (0x{:X}) limit",
                meta.len(),
                MAX_FIRMWARE_SIZE
            )));
        }
        let bytes = fs::read(path)?;
        let filename = path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("firmware.bin");
        Self::from_bytes(&bytes, filename)
    }

    /// Validate a firmware image from raw bytes and its filename.
    pub fn from_bytes(raw: &[u8], filename: &str) -> Result<Self> {
        let file_size = raw.len();
        if file_size == 0 {
            return Err(G3Error::Firmware("Firmware file is empty".to_string()));
        }
        if file_size > MAX_FIRMWARE_SIZE {
            return Err(G3Error::Firmware(format!(
                "Firmware size ({} bytes) exceeds 1 MiB (0x{:X}) limit",
                file_size, MAX_FIRMWARE_SIZE
            )));
        }

        let (format, payload_slice, footer_size, embedded_name, md5_hex, md5_verified) =
            if raw.ends_with(&G3_CONTAINER_MAGIC) {
                let parsed = unpack_v2_container(raw)?;
                (
                    FirmwareFormat::V2Container,
                    parsed.payload,
                    parsed.footer_size,
                    Some(parsed.name),
                    parsed.md5_hex,
                    true,
                )
            } else {
                let digest = Md5::digest(raw);
                (
                    FirmwareFormat::RawBin,
                    raw,
                    0,
                    None,
                    hex_lower(&digest),
                    false,
                )
            };

        let payload_size = payload_slice.len();
        if payload_size < MIN_FIRMWARE_SIZE {
            return Err(G3Error::Firmware(format!(
                "Firmware payload too small ({} bytes; minimum is {} bytes)",
                payload_size, MIN_FIRMWARE_SIZE
            )));
        }

        // Reject single-byte fill files (e.g. all 0x00 or all 0xFF).
        let first = payload_slice[0];
        if payload_slice.iter().all(|&b| b == first) {
            return Err(G3Error::Firmware(format!(
                "Firmware payload is filled with a single repeated byte (0x{:02X})",
                first
            )));
        }

        let arm_vector = inspect_arm_vector(payload_slice);

        // Reject plain ASCII text files that do not have a valid Cortex-M vector table.
        if !arm_vector.valid
            && payload_slice
                .iter()
                .all(|&b| (32..127).contains(&b) || matches!(b, b'\r' | b'\n' | b'\t'))
        {
            return Err(G3Error::Firmware(
                "File appears to be plain ASCII text rather than a G3 firmware binary".to_string(),
            ));
        }

        let mut warnings = Vec::new();
        if !arm_vector.valid {
            warnings.push(
                "Non-standard ARM Cortex-M vector table header (expected for encrypted or custom-bootloader images)"
                    .to_string(),
            );
        }

        if let Some(ext) = Path::new(filename).extension().and_then(|s| s.to_str()) {
            if !ext.eq_ignore_ascii_case("bin") {
                warnings.push(format!(
                    "Unexpected file extension '.{}'; parsed as Godox G3 binary",
                    ext
                ));
            }
        }

        let hint_source = embedded_name.as_deref().unwrap_or(filename);
        let model_hint = guess_model_hint(hint_source);
        let block_count = payload_size.div_ceil(BLOCK_SIZE);

        Ok(Self {
            summary: FirmwareSummary {
                filename: filename.to_string(),
                format,
                file_size,
                payload_size,
                footer_size,
                block_count,
                embedded_name,
                model_hint,
                md5_hex,
                md5_verified,
                arm_vector,
                warnings,
            },
            payload: payload_slice.to_vec(),
        })
    }

    pub fn is_v2_container(&self) -> bool {
        self.summary.format == FirmwareFormat::V2Container
    }
}

struct UnpackedContainer<'a> {
    payload: &'a [u8],
    footer_size: usize,
    md5_hex: String,
    name: String,
}

fn unpack_v2_container(raw: &[u8]) -> Result<UnpackedContainer<'_>> {
    if !raw.ends_with(&G3_CONTAINER_MAGIC) {
        return Err(G3Error::Firmware(
            "Missing G3 V2.0 container magic trailer".to_string(),
        ));
    }
    if raw.len() < 10 {
        return Err(G3Error::Firmware(
            "G3 V2.0 container trailer is truncated".to_string(),
        ));
    }

    let name_len = u16::from_le_bytes([raw[raw.len() - 10], raw[raw.len() - 9]]) as usize;
    // Footer = 16B MD5 + name_len + 2B length + 8B magic = name_len + 26 bytes
    // (44 bytes when name_len == 18, e.g. "iT30ProS_V1.02.bin").
    let footer_size = name_len + 26;
    if name_len == 0 || raw.len() <= footer_size {
        return Err(G3Error::Firmware(format!(
            "Invalid G3 V2.0 container footer length (name_len={}, file_size={})",
            name_len,
            raw.len()
        )));
    }

    let payload_len = raw.len() - footer_size;
    let payload = &raw[..payload_len];
    let stored_md5 = &raw[payload_len..payload_len + 16];
    let name_bytes = &raw[payload_len + 16..payload_len + 16 + name_len];

    let actual_md5 = Md5::digest(payload);
    if stored_md5 != actual_md5.as_slice() {
        return Err(G3Error::Firmware(format!(
            "G3 V2.0 container MD5 mismatch: expected {}, computed {}",
            hex_lower(stored_md5),
            hex_lower(&actual_md5)
        )));
    }

    let name = std::str::from_utf8(name_bytes)
        .map_err(|e| G3Error::Firmware(format!("G3 V2.0 container embedded name is not valid UTF-8: {e}")))?
        .to_string();

    if name.trim().is_empty() || name.chars().any(|c| c.is_control()) {
        return Err(G3Error::Firmware(
            "G3 V2.0 container embedded name is empty or contains control characters".to_string(),
        ));
    }

    Ok(UnpackedContainer {
        payload,
        footer_size,
        md5_hex: hex_lower(stored_md5),
        name,
    })
}

/// Pack a raw G3 payload into a standard Godox G3 V2.0 container with MD5 + name + magic footer.
pub fn pack_v2_container(payload: &[u8], embedded_name: &str) -> Result<Vec<u8>> {
    if payload.is_empty() {
        return Err(G3Error::Firmware(
            "Cannot pack an empty payload into a G3 V2.0 container".to_string(),
        ));
    }
    let name_bytes = embedded_name.as_bytes();
    if name_bytes.is_empty()
        || name_bytes.len() > u16::MAX as usize
        || embedded_name.trim().is_empty()
        || embedded_name.chars().any(|c| c.is_control())
    {
        return Err(G3Error::Firmware(
            "Invalid embedded container filename".to_string(),
        ));
    }

    let digest = Md5::digest(payload);
    let mut out = Vec::with_capacity(payload.len() + 26 + name_bytes.len());
    out.extend_from_slice(payload);
    out.extend_from_slice(&digest);
    out.extend_from_slice(name_bytes);
    out.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
    out.extend_from_slice(&G3_CONTAINER_MAGIC);
    Ok(out)
}

fn inspect_arm_vector(payload: &[u8]) -> ArmVectorTable {
    if payload.len() < 16 {
        return ArmVectorTable {
            initial_sp: None,
            reset_handler: None,
            inferred_base: None,
            valid: false,
        };
    }

    let sp = u32::from_le_bytes(payload[0..4].try_into().unwrap());
    let reset = u32::from_le_bytes(payload[4..8].try_into().unwrap());
    let nmi = u32::from_le_bytes(payload[8..12].try_into().unwrap());
    let fault = u32::from_le_bytes(payload[12..16].try_into().unwrap());

    // Special case for X3 Pro family (SP == 0x20270000, app base 0x08020000).
    if sp == 0x2027_0000 {
        let base = 0x0802_0000u32;
        let limit = (base as usize + payload.len()).min(0x0804_0000) as u32;
        let ok = [reset, nmi, fault]
            .iter()
            .all(|&addr| (0x0803_0000..limit).contains(&addr) && (addr & 1) == 1);
        return ArmVectorTable {
            initial_sp: Some(sp),
            reset_handler: Some(reset),
            inferred_base: ok.then_some(base),
            valid: ok,
        };
    }

    let sp_ok = ((0x2000_0000..=0x2020_0000).contains(&sp)
        || (0x1000_0000..=0x1004_0000).contains(&sp))
        && (sp & 3) == 0;
    let reset_ok = (0x0800_0000..=0x0840_0000).contains(&reset) && (reset & 1) == 1;
    let inferred_base = if sp_ok && reset_ok {
        Some(reset & !0x3FF)
    } else {
        None
    };

    ArmVectorTable {
        initial_sp: Some(sp),
        reset_handler: Some(reset),
        inferred_base,
        valid: inferred_base.is_some(),
    }
}

pub(crate) fn hex_lower(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        use std::fmt::Write;
        let _ = write!(&mut s, "{:02x}", b);
    }
    s
}

fn norm_model_token(text: &str) -> String {
    text.chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .map(|c| c.to_ascii_lowercase())
        .collect()
}

fn strip_known_ext(name: &str) -> &str {
    let base = Path::new(name.trim())
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(name.trim());
    for ext in [".bin", ".dfu", ".fri", ".zip"] {
        if base.len() >= ext.len()
            && base[base.len() - ext.len()..].eq_ignore_ascii_case(ext)
        {
            return &base[..base.len() - ext.len()];
        }
    }
    base
}

fn is_separator(c: char) -> bool {
    matches!(c, '_' | '-' | ' ')
}

fn is_cjk(c: char) -> bool {
    ('\u{4E00}'..='\u{9FFF}').contains(&c)
}

fn starts_with_version_or_patch_token(rest: &str) -> bool {
    let token_end = rest
        .find(is_separator)
        .unwrap_or(rest.len());
    let token = &rest[..token_end];
    let lower = token.to_ascii_lowercase();

    // v1, v1.02, v1_18
    if let Some(after_v) = lower.strip_prefix('v') {
        if after_v.chars().next().is_some_and(|c| c.is_ascii_digit()) {
            return true;
        }
    }

    // rf<digits>v<digit>...
    if let Some(after_rf) = lower.strip_prefix("rf") {
        let digits_len = after_rf.chars().take_while(|c| c.is_ascii_digit()).count();
        if digits_len > 0 {
            let tail = &after_rf[digits_len..];
            if let Some(after_v) = tail.strip_prefix('v') {
                if after_v.chars().next().is_some_and(|c| c.is_ascii_digit()) {
                    return true;
                }
            }
        }
    }

    // key<1..=4 hex>
    if let Some(hex) = lower.strip_prefix("key") {
        if (1..=4).contains(&hex.len()) && hex.chars().all(|c| c.is_ascii_hexdigit()) {
            return true;
        }
    }

    // s<6+ hex>
    if let Some(hex) = lower.strip_prefix('s') {
        if hex.len() >= 6 && hex.chars().all(|c| c.is_ascii_hexdigit()) {
            return true;
        }
    }

    matches!(
        lower.as_str(),
        "app"
            | "container"
            | "mask"
            | "stock"
            | "patched"
            | "patch"
            | "keypatch"
            | "mod"
            | "ar"
            | "wz"
    )
}

fn split_before_suffix(stem: &str) -> &str {
    for (idx, ch) in stem.char_indices() {
        if is_cjk(ch) {
            return stem[..idx].trim_matches(is_separator);
        }
        if is_separator(ch) {
            let after_sep = stem[idx..].trim_start_matches(is_separator);
            if !after_sep.is_empty() && starts_with_version_or_patch_token(after_sep) {
                return stem[..idx].trim_matches(is_separator);
            }
        }
    }
    stem.trim_matches(is_separator)
}

fn guess_model_hint(filename: &str) -> String {
    let raw_stem = strip_known_ext(filename);
    let model = split_before_suffix(raw_stem);
    if model.eq_ignore_ascii_case("it30prosit30sv480s") {
        return "iT30ProS".to_string();
    }
    if model.is_empty() {
        raw_stem.to_string()
    } else {
        model.to_string()
    }
}

/// Extract a normalized lowercase alphanumeric model stem from a firmware filename
/// or G3 V2.0 embedded container name (matching `godox-firmware-lab` rules).
pub fn extract_model_stem(name: &str) -> String {
    let raw_stem = strip_known_ext(name);
    let cut = split_before_suffix(raw_stem);
    norm_model_token(cut)
}

/// Strictly match a hardware-reported G3 V2.0 `device_id` (from `0xA1`) against a
/// firmware filename or embedded container name, preventing cross-model mismatches.
pub fn device_id_matches_text(hw_device_id: &str, target_text: &str) -> bool {
    let raw_hw = hw_device_id.trim();
    let raw_tgt = Path::new(target_text.trim())
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(target_text.trim());
    let hw_norm = norm_model_token(raw_hw);
    if hw_norm.len() < 2 || raw_tgt.is_empty() {
        return false;
    }

    let tgt_stem = extract_model_stem(raw_tgt);
    if tgt_stem.is_empty() {
        return false;
    }
    if hw_norm == tgt_stem {
        return true;
    }

    // Handle official compound container names like `iT30ProSiT30SV480S_V1.07.bin`
    // and suffix boundaries, while rejecting mount-letter mismatches (e.g. X3Pro vs X3Pro_S).
    let raw_stem = strip_known_ext(raw_tgt);
    if raw_stem.len() >= raw_hw.len()
        && raw_stem.is_char_boundary(raw_hw.len())
        && raw_stem[..raw_hw.len()].eq_ignore_ascii_case(raw_hw)
    {
        let rest = &raw_stem[raw_hw.len()..];
        if rest.is_empty() {
            return true;
        }
        if let Some(first) = rest.chars().next() {
            if is_separator(first) {
                let after = rest.trim_start_matches(is_separator);
                if after.is_empty() {
                    return true;
                }
                let token_end = after.find(is_separator).unwrap_or(after.len());
                let token = &after[..token_end];
                // Reject single mount-letter suffix like `_S`, `_C`, `_N`, `_F`, `_O`, `_L`, `_P`
                if token.len() == 1
                    && matches!(
                        token.as_bytes()[0].to_ascii_lowercase(),
                        b'c' | b'n' | b's' | b'f' | b'o' | b'l' | b'p'
                    )
                {
                    return false;
                }
                // Accept version, Zxx hardware revision, app/key/container/mask, or CJK suffix.
                let low = token.to_ascii_lowercase();
                if starts_with_version_or_patch_token(after)
                    || after.chars().next().is_some_and(is_cjk)
                    || (low.starts_with('z')
                        && low.len() >= 2
                        && low[1..].chars().all(|c| c.is_ascii_digit()))
                {
                    return true;
                }
            }
            // Official compound prefix like `iT30ProS` + `iT30S...`
            if rest.starts_with("iT")
                && rest[2..].chars().next().is_some_and(|c| c.is_ascii_digit())
            {
                return true;
            }
        }
    }

    false
}

/// Verify whether a hardware-reported G3 V2.0 `device_id` matches a validated `FirmwareImage`.
pub fn device_id_matches_firmware(hw_device_id: &str, fw: &FirmwareImage) -> bool {
    let hw_clean = hw_device_id.trim();
    if hw_clean.is_empty() {
        return false;
    }

    if fw.is_v2_container() {
        if let Some(ref embedded) = fw.summary.embedded_name {
            if !device_id_matches_text(hw_clean, embedded) {
                return false;
            }
            let fn_stem = extract_model_stem(&fw.summary.filename);
            let hw_norm = norm_model_token(hw_clean);
            let generic_names = [
                "firmware", "fw", "out", "temp", "tmp", "test", "patched", "stock",
            ];
            if !fn_stem.is_empty() && !generic_names.contains(&fn_stem.as_str()) {
                let cn_stem = extract_model_stem(embedded);
                if fn_stem != hw_norm
                    && fn_stem != cn_stem
                    && !device_id_matches_text(hw_clean, &fw.summary.filename)
                    && hw_norm != cn_stem
                {
                    return false;
                }
            }
            return true;
        }
    }

    device_id_matches_text(hw_clean, &fw.summary.filename)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_cortex_payload(size: usize) -> Vec<u8> {
        let mut buf = vec![0x5Au8; size];
        // Valid STM32/AT32 vector table: SP = 0x20010000, Reset = 0x08004101
        buf[0..4].copy_from_slice(&0x2001_0000u32.to_le_bytes());
        buf[4..8].copy_from_slice(&0x0800_4101u32.to_le_bytes());
        buf[8..12].copy_from_slice(&0x0800_4201u32.to_le_bytes());
        buf[12..16].copy_from_slice(&0x0800_4301u32.to_le_bytes());
        buf
    }

    #[test]
    fn validates_44_byte_it30pro_v2_container() {
        let payload = sample_cortex_payload(4096);
        // "iT30ProS_V1.02.bin" is 18 bytes => 16 + 18 + 2 + 8 = 44 bytes footer!
        let container = pack_v2_container(&payload, "iT30ProS_V1.02.bin").unwrap();
        assert_eq!(container.len(), payload.len() + 44);

        let fw = FirmwareImage::from_bytes(&container, "iT30ProS_V1.02.bin").unwrap();
        assert_eq!(fw.summary.format, FirmwareFormat::V2Container);
        assert_eq!(fw.summary.footer_size, 44);
        assert_eq!(fw.summary.payload_size, 4096);
        assert_eq!(fw.summary.block_count, 4);
        assert!(fw.summary.md5_verified);
        assert_eq!(
            fw.summary.embedded_name.as_deref(),
            Some("iT30ProS_V1.02.bin")
        );
        assert!(fw.summary.arm_vector.valid);
        assert!(device_id_matches_firmware("iT30ProS", &fw));
        assert!(!device_id_matches_firmware("iT30ProC", &fw));
        assert!(!device_id_matches_firmware("iT32", &fw));
    }

    #[test]
    fn rejects_corrupted_v2_container_md5() {
        let payload = sample_cortex_payload(2048);
        let mut container = pack_v2_container(&payload, "iT30ProS_V1.02.bin").unwrap();
        container[100] ^= 0xFF;

        let err = FirmwareImage::from_bytes(&container, "iT30ProS_V1.02.bin").unwrap_err();
        assert!(matches!(err, G3Error::Firmware(_)));
        assert!(err.to_string().contains("MD5 mismatch"));
    }

    #[test]
    fn validates_raw_it32_bin() {
        let payload = sample_cortex_payload(2050);
        let fw = FirmwareImage::from_bytes(&payload, "iT32_V1.18.bin").unwrap();
        assert_eq!(fw.summary.format, FirmwareFormat::RawBin);
        assert_eq!(fw.summary.footer_size, 0);
        assert_eq!(fw.summary.payload_size, 2050);
        assert_eq!(fw.summary.block_count, 3);
        assert!(!fw.summary.md5_verified);
        assert!(device_id_matches_firmware("iT32", &fw));
        assert!(!device_id_matches_firmware("iT30ProS", &fw));
    }

    #[test]
    fn enforces_max_1mb_limit() {
        let oversized = vec![0xA5u8; MAX_FIRMWARE_SIZE + 1];
        let err = FirmwareImage::from_bytes(&oversized, "too_big.bin").unwrap_err();
        assert!(matches!(err, G3Error::Firmware(_)));
        assert!(err.to_string().contains("exceeds 1 MiB"));
    }

    #[test]
    fn strict_model_matching_prevents_cross_flashing() {
        assert!(device_id_matches_text("iT32", "iT32_V1.18.bin"));
        assert!(device_id_matches_text("iT30ProS", "iT30ProSiT30SV480S_V1.07.bin"));
        assert!(!device_id_matches_text("V480S", "iT30ProSiT30SV480S_V1.07.bin"));
        assert!(!device_id_matches_text("X3Pro", "X3pro_S_v1.11_app.bin"));
        assert!(device_id_matches_text("X3ProS", "X3pro_S_v1.11_app.bin"));
        assert!(!device_id_matches_text("XR", "XRS_V1.04.bin"));
    }
}
