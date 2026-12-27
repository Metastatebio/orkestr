use super::*;
use crate::conversation_resources_http::tests::{case, send};
use std::{os::unix::fs::PermissionsExt as _, path::Path, sync::Arc};

const ACCOUNT: &str = "22222222-2222-4222-8222-222222222222";
const HOUR: i64 = 3_600_000;

struct Dir(std::path::PathBuf);
impl Dir {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!("provider-quota-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&path).unwrap();
        Self(path)
    }
    fn path(&self) -> &Path {
        &self.0
    }
}
impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}
fn now() -> i64 {
    jiff::Timestamp::now().as_millisecond()
}
fn source(dir: &Path, owner: &OwnerId) -> Arc<Source> {
    let file = |name: &str| serde_json::json!({"path":dir.join(name),"account_ref":ACCOUNT});
    let sources = serde_json::json!({"owner_id":owner,"writer_uid":rustix::process::getuid().as_raw(),
        "codex":file("codex.json"),"claude":file("claude.json")});
    Arc::new(Source::parse(&sources.to_string()).unwrap())
}
fn reading(owner: &OwnerId, provider: &str, windows: serde_json::Value) -> serde_json::Value {
    serde_json::json!({"format":"orkestr-provider-quota-v1","provider":provider,"owner_id":owner,
        "account_ref":ACCOUNT,"windows":windows})
}
fn window(used: Option<f64>, resets_at: Option<i64>, observed_at: i64) -> serde_json::Value {
    serde_json::json!({"used_percent":used,"resets_at":resets_at,"status":null,"observed_at":observed_at})
}
fn write(path: &Path, text: &str, mode: u32) {
    let _ = std::fs::remove_file(path);
    std::fs::write(path, text).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
}
fn owner() -> OwnerId {
    OwnerId(uuid::Uuid::new_v4())
}
async fn codex(source: &Arc<Source>) -> serde_json::Value {
    serde_json::to_value(source.snapshot().await).unwrap()["quota"]["codex"].clone()
}
fn none() -> serde_json::Value {
    serde_json::to_value(Provider::default()).unwrap()
}

/// The live files of 2026-12-24 and the answer the older runtime gave for them.
#[tokio::test]
async fn both_files_read_like_the_older_runtime_did() {
    let (dir, owner, now) = (Dir::new(), owner(), now());
    let reset = now / 1000 + 86_400;
    let codex = reading(
        &owner,
        "codex",
        serde_json::json!({"seven_day":window(Some(83.0), Some(reset), now)}),
    );
    write(&dir.path().join("codex.json"), &codex.to_string(), 0o640);
    let claude = reading(
        &owner,
        "claude",
        serde_json::json!({
        "five_hour":window(None, None, now - 9 * HOUR),"seven_day":window(Some(31.6), Some(reset), now)}),
    );
    write(&dir.path().join("claude.json"), &claude.to_string(), 0o640);
    let source = source(dir.path(), &owner);
    let value = serde_json::to_value(source.snapshot().await).unwrap();
    let expected = |weekly: f64| {
        serde_json::json!({"fiveHourRemainingPct":null,"weeklyRemainingPct":weekly,
        "fiveHourResetsAt":null,"weeklyResetsAt":files::iso(reset * 1000),"observedAt":files::iso(now),
        "fiveHourStatus":null,"weeklyStatus":null,"stale":false,"limited":false})
    };
    assert_eq!(value["quota"]["codex"], expected(17.0));
    assert_eq!(value["quota"]["claude"], expected(68.0));
    assert!(value["staleAfterMs"].is_null());
    let mcp = source.mcp_snapshot(&owner.to_string()).await.unwrap();
    assert_eq!(mcp["quota"]["codex"]["source"], "telemetry");
    assert_eq!(mcp["staleAfterMs"], 21_600_000);
    assert!(source.mcp_snapshot("someone-else").await.is_none());
    assert!(source
        .footer_quota(&super::OwnerId(uuid::Uuid::new_v4()))
        .await
        .is_none());
}

#[tokio::test]
async fn an_unusable_file_is_no_reading() {
    let (dir, owner, now) = (Dir::new(), owner(), now());
    let (path, source) = (dir.path().join("codex.json"), source(dir.path(), &owner));
    assert_eq!(codex(&source).await, none(), "missing");
    let windows = serde_json::json!({"seven_day":window(Some(10.0), None, now)});
    let good = reading(&owner, "codex", windows.clone());
    write(&path, &good.to_string(), 0o640);
    assert_eq!(codex(&source).await["weeklyRemainingPct"], 90.0);
    for (mode, why) in [
        (0o000, "unreadable"),
        (0o644, "world-readable"),
        (0o660, "group-writable"),
    ] {
        // Root reads a mode 000 file; the mode check does not refuse it.
        if mode != 0 || !rustix::process::getuid().is_root() {
            write(&path, &good.to_string(), mode);
            assert_eq!(codex(&source).await, none(), "{why}");
        }
    }
    let with = |key: &str, value: serde_json::Value| {
        let mut changed = good.clone();
        changed[key] = value;
        changed.to_string()
    };
    for bad in [
        String::new(),
        "{".into(),
        " ".repeat(9000) + &good.to_string(),
        with("format", "other".into()),
        with("provider", "claude".into()),
        with("owner_id", uuid::Uuid::new_v4().to_string().into()),
        with("account_ref", uuid::Uuid::new_v4().to_string().into()),
        with("extra", 1.into()),
        with(
            "windows",
            serde_json::json!({"seven_day":window(Some(101.0), None, now)}),
        ),
        with(
            "windows",
            serde_json::json!({"seven_day":window(Some(1.0), None, now + HOUR)}),
        ),
        with(
            "windows",
            serde_json::json!({"seven_day":window(Some(1.0), None, now),"opus":window(Some(1.0), None, now)}),
        ),
    ] {
        write(&path, &bad, 0o640);
        assert_eq!(codex(&source).await, none(), "{bad}");
    }
    std::fs::remove_file(&path).unwrap();
    write(&dir.path().join("elsewhere"), &good.to_string(), 0o640);
    std::os::unix::fs::symlink(dir.path().join("elsewhere"), &path).unwrap();
    assert_eq!(codex(&source).await, none(), "link");
}

