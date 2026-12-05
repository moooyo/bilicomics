#!/usr/bin/env python3
"""Check a development archive and its ARM ELF without executing the program."""

import argparse
import datetime
import hashlib
import json
import os
from pathlib import Path
import re
import stat
import struct
import subprocess
import sys
import zipfile


EXTERNAL_FONT_FILES = frozenset({
    "bilicomics/assets/fonts/NotoSansSC-Regular.otf",
    "bilicomics/assets/fonts/NotoSansSC-Medium.otf",
    "bilicomics/assets/fonts/NotoSansSC-Bold.otf",
    "bilicomics/assets/fonts/NotoSerifSC-Regular.otf",
    "bilicomics/assets/fonts/NotoSerifSC-Bold.otf",
})

EXTERNAL_DEMO_FILES = frozenset({
    "bilicomics/assets/demo/catalog.json",
    "bilicomics/assets/demo/manifest.json",
    "bilicomics/assets/demo/qr-login.png",
    "bilicomics/assets/demo/covers/cover-28601-detail.png",
    "bilicomics/assets/demo/covers/cover-28601.png",
    "bilicomics/assets/demo/covers/cover-28602.png",
    "bilicomics/assets/demo/covers/cover-28603.png",
    "bilicomics/assets/demo/covers/cover-28604.png",
    "bilicomics/assets/demo/covers/cover-28605.png",
    "bilicomics/assets/demo/covers/cover-28606.png",
    "bilicomics/assets/demo/covers/cover-28607.png",
    "bilicomics/assets/demo/covers/cover-28608.png",
    "bilicomics/assets/demo/covers/cover-28609.png",
    "bilicomics/assets/demo/covers/cover-28610.png",
    "bilicomics/assets/demo/covers/cover-28611.png",
    "bilicomics/assets/demo/covers/cover-28612.png",
    "bilicomics/assets/demo/covers/cover-28613.png",
    "bilicomics/assets/demo/covers/cover-28614.png",
    "bilicomics/assets/demo/covers/cover-28615.png",
    "bilicomics/assets/demo/covers/cover-28703.png",
    "bilicomics/assets/demo/covers/cover-28704.png",
    "bilicomics/assets/demo/covers/cover-28705.png",
    "bilicomics/assets/demo/covers/cover-28709.png",
    "bilicomics/assets/demo/covers/cover-28711.png",
    "bilicomics/assets/demo/covers/cover-28712.png",
    "bilicomics/assets/demo/covers/cover-28713.png",
    "bilicomics/assets/demo/covers/cover-28715.png",
    "bilicomics/assets/demo/covers/cover-28716.png",
    "bilicomics/assets/demo/covers/cover-28717.png",
    "bilicomics/assets/demo/covers/cover-28718.png",
    "bilicomics/assets/demo/covers/cover-28719.png",
    "bilicomics/assets/demo/covers/cover-28720.png",
    "bilicomics/assets/demo/covers/cover-28803.png",
    "bilicomics/assets/demo/pages/page-18.png",
    "bilicomics/assets/demo/pages/page-19.png",
    "bilicomics/assets/demo/pages/strip.png",
})

