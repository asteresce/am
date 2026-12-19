//! Command implementations.
//!
//! Every command operates on a project root containing `tack.json`. Only
//! `update` and `fetch` may access the network; everything else works
//! offline from the lock and the project-local `.tack/cache` repositories.

use anyhow::{Context as _, Result, bail, ensure};
use std::collections::{BTreeMap, BTreeSet};
use std::io::Write as _;
use std::path::{Path, PathBuf};

use crate::cli::{CacheCommand, Command};
use crate::config::{CONFIG_FILE, Config};
use crate::engine::{self, Prepared};
use crate::input::{self, Exclusions, SnapshotCache, git, local};
use crate::lock::{LockFile, LockedInput};
use crate::manifest;
use crate::ui;

/// Runtime options shared by every command.
pub struct Options {
    /// Project root: the directory containing `tack.json`.
    pub root: PathBuf,
    /// Color decision for standard output.
    pub palette: ui::Palette,
}

/// Find the project root: the nearest ancestor of `start` containing
/// `tack.json`.
pub fn find_root(start: &Path) -> Result<PathBuf> {
    let mut current = Some(start);
    while let Some(dir) = current {
        if dir.join(CONFIG_FILE).is_file() {
            return Ok(dir.to_path_buf());
        }
        current = dir.parent();
    }
    bail!(
        "no `{CONFIG_FILE}` found in `{}` or any of its parents; run `tack init`",
        start.display()
    );
}

/// Execute one command, returning the process exit code.
pub fn execute(command: Command, options: &Options) -> Result<i32> {
    match command {
        Command::Init => init(options),
        Command::Update { input } => update(options, input.as_deref()),
        Command::Fetch { input } => fetch(options, input.as_deref()),
        Command::Ls { target } => ls(options, target.as_deref()),
        Command::Show { rendered, output } => show(options, rendered, &output),
        Command::Validate => validate(options),
        Command::Check => check(options),
        Command::Status => status(options),
        Command::Render { out } => render(options, &out),
        Command::Sync { force } => sync(options, force),
        Command::Cache { command } => cache_command(options, command),
    }
}

/// Load and validate the configuration of a project.
fn load_config(root: &Path) -> Result<Config> {
    let config = Config::load(root)?;
    crate::validate::validate_config(&config, root)?;
    Ok(config)
}

/// Require a lock that exactly mirrors the current configuration.
fn fresh_lock(root: &Path, config: &Config) -> Result<LockFile> {
    let lock = LockFile::load(root)?.with_context(|| {
        format!(
            "no `{}` yet; run `tack update` first",
            crate::paths::LOCK_PATH
        )
    })?;
    if let Some(problem) = lock.staleness(config) {
        bail!("stale lock: {problem}; run `tack update`");
    }
    Ok(lock)
}

/// `tack init`: create a starter configuration and reserved-tree ignore file.
fn init(options: &Options) -> Result<i32> {
    let root = &options.root;
    let _guard = crate::guard::Guard::project(root)?;
    let path = Config::path(root);
    match std::fs::symlink_metadata(&path) {
        Ok(_) => bail!(
            "`{}` already exists; refusing to overwrite it",
            path.display()
        ),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => {
            return Err(err).with_context(|| format!("failed to inspect `{}`", path.display()));
        }
    }
    // Validate and create the reserved directory before writing either file.
    // A symlinked `.tack` is never an acceptable initialization target.
    crate::fsx::ensure_real_dir(root, crate::paths::TACK_DIR, "state directory")?;
    let template = r#"{
  "version": 1,
  "patch": {
    "json": []
  },
  "inputs": {},
  "outputs": {}
}
"#;
    let ignore_path = root.join(crate::paths::GITIGNORE_PATH);
    let created_ignore = match std::fs::symlink_metadata(&ignore_path) {
        Ok(meta) => {
            ensure!(
                meta.is_file() && !meta.is_symlink(),
                "`{}` must be a regular file, not a symlink or directory",
                ignore_path.display()
            );
            false
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => true,
        Err(err) => {
            return Err(err)
                .with_context(|| format!("failed to inspect `{}`", ignore_path.display()));
        }
    };
    if created_ignore {
        crate::fsx::write_atomic_state_under(
            root,
            crate::paths::GITIGNORE_PATH,
            "cache ignore file",
            b"/cache/\n/.*.tack-tmp-*\n",
        )?;
        println!("created `{}`", ignore_path.display());
    }

    // Write the configuration last: an invalid or unwritable ignore path must
    // not leave a config that makes a retry refuse to overwrite it.
    crate::fsx::write_atomic_project_under(
        root,
        CONFIG_FILE,
        "configuration",
        template.as_bytes(),
        false,
    )?;
    println!("created `{}`", path.display());
    Ok(0)
}

