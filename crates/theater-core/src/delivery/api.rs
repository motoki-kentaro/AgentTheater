//! What the player page sees and may ask for.
use super::{
    Author, COMMENT, COMMENTS, Comment, Fault, Join, Notice, Opened, PROTOCOL, QUEUE, Said,
    SessionHeader, Standing, UTTERANCE, ViewingContext, Work, context::nullable,
};
use crate::{
    App,
    joint::{Entry, Note, Reason, Refusal, State as Joint, Status, Theater, TrackState},
    owner::{Operation, Owner},
    viewing::Viewing,
};
use axum::{
    Json,
    extract::{Path, Query, State},
    http::StatusCode as Code,
    response::{IntoResponse, Response},
};
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::{Value, json};
use std::{collections::HashMap, time::Instant};
use theater_domain::Delivery;
use time::{OffsetDateTime, format_description::well_known::Rfc3339};

pub(crate) struct Report {
    pub comments: Vec<Comment>,
    /// Of the comments, at the same moment.
    pub revision: u64,
    pub view: Value,
}

fn delivery(state: Delivery) -> &'static str {
    match state {
        Delivery::Pending => "pending",
        Delivery::Sending => "sending",
        Delivery::Acknowledged => "acknowledged",
        Delivery::Accepted => "accepted",
        Delivery::Failed => "failed",
        Delivery::Unknown => "unknown",
        Delivery::Discarded => "discarded",
    }
}
fn fault(f: &Fault) -> &'static str {
    match f {
        Fault::Timeout => "timeout",
        Fault::Exit(_) => "exit",
        Fault::TooLong => "too_long",
        Fault::Encoding => "encoding",
        Fault::Io => "io",
        Fault::Ack => "ack_mismatch",
        Fault::Journal => "journal",
    }
}
/// Code and words for the user.
fn reason(r: Reason) -> (&'static str, &'static str) {
    match r {
        Reason::Requested => ("requested", "停止しました"),
        Reason::MediaChanged => ("media_changed", "動画ファイルが変更されました"),
        Reason::AnalysisFailed => ("analysis_failed", "映像と音声を解析できません"),
        Reason::Unstable => ("unstable", "再生通知が途切れすぎています"),
        Reason::Abandoned => ("abandoned", "再生画面からの通知が途絶えました"),
        Reason::HistoryFull => ("history_full", "履歴の上限に達しました"),
        Reason::Overload(_) => ("overload", "ホストの負荷により停止しました"),
        Reason::DeliveryUnknown => (
            "delivery_unknown",
            "配送結果を確認できないため停止しました。自動では再送しません",
        ),
        Reason::DeliveryFailed(_) => ("delivery_failed", "送信を開始できませんでした"),
        Reason::Replaced => ("replaced", "別の動画の共同鑑賞へ切り替えました"),
        Reason::Defect(_) => ("defect", "内部エラーのため停止しました"),
    }
}
fn joint(state: Joint) -> &'static str {
    match state {
        Joint::Off => "off",
        Joint::Active => "active",
        Joint::Interrupted => "interrupted",
        Joint::Completed => "completed",
        Joint::Stopped(_) => "stopped",
    }
}
fn track(t: &TrackState) -> Value {
    let state = match t {
        TrackState::Idle => "idle",
        TrackState::Absent => "absent",
        TrackState::Starting => "starting",
        TrackState::Running { settled, examined } => {
            let ms = |t: &Option<theater_domain::MediaMs>| t.map(|t| t.0);
            return json!({"state":"running","settled_ms":ms(settled),"examined_ms":ms(examined)});
        }
        TrackState::Ended => "ended",
        TrackState::Failed(_) => "failed",
    };
    json!({"state":state})
}
fn kinds(list: &[Notice]) -> Vec<&'static str> {
    list.iter().map(|k| k.name()).collect()
}
fn said(state: Said) -> &'static str {
    match state {
        Said::Queued => "queued",
        Said::Sending => "sending",
        Said::Accepted => "accepted",
        Said::NotSent => "not_sent",
        Said::Unknown => "unknown",
    }
}
/// What can still change about a comment.
fn update(c: &Comment) -> Value {
    json!({
        "comment_id": c.id, "state": c.state.map(said), "revision": c.revision,
        "batch_id": c.batch, "delivery": c.delivery,
    })
}
fn comment(c: &Comment) -> Value {
    json!({
        "comment_id": c.id, "session_id": c.session, "batch_id": c.batch,
        "delivery": c.delivery, "revision": c.revision,
        "author": match c.author {
            Author::User => "user",
            Author::Muse => "muse",
        },
        "state": c.state.map(said), "request_id": c.request,
        "media_start_ms": c.span.map(|s| s.0), "media_end_ms": c.span.map(|s| s.1),
        "received_at": c.received, "text": c.text, "truncated": c.cut,
    })
}

