//! `omniput-config`: declarative cotomet (`.ctmt`) configuration types and validation.
//!
//! # Rule Model
//!
//! Following `tmtroot/architecture.tmt`, each remap rule is a map entry with
//! `when:` (implicit logical AND over one or more conditions) and `do:` (one or
//! more actions in order). Keys are always referred to by canonical name
//! ([`KeyName`]), never by numeric code, and resolve to Linux evdev codes via
//! [`omniput_proto::KeyCode`].
//!
//! Vocabulary modeled in this crate:
//! - Conditions: `app(...)`, `device(...)`, `to(pc(...))`, `layer(...)`, `not(...)`
//! - Actions: `remap(from, to)`, `swap(a, b)`, `map(chord(...), to)`,
//!   `tap_hold(from, tap, hold, ms: ...)` with `layer(...)`,
//!   `layer_hold(from, layer)`, `layer_toggle(from, layer)`
//!
//! # Cotomet Calls and Serde Mapping (Observed Behavior & Gaps)
//!
//! Inspection of `cotomet` (`serde_cotomet`) at the pinned git revision shows:
//!
//! 1. **How `serde_cotomet` maps Rust enums today:**
//!    - Unit variants serialize/deserialize as bare or quoted text scalars
//!      (`Value::Scalar(Scalar::Text("Variant"))`).
//!    - Newtype, tuple, and struct variants serialize/deserialize as a
//!      single-entry named tuple (`(Variant: payload)`).
//! 2. **Gap 1 — `Value::Call` has no Serde support in `serde_cotomet`:**
//!    `cotomet::parse_file` parses `to(pc("desktop"))`, `swap(LeftCtrl, LeftMeta)`,
//!    `app("firefox")`, etc. into `Value::Call(name, tuple)` AST nodes, and
//!    `serde_cotomet::de::ValueDeserializer` explicitly rejects `Value::Call`
//!    with `"call syntax `<name>(...)` has no serde equivalent (got N arg(s))"`.
//!    Additionally, `tap_hold(CapsLock, layer("nav"), ms: 200)` mixes unnamed
//!    positional arguments and named keyword arguments inside one call tuple,
//!    whereas `serde_cotomet` drops named entries when deserializing sequences/tuples
//!    and drops unnamed entries when deserializing maps/structs.
//! 3. **Gap 2 — `serde_cotomet::Error::Data` has no source line/column:**
//!    Syntax errors from `cotomet::parse_file` carry `line`, `column`, and
//!    `offset`, whereas data/schema errors from `cotomet::from_value` only carry
//!    a structural key/index path (`Vec<Segment>`), not a file line or column.
//!
//! Per `AGENTS.md`, `omniput-config` does **not** bypass `serde_cotomet` with a
//! custom `cotomet::Value` AST interpreter. [`parse_rules`] delegates parsing
//! to `cotomet::parse_file` and deserialization to `cotomet::from_value`,
//! awaiting upstream `tomet` support for `Value::Call` serde mapping and
//! span-bearing data errors.

pub mod logging;
pub mod state;
pub mod trust;
pub mod user;

pub use cotomet;
pub use state::{
    GroupMemberState, LayoutAdjacency, LayoutAxis, LayoutDirection, LayoutEntry, LayoutRelation,
    MANAGED_STATE_HEADER, ManagedState, MergeOutcome, STATE_VERSION, SyncStamp,
    default_managed_state_path, materialize_adjacencies, parse_managed_state, render_managed_state,
    validate_managed_state,
};
pub use trust::{
    GroupInfo, LocalIdentityData, TRUST_STORE_VERSION, TrustMode, TrustScope, TrustStoreData,
    TrustedPeerRecord, parse_trust_store, render_trust_store,
};
pub use user::{
    CORE_CONFIG_KEYS, ConfigLayerInput, DEFAULT_EMERGENCY_WINDOW_MS, DEFAULT_POINTER_SPEED_FACTOR,
    EmergencyConfig, EmergencyProvenance, HotkeyConfig, HotkeyProvenance, LayerKind,
    MAX_EMERGENCY_COUNT, MAX_POINTER_SPEED_FACTOR, MergedUserConfig, ModuleSectionLayer,
    PartialEmergencyConfig, PartialHotkeyConfig, PartialPointerConfig, PartialUserConfig,
    PointerConfig, UserConfig, UserConfigProvenance, ValueOrigin, default_device_name,
    default_user_config_path, format_pointer_speed_snippet, is_core_config_key,
    load_layered_user_config, merge_cotomet_values, merge_user_config_layers,
    parse_module_section_value, parse_partial_user_config, parse_user_config,
    render_module_section_value, render_partial_user_config, render_user_config,
    validate_pointer_speed_factor,
};

use std::collections::HashSet;
use std::fmt;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use omniput_proto::KeyCode;
use serde::de::{self, MapAccess, Visitor};
use serde::ser::SerializeMap;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use thiserror::Error;

/// A validated canonical key name backed by a Linux evdev [`KeyCode`].
///
/// Deserializes strictly from a text scalar (never from an integer or float)
/// and resolves via [`KeyCode::from_name`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct KeyName(pub KeyCode);

