#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
export PATH="$HOME/.cargo/bin:/opt/homebrew/bin:/usr/local/bin:$PATH"

APP_DIR="${ROOT_DIR}/assets/icons/app"
WS_DIR="${ROOT_DIR}/assets/icons/workspaces"
UI_DIR="${ROOT_DIR}/assets/icons/ui"
STATUS_DIR="${ROOT_DIR}/assets/icons/status"
WEB_DIR="${ROOT_DIR}/web"
DIST_DIR="${ROOT_DIR}/dist"

command -v rsvg-convert >/dev/null 2>&1 || { echo "ERROR: rsvg-convert not found" >&2; exit 1; }
command -v iconutil >/dev/null 2>&1 || { echo "ERROR: iconutil not found (run on macOS)" >&2; exit 1; }
command -v python3 >/dev/null 2>&1 || { echo "ERROR: python3 not found" >&2; exit 1; }

TMP_DIR="$(mktemp -d "${TMPDIR:-/tmp}/dorat-icons.XXXXXX")"
trap 'rm -rf "${TMP_DIR}"' EXIT

mkdir -p "${DIST_DIR}"

echo "[1/7] Validating 65 SVGs and building Web SVG sprite..."
python3 - "${APP_DIR}/dorat.svg" "${WS_DIR}" "${WEB_DIR}/icons-sprite.svg" "${WEB_DIR}/favicon.svg" <<'PY'
import glob
import os
import re
import shutil
import sys
import xml.etree.ElementTree as ET

app_svg, ws_dir, sprite_out, favicon_out = sys.argv[1:5]

EXPECTED_IDS = [
    "terminal", "code", "git-branch", "bug", "wrench", "cpu", "package", "rocket",
    "server", "cloud", "database", "globe", "shield", "key", "docker", "radar",
    "robot", "sparkles", "brain", "chart-bar", "flask", "microscope", "magnet", "satellite",
    "folder", "document", "book", "notebook", "clipboard", "archive", "floppy", "search",
    "palette", "brush", "camera", "video", "music", "layers", "ruler", "wand",
    "chat", "mail", "bell", "users", "megaphone", "calendar", "clock", "inbox",
    "briefcase", "building", "cart", "coin", "mobile", "laptop", "gamepad", "map",
    "home", "star", "heart", "bolt", "flame", "leaf", "coffee", "compass",
]
assert len(EXPECTED_IDS) == 64

def strip_ns(tag):
    return tag.split("}", 1)[-1] if "}" in tag else tag

def check_svg(path, expected_vb, id_prefix):
    with open(path, "r", encoding="utf-8") as f:
        raw = f.read()
    root = ET.fromstring(raw)
    assert strip_ns(root.tag) == "svg", f"{path}: root is not svg"
    vb = root.attrib.get("viewBox")
    assert vb == expected_vb, f"{path}: viewBox={vb!r} != {expected_vb!r}"
    ids = []
    for elem in root.iter():
        t = strip_ns(elem.tag)
        assert t not in ("text", "tspan", "filter", "feDropShadow", "image", "script"), (
            f"{path}: forbidden tag <{t}>"
        )
        for k, v in elem.attrib.items():
            assert "http://" not in v and ("https://" not in v or k.endswith("xmlns")), (
                f"{path}: external URL in {k}={v!r}"
            )
            if k == "id":
                assert v.startswith(id_prefix), f"{path}: id {v!r} does not start with {id_prefix!r}"
                ids.append(v)
    return raw, ids

check_svg(app_svg, "0 0 512 512", "app_")
shutil.copyfile(app_svg, favicon_out)

ET.register_namespace("", "http://www.w3.org/2000/svg")
all_ids = set()
defs_parts = []
symbol_parts = []

