//! Versioned public capability manifests. Core is authoritative for effective grants.
#[cfg(test)]
mod generator;
pub mod registry;
mod session;
#[cfg(test)]
mod tests;
mod values;
pub mod view;

use crate::operator_alerts::Severity;
#[cfg(test)]
use schemars::JsonSchema;
use serde::{de, Deserialize, Deserializer, Serialize};
pub use session::*;
use std::{collections::BTreeSet, num::NonZeroU16};
pub use values::*;

#[derive(Clone, Debug, Serialize)]
#[cfg_attr(test, derive(JsonSchema))]
#[serde(transparent)]
#[cfg_attr(test, schemars(with = "ManifestV1", title = "CapabilityManifestV1"))]
pub struct CapabilityManifest(ManifestV1);

impl CapabilityManifest {
    pub fn v1(&self) -> &ManifestV1 {
        &self.0
    }
}

impl<'de> Deserialize<'de> for CapabilityManifest {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        // A repeated key would otherwise keep only its last value.
        let UniqueJson(value) = UniqueJson::deserialize(deserializer)?;
        let manifest = ManifestV1::deserialize(value).map_err(de::Error::custom)?;
        manifest.validate().map_err(de::Error::custom)?;
        Ok(Self(manifest))
    }
}

/// A JSON value that refuses a repeated object key at any depth.
pub struct UniqueJson(pub serde_json::Value);

impl<'de> Deserialize<'de> for UniqueJson {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_any(UniqueJsonVisitor).map(Self)
    }
}

struct UniqueJsonVisitor;

impl<'de> de::Visitor<'de> for UniqueJsonVisitor {
    type Value = serde_json::Value;

    fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
        formatter.write_str("a JSON value without repeated object keys")
    }

    fn visit_bool<E: de::Error>(self, value: bool) -> Result<Self::Value, E> {
        Ok(value.into())
    }

    fn visit_i64<E: de::Error>(self, value: i64) -> Result<Self::Value, E> {
        Ok(value.into())
    }

    fn visit_u64<E: de::Error>(self, value: u64) -> Result<Self::Value, E> {
        Ok(value.into())
    }

    fn visit_f64<E: de::Error>(self, value: f64) -> Result<Self::Value, E> {
        serde_json::Number::from_f64(value)
            .map(serde_json::Value::Number)
            .ok_or_else(|| E::custom("non-finite number"))
    }

    fn visit_str<E: de::Error>(self, value: &str) -> Result<Self::Value, E> {
        Ok(value.into())
    }

    fn visit_string<E: de::Error>(self, value: String) -> Result<Self::Value, E> {
        Ok(value.into())
    }

    fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
        Ok(serde_json::Value::Null)
    }

    fn visit_none<E: de::Error>(self) -> Result<Self::Value, E> {
        Ok(serde_json::Value::Null)
    }

    fn visit_some<D: Deserializer<'de>>(self, deserializer: D) -> Result<Self::Value, D::Error> {
        UniqueJson::deserialize(deserializer).map(|value| value.0)
    }

    fn visit_seq<A: de::SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
        let mut values = Vec::new();
        while let Some(UniqueJson(value)) = seq.next_element()? {
            values.push(value);
        }
        Ok(serde_json::Value::Array(values))
    }

    fn visit_map<A: de::MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
        let mut object = serde_json::Map::new();
        while let Some(key) = map.next_key::<String>()? {
            if object.contains_key(&key) {
                return Err(de::Error::custom(format!("duplicate key `{key}`")));
            }
            let UniqueJson(value) = map.next_value()?;
            object.insert(key, value);
        }
        Ok(serde_json::Value::Object(object))
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[cfg_attr(test, derive(JsonSchema))]
#[cfg_attr(test, schemars(extend(
    "unevaluatedProperties" = false,
    "if" = {"properties": {"kind": {"not": {"const": "skill"}}}},
    "then" = {"properties": {"permissions": {"minItems": 1}}}
)))]
pub struct ManifestV1 {
    pub schema_version: SchemaVersion,
    pub id: CapabilityId,
    pub version: PackageVersion,
    #[serde(default)]
    pub lifecycle: CapabilityLifecycle,
    pub owner: CapabilityOwner,
    pub grants: ChatScope,
    pub permissions: Vec<Permission>,
    #[serde(default)]
    pub secrets: Vec<SecretName>,
    pub alert_route: AlertRoute,
    pub config_schema: Option<SchemaPath>,
    pub state: Option<CapabilityState>,
    #[serde(flatten)]
    pub kind: CapabilityKind,
}

impl ManifestV1 {
    fn validate(&self) -> Result<(), &'static str> {
        if !matches!(self.kind, CapabilityKind::Skill { .. }) && self.permissions.is_empty() {
            return Err("executable capability requires an explicit permission");
        }

