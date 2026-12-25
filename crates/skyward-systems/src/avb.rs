//! Unsigned AVB 1.0 hash footer (`AVBf` + `AVB0`) for rebuilt `init_boot`
//! images, matching `avbtool add_hash_footer --algorithm NONE`.
//!
//! Bootloaders such as SM8735P ABL require a valid AVB 1.0 footer at the end
//! of `boot`, `vendor_boot`, and `init_boot` even when unlocked; without it,
//! ABL rejects the slot after `BootImage::to_bytes()` rewrites `init_boot`.

use anyhow::{ensure, Context, Result};
use sha2::{Digest, Sha256};

/// The block unit avbtool lays an image and its vbmeta image out in.
const BLOCK: usize = 4096;
pub const FOOTER_LEN: usize = 64;
pub const HEADER_LEN: usize = 256;
const TAG_PROPERTY: u64 = 0;
const TAG_HASH: u64 = 2;
const RELEASE: &[u8] = b"skyward-systems";

/// Extract all `AVB_DESCRIPTOR_TAG_PROPERTY (0)` descriptors as `(key, value)`
/// pairs from an existing AVB 1.0 footer (`AVBf` + `AVB0`) at the end of
/// `image`. Works for both signed (`SHA256_RSA4096`, non-zero authentication
/// block) and unsigned (`NONE`) footers. Returns an empty `Vec` if `image` has
/// no valid AVB 1.0 footer or contains no property descriptors.
pub fn extract_properties(image: &[u8]) -> Vec<(String, Vec<u8>)> {
    let Some(footer) = image.len().checked_sub(FOOTER_LEN).map(|at| &image[at..]) else {
        return Vec::new();
    };
    if &footer[0..4] != b"AVBf" {
        return Vec::new();
    }
    let version_major = u32::from_be_bytes(footer[4..8].try_into().unwrap());
    if version_major != 1 {
        return Vec::new();
    }
    let vb_offset = u64::from_be_bytes(footer[20..28].try_into().unwrap()) as usize;
    let vb_size = u64::from_be_bytes(footer[28..36].try_into().unwrap()) as usize;
    let Some(vb) = vb_offset.checked_add(vb_size).and_then(|end| image.get(vb_offset..end)) else {
        return Vec::new();
    };
    if vb.len() < HEADER_LEN || &vb[0..4] != b"AVB0" {
        return Vec::new();
    }
    let auth_size = u64::from_be_bytes(vb[12..20].try_into().unwrap()) as usize;
    let aux_size = u64::from_be_bytes(vb[20..28].try_into().unwrap()) as usize;
    let desc_offset = u64::from_be_bytes(vb[96..104].try_into().unwrap()) as usize;
    let desc_size = u64::from_be_bytes(vb[104..112].try_into().unwrap()) as usize;
    let Some(aux_start) = HEADER_LEN.checked_add(auth_size) else {
        return Vec::new();
    };
    let Some(aux_end) = aux_start.checked_add(aux_size) else {
        return Vec::new();
    };
    if aux_end > vb.len() {
        return Vec::new();
    }
    let Some(descs_start) = aux_start.checked_add(desc_offset) else {
        return Vec::new();
    };
    let Some(descs_end) = descs_start.checked_add(desc_size) else {
        return Vec::new();
    };
    if descs_end > aux_end {
        return Vec::new();
    }

    let mut props = Vec::new();
    let mut cursor = &vb[descs_start..descs_end];
    while cursor.len() >= 16 {
        let tag = u64::from_be_bytes(cursor[0..8].try_into().unwrap());
        let following = u64::from_be_bytes(cursor[8..16].try_into().unwrap()) as usize;
        if !following.is_multiple_of(8) {
            break;
        }
        let Some(total) = 16usize.checked_add(following) else {
            break;
        };
        if total > cursor.len() {
            break;
        }
        let body = &cursor[16..total];
        if tag == TAG_PROPERTY && body.len() >= 16 {
            let key_len = u64::from_be_bytes(body[0..8].try_into().unwrap()) as usize;
            let val_len = u64::from_be_bytes(body[8..16].try_into().unwrap()) as usize;
            let payload = &body[16..];
            if let Some(val_start) = key_len.checked_add(1)
                && let Some(val_end) = val_start.checked_add(val_len)
                && val_end < payload.len()
                && payload[key_len] == 0
                && payload[val_end] == 0
                && let Ok(key) = std::str::from_utf8(&payload[..key_len])
            {
                props.push((key.to_string(), payload[val_start..val_end].to_vec()));
            }
        }
        cursor = &cursor[total..];
    }
    props
}

