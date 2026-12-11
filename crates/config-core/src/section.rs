//! Component-owned configuration sections.
//!
//! A component (an LLM adapter, a vector or graph backend, a server module)
//! declares the settings it reads as a typed section with
//! [`config_section!`](crate::config_section). Registering the component
//! registers its section in a [`ConfigSchema`], and the schema is what the
//! config loaders consult. So a component that is not compiled in, or not
//! registered, contributes no keys: its env vars are not read and setting its
//! keys is an unknown-key condition (see [`unknown_key`]).
//!
//! Section values travel as JSON in a [`ConfigValues`] map keyed by the
//! canonical, namespaced key (`"graph.ladybug.max_db_size"`). Every value is
//! checked against its [`KeyDef`] when it enters the map, so turning the map
//! back into the typed section ([`ConfigSection::from_values`]) cannot fail.

use std::collections::BTreeMap;

use serde_json::Value;

use crate::EnvSource;

/// Section values keyed by canonical key.
pub type ConfigValues = BTreeMap<String, Value>;

/// A Rust type a setting can hold: how it is parsed from an env var, and how
/// it maps to and from JSON.
pub trait ConfigValue: Sized {
    /// Parse a raw, non-empty env value. `None` means "malformed": the value is
    /// ignored and the setting keeps its previous value.
    fn parse_env(raw: &str) -> Option<Self>;
    /// Convert a JSON value, or explain why it has the wrong type.
    fn from_json(value: &Value) -> Result<Self, String>;
    /// The JSON form of the value.
    fn to_json(&self) -> Value;
}

impl ConfigValue for String {
    fn parse_env(raw: &str) -> Option<Self> {
        Some(raw.to_string())
    }
    fn from_json(value: &Value) -> Result<Self, String> {
        value
            .as_str()
            .map(ToString::to_string)
            .ok_or_else(|| "expected a string".to_string())
    }
    fn to_json(&self) -> Value {
        Value::String(self.clone())
    }
}

impl ConfigValue for bool {
    /// `true | 1 | yes | on` (trimmed, case-insensitive) is true; any other
    /// value is false.
    fn parse_env(raw: &str) -> Option<Self> {
        Some(matches!(
            raw.trim().to_ascii_lowercase().as_str(),
            "true" | "1" | "yes" | "on"
        ))
    }
    fn from_json(value: &Value) -> Result<Self, String> {
        value
            .as_bool()
            .ok_or_else(|| "expected a boolean".to_string())
    }
    fn to_json(&self) -> Value {
        Value::Bool(*self)
    }
}

/// A boolean setting that refuses to guess. From env, `true | 1 | yes | on`
/// is true and `false | 0 | no | off` is false (trimmed, case-insensitive);
/// anything else is malformed, so it is ignored with a warning and the
/// setting keeps its previous value (its default when nothing else set it).
///
/// Use it instead of `bool` where an unrecognised value must not silently pick
/// a side: `bool`'s "anything else is false" would turn a typo such as `ture`
/// into an explicit `false`. Its JSON form is a plain boolean, so it is set
/// exactly like a `bool` key.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct StrictBool(pub bool);

impl StrictBool {
    /// The wrapped value.
    #[must_use]
    pub fn get(self) -> bool {
        self.0
    }
}

impl From<bool> for StrictBool {
    fn from(value: bool) -> Self {
        Self(value)
    }
}

impl From<StrictBool> for bool {
    fn from(value: StrictBool) -> Self {
        value.0
    }
}

impl ConfigValue for StrictBool {
    fn parse_env(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "true" | "1" | "yes" | "on" => Some(Self(true)),
            "false" | "0" | "no" | "off" => Some(Self(false)),
            _ => {
                tracing::warn!(
                    value = raw,
                    "ignoring config value: expected true/1/yes/on or false/0/no/off"
                );
                None
            }
        }
    }
    fn from_json(value: &Value) -> Result<Self, String> {
        bool::from_json(value).map(Self)
    }
    fn to_json(&self) -> Value {
        Value::Bool(self.0)
    }
}

/// A boolean gate that is off unless explicitly opted into. From env, only
/// `true | 1 | yes` (trimmed, case-insensitive) is true; every other value,
/// `on` included, is false. A value outside `true | 1 | yes` and `false | 0
/// | no | off` is warned about, but still disables, so a typo can never turn
/// the gate on. Its JSON form is a plain boolean.
///
/// This is Python's `ALLOW_CYPHER_QUERY` rule (topoteretes/cognee@351fc3274
/// `cognee/modules/search/search_type_policy.py:10-12`:
/// `os.getenv(...).strip().lower() in ("true", "1", "yes")`), for a security
/// gate where [`StrictBool`]'s "keep the previous value" and its `on` would
/// both differ from Python.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct OptInBool(pub bool);

impl OptInBool {
    /// The wrapped value.
    #[must_use]
    pub fn get(self) -> bool {
        self.0
    }
}

impl From<bool> for OptInBool {
    fn from(value: bool) -> Self {
        Self(value)
    }
}

impl From<OptInBool> for bool {
    fn from(value: OptInBool) -> Self {
        value.0
    }
}

impl ConfigValue for OptInBool {
    fn parse_env(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "true" | "1" | "yes" => Some(Self(true)),
            "false" | "0" | "no" | "off" => Some(Self(false)),
            _ => {
                tracing::warn!(
                    value = raw,
                    "config value is not true/1/yes; treating it as false"
                );
                Some(Self(false))
            }
        }
    }
    fn from_json(value: &Value) -> Result<Self, String> {
        bool::from_json(value).map(Self)
    }
    fn to_json(&self) -> Value {
        Value::Bool(self.0)
    }
}