# Keep this exact pre-Library schema available only to the controlled rebundler.
LEGACY_ALLOWED_FILES = frozenset({
    "README.md",
    "THIRD_PARTY_NOTICES.md",
    "bilicomics/app/bilicomics",
    "bilicomics/app/bilicomics-launcher",
    "bilicomics/app/kindle-launcher-helper",
    "bilicomics/launch.sh",
    "bilicomics/data/device-allowlist",
    "bilicomics/data/device-profile",
    "notices/Cargo.lock",
    "notices/kindle-dev-kit/LICENSE",
    "notices/kindle-dev-kit/THIRD_PARTY_NOTICES.md",
    "notices/backend/LICENSE-MIT",
    "notices/backend/LICENSE-APACHE",
    "notices/backend/UPSTREAM_REVISION",
    "notices/backend/PATCHES.md",
    "notices/fonts/startup-manifest.json",
    "notices/fonts/OFL.txt",
    "notices/fonts/NotoSansCJK-LICENSE.txt",
    "notices/fonts/NotoSerifCJK-LICENSE.txt",
    "notices/fonts/NOTICES.txt",
    "notices/pinyin/LICENSE-AOSP.txt",
    "notices/pinyin/README.md",
    "notices/protocol/README.md",
    "notices/protocol/wasm3-LICENSE",
    "notices/protocol/cjson-LICENSE",
    "notices/protocol/mbedtls-LICENSE",
    "notices/jpeg/LICENSE-APACHE",
    "notices/jpeg/LICENSE-MIT",
    "notices/jpeg/LICENSE-ZLIB",
    "notices/jpeg/UPSTREAM.md",
    "notices/jpeg/PATCHES.md",
    "notices/jpeg/0001-strict-entropy-completeness.patch",
    "notices/image-triangle/LICENSE-MIT",
    "notices/image-triangle/LICENSE-APACHE",
    "notices/image-triangle/README.md",
    "notices/image-triangle/SHA256SUMS",
    "notices/spatial-dither/LICENSE.AIDOKU",
    "notices/spatial-dither/README.md",
    "notices/spatial-dither/UPSTREAM_FILES.json",
    "notices/aidoku-startup/LICENSE.AIDOKU",
    "notices/aidoku-startup/README.md",
    "notices/aidoku-startup/UPSTREAM_FILES.json",
    "notices/aidoku-startup-sequence/LICENSE.AIDOKU",
    "notices/aidoku-startup-sequence/README.md",
    "notices/aidoku-startup-sequence/UPSTREAM_FILES.json",
}) | EXTERNAL_FONT_FILES | EXTERNAL_DEMO_FILES
LIBRARY_DOCUMENT = "documents/bilicomics.sh"
LIBRARY_DOCUMENT_SOURCE = "packaging/kindle/document-launcher.sh"
LIBRARY_COVER = "bilicomics/assets/bilicomics-library-cover.png"
LIBRARY_COVER_SOURCE = "packaging/kindle/bilicomics-library-cover.png"
LIBRARY_ENTRY_NOTICES = ("LICENSE.AIDOKU", "README.md", "UPSTREAM_FILES.json")
LIBRARY_ENTRY_PREFIX = "notices/aidoku-native-library-entry/"
LIBRARY_ENTRY_REFERENCE = "docs/research/aidoku-native-library-entry-20261117"
LIBRARY_ENTRY_COMMIT = "bed9167565106bb0e6382e7890b1a1170cc143e6"
LIBRARY_ENTRY_REVIEWED_MAIN = "06b21491f7bf8977f1f44eb95e484ff9a14d6b8a"
LIBRARY_ENTRY_SOURCES = {
    "LICENSE.AIDOKU": (
        "LICENSE", "f288702d2fa16d3cdf0035b15a9fcbc552cd88e7", 35149,
        "3972dc9744f6499f0f9b2dbf76696f2ae7ad8af9b23dde66d6af86c9dfb36986"),
    "upstream/bed9167/packaging/kindle/launch.sh": (
        "packaging/kindle/launch.sh", "fc519938a073019629f61c21314f805520542d48", 43604,
        "1ae50f6bd7a8262cce185dea08c69f5bc317ed9b7bd7945c55c1f5239dcdd385"),
    "upstream/bed9167/packaging/kindle/document-launcher.sh": (
        "packaging/kindle/document-launcher.sh", "f25666e8913c743b6b938a996248b65689233ad1", 274,
        "93a5ee75ce4f1c9c3d5211d1d5234ad41e4b309845286c397384af1d3b3e9d2c"),
    "upstream/bed9167/packaging/kpm/document-launcher.sh": (
        "packaging/kpm/document-launcher.sh", "deda6459513ea31e122cb639055e6e1025ce0d13", 269,
        "0d5c565336f1f3d3b88292589253a38ef1abcc4c39e9f68cf3ca3f04f18ea44a"),
    "upstream/bed9167/packaging/tests/launcher_test.py": (
        "packaging/tests/launcher_test.py", "b6187e35fd90855802bc1b539da1b194af63c8e0", 77385,
        "0bd97720b442ae927e28ce3acd669269aa33e88bef7b3d48c1839db0072de763"),
}
ALLOWED_FILES = LEGACY_ALLOWED_FILES | {LIBRARY_DOCUMENT, LIBRARY_COVER} | {
    LIBRARY_ENTRY_PREFIX + name for name in LIBRARY_ENTRY_NOTICES
}
EXECUTABLE_FILES = {"bilicomics/app/bilicomics",
                    "bilicomics/app/bilicomics-launcher",
                    "bilicomics/app/kindle-launcher-helper",
                    "bilicomics/launch.sh", LIBRARY_DOCUMENT}
