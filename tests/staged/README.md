# Staged composition suites

These files are composition tests for estate planes whose crates are not
published to crates.io yet. They are deliberately **not** cargo test
targets: cargo builds only `.rs` files directly under `tests/`, so nothing
in this directory compiles or resolves today, and this repo keeps its
manifest free of path dependencies (it is the published-consumer proof,
not a workspace).

Checked 2026-12-14 against crates.io (`cargo search`) and the kit repos:

| plane | crates | repo version | crates.io |
|---|---|---|---|
| obs | obs-sample, obs-window, obs-slo, obs-journey | 0.1.0 | **published 2026-12-14** (obs_plane.rs is live) |
| sec | sec-graph, sec-inventory, sec-reach | 0.1.0 | published 2026-12-14 (sec_plane.rs is live) |
| rt | rt-counters, rt-alloc-meter, rt-proc | 0.1.0 | published 2026-12-14 (rt_plane.rs is live) |

None of the three kit repos has release automation (no publish workflow),
and no crate of any plane is on crates.io.

## Publish plan, per file

1. `cargo search <crate>` shows the release (and the kit repo has a
   release tag).
2. Move `tests/staged/<file>.rs` to `tests/<file>.rs`.
3. Add exact pins (`=x.y.z`) to `Cargo.toml` in the existing estate style,
   each with a comment naming the suite and the feature set it needs.
4. Drop the `STAGED` header from the file and run the gates
   (`cargo test`, clippy, fmt).

## Why staged instead of `#[ignore]` or a feature flag

An ignored test is still compiled, and a feature-gated one is enabled by
CI's `--all-features`; both would need the crates as dependencies, which
only path or git pins could supply today. A
`[target.'cfg(any())'.dependencies]` table does not help either: cargo
resolves target dependencies for every target, so a path pin would still
have to exist on the CI runner. Keeping the files out of the target set is
the only shape that stages them without weakening the manifest.

## Name collision

crates.io `rt-alloc` 0.1.0 is an unrelated GPL-3.0-or-later crate
(plyphon), so the estate's `rt-alloc` cannot publish under that name. It
needs a rename (or a scoped name) before the rt plane can be pinned here.
