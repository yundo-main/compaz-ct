//! server/tests/test_server.py 의 시나리오를 그대로 옮긴 통합 테스트.
//! 각 테스트는 임시 폴더를 쓰는 서버를 임의 포트로 띄운다.

use futures_util::{SinkExt, StreamExt};
use lecture_server::{build_app, config::Config};
use serde_json::{Value, json};
use std::time::Duration;
use tempfile::TempDir;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async, tungstenite::Message};

type Ws = WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>;

struct Server {
    addr: String,
    http: reqwest::Client,
    chat_dir: std::path::PathBuf,
    accounts: std::sync::Arc<lecture_server::accounts::Accounts>,
    _dirs: (TempDir, TempDir, TempDir),
}

async fn start() -> Server {
    start_cfg(|_| {}).await
}

async fn start_cfg(tweak: impl FnOnce(&mut Config)) -> Server {
    let (rec, chat, up) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let mut cfg = Config::from_env();
    cfg.recordings_dir = rec.path().into();
    cfg.chatlog_dir = chat.path().into();
    cfg.upload_dir = up.path().into();
    cfg.secret = b"test-secret".to_vec();
    cfg.paint_app = None;
    cfg.restream_url = None; // 환경변수가 있어도 기본은 끔
    cfg.accounts.seed("teacher", "teacher", "teacher");
    cfg.accounts.seed("admin", "admin", "admin");
    tweak(&mut cfg);
    let accounts = cfg.accounts.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    tokio::spawn(async move { axum::serve(listener, build_app(cfg).into_make_service_with_connect_info::<std::net::SocketAddr>()).await.unwrap() });
    Server { addr, http: reqwest::Client::new(), chat_dir: chat.path().to_path_buf(), accounts, _dirs: (rec, chat, up) }
}

impl Server {
    fn url(&self, path: &str) -> String {
        format!("http://{}{path}", self.addr)
    }
    async fn post(&self, path: &str, body: Value) -> reqwest::Response {
        self.http.post(self.url(path)).json(&body).send().await.unwrap()
    }
    async fn get(&self, path: &str) -> reqwest::Response {
        self.http.get(self.url(path)).send().await.unwrap()
    }
    async fn login(&self, name: &str, password: &str) -> String {
        // 수강생은 승인까지 끝난 계정으로 시작한다
        if password.is_empty() {
            self.accounts.seed(name, "student-pw", "student");
        }
        let password = if password.is_empty() { "student-pw" } else { password };
        let r: Value = self.post("/api/login", json!({"id": name, "password": password})).await.json().await.unwrap();
        r["token"].as_str().unwrap().to_string()
    }
    async fn connect(&self, room: &str, token: &str) -> Ws {
        connect_async(format!("ws://{}/ws/{room}?token={token}", self.addr)).await.unwrap().0
    }
}

fn enc(s: &str) -> String {
    s.bytes().map(|b| if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) { (b as char).to_string() } else { format!("%{b:02X}") }).collect()
}

async fn recv(ws: &mut Ws) -> Value {
    let msg = tokio::time::timeout(Duration::from_secs(3), ws.next())
        .await
        .expect("3초 안에 메시지가 와야 한다")
        .expect("연결이 닫힘")
        .unwrap();
    serde_json::from_str(msg.to_text().unwrap()).unwrap()
}

async fn send(ws: &mut Ws, v: Value) {
    ws.send(Message::Text(v.to_string().into())).await.unwrap();
}

async fn drain(ws: &mut Ws, n: usize) {
    for _ in 0..n {
        recv(ws).await;
    }
}

#[tokio::test]
async fn mediamtx_auth() {
    let s = start().await;
    let (t, st) = (s.login("teacher", "teacher").await, s.login("kim", "").await);
    let code = |b: Value| async { s.post("/api/mediamtx/auth", b).await.status().as_u16() };
    assert_eq!(code(json!({"action": "publish", "password": t})).await, 200);
    assert_eq!(code(json!({"action": "publish", "password": st})).await, 403);
    assert_eq!(code(json!({"action": "read", "query": format!("token={st}")})).await, 200);
    assert_eq!(code(json!({"action": "read"})).await, 401);
}

#[tokio::test]
async fn realtime_flow() {
    let s = start().await;
    let (t, st) = (s.login("teacher", "teacher").await, s.login("kim", "").await);
    let (mut tw, mut sw) = (s.connect("r1", &t).await, s.connect("r1", &st).await);
    // 입장 시 MEMBERS(전원)와 STATE(본인)가 발송됨
    drain(&mut tw, 3).await;
    drain(&mut sw, 2).await;
    send(&mut tw, json!({"type": "DRAW", "payload": {"x": 0.5, "y": 0.5}})).await;
    assert_eq!(recv(&mut sw).await["type"], "DRAW");
    recv(&mut tw).await; // 강사 본인에게도 브로드캐스트됨
    send(&mut sw, json!({"type": "DRAW", "payload": {}})).await;
    assert_eq!(recv(&mut sw).await["type"], "ERROR");
    send(&mut tw, json!({"type": "QUIZ_START", "payload": {"question": "?", "options": ["O", "X"]}})).await;
    recv(&mut tw).await;
    recv(&mut sw).await;
    send(&mut sw, json!({"type": "QUIZ_ANSWER", "payload": {"choice": 1}})).await;
    assert_eq!(recv(&mut tw).await["payload"]["tally"], json!([0, 1]));
    send(&mut sw, json!({"type": "CHAT", "payload": {"text": "안녕하세요"}})).await;
    for w in [&mut tw, &mut sw] {
        let m = recv(w).await;
        assert_eq!(m["type"], "CHAT");
        assert_eq!(m["payload"], json!({"name": "kim", "text": "안녕하세요"}));
    }
}

#[tokio::test]
async fn text_tool() {
    let s = start().await;
    let (t, st) = (s.login("teacher", "teacher").await, s.login("kim", "").await);
    let (mut tw, mut sw) = (s.connect("tx1", &t).await, s.connect("tx1", &st).await);
    drain(&mut tw, 3).await;
    drain(&mut sw, 2).await;
    // 학생은 텍스트를 올릴 수 없다
    send(&mut sw, json!({"type": "TEXT", "payload": {"x": 0.1, "y": 0.1, "text": "x"}})).await;
    assert_eq!(recv(&mut sw).await["type"], "ERROR");
    // 값이 범위를 벗어나거나 이상해도 정리되어 전달된다
    let long = "가".repeat(300);
    send(&mut tw, json!({"type": "TEXT", "payload": {"x": 5, "y": -2, "text": long, "color": "red", "size": 9}})).await;
    let msg = recv(&mut sw).await;
    recv(&mut tw).await;
    assert_eq!(msg["type"], "TEXT");
    assert_eq!(msg["payload"], json!({"x": 1.0, "y": 0.0, "text": "가".repeat(200), "color": "#ff3b30", "size": 0.15, "oid": 1}));
    // 빈 글자는 무시, 정상 값은 그대로
    send(&mut tw, json!({"type": "TEXT", "payload": {"x": 0.5, "y": 0.5, "text": "   "}})).await;
    send(&mut tw, json!({"type": "TEXT", "payload": {"x": 0.25, "y": 0.5, "text": "안녕", "color": "#00ff00", "size": 0.05}})).await;
    let msg = recv(&mut sw).await;
    assert_eq!(msg["payload"], json!({"x": 0.25, "y": 0.5, "text": "안녕", "color": "#00ff00", "size": 0.05, "oid": 2}));
}

#[tokio::test]
async fn dm_and_chatlog() {
    let s = start().await;
    let (t, s1, s2) = (s.login("teacher", "teacher").await, s.login("kim", "").await, s.login("lee", "").await);
    let mut tw = s.connect("dm1", &t).await;
    let mut s1w = s.connect("dm1", &s1).await;
    let mut s2w = s.connect("dm1", &s2).await;
    drain(&mut tw, 4).await;
    drain(&mut s1w, 3).await;
    drain(&mut s2w, 2).await;

    // kim → teacher 귓속말: 두 사람만 수신
    send(&mut s1w, json!({"type": "DM", "payload": {"to": "teacher", "text": "몰래 질문"}})).await;
    let dm = recv(&mut tw).await;
    assert_eq!(dm["type"], "DM");
    assert_eq!(dm["payload"], json!({"from": "kim", "to": "teacher", "text": "몰래 질문"}));
    assert_eq!(recv(&mut s1w).await["type"], "DM"); // 발신자 에코
    // 제3자 lee에게는 오지 않는다
    assert!(tokio::time::timeout(Duration::from_millis(300), s2w.next()).await.is_err());
    // 없는 상대 → 오류
    send(&mut s1w, json!({"type": "DM", "payload": {"to": "nobody", "text": "?"}})).await;
    assert_eq!(recv(&mut s1w).await["type"], "ERROR");

    assert_eq!(s.get(&format!("/api/chatlog/dm1?token={t}")).await.status(), 200);
    assert_eq!(s.get(&format!("/api/chatlog/dm1?token={s1}")).await.status(), 403);
    let body = s.get(&format!("/api/chatlog/dm1?token={t}")).await.text().await.unwrap();
    let first: Value = serde_json::from_str(body.trim().split('\n').next().unwrap()).unwrap();
    assert_eq!(first["name"], "kim");
    assert_eq!(first["to"], "teacher");
}

#[tokio::test]
async fn survey() {
    let s = start().await;
    let (t, s1, s2) = (s.login("teacher", "teacher").await, s.login("kim", "").await, s.login("lee", "").await);
    let mut tw = s.connect("sv1", &t).await;
    let mut s1w = s.connect("sv1", &s1).await;
    let mut s2w = s.connect("sv1", &s2).await;
    drain(&mut tw, 4).await;
    drain(&mut s1w, 3).await;
    drain(&mut s2w, 2).await;

    // 학생은 설문 발행 불가
    send(&mut s1w, json!({"type": "SURVEY_START", "payload": {"question": "?", "options": ["A", "B"]}})).await;
    assert_eq!(recv(&mut s1w).await["type"], "ERROR");

    // 익명 설문: 전원 SURVEY_START 수신, 투표 시 전원 집계 수신, 명단은 비공개
    send(&mut tw, json!({"type": "SURVEY_START", "payload": {"question": "점심?", "options": ["한식", "중식"], "anonymous": true}})).await;
    for w in [&mut tw, &mut s1w, &mut s2w] {
        let m = recv(w).await;
        assert_eq!(m["type"], "SURVEY_START");
        assert_eq!(m["payload"]["options"], json!(["한식", "중식"]));
    }
    send(&mut s1w, json!({"type": "SURVEY_ANSWER", "payload": {"choice": 0}})).await;
    for w in [&mut tw, &mut s1w, &mut s2w] {
        assert_eq!(recv(w).await["payload"]["tally"], json!([1, 0]));
    }
    send(&mut tw, json!({"type": "SURVEY_END"})).await;
    for w in [&mut tw, &mut s1w, &mut s2w] {
        assert_eq!(recv(w).await["payload"]["tally"], json!([1, 0]));
    }

    // 실명 설문: 투표 명단은 강사에게만
    send(&mut tw, json!({"type": "SURVEY_START", "payload": {"question": "?", "options": ["O", "X"], "anonymous": false}})).await;
    for w in [&mut tw, &mut s1w, &mut s2w] {
        recv(w).await;
    }
    send(&mut s1w, json!({"type": "SURVEY_ANSWER", "payload": {"choice": 1}})).await;
    assert_eq!(recv(&mut tw).await["type"], "SURVEY_RESULT");
    let voters = recv(&mut tw).await;
    assert_eq!(voters["type"], "SURVEY_VOTERS");
    assert_eq!(voters["payload"]["votes"], json!({"kim": 1}));
    recv(&mut s1w).await;
    recv(&mut s2w).await; // SURVEY_RESULT만 수신
    assert!(tokio::time::timeout(Duration::from_millis(300), s1w.next()).await.is_err());
}