FIXED_TIMESTAMP = (1980, 1, 1, 0, 0, 0)
SPATIAL_DITHER_NOTICES = ("LICENSE.AIDOKU", "README.md", "UPSTREAM_FILES.json")
SPATIAL_DITHER_PREFIX = "notices/spatial-dither/"
SPATIAL_DITHER_REFERENCE = "docs/research/aidoku-spatial-dither-20261116"
STARTUP_NOTICES = ("LICENSE.AIDOKU", "README.md", "UPSTREAM_FILES.json")
STARTUP_PREFIX = "notices/aidoku-startup/"
STARTUP_REFERENCE = "docs/research/aidoku-startup-20261117"
STARTUP_COMMITS = (
    "6660e32a5035a61705b942635fc41c7a16f749f7",
    "e141d4479ae6440e2ba3f7b93d8f0e616458055f",
    "4ce1fd156a7a4a75ca2fda5f4324991d6b02ce92",
)
STARTUP_SOURCES = {
    "upstream/6660e32/packaging/kindle/launch.sh": (STARTUP_COMMITS[0], "packaging/kindle/launch.sh"),
    "upstream/6660e32/src/app/startup.rs": (STARTUP_COMMITS[0], "src/app/startup.rs"),
    "upstream/e141d44/build.rs": (STARTUP_COMMITS[1], "build.rs"),
    "upstream/e141d44/src/bootstrap_fonts.rs": (STARTUP_COMMITS[1], "src/bootstrap_fonts.rs"),
    "upstream/e141d44/src/bootstrap_startup.rs": (STARTUP_COMMITS[1], "src/bootstrap_startup.rs"),
    "upstream/4ce1fd1/vendor/slint-backend-kindle/src/input_discovery.rs":
        (STARTUP_COMMITS[2], "vendor/slint-backend-kindle/src/input_discovery.rs"),
    "upstream/4ce1fd1/vendor/slint-backend-kindle/src/lib.rs":
        (STARTUP_COMMITS[2], "vendor/slint-backend-kindle/src/lib.rs"),
    "upstream/4ce1fd1/vendor/slint-backend-kindle/src/portrait_pose.rs":
        (STARTUP_COMMITS[2], "vendor/slint-backend-kindle/src/portrait_pose.rs"),
    "upstream/4ce1fd1/vendor/slint-backend-kindle/src/touch.rs":
        (STARTUP_COMMITS[2], "vendor/slint-backend-kindle/src/touch.rs"),
    "LICENSE.AIDOKU": (STARTUP_COMMITS[2], "LICENSE"),
}
STARTUP_LICENSE_SHA256 = "3972dc9744f6499f0f9b2dbf76696f2ae7ad8af9b23dde66d6af86c9dfb36986"
STARTUP_SEQUENCE_NOTICES = ("LICENSE.AIDOKU", "README.md", "UPSTREAM_FILES.json")
STARTUP_SEQUENCE_PREFIX = "notices/aidoku-startup-sequence/"
STARTUP_SEQUENCE_REFERENCE = "docs/research/aidoku-startup-sequence-20261117"
STARTUP_SEQUENCE_COMMIT = "0992fee1377f08c5d4b537a26985bca8d4a52898"
STARTUP_SEQUENCE_PRODUCTION_COMMIT = "fc51eac0625565052fb3fd0ef7c1f117705ecba5"
STARTUP_SEQUENCE_SOURCES = {
    "LICENSE.AIDOKU": (
        "LICENSE", "f288702d2fa16d3cdf0035b15a9fcbc552cd88e7",
        "3972dc9744f6499f0f9b2dbf76696f2ae7ad8af9b23dde66d6af86c9dfb36986"),
    "upstream/0992fee/src/bootstrap_metrics.rs": (
        "src/bootstrap_metrics.rs", "1ccde89cb7c838cf43169ae4ace9e482fa86511f",
        "ef1ed0cf9f5a5dcbead0be64287c8200ac6cb76571fb9a261f4821856f7727d0"),
    "upstream/0992fee/src/bootstrap_startup.rs": (
        "src/bootstrap_startup.rs", "ee4da394eeeb903cd71353b1604836fed3f64c1a",
        "8ca49c1c57b9a6816da16959abad36bad7293baca9cca3020d7d07c22698edf3"),
    "upstream/0992fee/vendor/slint-backend-kindle/src/frame_observer.rs": (
        "vendor/slint-backend-kindle/src/frame_observer.rs", "9ada755d1acee83a7628e8332974904b5c4fdab7",
        "a17ad23c92ef7d984278efc93a9d997360a7e188ea64e2076b3697039b25a6f5"),
    "upstream/0992fee/vendor/slint-backend-kindle/src/platform.rs": (
        "vendor/slint-backend-kindle/src/platform.rs", "c9c9b8c7184907fa4c0aec9ea89341c428004d1a",
        "fb69b78d0bfcb8822e15983414671e99e50b933748065b1d1ff2fe26153c4bf8"),
}


def sha256(path):
    digest = hashlib.sha256()
    with path.open("rb") as stream:
        for chunk in iter(lambda: stream.read(1024 * 1024), b""):
            digest.update(chunk)
    return digest.hexdigest()


def require(condition, message):
    if not condition:
        raise ValueError(message)


def record(report, name, **details):
    report["checks"].append({"name": name, "status": "passed", **details})


def check_spatial_dither_notices(archive, app_root, report):
    """Retain frozen license/provenance bytes without distributing research assets."""
    expected = {SPATIAL_DITHER_PREFIX + name for name in SPATIAL_DITHER_NOTICES}
    actual = {name for name in archive.namelist() if name.startswith(SPATIAL_DITHER_PREFIX)}
    require(actual == expected, "The spatial-dither notice group is incomplete or contains research inputs")
    reference = app_root / SPATIAL_DITHER_REFERENCE
    contents = {}
    for name in SPATIAL_DITHER_NOTICES:
        content = archive.read(SPATIAL_DITHER_PREFIX + name)
        require(content == (reference / name).read_bytes(),
                f"A retained spatial-dither notice differs from the frozen source: {name}")
        contents[name] = content
    upstream = json.loads(contents["UPSTREAM_FILES.json"])
    licenses = [item for item in upstream.get("files", []) if item.get("path") == "LICENSE.AIDOKU"]
    require(len(licenses) == 1 and licenses[0].get("bytes") == len(contents["LICENSE.AIDOKU"])
            and licenses[0].get("sha256") == hashlib.sha256(contents["LICENSE.AIDOKU"]).hexdigest(),
            "The spatial-dither license differs from its retained source manifest")
    record(report, "spatial_dither_notice_provenance", retained_files=list(SPATIAL_DITHER_NOTICES),
           source_repository=upstream.get("source_repository"),
           source_snapshot_sha256=upstream.get("source_snapshot_sha256"),
           reference_images_bundled=False,
           scope="Original source/license provenance only; reference-project verification is separate")