macro_rules! unsigned_config_value {
    ($($t:ty),*) => {$(
        impl ConfigValue for $t {
            /// Surrounding whitespace (a common `.env` / YAML artifact) is
            /// ignored.
            fn parse_env(raw: &str) -> Option<Self> {
                raw.trim().parse().ok()
            }
            fn from_json(value: &Value) -> Result<Self, String> {
                value
                    .as_u64()
                    .and_then(|n| <$t>::try_from(n).ok())
                    .ok_or_else(|| {
                        format!("expected a positive integer ({})", stringify!($t))
                    })
            }
            fn to_json(&self) -> Value {
                Value::from(*self)
            }
        }
    )*};
}
unsigned_config_value!(u16, u32, u64, usize);

impl ConfigValue for i64 {
    /// Surrounding whitespace is ignored.
    fn parse_env(raw: &str) -> Option<Self> {
        raw.trim().parse().ok()
    }
    fn from_json(value: &Value) -> Result<Self, String> {
        value
            .as_i64()
            .ok_or_else(|| "expected an integer (i64)".to_string())
    }
    fn to_json(&self) -> Value {
        Value::from(*self)
    }
}

impl ConfigValue for f64 {
    /// Surrounding whitespace is ignored.
    fn parse_env(raw: &str) -> Option<Self> {
        raw.trim().parse().ok()
    }
    fn from_json(value: &Value) -> Result<Self, String> {
        value
            .as_f64()
            .ok_or_else(|| "expected a number".to_string())
    }
    fn to_json(&self) -> Value {
        Value::from(*self)
    }
}

/// A JSON object, e.g. extra request parameters. From env it must parse as a
/// JSON object; anything else is ignored with a warning.
impl ConfigValue for serde_json::Map<String, Value> {
    fn parse_env(raw: &str) -> Option<Self> {
        match serde_json::from_str::<Value>(raw) {
            Ok(Value::Object(map)) => Some(map),
            _ => {
                tracing::warn!(value = raw, "ignoring config value: not a JSON object");
                None
            }
        }
    }
    fn from_json(value: &Value) -> Result<Self, String> {
        value
            .as_object()
            .cloned()
            .ok_or_else(|| "expected a JSON object".to_string())
    }
    fn to_json(&self) -> Value {
        Value::Object(self.clone())
    }
}

/// `Option<T>`: JSON `null` means unset.
impl<T: ConfigValue> ConfigValue for Option<T> {
    fn parse_env(raw: &str) -> Option<Self> {
        T::parse_env(raw).map(Some)
    }
    fn from_json(value: &Value) -> Result<Self, String> {
        if value.is_null() {
            Ok(None)
        } else {
            T::from_json(value).map(Some)
        }
    }
    fn to_json(&self) -> Value {
        self.as_ref().map_or(Value::Null, ConfigValue::to_json)
    }
}

/// The `Debug` of one [`config_section!`](crate::config_section) field:
/// [`Redacted`](crate::Redacted) when it is a secret, otherwise its own `Debug`
/// with any embedded credential (a URL password, `password=…`) masked by
/// [`CredentialSafe`](crate::CredentialSafe).
#[doc(hidden)]
pub struct SectionFieldDebug<'a, T>(pub &'a T, pub bool);

impl<T: ConfigValue + std::fmt::Debug> std::fmt::Debug for SectionFieldDebug<'_, T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.1 {
            std::fmt::Debug::fmt(&crate::Redacted(self.0), f)
        } else {
            std::fmt::Debug::fmt(&crate::CredentialSafe(self.0), f)
        }
    }
}

/// One setting of a section.
#[derive(Debug)]
pub struct KeyDef {
    /// Canonical, namespaced key: `"<section>.<field>"`.
    pub key: &'static str,
    /// Plain aliases, typically the Python SDK's flat name.
    pub aliases: &'static [&'static str],
    /// Env vars that bind the setting, in priority order. A later variable is
    /// read only when every earlier one is unset or empty.
    pub env: &'static [&'static str],
    /// Whether the value is a credential that must not be shown unmasked.
    pub secret: bool,
    /// The field's doc comment.
    pub doc: &'static str,
    /// The default value, as JSON.
    pub default: fn() -> Value,
    /// Parse a raw env value into JSON; `None` ignores a malformed value.
    pub parse_env: fn(&str) -> Option<Value>,
    /// Check a JSON value and return its canonical form.
    pub validate: fn(&Value) -> Result<Value, String>,
}

/// A component's configuration section: its name and its settings.
#[derive(Debug)]
pub struct SectionSchema {
    /// Section name, the prefix of every key in it (`"graph.ladybug"`).
    pub name: &'static str,
    /// The section's doc comment.
    pub doc: &'static str,
    /// The settings.
    pub keys: &'static [KeyDef],
}

/// A typed configuration section, declared with
/// [`config_section!`](crate::config_section).
pub trait ConfigSection: Default {
    /// The section's schema.
    fn schema() -> &'static SectionSchema;
    /// Build the section from defaults plus the values present in `values`.
    fn from_values(values: &ConfigValues) -> Self;
}

/// Why a key could not be set.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum KeyError {
    /// No registered setting has this key or alias.
    #[error("Unknown config key: {0}")]
    Unknown(String),
    /// The value has the wrong type for the setting.
    #[error("Type mismatch for key '{key}': {reason}")]
    Invalid {
        /// The key, as given.
        key: String,
        /// What was expected.
        reason: String,
    },
}

/// Two registered settings claim the same key, alias or env var.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("config key collision: {what} {name:?} is claimed by both {first} and {second}")]
pub struct SchemaError {
    /// `"key"` or `"env var"`.
    pub what: &'static str,
    /// The contested name.
    pub name: String,
    /// The owner registered first.
    pub first: String,
    /// The owner that tried to register it again.
    pub second: String,
}

/// Apply the unknown-key policy: with `strict`, an unknown key is an error;
/// otherwise it is logged as a warning and ignored.
///
/// A typo and a key belonging to a component that is not compiled in look the
/// same here, because an absent component registers nothing; the warning says
/// so.
pub fn unknown_key(key: &str, strict: bool) -> Result<(), KeyError> {
    if strict {
        return Err(KeyError::Unknown(key.to_string()));
    }
    tracing::warn!(
        key,
        "ignoring unknown config key: it is misspelled, or belongs to a component \
         that is not compiled into or registered with this build \
         (set strict_config / COGNEE_STRICT_CONFIG=true to make this an error)"
    );
    Ok(())
}

