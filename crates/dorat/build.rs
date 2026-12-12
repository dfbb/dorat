use std::env;
use std::fs;
use std::path::PathBuf;

fn main() {
    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"));
    let ico_path = manifest_dir.join("../../assets/icons/app/dorat.ico");
    println!("cargo:rerun-if-changed={}", ico_path.display());

    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }

    let ico = fs::read(&ico_path)
        .unwrap_or_else(|e| panic!("failed to read {}: {e}", ico_path.display()));
    let res = build_win32_icon_res(&ico);

    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR"));
    let res_path = out_dir.join("dorat_icon.res");
    fs::write(&res_path, res).expect("write dorat_icon.res");

    // MSVC link.exe / lld-link natively consumes 32-bit Win32 .res files directly.
    println!("cargo:rustc-link-arg-bins={}", res_path.display());
}

/// Compiles a standard Windows `.ico` file into a 32-bit Win32 `.res` binary containing
/// `RT_ICON` (type 3, IDs 1..=N) and `RT_GROUP_ICON` (type 14, ID 1).
fn build_win32_icon_res(ico: &[u8]) -> Vec<u8> {
    assert!(ico.len() >= 6, "dorat.ico too short");
    let reserved = u16::from_le_bytes([ico[0], ico[1]]);
    let ico_type = u16::from_le_bytes([ico[2], ico[3]]);
    let count = u16::from_le_bytes([ico[4], ico[5]]);
    assert!(reserved == 0 && ico_type == 1 && count > 0, "invalid dorat.ico header");
    assert!(
        ico.len() >= 6 + usize::from(count) * 16,
        "truncated dorat.ico directory"
    );

    let mut out = Vec::with_capacity(ico.len() + 512);

    // 32-byte Win32 RES file signature header (32-bit format).
    push_res_entry(&mut out, 0, 0, 0, 0, &[]);

    // Build GRPICONDIR (RT_GROUP_ICON payload) and emit each RT_ICON entry.
    let mut group_dir = Vec::with_capacity(6 + usize::from(count) * 14);
    group_dir.extend_from_slice(&0u16.to_le_bytes()); // idReserved
    group_dir.extend_from_slice(&1u16.to_le_bytes()); // idType = 1 (ICON)
    group_dir.extend_from_slice(&count.to_le_bytes()); // idCount

    for idx in 0..count {
        let off = 6 + usize::from(idx) * 16;
        let width = ico[off];
        let height = ico[off + 1];
        let color_count = ico[off + 2];
        let b_reserved = ico[off + 3];
        let planes = u16::from_le_bytes([ico[off + 4], ico[off + 5]]);
        let bit_count = u16::from_le_bytes([ico[off + 6], ico[off + 7]]);
        let bytes_in_res =
            u32::from_le_bytes([ico[off + 8], ico[off + 9], ico[off + 10], ico[off + 11]]);
        let img_offset =
            u32::from_le_bytes([ico[off + 12], ico[off + 13], ico[off + 14], ico[off + 15]]);

        let start = img_offset as usize;
        let end = start
            .checked_add(bytes_in_res as usize)
            .expect("ico entry overflow");
        assert!(end <= ico.len(), "ico image slice out of bounds");
        let img_data = &ico[start..end];

        let icon_id = idx + 1;
        // RT_ICON = 3, MemoryFlags = MOVEABLE(0x10) | PURE(0x20) | DISCARDABLE(0x1000)
        push_res_entry(&mut out, 3, icon_id, 0x1030, 0x0409, img_data);

        // GRPICONDIRENTRY (14 bytes)
        group_dir.push(width);
        group_dir.push(height);
        group_dir.push(color_count);
        group_dir.push(b_reserved);
        group_dir.extend_from_slice(&planes.to_le_bytes());
        group_dir.extend_from_slice(&bit_count.to_le_bytes());
        group_dir.extend_from_slice(&bytes_in_res.to_le_bytes());
        group_dir.extend_from_slice(&icon_id.to_le_bytes());
    }

    // RT_GROUP_ICON = 14, ID = 1 (primary application icon for Explorer & taskbar)
    push_res_entry(&mut out, 14, 1, 0x1030, 0x0409, &group_dir);

    out
}

fn push_res_entry(
    out: &mut Vec<u8>,
    res_type: u16,
    res_name: u16,
    mem_flags: u16,
    lang_id: u16,
    data: &[u8],
) {
    let data_size = u32::try_from(data.len()).expect("res data fits u32");
    let header_size: u32 = 0x20;
    out.extend_from_slice(&data_size.to_le_bytes());
    out.extend_from_slice(&header_size.to_le_bytes());
    out.extend_from_slice(&0xFFFFu16.to_le_bytes());
    out.extend_from_slice(&res_type.to_le_bytes());
    out.extend_from_slice(&0xFFFFu16.to_le_bytes());
    out.extend_from_slice(&res_name.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes()); // DataVersion
    out.extend_from_slice(&mem_flags.to_le_bytes());
    out.extend_from_slice(&lang_id.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes()); // Version
    out.extend_from_slice(&0u32.to_le_bytes()); // Characteristics
    out.extend_from_slice(data);
    while !out.len().is_multiple_of(4) {
        out.push(0);
    }
}
