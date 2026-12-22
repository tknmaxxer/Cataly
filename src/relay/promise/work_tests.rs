//! Work promises cross three durable boundaries: receipt, report, answerable due event.

use super::*;
use crate::jobs::event::field;
use rusqlite::{Connection, params};

fn lanes(dir: &std::path::Path, keys: &[&str]) -> Connection {
    let db = Connection::open(dir.join("cataly.db")).unwrap();
    for key in keys {
        db.execute(
            "INSERT INTO lanes (key,state,opened_ms,revision,record)
             VALUES (?1,'running',1,0,'{}')",
            [key],
        )
        .unwrap();
    }
    db
}

fn report(db: &Connection, key: &str, at: i64) {
    db.execute(
        "INSERT INTO reports (key,number,run_id,at_ms,kind,text,evidence,new_items,relay)
         VALUES (?1,1,'r',?2,'progress','ready','{}',0,'not posted')",
        params![key, at],
    )
    .unwrap();
}

#[tokio::test]
async fn four_promised_lanes_each_wake_once_with_their_own_answer_id() {
    let (store, jobs, dir, _stop) = held("promise-four");
    let db = lanes(&dir, &["ci", "ci-long", "pack_1", "ship", "other"]);
    post(
        &store,
        "13",
        "thread",
        "ci, ci-long, pack_1 and ship: I'll let you know when it finishes.",
        true,
    )
    .await;
    let answer = pending(&store).await.remove(0);
    let at = answer.at_ms;
    // A lane can close before inspection, e.g. across a restart or an in-flight model read.
    db.execute(
        "UPDATE lanes SET state='closed', closed_ms=?1 WHERE key='ship'",
        [at],
    )
    .unwrap();
    for _ in 0..2 {
        classify(&store, note(answer.clone(), false), None, Language::English)
            .await
            .unwrap();
    }
    assert_eq!(notices(&store).await.len(), 1);
    report(&db, "other", at);
    check(&store, &jobs, now_ms()).await.unwrap();
    assert_eq!(due_events(&store).await.len(), 1, "only ship has finished");
    report(&db, "ci", at);
    for (kind, key) in [
        (EventKind::WorkSubmitted, "ci-long"),
        (EventKind::WorkEnded, "pack_1"),
    ] {
        jobs.hub_event(Emit::new(kind, Severity::Info, true, key).with("lane", key))
            .await
            .unwrap();
    }
    check(&store, &jobs, now_ms()).await.unwrap();
    assert_eq!(
        due_events(&store).await.len(),
        4,
        "all triggers wake on the first check"
    );
    check(&store, &jobs, now_ms() + GRACE_MS).await.unwrap();
    let events = due_events(&store).await;
    assert_eq!(events.len(), 4, "{events:?}");
    let mut ids = HashSet::new();
    for event in events {
        assert!(event.urgent);
        let id = field(event.fields.as_deref(), "id").unwrap();
        assert!(
            ids.insert(id.clone()),
            "two lanes would share an outbox: {id}"
        );
        let since = id
            .strip_prefix("promise:")
            .unwrap()
            .split_once(':')
            .unwrap()
            .0
            .parse::<i64>()
            .unwrap();
        let named = store
            .read(move |r| {
                r.answer_occurrence(
                    EventKind::PromiseDue,
                    since,
                    None,
                    &id,
                    "discord:channel/13",
                )
            })
            .await
            .unwrap();
        assert_eq!(named.as_deref(), Some("thread"));
    }
    assert!(kept(&store).await.is_empty());
}

