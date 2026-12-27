use theater_domain::{Delivery::*, Progress::Through, Track::*, *};

fn scope() -> Scope {
    Scope {
        media: MediaId::new("m1").unwrap(),
        session: SessionId::new("s1").unwrap(),
        epoch: Epoch(1),
        generation: Generation(2),
    }
}
fn id(s: &str) -> EventId {
    EventId::new(s).unwrap()
}
fn batch(s: &str) -> BatchId {
    BatchId::new(s).unwrap()
}
fn span(a: u64, b: u64) -> Observed {
    Observed {
        start: MediaMs(a),
        end: MediaMs(b),
    }
}
fn event(name: &str, track: Track) -> Event {
    Event {
        id: id(name),
        scope: scope(),
        complete: true,
        dependency: Dependency {
            from: MediaMs(10),
            start: MediaMs(30),
            end: MediaMs(100),
            required_until: MediaMs(105),
        },
        content: match track {
            Video => Content::Frame { pts: 90 },
            Audio => Content::Speech {
                text: "声".into(),
                provisional: false,
            },
        },
    }
}
fn ready() -> Session {
    let mut s = Session::new(scope());
    s.observe(&scope(), span(10, 105)).unwrap();
    for (name, t) in [("a", Audio), ("v", Video)] {
        s.report(&scope(), t, Through(MediaMs(105))).unwrap();
        s.register(event(name, t)).unwrap();
    }
    s
}
#[test]
fn ids_reject_empty_and_header_injection() {
    assert!(MediaId::new("").is_none());
    assert!(BatchId::new("a\nACK").is_none());
    assert!(SessionId::new(" ").is_none());
}
#[test]
fn merge_out_of_order_and_adjacent() {
    let mut p = Playback::new(scope());
    for r in [
        span(90, 105),
        span(5, 20),
        span(20, 50),
        span(12, 100),
        span(30, 31),
    ] {
        p.observe(&scope(), r).unwrap();
    }
    assert_eq!(p.watched(), [span(5, 105)]);
    for r in [span(1, 1), span(5, 2)] {
        assert!(p.observe(&scope(), r).is_err());
    }
}
#[test]
fn holes_and_context_never_inferred() {
    for ranges in [
        vec![],
        vec![span(10, 104)],
        vec![span(11, 105)],
        vec![span(0, 20), span(21, 200)],
    ] {
        let mut p = Playback::new(scope());
        for r in ranges {
            p.observe(&scope(), r).unwrap();
        }
        for t in [Video, Audio] {
            p.report(&scope(), t, Through(MediaMs(500))).unwrap();
            assert!(!p.allows(&event("x", t), Pending));
        }
    }
}
#[test]
fn invalid_dependencies() {
    let s = ready();
    for (a, b, c, d) in [(31, 30, 100, 105), (10, 100, 30, 105), (10, 30, 100, 99)] {
        let mut e = event("x", Video);
        e.dependency = Dependency {
            from: MediaMs(a),
            start: MediaMs(b),
            end: MediaMs(c),
            required_until: MediaMs(d),
        };
        assert!(!s.playback().allows(&e, Pending));
    }
}
#[test]
fn independent_progress_and_exact_boundary() {
    let mut p = Playback::new(scope());
    p.observe(&scope(), span(10, 105)).unwrap();
    for t in [Video, Audio] {
        assert!(!p.allows(&event("x", t), Pending));
        p.report(&scope(), t, Through(MediaMs(104))).unwrap();
        assert!(!p.allows(&event("x", t), Pending));
        p.report(&scope(), t, Through(MediaMs(105))).unwrap();
        assert!(p.allows(&event("x", t), Pending));
    }
}
#[test]
fn regression_and_failure() {
    let mut s = ready();
    for next in [Through(MediaMs(1)), Progress::Pending] {
        assert_eq!(
            s.report(&scope(), Audio, next),
            Err(PlaybackError::Regression)
        );
    }
    assert_eq!(s.playback().progress(Audio), Through(MediaMs(105)));
    s.report(&scope(), Audio, Progress::Failed).unwrap();
    assert!(s.report(&scope(), Audio, Through(MediaMs(120))).is_err());
    assert!(s.eligible(&id("a")).is_none());
    assert!(s.eligible(&id("v")).is_some());
}
#[test]
fn incomplete_and_provisional() {
    let s = ready();
    let mut e = event("x", Audio);
    e.complete = false;
    assert!(!s.playback().allows(&e, Pending));
    e.complete = true;
    for (text, provisional) in [("声", true), (" ", false)] {
        e.content = Content::Speech {
            text: text.into(),
            provisional,
        };
        assert!(!s.playback().allows(&e, Pending));
    }
}
#[test]
fn all_identity_fields_required() {
    let s = ready();
    for mismatch in [
        Scope {
            media: MediaId::new("m2").unwrap(),
            ..scope()
        },
        Scope {
            session: SessionId::new("s2").unwrap(),
            ..scope()
        },
        Scope {
            epoch: Epoch(2),
            ..scope()
        },
        Scope {
            generation: Generation(3),
            ..scope()
        },
    ] {
        let mut e = event("x", Video);
        e.scope = mismatch;
        assert!(!s.playback().allows(&e, Pending));
    }
}
#[test]
fn seek_invalidates_telemetry_workers_and_prepared_batches() {
    let mut s = ready();
    s.seek(Epoch(2)).unwrap();
    assert!(s.seek(Epoch(1)).is_err());
    assert!(s.playback().watched().is_empty());
    assert!(s.observe(&scope(), span(0, 200)).is_err());
    assert!(s.report(&scope(), Video, Through(MediaMs(105))).is_err());
    assert!(s.register(event("v", Video)).is_err());
    let new = s.playback().scope().clone();
    s.observe(&new, span(0, 200)).unwrap();
    s.report(&new, Video, Through(MediaMs(105))).unwrap();
    s.register(Event {
        scope: new,
        ..event("v", Video)
    })
    .unwrap();
    assert!(s.begin(&scope(), batch("old"), vec![id("v")]).is_err());
}
#[test]
fn generation_keeps_holes_resets_progress() {
    let mut s = ready();
    s.observe(&scope(), span(110, 130)).unwrap();
    s.restart_analysis(Generation(3)).unwrap();
    assert!(s.restart_analysis(Generation(3)).is_err());
    assert_eq!(s.playback().watched(), [span(10, 105), span(110, 130)]);
    for t in [Audio, Video] {
        assert_eq!(s.playback().progress(t), Progress::Pending);
    }
    assert!(s.register(event("a", Audio)).is_err());
}
#[test]
fn only_pending_passes() {
    for state in [Sending, Acknowledged, Delivery::Failed, Unknown, Discarded] {
        assert!(!ready().playback().allows(&event("x", Video), state));
    }
}
#[test]
fn atomic_recheck_before_dispatch() {
    let mut s = ready();
    assert!(s.eligible(&id("a")).is_some());
    s.report(&scope(), Audio, Progress::Failed).unwrap();
    for ids in [vec![], vec![id("v"), id("v")], vec![id("v"), id("a")]] {
        assert!(s.begin(&scope(), batch("b"), ids).is_err());
        assert_eq!(s.state(&id("v")), Some(Pending));
    }
    s.begin(&scope(), batch("b"), vec![id("v")]).unwrap();
}
#[test]
fn single_flight_and_callback_identity() {
    let mut s = ready();
    s.begin(&scope(), batch("b"), vec![id("v")]).unwrap();
    assert_eq!(
        s.begin(&scope(), batch("c"), vec![id("a")]),
        Err(DispatchError::Busy)
    );
    assert_eq!(
        s.finish(&batch("c"), Outcome::NotSent),
        Err(DispatchError::WrongBatch)
    );
    assert_eq!(s.state(&id("v")), Some(Sending));
    assert!(s.discard(&id("v")).is_err());
}
#[test]
fn ack_advances_once_and_prevents_replay() {
    let mut s = ready();
    let receipt = s
        .begin(&scope(), batch("b"), vec![id("v"), id("a")])
        .unwrap();
    assert_eq!(receipt.header(), "ACK b 2");
    assert_eq!(
        s.finish(&batch("b"), Outcome::Reply("ACK b 2\r\nわあ！")),
        Ok(Acknowledged)
    );
    assert_eq!(s.cursor(), 2);
    assert!(s.finish(&batch("b"), Outcome::Reply("ACK b 2")).is_err());
    for name in ["v", "a"] {
        assert_eq!(s.state(&id(name)), Some(Acknowledged));
        assert!(s.begin(&scope(), batch("c"), vec![id(name)]).is_err());
    }
    s.register(event("z", Video)).unwrap();
    assert!(s.begin(&scope(), batch("b"), vec![id("z")]).is_err());
    assert_eq!(
        s.begin(&scope(), batch("c"), vec![id("z")]).unwrap().last,
        3
    );
}
#[test]
fn mismatched_or_uncertain_stops_delivery() {
    for outcome in [
        Outcome::Uncertain,
        Outcome::Reply(""),
        Outcome::Reply("ACK other 1"),
        Outcome::Reply("ACK b 2"),
        Outcome::Reply("ACK b 1\n ACK x 2"),
    ] {
        let mut s = ready();
        s.begin(&scope(), batch("b"), vec![id("v")]).unwrap();
        assert_eq!(s.finish(&batch("b"), outcome), Ok(Unknown));
        assert!(s.blocked());
        assert_eq!(s.cursor(), 0);
        assert_eq!(s.state(&id("v")), Some(Unknown));
        for name in ["v", "a"] {
            assert_eq!(
                s.begin(&scope(), batch("c"), vec![id(name)]),
                Err(DispatchError::Blocked)
            );
        }
    }
}
#[test]
fn failed_and_discarded_are_terminal() {
    let mut s = ready();
    assert!(s.finish(&batch("b"), Outcome::NotSent).is_err());
    s.begin(&scope(), batch("b"), vec![id("v")]).unwrap();
    assert_eq!(
        s.finish(&batch("b"), Outcome::NotSent),
        Ok(Delivery::Failed)
    );
    assert_eq!(s.cursor(), 0);
    s.discard(&id("a")).unwrap();
    assert_eq!(s.state(&id("a")), Some(Discarded));
    for name in ["a", "v"] {
        assert!(s.discard(&id(name)).is_err());
        assert!(s.begin(&scope(), batch("c"), vec![id(name)]).is_err());
        assert!(s.register(event(name, Video)).is_err());
    }
}
#[test]
fn seek_preserves_flight_and_history() {
    let mut s = ready();
    s.begin(&scope(), batch("b"), vec![id("v")]).unwrap();
    s.seek(Epoch(2)).unwrap();
    s.finish(&batch("b"), Outcome::Reply("ACK b 1")).unwrap();
    let new = s.playback().scope().clone();
    assert_eq!(
        s.register(Event {
            scope: new,
            ..event("v", Video)
        }),
        Err(DispatchError::Duplicate)
    );
}

