//! Command implementations.
//!
//! Every command operates on a project root containing `am.json`. Only
//! `update` and `fetch` may access the network; everything else works
//! offline from the lock and the repository cache.

use anyhow::{Context as _, Result, bail, ensure};
use std::collections::BTreeMap;
use std::io::Write as _;
use std::path::{Path, PathBuf};

use crate::cli::Command;
use crate::config::{CONFIG_FILE, Config};
use crate::engine::{self, Prepared};
use crate::input::{self, Exclusions, git, local};
use crate::lock::{LockFile, LockedInput};
use crate::manifest;

/// Runtime options shared by every command.
pub struct Options {
    /// Project root: the directory containing `am.json`.
    pub root: PathBuf,
    /// Git repository cache root.
    pub cache_root: PathBuf,
}

/// Find the project root: the nearest ancestor of `start` containing
/// `am.json`.
pub fn find_root(start: &Path) -> Result<PathBuf> {
    let mut current = Some(start);
    while let Some(dir) = current {
        if dir.join(CONFIG_FILE).is_file() {
            return Ok(dir.to_path_buf());
        }
        current = dir.parent();
    }
    bail!(
        "no `{CONFIG_FILE}` found in `{}` or any of its parents; run `am init`",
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
    }
}

/// Load and validate the configuration of a project.
fn load_config(root: &Path) -> Result<Config> {
    let config = Config::load(root)?;
    crate::validate::validate_config(&config, root)?;
    Ok(config)
}

/// `am init`: create a starter configuration.
fn init(options: &Options) -> Result<i32> {
    let path = Config::path(&options.root);
    ensure!(
        !path.exists(),
        "`{}` already exists; refusing to overwrite it",
        path.display()
    );
    let template = r#"{
  "version": 1,
  "patch": {
    "json": []
  },
  "inputs": {},
  "outputs": {}
}
"#;
    crate::fsx::write_atomic(&path, template.as_bytes(), false)?;
    println!("created `{}`", path.display());
    Ok(0)
}

/// `am update [INPUT]`: resolve inputs and rewrite `am.lock`.
fn update(options: &Options, input: Option<&str>) -> Result<i32> {
    let root = &options.root;
    let _guard = crate::guard::Guard::project(root)?;
    let config = load_config(root)?;
    let existing = LockFile::load(root)?;
    let names: Vec<String> = match input {
        None => config.inputs.keys().cloned().collect(),
        Some(name) => {
            ensure!(config.inputs.contains_key(name), "unknown input `{name}`");
            if existing.is_none() {
                bail!(
                    "no `{}` yet; run `am update` without arguments first",
                    crate::lock::LOCK_FILE
                );
            }
            vec![name.to_string()]
        }
    };

    let mut locked: crate::config::UniqueMap<String, LockedInput> =
        existing.map(|lock| lock.inputs).unwrap_or_default();
    locked.retain(|name, _| config.inputs.contains_key(name));

    let exclusions = Exclusions::from_config(&config);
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
                let (commit, tree) =
                    git::update(&options.cache_root, url, git_ref.as_deref(), rev.as_deref())
                        .with_context(|| format!("input `{name}`"))?;
                locked.insert(
                    name.clone(),
                    LockedInput::Git {
                        url: url.clone(),
                        git_ref: git_ref.clone(),
                        rev: commit,
                        tree,
                    },
                );
            }
        }
    }

    let lock = LockFile {
        version: 1,
        inputs: locked,
    };
    if let Some(problem) = lock.staleness(&config) {
        bail!("update produced an inconsistent lock: {problem}");
    }
    lock.save(root)?;
    println!(
        "locked {} input(s) into `{}`",
        names.len(),
        crate::lock::LOCK_FILE
    );
    Ok(0)
}

/// `am fetch [INPUT]`: populate the repository cache without changing
/// state files.
fn fetch(options: &Options, input: Option<&str>) -> Result<i32> {
    let root = &options.root;
    let config = load_config(root)?;
    let names: Vec<String> = match input {
        None => config.inputs.keys().cloned().collect(),
        Some(name) => {
            ensure!(config.inputs.contains_key(name), "unknown input `{name}`");
            vec![name.to_string()]
        }
    };
    let lock = LockFile::load(root)?
        .with_context(|| format!("no `{}` yet; run `am update` first", crate::lock::LOCK_FILE))?;
    if let Some(problem) = lock.staleness(&config) {
        bail!("stale lock: {problem}; run `am update`");
    }
    for name in &names {
        fetch_one(options, &config, &lock, name)?;
    }
    println!("verified {} input(s)", names.len());
    Ok(0)
}

