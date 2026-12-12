# Asset policy: keep the repository for engineering

[简体中文](../asset-policy.md) · [Docs](README.md)

**Rule 1: never place title content in the repository.** This includes staging, documentation, fixtures and history. Ownership, a short excerpt, compression or conversion does not change the rule.

## What must stay out

- Models, textures, video, audio, text, saves, screenshots, installation directories and extracted tables.
- Executables or fragments, decompiled or disassembled material, shader bytes, translated output, captured frames, dumps and raw logs.
- Local installation paths. Report dates, run IDs and checked aggregate metrics instead.

## Engineering material and narrow exceptions

Original format implementations, synthetic inputs, build identities, small interoperability constants and the existing narrow allowance for named hook locations and identification signatures are permitted. They are not a licence to include title content.

1. `crates/victory-formats/src/bcpack-tables.bin` is the necessary format table approved by the owner on 2026-11-23. The project licence does not cover it. This does not permit other tables.
2. `examples/launcher-tab{1..4}-{zh,en}.png` are eight annotated pictures of the open-source launcher using synthetic paths. The allowlist checks exact names, PNG magic and size. No gameplay image is included.

## Storage and checks

Point `game_dir`, `test_titles` and `cache_dir` in `victory.toml` outside the checkout. The default cache is `%LOCALAPPDATA%\\victory\\cache`. Keep logs, recordings and test output outside as well. Call `victory_core::ensure_outside_repo` before writing derived data.

`.gitignore` is not an allowlist. `xtask/src/policy.rs` checks extensions, a 1 MiB limit, binary signatures and excessive hex or Base64 runs. Run `cargo xtask policy` after editing documentation and `cargo xtask policy --staged` before committing. Install hooks with `cargo xtask install-hooks`.

## If material entered history

Stop distribution and notify the maintainers without copying the material into the report. A deletion commit is insufficient. Maintainers must coordinate history cleanup, remote updates and fresh clones.

Implementation: [`xtask/src/policy.rs`](../../xtask/src/policy.rs)
