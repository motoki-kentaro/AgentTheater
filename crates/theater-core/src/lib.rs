#![forbid(unsafe_code)]
pub mod audio;
pub mod config;
pub mod delivery;
pub mod governor;
pub mod joint;
mod owner;
mod stream;
mod viewing;
use axum::{
    Json, Router,
    body::{Body, to_bytes},
    extract::{Path, Query, Request, State},
    http::{HeaderValue, Method, StatusCode as Code, Uri},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use owner::{Operation, Owner};
use serde_json::{Value, json};
use std::{collections::HashMap, sync::Arc, time::Duration};
use theater_media::{Error, Library};
use tokio::sync::Semaphore;

#[derive(Clone)]
struct App {
    library: Arc<Library>,
    owner: Owner,
    scans: Arc<Semaphore>,
    probes: Arc<Semaphore>,
    theater: Option<joint::Theater>,
}

fn error(code: Code, msg: &str) -> Response {
    (code, Json(json!({"error":msg}))).into_response()
}
fn media_error(e: Error) -> Response {
    match e {
        Error::Invalid => error(Code::BAD_REQUEST, "パスまたは検索条件が不正です"),
        Error::Forbidden => error(Code::FORBIDDEN, "アクセスできません"),
        Error::Missing => error(Code::NOT_FOUND, "動画またはフォルダが見つかりません"),
        Error::Unsupported => error(
            Code::UNPROCESSABLE_ENTITY,
            "再生非対応または破損した動画です",
        ),
        Error::Internal => error(Code::INTERNAL_SERVER_ERROR, "処理できませんでした"),
    }
}

async fn guard(State(host): State<String>, req: Request, next: Next) -> Response {
    let h = req.headers();
    let single =
        |name: &str, expected: &str| h.get_all(name).iter().count() == 1 && h[name] == expected;
    let mut res = if !single("host", &host)
        || (h.contains_key("origin") && !single("origin", &format!("http://{host}")))
    {
        Code::FORBIDDEN.into_response()
    } else {
        next.run(req).await
    };
    for (key, val) in [
        ("cache-control", "no-store"),
        ("x-content-type-options", "nosniff"),
        ("cross-origin-resource-policy", "same-origin"),
        (
            "content-security-policy",
            "default-src 'self'; frame-ancestors 'none'; base-uri 'none'",
        ),
    ] {
        res.headers_mut().insert(key, HeaderValue::from_static(val));
    }
    res
}

async fn browse(State(app): State<App>, Query(params): Query<HashMap<String, String>>) -> Response {
    let Ok(permit) = app.scans.try_acquire_owned() else {
        return Code::SERVICE_UNAVAILABLE.into_response();
    };
    match tokio::task::spawn_blocking(move || {
        let _permit = permit;
        app.library.browse(params)
    })
    .await
    {
        Ok(Ok(v)) => Json(v).into_response(),
        Ok(Err(e)) => media_error(e),
        Err(_) => media_error(Error::Internal),
    }
}
async fn payload(req: Request) -> Result<Value, Code> {
    let h = req.headers();
    let len = h
        .get("content-length")
        .and_then(|v| v.to_str().ok()?.parse::<usize>().ok())
        .unwrap_or(0);
    if !(1..=4096).contains(&len)
        || !h
            .get("content-type")
            .and_then(|v| v.to_str().ok()?.split(';').next())
            .is_some_and(|s| s.trim().eq_ignore_ascii_case("application/json"))
    {
        return Err(Code::BAD_REQUEST);
    }
    let data = tokio::time::timeout(Duration::from_secs(10), to_bytes(req.into_body(), 4096))
        .await
        .map_err(|_| Code::REQUEST_TIMEOUT)?
        .map_err(|_| Code::BAD_REQUEST)?;
    let value: Value = serde_json::from_slice(&data).map_err(|_| Code::BAD_REQUEST)?;
    if !value.is_object() {
        return Err(Code::BAD_REQUEST);
    }
    Ok(value)
}
async fn control(State(app): State<App>, uri: Uri, req: Request) -> Result<Response, Code> {
    let p = payload(req).await?;
    match uri.path() {
        "/api/joint"
        | "/api/joint/preview"
        | "/api/joint/content"
        | "/api/joint/comment"
        | "/api/joint/targets/release" => {
            let Some(theater) = app.theater else {
                return Ok(error(
                    Code::NOT_IMPLEMENTED,
                    "このサーバーでは共同鑑賞を利用できません",
                ));
            };
            Ok(delivery::api::command(&theater, &app.owner, uri.path(), p).await)
        }
        "/api/media/select" => {
            let _permit = app
                .probes
                .try_acquire()
                .map_err(|_| Code::SERVICE_UNAVAILABLE)?;
            let path = p["rel_path"].as_str().ok_or(Code::BAD_REQUEST)?;
            Ok(match app.library.select(path.into()).await {
                Ok(meta) => Json(meta).into_response(),
                Err(e) => media_error(e),
            })
        }
        "/api/session" => {
            let mid = p["media_id"].as_str().ok_or(Code::NOT_FOUND)?;
            let (_, _, meta) = app.library.verified(mid).map_err(|_| Code::NOT_FOUND)?;
            let view = app.owner.call(Operation::Create(mid.into(), meta)).await?;
            Ok((Code::CREATED, Json(view)).into_response())
        }
        _ => Err(Code::NOT_FOUND),
    }
}
async fn playback(
    State(app): State<App>,
    Path(sid): Path<String>,
    req: Request,
) -> Result<Json<Value>, Code> {
    app.owner
        .call(Operation::Update(sid, payload(req).await?))
        .await
        .map(Json)
}
async fn view(State(app): State<App>, Path(sid): Path<String>) -> Result<Json<Value>, Code> {
    app.owner.call(Operation::Read(sid)).await.map(Json)
}
async fn asset(method: Method, uri: Uri) -> Response {
    if method != Method::GET && method != Method::HEAD {
        return Code::NOT_FOUND.into_response();
    }
    const BASE: &str = include_str!("../../../web/css/base.css");
    const CSS: &str = include_str!("../../../web/css/theater.css");
    const PLAYER: &str = include_str!("../../../web/js/player.js");
    const JS: &str = include_str!("../../../web/js/theater.js");
    let css = "text/css; charset=utf-8";
    let js = "text/javascript; charset=utf-8";
    let (mime, body) = match uri.path() {
        "/" => (
            "text/html; charset=utf-8",
            Body::from(include_str!("../../../web/index.html")),
        ),
        "/css/base.css" => (css, Body::from(BASE)),
        "/css/theater.css" => (css, Body::from(CSS)),
        "/js/player.js" => (js, Body::from(PLAYER)),
        "/js/theater.js" => (js, Body::from(JS)),
        "/app.js" => (js, Body::from(format!("{PLAYER}\n{JS}"))),
        "/style.css" => (css, Body::from(format!("{BASE}\n{CSS}"))),
        "/assets/logo.png" => (
            "image/png",
            Body::from(include_bytes!("../../../web/assets/logo.png").as_slice()),
        ),
        _ => return Code::NOT_FOUND.into_response(),
    };
    ([("content-type", mime)], body).into_response()
}
/// The player without joint viewing.
pub fn router(library: Library, host: String) -> Router {
    let library = Arc::new(library);
    routes(library, host, Owner::start(None, false), None)
}
/// The same player with joint viewing, delivered to the mock only.
pub fn router_with_joint(
    library: Library,
    host: String,
    settings: joint::Settings,
) -> Result<(Router, joint::Theater), joint::Refusal> {
    router_with_delivery(library, host, settings, delivery::Settings::default())
}
pub fn router_with_delivery(
    library: Library,
    host: String,
    settings: joint::Settings,
    delivery: delivery::Settings,
) -> Result<(Router, joint::Theater), joint::Refusal> {
    settings.check()?;
    delivery.check()?;
    let library = Arc::new(library);
    let owner = Owner::start(Some((library.clone(), settings)), delivery.live.is_some());
    let theater = joint::Theater::new(library.clone(), owner.clone(), Arc::new(delivery));
    let router = routes(library, host, owner, Some(theater.clone()));
    Ok((router, theater))
}
fn routes(
    library: Arc<Library>,
    host: String,
    owner: Owner,
    theater: Option<joint::Theater>,
) -> Router {
    Router::new()
        .route("/health", get(|| async { Json(json!({"ok":true})) }))
        .route("/api/media", get(|| async { Json(json!([])) }))
        .route("/api/media/browse", get(browse))
        .route("/api/media/select", post(control))
        .route("/api/joint", post(control))
        .route("/api/joint/preview", post(control))
        .route("/api/joint/content", post(control))
        .route("/api/joint/comment", post(control))
        .route("/api/joint/targets/release", post(control))
        .route("/api/joint/targets/{id}", get(delivery::api::target))
        .route("/api/joint/capabilities", get(delivery::api::capabilities))
        .route("/api/joint/{sid}", get(delivery::api::state))
        .route("/api/joint/{sid}/comments", get(delivery::api::comments))
        .route(
            "/api/joint/{sid}/diagnostics",
            get(delivery::api::diagnostics),
        )
        .route("/media/{id}", get(stream::video))
        .route("/api/session", post(control))
        .route("/api/session/{sid}", get(view))
        .route("/api/session/{sid}/playback", post(playback))
        .fallback(asset)
        .layer(middleware::from_fn_with_state(host, guard))
        .with_state(App {
            library,
            owner,
            scans: Arc::new(Semaphore::new(4)),
            probes: Arc::new(Semaphore::new(2)),
            theater,
        })
}
