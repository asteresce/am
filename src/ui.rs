//! Human-facing report rendering: layout and color.
//!
//! Every [`render_*`](self) function is pure: it takes data and a
//! [`Palette`] and returns a string, so formats are golden-tested and
//! commands stay thin. Two invariants hold throughout:
//!
//! - Color is decoration, never information: with color disabled the
//!   output is byte-identical, and every line reads fully in plain text.
//! - Content bytes are sacred: `tack show` and `tack render` file output
//!   never pass through this module.
//!
//! Color decisions follow the ecosystem signals — `NO_COLOR`,
//! `CLICOLOR`, `CLICOLOR_FORCE`, `TERM`, and whether the stream is a
//! terminal — queried through `anstyle-query`, which is already in the
//! dependency tree via clap. Emission uses a small fixed SGR palette.

use std::collections::BTreeMap;
use std::io::IsTerminal;
use std::path::PathBuf;

use crate::config::Config;
use crate::engine::{Action, Report, SyncSummary};
use crate::input::SnapshotFile;

/// Semantic styles. The word carries the state; the hue only reinforces
/// it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Style {
    /// Conflicts and other blockers.
    Red,
    /// Work waiting to happen.
    Yellow,
    /// Verified, up to date.
    Green,
    /// Destructive cleanup.
    Magenta,
    /// Structural entries such as directories and arrows.
    Cyan,
    /// Secondary information.
    Dim,
    /// Verdicts and the error prefix.
    BoldRed,
    /// A pending verdict.
    BoldYellow,
    /// A clean verdict.
    BoldGreen,
}

impl Style {
    fn sgr(self) -> &'static str {
        match self {
            Style::Red => "\x1b[31m",
            Style::Yellow => "\x1b[33m",
            Style::Green => "\x1b[32m",
            Style::Magenta => "\x1b[35m",
            Style::Cyan => "\x1b[36m",
            Style::Dim => "\x1b[2m",
            Style::BoldRed => "\x1b[1;31m",
            Style::BoldYellow => "\x1b[1;33m",
            Style::BoldGreen => "\x1b[1;32m",
        }
    }
}

/// Whether a stream should receive color, honoring the standard
/// environment signals.
fn color_enabled<T: IsTerminal>(stream: T) -> bool {
    if anstyle_query::no_color() {
        return false;
    }
    if anstyle_query::clicolor_force() {
        return true;
    }
    if anstyle_query::clicolor() == Some(false) {
        return false;
    }
    stream.is_terminal() && anstyle_query::term_supports_color()
}

/// The color decision for one output stream.
#[derive(Debug, Clone, Copy)]
pub struct Palette {
    enabled: bool,
}

impl Palette {
    /// The decision for standard output.
    pub fn stdout() -> Palette {
        Palette {
            enabled: color_enabled(std::io::stdout()),
        }
    }

    /// The decision for standard error.
    pub fn stderr() -> Palette {
        Palette {
            enabled: color_enabled(std::io::stderr()),
        }
    }

    /// Colors disabled; used by the test harness.
    pub fn plain() -> Palette {
        Palette { enabled: false }
    }

    /// Wrap `text` in the style's codes, or pass it through untouched.
    ///
    /// Padding must be applied before painting: escape codes would
    /// corrupt width calculations.
    pub fn paint(&self, style: Style, text: &str) -> String {
        if !self.enabled {
            return text.to_string();
        }
        format!("{}{text}\x1b[0m", style.sgr())
    }
}

/// A humanized byte count: `84B`, `1.2K`, `3.4M`, `1.1G`.
pub fn human_size(bytes: usize) -> String {
    const UNITS: [&str; 4] = ["B", "K", "M", "G"];
    let mut size = bytes as f64;
    let mut unit = 0;
    while size >= 1024.0 && unit < UNITS.len() - 1 {
        size /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes}B")
    } else {
        format!("{size:.1}{}", UNITS[unit])
    }
}

/// One row of a `check` report.
struct Row {
    keyword: &'static str,
    style: Style,
    dest: String,
    reason: String,
}