#[tokio::test]
async fn a_confirmed_result_only_keeps_its_own_work_promise() {
    let (store, jobs, dir, _stop) = held("promise-related");
    let db = lanes(&dir, &["ci", "ci-long"]);
    post(
        &store,
        "13",
        "thread",
        "ci and ci-long: I'll let you know when it finishes.",
        true,
    )
    .await;
    drain(&store).await;
    let at = kept(&store).await[0].anchor.at_ms;
    report(&db, "ci", at);
    report(&db, "ci-long", at);
    post(&store, "13~right", "thread", "ci-long passed.", true).await;
    post(&store, "14", "thread", "ci passed.", true).await;
    post(&store, "13~wrong", "elsewhere", "ci passed.", true).await;
    post(&store, "13~waiting", "thread", "ci passed.", false).await;
    post(&store, "13~more", "thread", "A different result.", true).await;
    post(
        &store,
        "13~summary",
        "thread",
        "ci-long passed; waiting for ci.",
        true,
    )
    .await;
    // A reply already bound to another occurrence is not evidence even if it mentions ci.
    post(
        &store,
        "13~p0123456789ab",
        "thread",
        "Still waiting on ci.",
        true,
    )
    .await;
    check(&store, &jobs, at + GRACE_MS).await.unwrap();
    let events = due_events(&store).await;
    assert_eq!(events.len(), 1, "{events:?}");
    let why = field(events[0].fields.as_deref(), "why").unwrap();
    assert!(
        why.split_whitespace()
            .any(|word| word.trim_end_matches(':') == "ci"),
        "{why}"
    );
}

#[tokio::test]
async fn new_promises_on_one_request_do_not_replace_other_lanes_or_origins() {
    let (store, jobs, dir, _stop) = held("promise-origins");
    let db = lanes(&dir, &["pack", "test", "lint"]);
    post(
        &store,
        "13",
        "thread",
        "I'll update you when pack reports.",
        true,
    )
    .await;
    drain(&store).await;
    // Through 0.2.32 every lane shared this unsuffixed key. Renewing pack must not duplicate it.
    db.execute(
        "UPDATE coord SET id='when:discord:thread/channel/13' WHERE kind='promise'",
        [],
    )
    .unwrap();
    for (source, key) in [
        ("13~renew", "pack"),
        ("13~another", "test / lint"),
        ("14", "pack"),
    ] {
        post(
            &store,
            source,
            "thread",
            &format!("I'll update you when {key} reports."),
            true,
        )
        .await;
    }
    drain(&store).await;
    let at = now_ms();
    report(&db, "pack", at);
    check(&store, &jobs, at).await.unwrap();
    let mut origins: Vec<_> = due_events(&store)
        .await
        .iter()
        .map(|e| field(e.fields.as_deref(), "answers").unwrap())
        .collect();
    origins.sort();
    assert_eq!(origins, ["discord:channel/13", "discord:channel/14"]);
    assert_eq!(kept(&store).await.len(), 2);
    end(&store, "discord:channel/13").await.unwrap();
    assert!(kept(&store).await.is_empty());
    report(&db, "test", at);
    check(&store, &jobs, at).await.unwrap();
    assert_eq!(due_events(&store).await.len(), 2);
}

#[tokio::test]
async fn an_unnamed_work_promise_tracks_lanes_from_this_request_only() {
    let (store, jobs, dir, _stop) = held("promise-inferred");
    post(
        &store,
        "13",
        "thread",
        "I'll let you know when it finishes.",
        true,
    )
    .await;
    drain(&store).await;
    // Both start after the promise. The second answer already names one before the first poll.
    let db = lanes(&dir, &["lint", "unit", "other"]);
    db.execute("UPDATE lanes SET record=json_object('origin','discord:channel/13') WHERE key IN ('lint','unit')", []).unwrap();
    post(
        &store,
        "13~renew",
        "thread",
        "I'll update you when unit reports.",
        true,
    )
    .await;
    drain(&store).await;
    let at = now_ms();
    report(&db, "other", at);
    check(&store, &jobs, at).await.unwrap();
    assert_eq!(due_events(&store).await.len(), 0);
    for key in ["lint", "unit"] {
        report(&db, key, at);
    }
    check(&store, &jobs, at).await.unwrap();
    let events = due_events(&store).await;
    assert_eq!(events.len(), 2);
    for key in ["unit", "lint"] {
        assert!(
            events
                .iter()
                .any(|e| field(e.fields.as_deref(), "why").unwrap().contains(key))
        );
    }
}

#[tokio::test]
async fn a_same_room_post_on_another_request_does_not_keep_a_timed_promise() {
    let (store, jobs, _dir, _stop) = held("promise-time-origin");
    post(&store, "13", "thread", "I'll report in 30 minutes.", true).await;
    post(&store, "14", "thread", "Done.", true).await;
    drain(&store).await;
    check(&store, &jobs, due(&kept(&store).await[0]))
        .await
        .unwrap();
    assert_eq!(due_events(&store).await.len(), 1);
}