        if !self.secrets.is_empty()
            && !self
                .permissions
                .iter()
                .any(|permission| permission.as_str().starts_with("credential:read:"))
        {
            return Err("credential references require credential read permission");
        }

        if let CapabilityKind::HostTool { operations, .. } = &self.kind {
            let mut names = BTreeSet::new();
            for operation in operations {
                if !names.insert(operation.name.as_str()) {
                    return Err("duplicate capability operation");
                }
                if operation
                    .permissions
                    .iter()
                    .any(|permission| !self.permissions.contains(permission))
                {
                    return Err("operation permission is missing from capability permissions");
                }
            }
        }

        if let CapabilityKind::Hook { subscribes, .. } = &self.kind {
            let events: BTreeSet<_> = subscribes.iter().map(EventName::as_str).collect();
            if events.len() != subscribes.len() {
                return Err("duplicate hook subscription");
            }
        }

        if let Some(state) = &self.state {
            if state.path.as_str().strip_prefix("/var/lib/orkestr/cap/") != Some(self.id.as_str()) {
                return Err("state path must match the capability id");
            }
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize)]
#[cfg_attr(test, derive(JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum CapabilityLifecycle {
    Proposed,
    #[default]
    Reviewed,
    Installed,
    Active,
    Disabled,
    Retired,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[cfg_attr(test, derive(JsonSchema))]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
// The root schema closes the object after evaluating the common and kind fields.
#[cfg_attr(test, schemars(!deny_unknown_fields))]
pub enum CapabilityKind {
    Skill {
        #[serde(default, deserialize_with = "null_trigger")]
        trigger: (),
        #[serde(default)]
        subscribes: [(); 0],
    },
    Watcher {
        trigger: WatcherTrigger,
        #[serde(default)]
        subscribes: [(); 0],
        health: HealthProbe,
    },
    Hook {
        #[serde(default, deserialize_with = "null_trigger")]
        trigger: (),
        #[serde(deserialize_with = "nonempty")]
        #[cfg_attr(test, schemars(length(min = 1), extend("uniqueItems" = true)))]
        subscribes: Vec<EventName>,
        health: HealthProbe,
    },
    HostTool {
        #[serde(default, deserialize_with = "null_trigger")]
        trigger: (),
        #[serde(default)]
        subscribes: [(); 0],
        #[serde(deserialize_with = "nonempty")]
        #[cfg_attr(test, schemars(length(min = 1)))]
        operations: Vec<Operation>,
        health: HealthProbe,
    },
}

fn null_trigger<'de, D: Deserializer<'de>>(deserializer: D) -> Result<(), D::Error> {
    if Option::<de::IgnoredAny>::deserialize(deserializer)?.is_some() {
        return Err(de::Error::custom(
            "trigger must be null for this capability kind",
        ));
    }
    Ok(())
}

fn nonempty<'de, D: Deserializer<'de>, T: Deserialize<'de>>(
    deserializer: D,
) -> Result<Vec<T>, D::Error> {
    let list = Vec::<T>::deserialize(deserializer)?;
    if list.is_empty() {
        return Err(de::Error::custom("capability list must be nonempty"));
    }
    Ok(list)
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[cfg_attr(test, derive(JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct CapabilityOwner {
    pub thread: ThreadRef,
}

/// This is the eligible scope. Core must separately resolve the effective grant.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[cfg_attr(test, derive(JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct ChatScope {
    pub default: GrantDefault,
    pub chats: Vec<ChatRef>,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[cfg_attr(test, derive(JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum GrantDefault {
    Deny,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[cfg_attr(test, derive(JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct Operation {
    pub name: OperationName,
    #[serde(deserialize_with = "nonempty")]
    #[cfg_attr(test, schemars(length(min = 1)))]
    pub permissions: Vec<Permission>,
    pub input_schema: SchemaPath,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[cfg_attr(test, derive(JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct WatcherTrigger {
    pub schedule: CalendarSchedule,
    pub overlap: WatcherOverlap,
    pub deadline: Duration,
    pub retry: Option<WatcherRetry>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[cfg_attr(test, derive(JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct WatcherRetry {
    pub max_attempts: NonZeroU16,
    pub backoff: Duration,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[cfg_attr(test, derive(JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum WatcherOverlap {
    Skip,
    Queue,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[cfg_attr(test, derive(JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct AlertRoute {
    pub default: Severity,
    pub to: AlertRecipient,
    pub escalate: AlertEscalation,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[cfg_attr(test, derive(JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum AlertRecipient {
    OwnerThread,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[cfg_attr(test, derive(JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum AlertEscalation {
    OwnerDigest,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[cfg_attr(test, derive(JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct HealthProbe {
    pub probe: PackagePath,
    pub interval: Duration,
    pub stale_after: Duration,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[cfg_attr(test, derive(JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct CapabilityState {
    pub path: StatePath,
    pub backup: bool,
}