/// Render a `check` report: state keyword column, action-first ordering,
/// clean inventory collapsed last, and a verdict echoing the exit code.
pub fn render_check(report: &Report, palette: &Palette) -> String {
    let mut rows: Vec<Row> = Vec::new();
    let mut conflict_count = 0;

    // Conflicts first: they block everything else.
    for file in report
        .outputs
        .iter()
        .flat_map(|output| output.files.iter())
        .chain(report.orphans.iter().flat_map(|orphan| orphan.files.iter()))
    {
        if let Action::Conflict { reason } = &file.action {
            conflict_count += 1;
            rows.push(Row {
                keyword: "CONFLICT",
                style: Style::Red,
                dest: file.dest.clone(),
                reason: reason.clone(),
            });
        }
    }

    // Pending work, one line per output.
    let mut pending_files = 0;
    for output in &report.outputs {
        let updates = output
            .files
            .iter()
            .filter(|file| matches!(file.action, Action::Write { .. }))
            .count();
        let adopts = output
            .files
            .iter()
            .filter(|file| matches!(file.action, Action::Adopt))
            .count();
        if updates + adopts == 0 {
            continue;
        }
        pending_files += updates + adopts;
        let (dest, reason) = if output.is_file_output {
            let reason = match output.files.first().map(|file| &file.action) {
                Some(Action::Write { reason: "new file" }) => "new file".to_string(),
                Some(Action::Adopt) => "already correct; recording in the manifest".to_string(),
                _ => "update".to_string(),
            };
            (output.to.clone(), reason)
        } else {
            let mut reason = format!("{updates} file(s) to update");
            if adopts > 0 {
                reason.push_str(&format!(" · {adopts} to record in the manifest"));
            }
            (format!("{}/", output.to), reason)
        };
        rows.push(Row {
            keyword: "PENDING",
            style: Style::Yellow,
            dest,
            reason,
        });
    }

    // Dropped outputs, then upstream removals and locally added files
    // inside managed directories.
    for orphan in &report.orphans {
        let removes = orphan
            .files
            .iter()
            .filter(|file| matches!(file.action, Action::Remove { .. }))
            .count();
        let reason = if removes > 0 {
            format!("dropped output `{}` · {removes} file(s)", orphan.name)
        } else {
            format!("dropped output `{}` · manifest cleanup only", orphan.name)
        };
        rows.push(Row {
            keyword: "REMOVE",
            style: Style::Magenta,
            dest: format!("{}/", orphan.path),
            reason,
        });
    }
    let mut local_files = 0;
    for output in &report.outputs {
        if output.is_file_output {
            continue;
        }
        let removes = output
            .files
            .iter()
            .filter(|file| matches!(file.action, Action::Remove { .. }))
            .count();
        if removes > 0 {
            rows.push(Row {
                keyword: "REMOVE",
                style: Style::Magenta,
                dest: format!("{}/", output.to),
                reason: format!("{removes} file(s) removed upstream"),
            });
        }
        let locals = output
            .files
            .iter()
            .filter(|file| matches!(file.action, Action::Local { .. }))
            .count();
        if locals > 0 {
            local_files += locals;
            rows.push(Row {
                keyword: "LOCAL",
                style: Style::Yellow,
                dest: format!("{}/", output.to),
                reason: format!(
                    "{locals} locally added file(s) kept · `tack sync --force` removes them"
                ),
            });
        }
    }

    for pending in &report.json {
        rows.push(Row {
            keyword: "JSON",
            style: Style::Yellow,
            dest: pending.file.clone(),
            reason: if pending.created {
                "will create".into()
            } else if pending.changes.is_empty() {
                "update pending".into()
            } else {
                format!("update pending · {}", pending.changes.join(", "))
            },
        });
    }

    let clean = report
        .outputs
        .iter()
        .flat_map(|output| output.files.iter())
        .filter(|file| matches!(file.action, Action::Clean))
        .count();
    if clean > 0 {
        rows.push(Row {
            keyword: "CLEAN",
            style: Style::Green,
            dest: String::new(),
            reason: format!("{clean} file(s) up to date"),
        });
    }

    let mut out = String::new();
    if rows.is_empty() && report.outputs.is_empty() {
        out.push_str(&palette.paint(Style::Dim, "no outputs configured"));
        out.push('\n');
    }
    let width = rows.iter().map(|row| row.dest.len()).max().unwrap_or(0);
    for row in rows {
        out.push_str(&palette.paint(row.style, &format!("{:<8}", row.keyword)));
        out.push(' ');
        out.push_str(&format!("{:<width$}", row.dest));
        out.push_str("  ");
        out.push_str(&row.reason);
        out.push('\n');
    }

    out.push('\n');
    let verdict = if report.is_clean() && local_files == 0 {
        palette.paint(Style::BoldGreen, "everything up to date")
    } else {
        let mut parts: Vec<String> = Vec::new();
        if conflict_count > 0 {
            parts.push(format!("{conflict_count} conflict(s)"));
        }
        if pending_files > 0 {
            parts.push(format!("{pending_files} pending"));
        }
        if !report.orphans.is_empty() {
            parts.push(format!("{} orphan(s)", report.orphans.len()));
        }
        if !report.json.is_empty() {
            parts.push(format!("{} JSON change(s)", report.json.len()));
        }
        if local_files > 0 {
            parts.push(format!("{local_files} locally added file(s) kept"));
        }
        let text = parts.join(" · ");
        if conflict_count > 0 {
            palette.paint(
                Style::BoldRed,
                &format!("{text} — resolve, then `tack sync`, or `tack sync --force`"),
            )
        } else {
            palette.paint(Style::BoldYellow, &format!("{text} — run `tack sync`"))
        }
    };
    out.push_str(&verdict);
    out.push('\n');
    out
}

