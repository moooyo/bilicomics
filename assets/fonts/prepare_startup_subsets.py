"""Generate compact, frequency-reordered CJK startup font subsets for BiliComics.

Derives two small OpenType faces strictly from the already-licensed Noto Sans CJK SC
sources checked into `assets/fonts/`:
  - `StartupSansSC-Regular.otf.gz` (`BiliComics Startup Sans`, weight 400)
  - `StartupSansSC-Bold.otf.gz`    (`BiliComics Startup Sans`, weight 700)

All glyph outlines and horizontal metrics are preserved verbatim from the
corresponding Noto faces while dropping vertical writing tables (`vhea`, `vmtx`,
`VORG`), desubroutinizing CFF (zero LocalSubr cold page faults), and reordering
glyph IDs so Shelf Frame #1 UI characters and high-frequency CJK characters sit
in the lowest pages. `startup-subsets-manifest.json` records provenance and
exact inclusive Unicode codepoint ranges for the runtime coverage gate.
"""

from __future__ import annotations

import gzip
import hashlib
import io
import json
from pathlib import Path

from fontTools import subset
from fontTools.ttLib import TTFont
from fontTools.ttLib.reorderGlyphs import reorderGlyphs


ROOT = Path(__file__).resolve().parents[2]
FONTS_DIR = ROOT / "assets/fonts"

# Characters rendered on Shelf Frame #1 (navigation tabs, filter pills, empty/signed-out
# copy, sort/menu labels, digits, and ASCII). Placing these at the lowest glyph IDs
# keeps initial UI glyphs in the first few 4 KiB pages.
FRAME1_UI_CHARS = (
    "0123456789/%·-—…:,.!?()[] ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz"
    "书架发现账号全部在读已读最近阅读最近更新继续阅读未登录去登录登录同步我的追漫本地缓存"
    "哔哩哔哩漫画第话章节页空暂无漫画刷新重试搜索筛选排序设置离线在线下载完成"
    "書架發現帳號全部在讀已讀最近閱讀最近更新繼續閱讀未登入去登入同步我的追漫本地快取"
)

TOP_REGULAR_CJK_COUNT = 4000
TOP_BOLD_CJK_COUNT = 1500


