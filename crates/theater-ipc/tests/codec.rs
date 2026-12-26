use std::io::Cursor;
use theater_domain::{Epoch, Generation, MediaId, Scope, SessionId};
use theater_ipc::*;

fn scope() -> Scope {
    Scope {
        media: MediaId::new("v_0123456789abcdef").unwrap(),
        session: SessionId::new("視聴").unwrap(),
        epoch: Epoch(3),
        generation: Generation(4),
    }
}
fn pcm(n: usize) -> Command {
    Command::Pcm(Pcm {
        scope: scope(),
        start: 99,
        samples: vec![0.25; n],
    })
}
fn header(len: u32, kind: u8) -> [u8; HEADER] {
    let [a, b, c, d] = len.to_le_bytes();
    [a, b, c, d, kind]
}

#[test]
fn round_trip_in_order() {
    let commands = [
        Command::Hello { version: VERSION },
        Command::Start {
            scope: scope(),
            origin: 7,
        },
        pcm(1),
        pcm(MAX_PCM),
        Command::End {
            scope: scope(),
            end: 8,
        },
        Command::Cancel { scope: scope() },
        Command::Ping { seq: 1 },
        Command::Shutdown {},
    ];
    let bytes: Vec<u8> = commands.iter().flat_map(|c| c.encode().unwrap()).collect();
    let mut r = Cursor::new(bytes);
    for want in commands {
        let (kind, data) = read(&mut r).unwrap().unwrap();
        assert_eq!(Command::decode(kind, &data).unwrap(), want);
    }
    assert!(read(&mut r).unwrap().is_none());
    for scope in [None, Some(scope())] {
        let fault = Reply::Fault {
            scope,
            kind: FaultKind::Inference,
            message: "失敗".into(),
        };
        let bytes = fault.encode().unwrap();
        assert_eq!(Reply::decode(Kind::Json, &bytes[HEADER..]).unwrap(), fault);
    }
}

#[test]
fn length_and_kind_are_checked_before_the_payload() {
    for bad in [
        header(0, 1),
        header(MAX_JSON as u32 + 1, 1),
        header(4 * MAX_PCM as u32 + 1035, 2),
        header(u32::MAX, 2),
        header(4, 0),
        header(4, 3),
    ] {
        assert!(matches!(
            read(&mut Cursor::new(bad)),
            Err(Error::Length(_) | Error::Kind(_))
        ));
    }
    assert!(pcm(0).encode().is_err());
    assert!(pcm(MAX_PCM + 1).encode().is_err());
}

#[test]
fn every_truncation_is_an_error() {
    let bytes = pcm(4).encode().unwrap();
    for n in 1..bytes.len() {
        assert!(matches!(
            read(&mut Cursor::new(&bytes[..n])),
            Err(Error::Truncated)
        ));
    }
}

#[test]
fn malformed_payloads() {
    for text in [
        "",
        "{}",
        r#"{"type":"unknown"}"#,
        r#"{"type":"pcm"}"#,
        r#"{"type":"ping","seq":-1}"#,
        r#"{"type":"ping","seq":1,"extra":2}"#,
        r#"{"type":"cancel","scope":{"media":"","session":"s","epoch":0,"generation":0}}"#,
        r#"{"type":"cancel","scope":{"media":"m","session":"s","epoch":0}}"#,
    ] {
        assert!(
            Command::decode(Kind::Json, text.as_bytes()).is_err(),
            "{text}"
        );
        assert!(Reply::decode(Kind::Json, text.as_bytes()).is_err());
    }
    let good = pcm(4).encode().unwrap();
    let body = &good[HEADER..];
    assert!(Command::decode(Kind::Pcm, body).is_ok());
    assert!(Command::decode(Kind::Pcm, &body[..body.len() - 1]).is_err());
    assert!(Command::decode(Kind::Pcm, &body[..body.len() - 16]).is_err());
    let mut nan = body.to_vec();
    let at = nan.len() - 4;
    nan[at..].copy_from_slice(&f32::NAN.to_le_bytes());
    assert!(Command::decode(Kind::Pcm, &nan).is_err());
    let mut long = body.to_vec();
    long[..2].copy_from_slice(&u16::MAX.to_le_bytes());
    assert!(Command::decode(Kind::Pcm, &long).is_err());
    assert!(Reply::decode(Kind::Pcm, body).is_err());
    let mut wide = scope();
    wide.media = MediaId::new("m".repeat(129)).unwrap();
    let bytes = Command::Cancel { scope: wide }.encode().unwrap();
    assert!(Command::decode(Kind::Json, &bytes[HEADER..]).is_err());
}

#[test]
fn milliseconds_never_shrink_a_span() {
    assert_eq!((floor_ms(17), ceil_ms(17)), (1, 2));
    assert_eq!((floor_ms(32), ceil_ms(32)), (2, 2));
}
