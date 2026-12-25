//! 수강생 듀얼 화면: 같은 아이디로 들어온 두 컴퓨터의 역할 나누기와 클립보드 공유.
//! 클립보드 내용은 메모리에만 두고, 그 사람의 컴퓨터가 모두 나가면 지운다.

use crate::{auth::is_staff, rooms::Room};
use axum::body::Bytes;
use serde_json::{Value, json};
use std::collections::VecDeque;

pub const TEXT_MAX: usize = 100_000;
pub const IMAGE_MAX: usize = 10 * 1024 * 1024;
const KEEP: usize = 5;
const KEEP_BYTES: usize = 2 * IMAGE_MAX;
/// 서버 전체에서 클립보드에 쓰는 메모리 상한
pub const TOTAL_BYTES: usize = 300 * 1024 * 1024;

pub struct Clip {
    pub id: u64,
    pub dev: String,
    pub at: i64,
    /// 글이면 text/plain
    pub mime: &'static str,
    pub data: Bytes,
}

impl Clip {
    fn view(&self) -> Value {
        let mut v = json!({"id": self.id, "dev": self.dev, "at": self.at, "mime": self.mime, "size": self.data.len()});
        if self.mime == "text/plain" {
            v["text"] = json!(String::from_utf8_lossy(&self.data));
        }
        v
    }
}

/// 한 수강생의 두 컴퓨터. 역할은 새로고침해도 바뀌지 않게 컴퓨터 번호로 기억한다.
#[derive(Default)]
pub struct Dual {
    video: String,
    chat: String,
    off: bool,
    pub clips: VecDeque<Clip>,
}

/// 붙여 넣은 이미지의 실제 형식. 브라우저가 보낸 이름은 믿지 않는다.
pub fn image_type(b: &[u8]) -> Option<&'static str> {
    match b {
        [0x89, b'P', b'N', b'G', ..] => Some("image/png"),
        [0xFF, 0xD8, 0xFF, ..] => Some("image/jpeg"),
        [b'G', b'I', b'F', b'8', ..] => Some("image/gif"),
        [b'R', b'I', b'F', b'F', _, _, _, _, b'W', b'E', b'B', b'P', ..] => Some("image/webp"),
        _ => None,
    }
}

/// 화면 조작 메시지에서 정해진 값만 남긴다
fn clean_remote(p: &Value) -> Option<Value> {
    let kind = p["kind"].as_str().filter(|k| ["ask", "allow", "deny", "move", "click", "scroll", "text", "stop"].contains(k))?;
    let num = |key: &str, max: f64| p[key].as_f64().filter(|v| v.is_finite()).unwrap_or(0.0).clamp(-max, max);
    let mut v = json!({"kind": kind});
    match kind {
        "allow" => v["aspect"] = json!(num("aspect", 10.0).max(0.1)),
        "move" | "click" | "scroll" => {
            v["x"] = json!(num("x", 1.0).max(0.0));
            v["y"] = json!(num("y", 1.0).max(0.0));
            if kind == "scroll" {
                v["dx"] = json!(num("dx", 2000.0));
                v["dy"] = json!(num("dy", 2000.0));
            }
        }
        "text" => {
            v["text"] = json!(p["text"].as_str().unwrap_or("").chars().take(500).collect::<String>());
            v["enter"] = json!(p["enter"] == true);
        }
        _ => {}
    }
    Some(v)
}

/// 브라우저가 만든 컴퓨터 번호. 형식이 다르면 없는 것으로 본다.
pub fn clean_dev(dev: &str) -> String {
    let ok = (8..=64).contains(&dev.len()) && dev.bytes().all(|b| b.is_ascii_alphanumeric());
    if ok { dev.to_string() } else { String::new() }
}

impl Room {
    /// 이 계정으로 들어온 컴퓨터들(들어온 순서, 같은 컴퓨터의 여러 탭은 하나)
    pub fn devices(&self, account: &str) -> Vec<String> {
        let mut devs: Vec<String> = vec![];
        for m in self.members.iter().filter(|m| m.account == account && !m.dev.is_empty()) {
            if !devs.contains(&m.dev) {
                devs.push(m.dev.clone());
            }
        }
        devs
    }

