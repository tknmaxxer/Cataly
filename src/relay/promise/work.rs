//! Link a work commitment to each named lane and check each trigger independently.

use super::{
    CoordWrite, Doc, Kept, PROMISE, PostedPart, Schedule, Step, Store, UNKNOWN_WAIT_MS, WATCH_MS,
    lane_words, named, origin_id, put, replace, when,
};
use crate::relay::pipeline::promise_outbox;
use crate::store::relay::PROGRESS_SUFFIX;

/// Explicit keys take precedence over inference. Without any, use the lanes opened for this
/// request. Keep an unbound watch if necessary: work can also start after the answer was read.
pub(super) async fn lanes(
    store: &Store,
    post: &PostedPart,
    text: &str,
) -> Result<Vec<Option<String>>, String> {
    let origin = origin_id(&post.relay, &post.room, &post.message);
    let thread = format!("{}:{}", post.relay, post.destination);
    let since = post.at_ms;
    let text = text.to_owned();
    let keys = store
        .read(move |r| {
            let explicit = r.named_lanes(&lane_words(&text).collect::<Vec<_>>(), since)?;
            if explicit.is_empty() {
                r.inferred_lanes(&origin, &thread, since)
            } else {
                Ok(explicit)
            }
        })
        .await
        .map_err(|e| e.to_string())?;
    if !keys.is_empty() {
        return Ok(keys.into_iter().map(Some).collect());
    }
    Ok(vec![None])
}

/// Under WATCH, resolve late starts before firing anything. Keep the unbound record until every
/// lane is saved. After a crash, put skips lanes already saved or renewed by a newer answer.
pub(super) async fn resolved(store: &Store) -> Result<Vec<(Doc, Kept)>, String> {
    loop {
        let docs = store
            .read(|r| r.coord_all(PROMISE))
            .await
            .map_err(|e| e.to_string())?;
        let mut active = Vec::new();
        let mut rebound = false;
        for doc in docs {
            let Ok(mut kept) = serde_json::from_str::<Kept>(&doc.body) else {
                replace(store, PROMISE, doc, None).await?;
                continue;
            };
            if matches!(kept.watch, Schedule::When { key: None, .. }) {
                let keys = lanes(store, &kept.anchor, &kept.said).await?;
                if keys.iter().any(Option::is_some) {
                    for key in keys.into_iter().flatten() {
                        kept.watch = Schedule::When {
                            key: Some(key),
                            told: false,
                        };
                        if let Some((id, doc)) = put(store, &kept).await? {
                            store
                                .coord(CoordWrite::Put {
                                    kind: PROMISE.into(),
                                    id,
                                    doc,
                                    expect: None,
                                })
                                .await
                                .map_err(|e| e.to_string())?;
                        }
                    }
                    replace(store, PROMISE, doc, None).await?;
                    rebound = true;
                    continue;
                }
            }
            active.push((doc, kept));
        }
        if !rebound {
            return Ok(active);
        }
    }
}

/// A due event consumes its one-off watch atomically. A post bound to any such occurrence
/// therefore belongs to a *different* obligation, even if it mentions this lane too.
pub(super) async fn answered(
    store: &Store,
    post: &PostedPart,
    trigger: Option<(&str, i64)>,
) -> Result<bool, String> {
    let post = post.clone();
    let lane = trigger.map(|(key, _)| key.to_owned());
    let since = trigger.map(|(_, at)| at);
    store
        .read(move |r| {
            r.followed_answer(&post, since, |suffix, text| {
                if promise_outbox(suffix) || suffix.starts_with(PROGRESS_SUFFIX) {
                    return Ok(false);
                }
                let Some(key) = lane.as_deref() else {
                    return Ok(true);
                };
                // A summary mentioning both finished and pending lanes cannot settle either by
                // inference. The lead can answer each due occurrence with its own ID.
                if !named(text, key) {
                    return Ok(false);
                }
                let keys = r.named_lanes(&lane_words(text).collect::<Vec<_>>(), post.at_ms)?;
                Ok(matches!(keys.as_slice(), [only] if only == key))
            })
        })
        .await
        .map_err(|e| e.to_string())
}

pub(super) async fn step(
    store: &Store,
    post: &PostedPart,
    key: Option<&str>,
    told: &mut bool,
    now: i64,
) -> Result<Step, String> {
    let expired = now.saturating_sub(post.at_ms) >= WATCH_MS;
    let Some(lane) = key else {
        if expired {
            return Ok(Step::Done);
        }
        if *told || now.saturating_sub(post.at_ms) < UNKNOWN_WAIT_MS {
            return Ok(Step::Wait);
        }
        *told = true;
        return Ok(if answered(store, post, None).await? {
            Step::Save
        } else {
            Step::Wake {
                why: "no work session linked yet and no follow-up to this request for an hour"
                    .into(),
                again: true,
                slot: "when:check".into(),
            }
        });
    };
    let since = post.at_ms;
    let k = lane.to_owned();
    let trigger = store
        .read(move |r| {
            if let Some(event) = r.work_end_after(&k, since)? {
                return Ok(Some(event));
            }
            Ok(r.lane_closed(&k)?
                .filter(|at| *at >= since)
                .map(|at| (at, "work.closed".into())))
        })
        .await
        .map_err(|e| e.to_string())?;
    if let Some((at, how)) =
        trigger.filter(|(at, _)| *at <= now && at.saturating_sub(since) < WATCH_MS)
    {
        return Ok(if answered(store, post, Some((lane, at))).await? {
            Step::Done
        } else {
            Step::Wake {
                why: format!(
                    "work session {lane}: {how} at {}, with no follow-up",
                    when(at)
                ),
                again: false,
                slot: format!("when:report:{lane}"),
            }
        });
    }
    Ok(if expired { Step::Done } else { Step::Wait })
}
