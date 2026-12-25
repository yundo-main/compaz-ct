//! 강의도구 서버(Rust/axum): 인증 + MediaMTX 연동 + 실시간 강의 도구.
//! API·메시지 규약은 docs/server-api.md 를 따른다. (이전 파이썬 서버는 legacy/python-server/)

pub mod accounts;
pub mod auth;
pub mod config;
pub mod discord;
pub mod dual;
mod proxy;
pub mod recorder;
pub mod records;
pub mod rooms;
pub mod tls;

use auth::Claims;
use axum::{
    Extension, Json, Router,
    body::Bytes,
    extract::{
        ConnectInfo, DefaultBodyLimit, Path, Query, Request, State, WebSocketUpgrade,
        ws::{Message, WebSocket},
    },
    http::{HeaderMap, HeaderValue, Method, StatusCode, header},
    middleware::{self, Next},
    response::{Html, IntoResponse, Response},
    routing::{any, get, post},
};
use config::Config;
use futures_util::{SinkExt, StreamExt};
use recorder::Recorder;
use records::{Msg, Records, Who};
use rooms::{Member, Poll, Room, Webhook, tally_of};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::sync::mpsc;

const INDEX_HTML: &str = include_str!("../../web/index.html");
const REPLAY_HTML: &str = include_str!("../../web/replay.html");

/// 판서 배경 종류(영상 위 / 흰색 / 칠판 초록 / 검정 / 모눈)
const BOARD_BGS: &[&str] = &["video", "white", "green", "black", "grid"];

/// 수강생 화면 공유 영상 경로: {방}__share
const SHARE_SUFFIX: &str = "__share";

/// 강사 전용 메시지 종류
const TEACHER_ONLY: &[&str] = &[
    "SHAPE", "ICON", "MOVE", "BOARD_BG", "SHARE_GRANT", "SHARE_DENY", "SHARE_STOP", "PEN_GRANT", "PEN_DENY", "PEN_REVOKE", "TEXT", "DRAW", "CLEAR", "SNIPPET", "QUIZ_START", "QUIZ_END", "QUESTION_DONE", "REC_START",
    "REC_STOP", "SURVEY_START", "SURVEY_END",
];

/// 강의자가 판서를 허용한 수강생도 쓸 수 있는 메시지(전체 지우기·배경 변경은 강의자만)
const PEN_ALLOWED: &[&str] = &["DRAW", "TEXT", "SHAPE", "ICON", "MOVE"];

#[derive(Clone)]
pub struct AppState {
    cfg: Arc<Config>,
    rooms: Arc<Mutex<HashMap<String, Room>>>,
    next_id: Arc<AtomicU64>,
    http: reqwest::Client,
    limits: Arc<Mutex<HashMap<String, (u32, Instant)>>>,
    hashing: Arc<tokio::sync::Semaphore>,
    rec: Records,
    discord: Arc<discord::Discord>,
}

pub fn build_app(cfg: Config) -> Router {
    let rec = cfg.accounts.records();
    let discord = Arc::new(discord::Discord::new(rec.setting(DISCORD_TOKEN).unwrap_or_default()));
    let state = AppState {
        rec,
        discord,
        cfg: Arc::new(cfg),
        rooms: Arc::default(),
        next_id: Arc::default(),
        http: reqwest::Client::new(),
        limits: Arc::default(),
        hashing: Arc::new(tokio::sync::Semaphore::new(4)),
    };
    let st = state.clone();
    tokio::spawn(async move {
        let api = st.cfg.discord_api.clone();
        st.discord.run(st.http.clone(), api, |m| from_discord(&st, m)).await
    });
    let rec = state.rec.clone();
    tokio::spawn(async move {
        let mut every = tokio::time::interval(Duration::from_secs(30));
        loop {
            every.tick().await;
            rec.tick();
        }
    });
    Router::new()
        .route("/", get(|| async { Html(INDEX_HTML) }))
        .route("/static/index.html", get(|| async { Html(INDEX_HTML) }))
        .route("/replay", get(|| async { Html(REPLAY_HTML) }))
        .route("/static/replay.html", get(|| async { Html(REPLAY_HTML) }))
        .route("/api/login", post(login))
        .route("/api/me", get(me))
        .route("/api/signup", post(signup))
        .route("/api/setup", get(setup_state).post(setup))
        .route("/api/accounts", get(accounts_list))
        .route("/api/accounts/{id}", post(accounts_manage))
        .route("/api/mediamtx/auth", post(mediamtx_auth))
        .route("/api/recordings", get(recordings))
        .route("/api/recordings/{room_id}/{file}", get(recording_events))
        .route("/api/chatlog/{room_id}", get(chatlog))
        .route("/api/polls/{room_id}", get(polls))
        .route("/api/lessons/{room_id}", get(lessons))
        .route("/api/lessons/{room_id}/{lesson}", get(lesson))
        .route("/api/attendance/{room_id}", get(attendance))
        .route("/api/discord/{room_id}", get(discord_get).post(discord_set))
        .route("/api/overlay", get(overlay_status).post(overlay_start))
        .route("/api/overlay/monitors", get(overlay_monitors))
        .route("/api/folder", get(folder_status).post(folder_open))
        .route("/api/youtube/status", get(yt_status))
        .route("/api/youtube/start", post(yt_start))
        .route("/api/youtube/stop", post(yt_stop))
        .route("/api/youtube/forget", post(yt_forget))
        .route("/api/webhook/{room_id}", get(webhook_get).post(webhook_set))
        .route("/api/upload/{room_id}", post(upload).layer(DefaultBodyLimit::max(MAX_UPLOAD)))
        .route("/api/files/{room_id}/{file_id}/{name}", get(download))
        .route("/api/clip/{room_id}", post(clip_add).layer(DefaultBodyLimit::max(dual::IMAGE_MAX)))
        .route("/api/clip/{room_id}/{id}", get(clip_get))
        .route("/ws/{room_id}", get(ws_upgrade))
        .route("/ca.crt", get(ca_cert))
        .route("/media/{*path}", any(proxy::media))
        .route("/playback/{*path}", any(proxy::playback))
        .with_state(state)
        .layer(middleware::from_fn(allow_app))
}

/// 강의도구 앱(app-rs)의 화면 주소. 화면이 앱 안에 있어 서버와 주소가 다르다. (Mac·리눅스 / Windows)
const APP_ORIGINS: [&str; 3] = ["tauri://localhost", "http://tauri.localhost", "https://tauri.localhost"];

/// 앱 화면에서 오는 요청만 허용한다(CORS). 다른 웹사이트에는 허용하지 않는다.
async fn allow_app(req: Request, next: Next) -> Response {
    let origin = req.headers().get(header::ORIGIN).filter(|o| APP_ORIGINS.iter().any(|a| o.as_bytes() == a.as_bytes())).cloned();
    let Some(origin) = origin else { return next.run(req).await };
    let ask = req.method() == Method::OPTIONS && req.headers().contains_key(header::ACCESS_CONTROL_REQUEST_METHOD);
    let mut res = if ask { StatusCode::NO_CONTENT.into_response() } else { next.run(req).await };
    let h = res.headers_mut();
    h.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, origin);
    h.append(header::VARY, HeaderValue::from_static("Origin"));
    h.insert(header::ACCESS_CONTROL_EXPOSE_HEADERS, HeaderValue::from_static("Location")); // 영상 연결을 끝낼 주소
    if ask {
        h.insert(header::ACCESS_CONTROL_ALLOW_METHODS, HeaderValue::from_static("GET, POST, PATCH, DELETE"));
        h.insert(header::ACCESS_CONTROL_ALLOW_HEADERS, HeaderValue::from_static("Content-Type"));
        h.insert("access-control-allow-private-network", HeaderValue::from_static("true"));
        h.insert(header::ACCESS_CONTROL_MAX_AGE, HeaderValue::from_static("600"));
    }
    res
}

// ---------- HTTP API ----------

fn api_err(code: StatusCode, msg: &str) -> Response {
    (code, Json(json!({ "detail": msg }))).into_response()
}

fn ndjson(text: String) -> Response {
    ([(header::CONTENT_TYPE, "application/x-ndjson")], text).into_response()
}

#[derive(Deserialize)]
struct TokenQuery {
    #[serde(default)]
    token: String,
}

// ---------- 계정 ----------

type Peer = Option<Extension<ConnectInfo<std::net::SocketAddr>>>;

#[derive(Deserialize)]
#[serde(default, rename_all = "camelCase")]
#[derive(Default)]
struct AccountBody {
    id: String,
    name: String,
    password: String,
    new_password: String,
}

const TRY_WINDOW: Duration = Duration::from_secs(60);

fn peer_ip(peer: &Peer) -> String {
    peer.as_ref().map(|Extension(ConnectInfo(a))| a.ip().to_string()).unwrap_or_default()
}

/// 1분 동안 `max`번 넘게 했는지. `add`면 한 번을 더한다.
fn too_many(st: &AppState, key: &str, max: u32, add: bool) -> bool {
    let mut m = st.limits.lock().unwrap_or_else(|e| e.into_inner());
    if m.len() > 5000 {
        m.retain(|_, (_, t)| t.elapsed() < TRY_WINDOW);
    }
    let live = m.get(key).filter(|(_, t)| t.elapsed() < TRY_WINDOW).copied();
    if add {
        let (n, t) = live.unwrap_or((0, Instant::now()));
        m.insert(key.to_string(), (n + 1, t));
    }
    live.is_some_and(|(n, _)| n >= max)
}

/// 비밀번호 해시는 일부러 느리므로, 강의 메시지를 막지 않게 따로 돌리고 한꺼번에 도는 수를 묶는다.
async fn hashed<T: Send + 'static>(st: &AppState, f: impl FnOnce(&accounts::Accounts) -> T + Send + 'static) -> Option<T> {
    let _permit = st.hashing.acquire().await.ok()?;
    let db = st.cfg.accounts.clone();
    tokio::task::spawn_blocking(move || f(&db)).await.ok()
}

fn code_err(code: StatusCode, kind: &str, msg: &str) -> Response {
    (code, Json(json!({ "detail": msg, "code": kind }))).into_response()
}

fn slow_down() -> Response {
    api_err(StatusCode::TOO_MANY_REQUESTS, "여러 번 틀려 잠시 막았습니다. 1분 뒤에 다시 해 주세요.")
}

