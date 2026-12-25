//! Windows에서 입력을 가로채고(조작하는 쪽) 넣는다(받는 쪽). 따로 켤 권한은 없지만,
//! 관리자 권한으로 실행한 프로그램과 잠금·UAC 화면은 Windows가 막는다.

use super::{
    edge::{self, Rect},
    net::Msg,
};
use std::{
    cell::RefCell,
    collections::HashSet,
    ptr::{null, null_mut},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    time::Instant,
};
use windows_sys::Win32::{
    Foundation::{LPARAM, LRESULT, POINT, RECT, WPARAM},
    Graphics::Gdi::{EnumDisplayMonitors, HDC, HMONITOR},
    System::LibraryLoader::GetModuleHandleW,
    UI::{Input::KeyboardAndMouse::*, WindowsAndMessaging::*},
};

pub fn permitted() -> bool {
    true
}

unsafe extern "system" fn add_screen(_: HMONITOR, _: HDC, r: *mut RECT, list: LPARAM) -> i32 {
    let (r, list) = unsafe { (&*r, &mut *(list as *mut Vec<Rect>)) };
    list.push(Rect { x: r.left.into(), y: r.top.into(), w: (r.right - r.left).into(), h: (r.bottom - r.top).into() });
    1
}

fn screens() -> Vec<Rect> {
    let mut list: Vec<Rect> = Vec::new();
    unsafe { EnumDisplayMonitors(null_mut(), null(), Some(add_screen), &mut list as *mut _ as LPARAM) };
    list
}

fn cursor() -> (i32, i32) {
    let mut p = POINT { x: 0, y: 0 };
    unsafe { GetCursorPos(&mut p) };
    (p.x, p.y)
}

/// Ctrl + Alt + Win + Backspace : 어느 상태에서든 마우스를 이 컴퓨터로 되찾는다
fn is_escape(vk: u16, down: &HashSet<u16>) -> bool {
    let any = |a: u16, b: u16| down.contains(&a) || down.contains(&b);
    vk == VK_BACK && any(VK_LCONTROL, VK_RCONTROL) && any(VK_LMENU, VK_RMENU) && any(VK_LWIN, VK_RWIN)
}

/// 조작하는 동안 훅이 쓰는 값. 훅은 설치한 스레드에서 불리므로 스레드에 둔다
struct Capture {
    out: mpsc::Sender<Msg>,
    away: Arc<AtomicBool>,
    right: bool,
    screens: Vec<Rect>,
    /// 상대를 조작하는 동안 이 컴퓨터의 커서를 붙잡아 두는 자리
    anchor: (i32, i32),
    /// 지금 눌려 있는 모든 키
    keys: HashSet<u16>,
    /// 넘어가기 전에 눌러서 이 컴퓨터가 눌린 줄 아는 키. 뗄 때는 이 컴퓨터에도 알린다
    held_here: HashSet<u16>,
    buttons: u8,
}

thread_local!(static CAPTURE: RefCell<Option<Capture>> = const { RefCell::new(None) });

impl Capture {
    /// true면 이 컴퓨터에는 전달하지 않는다
    fn mouse(&mut self, kind: u32, m: &MSLLHOOKSTRUCT) -> bool {
        let button = match kind {
            WM_LBUTTONDOWN => Some((0, true)),
            WM_LBUTTONUP => Some((0, false)),
            WM_RBUTTONDOWN => Some((1, true)),
            WM_RBUTTONUP => Some((1, false)),
            WM_MBUTTONDOWN => Some((2, true)),
            WM_MBUTTONUP => Some((2, false)),
            _ => None,
        };
        if let Some((b, down)) = button {
            self.buttons = if down { self.buttons | (1 << b) } else { self.buttons & !(1 << b) };
        }
        if !self.away.load(Ordering::Relaxed) {
            // 끌고 있을 때는 넘기지 않는다
            if kind == WM_MOUSEMOVE && self.buttons == 0 {
                let (x, y) = cursor();
                if let Some(ratio) = edge::leaving(x.into(), y.into(), m.pt.x - x, edge::union(&self.screens), self.right) {
                    self.leave(ratio);
                    return true;
                }
            }
            return false;
        }
        let msg = match (kind, button) {
            (_, Some((b, down))) => Msg::Button { button: b, down, clicks: 0 },
            (WM_MOUSEMOVE, _) => {
                let (dx, dy) = (m.pt.x - self.anchor.0, m.pt.y - self.anchor.1);
                if (dx, dy) == (0, 0) {
                    return true;
                }
                Msg::Move { dx, dy }
            }
            (WM_MOUSEWHEEL, _) => Msg::Scroll { dy: i32::from((m.mouseData >> 16) as u16 as i16), dx: 0 },
            (WM_MOUSEHWHEEL, _) => Msg::Scroll { dy: 0, dx: i32::from((m.mouseData >> 16) as u16 as i16) },
            _ => return true,
        };
        let _ = self.out.send(msg);
        true
    }

