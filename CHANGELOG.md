# Changelog

All notable changes to `am` are documented here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/) and the project
adheres to semantic versioning.

## v0.2.0 — 2026-12-16

### Ownership semantics

- Files inside a managed directory output are now classified precisely:
  **managed** (planned and recorded), **adopted** (matches the plan but
  unrecorded), **locally added** (in neither the plan nor the manifest),
  **hand-edited** (managed but changed), and **orphaned** (recorded for
  a dropped or moved output).
- A normal `sync` no longer deletes locally added files. They are
  reported by `check` and `status` (as `LOCAL` / `local`) and kept
  until removed explicitly with `am sync --force`.
- Files removed upstream (still recorded in the manifest) are still
  removed by a normal `sync`; if they were hand-edited in the meantime,
  they conflict and block `sync` without `--force`.
- `check` and `status` clearly distinguish managed removals from
  locally added files.

### Filesystem and path safety

- A single symlink policy now governs every read, write, and removal
  below the project root: no command follows a symlinked path
  component, and symlinked output roots, destination parents, planned
  files, and JSON targets fail loudly with actionable errors.
- Directory discovery inside managed outputs never follows directory
  symlinks; unexpected symlinks and special files (FIFOs and the like)
  are errors, never silent traversal targets.
- Writes re-check path components immediately before the renaming
  mutation, and cleanup never removes a symlink or prunes through one.
- `am.manifest` paths are validated at load time, so a tampered
  manifest cannot steer deletions outside the project.
- Adversarial integration tests cover symlinked roots, nested links,
  symlinked JSON targets, symlinks replacing planned files, special
  files, and tampered manifests.

### Sync recovery

- `sync` is documented as atomic per file, not across the project, with
  a precise recovery model: files already written are recognized as
  adopted or clean on the next run, `check` always reports the exact
  remaining work, and a repeated `sync` converges. The manifest is only
  rewritten after output mutations complete.
- Failure-injection tests cover write failures midway, removal failures
  during orphan cleanup, JSON write failures after managed outputs
  succeed, and manifest write failures after output changes.

### JSON patch safety and documentation

- `check` now lists every value a JSON merge will change (for example
  `mode: "loose" -> "strict"`), making local overwrites visible before
  they happen. Targets carry no applied-state history by design, so
  local edits to patched scalars are overwritten — this is now
  documented prominently.
- New tests cover preservation of unrelated keys, overwrite of locally
  edited scalars, array union behavior, and byte-stable idempotent
  repeated syncs.

### Portability and distribution

- The Unix permission API is guarded behind `#[cfg(unix)]`; on other
  platforms files are recorded as non-executable. The test suite
  compiles only on Unix, matching the supported platform set.
- CI now runs the full offline gate on both Ubuntu and macOS.
- Windows is explicitly unsupported and documented as such.
- Version bumped to 0.2.0, aligned with the release tag. Releases
  publish Linux (x86_64, aarch64) and macOS (x86_64, aarch64) binaries
  with SHA-256 checksums and installation instructions.

## v0.1.0

Initial release: pinned local and Git inputs, deterministic
reconciliation into exact project-relative outputs, Markdown frontmatter
patches, JSON merge patches, and offline verification.
