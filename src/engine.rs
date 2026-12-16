//! Output reconciliation.
//!
//! The engine turns a validated configuration plus a fresh lock into a
//! [`Plan`]: the exact desired bytes of every owned output file, with
//! Markdown patches applied. Comparing the plan against the manifest and
//! the working tree yields a [`Report`] of clean files, pending writes,
//! hand-edit conflicts, extras, orphans, and pending JSON changes.
//! `check` renders the report read-only; `sync` executes it and rewrites
//! `am.manifest`. JSON patches are applied to project-owned targets
//! outside the manifest.

use anyhow::{Context as _, Result, bail, ensure};
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use crate::config::{Config, GlobalMarkdownPatch, Output, OutputMarkdownPatch};
use crate::fsx;
use crate::hash;
use crate::input::{self, Exclusions, Snapshot};
use crate::lock::LockFile;
use crate::manifest::{self, Manifest, ManifestOutput};
use crate::patch::{json as json_patch, markdown as markdown_patch};
use crate::paths::{join, strip_base};

/// Everything the engine needs about a project.
pub struct Prepared {
    /// Project root.
    pub root: PathBuf,
    /// Git cache root.
    pub cache_root: PathBuf,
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
    pub fn new(root: &Path, cache_root: &Path) -> Result<Prepared> {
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
                "no `{}` found in `{}`; run `am update`",
                crate::lock::LOCK_FILE,
                root.display()
            ),
        };
        if let Some(problem) = lock.staleness(&config) {
            bail!("stale lock: {problem}; run `am update`");
        }
        let exclusions = Exclusions::from_config(&config);
        Ok(Prepared {
            root: root.to_path_buf(),
            cache_root: cache_root.to_path_buf(),
            config,
            lock,
            exclusions,
        })
    }

    /// Materialize one input offline, with memoization.
    pub fn snapshot(&self, name: &str, cache: &mut BTreeMap<String, Snapshot>) -> Result<Snapshot> {
        if let Some(snapshot) = cache.get(name) {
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
            &self.cache_root,
        )?;
        cache.insert(name.to_string(), snapshot.clone());
        Ok(snapshot)
    }
}

/// One planned output file with its final destination and content.
#[derive(Debug, Clone)]
pub struct PlannedFile {
    /// Project-relative destination path.
    pub dest: String,
    /// Final content bytes (after Markdown patching, if any).
    pub content: Vec<u8>,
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
pub fn build_plan(prepared: &Prepared, cache: &mut BTreeMap<String, Snapshot>) -> Result<Plan> {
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
    cache: &mut BTreeMap<String, Snapshot>,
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
            Some(markdown) => markdown_patch::apply_patch(
                &file.bytes,
                markdown.source_frontmatter,
                markdown.global_frontmatter,
                markdown.per_output_frontmatter,
            )
            .with_context(|| format!("output `{name}` entry `{path}`"))?,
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
            markdown_patch::apply_patch(
                &file.bytes,
                markdown.source_frontmatter,
                markdown.global_frontmatter,
                markdown.per_output_frontmatter,
            )
            .with_context(|| format!("output `{name}` entry `{path}`"))?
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
    /// Remove the file: an extra inside a managed directory output, or a
    /// file of an orphaned output.
    Remove { reason: &'static str },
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
    /// Whether the project exactly matches the plan.
    pub fn is_clean(&self) -> bool {
        self.outputs
            .iter()
            .all(|output| output.files.iter().all(|file| file.action == Action::Clean))
            && self.orphans.is_empty()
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
fn disk_hash(root: &Path, dest: &str) -> Result<Option<String>> {
    Ok(fsx::read_optional(&root.join(dest))?
        .as_deref()
        .map(hash::content_id))
}

/// Walk the files that currently exist under a project-relative
/// directory destination.
fn walk_dest(root: &Path, to: &str) -> Result<Vec<String>> {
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
        if path.is_dir() {
            walk_dest_inner(&path, &rel, found)?;
        } else if path.is_file() {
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
        // own are extras and will be removed.
        if !output.is_file_output {
            let planned_dests: BTreeMap<&str, ()> = output
                .files
                .iter()
                .map(|file| (file.dest.as_str(), ()))
                .collect();
            for dest in walk_dest(root, &output.to)? {
                if !planned_dests.contains_key(dest.as_str()) {
                    files.push(FileReport {
                        dest: dest.clone(),
                        planned: None,
                        action: Action::Remove {
                            reason: "extra file inside a managed directory output",
                        },
                    });
                }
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
        if merged != existing.unwrap_or(Value::Null) {
            report.json.push(JsonReport {
                file,
                created,
                merged,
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

/// Execute a report: write planned content, remove extras and orphans,
/// apply JSON patches, and rewrite the manifest.
pub fn execute_sync(root: &Path, plan: &Plan, report: &Report, force: bool) -> Result<()> {
    let conflicts = report.conflicts();
    if !conflicts.is_empty() && !force {
        let list = conflicts
            .iter()
            .map(|(dest, reason)| format!("  {dest}: {reason}"))
            .collect::<Vec<_>>()
            .join("\n");
        bail!(
            "refusing to overwrite hand edits without --force:\n{list}\n\
             resolve the conflicts or run `am sync --force`"
        );
    }

    let mut written = 0usize;
    let mut removed = 0usize;

    for output_report in &report.outputs {
        for file in &output_report.files {
            match &file.action {
                Action::Write { .. } => {
                    let planned = file
                        .planned
                        .as_ref()
                        .expect("a write always has planned content");
                    fsx::write_atomic(
                        &root.join(&planned.dest),
                        &planned.content,
                        planned.executable,
                    )?;
                    written += 1;
                }
                Action::Remove { .. } => {
                    fsx::remove_file_and_prune(&root.join(&file.dest), root)?;
                    removed += 1;
                }
                Action::Conflict { .. } if force => {
                    if let Some(planned) = &file.planned {
                        fsx::write_atomic(
                            &root.join(&planned.dest),
                            &planned.content,
                            planned.executable,
                        )?;
                        written += 1;
                    } else {
                        fsx::remove_file_and_prune(&root.join(&file.dest), root)?;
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
                    fsx::remove_file_and_prune(&root.join(&file.dest), root)?;
                    removed += 1;
                }
                Action::Conflict { .. } if force => {
                    fsx::remove_file_and_prune(&root.join(&file.dest), root)?;
                    removed += 1;
                }
                Action::Conflict { .. } | Action::Adopt | Action::Clean | Action::Write { .. } => {}
            }
        }
    }

    let mut json_changed = 0usize;
    for pending in &report.json {
        let body = serde_json::to_string_pretty(&pending.merged)
            .with_context(|| format!("failed to serialize `{}`", pending.file))?;
        fsx::write_atomic(
            &root.join(&pending.file),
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

    let summary = if written + removed + json_changed == 0 {
        "everything up to date".to_string()
    } else {
        format!("wrote {written} file(s), removed {removed}, applied {json_changed} JSON change(s)")
    };
    println!("{summary}");

    Ok(())
}
