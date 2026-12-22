#[cfg(test)]
use schemars::JsonSchema;
use serde::{de, Deserialize, Deserializer, Serialize};

#[cfg(test)]
const CREDENTIAL_PREFIX: &str = r"(^|[:/+])((sk|rk)-[a-zA-Z0-9_-]{16,}|(gh[pousr]_|github_pat_)[a-zA-Z0-9_]+|xox[baprs]-[a-zA-Z0-9-]+|hv[sb]\.[a-zA-Z0-9_-]+|ya29\.[a-zA-Z0-9_-]+)";

fn has_credential_literal(value: &str) -> bool {
    value.split([':', '/', '+']).any(|segment| {
        if let Some(tail) = segment
            .strip_prefix("sk-")
            .or_else(|| segment.strip_prefix("rk-"))
        {
            return tail
                .bytes()
                .take_while(|byte| identifier_byte(*byte, b"_-"))
                .count()
                >= 16;
        }
        [
            ("ghp_", b"_" as &[u8]),
            ("gho_", b"_"),
            ("ghu_", b"_"),
            ("ghs_", b"_"),
            ("ghr_", b"_"),
            ("github_pat_", b"_"),
            ("xoxb-", b"-"),
            ("xoxa-", b"-"),
            ("xoxp-", b"-"),
            ("xoxr-", b"-"),
            ("xoxs-", b"-"),
            ("hvs.", b"_-"),
            ("hvb.", b"_-"),
            ("ya29.", b"_-"),
        ]
        .iter()
        .any(|(prefix, punctuation)| {
            segment
                .strip_prefix(prefix)
                .and_then(|tail| tail.bytes().next())
                .is_some_and(|byte| identifier_byte(byte, punctuation))
        })
    })
}

fn identifier_byte(byte: u8, punctuation: &[u8]) -> bool {
    byte.is_ascii_alphanumeric() || punctuation.contains(&byte)
}

fn starts_and_continues(
    value: &str,
    first: impl Fn(u8) -> bool,
    rest: impl Fn(u8) -> bool,
) -> bool {
    let mut bytes = value.bytes();
    bytes.next().is_some_and(first) && bytes.all(rest)
}

fn lower_name(value: &str, punctuation: &[u8]) -> bool {
    starts_and_continues(
        value,
        |byte| byte.is_ascii_lowercase(),
        |byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || punctuation.contains(&byte),
    )
}

fn capability_id(value: &str) -> bool {
    value.split('.').all(|segment| lower_name(segment, b"_-"))
}

fn scope_ref(value: &str, prefix: &str) -> bool {
    value.strip_prefix(prefix).is_some_and(|id| {
        starts_and_continues(
            id,
            |byte| byte.is_ascii_alphanumeric(),
            |byte| identifier_byte(byte, b"._-"),
        )
    })
}

fn permission(value: &str) -> bool {
    let mut segments = value.split(':');
    segments.next().is_some_and(|part| lower_name(part, b"_-"))
        && segments.next().is_some_and(|part| lower_name(part, b"_-"))
        && segments.next().is_some_and(|part| lower_name(part, b"._-"))
        && segments.next().is_none()
}

fn package_path(value: &str) -> bool {
    value.split('/').all(|part| {
        starts_and_continues(
            part,
            |byte| identifier_byte(byte, b"_-"),
            |byte| identifier_byte(byte, b"._-"),
        )
    })
}

fn duration(value: &str) -> bool {
    let digits = value.bytes().take_while(u8::is_ascii_digit).count();
    (1..=9).contains(&digits)
        && !value.starts_with('0')
        && matches!(&value[digits..], "ms" | "s" | "m" | "h" | "d")
}

fn semver(value: &str) -> bool {
    let valid_number = |part: &str| {
        !part.is_empty()
            && part.bytes().all(|byte| byte.is_ascii_digit())
            && (part.len() == 1 || !part.starts_with('0'))
    };
    let valid_identifiers = |segments: &str, prerelease: bool| {
        segments.split('.').all(|segment| {
            !segment.is_empty()
                && segment.bytes().all(|byte| identifier_byte(byte, b"-"))
                && (!prerelease
                    || segment.bytes().any(|byte| !byte.is_ascii_digit())
                    || valid_number(segment))
        })
    };
    let (release, build) = value
        .split_once('+')
        .map_or((value, None), |(release, build)| (release, Some(build)));
    let (core, prerelease) = release
        .split_once('-')
        .map_or((release, None), |(core, prerelease)| {
            (core, Some(prerelease))
        });
    core.split('.').count() == 3
        && core.split('.').all(valid_number)
        && prerelease.is_none_or(|part| valid_identifiers(part, true))
        && build.is_none_or(|part| valid_identifiers(part, false))
}

