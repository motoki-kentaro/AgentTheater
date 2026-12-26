use super::{App, Body, Code, IntoResponse, Method, Path, Response, State, media_error};
use axum::http::HeaderMap;
use tokio::io::{AsyncReadExt, AsyncSeekExt, SeekFrom};
use tokio_util::io::ReaderStream;

fn range(h: &HeaderMap, size: u64) -> Option<(u64, u64)> {
    let mut values = h.get_all("range").iter();
    let Some(value) = values.next() else {
        return Some((0, size - 1));
    };
    if values.next().is_some() {
        return None;
    }
    let (unit, raw) = value.to_str().ok()?.split_once('=')?;
    if !unit.eq_ignore_ascii_case("bytes") {
        return None;
    }
    let (a, b) = raw.split_once('-')?;
    let number = |s: &str| -> Option<u64> {
        if s.len() > 20 || !s.bytes().all(|c| c.is_ascii_digit()) {
            return None;
        }
        Some(s.parse::<u128>().ok()?.min(u64::MAX as u128) as u64)
    };
    let start = if a.is_empty() {
        size.saturating_sub(number(b)?)
    } else {
        number(a)?
    };
    let end = if a.is_empty() || b.is_empty() {
        size - 1
    } else {
        number(b)?.min(size - 1)
    };
    (start <= end).then_some((start, end))
}

pub(super) async fn video(
    State(app): State<App>,
    Path(id): Path<String>,
    method: Method,
    h: HeaderMap,
) -> Response {
    let (file, n, _) = match app.library.verified(&id) {
        Ok(x) => x,
        Err(e) => return media_error(e),
    };
    let Some((a, b)) = range(&h, n) else {
        return (
            Code::RANGE_NOT_SATISFIABLE,
            [("content-range", format!("bytes */{n}"))],
        )
            .into_response();
    };
    let len = b - a + 1;
    let mut response = Response::builder()
        .header("accept-ranges", "bytes")
        .header("content-type", "video/mp4")
        .header("content-length", len);
    if h.contains_key("range") {
        response = response
            .status(Code::PARTIAL_CONTENT)
            .header("content-range", format!("bytes {a}-{b}/{n}"));
    }
    let body = if method == Method::HEAD {
        Body::empty()
    } else {
        let mut file = tokio::fs::File::from_std(file);
        if file.seek(SeekFrom::Start(a)).await.is_err() {
            return Code::INTERNAL_SERVER_ERROR.into_response();
        }
        Body::from_stream(ReaderStream::with_capacity(file.take(len), 128 * 1024))
    };
    response.body(body).unwrap()
}

#[test]
fn duplicate_and_malformed_ranges_are_rejected() {
    let mut h = HeaderMap::new();
    for value in [
        "items=1-2",
        "bytes=+1-2",
        "bytes=0-1,3-4",
        "bytes=10-",
        "bytes=-0",
        "bytes=-",
        "bytes=000000000000000000000-",
    ] {
        h.insert("range", value.parse().unwrap());
        assert_eq!(range(&h, 10), None);
    }
    h.insert("range", "BYTES=-15".parse().unwrap());
    assert_eq!(range(&h, 10), Some((0, 9)));
    h.append("range", "bytes=1-2".parse().unwrap());
    assert_eq!(range(&h, 10), None);
}
