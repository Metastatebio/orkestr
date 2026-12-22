use super::*;
use orkestr_v2_store_sqlite::capability_registry::{
    dispatch::{
        broker_digest, AbandonEvidence, DispatchAbandon, DispatchAuthorization, DispatchBroker,
        DispatchScope, DispatchSettle, DispatchStart, WatcherBinding, ABANDON_PATH, BROKER_HEADER,
        SETTLE_PATH, SETTLE_TOKEN_HEADER, START_PATH,
    },
    read::TOKEN_HEADER,
};

mod core_calls;
mod stop;

const PURPOSE: &str = "capability-dispatch-v1";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Policy {
    deployment: uuid::Uuid,
    brokers: Vec<Credential>,
    #[serde(default)]
    watchers: Vec<WatcherBinding>,
    #[serde(default)]
    abandon_public_key: Option<EvidenceDigest>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Credential {
    id: uuid::Uuid,
    owner: orkestr_v2_contracts::OwnerId,
    purpose: String,
    digest: EvidenceDigest,
    revoked: bool,
}

impl Policy {
    pub(super) fn from_json(raw: &str) -> Result<Self, ResourceError> {
        let policy: Self = serde_json::from_str(raw).map_err(|_| ResourceError::Unauthorized)?;
        let mut digests = std::collections::HashSet::new();
        if policy.deployment.is_nil()
            || policy.brokers.len() > 256
            || policy.watchers.len() > 256
            || policy
                .brokers
                .iter()
                .any(|entry| entry.id.is_nil() || !digests.insert(entry.digest.as_str()))
        {
            return Err(ResourceError::Unauthorized);
        }
        Ok(policy)
    }

    fn authenticate(
        &self,
        bearer: &str,
        owner: &orkestr_v2_contracts::OwnerId,
    ) -> Result<DispatchBroker, Error> {
        let digest = broker_digest(bearer);
        let entry = self
            .brokers
            .iter()
            .find(|entry| {
                entry.digest.as_str() == digest
                    && &entry.owner == owner
                    && entry.purpose == PURPOSE
                    && !entry.revoked
            })
            .ok_or_else(unauthorized)?;
        Ok(DispatchBroker {
            deployment: self.deployment,
            id: entry.id,
            owner: entry.owner.clone(),
        })
    }
}

fn root_only(headers: &HeaderMap, peer: DiscoveryPeer) -> Result<(), Error> {
    if !matches!(peer, Some(Extension(ConnectInfo(BrokerPeer(true)))))
        || [
            "cookie",
            "authorization",
            "origin",
            TOKEN_HEADER,
            "x-orkestr-csrf",
        ]
        .iter()
        .any(|header| headers.contains_key(*header))
    {
        return Err(unauthorized());
    }
    Ok(())
}

fn auth(headers: &HeaderMap, peer: DiscoveryPeer) -> Result<(&str, String), Error> {
    root_only(headers, peer)?;
    if headers.contains_key(SETTLE_TOKEN_HEADER) {
        return Err(unauthorized());
    }
    let grant = crate::agent_timers_http::grant(headers)?;
    let mut values = headers.get_all(BROKER_HEADER).iter();
    let bearer = values
        .next()
        .and_then(|v| v.to_str().ok())
        .filter(|v| hex64(v));
    if values.next().is_some() || !hex64(&grant) {
        return Err(unauthorized());
    }
    Ok((bearer.ok_or_else(unauthorized)?, grant))
}

fn hex64(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|c| matches!(c, b'0'..=b'9' | b'a'..=b'f'))
}

#[derive(Clone, Copy)]
struct Version(u32);

pub(super) fn router(recovery: bool, version: Option<u32>) -> Router<AppState> {
    routes(recovery, version, RecordSource::Host)
}

#[derive(Clone, Default)]
enum RecordSource {
    #[default]
    Host,
    #[cfg(test)]
    Fixture {
        records: std::sync::Arc<records::Records>,
        cgroups: std::path::PathBuf,
    },
}

impl RecordSource {
    fn open(&self) -> Result<std::sync::Arc<records::Records>, Error> {
        match self {
            Self::Host => Ok(std::sync::Arc::new(
                records::host_records().map_err(failure)?,
            )),
            #[cfg(test)]
            Self::Fixture { records, .. } => Ok(records.clone()),
        }
    }