/// Verify one locked input, fetching Git inputs into the cache.
fn fetch_one(options: &Options, config: &Config, lock: &LockFile, name: &str) -> Result<()> {
    let exclusions = Exclusions::from_config(config);
    let input = &config.inputs[name];
    let locked = lock
        .inputs
        .get(name)
        .with_context(|| format!("input `{name}` is not locked"))?;
    match (input, locked) {
        (crate::config::Input::Local { path }, LockedInput::Local { tree, .. }) => {
            let (absolute, project_rel) = input::resolve_local(&options.root, path);
            let snapshot = local::materialize(&absolute, project_rel.as_deref(), &exclusions)
                .with_context(|| format!("input `{name}`"))?;
            ensure!(
                snapshot.tree == *tree,
                "local input `{name}` changed since it was locked (locked {tree}, found {}); \
                 run `am update`",
                snapshot.tree
            );
        }
        (crate::config::Input::Git { url, .. }, LockedInput::Git { rev, tree, .. }) => {
            let git_dir = git::repo_dir(&options.cache_root, url);
            if !git::has_commit(&git_dir, rev) {
                git::fetch(&git_dir, url, rev).with_context(|| format!("input `{name}`"))?;
            } else {
                // The commit is already cached; re-pin it in case the
                // cache predates pinning.
                git::pin(&git_dir, rev).with_context(|| format!("input `{name}`"))?;
            }
            let found = git::commit_tree(&git_dir, rev)?;
            let expected = tree
                .strip_prefix(git::TREE_PREFIX)
                .with_context(|| format!("malformed locked tree id `{tree}`"))?;
            ensure!(
                found == expected,
                "cached commit `{rev}` has tree `{found}` but the lock records `{expected}`; \
                 run `am update`"
            );
        }
        (crate::config::Input::Local { .. }, LockedInput::Git { .. })
        | (crate::config::Input::Git { .. }, LockedInput::Local { .. }) => {
            bail!("input `{name}` changed type since it was locked; run `am update`");
        }
    }
    Ok(())
}

/// `am ls`: list configured outputs, or browse a materialized input as
/// `INPUT[/PATH]`.
fn ls(options: &Options, target: Option<&str>) -> Result<i32> {
    let root = &options.root;
    let config = load_config(root)?;
    match target {
        None => {
            if config.outputs.is_empty() {
                println!("(no outputs configured)");
            }
            for (name, output) in config.outputs.iter() {
                let path = output.path.as_deref().unwrap_or("(entire input)");
                println!("{name}\t{}\t{path}\t{}", output.from, output.to);
            }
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
            let prepared = Prepared::new(root, &options.cache_root)?;
            let mut snapshots = BTreeMap::new();
            let snapshot = prepared.snapshot(input_name, &mut snapshots)?;
            let selection = snapshot.select(sub)?;
            print_children(&selection.files, sub);
            Ok(0)
        }
    }
}