#[test]
fn seek_keeps_an_unknown_delivery_blocked() {
    let mut s = ready();
    s.begin(&scope(), batch("b"), vec![id("v")]).unwrap();
    s.seek(Epoch(2)).unwrap();
    s.finish(&batch("b"), Outcome::Reply("?")).unwrap();
    s.seek(Epoch(3)).unwrap();
    assert!(s.blocked());
    let new = s.playback().scope().clone();
    let next = s.begin(&new, batch("c"), vec![id("v")]);
    assert_eq!(next, Err(DispatchError::Blocked));
}

#[test]
fn duplicate_ack_after_alternate_line_breaks() {
    let receipt = Receipt {
        batch: batch("b"),
        last: 1,
    };
    for separator in ["\r", "\r\n", "\u{2028}", "\u{85}"] {
        assert!(!receipt.matches(&format!("ACK b 1\ncomment{separator} ACK x 2")));
    }
}

#[test]
fn every_small_coverage_mask_preserves_exact_holes() {
    for mask in 0u16..256 {
        let mut p = Playback::new(scope());
        p.report(&scope(), Video, Through(MediaMs(8))).unwrap();
        for i in [3, 6, 2, 1, 5, 7, 0, 4] {
            if mask & (1 << i) != 0 {
                p.observe(&scope(), span(i, i + 1)).unwrap();
            }
        }
        for a in 0..8 {
            for b in a + 1..=8 {
                let mut e = event("x", Video);
                e.dependency = Dependency {
                    from: MediaMs(a),
                    start: MediaMs(a),
                    end: MediaMs(b),
                    required_until: MediaMs(b),
                };
                let expected = (a..b).all(|i| mask & (1 << i) != 0);
                assert_eq!(
                    p.allows(&e, Pending),
                    expected,
                    "mask={mask} interval={a}..{b}"
                );
            }
        }
    }
}