// The schema patterns describe the lexical rules of the corresponding parser.
macro_rules! manifest_string {
    ($name:ident, $pattern:literal, $limit:literal, $valid:expr) => {
        #[derive(Clone, Debug, Eq, PartialEq, Hash, Serialize)]
        #[cfg_attr(test, derive(JsonSchema), schemars(extend(
            "pattern" = $pattern, "maxLength" = $limit, "not" = {"pattern": CREDENTIAL_PREFIX}
        )))]
        pub struct $name(String);

        impl $name {
            pub fn as_str(&self) -> &str {
                &self.0
            }
        }

        impl<'de> Deserialize<'de> for $name {
            fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                let value = String::deserialize(deserializer)?;
                if value.len() > $limit || !($valid)(&value) || has_credential_literal(&value) {
                    return Err(de::Error::custom(concat!("invalid ", stringify!($name))));
                }
                Ok(Self(value))
            }
        }
    };
}

manifest_string!(
    CapabilityId,
    r"^[a-z][a-z0-9_-]*(\.[a-z][a-z0-9_-]*)*$",
    96,
    capability_id
);
manifest_string!(
    ThreadRef,
    r"^thread:[a-zA-Z0-9][a-zA-Z0-9._-]*$",
    128,
    |value| scope_ref(value, "thread:")
);
manifest_string!(
    ChatRef,
    r"^chat:[a-zA-Z0-9][a-zA-Z0-9._-]*$",
    128,
    |value| scope_ref(value, "chat:")
);
manifest_string!(
    Permission,
    r"^[a-z][a-z0-9_-]*:[a-z][a-z0-9_-]*:[a-z][a-z0-9._-]*$",
    128,
    permission
);
manifest_string!(
    SecretName,
    r"^[a-z][a-z0-9]*(-[a-z0-9]+)*$",
    96,
    |value: &str| {
        let mut segments = value.split('-');
        segments.next().is_some_and(|part| lower_name(part, b""))
            && segments.all(|part| {
                !part.is_empty()
                    && part
                        .bytes()
                        .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit())
            })
    }
);
manifest_string!(
    OperationName,
    r"^[a-z][a-z0-9_-]*$",
    64,
    |value| lower_name(value, b"_-")
);
manifest_string!(
    EventName,
    r"^[a-z][a-z0-9_]*(\.[a-z][a-z0-9_]*)+$",
    96,
    |value: &str| { value.contains('.') && value.split('.').all(|part| lower_name(part, b"_")) }
);
manifest_string!(Duration, r"^[1-9][0-9]{0,8}(ms|s|m|h|d)$", 11, duration);
manifest_string!(
    PackagePath,
    r"^([a-zA-Z0-9_-][a-zA-Z0-9._-]*/)*[a-zA-Z0-9_-][a-zA-Z0-9._-]*$",
    200,
    package_path
);
manifest_string!(
    SchemaPath,
    r"^([a-zA-Z0-9_-][a-zA-Z0-9._-]*/)*[a-zA-Z0-9_-][a-zA-Z0-9._-]*\.json$",
    200,
    |value: &str| { package_path(value) && value.ends_with(".json") }
);
manifest_string!(
    StatePath,
    r"^/var/lib/orkestr/cap/[a-z][a-z0-9_-]*(\.[a-z][a-z0-9_-]*)*$",
    117,
    |value: &str| {
        value
            .strip_prefix("/var/lib/orkestr/cap/")
            .is_some_and(capability_id)
    }
);
manifest_string!(
    CalendarSchedule,
    r"^[a-zA-Z0-9*][a-zA-Z0-9*.,~:/+ -]*$",
    128,
    |value| {
        starts_and_continues(
            value,
            |byte| identifier_byte(byte, b"*"),
            |byte| identifier_byte(byte, b"*.,~:/+ -"),
        )
    }
);

#[derive(Clone, Debug, Eq, PartialEq, Hash, Serialize)]
#[cfg_attr(test, derive(JsonSchema), schemars(
    with = "semver::Version",
    extend("maxLength" = 128, "not" = {"pattern": CREDENTIAL_PREFIX})
))]
pub struct PackageVersion(String);

impl PackageVersion {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl<'de> Deserialize<'de> for PackageVersion {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let version = String::deserialize(deserializer)?;
        if version.len() > 128 || !semver(&version) || has_credential_literal(&version) {
            return Err(de::Error::custom("invalid capability package version"));
        }
        Ok(Self(version))
    }
}

pub const SCHEMA_VERSION: u64 = 1;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[cfg_attr(test, derive(JsonSchema), schemars(with = "u64", extend("const" = SCHEMA_VERSION)))]
pub struct SchemaVersion;

impl Serialize for SchemaVersion {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_u64(SCHEMA_VERSION)
    }
}

impl<'de> Deserialize<'de> for SchemaVersion {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        if u64::deserialize(deserializer)? != SCHEMA_VERSION {
            return Err(de::Error::custom("unsupported capability schema version"));
        }
        Ok(Self)
    }
}
