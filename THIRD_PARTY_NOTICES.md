# Third-Party Notices

This file records principal reused sources and assets. It does not select this project's license or replace original license texts.

| Material | Local location | License and provenance |
| --- | --- | --- |
| kindle-dev-kit shared Kindle infrastructure | `third_party/kindle-dev-kit/` | Pinned Git submodule commit `f5325361b008daa40825a45f5c1fa844cd2778f0` under MIT; original `LICENSE` and `THIRD_PARTY_NOTICES.md` retained |
| Kindle Slint backend | `third_party/kindle-dev-kit/crates/slint-backend-kindle/` | Original MIT and Apache-2.0 texts, revision, and patch history retained |
| zune-jpeg strict decode adaptation | `vendor/zune-jpeg/` | Pinned crate 0.5.15; original Apache-2.0, MIT, and Zlib texts, upstream metadata, pristine changed files, and strict-mode patch retained |
| Single-channel Triangle resize | `src/reader/triangle.rs`, `vendor/image-triangle-reference-0.25.10/` | Derived from pinned image 0.25.10 under MIT OR Apache-2.0; complete licenses, exact source snapshots, crate checksum, Git revision, and numerical contract retained |
| WeRead infrastructure | Platform, cache, input, and launcher | Exact working-tree input hashes and adaptations in `docs/REFERENCE_PROVENANCE.md` |
| Bilibili protocol wrappers | `vendor/bili-protocol/` | Pinned plugin revision and adaptations in its README; no project-wide license grant inferred |
| wasm3 | `vendor/bili-protocol/wasm3/` | MIT; original LICENSE retained |
| cJSON | `vendor/bili-protocol/cjson/` | MIT; original LICENSE retained |
| Mbed TLS subset | `vendor/bili-protocol/legacy_v5/vendor/mbedtls/` | Apache-2.0 option; original LICENSE, manifests, and patches retained |
| Pinyin dictionary | `third_party/kindle-dev-kit/assets/pinyin/`, `assets/pinyin/` | AOSP-derived canonical `dictionary.tsv`, generator, and `LICENSE-AOSP.txt` from `kindle-dev-kit`; local packaging README retained in `assets/pinyin/` |
| Noto Sans and Serif CJK SC | `assets/fonts/`, `third_party/kindle-dev-kit/assets/fonts/` | SIL Open Font License 1.1; shared upstream `NotoSansCJK-LICENSE.txt` and `NotoSerifCJK-LICENSE.txt` from `kindle-dev-kit`, with local `OFL.txt` and `NOTICES.txt` in `assets/fonts/` |
| Fictional preview artwork | `assets/demo/` | Exported from the user-supplied design snapshot; see `docs/DESIGN_SOURCE.md` |
| Rust dependencies, including Slint | `Cargo.toml`, `Cargo.lock` | Individual package licenses and distribution model require review before public release |

The font bundle contains Sans Regular, Medium, and Bold, and Serif Regular and Bold. The retained original notice also mentions additional source faces that are not bundled here.

Official signing WASM is not redistributed here. Runtime acquisition checks the pinned digest and remains separate from account data. Public asset URLs are not represented as a redistribution grant.

## Aidoku spatial grayscale dithering

The versioned Bayer8 and Q8 Floyd-Steinberg implementation in
`src/reader/spatial_dither.rs` is adapted under GPL-3.0-or-later from the
operator's AidokuForKindle candidate recorded on 2026-11-16. The original
module, complete license, input/expected PNGs, per-file hashes, and scoped
research evidence are retained unchanged in
`docs/research/aidoku-spatial-dither-20261116/`. The declared complete upstream
candidate fingerprint is
`25df24627f3db1dc3a334b1af6f30246744e3fda9a679191e15711f43c4fde97`;
its base commit alone does not reproduce those uncommitted inputs. BiliComics
adapts cancellation and final-viewport integration independently. Aidoku's
Scribe results do not establish BiliComics hardware or optical acceptance.

## Aidoku startup preparation and input discovery

The startup font preparation, attachment scheduling, bounded launcher polling,
and verified sysfs input discovery adaptations are derived under
GPL-3.0-or-later from AidokuForKindle commits
`6660e32a5035a61705b942635fc41c7a16f749f7`,
`e141d4479ae6440e2ba3f7b93d8f0e616458055f`, and
`4ce1fd156a7a4a75ca2fda5f4324991d6b02ce92`. The complete original license,
nine unchanged selected-source snapshots, per-file hashes, and adaptation
scope are retained in `docs/research/aidoku-startup-20261117/`. The original
backend notices remain in its vendor directory. BiliComics retains its own
font payloads, application identities, lifecycle and recovery behavior, and
independent verification scope. Existing first-scene refresh and process-read
mechanisms are distinguished from the newly adopted changes. Aidoku timings
do not establish BiliComics performance or hardware acceptance. This notice
does not select an overall project license or declare a published release.

## Aidoku startup-sequence preparation admission

The item 1 candidate's accepted initial full SEND admission boundary references
AidokuForKindle main revision
`0992fee1377f08c5d4b537a26985bca8d4a52898`, whose selected inputs match its
compiled production source `fc51eac0625565052fb3fd0ef7c1f117705ecba5`.
The GPL-3.0-or-later application reference, complete original license, four
unchanged selected-source snapshots, Git blob identities, and SHA-256 records
are retained separately in `docs/research/aidoku-startup-sequence-20261117/`.
BiliComics uses an independent one-shot standard-channel notification in place
of Aidoku's general observer callback. Only background font-byte and metadata
preparation is admitted early; covers and UI attachment retain their original
UI-turn gate. The backend's original MIT and Apache-2.0 notices remain intact.
Upstream items 2 through 6 are outside this change. These records do not declare
final BiliComics adoption, performance or hardware acceptance, an overall project
license, or a published release.

## Aidoku retained Library-entry lifetime

The Library-document entry candidate references the retained
GPL-3.0-or-later implementation in AidokuForKindle commit
`bed9167565106bb0e6382e7890b1a1170cc143e6`, reviewed at main revision
`06b21491f7bf8977f1f44eb95e484ff9a14d6b8a`. The complete original license,
four unchanged launcher and lifecycle-test source snapshots, Git blob
identities, and SHA-256 records are retained in
`docs/research/aidoku-native-library-entry-20261117/`. BiliComics independently
adapts direct-child PID/start-time/PPID identity, worker-generation readiness,
pending cancellation, and waiting behavior. The upstream prototypes, rejected
hooks, alternate handlers, and shared-executable replacements are excluded.
The application ELF, native helper, backend, and original MIT and Apache-2.0
notices remain outside this adaptation. Aidoku's timings and physical results
do not establish BiliComics adoption, performance, or hardware acceptance.
This source-specific record does not select an overall project license or
declare a published release.
