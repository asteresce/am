//! Typed model of the `tack` configuration file.
//!
//! Every struct uses `#[serde(deny_unknown_fields)]` so that unknown keys
//! fail loudly, and every identifier-keyed map is a [`UniqueMap`] so that
//! duplicate names fail loudly too. Input and output names are stable
//! `BTreeMap` keys so that derived behavior is deterministic.
//!
//! `path` is optional on an output: omitting it selects the entire input.
//! `to` is an exact project-relative destination.

use anyhow::Context as _;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::marker::PhantomData;
use std::ops::{Deref, DerefMut};

/// A [`BTreeMap`] that rejects duplicate keys while deserializing.
///
/// serde's derived struct handling already fails on repeated fields, but
/// plain maps silently keep the last occurrence. Names in `tack.json` and
/// `.tack/tack.lock` are stable identifiers, so a repeated key is a mistake that
/// must fail loudly instead of shadowing an entry.
#[derive(Debug, Clone, Serialize)]
#[serde(transparent)]
pub struct UniqueMap<K: Ord, V>(BTreeMap<K, V>);

impl<K: Ord, V> UniqueMap<K, V> {
    pub fn new() -> Self {
        Self(BTreeMap::new())
    }
}

impl<K: Ord, V> Default for UniqueMap<K, V> {
    fn default() -> Self {
        Self::new()
    }
}

impl<K: Ord, V> Deref for UniqueMap<K, V> {
    type Target = BTreeMap<K, V>;

    fn deref(&self) -> &BTreeMap<K, V> {
        &self.0
    }
}

impl<K: Ord, V> DerefMut for UniqueMap<K, V> {
    fn deref_mut(&mut self) -> &mut BTreeMap<K, V> {
        &mut self.0
    }
}

impl<'de, K, V> Deserialize<'de> for UniqueMap<K, V>
where
    K: Deserialize<'de> + Ord + std::fmt::Display,
    V: Deserialize<'de>,
{
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct Visitor<K, V>(PhantomData<(K, V)>);

        impl<'de, K, V> serde::de::Visitor<'de> for Visitor<K, V>
        where
            K: Deserialize<'de> + Ord + std::fmt::Display,
            V: Deserialize<'de>,
        {
            type Value = UniqueMap<K, V>;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("a map with unique keys")
            }

            fn visit_map<A>(self, mut access: A) -> Result<Self::Value, A::Error>
            where
                A: serde::de::MapAccess<'de>,
            {
                let mut map = BTreeMap::new();
                while let Some((key, value)) = access.next_entry::<K, V>()? {
                    if map.contains_key(&key) {
                        return Err(serde::de::Error::custom(format!("duplicate key `{key}`")));
                    }
                    map.insert(key, value);
                }
                Ok(UniqueMap(map))
            }
        }

        deserializer.deserialize_map(Visitor(PhantomData))
    }
}

/// Top-level `tack` configuration document.
#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// Configuration schema version; must be `1`.
    pub version: u32,
    /// Global patch defaults.
    #[serde(default)]
    pub patch: GlobalPatch,
    /// Named inputs; names are stable identifiers.
    pub inputs: UniqueMap<String, Input>,
    /// Named outputs; names are stable identifiers.
    pub outputs: UniqueMap<String, Output>,
}

/// The name of the configuration file at the project root.
pub const CONFIG_FILE: &str = "tack.json";

/// Global patch defaults applied to project-owned files and opted-in outputs.
#[derive(Debug, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct GlobalPatch {
    /// Defaults for outputs that opt into Markdown patching.
    ///
    /// May not contain `entryFile`: entry selection belongs to an individual
    /// output, and `GlobalMarkdownPatch` rejects that key.
    #[serde(default)]
    pub markdown: Option<GlobalMarkdownPatch>,
    /// Patches that always apply to project-owned JSON files.
    #[serde(default)]
    pub json: Vec<JsonPatch>,
}

/// Global Markdown patch defaults; `entryFile` is forbidden here.
#[derive(Debug, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct GlobalMarkdownPatch {
    /// Whether authored frontmatter fields are used as the merge base.
    /// Defaults to `true` when absent.
    pub source_frontmatter: Option<bool>,
    /// Frontmatter keys applied after the source frontmatter.
    #[serde(default)]
    pub frontmatter: UniqueMap<String, serde_json::Value>,
}

/// One JSON merge patch targeting a project-relative file.
#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct JsonPatch {
    /// Exact project-relative target path.
    pub file: String,
    /// Content merged into the target file.
    pub content: serde_json::Value,
}

/// A named pinned input.
#[derive(Debug, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "lowercase", deny_unknown_fields)]
pub enum Input {
    /// A filesystem path; relative paths resolve from the project root.
    Local {
        /// Source path.
        path: String,
    },
    /// A Git repository read through system Git.
    Git {
        /// Repository URL.
        url: String,
        /// Branch, tag, or other ref; resolved to a full commit.
        #[serde(rename = "ref")]
        git_ref: Option<String>,
        /// Locked full commit hash.
        rev: Option<String>,
    },
}

/// A named reconciled output.
#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Output {
    /// Name of the input this output is sourced from.
    pub from: String,
    /// Optional selection inside the input; omitting it selects the entire
    /// input.
    #[serde(default)]
    pub path: Option<String>,
    /// Exact project-relative destination.
    pub to: String,
    /// Per-output patches; a kind runs only when the output opts into it.
    #[serde(default)]
    pub patch: Option<OutputPatch>,
}

/// Per-output patches merging over the global defaults.
#[derive(Debug, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct OutputPatch {
    /// Markdown patching; forbidden for non-`.md` outputs.
    #[serde(default)]
    pub markdown: Option<OutputMarkdownPatch>,
    /// JSON merge patches applied after global patches, in output-name order.
    #[serde(default)]
    pub json: Vec<JsonPatch>,
}

/// Per-output Markdown patch values.
#[derive(Debug, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct OutputMarkdownPatch {
    /// Required entry file for directory outputs; forbidden for file outputs.
    #[serde(default)]
    pub entry_file: Option<String>,
    /// Whether authored frontmatter fields are used as the merge base.
    /// Defaults to `true` when absent.
    pub source_frontmatter: Option<bool>,
    /// Frontmatter keys applied last; per-output keys override global keys.
    #[serde(default)]
    pub frontmatter: UniqueMap<String, serde_json::Value>,
}

impl Config {
    /// Path of the configuration file inside a project root.
    pub fn path(root: &std::path::Path) -> std::path::PathBuf {
        root.join(CONFIG_FILE)
    }

    /// Load and deserialize the configuration file from a project root.
    pub fn load(root: &std::path::Path) -> anyhow::Result<Config> {
        let path = Self::path(root);
        let bytes =
            std::fs::read(&path).with_context(|| format!("failed to read `{}`", path.display()))?;
        serde_json::from_slice(&bytes)
            .with_context(|| format!("invalid configuration in `{}`", path.display()))
    }

    /// Whether an output opts into Markdown patching.
    pub fn output_markdown<'a>(&self, output: &'a Output) -> Option<&'a OutputMarkdownPatch> {
        output.patch.as_ref()?.markdown.as_ref()
    }
}
