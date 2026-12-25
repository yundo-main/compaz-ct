//! 마우스·키보드 공유. 한 컴퓨터(받는 쪽)가 6자리 코드를 보여 주고, 다른 컴퓨터(조작하는 쪽)가
//! 주소와 코드를 입력한다. 받는 사람이 "허용"을 눌러야 시작한다. 두 컴퓨터끼리 직접 연결하며 강의 서버는 거치지 않는다.

mod edge;
#[cfg(target_os = "macos")]
#[path = "mac.rs"]
mod platform;
#[cfg(windows)]
#[path = "win.rs"]
mod platform;
mod net;

use serde::Serialize;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};
use tauri::State;

#[derive(Serialize, Clone, Default)]
#[serde(rename_all = "camelCase")]
pub struct Status {
    /// idle · listening · asking · receiving · connecting · waiting · controlling
    state: &'static str,
    code: String,
    addresses: Vec<String>,
    peer: String,
    /// 지금 마우스가 상대 컴퓨터에 가 있는지
    away: bool,
    message: String,
}

struct Session {
    status: Mutex<Status>,
    stop: AtomicBool,
    answer: Mutex<Option<bool>>,
    away: Arc<AtomicBool>,
    active: Arc<Mutex<bool>>,
}

impl Session {
    fn new(state: &'static str) -> Arc<Session> {
        Arc::new(Session { status: Mutex::new(Status { state, ..Default::default() }), stop: AtomicBool::new(false), answer: Mutex::new(None), away: Default::default(), active: Default::default() })
    }
    fn set(&self, state: &'static str) {
        self.status.lock().unwrap().state = state;
    }
    fn finish(&self, message: &str) {
        let mut s = self.status.lock().unwrap();
        if !self.stop.swap(true, Ordering::SeqCst) {
            s.message = message.to_string();
        }
        s.state = "idle";
        s.code.clear();
    }
    fn stopped(&self) -> bool {
        self.stop.load(Ordering::SeqCst)
    }
}

/// 한 번에 한 연결만 한다
#[derive(Default)]
pub struct Share(Mutex<Option<Arc<Session>>>);

impl Share {
    fn start(&self, state: &'static str) -> Arc<Session> {
        let session = Session::new(state);
        if let Some(old) = self.0.lock().unwrap().replace(session.clone()) {
            old.finish("");
        }
        session
    }
}

#[tauri::command]
pub fn share_status(share: State<Share>) -> Status {
    let Some(s) = share.0.lock().unwrap().clone() else { return Status { state: "idle", ..Default::default() } };
    let mut status = s.status.lock().unwrap().clone();
    status.away = s.away.load(Ordering::Relaxed) || *s.active.lock().unwrap();
    status
}

#[tauri::command]
pub fn share_stop(share: State<Share>) {
    if let Some(s) = share.0.lock().unwrap().as_ref() {
        s.finish("연결을 끊었습니다.");
    }
}

#[tauri::command]
pub fn share_allow(share: State<Share>, allow: bool) {
    if let Some(s) = share.0.lock().unwrap().as_ref() {
        *s.answer.lock().unwrap() = Some(allow);
    }
}

#[cfg(not(any(target_os = "macos", windows)))]
const UNSUPPORTED: &str = "마우스·키보드 공유는 아직 Windows와 Mac에서만 됩니다.";

#[cfg(not(any(target_os = "macos", windows)))]
#[tauri::command]
pub fn share_listen() -> Result<(), String> {
    Err(UNSUPPORTED.into())
}

#[cfg(not(any(target_os = "macos", windows)))]
#[tauri::command]
pub fn share_connect(address: String, code: String, right: bool) -> Result<(), String> {
    let _ = (address, code, right);
    Err(UNSUPPORTED.into())
}

#[cfg(any(target_os = "macos", windows))]
pub use run::*;

#[cfg(any(target_os = "macos", windows))]
mod run {
    use super::{net::Msg, *};
    use std::{
        io,
        net::{IpAddr, SocketAddr, TcpListener, TcpStream, ToSocketAddrs, UdpSocket},
        sync::mpsc,
        thread,
        time::{Duration, Instant},
    };

    const NO_PERMISSION: &str = "시스템 설정 → 개인정보 보호 및 보안 → 손쉬운 사용에서 강의도구를 켠 뒤 다시 눌러 주세요.";
    /// 이 시간 동안 아무것도 오지 않으면 끊긴 것으로 본다
    const SILENCE: Duration = Duration::from_secs(4);
    const BEAT: Duration = Duration::from_secs(1);

