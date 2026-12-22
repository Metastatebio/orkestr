//! Per-desk switch between the older runtime and Core for desk leases and the desk view proxy.
//! The host writes one routing file; Core reads it on every lease acquire and proxy request.

// File (`ORKESTR_V2_DESK_ROUTING`, root-owned, not writable by group or others):
//
// {"schema_version":1,"revision":2,"core_authority":"listed",
//  "desks":{"probe-desk":{"web_port":16199,"core":true,"fence_floor":10374},"pa":{"web_port":16087}}}
//
// `core_authority` is the switch: `none` (every desk stays with the older runtime), `listed`
// (only desks with `"core":true`) or `all` (every desk in `desks`). A desk outside `desks` is
// never a Core desk, because Core has no view port for it. `revision` only moves forward: a lower
// revision than this process has already read is refused, so a stale file cannot silently undo
// a switch. A missing file means the switch was never configured. An unreadable or invalid file
// fails closed: lease acquires and the view proxy answer 503 until it is fixed.
//
// `fence_floor` (optional, default 0) is the highest fencing version the other authority issued
// for the desk; the host writes it when the desk changes authority, and whichever authority
// issues the desk's next lease fences above it, so versions never go backwards across a switch.
//
// The switch decides who answers a new acquire and who proxies a view. A lease keeps its
// authority for its whole life: heartbeat and release follow the lease row (Core-minted lease ids
// start with `core:`), so flipping the switch never ends or moves a held lease.
use crate::*;
use serde::Deserialize;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicI64, Ordering};

const MAX_FILE: u64 = 64 * 1024;
const MAX_DESKS: usize = 256;
/// A Core lease nobody heartbeats for this long is released when the desk is next asked for
/// (the older runtime's stale-lease default).
pub(crate) const IDLE_RELEASE_MS: i64 = 15 * 60 * 1000;
/// Prefix of every lease id Core mints; the older runtime's ids never carry it.
pub(crate) const CORE_LEASE_PREFIX: &str = "core:";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct File {
    schema_version: u32,
    revision: i64,
    core_authority: Mode,
    desks: BTreeMap<String, Desk>,
    /// Test rehearsals only shorten this; production omits it.
    #[serde(default)]
    idle_release_ms: Option<i64>,
}

#[derive(Deserialize, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum Mode {
    None,
    Listed,
    All,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Desk {
    web_port: u16,
    #[serde(default)]
    core: bool,
    /// The highest fencing version the other authority issued for this desk, written by the
    /// host when the desk changes authority. Leases issued from then on fence above it.
    #[serde(default)]
    fence_floor: i64,
}

/// Who answers for one desk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Authority {
    V1,
    Core {
        revision: i64,
        web_port: u16,
        idle_release_ms: i64,
        fence_floor: i64,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RoutingError {
    Invalid,
    Regressed,
}

impl RoutingError {
    pub(crate) fn error(self) -> Error {
        match self {
            Self::Invalid => Error(
                StatusCode::SERVICE_UNAVAILABLE,
                "desk_routing_invalid",
                "Desk routing is misconfigured; desks are paused until the host fixes it",
            ),
            Self::Regressed => Error(
                StatusCode::SERVICE_UNAVAILABLE,
                "desk_routing_regressed",
                "Desk routing went back to an older revision; desks are paused until the host fixes it",
            ),
        }
    }
}

#[derive(Clone, Default)]
pub(crate) struct DeskRouting {
    path: Option<Arc<PathBuf>>,
    highest: Arc<AtomicI64>,
}

impl DeskRouting {
    pub(crate) fn at(path: PathBuf) -> Self {
        Self {
            path: Some(Arc::new(path)),
            highest: Arc::default(),
        }
    }

    /// The authority for `slug` under the current file.
    pub(crate) fn authority(&self, slug: &str) -> Result<Authority, RoutingError> {
        let Some(path) = self.path.as_deref() else {
            return Ok(Authority::V1);
        };
        let Some(file) = read(path)? else {
            return Ok(Authority::V1);
        };
        let seen = self.highest.fetch_max(file.revision, Ordering::SeqCst);
        if file.revision < seen {
            return Err(RoutingError::Regressed);
        }
        let Some(desk) = file.desks.get(slug) else {
            return Ok(Authority::V1);
        };
        let core = match file.core_authority {
            Mode::None => false,
            Mode::Listed => desk.core,
            Mode::All => true,
        };
        Ok(if core {
            Authority::Core {
                revision: file.revision,
                web_port: desk.web_port,
                idle_release_ms: file.idle_release_ms.unwrap_or(IDLE_RELEASE_MS),
                fence_floor: desk.fence_floor,
            }
        } else {
            Authority::V1
        })
    }
}

impl Authority {
    pub(crate) fn is_core(&self) -> bool {
        matches!(self, Self::Core { .. })
    }
}

pub(crate) fn core_lease(lease_id: &str) -> bool {
    lease_id.starts_with(CORE_LEASE_PREFIX)
}

fn read(path: &Path) -> Result<Option<File>, RoutingError> {
    use std::os::unix::fs::MetadataExt;
    let meta = match std::fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(RoutingError::Invalid),
    };
    if !meta.file_type().is_file()
        || meta.mode() & 0o022 != 0
        || (meta.uid() != 0 && meta.uid() != current_uid())
        || meta.len() > MAX_FILE
    {
        return Err(RoutingError::Invalid);
    }
    let raw = std::fs::read(path).map_err(|_| RoutingError::Invalid)?;
    let file: File = serde_json::from_slice(&raw).map_err(|_| RoutingError::Invalid)?;
    let mut ports = std::collections::HashSet::new();
    let valid = file.schema_version == 1
        && file.revision >= 1
        && file.desks.len() <= MAX_DESKS
        && file
            .idle_release_ms
            .is_none_or(|ms| (1_000..=24 * 60 * 60 * 1000).contains(&ms))
        && file.desks.iter().all(|(slug, desk)| {
            desktop_slug_valid(slug)
                && desk.web_port >= 1024
                && desk.fence_floor >= 0
                && ports.insert(desk.web_port)
        });
    if !valid {
        return Err(RoutingError::Invalid);
    }
    Ok(Some(file))
}

