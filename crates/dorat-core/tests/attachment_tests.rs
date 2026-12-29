use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use dorat_core::attachment::{
    ATTACHMENT_DIR_MAX_BYTES, ATTACHMENT_TTL_SECS, AttachmentError, AttachmentStore,
    DEFAULT_MAX_ATTACHMENT_BYTES, ImageFormat, MAX_ATTACHMENT_BYTES, MAX_IMAGE_DIMENSION,
    ShellFlavor, ShellOs, decode_dib_to_rgba, detect_image_format, encode_bgra_to_png,
    encode_rgba_to_png, escape_path_for_cmd, escape_path_for_fish, escape_path_for_flavor,
    escape_path_for_posix_shell, escape_path_for_powershell, escape_path_for_windows_shell,
    escape_shell_path, format_utc_timestamp, is_supported_image_extension, join_escaped_paths,
    join_escaped_paths_for_flavor,
};
use flate2::Crc;
use flate2::read::ZlibDecoder;

struct TempDirGuard {
    path: PathBuf,
}

impl TempDirGuard {
    fn new(label: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(1);
        let id = SEQ.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        let path = std::env::temp_dir().join(format!("dorat-attachment-test-{label}-{pid}-{id}"));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("create temp dir");
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn minimal_valid_png() -> Vec<u8> {
    encode_rgba_to_png(1, 1, &[255, 0, 0, 255]).expect("encode 1x1 png")
}

#[test]
fn test_posix_shell_path_escaping() {
    assert_eq!(escape_shell_path("/tmp/a.png", ShellOs::Posix), "/tmp/a.png");
    assert_eq!(
        escape_shell_path("/Users/me/My File.png", ShellOs::Posix),
        "'/Users/me/My File.png'"
    );
    assert_eq!(
        escape_shell_path("/tmp/it's $HOME.png", ShellOs::Posix),
        "'/tmp/it'\\''s $HOME.png'"
    );
    assert_eq!(escape_shell_path("", ShellOs::Posix), "''");
    assert_eq!(escape_path_for_posix_shell("\0"), "''");

    let evil = escape_shell_path("/tmp/evil\nrm -rf /\r\x1b[201~", ShellOs::Posix);
    assert!(evil.starts_with("$'"), "expected ANSI-C quoting, got {evil}");
    assert!(evil.contains("\\n"), "expected escaped newline: {evil}");
    assert!(evil.contains("\\r"), "expected escaped CR: {evil}");
    assert!(evil.contains("\\e"), "expected escaped ESC: {evil}");
    assert!(
        !evil.bytes().any(|b| b < 0x20 || b == 0x7f),
        "must emit zero raw control bytes: {evil:?}"
    );

    // NUL bytes stripped cleanly
    assert_eq!(
        escape_path_for_posix_shell("/tmp/a\0b.png"),
        "/tmp/ab.png"
    );

    assert_eq!(
        join_escaped_paths(
            &["/a/b.png".to_string(), "/a/c d.png".to_string()],
            ShellOs::Posix
        ),
        "/a/b.png '/a/c d.png'"
    );
}

#[test]
fn test_windows_shell_path_escaping() {
    assert_eq!(
        escape_shell_path(r"C:\Users\alice\a.png", ShellOs::Windows),
        r"C:\Users\alice\a.png"
    );
    assert_eq!(
        escape_shell_path(r"C:\Program Files\my img.png", ShellOs::Windows),
        r"'C:\Program Files\my img.png'"
    );
    assert_eq!(
        escape_shell_path(r"C:\Users\O'Brien\a.png", ShellOs::Windows),
        r"'C:\Users\O''Brien\a.png'"
    );
    assert_eq!(
        escape_shell_path(r"C:\Users\$env\a.png", ShellOs::Windows),
        r"'C:\Users\$env\a.png'"
    );
    assert_eq!(
        escape_shell_path(r"C:\Users\O'Brien\$x\a.png", ShellOs::Windows),
        r"'C:\Users\O''Brien\$x\a.png'"
    );
    assert_eq!(
        escape_path_for_windows_shell("C:\\Users\\`backtick\\a.png"),
        "'C:\\Users\\`backtick\\a.png'"
    );
    assert_eq!(escape_path_for_windows_shell(""), "''");

    // Control characters stripped
    let ctrl = escape_path_for_windows_shell("C:\\Users\\a\r\n\0\x1bb.png");
    assert_eq!(ctrl, r"C:\Users\ab.png");

    // Trailing backslash inside PowerShell single-quoted path is strictly literal
    let trailing = escape_path_for_windows_shell(r"C:\Program Files\My Folder\");
    assert_eq!(trailing, r"'C:\Program Files\My Folder\'");
    assert!(!trailing.ends_with("\\\""));

    assert_eq!(ShellOs::from_server_os(Some("windows")), ShellOs::Windows);
    assert_eq!(ShellOs::from_server_os(Some("Windows")), ShellOs::Windows);
    assert_eq!(ShellOs::from_server_os(Some("macos")), ShellOs::Posix);
    assert_eq!(ShellOs::from_server_os(Some("linux")), ShellOs::Posix);
    assert_eq!(ShellOs::from_server_os(None), ShellOs::current());
}

#[test]
fn test_p2_6_and_p2_7_shell_flavor_powershell_cmd_and_fish_escaping() {
    // 1. ShellFlavor detection & priority resolution
    assert_eq!(ShellFlavor::detect_explicit("/opt/homebrew/bin/fish"), Some(ShellFlavor::Fish));
    assert_eq!(ShellFlavor::detect_explicit("-fish"), Some(ShellFlavor::Fish));
    assert_eq!(ShellFlavor::detect_explicit(r"C:\Windows\System32\cmd.exe /K"), Some(ShellFlavor::Cmd));
    assert_eq!(ShellFlavor::detect_explicit("cmd"), Some(ShellFlavor::Cmd));
    assert_eq!(
        ShellFlavor::detect_explicit(r#""C:\Program Files\PowerShell\7\pwsh.exe" -NoLogo"#),
        Some(ShellFlavor::PowerShell)
    );
    assert_eq!(ShellFlavor::detect_explicit("powershell.exe"), Some(ShellFlavor::PowerShell));
    assert_eq!(ShellFlavor::detect_explicit("/bin/zsh"), Some(ShellFlavor::Posix));
    assert_eq!(ShellFlavor::detect_explicit("claude"), None);
    // Foreground non-shell falls back to tab_shell; nested shell overrides tab_shell.
    assert_eq!(
        ShellFlavor::resolve_for_tab(Some("claude"), Some("/usr/bin/fish"), Some("/bin/zsh"), ShellOs::Posix),
        ShellFlavor::Fish
    );
    assert_eq!(
        ShellFlavor::resolve_for_tab(Some("cmd.exe"), Some("pwsh.exe"), None, ShellOs::Windows),
        ShellFlavor::Cmd
    );
    assert_eq!(
        ShellFlavor::resolve_for_tab(Some("fish"), Some("/bin/zsh"), None, ShellOs::Posix),
        ShellFlavor::Fish
    );

    // 2. P2-6 PowerShell: doubles ASCII ' AND all Unicode smart single quotes U+2018..=U+201B,
    //    and keeps U+201C..=U+201E / $ / backticks / & / %VAR% literal inside '...'.
    assert_eq!(
        escape_path_for_powershell("C:\\a\u{2018}; calc #.png"),
        "'C:\\a\u{2018}\u{2018}; calc #.png'"
    );
    assert_eq!(
        escape_path_for_powershell("C:\\a\u{2019}; calc #.png"),
        "'C:\\a\u{2019}\u{2019}; calc #.png'"
    );
    assert_eq!(
        escape_path_for_powershell("C:\\a\u{201A}\u{201B}.png"),
        "'C:\\a\u{201A}\u{201A}\u{201B}\u{201B}.png'"
    );
    assert_eq!(
        escape_path_for_powershell("C:\\a\u{201C}; calc\u{201D}.png"),
        "'C:\\a\u{201C}; calc\u{201D}.png'"
    );
    assert_eq!(
        escape_path_for_powershell(r"C:\tmp\a$&calc&%PATH%.png"),
        r"'C:\tmp\a$&calc&%PATH%.png'"
    );

    // 3. P2-6 cmd.exe: safely double-quotes & / $ / spaces / trailing \, rejects % / ! / " / controls.
    assert_eq!(
        escape_path_for_cmd(r"C:\tmp\a.png").unwrap(),
        r"C:\tmp\a.png"
    );
    assert_eq!(
        escape_path_for_cmd(r"C:\tmp\a$&calc&.png").unwrap(),
        r#""C:\tmp\a$&calc&.png""#
    );
    assert_eq!(
        escape_path_for_cmd(r"C:\Program Files\My Folder\").unwrap(),
        r#""C:\Program Files\My Folder""#
    );
    assert!(matches!(
        escape_path_for_cmd(r"C:\tmp\a%PATH%.png"),
        Err(AttachmentError::UnsafeShellPath { .. })
    ));
    assert!(matches!(
        escape_path_for_cmd(r"C:\tmp\a!VAR!.png"),
        Err(AttachmentError::UnsafeShellPath { .. })
    ));
    assert!(matches!(
        escape_path_for_cmd("C:\\tmp\\a\" & calc.png"),
        Err(AttachmentError::UnsafeShellPath { .. })
    ));
    assert!(matches!(
        escape_path_for_cmd("C:\\tmp\\a\ncalc.png"),
        Err(AttachmentError::UnsafeShellPath { .. })
    ));
    assert!(join_escaped_paths_for_flavor(
        &[r"C:\ok.png".to_string(), r"C:\bad%PATH%.png".to_string()],
        ShellFlavor::Cmd
    )
    .is_err());

    // 4. P2-7 fish: escapes both \ and ' inside single quotes, never emits $'...', uses \xHH for controls.
    assert_eq!(escape_path_for_fish("/tmp/a.png"), "/tmp/a.png");
    assert_eq!(
        escape_path_for_fish(r"/tmp/a\'; id #"),
        r"'/tmp/a\\\'; id #'"
    );
    let fish_ctrl = escape_path_for_fish("/tmp/a\nb\\c'd\r\x1b");
    assert!(!fish_ctrl.contains("$'"), "fish does not support ANSI-C $'...': {fish_ctrl}");
    assert_eq!(fish_ctrl, r"'/tmp/a'\x0a'b\\c\'d'\x0d\x1b");
    assert!(!fish_ctrl.bytes().any(|b| b < 0x20 || b == 0x7f));
    assert_eq!(
        escape_path_for_flavor(r"/tmp/a\'; id #", ShellFlavor::Fish).unwrap(),
        r"'/tmp/a\\\'; id #'"
    );

    // 5. Real shell execution round-trip verification (sh/bash/zsh + fish if installed on host).
    #[cfg(unix)]
    {
        use std::process::Command;

        let posix_samples = [
            "/tmp/simple.png",
            "/tmp/with spaces/my file.png",
            "/tmp/it's $HOME $(echo pwned) `echo pwned` & ; |.png",
            r"/tmp/a\'; echo pwned #",
            "/tmp/a\"b\\c\nd\te.png",
        ];
        for shell in ["/bin/sh", "bash", "zsh"] {
            if Command::new(shell).arg("-c").arg("true").output().is_err() {
                continue;
            }
            for raw in posix_samples {
                if shell == "/bin/sh" && raw.bytes().any(|b| b < 0x20 || b == 0x7f) {
                    continue;
                }
                let escaped = escape_path_for_posix_shell(raw);
                let out = Command::new(shell)
                    .arg("-c")
                    .arg(format!("printf '%s' {escaped}"))
                    .output()
                    .expect("run shell");
                assert!(out.status.success(), "{shell} failed on {escaped}");
                assert_eq!(
                    String::from_utf8_lossy(&out.stdout),
                    raw,
                    "{shell} round-trip mismatch for {raw:?} (escaped={escaped})"
                );
            }
        }
        if Command::new("fish").arg("-c").arg("true").output().is_ok() {
            for raw in posix_samples {
                let escaped = escape_path_for_fish(raw);
                let out = Command::new("fish")
                    .arg("-c")
                    .arg(format!("printf '%s' {escaped}"))
                    .output()
                    .expect("run fish");
                assert!(out.status.success(), "fish failed on {escaped}");
                assert_eq!(
                    String::from_utf8_lossy(&out.stdout),
                    raw,
                    "fish round-trip mismatch for {raw:?} (escaped={escaped})"
                );
            }
        }
    }
}

#[test]
fn test_detect_image_format_and_extensions() {
    let png = minimal_valid_png();
    assert_eq!(detect_image_format(&png), Some(ImageFormat::Png));
    assert_eq!(ImageFormat::Png.extension(), "png");
    assert_eq!(ImageFormat::Png.mime_type(), "image/png");

    assert_eq!(
        detect_image_format(&[0xFF, 0xD8, 0xFF, 0xE0, 0x00]),
        Some(ImageFormat::Jpeg)
    );
    assert_eq!(ImageFormat::Jpeg.extension(), "jpg");

    assert_eq!(
        detect_image_format(b"RIFF\x24\x00\x00\x00WEBPVP8 "),
        Some(ImageFormat::Webp)
    );
    assert_eq!(ImageFormat::Webp.extension(), "webp");

    assert_eq!(detect_image_format(b"GIF87a\x01\x00"), Some(ImageFormat::Gif));
    assert_eq!(detect_image_format(b"GIF89a\x01\x00"), Some(ImageFormat::Gif));
    assert_eq!(ImageFormat::Gif.extension(), "gif");

    // Rejected formats
    assert_eq!(detect_image_format(b""), None);
    assert_eq!(detect_image_format(b"<svg xmlns='http://www.w3.org/2000/svg'></svg>"), None);
    assert_eq!(detect_image_format(b"<html><body>hi</body></html>"), None);
    assert_eq!(detect_image_format(b"BM\x36\x00\x00\x00"), None);
    assert_eq!(detect_image_format(b"II*\x00\x08\x00\x00\x00"), None);
    assert_eq!(detect_image_format(b"RIFF\x00\x00\x00\x00WEB"), None); // truncated < 12B
    assert_eq!(detect_image_format(b"RIFF\x00\x00\x00\x00WAVE"), None);
    assert_eq!(detect_image_format(b"#!/bin/sh\nrm -rf /"), None);

    assert!(is_supported_image_extension(Path::new("shot.PNG")));
    assert!(is_supported_image_extension(Path::new("photo.jpeg")));
    assert!(is_supported_image_extension(Path::new("photo.jpg")));
    assert!(is_supported_image_extension(Path::new("anim.webp")));
    assert!(is_supported_image_extension(Path::new("anim.GIF")));
    assert!(!is_supported_image_extension(Path::new("vector.svg")));
    assert!(!is_supported_image_extension(Path::new("doc.pdf")));
    assert!(!is_supported_image_extension(Path::new("noext")));
}

#[test]
fn test_encode_rgba_and_bgra_to_png_chunk_and_zlib_roundtrip() {
    let rgba: Vec<u8> = vec![
        // Row 0: red, green
        255, 0, 0, 255, 0, 255, 0, 200,
        // Row 1: blue, white transparent
        0, 0, 255, 128, 255, 255, 255, 0,
    ];
    let png = encode_rgba_to_png(2, 2, &rgba).expect("encode 2x2 rgba");
    assert_eq!(
        &png[0..8],
        &[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]
    );

    // Parse and verify every PNG chunk + CRC32
    let mut off = 8usize;
    let mut idat_bytes = Vec::new();
    let mut saw_ihdr = false;
    let mut saw_iend = false;
    while off < png.len() {
        let len = u32::from_be_bytes([png[off], png[off + 1], png[off + 2], png[off + 3]]) as usize;
        let chunk_type = &png[off + 4..off + 8];
        let chunk_data = &png[off + 8..off + 8 + len];
        let stored_crc = u32::from_be_bytes([
            png[off + 8 + len],
            png[off + 9 + len],
            png[off + 10 + len],
            png[off + 11 + len],
        ]);
        let mut crc = Crc::new();
        crc.update(chunk_type);
        crc.update(chunk_data);
        assert_eq!(crc.sum(), stored_crc, "chunk CRC mismatch for {chunk_type:?}");

        match chunk_type {
            b"IHDR" => {
                saw_ihdr = true;
                assert_eq!(len, 13);
                assert_eq!(u32::from_be_bytes(chunk_data[0..4].try_into().unwrap()), 2);
                assert_eq!(u32::from_be_bytes(chunk_data[4..8].try_into().unwrap()), 2);
                assert_eq!(chunk_data[8], 8); // bit depth
                assert_eq!(chunk_data[9], 6); // RGBA
            }
            b"IDAT" => idat_bytes.extend_from_slice(chunk_data),
            b"IEND" => {
                saw_iend = true;
                assert_eq!(len, 0);
            }
            _ => {}
        }
        off += 12 + len;
    }
    assert!(saw_ihdr && saw_iend);
    assert_eq!(off, png.len());

    let mut decompressed = Vec::new();
    ZlibDecoder::new(idat_bytes.as_slice())
        .read_to_end(&mut decompressed)
        .expect("zlib decompress IDAT");
    let expected_scanlines = vec![
        0, 255, 0, 0, 255, 0, 255, 0, 200, // row 0 with filter=0
        0, 0, 0, 255, 128, 255, 255, 255, 0, // row 1 with filter=0
    ];
    assert_eq!(decompressed, expected_scanlines);

    // BGRA helper produces identical PNG for equivalent pixels
    let bgra: Vec<u8> = vec![
        0, 0, 255, 255, 0, 255, 0, 200, // row 0
        255, 0, 0, 128, 255, 255, 255, 0, // row 1
    ];
    let png_from_bgra = encode_bgra_to_png(2, 2, &bgra).expect("encode 2x2 bgra");
    assert_eq!(png_from_bgra, png);

    // Reject invalid inputs
    assert!(matches!(
        encode_rgba_to_png(0, 2, &[]),
        Err(AttachmentError::InvalidImageDimensions { .. })
    ));
    assert!(matches!(
        encode_rgba_to_png(MAX_IMAGE_DIMENSION + 1, 1, &[]),
        Err(AttachmentError::InvalidImageDimensions { .. })
    ));
    assert!(matches!(
        encode_rgba_to_png(2, 2, &[0u8; 8]),
        Err(AttachmentError::InvalidPixelBuffer {
            expected: 16,
            actual: 8
        })
    ));
}

fn build_dib_header(
    bi_size: u32,
    width: i32,
    height: i32,
    bpp: u16,
    compression: u32,
) -> Vec<u8> {
    let mut hdr = vec![0u8; bi_size as usize];
    hdr[0..4].copy_from_slice(&bi_size.to_le_bytes());
    hdr[4..8].copy_from_slice(&width.to_le_bytes());
    hdr[8..12].copy_from_slice(&height.to_le_bytes());
    hdr[12..14].copy_from_slice(&1u16.to_le_bytes()); // planes = 1
    hdr[14..16].copy_from_slice(&bpp.to_le_bytes());
    hdr[16..20].copy_from_slice(&compression.to_le_bytes());
    hdr
}

#[test]
fn test_decode_dib_24bpp_bottom_up_odd_width_padding() {
    // 3x2 24bpp bottom-up: row raw = 9B, 4-byte padded stride = 12B (3 padding bytes)
    let mut dib = build_dib_header(40, 3, 2, 24, 0);
    // Bottom row (dst_y = 1): pixels (10,20,30), (40,50,60), (70,80,90) stored as BGR
    dib.extend_from_slice(&[30, 20, 10, 60, 50, 40, 90, 80, 70, 0xAA, 0xBB, 0xCC]);
    // Top row (dst_y = 0): pixels (1,2,3), (4,5,6), (7,8,9) stored as BGR
    dib.extend_from_slice(&[3, 2, 1, 6, 5, 4, 9, 8, 7, 0xDD, 0xEE, 0xFF]);

    let (w, h, rgba) = decode_dib_to_rgba(&dib).expect("decode 24bpp bottom-up");
    assert_eq!((w, h), (3, 2));
    assert_eq!(
        rgba,
        vec![
            1, 2, 3, 255, 4, 5, 6, 255, 7, 8, 9, 255, // top row
            10, 20, 30, 255, 40, 50, 60, 255, 70, 80, 90, 255, // bottom row
        ]
    );
}

#[test]
fn test_decode_dib_32bpp_top_down_zero_alpha_and_real_alpha() {
    // All-zero alpha 32bpp top-down (GDI BGRX screenshot) -> opaque 255
    let mut dib_zero_a = build_dib_header(40, 2, -1, 32, 0);
    dib_zero_a.extend_from_slice(&[
        10, 20, 30, 0, // BGRX
        40, 50, 60, 0,
    ]);
    let (w, h, rgba) = decode_dib_to_rgba(&dib_zero_a).expect("decode 32bpp zero alpha");
    assert_eq!((w, h), (2, 1));
    assert_eq!(rgba, vec![30, 20, 10, 255, 60, 50, 40, 255]);

    // Real alpha (pixel 0 has a=128, pixel 1 has a=0) -> alpha preserved intact
    let mut dib_real_a = build_dib_header(40, 2, -1, 32, 0);
    dib_real_a.extend_from_slice(&[
        10, 20, 30, 128, // BGRA
        40, 50, 60, 0,
    ]);
    let (_, _, rgba_real) = decode_dib_to_rgba(&dib_real_a).expect("decode 32bpp real alpha");
    assert_eq!(rgba_real, vec![30, 20, 10, 128, 60, 50, 40, 0]);
}

#[test]
fn test_decode_dib_bitfields_40b_and_v5_124b() {
    // BITMAPINFOHEADER (40B) + BI_BITFIELDS (3) + 12B masks (RGBA masks)
    let mut dib40 = build_dib_header(40, 1, -1, 32, 3);
    dib40.extend_from_slice(&0x0000_00FFu32.to_le_bytes()); // R mask
    dib40.extend_from_slice(&0x0000_FF00u32.to_le_bytes()); // G mask
    dib40.extend_from_slice(&0x00FF_0000u32.to_le_bytes()); // B mask
    // Pixel: R=0x11, G=0x22, B=0x33
    dib40.extend_from_slice(&0x0033_2211u32.to_le_bytes());
    let (w, h, rgba) = decode_dib_to_rgba(&dib40).expect("decode 40B BI_BITFIELDS");
    assert_eq!((w, h), (1, 1));
    assert_eq!(rgba, vec![0x11, 0x22, 0x33, 255]);

    // BITMAPV5HEADER (124B) + BI_BITFIELDS (3) with inline masks at 40..56
    let mut dib124 = build_dib_header(124, 1, -1, 32, 3);
    dib124[40..44].copy_from_slice(&0x00FF_0000u32.to_le_bytes()); // R
    dib124[44..48].copy_from_slice(&0x0000_FF00u32.to_le_bytes()); // G
    dib124[48..52].copy_from_slice(&0x0000_00FFu32.to_le_bytes()); // B
    dib124[52..56].copy_from_slice(&0xFF00_0000u32.to_le_bytes()); // A
    // Pixel: A=0x80, R=0xAA, G=0xBB, B=0xCC
    dib124.extend_from_slice(&0x80AA_BBCCu32.to_le_bytes());
    let (w, h, rgba_v5) = decode_dib_to_rgba(&dib124).expect("decode 124B BITMAPV5HEADER");
    assert_eq!((w, h), (1, 1));
    assert_eq!(rgba_v5, vec![0xAA, 0xBB, 0xCC, 0x80]);

    // Reject invalid DIBs
    assert!(decode_dib_to_rgba(&[0u8; 20]).is_err()); // truncated
    assert!(decode_dib_to_rgba(&build_dib_header(40, 0, 1, 32, 0)).is_err()); // width <= 0
    assert!(decode_dib_to_rgba(&build_dib_header(40, -1, 1, 32, 0)).is_err()); // width < 0
    let mut bad_planes = build_dib_header(40, 1, 1, 32, 0);
    bad_planes[12..14].copy_from_slice(&2u16.to_le_bytes());
    bad_planes.extend_from_slice(&[0u8; 4]);
    assert!(decode_dib_to_rgba(&bad_planes).is_err());
    let mut bad_bpp = build_dib_header(40, 1, 1, 16, 0);
    bad_bpp.extend_from_slice(&[0u8; 4]);
    assert!(decode_dib_to_rgba(&bad_bpp).is_err());
    let huge = build_dib_header(40, (MAX_IMAGE_DIMENSION + 1) as i32, 1, 32, 0);
    assert!(decode_dib_to_rgba(&huge).is_err());
}

#[test]
fn test_format_utc_timestamp_exact() {
    assert_eq!(format_utc_timestamp(0), "19700101-000000");
    assert_eq!(format_utc_timestamp(1_766_121_612), "20251219-052012");
}

#[test]
fn test_attachment_store_save_permissions_rejection_pruning_and_cleanup() {
    assert_eq!(DEFAULT_MAX_ATTACHMENT_BYTES, MAX_ATTACHMENT_BYTES);

    let tmp = TempDirGuard::new("store");
    let paste_dir = tmp.path().join("paste");
    let store = AttachmentStore::new(paste_dir.clone()).expect("init AttachmentStore");
    assert_eq!(store.dir(), paste_dir.as_path());

    // Place an unrelated file that must NEVER be pruned or cleaned up
    let keep_path = paste_dir.join("keep.txt");
    fs::write(&keep_path, b"do not touch").expect("write keep.txt");

    let png = minimal_valid_png();
    let fixed_now = UNIX_EPOCH + Duration::from_secs(1_766_121_612);
    let saved = store
        .save_validated_image_at(&png, fixed_now)
        .expect("save valid png");
    assert_eq!(saved.format, ImageFormat::Png);
    assert_eq!(saved.len, png.len());
    let fname = saved.path.file_name().unwrap().to_str().unwrap();
    assert!(
        fname.starts_with("paste-20251219-052012-") && fname.ends_with(".png"),
        "unexpected filename: {fname}"
    );
    assert_eq!(fs::read(&saved.path).unwrap(), png);

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let dir_mode = fs::metadata(&paste_dir).unwrap().permissions().mode() & 0o777;
        assert_eq!(dir_mode, 0o700);
        let file_mode = fs::metadata(&saved.path).unwrap().permissions().mode() & 0o777;
        assert_eq!(file_mode, 0o600);
    }

    // Reject oversized & non-image payloads without leaving .tmp-* files behind
    let oversized = vec![0x89u8; MAX_ATTACHMENT_BYTES + 1];
    assert!(matches!(
        store.save_validated_image_at(&oversized, fixed_now),
        Err(AttachmentError::TooLarge { .. })
    ));
    assert!(matches!(
        store.save_validated_image_at(b"<svg></svg>", fixed_now),
        Err(AttachmentError::UnsupportedFormat)
    ));
    assert!(matches!(
        store.save_validated_image_at(b"", fixed_now),
        Err(AttachmentError::Empty)
    ));
    for entry in fs::read_dir(&paste_dir).unwrap() {
        let name = entry.unwrap().file_name();
        assert!(
            !name.to_string_lossy().starts_with(".tmp-"),
            "stray temp file left behind: {name:?}"
        );
    }

    // TTL pruning: advance clock past 24h from actual file mtime -> deletes `paste-*`, preserves `keep.txt`
    let saved_mtime = fs::metadata(&saved.path).unwrap().modified().unwrap();
    let after_ttl = saved_mtime + Duration::from_secs(ATTACHMENT_TTL_SECS + 60);
    let pruned = store.prune_stale_at(after_ttl, 0).expect("prune stale TTL");
    assert_eq!(pruned, 1);
    assert!(!saved.path.exists());
    assert!(keep_path.exists());

    // Budget pruning: create two `paste-*` files, trigger budget eviction with incoming_bytes
    let older = paste_dir.join("paste-20251219-000001-a.png");
    let newer = paste_dir.join("paste-20251219-000002-b.png");
    fs::write(&older, vec![1u8; 4096]).unwrap();
    std::thread::sleep(Duration::from_millis(20));
    fs::write(&newer, vec![2u8; 4096]).unwrap();
    let now_for_budget = SystemTime::now();
    // incoming_bytes = budget - 4096 -> total(8192) + incoming > budget, evicts 1 oldest (`older`)
    let evicted = store
        .prune_stale_at(now_for_budget, ATTACHMENT_DIR_MAX_BYTES - 4096)
        .expect("prune budget");
    assert_eq!(evicted, 1);
    assert!(!older.exists(), "oldest paste-* file should be evicted");
    assert!(newer.exists(), "newer paste-* file should remain");
    assert!(keep_path.exists(), "unrelated file must never be evicted");

    // cleanup_tracked removes only files saved by this store instance
    let tracked = store
        .save_validated_image(&png)
        .expect("save tracked png");
    assert!(tracked.path.exists());
    store.cleanup_tracked();
    assert!(!tracked.path.exists(), "tracked file should be deleted");
    assert!(newer.exists(), "untracked paste file should remain");
    assert!(keep_path.exists(), "keep.txt should remain");
}

#[cfg(unix)]
#[test]
fn test_attachment_store_rejects_symlink_dir() {
    use std::os::unix::fs::symlink;

    let tmp = TempDirGuard::new("symlink");
    let real_target = tmp.path().join("real");
    fs::create_dir_all(&real_target).unwrap();
    let link_path = tmp.path().join("link-paste");
    symlink(&real_target, &link_path).unwrap();

    let err = AttachmentStore::new(link_path).expect_err("must reject symlink directory");
    assert_eq!(err.kind(), std::io::ErrorKind::PermissionDenied);
}

#[test]
fn test_paste_escaped_backslash_control_quoting_files_and_dnd_unchanged() {
    use dorat_core::attachment::{escape_for_paste_escaped, join_paste_escaped_paths};
    use std::path::PathBuf;

    // Safe ASCII stays unquoted.
    assert_eq!(escape_for_paste_escaped("/tmp/foo_bar-1.txt"), "/tmp/foo_bar-1.txt");
    assert_eq!(escape_for_paste_escaped(""), "");

    // Ordinary ASCII outside POSIX safe set gets backslash-escaped; non-ASCII stays unchanged.
    assert_eq!(
        escape_for_paste_escaped("/tmp/my file (1)$x'\"!.txt"),
        r#"/tmp/my\ file\ \(1\)\$x\'\"\!.txt"#
    );
    assert_eq!(
        escape_for_paste_escaped("/tmp/中文 目录/a b.md"),
        r#"/tmp/中文\ 目录/a\ b.md"#
    );

    // Control characters (incl. CR/LF) switch that item to $'...' with zero raw \r or \n.
    let multiline = escape_for_paste_escaped("line1\nline2\r\n\t\x1b");
    assert!(multiline.starts_with("$'") && multiline.ends_with('\''));
    assert!(!multiline.contains('\n') && !multiline.contains('\r'));
    assert_eq!(multiline, "$'line1\\nline2\\r\\n\\t\\e'");

    // NUL stripped cleanly.
    assert_eq!(escape_for_paste_escaped("a\0b c"), r#"ab\ c"#);

    // File list escapes each item independently and joins with spaces.
    let joined = join_paste_escaped_paths(&[
        PathBuf::from("/tmp/a b.txt"),
        PathBuf::from("/tmp/c\nd.txt"),
        PathBuf::from("/tmp/plain.rs"),
    ]);
    assert_eq!(joined, "/tmp/a\\ b.txt $'/tmp/c\\nd.txt' /tmp/plain.rs");

    // Existing drag-and-drop single-quote path escaping remains unchanged.
    assert_eq!(
        escape_path_for_posix_shell("/tmp/my file.txt"),
        "'/tmp/my file.txt'"
    );
}