    /// 같은 내부망에서만 받는다
    fn internal(ip: IpAddr) -> bool {
        match ip.to_canonical() {
            IpAddr::V4(v) => v.is_private() || v.is_loopback() || v.is_link_local() || (v.octets()[0] == 100 && v.octets()[1] & 0xc0 == 64),
            IpAddr::V6(v) => v.is_loopback() || v.is_unique_local() || v.is_unicast_link_local(),
        }
    }

    fn my_address() -> Option<String> {
        let s = UdpSocket::bind("0.0.0.0:0").ok()?;
        s.connect("192.0.2.1:9").ok()?;
        Some(s.local_addr().ok()?.ip().to_string())
    }

    fn new_code() -> Result<String, String> {
        let mut b = [0u8; 4];
        getrandom::fill(&mut b).map_err(|_| "코드를 만들지 못했습니다.".to_string())?;
        Ok(format!("{:06}", u32::from_le_bytes(b) % 1_000_000))
    }

    /// 보낼 것을 모아 보낸다. 잠잠하면 살아 있다는 신호를 보낸다
    fn writer(mut tx: net::Sender, rx: mpsc::Receiver<Msg>, s: Arc<Session>) {
        thread::spawn(move || {
            while !s.stopped() {
                let msg = match rx.recv_timeout(BEAT) {
                    Ok(m) => m,
                    Err(mpsc::RecvTimeoutError::Timeout) => Msg::Ping,
                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                };
                if tx.send(&msg).is_err() {
                    s.finish("연결이 끊겼습니다.");
                }
            }
        });
    }

    #[tauri::command]
    pub fn share_listen(share: State<Share>) -> Result<(), String> {
        if !platform::permitted() {
            return Err(NO_PERMISSION.into());
        }
        let s = share.start("listening");
        let listener = bind().map_err(|_| format!("포트 {}를 열 수 없습니다. 다른 강의도구 앱이 켜져 있는지 확인해 주세요.", net::PORT))?;
        let code = new_code()?;
        {
            let mut status = s.status.lock().unwrap();
            status.code = code.clone();
            status.addresses = my_address().into_iter().collect();
        }
        thread::spawn(move || {
            let result = receive(listener, &code, &s);
            s.finish(result.err().unwrap_or("연결이 끝났습니다."));
        });
        Ok(())
    }

    /// 직전에 끝낸 연결이 포트를 놓을 때까지 잠깐 기다린다
    fn bind() -> io::Result<TcpListener> {
        let until = Instant::now() + Duration::from_secs(1);
        loop {
            match TcpListener::bind(("0.0.0.0", net::PORT)) {
                Err(_) if Instant::now() < until => thread::sleep(Duration::from_millis(50)),
                other => return other,
            }
        }
    }

