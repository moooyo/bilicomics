"""Generate compact, frequency-reordered CJK startup font subsets for BiliComics.

Delegates font subsetting, CFF desubroutinization, frequency-ordered glyph
reordering, and Unicode coverage range extraction to the shared
`third_party/kindle-dev-kit/tools/prepare_startup_subsets.py` module while
preserving BiliComics's Frame #1 UI character set and Noto Sans CJK SC sources.
"""

from __future__ import annotations

import json
from pathlib import Path
import sys

ROOT = Path(__file__).resolve().parents[2]
FONTS_DIR = ROOT / "assets/fonts"
sys.path.insert(0, str(ROOT / "third_party" / "kindle-dev-kit" / "tools"))

from prepare_startup_subsets import (  # noqa: E402
    collect_base_punctuation,
    collect_codepoints_from_files,
    collect_kana,
    collect_pinyin_frequency_ranks,
    subset_face,
)

FRAME1_UI_CHARS = (
    "0123456789/%·-—…:,.!?()[] ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz"
    "书架发现账号全部在读已读最近阅读最近更新继续阅读未登录去登录登录同步我的追漫本地缓存"
    "哔哩哔哩漫画第话章节页空暂无漫画刷新重试搜索筛选排序设置离线在线下载完成"
    "書架發現帳號全部在讀已讀最近閱讀最近更新繼續閱讀未登入去登入同步我的追漫本地快取"
)

TOP_REGULAR_CJK_COUNT = 4000
TOP_BOLD_CJK_COUNT = 1500


def main() -> None:
    ui = (
        collect_base_punctuation()
        | collect_codepoints_from_files(ROOT, ("assets/i18n/*.json", "ui/**/*.slint", "src/**/*.rs"))
        | set(map(ord, FRAME1_UI_CHARS))
    )
    freq_ranks = collect_pinyin_frequency_ranks(
        ROOT / "third_party/kindle-dev-kit/assets/pinyin/dictionary.tsv"
    )
    kana = collect_kana()
    freq_ordered = [cp for cp, _ in sorted(freq_ranks.items(), key=lambda kv: (kv[1], kv[0]))]
    regular_points = ui | kana | set(freq_ordered[:TOP_REGULAR_CJK_COUNT])
    bold_points = ui | kana | set(freq_ordered[:TOP_BOLD_CJK_COUNT])

    entries = [
        subset_face(
            source_path=FONTS_DIR / "NotoSansSC-Regular.otf.gz",
            output_path=FONTS_DIR / "StartupSansSC-Regular.otf.gz",
            family="BiliComics Startup Sans",
            style="Regular",
            postscript="BiliComicsStartupSans-Regular",
            weight=400,
            target_points=regular_points,
            frame1_chars=FRAME1_UI_CHARS,
            ui_codepoints=ui,
            freq_ranks=freq_ranks,
            kana_codepoints=kana,
            license_name="OFL-1.1",
            license_file="NotoSansCJK-LICENSE.txt",
        ),
        subset_face(
            source_path=FONTS_DIR / "NotoSansSC-Bold.otf.gz",
            output_path=FONTS_DIR / "StartupSansSC-Bold.otf.gz",
            family="BiliComics Startup Sans",
            style="Bold",
            postscript="BiliComicsStartupSans-Bold",
            weight=700,
            target_points=bold_points,
            frame1_chars=FRAME1_UI_CHARS,
            ui_codepoints=ui,
            freq_ranks=freq_ranks,
            kana_codepoints=kana,
            license_name="OFL-1.1",
            license_file="NotoSansCJK-LICENSE.txt",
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