/// The lock state for [`render_status`].
pub enum LockView {
    /// No lock file.
    Missing,
    /// A fresh lock holding this many inputs.
    Fresh(usize),
    /// A stale lock and why.
    Stale(String),
}

/// The outputs state for [`render_status`].
pub enum OutputsView {
    /// Outputs could not be computed; carries the reason.
    Unknown(String),
    /// Computed counts.
    Counts {
        /// Outputs whose every file is clean.
        clean: usize,
        /// Outputs with pending work.
        pending: usize,
        /// Outputs with conflicts.
        conflicts: usize,
        /// Orphaned outputs recorded in the manifest.
        orphans: usize,
        /// JSON patch targets with pending changes.
        json: usize,
        /// Locally added files inside managed directories.
        local: usize,
    },
}

/// Everything [`render_status`] needs.
pub struct StatusData {
    /// Project root.
    pub root: PathBuf,
    /// Lock state.
    pub lock: LockView,
    /// Manifest output count, `None` when absent.
    pub manifest: Option<usize>,
    /// Outputs state.
    pub outputs: OutputsView,
}

/// Render a `status` block: one aligned keyword-value line per fact.
pub fn render_status(data: &StatusData, palette: &Palette) -> String {
    let mut out = String::new();

    out.push_str(&format!("{:<8} ", "project"));
    out.push_str(&data.root.display().to_string());
    out.push('\n');

    out.push_str(&format!("{:<8} ", "lock"));
    out.push_str(&match &data.lock {
        LockView::Missing => palette.paint(Style::Yellow, "missing (run `tack update`)"),
        LockView::Fresh(count) => palette.paint(Style::Green, &format!("fresh · {count} input(s)")),
        LockView::Stale(problem) => palette.paint(Style::Yellow, &format!("stale ({problem})")),
    });
    out.push('\n');

    out.push_str(&format!("{:<8} ", "manifest"));
    out.push_str(&match data.manifest {
        Some(count) => format!("present · {count} output(s)"),
        None => palette.paint(Style::Dim, "missing"),
    });
    out.push('\n');

    out.push_str(&format!("{:<8} ", "outputs"));
    out.push_str(&match &data.outputs {
        OutputsView::Unknown(reason) => {
            palette.paint(Style::Dim, &format!("unavailable · {reason}"))
        }
        OutputsView::Counts {
            clean,
            pending,
            conflicts,
            ..
        } => {
            let mut parts = vec![
                palette.paint(Style::Green, &format!("{clean} clean")),
                palette.paint(Style::Yellow, &format!("{pending} pending")),
            ];
            if *conflicts > 0 {
                parts.push(palette.paint(Style::Red, &format!("{conflicts} conflict(s)")));
            }
            parts.join(" · ")
        }
    });
    out.push('\n');

    if let OutputsView::Counts {
        orphans,
        json,
        local,
        ..
    } = &data.outputs
    {
        out.push_str(&format!("{:<8} ", "cleanup"));
        out.push_str(&if *orphans > 0 {
            palette.paint(Style::Magenta, &format!("{orphans} orphan(s)"))
        } else {
            format!("{orphans} orphan(s)")
        });
        out.push('\n');

        out.push_str(&format!("{:<8} ", "json"));
        out.push_str(&if *json > 0 {
            palette.paint(Style::Yellow, &format!("{json} change(s) pending"))
        } else {
            format!("{json} change(s) pending")
        });
        out.push('\n');

        out.push_str(&format!("{:<8} ", "local"));
        out.push_str(&if *local > 0 {
            palette.paint(
                Style::Yellow,
                &format!("{local} locally added file(s) kept"),
            )
        } else {
            format!("{local} locally added file(s)")
        });
        out.push('\n');
    }

    out
}