/// 로그인. `newPassword`를 함께 보내면 비밀번호를 바꾸고 들어간다.
async fn login(State(st): State<AppState>, peer: Peer, Json(b): Json<AccountBody>) -> Response {
    let ip = peer_ip(&peer);
    let key = format!("login {ip} {}", b.id.trim().to_ascii_lowercase());
    let all = format!("login {ip}");
    if too_many(&st, &key, 5, false) || too_many(&st, &all, 60, false) {
        return slow_down();
    }
    let (id, pw) = (b.id, b.password);
    let Some(found) = hashed(&st, move |db| db.check(&id, &pw)).await else {
        return api_err(StatusCode::INTERNAL_SERVER_ERROR, "로그인하지 못했습니다.");
    };
    let Some(mut a) = found else {
        too_many(&st, &key, 5, true);
        too_many(&st, &all, 60, true);
        return api_err(StatusCode::UNAUTHORIZED, "아이디 또는 비밀번호가 올바르지 않습니다.");
    };
    match a.status.as_str() {
        "active" => {}
        "pending" => return code_err(StatusCode::FORBIDDEN, "pending", "강의자의 승인을 기다리고 있습니다."),
        _ => return code_err(StatusCode::FORBIDDEN, "blocked", "정지된 계정입니다. 강의자에게 문의하세요."),
    }
    if !b.new_password.is_empty() {
        let new = b.new_password;
        a = match hashed(&st, move |db| db.set_password(&a, &new)).await {
            Some(Ok(a)) => a,
            Some(Err(e)) => return api_err(StatusCode::BAD_REQUEST, e),
            None => return api_err(StatusCode::INTERNAL_SERVER_ERROR, "비밀번호를 바꾸지 못했습니다."),
        };
        kick(&st, &a.name); // 다른 곳에서 열려 있던 화면은 로그아웃한다
    } else if a.temp {
        return code_err(StatusCode::FORBIDDEN, "change", "임시 비밀번호입니다. 새 비밀번호를 정해 주세요.");
    }
    Json(json!({ "token": auth::make_token(&st.cfg, &a), "role": a.role, "name": a.name, "id": a.id })).into_response()
}

/// 새로고침한 화면이 다시 로그인하지 않아도 되는지 확인할 때 쓴다.
async fn me(State(st): State<AppState>, Query(q): Query<TokenQuery>) -> Response {
    match auth::verify_token(&st.cfg, &q.token) {
        Some(c) => Json(json!({"id": c.id, "name": c.name, "role": c.role})).into_response(),
        None => api_err(StatusCode::UNAUTHORIZED, "다시 로그인해 주세요."),
    }
}

/// 수강생 가입 신청. 강의자가 승인해야 들어올 수 있다.
async fn signup(State(st): State<AppState>, peer: Peer, Json(b): Json<AccountBody>) -> Response {
    // 한 공유기를 같이 쓰는 교실을 생각해 넉넉히 둔다
    if too_many(&st, &format!("signup {}", peer_ip(&peer)), 60, true) {
        return api_err(StatusCode::TOO_MANY_REQUESTS, "가입 신청이 너무 많습니다. 1분 뒤에 다시 해 주세요.");
    }
    match hashed(&st, move |db| db.signup(&b.id, &b.name, &b.password)).await {
        Some(Ok(())) => {
            notify_accounts(&st);
            Json(json!({"ok": true})).into_response()
        }
        Some(Err(e)) => api_err(StatusCode::BAD_REQUEST, e),
        None => api_err(StatusCode::INTERNAL_SERVER_ERROR, "가입하지 못했습니다."),
    }
}

/// 서버 PC에서 직접 연 화면인지. 주소 이름까지 확인해, 다른 사이트나 중계 서버를 거친 요청을 막는다.
fn from_this_pc(peer: &Peer, headers: &HeaderMap) -> bool {
    let loopback = peer.as_ref().is_some_and(|Extension(ConnectInfo(a))| a.ip().is_loopback());
    let host = headers.get(header::HOST).and_then(|h| h.to_str().ok()).unwrap_or("");
    let name = host.rsplit_once(':').filter(|(_, p)| p.chars().all(|c| c.is_ascii_digit())).map_or(host, |(h, _)| h);
    loopback && ["localhost", "127.0.0.1", "[::1]"].contains(&name) && !headers.contains_key("x-forwarded-for") && !headers.contains_key("forwarded")
}

/// 접속하는 기기에 설치할 로컬 인증기관의 공개 인증서(비밀이 아니다)
async fn ca_cert(State(st): State<AppState>) -> Response {
    match &st.cfg.ca_pem {
        Some(pem) => ([(header::CONTENT_TYPE, "application/x-x509-ca-cert"), (header::CONTENT_DISPOSITION, "attachment; filename=\"lecture-ca.crt\"")], pem.clone()).into_response(),
        None => api_err(StatusCode::NOT_FOUND, "Not Found"),
    }
}

async fn setup_state(State(st): State<AppState>, peer: Peer, headers: HeaderMap) -> Response {
    Json(json!({"needed": !st.cfg.accounts.has_staff(), "here": from_this_pc(&peer, &headers)})).into_response()
}

/// 첫 강의자 계정 만들기. 강의자가 한 명도 없을 때, 서버 PC에서만 된다.
async fn setup(State(st): State<AppState>, peer: Peer, headers: HeaderMap, Json(b): Json<AccountBody>) -> Response {
    if !from_this_pc(&peer, &headers) {
        return api_err(StatusCode::FORBIDDEN, "강의자 계정은 서버를 켠 컴퓨터에서 localhost로 접속해 만들어 주세요.");
    }
    match hashed(&st, move |db| db.setup(&b.id, &b.name, &b.password)).await {
        Some(Ok(())) => Json(json!({"ok": true})).into_response(),
        Some(Err(e)) => api_err(StatusCode::BAD_REQUEST, e),
        None => api_err(StatusCode::INTERNAL_SERVER_ERROR, "계정을 만들지 못했습니다."),
    }
}

async fn accounts_list(State(st): State<AppState>, Query(q): Query<TokenQuery>) -> Response {
    if let Err(r) = require_staff(&st, &q.token) {
        return r;
    }
    Json(json!({"accounts": st.cfg.accounts.list()})).into_response()
}

#[derive(Deserialize)]
struct ManageBody {
    action: String,
}

async fn accounts_manage(State(st): State<AppState>, Path(id): Path<String>, Query(q): Query<TokenQuery>, Json(b): Json<ManageBody>) -> Response {
    if let Err(r) = require_staff(&st, &q.token) {
        return r;
    }
    let name = st.cfg.accounts.get(&id).map(|a| a.name);
    let out = b.action == "block" || b.action == "reset";
    match hashed(&st, move |db| db.manage(&id, &b.action)).await {
        Some(Ok(temp)) => {
            if let Some(name) = name.filter(|_| out) {
                kick(&st, &name);
            }
            notify_accounts(&st);
            Json(json!({"ok": true, "password": temp})).into_response()
        }
        Some(Err(e)) => api_err(StatusCode::BAD_REQUEST, e),
        None => api_err(StatusCode::INTERNAL_SERVER_ERROR, "처리하지 못했습니다."),
    }
}

/// 열려 있는 강의자 화면에 가입 신청·계정 변경을 알린다.
fn notify_accounts(st: &AppState) {
    let msg = json!({"type": "ACCOUNTS", "payload": {"pending": st.cfg.accounts.pending()}});
    for m in lock(st).values().flat_map(|r| &r.members).filter(|m| auth::is_staff(&m.role)) {
        m.send(&msg);
    }
}

/// 이 말을 받은 연결은 내보낸 뒤 바로 닫는다(run_socket)
const KICKED: &str = r#"{"type":"KICKED","payload":{}}"#;

fn kick(st: &AppState, name: &str) {
    for m in lock(st).values().flat_map(|r| &r.members).filter(|m| m.name == name) {
        let _ = m.tx.send(KICKED.to_string());
    }
}

/// MediaMTX externalAuthenticationURL 요청 본문(일부). 모르는 필드는 무시한다.
#[derive(Deserialize, Default)]
#[serde(default)]
struct MediaMtxAuth {
    password: String,
    token: String,
    action: String,
    query: String,
    path: String,
}

/// publish는 강사/관리자만, read는 로그인한 누구나. 토큰은 token/password/query(token=)로 전달.
async fn mediamtx_auth(State(st): State<AppState>, Json(req): Json<MediaMtxAuth>) -> Response {
    let mut token = if req.token.is_empty() { req.password.clone() } else { req.token.clone() };
    if token.is_empty() {
        if let Some((_, rest)) = req.query.split_once("token=") {
            token = rest.split('&').next().unwrap_or("").to_string();
        }
    }
    let path = req.path.trim_start_matches('/');
    // 송출 서버용 토큰은 정해진 강의실의 실시간 영상만 읽는다
    if req.action == "read" && auth::verify_read_token(&st.cfg, &token).is_some_and(|room| room == path) {
        return Json(json!({})).into_response();
    }
    let Some(claims) = auth::verify_token(&st.cfg, &token) else {
        return api_err(StatusCode::UNAUTHORIZED, "Unauthorized");
    };
    if req.action == "publish" {
        let allowed = if let Some(room) = path.strip_suffix(SHARE_SUFFIX) {
            // 수강생 화면 공유 경로: 강의자가 허용해서 지금 발표자인 그 수강생만 올릴 수 있다
            !claims.is_staff()
                && lock(&st).get(room).is_some_and(|r| r.presenter.as_deref() == Some(claims.name.as_str()))
        } else {
            claims.is_staff()
        };
        if !allowed {
            return api_err(StatusCode::FORBIDDEN, "Forbidden");
        }
    }
    Json(json!({})).into_response()
}

fn require_staff(st: &AppState, token: &str) -> Result<Claims, Response> {
    auth::verify_token(&st.cfg, token)
        .filter(Claims::is_staff)
        .ok_or_else(|| api_err(StatusCode::FORBIDDEN, "강사만 접근할 수 있습니다."))
}

#[derive(Deserialize)]
struct RecordingsQuery {
    #[serde(default)]
    token: String,
    #[serde(default)]
    room: String,
}

