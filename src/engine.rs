//! Output reconciliation.
//!
//! The engine turns a validated configuration plus a fresh lock into a
//! [`Plan`]: the exact desired bytes of every owned output file, with
//! Markdown patches applied. Comparing the plan against the manifest and
//! the working tree yields a [`Report`] of clean files, pending writes,
//! hand-edit conflicts, upstream removals, locally added files, orphans,
//! and pending JSON changes. `check` renders the report read-only; `sync`
//! executes it and rewrites `.tack/tack.manifest`. JSON patches are applied to
//! project-owned targets outside the manifest.
//!
//! Every path below the project root follows the symlink policy in
//! [`crate::fsx`]: no read, write, or removal ever follows a symlinked
//! component below the project root.

use anyhow::{Context as _, Result, bail, ensure};
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::config::{Config, GlobalMarkdownPatch, Output, OutputMarkdownPatch};
use crate::fsx;
use crate::hash;
use crate::input::{self, Exclusions, SnapshotCache};
use crate::lock::LockFile;
use crate::manifest::{self, Manifest, ManifestOutput};
use crate::patch::{json as json_patch, markdown as markdown_patch};
use crate::paths::{join, strip_base};

/// Everything the engine needs about a project.
pub struct Prepared {
    /// Project root.
    pub root: PathBuf,
    /// Validated configuration.
    pub config: Config,
    /// Fresh lock.
    pub lock: LockFile,
    /// Local-input snapshot exclusions.
    pub exclusions: Exclusions,
}

impl Prepared {
    /// Load and validate the configuration, require a fresh lock, and
    /// compute exclusions. Offline: no network access.
    pub fn new(root: &Path) -> Result<Prepared> {
        let config = Config::load(root)?;
        crate::validate::validate_config(&config, root)?;
        let lock = match LockFile::load(root)? {
            Some(lock) => lock,
            // A project with no inputs needs no lock.
            None if config.inputs.is_empty() => LockFile {
                version: 1,
                inputs: crate::config::UniqueMap::new(),
            },
            None => bail!(
                "no `{}` found in `{}`; run `tack update`",
                crate::paths::LOCK_PATH,
                root.display()
            ),
        };
        if let Some(problem) = lock.staleness(&config) {
            bail!("stale lock: {problem}; run `tack update`");
        }
        let exclusions = Exclusions::from_config(&config);
        Ok(Prepared {
            root: root.to_path_buf(),
            config,
            lock,
            exclusions,
        })
    }

    /// Materialize one input offline, memoized by its locked identity.
    pub fn snapshot(&self, name: &str, cache: &mut SnapshotCache) -> Result<input::Snapshot> {
        if let Some(snapshot) = self
            .snapshot_key(name)?
            .and_then(|key| cache.snapshots.get(&key))
        {
            return Ok(snapshot.clone());
        }
        let input = self
            .config
            .inputs
            .get(name)
            .with_context(|| format!("unknown input `{name}`"))?;
        let locked = self
            .lock
            .inputs
            .get(name)
            .with_context(|| format!("input `{name}` is not locked"))?;
        let snapshot = input::materialize(
            &self.root,
            name,
            input,
            locked,
            &self.exclusions,
            &mut cache.validated_urls,
        )?;
        if let Some(key) = self.snapshot_key(name)? {
            cache.snapshots.insert(key, snapshot.clone());
        }
        Ok(snapshot)
    }

    /// The identity used to share a snapshot across input names.
    fn snapshot_key(&self, name: &str) -> Result<Option<input::SnapshotKey>> {
        let input = self
            .config
            .inputs
            .get(name)
            .with_context(|| format!("unknown input `{name}`"))?;
        let locked = self
            .lock
            .inputs
            .get(name)
            .with_context(|| format!("input `{name}` is not locked"))?;
        Ok(match (input, locked) {
            (
                crate::config::Input::Git { url, .. },
                crate::lock::LockedInput::Git { rev, tree, .. },
            ) => Some(input::SnapshotKey::Git {
                url: url.clone(),
                rev: rev.clone(),
                tree: tree.clone(),
            }),
            (
                crate::config::Input::Local { path },
                crate::lock::LockedInput::Local { tree, .. },
            ) => Some(input::SnapshotKey::Local {
                path: path.clone(),
                tree: tree.clone(),
            }),
            _ => None,
        })
    }
}

