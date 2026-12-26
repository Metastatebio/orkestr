//! A Core start with a chat that a later release archived.
use super::*;

#[tokio::test]
async fn a_start_gives_an_archived_chat_no_route_and_keeps_serving() {
    let h = Harness::new().await;
    let route = h.start().await;
    wait_authority(&route).await;
    route.shutdown().await;
    for sql in [
        "INSERT INTO sidebar_hidden_entries(owner_id,entry_key,reason,hidden_at_ms)
         SELECT owner_id,'v2:'||conversation_id,'Archived by the owner; links='||binding_id,1
         FROM whatsapp_ingress_bindings",
        "UPDATE whatsapp_ingress_bindings SET state='paused'",
    ] {
        sqlx::query(sql).execute(&mut h.db().await).await.unwrap();
    }
    let route = h.start().await;
    let authority = wait_authority(&route).await;
    assert!(authority.producer(BINDING).is_none());
    assert!(route.egress().unwrap().shared().bindings().is_empty());
    let (wire, _) = h.connect().await;
    drop(wire);
    route.shutdown().await;
}