pub(crate) fn report(v: &Viewing, s: Status, now: Instant) -> Report {
    let link = v.link.as_ref();
    let stopped = match s.state {
        Joint::Stopped(r) => {
            let (code, message) = reason(r);
            json!({"code":code,"message":message})
        }
        _ => Value::Null,
    };
    let latest = link.and_then(|l| l.latest.as_ref()).map(|l| {
        json!({
            "batch_id": l.batch, "kinds": kinds(&l.kinds), "state": delivery(l.state),
            "fault": l.fault.as_ref().map(fault), "started_at": l.at,
            "took_ms": l.took.map(|t| t.as_millis() as u64),
        })
    });
    let waiting = link.and_then(|l| l.waiting());
    let state = match (s.backlog.blocked, waiting) {
        (true, _) => "blocked",
        (_, Some((_, true))) => "awaiting_comment",
        (_, Some((_, false))) => "awaiting_ack",
        _ => "idle",
    };
    let d = s.dropped;
    let differences = v
        .preview
        .as_ref()
        .zip(link)
        .map(|(p, l)| p.differences(&l.header));
    let comments = link.map_or(&[][..], |l| l.comments.as_slices().0);
    let view = json!({
        "session_id": s.scope.session.as_str(),
        "media_id": s.scope.media.as_str(),
        "epoch": s.scope.epoch.0,
        "generation": s.scope.generation.0,
        "playback": s.playback,
        "state": joint(s.state),
        "stopped": stopped,
        "adapter": link.map(|l| if l.target.is_some() { "muse" } else { "mock" }),
        "target": link.and_then(|l| l.target.as_ref()),
        "header": link.map(|l| &l.header),
        "header_state": link.map(|l| match l.opened {
            Opened::Not => "not_sent",
            Opened::Sending => "sending",
            Opened::Done => "acknowledged",
        }),
        "preview_differences": differences,
        "work": link.map(|l| l.work()),
        "delivery": {
            "state": state,
            "waiting_ms": waiting.map(|(t, _)| now.duration_since(t).as_millis() as u64),
            "last": latest,
            "started": link.map_or(0, |l| l.attempts),
            "acknowledged": link.map_or(0, |l| l.acknowledged),
            "accepted": link.map_or(0, |l| l.accepted),
            "cursor": v.domain.cursor(),
            "pending": s.backlog.pending,
            "oldest_ms": s.backlog.oldest.as_millis() as u64,
            "dropped": {
                "stale": d.stale, "crowded": d.crowded, "thinned": d.thinned,
                "restarted": d.restarted, "seek": d.seek, "failed": d.failed,
                "stopped": d.stopped, "withheld": d.withheld, "speech": d.speech,
            },
        },
        "perception": {
            "position_ms": s.position.0,
            "released_ms": s.released.map(|t| t.0),
            "video": track(&s.video),
            "audio": track(&s.audio),
            "behind_s": s.behind,
        },
        "governor": {
            "level": format!("{:?}", s.level).to_lowercase(),
            "cause": s.cause.map(|c| format!("{c:?}").to_lowercase()),
            "lead_ms": s.lead.as_millis() as u64,
            "pressed": s.pressed,
            "cpu": s.sample.as_ref().and_then(|s| s.cpu),
            "memory_kib": s.sample.as_ref().and_then(|s| s.memory_kib),
            "celsius": s.sample.as_ref().and_then(|s| s.celsius),
            "services": s.services.iter().map(|s| json!({
                "name": s.name, "running": s.running, "troubled": s.troubled,
            })).collect::<Vec<_>>(),
        },
        "comments": {
            "count": link.map_or(0, |l| l.comments.len()),
            "queued": link.map_or(0, |l| l.queued()),
            "latest_id": link.and_then(|l| l.comments.back()).map(|c| c.id),
        },
    });
    let mut all = comments.to_vec();
    if let Some(l) = link {
        all.extend_from_slice(l.comments.as_slices().1);
    }
    Report {
        comments: all,
        revision: link.map_or(0, |l| l.revision),
        view,
    }
}