/// The registered sections, plus the names reserved by the settings that are
/// not in a section (the core `Settings` fields), for collision checks.
#[derive(Debug, Clone, Default)]
pub struct ConfigSchema {
    sections: Vec<&'static SectionSchema>,
    /// key or alias -> owner
    keys: BTreeMap<&'static str, String>,
    /// primary env var -> owner
    env: BTreeMap<&'static str, String>,
}

impl ConfigSchema {
    /// An empty schema.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Reserve keys and primary env vars owned outside any section, so a
    /// section cannot claim them.
    pub fn reserve(
        &mut self,
        owner: &str,
        keys: impl IntoIterator<Item = &'static str>,
        env: impl IntoIterator<Item = &'static str>,
    ) -> Result<(), SchemaError> {
        for key in keys {
            Self::claim(&mut self.keys, "key", key, owner)?;
        }
        for var in env {
            Self::claim(&mut self.env, "env var", var, owner)?;
        }
        Ok(())
    }

    /// Register a section. Registering the same section twice is a no-op, so
    /// two components that share a section (e.g. the AWS credentials of the
    /// Bedrock LLM and the Bedrock embedder) can both declare it.
    pub fn add(&mut self, section: &'static SectionSchema) -> Result<(), SchemaError> {
        if self.sections.iter().any(|s| s.name == section.name) {
            return Ok(());
        }
        let owner = format!("section {:?}", section.name);
        let mut keys = self.keys.clone();
        let mut env = self.env.clone();
        for def in section.keys {
            for name in std::iter::once(def.key).chain(def.aliases.iter().copied()) {
                Self::claim(&mut keys, "key", name, &owner)?;
            }
            if let Some(primary) = def.env.first() {
                Self::claim(&mut env, "env var", primary, &owner)?;
            }
        }
        self.keys = keys;
        self.env = env;
        self.sections.push(section);
        Ok(())
    }

    /// Register every section of `other`.
    pub fn merge(&mut self, other: &ConfigSchema) -> Result<(), SchemaError> {
        for section in &other.sections {
            self.add(section)?;
        }
        Ok(())
    }

    fn claim(
        map: &mut BTreeMap<&'static str, String>,
        what: &'static str,
        name: &'static str,
        owner: &str,
    ) -> Result<(), SchemaError> {
        match map.get(name) {
            Some(first) if first != owner => Err(SchemaError {
                what,
                name: name.to_string(),
                first: first.clone(),
                second: owner.to_string(),
            }),
            _ => {
                map.insert(name, owner.to_string());
                Ok(())
            }
        }
    }

    /// The registered sections, in registration order.
    pub fn sections(&self) -> &[&'static SectionSchema] {
        &self.sections
    }

    /// Every registered section setting.
    pub fn key_defs(&self) -> impl Iterator<Item = &'static KeyDef> + '_ {
        self.sections.iter().flat_map(|s| s.keys.iter())
    }

    /// The section setting for `key`, matching its canonical key or an alias.
    pub fn key_def(&self, key: &str) -> Option<&'static KeyDef> {
        self.key_defs()
            .find(|def| def.key == key || def.aliases.contains(&key))
    }

    /// Set `key` (canonical or alias) in `values` from JSON, after checking
    /// the value against its definition. Returns the canonical key.
    pub fn set(
        &self,
        values: &mut ConfigValues,
        key: &str,
        value: &Value,
    ) -> Result<&'static str, KeyError> {
        let def = self
            .key_def(key)
            .ok_or_else(|| KeyError::Unknown(key.to_string()))?;
        let canonical = (def.validate)(value).map_err(|reason| KeyError::Invalid {
            key: key.to_string(),
            reason,
        })?;
        remove_aliases(def, values);
        values.insert(def.key.to_string(), canonical);
        Ok(def.key)
    }

    /// Remove `key` (canonical or alias) from `values`, together with every
    /// alias spelling of it, so the setting falls back to its default.
    /// Returns the canonical key, or `None` for an unknown key.
    pub fn remove(&self, values: &mut ConfigValues, key: &str) -> Option<&'static str> {
        let def = self.key_def(key)?;
        remove_aliases(def, values);
        values.remove(def.key);
        Some(def.key)
    }

    /// The value of `key` (canonical or alias): the one in `values`, else the
    /// default. `None` for an unknown key.
    pub fn get(&self, values: &ConfigValues, key: &str) -> Option<Value> {
        let def = self.key_def(key)?;
        Some(values.get(def.key).cloned().unwrap_or_else(def.default))
    }

    /// Overlay the env vars of every registered setting onto `values`. A set,
    /// non-empty variable that parses replaces the value; a malformed one is
    /// ignored and does not fall through to a later alias.
    pub fn overlay_env(&self, values: &mut ConfigValues, env: &dyn EnvSource) {
        for def in self.key_defs() {
            let raw = def
                .env
                .iter()
                .find_map(|name| env.get(name).filter(|v| !v.is_empty()));
            if let Some(value) = raw.and_then(|raw| (def.parse_env)(&raw)) {
                values.insert(def.key.to_string(), value);
            }
        }
    }

    /// Bring `values` into canonical form: rewrite aliases to canonical keys
    /// and check every value. A key that matches no registered setting is
    /// handled by the unknown-key policy and, when lenient, *kept*, so a
    /// config written by a build with more components is not destroyed by one
    /// with fewer. A value of the wrong type is always an error.
    ///
    /// When a setting is present under both its canonical key and an alias,
    /// the canonical value wins and the alias is dropped, whatever order the
    /// two spellings sort in.
    pub fn normalize(&self, values: &mut ConfigValues, strict: bool) -> Result<(), KeyError> {
        let entries = std::mem::take(values);
        for (key, value) in self.canonical_first(entries) {
            match self.key_def(&key) {
                Some(def) if def.key != key && values.contains_key(def.key) => {
                    shadowed_alias(&key, def.key);
                }
                Some(def) => {
                    let canonical = (def.validate)(&value)
                        .map_err(|reason| KeyError::Invalid { key, reason })?;
                    values.insert(def.key.to_string(), canonical);
                }
                None => {
                    unknown_key(&key, strict)?;
                    values.insert(key, value);
                }
            }
        }
        Ok(())
    }
}