impl KeyName {
    /// Returns the underlying Linux evdev [`KeyCode`].
    #[must_use]
    pub const fn code(self) -> KeyCode {
        self.0
    }
}

impl Serialize for KeyName {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let name = self.0.name().ok_or_else(|| {
            serde::ser::Error::custom(format!("key code {} has no canonical name", self.0.raw()))
        })?;
        serializer.serialize_str(name)
    }
}

impl<'de> Deserialize<'de> for KeyName {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        // Use `deserialize_any` rather than `deserialize_str` so `serde_cotomet`
        // does not coerce numeric scalars (`58`) into strings.
        struct KeyVisitor;

        impl Visitor<'_> for KeyVisitor {
            type Value = KeyName;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a canonical key name string (never a numeric keycode)")
            }

            fn visit_str<E: de::Error>(self, v: &str) -> Result<Self::Value, E> {
                KeyCode::from_name(v)
                    .map(KeyName)
                    .ok_or_else(|| E::custom(format!("unknown key name `{v}`")))
            }
        }

        deserializer.deserialize_any(KeyVisitor)
    }
}

/// Target selector used by `to(...)` conditions.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Target {
    /// Match when input is routed to the named peer PC (`pc("desktop")`).
    Pc(String),
}

/// Condition under which a remap rule is active.
///
/// Multiple conditions in a rule's `when:` field combine with implicit logical AND.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Condition {
    /// Match focused application name or pattern (`app("firefox")`).
    App(String),
    /// Match input device name or glob pattern (`device("Wacom*")`).
    Device(String),
    /// Match destination PC (`to(pc("desktop"))`).
    To(Target),
    /// Match when the named layer is active (`layer("nav")`).
    Layer(String),
    /// Logical negation (`not(...)`).
    Not(Box<Condition>),
}

/// Key combination used in `map(chord(...), to)`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Chord(pub Vec<KeyName>);

/// Destination of the hold branch in `tap_hold(...)`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HoldTarget {
    /// Hold behaves as a key.
    Key(KeyName),
    /// Hold activates a named layer (`layer("nav")`).
    Layer(String),
}

/// Maximum allowed tap-hold timeout in milliseconds.
pub const MAX_TAP_HOLD_MS: u32 = 5_000;

/// Action performed by a remap rule.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Action {
    /// Unconditional single-key mapping: `remap(from, to)`.
    Remap(KeyName, KeyName),
    /// Symmetric swap of two keys: `swap(a, b)`.
    Swap(KeyName, KeyName),
    /// Map a key chord to an output key: `map(chord(...), to)`.
    Map(Chord, KeyName),
    /// Dual-role key on tap vs hold: `tap_hold(from, tap, hold, ms: ...)`.
    TapHold {
        from: KeyName,
        tap: KeyName,
        hold: HoldTarget,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        ms: Option<u32>,
    },
    /// Momentarily activate a named layer while `from` is held (`MO`).
    LayerHold { from: KeyName, layer: String },
    /// Toggle a named layer on or off on each press of `from` (`TG`).
    LayerToggle { from: KeyName, layer: String },
}

/// A single remap rule with `when:` conditions and `do:` actions.
///
/// An empty `when:` (written `when: ()` or omitted) matches unconditionally for
/// local and source pipelines on this PC.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Rule {
    #[serde(default, with = "one_or_many")]
    pub when: Vec<Condition>,
    #[serde(rename = "do", with = "one_or_many")]
    pub r#do: Vec<Action>,
}

/// A named remap rule entry as written in a `.ctmt` file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NamedRule {
    pub name: String,
    pub rule: Rule,
}

/// Ordered collection of named remap rules parsed from a `.ctmt` file.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RuleSet {
    pub rules: Vec<NamedRule>,
}

impl Serialize for RuleSet {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(Some(self.rules.len()))?;
        for entry in &self.rules {
            map.serialize_entry(&entry.name, &entry.rule)?;
        }
        map.end()
    }
}

impl<'de> Deserialize<'de> for RuleSet {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct RuleSetVisitor;

        impl<'de> Visitor<'de> for RuleSetVisitor {
            type Value = RuleSet;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a map of named remap rules")
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut rules = Vec::new();
                let mut seen = HashSet::new();
                while let Some((name, rule)) = map.next_entry::<String, Rule>()? {
                    if !seen.insert(name.clone()) {
                        return Err(de::Error::custom(format!("duplicate rule `{name}`")));
                    }
                    rules.push(NamedRule { name, rule });
                }
                Ok(RuleSet { rules })
            }
        }

        deserializer.deserialize_map(RuleSetVisitor)
    }
}

mod one_or_many {
    use super::*;

    pub fn serialize<S: Serializer, T: Serialize>(
        items: &[T],
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        if items.len() == 1 {
            items[0].serialize(serializer)
        } else {
            items.serialize(serializer)
        }
    }