/// Fills in what the page of Phase 0 reads from every answer.
pub(crate) fn overlay(v: &Viewing, view: &mut Value, now: Instant) {
    let playback = v.status(now);
    let s = v.joint.status(&v.domain, playback, now);
    let link = v.link.as_ref();
    let live = link.is_some_and(|l| l.target.is_some());
    let phase = match (s.state, link.map(|l| l.opened)) {
        (Joint::Off, _) => "待機中",
        (Joint::Active, Some(Opened::Not | Opened::Sending)) => "作品情報の応答待ち",
        (Joint::Active, _) if live => "Muse 稼働中",
        (Joint::Active, _) => "モック稼働中",
        (Joint::Interrupted, _) => "シーク中",
        (Joint::Completed, _) => "鑑賞完了",
        (Joint::Stopped(Reason::Requested | Reason::Replaced), _) => "停止",
        (Joint::Stopped(_), _) => "異常停止",
    };
    view["phase"] = json!(phase);
    view["joint_available"] = json!(true);
    view["can_live"] = json!(v.offer.live);
    view["approved_side"] = json!(link.and_then(|l| l.target.as_ref()));
    let Some(l) = link else {
        return;
    };
    let error = match s.state {
        Joint::Stopped(Reason::Requested | Reason::Replaced) => None,
        Joint::Stopped(r) => Some(reason(r).1),
        _ => None,
    };
    let examined = |t: &TrackState| match t {
        TrackState::Running { examined, .. } => examined.map(|t| t.0),
        _ => None,
    };
    let ranges: Vec<_> = s.watched.iter().map(|r| [r.start.0, r.end.0]).collect();
    let open = s.released.map_or(0, |t| t.0);
    let allowed: Vec<_> = ranges
        .iter()
        .filter(|r| r[0] < open)
        .map(|r| [r[0], r[1].min(open)])
        .collect();
    let blocked = s.backlog.blocked.then_some(l.latest.as_ref());
    let comments: Vec<_> = l
        .comments
        .iter()
        // That page cannot tell who said it.
        .filter(|c| c.author == Author::Muse)
        .map(|c| {
            json!({
                "batch": c.delivery, "text": c.text,
                "media_start_ms": c.span.map(|s| s.0), "media_end_ms": c.span.map(|s| s.1),
            })
        })
        .collect();
    view["perception"] = json!({
        "start": l.header.playback.start_ms,
        "end": l.header.playback.duration_ms,
        "active": v.joint.running() || s.state == Joint::Completed && !l.closed(),
        "error": error,
        "allowed_ranges": allowed,
        "observed": ranges,
        "visual": examined(&s.video),
        "audio": examined(&s.audio),
        "queued": s.held,
        "eligible": s.candidates,
        "published": v.domain.cursor(),
        "sent": Value::Null,
        "ack": Value::Null,
        "cursor": v.domain.cursor(),
        "busy": l.waiting().is_some(),
        "uncertain": blocked.flatten().map(|l| &l.batch),
        "count": l.attempts,
        "acks": l.acknowledged,
        "lag": s.backlog.oldest.as_millis() as u64,
        "max_lag": l.lag,
        "comments": comments,
        "live": live,
        "side": l.target,
    });
}