/// One distinct Git resolution/fetch request.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum GitSelector {
    /// A named ref to resolve.
    Ref(String),
    /// An explicit full commit hash.
    Rev(String),
}

/// Ensure one exact Git target is cached, validating each repository at most
/// once during the resolution phase of an update.
fn ensure_git_target(
    root: &Path,
    url: &str,
    target: &str,
    validated_urls: &mut BTreeSet<String>,
) -> Result<bool> {
    let git_dir = git::repo_dir(root, url);
    crate::cache::check_repo_path(root, url)?;
    if validated_urls.contains(url) {
        if git::has_commit_unchecked(&git_dir, target)? {
            return Ok(false);
        }
        git::fetch_validated(&git_dir, url, target)?;
        return Ok(true);
    }
    git::ensure_repo(&git_dir)?;
    validated_urls.insert(url.to_string());
    if git::has_commit_unchecked(&git_dir, target)? {
        Ok(false)
    } else {
        git::fetch_validated(&git_dir, url, target)?;
        Ok(true)
    }
}

/// `tack update [INPUT]`: resolve inputs, save the lock, then reconcile the
/// complete project cache against that lock.
fn update(options: &Options, input: Option<&str>) -> Result<i32> {
    let root = &options.root;
    let _guard = crate::guard::Guard::project(root)?;
    // The project guard ensures no other state-changing command owns a live
    // temporary. Remove only regular files left by an interrupted atomic
    // write; links and unexpected file types fail loudly.
    crate::fsx::cleanup_atomic_temporaries(root, crate::paths::TACK_DIR, "state directory")?;
    let config = load_config(root)?;
    let existing = LockFile::load(root)?;
    let names: Vec<String> = match input {
        None => config.inputs.keys().cloned().collect(),
        Some(name) => {
            ensure!(config.inputs.contains_key(name), "unknown input `{name}`");
            if existing.is_none() {
                bail!(
                    "no `{}` yet; run `tack update` without arguments first",
                    crate::paths::LOCK_PATH
                );
            }
            vec![name.to_string()]
        }
    };

    let mut locked: crate::config::UniqueMap<String, LockedInput> =
        existing.map(|lock| lock.inputs).unwrap_or_default();
    locked.retain(|name, _| config.inputs.contains_key(name));

    let exclusions = Exclusions::from_config(&config);
    let mut git_work: BTreeMap<(String, GitSelector), Vec<String>> = BTreeMap::new();
    for name in &names {
        let input = &config.inputs[name];
        match input {
            crate::config::Input::Local { path } => {
                let (absolute, project_rel) = input::resolve_local(root, path);
                let snapshot = local::materialize(&absolute, project_rel.as_deref(), &exclusions)
                    .with_context(|| format!("input `{name}`"))?;
                locked.insert(
                    name.clone(),
                    LockedInput::Local {
                        path: path.clone(),
                        tree: snapshot.tree,
                    },
                );
            }
            crate::config::Input::Git { url, git_ref, rev } => {
                let selector = match (git_ref, rev) {
                    (Some(git_ref), None) => GitSelector::Ref(git_ref.clone()),
                    (None, Some(rev)) => GitSelector::Rev(rev.clone()),
                    _ => bail!("git inputs must specify exactly one of `ref` or `rev`"),
                };
                git_work
                    .entry((url.clone(), selector))
                    .or_default()
                    .push(name.clone());
            }
        }
    }

    // Resolve and fetch each distinct URL/target only once. If the resolved
    // object is already cached, derive its commit locally and avoid a fetch.
    let mut validated_urls = BTreeSet::new();
    for ((url, selector), request_names) in git_work {
        let (target, explicit_rev) = match selector {
            GitSelector::Ref(git_ref) => (git::resolve_ref(&url, &git_ref)?, false),
            GitSelector::Rev(rev) => (rev, true),
        };
        let fetched = ensure_git_target(root, &url, &target, &mut validated_urls)?;
        let git_dir = git::repo_dir(root, &url);
        let commit = if fetched {
            git::fetched_commit_unchecked(&git_dir)?
        } else {
            git::rev_parse_unchecked(&git_dir, &format!("{target}^{{commit}}"))?
        };
        if explicit_rev {
            ensure!(
                commit.eq_ignore_ascii_case(&target),
                "fetching `{target}` from `{url}` produced commit `{commit}`"
            );
        }
        let tree = git::commit_tree_unchecked(&git_dir, &commit)?;
        for name in request_names {
            let crate::config::Input::Git { git_ref, .. } = &config.inputs[&name] else {
                unreachable!("Git work only contains Git inputs");
            };
            locked.insert(
                name,
                LockedInput::Git {
                    url: url.clone(),
                    git_ref: git_ref.clone(),
                    rev: commit.clone(),
                    tree: format!("{}{tree}", git::TREE_PREFIX),
                },
            );
        }
    }

    let lock = LockFile {
        version: 1,
        inputs: locked,
    };
    if let Some(problem) = lock.staleness(&config) {
        bail!("update produced an inconsistent lock: {problem}");
    }
    // A partial update retains the other locked inputs. On a fresh clone or
    // worktree their objects may not exist yet, so fetch every missing commit
    // in the complete new lock before making that lock durable. Unselected
    // refs are never re-resolved.
    let mut ensured = BTreeSet::new();
    for (name, input) in lock.inputs.iter() {
        let LockedInput::Git { url, rev, tree, .. } = input else {
            continue;
        };
        if !ensured.insert((url.clone(), rev.clone(), tree.clone())) {
            continue;
        }
        let git_dir = git::repo_dir(root, url);
        crate::cache::check_repo_path(root, url)?;
        if validated_urls.contains(url) {
            if !git::has_commit_unchecked(&git_dir, rev)? {
                git::fetch_validated(&git_dir, url, rev)
                    .with_context(|| format!("input `{name}`"))?;
            }
        } else {
            ensure_git_target(root, url, rev, &mut validated_urls)
                .with_context(|| format!("input `{name}`"))?;
        }
        git::verify_commit_unchecked(&git_dir, rev, tree)
            .with_context(|| format!("input `{name}` lock verification failed"))?;
    }
    // The lock is the source of truth. Save it only after every required
    // object is present, then make the new pins durable before removing any
    // old cache data.
    lock.save(root)?;
    crate::cache::reconcile(root, &lock)?;
    println!(
        "locked {} input(s) into `{}`",
        names.len(),
        crate::paths::LOCK_PATH
    );
    Ok(0)
}

