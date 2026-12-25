//! 강의도구 앱 시제품: `web/`의 화면을 앱 안에 넣고 강의 서버에 연결한다. 화면을 따로 만들지 않는다.
//! 화면이 앱 안에 있어서 서버가 `http://IP` 주소여도 카메라·화면 공유를 쓸 수 있다.

mod check;
mod share;

use std::{
    net::{TcpStream, ToSocketAddrs},
    time::Duration,
};
use tauri::{
    AppHandle, Manager, Url, WebviewUrl, WebviewWindow, WebviewWindowBuilder,
    menu::{Menu, MenuItem, Submenu},
    webview::{DownloadEvent, NewWindowResponse, PermissionKind, PermissionResponse},
};

/// 입력한 주소를 정리한다. `192.168.0.5`만 적어도 되고, 포트가 없으면 8765를 쓴다(https는 443).
fn server_url(input: &str) -> Result<Url, String> {
    let bad = || "서버 주소를 확인해 주세요. 예: http://192.168.0.5:8765".to_string();
    let t = input.trim();
    let full = if t.contains("://") { t.to_string() } else { format!("http://{t}") };
    let mut url = Url::parse(&full).map_err(|_| bad())?;
    if !matches!(url.scheme(), "http" | "https") || url.host_str().is_none_or(str::is_empty) || !url.username().is_empty() {
        return Err(bad());
    }
    // `http://주소:80`처럼 기본 포트를 직접 적으면 Url이 지워 버리므로 원래 글에서 확인한다
    let host = full.split("://").nth(1).unwrap_or("").split('/').next().unwrap_or("");
    let has_port = host.rsplit(':').next().is_some_and(|p| host.contains(':') && !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()));
    if url.scheme() == "http" && !has_port {
        url.set_port(Some(8765)).map_err(|_| bad())?;
    }
    url.set_path("/");
    url.set_query(None);
    url.set_fragment(None);
    Ok(url)
}

/// 빈 창이 뜨지 않게, 창을 열기 전에 서버가 응답하는지 본다
fn reachable(url: &Url) -> bool {
    let addr = (url.host_str().unwrap_or("").trim_matches(['[', ']']).to_string(), url.port_or_known_default().unwrap_or(80));
    addr.to_socket_addrs().is_ok_and(|mut a| a.any(|a| TcpStream::connect_timeout(&a, Duration::from_secs(3)).is_ok()))
}

/// 첫 화면에서 부른다. `check`면 이 컴퓨터에서 되는 기능을 점검하는 막대를 함께 띄운다.
#[tauri::command]
async fn open_server(app: AppHandle, address: String, check: bool) -> Result<String, String> {
    let url = server_url(&address)?;
    let u = url.clone();
    if !tauri::async_runtime::spawn_blocking(move || reachable(&u)).await.unwrap_or(false) {
        return Err("서버에 연결하지 못했습니다. 서버가 켜져 있는지, 같은 네트워크인지 확인해 주세요.".into());
    }
    lecture_window(&app, url.clone(), check.then_some(false)).map_err(|e| e.to_string())?;
    if let Some(w) = app.get_webview_window("connect") {
        let _ = w.close();
    }
    Ok(url.to_string())
}

/// 강의 화면 창. 앱 기능(IPC)은 쓸 수 없다(capabilities).
/// `check`: None이면 평소 화면, Some(auto)면 점검 막대를 띄운다(auto면 사람이 누르지 않아도 차례로 점검한다).
fn lecture_window(app: &AppHandle, url: Url, check: Option<bool>) -> tauri::Result<WebviewWindow> {
    if let Some(w) = app.get_webview_window("lecture") {
        w.destroy()?;
    }
    let mut b = page(app, "lecture", "index.html", &url)
        .title("강의도구")
        .inner_size(1320.0, 860.0)
        .min_inner_size(420.0, 480.0);
    if let Some(auto) = check {
        b = check::attach(b, auto);
    }
    b.build()
}

