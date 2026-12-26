//! Joint viewing with a simulated viewer, real FFmpeg on the CPU and a fake worker process.
mod common;
#[path = "common/viewer.rs"]
mod viewer;
use audio_worker::{
    Result,
    engine::{Asr, Text},
    serve::{End, serve},
};
use common::*;
use std::{
    fs,
    io::Write,
    os::{fd::AsFd, unix::net::UnixStream},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};
use theater_core::{
    audio,
    governor::{Cause, Level, Probe, Sample},
    joint::{
        Again, Answer, Candidate, Class, Note, Reason, Refusal, Settings, State, Status, TrackState,
    },
};
use theater_domain::{Delivery, Track};
use theater_media::{Library, visual::Backend};
use tokio::time::sleep;
use viewer::*;

fn run<A: Asr + Send + 'static>(asr: A) {
    let socket = std::io::stdin().as_fd().try_clone_to_owned().unwrap();
    let socket = UnixStream::from(socket);
    if socket.peer_addr().is_ok() {
        audio_worker::no_core_dump();
        let end = serve(socket, || Ok((LoudVad, asr)));
        std::process::exit(i32::from(end != End::Shutdown));
    }
}
#[test]
#[ignore = "program"]
fn fake_normal() {
    run(LengthAsr)
}
/// Long speech takes longer, as with the real model.
struct SlowAsr;
impl Asr for SlowAsr {
    fn recognize(&mut self, x: &[f32]) -> Result<Text> {
        std::thread::sleep(Duration::from_millis(x.len() as u64 / 40));
        LengthAsr.recognize(x)
    }
}
#[test]
#[ignore = "program"]
fn fake_slow() {
    run(SlowAsr)
}
struct CrashAsr;
impl Asr for CrashAsr {
    fn recognize(&mut self, _: &[f32]) -> Result<Text> {
        std::process::abort()
    }
}
#[test]
#[ignore = "program"]
fn fake_crash() {
    run(CrashAsr)
}

fn frames(list: &[Candidate]) -> Vec<u64> {
    let of = |c: &&Candidate| c.event.track() == Track::Video;
    list.iter()
        .filter(of)
        .map(|c| c.event.dependency.start.0)
        .collect()
}
fn words(list: &[Candidate]) -> Vec<(u64, u64)> {
    let of = |c: &&Candidate| c.event.track() == Track::Audio;
    list.iter()
        .filter(of)
        .map(|c| (c.event.dependency.start.0, c.event.dependency.end.0))
        .collect()
}
#[tokio::test]
async fn both_tracks_follow_the_viewer_to_the_end() {
    let f = custom((0., 48.), Some((0.5, 47.)), WORDS, "").await;
    let mut v = Viewer::new(f, settings("fake_normal")).await;
    assert_eq!(v.start().await, Err(Refusal::NotReady));
    v.send("loaded").await;
    v.rate = 8;
    v.send("playing").await;
    v.start().await.unwrap();
    assert_eq!(v.start().await, Err(Refusal::Busy));
    v.play(8000).await;

    // While paused, analysis stops within the look-ahead and nothing new becomes public.
    v.send("pause").await;
    let s = v
        .until(|s| examined(&s.video) + 200 > s.limit.0 && examined(&s.audio) + 1000 > s.limit.0)
        .await;
    assert!((18_000..=23_000).contains(&s.limit.0), "{s:?}");
    let public = s.candidates;
    for _ in 0..6 {
        sleep(Duration::from_millis(100)).await;
        v.send("heartbeat").await;
    }
    let later = v.status().await;
    assert_eq!((&later.video, &later.audio), (&s.video, &s.audio));
    assert_eq!((later.limit, later.candidates), (s.limit, public));
    assert!(public > 0, "what is safely behind stays available");
    assert_eq!(later.released, s.released);
    assert!(later.held > public, "ahead of the viewer, but not public");

    // Pausing is not lost telemetry.
    v.play(48_000).await;
    let s = v.completed().await;
    assert_eq!(
        (&s.video, &s.audio),
        (&TrackState::Ended, &TrackState::Ended)
    );
    assert_eq!((s.counts.restarts, s.scope.generation.0), (0, 1));
    assert_eq!((s.counts.stale, s.counts.duplicate), (0, 0));
    let list = v.verify().await;
    let speech = words(&list);
    // The film ends inside the safety margin of the last word and the last flip.
    assert_eq!(speech.len(), 11);
    assert!(s.dropped.withheld >= 2 && s.dropped.speech == 1, "{s:?}");
    // Resting at the end opens nothing, however long the player reports it.
    for _ in 0..12 {
        sleep(Duration::from_millis(100)).await;
        v.send("heartbeat").await;
    }
    assert_eq!(v.verify().await.len(), list.len());
    assert_eq!(v.status().await.released, s.released);
    for (i, (start, end)) in speech.iter().enumerate() {
        let real = 500 + 4000 * i as u64 + 1000;
        assert!(*start <= real && real - start < 350, "{start} {real}");
        assert!(*end >= real + 1000 && end - real - 1000 < 350);
    }
    // Every flip of the picture is there, at its own time.
    let shown = frames(&list);
    for flip in (0..11).map(|n| n * 4000) {
        assert!(shown.contains(&flip), "{flip} {shown:?}");
    }
    assert_eq!(s.held, list.len(), "nothing is left behind the end");
    let ids: Vec<_> = list.iter().map(|c| c.event.id.clone()).collect();
    v.theater.take(&v.session, ids.clone()).await.unwrap();
    assert_eq!(
        v.theater.take(&v.session, ids).await,
        Err(Refusal::NotCandidate)
    );
    assert_eq!(v.status().await.held, 0);
}