/// One planned output file with its final destination and content.
#[derive(Debug, Clone)]
pub struct PlannedFile {
    /// Project-relative destination path.
    pub dest: String,
    /// Final content bytes (after Markdown patching, if any).
    pub content: Arc<Vec<u8>>,
    /// `sha256:...` identifier of the content.
    pub hash: String,
    /// Whether the file is executable.
    pub executable: bool,
}

/// One planned output.
#[derive(Debug, Clone)]
pub struct PlannedOutput {
    /// Stable output name.
    pub name: String,
    /// Project-relative destination root.
    pub to: String,
    /// Whether the output owns a single file.
    pub is_file_output: bool,
    /// Planned files, in deterministic order.
    pub files: Vec<PlannedFile>,
}

/// The desired state of every output.
#[derive(Debug, Clone, Default)]
pub struct Plan {
    /// Planned outputs in output-name order.
    pub outputs: Vec<PlannedOutput>,
}

/// Effective Markdown options for one output: per-output values merged
/// over global defaults.
struct MarkdownOptions<'a> {
    source_frontmatter: bool,
    global_frontmatter: &'a BTreeMap<String, Value>,
    per_output_frontmatter: &'a BTreeMap<String, Value>,
}

/// The frontmatter map used when no global defaults are configured.
static EMPTY_FRONTMATTER: BTreeMap<String, Value> = BTreeMap::new();

impl<'a> MarkdownOptions<'a> {
    /// Resolve the effective options when the output opts in.
    fn resolve(
        output_markdown: &'a OutputMarkdownPatch,
        global: Option<&'a GlobalMarkdownPatch>,
    ) -> MarkdownOptions<'a> {
        match global {
            None => MarkdownOptions {
                source_frontmatter: output_markdown.source_frontmatter.unwrap_or(true),
                global_frontmatter: &EMPTY_FRONTMATTER,
                per_output_frontmatter: &output_markdown.frontmatter,
            },
            Some(global) => MarkdownOptions {
                source_frontmatter: output_markdown
                    .source_frontmatter
                    .or(global.source_frontmatter)
                    .unwrap_or(true),
                global_frontmatter: &global.frontmatter,
                per_output_frontmatter: &output_markdown.frontmatter,
            },
        }
    }
}

/// Compute the desired state of every output.
pub fn build_plan(prepared: &Prepared, cache: &mut SnapshotCache) -> Result<Plan> {
    let mut outputs = Vec::new();
    for (name, output) in prepared.config.outputs.iter() {
        outputs.push(plan_output(prepared, name, output, cache)?);
    }
    Ok(Plan { outputs })
}