impl ConfigSchema {
    /// `entries` reordered so every alias comes after all canonical (and
    /// unknown) keys. Normalizing walks this order, so a canonical value is
    /// in place before any alias of it is seen, and the alias is dropped.
    ///
    /// Without it the outcome would depend on how the spellings sort: a
    /// `BTreeMap` puts `llm.api_key` before its alias `llm_api_key` ('.' <
    /// '_'), so a stale alias read from an old config file would overwrite
    /// the canonical value an env var or a `set` just put there.
    fn canonical_first(&self, entries: ConfigValues) -> Vec<(String, Value)> {
        let (canonical, aliases): (Vec<_>, Vec<_>) = entries
            .into_iter()
            .partition(|(key, _)| self.key_def(key).is_none_or(|def| def.key == key));
        canonical.into_iter().chain(aliases).collect()
    }
}

/// Section `T` from one JSON object keyed by canonical key (`"llm.model"`) or
/// alias (the Python SDK's flat name, `"llm_model"`), every setting the object
/// leaves out at `T`'s own default. See [`CallSection::from_object`] for the
/// key rules; a per-call config that should take the rest from the
/// environment keeps the [`CallSection`] instead.
pub fn section_from_object<T: ConfigSection>(
    object: &serde_json::Map<String, Value>,
) -> Result<T, KeyError> {
    CallSection::<T>::from_object(object).map(|call| call.section())
}

/// A per-call config section, such as recall's `llm_config`: only the
/// settings the call gave, by canonical key.
///
/// Python's per-call configs are pydantic `BaseSettings`, so a setting the
/// call leaves out comes from the environment, not from the class default.
/// Keeping what the call gave apart from what it left out lets the caller
/// fill the rest from the configuration's environment layer
/// ([`CallSection::over`]) instead of from `T::default()`.
///
/// `Debug` masks the section's secrets (and credentials embedded in any other
/// value), as a typed section's does.
pub struct CallSection<T> {
    values: ConfigValues,
    section: std::marker::PhantomData<fn() -> T>,
}

impl<T> Clone for CallSection<T> {
    fn clone(&self) -> Self {
        Self {
            values: self.values.clone(),
            section: std::marker::PhantomData,
        }
    }
}

impl<T> PartialEq for CallSection<T> {
    fn eq(&self, other: &Self) -> bool {
        self.values == other.values
    }
}

impl<T: ConfigSection> std::fmt::Debug for CallSection<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut map = f.debug_map();
        for (key, value) in &self.values {
            let secret = T::schema()
                .keys
                .iter()
                .any(|def| def.key == key && def.secret);
            let shown = if secret {
                crate::mask_secret(value.clone(), crate::REDACTED)
            } else {
                Value::String(crate::redact_credentials(&value.to_string()).into_owned())
            };
            map.entry(key, &shown);
        }
        map.finish()
    }
}

impl<T: ConfigSection> CallSection<T> {
    fn schema() -> ConfigSchema {
        ConfigSchema {
            sections: vec![T::schema()],
            ..ConfigSchema::default()
        }
    }

    /// The settings in `values` (canonical keys or aliases of `T`'s
    /// settings), checked and in canonical form. A key that names no setting
    /// of `T` is ignored with a warning, as Python's `extra="allow"` settings
    /// models accept it; a known key with a value of the wrong type is an
    /// error.
    pub fn from_values(values: ConfigValues) -> Result<Self, KeyError> {
        let schema = Self::schema();
        let mut known = ConfigValues::new();
        for (key, value) in values {
            if schema.key_def(&key).is_none() {
                // Not `unknown_key`: its hint (`strict_config`) does not apply
                // to a per-call object, which is never strict.
                tracing::warn!(
                    key = key.as_str(),
                    section = T::schema().name,
                    "ignoring a key that names no setting of this per-call config section"
                );
                continue;
            }
            known.insert(key, value);
        }
        schema.normalize(&mut known, true)?;
        Ok(Self {
            values: known,
            section: std::marker::PhantomData,
        })
    }

    /// [`Self::from_values`] from one JSON object, such as a binding's
    /// `llmConfig` opt.
    pub fn from_object(object: &serde_json::Map<String, Value>) -> Result<Self, KeyError> {
        Self::from_values(object.clone().into_iter().collect())
    }

    /// The settings the call gave, by canonical key.
    pub fn values(&self) -> &ConfigValues {
        &self.values
    }

    /// The section as the call gave it, every other setting at its default.
    pub fn section(&self) -> T {
        T::from_values(&self.values)
    }

    /// The whole section's values for the call: `base`'s values of `T`'s
    /// settings (canonical key, else an alias), with the call's on top. With
    /// the configuration's environment layer as `base`, this is what Python's
    /// `BaseSettings` builds for a per-call config: what the call gave, the
    /// environment for the rest, and the defaults where neither sets one.
    pub fn over(&self, base: &ConfigValues) -> ConfigValues {
        let mut values = ConfigValues::new();
        for def in T::schema().keys {
            let from_base = base
                .get(def.key)
                .or_else(|| def.aliases.iter().find_map(|alias| base.get(*alias)));
            if let Some(value) = from_base {
                values.insert(def.key.to_string(), value.clone());
            }
        }
        values.extend(self.values.clone());
        values
    }
}

/// Replace section `T` in `values` with `section_values` (canonical keys, as
/// a section's `to_values` returns them): every key and alias spelling of
/// `T`'s settings is removed first, so nothing configured for the old section
/// survives the replacement.
pub fn replace_section<T: ConfigSection>(values: &mut ConfigValues, section_values: ConfigValues) {
    for def in T::schema().keys {
        remove_aliases(def, values);
        values.remove(def.key);
    }
    values.extend(section_values);
}

