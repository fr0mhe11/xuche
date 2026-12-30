---
trigger: always_on
---

# Token & Tool Efficiency Rules (Rust Workspace)

1. **Block Heavy Directories (CRITICAL):**
   - NEVER read, list, or grep inside `target/`, `.git/`, or `Cargo.lock`.
   - NEVER dump or recursively scan `reference/kime`. Use targeted keyword search (e.g., grep for a specific symbol) and read only the exact lines needed.
2. **Targeted, Quiet Cargo Runs:**
   - During iteration, run single-crate quiet checks: `cargo check -q -p <crate>` or `cargo test -q -p <crate>`.
   - Run full workspace `cargo clippy` / `cargo test` ONLY once at the end of a Phase or completed fix batch—not after every tiny edit.
   - Never run verbose (`-v`, `--nocapture`) logs unless actively debugging a specific failure.
3. **Surgical Edits Only:**
   - Apply minimal line-level diffs/patches. Never rewrite entire `.rs` files for small fixes.
   - Batch related multi-file edits (e.g., `protocol` + `daemon` + `test`) before running `cargo`.
4. **Shallow Inspection:**
   - Inspect only the exact files and line ranges relevant to the current crate/task. Do not read unrelated crates.
5. **Ultra-Terse Chat Output:**
   - Never echo, paste, or re-explain code already written to disk.
   - Reply ONLY with short bullets: modified files, `cargo` check/test result (`pass` or exact error line), and next step. No filler or pleasantries.
