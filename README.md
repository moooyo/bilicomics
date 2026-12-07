# BiliComics Kindle

Independent Rust and Slint Bilibili Comics client for jailbroken Kindle devices (Kindle Scribe and Paperwhite 6), with a desktop software-rendering backend for development.

## Build and Verification

Linux builds and test suites run on `ssh test-env` inside `/opt/kindle-toolchain/ubuntu-run` using an isolated workspace and bounded `CARGO_BUILD_JOBS`:

```sh
/opt/kindle-toolchain/ubuntu-run <workspace> cargo test --locked --lib
/opt/kindle-toolchain/ubuntu-run <workspace> cargo test --locked --test repo_invariants
```

Cross-compiled ARM Kindle development bundles are built via `scripts/build-kindle.sh` and verified by `scripts/verification/verify_package.py`. See `packaging/kindle/README.md` for device installation layout and storage rules, and `THIRD_PARTY_NOTICES.md` for dependency attribution.

## Desktop Preview

```sh
xvfb-run -a -s '-screen 0 2200x3000x24' ./target/debug/bilicomics \
  --demo --device scribe --screen shelf --data-dir /tmp/bilicomics-preview \
  --capture /tmp/bilicomics-shelf.png
```

Profiles: `pw5`, `pw6`, `scribe`, `scribe2025`. Routes: `welcome`, `login`, `shelf`, `store`, `search`, `detail`, `reader`, `downloads`, `purchase`, `account`. `--demo` uses an isolated `demo/` directory and offline fixtures with no network writes.

## Reference Baselines and Provenance

- `docs/uiux/baselines/` — frozen software-render UI/UX capture baselines (keep existing baselines immutable; add a new dated baseline for UI/UX changes).
- `docs/research/` — pinned upstream provenance and licenses required by Kindle packaging and spatial dithering tests.