fn refuse(r: Refusal) -> Response {
    use Refusal::*;
    let (status, code, message) = match r {
        Settings | Unavailable => (503, "unavailable", "共同鑑賞を利用できません"),
        Unknown => (404, "unknown_session", "セッションが見つかりません"),
        Busy => (409, "busy", "共同鑑賞は既に稼働中です"),
        NotReady => (409, "not_ready", "動画を再生してから開始してください"),
        Epoch => (
            409,
            "moved",
            "再生位置が変わりました。もう一度開始してください",
        ),
        Media => (
            409,
            "media",
            "動画ファイルが見つからないか、変更されています",
        ),
        Timeline => (422, "timeline", "この動画の時刻情報には対応していません"),
        Track => (400, "track", "音声トラックが不正です"),
        Overloaded => (503, "overloaded", "ホストの負荷が高いため開始できません"),
        Blocked => (
            409,
            "delivery_unknown",
            "配送結果が不明なため、このセッションでは再開できません",
        ),
        Quarantined => (
            409,
            "target_quarantined",
            "この送信先への以前の配送結果が不明なため、送信できません",
        ),
        Context(_) => (400, "context", "作品情報の入力が不正です"),
        Target => (
            400,
            "target",
            "送信先サイドチャット UUID は小文字・ハイフン付きの36文字で指定してください",
        ),
        Approval => (403, "approval", "送信先への明示的な送信承認が必要です"),
        TargetFixed => (
            409,
            "target_fixed",
            "同一セッション内で送信先は変更できません。動画を選び直してください",
        ),
        TargetBusy => (
            409,
            "target_in_flight",
            "この送信先への配送がまだ終わっていない可能性があります。しばらく待ってください",
        ),
        NotQuarantined => (
            409,
            "not_quarantined",
            "この配送による隔離はありません。状態を取得し直してください",
        ),
        NoAdapter => (403, "no_live", "このサーバーではMuseへの送信が無効です"),
        Journal => (503, "journal", "配送記録を保存できないため送信できません"),
        NotLinked => (409, "not_running", "共同鑑賞が稼働していません"),
        CommentEmpty => (400, "comment_empty", "コメントを入力してください"),
        CommentLong => (
            400,
            "comment_too_long",
            "コメントが長すぎます。500文字以内で入力してください",
        ),
        TargetMismatch => (
            409,
            "target_mismatch",
            "このセッションで承認した送信先と一致しません",
        ),
        RequestConflict => (
            409,
            "request_conflict",
            "この要求IDは別のコメントに使用済みです",
        ),
        QueueFull => (
            409,
            "comment_queue_full",
            "送信待ちのコメントが上限に達しています。しばらく待ってください",
        ),
        NotCandidate | InFlight | NoBatch => (409, "conflict", "現在の状態では実行できません"),
    };
    let status = Code::from_u16(status).unwrap_or(Code::INTERNAL_SERVER_ERROR);
    let mut body = json!({"error":message,"code":code});
    if let Context(field) = r {
        body["field"] = json!(field);
    }
    (status, Json(body)).into_response()
}
fn malformed() -> Response {
    let body = json!({"error":"要求の形式が不正です","code":"malformed"});
    (Code::BAD_REQUEST, Json(body)).into_response()
}
fn parse<T: DeserializeOwned>(p: Value) -> Result<T, Response> {
    serde_json::from_value(p).map_err(|_| malformed())
}

