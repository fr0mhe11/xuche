---
name: ship-github
description: Stage, commit, push changes to GitHub, and optionally open a PR using git and gh CLI.
---

# GitHub Ship Procedure

When the user asks to push, commit, or open a PR to GitHub, execute the commands directly in the terminal instead of only telling the user what to run:

1. Run `git status` and `git diff --stat` to inspect all changes.
2. Verify no secrets (`.env`, API keys, credentials) or unintended files are staged.
3. If no remote repo exists yet, ask the user before running `gh repo create`.
4. Stage changes (`git add`) and create a clean Conventional Commit message (`feat:`, `fix:`, `chore:`, etc.).
5. Push the current branch (`git push -u origin <branch>`). Never use `--force` without explicit approval.
6. If the user asks for a Pull Request (or when working on a feature branch), create one with `gh pr create --fill` (or a concise title/body summarizing the changes) and return the PR URL.
7. If authentication fails, stop and tell the user to run `gh auth login`.