/// 녹화 목록. 강의자는 전체(또는 한 강의실), 수강생은 강의실을 정해야 하고 그 강의실 것만 받는다.
async fn recordings(State(st): State<AppState>, Query(q): Query<RecordingsQuery>) -> Response {
    let Some(claims) = auth::verify_token(&st.cfg, &q.token) else {
        return api_err(StatusCode::UNAUTHORIZED, "다시 로그인해 주세요.");
    };
    if q.room.is_empty() && !claims.is_staff() {
        return api_err(StatusCode::FORBIDDEN, "강의실을 정해 주세요.");
    }
    let mut list = recorder::list_recordings(&st.cfg.recordings_dir);
    list.retain(|r| q.room.is_empty() || r["room"] == json!(q.room));
    let ms = st.rec.rec_ms();
    for r in &mut list {
        let key = (r["room"].as_str().unwrap_or("").to_string(), r["file"].as_str().unwrap_or("").to_string());
        r["ms"] = json!(ms.get(&key)); // 녹화 중이면 null
    }
    Json(list).into_response()
}

/// 다시보기용 이벤트 로그. 로그인한 사람이면 볼 수 있다.
async fn recording_events(
    State(st): State<AppState>,
    Path((room_id, file)): Path<(String, String)>,
    Query(q): Query<TokenQuery>,
) -> Response {
    if auth::verify_token(&st.cfg, &q.token).is_none() {
        return api_err(StatusCode::UNAUTHORIZED, "Unauthorized");
    }
    read_text_or_404(recorder::read_recording(&st.cfg.recordings_dir, &room_id, &file))
}

/// 방 채팅 로그. 강사만 조회 가능.
async fn chatlog(
    State(st): State<AppState>,
    Path(room_id): Path<String>,
    Query(q): Query<TokenQuery>,
) -> Response {
    if let Err(r) = require_staff(&st, &q.token) {
        return r;
    }
    lines_or_404(st.rec.all_chat(&room_id))
}

/// 끝난 퀴즈·설문 결과(JSONL). 강의자만.
async fn polls(State(st): State<AppState>, Path(room_id): Path<String>, Query(q): Query<TokenQuery>) -> Response {
    if let Err(r) = require_staff(&st, &q.token) {
        return r;
    }
    lines_or_404(st.rec.polls(&room_id))
}

// ---------- 수업 기록(강의자만) ----------

async fn lessons(State(st): State<AppState>, Path(room_id): Path<String>, Query(q): Query<TokenQuery>) -> Response {
    if let Err(r) = require_staff(&st, &q.token) {
        return r;
    }
    Json(st.rec.lessons(&room_id)).into_response()
}

async fn lesson(State(st): State<AppState>, Path((room_id, lesson)): Path<(String, i64)>, Query(q): Query<TokenQuery>) -> Response {
    if let Err(r) = require_staff(&st, &q.token) {
        return r;
    }
    Json(st.rec.lesson(&room_id, lesson)).into_response()
}

/// 한 강의실의 모든 수업 출석(전체 출석부 CSV용)
async fn attendance(State(st): State<AppState>, Path(room_id): Path<String>, Query(q): Query<TokenQuery>) -> Response {
    if let Err(r) = require_staff(&st, &q.token) {
        return r;
    }
    Json(json!({"attendance": st.rec.attendance(&room_id, None)})).into_response()
}

// ---------- 디스코드 ----------

const DISCORD_TOKEN: &str = "discord:token";

/// 디스코드 채널의 글을 그 채널과 이어진 강의실 채팅에 넣는다. 웹훅으로는 다시 내보내지 않는다(되돌아가지 않게).
fn from_discord(st: &AppState, m: discord::Incoming) {
    for room_id in st.rec.discord_rooms(&m.channel) {
        let mut extra = json!({"via": "discord"});
        if !m.links.is_empty() {
            extra["links"] = json!(m.links);
        }
        let mut payload = json!({"name": m.name, "text": m.text, "via": "discord"});
        if let Some(l) = extra.get("links") {
            payload["links"] = l.clone();
        }
        let mut rooms = lock(st);
        let room = rooms.entry(room_id.clone()).or_default();
        restore(st, room, &room_id);
        room.push_chat(payload.clone());
        room.broadcast(&json!({"type": "CHAT", "payload": payload}), None);
        if let Some(rec) = room.recorder.as_mut() {
            rec.write("CHAT", &payload, &m.name);
        }
        st.rec.message(&room_id, room.lesson, &Msg { name: &m.name, text: &m.text, to: None, extra: Some(extra) });
    }
}

/// 연결 상태. 봇 토큰은 돌려주지 않는다.
fn discord_view(st: &AppState, room: &str) -> Response {
    let s = st.discord.status();
    Json(json!({"hasToken": st.rec.setting(DISCORD_TOKEN).is_some(), "state": s.state, "detail": s.detail, "bot": s.bot,
        "channels": s.channels, "channel": st.rec.discord_channel(room)}))
    .into_response()
}

async fn discord_get(State(st): State<AppState>, Path(room_id): Path<String>, Query(q): Query<TokenQuery>) -> Response {
    if let Err(r) = require_staff(&st, &q.token) {
        return r;
    }
    discord_view(&st, &room_id)
}

#[derive(Deserialize)]
struct DiscordBody {
    /// 봇 토큰. 빈 글자면 지우고 연결을 끊는다.
    token: Option<String>,
    /// 이 강의실과 이을 채널 번호. 빈 글자면 연결을 푼다.
    channel: Option<String>,
}

async fn discord_set(State(st): State<AppState>, Path(room_id): Path<String>, Query(q): Query<TokenQuery>, Json(b): Json<DiscordBody>) -> Response {
    if let Err(r) = require_staff(&st, &q.token) {
        return r;
    }
    if let Some(t) = b.token {
        let t = t.trim();
        if t.len() > 200 || !t.chars().all(|c| c.is_ascii_alphanumeric() || "._-".contains(c)) {
            return api_err(StatusCode::BAD_REQUEST, "봇 토큰의 모양이 올바르지 않습니다. 복사한 값을 그대로 붙여 넣어 주세요.");
        }
        if !st.rec.set_setting(DISCORD_TOKEN, t) {
            return api_err(StatusCode::INTERNAL_SERVER_ERROR, "봇 토큰을 저장하지 못했습니다.");
        }
        st.discord.set_token(t.to_string());
    }
    if let Some(c) = b.channel {
        if c.len() > 25 || !c.chars().all(|c| c.is_ascii_digit()) {
            return api_err(StatusCode::BAD_REQUEST, "채널이 올바르지 않습니다.");
        }
        st.rec.link_discord(&room_id, &c);
    }
    discord_view(&st, &room_id)
}

// ---------- 녹화 폴더 열기 (서버 PC의 파일 탐색기) ----------

/// 폴더 창은 서버 PC에 뜨므로 화면 그림판처럼 서버 PC의 강의자만 쓴다
fn at_server_pc(st: &AppState, token: &str, peer: &Peer, headers: &HeaderMap) -> Result<bool, Response> {
    require_staff(st, token)?;
    Ok(peer.as_ref().is_some_and(|Extension(ConnectInfo(a))| is_own_ip(a.ip())) && !headers.contains_key("x-forwarded-for") && !headers.contains_key("forwarded"))
}

/// 강의실의 녹화 영상 폴더. 아직 녹화가 없으면 전체 녹화 폴더
fn video_folder(base: &std::path::Path, room: &str) -> std::path::PathBuf {
    let dir = recorder::safe_room(room).map(|r| base.join(r)).filter(|d| d.is_dir()).unwrap_or_else(|| base.to_path_buf());
    std::path::absolute(&dir).unwrap_or(dir)
}

#[derive(Deserialize)]
struct FolderQuery {
    #[serde(default)]
    token: String,
    #[serde(default)]
    room: String,
}

async fn folder_status(State(st): State<AppState>, Query(q): Query<FolderQuery>, peer: Peer, headers: HeaderMap) -> Response {
    match at_server_pc(&st, &q.token, &peer, &headers) {
        Ok(here) => Json(json!({"enabled": here})).into_response(),
        Err(r) => r,
    }
}

async fn folder_open(State(st): State<AppState>, Query(q): Query<FolderQuery>, peer: Peer, headers: HeaderMap) -> Response {
    match at_server_pc(&st, &q.token, &peer, &headers) {
        Ok(true) => {}
        Ok(false) => return api_err(StatusCode::FORBIDDEN, "서버 PC에서 접속한 강의자만 열 수 있습니다."),
        Err(r) => return r,
    }
    let dir = video_folder(&st.cfg.video_dir, &q.room);
    if !dir.is_dir() {
        return api_err(StatusCode::NOT_FOUND, "아직 녹화한 영상이 없습니다.");
    }
    let program = if cfg!(target_os = "macos") { "open" } else if cfg!(windows) { "explorer" } else { "xdg-open" };
    match std::process::Command::new(program).arg(&dir).stdin(std::process::Stdio::null()).spawn() {
        Ok(mut child) => {
            std::thread::spawn(move || child.wait());
            Json(json!({"ok": true, "path": dir.to_string_lossy()})).into_response()
        }
        Err(_) => api_err(StatusCode::INTERNAL_SERVER_ERROR, "폴더를 열지 못했습니다."),
    }
}

// ---------- 화면 그림판 (서버 PC에 투명 그림판 앱 띄우기) ----------

/// 이 컴퓨터의 주소인지. 서버 PC에서 `http://192.168.x.x`처럼 자기 IP로 접속해도 서버 PC로 본다.
/// 자기 주소에만 소켓을 열 수 있는 것을 이용한다. 다른 컴퓨터는 이 주소를 출발지로 TCP 연결을 맺을 수 없다.
fn is_own_ip(ip: std::net::IpAddr) -> bool {
    let ip = ip.to_canonical();
    ip.is_loopback() || (!ip.is_unspecified() && std::net::UdpSocket::bind((ip, 0)).is_ok())
}

/// 앱은 서버 PC의 화면에 뜨므로, 서버 PC에서 접속한 강의자만 쓸 수 있다. 실행 파일은 설정한 것만 띄운다.
fn overlay_app(st: &AppState, token: &str, peer: &Peer, headers: &HeaderMap) -> Result<Option<std::path::PathBuf>, Response> {
    require_staff(st, token)?;
    let local = peer.as_ref().is_some_and(|Extension(ConnectInfo(a))| is_own_ip(a.ip())) && !headers.contains_key("x-forwarded-for") && !headers.contains_key("forwarded");
    Ok(st.cfg.paint_app.clone().filter(|p| local && p.is_file()))
}

