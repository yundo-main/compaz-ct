use lecture_server::{
    accounts::random_bytes,
    build_app,
    config::{Config, data_dir},
    tls,
};
use std::net::SocketAddr;

#[tokio::main]
async fn main() {
    let host = std::env::var("HOST").unwrap_or_else(|_| "127.0.0.1".into());
    let port = std::env::var("PORT").unwrap_or_else(|_| "8765".into());
    let addr = format!("{host}:{port}");
    let mut cfg = Config::from_env();
    if let Err(e) = cfg.open_db() {
        panic!("계정 DB를 열 수 없습니다: {e}");
    }
    let listener = tokio::net::TcpListener::bind(&addr)
        .await
        .unwrap_or_else(|e| panic!("{addr} 에 바인딩할 수 없습니다: {e}"));
    println!("강의도구 서버: http://{addr}");
    if !cfg.accounts.has_staff() {
        println!("강의자 계정이 없습니다. 이 컴퓨터에서 http://localhost:{port} 로 접속해 만드세요.");
    }
    if cfg.restream_url.is_none() {
        embed_restream(&mut cfg).await;
    }
    let https = prepare_https(&host, &mut cfg);
    // 접속한 주소를 알아야 "서버 PC에서만" 되는 기능을 가릴 수 있다
    let app = build_app(cfg);
    if let Some((listener, tls)) = https {
        let app = app.clone().into_make_service_with_connect_info::<SocketAddr>();
        match axum_server::from_tcp_rustls(listener, axum_server::tls_rustls::RustlsConfig::from_config(tls)) {
            Ok(server) => drop(tokio::spawn(server.serve(app))),
            Err(e) => eprintln!("HTTPS를 켜지 못했습니다: {e}"),
        }
    }
    tokio::select! {
        r = axum::serve(listener, app.into_make_service_with_connect_info::<SocketAddr>()) => r.expect("서버 오류"),
        _ = stop_signal() => println!("서버를 끕니다."), // 여기서 돌아가야 송출 중인 ffmpeg도 함께 끝난다
    }
}

/// HTTPS 포트(HTTPS_PORT, 기본 8443. 0이면 끈다). 준비하지 못해도 http 서버는 그대로 켠다.
fn prepare_https(host: &str, cfg: &mut Config) -> Option<(std::net::TcpListener, std::sync::Arc<rustls::ServerConfig>)> {
    let port: u16 = match std::env::var("HTTPS_PORT").as_deref().unwrap_or("8443").parse() {
        Ok(0) => return None,
        Ok(p) => p,
        Err(_) => {
            eprintln!("HTTPS_PORT는 숫자여야 합니다.");
            return None;
        }
    };
    let ready = tls::load(&data_dir().join("tls")).and_then(|t| {
        let config = tls::server_config(&t)?;
        let l = std::net::TcpListener::bind(format!("{host}:{port}")).and_then(|l| l.set_nonblocking(true).map(|_| l));
        Ok((l.map_err(|e| format!("{host}:{port}: {e}"))?, config, t))
    });
    match ready {
        Ok((listener, config, t)) => {
            println!("HTTPS: https://localhost:{port}");
            for name in t.names.iter().filter(|n| !["localhost", "127.0.0.1", "::1"].contains(&n.as_str())) {
                println!("HTTPS: https://{name}:{port}");
            }
            if t.ca_pem.is_some() {
                println!("처음 접속하는 기기에는 http://<서버 IP>:<http 포트>/ca.crt 인증서를 설치하세요(docs/manual.md).");
            }
            cfg.ca_pem = t.ca_pem;
            Some((listener, config))
        }
        Err(e) => {
            eprintln!("HTTPS를 켜지 못했습니다(http는 그대로 씁니다): {e}");
            None
        }
    }
}

/// YouTube 송출 서버를 이 프로그램 안에서 함께 켠다. 이 컴퓨터에서만, 켤 때마다 새로 만드는 비밀키로 접속된다.
/// 다른 컴퓨터의 송출 서버를 쓰려면 RESTREAM_URL과 RESTREAM_SECRET을 정한다.
async fn embed_restream(cfg: &mut Config) {
    let mut rs = restream_server::Config::from_env();
    rs.secret = random_bytes::<32>().iter().map(|b| format!("{b:02x}")).collect();
    let bound = async {
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let a = l.local_addr()?;
        std::io::Result::Ok((l, a))
    };
    match bound.await {
        Ok((listener, addr)) => {
            cfg.restream_url = Some(format!("http://{addr}"));
            cfg.restream_secret = rs.secret.clone();
            tokio::spawn(async move { axum::serve(listener, restream_server::build_app(rs)).await });
        }
        Err(e) => eprintln!("YouTube 송출을 준비하지 못했습니다: {e}"),
    }
}

async fn stop_signal() {
    #[cfg(unix)]
    {
        let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).expect("종료 신호");
        tokio::select! { _ = term.recv() => {}, _ = tokio::signal::ctrl_c() => {} }
    }
    #[cfg(not(unix))]
    let _ = tokio::signal::ctrl_c().await;
}
