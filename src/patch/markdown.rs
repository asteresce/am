//! Markdown frontmatter patches.
//!
//! Frontmatter is a block delimited by `---` lines at the very start of a
//! file, holding flat `key: scalar` pairs. When Markdown patching is
//! active on an output, the entry file's frontmatter syntax is always
//! validated, a leading UTF-8 BOM is stripped, and CRLF line endings are
//! normalized to LF. Authored fields form the merge base when
//! `sourceFrontmatter` is true (the default); global frontmatter defaults
//! merge next, then per-output values, which override global keys. Every
//! non-entry file is copied verbatim.
//!
//! Without `patch.markdown`, outputs are copied byte-for-byte and none of
//! this runs.

use anyhow::{Context as _, Result, bail, ensure};
use serde_json::Value;
use std::collections::BTreeMap;

/// Ordered frontmatter fields with unique keys.
#[derive(Debug, Clone, Default)]
pub struct Frontmatter {
    entries: Vec<(String, Value)>,
}

impl Frontmatter {
    pub fn get(&self, key: &str) -> Option<&Value> {
        self.entries
            .iter()
            .find(|(name, _)| name == key)
            .map(|(_, value)| value)
    }

    /// Set a key in place when it exists, append it otherwise.
    pub fn set(&mut self, key: &str, value: Value) {
        if let Some(entry) = self.entries.iter_mut().find(|(name, _)| name == key) {
            entry.1 = value;
        } else {
            self.entries.push((key.to_string(), value));
        }
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn iter(&self) -> impl Iterator<Item = &(String, Value)> {
        self.entries.iter()
    }
}

/// Strip a leading UTF-8 BOM.
pub fn strip_bom(bytes: &[u8]) -> &[u8] {
    bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(bytes)
}

/// Parse a scalar frontmatter value.
///
/// `true`/`false` are booleans, `null` is null, integers and floats are
/// numbers, and double-quoted JSON strings are strings; anything else is
/// a bare string.
pub fn parse_scalar(raw: &str) -> Result<Value> {
    if raw.is_empty() {
        return Ok(Value::Null);
    }
    if raw == "true" {
        return Ok(Value::Bool(true));
    }
    if raw == "false" {
        return Ok(Value::Bool(false));
    }
    if raw == "null" {
        return Ok(Value::Null);
    }
    if raw.starts_with('"') {
        let value: Value = serde_json::from_str(raw)
            .with_context(|| format!("malformed frontmatter value `{raw}`"))?;
        ensure!(value.is_string(), "malformed frontmatter value `{raw}`");
        return Ok(value);
    }
    if let Ok(number) = raw.parse::<i64>() {
        return Ok(Value::Number(number.into()));
    }
    if let Ok(number) = raw.parse::<f64>()
        && let Some(number) = serde_json::Number::from_f64(number)
    {
        return Ok(Value::Number(number));
    }
    Ok(Value::String(raw.to_string()))
}

/// Whether a bare string value would be ambiguous and needs quoting.
fn needs_quoting(raw: &str) -> bool {
    if raw.is_empty() {
        return true;
    }
    if raw != raw.trim() || raw.contains(':') || raw.contains('#') {
        return true;
    }
    if raw.contains('"') || raw.contains('\'') || raw.contains('\\') {
        return true;
    }
    if raw.starts_with('-') || raw.starts_with('[') || raw.starts_with('{') {
        return true;
    }
    matches!(
        raw,
        "true" | "false" | "null" | "Null" | "NULL" | "True" | "False" | "~"
    ) || raw.parse::<i64>().is_ok()
        || raw.parse::<f64>().is_ok()
}

/// Render a scalar frontmatter value.
pub fn render_scalar(value: &Value) -> Result<String> {
    match value {
        Value::Bool(true) => Ok("true".into()),
        Value::Bool(false) => Ok("false".into()),
        Value::Null => Ok("null".into()),
        Value::Number(number) => Ok(number.to_string()),
        Value::String(raw) => {
            if needs_quoting(raw) {
                serde_json::to_string(raw).with_context(|| "failed to render a frontmatter string")
            } else {
                Ok(raw.clone())
            }
        }
        other => bail!("frontmatter value {other} is not a scalar"),
    }
}

/// Parse frontmatter from already BOM-stripped, LF-normalized text.
///
/// Returns `None` when the text does not start with a frontmatter block:
/// the first line must be exactly `---`. Returns the parsed fields and the
/// body following the closing delimiter.
pub fn parse(text: &str) -> Result<Option<(Frontmatter, &str)>> {
    let after_open = if let Some(after_open) = text.strip_prefix("---\n") {
        after_open
    } else if text == "---" {
        ""
    } else {
        return Ok(None);
    };
    let mut frontmatter = Frontmatter::default();
    let mut offset = 0;
    for line in after_open.split_inclusive('\n') {
        offset += line.len();
        let body = line.strip_suffix('\n').unwrap_or(line);
        if body == "---" {
            return Ok(Some((frontmatter, &after_open[offset..])));
        }
        if body.is_empty() {
            if offset >= after_open.len() {
                bail!("frontmatter block is not closed with a `---` line");
            }
            bail!("frontmatter contains an empty line; keys must be `key: value` pairs");
        }
        let (key, value) = body
            .split_once(':')
            .with_context(|| format!("malformed frontmatter line `{body}`"))?;
        ensure!(
            !key.is_empty() && key.trim() == key,
            "malformed frontmatter key in line `{body}`"
        );
        let value = value.strip_prefix(' ').unwrap_or(value);
        let parsed = parse_scalar(value.trim_end())?;
        ensure!(
            frontmatter.get(key).is_none(),
            "duplicate frontmatter key `{key}`"
        );
        frontmatter.set(key, parsed);
    }
    bail!("frontmatter block is not closed with a `---` line");
}

/// Render a frontmatter block with its opening and closing delimiters.
pub fn render(frontmatter: &Frontmatter) -> Result<String> {
    let mut out = String::from("---\n");
    for (key, value) in frontmatter.iter() {
        out.push_str(key);
        out.push_str(": ");
        out.push_str(&render_scalar(value)?);
        out.push('\n');
    }
    out.push_str("---\n");
    Ok(out)
}

/// Apply a Markdown patch to one entry file.
///
/// `global` and `per_output` are merged over the authored fields (when
/// `source_frontmatter` is true) in that order.
pub fn apply_patch(
    bytes: &[u8],
    source_frontmatter: bool,
    global: &BTreeMap<String, Value>,
    per_output: &BTreeMap<String, Value>,
) -> Result<Vec<u8>> {
    let stripped = strip_bom(bytes);
    let text = String::from_utf8(stripped.to_vec())
        .with_context(|| "Markdown entry is not valid UTF-8")?;
    let text = text.replace("\r\n", "\n");

    let parsed = parse(&text)?;
    let mut frontmatter = match &parsed {
        Some((authored, _)) if source_frontmatter => authored.clone(),
        _ => Frontmatter::default(),
    };
    for (key, value) in global.iter().chain(per_output.iter()) {
        frontmatter.set(key, value.clone());
    }

    let body = match parsed {
        Some((_, body)) => body.to_string(),
        None => text,
    };

    let mut out = String::new();
    if !frontmatter.is_empty() {
        out.push_str(&render(&frontmatter)?);
    }
    out.push_str(&body);
    Ok(out.into_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn map(values: &[(&str, Value)]) -> BTreeMap<String, Value> {
        values
            .iter()
            .map(|(key, value)| (key.to_string(), value.clone()))
            .collect()
    }

    #[test]
    fn parses_scalars() {
        assert_eq!(parse_scalar("true").unwrap(), json!(true));
        assert_eq!(parse_scalar("42").unwrap(), json!(42));
        assert_eq!(parse_scalar("2.5").unwrap(), json!(2.5));
        assert_eq!(parse_scalar("null").unwrap(), json!(null));
        assert_eq!(parse_scalar("hello world").unwrap(), json!("hello world"));
        assert_eq!(parse_scalar("\"a: b\"").unwrap(), json!("a: b"));
        assert!(parse_scalar("\"unterminated").is_err());
    }

    #[test]
    fn parses_frontmatter_blocks() {
        let (frontmatter, body) = parse("---\ntitle: Guide\nowner: platform\n---\nbody\n")
            .unwrap()
            .unwrap();
        assert_eq!(frontmatter.get("title"), Some(&json!("Guide")));
        assert_eq!(frontmatter.get("owner"), Some(&json!("platform")));
        assert_eq!(body, "body\n");
    }

    #[test]
    fn text_without_frontmatter_yields_none() {
        assert!(parse("# Guide\n").unwrap().is_none());
        assert!(parse("").unwrap().is_none());
        // A longer dash rule is not a frontmatter delimiter.
        assert!(parse("----\n").unwrap().is_none());
    }

    #[test]
    fn unterminated_block_is_malformed() {
        assert!(parse("---\ntitle: x\n").is_err());
    }

    #[test]
    fn duplicate_keys_are_malformed() {
        assert!(parse("---\na: 1\na: 2\n---\n").is_err());
    }

    #[test]
    fn malformed_lines_are_rejected() {
        assert!(parse("---\nno colon here\n---\n").is_err());
        assert!(parse("---\n: empty key\n---\n").is_err());
    }

    #[test]
    fn renders_the_block_exactly() {
        let text = "---\ntitle: Project guide\ncount: 3\n---\n# Body\n";
        let (frontmatter, body) = parse(text).unwrap().unwrap();
        assert_eq!(
            render(&frontmatter).unwrap(),
            "---\ntitle: Project guide\ncount: 3\n---\n"
        );
        assert_eq!(body, "# Body\n");
    }

    #[test]
    fn quotes_ambiguous_strings() {
        let mut frontmatter = Frontmatter::default();
        frontmatter.set("note", json!("true story: yes"));
        assert_eq!(
            render(&frontmatter).unwrap(),
            "---\nnote: \"true story: yes\"\n---\n"
        );
    }

    #[test]
    fn apply_patch_merges_global_then_per_output() {
        let source = b"---\ntitle: Old\n---\nbody\n";
        let patched = apply_patch(
            source,
            true,
            &map(&[("owner", json!("platform"))]),
            &map(&[("title", json!("New")), ("extra", json!(1))]),
        )
        .unwrap();
        let text = String::from_utf8(patched).unwrap();
        let (frontmatter, body) = parse(&text).unwrap().unwrap();
        assert_eq!(frontmatter.get("title"), Some(&json!("New")));
        assert_eq!(frontmatter.get("owner"), Some(&json!("platform")));
        assert_eq!(frontmatter.get("extra"), Some(&json!(1)));
        assert_eq!(body, "body\n");
    }

    #[test]
    fn source_frontmatter_false_discards_authored_fields() {
        let source = b"---\nsecret: yes\n---\nbody\n";
        let patched = apply_patch(source, false, &map(&[]), &map(&[])).unwrap();
        // No fields remain, so no block is written at all.
        assert_eq!(patched, b"body\n");
    }
    #[test]
    fn validates_source_frontmatter_even_when_discarded() {
        let source = b"---\nbroken\n---\nbody\n";
        assert!(apply_patch(source, false, &map(&[]), &map(&[])).is_err());
    }

    #[test]
    fn accepts_bom_and_crlf() {
        let source = b"\xEF\xBB\xBF---\r\ntitle: Old\r\n---\r\nbody\r\n";
        let patched = apply_patch(
            source,
            true,
            &map(&[("owner", json!("platform"))]),
            &map(&[]),
        )
        .unwrap();
        let text = String::from_utf8(patched).unwrap();
        assert!(text.starts_with("---\n"));
        let (frontmatter, body) = parse(&text).unwrap().unwrap();
        assert_eq!(frontmatter.get("owner"), Some(&json!("platform")));
        assert_eq!(body, "body\n");
    }

    #[test]
    fn adds_frontmatter_to_files_without_one() {
        let patched = apply_patch(
            b"# Guide\n",
            true,
            &map(&[("title", json!("Guide"))]),
            &map(&[]),
        )
        .unwrap();
        assert_eq!(
            String::from_utf8(patched).unwrap(),
            "---\ntitle: Guide\n---\n# Guide\n"
        );
    }
}