    pub fn deserialize<'de, D: Deserializer<'de>, T: Deserialize<'de>>(
        deserializer: D,
    ) -> Result<Vec<T>, D::Error> {
        // Distinguish sequences from single values (which may themselves be
        // single-entry maps representing enum variants in serde_cotomet).
        struct OneOrManyVisitor<T>(std::marker::PhantomData<T>);

        impl<'de, T: Deserialize<'de>> Visitor<'de> for OneOrManyVisitor<T> {
            type Value = Vec<T>;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a single item or a list of items")
            }

            fn visit_seq<A: de::SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                let mut items = Vec::new();
                while let Some(item) = seq.next_element()? {
                    items.push(item);
                }
                Ok(items)
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                // `serde_cotomet` represents an empty tuple `()` as a 0-entry
                // map when `deserialize_any` is called. Peek the first key so
                // `when: ()` decodes to `Vec::new()`, while non-empty maps
                // decode as a single item (such as an enum variant).
                let Some(first_key) = map.next_key::<String>()? else {
                    return Ok(Vec::new());
                };
                struct FirstKeyMapAccess<A> {
                    first_key: Option<String>,
                    rest: A,
                }
                impl<'de, A: MapAccess<'de>> MapAccess<'de> for FirstKeyMapAccess<A> {
                    type Error = A::Error;

                    fn next_key_seed<K: de::DeserializeSeed<'de>>(
                        &mut self,
                        seed: K,
                    ) -> Result<Option<K::Value>, Self::Error> {
                        if let Some(k) = self.first_key.take() {
                            seed.deserialize(de::value::StringDeserializer::new(k))
                                .map(Some)
                        } else {
                            self.rest.next_key_seed(seed)
                        }
                    }

                    fn next_value_seed<V: de::DeserializeSeed<'de>>(
                        &mut self,
                        seed: V,
                    ) -> Result<V::Value, Self::Error> {
                        self.rest.next_value_seed(seed)
                    }
                }
                let single = T::deserialize(de::value::MapAccessDeserializer::new(
                    FirstKeyMapAccess {
                        first_key: Some(first_key),
                        rest: map,
                    },
                ))?;
                Ok(vec![single])
            }

            fn visit_str<E: de::Error>(self, v: &str) -> Result<Self::Value, E> {
                let single = T::deserialize(de::value::StrDeserializer::new(v))?;
                Ok(vec![single])
            }
        }

        deserializer.deserialize_any(OneOrManyVisitor(std::marker::PhantomData))
    }
}

static TMP_FILE_SEQ: AtomicU64 = AtomicU64::new(0);

/// Atomically writes `bytes` to `path` via a unique temp file in the same
/// directory, `sync_all`, and `rename`, creating parent directories if needed.
pub(crate) fn atomic_write_file(
    path: &Path,
    bytes: &[u8],
    fallback_name: &str,
    dir_mode: Option<u32>,
    file_mode: Option<u32>,
) -> std::io::Result<()> {
    let parent = match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        Some(_) => Path::new("."),
        None => {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "path has no parent directory",
            ));
        }
    };
    if !parent.exists() {
        let mut builder = fs::DirBuilder::new();
        builder.recursive(true);
        #[cfg(unix)]
        if let Some(mode) = dir_mode {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(mode);
        }
        #[cfg(not(unix))]
        let _ = dir_mode;
        builder.create(parent)?;
    }

    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(fallback_name);
    let seq = TMP_FILE_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_path = parent.join(format!(".{file_name}.tmp.{}.{seq}", std::process::id()));

    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    if let Some(mode) = file_mode {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(mode);
    }
    #[cfg(not(unix))]
    let _ = file_mode;

    let write_res = (|| -> std::io::Result<()> {
        let mut file = opts.open(&tmp_path)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        fs::rename(&tmp_path, path)?;
        Ok(())
    })();

    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }
    Ok(())
}

/// Errors produced when parsing or validating a `.ctmt` configuration file.
#[derive(Debug, Error)]
pub enum ConfigError {
    /// Syntax error from `cotomet::parse_file` with exact source line and column.
    #[error("{}", format_syntax_error(.file.as_deref(), *.line, *.column, .message))]
    Syntax {
        file: Option<PathBuf>,
        line: usize,
        column: usize,
        offset: usize,
        message: String,
    },
    /// Schema/deserialization error from `serde_cotomet` with structural path.
    #[error("{}", format_data_error(.file.as_deref(), .key_path.as_deref(), .message))]
    Data {
        file: Option<PathBuf>,
        key_path: Option<String>,
        message: String,
    },
    /// Semantic validation error inside a parsed rule or config.
    #[error("{}", format_validation_error(.file.as_deref(), .rule, .message))]
    Validation {
        file: Option<PathBuf>,
        rule: String,
        message: String,
    },
    /// Filesystem I/O error reading or writing a `.ctmt` file.
    #[error("{}", format_io_error(.file.as_deref(), .message))]
    Io {
        file: Option<PathBuf>,
        message: String,
    },
}

impl ConfigError {
    /// Returns the file path associated with this error, if any.
    #[must_use]
    pub fn file_path(&self) -> Option<&Path> {
        match self {
            Self::Syntax { file, .. }
            | Self::Data { file, .. }
            | Self::Validation { file, .. }
            | Self::Io { file, .. } => file.as_deref(),
        }
    }

    /// Returns `(line, column)` (1-based) when reported by the parser.
    #[must_use]
    pub const fn location(&self) -> Option<(usize, usize)> {
        match self {
            Self::Syntax { line, column, .. } => Some((*line, *column)),
            Self::Data { .. } | Self::Validation { .. } | Self::Io { .. } => None,
        }
    }