    async fn unit_stopped(&self, unit: &str) -> bool {
        match self {
            Self::Host => stop::verified(unit).await,
            #[cfg(test)]
            Self::Fixture { cgroups, .. } => stop::empty_group(cgroups, unit),
        }
    }
}

fn routes(recovery: bool, version: Option<u32>, records: RecordSource) -> Router<AppState> {
    if !recovery {
        return Router::new();
    }
    let recovery_routes = Router::new()
        .route(SETTLE_PATH, post(settle))
        .route(ABANDON_PATH, post(abandon));
    let routes = match version {
        Some(version) => recovery_routes.merge(
            Router::new()
                .route(START_PATH, get(ready).post(start))
                .merge(core_calls::router())
                .layer(Extension(Version(version))),
        ),
        None => recovery_routes,
    };
    routes
        .layer(Extension(records))
        .layer(DefaultBodyLimit::max(REGISTRY_BODY_MAX))
}

async fn ready(
    State(state): State<AppState>,
    Extension(version): Extension<Version>,
    Extension(records): Extension<RecordSource>,
    headers: HeaderMap,
    peer: DiscoveryPeer,
    Query(scope): Query<DispatchScope>,
) -> Result<Response, Error> {
    let (bearer, grant) = auth(&headers, peer)?;
    let records = records.open()?;
    let (policy, _guard) = records.dispatch_policy().map_err(failure)?;
    let broker = policy.authenticate(bearer, &scope.owner)?;
    state
        .store
        .dispatch_ready(&broker, &grant, &scope)
        .await
        .map_err(failure)?;
    Ok(reply(serde_json::json!({"dispatch_version":version.0})))
}

#[derive(Deserialize)]
#[serde(untagged)]
enum StartInput {
    Watcher(WatcherRequest),
    Dispatch(Box<DispatchStart>),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WatcherRequest {
    watch: WatcherBinding,
}

async fn start(
    State(state): State<AppState>,
    Extension(version): Extension<Version>,
    Extension(records): Extension<RecordSource>,
    headers: HeaderMap,
    peer: DiscoveryPeer,
    input: Result<Json<StartInput>, JsonRejection>,
) -> Result<Response, Error> {
    let (bearer, grant) = auth(&headers, peer)?;
    let input = body(input)?;
    let records = records.open()?;
    let (policy, _guard) = records.dispatch_policy().map_err(failure)?;
    let call = match input {
        StartInput::Watcher(WatcherRequest { watch }) => {
            let broker = policy.authenticate(bearer, &watch.owner)?;
            if !policy.watchers.contains(&watch) {
                return Err(unauthorized());
            }
            let claim = state
                .store
                .claim_dispatch_watcher(&broker, &grant, &watch)
                .await
                .map_err(failure)?;
            return Ok(reply(
                serde_json::json!({"dispatch_version":version.0,"claim":claim}),
            ));
        }
        StartInput::Dispatch(call) => call,
    };
    let broker = policy.authenticate(bearer, &call.scope.owner)?;
    if call.scope.watcher.is_some()
        && !policy.watchers.iter().any(|binding| {
            binding.owner == call.scope.owner
                && binding.conversation == call.scope.conversation
                && binding.id == call.id
                && binding.version == call.version
                && Some(binding.target) == call.watcher_target
                && binding.operation == call.operation
        })
    {
        return Err(unauthorized());
    }
    records.verify_dispatch_package(&call).map_err(failure)?;
    let authorization = state
        .store
        .start_capability_dispatch(&broker, bearer, &grant, &call, current_boot_id()?)
        .await
        .map_err(failure)?;
    let value = match authorization {
        DispatchAuthorization::Start {
            credentials,
            core_read,
            settle_token,
            operator_alerts,
        } => serde_json::json!({
            "dispatch_version": version.0, "state": "start", "id": call.invocation,
            "deadline_at_ms": call.deadline_at_ms, "operation": call.operation,
            "package": call.package, "credentials": credentials, "settle_token": settle_token,
            "core_read": core_read.as_ref().map(|token| token.expose_to_trusted_gateway()),
            "operator_alerts": operator_alerts,
        }),
        DispatchAuthorization::Recorded(receipt) => serde_json::json!({
            "dispatch_version": version.0, "state": "recorded", "receipt": receipt,
        }),
        DispatchAuthorization::Unrecorded => serde_json::json!({
            "dispatch_version": version.0, "state": "unrecorded",
        }),
    };
    Ok(reply(value))
}

async fn settle(
    State(state): State<AppState>,
    headers: HeaderMap,
    peer: DiscoveryPeer,
    input: Result<Json<DispatchSettle>, JsonRejection>,
) -> Result<Response, Error> {
    settlement_peer(&headers, peer)?;
    let mut values = headers.get_all(SETTLE_TOKEN_HEADER).iter();
    let token = values
        .next()
        .and_then(|value| value.to_str().ok())
        .filter(|value| hex64(value))
        .ok_or_else(unauthorized)?;
    if values.next().is_some() {
        return Err(unauthorized());
    }
    let receipt = state
        .store
        .settle_capability_dispatch(token, &body(input)?)
        .await
        .map_err(failure)?;
    Ok(reply(receipt))
}

fn settlement_peer(headers: &HeaderMap, peer: DiscoveryPeer) -> Result<(), Error> {
    root_only(headers, peer)?;
    if headers.contains_key(BROKER_HEADER) || headers.contains_key(AGENT_TIMER_GRANT_HEADER) {
        return Err(unauthorized());
    }
    Ok(())
}

#[derive(Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
struct SignedAbandon {
    payload: String,
    signature: String,
}

fn decode_hex<const N: usize>(value: &str) -> Option<[u8; N]> {
    if value.len() != 2 * N || !value.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    let mut bytes = [0; N];
    for (index, byte) in bytes.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&value[2 * index..2 * index + 2], 16).ok()?;
    }
    Some(bytes)
}

