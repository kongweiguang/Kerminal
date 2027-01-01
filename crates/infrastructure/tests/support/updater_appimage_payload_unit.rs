//! Update package parsing uses in-memory fixtures only and never touches user install directories.
//!
//! @author kongweiguang

use std::io::Write;

use flate2::{Compression, write::GzEncoder};

use super::prepare;

/// Constructs ELF64 AppImage identifiers to cover archive boundaries, without claiming they can actually launch.
fn appimage() -> Vec<u8> {
    let mut payload = vec![0_u8; 256];
    payload[..7].copy_from_slice(b"\x7fELF\x02\x01\x01");
    payload[8..11].copy_from_slice(b"AI\x02");
    payload[18..20].copy_from_slice(&[0x3e, 0]);
    payload[16] = 3;
    payload[20] = 1;
    payload[40] = 64;
    payload[52] = 64;
    payload[58] = 64;
    payload[60] = 1;
    payload[128..132].copy_from_slice(b"hsqs");
    payload[168] = 128;
    payload
}

/// Packs controlled entries with a regular tar archive, simulating signature-verified download bytes.
fn archive(entries: &[(&str, &[u8], tar::EntryType)]) -> Vec<u8> {
    let encoder = GzEncoder::new(Vec::new(), Compression::default());
    let mut builder = tar::Builder::new(encoder);
    for (name, bytes, kind) in entries {
        let mut header = tar::Header::new_gnu();
        header.set_entry_type(*kind);
        header.set_size(bytes.len() as u64);
        header.set_mode(0o755);
        header.set_cksum();
        builder
            .append_data(&mut header, name, *bytes)
            .expect("append fixture entry");
    }
    let mut encoder = builder.into_inner().expect("finish tar");
    encoder.flush().expect("flush gzip");
    encoder.finish().expect("finish gzip")
}

/// Both single-entry archives and raw AppImages restore identical data; no other structure may enter the SDK.
#[test]
fn accepts_one_signed_archive_member_and_valid_raw() {
    let payload = appimage();
    let archive = archive(&[("test.AppImage", &payload, tar::EntryType::Regular)]);
    assert_eq!(prepare(archive, 1024).expect("extract archive"), payload);
    assert_eq!(prepare(payload.clone(), 1024).expect("accept raw"), payload);
}

/// Ambiguous, corrupted, out-of-bounds, or non-executable-format inputs are all rejected before installation.
#[test]
fn rejects_ambiguous_malformed_and_oversized_payloads() {
    let payload = appimage();
    let cases = [
        archive(&[]),
        archive(&[
            ("one.AppImage", &payload, tar::EntryType::Regular),
            ("two.AppImage", &payload, tar::EntryType::Regular),
        ]),
        archive(&[("file.txt", &payload, tar::EntryType::Regular)]),
        archive(&[("dir/test.AppImage", &payload, tar::EntryType::Regular)]),
        archive(&[("test.AppImage", &[], tar::EntryType::Symlink)]),
        archive(&[("test.AppImage", b"not an ELF", tar::EntryType::Regular)]),
        vec![0x1f, 0x8b, 0x08],
        b"not an AppImage".to_vec(),
    ];
    for bytes in cases {
        assert!(prepare(bytes, 1024).is_err());
    }
    let oversized = archive(&[("test.AppImage", &payload, tar::EntryType::Regular)]);
    assert!(prepare(oversized, 64).is_err());
    let mut concatenated = archive(&[("one.AppImage", &payload, tar::EntryType::Regular)]);
    concatenated.extend(archive(&[(
        "two.AppImage",
        &payload,
        tar::EntryType::Regular,
    )]));
    assert!(prepare(concatenated, 1024).is_err());
    let mut fake = payload.clone();
    fake[128..132].fill(0);
    assert!(prepare(fake, 1024).is_err());
    let mut overflowing = payload.clone();
    overflowing[168..176].copy_from_slice(&u64::MAX.to_le_bytes());
    assert!(prepare(overflowing, 1024).is_err());
    assert!(prepare(payload, 64).is_err());
}

/// gzip verification failures must be rejected; trailing corruption must not be ignored just because tar already ended.
#[test]
fn rejects_corrupted_gzip_checksum() {
    let payload = appimage();
    let mut bytes = archive(&[("test.AppImage", &payload, tar::EntryType::Regular)]);
    let index = bytes.len() - 8;
    bytes[index] ^= 1;
    assert!(prepare(bytes, 1024).is_err());
}