#[tokio::test]
async fn admin_and_chat_history() {
    let s = start().await;
    let admin = s.login("admin", "admin").await;
    {
        let mut aw = s.connect("h1", &admin).await;
        drain(&mut aw, 2).await; // MEMBERS, STATE
        send(&mut aw, json!({"type": "DRAW", "payload": {"x": 0}})).await; // 관리자도 판서 가능
        assert_eq!(recv(&mut aw).await["type"], "DRAW");
        send(&mut aw, json!({"type": "CHAT", "payload": {"text": "이전 대화"}})).await;
        assert_eq!(recv(&mut aw).await["type"], "CHAT");
    }
    let (s1, s2) = (s.login("kim", "").await, s.login("lee", "").await);
    {
        let mut s1w = s.connect("h1", &s1).await;
        recv(&mut s1w).await; // MEMBERS
        let state = recv(&mut s1w).await;
        assert_eq!(state["type"], "STATE");
        assert_eq!(state["payload"]["chat"], json!([{"name": "admin", "text": "이전 대화"}]));
        send(&mut s1w, json!({"type": "DM", "payload": {"to": "ghost", "text": "x"}})).await;
        assert_eq!(recv(&mut s1w).await["type"], "ERROR"); // 상대 없음
    }
    {
        // kim이 자기 자신에게 보낸 DM은 당사자 기록에만 남는다
        let mut s1w = s.connect("h1", &s1).await;
        drain(&mut s1w, 2).await;
        send(&mut s1w, json!({"type": "DM", "payload": {"to": "kim", "text": "나에게DM"}})).await;
        assert_eq!(recv(&mut s1w).await["type"], "DM");
    }
    let mut s2w = s.connect("h1", &s2).await;
    recv(&mut s2w).await;
    let state = recv(&mut s2w).await;
    assert!(!state["payload"]["chat"].to_string().contains("나에게DM"));
}

#[tokio::test]
async fn chat_history_restored_after_restart() {
    // 서버가 재시작돼도 DB에서 복원된다(새 서버가 같은 DB를 쓰는 상황)
    let s = start().await;
    let st = s.login("kim", "").await;
    {
        let mut w = s.connect("rs1", &st).await;
        drain(&mut w, 2).await;
        send(&mut w, json!({"type": "CHAT", "payload": {"text": "남아야 함"}})).await;
        recv(&mut w).await;
    }
    let mut cfg = Config::from_env();
    cfg.chatlog_dir = s._dirs.1.path().into();
    cfg.recordings_dir = s._dirs.0.path().into();
    cfg.accounts = s.accounts.clone();
    cfg.secret = b"test-secret".to_vec();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    tokio::spawn(async move { axum::serve(listener, build_app(cfg).into_make_service_with_connect_info::<std::net::SocketAddr>()).await.unwrap() });
    let (mut w, _) = connect_async(format!("ws://{addr}/ws/rs1?token={st}")).await.unwrap();
    recv(&mut w).await;
    let state = recv(&mut w).await;
    assert_eq!(state["payload"]["chat"][0]["text"], "남아야 함");
}