def check_startup_notices(archive, app_root, report):
    """Bind retained startup notices to the pinned, selected upstream sources."""
    expected = {STARTUP_PREFIX + name for name in STARTUP_NOTICES}
    actual = {name for name in archive.namelist() if name.startswith(STARTUP_PREFIX)}
    require(actual == expected, "The startup notice group is incomplete or contains source inputs")
    reference = app_root / STARTUP_REFERENCE
    contents = {}
    for name in STARTUP_NOTICES:
        content = archive.read(STARTUP_PREFIX + name)
        require(content == (reference / name).read_bytes(),
                f"A retained startup notice differs from the frozen source: {name}")
        contents[name] = content
    upstream = json.loads(contents["UPSTREAM_FILES.json"])
    require(upstream.get("source_repository") == "AidokuForKindle"
            and upstream.get("source_commits") == list(STARTUP_COMMITS)
            and upstream.get("license") == "GPL-3.0-or-later",
            "The startup provenance differs from the pinned source identities")
    files = upstream.get("files")
    require(isinstance(files, list) and len(files) == len(STARTUP_SOURCES)
            and all(isinstance(item, dict) and isinstance(item.get("path"), str) for item in files),
            "The startup source manifest is incomplete or malformed")
    paths = [item["path"] for item in files]
    require(len(set(paths)) == len(paths) and set(paths) == set(STARTUP_SOURCES),
            "The startup source manifest has duplicate, missing, or unexpected paths")
    for item in files:
        relative = item["path"]
        commit, source_path = STARTUP_SOURCES[relative]
        require(item.get("source_commit") == commit and item.get("source_path") == source_path,
                f"A startup source identity differs from its pinned input: {relative}")
        path = reference / relative
        require(path.is_file() and not path.is_symlink(), f"A retained startup source is unavailable: {relative}")
        path.resolve().relative_to(reference.resolve())
        data = path.read_bytes()
        require(item.get("bytes") == len(data) and item.get("sha256") == hashlib.sha256(data).hexdigest(),
                f"A retained startup source differs from its manifest: {relative}")
    require(hashlib.sha256(contents["LICENSE.AIDOKU"]).hexdigest() == STARTUP_LICENSE_SHA256,
            "The startup license differs from the original GPLv3 text")
    record(report, "startup_implementation_notice_provenance", retained_files=list(STARTUP_NOTICES),
           source_repository=upstream["source_repository"], source_commits=list(STARTUP_COMMITS),
           source_snapshots=len(STARTUP_SOURCES) - 1, source_code_bundled=False,
           scope="Selected original sources and license only; independent BiliComics verification required")


def check_startup_sequence_notices(archive, app_root, report):
    """Keep the item 1 candidate reference separate from earlier startup records."""
    expected = {STARTUP_SEQUENCE_PREFIX + name for name in STARTUP_SEQUENCE_NOTICES}
    actual = {name for name in archive.namelist() if name.startswith(STARTUP_SEQUENCE_PREFIX)}
    require(actual == expected, "The startup-sequence notice group is incomplete or contains source inputs")
    reference = app_root / STARTUP_SEQUENCE_REFERENCE
    contents = {}
    for name in STARTUP_SEQUENCE_NOTICES:
        content = archive.read(STARTUP_SEQUENCE_PREFIX + name)
        require(content == (reference / name).read_bytes(),
                f"A retained startup-sequence notice differs from the frozen source: {name}")
        contents[name] = content
    upstream = json.loads(contents["UPSTREAM_FILES.json"])
    require(isinstance(upstream, dict) and upstream.get("schema_version") == 1
            and upstream.get("source_repository") == "AidokuForKindle"
            and upstream.get("source_repository_url") == "https://github.com/moooyo/aidokuForKindle"
            and upstream.get("source_commits") == [STARTUP_SEQUENCE_COMMIT]
            and upstream.get("production_source_commit") == STARTUP_SEQUENCE_PRODUCTION_COMMIT
            and upstream.get("license") == "GPL-3.0-or-later",
            "The startup-sequence provenance differs from the pinned source identities")
    require(hashlib.sha256(contents["LICENSE.AIDOKU"]).hexdigest()
            == STARTUP_SEQUENCE_SOURCES["LICENSE.AIDOKU"][2],
            "The startup-sequence license differs from the original GPLv3 text")
    files = upstream.get("files")
    require(isinstance(files, list) and len(files) == len(STARTUP_SEQUENCE_SOURCES)
            and all(isinstance(item, dict) and isinstance(item.get("path"), str) for item in files),
            "The startup-sequence source manifest is incomplete or malformed")
    paths = [item["path"] for item in files]
    require(len(set(paths)) == len(paths) and set(paths) == set(STARTUP_SEQUENCE_SOURCES),
            "The startup-sequence source manifest has duplicate, missing, or unexpected paths")
    for item in files:
        relative = item["path"]
        source_path, blob, digest = STARTUP_SEQUENCE_SOURCES[relative]
        require(item.get("source_commit") == STARTUP_SEQUENCE_COMMIT
                and item.get("source_path") == source_path
                and item.get("source_blob") == blob and item.get("production_source_blob") == blob,
                f"A startup-sequence source identity differs from its pinned input: {relative}")
        path = reference / relative
        require(path.is_file() and not path.is_symlink(),
                f"A retained startup-sequence source is unavailable: {relative}")
        path.resolve().relative_to(reference.resolve())
        data = path.read_bytes()
        actual_digest = hashlib.sha256(data).hexdigest()
        require(item.get("bytes") == len(data) and item.get("sha256") == actual_digest,
                f"A retained startup-sequence source differs from its manifest: {relative}")
        require(actual_digest == digest,
                f"A retained startup-sequence source differs from its pinned bytes: {relative}")
    record(report, "startup_sequence_notice_provenance", retained_files=list(STARTUP_SEQUENCE_NOTICES),
           source_repository=upstream["source_repository"], source_commits=[STARTUP_SEQUENCE_COMMIT],
           production_source_commit=STARTUP_SEQUENCE_PRODUCTION_COMMIT,
           source_snapshots=len(STARTUP_SEQUENCE_SOURCES) - 1, source_code_bundled=False,
           scope="Item 1 source/license reference only; no final adoption, performance or device claim")