async fn overlay_status(State(st): State<AppState>, Query(q): Query<TokenQuery>, peer: Peer, headers: HeaderMap) -> Response {
    match overlay_app(&st, &q.token, &peer, &headers) {
        Ok(app) => Json(json!({"enabled": app.is_some()})).into_response(),
        Err(r) => r,
    }
}

/// 서버 PC의 모니터 배치. 앱이 JSON으로 알려 주는 것을 그대로 돌려준다.
async fn overlay_monitors(State(st): State<AppState>, Query(q): Query<TokenQuery>, peer: Peer, headers: HeaderMap) -> Response {
    let app = match overlay_app(&st, &q.token, &peer, &headers) {
        Ok(Some(app)) => app,
        Ok(None) => return api_err(StatusCode::FORBIDDEN, "서버 PC에서 접속한 강의자만 띄울 수 있습니다."),
        Err(r) => return r,
    };
    let run = tokio::process::Command::new(app).arg("--monitors").stdin(std::process::Stdio::null()).kill_on_drop(true).output();
    let list = match tokio::time::timeout(std::time::Duration::from_secs(5), run).await {
        Ok(Ok(out)) => serde_json::from_slice::<Value>(&out.stdout).ok().filter(Value::is_array),
        _ => None,
    };
    match list {
        Some(list) => Json(json!({"monitors": list})).into_response(),
        None => api_err(StatusCode::INTERNAL_SERVER_ERROR, "모니터 목록을 가져오지 못했습니다."),
    }
}

#[derive(Deserialize)]
struct OverlayStart {
    token: String,
    /// 띄울 모니터 번호. 없으면 마우스가 있는 모니터.
    monitor: Option<u32>,
}

async fn overlay_start(State(st): State<AppState>, Query(q): Query<OverlayStart>, peer: Peer, headers: HeaderMap) -> Response {
    let app = match overlay_app(&st, &q.token, &peer, &headers) {
        Ok(Some(app)) => app,
        Ok(None) => return api_err(StatusCode::FORBIDDEN, "서버 PC에서 접속한 강의자만 띄울 수 있습니다."),
        Err(r) => return r,
    };
    match std::process::Command::new(app).arg("--overlay").args(q.monitor.map(|n| format!("--monitor={n}"))).stdin(std::process::Stdio::null()).spawn() {
        Ok(mut child) => {
            std::thread::spawn(move || child.wait()); // 끝난 프로세스를 정리한다
            Json(json!({"ok": true})).into_response()
        }
        Err(_) => api_err(StatusCode::INTERNAL_SERVER_ERROR, "그림판을 실행하지 못했습니다."),
    }
}

// ---------- YouTube 재송출 (송출 서버 restream-rs로 전달) ----------

/// 송출 서버를 호출해 응답 JSON을 돌려준다. 설정이 없으면 503, 연결 실패면 502.
async fn restream_call(st: &AppState, method: reqwest::Method, path: &str, body: Option<Value>) -> Result<Value, Response> {
    let Some(base) = &st.cfg.restream_url else {
        return Err(api_err(StatusCode::SERVICE_UNAVAILABLE, "송출 서버가 설정되지 않았습니다(RESTREAM_URL 미설정)."));
    };
    let mut rb = reqwest::Client::new()
        .request(method, format!("{base}/api/restream/{path}"))
        .bearer_auth(&st.cfg.restream_secret);
    if let Some(b) = body {
        rb = rb.json(&b);
    }
    let res = match rb.send().await {
        Ok(r) => r,
        Err(_) => return Err(api_err(StatusCode::BAD_GATEWAY, "송출 서버에 연결할 수 없습니다.")),
    };
    let code = res.status();
    let v = res.json::<Value>().await.unwrap_or_else(|_| json!({}));
    if code.is_success() {
        Ok(v)
    } else {
        Err(api_err(
            StatusCode::from_u16(code.as_u16()).unwrap_or(StatusCode::BAD_GATEWAY),
            v.get("detail").and_then(Value::as_str).unwrap_or("송출 서버 오류"),
        ))
    }
}

/// 송출 상태. 기능이 꺼져 있으면 enabled:false (화면에서 버튼을 숨기는 신호).
async fn yt_status(State(st): State<AppState>, Query(q): Query<TokenQuery>) -> Response {
    let claims = match require_staff(&st, &q.token) {
        Ok(c) => c,
        Err(r) => return r,
    };
    if st.cfg.restream_url.is_none() {
        return Json(json!({ "enabled": false })).into_response();
    }
    match restream_call(&st, reqwest::Method::GET, "status", None).await {
        Ok(mut v) => {
            v["enabled"] = json!(true);
            v["saved"] = json!(st.rec.setting(&yt_key(&claims)).is_some());
            Json(v).into_response()
        }
        Err(r) => r,
    }
}

#[derive(Deserialize)]
struct YtBody {
    room: String,
    #[serde(default, rename = "streamKey")]
    stream_key: String,
    /// 이 키를 DB에 저장해 다음에 다시 쓴다
    #[serde(default)]
    remember: bool,
}

/// 저장한 스트림 키는 강의자마다 따로 둔다
fn yt_key(c: &Claims) -> String {
    format!("yt:{}", c.id)
}