    fn receive(listener: TcpListener, code: &str, s: &Arc<Session>) -> Result<(), &'static str> {
        listener.set_nonblocking(true).map_err(|_| "연결을 받을 수 없습니다.")?;
        let (mut tx, mut rx, peer) = loop {
            if s.stopped() {
                return Ok(());
            }
            let Ok((stream, peer)) = listener.accept() else {
                thread::sleep(Duration::from_millis(100));
                continue;
            };
            if !internal(peer.ip()) || stream.set_nonblocking(false).is_err() || stream.set_read_timeout(Some(SILENCE)).is_err() {
                continue;
            }
            match net::handshake(stream, code, true) {
                Ok((tx, rx)) => break (tx, rx, peer),
                Err(net::HandshakeError::WrongCode) => return Err("틀린 코드로 연결을 시도해서 멈췄습니다. 새 코드로 다시 시작하세요."),
                Err(_) => continue,
            }
        };
        drop(listener);
        {
            let mut status = s.status.lock().unwrap();
            status.state = "asking";
            status.peer = peer.ip().to_string();
            status.code.clear();
        }
        // 허용을 기다리는 동안에도 상대가 살아 있는지 본다
        let asked = Instant::now();
        loop {
            match *s.answer.lock().unwrap() {
                Some(true) => break,
                Some(false) => return Err("연결을 거절했습니다."),
                None => {}
            }
            if s.stopped() || asked.elapsed() > Duration::from_secs(60) {
                return Err("허용하지 않아 연결을 끝냈습니다.");
            }
            tx.send(&Msg::Ping).map_err(|_| "상대가 연결을 끊었습니다.")?;
            thread::sleep(Duration::from_millis(500));
        }
        let mut injector = platform::Injector::new(s.active.clone()).map_err(|_| "입력을 넣을 수 없습니다.")?;
        let (out, queue) = mpsc::channel();
        out.send(Msg::Allowed).map_err(|_| "연결이 끊겼습니다.")?;
        writer(tx, queue, s.clone());
        s.set("receiving");
        while !s.stopped() {
            let msg = rx.recv().map_err(|_| "연결이 끊겼습니다.")?;
            if s.stopped() {
                break;
            }
            if let Some(ratio) = injector.apply(msg) {
                out.send(Msg::Back { ratio }).map_err(|_| "연결이 끊겼습니다.")?;
            }
        }
        Ok(())
    }

    #[tauri::command]
    pub fn share_connect(share: State<Share>, address: String, code: String, right: bool) -> Result<(), String> {
        if !platform::permitted() {
            return Err(NO_PERMISSION.into());
        }
        let (address, code) = (address.trim().to_string(), code.trim().to_string());
        if code.len() != 6 || !code.bytes().all(|b| b.is_ascii_digit()) {
            return Err("상대 화면의 6자리 코드를 입력해 주세요.".into());
        }
        let addr: SocketAddr = (address.as_str(), net::PORT)
            .to_socket_addrs()
            .ok()
            .and_then(|mut a| a.find(|a| internal(a.ip())))
            .ok_or("상대 컴퓨터의 내부망 주소를 입력해 주세요. 예: 192.168.0.7")?;
        let s = share.start("connecting");
        s.status.lock().unwrap().peer = address;
        thread::spawn(move || {
            let result = control(addr, &code, right, &s);
            s.finish(&result.err().unwrap_or_else(|| "연결이 끝났습니다.".into()));
        });
        Ok(())
    }

    fn control(addr: SocketAddr, code: &str, right: bool, s: &Arc<Session>) -> Result<(), String> {
        let stream = TcpStream::connect_timeout(&addr, Duration::from_secs(4)).map_err(|_| "연결하지 못했습니다. 상대 컴퓨터에서 '받기'를 눌렀는지 확인해 주세요.")?;
        stream.set_read_timeout(Some(SILENCE)).map_err(|e| e.to_string())?;
        let (tx, mut rx) = net::handshake(stream, code, false).map_err(|e| match e {
            net::HandshakeError::WrongCode => "코드가 틀렸습니다. 상대 화면에서 새 코드를 만들어 주세요.".to_string(),
            net::HandshakeError::Io(_) => "연결하지 못했습니다. 두 컴퓨터가 같은 운영체제인지 확인해 주세요.".to_string(),
        })?;
        s.set("waiting");
        loop {
            match rx.recv() {
                Ok(Msg::Allowed) => break,
                Ok(_) if !s.stopped() => {}
                Ok(_) => return Ok(()),
                Err(_) => return Err("상대가 허용하지 않았습니다.".into()),
            }
        }
        let (out, queue) = mpsc::channel();
        writer(tx, queue, s.clone());
        let (back_tx, back_rx) = mpsc::channel();
        let reader = s.clone();
        thread::spawn(move || {
            while !reader.stopped() {
                match rx.recv() {
                    Ok(Msg::Back { ratio }) => drop(back_tx.send(ratio)),
                    Ok(_) => {}
                    Err(_) => reader.finish("연결이 끊겼습니다."),
                }
            }
        });
        s.set("controlling");
        // 감시는 이 스레드에서 돌고, 끝날 때 마우스를 반드시 되돌린다
        let stop = Arc::new(AtomicBool::new(false));
        let (watch, flag) = (s.clone(), stop.clone());
        thread::spawn(move || {
            while !watch.stopped() {
                thread::sleep(Duration::from_millis(50));
            }
            flag.store(true, Ordering::Relaxed);
        });
        platform::capture(right, out, back_rx, stop, s.away.clone())
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn only_internal_network_and_six_digit_codes() {
            for ok in ["192.168.0.7", "10.0.0.2", "127.0.0.1", "172.16.24.25", "100.100.1.1", "fe80::1", "::ffff:192.168.0.7"] {
                assert!(internal(ok.parse().unwrap()), "{ok}");
            }
            for no in ["8.8.8.8", "203.0.113.5", "2001:4860::1", "100.128.0.1"] {
                assert!(!internal(no.parse().unwrap()), "{no}");
            }
            for _ in 0..50 {
                let c = new_code().unwrap();
                assert!(c.len() == 6 && c.bytes().all(|b| b.is_ascii_digit()), "{c}");
            }
        }
    }
}