fn current_boot_id() -> Result<uuid::Uuid, Error> {
    std::fs::read_to_string("/proc/sys/kernel/random/boot_id")
        .ok()
        .and_then(|value| uuid::Uuid::parse_str(value.trim()).ok())
        .filter(|id| !id.is_nil())
        .ok_or_else(|| failure(ResourceError::Unavailable))
}

async fn abandon(
    State(state): State<AppState>,
    Extension(records): Extension<RecordSource>,
    headers: HeaderMap,
    peer: DiscoveryPeer,
    input: Result<Json<SignedAbandon>, JsonRejection>,
) -> Result<Response, Error> {
    settlement_peer(&headers, peer)?;
    if headers.contains_key(SETTLE_TOKEN_HEADER) {
        return Err(unauthorized());
    }
    let signed = body(input)?;
    let policy_records = records.open()?;
    let (policy, _guard) = policy_records.dispatch_policy().map_err(failure)?;
    let key = policy
        .abandon_public_key
        .and_then(|key| decode_hex::<32>(key.as_str()))
        .ok_or_else(unauthorized)?;
    let signature = decode_hex::<64>(&signed.signature).ok_or_else(unauthorized)?;
    ring::signature::UnparsedPublicKey::new(&ring::signature::ED25519, key)
        .verify(
            format!("orkestr-capability-dispatch-abandon-v1\n{}", signed.payload).as_bytes(),
            &signature,
        )
        .map_err(|_| unauthorized())?;
    let request: DispatchAbandon =
        serde_json::from_str(&signed.payload).map_err(|_| failure(ResourceError::Invalid))?;
    let boot = current_boot_id()?;
    if let AbandonEvidence::Stopped { stop } = &request.evidence {
        let unit = format!("orkestr-cap-{}.service", request.invocation);
        if stop.unit != unit || stop.boot_id != boot || !stop.admission_closed || !stop.cgroup_empty
        {
            return Err(failure(ResourceError::Invalid));
        }
        if !records.unit_stopped(&unit).await {
            return Err(failure(ResourceError::Conflict(
                "capability_dispatch_stop_unverified",
            )));
        }
    }
    let receipt = state
        .store
        .abandon_capability_dispatch(&request, boot, &serde_json::json!({"abandon": signed}))
        .await
        .map_err(failure)?;
    Ok(reply(receipt))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::conversation_resources_http::tests::case;
    use axum::{
        body::{to_bytes, Body},
        http::{Request, StatusCode},
    };
    use orkestr_v2_application::runtime::*;
    use orkestr_v2_store_sqlite::ExecutionConsumption;
    use serde_json::{json, Value};
    use sqlx::{Connection, SqliteConnection};
    use std::{
        fs,
        sync::Arc,
        time::{Duration, SystemTime, UNIX_EPOCH},
    };
    use tower::ServiceExt;
    use uuid::Uuid;

    async fn request(
        app: &Router,
        path: &str,
        root: bool,
        headers: &[(&str, &str)],
        value: &Value,
    ) -> (StatusCode, Value) {
        let mut builder = Request::post(path)
            .header("content-type", "application/json")
            .extension(ConnectInfo(BrokerPeer(root)));
        for &(name, value) in headers {
            builder = builder.header(name, value);
        }
        let response = app
            .clone()
            .oneshot(builder.body(Body::from(value.to_string())).unwrap())
            .await
            .unwrap();
        let status = response.status();
        let data = to_bytes(response.into_body(), REGISTRY_BODY_MAX)
            .await
            .unwrap();
        (status, serde_json::from_slice(&data).unwrap_or(Value::Null))
    }

    #[tokio::test]
    async fn private_http_dispatch_rejects_mixed_stale_or_revoked_authority() {
        let mut lab = case().await;
        lab.state.store = lab.state.store.with_capability_lock_operations(true);
        let store = &lab.state.store;
        let (owner, _) = store.credentials("synthetic-owner").await.unwrap().unwrap();
        let chat = &lab.conversation;
        let grant = store
            .issue_agent_timer_grant(&lab.bearer, &owner, chat)
            .await
            .unwrap()
            .grant;
        let handle = store
            .authorize_supervisor(
                &lab.bearer,
                ProductionSupervisorConfig {
                    provider: ProviderKind::Codex,
                    namespace: "dispatch-http".into(),
                    supervisor_key: "dispatch-test".into(),
                    takeover: ProductionTakeover::First,
                },
            )
            .await
            .unwrap();
        let deep = handle
            .ensure_role_bindings(&owner, chat)
            .await
            .unwrap()
            .deep;
        let deep = handle
            .confirm_native_session(NativeSessionConfirmation {
                session_id: deep.session_id,
                expected_generation: deep.generation,
                native_session_id: "synthetic-dispatch-native".into(),
                protocol_version: "codex-rpc-1".into(),
                source_event_key: "synthetic-run".into(),
            })
            .await
            .unwrap();
        use orkestr_v2_application::IntakeStore;
        store
            .admit(
                &owner,
                chat,
                &MessageInput {
                    client_message_id: "dispatch-http-input".into(),
                    text: "Synthetic dispatch".into(),
                },
            )
            .await
            .unwrap();
        let claim = handle
            .claim_next(&owner, chat, &deep.session_id, Duration::from_secs(60))
            .await
            .unwrap()
            .unwrap();
        let run = handle
            .admit_run(
                &claim,
                &deep.session_id,
                deep.generation,
                "dispatch-http-run",
            )
            .await
            .unwrap();
        let DispatchClaimResult::Reserved(reservation) = handle
            .claim_provider_dispatch(&run, "dispatch-http-reserve")
            .await
            .unwrap()
        else {
            panic!("reserve run")
        };
        assert!(matches!(
            handle.consume_execution(&reservation).await.unwrap(),
            ExecutionConsumption::Dispatch(_)
        ));

        // Seed the accepted install in this test's disposable store.
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis() as i64;
        let package = json!({"version":"1.0.0","manifest_sha256":"a".repeat(64),"source_commit":"b".repeat(40),
                      "package_sha256":"c".repeat(64),"release_lock_sha256":"d".repeat(64)});
        let manifest = json!({
            "schema_version":1,"id":"example.dispatch","version":"1.0.0","kind":"host_tool",
            "owner":{"thread":"thread:example-owner"},"grants":{"default":"deny","chats":[format!("chat:{chat}")]},
            "permissions":["core:read:conversation"],"alert_route":{"default":"info","to":"owner_thread","escalate":"owner_digest"},
            "health":{"probe":"bin/probe","interval":"10s","stale_after":"1m"},
            "operations":[{"name":"lookup","permissions":["core:read:conversation"],"input_schema":"lookup.json"}],
        });
        let mut conn = SqliteConnection::connect(&format!(
            "sqlite://{}",
            lab.root.join("core.sqlite3").display()
        ))
        .await
        .unwrap();
        let seq: i64 = sqlx::query_scalar(
            "INSERT INTO capability_versions(owner_id,capability_id,version,manifest,manifest_sha256,required_tier,
              lifecycle,package,current_install,health_observed_at_ms,health_valid_until_ms,health_ok)
              VALUES(?,'example.dispatch','1.0.0',?,?,1,'active',?,1,?,?,1) RETURNING seq")
            .bind(owner.to_string()).bind(manifest.to_string()).bind("a".repeat(64)).bind(package.to_string())
            .bind(now).bind(now+60_000).fetch_one(&mut conn).await.unwrap();
        sqlx::query("INSERT INTO capability_chat_grants VALUES(?,?,1)")
            .bind(seq)
            .bind(chat.to_string())
            .execute(&mut conn)
            .await
            .unwrap();
        let broker = "ef".repeat(32);
        let wrong = "53".repeat(32);
        let deployment = Uuid::new_v4();
        use ring::signature::{Ed25519KeyPair, KeyPair};
        let signer = Ed25519KeyPair::from_seed_unchecked(&[7; 32]).unwrap();
        let hex = |bytes: &[u8]| {
            bytes
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect::<String>()
        };
        let mut policy = json!({"deployment":deployment,
            "abandon_public_key":hex(signer.public_key().as_ref()),"brokers":[
            {"id":Uuid::new_v4(),"owner":owner,"purpose":PURPOSE,"digest":broker_digest(&broker),"revoked":false},
            {"id":Uuid::new_v4(),"owner":owner,"purpose":"discovery","digest":broker_digest(&wrong),"revoked":false},
        ]});
        let root = lab.root.join("dispatch-fixture");
        fs::create_dir(&root).unwrap();
        fs::write(root.join(".dispatch-update.lock"), []).unwrap();
        fs::write(root.join("dispatch-brokers.json"), policy.to_string()).unwrap();
        let accepted = json!({"lock_sha256":"d".repeat(64),"packages":[
            {"sha256":"c".repeat(64),"source_sha":"b".repeat(40),"payload_sha256":"e".repeat(64),
             "schema_sha256":{"lookup.json":"f".repeat(64)}}]});
        fs::write(
            root.join("accepted-releases.json"),
            json!({"current":accepted,"previous":accepted}).to_string(),
        )
        .unwrap();
        use std::os::unix::fs::PermissionsExt;
        for file in [
            ".dispatch-update.lock",
            "dispatch-brokers.json",
            "accepted-releases.json",
        ] {
            fs::set_permissions(root.join(file), fs::Permissions::from_mode(0o600)).unwrap();
        }
        let cgroups = root.join("system.slice");
        fs::create_dir(&cgroups).unwrap();
        let records = RecordSource::Fixture {
            records: Arc::new(records::dispatch_fixture(&root)),
            cgroups: cgroups.clone(),
        };
        let app = routes(true, Some(1), records.clone()).with_state(lab.state.clone());
        let request_id = Uuid::new_v4();
        let mut call = json!({"scope":{"owner":owner,"conversation":chat,"run":run.provider.run.run_id,
            "fence":run.provider.run.dispatch_fence},"id":"example.dispatch","version":"1.0.0","operation":"lookup",
            "schema":"lookup.json","schema_sha256":"f".repeat(64),"argument_sha256":"1".repeat(64),
            "snapshot_sha256":"e".repeat(64),"package":package,"invocation":request_id,"deadline_at_ms":now+20_000,
            "recovery_sha256":format!("{:x}",<sha2::Sha256 as sha2::Digest>::digest(
                format!("orkestr-capability-dispatch-settle-v1:{}", "42".repeat(32))))});
        let pair = [
            (AGENT_TIMER_GRANT_HEADER, grant.as_str()),
            (BROKER_HEADER, broker.as_str()),
        ];
        for headers in [
            vec![pair[0]],
            vec![pair[1]],
            vec![pair[0], pair[1], pair[1]],
            vec![pair[0], pair[0], pair[1]],
            vec![pair[0], pair[1], ("cookie", "synthetic")],
            vec![pair[0], (BROKER_HEADER, &wrong)],
        ] {
            assert_eq!(
                request(&app, START_PATH, true, &headers, &call).await.0,
                StatusCode::UNAUTHORIZED
            );
        }
        assert_eq!(
            request(&app, START_PATH, false, &pair, &call).await.0,
            StatusCode::UNAUTHORIZED
        );
        let public = crate::router(lab.state.clone());
        assert_eq!(
            request(&public, START_PATH, true, &pair, &call).await.0,
            StatusCode::NOT_FOUND
        );
        call["scope"]["conversation"] = json!(Uuid::new_v4());
        assert_eq!(
            request(&app, START_PATH, true, &pair, &call).await.0,
            StatusCode::UNAUTHORIZED
        );
        call["scope"]["conversation"] = json!(chat);
        call["scope"]["fence"] = json!(run.provider.run.dispatch_fence + 1);
        assert_eq!(
            request(&app, START_PATH, true, &pair, &call).await.0,
            StatusCode::UNAUTHORIZED
        );
        call["scope"]["fence"] = json!(run.provider.run.dispatch_fence);
        call["replay_only"] = json!(true);
        assert_eq!(
            request(&app, START_PATH, true, &pair, &call).await,
            (
                StatusCode::OK,
                json!({"state":"unrecorded","dispatch_version":1})
            )
        );
        call["replay_only"] = json!(false);
        call["schema_sha256"] = json!("2".repeat(64));
        assert_eq!(
            request(&app, START_PATH, true, &pair, &call).await.0,
            StatusCode::CONFLICT
        );
        call["schema_sha256"] = json!("f".repeat(64));

        let cancelled = Uuid::new_v4();
        let recovery = "42".repeat(32);
        let recovery_headers = [(SETTLE_TOKEN_HEADER, recovery.as_str())];
        let miss = json!({"scope":call["scope"],"invocation":cancelled,"outcome":"cancelled",
            "stop":{"unit":format!("orkestr-cap-{cancelled}.service"),"boot_id":current_boot_id().unwrap(),
                    "admission_closed":true,"cgroup_empty":true,"observed_at_ms":now}});
        assert_eq!(
            request(&app, SETTLE_PATH, false, &recovery_headers, &miss)
                .await
                .0,
            StatusCode::UNAUTHORIZED
        );
        for _ in 0..2 {
            assert_eq!(
                request(&app, SETTLE_PATH, true, &recovery_headers, &miss).await,
                (StatusCode::OK, json!({"state":"no_receipt"}))
            );
        }
        let mut late = call.clone();
        late["invocation"] = json!(cancelled);
        assert_eq!(
            request(&app, START_PATH, true, &pair, &late).await.0,
            StatusCode::CONFLICT,
            "the committed miss blocks a late start even before its deadline"
        );
        let (status, response) = request(&app, START_PATH, true, &pair, &call).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(response["state"], "start");
        assert!(response["core_read"]
            .as_str()
            .is_some_and(|s| s.len() == 64));
        let reader = crate::capability_read_http::private_router().with_state(lab.state.clone());
        for (verified, expected) in [(true, StatusCode::OK), (false, StatusCode::UNAUTHORIZED)] {
            let read = Request::get(format!("/api/v2/capability-read/conversations/{chat}"))
                .header(TOKEN_HEADER, response["core_read"].as_str().unwrap())
                .extension(ConnectInfo(crate::capability_read_http::RunnerPeer(
                    verified,
                )))
                .body(Body::empty())
                .unwrap();
            assert_eq!(
                reader.clone().oneshot(read).await.unwrap().status(),
                expected
            );
        }
        call["replay_only"] = json!(true);
        let (_, replay) = request(&app, START_PATH, true, &pair, &call).await;
        assert_eq!(replay["state"], "recorded");
        assert!(replay.get("core_read").is_none());
        assert!(replay.get("settle_token").is_none());
        let aged = Uuid::new_v4();
        let mut aged_call = call.clone();
        aged_call["invocation"] = json!(aged);
        aged_call["replay_only"] = json!(false);
        let (status, aged_start) = request(&app, START_PATH, true, &pair, &aged_call).await;
        assert_eq!(status, StatusCode::OK);
        let stop_case = Uuid::new_v4();
        aged_call["invocation"] = json!(stop_case);
        assert_eq!(
            request(&app, START_PATH, true, &pair, &aged_call).await.0,
            StatusCode::OK
        );
        policy["brokers"][0]["revoked"] = json!(true);
        fs::write(root.join("dispatch-brokers.json"), policy.to_string()).unwrap();
        assert_eq!(
            request(&app, START_PATH, true, &pair, &call).await.0,
            StatusCode::UNAUTHORIZED
        );
        policy["brokers"][0]["revoked"] = json!(false);
        fs::write(root.join("dispatch-brokers.json"), policy.to_string()).unwrap();
        let revoked = store
            .revoke_agent_timer_grant(&lab.bearer, &owner, chat)
            .await
            .unwrap();
        assert!(!revoked.issued);
        assert_eq!(
            request(&app, START_PATH, true, &pair, &call).await.0,
            StatusCode::UNAUTHORIZED
        );
        policy["brokers"][0]["revoked"] = json!(true);
        fs::write(root.join("dispatch-brokers.json"), policy.to_string()).unwrap();
        policy["deployment"] = json!(Uuid::new_v4());
        fs::write(root.join("dispatch-brokers.json"), policy.to_string()).unwrap();
        let token = response["settle_token"].as_str().unwrap();
        let settle_headers = [(SETTLE_TOKEN_HEADER, token)];
        let mut settle = json!({"scope":call["scope"],"invocation":request_id,"outcome":"cancelled",
            "stop":{"unit":format!("orkestr-cap-{request_id}.service"),"boot_id":Uuid::new_v4(),
                    "admission_closed":true,"cgroup_empty":false,"observed_at_ms":now + 50}});
        assert_eq!(
            request(&app, SETTLE_PATH, true, &settle_headers, &settle)
                .await
                .0,
            StatusCode::BAD_REQUEST
        );
        settle["stop"]["cgroup_empty"] = json!(true);
        settle["stop"]["observed_at_ms"] = json!(SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis() as i64);
        let first = request(&app, SETTLE_PATH, true, &settle_headers, &settle).await;
        assert_eq!(first.0, StatusCode::OK);
        assert_eq!(
            request(&app, SETTLE_PATH, true, &settle_headers, &settle).await,
            first
        );
        let sign = |value: &Value| {
            let payload = value.to_string();
            let message = format!("orkestr-capability-dispatch-abandon-v1\n{payload}");
            json!({"payload":payload,"signature":hex(signer.sign(message.as_bytes()).as_ref())})
        };
        let active_boot = current_boot_id().unwrap();
        let mut abandon = json!({"invocation": aged, "deployment": deployment, "expires_at_ms":now+120_000,
                                "evidence":{"kind":"changed_boot","boot_id":active_boot}});
        assert_eq!(
            request(&app, ABANDON_PATH, true, &[], &sign(&abandon))
                .await
                .0,
            StatusCode::CONFLICT
        );
        // Once the deadline passes, the sweep allows a minute of recovery.
        sqlx::query("UPDATE capability_audit SET deadline_at_ms=? WHERE invocation_id=?")
            .bind(now - 1_000)
            .bind(aged.to_string())
            .execute(&mut conn)
            .await
            .unwrap();
        store.reconcile_expired_capability_calls().await.unwrap();
        let count = |id: Uuid| format!("dispatch_overdue:{id}");
        let alerted: i64 = sqlx::query_scalar("SELECT count(*) FROM operator_alerts WHERE name=?")
            .bind(count(aged))
            .fetch_one(&mut conn)
            .await
            .unwrap();
        assert_eq!(alerted, 0);
        sqlx::query("UPDATE capability_audit SET deadline_at_ms=? WHERE invocation_id IN (?,?)")
            .bind(now - 61_000)
            .bind(aged.to_string())
            .bind(stop_case.to_string())
            .execute(&mut conn)
            .await
            .unwrap();
        for _ in 0..2 {
            assert_eq!(store.reconcile_expired_capability_calls().await.unwrap(), 0);
        }
        let alerts: Vec<(String, String, String)> = sqlx::query_as(
            "SELECT name,state,what FROM operator_alerts WHERE name IN (?,?) ORDER BY name",
        )
        .bind(count(aged))
        .bind(count(stop_case))
        .fetch_all(&mut conn)
        .await
        .unwrap();
        assert_eq!(alerts.len(), 2);
        assert!(alerts.iter().all(|(name, state, detail)| {
            state == "firing"
                && detail.contains(name.trim_start_matches("dispatch_overdue:"))
                && detail.contains(&deployment.to_string())
        }));

        assert_eq!(
            request(&app, ABANDON_PATH, true, &[], &sign(&abandon))
                .await
                .0,
            StatusCode::BAD_REQUEST
        );
        sqlx::query(
            "UPDATE capability_dispatch_bindings SET boot_id=? WHERE receipt_seq IN
            (SELECT seq FROM capability_audit WHERE invocation_id=?)",
        )
        .bind(Uuid::new_v4().to_string())
        .bind(aged.to_string())
        .execute(&mut conn)
        .await
        .unwrap();

        assert!(store.dispatch_migration_applied().await.unwrap());
        let no_migration = routes(false, Some(1), records.clone()).with_state(lab.state.clone());
        assert_eq!(
            request(&no_migration, SETTLE_PATH, true, &[], &json!({}))
                .await
                .0,
            StatusCode::NOT_FOUND
        );
        let app = routes(true, None, records).with_state(lab.state.clone());
        assert_eq!(
            request(&app, START_PATH, true, &pair, &call).await.0,
            StatusCode::NOT_FOUND
        );
        let signed = sign(&abandon);
        assert_eq!(
            request(&public, ABANDON_PATH, true, &[], &signed).await.0,
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            request(&app, ABANDON_PATH, false, &[], &signed).await.0,
            StatusCode::UNAUTHORIZED
        );
        let mut tampered = signed.clone();
        tampered["payload"] = json!("{}");
        assert_eq!(
            request(&app, ABANDON_PATH, true, &[], &tampered).await.0,
            StatusCode::UNAUTHORIZED
        );
        let abandoned = request(&app, ABANDON_PATH, true, &[], &signed).await;
        assert_eq!(abandoned.0, StatusCode::OK);
        assert_eq!(abandoned.1["outcome"], "timed_out");
        assert_eq!(
            request(&app, ABANDON_PATH, true, &[], &signed).await,
            abandoned
        );
        let mut recovered = settle.clone();
        recovered["invocation"] = json!(aged);
        recovered["stop"]["unit"] = json!(format!("orkestr-cap-{aged}.service"));
        let aged_headers = [(
            SETTLE_TOKEN_HEADER,
            aged_start["settle_token"].as_str().unwrap(),
        )];
        assert_eq!(
            request(&app, SETTLE_PATH, true, &aged_headers, &recovered).await,
            (StatusCode::OK, json!({"state":"abandoned"}))
        );

        abandon["invocation"] = json!(stop_case);
        abandon["evidence"] = json!({"kind":"stopped","stop":{"unit":format!("orkestr-cap-{stop_case}.service"),
            "boot_id":active_boot,"observed_at_ms":settle["stop"]["observed_at_ms"],
            "admission_closed":true,"cgroup_empty":false}});
        assert_eq!(
            request(&app, ABANDON_PATH, true, &[], &sign(&abandon))
                .await
                .0,
            StatusCode::BAD_REQUEST
        );
        abandon["evidence"]["stop"]["cgroup_empty"] = json!(true);
        let group = cgroups.join(format!("orkestr-cap-{stop_case}.service"));
        fs::create_dir(&group).unwrap();
        for events in [None, Some("populated 1\nfrozen 0\n")] {
            if let Some(events) = events {
                fs::write(group.join("cgroup.events"), events).unwrap();
            }
            assert_eq!(
                request(&app, ABANDON_PATH, true, &[], &sign(&abandon))
                    .await
                    .0,
                StatusCode::CONFLICT
            );
        }
        fs::write(group.join("cgroup.events"), "populated 0\nfrozen 0\n").unwrap();
        assert_eq!(
            request(&app, ABANDON_PATH, true, &[], &sign(&abandon))
                .await
                .0,
            StatusCode::OK
        );
        let states: Vec<String> =
            sqlx::query_scalar("SELECT state FROM operator_alerts WHERE name IN (?,?)")
                .bind(count(aged))
                .bind(count(stop_case))
                .fetch_all(&mut conn)
                .await
                .unwrap();
        assert_eq!(states, vec!["resolved", "resolved"]);
        conn.close().await.unwrap();
        lab.finish().await;
    }
}
