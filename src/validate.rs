//! Strict configuration validation.
//!
//! Everything checkable without materializing an input is enforced here:
//! unknown keys are rejected structurally by `serde` (`deny_unknown_fields`
//! on every configuration struct), and this module adds the cross-field
//! rules: identity references, path syntax, output overlap, Markdown patch
//! shape, and JSON patch target validity. Shape-dependent rules that need a
//! materialized input (for example a Markdown patch on an output whose
//! selection turns out to be a non-`.md` file) are enforced by the engine
//! when inputs are materialized.

use anyhow::{Result, bail, ensure};
use serde_json::Value;
use std::path::Path;

use crate::config::{Config, Input, JsonPatch, Output};
use crate::paths::{
    ensure_not_reserved, is_reserved, is_within, normalize_absolute, validate_local_input_path,
    validate_rel,
};

/// State paths that outputs and JSON patches may never overlap.
pub const STATE_FILES: [&str; 4] = [
    crate::config::CONFIG_FILE,
    crate::paths::GITIGNORE_PATH,
    crate::paths::LOCK_PATH,
    crate::paths::MANIFEST_PATH,
];

/// Validate the whole configuration statically.
pub fn validate_config(cfg: &Config, root: &Path) -> Result<()> {
    ensure!(
        cfg.version == 1,
        "unsupported configuration version {} (expected 1)",
        cfg.version
    );

    for (name, input) in cfg.inputs.iter() {
        validate_input(name, input)?;
    }

    if let Some(markdown) = &cfg.patch.markdown {
        validate_frontmatter_map(&markdown.frontmatter, "global patch.markdown.frontmatter")?;
    }
    for (index, patch) in cfg.patch.json.iter().enumerate() {
        validate_json_patch(patch, &cfg.outputs, format_args!("patch.json[{index}]"))?;
    }

    for (name, output) in cfg.outputs.iter() {
        validate_output(name, output, cfg)?;
    }
    validate_output_overlap(&cfg.outputs)?;
    validate_local_input_overlap(cfg, root)?;

    Ok(())
}

/// Validate one named input.
fn validate_input(name: &str, input: &Input) -> Result<()> {
    match input {
        Input::Local { path } => {
            validate_local_input_path(path)
                .map_err(|err| anyhow::anyhow!("input `{name}`: {err}"))?;
        }
        Input::Git { url, git_ref, rev } => {
            ensure!(!url.is_empty(), "git input `{name}` has an empty `url`");
            ensure!(
                git_ref.is_none() || rev.is_none(),
                "git input `{name}` must specify either `ref` or `rev`, not both"
            );
            ensure!(
                git_ref.is_some() || rev.is_some(),
                "git input `{name}` must specify `ref` or `rev`"
            );
            if let Some(rev) = rev {
                ensure!(
                    crate::input::git::is_commit_sha(rev),
                    "git input `{name}` pins `rev` `{rev}`, which is not a full commit hash"
                );
            }
        }
    }
    Ok(())
}

/// Validate one named output.
fn validate_output(name: &str, output: &Output, cfg: &Config) -> Result<()> {
    ensure!(
        cfg.inputs.contains_key(&output.from),
        "output `{name}` references unknown input `{}`",
        output.from
    );
    if let Some(path) = &output.path {
        validate_rel(path, &format!("output `{name}` path")).map_err(anyhow::Error::msg)?;
    }
    validate_rel(&output.to, &format!("output `{name}` `to`")).map_err(anyhow::Error::msg)?;
    ensure_not_reserved(&output.to, &format!("output `{name}` destination"))
        .map_err(anyhow::Error::msg)?;
    ensure!(
        !STATE_FILES.contains(&output.to.as_str()),
        "output `{name}` overlaps the state file `{}`",
        output.to
    );

    if let Some(markdown) = cfg.output_markdown(output) {
        validate_markdown_patch(name, output, markdown)?;
    }

    if let Some(patch) = &output.patch {
        for (index, entry) in patch.json.iter().enumerate() {
            validate_json_patch(
                entry,
                &cfg.outputs,
                format_args!("output `{name}` patch.json[{index}]"),
            )?;
        }
    }
    Ok(())
}

/// Validate the per-output Markdown patch rules that are decidable without
/// materializing the input.
///
/// A file output (`path` ending in `.md`) forbids `entryFile`; any other
/// selection is treated as a directory and requires `entryFile`. The engine
/// re-checks shape at materialization time, which also covers a selection
/// that turns out to be a non-`.md` file.
fn validate_markdown_patch(
    name: &str,
    output: &Output,
    markdown: &crate::config::OutputMarkdownPatch,
) -> Result<()> {
    validate_frontmatter_map(
        &markdown.frontmatter,
        &format!("output `{name}` frontmatter"),
    )
    .map_err(anyhow::Error::msg)?;
    match (&output.path, &markdown.entry_file) {
        (None, None) => bail!(
            "output `{name}` selects an entire input and must name an `entryFile` for Markdown patching"
        ),
        (None, Some(entry)) => validate_entry_file(name, entry)?,
        (Some(path), None) => ensure!(
            path.ends_with(".md"),
            "output `{name}` selects `{path}`, which cannot use `patch.markdown` \
             without an `entryFile`"
        ),
        (Some(path), Some(entry)) => {
            if path.ends_with(".md") {
                bail!("output `{name}` is a file output and must not set `entryFile`");
            }
            validate_entry_file(name, entry)?;
        }
    }
    Ok(())
}

