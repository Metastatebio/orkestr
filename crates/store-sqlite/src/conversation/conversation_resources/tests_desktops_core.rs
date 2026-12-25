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
fn lease(id: &str, token: &str) -> NewLease {
    NewLease {
        lease_id: id.into(),
        fencing_token: token.into(),
    }
}
fn far_future() -> i64 {
    i64::MAX / 2
}

/// A new lease fences past every version recorded for the desk, whoever issued it.
#[tokio::test]
async fn leases_fence_past_every_recorded_version_and_take_over_only_idle_desks() {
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
    // An ended lease from an older release, with that release's id and version.
    let prepared = case
        .store
        .prepare_desktop_acquire(owner, c, "probe")
        .await
        .unwrap();
    case.store
        .record_desktop_acquired(
            owner,
            c,
            &prepared,
            "probe",
            &lease("probe:owner:thread-a:41", TOKEN_B),
            600_000,
        )
        .await
        .unwrap();
    sqlx::query("UPDATE desktop_leases SET fencing_version=41")
        .execute(&case.store.pool)
        .await
        .unwrap();
    let fence = case
        .store
        .desktop_fence(owner, c, "probe", TOKEN_B)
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
    let a = case
        .store
        .record_desktop_acquired(
            owner,
            c,
            &prepared,
            "probe",
            &lease("core:r1:a", TOKEN_A),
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
        .release_idle_desktop_lease(owner, &other, "probe", LONG_AGO)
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
        .release_idle_desktop_lease(owner, &other, "probe", far_future())
        .await
        .unwrap());
    let prepared = case
        .store
        .prepare_desktop_acquire(owner, &other, "probe")
        .await
        .unwrap();
    assert_eq!(
        case.store
            .record_desktop_acquired(
                owner,
                &other,
                &prepared,
                "probe",
                &lease("core:r1:b", TOKEN_B),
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
        .record_desktop_acquired(
            owner,
            &other,
            &prepared,
            "probe",
            &lease("core:r1:b", TOKEN_B),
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
            .desktop_lease_live(owner, c, "probe", TOKEN_A, LONG_AGO)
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
    // The owner's list names the holder of a live lease and leaves out an idle one.
    let held = case
        .store
        .owner_desktop_leases(t, o, LONG_AGO)
        .await
        .unwrap();
    assert_eq!(
        held.iter()
            .map(|l| (l.desktop_slug.as_str(), l.chat.as_str(), &l.expires_at))
            .collect::<Vec<_>>(),
        [("probe", "probe-other", &b.lease.expires_at)]
    );
    let idle = case.store.owner_desktop_leases(t, o, far_future()).await;
    assert_eq!(idle.unwrap(), []);
    assert_eq!(
        case.store
            .owner_desktop_leases("wrong", o, 0)
            .await
            .unwrap_err(),
        ResourceError::Unauthorized
    );
    // An idle lease of an older release ends like any other.
    sqlx::query("UPDATE desktop_leases SET v1_lease_id='probe:owner:thread-b:43' WHERE v1_lease_id='core:r1:b'")
        .execute(&case.store.pool)
        .await
        .unwrap();
    assert!(case
        .store
        .release_idle_desktop_lease(owner, c, "probe", far_future())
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
                .record_desktop_acquired(owner, &c, &prepared, "probe", &lease(id, token), 60_000)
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
        .desktop_heartbeat(owner, c, &fence, LONG_AGO, Some(3_600_000))
        .await
        .unwrap();
    assert_eq!(extended.state, DesktopLeaseState::Active);
    assert_ne!(extended.expires_at, a.lease.expires_at);
    case.store
        .desktop_lease_live(owner, c, "probe", TOKEN_A, LONG_AGO)
        .await
        .unwrap();
    // Idle: the holder's own heartbeat ends it.
    assert_eq!(
        case.store
            .desktop_heartbeat(owner, c, &fence, far_future(), None)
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
            .desktop_lease_live(owner, c, "probe", TOKEN_B, LONG_AGO)
            .await
            .unwrap_err(),
        ResourceError::Conflict("desktop_lease_not_live")
    );
    assert_eq!(
        case.store
            .desktop_heartbeat(owner, c, &fence, LONG_AGO, None)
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

#[tokio::test]
async fn a_token_alone_finds_only_its_own_live_lease() {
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
    let prepared = case
        .store
        .prepare_desktop_acquire(owner, c, "probe")
        .await
        .unwrap();
    case.store
        .record_desktop_acquired(
            owner,
            c,
            &prepared,
            "probe",
            &lease("core:a", TOKEN_A),
            60_000,
        )
        .await
        .unwrap();
    // The token alone finds the live lease; a wrong token, an ended or another desk's does not.
    let found = case
        .store
        .desktop_lease_by_token("probe", TOKEN_A, LONG_AGO)
        .await
        .unwrap();
    assert_eq!(found.fencing_version, 1);
    for (slug, token) in [("probe", TOKEN_B), ("other", TOKEN_A)] {
        assert_eq!(
            case.store
                .desktop_lease_by_token(slug, token, LONG_AGO)
                .await
                .unwrap_err(),
            ResourceError::Conflict("desktop_lease_not_live")
        );
    }
    let fence = case
        .store
        .desktop_fence(owner, c, "probe", TOKEN_A)
        .await
        .unwrap();
    case.store
        .end_desktop_lease(owner, c, &fence, DesktopLeaseState::Released, "released")
        .await
        .unwrap();
    assert!(case
        .store
        .desktop_lease_by_token("probe", TOKEN_A, LONG_AGO)
        .await
        .is_err());
    case.finish().await;
}

/// A chat whose binding does not reach the desk cannot end another chat's idle lease.
#[tokio::test]
async fn idle_release_needs_a_binding_that_reaches_the_desk() {
    let case = Case::new().await;
    let (t, o, c) = (&case.token, &case.owner, &case.conversation);
    let unbound = case.conversation("probe-unbound").await;
    let elsewhere = case.conversation("probe-elsewhere").await;
    let owner = DesktopCaller::Owner {
        credential: t,
        owner: o,
    };
    case.store
        .bind_desktops(t, o, c, &bind("thread-a", &["probe"]))
        .await
        .unwrap();
    case.store
        .bind_desktops(t, o, &elsewhere, &bind("thread-e", &["other"]))
        .await
        .unwrap();
    let prepared = case
        .store
        .prepare_desktop_acquire(owner, c, "probe")
        .await
        .unwrap();
    case.store
        .record_desktop_acquired(
            owner,
            c,
            &prepared,
            "probe",
            &lease("core:r1:a", TOKEN_A),
            600_000,
        )
        .await
        .unwrap();
    assert_eq!(
        case.store
            .release_idle_desktop_lease(owner, &unbound, "probe", far_future())
            .await
            .unwrap_err(),
        ResourceError::Conflict("desktop_binding_required")
    );
    assert_eq!(
        case.store
            .release_idle_desktop_lease(owner, &elsewhere, "probe", far_future())
            .await
            .unwrap_err(),
        ResourceError::Conflict("desktop_not_granted")
    );
    assert_eq!(
        case.count("SELECT count(*) FROM desktop_leases WHERE state='active'")
            .await,
        1
    );
    case.finish().await;
}
