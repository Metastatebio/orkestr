use super::tests_settings::Case;
use super::*;
use orkestr_v2_contracts::*;

fn bind(thread: &str, slugs: &[&str]) -> DesktopBindingRequest {
    DesktopBindingRequest {
        expected_revision: 0,
        v1_thread_id: thread.into(),
        desktop_slugs: slugs.iter().map(|s| s.to_string()).collect(),
    }
}
const TOKEN_A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const TOKEN_B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const LONG_AGO: i64 = 0;
fn far_future() -> i64 {
    i64::MAX / 2
}

/// The brokered history of the desk sets the floor: Core's first version moves past it, so a
/// token from before the switch can never match a Core lease.
#[tokio::test]
async fn core_leases_fence_past_every_recorded_version_and_take_over_only_idle_desks() {
    let case = Case::new().await;
    let (t, o, c) = (&case.token, &case.owner, &case.conversation);
    let other = case.conversation("probe-other").await;
    let owner = DesktopCaller::Owner {
        credential: t,
        owner: o,
    };
    case.store
        .bind_desktops(t, o, c, &bind("thread-a", &["probe"]))
        .await
        .unwrap();
    case.store
        .bind_desktops(t, o, &other, &bind("thread-b", &["probe"]))
        .await
        .unwrap();
    // A brokered lease from before the switch, released.
    let prepared = case
        .store
        .prepare_desktop_acquire(owner, c, "probe")
        .await
        .unwrap();
    let brokered = V1LeaseGrant {
        lease_id: "probe:owner:thread-a:41".into(),
        fencing_token: "fence-brokered-0041".into(),
        fencing_version: 41,
        expires_at: None,
    };
    case.store
        .record_desktop_acquired(owner, c, &prepared, "probe", &brokered, 600_000)
        .await
        .unwrap();
    let fence = case
        .store
        .desktop_fence(owner, c, "probe", "fence-brokered-0041")
        .await
        .unwrap();
    case.store
        .end_desktop_lease(owner, c, &fence, DesktopLeaseState::Released, "released")
        .await
        .unwrap();

    let prepared = case
        .store
        .prepare_desktop_acquire(owner, c, "probe")
        .await
        .unwrap();
    // Only Core-minted ids are accepted here.
    assert_eq!(
        case.store
            .record_core_desktop_acquired(owner, c, &prepared, "probe", ("v1:1", TOKEN_A), 600_000)
            .await
            .unwrap_err(),
        ResourceError::Invalid
    );
    let a = case
        .store
        .record_core_desktop_acquired(
            owner,
            c,
            &prepared,
            "probe",
            ("core:r1:a", TOKEN_A),
            600_000,
        )
        .await
        .unwrap();
    assert_eq!(a.lease.fencing_version, 42);
    assert!(a
        .lease
        .expires_at
        .as_deref()
        .is_some_and(|e| e.ends_with('Z')));
    // Held and fresh: neither an idle sweep nor another chat takes it.
    assert!(!case
        .store
        .release_idle_core_desktop_lease(owner, &other, "probe", LONG_AGO)
        .await
        .unwrap());
    assert_eq!(
        case.store
            .prepare_desktop_acquire(owner, &other, "probe")
            .await
            .unwrap_err(),
        ResourceError::Conflict("desktop_leased")
    );
    // Idle: the lease ends and the silent chat's task keeps the desk only for the usual grace
    // after a step; past it, the next holder gets a higher fence.
    assert!(case
        .store
        .release_idle_core_desktop_lease(owner, &other, "probe", far_future())
        .await
        .unwrap());
    let prepared = case
        .store
        .prepare_desktop_acquire(owner, &other, "probe")
        .await
        .unwrap();
    assert_eq!(
        case.store
            .record_core_desktop_acquired(
                owner,
                &other,
                &prepared,
                "probe",
                ("core:r1:b", TOKEN_B),
                600_000
            )
            .await
            .unwrap_err(),
        ResourceError::Conflict("desk_busy")
    );
    sqlx::query("UPDATE desktop_reservations SET since_ms=1,until_ms=2,reserved_until_ms=NULL")
        .execute(&case.store.pool)
        .await
        .unwrap();
    let prepared = case
        .store
        .prepare_desktop_acquire(owner, &other, "probe")
        .await
        .unwrap();
    let b = case
        .store
        .record_core_desktop_acquired(
            owner,
            &other,
            &prepared,
            "probe",
            ("core:r1:b", TOKEN_B),
            600_000,
        )
        .await
        .unwrap();
    assert_eq!(b.lease.fencing_version, 43);
    // The old holder's token names no active row any more.
    assert_eq!(
        case.store
            .desktop_fence(owner, c, "probe", TOKEN_A)
            .await
            .unwrap_err(),
        ResourceError::NotFound
    );
    assert_eq!(
        case.store
            .core_desktop_lease_live(owner, c, "probe", TOKEN_A, LONG_AGO)
            .await
            .unwrap_err(),
        ResourceError::Conflict("desktop_lease_not_live")
    );
    assert_eq!(
        case.count(
            "SELECT count(*) FROM desktop_leases WHERE v1_lease_id='core:r1:a' AND state='lost' AND end_reason='idle_released'"
        )
        .await,
        1
    );
    // A brokered lease is never released as idle by Core.
    sqlx::query("UPDATE desktop_leases SET v1_lease_id='probe:owner:thread-b:43' WHERE v1_lease_id='core:r1:b'")
        .execute(&case.store.pool)
        .await
        .unwrap();
    assert!(!case
        .store
        .release_idle_core_desktop_lease(owner, c, "probe", far_future())
        .await
        .unwrap());
    case.finish().await;
}