for idx, icon_id in enumerate(EXPECTED_IDS):
    fname = f"{idx:02d}-{icon_id}.svg"
    path = os.path.join(ws_dir, fname)
    assert os.path.isfile(path), f"Missing workspace SVG: {path}"
    raw, ids = check_svg(path, "0 0 32 32", f"i{idx:02d}_")
    for eid in ids:
        assert eid not in all_ids, f"Duplicate SVG id {eid!r} in {path}"
        all_ids.add(eid)

    root = ET.fromstring(raw)
    body_elems = []
    for child in list(root):
        tag = strip_ns(child.tag)
        if tag == "defs":
            for d in list(child):
                s = ET.tostring(d, encoding="unicode")
                s = re.sub(r'\s+xmlns="http://www\.w3\.org/2000/svg"', "", s)
                defs_parts.append(s)
        else:
            s = ET.tostring(child, encoding="unicode")
            s = re.sub(r'\s+xmlns="http://www\.w3\.org/2000/svg"', "", s)
            body_elems.append(s)
    symbol_parts.append(
        f'  <symbol id="ws-icon-{icon_id}" viewBox="0 0 32 32">\n    '
        + "\n    ".join(body_elems)
        + "\n  </symbol>"
    )

sprite = (
    '<svg xmlns="http://www.w3.org/2000/svg" width="0" height="0" style="position:absolute;width:0;height:0;overflow:hidden" aria-hidden="true">\n'
    "  <defs>\n    "
    + "\n    ".join(defs_parts)
    + "\n  </defs>\n"
    + "\n".join(symbol_parts)
    + "\n</svg>\n"
)
with open(sprite_out, "w", encoding="utf-8") as f:
    f.write(sprite)

print(f"Validated app icon + 64 workspace SVGs ({len(all_ids)} unique defs IDs); wrote {sprite_out} ({len(sprite)} bytes)")
PY

echo "[2/7] Generating Apple dorat.icns (all 10 standard iconset sizes)..."
ICONSET="${TMP_DIR}/dorat.iconset"
mkdir -p "${ICONSET}"
for pair in \
  "16:icon_16x16.png" \
  "32:icon_16x16@2x.png" \
  "32:icon_32x32.png" \
  "64:icon_32x32@2x.png" \
  "128:icon_128x128.png" \
  "256:icon_128x128@2x.png" \
  "256:icon_256x256.png" \
  "512:icon_256x256@2x.png" \
  "512:icon_512x512.png" \
  "1024:icon_512x512@2x.png"
do
  sz="${pair%%:*}"
  out="${pair#*:}"
  rsvg-convert -w "${sz}" -h "${sz}" "${APP_DIR}/dorat.svg" -o "${ICONSET}/${out}"
done
iconutil -c icns "${ICONSET}" -o "${APP_DIR}/dorat.icns"
cp "${ICONSET}/icon_128x128.png" "${APP_DIR}/dorat-128.png"
echo "Built ${APP_DIR}/dorat.icns ($(stat -f%z "${APP_DIR}/dorat.icns") bytes)"

echo "[3/7] Generating standard Windows dorat.ico (16, 24, 32, 48, 64, 128, 256)..."
ICO_DIR="${TMP_DIR}/ico"
mkdir -p "${ICO_DIR}"
for sz in 16 24 32 48 64 128 256; do
  rsvg-convert -w "${sz}" -h "${sz}" "${APP_DIR}/dorat.svg" -o "${ICO_DIR}/${sz}.png"
done

python3 - "${ICO_DIR}" "${APP_DIR}/dorat.ico" <<'PY'
import os
import struct
import sys
from PIL import Image

ico_dir, ico_out = sys.argv[1:3]
sizes = [16, 24, 32, 48, 64, 128, 256]

