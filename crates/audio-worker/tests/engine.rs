//! Streaming behaviour with fake models.
mod common;
use audio_worker::engine::Engine;
use common::*;
use theater_ipc::{Positions, Utterance};

/// (loud, seconds in tenths)
fn sound(parts: &[(bool, usize)]) -> Vec<f32> {
    parts
        .iter()
        .flat_map(|&(loud, n)| std::iter::repeat_n(if loud { 0.5 } else { 0. }, n * 1600))
        .collect()
}
fn run(
    engine: &mut Engine<LoudVad, LengthAsr>,
    origin: u64,
    x: &[f32],
    mut size: impl FnMut() -> usize,
) -> (Vec<Utterance>, Positions) {
    engine.start(origin);
    let (mut out, mut at, mut mark) = (vec![], 0, None);
    while at < x.len() {
        let n = size().min(x.len() - at);
        let before = out.len();
        engine.push(&x[at..at + n], &mut |u| out.push(u)).unwrap();
        at += n;
        for u in &out[before..] {
            assert!(mark.is_none_or(|m| u.start >= m));
        }
        let p = engine.positions();
        assert_eq!(p.received, origin + at as u64);
        assert!(p.watermark >= mark && p.recognized <= p.vad && p.vad <= p.received);
        assert!(p.received - p.vad < 512);
        // Bounded by the longest utterance, whatever the length of the media.
        assert!(engine.kept() <= 20 * 16_000 + 4800 + 1024);
        mark = p.watermark;
    }
    let end = engine.finish(&mut |u| out.push(u)).unwrap();
    assert!(end.watermark >= mark);
    (out, end)
}

#[test]
fn chunk_sizes_do_not_matter() {
    let x = sound(&[
        (false, 20),
        (true, 13),
        (false, 4), // shorter than the closing silence
        (true, 6),
        (false, 11),
        (true, 3),
        (false, 7),
        (true, 450), // cut twice
        (false, 30),
        (true, 5), // open at the end
    ]);
    let mut e = Engine::new(LoudVad, LengthAsr);
    for origin in [0, 777_777] {
        let (want, end) = run(&mut e, origin, &x, || 512);
        assert_eq!(
            want.iter().map(|u| u.provisional).collect::<Vec<_>>(),
            [false, false, true, true, true, true]
        );
        assert_eq!(end.open, Some(want[5].start));
        assert_eq!(end.watermark, end.open);
        assert_eq!(want[5].end, origin + x.len() as u64);
        for u in &want {
            assert_eq!(u.from, origin);
            assert_eq!(u.text, format!("n{}", u.end - u.start));
            assert_eq!(u.token_ms[1] - u.token_ms[0], 80);
        }
        for n in [1, 777, 8000, 16_000, x.len()] {
            if n == 1 {
                // One sample at a time over the first utterance only.
                let short = &x[..70_000];
                assert_eq!(
                    run(&mut e, origin, short, || 1),
                    run(&mut e, origin, short, || 512)
                );
            } else {
                assert_eq!(run(&mut e, origin, &x, || n), (want.clone(), end), "{n}");
            }
        }
        let mut seed = 1usize;
        let random = || {
            seed = seed * 48_271 % 0x7fff_ffff;
            1 + seed % 5000
        };
        assert_eq!(run(&mut e, origin, &x, random), (want, end));
    }
}

#[test]
fn restart_forgets_open_speech() {
    let mut e = Engine::new(LoudVad, LengthAsr);
    let x = sound(&[(false, 10), (true, 5), (false, 10)]);
    let want = run(&mut e, 5000, &x, || 700);
    e.start(0);
    e.push(&sound(&[(true, 100)]), &mut |_| panic!()).unwrap();
    assert!(e.kept() > 0 && e.positions().open.is_some());
    assert_eq!(run(&mut e, 5000, &x, || 700), want);
}

#[test]
fn silence_advances_and_end_settles() {
    let mut e = Engine::new(LoudVad, LengthAsr);
    e.start(1000);
    assert_eq!(e.positions().watermark, None);
    e.push(&[0.; 4800], &mut |_| panic!()).unwrap();
    // Speech starting now would still reach back over all of it.
    assert_eq!(e.positions().watermark, None);
    e.push(&[0.; 5200], &mut |_| panic!()).unwrap();
    assert_eq!(e.positions().watermark, Some(1000 + 19 * 512 - 4800));
    let end = e.finish(&mut |_| panic!()).unwrap();
    assert_eq!((end.watermark, end.open), (Some(11_000), None));
}
