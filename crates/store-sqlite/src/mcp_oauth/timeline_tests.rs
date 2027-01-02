use super::*;
use sqlx::Connection;

const CHAT: &str = "ddf714da-8261-44ba-9d6f-6ba55b17728a";
/// Milliseconds of the event with sequence 0; each next one is a second later.
const START: i64 = 1_797_552_000_000;

/// `rows` archived messages, then `rows` events in turns of five: a message of
/// the owner, a message in the name of an agent (every second one the result
/// of a host tool), and the three events of a run whose answer was accepted.
async fn history(rows: i64) -> SqliteConnection {
    let mut db = SqliteConnection::connect("sqlite::memory:").await.unwrap();
    sqlx::migrate!("./migrations").run(&mut db).await.unwrap();
    let series = |count: i64| {
        format!("WITH RECURSIVE n(k) AS (SELECT 0 UNION ALL SELECT k+1 FROM n WHERE k+1<{count})")
    };
    let stamp = |sequence: &str| {
        format!("strftime('%Y-%m-%dT%H:%M:%fZ',{START}/1000+{sequence},'unixepoch')")
    };
    let (turns, archived) = (series(rows / 5), series(rows));
    let mut fixture = format!(
        "PRAGMA foreign_keys=OFF;
         INSERT INTO owners(id,username,password_hash) VALUES ('owner','fixture','placeholder');
         INSERT INTO conversations(id,owner_id,sequence,standalone) VALUES ('{CHAT}','owner',0,1);
         {archived} INSERT INTO archived_history_messages(source_row,source_message_id,source_position,
             source_cursor,role,source_kind,text,attachments,content_digest,snapshot_id)
           SELECT 1,'old-'||k,k+1,k,'user',CASE k%10 WHEN 9 THEN 'hidden' ELSE 'v1:0:web' END,
             'Archived '||k,'[]','digest','snapshot' FROM n;"
    );
    for (offset, name, author) in [(0, "owner", "owner"), (1, "agent", "v1_agent")] {
        let at = stamp(&format!("k*5+{offset}"));
        fixture.push_str(&format!(
            "{turns} INSERT INTO messages(id,owner_id,conversation_id,request_key,payload_digest,text,actor_kind,sequence)
               SELECT '{name}-'||k,'owner','{CHAT}','{name}-'||k,'digest','Text {name} '||k,'owner',k*5+{offset} FROM n;
             {turns} INSERT INTO message_authors SELECT '{name}-'||k,'{author}' FROM n;
             {turns} INSERT INTO events(id,owner_id,conversation_id,message_id,sequence,occurred_at)
               SELECT 'event-{name}-'||k,'owner','{CHAT}','{name}-'||k,k*5+{offset},{at} FROM n;"
        ));
    }
    fixture.push_str(&format!(
        "{turns} INSERT INTO source_admission_fences
           SELECT 'agent-'||k,0,'run-'||k,'native','codex',1 FROM n WHERE k%2=0;
         {turns} INSERT INTO production_runs(id,context_id,incarnation_id,owner_id,conversation_id,session_id,
             native_session_id,provider_kind,binding_generation,message_id,event_id,scope_sequence,claim_generation,
             request_key,input_digest,lease_generation,dispatch_fence,lease_deadline_ms,attempt,state,dispatch_state)
           SELECT 'run-'||k,'context','incarnation','owner','{CHAT}','binding','native','codex',1,'owner-'||k,
             'event-owner-'||k,k+1,1,'run-'||k,'digest',k+1,k+1,100,1,'succeeded','delivery_unknown' FROM n;"
    ));
    for (offset, name, kind, version) in [
        (2, "progress", "provider_observed", 8),
        (3, "completion", "provider_observed", 5),
        (4, "acceptance", "execution_accepted", 9),
    ] {
        let at = stamp(&format!("k*5+{offset}"));
        fixture.push_str(&format!(
            "{turns} INSERT INTO events(id,owner_id,conversation_id,sequence,kind,schema_version,occurred_at)
               SELECT '{name}-'||k,'owner','{CHAT}',k*5+{offset},'{kind}',{version},{at} FROM n;"
        ));
    }
    fixture.push_str(&format!(
        "{turns} INSERT INTO production_observations
           SELECT 'progress-'||k,'run-'||k,1,'digest','progress',2,2,'running' FROM n;
         {turns} INSERT INTO production_observations
           SELECT 'completion-'||k,'run-'||k,2,'digest','completed_proposal',2,2,'awaiting_acceptance' FROM n;
         {turns} INSERT INTO production_payloads(id,event_id,owner_id,conversation_id,run_id,text)
           SELECT 'payload-'||k,'progress-'||k,'owner','{CHAT}','run-'||k,
             CASE k%7 WHEN 6 THEN ' NO_REPLY ' ELSE 'Answer '||k END FROM n;
         {turns} INSERT INTO production_acceptances
           SELECT 'run-'||k,'owner','{CHAT}','completion-'||k,'acceptance-'||k,'accepted-'||k,1,2 FROM n;"
    ));
    sqlx::raw_sql(&fixture).execute(&mut db).await.unwrap();
    db
}