def build_bmp_entry(png_path, size):
    im = Image.open(png_path).convert("RGBA")
    assert im.size == (size, size)
    # 32-bit BI_RGB bottom-up BGRA DIB + 1-bit AND mask (4-byte aligned rows)
    xor_rows = bytearray()
    and_row_stride = ((size + 31) // 32) * 4
    and_rows = bytearray()
    px = im.load()
    for y in range(size - 1, -1, -1):
        mask_row = bytearray(and_row_stride)
        for x in range(size):
            r, g, b, a = px[x, y]
            xor_rows.extend((b, g, r, a))
            if a == 0:
                mask_row[x // 8] |= 1 << (7 - (x % 8))
        and_rows.extend(mask_row)

    image_size = len(xor_rows) + len(and_rows)
    header = struct.pack(
        "<IIIHHIIIIII",
        40,             # biSize
        size,           # biWidth
        size * 2,       # biHeight (XOR + AND)
        1,              # biPlanes
        32,             # biBitCount
        0,              # biCompression = BI_RGB
        image_size,     # biSizeImage
        0, 0, 0, 0,     # pels/colors
    )
    return header + bytes(xor_rows) + bytes(and_rows)

entries = []
for sz in sizes:
    p = os.path.join(ico_dir, f"{sz}.png")
    if sz == 256:
        with open(p, "rb") as f:
            payload = f.read()
    else:
        payload = build_bmp_entry(p, sz)
    entries.append((sz, payload))

# ICONDIR: reserved(2)=0, type(2)=1 (ICO), count(2)
header = struct.pack("<HHH", 0, 1, len(entries))
offset = 6 + 16 * len(entries)
dir_entries = bytearray()
blob = bytearray()
for sz, payload in entries:
    w_byte = 0 if sz >= 256 else sz
    h_byte = 0 if sz >= 256 else sz
    dir_entries.extend(
        struct.pack("<BBBBHHII", w_byte, h_byte, 0, 0, 1, 32, len(payload), offset)
    )
    blob.extend(payload)
    offset += len(payload)

with open(ico_out, "wb") as f:
    f.write(header + bytes(dir_entries) + bytes(blob))

print(f"Built {ico_out} ({os.path.getsize(ico_out)} bytes, sizes={sizes})")
PY

echo "[4/7] Rasterizing 64 workspace icons -> 512x512 premultiplied BGRA zlib atlas..."
WS_PNG_DIR="${TMP_DIR}/ws64"
mkdir -p "${WS_PNG_DIR}"
for svg in "${WS_DIR}"/[0-6][0-9]-*.svg; do
  base="$(basename "${svg}" .svg)"
  rsvg-convert -w 64 -h 64 "${svg}" -o "${WS_PNG_DIR}/${base}.png"
done

python3 - "${WS_PNG_DIR}" "${WS_DIR}/atlas-512.bgra.zlib" "${ICO_DIR}" "${DIST_DIR}/icons-preview.png" <<'PY'
import glob
import os
import sys
import zlib
from PIL import Image

ws_png_dir, atlas_out, ico_dir, preview_out = sys.argv[1:5]
pngs = sorted(glob.glob(os.path.join(ws_png_dir, "[0-6][0-9]-*.png")))
assert len(pngs) == 64, f"Expected 64 rasterized icons, found {len(pngs)}"

ATLAS_DIM = 512
TILE = 64
GRID = 8
bgra = bytearray(ATLAS_DIM * ATLAS_DIM * 4)

tiles = []
for idx, path in enumerate(pngs):
    im = Image.open(path).convert("RGBA")
    assert im.size == (TILE, TILE), f"{path}: size {im.size}"
    tiles.append(im)
    gx = (idx % GRID) * TILE
    gy = (idx // GRID) * TILE
    px = im.load()
    for y in range(TILE):
        row_off = ((gy + y) * ATLAS_DIM + gx) * 4
        for x in range(TILE):
            r, g, b, a = px[x, y]
            if a == 0:
                pr = pg = pb = 0
            elif a == 255:
                pr, pg, pb = r, g, b
            else:
                pr = (r * a + 127) // 255
                pg = (g * a + 127) // 255
                pb = (b * a + 127) // 255
            o = row_off + x * 4
            bgra[o] = pb
            bgra[o + 1] = pg
            bgra[o + 2] = pr
            bgra[o + 3] = a

compressed = zlib.compress(bytes(bgra), level=9)
with open(atlas_out, "wb") as f:
    f.write(compressed)
print(f"Built {atlas_out} ({len(compressed)} bytes compressed from {len(bgra)} raw BGRA)")

# Build visual QA contact sheet (app icons + 64 workspace icons on dark & light backgrounds)
sheet_w = 1040
sheet_h = 840
sheet = Image.new("RGBA", (sheet_w, sheet_h), (24, 24, 37, 255))

# Top dark banner for app icon (128, 64, 32, 16) + light panel on right
light_top = Image.new("RGBA", (sheet_w // 2, 180), (239, 241, 245, 255))
sheet.paste(light_top, (sheet_w // 2, 0))
for x_off in (0, sheet_w // 2):
    cx = x_off + 28
    for sz in (128, 64, 32, 16):
        app_im = Image.open(os.path.join(ico_dir, f"{sz}.png")).convert("RGBA")
        sheet.alpha_composite(app_im, (cx, 26 + (128 - sz) // 2))
        cx += sz + 24

# Left half: dark background (Catppuccin Mocha bar #1e1e2e), Right half: light background (#eff1f5)
dark_grid = Image.new("RGBA", (sheet_w // 2, sheet_h - 180), (30, 30, 46, 255))
light_grid = Image.new("RGBA", (sheet_w // 2, sheet_h - 180), (239, 241, 245, 255))
sheet.paste(dark_grid, (0, 180))
sheet.paste(light_grid, (sheet_w // 2, 180))

for panel_x in (20, sheet_w // 2 + 20):
    for idx, im in enumerate(tiles):
        col = idx % 8
        row = idx // 8
        im32 = im.resize((32, 32), Image.Resampling.LANCZOS)
        im16 = im.resize((16, 16), Image.Resampling.LANCZOS)
        tx = panel_x + col * 60
        ty = 196 + row * 78
        sheet.alpha_composite(im32, (tx, ty))
        sheet.alpha_composite(im16, (tx + 36, ty + 8))

sheet.save(preview_out)
print(f"Wrote QA contact sheet: {preview_out}")
PY

echo "[5/7] Validating & rasterizing 16 UI icons -> 256x256 premultiplied BGRA zlib atlas + Web sprite..."
UI_PNG_DIR="${TMP_DIR}/ui64"
mkdir -p "${UI_PNG_DIR}"

python3 - "${UI_DIR}" "${WEB_DIR}/ui-icons-sprite.svg" <<'PY'
import os
import re
import sys
import xml.etree.ElementTree as ET

ui_dir, sprite_out = sys.argv[1:3]
EXPECTED_UI_IDS = [
    "settings", "plus", "close", "rename",
    "palette", "icon-grid", "trash", "copy",
    "search", "external-link", "theme", "font",
    "history", "keyboard", "globe", "spark",
]
assert len(EXPECTED_UI_IDS) == 16

def strip_ns(tag):
    return tag.split("}", 1)[-1] if "}" in tag else tag

ET.register_namespace("", "http://www.w3.org/2000/svg")
all_ids = set()
defs_parts = []
symbol_parts = []

for idx, icon_id in enumerate(EXPECTED_UI_IDS):
    fname = f"{idx:02d}-{icon_id}.svg"
    path = os.path.join(ui_dir, fname)
    assert os.path.isfile(path), f"Missing UI SVG: {path}"
    with open(path, "r", encoding="utf-8") as f:
        raw = f.read()
    root = ET.fromstring(raw)
    assert strip_ns(root.tag) == "svg", f"{path}: root is not svg"
    vb = root.attrib.get("viewBox")
    assert vb == "0 0 32 32", f"{path}: viewBox={vb!r} != '0 0 32 32'"
    id_prefix = f"u{idx:02d}_"
    for elem in root.iter():
        t = strip_ns(elem.tag)
        assert t not in ("text", "tspan", "filter", "feDropShadow", "image", "script"), (
            f"{path}: forbidden tag <{t}>"
        )
        for k, v in elem.attrib.items():
            assert "http://" not in v and ("https://" not in v or k.endswith("xmlns")), (
                f"{path}: external URL in {k}={v!r}"
            )
            if k == "id":
                assert v.startswith(id_prefix), f"{path}: id {v!r} does not start with {id_prefix!r}"
                assert v not in all_ids, f"Duplicate SVG id {v!r} in {path}"
                all_ids.add(v)
    body_elems = []
    for child in list(root):
        tag = strip_ns(child.tag)
        if tag == "defs":
            for d in list(child):
                s = ET.tostring(d, encoding="unicode")
                s = re.sub(r'\s+xmlns="http://www\.w3\.org/2000/svg"', "", s)
                defs_parts.append(s)
        else:
            s = ET.tostring(child, encoding="unicode")
            s = re.sub(r'\s+xmlns="http://www\.w3\.org/2000/svg"', "", s)
            body_elems.append(s)
    symbol_parts.append(
        f'  <symbol id="ui-icon-{icon_id}" viewBox="0 0 32 32">\n    '
        + "\n    ".join(body_elems)
        + "\n  </symbol>"
    )

sprite = (
    '<svg xmlns="http://www.w3.org/2000/svg" width="0" height="0" style="position:absolute;width:0;height:0;overflow:hidden" aria-hidden="true">\n'
    "  <defs>\n    "
    + "\n    ".join(defs_parts)
    + "\n  </defs>\n"
    + "\n".join(symbol_parts)
    + "\n</svg>\n"
)
with open(sprite_out, "w", encoding="utf-8") as f:
    f.write(sprite)
print(f"Validated 16 UI SVGs ({len(all_ids)} unique defs IDs); wrote {sprite_out} ({len(sprite)} bytes)")
PY

for svg in "${UI_DIR}"/[0-1][0-9]-*.svg; do
  base="$(basename "${svg}" .svg)"
  rsvg-convert -w 64 -h 64 "${svg}" -o "${UI_PNG_DIR}/${base}.png"
done

python3 - "${UI_PNG_DIR}" "${UI_DIR}/ui-atlas-256.bgra.zlib" "${DIST_DIR}/ui-icons-preview.png" <<'PY'
import glob
import os
import sys
import zlib
from PIL import Image

ui_png_dir, atlas_out, preview_out = sys.argv[1:4]
pngs = sorted(glob.glob(os.path.join(ui_png_dir, "[0-1][0-9]-*.png")))
assert len(pngs) == 16, f"Expected 16 rasterized UI icons, found {len(pngs)}"

ATLAS_DIM = 256
TILE = 64
GRID = 4
bgra = bytearray(ATLAS_DIM * ATLAS_DIM * 4)

tiles = []
for idx, path in enumerate(pngs):
    im = Image.open(path).convert("RGBA")
    assert im.size == (TILE, TILE), f"{path}: size {im.size}"
    tiles.append(im)
    gx = (idx % GRID) * TILE
    gy = (idx // GRID) * TILE
    px = im.load()
    for y in range(TILE):
        row_off = ((gy + y) * ATLAS_DIM + gx) * 4
        for x in range(TILE):
            r, g, b, a = px[x, y]
            if a == 0:
                pr = pg = pb = 0
            elif a == 255:
                pr, pg, pb = r, g, b
            else:
                pr = (r * a + 127) // 255
                pg = (g * a + 127) // 255
                pb = (b * a + 127) // 255
            o = row_off + x * 4
            bgra[o] = pb
            bgra[o + 1] = pg
            bgra[o + 2] = pr
            bgra[o + 3] = a

compressed = zlib.compress(bytes(bgra), level=9)
with open(atlas_out, "wb") as f:
    f.write(compressed)
print(f"Built {atlas_out} ({len(compressed)} bytes compressed from {len(bgra)} raw BGRA)")

sheet_w = 880
sheet_h = 460
sheet = Image.new("RGBA", (sheet_w, sheet_h), (30, 30, 46, 255))
light = Image.new("RGBA", (sheet_w // 2, sheet_h), (239, 241, 245, 255))
sheet.paste(light, (sheet_w // 2, 0))

for panel_x in (20, sheet_w // 2 + 20):
    for idx, im in enumerate(tiles):
        col = idx % 4
        row = idx // 4
        im64 = im
        im32 = im.resize((32, 32), Image.Resampling.LANCZOS)
        im16 = im.resize((16, 16), Image.Resampling.LANCZOS)
        tx = panel_x + col * 102
        ty = 20 + row * 108
        sheet.alpha_composite(im64, (tx, ty))
        sheet.alpha_composite(im32, (tx + 68, ty + 4))
        sheet.alpha_composite(im16, (tx + 76, ty + 42))

sheet.save(preview_out)
print(f"Wrote UI icon QA contact sheet: {preview_out}")
PY

echo "[6/7] Validating & rasterizing 40 animated status icons -> 512x512 premultiplied BGRA zlib atlas + Web sprite..."
STATUS_PNG_DIR="${TMP_DIR}/status64"
mkdir -p "${STATUS_PNG_DIR}"

python3 - "${STATUS_DIR}" "${WEB_DIR}/status-icons-sprite.svg" <<'PY'
import glob
import os
import re
import sys
import xml.etree.ElementTree as ET

status_dir, sprite_out = sys.argv[1:3]
STATUS_STATES = ["working", "done", "error", "blocked", "idle"]
FRAMES_PER_STATE = 8
FORBIDDEN = ("text", "tspan", "filter", "feDropShadow", "image", "script")

def strip_ns(tag):
    return tag.split("}", 1)[-1] if "}" in tag else tag

ET.register_namespace("", "http://www.w3.org/2000/svg")

existing_svgs = sorted(os.path.basename(p) for p in glob.glob(os.path.join(status_dir, "*.svg")))
expected_svgs = [
    f"{row * FRAMES_PER_STATE + frame:02d}-{state}-f{frame}.svg"
    for row, state in enumerate(STATUS_STATES)
    for frame in range(FRAMES_PER_STATE)
]
assert existing_svgs == expected_svgs, (
    f"Status SVG set mismatch in {status_dir}: "
    f"missing={sorted(set(expected_svgs) - set(existing_svgs))}, "
    f"extra={sorted(set(existing_svgs) - set(expected_svgs))}"
)

all_ids = set()
defs_parts = []
symbol_parts = []
url_ref_re = re.compile(r"url\(#([^)]+)\)")

for row, state in enumerate(STATUS_STATES):
    for frame in range(FRAMES_PER_STATE):
        idx = row * FRAMES_PER_STATE + frame
        fname = f"{idx:02d}-{state}-f{frame}.svg"
        path = os.path.join(status_dir, fname)
        assert os.path.isfile(path), f"Missing status SVG: {path}"
        with open(path, "r", encoding="utf-8") as f:
            raw = f.read()
        root = ET.fromstring(raw)
        assert strip_ns(root.tag) == "svg", f"{path}: root is not svg"
        vb = root.attrib.get("viewBox")
        assert vb == "0 0 32 32", f"{path}: viewBox={vb!r} != '0 0 32 32'"
        id_prefix = f"s{idx:02d}_"
        file_ids = set()
        used_refs = set()
        for elem in root.iter():
            t = strip_ns(elem.tag)
            assert t not in FORBIDDEN, f"{path}: forbidden tag <{t}>"
            for k, v in elem.attrib.items():
                assert "http://" not in v and ("https://" not in v or k.endswith("xmlns")), (
                    f"{path}: external URL in {k}={v!r}"
                )
                if k == "id":
                    assert v.startswith(id_prefix), f"{path}: id {v!r} does not start with {id_prefix!r}"
                    assert v not in all_ids, f"Duplicate SVG id {v!r} in {path}"
                    all_ids.add(v)
                    file_ids.add(v)
                for m in url_ref_re.finditer(v):
                    used_refs.add(m.group(1))
        assert used_refs.issubset(file_ids), (
            f"{path}: unresolved url(#...) refs {sorted(used_refs - file_ids)}"
        )

        body_elems = []
        for child in list(root):
            tag = strip_ns(child.tag)
            if tag == "defs":
                for d in list(child):
                    s = ET.tostring(d, encoding="unicode")
                    s = re.sub(r'\s+xmlns="http://www\.w3\.org/2000/svg"', "", s)
                    defs_parts.append(s)
            else:
                s = ET.tostring(child, encoding="unicode")
                s = re.sub(r'\s+xmlns="http://www\.w3\.org/2000/svg"', "", s)
                body_elems.append(s)
        symbol_parts.append(
            f'  <symbol id="status-icon-{state}-{frame}" viewBox="0 0 32 32">\n    '
            + "\n    ".join(body_elems)
            + "\n  </symbol>"
        )

sprite = (
    '<svg xmlns="http://www.w3.org/2000/svg" width="0" height="0" style="position:absolute;width:0;height:0;overflow:hidden" aria-hidden="true">\n'
    "  <defs>\n    "
    + "\n    ".join(defs_parts)
    + "\n  </defs>\n"
    + "\n".join(symbol_parts)
    + "\n</svg>\n"
)
with open(sprite_out, "w", encoding="utf-8") as f:
    f.write(sprite)
print(f"Validated 40 status SVGs ({len(all_ids)} unique defs IDs); wrote {sprite_out} ({len(sprite)} bytes)")
PY

for svg in "${STATUS_DIR}"/[0-3][0-9]-*.svg; do
  base="$(basename "${svg}" .svg)"
  rsvg-convert -w 64 -h 64 "${svg}" -o "${STATUS_PNG_DIR}/${base}.png"
done

python3 - "${STATUS_PNG_DIR}" "${STATUS_DIR}/status-atlas-512.bgra.zlib" "${DIST_DIR}/status-icons-preview.png" <<'PY'
import os
import sys
import zlib
from PIL import Image

status_png_dir, atlas_out, preview_out = sys.argv[1:4]
STATUS_STATES = ["working", "done", "error", "blocked", "idle"]
FRAMES_PER_STATE = 8

expected_pngs = [
    os.path.join(status_png_dir, f"{row * FRAMES_PER_STATE + frame:02d}-{state}-f{frame}.png")
    for row, state in enumerate(STATUS_STATES)
    for frame in range(FRAMES_PER_STATE)
]
assert len(expected_pngs) == 40
for p in expected_pngs:
    assert os.path.isfile(p), f"Missing rasterized status icon: {p}"

ATLAS_DIM = 512
TILE = 64
GRID = 8
bgra = bytearray(ATLAS_DIM * ATLAS_DIM * 4)

tiles = []
for idx, path in enumerate(expected_pngs):
    im = Image.open(path).convert("RGBA")
    assert im.size == (TILE, TILE), f"{path}: size {im.size}"
    tiles.append(im)
    gx = (idx % GRID) * TILE
    gy = (idx // GRID) * TILE
    px = im.load()
    for y in range(TILE):
        row_off = ((gy + y) * ATLAS_DIM + gx) * 4
        for x in range(TILE):
            r, g, b, a = px[x, y]
            if a == 0:
                pr = pg = pb = 0
            elif a == 255:
                pr, pg, pb = r, g, b
            else:
                pr = (r * a + 127) // 255
                pg = (g * a + 127) // 255
                pb = (b * a + 127) // 255
            o = row_off + x * 4
            bgra[o] = pb
            bgra[o + 1] = pg
            bgra[o + 2] = pr
            bgra[o + 3] = a

# Verify rows 5..7 remain strictly zeroed transparent
assert all(b == 0 for b in bgra[5 * TILE * ATLAS_DIM * 4:]), "Rows 5..7 of status atlas must be zeroed transparent"

compressed = zlib.compress(bytes(bgra), level=9)
with open(atlas_out, "wb") as f:
    f.write(compressed)
print(f"Built {atlas_out} ({len(compressed)} bytes compressed from {len(bgra)} raw BGRA)")

# Build dark (#1e1e2e) & light (#eff1f5) QA contact sheet showing all 5 rows x 8 frames at 32px & 16px
sheet_w = 1120
sheet_h = 424
half_w = sheet_w // 2
sheet = Image.new("RGBA", (sheet_w, sheet_h), (30, 30, 46, 255))
light = Image.new("RGBA", (half_w, sheet_h), (239, 241, 245, 255))
sheet.paste(light, (half_w, 0))

# Subtle horizontal dividers between the 5 state rows for easy visual scanning
dark_sep = Image.new("RGBA", (half_w - 32, 1), (49, 50, 68, 255))
light_sep = Image.new("RGBA", (half_w - 32, 1), (204, 208, 218, 255))
for row in range(1, len(STATUS_STATES)):
    sep_y = 20 + row * 80 - 14
    sheet.paste(dark_sep, (16, sep_y))
    sheet.paste(light_sep, (half_w + 16, sep_y))

for panel_x in (18, half_w + 18):
    for idx, im in enumerate(tiles):
        col = idx % FRAMES_PER_STATE
        row = idx // FRAMES_PER_STATE
        im32 = im.resize((32, 32), Image.Resampling.LANCZOS)
        im16 = im.resize((16, 16), Image.Resampling.LANCZOS)
        tx = panel_x + col * 66
        ty = 24 + row * 80
        sheet.alpha_composite(im32, (tx, ty))
        sheet.alpha_composite(im16, (tx + 36, ty + 8))

sheet.save(preview_out)
print(f"Wrote status icon QA contact sheet: {preview_out}")
PY

echo "[7/7] Done! All icon artifacts generated and verified."