/// 유튜브 스튜디오의 스트림 키 형식 검사
fn valid_stream_key(k: &str) -> bool {
    (1..=64).contains(&k.len()) && k.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

/// 송출 시작: 강의자가 입력한 스트림 키로 YouTube RTMP 주소를 만들고, MediaMTX가 읽을
/// 인증 토큰(이름 "restream", 읽기 전용)을 만들어 송출 서버에 넘긴다.
async fn yt_start(State(st): State<AppState>, Query(q): Query<TokenQuery>, Json(b): Json<YtBody>) -> Response {
    let claims = match require_staff(&st, &q.token) {
        Ok(c) => c,
        Err(r) => return r,
    };
    let Some(room) = recorder::safe_room(&b.room) else {
        return api_err(StatusCode::BAD_REQUEST, "방 이름이 올바르지 않습니다.");
    };
    let typed = !b.stream_key.is_empty();
    let key = if typed { b.stream_key } else { st.rec.setting(&yt_key(&claims)).unwrap_or_default() };
    if !valid_stream_key(&key) {
        return api_err(StatusCode::BAD_REQUEST, "스트림 키가 올바르지 않습니다(유튜브 스튜디오에서 복사한 값).");
    }
    let body = json!({
        "room": room,
        "dest": format!("rtmps://a.rtmps.youtube.com/live2/{key}"),
        "token": auth::make_read_token(&st.cfg, room),
    });
    match restream_call(&st, reqwest::Method::POST, "start", Some(body)).await {
        Ok(v) => {
            if typed && b.remember {
                st.rec.set_setting(&yt_key(&claims), &key);
            }
            Json(v).into_response()
        }
        Err(r) => r,
    }
}

/// 저장해 둔 내 스트림 키를 지운다.
async fn yt_forget(State(st): State<AppState>, Query(q): Query<TokenQuery>) -> Response {
    match require_staff(&st, &q.token) {
        Ok(c) => Json(json!({"ok": st.rec.set_setting(&yt_key(&c), "")})).into_response(),
        Err(r) => r,
    }
}

async fn yt_stop(State(st): State<AppState>, Query(q): Query<TokenQuery>, Json(b): Json<YtBody>) -> Response {
    if let Err(r) = require_staff(&st, &q.token) {
        return r;
    }
    let Some(room) = recorder::safe_room(&b.room) else {
        return api_err(StatusCode::BAD_REQUEST, "방 이름이 올바르지 않습니다.");
    };
    match restream_call(&st, reqwest::Method::POST, "stop", Some(json!({ "room": room }))).await {
        Ok(v) => Json(v).into_response(),
        Err(r) => r,
    }
}

// ---------- 채팅 웹훅 ----------

/// 공개 채팅을 방의 웹훅 주소로 전달한다. 실패해도 수업에 영향을 주지 않게 비동기로 보내고 결과는 무시한다.
fn fire_webhook(st: &AppState, room: &str, wh: &Option<Webhook>, name: &str, text: &str, file: Option<&Value>) {
    let Some(wh) = wh else { return };
    let body = match wh.format.as_str() {
        "discord" | "slack" => {
            let mut s = format!("**{name}**: {text}");
            if let Some(f) = file {
                let n = f["name"].as_str().unwrap_or("file");
                let size = f["size"].as_u64().unwrap_or(0);
                s += &format!("\n📎 {n} ({size}B)");
            }
            // 수강생이 @everyone을 써도 디스코드 전체 알림이 가지 않게 한다
            if wh.format == "discord" { json!({ "content": s, "allowed_mentions": {"parse": []} }) } else { json!({ "text": s }) }
        }
        _ => {
            let mut v = json!({
                "type": "chat", "room": room,
                "ts": chrono::Local::now().to_rfc3339(),
                "name": name, "text": text,
            });
            if let Some(f) = file {
                v["file"] = f.clone();
            }
            v
        }
    };
    let (http, url) = (st.http.clone(), wh.url.clone());
    tokio::spawn(async move {
        let _ = http.post(url).json(&body).timeout(std::time::Duration::from_secs(5)).send().await;
    });
}

const WEBHOOK_FORMATS: &[&str] = &["json", "discord", "slack"];

fn valid_webhook_url(u: &str) -> bool {
    (u.starts_with("http://") || u.starts_with("https://")) && u.len() <= 500 && !u.chars().any(char::is_whitespace)
}

/// 채팅 웹훅 설정 조회(강의자만)
async fn webhook_get(State(st): State<AppState>, Path(room_id): Path<String>, Query(q): Query<TokenQuery>) -> Response {
    if let Err(r) = require_staff(&st, &q.token) {
        return r;
    }
    match lock(&st).get(&room_id).and_then(|r| r.webhook.clone()) {
        Some(w) => Json(json!({ "url": w.url, "format": w.format })).into_response(),
        None => Json(json!({ "url": "", "format": "json" })).into_response(),
    }
}

#[derive(Deserialize)]
struct WebhookBody {
    #[serde(default)]
    url: String,
    #[serde(default)]
    format: String,
}

/// 채팅 웹훅 설정/해제(강의자만). url이 비어 있으면 해제.
/// chatlogs/{방}/webhook.json에 저장해 서버 재시작 후에도 유지한다.
async fn webhook_set(
    State(st): State<AppState>,
    Path(room_id): Path<String>,
    Query(q): Query<TokenQuery>,
    Json(b): Json<WebhookBody>,
) -> Response {
    if let Err(r) = require_staff(&st, &q.token) {
        return r;
    }
    if recorder::safe_room(&room_id).is_none() {
        return api_err(StatusCode::BAD_REQUEST, "방 이름이 올바르지 않습니다.");
    }
    let url = b.url.trim();
    if !url.is_empty() && !valid_webhook_url(url) {
        return api_err(StatusCode::BAD_REQUEST, "웹훅 주소는 http(s):// 여야 합니다.");
    }
    let format = if b.format.is_empty() { "json" } else { b.format.as_str() };
    if !WEBHOOK_FORMATS.contains(&format) {
        return api_err(StatusCode::BAD_REQUEST, "지원하지 않는 형식입니다(json, discord, slack).");
    }
    if !recorder::save_webhook(&st.cfg.chatlog_dir, &room_id, url, format) {
        return api_err(StatusCode::INTERNAL_SERVER_ERROR, "웹훅 설정을 저장하지 못했습니다.");
    }
    let mut rooms = lock(&st);
    let room = rooms.entry(room_id).or_default();
    room.webhook = if url.is_empty() { None } else { Some(Webhook { url: url.to_string(), format: format.to_string() }) };
    Json(json!({ "ok": true, "url": url, "format": format })).into_response()
}

// ---------- 채팅 첨부 파일 ----------

const MAX_UPLOAD: usize = 20 * 1024 * 1024; // 20MB
const BLOCKED_EXT: &[&str] = &["exe", "bat", "cmd", "com", "scr", "msi", "ps1", "vbs", "jar", "app", "dmg", "sh"];
const INLINE_EXT: &[(&str, &str)] =
    &[("png", "image/png"), ("jpg", "image/jpeg"), ("jpeg", "image/jpeg"), ("gif", "image/gif"), ("webp", "image/webp")];

/// 경로 구분자·제어문자·특수문자를 없애 안전한 파일 이름으로 만든다(100자). 파이썬 서버와 같은 규칙.
pub fn clean_filename(name: &str) -> String {
    let base = name.rsplit(['/', '\\']).next().unwrap_or("");
    let cleaned: String =
        base.chars().filter(|c| !c.is_control()).map(|c| if ":*?\"<>|".contains(c) { '_' } else { c }).collect();
    let trim = |s: &str| s.trim_matches(|c| c == ' ' || c == '.').to_string();
    let cut: String = trim(&cleaned).chars().take(100).collect();
    let cut = trim(&cut);
    if cut.is_empty() { "file".into() } else { cut }
}

fn ext_of(name: &str) -> String {
    name.rsplit_once('.').map(|(_, e)| e.to_lowercase()).unwrap_or_default()
}

#[derive(Deserialize)]
struct UploadQuery {
    #[serde(default)]
    token: String,
    #[serde(default)]
    name: String,
}

/// 본문은 파일 바이트 그대로. 올리면 방 전원에게 CHAT(file 포함)으로 알린다.
async fn upload(
    State(st): State<AppState>,
    Path(room_id): Path<String>,
    Query(q): Query<UploadQuery>,
    body: Bytes,
) -> Response {
    let Some(claims) = auth::verify_token(&st.cfg, &q.token) else {
        return api_err(StatusCode::UNAUTHORIZED, "Unauthorized");
    };
    let Some(room_dir) = recorder::safe_room(&room_id) else {
        return api_err(StatusCode::BAD_REQUEST, "올릴 수 없는 방 이름입니다.");
    };
    if !lock(&st).get(&room_id).is_some_and(|r| r.members.iter().any(|m| m.name == claims.name)) {
        return api_err(StatusCode::FORBIDDEN, "방에 입장한 사람만 올릴 수 있습니다.");
    }
    let fname = clean_filename(if q.name.is_empty() { "file" } else { &q.name });
    if fname.contains('.') && BLOCKED_EXT.contains(&ext_of(&fname).as_str()) {
        return api_err(StatusCode::BAD_REQUEST, "이 형식의 파일은 올릴 수 없습니다.");
    }
    if body.is_empty() {
        return api_err(StatusCode::BAD_REQUEST, "빈 파일입니다.");
    }
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    let seq = st.next_id.fetch_add(1, Ordering::Relaxed);
    let fid = format!("{:012x}", (nanos.wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ seq) & 0xffff_ffff_ffff);
    let folder = st.cfg.upload_dir.join(room_dir).join(&fid);
    if tokio::fs::create_dir_all(&folder).await.is_err() || tokio::fs::write(folder.join(&fname), &body).await.is_err() {
        return api_err(StatusCode::INTERNAL_SERVER_ERROR, "파일을 저장하지 못했습니다.");
    }
    let file = json!({"id": fid, "name": fname, "size": body.len()});
    let payload = json!({"name": claims.name, "text": "", "file": file});
    {
        let mut rooms = lock(&st);
        if let Some(room) = rooms.get_mut(&room_id) {
            room.push_chat(payload.clone());
            room.broadcast(&json!({"type": "CHAT", "payload": payload}), None);
            if let Some(rec) = room.recorder.as_mut() {
                rec.write("CHAT", &payload, &claims.name);
            }
            fire_webhook(&st, &room_id, &room.webhook, &claims.name, "", Some(&file));
            st.rec.message(&room_id, room.lesson, &Msg { name: &claims.name, extra: Some(json!({"file": file})), ..Default::default() });
            st.rec.file(&room_id, room.lesson, &claims.name, &file);
        }
    }
    Json(file).into_response()
}

#[derive(Deserialize)]
struct DownloadQuery {
    #[serde(default)]
    token: String,
    #[serde(default)]
    inline: u8,
}

fn percent_encode(s: &str) -> String {
    s.bytes()
        .map(|b| if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) { (b as char).to_string() } else { format!("%{b:02X}") })
        .collect()
}

async fn download(
    State(st): State<AppState>,
    Path((room_id, file_id, name)): Path<(String, String, String)>,
    Query(q): Query<DownloadQuery>,
) -> Response {
    if auth::verify_token(&st.cfg, &q.token).is_none() {
        return api_err(StatusCode::UNAUTHORIZED, "Unauthorized");
    }
    let valid_id = file_id.len() == 12 && file_id.chars().all(|c| matches!(c, '0'..='9' | 'a'..='f'));
    let Some(room_dir) = recorder::safe_room(&room_id).filter(|_| valid_id && clean_filename(&name) == name) else {
        return api_err(StatusCode::NOT_FOUND, "Not Found");
    };
    let Ok(bytes) = tokio::fs::read(st.cfg.upload_dir.join(room_dir).join(&file_id).join(&name)).await else {
        return api_err(StatusCode::NOT_FOUND, "Not Found");
    };
    let ext = ext_of(&name);
    // 이미지 미리보기만 화면에 직접 표시하고, 나머지는 항상 내려받기로 처리한다
    let inline_type = INLINE_EXT.iter().find(|(e, _)| *e == ext).map(|(_, t)| *t).filter(|_| q.inline != 0);
    let (ctype, disp) = match inline_type {
        Some(t) => (t, "inline".to_string()),
        None => ("application/octet-stream", format!("attachment; filename=\"download\"; filename*=UTF-8''{}", percent_encode(&name))),
    };
    (
        [(header::CONTENT_TYPE, ctype.to_string()), (header::CONTENT_DISPOSITION, disp), (header::X_CONTENT_TYPE_OPTIONS, "nosniff".to_string())],
        bytes,
    )
        .into_response()
}

fn lines_or_404(rows: Vec<Value>) -> Response {
    if rows.is_empty() {
        return api_err(StatusCode::NOT_FOUND, "Not Found");
    }
    ndjson(rows.iter().map(|v| format!("{v}\n")).collect())
}

fn read_text_or_404(path: Option<std::path::PathBuf>) -> Response {
    match path.and_then(|p| std::fs::read_to_string(p).ok()) {
        Some(text) => ndjson(text),
        None => api_err(StatusCode::NOT_FOUND, "Not Found"),
    }
}

// ---------- WebSocket ----------

// ---------- 클립보드 공유 (같은 아이디의 두 컴퓨터) ----------

#[derive(Deserialize)]
struct DevQuery {
    #[serde(default)]
    token: String,
    /// 컴퓨터 번호
    #[serde(default)]
    dev: String,
}

/// 본문은 글(text/plain) 또는 이미지 바이트. 같은 아이디로 들어와 있는 화면에만 알린다.
async fn clip_add(State(st): State<AppState>, Path(room_id): Path<String>, Query(q): Query<DevQuery>, headers: HeaderMap, body: Bytes) -> Response {
    let Some(claims) = auth::verify_token(&st.cfg, &q.token) else {
        return api_err(StatusCode::UNAUTHORIZED, "Unauthorized");
    };
    let is_text = headers.get(header::CONTENT_TYPE).and_then(|v| v.to_str().ok()).is_some_and(|t| t.starts_with("text/plain"));
    let mime = if is_text {
        match std::str::from_utf8(&body) {
            Ok(t) if t.trim().is_empty() => return api_err(StatusCode::BAD_REQUEST, "빈 내용입니다."),
            Ok(t) if t.chars().count() > dual::TEXT_MAX => return api_err(StatusCode::PAYLOAD_TOO_LARGE, "글은 10만 자까지 보낼 수 있습니다."),
            Ok(_) => "text/plain",
            Err(_) => return api_err(StatusCode::BAD_REQUEST, "읽을 수 없는 글입니다."),
        }
    } else {
        match dual::image_type(&body) {
            Some(m) => m,
            None => return api_err(StatusCode::BAD_REQUEST, "글과 이미지(PNG, JPG, GIF, WebP)만 보낼 수 있습니다."),
        }
    };
    let mut rooms = lock(&st);
    if rooms.values().map(Room::clip_bytes).sum::<usize>() + body.len() > dual::TOTAL_BYTES {
        return api_err(StatusCode::SERVICE_UNAVAILABLE, "지금은 클립보드가 가득 찼습니다. 잠시 뒤에 다시 해 주세요.");
    }
    let id = st.next_id.fetch_add(1, Ordering::Relaxed);
    let clip = dual::Clip { id, dev: dual::clean_dev(&q.dev), at: records::now(), mime, data: body };
    if !rooms.get_mut(&room_id).is_some_and(|r| r.add_clip(&claims.id, clip)) {
        return api_err(StatusCode::FORBIDDEN, "강의실에 들어와 있는 수강생만 쓸 수 있습니다.");
    }
    Json(json!({"id": id})).into_response()
}