/// `am show [--rendered] OUTPUT`: show source bytes or patched output
/// bytes; directory shapes list their contents.
fn show(options: &Options, rendered: bool, output_name: &str) -> Result<i32> {
    let root = &options.root;
    let config = load_config(root)?;
    ensure!(
        config.outputs.contains_key(output_name),
        "unknown output `{output_name}`"
    );
    let prepared = Prepared::new(root, &options.cache_root)?;
    let mut snapshots = BTreeMap::new();

    if rendered {
        let plan = engine::build_plan(&prepared, &mut snapshots)?;
        let planned = plan
            .outputs
            .iter()
            .find(|output| output.name == output_name)
            .with_context(|| format!("output `{output_name}`"))?;
        if planned.is_file_output {
            let file = &planned.files[0];
            std::io::stdout()
                .write_all(&file.content)
                .context("failed to write to stdout")?;
        } else {
            for file in &planned.files {
                println!("{}\t{}B", file.dest, file.content.len());
            }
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
        std::io::stdout()
            .write_all(&file.bytes)
            .context("failed to write to stdout")?;
    } else {
        print_children(&selection.files, output.path.as_deref());
    }
    Ok(0)
}

/// `am validate`: check the configuration, the lock, and that every
/// input can be materialized offline.
fn validate(options: &Options) -> Result<i32> {
    let root = &options.root;
    let config = load_config(root)?;
    manifest::load(root)?; // parse errors surface here
    if config.inputs.is_empty() {
        println!("configuration is valid; no inputs configured");
        return Ok(0);
    }
    let lock = LockFile::load(root)?
        .with_context(|| format!("no `{}` yet; run `am update`", crate::lock::LOCK_FILE))?;
    if let Some(problem) = lock.staleness(&config) {
        bail!("stale lock: {problem}; run `am update`");
    }
    let exclusions = Exclusions::from_config(&config);
    for (name, input) in config.inputs.iter() {
        let locked = lock
            .inputs
            .get(name)
            .with_context(|| format!("input `{name}` is not locked"))?;
        input::materialize(root, name, input, locked, &exclusions, &options.cache_root)
            .with_context(|| format!("input `{name}` cannot be materialized offline"))?;
    }
    println!(
        "configuration is valid; {} input(s) fresh, {} output(s) configured",
        config.inputs.len(),
        config.outputs.len()
    );
    Ok(0)
}

/// `am check`: report pending changes without writing anything.
fn check(options: &Options) -> Result<i32> {
    let root = &options.root;
    let prepared = Prepared::new(root, &options.cache_root)?;
    let mut snapshots = BTreeMap::new();
    let plan = engine::build_plan(&prepared, &mut snapshots)?;
    let manifest = manifest::load(root)?;
    let report = engine::diff(root, &prepared.config, &plan, manifest.as_ref())?;
    print_check(&report);
    Ok(if report.is_clean() { 0 } else { 1 })
}

/// `am status`: summarize lock, manifest, and output state.
fn status(options: &Options) -> Result<i32> {
    let root = &options.root;
    let config = load_config(root)?;
    let lock = LockFile::load(root)?;
    match &lock {
        None => println!("lock: missing (run `am update`)"),
        Some(lock) => match lock.staleness(&config) {
            None => println!("lock: fresh ({} input(s))", lock.inputs.len()),
            Some(problem) => println!("lock: stale ({problem})"),
        },
    }
    match manifest::load(root)? {
        Some(manifest) => println!("manifest: present ({} output(s))", manifest.len()),
        None => println!("manifest: missing"),
    }

    if lock.as_ref().is_some_and(|lock| lock.is_fresh(&config))
        && let Ok(prepared) = Prepared::new(root, &options.cache_root)
    {
        let mut snapshots = BTreeMap::new();
        match engine::build_plan(&prepared, &mut snapshots).and_then(|plan| {
            let manifest = manifest::load(root)?;
            engine::diff(root, &prepared.config, &plan, manifest.as_ref())
        }) {
            Ok(report) => {
                let mut clean = 0;
                let mut pending = 0;
                for output in &report.outputs {
                    let output_clean = output
                        .files
                        .iter()
                        .all(|file| file.action == engine::Action::Clean);
                    if output_clean && !output.files.is_empty() {
                        clean += 1;
                    } else {
                        pending += 1;
                    }
                }
                println!("outputs: {clean} up to date, {pending} with pending changes");
                println!("orphans: {}", report.orphans.len());
                println!("json: {} pending change(s)", report.json.len());
            }
            Err(err) => println!("outputs: unavailable ({err:#})"),
        }
    }
    Ok(0)
}

/// `am render --out DIR`: write the rendered tree without touching the
/// project. JSON patches are excluded because they merge into
/// project-owned files rather than owned outputs.
fn render(options: &Options, out: &Path) -> Result<i32> {
    let root = &options.root;
    let prepared = Prepared::new(root, &options.cache_root)?;
    let mut snapshots = BTreeMap::new();
    let plan = engine::build_plan(&prepared, &mut snapshots)?;
    std::fs::create_dir_all(out)
        .with_context(|| format!("failed to create `{}`", out.display()))?;
    let mut rendered = 0usize;
    for output in &plan.outputs {
        for file in &output.files {
            crate::fsx::write_atomic(&out.join(&file.dest), &file.content, file.executable)?;
            rendered += 1;
        }
    }
    println!("rendered {rendered} file(s) into `{}`", out.display());
    Ok(0)
}

/// `am sync [--force]`: apply pending changes and rewrite the manifest.
fn sync(options: &Options, force: bool) -> Result<i32> {
    let root = &options.root;
    let _guard = crate::guard::Guard::project(root)?;
    let prepared = Prepared::new(root, &options.cache_root)?;
    let mut snapshots = BTreeMap::new();
    let plan = engine::build_plan(&prepared, &mut snapshots)?;
    let manifest = manifest::load(root)?;
    let report = engine::diff(root, &prepared.config, &plan, manifest.as_ref())?;
    engine::execute_sync(root, &plan, &report, force)?;
    Ok(0)
}

/// Print the immediate children of a selection, marking directories.
fn print_children(files: &BTreeMap<String, crate::input::SnapshotFile>, prefix: Option<&str>) {
    let prefix = prefix
        .map(|prefix| format!("{prefix}/"))
        .unwrap_or_default();
    let mut children: BTreeMap<String, bool> = BTreeMap::new();
    for key in files.keys() {
        let Some(rest) = key.strip_prefix(&prefix) else {
            continue;
        };
        match rest.split_once('/') {
            Some((first, _)) => {
                children.insert(first.to_string(), true);
            }
            None => {
                children.entry(rest.to_string()).or_insert(false);
            }
        }
    }
    if children.is_empty() {
        println!("(empty)");
        return;
    }
    for (name, is_dir) in children {
        if is_dir {
            println!("d {name}/");
        } else {
            let size = files[&format!("{prefix}{name}")].bytes.len();
            println!("f {name}\t{size}B");
        }
    }
}

/// Print a `check` report.
fn print_check(report: &engine::Report) {
    for output in &report.outputs {
        let mut clean = 0;
        let mut writes = 0;
        let mut removes = 0;
        let mut conflicts = 0;
        let mut adopts = 0;
        for file in &output.files {
            match &file.action {
                engine::Action::Clean => clean += 1,
                engine::Action::Adopt => adopts += 1,
                engine::Action::Write { .. } => writes += 1,
                engine::Action::Remove { .. } => removes += 1,
                engine::Action::Conflict { .. } => conflicts += 1,
            }
        }
        let mut parts = vec![format!("{clean} clean")];
        if adopts > 0 {
            parts.push(format!("{adopts} to record in the manifest"));
        }
        if writes > 0 {
            parts.push(format!("{writes} to update"));
        }
        if removes > 0 {
            parts.push(format!("{removes} to remove"));
        }
        if conflicts > 0 {
            parts.push(format!("{conflicts} conflict(s)"));
        }
        println!(
            "output `{}` ({}): {}",
            output.name,
            output.to,
            parts.join(", ")
        );
        for file in &output.files {
            if let engine::Action::Conflict { reason } = &file.action {
                println!("  conflict at `{}`: {reason}", file.dest);
            }
        }
    }
    for orphan in &report.orphans {
        let removes = orphan
            .files
            .iter()
            .filter(|file| matches!(file.action, engine::Action::Remove { .. }))
            .count();
        let conflicts = orphan
            .files
            .iter()
            .filter(|file| matches!(file.action, engine::Action::Conflict { .. }))
            .count();
        let mut parts = vec![format!("{removes} to delete")];
        if conflicts > 0 {
            parts.push(format!("{conflicts} conflict(s)"));
        }
        println!(
            "orphan `{}` at `{}`: {}",
            orphan.name,
            orphan.path,
            parts.join(", ")
        );
    }
    for pending in &report.json {
        let verb = if pending.created { "create" } else { "update" };
        println!("json `{}`: pending {verb}", pending.file);
    }
    if report.is_clean() {
        println!("summary: everything up to date");
    } else {
        println!("summary: pending changes (run `am sync`)");
    }
}