#[tokio::test]
async fn old_reset_and_rejected_windows() {
    let (dir, owner, now) = (Dir::new(), owner(), now());
    let (path, source) = (dir.path().join("codex.json"), source(dir.path(), &owner));
    let read = async |windows: serde_json::Value| {
        write(&path, &reading(&owner, "codex", windows).to_string(), 0o640);
        codex(&source).await
    };
    let later = now / 1000 + 3600;
    // The older observation decides.
    let value = read(
        serde_json::json!({"five_hour":window(Some(1.0), Some(later), now),
        "seven_day":window(Some(2.0), Some(later), now - 7 * HOUR)}),
    )
    .await;
    assert_eq!(value["stale"], true);
    assert_eq!(value["weeklyRemainingPct"], 98.0);
    // A window that has reset says nothing any more; the other one stays.
    let value = read(
        serde_json::json!({"five_hour":window(Some(1.0), Some(now / 1000 - 5), now - 7 * HOUR),
        "seven_day":window(Some(2.0), Some(later), now)}),
    )
    .await;
    assert!(value["fiveHourRemainingPct"].is_null() && value["fiveHourResetsAt"].is_null());
    assert_eq!(
        (&value["stale"], &value["weeklyRemainingPct"]),
        (&false.into(), &98.0.into())
    );
    let value =
        read(serde_json::json!({"seven_day":window(Some(2.0), Some(now / 1000 - 5), now)})).await;
    assert_eq!(value, none());
    let mut rejected = window(None, Some(later), now);
    rejected["status"] = "rejected".into();
    let value = read(serde_json::json!({"five_hour":rejected})).await;
    assert_eq!(
        (&value["limited"], &value["fiveHourStatus"]),
        (&true.into(), &"rejected".into())
    );
}

#[tokio::test]
async fn a_second_goal_session_needs_a_fifth_and_the_weeks_share_of_the_allowance() {
    let (dir, owner, now) = (Dir::new(), owner(), now());
    let (path, source) = (dir.path().join("codex.json"), source(dir.path(), &owner));
    let day = 86_400;
    // (used, days until the reset, age of the reading) and whether there is room.
    for (used, days, age, room) in [
        (10.0, 6, 0, true),
        (30.0, 6, 0, false),
        (79.0, 1, 0, true),
        (81.0, 1, 0, false),
        (10.0, 6, 7 * HOUR, false),
    ] {
        let week = window(Some(used), Some(now / 1000 + days * day), now - age);
        let text = reading(&owner, "codex", serde_json::json!({"seven_day":week})).to_string();
        write(&path, &text, 0o640);
        let found = source.goal_sessions(now).await;
        assert_eq!(found.codex, room, "{used} {days} {age}");
        // No file is no reading.
        assert!(!found.claude);
    }
}

#[test]
fn sources_are_closed_absolute_and_owner_bound() {
    let good = serde_json::json!({"owner_id":owner(),"writer_uid":1,"codex":{"path":"/q/codex.json","account_ref":ACCOUNT}});
    assert!(Source::parse(&good.to_string()).is_ok());
    for (key, value) in [
        ("owner_id", serde_json::json!(uuid::Uuid::nil())),
        ("writer_uid", serde_json::json!(-1)),
        (
            "codex",
            serde_json::json!({"path":"codex.json","account_ref":ACCOUNT}),
        ),
        (
            "codex",
            serde_json::json!({"path":"/q/codex.json","account_ref":"x"}),
        ),
        ("v1_url", serde_json::json!("http://127.0.0.1:9")),
    ] {
        let mut bad = good.clone();
        bad[key] = value;
        assert!(Source::parse(&bad.to_string()).is_err(), "{bad}");
    }
}

#[tokio::test]
async fn only_the_owners_browser_session_reads_it() {
    let mut c = case().await;
    let cookie = format!("Cookie: orkestr_v2_session={}", c.cookie);
    let route = "/api/v2/provider-quotas";
    assert_eq!(send(&c.state, "GET", route, &[], "").await.0, 401);
    assert_eq!(send(&c.state, "GET", route, &[&c.auth()], "").await.0, 401);
    assert_eq!(send(&c.state, "GET", route, &[&cookie], "").await.0, 503);
    let dir = Dir::new();
    c.state.provider_quota = Some(source(dir.path(), &owner()));
    assert_eq!(send(&c.state, "GET", route, &[&cookie], "").await.0, 503);
    let owner = c
        .state
        .store
        .credentials("synthetic-owner")
        .await
        .unwrap()
        .unwrap()
        .0;
    c.state.provider_quota = Some(source(dir.path(), &owner));
    let (status, value) = send(&c.state, "GET", route, &[&cookie], "").await;
    assert_eq!((status, &value["quota"]["codex"]), (200, &none()));
    assert!(!value.to_string().contains(ACCOUNT));
    let foreign = format!("{route}?ownerUserId=foreign");
    assert_eq!(send(&c.state, "GET", &foreign, &[&cookie], "").await.0, 400);
    c.state
        .store
        .revoke_session(&format!("browser:{}", c.cookie))
        .await
        .unwrap();
    assert_eq!(send(&c.state, "GET", route, &[&cookie], "").await.0, 401);
    c.finish().await;
}