/// `tack fetch [INPUT]`: populate locked Git inputs without changing state
/// files or destructively reconciling the cache.
fn fetch(options: &Options, input: Option<&str>) -> Result<i32> {
    let root = &options.root;
    let _guard = crate::guard::Guard::project(root)?;
    let config = load_config(root)?;
    let names: Vec<String> = match input {
        None => config.inputs.keys().cloned().collect(),
        Some(name) => {
            ensure!(config.inputs.contains_key(name), "unknown input `{name}`");
            vec![name.to_string()]
        }
    };
    let lock = fresh_lock(root, &config)?;
    let exclusions = Exclusions::from_config(&config);
    for name in &names {
        let input = &config.inputs[name];
        let locked = lock
            .inputs
            .get(name)
            .with_context(|| format!("input `{name}` is not locked"))?;
        if let (crate::config::Input::Local { path }, LockedInput::Local { tree, .. }) =
            (input, locked)
        {
            let (absolute, project_rel) = input::resolve_local(root, path);
            let snapshot = local::materialize(&absolute, project_rel.as_deref(), &exclusions)
                .with_context(|| format!("input `{name}`"))?;
            ensure!(
                snapshot.tree == *tree,
                "local input `{name}` changed since it was locked (locked {tree}, found {}); \
                 run `tack update`",
                snapshot.tree
            );
        }
    }
    let names: BTreeSet<String> = names.into_iter().collect();
    crate::cache::fetch_locked(root, &lock, &names)?;
    println!("verified {} input(s)", names.len());
    Ok(0)
}