    /// Returns a concise error description without repeating file path or line/column.
    #[must_use]
    pub fn detail_message(&self) -> String {
        match self {
            Self::Syntax { message, .. } => message.clone(),
            Self::Data {
                key_path: Some(kp),
                message,
                ..
            } => format!("{kp}: {message}"),
            Self::Data {
                key_path: None,
                message,
                ..
            } => message.clone(),
            Self::Validation { rule, message, .. } => format!("{rule}: {message}"),
            Self::Io { message, .. } => message.clone(),
        }
    }
}

fn format_syntax_error(file: Option<&Path>, line: usize, column: usize, message: &str) -> String {
    match file {
        Some(path) => format!("{}:{line}:{column}: {message}", path.display()),
        None => format!("line {line}, column {column}: {message}"),
    }
}

fn format_data_error(file: Option<&Path>, key_path: Option<&str>, message: &str) -> String {
    match (file, key_path) {
        (Some(path), Some(kp)) => format!("{}: {kp}: {message}", path.display()),
        (Some(path), None) => format!("{}: {message}", path.display()),
        (None, Some(kp)) => format!("{kp}: {message}"),
        (None, None) => message.to_string(),
    }
}

fn format_validation_error(file: Option<&Path>, rule: &str, message: &str) -> String {
    match file {
        Some(path) => format!("{}: rule `{rule}`: {message}", path.display()),
        None => format!("rule `{rule}`: {message}"),
    }
}

fn format_io_error(file: Option<&Path>, message: &str) -> String {
    match file {
        Some(path) => format!("{}: {message}", path.display()),
        None => message.to_string(),
    }
}

/// Default filename for the dedicated remap rules file stored alongside `config.ctmt`.
pub const DEFAULT_RULES_FILE_NAME: &str = "rules.ctmt";

/// Resolves the default sibling `rules.ctmt` path next to `config_path`.
#[must_use]
pub fn default_rules_path(config_path: &Path) -> PathBuf {
    match config_path.parent() {
        Some(dir) if !dir.as_os_str().is_empty() => dir.join(DEFAULT_RULES_FILE_NAME),
        _ => PathBuf::from(DEFAULT_RULES_FILE_NAME),
    }
}

/// Parses and validates a `.ctmt` rule configuration string via `cotomet` and `serde_cotomet`.
pub fn parse_rules(src: &str) -> Result<RuleSet, ConfigError> {
    check_str(None, src)
}

/// Parses and validates a `.ctmt` rule configuration string, attaching `file` to any error.
pub fn check_str(file: Option<&Path>, src: &str) -> Result<RuleSet, ConfigError> {
    let ruleset: RuleSet = from_cotomet_str(file, src)?;
    validate_ruleset(file, &ruleset)?;
    Ok(ruleset)
}

/// Validates, renders, and round-trip checks `ruleset` as a `.ctmt` document.
pub fn render_rules(ruleset: &RuleSet) -> Result<String, ConfigError> {
    validate_ruleset(None, ruleset)?;
    if ruleset.rules.is_empty() {
        return Ok(String::new());
    }
    let mut rendered = cotomet::to_string(ruleset).map_err(|err| ConfigError::Data {
        file: None,
        key_path: None,
        message: format!("failed to serialize rules: {err}"),
    })?;
    if !rendered.ends_with('\n') {
        rendered.push('\n');
    }
    let reparsed = check_str(None, &rendered)?;
    if reparsed != *ruleset {
        return Err(ConfigError::Validation {
            file: None,
            rule: "rules".to_string(),
            message: "rendered rules failed round-trip equivalence check".to_string(),
        });
    }
    Ok(rendered)
}

/// Loads and validates a `.ctmt` rule file from `path`.
pub fn load_rules_file(path: &Path) -> Result<RuleSet, ConfigError> {
    let src = fs::read_to_string(path).map_err(|err| ConfigError::Io {
        file: Some(path.to_path_buf()),
        message: format!("failed to read rules file: {err}"),
    })?;
    check_str(Some(path), &src)
}

/// Loads and validates a `.ctmt` rule file from `path`, returning `Ok(None)` if
/// the file does not exist.
pub fn load_rules_file_optional(path: &Path) -> Result<Option<RuleSet>, ConfigError> {
    match fs::read_to_string(path) {
        Ok(src) => check_str(Some(path), &src).map(Some),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(ConfigError::Io {
            file: Some(path.to_path_buf()),
            message: format!("failed to read rules file: {err}"),
        }),
    }
}

/// Validates, renders, round-trip checks, and atomically writes `ruleset` to
/// `path` (creating parent directories if needed).
pub fn write_rules_file(path: &Path, ruleset: &RuleSet) -> Result<(), ConfigError> {
    let rendered = render_rules(ruleset)?;
    atomic_write_file(
        path,
        rendered.as_bytes(),
        DEFAULT_RULES_FILE_NAME,
        None,
        None,
    )
    .map_err(|err| ConfigError::Io {
        file: Some(path.to_path_buf()),
        message: format!("failed to write rules file: {err}"),
    })
}