#[test]
fn unfinished_later_speech_does_not_hold_back_a_complete_event() {
    let split = |settled, examined| Progress::Split {
        settled: MediaMs(settled),
        examined: MediaMs(examined),
    };
    let base = || {
        let mut s = Session::new(scope());
        let mut e = event("a", Track::Audio);
        e.dependency = Dependency {
            from: MediaMs(0),
            start: MediaMs(1000),
            end: MediaMs(2000),
            required_until: MediaMs(2200),
        };
        s.register(e).unwrap();
        s.observe(&scope(), span(0, 2200)).unwrap();
        s
    };
    // (settled, examined): each condition alone is not enough.
    for (settled, examined, open) in [
        (2000, 2200, true),
        (2100, 9000, true),
        (1999, 9000, false),
        (2000, 2199, false),
    ] {
        let mut s = base();
        s.report(&scope(), Track::Audio, split(settled, examined))
            .unwrap();
        assert_eq!(s.eligible(&id("a")).is_some(), open);
    }
    // Watching is still required for the whole dependency.
    let mut s = Session::new(scope());
    let mut e = event("a", Track::Audio);
    e.dependency.required_until = MediaMs(e.dependency.end.0 + 1);
    let until = e.dependency.end;
    s.register(e).unwrap();
    s.observe(&scope(), span(0, until.0)).unwrap();
    s.report(&scope(), Track::Audio, split(90_000, 90_000))
        .unwrap();
    assert!(s.eligible(&id("a")).is_none());
}
#[test]
fn split_progress_is_monotonic() {
    let split = |settled, examined| Progress::Split {
        settled: MediaMs(settled),
        examined: MediaMs(examined),
    };
    let mut s = Session::new(scope());
    let mut report = |p| s.report(&scope(), Track::Audio, p);
    assert_eq!(report(split(5, 4)), Err(PlaybackError::InvalidSpan));
    report(split(100, 200)).unwrap();
    for bad in [
        split(99, 300),
        split(150, 199),
        Progress::Through(MediaMs(199)),
        Progress::Pending,
    ] {
        assert_eq!(report(bad), Err(PlaybackError::Regression));
    }
    report(Progress::Through(MediaMs(200))).unwrap();
    report(Progress::Failed).unwrap();
    assert_eq!(report(split(300, 300)), Err(PlaybackError::Failed));
}