async fn clip_get(State(st): State<AppState>, Path((room_id, id)): Path<(String, u64)>, Query(q): Query<TokenQuery>) -> Response {
    let Some(claims) = auth::verify_token(&st.cfg, &q.token) else {
        return api_err(StatusCode::UNAUTHORIZED, "Unauthorized");
    };
    let found = lock(&st)
        .get(&room_id)
        .and_then(|r| r.duals.get(&claims.id))
        .and_then(|d| d.clips.iter().find(|c| c.id == id))
        .map(|c| (c.mime, c.data.clone()));
    match found {
        Some((mime, data)) => (
            [(header::CONTENT_TYPE, mime), (header::X_CONTENT_TYPE_OPTIONS, "nosniff"), (header::CACHE_CONTROL, "no-store")],
            data,
        )
            .into_response(),
        None => api_err(StatusCode::NOT_FOUND, "지워진 내용입니다."),
    }
}

async fn ws_upgrade(
    ws: WebSocketUpgrade,
    State(st): State<AppState>,
    Path(room_id): Path<String>,
    Query(q): Query<DevQuery>,
) -> Response {
    // 토큰이 잘못되면 연결 자체를 거절한다.
    let Some(claims) = auth::verify_token(&st.cfg, &q.token) else {
        return StatusCode::FORBIDDEN.into_response();
    };
    ws.on_upgrade(move |socket| run_socket(st, room_id, claims, q, socket))
}

/// 메시지를 보낸 사람 정보
struct Me {
    id: String,
    name: String,
    role: String,
    /// 이 연결이 있는 컴퓨터 번호(없으면 빈 글자)
    dev: String,
    tx: mpsc::UnboundedSender<String>,
}

impl Me {
    fn send(&self, msg: Value) {
        let _ = self.tx.send(msg.to_string());
    }
    /// 같은 아이디로 연 다른 화면에도 내가 고른 답을 표시한다
    fn sync_answer(&self, room: &Room, kind: &str, choice: usize) {
        for m in room.members.iter().filter(|m| m.account == self.id && !m.tx.same_channel(&self.tx)) {
            m.send(&json!({"type": "MY_ANSWER", "payload": {"kind": kind, "choice": choice}}));
        }
    }
    fn error(&self, message: &str) {
        self.send(json!({"type": "ERROR", "payload": {"message": message}}));
    }
}

async fn run_socket(st: AppState, room_id: String, claims: Claims, q: DevQuery, socket: WebSocket) {
    let (mut sink, mut stream) = socket.split();
    let (tx, mut rx) = mpsc::unbounded_channel::<String>();
    // 쓰기 전용 태스크: 방에서 온 메시지를 이 연결로 내보낸다.
    let mut writer = tokio::spawn(async move {
        while let Some(text) = rx.recv().await {
            let kicked = text == KICKED;
            if sink.send(Message::Text(text.into())).await.is_err() || kicked {
                break;
            }
        }
        let _ = sink.close().await;
    });

    let id = st.next_id.fetch_add(1, Ordering::Relaxed);
    let me = Me { id: claims.id.clone(), name: claims.name.clone(), role: claims.role.clone(), dev: dual::clean_dev(&q.dev), tx: tx.clone() };
    join_room(&st, &room_id, id, &me, me.dev.clone());
    // 들어오는 사이에 정지되었으면 내보낸다
    if auth::verify_token(&st.cfg, &q.token).is_none() {
        let _ = tx.send(KICKED.to_string());
    }

    loop {
        let frame = tokio::select! {
            _ = &mut writer => break, // 내보냈거나 연결이 끊겼다
            f = stream.next() => match f { Some(Ok(f)) => f, _ => break },
        };
        match frame {
            Message::Text(text) => {
                if let Ok(msg) = serde_json::from_str::<Value>(&text) {
                    handle(&st, &room_id, &me, msg);
                }
            }
            Message::Close(_) => break,
            _ => {}
        }
    }
    leave_room(&st, &room_id, id);
}

fn lock(st: &AppState) -> std::sync::MutexGuard<'_, HashMap<String, Room>> {
    st.rooms.lock().unwrap_or_else(|e| e.into_inner())
}

/// 서버를 켠 뒤 처음 쓰는 방이면 저장된 대화(최근 200줄)와 웹훅 설정을 불러온다
fn restore(st: &AppState, room: &mut Room, room_id: &str) {
    if room.chat_loaded {
        return;
    }
    room.chat_loaded = true;
    for item in st.rec.recent_chat(room_id, rooms::CHAT_HISTORY_MAX) {
        room.push_chat(item);
    }
    if let Some((url, fmt)) = recorder::load_webhook(&st.cfg.chatlog_dir, room_id) {
        room.webhook = Some(Webhook { url, format: fmt });
    }
}

fn join_room(st: &AppState, room_id: &str, id: u64, me: &Me, dev: String) {
    let mut rooms = lock(st);
    let room = rooms.entry(room_id.to_string()).or_default();
    room.members.push(Member { id, tx: me.tx.clone(), name: me.name.clone(), role: me.role.clone(), account: me.id.clone(), dev: dev.clone(), visit: None });
    // 강의자가 들어오면 수업이 시작되고, 먼저 와 있던 사람도 그때부터 출석으로 센다
    if room.lesson.is_none() && auth::is_staff(&me.role) {
        room.lesson = st.rec.open_lesson(room_id);
    }
    if let Some(lesson) = room.lesson {
        for m in room.members.iter_mut().filter(|m| m.visit.is_none()) {
            m.visit = st.rec.arrive(lesson, &Who { id: &m.account, name: &m.name, role: &m.role });
        }
    }
    restore(st, room, room_id);
    room.broadcast_members();

    // 늦게 입장한 사람에게 현재 상태 전달
    let chat: Vec<&Value> = room
        .chat_history
        .iter()
        .filter(|c| {
            let to = c.get("to").and_then(Value::as_str).unwrap_or("");
            to.is_empty() || to == me.name || c["name"] == json!(me.name)
        })
        .collect();
    me.send(json!({"type": "STATE", "payload": {
        "role": me.role,
        "quiz": room.quiz.as_ref().map(|q| q.public()),
        "tally": tally_of(&room.quiz),
        "survey": room.survey.as_ref().map(|s| s.public()),
        "surveyTally": tally_of(&room.survey),
        "questions": room.questions,
        "recording": room.recorder.is_some(),
        "rec": room.recorder.as_ref().map(Recorder::info),
        "share": room.share_state(auth::is_staff(&me.role), &me.name),
        "pen": room.pen_state(auth::is_staff(&me.role), &me.name),
        "boardBg": if room.board_bg.is_empty() { "video" } else { room.board_bg.as_str() },
        "board": room.board,
        "chat": chat,
        "myQuiz": room.quiz.as_ref().and_then(|q| q.choice(&me.name)),
        "mySurvey": room.survey.as_ref().and_then(|s| s.choice(&me.name)),
    }}));
    if !dev.is_empty() {
        room.sync_dual(&me.id);
        if room.duals.get(&me.id).is_some_and(|d| !d.clips.is_empty()) {
            me.send(room.clips(&me.id));
        }
    }
}

fn stop_recording(st: &AppState, room_id: &str, rec: Recorder) {
    let file = rec.file_name().to_string();
    st.rec.rec_stop(room_id, &file, rec.stop());
}

fn leave_room(st: &AppState, room_id: &str, id: u64) {
    let mut rooms = lock(st);
    let Some(room) = rooms.get_mut(room_id) else { return };
    let left = room.members.iter().find(|m| m.id == id).map(|m| m.name.clone());
    let account = room.members.iter().find(|m| m.id == id).map(|m| m.account.clone());
    if let Some(visit) = room.members.iter().find(|m| m.id == id).and_then(|m| m.visit) {
        st.rec.leave(visit);
    }
    room.members.retain(|m| m.id != id);
    room.broadcast_members();
    if let Some(a) = account {
        room.sync_dual(&a);
    }
    if !room.members.iter().any(|m| auth::is_staff(&m.role)) {
        if let Some(lesson) = room.lesson.take() {
            st.rec.close_lesson(lesson);
            room.members.iter_mut().for_each(|m| m.visit = None);
        }
    }
    // 공유 중이거나 요청 중이던 수강생이 완전히 나가면 정리한다
    if let Some(name) = left.filter(|n| !room.members.iter().any(|m| m.name == *n)) {
        let was_presenter = room.presenter.as_deref() == Some(name.as_str());
        let was_requesting = room.share_requests.contains(&name);
        if was_presenter {
            room.presenter = None;
        }
        room.share_requests.retain(|n| *n != name);
        if was_presenter || was_requesting {
            room.broadcast_share();
        }
        // 나갔다 들어오면 판서 허용은 다시 받아야 한다
        room.stroke_oid.remove(&name);
        if room.drawers.contains(&name) || room.draw_requests.contains(&name) {
            room.drawers.retain(|n| *n != name);
            room.draw_requests.retain(|n| *n != name);
            room.broadcast_pen();
        }
    }
    // 강사가 모두 나가면 녹화 파일을 안전하게 닫는다
    if !room.members.iter().any(|m| m.role == "teacher") {
        if let Some(rec) = room.recorder.take() {
            stop_recording(st, room_id, rec);
            room.broadcast(&json!({"type": "REC_STATE", "payload": {"recording": false}}), None);
        }
    }
}

// ---------- 메시지 처리 ----------

/// 파이썬의 `str(v)`에 해당: 문자열은 그대로, 그 밖의 값은 JSON 표기.
fn py_str(v: Option<&Value>) -> String {
    match v {
        None => String::new(),
        Some(Value::String(s)) => s.clone(),
        Some(other) => other.to_string(),
    }
}

fn trunc(s: String, max_chars: usize) -> String {
    if s.chars().count() <= max_chars { s } else { s.chars().take(max_chars).collect() }
}

fn truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64() != Some(0.0),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(o)) => !o.is_empty(),
    }
}