def library_cover_has_expected_format(content):
    header = b"\x89PNG\r\n\x1a\n" + struct.pack(">I4sIIBBBBB", 13, b"IHDR", 600, 800, 8, 0, 0, 0, 0)
    if len(content) < 33 or not content.startswith(header):
        return False
    offset = len(header) + 4
    has_image_data = False
    while offset + 12 <= len(content):
        chunk_size, chunk_type = struct.unpack_from(">I4s", content, offset)
        offset += chunk_size + 12
        if offset > len(content) or chunk_type in (b"tRNS", b"IHDR"):
            return False
        if chunk_type == b"IDAT" and chunk_size:
            has_image_data = True
        if chunk_type == b"IEND":
            return has_image_data and chunk_size == 0 and offset == len(content)
    return False


def check_library_document(archive, app_root, report):
    """Bind the formal Library document and its cover to the selected sources."""
    names = archive.namelist()
    documents = [name for name in names if name.startswith("documents/")]
    require(documents == [LIBRARY_DOCUMENT], "The archive must contain exactly the selected Library document")
    source = app_root / LIBRARY_DOCUMENT_SOURCE
    require(source.is_file() and not source.is_symlink(), "The selected Library document source is unavailable")
    expected = source.read_bytes().replace(b"\r\n", b"\n")
    require(expected.startswith(b"#!/bin/sh\n") and expected.endswith(b"\n")
            and b"\r" not in expected and b"\0" not in expected,
            "The selected Library document is not a normalized LF POSIX shell script")
    lines = expected.splitlines()
    icon_header = f"# Icon: /mnt/us/{LIBRARY_COVER}".encode("ascii")
    icon_lines = [line for line in lines if re.match(rb"\s*#\s*icon\s*:", line, re.IGNORECASE)]
    require(lines[2:3] == [icon_header] and icon_lines == [icon_header],
            "The selected Library document must declare exactly one canonical Icon header on line 3")
    command = b"exec sh /mnt/us/bilicomics/launch.sh --library"
    require(lines[-1] == command and lines.count(command) == 1,
            "The selected Library document must invoke the canonical launcher with --library")
    content = archive.read(LIBRARY_DOCUMENT)
    require(content == expected, "The Library document differs from the selected thin-wrapper source")
    require(names.count(LIBRARY_COVER) == 1, "The archive must contain exactly one Library cover")
    cover_source = app_root / LIBRARY_COVER_SOURCE
    require(cover_source.is_file() and not cover_source.is_symlink(), "The selected Library cover source is unavailable")
    cover = archive.read(LIBRARY_COVER)
    require(cover == cover_source.read_bytes(), "The Library cover differs from the selected source")
    require(library_cover_has_expected_format(cover),
            "The Library cover must be an opaque 600 x 800 8-bit grayscale PNG")
    record(report, "formal_library_document_source", document=LIBRARY_DOCUMENT,
           source=LIBRARY_DOCUMENT_SOURCE, sha256=hashlib.sha256(content).hexdigest(),
           cover=LIBRARY_COVER, cover_source=LIBRARY_COVER_SOURCE, cover_dimensions=[600, 800],
           launcher="/mnt/us/bilicomics/launch.sh", argument="--library",
           shared_handler_changed=False,
           scope="Package source binding only; native indexed-document behavior requires separate qualification")


