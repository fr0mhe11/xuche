---
name: ime-verify
description: Verifies Rust workspace architecture boundaries, Hangul IME edge cases, clippy lints, and tests after completing a milestone or feature.
---

# IME Skeleton Verification Checklist

Run these checks in order and report ONLY concise pass/fail results:

1. **Architecture Boundary Check:**
   - Confirm `crates/engine` has ZERO OS/socket/Wayland dependencies.
   - Confirm protocol frontends contain ZERO Hangul composition logic.
   - Confirm no files inside `reference/` were modified (`git status --short`).
2. **Safety Check:**
   - Search changed runtime code (excluding `#[cfg(test)]`) for accidental `.unwrap()` or `.expect()` calls that could panic the daemon/frontend.
3. **Build & Lint:**
   - Run `cargo fmt --check`
   - Run `cargo clippy --workspace --all-targets -- -D warnings`
4. **Tests:**
   - Run `cargo test --workspace -q`
   - Confirm all Hangul automata, shortcut Commit+Bypass, and Fail-Open tests pass.