/// The first six fields are those of Phase 0.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Command {
    session_id: String,
    action: Action,
    epoch: Option<u64>,
    #[serde(default)]
    track: usize,
    live: Option<bool>,
    side: Option<String>,
    #[serde(default)]
    approved: bool,
    #[serde(default, deserialize_with = "nullable")]
    context: ViewingContext,
}
#[derive(Deserialize, PartialEq)]
#[serde(rename_all = "lowercase")]
enum Action {
    Start,
    Stop,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Preview {
    session_id: String,
    #[serde(default, deserialize_with = "nullable")]
    context: ViewingContext,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Content {
    session_id: String,
    work: Work,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Say {
    session_id: String,
    /// Has to be named, null for the mock.
    #[serde(deserialize_with = "Option::deserialize")]
    target: Option<String>,
    /// Chosen by the page, 32 hexadecimal digits in lower case.
    request_id: String,
    text: String,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Release {
    target: String,
    /// The delivery the user was told about.
    batch_id: String,
    /// The user knows that it may have arrived.
    acknowledged: bool,
}
pub(crate) async fn command(theater: &Theater, owner: &Owner, path: &str, p: Value) -> Response {
    let done = match path {
        "/api/joint/preview" => preview(theater, p).await,
        "/api/joint/content" => content(theater, p).await,
        "/api/joint/comment" => say(theater, p).await,
        "/api/joint/targets/release" => release(theater, p).await,
        _ => switch(theater, owner, p).await,
    };
    done.unwrap_or_else(|refusal| refusal)
}
async fn switch(theater: &Theater, owner: &Owner, p: Value) -> Result<Response, Response> {
    let c: Command = parse(p)?;
    let id = c.session_id;
    let status = if c.action == Action::Stop {
        theater.stop(&id).await.map_err(refuse)?;
        Code::OK
    } else {
        // Live without a target, or a target without live, is a mistake and never a mock.
        if c.live != Some(c.side.is_some()) {
            let missing = c.live == Some(true);
            return Err(if missing {
                refuse(Refusal::Target)
            } else {
                malformed()
            });
        }
        let join = Join {
            track: c.track,
            context: c.context,
            target: c.side,
            approved: c.approved,
            epoch: Some(c.epoch.ok_or_else(malformed)?),
        };
        theater.join(&id, join).await.map_err(refuse)?;
        Code::ACCEPTED
    };
    let view = owner.call(Operation::Read(id)).await;
    let view = view.map_err(|_| refuse(Refusal::Unknown))?;
    Ok((status, Json(view)).into_response())
}
async fn preview(theater: &Theater, p: Value) -> Result<Response, Response> {
    let p: Preview = parse(p)?;
    let header: SessionHeader = theater
        .preview(&p.session_id, p.context)
        .await
        .map_err(refuse)?;
    Ok(Json(json!({
        "header": header,
        "preliminary": true,
        "may_change": ["playback.start_ms", "playback.started_midway", "playback.rate"],
    }))
    .into_response())
}
async fn content(theater: &Theater, p: Value) -> Result<Response, Response> {
    let p: Content = parse(p)?;
    let done = theater.describe(&p.session_id, p.work).await;
    done.map_err(refuse)?;
    let report = theater.report(&p.session_id).await.map_err(refuse)?;
    Ok((Code::ACCEPTED, Json(report.view)).into_response())
}
async fn say(theater: &Theater, p: Value) -> Result<Response, Response> {
    let p: Say = parse(p)?;
    let hex = |b| matches!(b, b'0'..=b'9' | b'a'..=b'f');
    if p.request_id.len() != 32 || !p.request_id.bytes().all(hex) {
        return Err(malformed());
    }
    let made = theater.say(&p.session_id, p.target, p.request_id, p.text);
    let (made, again) = made.await.map_err(refuse)?;
    let code = if again { Code::OK } else { Code::ACCEPTED };
    let body = json!({"comment": comment(&made), "duplicate": again});
    Ok((code, Json(body)).into_response())
}
async fn release(theater: &Theater, p: Value) -> Result<Response, Response> {
    let p: Release = parse(p)?;
    if !p.acknowledged {
        let body = json!({
            "error": "以前の配送が既に届いている可能性の確認が必要です",
            "code": "acknowledgement",
        });
        return Err((Code::FORBIDDEN, Json(body)).into_response());
    }
    let done = theater.release(&p.target, &p.batch_id).await;
    done.map_err(refuse)?;
    standing(theater, &p.target).await
}
async fn standing(theater: &Theater, target: &str) -> Result<Response, Response> {
    let t = theater.target(target).await.map_err(refuse)?;
    let mut view = json!({
        "target": target, "state": "open", "journal_usable": t.usable,
        "releasable": false, "quarantine": null,
    });
    match t.standing {
        Standing::Open => {}
        Standing::UnderWay => view["state"] = json!("in_flight"),
        Standing::Quarantined(s, left) => {
            view["state"] = json!("quarantined");
            view["releasable"] = json!(t.usable && left.is_zero());
            view["quarantine"] = json!({
                "batch_id": s.batch, "session_id": s.session, "kinds": s.kinds,
                "started_at": stamp(s.at),
                "may_have_arrived": true,
                "wait_ms": left.as_millis() as u64,
            });
        }
    }
    Ok(Json(view).into_response())
}
fn stamp(ms: u64) -> Option<String> {
    let at = OffsetDateTime::from_unix_timestamp_nanos(i128::from(ms) * 1_000_000).ok()?;
    at.format(&Rfc3339).ok()
}
pub(crate) async fn target(State(app): State<App>, Path(id): Path<String>) -> Response {
    let read = async || standing(theater(&app)?, &id).await;
    read().await.unwrap_or_else(|refusal: Response| refusal)
}

fn theater(app: &App) -> Result<&Theater, Response> {
    app.theater
        .as_ref()
        .ok_or_else(|| refuse(Refusal::Unavailable))
}
pub(crate) async fn capabilities(State(app): State<App>) -> Response {
    let t = app.theater.as_ref();
    Json(json!({
        "protocol": PROTOCOL,
        "joint_available": t.is_some(),
        "adapters": {"mock": t.is_some(), "muse": t.is_some_and(|t| t.live())},
        "commentary_modes": ["lively", "natural", "reserved"],
        "commentary_styles": ["per_scene", "running"],
        "kinds": ["recording", "disc", "download", "other"],
        "limits": {
            "viewing_id": 120, "title": 120, "episode": 40, "genre": 40,
            "request_bytes": 4096, "comments": COMMENTS, "comment_chars": COMMENT,
            "user_comment_chars": UTTERANCE, "user_comment_queue": QUEUE,
        },
    }))
    .into_response()
}
pub(crate) async fn state(State(app): State<App>, Path(sid): Path<String>) -> Response {
    let read = async || {
        let report = theater(&app)?.report(&sid).await.map_err(refuse)?;
        Ok(Json(report.view).into_response())
    };
    read().await.unwrap_or_else(|refusal: Response| refusal)
}
/// Those after `after`, oldest first. Of those up to there, what changed after revision `since`.
pub(crate) async fn comments(
    State(app): State<App>,
    Path(sid): Path<String>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let read = async || {
        let number = |key| match q.get(key) {
            Some(n) => n.parse::<u64>().map(Some).map_err(|_| malformed()),
            None => Ok(None),
        };
        let after = number("after")?.unwrap_or(0);
        let since = number("since")?;
        let report = theater(&app)?.report(&sid).await.map_err(refuse)?;
        let all = report.comments;
        let changed = |c: &&Comment| {
            c.author == Author::User && c.id <= after && since.is_some_and(|n| c.revision > n)
        };
        let updates: Vec<_> = all.iter().filter(changed).map(update).collect();
        let new: Vec<_> = all.iter().filter(|c| c.id > after).map(comment).collect();
        let oldest = all.first().map_or(0, |c| c.id);
        let body = json!({
            "session_id": sid, "comments": new,
            "revision": report.revision, "updates": updates,
            // Said after `after`, and no longer kept.
            "missed": oldest.saturating_sub(after.saturating_add(1)),
            "oldest_id": all.first().map(|c| c.id), "latest_id": all.last().map(|c| c.id),
        });
        Ok(Json(body).into_response())
    };
    read().await.unwrap_or_else(|refusal: Response| refusal)
}
fn entry(e: &Entry) -> Value {
    let (kind, detail) = match &e.note {
        Note::Started => ("started", Value::Null),
        Note::Level(c) => ("level", json!(format!("{c:?}"))),
        Note::Lead(ms) => ("lead", json!(ms)),
        Note::Pressure(on, _) => ("pressure", json!(on)),
        Note::Again(why) => ("again", json!(format!("{why:?}").to_lowercase())),
        Note::Backend(b) => ("backend", json!(format!("{b:?}").to_lowercase())),
        // The message of a decoder may name files, so it stays here.
        Note::Failed(t, _) => ("failed", json!(format!("{t:?}").to_lowercase())),
        Note::Delivery(d) => ("delivery", json!(delivery(*d))),
        Note::Stopped(r) => ("stopped", json!(reason(*r).0)),
    };
    json!({"at_ms": e.at.as_millis() as u64, "kind": kind, "detail": detail})
}
pub(crate) async fn diagnostics(State(app): State<App>, Path(sid): Path<String>) -> Response {
    let read = async || {
        let notes = theater(&app)?.notes(&sid).await.map_err(refuse)?;
        let list: Vec<_> = notes.iter().map(entry).collect();
        Ok(Json(json!({"session_id":sid,"entries":list})).into_response())
    };
    read().await.unwrap_or_else(|refusal: Response| refusal)
}