/// Render the configured outputs as a flow: name, source, destination.
pub fn render_outputs(config: &Config, palette: &Palette) -> String {
    if config.outputs.is_empty() {
        return format!("{}\n", palette.paint(Style::Dim, "no outputs configured"));
    }
    let rows: Vec<(String, String, String)> = config
        .outputs
        .iter()
        .map(|(name, output)| {
            let source = match &output.path {
                Some(path) => format!("{} · {path}", output.from),
                None => output.from.clone(),
            };
            (name.clone(), source, output.to.clone())
        })
        .collect();
    let name_width = rows.iter().map(|row| row.0.len()).max().unwrap_or(0);
    let source_width = rows.iter().map(|row| row.1.len()).max().unwrap_or(0);
    let mut out = String::new();
    for (name, source, to) in rows {
        out.push_str(&format!("{name:<name_width$}  {source:<source_width$}  "));
        out.push_str(&palette.paint(Style::Cyan, "→"));
        out.push_str(&format!(" {to}\n"));
    }
    out
}

/// Render the immediate children of a snapshot selection: directory
/// names in one column, right-aligned humanized sizes, and `·x` for
/// executable files.
pub fn render_children(
    files: &BTreeMap<String, SnapshotFile>,
    prefix: Option<&str>,
    palette: &Palette,
) -> String {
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
        return format!("{}\n", palette.paint(Style::Dim, "(empty)"));
    }
    let name_width = children.keys().map(|name| name.len()).max().unwrap_or(0);
    let mut rows: Vec<(bool, String, Option<String>, bool)> = Vec::new();
    for (name, is_dir) in &children {
        if *is_dir {
            rows.push((true, format!("{name}/"), None, false));
        } else {
            let file = &files[&format!("{prefix}{name}")];
            rows.push((
                false,
                name.clone(),
                Some(human_size(file.bytes.len())),
                file.executable,
            ));
        }
    }
    let size_width = rows
        .iter()
        .filter_map(|row| row.2.as_ref().map(|size| size.len()))
        .max()
        .unwrap_or(0);
    let mut out = String::new();
    for (is_dir, name, size, executable) in rows {
        if is_dir {
            out.push_str("d  ");
            let padded = format!("{:<width$}", name, width = name_width + 1);
            out.push_str(&palette.paint(Style::Cyan, padded.trim_end()));
            out.push('\n');
        } else {
            out.push_str("f  ");
            out.push_str(&format!("{name:<name_width$}  "));
            if let Some(size) = size {
                out.push_str(&format!("{size:>size_width$}"));
                if executable {
                    out.push_str(&format!(" {}", palette.paint(Style::Dim, "·x")));
                }
            }
            out.push('\n');
        }
    }
    out
}