/// Plan one output.
fn plan_output(
    prepared: &Prepared,
    name: &str,
    output: &Output,
    cache: &mut SnapshotCache,
) -> Result<PlannedOutput> {
    let snapshot = prepared.snapshot(&output.from, cache)?;
    let selection = snapshot
        .select(output.path.as_deref())
        .with_context(|| format!("output `{name}`"))?;
    let markdown = prepared
        .config
        .output_markdown(output)
        .map(|patch| MarkdownOptions::resolve(patch, prepared.config.patch.markdown.as_ref()));

    let mut files = Vec::new();
    if selection.is_file() {
        ensure!(
            output
                .path
                .as_deref()
                .is_some_and(|path| path.ends_with(".md"))
                || markdown.is_none(),
            "output `{name}` selects a non-`.md` file and cannot use `patch.markdown`"
        );
        if markdown.is_some() {
            ensure!(
                output_markdown_of(output).entry_file.is_none(),
                "output `{name}` is a file output and must not set `entryFile`"
            );
        }
        let (path, file) = selection
            .files
            .iter()
            .next()
            .expect("a file selection has exactly one file");
        let content = match markdown {
            Some(markdown) => Arc::new(
                markdown_patch::apply_patch(
                    &file.bytes,
                    markdown.source_frontmatter,
                    markdown.global_frontmatter,
                    markdown.per_output_frontmatter,
                )
                .with_context(|| format!("output `{name}` entry `{path}`"))?,
            ),
            None => file.bytes.clone(),
        };
        files.push(PlannedFile {
            dest: output.to.clone(),
            hash: hash::content_id(&content),
            content,
            executable: file.executable,
        });
        return Ok(PlannedOutput {
            name: name.to_string(),
            to: output.to.clone(),
            is_file_output: true,
            files,
        });
    }

    // Directory output.
    let base = output.path.as_deref();
    let entry: Option<String> = match &markdown {
        Some(_) => {
            let entry_file = output_markdown_of(output)
                .entry_file
                .as_deref()
                .with_context(|| {
                    format!(
                        "output `{name}` selects a directory and must name an `entryFile` \
                         for Markdown patching"
                    )
                })?;
            let entry_path = join(base, entry_file);
            ensure!(
                selection.files.contains_key(&entry_path),
                "output `{name}` entry file `{entry_file}` does not exist in the selection"
            );
            Some(entry_path)
        }
        None => None,
    };

    for (path, file) in &selection.files {
        let content = if entry.as_deref() == Some(path.as_str()) {
            let markdown = markdown.as_ref().expect("entry implies markdown");
            Arc::new(
                markdown_patch::apply_patch(
                    &file.bytes,
                    markdown.source_frontmatter,
                    markdown.global_frontmatter,
                    markdown.per_output_frontmatter,
                )
                .with_context(|| format!("output `{name}` entry `{path}`"))?,
            )
        } else {
            file.bytes.clone()
        };
        files.push(PlannedFile {
            dest: join(Some(&output.to), strip_base(base.unwrap_or(""), path)),
            hash: hash::content_id(&content),
            content,
            executable: file.executable,
        });
    }
    Ok(PlannedOutput {
        name: name.to_string(),
        to: output.to.clone(),
        is_file_output: false,
        files,
    })
}

/// Borrow the output's Markdown patch options, panicking when absent.
fn output_markdown_of(output: &Output) -> &OutputMarkdownPatch {
    output
        .patch
        .as_ref()
        .and_then(|patch| patch.markdown.as_ref())
        .expect("caller checked that Markdown patching is active")
}

/// Collect every JSON patch chunk, ordered per file: global chunks first,
/// then per-output chunks in output-name order.
pub fn json_targets(config: &Config) -> BTreeMap<String, Vec<Value>> {
    let mut targets: BTreeMap<String, Vec<Value>> = BTreeMap::new();
    for patch in &config.patch.json {
        targets
            .entry(patch.file.clone())
            .or_default()
            .push(patch.content.clone());
    }
    for output in config.outputs.values() {
        if let Some(patch) = &output.patch {
            for entry in &patch.json {
                targets
                    .entry(entry.file.clone())
                    .or_default()
                    .push(entry.content.clone());
            }
        }
    }
    targets
}