    fn send_account(&self, account: &str, msg: &Value) {
        for m in self.members.iter().filter(|m| m.account == account && !m.dev.is_empty()) {
            m.send(msg);
        }
    }

    /// 컴퓨터가 들어오거나 나갔을 때 역할을 다시 정하고 알린다. 강의자는 나누지 않는다.
    pub fn sync_dual(&mut self, account: &str) {
        let devs = self.devices(account);
        if devs.is_empty() {
            self.duals.remove(account);
            return;
        }
        if self.members.iter().any(|m| m.account == account && is_staff(&m.role)) {
            return;
        }
        let d = self.duals.entry(account.to_string()).or_default();
        if devs.len() >= 2 {
            // 남아 있는 쪽의 역할은 그대로 두고, 빈 자리만 먼저 온 컴퓨터로 채운다
            if !devs.contains(&d.video) {
                d.video = devs.iter().find(|x| **x != d.chat).cloned().unwrap_or_default();
            }
            if !devs.contains(&d.chat) || d.chat == d.video {
                d.chat = devs.iter().find(|x| **x != d.video).cloned().unwrap_or_default();
            }
        }
        self.send_dual(account);
    }

    fn send_dual(&self, account: &str) {
        let Some(d) = self.duals.get(account) else { return };
        let screens = self.devices(account).len();
        for m in self.members.iter().filter(|m| m.account == account && !m.dev.is_empty()) {
            let role = match () {
                _ if screens < 2 || d.off => "",
                _ if m.dev == d.video => "video",
                _ if m.dev == d.chat => "chat",
                _ => "",
            };
            m.send(&json!({"type": "DUAL", "payload": {"screens": screens, "role": role, "off": d.off}}));
        }
    }

    /// 내 다른 컴퓨터의 강의 화면 조작. 보낸 컴퓨터를 뺀 내 컴퓨터(`to`가 있으면 그 한 대)에만 전한다
    pub fn dual_remote(&self, account: &str, from: &str, p: &Value) {
        let Some(mut msg) = clean_remote(p) else { return };
        if from.is_empty() {
            return;
        }
        let to = clean_dev(p["to"].as_str().unwrap_or(""));
        msg["from"] = json!(from);
        let msg = json!({"type": "DUAL_REMOTE", "payload": msg});
        for m in self.members.iter().filter(|m| m.account == account && !m.dev.is_empty() && m.dev != from && (to.is_empty() || m.dev == to)) {
            m.send(&msg);
        }
    }

    pub fn dual_swap(&mut self, account: &str) {
        if let Some(d) = self.duals.get_mut(account) {
            std::mem::swap(&mut d.video, &mut d.chat);
        }
        self.send_dual(account);
    }

    pub fn dual_off(&mut self, account: &str, off: bool) {
        if let Some(d) = self.duals.get_mut(account) {
            d.off = off;
        }
        self.send_dual(account);
    }

    /// 지금 남아 있는 클립보드 목록
    pub fn clips(&self, account: &str) -> Value {
        let list: Vec<Value> = self.duals.get(account).map(|d| d.clips.iter().map(Clip::view).collect()).unwrap_or_default();
        json!({"type": "CLIPS", "payload": {"clips": list}})
    }

    pub fn clip_bytes(&self) -> usize {
        self.duals.values().flat_map(|d| &d.clips).map(|c| c.data.len()).sum()
    }

    /// 최근 것만 남기고 새 내용을 넣은 뒤 그 사람의 컴퓨터에만 알린다
    pub fn add_clip(&mut self, account: &str, clip: Clip) -> bool {
        let Some(d) = self.duals.get_mut(account) else { return false };
        let view = clip.view();
        d.clips.push_back(clip);
        while d.clips.len() > KEEP || d.clips.iter().map(|c| c.data.len()).sum::<usize>() > KEEP_BYTES {
            d.clips.pop_front();
        }
        let keep: Vec<u64> = d.clips.iter().map(|c| c.id).collect();
        self.send_account(account, &json!({"type": "CLIP", "payload": {"clip": view, "keep": keep}}));
        true
    }

    pub fn clear_clips(&mut self, account: &str) {
        if let Some(d) = self.duals.get_mut(account) {
            d.clips.clear();
        }
        self.send_account(account, &self.clips(account));
    }
}