type Builder<'a> = WebviewWindowBuilder<'a, tauri::Wry, AppHandle>;

/// 앱 안에 넣은 화면의 주소인지 (Mac·리눅스는 tauri://localhost, Windows는 http://tauri.localhost)
fn is_app(u: &Url) -> bool {
    matches!((u.scheme(), u.host_str()), ("tauri", Some("localhost")) | ("http" | "https", Some("tauri.localhost")))
}

/// 강의 화면이 옮겨 갈 수 있는 곳: 앱 안의 화면과, 서버의 파일 내려받기뿐이다
fn may_go(u: &Url, server: &Url) -> bool {
    is_app(u) || matches!(u.scheme(), "about" | "blob") || (u.origin() == server.origin() && u.path().starts_with("/api/files/"))
}

/// 앱 안의 화면(`path`)을 서버 주소와 함께 연다. 권한 요청·내려받기·새 창도 여기서 정한다
fn page<'a>(app: &'a AppHandle, label: &str, path: &str, server: &Url) -> Builder<'a> {
    let (home, home2, app2) = (server.clone(), server.clone(), app.clone());
    WebviewWindowBuilder::new(app, label, WebviewUrl::App(path.into()))
        .initialization_script(format!("window.LECTURE_SERVER = {};", serde_json::json!(server.origin().ascii_serialization())))
        .on_navigation(move |u| may_go(u, &home))
        .on_permission_request(|_, kind| match kind {
            PermissionKind::Camera | PermissionKind::Microphone | PermissionKind::ClipboardRead => PermissionResponse::Allow, // 운영체제가 처음 한 번 따로 묻는다
            PermissionKind::DisplayCapture => PermissionResponse::Default, // 어느 화면을 보낼지는 늘 사람이 고른다
            _ => PermissionResponse::Deny,
        })
        .on_download(|w, e| {
            if let DownloadEvent::Requested { destination, .. } = e {
                let Ok(dir) = w.app_handle().path().download_dir() else { return false };
                let name = destination.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| "download".into());
                *destination = free_name(&dir, &name);
            }
            true
        })
        .on_new_window(move |u, _| {
            if is_app(&u) {
                // 다시보기는 앱의 새 창으로 연다
                let label = (1..).map(|n| format!("sub-{n}")).find(|l| app2.get_webview_window(l).is_none()).unwrap_or_default();
                let path = format!("{}#{}", u.path().trim_start_matches('/'), u.fragment().unwrap_or(""));
                let (app, server) = (app2.clone(), home2.clone());
                let _ = app2.run_on_main_thread(move || {
                    let _ = page(&app, &label, &path, &server).title("강의도구").inner_size(1100.0, 760.0).build();
                });
            } else if u.scheme() == "https" {
                open_browser(u.as_str());
            }
            NewWindowResponse::Deny
        })
}

/// 같은 이름이 있으면 덮어쓰지 않고 번호를 붙인다
fn free_name(dir: &std::path::Path, name: &str) -> std::path::PathBuf {
    let p = std::path::Path::new(name);
    let stem = p.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    let ext = p.extension().map(|e| format!(".{}", e.to_string_lossy())).unwrap_or_default();
    std::iter::once(dir.join(name)).chain((2..).map(|n| dir.join(format!("{stem} ({n}){ext}")))).find(|p| !p.exists()).unwrap_or_else(|| dir.join(name))
}

/// 강의 서버가 아닌 링크는 평소 쓰는 브라우저로 연다
fn open_browser(url: &str) {
    let (cmd, args): (&str, &[&str]) = if cfg!(target_os = "macos") {
        ("open", &[])
    } else if cfg!(windows) {
        ("rundll32", &["url.dll,FileProtocolHandler"])
    } else {
        ("xdg-open", &[])
    };
    let _ = std::process::Command::new(cmd).args(args).arg(url).spawn();
}