/// `tack ls`: list configured outputs, or browse a materialized input as
/// `INPUT[/PATH]`.
fn ls(options: &Options, target: Option<&str>) -> Result<i32> {
    let root = &options.root;
    let _guard = crate::guard::Guard::project_shared(root)?;
    let config = load_config(root)?;
    match target {
        None => {
            print!("{}", ui::render_outputs(&config, &options.palette));
            Ok(0)
        }
        Some(spec) => {
            let (input_name, sub) = match spec.split_once('/') {
                Some((input_name, sub)) => (input_name, Some(sub)),
                None => (spec, None),
            };
            ensure!(
                config.inputs.contains_key(input_name),
                "unknown input `{input_name}`"
            );
            let prepared = Prepared::new(root)?;
            let mut snapshots = SnapshotCache::new();
            let snapshot = prepared.snapshot(input_name, &mut snapshots)?;
            let selection = snapshot.select(sub)?;
            print!(
                "{}",
                ui::render_children(&selection.files, sub, &options.palette)
            );
            Ok(0)
        }
    }
}

/// `tack show [--rendered] OUTPUT`: show source bytes or patched output
/// bytes; directory shapes list their contents.
fn show(options: &Options, rendered: bool, output_name: &str) -> Result<i32> {
    let root = &options.root;
    let _guard = crate::guard::Guard::project_shared(root)?;
    let config = load_config(root)?;
    ensure!(
        config.outputs.contains_key(output_name),
        "unknown output `{output_name}`"
    );
    let prepared = Prepared::new(root)?;
    let mut snapshots = SnapshotCache::new();

    if rendered {
        let plan = engine::build_plan(&prepared, &mut snapshots)?;
        let planned = plan
            .outputs
            .iter()
            .find(|output| output.name == output_name)
            .with_context(|| format!("output `{output_name}`"))?;
        if planned.is_file_output {
            let file = &planned.files[0];
            // Content bytes are sacred: never decorated.
            std::io::stdout()
                .write_all(&file.content)
                .context("failed to write to stdout")?;
        } else {
            let rows: Vec<(String, usize, bool)> = planned
                .files
                .iter()
                .map(|file| (file.dest.clone(), file.content.len(), file.executable))
                .collect();
            print!("{}", ui::render_listing(&rows, &options.palette));
        }
        return Ok(0);
    }

    let output = &config.outputs[output_name];
    let snapshot = prepared.snapshot(&output.from, &mut snapshots)?;
    let selection = snapshot
        .select(output.path.as_deref())
        .with_context(|| format!("output `{output_name}`"))?;
    if selection.is_file() {
        let file = selection
            .files
            .values()
            .next()
            .expect("a file selection has exactly one file");
        // Content bytes are sacred: never decorated.
        std::io::stdout()
            .write_all(&file.bytes)
            .context("failed to write to stdout")?;
    } else {
        print!(
            "{}",
            ui::render_children(&selection.files, output.path.as_deref(), &options.palette)
        );
    }
    Ok(0)
}

/// `tack validate`: check the configuration, the lock, and that every
/// input can be materialized offline.
fn validate(options: &Options) -> Result<i32> {
    let root = &options.root;
    let _guard = crate::guard::Guard::project_shared(root)?;
    let config = load_config(root)?;
    manifest::load(root)?; // parse errors surface here
    if config.inputs.is_empty() {
        println!("configuration valid · no inputs configured");
        return Ok(0);
    }
    let prepared = Prepared::new(root)?;
    let mut snapshots = SnapshotCache::new();
    for name in prepared.config.inputs.keys() {
        prepared
            .snapshot(name, &mut snapshots)
            .with_context(|| format!("input `{name}` cannot be materialized offline"))?;
    }
    println!(
        "configuration valid · {} input(s) fresh · {} output(s)",
        prepared.config.inputs.len(),
        prepared.config.outputs.len()
    );
    Ok(0)
}