/// Every alias spelling of `def` removed from `values`.
fn remove_aliases(def: &KeyDef, values: &mut ConfigValues) {
    for alias in def.aliases {
        values.remove(*alias);
    }
}

fn shadowed_alias(alias: &str, canonical: &str) {
    tracing::warn!(
        alias,
        canonical,
        "config value under an alias is ignored: the canonical key is also set"
    );
}

/// What [`ConfigSchema::normalize_lenient`] found wrong with a bulk-loaded
/// set of values.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LenientReport {
    /// Keys that match no registered setting. They are kept in the values.
    pub unknown: Vec<String>,
    /// Known keys whose value has the wrong type, as `(canonical key,
    /// reason)`. Their values are dropped, so the setting keeps its default.
    pub invalid: Vec<(String, String)>,
}

impl ConfigSchema {
    /// [`ConfigSchema::normalize`] for values that arrive in bulk at startup
    /// (a config file, a binding's settings object), where the whole set must
    /// be read before anything can fail: aliases are rewritten, a value of the
    /// wrong type is dropped and reported, and an unknown key is kept with a
    /// warning. The caller turns the report into an error at its next
    /// fallible step: a wrongly typed value always, an unknown key under
    /// strict mode.
    pub fn normalize_lenient(&self, values: &mut ConfigValues) -> LenientReport {
        let mut report = LenientReport::default();
        let entries = std::mem::take(values);
        for (key, value) in self.canonical_first(entries) {
            match self.key_def(&key) {
                Some(def) if def.key != key && values.contains_key(def.key) => {
                    shadowed_alias(&key, def.key);
                }
                Some(def) => match (def.validate)(&value) {
                    Ok(canonical) => {
                        values.insert(def.key.to_string(), canonical);
                    }
                    Err(reason) => {
                        tracing::warn!(key, reason, "config value of the wrong type");
                        report.invalid.push((def.key.to_string(), reason));
                    }
                },
                None => {
                    // Warn now; strict mode turns it into an error at the
                    // caller's next fallible step.
                    let _ = unknown_key(&key, false);
                    report.unknown.push(key.clone());
                    values.insert(key, value);
                }
            }
        }
        report
    }

    /// Every registered setting with its current value (from `values`, else
    /// its default), keyed canonically. With `mask = Some(marker)`, every
    /// secret that is set ([`secret_is_set`](crate::secret_is_set): not null
    /// and not `""`) is replaced by `marker`; an unset one keeps its `null` or
    /// `""`. Every other value is shown with the credentials embedded in it
    /// masked ([`redact_json_credentials`](crate::redact_json_credentials)):
    /// a connection URL is a non-secret key, but `postgres://u:pw@h/db` must
    /// not come back with `pw`. `mask = None` returns every value verbatim.
    pub fn snapshot(&self, values: &ConfigValues, mask: Option<&str>) -> ConfigValues {
        self.key_defs()
            .map(|def| {
                let value = values.get(def.key).cloned().unwrap_or_else(def.default);
                let shown = match mask {
                    Some(marker) if def.secret => crate::mask_secret(value, marker),
                    Some(_) => crate::redact_json_credentials(value),
                    None => value,
                };
                (def.key.to_string(), shown)
            })
            .collect()
    }

    /// Keys of `values` that match no registered setting.
    pub fn unknown_keys<'a>(&self, values: &'a ConfigValues) -> Vec<&'a str> {
        values
            .keys()
            .filter(|key| self.key_def(key).is_none())
            .map(String::as_str)
            .collect()
    }
}