/// Encode a single `AVB_DESCRIPTOR_TAG_PROPERTY (0)` descriptor, 8-byte padded.
fn property_descriptor(key: &str, value: &[u8]) -> Vec<u8> {
    let mut d = Vec::new();
    d.extend_from_slice(&TAG_PROPERTY.to_be_bytes());
    d.extend_from_slice(&0u64.to_be_bytes());
    d.extend_from_slice(&(key.len() as u64).to_be_bytes());
    d.extend_from_slice(&(value.len() as u64).to_be_bytes());
    d.extend_from_slice(key.as_bytes());
    d.push(0);
    d.extend_from_slice(value);
    d.push(0);
    d.resize(d.len().next_multiple_of(8), 0);
    let following = (d.len() - 16) as u64;
    d[8..16].copy_from_slice(&following.to_be_bytes());
    d
}

/// Grow `image` to fill a `partition_size`-byte partition named `partition`
/// with an unsigned AVB 1.0 hash footer (`AVB0` vbmeta + `AVBf` footer at
/// `partition_size - 64`), matching `avbtool add_hash_footer --algorithm NONE`,
/// plus any `properties` encoded as `AVB_DESCRIPTOR_TAG_PROPERTY` descriptors.
pub fn footed_with_properties(
    image: &[u8],
    partition: &str,
    partition_size: usize,
    salt: &[u8],
    rollback_index: u64,
    properties: &[(String, Vec<u8>)],
) -> Result<Vec<u8>> {
    let digest = Sha256::new().chain_update(salt).chain_update(image).finalize();
    let mut descriptors = hash_descriptor(image.len() as u64, partition, salt, &digest);
    for (key, value) in properties {
        descriptors.extend_from_slice(&property_descriptor(key, value));
    }
    let vbmeta = vbmeta(&descriptors, rollback_index);
    let offset = image.len().next_multiple_of(BLOCK);
    let end = offset + vbmeta.len().next_multiple_of(BLOCK);
    ensure!(
        end + BLOCK <= partition_size,
        "a {}-byte image and its vbmeta image do not fit a {partition_size}-byte {partition} partition beside its footer",
        image.len()
    );
    let mut out = Vec::with_capacity(partition_size);
    out.extend_from_slice(image);
    out.resize(offset, 0);
    out.extend_from_slice(&vbmeta);
    out.resize(partition_size - FOOTER_LEN, 0);
    out.extend_from_slice(b"AVBf");
    out.extend_from_slice(&1u32.to_be_bytes());
    out.extend_from_slice(&0u32.to_be_bytes());
    for n in [image.len(), offset, vbmeta.len()] {
        out.extend_from_slice(&(n as u64).to_be_bytes());
    }
    out.resize(partition_size, 0);
    Ok(out)
}

/// Grow `image` to fill a `partition_size`-byte partition named `partition`
/// with an unsigned AVB 1.0 hash footer (`AVB0` vbmeta + `AVBf` footer at
/// `partition_size - 64`), matching `avbtool add_hash_footer --algorithm NONE`.
pub fn footed(image: &[u8], partition: &str, partition_size: usize, salt: &[u8], rollback_index: u64) -> Result<Vec<u8>> {
    footed_with_properties(image, partition, partition_size, salt, rollback_index, &[])
}

/// Wrap a rebuilt `init_boot` image with an unsigned AVB 1.0 hash footer
/// (`algorithm = NONE`, `rollback_index = 0`, `partition_name = "init_boot"`)
/// padded to the full `partition_size` bytes.
pub fn init_boot_footed(image: &[u8], partition_size: u64) -> Result<Vec<u8>> {
    init_boot_footed_preserving(image, &[], partition_size)
}

/// Wrap a rebuilt `init_boot` image with an unsigned AVB 1.0 hash footer
/// while preserving any `AVB_DESCRIPTOR_TAG_PROPERTY` descriptors (such as
/// `com.android.build.init_boot.{os_version,security_patch,fingerprint}`)
/// present in `original`.
pub fn init_boot_footed_preserving(image: &[u8], original: &[u8], partition_size: u64) -> Result<Vec<u8>> {
    let size = usize::try_from(partition_size).context("init_boot partition size does not fit in memory")?;
    let salt = Sha256::digest(image);
    let properties = extract_properties(original);
    footed_with_properties(image, crate::store::INIT_BOOT, size, &salt, 0, &properties)
}

