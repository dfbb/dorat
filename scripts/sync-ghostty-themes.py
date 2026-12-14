#!/usr/bin/env python3
"""Pack all Ghostty themes from mbadolato/iTerm2-Color-Schemes into assets/themes/ghostty-themes.bin.zlib.

Usage:
    python3 scripts/sync-ghostty-themes.py <path-to-iterm2-ghostty-dir>

Binary format (inside zlib stream):
    - Magic: b"DRTH" (4 bytes)
    - Version: u8 = 1
    - Count: u32_le
    - Records (sorted ascending by UTF-8 name):
        - name_len: u16_le
        - name: UTF-8 bytes
        - flags: u8 (bit0=cursor_color, bit1=cursor_text, bit2=selection_bg, bit3=selection_fg)
        - palette: 16 * 3 bytes (ANSI 0..15 RGB, pre-filled with Ghostty defaults if omitted)
        - background: 3 bytes RGB
        - foreground: 3 bytes RGB
        - optional 3-byte RGBs in flag bit order (cursor_color, cursor_text, selection_bg, selection_fg)
"""

from __future__ import annotations

import os
import struct
import sys
import zlib
from pathlib import Path

# Ghostty default ANSI 0..15 fallback (matches dorat-core/src/theme.rs::ghostty_default_palette_256)
DEFAULT_ANSI_16: list[tuple[int, int, int]] = [
    (0x1D, 0x1F, 0x21),
    (0xCC, 0x66, 0x66),
    (0xB5, 0xBD, 0x68),
    (0xF0, 0xC6, 0x74),
    (0x81, 0xA2, 0xBE),
    (0xB2, 0x94, 0xBB),
    (0x8A, 0xBE, 0xB7),
    (0xC5, 0xC8, 0xC6),
    (0x66, 0x66, 0x66),
    (0xD5, 0x4E, 0x53),
    (0xB9, 0xCA, 0x4A),
    (0xE7, 0xC5, 0x47),
    (0x7A, 0xA6, 0xDA),
    (0xC3, 0x97, 0xD8),
    (0x70, 0xC0, 0xB1),
    (0xEA, 0xEA, 0xEA),
]

# Legacy dorat curated aliases absent under the exact short name in upstream iTerm2-Color-Schemes.
PRESERVED_LEGACY_THEMES: dict[str, str] = {
    "Solarized Dark": """\
palette = 0=#073642
palette = 1=#dc322f
palette = 2=#859900
palette = 3=#b58900
palette = 4=#268bd2
palette = 5=#d33682
palette = 6=#2aa198
palette = 7=#eee8d5
palette = 8=#335e69
palette = 9=#cb4b16
palette = 10=#586e75
palette = 11=#657b83
palette = 12=#839496
palette = 13=#6c71c4
palette = 14=#93a1a1
palette = 15=#fdf6e3
background = #002b36
foreground = #839496
cursor-color = #839496
cursor-text = #073642
selection-background = #073642
selection-foreground = #93a1a1
""",
    "Solarized Light": """\
palette = 0=#073642
palette = 1=#dc322f
palette = 2=#859900
palette = 3=#b58900
palette = 4=#268bd2
palette = 5=#d33682
palette = 6=#2aa198
palette = 7=#bbb5a2
palette = 8=#002b36
palette = 9=#cb4b16
palette = 10=#586e75
palette = 11=#657b83
palette = 12=#839496
palette = 13=#6c71c4
palette = 14=#93a1a1
palette = 15=#fdf6e3
background = #fdf6e3
foreground = #657b83
cursor-color = #657b83
cursor-text = #eee8d5
selection-background = #eee8d5
selection-foreground = #586e75
""",
}


def parse_hex(val: str) -> tuple[int, int, int]:
    s = val.strip().strip('"').strip("'").lstrip("#")
    if len(s) != 6:
        raise ValueError(f"unsupported color format: {val!r}")
    return (int(s[0:2], 16), int(s[2:4], 16), int(s[4:6], 16))