fn current_uid() -> u32 {
    use std::os::unix::fs::MetadataExt;
    std::fs::metadata("/proc/self")
        .map(|m| m.uid())
        .unwrap_or(u32::MAX)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// Writes a routing file with mode 0644 and returns its path.
    pub(crate) fn write(dir: &Path, body: &serde_json::Value) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let path = dir.join("desk-routing.json");
        let temporary = dir.join("desk-routing.json.tmp");
        std::fs::write(&temporary, body.to_string()).unwrap();
        std::fs::set_permissions(&temporary, std::fs::Permissions::from_mode(0o644)).unwrap();
        std::fs::rename(&temporary, &path).unwrap();
        path
    }

    fn dir() -> PathBuf {
        let dir = std::env::temp_dir().join(format!("desk-routing-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&dir).unwrap();
        dir
    }

    #[test]
    fn the_switch_is_per_desk_and_fails_closed() {
        let dir = dir();
        let unconfigured = DeskRouting::default();
        assert_eq!(unconfigured.authority("probe"), Ok(Authority::V1));
        let routing = DeskRouting::at(dir.join("desk-routing.json"));
        // Never written: every desk stays with the older runtime.
        assert_eq!(routing.authority("probe"), Ok(Authority::V1));
        write(
            &dir,
            &serde_json::json!({"schema_version":1,"revision":1,"core_authority":"listed",
                "desks":{"probe":{"web_port":16199,"core":true},"pa":{"web_port":16087}}}),
        );
        assert_eq!(
            routing.authority("probe"),
            Ok(Authority::Core {
                revision: 1,
                web_port: 16199,
                idle_release_ms: IDLE_RELEASE_MS,
                fence_floor: 0,
            })
        );
        assert_eq!(routing.authority("pa"), Ok(Authority::V1));
        assert_eq!(routing.authority("unlisted"), Ok(Authority::V1));
        write(
            &dir,
            &serde_json::json!({"schema_version":1,"revision":2,"core_authority":"all",
                "desks":{"probe":{"web_port":16199,"core":true},"pa":{"web_port":16087}}}),
        );
        assert!(routing.authority("pa").unwrap().is_core());
        assert_eq!(routing.authority("unlisted"), Ok(Authority::V1));
        // A rollback is a newer revision that turns the switch off.
        write(
            &dir,
            &serde_json::json!({"schema_version":1,"revision":3,"core_authority":"none",
                "desks":{"probe":{"web_port":16199,"core":true}}}),
        );
        assert_eq!(routing.authority("probe"), Ok(Authority::V1));
        // An older revision is refused instead of undoing the rollback.
        write(
            &dir,
            &serde_json::json!({"schema_version":1,"revision":2,"core_authority":"all",
                "desks":{"probe":{"web_port":16199}}}),
        );
        assert_eq!(routing.authority("probe"), Err(RoutingError::Regressed));
        for invalid in [
            serde_json::json!({"schema_version":2,"revision":4,"core_authority":"all","desks":{}}),
            serde_json::json!({"schema_version":1,"revision":4,"core_authority":"all",
                "desks":{"Bad Slug":{"web_port":16199}}}),
            serde_json::json!({"schema_version":1,"revision":4,"core_authority":"all",
                "desks":{"a":{"web_port":80}}}),
            serde_json::json!({"schema_version":1,"revision":4,"core_authority":"all",
                "desks":{"a":{"web_port":16199},"b":{"web_port":16199}}}),
            serde_json::json!({"schema_version":1,"revision":4,"core_authority":"all",
                "desks":{"a":{"web_port":16199,"host":"10.0.0.1"}}}),
            serde_json::json!({"schema_version":1,"revision":4,"core_authority":"all",
                "desks":{},"idle_release_ms":10}),
            serde_json::json!({"schema_version":1,"revision":4,"core_authority":"all",
                "desks":{"a":{"web_port":16199,"fence_floor":-1}}}),
        ] {
            write(&dir, &invalid);
            assert_eq!(
                routing.authority("a"),
                Err(RoutingError::Invalid),
                "{invalid}"
            );
        }
        // Group-writable: refused.
        let path = write(
            &dir,
            &serde_json::json!({"schema_version":1,"revision":5,"core_authority":"none","desks":{}}),
        );
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o664)).unwrap();
        }
        assert_eq!(routing.authority("a"), Err(RoutingError::Invalid));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn the_fence_floor_of_a_core_desk_is_carried() {
        let dir = dir();
        let routing = DeskRouting::at(dir.join("desk-routing.json"));
        write(
            &dir,
            &serde_json::json!({"schema_version":1,"revision":1,"core_authority":"listed",
                "desks":{"probe":{"web_port":16199,"core":true,"fence_floor":10374}}}),
        );
        assert!(matches!(
            routing.authority("probe"),
            Ok(Authority::Core {
                fence_floor: 10374,
                ..
            })
        ));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn only_core_minted_ids_are_core_leases() {
        assert!(core_lease("core:r1:00000000000040008000000000000001"));
        assert!(!core_lease("pa-3:admin:thread:10374"));
        assert!(!core_lease(""));
    }
}