fn hash_descriptor(image_size: u64, partition: &str, salt: &[u8], digest: &[u8]) -> Vec<u8> {
    let mut algorithm = [0u8; 32];
    algorithm[..6].copy_from_slice(b"sha256");
    let mut d = Vec::new();
    d.extend_from_slice(&TAG_HASH.to_be_bytes());
    d.extend_from_slice(&0u64.to_be_bytes());
    d.extend_from_slice(&image_size.to_be_bytes());
    d.extend_from_slice(&algorithm);
    for n in [partition.len(), salt.len(), digest.len(), 0] {
        d.extend_from_slice(&(n as u32).to_be_bytes());
    }
    d.extend_from_slice(&[0; 60]);
    d.extend_from_slice(partition.as_bytes());
    d.extend_from_slice(salt);
    d.extend_from_slice(digest);
    d.resize(d.len().next_multiple_of(8), 0);
    let following = (d.len() - 16) as u64;
    d[8..16].copy_from_slice(&following.to_be_bytes());
    d
}

fn vbmeta(descriptors: &[u8], rollback_index: u64) -> Vec<u8> {
    let aux = descriptors.len().next_multiple_of(64);
    let mut v = Vec::with_capacity(HEADER_LEN + aux);
    v.extend_from_slice(b"AVB0");
    v.extend_from_slice(&1u32.to_be_bytes());
    v.extend_from_slice(&0u32.to_be_bytes());
    v.extend_from_slice(&0u64.to_be_bytes());
    v.extend_from_slice(&(aux as u64).to_be_bytes());
    // Algorithm NONE (0).
    v.extend_from_slice(&0u32.to_be_bytes());
    let n = descriptors.len();
    let fields: [u64; 11] = [0, 0, 0, 0, n as u64, 0, n as u64, 0, 0, n as u64, rollback_index];
    for field in fields {
        v.extend_from_slice(&field.to_be_bytes());
    }
    // Flags + rollback_index_location.
    v.extend_from_slice(&0u32.to_be_bytes());
    v.extend_from_slice(&0u32.to_be_bytes());
    v.extend_from_slice(RELEASE);
    v.resize(HEADER_LEN, 0);
    v.extend_from_slice(descriptors);
    v.resize(HEADER_LEN + aux, 0);
    v
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// Parse and verify an unsigned AVB 1.0 footer at the end of `part`:
    /// returns `(original_image_size, vbmeta_offset, vbmeta_size, rollback_index)`.
    pub fn verify_unsigned_footer(part: &[u8], expected_partition: &str) -> (u64, u64, u64, u64) {
        let footer_at = part.len() - FOOTER_LEN;
        let footer = &part[footer_at..];
        assert_eq!(&footer[0..4], b"AVBf", "AVBf magic at partition_size - 64");
        assert_eq!(u32::from_be_bytes(footer[4..8].try_into().unwrap()), 1, "footer version major");
        assert_eq!(u32::from_be_bytes(footer[8..12].try_into().unwrap()), 0, "footer version minor");
        let orig_size = u64::from_be_bytes(footer[12..20].try_into().unwrap());
        let vb_offset = u64::from_be_bytes(footer[20..28].try_into().unwrap());
        let vb_size = u64::from_be_bytes(footer[28..36].try_into().unwrap());

        let vb = &part[vb_offset as usize..(vb_offset + vb_size) as usize];
        assert_eq!(&vb[0..4], b"AVB0", "AVB0 magic at vbmeta_offset");
        assert_eq!(u32::from_be_bytes(vb[4..8].try_into().unwrap()), 1);
        assert_eq!(u32::from_be_bytes(vb[8..12].try_into().unwrap()), 0);
        assert_eq!(u32::from_be_bytes(vb[28..32].try_into().unwrap()), 0, "algorithm NONE");
        let rb = u64::from_be_bytes(vb[112..120].try_into().unwrap());

        // Verify hash descriptor matches image_size, partition name, and SHA-256(salt || image).
        let desc = &vb[HEADER_LEN..];
        assert_eq!(u64::from_be_bytes(desc[0..8].try_into().unwrap()), TAG_HASH);
        assert_eq!(u64::from_be_bytes(desc[16..24].try_into().unwrap()), orig_size);
        assert_eq!(&desc[24..30], b"sha256");
        let name_len = u32::from_be_bytes(desc[56..60].try_into().unwrap()) as usize;
        let salt_len = u32::from_be_bytes(desc[60..64].try_into().unwrap()) as usize;
        let digest_len = u32::from_be_bytes(desc[64..68].try_into().unwrap()) as usize;
        let body = &desc[132..];
        let name = std::str::from_utf8(&body[..name_len]).unwrap();
        let salt = &body[name_len..name_len + salt_len];
        let digest = &body[name_len + salt_len..name_len + salt_len + digest_len];
        assert_eq!(name, expected_partition);
        let expected_digest = Sha256::new().chain_update(salt).chain_update(&part[..orig_size as usize]).finalize();
        assert_eq!(digest, expected_digest.as_slice(), "AVB hash descriptor SHA-256 matches image");

        (orig_size, vb_offset, vb_size, rb)
    }

    #[test]
    fn init_boot_footed_produces_valid_unsigned_avb_footer_at_partition_end() {
        let raw = vec![0x42u8; 8192];
        let part_size = 8 << 20; // 8 MiB (yupei init_boot_a)
        let out = init_boot_footed(&raw, part_size).unwrap();
        assert_eq!(out.len(), part_size as usize);
        let (orig_size, vb_offset, vb_size, rb) = verify_unsigned_footer(&out, "init_boot");
        assert_eq!(orig_size, 8192);
        assert_eq!(vb_offset, 8192);
        assert!(vb_size >= HEADER_LEN as u64);
        assert_eq!(rb, 0);
    }

    #[test]
    fn oversized_image_leaving_no_room_for_vbmeta_and_footer_is_refused() {
        let raw = vec![0x42u8; 8192];
        assert!(init_boot_footed(&raw, 16384).is_ok());
        assert!(init_boot_footed(&raw, 12288).is_err());
    }

    #[test]
    fn property_descriptors_survive_extract_and_re_foot_for_unsigned_and_signed_vbmeta() {
        let raw = vec![0x42u8; 8192];
        let part_size = 8 << 20;
        let props = vec![
            ("com.android.build.init_boot.os_version".to_string(), b"17".to_vec()),
            (
                "com.android.build.init_boot.fingerprint".to_string(),
                b"Xiaomi/yupei/miproduct:17/CP2A.260605.016/OS4.0.12.0.XPZCNXM:user/release-keys".to_vec(),
            ),
            ("com.android.build.init_boot.security_patch".to_string(), b"2026-09-01".to_vec()),
        ];
        let salt = Sha256::digest(&raw);
        let footed_v1 = footed_with_properties(&raw, "init_boot", part_size, &salt, 0, &props).unwrap();
        assert_eq!(extract_properties(&footed_v1), props);
        verify_unsigned_footer(&footed_v1, "init_boot");

        // Simulate a signed VBMeta block (non-zero authentication_data_block_size = 576 bytes,
        // matching SHA256_RSA4096) and confirm extract_properties skips the auth block cleanly.
        let mut signed = footed_v1.clone();
        let footer_at = signed.len() - FOOTER_LEN;
        let vb_off = u64::from_be_bytes(signed[footer_at + 20..footer_at + 28].try_into().unwrap()) as usize;
        let vb_sz = u64::from_be_bytes(signed[footer_at + 28..footer_at + 36].try_into().unwrap()) as usize;
        let old_vb = signed[vb_off..vb_off + vb_sz].to_vec();
        let auth_len = 576usize;
        let mut new_vb = Vec::with_capacity(old_vb.len() + auth_len);
        new_vb.extend_from_slice(&old_vb[..HEADER_LEN]);
        new_vb[12..20].copy_from_slice(&(auth_len as u64).to_be_bytes());
        new_vb.extend(std::iter::repeat_n(0xAAu8, auth_len));
        new_vb.extend_from_slice(&old_vb[HEADER_LEN..]);
        signed[vb_off..vb_off + new_vb.len()].copy_from_slice(&new_vb);
        signed[footer_at + 28..footer_at + 36].copy_from_slice(&(new_vb.len() as u64).to_be_bytes());
        assert_eq!(extract_properties(&signed), props, "properties extracted from signed VBMeta");

        // Re-footing a new payload with init_boot_footed_preserving keeps all properties intact.
        let raw2 = vec![0x99u8; 12288];
        let footed_v2 = init_boot_footed_preserving(&raw2, &signed, part_size as u64).unwrap();
        let (orig_size, _, _, rb) = verify_unsigned_footer(&footed_v2, "init_boot");
        assert_eq!(orig_size, 12288);
        assert_eq!(rb, 0);
        assert_eq!(extract_properties(&footed_v2), props);
    }
}
