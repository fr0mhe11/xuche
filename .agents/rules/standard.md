---
trigger: always_on
---

# Engineering & Coding Standard (Rust / Linux IME)

## 1. Do Not Reinvent the Wheel
Before writing new logic, check in this exact order:
1. **Existing workspace:** Search and reuse existing types/utils in `crates/` (especially `crates/protocol`). Follow `ARCHITECTURE.md` strictly—never break the Thin Client ↔ Central Daemon ↔ Output Receiver boundary.
2. **Reference codebase:** For Hangul automata or Linux IME/Wayland protocol quirks, inspect `./reference/kime` (read-only) instead of guessing.
3. **Stdlib & installed crates:** Check `Cargo.toml` first. Prefer Rust stdlib and existing workspace dependencies. Never add new crates without explicit approval.

## 2. Idiomatic & Safe Rust
- Write idiomatic, predictable Rust (KISS, YAGNI). Match existing crate structure, naming, and error-handling (`thiserror`/`anyhow`/typed `Result`).
- Avoid `unwrap()`/`expect()` in daemon or frontend runtime paths (a panic breaks the user's keyboard input); propagate or log errors cleanly.
- Avoid `unsafe` unless strictly required by FFI/Wayland APIs, and document the safety invariant.

## 3. No Hacks, Guessing, or Test Cheating
- **Root cause only:** Never mask bugs with `#[allow(...)]`, empty error swallows, `std::thread::sleep` timing hacks, magic constants, or bypassing IPC layers.
- **No guessing:** Never invent Wayland protocol requests/events, crate APIs, or module paths. Verify against installed crate definitions or `reference/kime` first.
- **No test cheating:** Never delete or weaken tests to pass. Ask first if a test spec truly needs updating.
- **Minimal scope:** Touch only what is required. Never modify files inside `reference/` or `.agents/rules/` unless explicitly requested.

## 4. Safety & Stop Condition
- Never modify system-wide paths (`/usr`, `/etc`) or overwrite the user's active DE/IME settings without explicit approval. Keep test installs local (`~/.local/`, `/tmp/`).
- Never run destructive commands (`rm -rf`, `git reset --hard`, `git push --force`) without approval.
- **3-Strike Rule:** If the same compiler error, protocol failure, or test failure persists after 2–3 fix attempts, STOP immediately and report root-cause analysis + options.

## 5. Verification & Output
- Comment **Why** (protocol constraints, Hangul state rules), not **What**.
- Verify changes with `cargo check`, `cargo clippy`, and `cargo test` before reporting completion.