/// 판서 텍스트: 좌표·크기는 범위로 제한하고 색은 #rrggbb만 허용한다. 길이는 200자까지.
fn clean_text(p: &Value) -> Value {
    let num = |k: &str, default: f64, lo: f64, hi: f64| {
        p.get(k).and_then(Value::as_f64).map(|x| x.clamp(lo, hi)).unwrap_or(default)
    };
    let color = p.get("color").and_then(Value::as_str).filter(|c| {
        c.len() == 7 && c.starts_with('#') && c[1..].chars().all(|ch| ch.is_ascii_hexdigit())
    });
    json!({
        "x": num("x", 0.0, 0.0, 1.0),
        "y": num("y", 0.0, 0.0, 1.0),
        "text": trunc(py_str(p.get("text")), 200),
        "color": color.unwrap_or("#ff3b30"),
        "size": num("size", 0.032, 0.01, 0.15),
    })
}

const DRAW_MODES: &[&str] = &["pen", "dash", "highlight", "erase"]; // 실선 펜 / 점선 펜 / 형광펜 / 지우개

/// 판서 점: 좌표·굵기는 범위로 제한하고 색은 #rrggbb만, 종류는 정해진 값만 허용한다. 굵기 w는 화면 높이에 대한 비율.
fn clean_draw(p: &Value) -> Value {
    let mode = p.get("mode").and_then(Value::as_str).filter(|m| DRAW_MODES.contains(m)).unwrap_or("pen");
    json!({
        "x": num_of(p, "x", 0.0, 0.0, 1.0), "y": num_of(p, "y", 0.0, 0.0, 1.0),
        "color": color_of(p),
        "isDragging": p.get("isDragging") == Some(&json!(true)),
        "mode": mode,
        "w": num_of(p, "w", 0.005, 0.001, 0.2),
    })
}

const SHAPE_KINDS: &[&str] = &["line", "arrow", "rect", "ellipse"];
const ICON_NAMES: &[&str] = &["check", "x", "star", "question", "bang", "heart", "bulb", "arrow", "flag", "smile"];

fn color_of(p: &Value) -> &str {
    p.get("color")
        .and_then(Value::as_str)
        .filter(|c| c.len() == 7 && c.starts_with('#') && c[1..].chars().all(|ch| ch.is_ascii_hexdigit()))
        .unwrap_or("#ff3b30")
}

fn num_of(p: &Value, k: &str, default: f64, lo: f64, hi: f64) -> f64 {
    p.get(k).and_then(Value::as_f64).map(|x| x.clamp(lo, hi)).unwrap_or(default)
}

/// 도형: 종류는 정해진 값만, 좌표는 0~1로 제한한다. 잘못된 값이면 None.
fn clean_shape(p: &Value) -> Option<Value> {
    let kind = p.get("kind").and_then(Value::as_str).filter(|k| SHAPE_KINDS.contains(k))?;
    Some(json!({
        "kind": kind,
        "x1": num_of(p, "x1", 0.0, 0.0, 1.0), "y1": num_of(p, "y1", 0.0, 0.0, 1.0),
        "x2": num_of(p, "x2", 0.0, 0.0, 1.0), "y2": num_of(p, "y2", 0.0, 0.0, 1.0),
        "color": color_of(p),
        "fill": p.get("fill") == Some(&json!(true)),
        "w": num_of(p, "w", 0.005, 0.001, 0.2),
    }))
}

/// 아이콘: 이름은 정해진 값만, 위치·크기는 범위로 제한한다. 잘못된 값이면 None.
fn clean_icon(p: &Value) -> Option<Value> {
    let icon = p.get("icon").and_then(Value::as_str).filter(|k| ICON_NAMES.contains(k))?;
    Some(json!({
        "icon": icon,
        "x": num_of(p, "x", 0.5, 0.0, 1.0), "y": num_of(p, "y", 0.5, 0.0, 1.0),
        "size": num_of(p, "size", 0.08, 0.02, 0.4),
        "color": color_of(p),
    }))
}

/// 이동: 개체 번호와 이동량(화면 비율). 번호가 없거나 숫자가 아니면 None.
fn clean_move(p: &Value) -> Option<Value> {
    let oid = p.get("oid").and_then(Value::as_u64)?;
    Some(json!({"oid": oid, "dx": num_of(p, "dx", 0.0, -1.0, 1.0), "dy": num_of(p, "dy", 0.0, -1.0, 1.0)}))
}

/// 보관 중인 판서(board)에서 번호가 같은 개체를 dx, dy만큼 옮긴다. 늦게 입장한 사람도 옮겨진 위치로 받는다.
fn apply_move(board: &mut std::collections::VecDeque<Value>, oid: u64, dx: f64, dy: f64) {
    fn shift(pl: &mut Value, kx: &str, ky: &str, dx: f64, dy: f64) {
        if let Some(x) = pl[kx].as_f64() {
            pl[kx] = json!(x + dx);
        }
        if let Some(y) = pl[ky].as_f64() {
            pl[ky] = json!(y + dy);
        }
    }
    for item in board.iter_mut() {
        let ty = item["type"].as_str().unwrap_or("").to_string();
        let pl = &mut item["payload"];
        if pl["oid"].as_u64() != Some(oid) {
            continue;
        }
        match ty.as_str() {
            "TEXT" | "ICON" | "DRAW" => shift(pl, "x", "y", dx, dy),
            "SHAPE" => {
                shift(pl, "x1", "y1", dx, dy);
                shift(pl, "x2", "y2", dx, dy);
            }
            _ => {}
        }
    }
}

fn choice_in_range(p: &Value, option_count: usize) -> Option<usize> {
    let idx = p.get("choice")?.as_i64()?;
    (0 <= idx && (idx as usize) < option_count).then_some(idx as usize)
}