pub(crate) fn from_cotomet_str<T: serde::de::DeserializeOwned>(
    file: Option<&Path>,
    src: &str,
) -> Result<T, ConfigError> {
    let parsed = cotomet::parse_file(src).map_err(|err| ConfigError::Syntax {
        file: file.map(Path::to_path_buf),
        line: err.line,
        column: err.column,
        offset: err.offset,
        message: err.message,
    })?;

    cotomet::from_value(parsed.body).map_err(|err| match err {
        cotomet::SerdeError::Syntax(syn) => ConfigError::Syntax {
            file: file.map(Path::to_path_buf),
            line: syn.line,
            column: syn.column,
            offset: syn.offset,
            message: syn.message,
        },
        cotomet::SerdeError::Data { message, path } => {
            let full_display = cotomet::SerdeError::Data {
                message: message.clone(),
                path: path.clone(),
            }
            .to_string();
            let key_path = if path.is_empty() {
                None
            } else {
                full_display
                    .strip_suffix(&format!(": {message}"))
                    .map(str::to_string)
            };
            ConfigError::Data {
                file: file.map(Path::to_path_buf),
                key_path,
                message,
            }
        }
    })
}

pub fn validate_ruleset(file: Option<&Path>, ruleset: &RuleSet) -> Result<(), ConfigError> {
    let mut seen = HashSet::with_capacity(ruleset.rules.len());
    for entry in &ruleset.rules {
        let trimmed = entry.name.trim();
        if trimmed.is_empty() || trimmed != entry.name {
            return Err(ConfigError::Validation {
                file: file.map(Path::to_path_buf),
                rule: entry.name.clone(),
                message: "rule name must be non-empty without surrounding whitespace".to_string(),
            });
        }
        if !seen.insert(entry.name.as_str()) {
            return Err(ConfigError::Validation {
                file: file.map(Path::to_path_buf),
                rule: entry.name.clone(),
                message: format!("duplicate rule `{}`", entry.name),
            });
        }
        if entry.rule.r#do.is_empty() {
            return Err(ConfigError::Validation {
                file: file.map(Path::to_path_buf),
                rule: entry.name.clone(),
                message: "`do:` must contain at least one action".to_string(),
            });
        }
        for cond in &entry.rule.when {
            validate_condition(file, &entry.name, cond)?;
        }
        for action in &entry.rule.r#do {
            validate_action(file, &entry.name, action)?;
        }
    }
    Ok(())
}

fn validate_layer_name(file: Option<&Path>, rule: &str, name: &str) -> Result<(), ConfigError> {
    if name.is_empty() || name.trim() != name {
        return Err(ConfigError::Validation {
            file: file.map(Path::to_path_buf),
            rule: rule.to_string(),
            message: "`layer(...)` name must be non-empty without surrounding whitespace".to_string(),
        });
    }
    Ok(())
}

fn validate_condition(
    file: Option<&Path>,
    rule: &str,
    cond: &Condition,
) -> Result<(), ConfigError> {
    match cond {
        Condition::App(pattern) if pattern.is_empty() => Err(ConfigError::Validation {
            file: file.map(Path::to_path_buf),
            rule: rule.to_string(),
            message: "`app(...)` pattern must not be empty".to_string(),
        }),
        Condition::Device(pattern) if pattern.is_empty() => Err(ConfigError::Validation {
            file: file.map(Path::to_path_buf),
            rule: rule.to_string(),
            message: "`device(...)` pattern must not be empty".to_string(),
        }),
        Condition::To(Target::Pc(name)) if name.is_empty() => Err(ConfigError::Validation {
            file: file.map(Path::to_path_buf),
            rule: rule.to_string(),
            message: "`pc(...)` name must not be empty".to_string(),
        }),
        Condition::Layer(name) => validate_layer_name(file, rule, name),
        Condition::Not(inner) => validate_condition(file, rule, inner),
        _ => Ok(()),
    }
}

