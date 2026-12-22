//! A lane can report and then receive more input before the same turn ends.

use super::*;

const KEY: &str = "reply";
const FINAL: &str = "The second build passed.";
const UPDATE: &str = "The first build passed.";

fn working() -> (TestHub, FakeDiscord, Value) {
    const CATEGORY: &str = "600000000000000900";
    let (mut hub, work) = lane_hub(&format!(
        "[cataly]\nmodel = 'fake/chat'\nautostart = false\n\
         [cataly.categories.{CATEGORY}]\nanswer_work = '{KEY}'\n"
    ));
    let fake = FakeDiscord::start();
    let token = hub.private_file("token", "fake-token");
    fake.channel(CH, 0, Some(CATEGORY));
    fake.thread(THREAD, CH);
    let config = std::fs::read_to_string(hub.config_path()).unwrap();
    hub.write_config(&format!("{config}{}", fake.config(&token, OWNER, &[CH])));
    hub.fixture("omp", "hold", Some("Work session instructions"));
    hub.fixture("omp", "hold-busy", Some(""));
    hub.fixture("omp", "lane-answer.json", Some(&json!(FINAL).to_string()));
    start(&mut hub);
    open(
        &hub,
        KEY,
        &json!({ "thread": format!("discord:{THREAD}"), "cwd": work }),
    );
    let rec = record(&hub, KEY);
    let held = data(&hub).join(format!("held-{}", rec["session_id"].as_str().unwrap()));
    hub.until(WAIT, || {
        (held.exists() && hub.json(&["status", "discord", "--json"])["healthy"] == true)
            .then_some(())
    });
    (hub, fake, rec)
}

fn steer(hub: &TestHub, fake: &FakeDiscord, room: &str, id: u64, text: &str) {
    fake.say(FakeDiscord::message(room, id, OWNER, text));
    let db = recovery::db(hub);
    hub.until(WAIT, || {
        db.query_row(
            "SELECT 1 FROM handoffs WHERE relay='discord' AND room=?1 AND message=?2 \
             AND target=?3 AND state='delivered'",
            [room, &id.to_string(), KEY],
            |_| Ok(()),
        )
        .ok()
    });
}

fn report(hub: &TestHub, rec: &Value) -> String {
    let (mut bridge, _) = hello(hub, rec);
    let reply = bridge.lane_tool(
        "r1",
        &rec["session_id"],
        json!({"op":"report", "text":UPDATE}),
    );
    assert_eq!(reply["error"], false, "{reply}");
    hub.until(WAIT, || {
        let reports = lane(hub, "reports", &json!({"key":KEY})).unwrap();
        let relay = reports[0]["relay"].as_str()?;
        (relay != "not posted").then(|| relay.to_string())
    })
}

fn posts(fake: &FakeDiscord, room: &str, words: &str) -> usize {
    fake.bot_messages(room)
        .iter()
        .filter(|m| m["content"].as_str().is_some_and(|s| s.contains(words)))
        .count()
}

#[test]
fn an_earlier_report_does_not_answer_a_later_thread_steer() {
    let (mut hub, fake, rec) = working();
    assert_eq!(report(&hub, &rec), "posted");
    steer(
        &hub,
        &fake,
        THREAD,
        live_id(),
        "What about the second build?",
    );
    hub.fixture("omp", "release", Some(""));
    fake.wait(WAIT, |f| (posts(f, THREAD, FINAL) != 0).then_some(()));
    hub.stop();
    assert_eq!(posts(&fake, THREAD, UPDATE), 1);
    assert_eq!(posts(&fake, THREAD, FINAL), 1);
    assert_eq!(posts(&fake, CH, FINAL), 0);
}