/// `tack check`: report pending changes without writing anything.
fn check(options: &Options) -> Result<i32> {
    let root = &options.root;
    let _guard = crate::guard::Guard::project_shared(root)?;
    let prepared = Prepared::new(root)?;
    let mut snapshots = SnapshotCache::new();
    let plan = engine::build_plan(&prepared, &mut snapshots)?;
    let manifest = manifest::load(root)?;
    let report = engine::diff(root, &prepared.config, &plan, manifest.as_ref())?;
    print!("{}", ui::render_check(&report, &options.palette));
    Ok(if report.is_clean() { 0 } else { 1 })
}

/// `tack status`: summarize lock, manifest, and output state.
fn status(options: &Options) -> Result<i32> {
    let root = &options.root;
    let _guard = crate::guard::Guard::project_shared(root)?;
    let config = load_config(root)?;
    let lock = LockFile::load(root)?;
    let lock_view = match &lock {
        None => ui::LockView::Missing,
        Some(lock) => match lock.staleness(&config) {
            None => ui::LockView::Fresh(lock.inputs.len()),
            Some(problem) => ui::LockView::Stale(problem),
        },
    };
    let manifest_count = manifest::load(root)?.map(|manifest| manifest.len());
    let outputs_view = match &lock_view {
        ui::LockView::Fresh(_) => {
            match Prepared::new(root).and_then(|prepared| {
                let mut snapshots = SnapshotCache::new();
                let plan = engine::build_plan(&prepared, &mut snapshots)?;
                let manifest = manifest::load(root)?;
                engine::diff(root, &prepared.config, &plan, manifest.as_ref())
            }) {
                Ok(report) => {
                    let mut clean = 0;
                    let mut pending = 0;
                    let mut conflicts = 0;
                    for output in &report.outputs {
                        let has_conflict = output
                            .files
                            .iter()
                            .any(|file| matches!(file.action, engine::Action::Conflict { .. }));
                        // Pending means `sync` still has work: writes, adoptions,
                        // or upstream removals. Locally added files are kept,
                        // so they never mark an output pending.
                        let has_work = output.files.iter().any(|file| {
                            matches!(
                                file.action,
                                engine::Action::Write { .. }
                                    | engine::Action::Adopt
                                    | engine::Action::Remove { .. }
                            )
                        });
                        if has_conflict {
                            conflicts += 1;
                        } else if has_work {
                            pending += 1;
                        } else {
                            clean += 1;
                        }
                    }
                    ui::OutputsView::Counts {
                        clean,
                        pending,
                        conflicts,
                        orphans: report.orphans.len(),
                        json: report.json.len(),
                        local: report.locals().len(),
                    }
                }
                Err(err) => ui::OutputsView::Unknown(format!("{err:#}")),
            }
        }
        _ => ui::OutputsView::Unknown("lock is not fresh — run `tack update`".into()),
    };
    let data = ui::StatusData {
        root: root.clone(),
        lock: lock_view,
        manifest: manifest_count,
        outputs: outputs_view,
    };
    print!("{}", ui::render_status(&data, &options.palette));
    Ok(0)
}

/// Refuse render destinations inside the reserved `.tack/` tree, including
/// paths that reach it through `..` or symlinked ancestors.
fn ensure_render_outside_tack(root: &Path, out: &Path) -> Result<()> {
    let absolute = if out.is_absolute() {
        out.to_path_buf()
    } else {
        std::env::current_dir()
            .context("failed to determine the working directory")?
            .join(out)
    };
    let lexical = crate::paths::normalize_absolute(&absolute);
    let tack_lexical = crate::paths::normalize_absolute(&crate::paths::tack_dir(root));
    ensure!(
        !lexical.starts_with(&tack_lexical),
        "render destination `{}` may not be inside the reserved `.tack/` tree",
        out.display()
    );
    let resolved = crate::fsx::canonicalize_allow_missing(out)?;
    let tack = crate::fsx::canonicalize_allow_missing(&crate::paths::tack_dir(root))?;
    ensure!(
        !resolved.starts_with(&tack),
        "render destination `{}` may not be inside the reserved `.tack/` tree",
        out.display()
    );
    Ok(())
}