def check_library_entry_notices(archive, app_root, report):
    """Retain the production entry implementation without bundling prototypes."""
    expected = {LIBRARY_ENTRY_PREFIX + name for name in LIBRARY_ENTRY_NOTICES}
    actual = {name for name in archive.namelist() if name.startswith(LIBRARY_ENTRY_PREFIX)}
    require(actual == expected, "The Library-entry notice group is incomplete or contains source inputs")
    reference = app_root / LIBRARY_ENTRY_REFERENCE
    contents = {}
    for name in LIBRARY_ENTRY_NOTICES:
        content = archive.read(LIBRARY_ENTRY_PREFIX + name)
        require(content == (reference / name).read_bytes(),
                f"A retained Library-entry notice differs from the frozen source: {name}")
        contents[name] = content
    upstream = json.loads(contents["UPSTREAM_FILES.json"])
    require(isinstance(upstream, dict) and upstream.get("schema_version") == 1
            and upstream.get("source_repository") == "AidokuForKindle"
            and upstream.get("source_repository_url") == "https://github.com/moooyo/aidokuForKindle"
            and upstream.get("source_commits") == [LIBRARY_ENTRY_COMMIT]
            and upstream.get("implementation_source_commit") == LIBRARY_ENTRY_COMMIT
            and upstream.get("reviewed_main_commit") == LIBRARY_ENTRY_REVIEWED_MAIN
            and upstream.get("license") == "GPL-3.0-or-later",
            "The Library-entry provenance differs from the pinned source identities")
    require(hashlib.sha256(contents["LICENSE.AIDOKU"]).hexdigest()
            == LIBRARY_ENTRY_SOURCES["LICENSE.AIDOKU"][3],
            "The Library-entry license differs from the original GPLv3 text")
    files = upstream.get("files")
    require(isinstance(files, list) and len(files) == len(LIBRARY_ENTRY_SOURCES)
            and all(isinstance(item, dict) and isinstance(item.get("path"), str) for item in files),
            "The Library-entry source manifest is incomplete or malformed")
    paths = [item["path"] for item in files]
    require(len(set(paths)) == len(paths) and set(paths) == set(LIBRARY_ENTRY_SOURCES),
            "The Library-entry source manifest has duplicate, missing, or unexpected paths")
    for item in files:
        relative = item["path"]
        source_path, blob, size, digest = LIBRARY_ENTRY_SOURCES[relative]
        require(item.get("source_commit") == LIBRARY_ENTRY_COMMIT
                and item.get("source_path") == source_path
                and item.get("source_blob") == blob and item.get("reviewed_main_blob") == blob,
                f"A Library-entry source identity differs from its pinned input: {relative}")
        path = reference / relative
        require(path.is_file() and not path.is_symlink(),
                f"A retained Library-entry source is unavailable: {relative}")
        path.resolve().relative_to(reference.resolve())
        data = path.read_bytes()
        require(item.get("bytes") == len(data) == size
                and item.get("sha256") == hashlib.sha256(data).hexdigest() == digest,
                f"A retained Library-entry source differs from its pinned bytes: {relative}")
    record(report, "library_entry_notice_provenance", retained_files=list(LIBRARY_ENTRY_NOTICES),
           source_repository=upstream["source_repository"], source_commits=[LIBRARY_ENTRY_COMMIT],
           reviewed_main_commit=LIBRARY_ENTRY_REVIEWED_MAIN,
           source_snapshots=len(LIBRARY_ENTRY_SOURCES) - 1, source_code_bundled=False,
           scope="Retained production entry source/license only; independent BiliComics verification required")


def check_library_launcher(archive, app_root, report):
    """Do not pair the waiting document with a stale canonical launcher."""
    source = app_root / "packaging/kindle/launch.sh"
    require(source.is_file() and not source.is_symlink(), "The selected canonical launcher source is unavailable")
    expected = source.read_bytes().replace(b"\r\n", b"\n")
    require(expected.startswith(b"#!/bin/sh\n") and expected.endswith(b"\n")
            and b"\r" not in expected and b"\0" not in expected,
            "The selected canonical launcher is not a normalized LF POSIX shell script")
    content = archive.read("bilicomics/launch.sh")
    require(content == expected, "The canonical launcher differs from the selected source")
    record(report, "canonical_launcher_source", source="packaging/kindle/launch.sh",
           sha256=hashlib.sha256(content).hexdigest())