/// Render a flat file listing with sizes: used by `show --rendered` on
/// directory outputs, where entries carry full destination paths.
pub fn render_listing(rows: &[(String, usize, bool)], palette: &Palette) -> String {
    if rows.is_empty() {
        return format!("{}\n", palette.paint(Style::Dim, "(empty)"));
    }
    let name_width = rows.iter().map(|row| row.0.len()).max().unwrap_or(0);
    let size_width = rows
        .iter()
        .map(|row| human_size(row.1).len())
        .max()
        .unwrap_or(0);
    let mut out = String::new();
    for (name, bytes, executable) in rows {
        out.push_str("f  ");
        out.push_str(&format!("{name:<name_width$}  "));
        out.push_str(&format!("{:>size_width$}", human_size(*bytes)));
        if *executable {
            out.push_str(&format!(" {}", palette.paint(Style::Dim, "·x")));
        }
        out.push('\n');
    }
    out
}

/// Render a one-line `sync` summary.
pub fn render_sync_summary(summary: &SyncSummary, palette: &Palette) -> String {
    if summary.written + summary.removed + summary.json_changed + summary.kept == 0 {
        format!(
            "{}\n",
            palette.paint(Style::BoldGreen, "everything up to date")
        )
    } else {
        let mut line = format!(
            "wrote {} file(s), removed {}, applied {} JSON change(s)",
            summary.written, summary.removed, summary.json_changed
        );
        if summary.kept > 0 {
            line.push_str(&format!(", kept {} locally added file(s)", summary.kept));
        }
        format!("{line}\n")
    }
}