#[tokio::test]
async fn a_finished_word_does_not_wait_for_the_next() {
    // One second, then 0.6 s later 12 s of speech whose recognition takes 5 s. The second
    // begins so soon that its padding reaches into the silence that settled the first.
    let sound = "0.5*sin(2500*t)*(between(t\\,1\\,2)+between(t\\,2.6\\,15))";
    let f = custom((0., 25.), Some((0., 25.)), sound, "").await;
    let mut s = settings("fake_slow");
    // Analysis reaches only into the second word, which stays unfinished.
    (s.target, s.resume) = (Duration::from_secs(6), Duration::from_secs(4));
    let mut v = Viewer::new(f, s).await;
    v.rate = 2;
    v.send("playing").await;
    v.start().await.unwrap();
    v.play(4000).await;
    v.send("pause").await;
    let s = v.caught_up().await;
    let list = v.verify().await;
    assert_eq!(words(&list).len(), 1, "{list:?}");
    let word = list.iter().find(|c| c.event.track() == Track::Audio);
    let until = word.unwrap().event.dependency.required_until;
    let TrackState::Running {
        settled: Some(settled),
        ..
    } = s.audio
    else {
        panic!("{s:?}")
    };
    // With a single watermark this comparison would hold the first word back until the end
    // of the second and its recognition.
    println!("settled {settled:?}, required {until:?}");
    assert!(settled < until);
    // Order is kept: the long one follows, once.
    v.rate = 8;
    v.play(25_000).await;
    v.completed().await;
    let speech = words(&v.verify().await);
    assert_eq!(speech.len(), 2);
    assert!(speech[0].1 <= speech[1].0);
}