/// Declare a typed configuration section.
///
/// ```
/// cognee_config_core::config_section! {
///     /// Ladybug embedded graph database.
///     pub struct LadybugConfig in "graph.ladybug" {
///         /// Maximum database size in bytes.
///         pub max_db_size: u64 = 1 << 30 => {
///             env: ["GRAPH_MAX_DB_SIZE"],
///             alias: ["graph_max_db_size"],
///             secret: false,
///         },
///     }
/// }
///
/// use cognee_config_core::{ConfigSection, ConfigValues};
/// assert_eq!(LadybugConfig::schema().keys[0].key, "graph.ladybug.max_db_size");
/// assert_eq!(LadybugConfig::from_values(&ConfigValues::new()).max_db_size, 1 << 30);
/// ```
///
/// Each field becomes the setting `"<section>.<field>"`, bound to `env` (in
/// priority order) and reachable under each `alias` (use the Python SDK's flat
/// name where there is one). The field type must implement
/// [`ConfigValue`](crate::ConfigValue) and `Debug`.
///
/// The struct derives `Clone` and `PartialEq` and gets a hand-written `Debug`
/// that never prints a `secret: true` field: such a field shows as the
/// [`REDACTED`](crate::REDACTED) marker when set and as its own unset value
/// (`None`, `""`) otherwise (see [`Redacted`](crate::Redacted)). Every other
/// field prints its own `Debug` with embedded credentials masked (see
/// [`redact_credentials`](crate::redact_credentials)), so a connection URL
/// such as `postgres://user:pw@host/db` shows without its password.
#[macro_export]
macro_rules! config_section {
    (
        $(#[doc = $sdoc:literal])*
        $vis:vis struct $name:ident in $section:literal {
            $(
                $(#[doc = $doc:literal])*
                $fvis:vis $field:ident : $ty:ty = $default:expr => {
                    env: [$($env:literal),* $(,)?],
                    alias: [$($alias:literal),* $(,)?],
                    secret: $secret:literal $(,)?
                }
            ),* $(,)?
        }
    ) => {
        $(#[doc = $sdoc])*
        #[derive(Clone, PartialEq)]
        $vis struct $name {
            $(
                $(#[doc = $doc])*
                $fvis $field: $ty,
            )*
        }

        // Hand-written so a secret field never reaches a log line.
        impl ::core::fmt::Debug for $name {
            fn fmt(&self, f: &mut ::core::fmt::Formatter<'_>) -> ::core::fmt::Result {
                f.debug_struct(stringify!($name))
                    $(
                        .field(
                            stringify!($field),
                            &$crate::SectionFieldDebug(&self.$field, $secret),
                        )
                    )*
                    .finish()
            }
        }

        impl ::core::default::Default for $name {
            fn default() -> Self {
                Self { $($field: $default,)* }
            }
        }

        impl $name {
            /// Every setting of this section as JSON, keyed canonically: the
            /// inverse of `ConfigSection::from_values`.
            #[allow(dead_code, reason = "not every section is written back")]
            pub fn to_values(&self) -> $crate::ConfigValues {
                #[allow(unused_mut, reason = "a section may have no fields")]
                let mut values = $crate::ConfigValues::new();
                $(
                    values.insert(
                        concat!($section, ".", stringify!($field)).to_string(),
                        $crate::ConfigValue::to_json(&self.$field),
                    );
                )*
                values
            }
        }

        impl $crate::ConfigSection for $name {
            fn schema() -> &'static $crate::SectionSchema {
                static SCHEMA: $crate::SectionSchema = $crate::SectionSchema {
                    name: $section,
                    doc: concat!($($sdoc, "\n",)*),
                    keys: &[
                        $(
                            $crate::KeyDef {
                                key: concat!($section, ".", stringify!($field)),
                                aliases: &[$($alias),*],
                                env: &[$($env),*],
                                secret: $secret,
                                doc: concat!($($doc, "\n",)*),
                                default: || {
                                    let value: $ty = $default;
                                    $crate::ConfigValue::to_json(&value)
                                },
                                parse_env: |raw| {
                                    <$ty as $crate::ConfigValue>::parse_env(raw)
                                        .map(|v| $crate::ConfigValue::to_json(&v))
                                },
                                validate: |value| {
                                    <$ty as $crate::ConfigValue>::from_json(value)
                                        .map(|v| $crate::ConfigValue::to_json(&v))
                                },
                            },
                        )*
                    ],
                };
                &SCHEMA
            }

            fn from_values(values: &$crate::ConfigValues) -> Self {
                #[allow(unused_mut, reason = "a section may have no fields")]
                let mut section = Self::default();
                $(
                    // Canonical key first, then an alias: a raw map (e.g. a
                    // config file not yet normalized) may still use one.
                    let value = values
                        .get(concat!($section, ".", stringify!($field)))
                        .or_else(|| [$($alias),*].iter().find_map(|alias: &&str| values.get(*alias)));
                    if let Some(value) = value
                        && let Ok(v) = <$ty as $crate::ConfigValue>::from_json(value)
                    {
                        section.$field = v;
                    }
                )*
                section
            }
        }
    };
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test code — panics are acceptable failures"
)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::MapEnv;

    crate::config_section! {
        /// A test section.
        pub struct Demo in "demo" {
            /// A size.
            pub size: u32 = 7 => { env: ["DEMO_SIZE", "DEMO_SIZE_ALIAS"], alias: ["demo_size"], secret: false },
            /// A token.
            pub token: Option<String> = None => { env: ["DEMO_TOKEN"], alias: [], secret: true },
            /// A flag.
            pub flag: bool = false => { env: [], alias: [], secret: false },
        }
    }

    crate::config_section! {
        /// Collides with `Demo`.
        pub struct Clash in "clash" {
            /// Reuses Demo's alias.
            pub x: u32 = 0 => { env: [], alias: ["demo_size"], secret: false },
        }
    }

    fn schema() -> ConfigSchema {
        let mut schema = ConfigSchema::new();
        schema.add(Demo::schema()).unwrap();
        schema
    }

    /// A per-call object takes canonical keys and aliases, leaves the rest at
    /// the section defaults, ignores unknown keys and refuses a wrong type.
    #[test]
    fn section_from_object_reads_keys_and_aliases_over_defaults() {
        let object = json!({ "demo_size": 11, "demo.token": "t", "extra": 1 });
        let demo: Demo = section_from_object(object.as_object().unwrap()).unwrap();
        assert_eq!(
            demo,
            Demo {
                size: 11,
                token: Some("t".to_string()),
                flag: false,
            }
        );

        let empty: Demo = section_from_object(&serde_json::Map::new()).unwrap();
        assert_eq!(empty, Demo::default());

        let wrong = json!({ "demo.size": "big" });
        let err = section_from_object::<Demo>(wrong.as_object().unwrap()).unwrap_err();
        assert!(matches!(err, KeyError::Invalid { .. }), "{err:?}");
    }

    /// A call section keeps only what the call gave; `over` fills the rest
    /// from a base layer (canonical key or alias), the call winning, and
    /// leaves what neither sets to the section's default.
    #[test]
    fn call_section_takes_what_the_call_left_out_from_the_base() {
        let call =
            CallSection::<Demo>::from_object(json!({ "demo_size": 11 }).as_object().unwrap())
                .unwrap();
        assert_eq!(call.values().len(), 1);
        assert_eq!(call.values()["demo.size"], json!(11));

        let base: ConfigValues = [
            ("demo.size".to_string(), json!(3)),
            ("demo.token".to_string(), json!("from-env")),
            ("other.key".to_string(), json!(1)),
        ]
        .into();
        let whole = Demo::from_values(&call.over(&base));
        assert_eq!(
            whole,
            Demo {
                size: 11,
                token: Some("from-env".to_string()),
                flag: false,
            }
        );
        assert!(!call.over(&base).contains_key("other.key"));
        // An alias in the base counts too.
        let aliased: ConfigValues = [("demo_size".to_string(), json!(5))].into();
        let empty = CallSection::<Demo>::from_values(ConfigValues::new()).unwrap();
        assert_eq!(Demo::from_values(&empty.over(&aliased)).size, 5);
        // With no base the section's defaults apply.
        assert_eq!(empty.section(), Demo::default());
    }

    #[test]
    fn call_section_debug_masks_secrets() {
        let call = CallSection::<Demo>::from_object(
            json!({ "demo.token": "sk-secret", "demo.size": 2 })
                .as_object()
                .unwrap(),
        )
        .unwrap();
        let shown = format!("{call:?}");
        assert!(!shown.contains("sk-secret"), "{shown}");
        assert!(shown.contains(crate::REDACTED), "{shown}");
        assert!(shown.contains("demo.size"), "{shown}");
    }

    /// `to_values` round-trips through `from_values`, and `replace_section`
    /// drops every old spelling of the section before writing the new one.
    #[test]
    fn to_values_round_trips_and_replace_section_replaces_the_whole_section() {
        let demo = Demo {
            size: 3,
            token: None,
            flag: true,
        };
        let values = demo.to_values();
        assert_eq!(values.len(), 3);
        assert_eq!(Demo::from_values(&values), demo);

        let mut configured: ConfigValues = [
            ("demo_size".to_string(), json!(9)),
            ("demo.token".to_string(), json!("old")),
            ("other.key".to_string(), json!(true)),
        ]
        .into_iter()
        .collect();
        replace_section::<Demo>(&mut configured, Demo::default().to_values());
        assert_eq!(Demo::from_values(&configured), Demo::default());
        assert!(!configured.contains_key("demo_size"));
        assert_eq!(configured.get("other.key"), Some(&json!(true)));
    }

    /// `{:?}` of a section never prints a secret: a set secret shows as the
    /// marker, an unset one as `None`, and non-secret fields as usual.
    #[test]
    fn section_debug_redacts_secrets() {
        let demo = Demo {
            size: 9,
            token: Some("sk-super-secret-value".to_string()),
            flag: true,
        };
        for out in [format!("{demo:?}"), format!("{demo:#?}")] {
            assert!(!out.contains("sk-super-secret-value"), "{out}");
            assert!(out.contains(crate::REDACTED), "{out}");
            assert!(out.contains("size: 9"), "{out}");
            assert!(out.contains("flag: true"), "{out}");
        }
        assert_eq!(
            format!("{demo:?}"),
            "Demo { size: 9, token: ***REDACTED***, flag: true }"
        );
        assert_eq!(
            format!("{:?}", Demo::default()),
            "Demo { size: 7, token: None, flag: false }"
        );
        // An empty secret is unset: it shows as itself, not as the marker.
        let empty = Demo {
            token: Some(String::new()),
            ..Demo::default()
        };
        assert_eq!(
            format!("{empty:?}"),
            "Demo { size: 7, token: Some(\"\"), flag: false }"
        );
    }

    crate::config_section! {
        /// A connection section.
        pub struct Conn in "conn" {
            /// Connection URL; not a secret, but may embed one.
            pub url: String = String::new() => { env: [], alias: [], secret: false },
            /// Password.
            pub password: String = String::new() => { env: [], alias: [], secret: true },
        }
    }

    /// A non-secret field that embeds a credential (a connection URL) shows
    /// without it; an unset string secret shows as `""`.
    #[test]
    fn section_debug_masks_credentials_in_urls() {
        let conn = Conn {
            url: "postgres://cognee:hunter2@db:5432/cognee?sslpassword=pw2".to_string(),
            password: String::new(),
        };
        for out in [format!("{conn:?}"), format!("{conn:#?}")] {
            assert!(!out.contains("hunter2"), "{out}");
            assert!(!out.contains("pw2"), "{out}");
            assert!(
                out.contains("postgres://cognee:***REDACTED***@db:5432/cognee"),
                "{out}"
            );
        }
        assert!(format!("{conn:?}").contains("password: \"\""));
    }

    /// The masked snapshot (what a binding's `config.get()` returns) shows a
    /// non-secret connection URL without its password; the unmasked one keeps
    /// every value verbatim.
    #[test]
    fn masked_snapshot_masks_credentials_in_non_secret_values() {
        let mut schema = ConfigSchema::new();
        schema.add(Conn::schema()).expect("no collision");
        let mut values = ConfigValues::new();
        values.insert("conn.url".into(), json!("postgres://u:pw@h/db"));
        values.insert("conn.password".into(), json!("hunter2"));

        let masked = schema.snapshot(&values, Some(crate::REDACTED));
        assert_eq!(
            masked["conn.url"],
            json!("postgres://u:***REDACTED***@h/db")
        );
        assert_eq!(masked["conn.password"], json!(crate::REDACTED));

        let raw = schema.snapshot(&values, None);
        assert_eq!(raw["conn.url"], json!("postgres://u:pw@h/db"));
        assert_eq!(raw["conn.password"], json!("hunter2"));
    }

    #[test]
    fn section_declares_namespaced_keys() {
        let keys: Vec<_> = Demo::schema().keys.iter().map(|k| k.key).collect();
        assert_eq!(keys, ["demo.size", "demo.token", "demo.flag"]);
        assert!(Demo::schema().keys[1].secret);
        assert_eq!(Demo::schema().keys[0].doc.trim(), "A size.");
    }

    #[test]
    fn numeric_env_values_ignore_surrounding_whitespace() {
        assert_eq!(<u32 as ConfigValue>::parse_env(" 48 "), Some(48));
        assert_eq!(<u64 as ConfigValue>::parse_env("\t7\n"), Some(7));
        assert_eq!(<f64 as ConfigValue>::parse_env(" 0.5 "), Some(0.5));
        assert_eq!(<u32 as ConfigValue>::parse_env(" 4 8 "), None);
    }

    /// `StrictBool` recognises both polarities and refuses everything else,
    /// where `bool` would read every unrecognised value as `false`.
    #[test]
    fn strict_bool_refuses_unrecognised_values() {
        for raw in ["true", " TRUE ", "1", "yes", "On"] {
            assert_eq!(
                StrictBool::parse_env(raw),
                Some(StrictBool(true)),
                "{raw:?}"
            );
        }
        for raw in ["false", "False", "0", "no", " off "] {
            assert_eq!(
                StrictBool::parse_env(raw),
                Some(StrictBool(false)),
                "{raw:?}"
            );
        }
        for raw in ["ture", "2", "enabled", "y", "  "] {
            assert_eq!(StrictBool::parse_env(raw), None, "{raw:?}");
            assert_eq!(
                <bool as ConfigValue>::parse_env(raw),
                Some(false),
                "{raw:?}"
            );
        }
        assert_eq!(StrictBool::from_json(&json!(true)), Ok(StrictBool(true)));
        assert!(StrictBool::from_json(&json!("true")).is_err());
        assert_eq!(StrictBool(false).to_json(), json!(false));
    }

    #[test]
    fn env_overlay_follows_priority_and_ignores_malformed_values() {
        let schema = schema();
        let mut values = ConfigValues::new();
        let env = MapEnv::new()
            .with("DEMO_SIZE", "")
            .with("DEMO_SIZE_ALIAS", "9")
            .with("DEMO_TOKEN", "t");
        schema.overlay_env(&mut values, &env);
        let demo = Demo::from_values(&values);
        assert_eq!(demo.size, 9, "empty primary falls through to the alias");
        assert_eq!(demo.token.as_deref(), Some("t"));

        let mut values = ConfigValues::new();
        schema.overlay_env(
            &mut values,
            &MapEnv::new()
                .with("DEMO_SIZE", "abc")
                .with("DEMO_SIZE_ALIAS", "9"),
        );
        assert_eq!(
            Demo::from_values(&values).size,
            7,
            "malformed primary is ignored, no fallthrough"
        );
    }

    #[test]
    fn set_accepts_aliases_and_checks_types() {
        let schema = schema();
        let mut values = ConfigValues::new();
        assert_eq!(
            schema.set(&mut values, "demo_size", &json!(3)),
            Ok("demo.size")
        );
        assert_eq!(schema.get(&values, "demo.size"), Some(json!(3)));
        assert_eq!(
            schema.get(&values, "demo.flag"),
            Some(json!(false)),
            "default"
        );
        assert!(matches!(
            schema.set(&mut values, "demo.size", &json!("x")),
            Err(KeyError::Invalid { .. })
        ));
        assert_eq!(
            schema.set(&mut values, "nope", &json!(1)),
            Err(KeyError::Unknown("nope".into()))
        );
    }

    /// A stale alias (e.g. from an old config file) must not overwrite the
    /// canonical value set beside it, even though `demo.size` sorts before
    /// `demo_size` and so is walked first.
    #[test]
    fn normalize_lets_the_canonical_key_win_over_an_alias() {
        let schema = schema();
        let both = || -> ConfigValues {
            [
                ("demo.size".to_string(), json!(10)),
                ("demo_size".to_string(), json!(3)),
            ]
            .into()
        };

        let mut values = both();
        schema.normalize(&mut values, true).unwrap();
        assert_eq!(values.get("demo.size"), Some(&json!(10)));
        assert!(!values.contains_key("demo_size"), "the alias is dropped");

        let mut values = both();
        let report = schema.normalize_lenient(&mut values);
        assert_eq!(report, LenientReport::default());
        assert_eq!(values.get("demo.size"), Some(&json!(10)));
        assert!(!values.contains_key("demo_size"));
    }

    #[test]
    fn set_and_remove_clear_alias_spellings() {
        let schema = schema();
        let mut values: ConfigValues = [("demo_size".to_string(), json!(3))].into();
        schema.set(&mut values, "demo.size", &json!(5)).unwrap();
        assert_eq!(values.get("demo.size"), Some(&json!(5)));
        assert!(!values.contains_key("demo_size"), "set drops a stale alias");

        values.insert("demo_size".to_string(), json!(3));
        assert_eq!(schema.remove(&mut values, "demo_size"), Some("demo.size"));
        assert!(values.is_empty(), "remove clears every spelling");
        assert_eq!(schema.remove(&mut values, "nope"), None);
    }

    #[test]
    fn normalize_canonicalizes_and_applies_the_unknown_key_policy() {
        let schema = schema();
        let mut values: ConfigValues = [
            ("demo_size".to_string(), json!(4)),
            ("stale.key".to_string(), json!(1)),
        ]
        .into();
        schema.normalize(&mut values, false).unwrap();
        assert_eq!(values.get("demo.size"), Some(&json!(4)));
        assert_eq!(values.get("stale.key"), Some(&json!(1)), "lenient keeps it");

        let mut values: ConfigValues = [("stale.key".to_string(), json!(1))].into();
        assert_eq!(
            schema.normalize(&mut values, true),
            Err(KeyError::Unknown("stale.key".into()))
        );
    }

    #[test]
    fn normalize_lenient_reports_wrong_types_and_keeps_unknown_keys() {
        let schema = schema();
        let mut values: ConfigValues = [
            ("demo_size".to_string(), json!("big")),
            ("demo.flag".to_string(), json!(true)),
            ("stale.key".to_string(), json!(1)),
        ]
        .into();
        let report = schema.normalize_lenient(&mut values);
        assert_eq!(report.unknown, vec!["stale.key".to_string()]);
        assert_eq!(report.invalid.len(), 1);
        assert_eq!(
            report.invalid[0].0, "demo.size",
            "reported under the canonical key"
        );
        assert!(
            !values.contains_key("demo.size"),
            "the wrong value is dropped"
        );
        assert!(!values.contains_key("demo_size"));
        assert_eq!(values.get("demo.flag"), Some(&json!(true)));
        assert_eq!(
            values.get("stale.key"),
            Some(&json!(1)),
            "unknown keys are kept"
        );
    }

    #[test]
    fn collisions_are_rejected_and_re_registration_is_idempotent() {
        let mut schema = schema();
        schema.add(Demo::schema()).unwrap();
        assert_eq!(schema.sections().len(), 1);
        let err = schema.add(Clash::schema()).unwrap_err();
        assert_eq!(err.name, "demo_size");

        let mut schema = ConfigSchema::new();
        schema.reserve("core Settings", ["demo_size"], []).unwrap();
        assert!(
            schema.add(Demo::schema()).is_err(),
            "a reserved key cannot be claimed"
        );
    }
}