fn handle(st: &AppState, room_id: &str, me: &Me, msg: Value) {
    let t = msg.get("type").and_then(Value::as_str).unwrap_or("").to_string();
    let p = msg.get("payload").cloned().unwrap_or_else(|| json!({}));
    let t = t.as_str();

    let pen_ok = || PEN_ALLOWED.contains(&t) && lock(st).get(room_id).is_some_and(|r| r.drawers.contains(&me.name));
    if TEACHER_ONLY.contains(&t) && !auth::is_staff(&me.role) && !pen_ok() {
        me.error("강사만 사용할 수 있습니다.");
        return;
    }

    // 내 두 컴퓨터 사이의 일은 녹화에 남기지 않는다
    if t == "DUAL_REMOTE" {
        // 수강생 기능이다
        if !auth::is_staff(&me.role) {
            if let Some(room) = lock(st).get(room_id) {
                room.dual_remote(&me.id, &me.dev, &p);
            }
        }
        return;
    }
    if matches!(t, "DUAL_SWAP" | "DUAL_OFF" | "CLIP_CLEAR") {
        if let Some(room) = lock(st).get_mut(room_id) {
            match t {
                "DUAL_SWAP" => room.dual_swap(&me.id),
                "DUAL_OFF" => room.dual_off(&me.id, truthy(p.get("off"))),
                _ => room.clear_clips(&me.id),
            }
        }
        return;
    }

    // 텍스트는 정리한 값만 전달·기록하고, 빈 글자는 무시한다
    let p = if t == "TEXT" { clean_text(&p) } else { p };
    if t == "TEXT" && p["text"].as_str().is_none_or(|s| s.trim().is_empty()) {
        return;
    }

    // 도형·아이콘은 정리한 값만 전달·기록한다
    let p = match t {
        "DRAW" => clean_draw(&p),
        "SHAPE" => match clean_shape(&p) {
            Some(v) => v,
            None => return,
        },
        "ICON" => match clean_icon(&p) {
            Some(v) => v,
            None => return,
        },
        "MOVE" => match clean_move(&p) {
            Some(v) => v,
            None => return,
        },
        _ => p,
    };

    // 배경은 정해진 값만 받는다
    let p = if t == "BOARD_BG" {
        let bg = p.get("bg").and_then(Value::as_str).unwrap_or("");
        if !BOARD_BGS.contains(&bg) {
            return;
        }
        json!({"bg": bg})
    } else {
        p
    };

    let mut rooms = lock(st);
    let room = rooms.entry(room_id.to_string()).or_default();

    match t {
        "REC_START" => {
            if room.recorder.is_none() {
                match Recorder::start(&st.cfg.recordings_dir, room_id) {
                    Some(mut r) => {
                        // 녹화 전에 그려 둔 판서와 배경도 0초에 남겨서 다시볼 때 빠지지 않게 한다
                        if !room.board_bg.is_empty() {
                            r.write("BOARD_BG", &json!({"bg": room.board_bg}), &me.name);
                        }
                        for item in &room.board {
                            r.write(item["type"].as_str().unwrap_or(""), &item["payload"], item["by"].as_str().unwrap_or(&me.name));
                        }
                        st.rec.rec_start(room_id, room.lesson, r.file_name());
                        room.recorder = Some(r);
                    }
                    None => return me.error("녹화할 수 없는 방 이름입니다."),
                }
            }
            let info = room.recorder.as_ref().map(Recorder::info);
            room.broadcast(&json!({"type": "REC_STATE", "payload": {"recording": true, "rec": info}}), None);
            return;
        }
        "REC_STOP" => {
            if let Some(rec) = room.recorder.take() {
                stop_recording(st, room_id, rec);
            }
            room.broadcast(&json!({"type": "REC_STATE", "payload": {"recording": false}}), None);
            return;
        }
        _ => {}
    }

    // 판서 개체에 번호를 붙인다(이동할 때 이 번호로 가리킨다). 지우개 획은 이동 대상이 아니다.
    let mut p = p;
    match t {
        "TEXT" | "SHAPE" | "ICON" => p["oid"] = json!(room.next_oid()),
        "DRAW" => {
            if p["isDragging"] != json!(true) {
                room.stroke_oid.remove(&me.name);
                if p["mode"] != json!("erase") {
                    let oid = room.next_oid();
                    room.stroke_oid.insert(me.name.clone(), oid);
                }
            }
            if let Some(o) = room.stroke_oid.get(&me.name) {
                p["oid"] = json!(o);
            }
        }
        _ => {}
    }

    // 녹화 중이면 기록(스니펫은 전송되는 형태 그대로)
    if let Some(rec) = room.recorder.as_mut() {
        if t == "SNIPPET" {
            rec.write(t, &json!({"text": trunc(py_str(p.get("text")), 4000)}), &me.name);
        } else {
            rec.write(t, &p, &me.name);
        }
    }

    match t {
        "BOARD_BG" => {
            room.board_bg = py_str(p.get("bg"));
            room.broadcast(&json!({"type": t, "payload": p}), None);
        }
        "MOVE" => {
            apply_move(&mut room.board, p["oid"].as_u64().unwrap_or(0), p["dx"].as_f64().unwrap_or(0.0), p["dy"].as_f64().unwrap_or(0.0));
            room.broadcast(&json!({"type": t, "payload": p}), None);
        }
        "DRAW" | "CLEAR" | "TEXT" | "SHAPE" | "ICON" => {
            let mut msg = json!({"type": t, "payload": p});
            if t == "DRAW" {
                msg["by"] = json!(me.name); // 동시에 그리는 사람들의 획을 화면에서 구분한다
            }
            if t == "CLEAR" {
                room.board.clear();
                room.stroke_oid.clear();
            } else {
                room.push_board(msg.clone());
            }
            room.broadcast(&msg, None);
        }
        "SNIPPET" => {
            let text = trunc(py_str(p.get("text")), 4000);
            room.broadcast(&json!({"type": t, "payload": {"text": text}}), None);
        }
        "QUIZ_START" => {
            let options: Vec<String> = match p.get("options").and_then(Value::as_array) {
                Some(a) => a.iter().map(|o| py_str(Some(o))).take(6).collect(),
                None => vec!["O".into(), "X".into()],
            };
            let quiz = Poll {
                id: room.questions.len() as u64 + 1000,
                question: py_str(p.get("question")),
                options,
                anonymous: None,
                votes: vec![],
            };
            let public = quiz.public();
            if let Some(old) = room.quiz.replace(quiz) {
                st.rec.poll(room_id, room.lesson, "quiz", &old); // 끝내지 않고 새로 발행해도 이전 결과를 남긴다
            }
            room.broadcast(&json!({"type": t, "payload": public}), None);
        }
        "QUIZ_ANSWER" => {
            if let Some(quiz) = room.quiz.as_mut() {
                if let Some(choice) = choice_in_range(&p, quiz.options.len()) {
                    quiz.vote(&me.name, choice);
                    let tally = quiz.tally();
                    room.broadcast(
                        &json!({"type": "QUIZ_RESULT", "payload": {"tally": tally}}),
                        Some("teacher"),
                    );
                    me.sync_answer(room, "quiz", choice);
                }
            }
        }
        "QUIZ_END" => {
            if let Some(quiz) = room.quiz.take() {
                st.rec.poll(room_id, room.lesson, "quiz", &quiz);
                room.broadcast(&json!({"type": t, "payload": {"tally": quiz.tally()}}), None);
            }
        }
        "SURVEY_START" => {
            let options: Vec<String> = p
                .get("options")
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter().map(|o| py_str(Some(o))).filter(|s| !s.trim().is_empty()).take(6).collect()
                })
                .unwrap_or_default();
            if options.is_empty() {
                return me.error("선택지가 필요합니다.");
            }
            let survey = Poll {
                id: room.next_qid(),
                question: py_str(p.get("question")),
                options,
                anonymous: Some(truthy(p.get("anonymous"))),
                votes: vec![],
            };
            let public = survey.public();
            if let Some(old) = room.survey.replace(survey) {
                st.rec.poll(room_id, room.lesson, "survey", &old);
            }
            room.broadcast(&json!({"type": t, "payload": public}), None);
        }
        "SURVEY_ANSWER" => {
            if let Some(survey) = room.survey.as_mut() {
                if let Some(choice) = choice_in_range(&p, survey.options.len()) {
                    survey.vote(&me.name, choice);
                    let (tally, voted) = (survey.tally(), survey.votes.len());
                    let voters = (survey.anonymous != Some(true)).then(|| survey.voters());
                    room.broadcast(
                        &json!({"type": "SURVEY_RESULT", "payload": {"tally": tally, "voted": voted}}),
                        None,
                    );
                    if let Some(votes) = voters {
                        room.broadcast(
                            &json!({"type": "SURVEY_VOTERS", "payload": {"votes": votes}}),
                            Some("teacher"),
                        );
                    }
                    me.sync_answer(room, "survey", choice);
                }
            }
        }
        "SURVEY_END" => {
            if let Some(survey) = room.survey.take() {
                st.rec.poll(room_id, room.lesson, "survey", &survey);
                room.broadcast(&json!({"type": t, "payload": {"tally": survey.tally()}}), None);
            }
        }
        "QUESTION" => {
            let text = trunc(py_str(p.get("text")), 500);
            let id = st.rec.question(room_id, room.lesson, &me.name, &text).unwrap_or_else(|| room.next_qid() as i64);
            let q = json!({"id": id, "name": me.name, "text": text, "done": false});
            room.questions.push(q.clone());
            room.broadcast(&json!({"type": t, "payload": q}), None);
        }
        "QUESTION_DONE" => {
            let id = p.get("id").cloned().unwrap_or(Value::Null);
            for q in room.questions.iter_mut().filter(|q| q["id"] == id) {
                st.rec.question_done(room_id, id.as_i64().unwrap_or(0));
                q["done"] = json!(true);
            }
            room.broadcast(&json!({"type": t, "payload": {"id": id}}), None);
        }
        "CHAT" => {
            let text = trunc(py_str(p.get("text")), 500);
            room.push_chat(json!({"name": me.name, "text": text}));
            room.broadcast(&json!({"type": t, "payload": {"name": me.name, "text": text}}), None);
            st.rec.message(room_id, room.lesson, &Msg { name: &me.name, text: &text, ..Default::default() });
            fire_webhook(st, room_id, &room.webhook, &me.name, &text, None);
        }
        "DM" => {
            let target = py_str(p.get("to"));
            let text = trunc(py_str(p.get("text")), 500);
            let targets: Vec<&Member> = room.members.iter().filter(|m| m.name == target).collect();
            if targets.is_empty() {
                return me.error("상대를 찾을 수 없습니다.");
            }
            let dm = json!({"type": t, "payload": {"from": me.name, "to": target, "text": text}});
            for m in targets {
                m.send(&dm);
            }
            // 발신자에게도 전달(에코). 같은 아이디로 연 다른 화면에도 보인다
            for m in room.members.iter().filter(|m| m.name == me.name && m.name != target) {
                m.send(&dm);
            }
            room.push_chat(json!({"name": me.name, "text": text, "to": target}));
            st.rec.message(room_id, room.lesson, &Msg { name: &me.name, text: &text, to: Some(&target), extra: None });
        }
        "SHARE_REQUEST" => {
            if auth::is_staff(&me.role) || room.presenter.as_deref() == Some(me.name.as_str()) {
                return;
            }
            if !room.share_requests.contains(&me.name) {
                room.share_requests.push(me.name.clone());
            }
            room.broadcast_share();
        }
        "SHARE_CANCEL" => {
            if room.share_requests.contains(&me.name) {
                room.share_requests.retain(|n| *n != me.name);
                room.broadcast_share();
            }
        }
        "SHARE_GRANT" => {
            // 요청한 사람에게만 허용할 수 있다. 한 번에 한 명만 공유한다.
            let name = py_str(p.get("name"));
            if room.share_requests.contains(&name) {
                room.share_requests.retain(|n| *n != name);
                room.presenter = Some(name);
                room.broadcast_share();
            }
        }
        "SHARE_DENY" => {
            let name = py_str(p.get("name"));
            if room.share_requests.contains(&name) {
                room.share_requests.retain(|n| *n != name);
                room.broadcast_share();
            }
        }
        "SHARE_STOP" | "SHARE_END" => {
            if (t == "SHARE_STOP" || room.presenter.as_deref() == Some(me.name.as_str())) && room.presenter.is_some() {
                room.presenter = None;
                room.broadcast_share();
            }
        }
        "PEN_REQUEST" => {
            if auth::is_staff(&me.role) || room.drawers.contains(&me.name) || room.draw_requests.contains(&me.name) {
                return;
            }
            room.draw_requests.push(me.name.clone());
            room.broadcast_pen();
        }
        "PEN_GRANT" => {
            // 요청이 없어도 접속 중인 수강생이면 강의자가 바로 허용할 수 있다. 여러 명을 동시에 허용할 수 있다.
            let name = py_str(p.get("name"));
            if room.members.iter().any(|m| m.name == name && !auth::is_staff(&m.role)) && !room.drawers.contains(&name) {
                room.draw_requests.retain(|n| *n != name);
                room.drawers.push(name);
                room.broadcast_pen();
            }
        }
        // 강의자는 이름으로 거절·회수하고, 수강생은 자기 요청·허용만 되돌린다
        "PEN_DENY" | "PEN_REVOKE" | "PEN_END" => {
            let name = if t == "PEN_END" { me.name.clone() } else { py_str(p.get("name")) };
            if room.drawers.contains(&name) || room.draw_requests.contains(&name) {
                room.drawers.retain(|n| *n != name);
                room.draw_requests.retain(|n| *n != name);
                room.stroke_oid.remove(&name);
                room.broadcast_pen();
            }
        }
        "HAND" => {
            room.broadcast(&json!({"type": t, "payload": {"name": me.name}}), Some("teacher"));
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::{is_own_ip, video_folder};

    #[test]
    fn opens_only_folders_inside_recordings() {
        let base = tempfile::tempdir().unwrap();
        std::fs::create_dir(base.path().join("r1")).unwrap();
        let p = std::path::absolute(base.path()).unwrap();
        assert_eq!(video_folder(base.path(), "r1"), p.join("r1"));
        for other in ["none", "..", "../..", "/etc", ""] {
            assert_eq!(video_folder(base.path(), other), p, "{other}");
        }
    }

    #[test]
    fn only_this_computers_addresses_count_as_local() {
        for own in ["127.0.0.1", "::1", "::ffff:127.0.0.1"] {
            assert!(is_own_ip(own.parse().unwrap()), "{own}");
        }
        // 문서용으로 비워 둔 주소라 어떤 컴퓨터에도 없다
        for other in ["192.0.2.7", "203.0.113.9", "0.0.0.0"] {
            assert!(!is_own_ip(other.parse().unwrap()), "{other}");
        }
        let s = std::net::UdpSocket::bind("0.0.0.0:0").unwrap();
        if s.connect("192.0.2.1:9").is_ok() {
            assert!(is_own_ip(s.local_addr().unwrap().ip()), "내부망 IP");
        }
    }
}