#[tokio::test]
async fn lost_telemetry_starts_a_new_generation() {
    let f = custom((0., 40.), Some((0., 40.)), WORDS, "").await;
    let mut v = Viewer::new(f, settings("fake_normal")).await;
    v.rate = 8;
    v.send("playing").await;
    v.start().await.unwrap();
    v.play(10_000).await;
    v.caught_up().await;
    let old = v.verify().await;
    assert!(!old.is_empty());
    let batch = v.theater.dispatch(&v.session).await.unwrap().unwrap();
    let reply = Answer::Reply(batch.header.clone());
    let done = v.theater.finish(&v.session, &batch.id, reply).await;
    assert_eq!(done.unwrap(), Delivery::Acknowledged);
    // One notification is lost, so nothing proves what was shown meanwhile.
    v.seq += 1;
    v.at += 2000;
    v.send("heartbeat").await;
    let gap = v.at;
    // Publishing ends at once, before anybody knows where proof resumes.
    let s = v.status().await;
    assert_eq!((s.scope.generation.0, s.held, s.candidates), (2, 0, 0));
    assert_eq!((s.video, s.audio), (TrackState::Idle, TrackState::Idle));
    v.from = gap;
    v.play(40_000).await;
    let s = v.completed().await;
    assert_eq!((s.scope.generation.0, s.counts.restarts), (3, 1));
    let list = v.verify().await;
    assert!(list.iter().all(|c| c.event.scope.generation.0 == 3));
    assert_eq!(words(&list).len(), 6);
    assert!(s.dropped.withheld > 0);
    // Starting over is neither another viewing nor a reason to send anything twice.
    let sent = batch.events.last().unwrap().event.dependency.end;
    assert!(
        list.iter()
            .all(|c| !c.again && c.event.dependency.start > sent)
    );
    assert!(!frames(&list).is_empty());

    // Losing it all the time is not worked around forever.
    let f = custom((0., 40.), None, WORDS, "").await;
    let mut s = settings("fake_normal");
    s.restarts = (2, Duration::from_secs(60));
    let mut v = Viewer::new(f, s).await;
    v.rate = 4;
    v.send("playing").await;
    v.start().await.unwrap();
    for _ in 0..3 {
        v.seq += 1;
        v.from = v.at;
        let to = v.at + 1000;
        v.send("playing").await;
        v.at += 200;
        v.play(to).await;
    }
    assert_eq!(v.status().await.state, State::Stopped(Reason::Unstable));
    assert!(v.candidates().await.is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn joint_viewing_returns_by_itself_after_a_seek() {
    let f = custom((0., 40.), Some((0., 40.)), WORDS, "").await;
    let mut v = Viewer::new(f, settings("fake_normal")).await;
    v.rate = 8;
    v.send("playing").await;
    v.start().await.unwrap();
    v.play(10_000).await;
    v.caught_up().await;
    let first = v.verify().await;
    let ids: Vec<_> = first.iter().map(|c| c.event.id.clone()).collect();
    let (taken, left) = ids.split_at(ids.len() / 2);
    v.theater.take(&v.session, taken.to_vec()).await.unwrap();

    // While seeking nothing is public or runs, but the joint viewing is still there.
    v.seeking(0).await;
    let s = v.status().await;
    assert_eq!((s.state, s.held), (State::Interrupted, 0));
    assert_eq!((s.video, s.audio), (TrackState::Idle, TrackState::Idle));
    assert!(v.candidates().await.is_empty());
    let gone = v.theater.take(&v.session, left.to_vec()).await;
    assert_eq!(gone, Err(Refusal::NotCandidate));
    assert_eq!(v.start().await, Err(Refusal::Busy));

    // Nobody starts it again. Going back is a second viewing with identities of its own.
    v.send("seeked").await;
    assert_eq!(v.status().await.state, State::Active);
    assert!(v.candidates().await.is_empty());
    v.play(10_000).await;
    v.caught_up().await;
    let again = v.verify().await;
    assert_eq!(words(&again), words(&first));
    assert_eq!(frames(&again), frames(&first));
    assert!(again.iter().all(|c| !ids.contains(&c.event.id)));
    let s = v.status().await;
    assert_eq!((s.counts.restarts, s.counts.duplicate), (0, 0));

    // Into the middle of a word and beyond what was analysed. Only the new span counts.
    v.seek(25_500).await;
    v.play(40_000).await;
    let s = v.completed().await;
    assert_eq!(s.watched.len(), 1);
    assert_eq!(s.watched[0].start.0, 25_500);
    let list = v.verify().await;
    assert!(!words(&list).is_empty() && !frames(&list).is_empty());

    // The end does not end it for good either.
    v.seek(0).await;
    v.play(10_000).await;
    v.caught_up().await;
    assert_eq!(words(&v.verify().await), words(&first));

    // Stop and start at the same place: nothing taken before may come back.
    let list = v.verify().await;
    let before = words(&list).last().copied();
    let ids: Vec<_> = list.iter().map(|c| c.event.id.clone()).collect();
    v.theater.take(&v.session, ids).await.unwrap();
    v.theater.stop(&v.session).await.unwrap();
    v.start().await.unwrap();
    v.play(20_000).await;
    v.caught_up().await;
    let more = words(&v.verify().await);
    assert!(!more.is_empty() && Some(more[0]) > before);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_seek_while_paused_publishes_after_playback_returns() {
    let f = custom((0., 40.), Some((0., 40.)), WORDS, "").await;
    let mut v = Viewer::new(f, settings("fake_normal")).await;
    v.rate = 8;
    v.send("playing").await;
    v.start().await.unwrap();
    v.play(6000).await;
    v.send("pause").await;
    v.paused = true;
    v.seek(10_000).await;
    // Analysis looks ahead as far as it may and stops there. Nothing of it is public.
    let ahead = |s: &Status| examined(&s.video) > 20_000 && examined(&s.audio) > 20_000;
    let s = v.until(ahead).await;
    assert_eq!((s.state, s.playback.as_str()), (State::Active, "pause"));
    assert!(s.held > 0 && s.candidates == 0 && s.watched.is_empty());
    assert_eq!(s.limit.0, 25_000);
    let generation = s.scope.generation;
    v.paused = false;
    // The clock moves a little while playback returns.
    v.at += 120;
    v.send("play").await;
    v.at += 11;
    v.send("playing").await;
    let s = v.status().await;
    assert!(s.watched.is_empty() && s.candidates == 0);
    let s = v.play(20_000).await;
    assert_eq!((s.scope.generation, s.counts.restarts), (generation, 0));
    assert_eq!(s.watched[0].start.0, 10_000);
    v.caught_up().await;
    let list = v.verify().await;
    assert!(!words(&list).is_empty() && !frames(&list).is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn many_seeks_and_a_stop() {
    let f = custom((0., 40.), Some((0., 40.)), WORDS, "").await;
    let mut v = Viewer::new(f, settings("fake_normal")).await;
    v.rate = 8;
    v.send("playing").await;
    v.start().await.unwrap();
    v.play(6000).await;
    v.caught_up().await;
    // Faster than any job can begin, some without an end of their own.
    for i in 0..30 {
        v.seeking(1000 * (i * 7 % 30)).await;
        if i % 3 > 0 {
            v.send("seeked").await;
        }
        assert!(v.candidates().await.is_empty());
        sleep(Duration::from_millis(i % 4 * 15)).await;
    }
    v.seek(10_000).await;
    v.play(20_000).await;
    let s = v.caught_up().await;
    assert_eq!((s.state, s.counts.restarts), (State::Active, 0));
    // Both tracks survived, so the worker was not used up.
    let list = v.verify().await;
    assert!(!words(&list).is_empty() && !frames(&list).is_empty());
    assert!(matches!(s.audio, TrackState::Running { .. }), "{s:?}");
    println!("late results refused: {}", s.counts.stale);

    // A stop holds, also when it comes during a seek.
    v.seeking(0).await;
    v.theater.stop(&v.session).await.unwrap();
    v.send("seeked").await;
    v.play(3000).await;
    v.seek(10_000).await;
    v.play(13_000).await;
    let s = v.status().await;
    assert_eq!(s.state, State::Stopped(Reason::Requested));
    assert_eq!((s.video, s.audio), (TrackState::Idle, TrackState::Idle));
    assert!(v.candidates().await.is_empty());
}

#[tokio::test]
async fn streams_with_their_own_beginning_and_end() {
    // Video 3..23 s, audio 5.25..15.25 s. Nothing is moved to zero.
    let f = custom((3., 20.), Some((5.25, 10.)), WORDS, "").await;
    let mut v = Viewer::new(f, settings("fake_normal")).await;
    v.duration = 23_000;
    v.at = 3000;
    v.rate = 8;
    v.send("playing").await;
    v.start().await.unwrap();
    v.play(23_000).await;
    let s = v.completed().await;
    assert_eq!(s.audio, TrackState::Ended);
    let list = v.verify().await;
    assert_eq!(frames(&list)[0], 3000);
    let speech = words(&list);
    assert_eq!(speech.len(), 2, "{speech:?}");
    assert!((5900..=6250).contains(&speech[0].0), "{speech:?}");
    // The part before the audio exists is not claimed as analysed silence.
    let first = list.iter().find(|c| c.event.track() == Track::Audio);
    assert_eq!(first.unwrap().event.dependency.from.0, 5250);

    // Started after the audio is over: finished, not failed. Same just before the last frame.
    for at in [16_000, 15_249, 22_900] {
        v.seek(at).await;
        v.play(at + 80).await;
        let s = v.until(|s| s.audio == TrackState::Ended).await;
        assert!(!matches!(s.video, TrackState::Failed(_)), "{s:?}");
        v.play(23_000).await;
        v.completed().await;
    }

    // A player whose clock begins at zero does not match this file.
    v.session = v.theater.open(&v.media).await.unwrap();
    (v.seq, v.epoch, v.at) = (0, 0, 0);
    v.send("loaded").await;
    v.at = 4000;
    v.epoch = 1;
    v.send("playing").await;
    assert_eq!(v.start().await, Err(Refusal::Timeline));
}

#[tokio::test]
async fn a_failed_track_leaves_the_other() {
    // Audio packets are missing for 0.7 s.
    let gap = ",asetpts=PTS+if(gte(T\\,9)\\,0.7/TB\\,0)";
    let f = custom((0., 24.), Some((0., 23.)), WORDS, gap).await;
    let mut v = Viewer::new(f, settings("fake_normal")).await;
    v.rate = 8;
    v.send("playing").await;
    v.start().await.unwrap();
    v.play(24_000).await;
    let s = v.completed().await;
    assert!(
        matches!(&s.audio, TrackState::Failed(m) if m.contains("discontinuous")),
        "{s:?}"
    );
    let list = v.verify().await;
    assert!(words(&list).is_empty() && frames(&list).len() >= 5);

    let f = custom((0., 20.), Some((0., 20.)), WORDS, "").await;
    let mut v = Viewer::new(f, settings("fake_crash")).await;
    v.rate = 8;
    v.send("playing").await;
    v.start().await.unwrap();
    v.play(8000).await;
    let s = v.caught_up().await;
    assert!(matches!(s.audio, TrackState::Failed(_)));
    assert_eq!(s.state, State::Active);
    assert!(!frames(&v.verify().await).is_empty());
    // Not started again by itself.
    v.play(20_000).await;
    let s = v.completed().await;
    assert_eq!(s.counts.restarts, 0);

    // No audio, and a GPU that is refused with and without the CPU as a way out.
    for fallback in [true, false] {
        let f = custom((0., 6.), None, WORDS, "").await;
        // Too small for the hardware decoder, or no device at all.
        let mut s = settings("fake_normal");
        (s.backend, s.cpu_fallback) = (Backend::Vaapi, fallback);
        let mut v = Viewer::new(f, s).await;
        v.send("playing").await;
        v.start().await.unwrap();
        let s = v
            .until(|s| s.backend.is_some() || s.state != State::Active)
            .await;
        println!(
            "fallback {fallback}: {:?} {:?} {:?}",
            s.backend, s.state, s.video
        );
        if s.backend.is_none() {
            assert!(!fallback);
            assert_eq!(s.state, State::Stopped(Reason::AnalysisFailed));
        }
        assert_eq!(s.audio == TrackState::Absent, s.state == State::Active);
    }
}

#[tokio::test]
async fn changed_media_ends_everything() {
    for replace in [false, true] {
        let f = custom((0., 30.), Some((0., 30.)), WORDS, "").await;
        let mut v = Viewer::new(f, settings("fake_normal")).await;
        v.rate = 4;
        v.send("playing").await;
        v.start().await.unwrap();
        v.play(4000).await;
        v.caught_up().await;
        assert!(!v.verify().await.is_empty());
        let path = v.dir.dir.join("fixture.mp4");
        if replace {
            let copy = v.dir.dir.join("other");
            fs::copy(&path, &copy).unwrap();
            fs::rename(copy, &path).unwrap();
        } else {
            // One byte in place: same inode, same size.
            let mut data = fs::read(&path).unwrap();
            data[5000] ^= 1;
            let mut file = fs::OpenOptions::new().write(true).open(&path).unwrap();
            file.write_all(&data).unwrap();
        }
        // Refused at once, even before the periodic check has noticed.
        let now = v.theater.candidates(&v.session).await;
        assert!(now.is_err() || now.is_ok_and(|l| l.is_empty()));
        let s = v
            .until(|s| s.state == State::Stopped(Reason::MediaChanged))
            .await;
        assert_eq!((s.held, s.candidates), (0, 0));
        assert_eq!(v.start().await, Err(Refusal::Media));
    }
}

/// Runs alone in its own process, because it counts descriptors and children.
#[tokio::test]
#[ignore = "started by repeated_use_leaves_nothing"]
async fn leak_probe() {
    let f = custom((0., 30.), Some((0., 30.)), WORDS, "").await;
    let mut v = Viewer::new(f, settings("fake_normal")).await;
    let descriptors = || fs::read_dir("/proc/self/fd").unwrap().count();
    v.rate = 8;
    let mut before = 0;
    let mut worker = vec![];
    for n in 0..8 {
        v.seek(n * 500).await;
        v.send("playing").await;
        v.start().await.unwrap();
        v.play(v.at + 2500).await;
        // A quick series of generations must not pile up decoders.
        for _ in 0..3 {
            v.seq += 1;
            v.at += 100;
            v.from = v.at;
            v.play(v.at + 600).await;
            assert!(children() <= 4, "{}", children());
        }
        v.theater.stop(&v.session).await.unwrap();
        sleep(Duration::from_millis(400)).await;
        // A busy machine takes longer to end a decoder. One that is left behind never ends.
        let stopped = Instant::now();
        while children() > 1 && stopped.elapsed() < Duration::from_secs(5) {
            sleep(Duration::from_millis(50)).await;
        }
        worker.push(children());
        if n == 1 {
            before = descriptors();
        }
    }
    // Only the worker with its loaded models stays.
    assert_eq!(worker, [1; 8]);
    assert_eq!(descriptors(), before);
    drop(v);
    sleep(Duration::from_millis(800)).await;
    assert_eq!(children(), 0);
}
#[test]
fn repeated_use_leaves_nothing() {
    let out = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "leak_probe", "--ignored"])
        .output()
        .unwrap();
    assert!(
        out.status.success() && String::from_utf8_lossy(&out.stdout).contains("1 passed"),
        "{out:?}"
    );
}

/// Delivery that never answers, for a long film watched eight times as fast.
#[tokio::test]
async fn a_silent_delivery_costs_neither_memory_nor_the_viewer() {
    let f = custom((0., 200.), Some((0., 200.)), WORDS, "").await;
    let mut s = settings("fake_normal");
    (s.events, s.batch) = (24, 8);
    (s.governor.delivery.throttle, s.governor.delivery.back) = (3., 1.);
    s.governor.up = Duration::from_millis(500);
    s.governor.down = Duration::from_secs(1);
    let mut v = Viewer::new(f, s).await;
    v.rate = 8;
    v.send("playing").await;
    v.start().await.unwrap();
    v.play(10_000).await;
    let batch = v.theater.dispatch(&v.session).await.unwrap().unwrap();
    assert!(!batch.events.is_empty());
    let again = v.theater.dispatch(&v.session).await;
    assert_eq!(again.unwrap_err(), Refusal::InFlight);
    let mut most = 0;
    while v.at < 180_000 {
        let s = v.play(v.at + 2000).await;
        most = most.max(s.held);
        let used = s.held + batch.events.len();
        assert!(used < 18, "a quarter stays free: {s:?}");
        assert!(s.backlog.oldest <= Duration::from_secs(62), "{s:?}");
        assert!(s.backlog.in_flight && s.state == State::Active, "{s:?}");
    }
    let s = v.status().await;
    assert_eq!(
        (s.level, s.cause),
        (Level::Throttled, Some(Cause::Delivery))
    );
    assert!(most >= 8, "{most}");
    assert!(s.dropped.stale + s.dropped.crowded >= 10, "{s:?}");
    assert_eq!((s.counts.restarts, s.counts.catch_ups), (0, 0));
    // The answer comes at last, and the next batch is about the present.
    let reply = Answer::Reply(batch.header.clone());
    let done = v.theater.finish(&v.session, &batch.id, reply).await;
    assert_eq!(done.unwrap(), Delivery::Acknowledged);
    let next = v.theater.dispatch(&v.session).await.unwrap().unwrap();
    let last = next.events.last().unwrap().event.dependency.end.0;
    assert!(last + 12_000 > v.at, "{last} {}", v.at);
    assert!(next.events.iter().any(|c| c.class == Class::High));
    let sent = v
        .theater
        .finish(&v.session, &next.id, Answer::NotSent)
        .await;
    assert_eq!(sent.unwrap(), Delivery::Failed);
    v.until(|s| s.level == Level::Normal).await;
}

#[tokio::test]
async fn load_shortens_the_lead_and_heat_ends_the_joint_viewing() {
    let load = Arc::new(AtomicU64::new(10));
    let heat = Arc::new(AtomicU64::new(50));
    let (l, h) = (load.clone(), heat.clone());
    let f = custom((0., 160.), Some((0., 160.)), WORDS, "").await;
    let mut s = settings("fake_normal");
    s.governor.probe = host(move || Sample {
        cpu: Some(l.load(Ordering::Relaxed) as f64 / 100.),
        celsius: Some(h.load(Ordering::Relaxed) as f64),
        ..calm()
    });
    s.governor.up = Duration::from_millis(300);
    s.governor.down = Duration::from_millis(600);
    let mut v = Viewer::new(f, s).await;
    v.rate = 4;
    v.send("playing").await;
    v.start().await.unwrap();
    let s = v.play(8000).await;
    assert_eq!((s.level, s.lead.as_secs()), (Level::Normal, 15));
    let ahead = |s: &Status| s.limit.0.saturating_sub(s.position.0);
    assert!(ahead(&s) >= 9500, "{s:?}");
    let mut before = s.limit;
    for (cpu, level, most, least) in [
        (90, Level::Throttled, 5000, 2500),
        (99, Level::Degraded, 3000, 1500),
        (10, Level::Normal, 15_000, 9500),
    ] {
        load.store(cpu, Ordering::Relaxed);
        // Long enough to use up what was granted before.
        let s = v.play(v.at + 20_000).await;
        assert_eq!(s.level, level);
        assert!((least..=most).contains(&ahead(&s)), "{s:?}");
        assert!(s.limit >= before, "never taken back");
        assert_eq!((s.state, s.scope.generation.0), (State::Active, 1));
        before = s.limit;
    }
    assert_eq!(v.status().await.dropped.crowded, 0);

    heat.store(90, Ordering::Relaxed);
    v.play(v.at + 2000).await;
    let s = v.until(|s| s.state != State::Active).await;
    let hot = Reason::Overload(Cause::Temperature);
    assert_eq!((s.state, s.held), (State::Stopped(hot), 0));
    assert_eq!(v.start().await, Err(Refusal::Overloaded));
    let notes = v.theater.notes(&v.session).await.unwrap();
    let levels: Vec<_> = notes
        .iter()
        .filter_map(|n| match &n.note {
            Note::Level(c) => Some(c.to),
            _ => None,
        })
        .collect();
    use Level::*;
    assert_eq!(
        levels,
        [Throttled, Degraded, Throttled, Normal, SafeStop],
        "{notes:?}"
    );
    assert_eq!(notes.last().unwrap().note, Note::Stopped(hot));
    // It cools down. Nothing returns by itself, neither with time nor by a seek.
    heat.store(50, Ordering::Relaxed);
    v.play(v.at + 10_000).await;
    v.seek(5000).await;
    let s = v.play(7000).await;
    assert_eq!(s.state, State::Stopped(hot));
    v.start().await.unwrap();
    assert_eq!(v.status().await.state, State::Active);
}

#[tokio::test]
async fn an_unknown_delivery_ends_it_for_good() {
    let f = custom((0., 60.), Some((0., 60.)), WORDS, "").await;
    let mut v = Viewer::new(f, settings("fake_normal")).await;
    v.rate = 8;
    v.send("playing").await;
    v.start().await.unwrap();
    v.play(15_000).await;
    let batch = v.theater.dispatch(&v.session).await.unwrap().unwrap();
    let done = v
        .theater
        .finish(&v.session, &batch.id, Answer::Uncertain)
        .await;
    assert_eq!(done.unwrap(), Delivery::Unknown);
    let s = v.status().await;
    assert_eq!(s.state, State::Stopped(Reason::DeliveryUnknown));
    assert!(s.backlog.blocked && s.held == 0);
    // A late success does not make it good, and no seek brings it back.
    let late = Answer::Reply(batch.header.clone());
    let late = v.theater.finish(&v.session, &batch.id, late).await;
    assert_eq!(late.unwrap_err(), Refusal::NoBatch);
    v.seek(2000).await;
    let s = v.play(6000).await;
    assert_eq!(s.state, State::Stopped(Reason::DeliveryUnknown));
    assert_eq!(v.start().await, Err(Refusal::Blocked));
    let next = v.theater.dispatch(&v.session).await;
    assert_eq!(next.unwrap_err(), Refusal::Blocked);
}

#[tokio::test]
async fn a_batch_under_way_survives_a_seek_and_marks_what_is_seen_again() {
    let f = custom((0., 60.), Some((0., 60.)), WORDS, "").await;
    let mut v = Viewer::new(f, settings("fake_normal")).await;
    v.rate = 8;
    v.send("playing").await;
    v.start().await.unwrap();
    v.play(16_000).await;
    v.caught_up().await;
    let batch = v.theater.dispatch(&v.session).await.unwrap().unwrap();
    assert!(batch.events.iter().all(|c| !c.again));
    let times: Vec<_> = batch
        .events
        .iter()
        .map(|c| c.event.dependency.start)
        .collect();
    assert!(times.is_sorted(), "{times:?}");
    v.seeking(500).await;
    // Seeking offers nothing, and the batch under way is neither lost nor free again.
    let s = v.status().await;
    assert!(s.held == 0 && s.backlog.in_flight);
    assert!(s.dropped.seek > 0, "{s:?}");
    let reply = Answer::Reply(batch.header.clone());
    let done = v.theater.finish(&v.session, &batch.id, reply).await;
    assert_eq!(done.unwrap(), Delivery::Acknowledged);
    assert_eq!(
        v.theater.dispatch(&v.session).await.unwrap().map(|b| b.id),
        None
    );
    v.send("seeked").await;
    v.play(30_000).await;
    v.caught_up().await;
    let list = v.verify().await;
    let end = batch.events.last().unwrap().event.dependency.end.0;
    let part = |again| list.iter().filter(move |c: &&Candidate| c.again == again);
    assert!(part(true).count() >= 3 && part(false).count() >= 3);
    assert!(part(true).all(|c| c.event.dependency.start.0 <= end + 2500));
    assert!(
        list.iter()
            .filter(|c| c.event.dependency.start.0 > end + 2500)
            .all(|c| !c.again)
    );
}

#[tokio::test]
async fn analysis_that_cannot_keep_up_follows_the_viewer_and_then_stops() {
    // Speech without a pause, whose recognition takes longer than watching it.
    let sound = "0.5*sin(2500*t)*between(mod(t\\,14)\\,0.5\\,13)";
    let f = custom((0., 200.), Some((0., 200.)), sound, "").await;
    let mut s = settings("fake_slow");
    s.behind = Duration::from_secs(2);
    s.catch_ups = (1, Duration::from_secs(300));
    let mut v = Viewer::new(f, s).await;
    v.rate = 8;
    v.send("playing").await;
    v.start().await.unwrap();
    let mut generations = vec![];
    while v.at < 190_000 && v.status().await.state == State::Active {
        // The new scope begins at the viewer, inside what was watched.
        let s = v.play(v.at + 1000).await;
        generations.push(s.scope.generation.0);
    }
    let s = v.status().await;
    assert_eq!(s.state, State::Stopped(Reason::Overload(Cause::Behind)));
    assert_eq!((s.counts.catch_ups, s.counts.restarts), (1, 0));
    assert!(generations.contains(&1) && generations.iter().any(|g| *g > 1));
    let notes = v.theater.notes(&v.session).await.unwrap();
    assert!(notes.iter().any(|n| n.note == Note::Again(Again::Behind)));
}

#[tokio::test]
async fn other_worker_settings_wait_for_an_explicit_start() {
    let f = custom((0., 60.), Some((0., 60.)), WORDS, "").await;
    let mut v = Viewer::new(f, settings("fake_normal")).await;
    v.rate = 8;
    v.send("playing").await;
    v.start().await.unwrap();
    v.play(6000).await;
    // One that is easy to recognise by its failure.
    let other = settings("fake_crash").audio;
    v.theater.set_worker(other).await.unwrap();
    v.play(14_000).await;
    v.seek(1000).await;
    v.play(12_000).await;
    let s = v.caught_up().await;
    assert!(matches!(s.audio, TrackState::Running { .. }), "{s:?}");
    v.theater.stop(&v.session).await.unwrap();
    v.start().await.unwrap();
    v.play(26_000).await;
    let s = v.caught_up().await;
    assert!(matches!(s.audio, TrackState::Failed(_)), "{s:?}");
    assert!(!frames(&v.verify().await).is_empty(), "the picture goes on");
}

/// Watches AT_FILE (an mp4 of its own directory) to its end in real time, with the real models
/// and the real host, and a delivery that falls silent for a while. AT_CPU avoids the GPU.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "long, needs models"]
async fn endurance() {
    let var = |name| std::env::var(name).unwrap_or_else(|_| panic!("{name}"));
    let args = [
        "--model",
        &var("AT_ASR"),
        "--vad",
        &var("AT_VAD"),
        "--threads",
        "2",
    ];
    let program = env!("CARGO_BIN_EXE_audio-worker").into();
    let worker = audio::Settings::new(program, args.map(Into::into).to_vec());
    let mut s = Settings::new(worker);
    if std::env::var_os("AT_CPU").is_some() {
        s.backend = Backend::Cpu;
    }
    let dir = std::env::temp_dir().join(theater_media::opaque::<16>().unwrap());
    fs::create_dir(&dir).unwrap();
    fs::copy(var("AT_FILE"), dir.join("fixture.mp4")).unwrap();
    let library = Library::new(&dir).unwrap();
    let fixture = Fixture {
        library,
        dir,
        media: String::new(),
    };
    let mut v = Viewer::new(fixture, s).await;
    v.send("playing").await;
    v.start().await.unwrap();
    let (zero, begun) = (cpu(), Instant::now());
    let (mut used, mut last) = (zero, Instant::now());
    let mut under_way: Option<(theater_core::joint::Batch, Instant)> = None;
    let (mut batches, mut events, mut worst) = (0, 0, 0.0_f64);
    let silence = v.duration * 4 / 10..v.duration * 7 / 10;
    while v.at < v.duration {
        // The player reports every 500 ms, and here the clock of this process is the film.
        sleep(Duration::from_millis(500)).await;
        let film = begun.elapsed().as_millis() as u64;
        v.at = film.min(v.duration);
        v.send(if v.at == v.duration {
            "ended"
        } else {
            "heartbeat"
        })
        .await;
        v.verify().await;
        // An answer takes three seconds, and none comes during the silence.
        if let Some((b, _)) =
            under_way.take_if(|(_, t)| t.elapsed().as_secs() >= 3 && !silence.contains(&v.at))
        {
            let reply = Answer::Reply(b.header);
            v.theater.finish(&v.session, &b.id, reply).await.unwrap();
            (batches, events) = (batches + 1, events + b.events.len());
        }
        if under_way.is_none()
            && let Some(b) = v.theater.dispatch(&v.session).await.unwrap()
        {
            under_way = Some((b, Instant::now()));
        }
        let s = v.status().await;
        assert!(matches!(s.state, State::Active | State::Completed), "{s:?}");
        worst = worst.max(s.behind);
        assert!(s.held < 96 && s.held_bytes < 48 << 20, "{s:?}");
        if last.elapsed().as_secs() >= 30 {
            let now = cpu();
            println!(
                "{:4} s {:?}/{:?} lead {} ahead {:.1} held {} {} KiB oldest {:.0} waiting {:.0} \
                 drops {:?} history {:?} CPU {:.2} | {} | {:?}",
                v.at / 1000,
                s.level,
                s.cause,
                s.lead.as_secs(),
                (examined(&s.video).min(examined(&s.audio)) as f64 - v.at as f64) / 1000.,
                s.held,
                s.held_bytes / 1024,
                s.backlog.oldest.as_secs_f64(),
                s.backlog.waiting.as_secs_f64(),
                (s.dropped.stale, s.dropped.crowded, s.dropped.thinned),
                s.history,
                (now - used) / last.elapsed().as_secs_f64(),
                memory(),
                s.sample,
            );
            (used, last) = (now, Instant::now());
        }
    }
    let s = v.completed().await;
    println!(
        "{:.0} s real time, {:?}, {batches} batches with {events} events, {:?} {:?}, \
         worst lag {worst:.1} s, CPU {:.2} cores",
        begun.elapsed().as_secs_f64(),
        s.backend,
        s.counts,
        s.dropped,
        (cpu() - zero) / begun.elapsed().as_secs_f64()
    );
    let probe = Probe::host(&[], theater_media::visual::DEVICE.as_ref());
    let (zero, begun) = (cpu(), Instant::now());
    for _ in 0..1000 {
        (probe.0)();
    }
    let each = begun.elapsed().as_secs_f64();
    println!("one look: {each:.3} ms, CPU {:.3} ms", cpu() - zero);
    for n in v.theater.notes(&v.session).await.unwrap() {
        if !matches!(n.note, Note::Delivery(_)) {
            println!("  {:.1} {:?}", n.at.as_secs_f64(), n.note);
        }
    }
    assert_eq!((s.counts.restarts, s.counts.catch_ups), (0, 0));
}

/// Needs the GPU and AT_FILE, a film the hardware decoder accepts. Kills its own decoder.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs a GPU"]
async fn a_gpu_decoder_lost_in_the_middle_is_replaced() {
    let dir = std::env::temp_dir().join(theater_media::opaque::<16>().unwrap());
    fs::create_dir(&dir).unwrap();
    fs::copy(std::env::var("AT_FILE").unwrap(), dir.join("fixture.mp4")).unwrap();
    let library = Library::new(&dir).unwrap();
    let fixture = Fixture {
        library,
        dir,
        media: String::new(),
    };
    let mut s = settings("fake_normal");
    s.backend = Backend::Vaapi;
    let mut v = Viewer::new(fixture, s).await;
    v.rate = 2;
    v.send("playing").await;
    v.start().await.unwrap();
    let s = v.play(8000).await;
    assert_eq!((s.backend, s.scope.generation.0), (Some(Backend::Vaapi), 1));
    let gpu = child_pids().into_iter().find(|pid| {
        fs::read(format!("/proc/{pid}/cmdline"))
            .is_ok_and(|c| String::from_utf8_lossy(&c).contains("vaapi"))
    });
    let status = std::process::Command::new("kill")
        .args(["-9", &gpu.unwrap()])
        .status();
    assert!(status.unwrap().success());
    let s = v.play(16_000).await;
    assert_eq!((s.backend, s.scope.generation.0), (Some(Backend::Cpu), 2));
    assert_eq!((s.state, s.counts.catch_ups), (State::Active, 1));
    // The new detector starts inside what was watched, and nothing of the old one is left.
    let list = v.caught_up().await.candidates;
    let list = (list, v.verify().await);
    assert!(list.0 > 0 && list.1.iter().all(|c| c.event.scope.generation.0 == 2));
    let notes = v.theater.notes(&v.session).await.unwrap();
    assert!(notes.iter().any(|n| n.note == Note::Again(Again::Decoder)));
}