/// Render the structured conflict refusal for `tack sync` without
/// `--force`. The caller prints it as an error; only the `error:`
/// prefix carries color.
pub fn render_conflicts(conflicts: &[(String, String)]) -> String {
    let width = conflicts
        .iter()
        .map(|(dest, _)| dest.len())
        .max()
        .unwrap_or(0);
    let mut out = String::from("refusing to overwrite hand edits without --force\n\n");
    for (dest, reason) in conflicts {
        out.push_str(&format!("  {dest:<width$}  {reason}\n"));
    }
    out.push_str("\nresolve the edits, or run: tack sync --force");
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::{FileReport, JsonReport, OrphanReport, OutputReport};
    use crate::input::SnapshotFile;

    fn file(bytes: usize, executable: bool) -> SnapshotFile {
        SnapshotFile {
            bytes: std::sync::Arc::new(vec![0; bytes]),
            executable,
        }
    }

    #[test]
    fn human_size_rounds_to_one_decimal() {
        assert_eq!(human_size(0), "0B");
        assert_eq!(human_size(84), "84B");
        assert_eq!(human_size(1024), "1.0K");
        assert_eq!(human_size(1536), "1.5K");
        assert_eq!(human_size(1_048_576), "1.0M");
        assert_eq!(human_size(1_073_741_824), "1.0G");
    }

    #[test]
    fn paint_wraps_only_when_enabled() {
        let plain = Palette::plain();
        assert_eq!(plain.paint(Style::Red, "x"), "x");
        let colored = Palette { enabled: true };
        assert_eq!(colored.paint(Style::Red, "x"), "\x1b[31mx\x1b[0m");
        assert_eq!(colored.paint(Style::BoldGreen, "x"), "\x1b[1;32mx\x1b[0m");
    }

    fn report_with(actions: Vec<Action>, orphan: bool, json: bool) -> Report {
        let files: Vec<FileReport> = actions
            .iter()
            .map(|action| FileReport {
                dest: "vendor/guide.md".to_string(),
                planned: None,
                action: action.clone(),
            })
            .collect();
        let mut report = Report {
            outputs: vec![OutputReport {
                name: "guide".to_string(),
                to: "vendor/guide.md".to_string(),
                is_file_output: true,
                files,
            }],
            ..Report::default()
        };
        if orphan {
            report.orphans.push(OrphanReport {
                name: "old".to_string(),
                path: "vendor/old".to_string(),
                files: vec![FileReport {
                    dest: "vendor/old/a.md".to_string(),
                    planned: None,
                    action: Action::Remove {
                        reason: "dropped output",
                    },
                }],
            });
        }
        if json {
            report.json.push(JsonReport {
                file: "cfg/settings.json".to_string(),
                created: true,
                merged: serde_json::json!({"enabled": true}),
                changes: Vec::new(),
            });
        }
        report
    }

    #[test]
    fn check_renders_clean_verdict() {
        let report = report_with(vec![Action::Clean], false, false);
        let rendered = render_check(&report, &Palette::plain());
        assert_eq!(
            rendered,
            "CLEAN      1 file(s) up to date\n\neverything up to date\n"
        );
    }

    #[test]
    fn check_renders_pending_orphans_and_json() {
        let report = report_with(vec![Action::Write { reason: "new file" }], true, true);
        let rendered = render_check(&report, &Palette::plain());
        assert_eq!(
            rendered,
            "PENDING  vendor/guide.md    new file\n\
             REMOVE   vendor/old/        dropped output `old` · 1 file(s)\n\
             JSON     cfg/settings.json  will create\n\
             \n\
             1 pending · 1 orphan(s) · 1 JSON change(s) — run `tack sync`\n"
        );
    }

    #[test]
    fn check_renders_upstream_removals_and_local_files() {
        let mut report = report_with(vec![Action::Clean], false, false);
        let output = &mut report.outputs[0];
        output.is_file_output = false;
        output.to = "vendor/templates".to_string();
        output.files.push(FileReport {
            dest: "vendor/templates/gone.md".to_string(),
            planned: None,
            action: Action::Remove {
                reason: "removed upstream",
            },
        });
        output.files.push(FileReport {
            dest: "vendor/templates/notes.txt".to_string(),
            planned: None,
            action: Action::Local {
                reason: "locally added inside a managed directory output",
            },
        });
        let rendered = render_check(&report, &Palette::plain());
        assert_eq!(
            rendered,
            "REMOVE   vendor/templates/  1 file(s) removed upstream\n\
             LOCAL    vendor/templates/  1 locally added file(s) kept · `tack sync --force` removes them\n\
             CLEAN                       1 file(s) up to date\n\
             \n\
             1 locally added file(s) kept — run `tack sync`\n"
        );
    }

    #[test]
    fn check_lists_json_value_changes() {
        let mut report = report_with(vec![Action::Clean], false, false);
        report.json.push(JsonReport {
            file: "cfg/state.json".to_string(),
            created: false,
            merged: serde_json::json!({"mode": "strict"}),
            changes: vec![r#"mode: "loose" -> "strict""#.to_string()],
        });
        let rendered = render_check(&report, &Palette::plain());
        assert_eq!(
            rendered,
            "JSON     cfg/state.json  update pending · mode: \"loose\" -> \"strict\"\n\
             CLEAN                    1 file(s) up to date\n\
             \n\
             1 JSON change(s) — run `tack sync`\n"
        );
    }

    #[test]
    fn check_renders_conflicts_first() {
        let report = report_with(
            vec![Action::Conflict {
                reason: "managed file was hand-edited".to_string(),
            }],
            false,
            false,
        );
        let rendered = render_check(&report, &Palette::plain());
        assert_eq!(
            rendered,
            "CONFLICT vendor/guide.md  managed file was hand-edited\n\
             \n\
             1 conflict(s) — resolve, then `tack sync`, or `tack sync --force`\n"
        );
    }

    #[test]
    fn status_renders_aligned_blocks() {
        let data = StatusData {
            root: PathBuf::from("/tmp/p"),
            lock: LockView::Fresh(2),
            manifest: Some(3),
            outputs: OutputsView::Counts {
                clean: 2,
                pending: 1,
                conflicts: 0,
                orphans: 1,
                json: 2,
                local: 0,
            },
        };
        let rendered = render_status(&data, &Palette::plain());
        assert_eq!(
            rendered,
            "project  /tmp/p\n\
             lock     fresh · 2 input(s)\n\
             manifest present · 3 output(s)\n\
             outputs  2 clean · 1 pending\n\
             cleanup  1 orphan(s)\n\
             json     2 change(s) pending\n\
             local    0 locally added file(s)\n"
        );
    }

    #[test]
    fn status_renders_local_files_when_present() {
        let data = StatusData {
            root: PathBuf::from("/tmp/p"),
            lock: LockView::Fresh(1),
            manifest: Some(1),
            outputs: OutputsView::Counts {
                clean: 1,
                pending: 0,
                conflicts: 0,
                orphans: 0,
                json: 0,
                local: 2,
            },
        };
        let rendered = render_status(&data, &Palette::plain());
        assert_eq!(
            rendered,
            "project  /tmp/p\n\
             lock     fresh · 1 input(s)\n\
             manifest present · 1 output(s)\n\
             outputs  1 clean · 0 pending\n\
             cleanup  0 orphan(s)\n\
             json     0 change(s) pending\n\
             local    2 locally added file(s) kept\n"
        );
    }

    #[test]
    fn status_renders_unavailable_outputs() {
        let data = StatusData {
            root: PathBuf::from("/tmp/p"),
            lock: LockView::Missing,
            manifest: None,
            outputs: OutputsView::Unknown("lock is not fresh — run `tack update`".into()),
        };
        let rendered = render_status(&data, &Palette::plain());
        assert_eq!(
            rendered,
            "project  /tmp/p\n\
             lock     missing (run `tack update`)\n\
             manifest missing\n\
             outputs  unavailable · lock is not fresh — run `tack update`\n"
        );
    }

    #[test]
    fn children_align_and_mark_executables() {
        let mut files = BTreeMap::new();
        files.insert("assets/logo.png".to_string(), file(2048, false));
        files.insert("build.sh".to_string(), file(84, true));
        files.insert("readme.md".to_string(), file(114, false));
        let rendered = render_children(&files, None, &Palette::plain());
        assert_eq!(
            rendered,
            "d  assets/\n\
             f  build.sh    84B ·x\n\
             f  readme.md  114B\n"
        );
    }

    #[test]
    fn conflicts_align_the_reason_column() {
        let rendered = render_conflicts(&[
            (
                "vendor/guide.md".to_string(),
                "managed file was hand-edited".to_string(),
            ),
            (
                "vendor/old/notes.md".to_string(),
                "hand-edited while source also changed".to_string(),
            ),
        ]);
        let expected = concat!(
            "refusing to overwrite hand edits without --force\n",
            "\n",
            "  vendor/guide.md      managed file was hand-edited\n",
            "  vendor/old/notes.md  hand-edited while source also changed\n",
            "\n",
            "resolve the edits, or run: tack sync --force",
        );
        assert_eq!(rendered, expected);
    }

    #[test]
    fn sync_summary_matches_check_verdicts() {
        let clean = crate::engine::SyncSummary::default();
        assert_eq!(
            render_sync_summary(&clean, &Palette::plain()),
            "everything up to date\n"
        );
        let busy = crate::engine::SyncSummary {
            written: 3,
            removed: 1,
            kept: 0,
            json_changed: 2,
        };
        assert_eq!(
            render_sync_summary(&busy, &Palette::plain()),
            "wrote 3 file(s), removed 1, applied 2 JSON change(s)\n"
        );
        let keeping = crate::engine::SyncSummary {
            kept: 1,
            ..crate::engine::SyncSummary::default()
        };
        assert_eq!(
            render_sync_summary(&keeping, &Palette::plain()),
            "wrote 0 file(s), removed 0, applied 0 JSON change(s), \
             kept 1 locally added file(s)\n"
        );
    }
}