#[tokio::test]
async fn recording() {
    let s = start().await;
    let (t, st) = (s.login("teacher", "teacher").await, s.login("kim", "").await);
    let files = {
        let mut tw = s.connect("rec1", &t).await;
        let mut sw = s.connect("rec1", &st).await;
        drain(&mut tw, 3).await;
        drain(&mut sw, 2).await;
        send(&mut sw, json!({"type": "REC_START"})).await;
        assert_eq!(recv(&mut sw).await["type"], "ERROR");
        send(&mut tw, json!({"type": "REC_START"})).await;
        assert_eq!(recv(&mut tw).await["payload"]["recording"], true);
        recv(&mut sw).await;
        send(&mut tw, json!({"type": "SNIPPET", "payload": {"text": "ls"}})).await;
        recv(&mut tw).await;
        recv(&mut sw).await;
        send(&mut tw, json!({"type": "REC_STOP"})).await;
        assert_eq!(recv(&mut tw).await["payload"]["recording"], false);
        let r: Value = s.get(&format!("/api/recordings?token={t}")).await.json().await.unwrap();
        r
    };
    assert_eq!(files.as_array().unwrap().len(), 1);
    assert_eq!(s.get(&format!("/api/recordings?token={st}")).await.status(), 403);
    let file = files[0]["file"].as_str().unwrap();
    let body = s.get(&format!("/api/recordings/rec1/{file}?token={st}")).await.text().await.unwrap();
    let types: Vec<String> = body
        .trim()
        .split('\n')
        .map(|l| serde_json::from_str::<Value>(l).unwrap()["type"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(types, ["REC_START", "SNIPPET", "REC_STOP"]);
    // 경로 이탈 차단
    assert_eq!(s.get(&format!("/api/recordings/..%2Fx/a.jsonl?token={st}")).await.status(), 404);
    assert_eq!(s.get(&format!("/api/recordings/rec1/..%2F..%2Fx.jsonl?token={st}")).await.status(), 404);
}

#[tokio::test]
async fn teacher_leaving_closes_recording() {
    let s = start().await;
    let t = s.login("teacher", "teacher").await;
    {
        let mut tw = s.connect("rec2", &t).await;
        drain(&mut tw, 2).await;
        send(&mut tw, json!({"type": "REC_START"})).await;
        recv(&mut tw).await;
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
    let files: Value = s.get(&format!("/api/recordings?token={t}")).await.json().await.unwrap();
    let file = files[0]["file"].as_str().unwrap();
    let body = s.get(&format!("/api/recordings/rec2/{file}?token={t}")).await.text().await.unwrap();
    assert!(body.trim().ends_with(r#""type":"REC_STOP"}"#), "마지막 줄이 REC_STOP이어야 한다: {body}");
}

#[tokio::test]
async fn bad_token_rejected_and_token_tamper_detected() {
    let s = start().await;
    assert!(connect_async(format!("ws://{}/ws/r1?token=bad", s.addr)).await.is_err());
    let cfg = Config { secret: b"test-secret".to_vec(), accounts: s.accounts.clone(), ..Config::from_env() };
    assert!(lecture_server::auth::verify_token(&cfg, "x.y").is_none());
    let token = s.login("kim", "").await;
    let claims = lecture_server::auth::verify_token(&cfg, &token).unwrap();
    assert_eq!((claims.name.as_str(), claims.role.as_str()), ("kim", "student"));
    // 변조 방지
    let (body, sig) = token.split_once('.').unwrap();
    assert!(lecture_server::auth::verify_token(&cfg, &format!("{body}.{}x", sig)).is_none());
}

/// 앱 화면(다른 주소)에서 오는 요청은 받고, 다른 웹사이트에는 허용하지 않는다
#[tokio::test]
async fn only_the_app_may_call_from_another_origin() {
    let s = start().await;
    let url = format!("http://{}/api/login", s.addr);
    let ask = |o: &str| s.http.request(reqwest::Method::OPTIONS, &url).header("Origin", o).header("Access-Control-Request-Method", "POST").header("Access-Control-Request-Headers", "content-type").send();
    for o in ["tauri://localhost", "http://tauri.localhost"] {
        let r = ask(o).await.unwrap();
        assert_eq!(r.status(), 204);
        assert_eq!(r.headers()["access-control-allow-origin"], o);
        assert_eq!(r.headers()["access-control-allow-headers"], "Content-Type");
        let r = s.http.get(format!("http://{}/api/setup", s.addr)).header("Origin", o).send().await.unwrap();
        assert_eq!((r.status().as_u16(), &r.headers()["access-control-allow-origin"]), (200, &o.parse().unwrap()));
    }
    for o in ["https://evil.example", "null", "http://tauri.localhost.evil.example", "http://localhost:3000"] {
        assert!(!ask(o).await.unwrap().headers().contains_key("access-control-allow-origin"), "{o}");
    }
}

#[tokio::test]
async fn serves_pages() {
    let s = start().await;
    for path in ["/", "/replay", "/static/index.html"] {
        let r = s.get(path).await;
        assert_eq!(r.status(), 200, "{path}");
        assert!(r.text().await.unwrap().contains("<html"));
    }
}

#[tokio::test]
async fn chat_file_upload() {
    let s = start().await;
    let (t1, t2) = (s.login("kim", "").await, s.login("lee", "").await);
    let mut w1 = s.connect("u1", &t1).await;
    drain(&mut w1, 2).await;
    let mut w2 = s.connect("u1", &t2).await;
    drain(&mut w1, 1).await; // 새 입장자 MEMBERS
    drain(&mut w2, 2).await;
    let up = |tok: &str, name: &str, data: Vec<u8>, room: &str| {
        let req = s.http.post(s.url(&format!("/api/upload/{room}?token={tok}&name={}", enc(name)))).body(data);
        async move { req.send().await.unwrap() }
    };
    let r = up(&t1, "../수업 자료.pdf", b"%PDF-1.4 hello".to_vec(), "u1").await;
    assert_eq!(r.status(), 200);
    let f: Value = r.json().await.unwrap();
    assert_eq!((f["name"].as_str().unwrap(), f["size"].as_u64().unwrap()), ("수업 자료.pdf", 14));
    for w in [&mut w1, &mut w2] {
        let m = recv(w).await;
        assert_eq!(m["type"], "CHAT");
        assert_eq!(m["payload"]["file"], f);
        assert_eq!(m["payload"]["name"], "kim");
    }
    let url = format!("/api/files/u1/{}/{}", f["id"].as_str().unwrap(), enc(f["name"].as_str().unwrap()));
    assert_eq!(s.get(&url).await.status(), 401);
    let d = s.http.get(s.url(&format!("{url}?token={t2}"))).send().await.unwrap();
    assert!(d.headers()["content-disposition"].to_str().unwrap().starts_with("attachment"));
    assert_eq!(d.headers()["x-content-type-options"], "nosniff");
    assert_eq!(d.bytes().await.unwrap().as_ref(), b"%PDF-1.4 hello");
    let d = s.http.get(s.url(&format!("{url}?token={t2}&inline=1"))).send().await.unwrap();
    assert!(d.headers()["content-disposition"].to_str().unwrap().starts_with("attachment"));
    // 거절 규칙
    assert_eq!(up(&t1, "a.exe", b"x".to_vec(), "u1").await.status(), 400);
    assert_eq!(up(&t1, "a.txt", vec![], "u1").await.status(), 400);
    assert_eq!(up(&t1, "a.txt", b"x".to_vec(), "other").await.status(), 403);
    assert_eq!(up("bad", "a.txt", b"x".to_vec(), "u1").await.status(), 401);
    assert_eq!(up(&t1, "big.bin", vec![0u8; 20 * 1024 * 1024 + 1], "u1").await.status(), 413);
    let bad = s.http.get(s.url(&format!("/api/files/u1/{}/..%2Fx?token={t1}", f["id"].as_str().unwrap()))).send().await.unwrap();
    assert_eq!(bad.status(), 404);
    assert_eq!(s.http.get(s.url(&format!("/api/files/u1/zzzzzzzzzzzz/a.txt?token={t1}"))).send().await.unwrap().status(), 404);
    // 이미지는 inline 허용
    let img: Value = up(&t1, "p.png", b"\x89PNG".to_vec(), "u1").await.json().await.unwrap();
    let r = s.http.get(s.url(&format!("/api/files/u1/{}/p.png?token={t1}&inline=1", img["id"].as_str().unwrap()))).send().await.unwrap();
    assert_eq!(r.headers()["content-type"], "image/png");
    assert_eq!(r.headers()["content-disposition"], "inline");
    // 다시 입장하면 기록에 파일 정보가 남는다
    let mut w3 = s.connect("u1", &t2).await;
    recv(&mut w3).await; // MEMBERS
    let st = recv(&mut w3).await;
    let names: Vec<&str> = st["payload"]["chat"].as_array().unwrap().iter().filter_map(|c| c["file"]["name"].as_str()).collect();
    assert_eq!(names, vec!["수업 자료.pdf", "p.png"]);
}

#[tokio::test]
async fn student_screen_share() {
    let s = start().await;
    let (t, s1, s2) = (s.login("teacher", "teacher").await, s.login("kim", "").await, s.login("lee", "").await);
    let mt = |tok: &str, path: &str, action: &str| {
        let body = json!({"action": action, "path": path, "password": tok});
        async { s.post("/api/mediamtx/auth", body).await.status().as_u16() }
    };
    let mut tw = s.connect("sh1", &t).await;
    drain(&mut tw, 2).await;
    let mut w1 = s.connect("sh1", &s1).await;
    drain(&mut tw, 1).await;
    drain(&mut w1, 2).await;
    let mut w2 = s.connect("sh1", &s2).await;
    drain(&mut tw, 1).await;
    drain(&mut w1, 1).await;
    drain(&mut w2, 2).await;
    assert_eq!(mt(&s1, "sh1__share", "publish").await, 403); // 허용 전
    send(&mut w1, json!({"type": "SHARE_REQUEST", "payload": {}})).await;
    let st = recv(&mut tw).await;
    assert_eq!(st["type"], "SHARE_STATE");
    assert_eq!(st["payload"], json!({"presenter": null, "requests": ["kim"], "requested": false}));
    let own = recv(&mut w1).await; // 수강생은 자기 요청 여부만 안다
    assert_eq!((&own["payload"]["requests"], &own["payload"]["requested"]), (&json!([]), &json!(true)));
    recv(&mut w2).await;
    send(&mut w2, json!({"type": "SHARE_GRANT", "payload": {"name": "kim"}})).await; // 수강생은 허용 불가
    assert_eq!(recv(&mut w2).await["type"], "ERROR");
    send(&mut tw, json!({"type": "SHARE_GRANT", "payload": {"name": "lee"}})).await; // 요청 안 한 사람
    send(&mut tw, json!({"type": "SHARE_GRANT", "payload": {"name": "kim"}})).await;
    assert_eq!(recv(&mut tw).await["payload"], json!({"presenter": "kim", "requests": [], "requested": false}));
    recv(&mut w1).await;
    recv(&mut w2).await;
    assert_eq!(mt(&s1, "sh1__share", "publish").await, 200);
    assert_eq!(mt(&s2, "sh1__share", "publish").await, 403);
    assert_eq!(mt(&t, "sh1__share", "publish").await, 403);
    assert_eq!(mt(&t, "sh1", "publish").await, 200);
    assert_eq!(mt(&s1, "sh1", "publish").await, 403);
    assert_eq!(mt(&s2, "sh1__share", "read").await, 200);
    send(&mut w1, json!({"type": "SHARE_END", "payload": {}})).await;
    assert!(recv(&mut tw).await["payload"]["presenter"].is_null());
    recv(&mut w1).await;
    recv(&mut w2).await;
    assert_eq!(mt(&s1, "sh1__share", "publish").await, 403);
    send(&mut w2, json!({"type": "SHARE_REQUEST", "payload": {}})).await;
    for w in [&mut tw, &mut w1, &mut w2] {
        recv(w).await;
    }
    send(&mut tw, json!({"type": "SHARE_GRANT", "payload": {"name": "lee"}})).await;
    for w in [&mut tw, &mut w1, &mut w2] {
        recv(w).await;
    }
    send(&mut tw, json!({"type": "SHARE_STOP", "payload": {}})).await;
    for w in [&mut tw, &mut w1, &mut w2] {
        assert!(recv(w).await["payload"]["presenter"].is_null());
    }
}

#[tokio::test]
async fn board_background() {
    let s = start().await;
    let (t, k) = (s.login("teacher", "teacher").await, s.login("kim", "").await);
    let mut tw = s.connect("bg1", &t).await;
    drain(&mut tw, 2).await;
    let mut sw = s.connect("bg1", &k).await;
    drain(&mut tw, 1).await;
    recv(&mut sw).await;
    assert_eq!(recv(&mut sw).await["payload"]["boardBg"], "video");
    send(&mut tw, json!({"type": "BOARD_BG", "payload": {"bg": "green"}})).await;
    assert_eq!(recv(&mut sw).await["payload"], json!({"bg": "green"}));
    recv(&mut tw).await;
    send(&mut tw, json!({"type": "BOARD_BG", "payload": {"bg": "<script>"}})).await; // 무시
    send(&mut sw, json!({"type": "BOARD_BG", "payload": {"bg": "black"}})).await; // 수강생은 불가
    assert_eq!(recv(&mut sw).await["type"], "ERROR");
    let mut late = s.connect("bg1", &k).await;
    recv(&mut late).await;
    assert_eq!(recv(&mut late).await["payload"]["boardBg"], "green");
}

#[tokio::test]
async fn shapes_and_icons() {
    let s = start().await;
    let (t, k) = (s.login("teacher", "teacher").await, s.login("kim", "").await);
    let mut tw = s.connect("sp1", &t).await;
    drain(&mut tw, 2).await;
    let mut sw = s.connect("sp1", &k).await;
    drain(&mut tw, 1).await;
    drain(&mut sw, 2).await;
    send(&mut sw, json!({"type": "SHAPE", "payload": {"kind": "rect", "x1": 0, "y1": 0, "x2": 1, "y2": 1}})).await;
    assert_eq!(recv(&mut sw).await["type"], "ERROR");
    send(&mut tw, json!({"type": "SHAPE", "payload": {"kind": "star-fish", "x1": 0}})).await; // 무시
    send(&mut tw, json!({"type": "ICON", "payload": {"icon": "<img>", "x": 0.5}})).await; // 무시
    send(&mut tw, json!({"type": "SHAPE", "payload": {"kind": "arrow", "x1": -3, "y1": 0.2, "x2": 9, "y2": 0.8, "color": "red", "fill": "yes"}})).await;
    let m = recv(&mut sw).await;
    assert_eq!(m["type"], "SHAPE");
    assert_eq!(m["payload"], json!({"kind": "arrow", "x1": 0.0, "y1": 0.2, "x2": 1.0, "y2": 0.8, "color": "#ff3b30", "fill": false, "w": 0.005, "oid": 1}));
    recv(&mut tw).await;
    send(&mut tw, json!({"type": "ICON", "payload": {"icon": "star", "x": 0.3, "y": 0.4, "size": 5, "color": "#00ff00"}})).await;
    assert_eq!(recv(&mut sw).await["payload"], json!({"icon": "star", "x": 0.3, "y": 0.4, "size": 0.4, "color": "#00ff00", "oid": 2}));
}

#[tokio::test]
async fn draw_modes_and_width() {
    let s = start().await;
    let t = s.login("teacher", "teacher").await;
    let mut tw = s.connect("dw1", &t).await;
    drain(&mut tw, 2).await;
    send(&mut tw, json!({"type": "DRAW", "payload": {"x": 2, "y": 0.5, "color": "#ffcc00", "isDragging": true, "mode": "highlight", "w": 0.035}})).await;
    assert_eq!(recv(&mut tw).await["payload"], json!({"x": 1.0, "y": 0.5, "color": "#ffcc00", "isDragging": true, "mode": "highlight", "w": 0.035}));
    send(&mut tw, json!({"type": "DRAW", "payload": {"x": 0.1, "y": 0.1, "color": "red", "mode": "<b>", "w": 99}})).await;
    assert_eq!(recv(&mut tw).await["payload"], json!({"x": 0.1, "y": 0.1, "color": "#ff3b30", "isDragging": false, "mode": "pen", "w": 0.2, "oid": 1}));
    send(&mut tw, json!({"type": "DRAW", "payload": {"x": 0.3, "y": 0.3, "mode": "erase", "w": 0}})).await;
    assert_eq!(recv(&mut tw).await["payload"]["w"], 0.001);
}

#[tokio::test]
async fn late_joiner_gets_board() {
    let s = start().await;
    let (t, k) = (s.login("teacher", "teacher").await, s.login("kim", "").await);
    let mut tw = s.connect("lb1", &t).await;
    drain(&mut tw, 2).await;
    send(&mut tw, json!({"type": "DRAW", "payload": {"x": 0.1, "y": 0.2, "color": "#ff0000", "isDragging": false}})).await;
    send(&mut tw, json!({"type": "TEXT", "payload": {"x": 0.3, "y": 0.3, "text": "hi", "color": "#000000", "size": 20}})).await;
    drain(&mut tw, 2).await;
    let mut late = s.connect("lb1", &k).await;
    recv(&mut late).await;
    let st = recv(&mut late).await;
    let board = st["payload"]["board"].as_array().unwrap().clone();
    assert_eq!(board.len(), 2);
    assert_eq!(board[0]["type"], "DRAW");
    assert_eq!(board[1]["type"], "TEXT");
    send(&mut tw, json!({"type": "CLEAR", "payload": {}})).await;
    drain(&mut tw, 2).await;
    let mut late2 = s.connect("lb1", &k).await;
    recv(&mut late2).await;
    assert_eq!(recv(&mut late2).await["payload"]["board"].as_array().unwrap().len(), 0);
}

#[tokio::test]
async fn poll_results_saved() {
    let s = start().await;
    let (t, k) = (s.login("teacher", "teacher").await, s.login("kim", "").await);
    let mut tw = s.connect("pr1", &t).await;
    drain(&mut tw, 2).await;
    let mut kw = s.connect("pr1", &k).await;
    drain(&mut tw, 1).await;
    drain(&mut kw, 2).await;
    assert_eq!(s.get(&format!("/api/polls/pr1?token={t}")).await.status(), 404); // 아직 없음
    // 실명 설문 + 익명 설문 + 퀴즈
    send(&mut tw, json!({"type": "SURVEY_START", "payload": {"question": "점심?", "options": ["한식", "중식"], "anonymous": false}})).await;
    drain(&mut tw, 1).await;
    drain(&mut kw, 1).await;
    send(&mut kw, json!({"type": "SURVEY_ANSWER", "payload": {"choice": 1}})).await;
    drain(&mut tw, 2).await; // SURVEY_RESULT + SURVEY_VOTERS
    send(&mut tw, json!({"type": "SURVEY_END"})).await;
    drain(&mut tw, 1).await;
    send(&mut tw, json!({"type": "QUIZ_START", "payload": {"question": "1+1=2?", "options": ["O", "X"]}})).await;
    drain(&mut tw, 1).await;
    send(&mut tw, json!({"type": "QUIZ_END"})).await;
    drain(&mut tw, 1).await;
    assert_eq!(s.get(&format!("/api/polls/pr1?token={k}")).await.status(), 403); // 수강생 불가
    let body = s.get(&format!("/api/polls/pr1?token={t}")).await.text().await.unwrap();
    let rows: Vec<Value> = body.lines().map(|l| serde_json::from_str(l).unwrap()).collect();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0]["kind"], "survey");
    assert_eq!(rows[0]["tally"], json!([0, 1]));
    assert_eq!(rows[0]["votes"], json!({"kim": 1}));
    assert_eq!(rows[1]["kind"], "quiz");
    assert_eq!(rows[1]["question"], "1+1=2?");
}

#[tokio::test]
async fn move_objects() {
    let s = start().await;
    let (t, k) = (s.login("teacher", "teacher").await, s.login("kim", "").await);
    let mut tw = s.connect("mv1", &t).await;
    drain(&mut tw, 2).await;
    let mut sw = s.connect("mv1", &k).await;
    drain(&mut tw, 1).await;
    drain(&mut sw, 2).await;
    // 개체마다 번호(oid)가 붙는다: 글씨 1, 도형 2, 펜 획 3(이어지는 점도 같은 번호), 지우개 획은 번호 없음
    send(&mut tw, json!({"type": "TEXT", "payload": {"x": 0.2, "y": 0.2, "text": "안녕"}})).await;
    assert_eq!(recv(&mut sw).await["payload"]["oid"], 1);
    send(&mut tw, json!({"type": "SHAPE", "payload": {"kind": "rect", "x1": 0.1, "y1": 0.1, "x2": 0.3, "y2": 0.3}})).await;
    assert_eq!(recv(&mut sw).await["payload"]["oid"], 2);
    send(&mut tw, json!({"type": "DRAW", "payload": {"x": 0.5, "y": 0.5, "isDragging": false}})).await;
    assert_eq!(recv(&mut sw).await["payload"]["oid"], 3);
    send(&mut tw, json!({"type": "DRAW", "payload": {"x": 0.6, "y": 0.6, "isDragging": true}})).await;
    assert_eq!(recv(&mut sw).await["payload"]["oid"], 3);
    send(&mut tw, json!({"type": "DRAW", "payload": {"x": 0.7, "y": 0.7, "isDragging": false, "mode": "erase"}})).await;
    assert!(recv(&mut sw).await["payload"].get("oid").is_none());
    drain(&mut tw, 5).await;

    // 수강생은 이동할 수 없다
    send(&mut sw, json!({"type": "MOVE", "payload": {"oid": 1, "dx": 0.1, "dy": 0.1}})).await;
    assert_eq!(recv(&mut sw).await["type"], "ERROR");
    // 번호가 없거나 숫자가 아니면 무시, 이동량은 -1~1로 제한
    send(&mut tw, json!({"type": "MOVE", "payload": {"dx": 0.1}})).await;
    send(&mut tw, json!({"type": "MOVE", "payload": {"oid": "x", "dx": 0.1}})).await;
    send(&mut tw, json!({"type": "MOVE", "payload": {"oid": 2, "dx": 0.25, "dy": -9}})).await;
    let m = recv(&mut sw).await;
    assert_eq!(m["type"], "MOVE");
    assert_eq!(m["payload"], json!({"oid": 2, "dx": 0.25, "dy": -1.0}));
    recv(&mut tw).await;

    // 늦게 입장한 사람은 옮겨진 위치를 받는다(도형 2번: x +0.25, y -1.0)
    send(&mut tw, json!({"type": "MOVE", "payload": {"oid": 3, "dx": 0.1, "dy": 0.0}})).await;
    recv(&mut tw).await;
    let mut late = s.connect("mv1", &k).await;
    recv(&mut late).await;
    let state = recv(&mut late).await;
    let board = state["payload"]["board"].as_array().unwrap();
    let shape = board.iter().find(|b| b["type"] == "SHAPE").unwrap();
    assert_eq!(shape["payload"]["x1"], 0.35);
    assert_eq!(shape["payload"]["y1"], -0.9);
    let strokes: Vec<&Value> = board.iter().filter(|b| b["payload"]["oid"] == 3).collect();
    assert_eq!(strokes.len(), 2);
    assert_eq!(strokes[0]["payload"]["x"], 0.6);
    assert_eq!(strokes[1]["payload"]["x"], 0.7);
    let text = board.iter().find(|b| b["type"] == "TEXT").unwrap();
    assert_eq!(text["payload"]["x"], 0.2); // 옮기지 않은 개체는 그대로
}

// ---------- YouTube 재송출 프록시 ----------

/// 가짜 송출 서버: Bearer 비밀키가 맞아야 200을 돌려준다. 받은 본문을 그대로 기록해 둔다.
async fn stub_restream() -> (u16, std::sync::Arc<std::sync::Mutex<Vec<Value>>>) {
    use axum::{Json, Router, http::{HeaderMap, StatusCode}, response::IntoResponse, routing::{get, post}};
    let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::<Value>::new()));
    let seen2 = seen.clone();
    let stub = Router::new()
        .route(
            "/api/restream/start",
            post(move |h: HeaderMap, Json(b): Json<Value>| {
                let seen = seen2.clone();
                async move {
                    if h.get("authorization").and_then(|v| v.to_str().ok()) != Some("Bearer re-key") {
                        return StatusCode::UNAUTHORIZED.into_response();
                    }
                    seen.lock().unwrap().push(b.clone());
                    Json(json!({"ok": true, "room": b["room"]})).into_response()
                }
            }),
        )
        .route("/api/restream/stop", post(|| async { Json(json!({"ok": true})) }))
        .route("/api/restream/status", get(|| async { Json(json!({"streams": {"c1": {"running": true}}})) }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move { axum::serve(listener, stub).await.ok() });
    (port, seen)
}

#[tokio::test]
async fn youtube_relay() {
    let (port, seen) = stub_restream().await;
    let s = start_cfg(move |cfg| {
        cfg.restream_url = Some(format!("http://127.0.0.1:{port}"));
        cfg.restream_secret = "re-key".into();
    })
    .await;
    let teacher = s.login("teacher", "teacher").await;
    let student = s.login("kim", "").await;

    // 수강생은 403
    let r = s.post(&format!("/api/youtube/start?token={student}"), json!({"room": "c1", "streamKey": "abcd-1234"})).await;
    assert_eq!(r.status(), 403);

    // 강사: stub이 받은 본문에 방·YouTube RTMP·인증 토큰이 들어 있어야 한다
    let r = s.post(&format!("/api/youtube/start?token={teacher}"), json!({"room": "c1", "streamKey": "abcd-1234"})).await;
    assert_eq!(r.status(), 200);
    let body = seen.lock().unwrap().clone();
    assert_eq!(body.len(), 1);
    assert_eq!(body[0]["room"], "c1");
    assert_eq!(body[0]["dest"], "rtmps://a.rtmps.youtube.com/live2/abcd-1234");
    let rt = body[0]["token"].as_str().unwrap();
    // 송출용 토큰은 그 강의실 영상 읽기에만 쓸 수 있다
    let mtx = |action: &str, path: &str| s.post("/api/mediamtx/auth", json!({"action": action, "path": path, "token": rt}));
    assert_eq!(mtx("read", "c1").await.status(), 200);
    assert_eq!(mtx("read", "c2").await.status(), 401);
    assert_eq!(mtx("publish", "c1").await.status(), 401);
    assert_eq!(s.get(&format!("/api/recordings?room=c1&token={rt}")).await.status(), 401);

    // 잘못된 방·키는 upstream에 가지 않고 400
    let r = s.post(&format!("/api/youtube/start?token={teacher}"), json!({"room": "a/b", "streamKey": "x"})).await;
    assert_eq!(r.status(), 400);
    let r = s.post(&format!("/api/youtube/start?token={teacher}"), json!({"room": "c1", "streamKey": "bad key!"})).await;
    assert_eq!(r.status(), 400);
    assert_eq!(seen.lock().unwrap().len(), 1);

    // 키 기억하기: 저장한 뒤에는 키 없이 시작할 수 있고, 다른 강의자에게는 보이지 않는다
    let start = async |t: &str, b: Value| s.post(&format!("/api/youtube/start?token={t}"), b).await;
    assert_eq!(start(&teacher, json!({"room": "c1"})).await.status(), 400);
    assert_eq!(start(&teacher, json!({"room": "c1", "streamKey": "keep-1", "remember": true})).await.status(), 200);
    assert_eq!(start(&teacher, json!({"room": "c1"})).await.status(), 200);
    assert!(seen.lock().unwrap().last().unwrap()["dest"].as_str().unwrap().ends_with("/keep-1"));
    let saved = async |t: &str| s.get(&format!("/api/youtube/status?token={t}")).await.json::<Value>().await.unwrap()["saved"] == true;
    let admin = s.login("admin", "admin").await;
    assert!(saved(&teacher).await && !saved(&admin).await);
    assert_eq!(s.post(&format!("/api/youtube/forget?token={student}"), json!({})).await.status(), 403);
    assert_eq!(s.post(&format!("/api/youtube/forget?token={teacher}"), json!({})).await.status(), 200);
    assert!(!saved(&teacher).await);

    // stop·status 프록시
    let r = s.post(&format!("/api/youtube/stop?token={teacher}"), json!({"room": "c1"})).await;
    assert_eq!(r.status(), 200);
    let r = s.get(&format!("/api/youtube/status?token={teacher}")).await;
    let v: Value = r.json().await.unwrap();
    assert_eq!(v["enabled"], true);
    assert_eq!(v["streams"]["c1"]["running"], true);
}

#[tokio::test]
async fn youtube_disabled_without_url() {
    let s = start().await; // restream_url 없음
    let teacher = s.login("teacher", "teacher").await;
    let r = s.get(&format!("/api/youtube/status?token={teacher}")).await;
    assert_eq!(r.json::<Value>().await.unwrap()["enabled"], false);
    let r = s.post(&format!("/api/youtube/start?token={teacher}"), json!({"room": "c1", "streamKey": "k1"})).await;
    assert_eq!(r.status(), 503);
}

// ---------- 채팅 웹훅 ----------

/// 웹훅 수신기 stub: POST 본문을 순서대로 모아 둔다.
async fn stub_webhook() -> (u16, std::sync::Arc<std::sync::Mutex<Vec<Value>>>) {
    use axum::{Json, Router, response::IntoResponse, routing::post};
    let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::<Value>::new()));
    let seen2 = seen.clone();
    let app = Router::new().route(
        "/hook",
        post(move |Json(b): Json<Value>| {
            let seen = seen2.clone();
            async move {
                seen.lock().unwrap().push(b);
                Json(json!({})).into_response()
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move { axum::serve(listener, app).await.ok() });
    (port, seen)
}

async fn wait_seen(seen: &std::sync::Mutex<Vec<Value>>, n: usize) -> bool {
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while std::time::Instant::now() < deadline {
        if seen.lock().unwrap().len() >= n {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    false
}

#[tokio::test]
async fn chat_webhook() {
    let (port, seen) = stub_webhook().await;
    let url = format!("http://127.0.0.1:{port}/hook");
    let s = start().await;
    let teacher = s.login("teacher", "teacher").await;
    let student = s.login("kim", "").await;

    // 수강생은 설정 불가, 잘못된 주소·형식은 400
    let r = s.post(&format!("/api/webhook/wh1?token={student}"), json!({"url": url})).await;
    assert_eq!(r.status(), 403);
    let r = s.post(&format!("/api/webhook/wh1?token={teacher}"), json!({"url": "ftp://x"})).await;
    assert_eq!(r.status(), 400);
    let r = s.post(&format!("/api/webhook/wh1?token={teacher}"), json!({"url": url, "format": "xml"})).await;
    assert_eq!(r.status(), 400);

    // 설정 → 파일로 저장되고 GET으로 읽힌다
    let r = s.post(&format!("/api/webhook/wh1?token={teacher}"), json!({"url": url, "format": "json"})).await;
    assert_eq!(r.status(), 200);
    assert!(s.chat_dir.join("wh1").join("webhook.json").exists());
    let v: Value = s.get(&format!("/api/webhook/wh1?token={teacher}")).await.json().await.unwrap();
    assert_eq!(v["url"], url);

    // 공개 채팅이 웹훅으로 나간다
    let mut ws = s.connect("wh1", &student).await;
    recv(&mut ws).await; // MEMBERS
    recv(&mut ws).await; // STATE
    send(&mut ws, json!({"type": "CHAT", "payload": {"text": "웹훅 테스트"}})).await;
    recv(&mut ws).await; // CHAT 에코
    assert!(wait_seen(&seen, 1).await);
    {
        let got = &seen.lock().unwrap()[0];
        assert_eq!(got["type"], "chat");
        assert_eq!(got["name"], "kim");
        assert_eq!(got["text"], "웹훅 테스트");
        assert_eq!(got["room"], "wh1");
    }

    // DM은 웹훅으로 나가지 않는다
    send(&mut ws, json!({"type": "DM", "payload": {"to": "kim", "text": "비밀"}})).await;
    recv(&mut ws).await; // DM 에코
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(seen.lock().unwrap().len(), 1, "DM이 웹훅으로 새면 안 됨");

    // discord 형식은 content 필드로 보낸다
    let r = s.post(&format!("/api/webhook/wh1?token={teacher}"), json!({"url": url, "format": "discord"})).await;
    assert_eq!(r.status(), 200);
    send(&mut ws, json!({"type": "CHAT", "payload": {"text": "두번째"}})).await;
    recv(&mut ws).await;
    assert!(wait_seen(&seen, 2).await);
    assert_eq!(seen.lock().unwrap()[1]["content"], "**kim**: 두번째");

    // 해제하면 파일이 지워지고 더 이상 안 나간다
    let r = s.post(&format!("/api/webhook/wh1?token={teacher}"), json!({"url": ""})).await;
    assert_eq!(r.status(), 200);
    assert!(!s.chat_dir.join("wh1").join("webhook.json").exists());
    send(&mut ws, json!({"type": "CHAT", "payload": {"text": "세번째"}})).await;
    recv(&mut ws).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(seen.lock().unwrap().len(), 2, "해제 후에도 발송됨");
}

/// 원하는 종류의 메시지가 올 때까지 읽는다(다른 종류는 건너뛴다).
async fn recv_type(ws: &mut Ws, ty: &str) -> Value {
    loop {
        let m = recv(ws).await;
        if m["type"] == ty {
            return m;
        }
    }
}

#[tokio::test]
async fn move_is_recorded() {
    let s = start().await;
    let t = s.login("teacher", "teacher").await;
    let mut tw = s.connect("mr1", &t).await;
    send(&mut tw, json!({"type": "REC_START"})).await;
    send(&mut tw, json!({"type": "TEXT", "payload": {"x": 0.1, "y": 0.1, "text": "hi"}})).await;
    let oid = recv_type(&mut tw, "TEXT").await["payload"]["oid"].clone();
    send(&mut tw, json!({"type": "MOVE", "payload": {"oid": oid, "dx": 0.5, "dy": 0.25}})).await;
    recv_type(&mut tw, "MOVE").await;
    let files: Value = s.get(&format!("/api/recordings?token={t}")).await.json().await.unwrap();
    let file = files[0]["file"].as_str().unwrap();
    let body = s.get(&format!("/api/recordings/mr1/{file}?token={t}")).await.text().await.unwrap();
    let moved = body.lines().map(|l| serde_json::from_str::<Value>(l).unwrap()).find(|e| e["type"] == "MOVE").expect("이동이 기록되어야 한다");
    assert_eq!(moved["payload"], json!({"oid": oid, "dx": 0.5, "dy": 0.25}));
}

#[tokio::test]
async fn student_pen_permission() {
    let s = start().await;
    let (t, k, l) = (s.login("teacher", "teacher").await, s.login("kim", "").await, s.login("lee", "").await);
    let mut tw = s.connect("pn1", &t).await;
    let mut kw = s.connect("pn1", &k).await;
    let mut lw = s.connect("pn1", &l).await;
    let dot = |x: f64, drag: bool| json!({"type": "DRAW", "payload": {"x": x, "y": 0.5, "isDragging": drag}});
    recv_type(&mut lw, "STATE").await;

    send(&mut kw, dot(0.1, false)).await; // 허용 전에는 거부
    recv_type(&mut kw, "ERROR").await;
    send(&mut kw, json!({"type": "PEN_REQUEST"})).await;
    assert_eq!(recv_type(&mut tw, "PEN_STATE").await["payload"], json!({"drawers": [], "requests": ["kim"], "requested": false}));
    assert_eq!(recv_type(&mut kw, "PEN_STATE").await["payload"], json!({"drawers": [], "requests": [], "requested": true}));
    send(&mut kw, json!({"type": "PEN_GRANT", "payload": {"name": "kim"}})).await; // 스스로 허용할 수 없다
    recv_type(&mut kw, "ERROR").await;
    send(&mut tw, json!({"type": "PEN_GRANT", "payload": {"name": "nobody"}})).await; // 접속하지 않은 사람은 무시
    send(&mut tw, json!({"type": "PEN_GRANT", "payload": {"name": "kim"}})).await;
    assert_eq!(recv_type(&mut kw, "PEN_STATE").await["payload"], json!({"drawers": ["kim"], "requests": [], "requested": false}));

    // 강의자와 수강생이 번갈아 점을 보내도 획 번호가 섞이지 않는다
    send(&mut kw, dot(0.1, false)).await;
    let a = recv_type(&mut tw, "DRAW").await;
    send(&mut tw, dot(0.8, false)).await;
    let b = recv_type(&mut tw, "DRAW").await;
    send(&mut kw, dot(0.2, true)).await;
    let c = recv_type(&mut tw, "DRAW").await;
    assert_eq!((&a["by"], &b["by"]), (&json!("kim"), &json!("teacher")));
    assert_eq!(a["payload"]["oid"], c["payload"]["oid"]);
    assert_ne!(a["payload"]["oid"], b["payload"]["oid"]);

    // 전체 지우기·배경은 허용받아도 강의자만, 허용받지 않은 수강생은 여전히 거부
    for m in [json!({"type": "CLEAR"}), json!({"type": "BOARD_BG", "payload": {"bg": "black"}})] {
        send(&mut kw, m).await;
        recv_type(&mut kw, "ERROR").await;
    }
    send(&mut lw, dot(0.3, false)).await;
    recv_type(&mut lw, "ERROR").await;

    send(&mut tw, json!({"type": "PEN_REVOKE", "payload": {"name": "kim"}})).await;
    assert_eq!(recv_type(&mut kw, "PEN_STATE").await["payload"]["drawers"], json!([]));
    send(&mut kw, dot(0.4, false)).await;
    recv_type(&mut kw, "ERROR").await;

    // 요청 없이 바로 허용, 나가면 자동 회수
    send(&mut tw, json!({"type": "PEN_GRANT", "payload": {"name": "lee"}})).await;
    assert_eq!(recv_type(&mut lw, "PEN_STATE").await["payload"]["drawers"], json!([])); // 앞의 회수 알림이 먼저 온다
    drop(lw);
    loop {
        if recv_type(&mut tw, "PEN_STATE").await["payload"]["drawers"] == json!(["lee"]) {
            break;
        }
    }
    assert_eq!(recv_type(&mut tw, "PEN_STATE").await["payload"]["drawers"], json!([]));
}

#[tokio::test]
async fn recording_info_and_snapshot() {
    let s = start().await;
    let (t, k) = (s.login("teacher", "teacher").await, s.login("kim", "").await);
    let mut tw = s.connect("rs1", &t).await;
    assert!(recv_type(&mut tw, "STATE").await["payload"]["rec"].is_null());
    send(&mut tw, json!({"type": "BOARD_BG", "payload": {"bg": "green"}})).await;
    send(&mut tw, json!({"type": "TEXT", "payload": {"x": 0.1, "y": 0.1, "text": "녹화 전"}})).await;
    send(&mut tw, json!({"type": "REC_START"})).await;
    let rec = recv_type(&mut tw, "REC_STATE").await["payload"]["rec"].clone();
    let file = rec["file"].as_str().unwrap();
    assert!(rec["wall"].is_string() && rec["elapsed"].is_u64());
    // 늦게 입장한 수강생도 녹화 정보를 받고 기록을 읽을 수 있다. 녹화 전 판서·배경은 맨 앞에 들어 있다.
    let mut kw = s.connect("rs1", &k).await;
    assert_eq!(recv_type(&mut kw, "STATE").await["payload"]["rec"]["file"], file);
    let body = s.get(&format!("/api/recordings/rs1/{file}?token={k}")).await.text().await.unwrap();
    let types: Vec<Value> = body.lines().map(|l| serde_json::from_str::<Value>(l).unwrap()["type"].clone()).collect();
    assert_eq!(types, ["REC_START", "BOARD_BG", "TEXT"]);
}

#[cfg(unix)]
#[tokio::test]
async fn overlay_launch_rules() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let (app, out) = (dir.path().join("paint"), dir.path().join("out"));
    std::fs::write(&app, format!("#!/bin/sh\nif [ \"$1\" = --monitors ]; then echo '[{{\"index\":0}},{{\"index\":1}}]'; else echo \"$@\" > '{}'; fi\n", out.display())).unwrap();
    std::fs::set_permissions(&app, std::fs::Permissions::from_mode(0o755)).unwrap();
    let path = app.clone();
    let s = start_cfg(move |c| c.paint_app = Some(path)).await;
    let (t, k) = (s.login("teacher", "teacher").await, s.login("kim", "").await);
    assert_eq!(s.get(&format!("/api/overlay?token={k}")).await.status(), 403); // 수강생 불가
    assert_eq!(s.post(&format!("/api/overlay?token={k}"), json!({})).await.status(), 403);
    let v: Value = s.get(&format!("/api/overlay?token={t}")).await.json().await.unwrap();
    assert_eq!(v["enabled"], true);
    assert_eq!(s.get(&format!("/api/overlay/monitors?token={k}")).await.status(), 403);
    let v: Value = s.get(&format!("/api/overlay/monitors?token={t}")).await.json().await.unwrap();
    assert_eq!(v["monitors"][1]["index"], 1);
    assert_eq!(s.post(&format!("/api/overlay?token={t}&monitor=x"), json!({})).await.status(), 400); // 숫자만 받는다
    assert_eq!(s.post(&format!("/api/overlay?token={t}&monitor=1"), json!({})).await.status(), 200);
    for _ in 0..50 {
        if std::fs::read_to_string(&out).is_ok_and(|x| x.trim() == "--overlay --monitor=1") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(std::fs::read_to_string(&out).unwrap().trim(), "--overlay --monitor=1");
    assert_eq!(s.post(&format!("/api/overlay?token={t}"), json!({})).await.status(), 200);
    // 앱이 설정되지 않은 서버에서는 꺼져 있다
    let s2 = start().await;
    let t2 = s2.login("teacher", "teacher").await;
    let v: Value = s2.get(&format!("/api/overlay?token={t2}")).await.json().await.unwrap();
    assert_eq!(v["enabled"], false);
    assert_eq!(s2.post(&format!("/api/overlay?token={t2}"), json!({})).await.status(), 403);
}

#[tokio::test]
async fn signup_approval_and_block() {
    let s = start().await;
    let t = s.login("teacher", "teacher").await;
    let post = |p: &str, b: Value| { let p = p.to_string(); let s = &s; async move { let r = s.post(&p, b).await; (r.status().as_u16(), r.json::<Value>().await.unwrap_or_default()) } };
    // 가입 규칙
    for (id, name, pw) in [("ab", "가", "password1"), ("한글", "가", "password1"), ("hong", "", "password1"), ("hong", "홍\u{200b}길동", "password1"), ("hong", "홍길동", "short"), ("teacher", "가", "password1"), ("hong", "Teacher", "password1")] {
        assert_eq!(post("/api/signup", json!({"id": id, "name": name, "password": pw})).await.0, 400, "{id}/{name}/{pw}");
    }
    let mut tw = s.connect("ac1", &t).await;
    drain(&mut tw, 2).await;
    assert_eq!(post("/api/signup", json!({"id": "Hong", "name": "홍 길동", "password": "password1"})).await.0, 200);
    let m = recv(&mut tw).await; // 강의자에게 바로 알린다
    assert_eq!((m["type"].as_str(), m["payload"]["pending"].as_i64()), (Some("ACCOUNTS"), Some(1)));
    assert_eq!(post("/api/signup", json!({"id": "hong2", "name": "홍길동", "password": "password1"})).await.0, 400); // 같은 이름
    // 승인 전에는 못 들어온다. 비밀번호가 틀리면 승인 대기인지도 알려 주지 않는다
    let cred = json!({"id": "hong", "password": "password1"});
    let (c, v) = post("/api/login", cred.clone()).await;
    assert_eq!((c, v["code"].as_str()), (403, Some("pending")));
    assert_eq!(post("/api/login", json!({"id": "hong", "password": "wrong"})).await.0, 401);
    // 관리는 강의자만, 강의자 계정은 대상이 아니다
    let k = s.login("kim", "").await;
    let manage = |id: &str, token: &str, action: &str| post(&format!("/api/accounts/{id}?token={token}"), json!({"action": action}));
    assert_eq!(manage("hong", &k, "approve").await.0, 403);
    assert_eq!(s.get(&format!("/api/accounts?token={k}")).await.status(), 403);
    assert_eq!(manage("teacher", &t, "block").await.0, 400);
    assert_eq!(manage("hong", &t, "approve").await.0, 200);
    let (c, v) = post("/api/login", cred.clone()).await;
    assert_eq!((c, v["role"].as_str(), v["name"].as_str()), (200, Some("student"), Some("홍 길동")));
    let h = v["token"].as_str().unwrap().to_string();
    let list = s.get(&format!("/api/accounts?token={t}")).await.text().await.unwrap();
    assert!(list.contains("홍 길동") && !list.contains("argon2"));
    // 정지하면 열린 화면이 끊기고 토큰도 막힌다
    let mut hw = s.connect("ac1", &h).await;
    drain(&mut hw, 2).await;
    assert_eq!(manage("hong", &t, "block").await.0, 200);
    assert_eq!(recv_type(&mut hw, "KICKED").await["type"], "KICKED");
    assert!(!matches!(tokio::time::timeout(Duration::from_secs(3), hw.next()).await.expect("연결을 닫아야 한다"), Some(Ok(Message::Text(_)))));
    assert!(connect_async(format!("ws://{}/ws/ac1?token={h}", s.addr)).await.is_err());
    assert_eq!(post("/api/mediamtx/auth", json!({"action": "read", "path": "ac1", "token": h})).await.0, 401);
    assert_eq!(post("/api/login", cred.clone()).await.1["code"], "blocked");
    assert_eq!(manage("hong", &t, "unblock").await.0, 200);
    assert!(connect_async(format!("ws://{}/ws/ac1?token={h}", s.addr)).await.is_err()); // 예전 토큰은 계속 막힌다
    // 초기화: 임시 비밀번호로는 새 비밀번호를 정해야 들어온다
    let temp = manage("hong", &t, "reset").await.1["password"].as_str().unwrap().to_string();
    assert_eq!(post("/api/login", cred).await.0, 401);
    assert_eq!(post("/api/login", json!({"id": "hong", "password": temp})).await.1["code"], "change");
    assert_eq!(post("/api/login", json!({"id": "hong", "password": temp, "newPassword": temp})).await.0, 400);
    assert_eq!(post("/api/login", json!({"id": "hong", "password": temp, "newPassword": "password2"})).await.0, 200);
    assert_eq!(post("/api/login", json!({"id": "hong", "password": "password2"})).await.0, 200);
    // 거절하면 지워져 다시 신청할 수 있다
    for _ in 0..2 {
        assert_eq!(post("/api/signup", json!({"id": "park", "name": "박", "password": "password1"})).await.0, 200);
        assert_eq!(manage("park", &t, "reject").await.0, 200);
    }
}

#[tokio::test]
async fn login_is_rate_limited() {
    let s = start().await;
    for _ in 0..5 {
        assert_eq!(s.post("/api/login", json!({"id": "teacher", "password": "x"})).await.status(), 401);
    }
    assert_eq!(s.post("/api/login", json!({"id": "teacher", "password": "teacher"})).await.status(), 429);
    assert_eq!(s.post("/api/login", json!({"id": "admin", "password": "admin"})).await.status(), 200); // 다른 계정은 그대로
}

#[tokio::test]
async fn first_teacher_setup() {
    let s = start_cfg(|c| c.accounts = std::sync::Arc::new(lecture_server::accounts::Accounts::memory())).await;
    let state = || async { s.get("/api/setup").await.json::<Value>().await.unwrap() };
    assert_eq!(state().await, json!({"needed": true, "here": true}));
    let body = json!({"id": "prof", "name": "김 교수", "password": "password1"});
    // 다른 주소 이름이나 중계 서버를 거친 요청은 막는다
    for (k, v) in [("host", "evil.example"), ("x-forwarded-for", "10.0.0.9")] {
        assert_eq!(s.http.post(s.url("/api/setup")).header(k, v).json(&body).send().await.unwrap().status(), 403, "{k}");
    }
    assert_eq!(s.post("/api/setup", json!({"id": "prof", "name": "김 교수", "password": "short"})).await.status(), 400);
    let (a, b) = tokio::join!(s.post("/api/setup", body.clone()), s.post("/api/setup", json!({"id": "other", "name": "다른이", "password": "password1"})));
    assert_eq!([a.status().as_u16(), b.status().as_u16()].iter().filter(|c| **c == 200).count(), 1); // 한 명만
    assert_eq!(state().await["needed"], false);
    // 예전 기본 비밀번호는 없다
    assert_eq!(s.post("/api/login", json!({"id": "teacher", "password": "teacher"})).await.status(), 401);
}

#[tokio::test]
async fn accounts_survive_restart() {
    use lecture_server::accounts::Accounts;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("sub/lecture.db");
    let secret = {
        let a = Accounts::open(&path).unwrap();
        a.setup("prof", "교수", "password1").unwrap();
        a.signup("hong", "홍길동", "password1").unwrap();
        a.secret()
    };
    let raw = std::fs::read(&path).unwrap();
    assert!(!raw.windows(9).any(|w| w == b"password1")); // 비밀번호 원문은 남지 않는다
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
    }
    let a = Accounts::open(&path).unwrap();
    assert_eq!((a.secret(), a.pending(), a.has_staff()), (secret, 1, true));
    assert!(a.check("PROF", "password1").is_some() && a.check("prof", "password2").is_none());
    a.ensure_staff("prof", "password3", "teacher").unwrap(); // 환경변수로 비밀번호를 다시 정한 경우
    assert!(a.check("prof", "password3").is_some());
    a.remove_staff();
    assert!(!a.has_staff() && a.pending() == 1);
}

#[tokio::test]
async fn students_list_only_one_room() {
    let s = start().await;
    let (t, k) = (s.login("teacher", "teacher").await, s.login("kim", "").await);
    for room in ["ra", "rb"] {
        let mut w = s.connect(room, &t).await;
        drain(&mut w, 2).await;
        send(&mut w, json!({"type": "REC_START"})).await;
        recv_type(&mut w, "REC_STATE").await;
    }
    let s2 = &s;
    let get = |q: String| async move { s2.get(&format!("/api/recordings?{q}")).await };
    assert_eq!(get(format!("token={k}")).await.status(), 403);
    assert_eq!(get("room=ra&token=bad".into()).await.status(), 401);
    let one: Value = get(format!("room=ra&token={k}")).await.json().await.unwrap();
    assert_eq!((one.as_array().unwrap().len(), one[0]["room"].as_str()), (1, Some("ra")));
    let all: Value = get(format!("token={t}")).await.json().await.unwrap();
    assert_eq!(all.as_array().unwrap().len(), 2);
}

// ---------- 수업 기록 ----------

async fn body(r: reqwest::Response) -> Value {
    r.json().await.unwrap()
}

#[tokio::test]
async fn lessons_and_attendance() {
    let s = start().await;
    let (t, k) = (s.login("teacher", "teacher").await, s.login("kim", "").await);
    // 강의자보다 먼저 온 수강생도 수업이 시작되면 출석으로 센다
    let mut kw = s.connect("ls1", &k).await;
    drain(&mut kw, 2).await;
    assert_eq!(body(s.get(&format!("/api/lessons/ls1?token={t}")).await).await["lessons"], json!([]));
    let mut tw = s.connect("ls1", &t).await;
    drain(&mut tw, 2).await;
    drain(&mut kw, 1).await;
    let kw2 = s.connect("ls1", &k).await; // 같은 사람이 두 창으로
    drain(&mut tw, 1).await;
    send(&mut kw, json!({"type": "QUESTION", "payload": {"text": "왜요?"}})).await;
    let q = recv(&mut tw).await;
    assert_eq!(q["type"], "QUESTION");
    send(&mut tw, json!({"type": "QUESTION_DONE", "payload": {"id": q["payload"]["id"]}})).await;
    assert_eq!(recv(&mut tw).await["type"], "QUESTION_DONE");
    send(&mut tw, json!({"type": "QUIZ_START", "payload": {"question": "1+1=2?"}})).await;
    drain(&mut tw, 1).await;
    send(&mut tw, json!({"type": "QUIZ_END"})).await;
    drain(&mut tw, 1).await;
    drop(kw2);
    drain(&mut tw, 1).await;

    let l = body(s.get(&format!("/api/lessons/ls1?token={t}")).await).await["lessons"].clone();
    assert_eq!((l.as_array().unwrap().len(), &l[0]["students"], &l[0]["polls"], &l[0]["ended"]), (1, &json!(1), &json!(1), &Value::Null));
    let id = l[0]["id"].as_i64().unwrap();
    let d = body(s.get(&format!("/api/lessons/ls1/{id}?token={t}")).await).await;
    assert_eq!(d["attendance"].as_array().unwrap().len(), 1, "{d}");
    assert_eq!((&d["attendance"][0]["id"], &d["attendance"][0]["here"]), (&json!("kim"), &json!(true)));
    assert_eq!((&d["questions"][0]["done"], &d["polls"][0]["question"]), (&json!(true), &json!("1+1=2?")));
    // 다른 강의실 이름으로는 볼 수 없고, 수강생은 아예 볼 수 없다
    assert_eq!(body(s.get(&format!("/api/lessons/other/{id}?token={t}")).await).await["attendance"], json!([]));
    for path in ["lessons/ls1", "lessons/ls1/1", "attendance/ls1", "discord/ls1"] {
        assert_eq!(s.get(&format!("/api/{path}?token={k}")).await.status(), 403, "{path}");
    }
    // 강의자가 나가면 수업이 끝나고, 바로 돌아오면 같은 수업으로 이어진다
    drop(tw);
    drain(&mut kw, 1).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    let l = body(s.get(&format!("/api/lessons/ls1?token={t}")).await).await["lessons"].clone();
    assert!(l[0]["ended"].is_i64());
    let mut tw = s.connect("ls1", &t).await;
    drain(&mut tw, 2).await;
    let l = body(s.get(&format!("/api/lessons/ls1?token={t}")).await).await["lessons"].clone();
    assert_eq!((l.as_array().unwrap().len(), &l[0]["ended"]), (1, &Value::Null));
    let a = body(s.get(&format!("/api/attendance/ls1?token={t}")).await).await["attendance"].clone();
    assert_eq!(a.as_array().unwrap().len(), 1);
    assert!(a[0]["ms"].as_i64().unwrap() <= a[0]["last"].as_i64().unwrap() - a[0]["first"].as_i64().unwrap());
}

#[test]
fn old_files_are_copied_once() {
    let (chat, recs) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let room = chat.path().join("old1");
    std::fs::create_dir_all(&room).unwrap();
    let ts = "2026-11-13T12:22:00+09:00";
    let lines = [
        json!({"ts": ts, "name": "kim", "text": "안녕"}),
        json!({"ts": ts, "name": "kim", "text": "몰래", "to": "lee"}),
        json!({"ts": ts, "name": "kim", "text": "", "file": {"id": "0123456789ab", "name": "a.pdf", "size": 3}}),
    ];
    let text = lines.iter().map(|l| format!("{l}\n")).collect::<String>() + "{잘린 줄";
    std::fs::write(room.join("chat.jsonl"), &text).unwrap();
    std::fs::write(room.join("polls.jsonl"), format!("{}\n", json!({"ts": ts, "kind": "quiz", "question": "Q", "options": ["O", "X"], "tally": [1, 0], "voted": 1, "votes": {"kim": 0}}))).unwrap();
    std::fs::create_dir_all(recs.path().join("old1")).unwrap();
    std::fs::write(recs.path().join("old1/20261113-122200.jsonl"), format!("{}\n{}\n", json!({"t": 0, "type": "REC_START", "wall": ts}), json!({"t": 61000, "type": "REC_STOP"}))).unwrap();

    let rec = lecture_server::accounts::Accounts::memory().records();
    assert_eq!(rec.import(chat.path(), recs.path()).unwrap(), 5);
    assert_eq!(rec.import(chat.path(), recs.path()).unwrap(), 0, "두 번째에는 옮기지 않는다");
    let c = rec.recent_chat("old1", 200);
    assert_eq!((c.len(), &c[1]["to"], &c[2]["file"]["name"]), (3, &json!("lee"), &json!("a.pdf")));
    assert!(c[0]["ts"].as_str().is_some_and(|t| t.starts_with("2026-11-1")));
    assert_eq!((&rec.polls("old1")[0]["question"], &rec.lessons("old1")["old"]), (&json!("Q"), &json!(1)));
    assert_eq!(rec.rec_ms().values().copied().collect::<Vec<_>>(), [61000]);
    assert_eq!(std::fs::read_to_string(room.join("chat.jsonl")).unwrap(), text, "원본은 그대로 둔다");
}

// ---------- 디스코드 ----------

/// 가짜 디스코드: 토큰이 good이면 연결해 주고, 이어서 보낼 글을 채널로 받는다.
async fn stub_discord() -> (String, tokio::sync::broadcast::Sender<Value>) {
    use axum::{Json, Router, extract::ws::{CloseFrame, Message as M, WebSocketUpgrade}, http::{HeaderMap, StatusCode}, response::IntoResponse, routing::get};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let (tx, _) = tokio::sync::broadcast::channel::<Value>(16);
    let feed = tx.clone();
    let app = Router::new()
        .route(
            "/gateway/bot",
            get(move |h: HeaderMap| async move {
                match h["authorization"].to_str().unwrap() {
                    "Bot good" | "Bot nointent" => Json(json!({"url": format!("ws://127.0.0.1:{port}")})).into_response(),
                    _ => StatusCode::UNAUTHORIZED.into_response(),
                }
            }),
        )
        .route(
            "/",
            get(move |ws: WebSocketUpgrade| async move {
                let mut rx = feed.subscribe();
                ws.on_upgrade(move |mut w| async move {
                    let say = |v: Value| M::Text(v.to_string().into());
                    w.send(say(json!({"op": 10, "d": {"heartbeat_interval": 1000}}))).await.unwrap();
                    let Some(Ok(M::Text(id))) = w.recv().await else { return };
                    let id: Value = serde_json::from_str(&id).unwrap();
                    assert_eq!((&id["op"], &id["d"]["intents"]), (&json!(2), &json!(33281)));
                    if id["d"]["token"] == "nointent" {
                        let _ = w.send(M::Close(Some(CloseFrame { code: 4014, reason: "".into() }))).await;
                        return;
                    }
                    w.send(say(json!({"op": 0, "s": 1, "t": "READY", "d": {"user": {"username": "강의봇"}}}))).await.unwrap();
                    w.send(say(json!({"op": 0, "s": 2, "t": "GUILD_CREATE", "d": {"id": "1", "name": "우리반", "channels": [
                        {"id": "10", "type": 0, "name": "수업"}, {"id": "11", "type": 2, "name": "음성"}]}}))).await.unwrap();
                    loop {
                        tokio::select! {
                            m = rx.recv() => { let Ok(m) = m else { return }; if w.send(say(json!({"op": 0, "s": 3, "t": "MESSAGE_CREATE", "d": m}))).await.is_err() { return } }
                            m = w.recv() => match m { Some(Ok(M::Text(t))) if t.contains("\"op\":1") => { let _ = w.send(say(json!({"op": 11}))).await; } Some(Ok(_)) => {} _ => return },
                        }
                    }
                })
            }),
        );
    tokio::spawn(async move { axum::serve(listener, app).await.ok() });
    (format!("http://127.0.0.1:{port}"), tx)
}

#[tokio::test]
async fn discord_to_room() {
    let (api, feed) = stub_discord().await;
    let s = start_cfg(move |cfg| cfg.discord_api = api).await;
    let (t, k) = (s.login("teacher", "teacher").await, s.login("kim", "").await);
    let url = format!("/api/discord/dc1?token={t}");
    let wait = async |want: &str| {
        for _ in 0..60 {
            let v = body(s.get(&url).await).await;
            if v["state"] == want && (want != "ok" || v["channels"] != json!([])) {
                return v;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("디스코드 상태가 {want}이(가) 되지 않음: {}", body(s.get(&url).await).await);
    };
    wait("off").await;
    assert_eq!(s.post(&url, json!({"token": "a b"})).await.status(), 400);
    s.post(&url, json!({"token": "bad"})).await;
    assert!(wait("error").await["detail"].as_str().unwrap().contains("토큰"));
    s.post(&url, json!({"token": "nointent"})).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(wait("error").await["detail"].as_str().unwrap().contains("Message Content Intent"));
    s.post(&url, json!({"token": "good", "channel": "10"})).await;
    let v = wait("ok").await;
    assert_eq!((v["channels"].as_array().unwrap().len(), &v["channel"], &v["bot"]), (1, &json!("10"), &json!("강의봇")));
    assert!(!v.to_string().contains("good"), "토큰을 돌려주면 안 된다");

    let mut kw = s.connect("dc1", &k).await;
    drain(&mut kw, 2).await;
    let msg = |ch: &str, text: &str| json!({"type": 0, "channel_id": ch, "content": text, "author": {"username": "teacher"}});
    feed.send(msg("99", "다른 채널")).unwrap();
    let mut hook = msg("10", "웹훅이 쓴 글");
    hook["webhook_id"] = json!("5");
    feed.send(hook).unwrap();
    feed.send(msg("10", "디스코드에서 안녕")).unwrap();
    let got = recv(&mut kw).await;
    assert_eq!(got, json!({"type": "CHAT", "payload": {"name": "teacher", "text": "디스코드에서 안녕", "via": "discord"}}));
    // 심장박동을 주고받으며 연결이 유지되고, 늦게 온 사람에게도 표시가 남아 있다
    tokio::time::sleep(Duration::from_millis(2300)).await;
    assert_eq!(wait("ok").await["state"], "ok");
    let mut tw = s.connect("dc1", &t).await;
    recv(&mut tw).await;
    let chat = recv(&mut tw).await["payload"]["chat"].clone();
    assert_eq!((chat.as_array().unwrap().len(), &chat[0]["via"]), (1, &json!("discord")));
    // 채널 연결을 풀면 더 들어오지 않고, 토큰을 지우면 꺼진다
    s.post(&url, json!({"channel": ""})).await;
    feed.send(msg("10", "안 보여야 함")).unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(s.accounts.records().all_chat("dc1").len(), 1);
    s.post(&url, json!({"token": ""})).await;
    assert_eq!(wait("off").await["hasToken"], false);
}

/// `ty`이고 조건에 맞는 메시지가 올 때까지 읽는다
async fn until(ws: &mut Ws, ty: &str, ok: impl Fn(&Value) -> bool) -> Value {
    loop {
        let m = recv(ws).await;
        if m["type"] == ty && ok(&m["payload"]) {
            return m["payload"].clone();
        }
    }
}

#[tokio::test]
async fn student_dual_screen() {
    let s = start().await;
    let (t, k) = (s.login("teacher", "teacher").await, s.login("kim", "").await);
    let on = |dev: &'static str| {
        let url = format!("ws://{}/ws/d1?token={k}&dev={dev}", s.addr);
        async move { connect_async(url).await.unwrap().0 }
    };
    let role = |r: &'static str| move |p: &Value| p["role"] == r;
    let mut tw = s.connect("d1", &t).await;
    let mut a = on("aaaaaaaa1").await;
    assert_eq!(until(&mut a, "DUAL", |_| true).await, json!({"screens": 1, "role": "", "off": false}));
    // 같은 컴퓨터의 다른 탭은 나누지 않는다
    let mut a2 = on("aaaaaaaa1").await;
    assert_eq!(until(&mut a2, "DUAL", |_| true).await["screens"], 1);
    a2.close(None).await.unwrap();
    // 두 번째 컴퓨터가 들어오면 첫 번째는 영상, 두 번째는 채팅
    let mut b = on("bbbbbbbb1").await;
    until(&mut a, "DUAL", role("video")).await;
    until(&mut b, "DUAL", role("chat")).await;
    let members = until(&mut tw, "MEMBERS", |p| p["members"][1]["screens"] == 2).await;
    assert_eq!(members["members"].as_array().unwrap().len(), 2, "한 사람은 한 줄");
    // 영상 쪽을 새로고침해도 역할이 유지된다
    a.close(None).await.unwrap();
    until(&mut b, "DUAL", |p| p["screens"] == 1 && p["role"] == "").await;
    let mut a = on("aaaaaaaa1").await;
    until(&mut a, "DUAL", role("video")).await;
    until(&mut b, "DUAL", role("chat")).await;
    // 바꾸기, 나누지 않기, 세 번째 컴퓨터
    send(&mut b, json!({"type": "DUAL_SWAP"})).await;
    until(&mut a, "DUAL", role("chat")).await;
    until(&mut b, "DUAL", role("video")).await;
    let mut c = on("cccccccc1").await;
    assert_eq!(until(&mut c, "DUAL", |_| true).await, json!({"screens": 3, "role": "", "off": false}));
    send(&mut a, json!({"type": "DUAL_OFF", "payload": {"off": true}})).await;
    until(&mut b, "DUAL", |p| p["off"] == true && p["role"] == "").await;
    // 한쪽에서 고른 답과 귓속말이 다른 쪽에도 보인다
    send(&mut tw, json!({"type": "QUIZ_START", "payload": {"question": "?"}})).await;
    until(&mut a, "QUIZ_START", |_| true).await;
    until(&mut b, "QUIZ_START", |_| true).await;
    send(&mut a, json!({"type": "QUIZ_ANSWER", "payload": {"choice": 1}})).await;
    assert_eq!(until(&mut b, "MY_ANSWER", |_| true).await, json!({"kind": "quiz", "choice": 1}));
    send(&mut a, json!({"type": "DM", "payload": {"to": "teacher", "text": "질문 있어요"}})).await;
    assert_eq!(until(&mut b, "DM", |_| true).await["text"], "질문 있어요");
    let mut a3 = on("aaaaaaaa1").await;
    assert_eq!(until(&mut a3, "STATE", |_| true).await["myQuiz"], 1);
}

#[tokio::test]
async fn remote_control_stays_between_my_own_computers() {
    let s = start().await;
    let (t, k, l) = (s.login("teacher", "teacher").await, s.login("kim", "").await, s.login("lee", "").await);
    let on = |tok: &str, dev: &str| {
        let url = format!("ws://{}/ws/r9?token={tok}&dev={dev}", s.addr);
        async move { connect_async(url).await.unwrap().0 }
    };
    let (mut a, mut b) = (on(&k, "aaaaaaaa1").await, on(&k, "bbbbbbbb1").await);
    let mut other = on(&l, "llllllll1").await;
    let remote = |p: Value| json!({"type": "DUAL_REMOTE", "payload": p});
    send(&mut a, remote(json!({"kind": "ask", "from": "spoofed0000"}))).await;
    assert_eq!(until(&mut b, "DUAL_REMOTE", |_| true).await, json!({"kind": "ask", "from": "aaaaaaaa1"}), "보낸 곳은 서버가 정한다");
    // 값은 정리해서 전하고, 모르는 종류는 버린다
    send(&mut a, remote(json!({"kind": "shell"}))).await;
    send(&mut a, remote(json!({"kind": "click", "x": 9, "y": -3, "extra": 1, "to": "bbbbbbbb1"}))).await;
    assert_eq!(until(&mut b, "DUAL_REMOTE", |_| true).await, json!({"kind": "click", "x": 1.0, "y": 0.0, "from": "aaaaaaaa1"}));
    // 다른 사람에게는 가지 않는다: 같은 방의 채팅을 받을 때까지 조작 메시지가 없어야 한다
    send(&mut a, json!({"type": "CHAT", "payload": {"text": "done"}})).await;
    loop {
        let m = recv(&mut other).await;
        assert_ne!(m["type"], "DUAL_REMOTE");
        if m["type"] == "CHAT" {
            break;
        }
    }
    // 강의자는 쓰지 않는다
    let (mut t1, mut t2) = (on(&t, "tttttttt1").await, on(&t, "tttttttt2").await);
    send(&mut t1, remote(json!({"kind": "ask"}))).await;
    send(&mut t1, json!({"type": "CHAT", "payload": {"text": "t"}})).await;
    loop {
        let m = recv(&mut t2).await;
        assert_ne!(m["type"], "DUAL_REMOTE");
        if m["type"] == "CHAT" && m["payload"]["text"] == "t" {
            break;
        }
    }
}

#[tokio::test]
async fn clipboard_between_two_computers() {
    let s = start().await;
    let (t, k, l) = (s.login("teacher", "teacher").await, s.login("kim", "").await, s.login("lee", "").await);
    let on = |tok: &str, dev: &str| {
        let url = format!("ws://{}/ws/c1?token={tok}&dev={dev}", s.addr);
        async move { connect_async(url).await.unwrap().0 }
    };
    let put = |tok: &str, mime: &'static str, body: Vec<u8>| s.http.post(s.url(&format!("/api/clip/c1?token={tok}&dev=aaaaaaaa1"))).header("content-type", mime).body(body).send();
    assert_eq!(put(&k, "text/plain", b"x".to_vec()).await.unwrap().status(), 403, "강의실 밖에서는 쓸 수 없다");
    let (mut tw, mut lw) = (on(&t, "tttttttt1").await, on(&l, "llllllll1").await);
    let (mut a, mut b) = (on(&k, "aaaaaaaa1").await, on(&k, "bbbbbbbb1").await);
    send(&mut tw, json!({"type": "REC_START"})).await;
    assert_eq!(put(&k, "text/plain;charset=utf-8", "비밀 메모".into()).await.unwrap().status(), 200);
    for w in [&mut a, &mut b] {
        let p = until(w, "CLIP", |_| true).await;
        assert_eq!((&p["clip"]["text"], &p["clip"]["dev"], p["keep"].as_array().unwrap().len()), (&json!("비밀 메모"), &json!("aaaaaaaa1"), 1));
    }
    // 형식과 크기 제한
    assert_eq!(put(&k, "text/plain", b"  ".to_vec()).await.unwrap().status(), 400);
    assert_eq!(put(&k, "image/png", b"<svg onload=alert(1)>".to_vec()).await.unwrap().status(), 400);
    assert_eq!(put(&k, "text/plain", vec![b'a'; 100_001]).await.unwrap().status(), 413);
    let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
    png.resize(3000, 7);
    put(&k, "image/png", png.clone()).await.unwrap();
    let p = until(&mut b, "CLIP", |p| p["clip"]["mime"] == "image/png").await;
    let url = format!("/api/clip/c1/{}?token=", p["clip"]["id"]);
    let r = s.get(&format!("{url}{k}")).await;
    assert_eq!((r.headers()["content-type"].to_str().unwrap(), r.headers()["cache-control"].to_str().unwrap()), ("image/png", "no-store"));
    assert_eq!(r.bytes().await.unwrap(), png);
    // 다른 수강생과 강의자는 볼 수 없다
    assert_eq!(s.get(&format!("{url}{l}")).await.status(), 404);
    assert_eq!(s.get(&format!("{url}{t}")).await.status(), 404);
    // 마지막 5개만 남고, 두 대 모두 나가면 지워진다
    for i in 0..5 {
        put(&k, "text/plain", format!("n{i}").into()).await.unwrap();
    }
    assert_eq!(until(&mut b, "CLIP", |p| p["clip"]["text"] == "n4").await["keep"].as_array().unwrap().len(), 5);
    assert_eq!(s.get(&format!("{url}{k}")).await.status(), 404);
    let mut b2 = on(&k, "bbbbbbbb1").await;
    assert_eq!(until(&mut b2, "CLIPS", |_| true).await["clips"].as_array().unwrap().len(), 5);
    for w in [&mut a, &mut b, &mut b2] {
        w.close(None).await.unwrap();
    }
    until(&mut tw, "MEMBERS", |p| p["members"].as_array().unwrap().len() == 2).await;
    let mut a = on(&k, "aaaaaaaa1").await;
    send(&mut a, json!({"type": "CHAT", "payload": {"text": "끝"}})).await;
    loop {
        let m = recv(&mut a).await;
        assert_ne!(m["type"], "CLIPS", "지워졌어야 한다");
        if m["type"] == "CHAT" {
            break;
        }
    }
    // 다른 사람에게도, 녹화와 대화 기록에도 남지 않는다
    loop {
        let m = recv(&mut lw).await;
        assert!(!m["type"].as_str().unwrap().starts_with("CLIP"));
        if m["type"] == "CHAT" {
            break;
        }
    }
    let mut saved = String::new();
    for f in std::fs::read_dir(s._dirs.0.path().join("c1")).unwrap() {
        saved += &std::fs::read_to_string(f.unwrap().path()).unwrap();
    }
    assert!(!saved.contains("비밀 메모") && !s.accounts.records().all_chat("c1").iter().any(|c| c.to_string().contains("비밀 메모")));
}

/// HTTPS 화면의 영상 요청은 영상 서버로 그대로 전달하고, 끝낼 주소는 이 서버를 거치게 바꾼다
#[tokio::test]
async fn media_requests_are_relayed() {
    use axum::{Router, http::{HeaderMap, Method, Uri}, routing::any};
    let up = Router::new().fallback(any(|m: Method, u: Uri, h: HeaderMap, body: String| async move {
        let ct = h.get("content-type").and_then(|v| v.to_str().ok()).unwrap_or("").to_string();
        (axum::http::StatusCode::CREATED, [("location", "/r1/whip/abc".to_string()), ("content-type", "application/sdp".to_string())], format!("{m} {u} {ct} {body}"))
    }));
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = format!("http://{}", l.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(l, up).await.unwrap() });
    let s = start_cfg(|c| (c.media_url, c.playback_url) = (addr.clone(), addr.clone())).await;
    let base = format!("http://{}", s.addr);
    let r = s.http.post(format!("{base}/media/r1/whip?token=t.k")).header("content-type", "application/sdp").body("offer").send().await.unwrap();
    assert_eq!(r.status(), 201);
    assert_eq!(r.headers()["location"], "/media/r1/whip/abc");
    assert_eq!(r.text().await.unwrap(), "POST /r1/whip?token=t.k application/sdp offer");
    let r = s.http.get(format!("{base}/playback/list?path=r1&token=t")).send().await.unwrap();
    assert!(r.text().await.unwrap().starts_with("GET /list?path=r1&token=t"));
    let r = s.http.delete(format!("{base}/media/r1/whip/abc")).send().await.unwrap();
    assert!(r.text().await.unwrap().starts_with("DELETE /r1/whip/abc"));
    for bad in ["/media/a/%2e%2e%2f%2e%2e/x", "/media/a%3Fb"] {
        assert_eq!(s.http.get(format!("{base}{bad}")).send().await.unwrap().status(), 404, "{bad}");
    }
    assert_eq!(s.get("/ca.crt").await.status(), 404); // HTTPS를 켜지 않으면 인증서도 없다
}