def check_package(args, report):
    archive_path = args.archive.resolve(strict=True)
    binary = args.binary.resolve(strict=True)
    helper = (getattr(args, "helper", None) or binary.with_name("kindle-launcher-helper")).resolve(strict=True)
    app_root = args.app_root.resolve(strict=True)
    manifest_path = archive_path.with_suffix(".manifest.json")
    require(app_root.is_dir(), "The application source root is not a directory")
    require(archive_path.is_file() and binary.is_file() and helper.is_file(),
            "The archive, application, and launcher helper must be regular files")
    require(manifest_path.is_file() and not manifest_path.is_symlink(), "The archive manifest is unavailable or is a symlink")
    binary_digest = sha256(binary)
    helper_digest = sha256(helper)
    archive_digest = sha256(archive_path)
    require(binary_digest == args.expected_binary_sha256.lower(), "The ARM binary SHA-256 differs from the selected input")
    expected_helper = getattr(args, "expected_helper_sha256", None)
    if expected_helper:
        require(helper_digest == expected_helper.lower(), "The launcher helper SHA-256 differs from the selected input")
    if args.expected_archive_sha256:
        require(archive_digest == args.expected_archive_sha256.lower(), "The archive SHA-256 differs from the selected input")
    report["inputs"] = {
        "archive": str(archive_path),
        "archive_bytes": archive_path.stat().st_size,
        "archive_sha256": archive_digest,
        "manifest": str(manifest_path),
        "manifest_sha256": sha256(manifest_path),
        "binary": str(binary),
        "binary_bytes": binary.stat().st_size,
        "binary_sha256": binary_digest,
        "helper": str(helper),
        "helper_bytes": helper.stat().st_size,
        "helper_sha256": helper_digest,
        "app_root": str(app_root),
    }
    record(report, "selected_input_digests", archive_digest_explicitly_selected=bool(args.expected_archive_sha256),
           helper_digest_explicitly_selected=bool(expected_helper))

    manifest = json.loads(manifest_path.read_text(encoding="utf-8"))
    require(manifest.get("development_candidate") is True and manifest.get("device_verified") is False,
            "The sidecar must identify an unverified development candidate")
    files = manifest.get("files")
    require(isinstance(files, list) and len(files) == len(ALLOWED_FILES), "The manifest does not match the exact allowed entry count")
    require(all(isinstance(item, dict) and isinstance(item.get("path"), str) for item in files),
            "The manifest contains an invalid entry")
    manifest_names = [item["path"] for item in files]
    require(len(set(manifest_names)) == len(files) and set(manifest_names) == ALLOWED_FILES,
            "The manifest has duplicate, missing, or unexpected paths")

    with zipfile.ZipFile(archive_path) as archive:
        names = archive.namelist()
        require(len(names) == len(set(names)) == len(ALLOWED_FILES) and set(names) == ALLOWED_FILES,
                "The archive has duplicate, missing, or unexpected paths")
        require(archive.testzip() is None, "The archive failed its CRC check")
        record(report, "archive_crc_and_exact_allowlist", entries=len(names), runtime_account_files_present=False)
        entries = []
        for item in files:
            name = item["path"]
            info = archive.getinfo(name)
            mode = (info.external_attr >> 16) & 0xFFFF
            require(not info.is_dir() and stat.S_ISREG(mode) and not info.flag_bits & 1,
                    f"The archive entry is not an unencrypted regular file: {name}")
            require(info.date_time == FIXED_TIMESTAMP, f"The archive entry timestamp is not fixed: {name}")
            data = archive.read(name)
            digest = hashlib.sha256(data).hexdigest()
            require(len(data) == item.get("bytes") and digest == item.get("sha256"),
                    f"The archive entry differs from its manifest: {name}")
            if name in EXECUTABLE_FILES:
                require(stat.S_IMODE(mode) == 0o755, f"The executable mode is not 0755: {name}")
            entries.append({"path": name, "bytes": len(data), "sha256": digest,
                            "mode": oct(stat.S_IMODE(mode)), "fixed_timestamp": True})
        report["archive_entries"] = entries
        record(report, "entry_sizes_digests_timestamps_and_modes", executable_modes="0755")

        embedded = archive.read("bilicomics/app/bilicomics")
        require(len(embedded) == binary.stat().st_size and hashlib.sha256(embedded).hexdigest() == binary_digest,
                "The packaged executable differs from the selected ARM binary")
        record(report, "packaged_binary_matches_selected_binary")
        embedded_helper = archive.read("bilicomics/app/kindle-launcher-helper")
        require(len(embedded_helper) == helper.stat().st_size
                and hashlib.sha256(embedded_helper).hexdigest() == helper_digest,
                "The packaged launcher helper differs from the selected ARM binary")
        record(report, "packaged_launcher_helper_matches_selected_binary")
        check_spatial_dither_notices(archive, app_root, report)
        check_startup_notices(archive, app_root, report)
        check_startup_sequence_notices(archive, app_root, report)
        check_library_document(archive, app_root, report)
        check_library_entry_notices(archive, app_root, report)
        check_library_launcher(archive, app_root, report)
        accepted = [line for line in archive.read("bilicomics/data/device-allowlist").decode("utf-8").splitlines()
                    if line.strip() and not line.lstrip().startswith("#")]
        require(not accepted, "The development archive unexpectedly accepts a device/firmware combination")
        record(report, "device_allowlist_empty", accepted_entries=0)

        startup_manifest = json.loads(archive.read("notices/fonts/startup-manifest.json"))
        startup_font = app_root / "assets/fonts/StartupSansSC.otf"
        output = startup_manifest.get("output", {})
        require(output.get("sha256") == sha256(startup_font) and output.get("bytes") == startup_font.stat().st_size,
                "The startup font differs from the packaged provenance")
        retained = startup_manifest.get("retained_license_files")
        require(isinstance(retained, dict) and retained, "The startup font has no retained license provenance")
        for name, identity in retained.items():
            data = archive.read("notices/fonts/" + name)
            require(isinstance(identity, dict) and len(data) == identity.get("bytes")
                    and hashlib.sha256(data).hexdigest() == identity.get("sha256"),
                    f"A retained startup-font notice differs from its provenance: {name}")
        record(report, "startup_font_and_notice_provenance", font_sha256=sha256(startup_font),
               font_bytes=startup_font.stat().st_size, retained_notices=sorted(retained))

        jpeg_notices = {
            "LICENSE-APACHE": "LICENSE-APACHE", "LICENSE-MIT": "LICENSE-MIT", "LICENSE-ZLIB": "LICENSE-ZLIB",
            "UPSTREAM.md": "UPSTREAM.md", "PATCHES.md": "PATCHES.md",
            "0001-strict-entropy-completeness.patch": "patches/0001-strict-entropy-completeness.patch",
        }
        for packaged, source in jpeg_notices.items():
            require(archive.read("notices/jpeg/" + packaged) == (app_root / "vendor/zune-jpeg" / source).read_bytes(),
                    f"A retained JPEG decoder notice differs from the selected source: {packaged}")
        record(report, "jpeg_decoder_notice_provenance", retained_files=sorted(jpeg_notices))

        triangle_notices = ("LICENSE-MIT", "LICENSE-APACHE", "README.md", "SHA256SUMS")
        for name in triangle_notices:
            require(archive.read("notices/image-triangle/" + name)
                    == (app_root / "vendor/image-triangle-reference-0.25.10" / name).read_bytes(),
                    f"A retained Triangle resize notice differs from the selected source: {name}")
        record(report, "triangle_resize_notice_provenance", retained_files=list(triangle_notices))

    for role, executable, suffix in (
        ("", binary, ".readelf.txt"),
        ("launcher_helper_", helper, ".helper.readelf.txt"),
    ):
        with executable.open("rb") as stream:
            header = stream.read(64)
        require(len(header) >= 52 and header[:7] == b"\x7fELF\x01\x01\x01",
                f"The {role}executable is not ELF32 little-endian version 1")
        machine = struct.unpack_from("<H", header, 18)[0]
        flags = struct.unpack_from("<I", header, 36)[0]
        require(machine == 40, f"The {role}executable is not an ARM ELF")
        require(flags >> 24 == 5, f"The {role}executable does not declare ARM EABI5")
        require(flags & 0x400 and not flags & 0x200, f"The {role}executable does not declare the ARM hard-float ABI")
        record(report, role + "arm_elf_header", elf_class=32, byte_order="little", machine="ARM", eabi_version=5, hard_float=True)

        readelf_parts = []
        environment = os.environ.copy()
        environment["LC_ALL"] = "C"
        for option in ("-h", "-l", "-d"):
            command = ["readelf", option, str(executable)]
            completed = subprocess.run(command, capture_output=True, text=True, env=environment, timeout=30)
            readelf_parts.append("$ " + " ".join(command) + "\n" + completed.stdout + completed.stderr)
            require(completed.returncode == 0, f"readelf {option} failed: {completed.stderr.strip()}")
            if option == "-l":
                require(not re.search(r"^\s*INTERP\s", completed.stdout, re.MULTILINE),
                        f"The {role}executable requests a dynamic interpreter")
            if option == "-d":
                require("(NEEDED)" not in completed.stdout, f"The {role}executable requires a shared library")
        readelf_path = args.output.with_suffix(suffix)
        with readelf_path.open("x", encoding="utf-8") as stream:
            stream.write("\n".join(readelf_parts))
        record(report, role + "no_dynamic_interpreter_or_required_shared_libraries", evidence=str(readelf_path),
               readelf_sha256=sha256(readelf_path))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--archive", type=Path, required=True)
    parser.add_argument("--binary", type=Path, required=True)
    parser.add_argument("--helper", type=Path, help="Default: kindle-launcher-helper beside --binary")
    parser.add_argument("--app-root", type=Path, required=True)
    parser.add_argument("--output", type=Path, required=True, help="A new JSON evidence file")
    parser.add_argument("--expected-binary-sha256", required=True)
    parser.add_argument("--expected-helper-sha256")
    parser.add_argument("--expected-archive-sha256")
    args = parser.parse_args()
    for name in ("expected_binary_sha256", "expected_archive_sha256", "expected_helper_sha256"):
        value = getattr(args, name)
        if value is not None and not re.fullmatch(r"[0-9a-fA-F]{64}", value):
            parser.error(f"--{name.replace('_', '-')} must be a SHA-256 hex digest")
    os.umask(0o077)
    args.output = args.output.resolve()
    args.output.parent.mkdir(parents=True, exist_ok=True)
    if any(path.exists() for path in (args.output, args.output.with_suffix(".readelf.txt"),
                                      args.output.with_suffix(".helper.readelf.txt"))):
        parser.error("The evidence paths already exist; select a new output file")
    report = {
        "schema_version": 1,
        "status": "failed",
        "passed": False,
        "started_at": datetime.datetime.now(datetime.timezone.utc).isoformat(),
        "coverage": "Static development-archive and ARM ELF checks only",
        "build_executed_by_checker": False,
        "arm_binary_executed": False,
        "device_verified": False,
        "checks": [],
    }
    try:
        check_package(args, report)
        report.update(status="passed", passed=True)
    except Exception as error:
        report["error"] = str(error)
    report["finished_at"] = datetime.datetime.now(datetime.timezone.utc).isoformat()
    with args.output.open("x", encoding="utf-8") as stream:
        json.dump(report, stream, indent=2)
        stream.write("\n")
    print(json.dumps({"status": report["status"], "output": str(args.output), "error": report.get("error")}))
    return 0 if report["passed"] else 1


if __name__ == "__main__":
    sys.exit(main())