#[test]
fn an_owner_steer_still_queued_in_omp_is_not_answered_by_a_report() {
    let (mut hub, fake, rec) = working();
    hub.fixture("omp", "no-boundary", Some(""));
    let queued = data(&hub).join(format!(
        "steer-{}.000001",
        rec["session_id"].as_str().unwrap()
    ));
    fake.say(FakeDiscord::message(
        THREAD,
        live_id(),
        OWNER,
        "Queued question",
    ));
    hub.until(WAIT, || {
        std::fs::read_to_string(&queued)
            .ok()?
            .contains("Queued question")
            .then_some(())
    });
    assert_eq!(report(&hub, &rec), "posted");
    assert!(!holds(&rec["session_file"], "Queued question"));
    hub.fixture("omp", "release", Some(""));
    fake.wait(WAIT, |f| (posts(f, THREAD, FINAL) != 0).then_some(()));
    hub.stop();
    assert_eq!(posts(&fake, THREAD, FINAL), 1);
}

#[test]
fn only_a_posted_report_after_the_question_speaks_for_the_turn() {
    for rejected in [true, false] {
        let (mut hub, fake, rec) = working();
        steer(&hub, &fake, THREAD, live_id(), "How did the build go?");
        if rejected {
            fake.script_in(THREAD, &[400]);
        }
        let result = report(&hub, &rec);
        if rejected {
            assert!(result.starts_with("failed:"), "{result}");
        } else {
            assert_eq!(result, "posted");
        }
        hub.fixture("omp", "release", Some(""));
        if rejected {
            fake.wait(WAIT, |f| (posts(f, THREAD, FINAL) != 0).then_some(()));
        }
        hub.until(WAIT, || {
            let read = lane(&hub, "read", &json!({"key":KEY,"count":1})).unwrap();
            (read["status"] == "idle" && read["entries"][0]["text"] == FINAL).then_some(())
        });
        hub.fixture("omp", "lane-answer.json", Some("\"next turn\""));
        lane(&hub, "send", &json!({"key":KEY,"text":"continue"})).unwrap();
        fake.wait(WAIT, |f| (posts(f, THREAD, "next turn") != 0).then_some(()));
        hub.stop();
        assert_eq!(posts(&fake, THREAD, UPDATE), usize::from(!rejected));
        assert_eq!(posts(&fake, THREAD, FINAL), usize::from(rejected));
    }
}

#[test]
fn a_category_request_and_a_thread_question_get_separate_answers() {
    for (first, other) in [(THREAD, CH), (CH, THREAD)] {
        let (mut hub, fake, rec) = working();
        let id = live_id();
        steer(&hub, &fake, first, id, "How did the second build go?");
        hub.fixture("omp", "lane-answer.json", Some("\"Other answer\""));
        fake.say(FakeDiscord::message(other, id + 1, OWNER, "Other question"));
        // The next steer from the same room can still join. Its delivery also proves
        // the intake processed the other room without waiting for the turn to finish.
        steer(&hub, &fake, first, id + 2, "Please include the status.");
        assert!(!holds(&rec["session_file"], "Other question"));
        hub.fixture("omp", "release", Some(""));
        fake.wait(WAIT, |f| {
            (posts(f, other, "Other answer") != 0 && posts(f, first, FINAL) != 0).then_some(())
        });
        hub.stop();
        assert_eq!(posts(&fake, first, FINAL), 1);
        assert_eq!(posts(&fake, other, "Other answer"), 1);
        assert_eq!(posts(&fake, first, "Other answer"), 0);
        assert_eq!(posts(&fake, other, FINAL), 0);
    }
}

#[test]
fn a_rejected_direct_reply_raises_an_urgent_notice_without_reposting() {
    let (mut hub, fake, _) = working();
    steer(
        &hub,
        &fake,
        THREAD,
        live_id(),
        "What about the second build?",
    );
    fake.script_in(THREAD, &[400]);
    hub.fixture("omp", "release", Some(""));
    let alert = hub.until(WAIT, || alerts_of(&hub, KEY, "last words not posted").pop());
    assert!(alert.1, "{alert:?}");
    hub.stop();
    assert_eq!(posts(&fake, THREAD, FINAL), 0);
    assert_eq!(posts(&fake, CH, FINAL), 0);
}