def parse_ghostty_text(name: str, text: str) -> dict:
    palette = list(DEFAULT_ANSI_16)
    bg: tuple[int, int, int] = (0x1E, 0x1E, 0x2E)
    fg: tuple[int, int, int] = (0xCD, 0xD6, 0xF4)
    cursor_color = None
    cursor_text = None
    selection_bg = None
    selection_fg = None

    for raw_line in text.splitlines():
        line = raw_line.strip()
        if not line or line.startswith("#"):
            continue
        key, sep, val = line.partition("=")
        if not sep:
            raise ValueError(f"{name}: invalid line {raw_line!r}")
        key = key.strip()
        val = val.strip()
        if key == "palette":
            idx_s, psep, col_s = val.partition("=")
            if not psep:
                raise ValueError(f"{name}: invalid palette entry {val!r}")
            idx = int(idx_s.strip())
            if not (0 <= idx <= 15):
                raise ValueError(f"{name}: palette index out of 0..15: {idx}")
            palette[idx] = parse_hex(col_s)
        elif key == "background":
            bg = parse_hex(val)
        elif key == "foreground":
            fg = parse_hex(val)
        elif key == "cursor-color":
            cursor_color = parse_hex(val)
        elif key == "cursor-text":
            cursor_text = parse_hex(val)
        elif key == "selection-background":
            selection_bg = parse_hex(val)
        elif key == "selection-foreground":
            selection_fg = parse_hex(val)
        else:
            raise ValueError(f"{name}: unexpected key {key!r}")

    return {
        "name": name,
        "palette": palette,
        "background": bg,
        "foreground": fg,
        "cursor_color": cursor_color,
        "cursor_text": cursor_text,
        "selection_bg": selection_bg,
        "selection_fg": selection_fg,
    }


def main() -> int:
    if len(sys.argv) != 2:
        print("usage: sync-ghostty-themes.py <ghostty-themes-dir>", file=sys.stderr)
        return 2

    src_dir = Path(sys.argv[1])
    if not src_dir.is_dir():
        print(f"source directory not found: {src_dir}", file=sys.stderr)
        return 2

    themes: dict[str, dict] = {}
    for entry in sorted(src_dir.iterdir(), key=lambda p: p.name):
        if not entry.is_file() or entry.name.startswith("."):
            continue
        text = entry.read_text(encoding="utf-8")
        themes[entry.name] = parse_ghostty_text(entry.name, text)

    for legacy_name, legacy_src in PRESERVED_LEGACY_THEMES.items():
        if legacy_name not in themes:
            themes[legacy_name] = parse_ghostty_text(legacy_name, legacy_src)

    ordered = [themes[k] for k in sorted(themes.keys())]
    buf = bytearray()
    buf.extend(b"DRTH")
    buf.append(1)
    buf.extend(struct.pack("<I", len(ordered)))

    for th in ordered:
        name_bytes = th["name"].encode("utf-8")
        flags = 0
        if th["cursor_color"] is not None:
            flags |= 1 << 0
        if th["cursor_text"] is not None:
            flags |= 1 << 1
        if th["selection_bg"] is not None:
            flags |= 1 << 2
        if th["selection_fg"] is not None:
            flags |= 1 << 3
        buf.extend(struct.pack("<H", len(name_bytes)))
        buf.extend(name_bytes)
        buf.append(flags)
        for r, g, b in th["palette"]:
            buf.extend((r, g, b))
        buf.extend(th["background"])
        buf.extend(th["foreground"])
        for opt_key in ("cursor_color", "cursor_text", "selection_bg", "selection_fg"):
            if th[opt_key] is not None:
                buf.extend(th[opt_key])

    compressed = zlib.compress(bytes(buf), level=9)
    repo_root = Path(__file__).resolve().parent.parent
    out_path = repo_root / "assets" / "themes" / "ghostty-themes.bin.zlib"
    out_path.parent.mkdir(parents=True, exist_ok=True)
    out_path.write_bytes(compressed)

    dark_count = sum(
        1
        for th in ordered
        if th["background"][0] * 299 + th["background"][1] * 587 + th["background"][2] * 114 < 128_000
    )
    light_count = len(ordered) - dark_count
    print(
        f"Wrote {out_path}: {len(ordered)} themes "
        f"(dark={dark_count}, light={light_count}), "
        f"raw={len(buf)} bytes, zlib={len(compressed)} bytes"
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