/// Validate an `entryFile` value: a well-formed relative path ending in
/// `.md`.
fn validate_entry_file(name: &str, entry: &str) -> Result<()> {
    let what = format!("output `{name}` entryFile");
    validate_rel(entry, &what).map_err(anyhow::Error::msg)?;
    ensure!(entry.ends_with(".md"), "{what} `{entry}` must end in `.md`");
    Ok(())
}

/// Frontmatter values must be scalars with usable keys.
fn validate_frontmatter_map(
    map: &std::collections::BTreeMap<String, Value>,
    what: &str,
) -> Result<()> {
    for (key, value) in map {
        ensure!(!key.is_empty(), "{what} has an empty key");
        ensure!(
            !key.contains(':') && !key.contains('\n') && key.trim() == key,
            "{what} key `{key}` must be a plain frontmatter key"
        );
        ensure!(
            matches!(
                value,
                Value::String(_) | Value::Number(_) | Value::Bool(_) | Value::Null
            ),
            "{what} key `{key}` must map to a scalar value"
        );
    }
    Ok(())
}

/// Reject duplicate and nested output destinations.
fn validate_output_overlap(outputs: &std::collections::BTreeMap<String, Output>) -> Result<()> {
    let entries: Vec<(&String, &Output)> = outputs.iter().collect();
    for (i, (name_a, output_a)) in entries.iter().enumerate() {
        for (name_b, output_b) in entries.iter().skip(i + 1) {
            if output_a.to == output_b.to {
                bail!(
                    "outputs `{name_a}` and `{name_b}` share the destination `{}`",
                    output_a.to
                );
            }
            if is_within(&output_a.to, &output_b.to) {
                bail!(
                    "output `{name_b}` destination `{}` is nested inside output `{name_a}` destination `{}`",
                    output_b.to,
                    output_a.to
                );
            }
            if is_within(&output_b.to, &output_a.to) {
                bail!(
                    "output `{name_a}` destination `{}` is nested inside output `{name_b}` destination `{}`",
                    output_a.to,
                    output_b.to
                );
            }
        }
    }
    Ok(())
}

/// Reject outputs that would collide with local inputs.
///
/// An output destination may not equal a local input path, contain a local
/// input, or sit inside a local input. The last rule does not apply to the
/// project root itself (`"."`): placing outputs inside the project input is
/// the normal arrangement and must keep working.
fn validate_local_input_overlap(cfg: &Config, root: &Path) -> Result<()> {
    for (input_name, input) in cfg.inputs.iter() {
        let Input::Local { path } = input else {
            continue;
        };
        // Absolute paths may contain `.` or `..`, or reach `.tack` through
        // a symlinked ancestor. Check the resolved location even when the
        // configured path is outside the project.
        let absolute = if path.starts_with('/') {
            std::path::PathBuf::from(path)
        } else {
            root.join(path)
        };
        if let (Ok(real_input), Ok(real_tack)) = (
            absolute.canonicalize(),
            root.join(crate::paths::TACK_DIR).canonicalize(),
        ) {
            ensure!(
                !real_input.starts_with(&real_tack),
                "local input `{input_name}` points into the reserved `.tack/` tree"
            );
        }
        let Some(input_rel) = local_input_project_rel(root, path) else {
            continue;
        };
        ensure!(
            !is_reserved(&input_rel),
            "local input `{input_name}` points into the reserved `.tack/` tree"
        );
        for (output_name, output) in cfg.outputs.iter() {
            if output.to == input_rel {
                bail!(
                    "output `{output_name}` destination `{}` is also local input `{input_name}`",
                    output.to
                );
            }
            if is_within(&output.to, &input_rel) {
                bail!(
                    "output `{output_name}` destination `{}` would contain local input `{input_name}`",
                    output.to
                );
            }
            if input_rel != "." && is_within(&input_rel, &output.to) {
                bail!(
                    "output `{output_name}` destination `{}` is nested inside local input `{input_name}`",
                    output.to
                );
            }
        }
    }
    Ok(())
}

/// The project-relative form of a local input path, when it lives inside
/// the project. Absolute paths outside the project yield `None`.
pub fn local_input_project_rel(root: &Path, path: &str) -> Option<String> {
    if path.starts_with('/') {
        normalize_absolute(Path::new(path))
            .strip_prefix(normalize_absolute(root))
            .ok()
            .map(|rel| {
                if rel.as_os_str().is_empty() {
                    ".".to_string()
                } else {
                    rel.to_string_lossy().into_owned()
                }
            })
    } else {
        Some(path.to_string())
    }
}

/// Validate one JSON patch entry against the configured outputs.
fn validate_json_patch(
    patch: &JsonPatch,
    outputs: &std::collections::BTreeMap<String, Output>,
    what: std::fmt::Arguments<'_>,
) -> Result<()> {
    validate_rel(&patch.file, &format!("{what} file")).map_err(anyhow::Error::msg)?;
    ensure_not_reserved(&patch.file, &format!("{what} target")).map_err(anyhow::Error::msg)?;
    ensure!(
        !STATE_FILES.contains(&patch.file.as_str()),
        "{what} targets the state file `{}`",
        patch.file
    );
    for (output_name, output) in outputs {
        if is_within(&output.to, &patch.file) || is_within(&patch.file, &output.to) {
            bail!(
                "{what} targets `{}`, which overlaps output `{output_name}` destination `{}`",
                patch.file,
                output.to
            );
        }
    }
    Ok(())
}