def sha256_hex(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def collect_ui_codepoints() -> set[int]:
    points = set(range(0x20, 0x7F))
    for first, last in ((0x2010, 0x2030), (0x2190, 0x2200), (0x3000, 0x3040), (0xFF00, 0xFF60)):
        points.update(range(first, last))
    for path in (
        sorted((ROOT / "assets/i18n").glob("*.json"))
        + sorted((ROOT / "ui").rglob("*.slint"))
        + sorted((ROOT / "src").rglob("*.rs"))
    ):
        points.update(map(ord, path.read_text(encoding="utf-8")))
    points.update(map(ord, FRAME1_UI_CHARS))
    return points


def collect_pinyin_frequency_ranks() -> dict[int, int]:
    """Load single-character corpus frequency ranks from the AOSP Pinyin dictionary."""
    ranks: dict[int, int] = {}
    dictionary = ROOT / "assets/pinyin/dictionary.tsv"
    for line in dictionary.read_text(encoding="utf-8").splitlines():
        parts = line.split("\t")
        if len(parts) >= 3 and len(parts[1]) == 1:
            cp = ord(parts[1])
            score = int(parts[2])
            if cp not in ranks or score < ranks[cp]:
                ranks[cp] = score
    return ranks


def collect_kana() -> set[int]:
    return set(range(0x3041, 0x3097)) | set(range(0x30A1, 0x30FD))


def rename_family(font: TTFont, family: str, style: str, postscript: str) -> None:
    name_table = font["name"]
    full_name = family if style == "Regular" else f"{family} {style}"
    updates = {
        1: family,
        2: style,
        4: full_name,
        6: postscript,
        16: family,
        17: style,
    }
    for record in list(name_table.names):
        if record.nameID in updates:
            name_table.setName(
                updates[record.nameID],
                record.nameID,
                record.platformID,
                record.platEncID,
                record.langID,
            )


def compress_ranges(codepoints: list[int]) -> list[list[int]]:
    if not codepoints:
        return []
    ordered = sorted(set(codepoints))
    ranges: list[list[int]] = []
    start = prev = ordered[0]
    for cp in ordered[1:]:
        if cp == prev + 1:
            prev = cp
        else:
            ranges.append([start, prev])
            start = prev = cp
    ranges.append([start, prev])
    return ranges


def build_subset(
    source_gz: str,
    out_gz: str,
    family: str,
    style: str,
    postscript: str,
    weight: int,
    target_points: set[int],
    ui_all: set[int],
    freq_ranks: dict[int, int],
    kana: set[int],
) -> dict:
    src_path = FONTS_DIR / source_gz
    src_gz_bytes = src_path.read_bytes()
    src_raw = gzip.decompress(src_gz_bytes)
    font = TTFont(io.BytesIO(src_raw))
    font.recalcTimestamp = False

    options = subset.Options()
    options.name_IDs = ["*"]
    options.name_languages = ["*"]
    options.name_legacy = True
    options.layout_features = ["kern", "liga", "ccmp", "palt", "halt"]
    options.drop_tables += ["vhea", "vmtx", "VORG"]
    options.desubroutinize = True
    options.notdef_glyph = True
    options.notdef_outline = True
    options.recommended_glyphs = True
    options.hinting = False

    subsetter = subset.Subsetter(options=options)
    avail = set(font.getBestCmap())
    subsetter.populate(unicodes=target_points & avail)
    subsetter.subset(font)

    cmap = font.getBestCmap()
    old_order = font.getGlyphOrder()
    seen = {".notdef"}
    new_order = [".notdef"]
    frame1_cps = sorted(ord(ch) for ch in set(FRAME1_UI_CHARS))
    freq_cps = [cp for cp, _ in sorted(freq_ranks.items(), key=lambda kv: (kv[1], kv[0])) if cp in cmap]
    for bucket in (frame1_cps, freq_cps, sorted(ui_all), sorted(kana)):
        for cp in bucket:
            glyph = cmap.get(cp)
            if glyph and glyph not in seen:
                seen.add(glyph)
                new_order.append(glyph)
    for glyph in old_order:
        if glyph not in seen:
            seen.add(glyph)
            new_order.append(glyph)
    reorderGlyphs(font, new_order)

    rename_family(font, family, style, postscript)
    assert font["OS/2"].usWeightClass == weight, (
        f"Expected weight {weight}, got {font['OS/2'].usWeightClass}"
    )

    out_buf = io.BytesIO()
    font.save(out_buf, reorderTables=True)
    raw_bytes = out_buf.getvalue()
    gz_bytes = gzip.compress(raw_bytes, compresslevel=9, mtime=0)
    (FONTS_DIR / out_gz).write_bytes(gz_bytes)

    cmap_points = sorted(font.getBestCmap().keys())
    return {
        "file": out_gz,
        "source_file": source_gz,
        "source_sha256": sha256_hex(src_gz_bytes),
        "family": family,
        "style": style,
        "weight": weight,
        "license": "OFL-1.1",
        "license_file": "NotoSansCJK-LICENSE.txt",
        "bytes": len(gz_bytes),
        "uncompressed_bytes": len(raw_bytes),
        "sha256": sha256_hex(gz_bytes),
        "uncompressed_sha256": sha256_hex(raw_bytes),
        "codepoints": len(cmap_points),
        "ranges": compress_ranges(cmap_points),
    }


def main() -> None:
    ui = collect_ui_codepoints()
    freq_ranks = collect_pinyin_frequency_ranks()
    kana = collect_kana()
    freq_ordered = [cp for cp, _ in sorted(freq_ranks.items(), key=lambda kv: (kv[1], kv[0]))]
    regular_points = ui | kana | set(freq_ordered[:TOP_REGULAR_CJK_COUNT])
    bold_points = ui | kana | set(freq_ordered[:TOP_BOLD_CJK_COUNT])

    entries = [
        build_subset(
            "NotoSansSC-Regular.otf.gz",
            "StartupSansSC-Regular.otf.gz",
            "BiliComics Startup Sans",
            "Regular",
            "BiliComicsStartupSans-Regular",
            400,
            regular_points,
            ui,
            freq_ranks,
            kana,
        ),
        build_subset(
            "NotoSansSC-Bold.otf.gz",
            "StartupSansSC-Bold.otf.gz",
            "BiliComics Startup Sans",
            "Bold",
            "BiliComicsStartupSans-Bold",
            700,
            bold_points,
            ui,
            freq_ranks,
            kana,
        ),
    ]

    manifest = {
        "schema_version": 1,
        "generator": "assets/fonts/prepare_startup_subsets.py",
        "entries": entries,
    }
    (FONTS_DIR / "startup-subsets-manifest.json").write_text(
        json.dumps(manifest, indent=2, ensure_ascii=False) + "\n",
        encoding="utf-8",
    )
    for entry in entries:
        print(
            f"{entry['file']}: {entry['codepoints']} codepoints, "
            f"{entry['uncompressed_bytes'] // 1024} KiB raw, "
            f"{entry['bytes'] // 1024} KiB gz, {len(entry['ranges'])} ranges"
        )


if __name__ == "__main__":
    main()