    fn leave(&mut self, ratio: f64) {
        let main = unsafe { (GetSystemMetrics(SM_CXSCREEN), GetSystemMetrics(SM_CYSCREEN)) };
        self.anchor = (main.0 / 2, main.1 / 2);
        self.held_here = self.keys.clone();
        self.away.store(true, Ordering::Relaxed);
        unsafe { SetCursorPos(self.anchor.0, self.anchor.1) };
        let _ = self.out.send(Msg::Enter { ratio, from_left: self.right });
    }

    fn key(&mut self, k: &KBDLLHOOKSTRUCT) -> bool {
        let vk = k.vkCode as u16;
        let down = k.flags & LLKHF_UP == 0;
        if down {
            self.keys.insert(vk);
        } else {
            self.keys.remove(&vk);
        }
        if !self.away.load(Ordering::Relaxed) {
            return false;
        }
        if down && is_escape(vk, &self.keys) {
            self.release(None);
            let _ = self.out.send(Msg::Leave);
            return true;
        }
        if !down && self.held_here.remove(&vk) {
            return false;
        }
        let extended = u64::from(k.flags & LLKHF_EXTENDED != 0);
        let _ = self.out.send(Msg::Key { code: vk, down, flags: u64::from(k.scanCode) | (extended << 16) });
        true
    }

    /// 마우스를 이 컴퓨터로 되돌린다
    fn release(&mut self, ratio: Option<f64>) {
        if !self.away.swap(false, Ordering::Relaxed) {
            return;
        }
        if let Some(ratio) = ratio {
            let (x, y) = edge::entry(edge::union(&self.screens), ratio, !self.right);
            unsafe { SetCursorPos(x as i32, y as i32) };
        }
    }
}

unsafe extern "system" fn mouse_hook(code: i32, w: WPARAM, l: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32 {
        let m = unsafe { &*(l as *const MSLLHOOKSTRUCT) };
        // 다른 프로그램이 만들어 넣은 입력은 건드리지 않는다
        if m.flags & LLMHF_INJECTED == 0 && CAPTURE.with_borrow_mut(|c| c.as_mut().is_some_and(|c| c.mouse(w as u32, m))) {
            return 1;
        }
    }
    unsafe { CallNextHookEx(null_mut(), code, w, l) }
}

unsafe extern "system" fn key_hook(code: i32, w: WPARAM, l: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32 {
        let k = unsafe { &*(l as *const KBDLLHOOKSTRUCT) };
        if k.flags & LLKHF_INJECTED == 0 && CAPTURE.with_borrow_mut(|c| c.as_mut().is_some_and(|c| c.key(k))) {
            return 1;
        }
    }
    unsafe { CallNextHookEx(null_mut(), code, w, l) }
}

/// 조작하는 쪽: 마우스가 `right`쪽 끝을 넘으면 입력을 상대에게 보낸다. `stop`이 켜지면 끝난다.
pub fn capture(right: bool, out: mpsc::Sender<Msg>, back: mpsc::Receiver<f64>, stop: Arc<AtomicBool>, remote: Arc<AtomicBool>) -> Result<(), String> {
    CAPTURE.set(Some(Capture { out, away: remote, right, screens: screens(), anchor: (0, 0), keys: HashSet::new(), held_here: HashSet::new(), buttons: 0 }));
    let (mouse, keys) = unsafe {
        let module = GetModuleHandleW(null());
        (SetWindowsHookExW(WH_MOUSE_LL, Some(mouse_hook), module, 0), SetWindowsHookExW(WH_KEYBOARD_LL, Some(key_hook), module, 0))
    };
    let ok = !mouse.is_null() && !keys.is_null();
    let mut looked = Instant::now();
    while ok && !stop.load(Ordering::Relaxed) {
        unsafe {
            MsgWaitForMultipleObjects(0, null(), 0, 30, QS_ALLINPUT);
            let mut msg: MSG = std::mem::zeroed();
            while PeekMessageW(&mut msg, null_mut(), 0, 0, PM_REMOVE) != 0 {
                DispatchMessageW(&msg);
            }
        }
        let ratio = back.try_iter().last();
        CAPTURE.with_borrow_mut(|c| {
            if let Some(c) = c {
                if let Some(ratio) = ratio {
                    c.release(Some(ratio));
                }
                if looked.elapsed().as_secs() >= 2 {
                    looked = Instant::now();
                    c.screens = screens();
                }
            }
        });
    }
    unsafe {
        if !mouse.is_null() {
            UnhookWindowsHookEx(mouse);
        }
        if !keys.is_null() {
            UnhookWindowsHookEx(keys);
        }
    }
    if let Some(mut c) = CAPTURE.take() {
        c.release(None);
    }
    if ok { Ok(()) } else { Err("입력 감시를 시작하지 못했습니다.".into()) }
}