#[test]
fn withheld_until_released() {
    let mut s = ready();
    let gate = |s: &Session| s.eligible(&id("v")).is_some();
    assert!(gate(&s));
    s.release(&scope(), MediaMs(104)).unwrap();
    assert!(!gate(&s));
    s.release(&scope(), MediaMs(105)).unwrap();
    assert!(gate(&s));
    // It never moves back, and a release alone proves nothing.
    s.release(&scope(), MediaMs(1)).unwrap();
    assert!(gate(&s));
    let mut late = event("w", Video);
    late.dependency.start = MediaMs(150);
    late.dependency.end = MediaMs(150);
    late.dependency.required_until = MediaMs(150);
    s.register(late).unwrap();
    s.report(&scope(), Video, Through(MediaMs(200))).unwrap();
    s.release(&scope(), MediaMs(200)).unwrap();
    assert!(s.eligible(&id("w")).is_none());
    // A seek withholds everything again.
    s.seek(Epoch(2)).unwrap();
    assert_eq!(s.playback().released(), Some(MediaMs(0)));
    assert!(s.release(&scope(), MediaMs(200)).is_err());
}

/// A long viewing: every event is attempted once and the memory for that stays small.
#[test]
fn history_is_bounded_and_still_refuses() {
    let mut s = Session::new(scope());
    let make = |scope: &Scope, track: Track, n: u64| {
        let kind = if track == Audio { "a" } else { "v" };
        let mut e = event(&format!("e{}-{kind}{n}", scope.epoch.0), track);
        e.scope = scope.clone();
        e.dependency = Dependency {
            from: MediaMs(0),
            start: MediaMs(n * 10),
            end: MediaMs(n * 10 + 5),
            required_until: MediaMs(n * 10 + 6),
        };
        e
    };
    let mut total = 0;
    for epoch in [1, 2] {
        if epoch > 1 {
            s.seek(Epoch(epoch)).unwrap();
        }
        let now = s.playback().scope().clone();
        for n in 1..=10_000 {
            for track in [Video, Audio] {
                let e = make(&now, track, n);
                s.register(e.clone()).unwrap();
                s.report(&now, track, Through(MediaMs(n * 10 + 9))).unwrap();
                s.observe(&now, span(0, n * 10 + 9)).unwrap();
                if n % 3 == 0 {
                    s.discard(&e.id).unwrap();
                } else {
                    let batch = s.issue().unwrap();
                    s.begin(&now, batch.clone(), vec![e.id.clone()]).unwrap();
                    // Nothing that is under way is ever forgotten.
                    assert_eq!(s.state(&e.id), Some(Sending));
                    let reply = format!("ACK {} {}", batch.as_str(), s.cursor() + 1);
                    s.finish(&batch, Outcome::Reply(&reply)).unwrap();
                    assert_eq!(
                        s.begin(&now, batch, vec![e.id.clone()]),
                        Err(DispatchError::Duplicate)
                    );
                }
                total += 1;
            }
            assert!(s.history().0 <= HISTORY);
        }
        assert_eq!(s.history().0 as u64 + s.history().1, total);
        // Forgotten or not, everything is still refused, under its own or another name.
        for n in (1..=10_000).step_by(7).chain(9_990..=10_000) {
            for track in [Video, Audio] {
                let again = s.register(make(&now, track, n));
                assert_eq!(again, Err(DispatchError::Duplicate), "{n}");
            }
        }
        let mut renamed = make(&now, Video, 5);
        renamed.id = id(&format!("e{epoch}-other"));
        assert_eq!(s.register(renamed), Err(DispatchError::Duplicate));
    }
    // Identifiers of the first epoch, even with an event of the second.
    let now = s.playback().scope().clone();
    let mut old = make(&now, Video, 20_000);
    old.id = id("e1-v5");
    assert_eq!(s.register(old), Err(DispatchError::Duplicate));
    s.register(make(&now, Video, 20_000)).unwrap();
}
#[test]
fn compression_keeps_every_promise() {
    let mut s = Session::new(scope());
    let make = |scope: &Scope, n: u64| {
        let mut e = event(&format!("e{}-v{n}", scope.epoch.0), Video);
        e.scope = scope.clone();
        e.dependency = Dependency {
            from: MediaMs(0),
            start: MediaMs(n),
            end: MediaMs(n),
            required_until: MediaMs(n),
        };
        e
    };
    let now = s.playback().scope().clone();
    s.report(&now, Video, Through(MediaMs(9_000_000))).unwrap();
    s.observe(&now, span(0, 1_000_000)).unwrap();
    // The very first one stays under way while thousands pass.
    s.register(make(&now, 1)).unwrap();
    let batch = s.issue().unwrap();
    s.begin(&now, batch.clone(), vec![id("e1-v1")]).unwrap();
    for n in 2..5000 {
        s.register(make(&now, n)).unwrap();
        s.discard(&id(&format!("e1-v{n}"))).unwrap();
    }
    assert!(s.history().1 > 0);
    assert_eq!(s.state(&id("e1-v1")), Some(Sending));
    assert_eq!(
        s.register(make(&now, 1)),
        Err(DispatchError::Duplicate),
        "under way"
    );
    // Analysis starts over: nothing old comes back, new events do.
    s.restart_analysis(Generation(9)).unwrap();
    let now = s.playback().scope().clone();
    for n in [2, 3, 4998, 4999] {
        let old = s.register(make(&now, n));
        assert_eq!(old, Err(DispatchError::Duplicate), "{n}");
    }
    s.register(make(&now, 5000)).unwrap();
    // The viewer goes back: the same film counts as new, the batch is still under way.
    s.seek(Epoch(2)).unwrap();
    let now = s.playback().scope().clone();
    for n in [1, 2, 4999] {
        s.register(make(&now, n)).unwrap();
    }
    assert_eq!(s.state(&id("e1-v1")), Some(Sending));
    // An unknown fate is kept and ends all sending, whatever else is forgotten.
    s.finish(&batch, Outcome::Uncertain).unwrap();
    for n in 5000..9000 {
        s.register(make(&now, n)).unwrap();
        s.discard(&id(&format!("e2-v{n}"))).unwrap();
    }
    assert_eq!(s.state(&id("e1-v1")), Some(Unknown));
    assert!(s.blocked());
}
#[test]
fn only_what_can_be_refused_is_forgotten() {
    // Identifiers of another form stay, whatever it costs.
    let mut s = ready();
    for n in 0..HISTORY + 50 {
        let e = event(&format!("x{n}"), Video);
        s.register(e.clone()).unwrap();
        s.discard(&e.id).unwrap();
    }
    assert_eq!(s.history(), (HISTORY + 50, 0));
    // As do those in front of the viewer, where analysis may start over.
    let mut s = Session::new(scope());
    for n in 0..HISTORY + 50 {
        let e = event(&format!("e1-{n}"), Video);
        s.register(e.clone()).unwrap();
        s.discard(&e.id).unwrap();
    }
    assert_eq!(s.history(), (HISTORY + 50, 0));
}
#[test]
fn batches_are_bounded() {
    let mut s = ready();
    let (first, second) = (s.issue().unwrap(), s.issue().unwrap());
    s.begin(&scope(), second.clone(), vec![id("v")]).unwrap();
    s.finish(&second, Outcome::NotSent).unwrap();
    for used in [first, second, batch("s1-b99")] {
        let again = s.begin(&scope(), used, vec![id("a")]);
        assert_eq!(again, Err(DispatchError::Duplicate));
    }
    for n in 0..=FOREIGN_BATCHES {
        let e = event(&format!("n{n}"), Video);
        s.register(e.clone()).unwrap();
        let b = batch(&format!("own{n}"));
        let sent = s.begin(&scope(), b.clone(), vec![e.id.clone()]);
        if n == FOREIGN_BATCHES {
            assert_eq!(sent, Err(DispatchError::TooMany));
            assert_eq!(s.state(&e.id), Some(Pending));
        } else {
            s.finish(&b, Outcome::NotSent).unwrap();
        }
    }
}
#[test]
fn watched_spans_are_bounded() {
    let mut p = Playback::new(scope());
    for n in 0..5000 {
        p.observe(&scope(), span(n * 10, n * 10 + 5)).unwrap();
    }
    assert_eq!(p.watched().len(), SPANS);
    assert_eq!(p.watched().last(), Some(&span(49_990, 49_995)));
}
#[test]
fn notices_share_the_flight_and_the_sequence() {
    let mut s = ready();
    let none = || Vec::new();
    assert_eq!(
        s.begin_with(&scope(), batch("a"), none(), 0),
        Err(DispatchError::Empty)
    );
    let r = s.begin_with(&scope(), batch("a"), none(), 2).unwrap();
    assert_eq!((r.last, s.cursor()), (2, 0));
    assert_eq!(
        s.begin(&scope(), batch("b"), vec![id("v")]),
        Err(DispatchError::Busy)
    );
    let reply = r.header();
    s.finish(&batch("a"), Outcome::Reply(&reply)).unwrap();
    assert_eq!(s.cursor(), 2);
    let r = s
        .begin_with(&scope(), batch("b"), vec![id("v")], 1)
        .unwrap();
    assert_eq!(r.last, 4);
    // Nothing of a notice is ever sent again either.
    s.finish(&batch("b"), Outcome::Uncertain).unwrap();
    assert_eq!(
        s.begin_with(&scope(), batch("c"), none(), 1),
        Err(DispatchError::Blocked)
    );
}
#[test]
fn a_comment_needs_a_valid_acknowledgement() {
    let r = Receipt {
        batch: batch("b"),
        last: 3,
    };
    for (reply, comment) in [
        ("ACK b 3", Some("")),
        ("ACK b 3\n", Some("")),
        ("ACK b 3\r\n\n いいね。\n次も \n", Some("いいね。\n次も")),
        ("ACK b 3\nACK b 3", None),
        ("ACK b 3 いいね", None),
        ("いいね\nACK b 3", None),
        ("ACK b 2\nいいね", None),
        ("", None),
    ] {
        assert_eq!(r.comment(reply), comment, "{reply:?}");
    }
}