async fn comment(db: &mut SqliteConnection, id: &str, ms: i64) {
    sqlx::query(
        "INSERT INTO mcp_bridge_comments(message_id,owner_id,conversation_id,agent_id,grant_id,
           request_id,request_hash,text,created_at_ms) VALUES(?1,'owner',?2,'agent','grant',?1,?3,'Comment',?4)",
    )
    .bind(id)
    .bind(CHAT)
    .bind("0".repeat(64))
    .bind(ms)
    .execute(db)
    .await
    .unwrap();
}

fn timeline(for_chat: bool) -> Timeline<'static> {
    Timeline {
        owner: "owner",
        conversation: CHAT,
        archive: Some(1),
        for_chat,
    }
}

fn ids(page: &[Entry]) -> Vec<String> {
    page.iter().map(|entry| entry.id.clone()).collect()
}

#[tokio::test]
async fn pages_of_any_size_give_the_same_timeline() {
    let mut db = history(40).await;
    // Before all events, at the moment of an event, twice at one moment
    // between two events, and after all.
    for (id, ms) in [
        ("c-first", START - 1),
        ("c-equal", START + 5000),
        ("c-b", START + 10_500),
        ("c-a", START + 10_500),
        ("c-last", START + 99_000),
    ] {
        comment(&mut db, id, ms).await;
    }
    for for_chat in [false, true] {
        let timeline = timeline(for_chat);
        let all = ids(&timeline.newest(&mut db, 200).await.unwrap());
        let mut expected: Vec<_> = (0..40)
            .filter(|k| k % 10 != 9)
            .map(|k| format!("old-{k}"))
            .collect();
        expected.push("c-first".into());
        for k in 0..8 {
            expected.push(format!("owner-{k}"));
            if k == 1 {
                expected.push("c-equal".into());
            }
            if !for_chat || k % 2 == 1 {
                expected.push(format!("agent-{k}"));
            }
            if k == 2 {
                // The agent's message of turn 2 is a second later.
                let at = expected.iter().position(|id| id == "owner-2").unwrap() + 1;
                expected.splice(at..at, ["c-a".into(), "c-b".into()]);
            }
            if k != 6 {
                expected.push(format!("completion-{k}"));
            }
        }
        expected.push("c-last".into());
        assert_eq!(all, expected);

        for limit in [1, 2, 3, 7, 50] {
            let mut seen = vec![all[0].clone()];
            loop {
                let page = timeline.after(&mut db, seen.last().unwrap(), limit).await;
                let page = ids(&page.unwrap().expect("the entry is there"));
                assert!(page.len() as i64 <= limit);
                if page.is_empty() {
                    break;
                }
                seen.extend(page);
            }
            assert_eq!(seen, all, "pages of {limit}");
            let mut seen = vec![all[all.len() - 1].clone()];
            loop {
                let page = timeline.before(&mut db, &seen[0], limit).await;
                let page = ids(&page.unwrap().expect("the entry is there"));
                assert!(page.len() as i64 <= limit);
                if page.is_empty() {
                    break;
                }
                seen.splice(0..0, page);
            }
            assert_eq!(seen, all, "pages of {limit} back");
            let newest = ids(&timeline.newest(&mut db, limit).await.unwrap());
            assert_eq!(newest, all[all.len().saturating_sub(limit as usize)..]);
        }
        for unknown in ["none", "completion-6", "old-9"] {
            assert!(timeline.after(&mut db, unknown, 1).await.unwrap().is_none());
            assert!(timeline
                .before(&mut db, unknown, 1)
                .await
                .unwrap()
                .is_none());
        }
    }
    let hidden = timeline(true).after(&mut db, "agent-0", 1).await.unwrap();
    assert!(hidden.is_none(), "the result of a host tool");
}