/// What must happen to one planned or discovered file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    /// Nothing to do.
    Clean,
    /// Nothing to write, but the manifest does not record the file yet.
    Adopt,
    /// Write the planned content.
    Write { reason: &'static str },
    /// Remove the file: one removed upstream but still recorded in the
    /// manifest, or a file of an orphaned output.
    Remove { reason: &'static str },
    /// A file inside a managed directory output that neither the plan
    /// nor the manifest owns. A normal `sync` keeps it; only `--force`
    /// removes it.
    Local { reason: &'static str },
    /// The working tree was hand-edited relative to the manifest.
    Conflict { reason: String },
}

/// One file of one output in the report.
#[derive(Debug, Clone)]
pub struct FileReport {
    /// Project-relative destination path.
    pub dest: String,
    /// The planned file, when the output still owns this destination.
    pub planned: Option<PlannedFile>,
    /// What must happen.
    pub action: Action,
}

/// One output in the report.
#[derive(Debug, Clone)]
pub struct OutputReport {
    /// Stable output name.
    pub name: String,
    /// Project-relative destination root.
    pub to: String,
    /// Whether the output owns a single file.
    pub is_file_output: bool,
    /// Per-file findings.
    pub files: Vec<FileReport>,
}

/// One orphaned output still recorded in the manifest.
#[derive(Debug, Clone)]
pub struct OrphanReport {
    /// The dropped output name.
    pub name: String,
    /// Its destination root.
    pub path: String,
    /// Per-file findings.
    pub files: Vec<FileReport>,
}

/// One pending JSON change.
#[derive(Debug, Clone)]
pub struct JsonReport {
    /// Project-relative target path.
    pub file: String,
    /// Whether the target will be created.
    pub created: bool,
    /// The merged content that `sync` will write.
    pub merged: Value,
    /// Short deterministic phrases describing every value the merge
    /// changes, such as `mode: "loose" -> "strict"` or `list += 1`,
    /// making local overwrites visible before they happen.
    pub changes: Vec<String>,
}

/// The difference between the plan, the manifest, and the working tree.
#[derive(Debug, Clone, Default)]
pub struct Report {
    /// Findings for configured outputs, in output-name order.
    pub outputs: Vec<OutputReport>,
    /// Findings for outputs dropped from the configuration.
    pub orphans: Vec<OrphanReport>,
    /// Pending JSON patch targets.
    pub json: Vec<JsonReport>,
}

impl Report {
    /// Whether a normal `sync` has nothing left to do. Locally added
    /// files do not count: `sync` keeps them, so they are reported but
    /// never gate the exit code.
    pub fn is_clean(&self) -> bool {
        self.outputs.iter().all(|output| {
            output
                .files
                .iter()
                .all(|file| matches!(file.action, Action::Clean | Action::Local { .. }))
        }) && self.orphans.is_empty()
            && self.json.is_empty()
    }

    /// Every conflict found, as `(destination, reason)` pairs.
    pub fn conflicts(&self) -> Vec<(String, String)> {
        let mut conflicts = Vec::new();
        for file in self
            .outputs
            .iter()
            .flat_map(|output| output.files.iter())
            .chain(self.orphans.iter().flat_map(|orphan| orphan.files.iter()))
        {
            if let Action::Conflict { reason } = &file.action {
                conflicts.push((file.dest.clone(), reason.clone()));
            }
        }
        conflicts
    }

    /// Locally added files inside managed directory outputs, as
    /// `(destination, reason)` pairs.
    pub fn locals(&self) -> Vec<(String, &'static str)> {
        let mut locals = Vec::new();
        for file in self.outputs.iter().flat_map(|output| output.files.iter()) {
            if let Action::Local { reason } = &file.action {
                locals.push((file.dest.clone(), *reason));
            }
        }
        locals
    }
}

/// Decide what must happen to one planned file.
fn classify_planned(want: &str, manifest_hash: Option<&str>, disk_hash: Option<&str>) -> Action {
    let disk_matches = disk_hash == Some(want);
    let manifest_matches = manifest_hash == Some(want);
    if disk_matches {
        if manifest_matches {
            Action::Clean
        } else {
            Action::Adopt
        }
    } else if manifest_matches {
        // The manifest already records the desired content, so the
        // working tree was hand-edited (or deleted).
        Action::Conflict {
            reason: if disk_hash.is_none() {
                "managed file was deleted".into()
            } else {
                "managed file was hand-edited".into()
            },
        }
    } else {
        match (manifest_hash, disk_hash) {
            (None, None) => Action::Write { reason: "new file" },
            (None, Some(_)) => Action::Conflict {
                reason: "unowned file at the destination differs from the plan".into(),
            },
            (Some(manifest_hash), disk_hash @ Some(_)) => {
                if disk_hash == Some(manifest_hash) {
                    Action::Write {
                        reason: "locked source or patch configuration changed",
                    }
                } else {
                    Action::Conflict {
                        reason: "managed file was hand-edited while its source also changed".into(),
                    }
                }
            }
            (Some(_), None) => Action::Conflict {
                reason: "managed file was deleted while its source also changed".into(),
            },
        }
    }
}

/// Hash of a file on disk, `None` when it does not exist.
///
/// Reading follows the symlink policy: no component of the
/// project-relative destination may be a symlink, so discovery can
/// never reach outside the project tree.
fn disk_hash(root: &Path, dest: &str) -> Result<Option<String>> {
    fsx::refuse_symlinks(root, dest, "managed file", true)?;
    Ok(fsx::read_optional(&root.join(dest))?
        .as_deref()
        .map(hash::content_id))
}

/// Walk the files that currently exist under a project-relative
/// directory destination.
///
/// The destination root must be a real directory below the project
/// root, and discovery never follows directory symlinks: a symlink or
/// special file inside a managed directory fails loudly instead of
/// becoming a traversal target.
fn walk_dest(root: &Path, to: &str) -> Result<Vec<String>> {
    fsx::refuse_symlinks(root, to, "output destination", true)?;
    let dir = root.join(to);
    if !dir.is_dir() {
        return Ok(Vec::new());
    }
    let mut found = Vec::new();
    walk_dest_inner(&dir, to, &mut found)?;
    found.sort();
    Ok(found)
}

fn walk_dest_inner(dir: &Path, prefix: &str, found: &mut Vec<String>) -> Result<()> {
    for entry in fsx::read_dir_sorted(dir)? {
        let name = entry.file_name().to_string_lossy().into_owned();
        let rel = format!("{prefix}/{name}");
        let path = entry.path();
        let file_type = entry
            .file_type()
            .with_context(|| format!("failed to inspect `{}`", path.display()))?;
        ensure!(
            !file_type.is_symlink(),
            "symlink `{rel}` found inside a managed directory output; \
             refusing to follow it — remove the link or reconfigure the output"
        );
        if file_type.is_dir() {
            walk_dest_inner(&path, &rel, found)?;
        } else {
            ensure!(
                file_type.is_file(),
                "special file `{rel}` found inside a managed directory output; \
                 refusing to manage it"
            );
            found.push(rel);
        }
    }
    Ok(())
}

/// Compare a plan with the manifest and the working tree.
pub fn diff(
    root: &Path,
    config: &Config,
    plan: &Plan,
    manifest: Option<&Manifest>,
) -> Result<Report> {
    let empty = Manifest::new();
    let manifest = manifest.unwrap_or(&empty);
    let manifest_outputs: BTreeMap<&str, &ManifestOutput> = manifest
        .iter()
        .map(|entry| (entry.output.as_str(), entry))
        .collect();

    let mut report = Report::default();

    for output in &plan.outputs {
        let manifest_entry = manifest_outputs.get(output.name.as_str());
        let manifest_files: BTreeMap<&str, &str> = manifest_entry
            .map(|entry| {
                entry
                    .files
                    .iter()
                    .map(|file| (file.path.as_str(), file.hash.as_str()))
                    .collect()
            })
            .unwrap_or_default();

        let mut files = Vec::new();
        for planned in &output.files {
            let action = classify_planned(
                &planned.hash,
                manifest_files.get(planned.dest.as_str()).copied(),
                disk_hash(root, &planned.dest)?.as_deref(),
            );
            files.push(FileReport {
                dest: planned.dest.clone(),
                planned: Some(planned.clone()),
                action,
            });
        }

        // Files inside a managed directory output that the plan does not
        // own split into two categories: files the manifest still records
        // were removed upstream and are removed by a normal `sync`, while
        // files absent from both the manifest and the plan are locally
        // added and are kept unless the caller forces cleanup.
        if !output.is_file_output {
            let planned_dests: BTreeMap<&str, ()> = output
                .files
                .iter()
                .map(|file| (file.dest.as_str(), ()))
                .collect();
            for dest in walk_dest(root, &output.to)? {
                if planned_dests.contains_key(dest.as_str()) {
                    continue;
                }
                let action = match manifest_files.get(dest.as_str()).copied() {
                    Some(manifest_hash) => match disk_hash(root, &dest)?.as_deref() {
                        Some(disk) if disk == manifest_hash => Action::Remove {
                            reason: "removed upstream",
                        },
                        Some(_) => Action::Conflict {
                            reason: "managed file was hand-edited before its source removed it"
                                .into(),
                        },
                        None => continue,
                    },
                    None => Action::Local {
                        reason: "locally added inside a managed directory output",
                    },
                };
                files.push(FileReport {
                    dest: dest.clone(),
                    planned: None,
                    action,
                });
            }
        }

        // A manifest entry whose recorded path no longer matches the
        // configured destination leaves the old destination orphaned.
        if let Some(entry) = manifest_entry
            && entry.path != output.to
        {
            report
                .orphans
                .push(orphan_of_old_path(root, output.name.as_str(), entry)?);
        }

        report.outputs.push(OutputReport {
            name: output.name.clone(),
            to: output.to.clone(),
            is_file_output: output.is_file_output,
            files,
        });
    }

    // Outputs dropped from the configuration entirely.
    for entry in manifest {
        if config.outputs.contains_key(&entry.output) {
            continue;
        }
        report
            .orphans
            .push(orphan_of_old_path(root, &entry.output, entry)?);
    }

    // Pending JSON changes.
    for (file, chunks) in json_targets(config) {
        fsx::refuse_symlinks(root, &file, "JSON patch target", true)?;
        let existing = match fsx::read_optional(&root.join(&file))? {
            Some(bytes) => Some(serde_json::from_slice::<Value>(&bytes).with_context(|| {
                format!(
                    "JSON patch target `{file}` does not contain valid JSON; \
                         refusing to overwrite it"
                )
            })?),
            None => None,
        };
        let created = existing.is_none();
        let merged = json_patch::apply_chunks(existing.clone(), &chunks)?;
        if merged != existing.clone().unwrap_or(Value::Null) {
            let changes = if created {
                Vec::new()
            } else {
                json_patch::describe_changes(existing.as_ref(), &merged)
            };
            report.json.push(JsonReport {
                file,
                created,
                merged,
                changes,
            });
        }
    }

    Ok(report)
}

/// Build the orphan findings for a manifest entry: files that still match
/// the manifest get removed, hand-edited files conflict, and files that
/// are already gone need nothing.
fn orphan_of_old_path(root: &Path, name: &str, entry: &ManifestOutput) -> Result<OrphanReport> {
    let mut files = Vec::new();
    for file in &entry.files {
        let on_disk = disk_hash(root, &file.path)?;
        let action = match on_disk.as_deref() {
            None => continue,
            Some(disk) if disk == file.hash => Action::Remove {
                reason: "dropped output",
            },
            Some(_) => Action::Conflict {
                reason: "dropped output was hand-edited".into(),
            },
        };
        files.push(FileReport {
            dest: file.path.clone(),
            planned: None,
            action,
        });
    }
    Ok(OrphanReport {
        name: name.to_string(),
        path: entry.path.clone(),
        files,
    })
}

/// What one `sync` changed.
#[derive(Debug, Clone, Copy, Default)]
pub struct SyncSummary {
    /// Managed files written.
    pub written: usize,
    /// Files removed: upstream removals, extras, orphans, and locally
    /// added files when `--force` is set.
    pub removed: usize,
    /// Locally added files kept because `--force` was not set.
    pub kept: usize,
    /// JSON patch targets rewritten.
    pub json_changed: usize,
}

/// Execute a report: write planned content, remove upstream removals
/// and orphans, keep locally added files unless forced, apply JSON
/// patches, and rewrite the manifest.
///
/// Conflicts must already have been resolved by the caller or forced;
/// conflict actions write or remove according to `force`. Every
/// mutation follows the symlink policy in [`crate::fsx`], and the
/// manifest is only rewritten after output mutations complete, so an
/// interrupted run leaves a state that `check` can still describe.
pub fn execute_sync(root: &Path, plan: &Plan, report: &Report, force: bool) -> Result<SyncSummary> {
    let mut written = 0usize;
    let mut removed = 0usize;
    let mut kept = 0usize;

    for output_report in &report.outputs {
        for file in &output_report.files {
            match &file.action {
                Action::Write { .. } => {
                    let planned = file
                        .planned
                        .as_ref()
                        .expect("a write always has planned content");
                    fsx::write_atomic_project_under(
                        root,
                        &planned.dest,
                        "managed file",
                        &planned.content,
                        planned.executable,
                    )?;
                    written += 1;
                }
                Action::Remove { .. } => {
                    fsx::remove_under(root, &file.dest, "managed file")?;
                    removed += 1;
                }
                Action::Local { .. } if force => {
                    fsx::remove_under(root, &file.dest, "locally added file")?;
                    removed += 1;
                }
                Action::Local { .. } => {
                    kept += 1;
                }
                Action::Conflict { .. } if force => {
                    if let Some(planned) = &file.planned {
                        fsx::write_atomic_project_under(
                            root,
                            &planned.dest,
                            "managed file",
                            &planned.content,
                            planned.executable,
                        )?;
                        written += 1;
                    } else {
                        fsx::remove_under(root, &file.dest, "managed file")?;
                        removed += 1;
                    }
                }
                Action::Adopt | Action::Clean | Action::Conflict { .. } => {}
            }
        }
    }

    for orphan in &report.orphans {
        for file in &orphan.files {
            match &file.action {
                Action::Remove { .. } => {
                    fsx::remove_under(root, &file.dest, "orphaned file")?;
                    removed += 1;
                }
                Action::Conflict { .. } if force => {
                    fsx::remove_under(root, &file.dest, "orphaned file")?;
                    removed += 1;
                }
                Action::Conflict { .. }
                | Action::Adopt
                | Action::Clean
                | Action::Write { .. }
                | Action::Local { .. } => {}
            }
        }
    }

    let mut json_changed = 0usize;
    for pending in &report.json {
        let body = serde_json::to_string_pretty(&pending.merged)
            .with_context(|| format!("failed to serialize `{}`", pending.file))?;
        fsx::write_atomic_project_under(
            root,
            &pending.file,
            "JSON patch target",
            format!("{body}\n").as_bytes(),
            false,
        )?;
        json_changed += 1;
    }

    let manifest: Manifest = plan
        .outputs
        .iter()
        .map(|output| ManifestOutput {
            output: output.name.clone(),
            path: output.to.clone(),
            files: output
                .files
                .iter()
                .map(|file| crate::manifest::ManifestFile {
                    path: file.dest.clone(),
                    hash: file.hash.clone(),
                    executable: file.executable,
                })
                .collect(),
        })
        .collect();
    manifest::save(root, &manifest)?;

    Ok(SyncSummary {
        written,
        removed,
        kept,
        json_changed,
    })
}