#[test]
fn a_comment_shares_the_flight_but_neither_ack_nor_sequence() {
    let end = |comment: bool, outcome: Outcome<'_>| {
        let mut s = ready();
        let first = s.issue().unwrap();
        let receipt = if comment {
            s.begin_comment(&scope(), first.clone()).unwrap()
        } else {
            s.begin(&scope(), first.clone(), vec![id("a")]).unwrap()
        };
        assert_eq!(receipt.last, u64::from(!comment));
        let next = s.issue().unwrap();
        assert_eq!(
            s.begin_comment(&scope(), next.clone()),
            Err(DispatchError::Busy)
        );
        assert_eq!(
            s.begin(&scope(), next.clone(), vec![id("v")]),
            Err(DispatchError::Busy)
        );
        let state = s.finish(&first, outcome).unwrap();
        let after = s.begin_comment(&scope(), next);
        assert_eq!(after.is_err(), s.blocked());
        (state, s.cursor(), s.blocked())
    };
    let good = [format!("ACK s1-b1 {}", 1), format!("ACK s1-b1 {}", 0)];
    for comment in [false, true] {
        let ack = good[usize::from(comment)].as_str();
        let unknown = (Unknown, 0, true);
        let failed = (Failed, 0, false);
        let fine = |cursor, state| (state, cursor, false);
        assert_eq!(
            end(comment, Outcome::Reply(ack)),
            if comment {
                unknown
            } else {
                fine(1, Acknowledged)
            }
        );
        assert_eq!(end(comment, Outcome::Reply("うん")), unknown);
        assert_eq!(
            end(comment, Outcome::Accepted),
            if comment { fine(0, Accepted) } else { unknown }
        );
        assert_eq!(end(comment, Outcome::NotSent), failed);
        assert_eq!(end(comment, Outcome::Uncertain), unknown);
    }
    // Identifiers are used up like those of batches, and the scope has to be the current one.
    let mut s = ready();
    let one = s.issue().unwrap();
    s.begin_comment(&scope(), one.clone()).unwrap();
    s.finish(&one, Outcome::Accepted).unwrap();
    assert_eq!(
        s.begin_comment(&scope(), one),
        Err(DispatchError::Duplicate)
    );
    let two = s.issue().unwrap();
    s.seek(Epoch(2)).unwrap();
    assert_eq!(
        s.begin_comment(&scope(), two),
        Err(DispatchError::NotAllowed)
    );
}
