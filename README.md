# am — Asset Manager

`am` manages pinned filesystem and Git inputs and reconciles them into exact
project-relative output paths. It supports verbatim copies, optional Markdown
frontmatter patches, and JSON merge patches.

## Why

Copies pulled out of other repositories drift: the next refresh clobbers
local fixes, nothing records what came from where, and "just copy it
again" is the whole strategy. `am` turns those copies into a pinned,
reconciled contract:

- **Provenance** — every input is locked to an exact state: a SHA-256
  tree hash for directories, a full commit for Git, recorded in
  `am.lock`.
- **Safe reconciliation** — `sync` writes exactly the planned bytes and
  refuses to clobber hand edits; `check` previews the same plan without
  writing anything.
- **Light patching** — stamp frontmatter on vendored docs or merge
  settings into project JSON, without maintaining a fork.

Typical uses:

- vendoring documentation or templates from an upstream repository;
- pinning generated assets to a release tag;
- distributing shared assets across projects — agent rules, skills, and
  prompts among them — where local tweaks stay protected as conflicts;
- keeping a mirror of trusted files in lockstep with their source.

## Build

```bash
cargo build
```

## Usage

Commands run against the project root: the nearest ancestor of the
working directory holding `am.json`. Set up once, then pin, preview,
apply:

```text
am init    write a starter am.json (once)
am update  resolve inputs, pin them in am.lock
am check   preview pending changes; exits 1 when anything is pending
am sync    apply them and record am.manifest
```

The rest is read-only inspection:

| Command | Purpose |
|---|---|
| `am ls` / `am ls INPUT[/PATH]` | configured outputs, or a browse of a locked input |
| `am show [--rendered] OUTPUT` | an output's source, or its patched form |
| `am status` | lock, manifest, and output health at a glance |
| `am validate` | configuration and state consistency |

Two commands leave the project untouched: `am fetch [INPUT]` fills the
Git cache (the only other networked command), and `am render --out DIR`
writes the rendered tree elsewhere — Markdown patches included, JSON
patches excluded.

Day to day:

- Hand-edited managed files are conflicts; `sync` refuses without
  `--force`.
- Reports are aligned and colored on a terminal, plain when piped and
  under `NO_COLOR`; `am show` content bytes are never decorated, so
  piping them reproduces the file exactly.

## Configuration

`am` is configured by an `am.json` file at the project root:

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
      "to": ".am/guide.md",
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
existing targets must contain valid JSON. Objects merge recursively,
arrays form a deterministic union, and scalars are replaced. Global
patches apply first, then per-output patches in output-name order. Targets
are never recorded in `am.manifest`, never deleted, and may not overlap
outputs or state files.

## State files

- `am.lock` — resolved inputs; written only by `am update`.
- `am.manifest` — owned outputs after Markdown patching; written only by
  `am sync`. `am fetch` changes neither file.

State-changing commands hold an advisory guard — one `update` or `sync`
per project at a time, and one fetch per cached repository — so
concurrent `am` processes queue instead of interleaving writes. The
guard files live in the system temporary directory and release
automatically when a process exits.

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
  cache outside the project (`$AM_CACHE_DIR`, else the XDG cache), and
  read through `git ls-tree` and `git cat-file` without a checkout. Any
  URL system Git understands is accepted: `https://`, `ssh://`,
  scp-style `user@host:path`, and local paths. SSH runs in batch mode by
  default (`ssh -oBatchMode=yes` unless `GIT_SSH_COMMAND` is set), so
  keys must be non-interactive and host keys pre-trusted. Every fetched
  commit is pinned under `refs/am/<rev>` in the cache, so garbage
  collection can never prune a locked input. The locked commit and tree
  identity are verified before every read. Symlinks and submodules are
  rejected.

## Verification

```bash
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
```

The default test suite uses temporary directories and local Git repositories
only; it never touches the network. On top of it, ignored network smoke
tests use the published repository as its own Git input and can be run
explicitly:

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