fn validate_action(file: Option<&Path>, rule: &str, action: &Action) -> Result<(), ConfigError> {
    match action {
        Action::Remap(_, _) | Action::Swap(_, _) => Ok(()),
        Action::Map(chord, _) => {
            if chord.0.is_empty() {
                return Err(ConfigError::Validation {
                    file: file.map(Path::to_path_buf),
                    rule: rule.to_string(),
                    message: "`chord(...)` must contain at least one key".to_string(),
                });
            }
            Ok(())
        }
        Action::TapHold { hold, ms, .. } => {
            if let HoldTarget::Layer(name) = hold {
                validate_layer_name(file, rule, name)?;
            }
            if let Some(timeout) = *ms
                && !(1..=MAX_TAP_HOLD_MS).contains(&timeout)
            {
                return Err(ConfigError::Validation {
                    file: file.map(Path::to_path_buf),
                    rule: rule.to_string(),
                    message: format!("`ms` must be between 1 and {MAX_TAP_HOLD_MS}"),
                });
            }
            Ok(())
        }
        Action::LayerHold { layer, .. } | Action::LayerToggle { layer, .. } => {
            validate_layer_name(file, rule, layer)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Verbatim example from `tmtroot/architecture.tmt` (lines 201-214).
    const ARCH_EXAMPLE: &str = r#"win-mods: (
  when: to(pc("desktop"))
  do:   swap(LeftCtrl, LeftMeta)
)

browser: (
  when: (app("firefox"), not(device("Wacom*")))
  do: (
    map(chord(LeftCtrl, N), Down)
    map(chord(LeftCtrl, P), Up)
  )
)
"#;

    #[test]
    fn architecture_example_is_valid_cotomet_syntax() {
        let file = cotomet::parse_file(ARCH_EXAMPLE).expect("architecture example is valid ctmt");
        let cotomet::Value::Tuple(root) = &file.body else {
            panic!("expected top-level tuple map");
        };
        assert!(root.contains_key("win-mods"));
        assert!(root.contains_key("browser"));
    }

    // The rules in the architecture are written with calls (`to(pc(...))`,
    // `swap(...)`), which `serde_cotomet` cannot deserialize yet. That is a
    // feature request against tomet, not something to work around here; this
    // test states the behaviour omniput needs and starts passing once tomet
    // supports it.
    #[test]
    #[ignore = "blocked on tomet: serde_cotomet has no support for call syntax"]
    fn architecture_example_parses_as_rules() {
        let rules = parse_rules(ARCH_EXAMPLE).expect("architecture example parses as rules");
        let names: Vec<&str> = rules.rules.iter().map(|r| r.name.as_str()).collect();
        assert_eq!(names, ["win-mods", "browser"]);
    }

    #[test]
    fn serde_cotomet_map_form_round_trips_and_resolves_evdev_keys() {
        let src = r#"
win-mods: (
  when: (to: (pc: "desktop"))
  do:   (swap: (LeftCtrl, LeftMeta))
)

browser: (
  when: ((app: "firefox"), (not: (device: "Wacom*")))
  do: (
    (map: ((LeftCtrl, N), Down))
    (map: ((LeftCtrl, P), Up))
  )
)

caps-esc: (
  when: (app: "*")
  do: (
    (remap: (CapsLock, Esc))
    (tap_hold: (from: Space, tap: Space, hold: (layer: "nav"), ms: 200))
    (layer_hold: (from: RightAlt, layer: "nav"))
    (layer_toggle: (from: ScrollLock, layer: "num"))
  )
)

nav-arrows: (
  when: (layer: "nav")
  do: (remap: (H, Left))
)
"#;
        let rules = parse_rules(src).expect("map-form cotomet rules parse via serde_cotomet");
        assert_eq!(rules.rules.len(), 4);
        assert_eq!(rules.rules[0].name, "win-mods");
        assert_eq!(
            rules.rules[0].rule.when,
            vec![Condition::To(Target::Pc("desktop".into()))]
        );
        assert_eq!(
            rules.rules[0].rule.r#do,
            vec![Action::Swap(
                KeyName(KeyCode::LEFT_CTRL),
                KeyName(KeyCode::LEFT_META)
            )]
        );
        assert_eq!(
            rules.rules[1].rule.when,
            vec![
                Condition::App("firefox".into()),
                Condition::Not(Box::new(Condition::Device("Wacom*".into()))),
            ]
        );
        assert_eq!(
            rules.rules[1].rule.r#do,
            vec![
                Action::Map(
                    Chord(vec![KeyName(KeyCode::LEFT_CTRL), KeyName(KeyCode::N)]),
                    KeyName(KeyCode::DOWN)
                ),
                Action::Map(
                    Chord(vec![KeyName(KeyCode::LEFT_CTRL), KeyName(KeyCode::P)]),
                    KeyName(KeyCode::UP)
                ),
            ]
        );
        assert_eq!(
            rules.rules[2].rule.r#do,
            vec![
                Action::Remap(KeyName(KeyCode::CAPS_LOCK), KeyName(KeyCode::ESC)),
                Action::TapHold {
                    from: KeyName(KeyCode::SPACE),
                    tap: KeyName(KeyCode::SPACE),
                    hold: HoldTarget::Layer("nav".into()),
                    ms: Some(200),
                },
                Action::LayerHold {
                    from: KeyName(KeyCode::RIGHT_ALT),
                    layer: "nav".into(),
                },
                Action::LayerToggle {
                    from: KeyName(KeyCode::SCROLL_LOCK),
                    layer: "num".into(),
                },
            ]
        );
        assert_eq!(rules.rules[3].name, "nav-arrows");
        assert_eq!(rules.rules[3].rule.when, vec![Condition::Layer("nav".into())]);
        assert_eq!(
            rules.rules[3].rule.r#do,
            vec![Action::Remap(KeyName(KeyCode::H), KeyName(KeyCode::LEFT))]
        );
    }

    #[test]
    fn numeric_keys_are_rejected() {
        let src = r#"
bad: (
  when: (app: "term")
  do: (remap: (58, Esc))
)
"#;
        let err = parse_rules(src).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("bad.do"), "{msg}");
        assert!(msg.contains("never a numeric keycode"), "{msg}");
    }

    #[test]
    fn syntax_errors_report_file_line_and_column() {
        let src = "win-mods: (\n  when: \"unterminated\n)\n";
        let err = check_str(Some(Path::new("rules.ctmt")), src).unwrap_err();
        let msg = err.to_string();
        assert!(msg.starts_with("rules.ctmt:2:"), "got: {msg}");
    }

    #[test]
    fn ruleset_round_trips_through_cotomet_to_string() {
        let ruleset = RuleSet {
            rules: vec![NamedRule {
                name: "caps".into(),
                rule: Rule {
                    when: vec![Condition::App("*".into())],
                    r#do: vec![Action::Remap(
                        KeyName(KeyCode::CAPS_LOCK),
                        KeyName(KeyCode::ESC),
                    )],
                },
            }],
        };
        let rendered = cotomet::to_string(&ruleset).unwrap();
        let reparsed = parse_rules(&rendered).unwrap();
        assert_eq!(reparsed, ruleset);
    }

    #[test]
    fn render_and_write_rules_file_round_trips_empty_when_and_all_actions() {
        let ruleset = RuleSet {
            rules: vec![
                NamedRule {
                    name: "local-caps".into(),
                    rule: Rule {
                        when: vec![],
                        r#do: vec![Action::Remap(
                            KeyName(KeyCode::CAPS_LOCK),
                            KeyName(KeyCode::ESC),
                        )],
                    },
                },
                NamedRule {
                    name: "win-mods".into(),
                    rule: Rule {
                        when: vec![Condition::To(Target::Pc("windows".into()))],
                        r#do: vec![Action::Swap(
                            KeyName(KeyCode::LEFT_CTRL),
                            KeyName(KeyCode::LEFT_META),
                        )],
                    },
                },
                NamedRule {
                    name: "nav-chords".into(),
                    rule: Rule {
                        when: vec![
                            Condition::App("firefox".into()),
                            Condition::Not(Box::new(Condition::Device("Wacom*".into()))),
                        ],
                        r#do: vec![
                            Action::Map(
                                Chord(vec![KeyName(KeyCode::LEFT_CTRL), KeyName(KeyCode::N)]),
                                KeyName(KeyCode::DOWN),
                            ),
                            Action::TapHold {
                                from: KeyName(KeyCode::SPACE),
                                tap: KeyName(KeyCode::SPACE),
                                hold: HoldTarget::Layer("nav".into()),
                                ms: Some(200),
                            },
                            Action::TapHold {
                                from: KeyName(KeyCode::CAPS_LOCK),
                                tap: KeyName(KeyCode::ESC),
                                hold: HoldTarget::Key(KeyName(KeyCode::LEFT_CTRL)),
                                ms: None,
                            },
                            Action::LayerHold {
                                from: KeyName(KeyCode::RIGHT_ALT),
                                layer: "nav".into(),
                            },
                            Action::LayerToggle {
                                from: KeyName(KeyCode::SCROLL_LOCK),
                                layer: "num".into(),
                            },
                        ],
                    },
                },
                NamedRule {
                    name: "nav-layer".into(),
                    rule: Rule {
                        when: vec![Condition::Layer("nav".into())],
                        r#do: vec![Action::Remap(KeyName(KeyCode::H), KeyName(KeyCode::LEFT))],
                    },
                },
            ],
        };

        let rendered = render_rules(&ruleset).expect("render rules");
        let reparsed = check_str(Some(Path::new("rules.ctmt")), &rendered).expect("reparse rules");
        assert_eq!(reparsed, ruleset);

        let dir = std::env::temp_dir().join(format!(
            "omniput-config-rules-test-{}-{}",
            std::process::id(),
            TMP_FILE_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let path = dir.join("rules.ctmt");
        assert_eq!(load_rules_file_optional(&path).unwrap(), None);

        write_rules_file(&path, &ruleset).expect("atomic write rules");
        assert_eq!(load_rules_file(&path).unwrap(), ruleset);
        assert_eq!(load_rules_file_optional(&path).unwrap(), Some(ruleset));

        // Empty ruleset round-trip and overwrite.
        let empty = RuleSet::default();
        write_rules_file(&path, &empty).expect("write empty rules");
        assert_eq!(load_rules_file(&path).unwrap(), empty);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn write_rules_file_rejects_invalid_ruleset_without_touching_disk() {
        let dir = std::env::temp_dir().join(format!(
            "omniput-config-rules-invalid-{}-{}",
            std::process::id(),
            TMP_FILE_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let path = dir.join("rules.ctmt");

        let dup = RuleSet {
            rules: vec![
                NamedRule {
                    name: "same".into(),
                    rule: Rule {
                        when: vec![],
                        r#do: vec![Action::Remap(KeyName(KeyCode::A), KeyName(KeyCode::B))],
                    },
                },
                NamedRule {
                    name: "same".into(),
                    rule: Rule {
                        when: vec![],
                        r#do: vec![Action::Remap(KeyName(KeyCode::C), KeyName(KeyCode::D))],
                    },
                },
            ],
        };
        assert!(write_rules_file(&path, &dup).is_err());
        assert!(!path.exists());

        let empty_name = RuleSet {
            rules: vec![NamedRule {
                name: "  ".into(),
                rule: Rule {
                    when: vec![],
                    r#do: vec![Action::Remap(KeyName(KeyCode::A), KeyName(KeyCode::B))],
                },
            }],
        };
        assert!(write_rules_file(&path, &empty_name).is_err());
        assert!(!path.exists());
    }

    #[test]
    fn default_and_primary_rules_path_resolution() {
        let cfg_path = Path::new("/tmp/omniput/config.ctmt");
        assert_eq!(
            default_rules_path(cfg_path),
            PathBuf::from("/tmp/omniput/rules.ctmt")
        );
        assert_eq!(
            default_rules_path(Path::new("config.ctmt")),
            PathBuf::from("rules.ctmt")
        );

        let empty_cfg = UserConfig::default();
        assert_eq!(
            empty_cfg.primary_rules_path(Some(cfg_path)),
            Some(PathBuf::from("/tmp/omniput/rules.ctmt"))
        );
        assert_eq!(
            empty_cfg.effective_rule_files(Some(cfg_path)),
            vec![PathBuf::from("/tmp/omniput/rules.ctmt")]
        );
        assert_eq!(empty_cfg.primary_rules_path(None), None);

        let custom_cfg = UserConfig {
            rule_files: vec![PathBuf::from("base.ctmt"), PathBuf::from("custom.ctmt")],
            ..Default::default()
        };
        assert_eq!(
            custom_cfg.primary_rules_path(Some(cfg_path)),
            Some(PathBuf::from("/tmp/omniput/custom.ctmt"))
        );
        assert_eq!(
            custom_cfg.effective_rule_files(Some(cfg_path)),
            vec![
                PathBuf::from("/tmp/omniput/base.ctmt"),
                PathBuf::from("/tmp/omniput/custom.ctmt"),
            ]
        );
    }

    #[test]
    fn validates_layer_names_and_tap_hold_bounds() {
        let valid = RuleSet {
            rules: vec![
                NamedRule {
                    name: "th-min".into(),
                    rule: Rule {
                        when: vec![Condition::Layer("nav".into())],
                        r#do: vec![
                            Action::TapHold {
                                from: KeyName(KeyCode::CAPS_LOCK),
                                tap: KeyName(KeyCode::ESC),
                                hold: HoldTarget::Key(KeyName(KeyCode::LEFT_CTRL)),
                                ms: Some(1),
                            },
                            Action::TapHold {
                                from: KeyName(KeyCode::SPACE),
                                tap: KeyName(KeyCode::SPACE),
                                hold: HoldTarget::Layer("sym".into()),
                                ms: Some(MAX_TAP_HOLD_MS),
                            },
                            Action::LayerHold {
                                from: KeyName(KeyCode::RIGHT_ALT),
                                layer: "nav".into(),
                            },
                            Action::LayerToggle {
                                from: KeyName(KeyCode::SCROLL_LOCK),
                                layer: "num".into(),
                            },
                        ],
                    },
                },
            ],
        };
        assert!(validate_ruleset(None, &valid).is_ok());

        let invalid_cases = [
            // Empty layer in Condition::Layer
            Rule {
                when: vec![Condition::Layer(String::new())],
                r#do: vec![Action::Remap(KeyName(KeyCode::A), KeyName(KeyCode::B))],
            },
            // Untrimmed layer in Condition::Layer
            Rule {
                when: vec![Condition::Layer(" nav ".into())],
                r#do: vec![Action::Remap(KeyName(KeyCode::A), KeyName(KeyCode::B))],
            },
            // TapHold ms = 0
            Rule {
                when: vec![],
                r#do: vec![Action::TapHold {
                    from: KeyName(KeyCode::SPACE),
                    tap: KeyName(KeyCode::SPACE),
                    hold: HoldTarget::Key(KeyName(KeyCode::LEFT_CTRL)),
                    ms: Some(0),
                }],
            },
            // TapHold ms = 5001
            Rule {
                when: vec![],
                r#do: vec![Action::TapHold {
                    from: KeyName(KeyCode::SPACE),
                    tap: KeyName(KeyCode::SPACE),
                    hold: HoldTarget::Key(KeyName(KeyCode::LEFT_CTRL)),
                    ms: Some(MAX_TAP_HOLD_MS + 1),
                }],
            },
            // TapHold invalid hold layer
            Rule {
                when: vec![],
                r#do: vec![Action::TapHold {
                    from: KeyName(KeyCode::SPACE),
                    tap: KeyName(KeyCode::SPACE),
                    hold: HoldTarget::Layer("nav ".into()),
                    ms: Some(200),
                }],
            },
            // LayerHold empty layer
            Rule {
                when: vec![],
                r#do: vec![Action::LayerHold {
                    from: KeyName(KeyCode::RIGHT_ALT),
                    layer: String::new(),
                }],
            },
            // LayerToggle untrimmed layer
            Rule {
                when: vec![],
                r#do: vec![Action::LayerToggle {
                    from: KeyName(KeyCode::SCROLL_LOCK),
                    layer: " num".into(),
                }],
            },
        ];

        for (idx, rule) in invalid_cases.into_iter().enumerate() {
            let rs = RuleSet {
                rules: vec![NamedRule {
                    name: format!("bad-{idx}"),
                    rule,
                }],
            };
            assert!(
                validate_ruleset(None, &rs).is_err(),
                "expected invalid case {idx} to fail validation"
            );
        }
    }
}
