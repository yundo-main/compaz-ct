//! HTTPS로 연 화면은 `http://…:8889`를 부를 수 없다(브라우저가 막는다). 영상 연결과 다시보기 요청을 영상 서버로 대신 전달한다.
//! 영상 자체는 지금처럼 WebRTC(암호화된 UDP/TCP 8189)로 직접 오간다. 권한은 영상 서버가 토큰으로 확인한다.

use crate::AppState;
use axum::{
    body::{Body, Bytes},
    extract::{Path, RawQuery, State},
    http::{HeaderMap, HeaderName, Method, StatusCode, header},
    response::{IntoResponse, Response},
};

pub async fn media(State(st): State<AppState>, Path(path): Path<String>, RawQuery(q): RawQuery, method: Method, headers: HeaderMap, body: Bytes) -> Response {
    forward(&st, &st.cfg.media_url, "/media", &path, q, method, headers, body).await
}

pub async fn playback(State(st): State<AppState>, Path(path): Path<String>, RawQuery(q): RawQuery, method: Method, headers: HeaderMap, body: Bytes) -> Response {
    forward(&st, &st.cfg.playback_url, "/playback", &path, q, method, headers, body).await
}

#[allow(clippy::too_many_arguments)]
async fn forward(st: &AppState, base: &str, prefix: &str, path: &str, query: Option<String>, method: Method, headers: HeaderMap, body: Bytes) -> Response {
    // `%2e%2e`는 여기서 이미 풀려 있다. 영상 서버의 다른 경로로 벗어나지 못하게 막는다
    if path.split('/').any(|p| p == ".." || p == ".") || path.contains(['?', '#', '%', '\\']) {
        return StatusCode::NOT_FOUND.into_response();
    }
    let mut url = format!("{base}/{path}");
    if let Some(q) = query {
        url = format!("{url}?{q}");
    }
    let mut req = st.http.request(method, url).body(body);
    for h in [header::CONTENT_TYPE, header::IF_MATCH] {
        if let Some(v) = headers.get(&h) {
            req = req.header(h, v);
        }
    }
    let Ok(res) = req.send().await else {
        return (StatusCode::BAD_GATEWAY, "영상 서버에 연결하지 못했습니다.").into_response();
    };
    let (status, from) = (res.status(), res.headers().clone());
    let mut out = Response::new(Body::from_stream(res.bytes_stream()));
    *out.status_mut() = status;
    for h in [header::CONTENT_TYPE, header::CONTENT_LENGTH, header::ETAG, HeaderName::from_static("accept-patch")] {
        if let Some(v) = from.get(&h) {
            out.headers_mut().insert(h, v.clone());
        }
    }
    // 연결을 끝낼 때 쓰는 주소도 이 서버를 거치게 바꾼다
    if let Some(v) = from.get(header::LOCATION).and_then(|v| v.to_str().ok()).filter(|v| v.starts_with('/') && !v.starts_with("//")) {
        if let Ok(v) = format!("{prefix}{v}").parse() {
            out.headers_mut().insert(header::LOCATION, v);
        }
    }
    out
}
