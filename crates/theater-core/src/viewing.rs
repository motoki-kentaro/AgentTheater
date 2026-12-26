use crate::{
    delivery::{Link, SessionHeader},
    joint::{Joint, Moved, State},
};
use axum::http::StatusCode as Code;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::time::{Duration, Instant};
use theater_domain::{Epoch, Generation, MediaId, MediaMs, Observed, Scope, Session, SessionId};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Packet {
    session_id: String,
    media_id: String,
    sequence_number: u64,
    pub playback_epoch: u64,
    event_type: String,
    pub current_time_ms: u64,
    pub duration_ms: u64,
    pub playback_rate: f64,
    paused: bool,
    pub seeking: bool,
    client_monotonic_time_ms: u64,
    played_from_ms: Option<u64>,
}
/// From the first notification that playback runs again.
struct Resume {
    /// Where it rested.
    from: u64,
    /// How far the clock moved without being played.
    jump: u64,
    client: u64,
    at: Instant,
}
/// The highest rate of the playback that is still inside the withheld part.
struct Pace {
    rate: f64,
    /// Played at a lower rate since, in real milliseconds.
    slower: f64,
}
/// What this server can do at all.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct Offer {
    pub joint: bool,
    pub live: bool,
}
pub(crate) struct Viewing {
    pub domain: Session,
    pub joint: Joint,
    /// Delivery to the companion. Stays when the joint viewing is stopped.
    pub link: Option<Link>,
    /// The header shown last before the start.
    pub preview: Option<SessionHeader>,
    pub offer: Offer,
    pub meta: Value,
    state: String,
    pub at: Instant,
    pub last: Option<Packet>,
    /// Position the player reported first. Shows where its clock begins.
    pub first: Option<MediaMs>,
    /// Where playback paused or a seek ended, until it plays again.
    rest: Option<u64>,
    /// A resume whose first part is not proven to be watched yet.
    resume: Option<Resume>,
    /// Real time by which publication stays behind what counts as watched.
    hold: Duration,
    pace: Pace,
    received: Option<String>,
}
impl Viewing {
    pub fn new(mid: String, meta: Value, hold: Duration, now: Instant) -> Result<Self, Code> {
        let sid = theater_media::opaque::<16>().map_err(|_| Code::INTERNAL_SERVER_ERROR)?;
        let scope = Scope {
            media: MediaId::new(mid).ok_or(Code::BAD_REQUEST)?,
            session: SessionId::new(sid).unwrap(),
            epoch: Epoch(0),
            generation: Generation(0),
        };
        let mut domain = Session::new(scope.clone());
        // Closed until playback opens it.
        domain
            .release(&scope, MediaMs(0))
            .map_err(|_| Code::INTERNAL_SERVER_ERROR)?;
        Ok(Self {
            domain,
            joint: Joint::default(),
            link: None,
            preview: None,
            offer: Offer::default(),
            meta,
            state: "created".into(),
            at: now,
            last: None,
            first: None,
            rest: None,
            resume: None,
            hold,
            pace: Pace {
                rate: 0.,
                slower: 0.,
            },
            received: None,
        })
    }
    pub fn status(&self, now: Instant) -> &str {
        if now.duration_since(self.at).as_secs_f64() > 3.0 {
            "disconnected"
        } else {
            &self.state
        }
    }
    pub fn view(&self, now: Instant) -> Value {
        let playback = self.domain.playback();
        let scope = playback.scope();
        let watched: Vec<_> = playback
            .watched()
            .iter()
            .map(|r| [r.start.0, r.end.0])
            .collect();
        let mut view = json!({
            "session_id": scope.session.as_str(),
            "media_id": scope.media.as_str(),
            "last": self.last.as_ref().map_or_else(|| json!({}), |p| json!(p)),
            "received": self.received,
            "state": self.status(now),
            "watched": watched,
            "media_name": self.meta["name"],
            "media_dir": self.meta["rel_dir"],
            "audio_tracks": self.meta["audio_tracks"],
            "generation": scope.generation.0,
            "phase": "共同鑑賞は未実装（R2）",
            "perception": null,
            "can_live": false,
            "approved_side": null,
            "live_limit_reached": false,
            "joint_available": false
        });
        if self.offer.joint {
            crate::delivery::overlay(self, &mut view, now);
        }
        view
    }
    pub fn update(&mut self, p: Packet, now: Instant) -> Result<(), Code> {
        let scope = self.domain.playback().scope().clone();
        let event = p.event_type.as_str();
        let t = p.current_time_ms;
        let rate = p.playback_rate;
        let epoch = Epoch(p.playback_epoch);
        if p.session_id != scope.session.as_str()
            || p.media_id != scope.media.as_str()
            || !matches!(
                event,
                "loaded"
                    | "play"
                    | "playing"
                    | "pause"
                    | "heartbeat"
                    | "seeking"
                    | "seeked"
                    | "waiting"
                    | "stalled"
                    | "ratechange"
                    | "ended"
                    | "error"
                    | "disconnected"
            )
            || [
                t,
                p.duration_ms,
                p.sequence_number,
                p.playback_epoch,
                p.client_monotonic_time_ms,
                p.played_from_ms.unwrap_or(0),
            ]
            .iter()
            .any(|n| *n > 9_007_199_254_740_991)
            || !(rate > 0. && rate <= 16.)
            || (p.duration_ms != 0 && t > p.duration_ms)
        {
            return Err(Code::BAD_REQUEST);
        }
        let prev = self.last.as_ref();
        let seq = prev.map_or(0, |v| v.sequence_number);
        let client = prev.map_or(0, |v| v.client_monotonic_time_ms);
        if p.sequence_number <= seq
            || epoch < scope.epoch
            || p.client_monotonic_time_ms < client
            || (event == "seeking" && epoch == scope.epoch)
        {
            return Err(Code::CONFLICT);
        }
        let state = self.status(now).to_owned();
        let dt = p.client_monotonic_time_ms - client;
        let elapsed = now.duration_since(self.at).as_secs_f64() * 1000.;
        // Up to where events may become public after this notification.
        let mut open = None;
        // Only the immediately preceding pair can establish a watched span.
        // A gap advances the telemetry anchor without joining across the gap.
        if epoch > scope.epoch {
            self.domain.seek(epoch).map_err(|_| Code::CONFLICT)?;
            self.joint.interrupt(&self.domain);
            if let (Some(link), Some(last)) = (self.link.as_mut(), prev) {
                link.jumped(last.current_time_ms);
            }
            self.resume = None;
        } else if let Some(last) = prev {
            let resting = matches!(state.as_str(), "pause" | "play" | "seeked");
            let adjacent = (p.sequence_number == seq + 1
                // "play" and "playing" leave within a millisecond and may arrive reversed.
                || p.sequence_number == seq + 2 && event == "playing" && state == "pause")
                && elapsed <= 1500.
                && dt <= 1500
                && rate == last.playback_rate
                && !p.seeking;
            let moved = t.checked_sub(last.current_time_ms);
            let run = adjacent
                && state == "playing"
                && matches!(event, "heartbeat" | "pause" | "ended")
                && (!p.paused || matches!(event, "pause" | "ended"));
            // Leaving a rest is a change of state and proves nothing about what was shown.
            // Chromium pauses with an older clock than it resumes with, measured up to 155 ms
            // times the rate. The clock may move at "play", at "playing" or at both.
            let jump = self
                .rest
                .and_then(|rest| t.checked_sub(rest))
                .filter(|jump| {
                    adjacent
                        && resting
                        && !p.paused
                        && (matches!(event, "play" | "playing")
                            || event == "heartbeat" && state != "pause")
                        && *jump as f64 <= 200. * rate
                });
            if let Some(jump) = jump {
                let r = self.resume.get_or_insert(Resume {
                    from: t - jump,
                    jump,
                    client: p.client_monotonic_time_ms,
                    at: now,
                });
                r.jump = jump;
            } else if run
                && dt >= 1
                && moved
                    .is_some_and(|m| m > 0 && m as f64 <= (dt as f64).min(elapsed) * rate + 150.)
                && p.played_from_ms.is_some_and(|a| a <= last.current_time_ms)
            {
                let mut start = Some(last.current_time_ms);
                if let Some(r) = self.resume.take() {
                    let client = (p.client_monotonic_time_ms - r.client) as f64;
                    let server = now.duration_since(r.at).as_secs_f64() * 1000.;
                    let played = client.min(server) * rate;
                    // The part jumped over reaches the screen only after the resume. It counts
                    // as watched once playback since then covers it under the rule above.
                    if played >= r.jump as f64
                        && (t - r.from) as f64 <= played + 150.
                        && p.played_from_ms.is_some_and(|a| a <= r.from)
                    {
                        start = Some(r.from);
                    } else if played < r.jump as f64 && event == "heartbeat" {
                        self.resume = Some(r);
                        start = None;
                    }
                }
                if let Some(start) = start {
                    let span = Observed {
                        start: MediaMs(start),
                        end: MediaMs(t),
                    };
                    self.domain
                        .observe(&scope, span)
                        .map_err(|_| Code::CONFLICT)?;
                    self.joint.watched(&mut self.domain, span, now);
                }
                // The end of what is watched may not be on the screen yet. Only playback that
                // follows opens it. Resting at a pause or at the end does not: neither the
                // position nor the time tells what was shown.
                let hold = self.hold.as_secs_f64() * 1000.;
                if rate >= self.pace.rate {
                    self.pace = Pace { rate, slower: 0. };
                } else {
                    self.pace.slower += (dt as f64).min(elapsed);
                    if self.pace.slower >= hold {
                        self.pace = Pace { rate, slower: 0. };
                    }
                }
                let back = (hold * self.pace.rate).ceil() as u64;
                open = t.checked_sub(back);
            } else if !(adjacent
                && state == "playing"
                && !p.paused
                && matches!(event, "heartbeat" | "playing")
                && moved == Some(0))
            {
                self.resume = None;
            }
        }
        self.state = match event {
            "error" | "ended" | "disconnected" | "waiting" | "stalled" => event,
            "heartbeat" if matches!(state.as_str(), "ended" | "error" | "waiting" | "stalled") => {
                &state
            }
            _ if p.seeking || event == "seeking" => "seeking",
            _ if p.paused || event == "pause" => "pause",
            "heartbeat" | "ratechange" if matches!(state.as_str(), "disconnected" | "created") => {
                "unknown"
            }
            // The end of the seek was overtaken by this notification.
            "heartbeat" | "ratechange" if state == "seeking" => "seeked",
            "heartbeat" | "ratechange" => &state,
            _ => event,
        }
        .to_owned();
        self.rest = match self.state.as_str() {
            "pause" if p.paused => Some(t),
            "seeked" if event == "seeked" || state != "seeked" => Some(t),
            // A move that was not accepted as a resume cannot be claimed by a later one.
            "pause" | "play" | "seeked" => {
                self.rest.filter(|rest| *rest == t || self.resume.is_some())
            }
            _ => None,
        };
        // The seek is over wherever the player reports a position again.
        if !p.seeking && !matches!(self.state.as_str(), "seeking" | "error" | "disconnected") {
            if let Some(link) = self.link.as_mut()
                && self.joint.state == State::Interrupted
            {
                link.landed(t);
            }
            self.joint.resume(&mut self.domain, MediaMs(t), now);
        }
        if let Some(open) = open {
            let scope = self.domain.playback().scope().clone();
            self.domain
                .release(&scope, MediaMs(open))
                .map_err(|_| Code::CONFLICT)?;
        }
        self.joint.moved(
            &mut self.domain,
            Moved {
                position: MediaMs(t),
                rate,
                ended: self.state == "ended",
                pending: self.resume.is_some(),
            },
        );
        // Before the metadata is there, heartbeats report position 0 of an unknown length.
        if p.duration_ms > 0 && matches!(event, "loaded" | "play" | "playing") {
            self.first.get_or_insert(MediaMs(t));
        }
        if let Some(link) = self.link.as_mut()
            && matches!(self.state.as_str(), "playing" | "pause")
        {
            link.played(rate, self.state == "pause", t);
        }
        self.last = Some(p);
        self.at = now;
        self.received = OffsetDateTime::now_utc().format(&Rfc3339).ok();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn packet(v: &Viewing, seq: u64, millis: u64, event: &str) -> Packet {
        Packet {
            session_id: v.domain.playback().scope().session.as_str().into(),
            media_id: "m1".into(),
            sequence_number: seq,
            playback_epoch: 0,
            event_type: event.into(),
            current_time_ms: millis,
            duration_ms: 10000,
            playback_rate: 1.,
            paused: matches!(event, "pause" | "ended"),
            seeking: event == "seeking",
            client_monotonic_time_ms: millis,
            played_from_ms: Some(0),
        }
    }
    const HOLD: Duration = Duration::from_millis(500);
    fn start() -> (Viewing, Instant) {
        let now = Instant::now();
        let mut v = Viewing::new("m1".into(), json!({}), HOLD, now).unwrap();
        v.update(packet(&v, 1, 0, "playing"), now).unwrap();
        (v, now)
    }

    #[test]
    fn both_clocks_and_played_required() {
        for (server, client, from, t) in [
            (1501, 500, Some(0), 500),
            (500, 1501, Some(0), 500),
            (500, 0, Some(0), 100),
            (50, 500, Some(0), 201),
            (500, 50, Some(0), 201),
            (500, 500, None, 500),
            (500, 500, Some(1), 500),
            (500, 500, Some(0), 651),
        ] {
            let (mut v, now) = start();
            let mut p = packet(&v, 2, t, "heartbeat");
            p.client_monotonic_time_ms = client;
            p.played_from_ms = from;
            v.update(p, now + Duration::from_millis(server)).unwrap();
            assert!(v.domain.playback().watched().is_empty());
        }
    }
    #[test]
    fn disconnect_requires_new_playing() {
        let (mut v, now) = start();
        assert_eq!(v.status(now + Duration::from_secs(3)), "playing");
        let later = now + Duration::from_millis(3001);
        assert_eq!(v.status(later), "disconnected");
        v.update(packet(&v, 2, 500, "heartbeat"), later).unwrap();
        v.update(
            packet(&v, 3, 1000, "heartbeat"),
            later + Duration::from_millis(500),
        )
        .unwrap();
        assert!(v.domain.playback().watched().is_empty());
        assert_eq!(v.state, "unknown");
    }
    #[test]
    fn rate_changes_and_pause() {
        let (mut v, now) = start();
        for (seq, event, t, clock) in [
            (2, "heartbeat", 500, 500),
            (3, "ratechange", 600, 600),
            (4, "heartbeat", 1600, 1100),
            (5, "pause", 1800, 1200),
            (6, "heartbeat", 2000, 1300),
        ] {
            let mut p = packet(&v, seq, t, event);
            p.playback_rate = 2.;
            p.client_monotonic_time_ms = clock;
            v.update(p, now + Duration::from_millis(clock)).unwrap();
        }
        assert_eq!(v.view(now)["watched"], json!([[600, 1800]]));
    }
    fn spans(v: &Viewing) -> Vec<(u64, u64)> {
        let watched = v.domain.playback().watched();
        watched.iter().map(|r| (r.start.0, r.end.0)).collect()
    }
    #[test]
    fn a_resume_is_watched_only_after_it_was_played() {
        for (jump, rate, from, wait, joined) in [
            (0, 1., Some(0), 500, true),
            (140, 1., Some(0), 500, true),
            // Tolerated as a change of state, but never covered by what is played later. The
            // allowance of a watched span does not grow with the rate.
            (190, 1., Some(0), 500, false),
            (280, 2., Some(0), 500, false),
            // Not even that.
            (201, 1., Some(0), 500, false),
            (140, 1., Some(501), 500, false),
            (140, 1., Some(0), 1501, false),
        ] {
            let (mut v, now) = start();
            let mut send = |seq, t, clock, event: &str, from| {
                let mut p = packet(&v, seq, t, event);
                (p.playback_rate, p.client_monotonic_time_ms) = (rate, clock);
                p.played_from_ms = from;
                v.update(p, now + Duration::from_millis(clock)).unwrap();
                spans(&v)
            };
            let step = 200 * rate as u64;
            send(2, 0, 0, "playing", Some(0));
            let paused = vec![(0, 500)];
            assert_eq!(send(3, 500, 500, "pause", Some(0)), paused);
            // The notifications of the resume prove nothing, whatever they claim.
            let (t, clock) = (500 + jump, 500 + wait);
            assert_eq!(send(4, t, clock, "play", from), paused);
            assert_eq!(send(5, t, clock, "playing", from), paused);
            let after = send(6, t + step, clock + 200, "heartbeat", from);
            let expected = if joined {
                vec![(0, t + step)]
            } else {
                vec![(0, 500), (t, t + step)]
            };
            assert_eq!(after, expected, "{jump} {rate} {from:?} {wait}");
        }
    }
    #[test]
    fn a_resume_waits_until_the_jump_was_played() {
        let run = |last: &str| {
            let (mut v, now) = start();
            let mut seq = 1;
            let mut send = |t, clock, event: &str| {
                seq += 1;
                let mut p = packet(&v, seq, t, event);
                p.client_monotonic_time_ms = clock;
                v.update(p, now + Duration::from_millis(clock)).unwrap();
                spans(&v)
            };
            send(500, 500, "pause");
            send(640, 1000, "play");
            send(640, 1001, "playing");
            assert_eq!(send(640, 1001, "heartbeat"), [(0, 500)]);
            assert_eq!(send(660, 1020, "heartbeat"), [(0, 500)]);
            send(1100, 1460, last)
        };
        assert_eq!(run("heartbeat"), [(0, 1100)]);
        assert_eq!(run("pause"), [(0, 1100)]);
        // Interrupted first, the jump stays unproven.
        assert_eq!(run("waiting"), [(0, 500)]);
    }
    #[test]
    fn a_seek_starts_a_new_watched_span() {
        let (mut v, now) = start();
        let mut send = |seq, t, clock, event: &str| {
            let mut p = packet(&v, seq, t, event);
            p.playback_epoch = u64::from(seq > 2);
            p.client_monotonic_time_ms = clock;
            p.played_from_ms = Some(if seq > 2 { 5000 } else { 0 });
            v.update(p, now + Duration::from_millis(clock)).unwrap();
            (v.state.clone(), spans(&v))
        };
        assert_eq!(send(2, 500, 500, "heartbeat").1, [(0, 500)]);
        assert_eq!(send(3, 5000, 510, "seeking"), ("seeking".into(), vec![]));
        assert_eq!(send(4, 5001, 520, "seeked"), ("seeked".into(), vec![]));
        assert_eq!(send(5, 5003, 521, "playing").1, []);
        assert_eq!(send(6, 5400, 921, "heartbeat").1, [(5001, 5400)]);
    }
    #[test]
    fn a_resume_may_move_in_steps_up_to_one_limit() {
        for (steps, joined) in [
            (vec![("play", 0), ("playing", 1)], true),
            (
                vec![("play", 120), ("heartbeat", 121), ("playing", 140)],
                true,
            ),
            (vec![("play", 120), ("playing", 201)], false),
            (vec![("waiting", 0), ("play", 0), ("playing", 1)], false),
        ] {
            let (mut v, now) = start();
            let mut seq = 1;
            let mut send = |t, clock, event: &str| {
                seq += 1;
                let mut p = packet(&v, seq, t, event);
                p.client_monotonic_time_ms = clock;
                v.update(p, now + Duration::from_millis(clock)).unwrap();
            };
            send(500, 500, "pause");
            for (event, jump) in &steps {
                send(500 + jump, 1000, event);
            }
            send(900, 1400, "heartbeat");
            let spans = v.domain.playback().watched().len();
            assert_eq!(spans == 1, joined, "{steps:?}");
        }
    }
    #[test]
    fn a_resume_survives_reversed_arrival() {
        for (seq, event, t, joined) in [
            (4, "playing", 640, true),
            (5, "playing", 640, false),
            (4, "playing", 701, false),
            (4, "play", 640, false),
        ] {
            let (mut v, now) = start();
            let mut send = |seq, t, clock, event: &str| {
                let mut p = packet(&v, seq, t, event);
                p.client_monotonic_time_ms = clock;
                v.update(p, now + Duration::from_millis(clock))
            };
            send(2, 500, 500, "pause").unwrap();
            send(seq, t, 1001, event).unwrap();
            // The overtaken notification is refused as before.
            assert!(send(3, 640, 1000, "play").is_err());
            send(seq + 1, 900, 1400, "heartbeat").unwrap();
            assert_eq!(v.domain.playback().watched()[0].start, MediaMs(0));
            let gap = v.domain.playback().watched().len() > 1
                || v.domain.playback().watched()[0].end < MediaMs(640);
            assert_eq!(gap, !joined, "{seq} {event} {t}");
        }
    }
    /// Sends (event, position, clock, rate) and lists up to where events may be public.
    fn opened(steps: &[(&str, u64, u64, f64)]) -> Vec<u64> {
        let (mut v, now) = start();
        steps
            .iter()
            .enumerate()
            .map(|(i, &(event, t, clock, rate))| {
                let mut p = packet(&v, i as u64 + 2, t, event);
                (p.client_monotonic_time_ms, p.playback_rate) = (clock, rate);
                p.playback_epoch = v.domain.playback().scope().epoch.0;
                if event == "seeking" {
                    p.playback_epoch += 1;
                }
                // The player calls itself paused after its end as well.
                p.paused |= v.state == "ended" || event == "heartbeat" && v.state == "pause";
                v.update(p, now + Duration::from_millis(clock)).unwrap();
                v.domain.playback().released().unwrap().0
            })
            .collect()
    }
    #[test]
    fn publication_stays_behind_the_player() {
        let beat = "heartbeat";
        assert_eq!(
            opened(&[
                (beat, 400, 400, 1.),
                (beat, 501, 501, 1.),
                (beat, 1000, 1000, 1.),
                // Standing still while playing is no playback.
                (beat, 1000, 1500, 1.),
                (beat, 1000, 2500, 1.),
            ]),
            [0, 1, 500, 500, 500]
        );
        // Five hundred milliseconds of real time are a second of film at double rate, and
        // still are right after the rate went down.
        assert_eq!(
            opened(&[
                ("ratechange", 0, 0, 2.),
                (beat, 1000, 500, 2.),
                (beat, 2000, 1000, 2.),
                ("ratechange", 2000, 1000, 1.),
                (beat, 2400, 1400, 1.),
                (beat, 2499, 1499, 1.),
                (beat, 2500, 1500, 1.),
                (beat, 2700, 1700, 1.),
            ]),
            [0, 0, 1000, 1000, 1400, 1499, 2000, 2200]
        );
        assert_eq!(
            opened(&[
                ("ratechange", 0, 0, 0.5),
                (beat, 250, 500, 0.5),
                (beat, 500, 1000, 0.5),
            ]),
            // The start of the test played at rate 1, but nothing was watched at it.
            [0, 0, 250]
        );
    }
    #[test]
    fn rest_opens_nothing_and_playback_does() {
        let beat = "heartbeat";
        for end in ["pause", "ended"] {
            // The clock of the player steps back when it pauses. However often and long it
            // reports the same place, that is no word about the picture.
            let mut steps = vec![(beat, 1000, 1000, 1.), (end, 900, 1010, 1.)];
            steps.extend((1..200).map(|n| (beat, 900, 1010 + n * 500, 1.)));
            assert!(opened(&steps).iter().all(|t| *t == 500), "{end}");
        }
        // The pause does not count as playback after it either.
        assert_eq!(
            opened(&[
                (beat, 1000, 1000, 1.),
                ("pause", 1000, 1010, 1.),
                (beat, 1000, 5000, 1.),
                ("play", 1000, 5400, 1.),
                ("playing", 1000, 5401, 1.),
                (beat, 1200, 5601, 1.),
                (beat, 1700, 6101, 1.),
            ]),
            [500, 500, 500, 500, 500, 700, 1200]
        );
        // After a seek everything is closed again.
        let mut v = opened(&[
            (beat, 1000, 1000, 1.),
            ("seeking", 5000, 1100, 1.),
            ("seeked", 5000, 1110, 1.),
            ("playing", 5000, 1120, 1.),
            (beat, 5400, 1520, 1.),
            (beat, 5900, 2020, 1.),
        ]);
        assert_eq!(v.split_off(1), [0, 0, 0, 4900, 5400]);
    }
    #[test]
    fn the_first_position_needs_metadata() {
        let now = Instant::now();
        let mut v = Viewing::new("m1".into(), json!({}), HOLD, now).unwrap();
        let mut early = packet(&v, 1, 0, "heartbeat");
        early.duration_ms = 0;
        v.update(early, now).unwrap();
        assert_eq!(v.first, None);
        v.update(packet(&v, 2, 2000, "loaded"), now).unwrap();
        v.update(packet(&v, 3, 2500, "playing"), now).unwrap();
        assert_eq!(v.first, Some(MediaMs(2000)));
    }
    #[test]
    fn stalls_do_not_prove_playback() {
        for event in [
            "waiting",
            "stalled",
            "disconnected",
            "error",
            "play",
            "seeking",
        ] {
            let (mut v, now) = start();
            let mut p = packet(&v, 2, 100, event);
            p.playback_epoch = u64::from(event == "seeking");
            let mut next = packet(&v, 3, 200, "heartbeat");
            next.playback_epoch = p.playback_epoch;
            v.update(p, now + Duration::from_millis(100)).unwrap();
            v.update(next, now + Duration::from_millis(200)).unwrap();
            assert!(v.domain.playback().watched().is_empty());
        }
    }
    #[test]
    fn invalid_packet_cannot_advance_anchor() {
        let (mut v, now) = start();
        for rate in [0., -1., 17., f64::NAN] {
            let mut p = packet(&v, 2, 500, "heartbeat");
            p.playback_rate = rate;
            assert_eq!(v.update(p, now), Err(Code::BAD_REQUEST));
        }
        assert_eq!(
            v.update(packet(&v, 2, 500, "seeking"), now),
            Err(Code::CONFLICT)
        );
        v.update(
            packet(&v, 2, 500, "ended"),
            now + Duration::from_millis(500),
        )
        .unwrap();
        assert_eq!(v.view(now)["watched"], json!([[0, 500]]));
    }
}