/// 받는 쪽: 받은 입력을 이 컴퓨터에 넣는다
pub struct Injector {
    at: (f64, f64),
    from_left: bool,
    buttons: HashSet<u8>,
    /// 눌려 있는 키와 그 스캔 코드
    keys: HashSet<(u16, u64)>,
    active: Arc<Mutex<bool>>,
}

fn send(input: INPUT) {
    unsafe { SendInput(1, &input, size_of::<INPUT>() as i32) };
}

fn mouse_input(flags: MOUSE_EVENT_FLAGS, dx: i32, dy: i32, data: i32) {
    send(INPUT { r#type: INPUT_MOUSE, Anonymous: INPUT_0 { mi: MOUSEINPUT { dx, dy, mouseData: data as u32, dwFlags: flags, time: 0, dwExtraInfo: 0 } } });
}

fn key_input(vk: u16, down: bool, scan_and_extended: u64) {
    let mut flags = if down { 0 } else { KEYEVENTF_KEYUP };
    if scan_and_extended & (1 << 16) != 0 {
        flags |= KEYEVENTF_EXTENDEDKEY;
    }
    send(INPUT { r#type: INPUT_KEYBOARD, Anonymous: INPUT_0 { ki: KEYBDINPUT { wVk: vk, wScan: scan_and_extended as u16, dwFlags: flags, time: 0, dwExtraInfo: 0 } } });
}

impl Injector {
    pub fn new(active: Arc<Mutex<bool>>) -> Result<Injector, String> {
        Ok(Injector { at: (0.0, 0.0), from_left: true, buttons: HashSet::new(), keys: HashSet::new(), active })
    }

    /// 모든 모니터를 합친 화면에서의 위치로 커서를 옮긴다
    fn place(&self) {
        let (x, y, w, h) = unsafe { (GetSystemMetrics(SM_XVIRTUALSCREEN), GetSystemMetrics(SM_YVIRTUALSCREEN), GetSystemMetrics(SM_CXVIRTUALSCREEN), GetSystemMetrics(SM_CYVIRTUALSCREEN)) };
        let scale = |v: f64, from: i32, size: i32| (((v - f64::from(from)) * 65535.0) / f64::from((size - 1).max(1))).round() as i32;
        mouse_input(MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK, scale(self.at.0, x, w), scale(self.at.1, y, h), 0);
    }

    /// 돌려보낼 때는 높이 비율을 준다
    pub fn apply(&mut self, msg: Msg) -> Option<f64> {
        match msg {
            Msg::Enter { ratio, from_left } => {
                self.from_left = from_left;
                self.at = edge::entry(edge::union(&screens()), ratio, from_left);
                *self.active.lock().unwrap() = true;
                self.place();
            }
            Msg::Move { dx, dy } => {
                let screens = screens();
                if self.buttons.is_empty() {
                    if let Some(ratio) = edge::leaving(self.at.0, self.at.1, dx, edge::union(&screens), !self.from_left) {
                        self.release_all();
                        return Some(ratio);
                    }
                }
                self.at = edge::clamp(self.at.0 + f64::from(dx), self.at.1 + f64::from(dy), &screens);
                self.place();
            }
            Msg::Button { button, down, .. } => {
                if down { self.buttons.insert(button) } else { self.buttons.remove(&button) };
                let flags = match (button, down) {
                    (0, true) => MOUSEEVENTF_LEFTDOWN,
                    (0, false) => MOUSEEVENTF_LEFTUP,
                    (1, true) => MOUSEEVENTF_RIGHTDOWN,
                    (1, false) => MOUSEEVENTF_RIGHTUP,
                    (_, true) => MOUSEEVENTF_MIDDLEDOWN,
                    (_, false) => MOUSEEVENTF_MIDDLEUP,
                };
                mouse_input(flags, 0, 0, 0);
            }
            Msg::Scroll { dy, dx } => {
                if dy != 0 {
                    mouse_input(MOUSEEVENTF_WHEEL, 0, 0, dy);
                }
                if dx != 0 {
                    mouse_input(MOUSEEVENTF_HWHEEL, 0, 0, dx);
                }
            }
            Msg::Key { code, down, flags } => {
                if down { self.keys.insert((code, flags)) } else { self.keys.remove(&(code, flags)) };
                key_input(code, down, flags);
            }
            Msg::Leave => self.release_all(),
            Msg::Modifier { .. } | Msg::Allowed | Msg::Back { .. } | Msg::Ping => {}
        }
        None
    }

    /// 연결이 끊기거나 돌아갈 때, 눌린 채로 남는 것이 없게 모두 뗀다
    pub fn release_all(&mut self) {
        for button in std::mem::take(&mut self.buttons) {
            self.apply(Msg::Button { button, down: false, clicks: 0 });
        }
        for (vk, flags) in std::mem::take(&mut self.keys) {
            key_input(vk, false, flags);
        }
        *self.active.lock().unwrap() = false;
    }
}

impl Drop for Injector {
    fn drop(&mut self) {
        self.release_all();
    }
}
