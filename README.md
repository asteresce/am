# tack — pinned assets, fastened into place.

`tack` manages pinned filesystem and Git inputs and reconciles them into exact
project-relative output paths. It supports verbatim copies, optional Markdown
frontmatter patches, and JSON merge patches.

## Why

Copies pulled out of other repositories drift: the next refresh clobbers
local fixes, nothing records what came from where, and "just copy it
again" is the whole strategy. `tack` turns those copies into a pinned,
reconciled contract:

- **Provenance** — every input is locked to an exact state: a SHA-256
  tree hash for directories, a full commit for Git, recorded in
  `tack.lock`.
- **Safe reconciliation** — `sync` writes exactly the planned bytes,
  refuses to clobber hand edits, and never deletes files you added
  locally; `check` previews the same plan without writing anything.
- **Light patching** — stamp frontmatter on vendored docs or merge
  settings into project JSON, without maintaining a fork.

Typical uses:

- vendoring documentation or templates from an upstream repository;
- pinning generated assets to a release tag;
- distributing shared assets across projects — agent rules, skills, and
  prompts among them — where local tweaks stay protected as conflicts;
- keeping a mirror of trusted files in lockstep with their source.

## Install

Prebuilt binaries for Linux (x86_64, aarch64) and macOS (x86_64,
aarch64) are attached to every [GitHub
release](https://github.com/asteresce/tack/releases). Download the archive
for your platform, verify it against the release's `SHA256SUMS.txt`,
and put the binary on your `PATH`:

```bash
tar xzf "tack-<tag>-<target>.tar.gz"
sudo install -m 755 "tack-<tag>-<target>/tack" /usr/local/bin/tack
tack --version
```

To build from source instead:

```bash
cargo install --locked --git https://github.com/asteresce/tack --tag <tag>
```

Platform support: Linux and macOS. Windows is not supported; see
[Platform support](#platform-support).

## Usage

Commands run against the project root: the nearest ancestor of the
working directory holding `tack.json`. Set up once, then pin, preview,
apply:

```text
tack init    write a starter tack.json (once)
tack update  resolve inputs, pin them in tack.lock
tack check   preview pending changes; exits 1 when anything is pending
tack sync    apply them and record tack.manifest
```

The rest is read-only inspection:

| Command | Purpose |
|---|---|
| `tack ls` / `tack ls INPUT[/PATH]` | configured outputs, or a browse of a locked input |
| `tack show [--rendered] OUTPUT` | an output's source, or its patched form |
| `tack status` | lock, manifest, and output health at a glance |
| `tack validate` | configuration and state consistency |

Two commands leave the project untouched: `tack fetch [INPUT]` fills the
Git cache (the only other networked command), and `tack render --out DIR`
writes the rendered tree elsewhere — Markdown patches included, JSON
patches excluded.

Day to day:

- Hand-edited managed files are conflicts; `sync` refuses without
  `--force`.
- Files you add inside a managed directory are kept. A normal `sync`
  never deletes them; `tack sync --force` removes them when you want the
  directory to mirror its source exactly.
- Reports are aligned and colored on a terminal, plain when piped and
  under `NO_COLOR`; `tack show` content bytes are never decorated, so
  piping them reproduces the file exactly.

## Ownership and conflicts

`tack` classifies every file it encounters inside a managed destination:

| Category | Meaning | What `sync` does |
|---|---|---|
| **Managed** | planned and recorded in the manifest | nothing (clean) |
| **Adopted** | matches the plan but not yet recorded | records it in the manifest |
| **Locally added** | inside a managed directory, owned by neither the plan nor the manifest | keeps it; only `--force` removes it |
| **Hand-edited** | managed, but differs from the manifest | conflicts; refuses without `--force` |
| **Orphaned** | recorded for a dropped or moved output | removes it, unless hand-edited |
| **Removed upstream** | recorded, but its source dropped it | removes it, unless hand-edited |

Consequences worth internalizing:

- Adding a file inside a managed directory is safe. It is reported as
  `LOCAL` by `check` and `status`, and no normal sync will delete it.
- Removing a file upstream still cleans up the corresponding managed
  file on the next `sync` — unless you hand-edited it, in which case it
  becomes a conflict and the decision stays yours.
- `--force` is the one switch that overrides your judgment: it
  overwrites hand-edited managed files *and* removes locally added
  files.

### Failed syncs recover with `check` and a repeated `sync`

`sync` is atomic per file, not across the whole project. A failure
midway (a full disk, an unwritable directory) can leave the project
partially reconciled. The recovery model is simple and tested:

- Files already written are recognized as adopted or clean on the next
  run.
- `check` always reports the exact remaining work.
- The manifest is only rewritten after output mutations complete, so a
  failed run never records state it did not reach.
- Re-running `sync` converges without data loss or duplicate changes.
  A conflict never lets a hand-edited file be silently overwritten,
  with or without a failure.

No journal is needed: the manifest, the plan, and the working tree are
enough to describe any intermediate state precisely.

## Filesystem safety

Every path `tack` touches is project-relative and validated (`/`-separated,
no empty, `.`, or `..` components). One symlink policy governs all of
`check`, `status`, `sync`, `render`, and JSON patching:

- The project root (or a `render --out` destination) is the trust
  boundary. Below it, no read, write, or removal ever follows a
  symlinked path component; such paths fail loudly with actionable
  errors instead.
- Discovery inside managed directories never follows directory
  symlinks; symlinks and special files (FIFOs, sockets) found there are
  errors, never silent traversal targets.
- Writes are atomic per file (a sibling temporary file is renamed into
  place) and re-check path components immediately before the rename.
  Cleanup never removes files through — or removes — a symlink, and
  pruned directories are re-verified as real directories first.
- `tack.manifest` paths are validated at load time, so a hand-edited
  manifest cannot steer deletions outside the project.

Supported filesystem assumptions: local filesystems with POSIX
semantics (Linux, macOS). Path-replacement races between the component
re-check and the mutation are a documented residual window: they
require a local attacker racing your `sync`.

## Configuration

`tack` is configured by a `tack.json` file at the project root:

```json
{
  "version": 1,
  "patch": {
    "markdown": { "sourceFrontmatter": true, "frontmatter": {} },
    "json": []
  },
  "inputs": {
    "project": { "type": "local", "path": "." },
    "upstream": { "type": "git", "url": "https://example.com/project.git", "ref": "main" }
  },
  "outputs": {
    "guide": {
      "from": "upstream",
      "path": "docs/guide.md",
      "to": ".tack/guide.md",
      "patch": { "markdown": { "frontmatter": { "title": "Project guide" } } }
    }
  }
}
```

General rules:

- `path` is optional; omitting it selects the entire input.
- `to` is an exact project-relative destination.
- Source shape determines output shape: a file selection produces a file
  output, a directory selection mirrors the directory.
- Input and output names are stable identifiers, and duplicate names
  fail loudly instead of silently shadowing an entry.
- Unknown keys and invalid paths fail loudly.

### Markdown patches

Frontmatter is a `---`-delimited block of flat `key: scalar` pairs at the
top of a Markdown file. A file output patches the file itself; a directory
output must name its entry with `entryFile`, which must end in `.md`. Every
non-entry file is copied verbatim. A leading UTF-8 BOM and CRLF line
endings in the entry are normalized. `sourceFrontmatter` (default `true`)
keeps authored fields as the merge base; global frontmatter defaults merge
next, then per-output values, which override global keys. Without
`patch.markdown`, outputs are copied byte-for-byte.

### JSON patches

Each entry targets a project-relative file. Missing targets are created;
existing targets must contain valid JSON — an invalid target is never
overwritten. Merge semantics, in full:

- **Objects merge recursively.** Keys absent from the target are added;
  existing keys are merged by the same rules.
- **Arrays form a deterministic union**: target order first, then
  unseen patch entries. Global patches apply first, then per-output
  patches in output-name order.
- **Scalars are replaced.**
- **Local edits to patched values may be overwritten.** JSON targets
  are project-owned but deliberately carry no applied-state history,
  so `tack` cannot distinguish your edit from the previous patch result:
  the next `sync` writes the planned value. `check` makes this visible
  ahead of time — every changed value is reported as
  `mode: "loose" -> "strict"`, `list += 1`, and so on.
- **Changed targets are pretty-printed**, so a patched file's bytes are
  rewritten even when the merge only touches one key.
- Targets are never recorded in `tack.manifest`, never deleted, and may
  not overlap outputs or state files. Repeated `sync`s are idempotent
  and byte-stable.

## State files

- `tack.lock` — resolved inputs; written only by `tack update`.
- `tack.manifest` — owned outputs after Markdown patching; written only by
  `tack sync`. `tack fetch` changes neither file.

State-changing commands hold an advisory guard — one `update` or `sync`
per project at a time, and one fetch per cached repository — so
concurrent `tack` processes queue instead of interleaving writes. The
guard files are named `tack-guard-*`, live in the system temporary
directory, and release automatically when a process exits. Atomic writes
use a sibling temporary file named `.{name}.tack-tmp-<pid>` before the
rename into place.

## Inputs

- **Local inputs** select a directory of regular files. Relative paths
  resolve from the project root. Every local input is locked with a
  deterministic SHA-256 tree hash over sorted relative paths, file bytes,
  and executable bits; empty directories are ignored and symlinks are
  rejected. When a local input covers the project root, the tool's own
  writes (state files, output destinations, JSON patch targets) are
  excluded from the snapshot so the lock stays stable across `sync`.
- **Git inputs** use system Git: `ref` or `rev` resolves to a full
  commit, which is shallow-fetched (`--depth 1`) into a bare repository
  cache outside the project (`$TACK_CACHE_DIR`, else
  `$XDG_CACHE_HOME/tack`, else `$HOME/.cache/tack`; a temporary
  `tack-cache` directory is the fallback when no cache location can be
  determined), and read through `git ls-tree` and `git cat-file` without
  a checkout. Any URL system Git understands is accepted: `https://`,
  `ssh://`, scp-style `user@host:path`, and local paths. SSH runs in batch
  mode by default (`ssh -oBatchMode=yes` unless `GIT_SSH_COMMAND` is set),
  so keys must be non-interactive and host keys pre-trusted. Every fetched
  commit is pinned under `refs/tack/<rev>` in the cache, so garbage
  collection can never prune a locked input. The locked commit and tree
  identity are verified before every read. Symlinks and submodules are
  rejected.

## Platform support

`tack` supports **Linux and macOS**; CI runs the full offline gate on both.
Windows is not supported: the tool's ownership and executable-bit model
is Unix-shaped, and the test suite is Unix-only. On any other platform
the binary is untested and unsupported.

## Verification

```bash
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
```

The default test suite uses temporary directories and local Git
repositories only; it never touches the network. It includes adversarial
filesystem tests (`tests/filesystem_safety.rs`) and failure-injection
recovery tests (`tests/sync_recovery.rs`). On top of it, ignored network
smoke tests use the published repository as its own Git input and can
be run explicitly:

```bash
cargo test --test network_smoke -- --ignored
```

The smoke tests resolve their input URL from the checkout's `origin`
remote, so forks test themselves and each environment exercises its own
transport: SSH where the repository was cloned over SSH, HTTPS on CI
runners. When the origin is a GitHub SSH remote, the HTTPS form is
smoke-tested as well, so a local run covers both real transports. Tests
are skipped when the checkout has no `origin` remote.

Continuous integration runs both: the offline gate on every push and pull
request, and the network smoke tests in a separate job.

## License

MIT. See [LICENSE](LICENSE).