/// `tack render --out DIR`: write the rendered tree without touching the
/// project. JSON patches are excluded because they merge into
/// project-owned files rather than owned outputs. The destination
/// directory is the trust boundary: no component below it may be a
/// symlink.
fn render(options: &Options, out: &Path) -> Result<i32> {
    let root = &options.root;
    let _guard = crate::guard::Guard::project_shared(root)?;
    ensure_render_outside_tack(root, out)?;
    let prepared = Prepared::new(root)?;
    let mut snapshots = SnapshotCache::new();
    let plan = engine::build_plan(&prepared, &mut snapshots)?;
    std::fs::create_dir_all(out)
        .with_context(|| format!("failed to create `{}`", out.display()))?;
    let mut rendered = 0usize;
    for output in &plan.outputs {
        for file in &output.files {
            crate::fsx::refuse_symlinks(out, &file.dest, "render destination", true)?;
            crate::fsx::write_atomic_under(
                out,
                &file.dest,
                "render destination",
                &file.content,
                file.executable,
            )?;
            rendered += 1;
        }
    }
    println!("rendered {rendered} file(s) into `{}`", out.display());
    Ok(0)
}

/// `tack sync [--force]`: apply pending changes and rewrite the manifest.
fn sync(options: &Options, force: bool) -> Result<i32> {
    let root = &options.root;
    let _guard = crate::guard::Guard::project(root)?;
    let prepared = Prepared::new(root)?;
    let mut snapshots = SnapshotCache::new();
    let plan = engine::build_plan(&prepared, &mut snapshots)?;
    let manifest = manifest::load(root)?;
    let report = engine::diff(root, &prepared.config, &plan, manifest.as_ref())?;

    let conflicts = report.conflicts();
    if !conflicts.is_empty() && !force {
        bail!("{}", ui::render_conflicts(&conflicts));
    }

    let summary = engine::execute_sync(root, &plan, &report, force)?;
    print!("{}", ui::render_sync_summary(&summary, &options.palette));
    Ok(0)
}

/// Dispatch `tack cache` inspection and maintenance commands.
fn cache_command(options: &Options, command: CacheCommand) -> Result<i32> {
    match command {
        CacheCommand::Ls => cache_ls(options),
        CacheCommand::Show { input } => cache_show(options, &input),
        CacheCommand::Path { input } => cache_path(options, &input),
        CacheCommand::Gc => cache_gc(options),
        CacheCommand::Prune { dry_run, apply } => cache_prune(options, apply && !dry_run),
    }
}