/// 마우스·키보드 공유 창. 강의 화면과 따로 떠 있다
fn share_window(app: &AppHandle) -> tauri::Result<()> {
    match app.get_webview_window("share") {
        Some(w) => w.set_focus(),
        None => WebviewWindowBuilder::new(app, "share", WebviewUrl::App("share.html".into())).title("마우스 공유").inner_size(420.0, 600.0).build().map(|_| ()),
    }
}

#[tauri::command]
async fn open_share(app: AppHandle) -> Result<(), String> {
    share_window(&app).map_err(|e| e.to_string())
}

/// 강의 화면을 연 뒤에도 공유 창을 열 수 있게 메뉴에 넣는다
fn add_menu(app: &AppHandle) -> tauri::Result<()> {
    let menu = Menu::default(app)?;
    let item = MenuItem::with_id(app, "share", "마우스 공유 열기", true, None::<&str>)?;
    menu.append(&Submenu::with_items(app, "공유", true, &[&item])?)?;
    app.set_menu(menu)?;
    Ok(())
}

fn connect_window(app: &AppHandle) -> tauri::Result<WebviewWindow> {
    WebviewWindowBuilder::new(app, "connect", WebviewUrl::App("connect.html".into())).title("강의도구").inner_size(460.0, 520.0).resizable(false).build()
}

pub fn run() {
    // `--check 주소`: 창을 띄워 차례로 점검하고 결과를 한 줄씩 내보낸 뒤 끝난다
    let args: Vec<String> = std::env::args().collect();
    let auto = args.iter().position(|a| a == "--check").and_then(|i| args.get(i + 1)).cloned();
    tauri::Builder::default()
        .manage(share::Share::default())
        .on_menu_event(|app, e| {
            if e.id() == "share" {
                let app = app.clone();
                let _ = app.clone().run_on_main_thread(move || drop(share_window(&app)));
            }
        })
        .setup(move |app| {
            add_menu(app.handle())?;
            match auto {
                Some(a) => lecture_window(app.handle(), server_url(&a)?, Some(true))?,
                None => connect_window(app.handle())?,
            };
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![open_server, open_share, share::share_status, share::share_listen, share::share_connect, share::share_allow, share::share_stop])
        .run(tauri::generate_context!())
        .expect("강의도구 앱을 실행하지 못했습니다");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cleans_server_address() {
        let ok = |a: &str| server_url(a).unwrap().to_string();
        assert_eq!(ok(" 192.168.0.5 "), "http://192.168.0.5:8765/");
        assert_eq!(ok("localhost:9000/replay?x=1#t"), "http://localhost:9000/");
        assert_eq!(ok("https://lecture.example"), "https://lecture.example/");
        assert_eq!(ok("http://lecture.example:80"), "http://lecture.example/");
        assert_eq!(ok("http://[::1]"), "http://[::1]:8765/");
        for bad in ["", "ftp://a", "javascript:alert(1)", "file:///etc/hosts", "http://", "http://a@b"] {
            assert!(server_url(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn stays_in_the_app() {
        let server = server_url("192.168.0.5").unwrap();
        let go = |u: &str| may_go(&Url::parse(u).unwrap(), &server);
        for ok in ["tauri://localhost/", "http://tauri.localhost/replay#a", "http://192.168.0.5:8765/api/files/a/b/c.pdf?token=x"] {
            assert!(go(ok), "{ok}");
        }
        for no in ["http://192.168.0.5:8765/", "http://192.168.0.5:9000/api/files/a", "https://example.com/", "file:///etc/hosts", "tauri://evil/", "http://192.168.0.5:8765/api/files/../../"] {
            assert!(!go(no), "{no}");
        }
    }

    #[test]
    fn never_overwrites_downloads() {
        let dir = std::env::temp_dir().join(format!("lecture-app-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        assert_eq!(free_name(&dir, "a.csv"), dir.join("a.csv"));
        std::fs::write(dir.join("a.csv"), b"x").unwrap();
        assert_eq!(free_name(&dir, "a.csv"), dir.join("a (2).csv"));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