#[tokio::test]
async fn a_long_message_is_shortened_only_for_another_chat() {
    let mut db = history(5).await;
    let long = "\u{1}".repeat(CHAT_TEXT_MAX as usize + 5);
    sqlx::query("UPDATE messages SET text=? WHERE id='owner-0'")
        .bind(&long)
        .execute(&mut db)
        .await
        .unwrap();
    for (for_chat, kept, cut) in [(false, long.len(), 0), (true, long.len() - 5, 5)] {
        let page = timeline(for_chat).newest(&mut db, 100).await.unwrap();
        let entry = page.iter().find(|entry| entry.id == "owner-0").unwrap();
        assert_eq!((entry.text.len(), entry.cut_characters), (kept, cut));
    }
}

/// Each part is read from its place on along an index, never sorted whole.
#[tokio::test]
async fn a_page_is_read_along_the_indexes() {
    let mut db = history(5).await;
    for (part, pick, step) in [
        (Part::Archive, Pick::Newest, "a USING INDEX sqlite_autoindex_archived_history_messages_2 (source_row=?)"),
        (Part::Archive, Pick::After, "a USING INDEX sqlite_autoindex_archived_history_messages_2 (source_row=? AND source_position>?)"),
        (Part::Archive, Pick::Before, "a USING INDEX sqlite_autoindex_archived_history_messages_2 (source_row=? AND source_position<?)"),
        (Part::Archive, Pick::Id, "a USING INDEX sqlite_autoindex_archived_history_messages_1 (source_row=? AND source_message_id=?)"),
        (Part::Messages, Pick::Newest, "e USING INDEX capability_read_inputs (conversation_id=?)"),
        (Part::Messages, Pick::After, "e USING INDEX capability_read_inputs (conversation_id=? AND sequence>?)"),
        (Part::Messages, Pick::Before, "e USING INDEX capability_read_inputs (conversation_id=? AND sequence<?)"),
        (Part::Messages, Pick::Id, "e USING INDEX message_accepted_event (message_id=?)"),
        (Part::Answers, Pick::Newest, "e USING INDEX sqlite_autoindex_events_2 (conversation_id=?)"),
        (Part::Answers, Pick::After, "e USING INDEX sqlite_autoindex_events_2 (conversation_id=? AND sequence>?)"),
        (Part::Answers, Pick::Before, "e USING INDEX sqlite_autoindex_events_2 (conversation_id=? AND sequence<?)"),
        (Part::Answers, Pick::Id, "a USING INDEX sqlite_autoindex_production_acceptances_2 (completion_event_id=?)"),
        (Part::Comments, Pick::Newest, "c USING INDEX mcp_bridge_comments_history (owner_id=? AND conversation_id=?)"),
        (Part::Comments, Pick::After, "c USING INDEX mcp_bridge_comments_history (owner_id=? AND conversation_id=? AND (created_at_ms,message_id)>(?,?))"),
        (Part::Comments, Pick::Before, "c USING INDEX mcp_bridge_comments_history (owner_id=? AND conversation_id=? AND (created_at_ms,message_id)<(?,?))"),
        (Part::Comments, Pick::Id, "c USING INDEX sqlite_autoindex_mcp_bridge_comments_1 (message_id=?)"),
    ] {
        let query = format!("EXPLAIN QUERY PLAN {}", sql(part, pick, true));
        let rows = sqlx::query(&query).fetch_all(&mut db).await.unwrap();
        let plan: Vec<(i64, String)> = rows.iter().map(|r| (r.get("parent"), r.get("detail"))).collect();
        assert_eq!(plan[0].1, format!("SEARCH {step}"), "{plan:?}");
        // Only the lookup of one message's edit or one run's text may sort.
        let sorts = plan.iter().any(|(parent, detail)| *parent == 0 && detail.contains("TEMP B-TREE"));
        assert!(!sorts && !plan.iter().any(|(_, detail)| detail.starts_with("SCAN")), "{plan:?}");
    }
}
