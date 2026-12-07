# Repository Instructions

- Discuss work with the user in Chinese; write code, comments, and repo docs in English (Chinese UI copy belongs in `assets/i18n/`).
- Run Linux Rust builds and tests on `ssh test-env` inside `/opt/kindle-toolchain/ubuntu-run` using isolated workspaces and bounded `CARGO_BUILD_JOBS`; never present desktop or fixture runs as physical-device compatibility.
- Design reference: follow the committed Paperwhite 6 / Scribe design handoff and `docs/uiux/baselines/` (keep existing baselines immutable; add a new dated baseline for UI/UX changes). Never replace established rendering, account, or power guarantees with synthetic demo logic.
- Purchase safety: never infer purchase success from a timer, optimistic UI, or unknown response; preserve uncertain delivery so the user can reconcile without resubmitting.
- Evidence & startup timing: keep fixture, live-account, emulator, and physical-device results distinct; report first-Shelf software render, accepted SEND, and driver completion separately without claiming optical visibility.
- Run `cargo test --locked --lib` and `cargo test --locked --test repo_invariants` to validate architecture, visual, fit/dither/fast-mode, orientation, secret-hygiene, and provenance invariants.