/// Format a repository's pins once for grouped cache output.
fn format_pins(repo: &crate::cache::RepositoryInspection) -> String {
    if repo.pins.is_empty() {
        return "-".to_string();
    }
    repo.pins
        .iter()
        .map(|(name, object)| {
            format!(
                "{}={object}",
                name.strip_prefix("refs/tack/").unwrap_or(name)
            )
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// `tack cache ls`: active inputs grouped by repository, plus orphans.
fn cache_ls(options: &Options) -> Result<i32> {
    let root = &options.root;
    let _guard = crate::guard::Guard::project_shared(root)?;
    let config = load_config(root)?;
    let lock = fresh_lock(root, &config)?;
    let inspection = crate::cache::inspect(root, &lock)?;
    if inspection.inputs.is_empty() && inspection.repositories.is_empty() {
        println!("cache empty");
        return Ok(0);
    }

    let mut printed = std::collections::BTreeSet::new();
    for repo in inspection.repositories.iter().filter(|repo| repo.active) {
        let inputs: Vec<_> = inspection
            .inputs
            .iter()
            .filter(|input| input.path == repo.path)
            .collect();
        if inputs.is_empty() {
            continue;
        }
        printed.insert(repo.path.clone());
        println!("repo  {}  {}", repo.hash, ui::human_size(repo.size));
        println!("  path  {}", repo.path.display());
        println!("  pins  {}", format_pins(repo));
        for input in inputs {
            println!(
                "  input  {}  {}  {}  {}",
                input.name,
                input.health.as_str(),
                input.rev,
                crate::cache::redact_url(&input.url)
            );
            println!("    tree  {}", input.tree);
        }
    }
    for input in &inspection.inputs {
        if printed.contains(&input.path) {
            continue;
        }
        println!(
            "input  {}  {}  {}  {}  {}",
            input.name,
            input.health.as_str(),
            input.rev,
            crate::cache::redact_url(&input.url),
            ui::human_size(input.size)
        );
        println!("  path  {}", input.path.display());
        println!("  tree  {}", input.tree);
    }
    for repo in inspection.repositories.iter().filter(|repo| !repo.active) {
        println!(
            "orphan  {}  {}  refs: {}",
            repo.hash,
            ui::human_size(repo.size),
            format_pins(repo)
        );
        println!("  path  {}", repo.path.display());
    }
    Ok(0)
}

/// `tack cache show INPUT`: detailed state for one locked Git input.
fn cache_show(options: &Options, input: &str) -> Result<i32> {
    let root = &options.root;
    let _guard = crate::guard::Guard::project_shared(root)?;
    let config = load_config(root)?;
    ensure!(config.inputs.contains_key(input), "unknown input `{input}`");
    crate::cache::input_path(root, &config, input)?;
    let lock = fresh_lock(root, &config)?;
    let (found, repo) = crate::cache::inspect_input(root, &lock, input)?;
    let pin = format!("refs/tack/{}", found.rev);
    let pinned = repo
        .as_ref()
        .is_some_and(|repo| repo.pins.get(&pin).map(String::as_str) == Some(found.rev.as_str()));
    let pins = repo
        .as_ref()
        .map(format_pins)
        .unwrap_or_else(|| "-".to_string());
    println!("input      {input}");
    println!("url        {}", crate::cache::redact_url(&found.url));
    println!("health     {}", found.health.as_str());
    println!("repository {}", found.path.display());
    println!("size       {}", ui::human_size(found.size));
    println!("commit     {}", found.rev);
    println!("tree       {}", found.tree);
    println!("pin        {}", if pinned { "present" } else { "missing" });
    println!("pins       {pins}");
    Ok(0)
}

/// `tack cache path INPUT`: print the exact project-local repository path.
fn cache_path(options: &Options, input: &str) -> Result<i32> {
    let config = load_config(&options.root)?;
    let path = crate::cache::input_path(&options.root, &config, input)?;
    println!("{}", path.display());
    Ok(0)
}

/// `tack cache gc`: object GC only; never delete refs or repositories.
fn cache_gc(options: &Options) -> Result<i32> {
    let root = &options.root;
    let _guard = crate::guard::Guard::project(root)?;
    let config = load_config(root)?;
    let lock = fresh_lock(root, &config)?;
    crate::cache::gc(root, &lock)?;
    println!("cache GC complete");
    Ok(0)
}

/// `tack cache prune`: report stale refs and orphan repositories; mutate only
/// with `--apply`.
fn cache_prune(options: &Options, apply: bool) -> Result<i32> {
    let root = &options.root;
    let _guard = crate::guard::Guard::project(root)?;
    let config = load_config(root)?;
    let lock = fresh_lock(root, &config)?;
    let report = crate::cache::prune(root, &lock, apply)?;
    println!("cache prune {}", if apply { "applied" } else { "dry-run" });
    if report.stale_refs.is_empty() && report.orphans.is_empty() {
        println!("nothing to prune");
    }
    for stale in &report.stale_refs {
        println!(
            "stale-ref  {}  {}  {}",
            stale.repo.display(),
            stale.name,
            stale.object
        );
    }
    for orphan in &report.orphans {
        let refs = if orphan.pins.is_empty() {
            "-".to_string()
        } else {
            orphan.pins.keys().cloned().collect::<Vec<_>>().join(", ")
        };
        println!(
            "orphan     {}  {}  refs: {}",
            orphan.hash,
            ui::human_size(orphan.size),
            refs
        );
        println!("  path  {}", orphan.path.display());
    }
    Ok(0)
}