#[tokio::test]
async fn core_heartbeat_extends_and_ends_expired_or_idle_leases() {
    let case = Case::new().await;
    let (t, o, c) = (&case.token, &case.owner, &case.conversation);
    let owner = DesktopCaller::Owner {
        credential: t,
        owner: o,
    };
    case.store
        .bind_desktops(t, o, c, &bind("thread-a", &["probe"]))
        .await
        .unwrap();
    let acquire = |id: &'static str, token: &'static str| {
        let store = case.store.clone();
        let (t, o, c) = (t.clone(), o.clone(), c.clone());
        async move {
            let owner = DesktopCaller::Owner {
                credential: &t,
                owner: &o,
            };
            let prepared = store
                .prepare_desktop_acquire(owner, &c, "probe")
                .await
                .unwrap();
            store
                .record_core_desktop_acquired(owner, &c, &prepared, "probe", (id, token), 60_000)
                .await
                .unwrap()
        }
    };
    let a = acquire("core:r1:a", TOKEN_A).await;
    let fence = case
        .store
        .desktop_fence(owner, c, "probe", TOKEN_A)
        .await
        .unwrap();
    let extended = case
        .store
        .core_desktop_heartbeat(owner, c, &fence, LONG_AGO, Some(3_600_000))
        .await
        .unwrap();
    assert_eq!(extended.state, DesktopLeaseState::Active);
    assert_ne!(extended.expires_at, a.lease.expires_at);
    case.store
        .core_desktop_lease_live(owner, c, "probe", TOKEN_A, LONG_AGO)
        .await
        .unwrap();
    // Idle: the holder's own heartbeat ends it.
    assert_eq!(
        case.store
            .core_desktop_heartbeat(owner, c, &fence, far_future(), None)
            .await
            .unwrap_err(),
        ResourceError::Conflict("desktop_lease_lost")
    );
    // Expired: the same.
    acquire("core:r1:b", TOKEN_B).await;
    let fence = case
        .store
        .desktop_fence(owner, c, "probe", TOKEN_B)
        .await
        .unwrap();
    sqlx::query("UPDATE desktop_leases SET expires_at_ms=1 WHERE state='active'")
        .execute(&case.store.pool)
        .await
        .unwrap();
    assert_eq!(
        case.store
            .core_desktop_lease_live(owner, c, "probe", TOKEN_B, LONG_AGO)
            .await
            .unwrap_err(),
        ResourceError::Conflict("desktop_lease_not_live")
    );
    assert_eq!(
        case.store
            .core_desktop_heartbeat(owner, c, &fence, LONG_AGO, None)
            .await
            .unwrap_err(),
        ResourceError::Conflict("desktop_lease_lost")
    );
    assert_eq!(
        case.count(
            "SELECT count(*) FROM desktop_leases WHERE state='lost' AND end_reason IN ('idle_released','expired')"
        )
        .await,
        2
    );
    case.finish().await;
}
