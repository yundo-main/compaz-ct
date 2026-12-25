//! Mac에서 입력을 가로채고(조작하는 쪽) 넣는다(받는 쪽). 둘 다 "손쉬운 사용" 권한이 필요하다.

use super::{
    edge::{self, Rect},
    net::Msg,
};
use core_foundation::{
    base::TCFType,
    boolean::CFBoolean,
    dictionary::{CFDictionary, CFDictionaryRef},
    runloop::{CFRunLoop, kCFRunLoopCommonModes, kCFRunLoopDefaultMode},
    string::CFString,
};
use core_graphics::{
    display::CGDisplay,
    event::{
        CGEvent, CGEventFlags, CGEventTap, CGEventTapLocation, CGEventTapOptions, CGEventTapPlacement, CGEventType, CGMouseButton, CallbackResult, EventField, ScrollEventUnit,
    },
    event_source::{CGEventSource, CGEventSourceStateID},
    geometry::CGPoint,
};
use std::{
    collections::HashSet,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    time::Duration,
};

#[link(name = "ApplicationServices", kind = "framework")]
unsafe extern "C" {
    fn AXIsProcessTrustedWithOptions(options: CFDictionaryRef) -> bool;
}

/// 권한이 없으면 macOS의 안내 창을 띄운다
pub fn permitted() -> bool {
    let options = CFDictionary::from_CFType_pairs(&[(CFString::new("AXTrustedCheckOptionPrompt"), CFBoolean::true_value())]);
    unsafe { AXIsProcessTrustedWithOptions(options.as_concrete_TypeRef()) }
}

fn screens() -> Vec<Rect> {
    CGDisplay::active_displays()
        .unwrap_or_default()
        .into_iter()
        .map(|id| {
            let b = CGDisplay::new(id).bounds();
            Rect { x: b.origin.x, y: b.origin.y, w: b.size.width, h: b.size.height }
        })
        .collect()
}

/// ⌃⌥⌘ + ⌫ : 어느 상태에서든 마우스를 이 컴퓨터로 되찾는다
const ESCAPE_KEY: i64 = 51;
fn is_escape(code: i64, flags: CGEventFlags) -> bool {
    code == ESCAPE_KEY && flags.contains(CGEventFlags::CGEventFlagControl | CGEventFlags::CGEventFlagAlternate | CGEventFlags::CGEventFlagCommand)
}

/// 조작하는 쪽: 마우스가 `right`쪽 끝을 넘으면 입력을 상대에게 보낸다. `stop`이 켜지면 끝난다.
pub fn capture(right: bool, out: mpsc::Sender<Msg>, back: mpsc::Receiver<f64>, stop: Arc<AtomicBool>, remote: Arc<AtomicBool>) -> Result<(), String> {
    let disabled = Arc::new(AtomicBool::new(false));
    let (flag, away) = (disabled.clone(), remote.clone());
    let events = {
        use CGEventType::*;
        vec![
            MouseMoved, LeftMouseDragged, RightMouseDragged, OtherMouseDragged, LeftMouseDown, LeftMouseUp, RightMouseDown, RightMouseUp, OtherMouseDown, OtherMouseUp,
            ScrollWheel, KeyDown, KeyUp, FlagsChanged,
        ]
    };
    let callback = move |_, kind: CGEventType, e: &CGEvent| {
        use CGEventType::*;
        if matches!(kind, TapDisabledByTimeout | TapDisabledByUserInput) {
            flag.store(true, Ordering::Relaxed);
            return CallbackResult::Keep;
        }
        let field = |f| e.get_integer_value_field(f);
        let (dx, dy) = (field(EventField::MOUSE_EVENT_DELTA_X) as i32, field(EventField::MOUSE_EVENT_DELTA_Y) as i32);
        if !away.load(Ordering::Relaxed) {
            if matches!(kind, MouseMoved) {
                let p = e.location();
                if let Some(ratio) = edge::leaving(p.x, p.y, dx, edge::union(&screens()), right) {
                    away.store(true, Ordering::Relaxed);
                    let _ = CGDisplay::associate_mouse_and_mouse_cursor_position(false);
                    let _ = out.send(Msg::Enter { ratio, from_left: right });
                    return CallbackResult::Drop;
                }
            }
            return CallbackResult::Keep;
        }
        let code = field(EventField::KEYBOARD_EVENT_KEYCODE);
        let flags = e.get_flags();
        if matches!(kind, KeyDown) && is_escape(code, flags) {
            release(&away, None, right);
            let _ = out.send(Msg::Leave);
            return CallbackResult::Drop;
        }
        let button = |button, down| Msg::Button { button, down, clicks: field(EventField::MOUSE_EVENT_CLICK_STATE) };
        let msg = match kind {
            MouseMoved | LeftMouseDragged | RightMouseDragged | OtherMouseDragged => Msg::Move { dx, dy },
            LeftMouseDown => button(0, true),
            LeftMouseUp => button(0, false),
            RightMouseDown => button(1, true),
            RightMouseUp => button(1, false),
            OtherMouseDown => button(2, true),
            OtherMouseUp => button(2, false),
            ScrollWheel => Msg::Scroll {
                dy: field(EventField::SCROLL_WHEEL_EVENT_POINT_DELTA_AXIS_1) as i32,
                dx: field(EventField::SCROLL_WHEEL_EVENT_POINT_DELTA_AXIS_2) as i32,
            },
            KeyDown => Msg::Key { code: code as u16, down: true, flags: flags.bits() },
            KeyUp => Msg::Key { code: code as u16, down: false, flags: flags.bits() },
            FlagsChanged => Msg::Modifier { code: code as u16, flags: flags.bits() },
            _ => return CallbackResult::Keep,
        };
        let _ = out.send(msg);
        CallbackResult::Drop
    };
    let tap = CGEventTap::new(CGEventTapLocation::HID, CGEventTapPlacement::HeadInsertEventTap, CGEventTapOptions::Default, events, callback)
        .map_err(|_| "입력을 가로챌 수 없습니다. 손쉬운 사용 권한을 확인해 주세요.".to_string())?;
    let source = tap.mach_port().create_runloop_source(0).map_err(|_| "입력 감시를 시작하지 못했습니다.".to_string())?;
    CFRunLoop::get_current().add_source(&source, unsafe { kCFRunLoopCommonModes });
    tap.enable();
    while !stop.load(Ordering::Relaxed) {
        CFRunLoop::run_in_mode(unsafe { kCFRunLoopDefaultMode }, Duration::from_millis(50), false);
        if disabled.swap(false, Ordering::Relaxed) {
            tap.enable();
        }
        if let Some(ratio) = back.try_iter().last() {
            release(&remote, Some(ratio), right);
        }
    }
    release(&remote, None, right);
    Ok(())
}

/// 마우스를 이 컴퓨터로 되돌린다
fn release(away: &AtomicBool, ratio: Option<f64>, right: bool) {
    if !away.swap(false, Ordering::Relaxed) {
        return;
    }
    if let Some(ratio) = ratio {
        let (x, y) = edge::entry(edge::union(&screens()), ratio, !right);
        let _ = CGDisplay::warp_mouse_cursor_position(CGPoint::new(x, y));
    }
    let _ = CGDisplay::associate_mouse_and_mouse_cursor_position(true);
}

/// 받는 쪽: 받은 입력을 이 컴퓨터에 넣는다
pub struct Injector {
    source: CGEventSource,
    at: (f64, f64),
    /// 조작하는 쪽이 있는 방향의 끝 (true면 왼쪽)
    from_left: bool,
    buttons: HashSet<u8>,
    keys: HashSet<u16>,
    modifiers: HashSet<u16>,
    active: Arc<Mutex<bool>>,
}

impl Injector {
    pub fn new(active: Arc<Mutex<bool>>) -> Result<Injector, String> {
        let source = CGEventSource::new(CGEventSourceStateID::HIDSystemState).map_err(|_| "입력을 넣을 수 없습니다.".to_string())?;
        Ok(Injector { source, at: (0.0, 0.0), from_left: true, buttons: HashSet::new(), keys: HashSet::new(), modifiers: HashSet::new(), active })
    }

    fn mouse(&self, kind: CGEventType, button: CGMouseButton, delta: (i32, i32), clicks: i64) {
        let Ok(e) = CGEvent::new_mouse_event(self.source.clone(), kind, CGPoint::new(self.at.0, self.at.1), button) else { return };
        e.set_integer_value_field(EventField::MOUSE_EVENT_DELTA_X, delta.0.into());
        e.set_integer_value_field(EventField::MOUSE_EVENT_DELTA_Y, delta.1.into());
        if clicks > 0 {
            e.set_integer_value_field(EventField::MOUSE_EVENT_CLICK_STATE, clicks);
        }
        e.post(CGEventTapLocation::HID);
    }

    fn key(&self, code: u16, down: bool, flags: u64) {
        let Ok(e) = CGEvent::new_keyboard_event(self.source.clone(), code, down) else { return };
        e.set_flags(CGEventFlags::from_bits_retain(flags));
        e.post(CGEventTapLocation::HID);
    }

    /// 돌려보낼 때는 높이 비율을 준다
    pub fn apply(&mut self, msg: Msg) -> Option<f64> {
        use CGEventType::*;
        match msg {
            Msg::Enter { ratio, from_left } => {
                self.from_left = from_left;
                self.at = edge::entry(edge::union(&screens()), ratio, from_left);
                *self.active.lock().unwrap() = true;
                self.mouse(MouseMoved, CGMouseButton::Left, (0, 0), 0);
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
                let (kind, button) = if self.buttons.contains(&0) {
                    (LeftMouseDragged, CGMouseButton::Left)
                } else if self.buttons.contains(&1) {
                    (RightMouseDragged, CGMouseButton::Right)
                } else if self.buttons.contains(&2) {
                    (OtherMouseDragged, CGMouseButton::Center)
                } else {
                    (MouseMoved, CGMouseButton::Left)
                };
                self.mouse(kind, button, (dx, dy), 0);
            }
            Msg::Button { button, down, clicks } => {
                if down { self.buttons.insert(button) } else { self.buttons.remove(&button) };
                let (kind, b) = match (button, down) {
                    (0, true) => (LeftMouseDown, CGMouseButton::Left),
                    (0, false) => (LeftMouseUp, CGMouseButton::Left),
                    (1, true) => (RightMouseDown, CGMouseButton::Right),
                    (1, false) => (RightMouseUp, CGMouseButton::Right),
                    (_, true) => (OtherMouseDown, CGMouseButton::Center),
                    (_, false) => (OtherMouseUp, CGMouseButton::Center),
                };
                self.mouse(kind, b, (0, 0), clicks);
            }
            Msg::Scroll { dy, dx } => {
                if let Ok(e) = CGEvent::new_scroll_event(self.source.clone(), ScrollEventUnit::PIXEL, 2, dy, dx, 0) {
                    e.post(CGEventTapLocation::HID);
                }
            }
            Msg::Key { code, down, flags } => {
                if down { self.keys.insert(code) } else { self.keys.remove(&code) };
                self.key(code, down, flags);
            }
            Msg::Modifier { code, flags } => {
                let bit = modifier_bit(code);
                // 같은 종류의 왼쪽·오른쪽 키를 함께 누른 경우를 위해 눌린 키를 기억한다
                let down = flags & bit != 0 && !self.modifiers.contains(&code);
                if down { self.modifiers.insert(code) } else { self.modifiers.remove(&code) };
                self.key(code, down, flags);
            }
            Msg::Leave => self.release_all(),
            Msg::Allowed | Msg::Back { .. } | Msg::Ping => {}
        }
        None
    }

    /// 연결이 끊기거나 돌아갈 때, 눌린 채로 남는 것이 없게 모두 뗀다
    pub fn release_all(&mut self) {
        for button in std::mem::take(&mut self.buttons) {
            self.apply(Msg::Button { button, down: false, clicks: 1 });
        }
        for code in std::mem::take(&mut self.keys) {
            self.key(code, false, 0);
        }
        for code in std::mem::take(&mut self.modifiers) {
            self.key(code, false, 0);
        }
        *self.active.lock().unwrap() = false;
    }
}

impl Drop for Injector {
    fn drop(&mut self) {
        self.release_all();
    }
}

fn modifier_bit(code: u16) -> u64 {
    let f = match code {
        54 | 55 => CGEventFlags::CGEventFlagCommand,
        56 | 60 => CGEventFlags::CGEventFlagShift,
        58 | 61 => CGEventFlags::CGEventFlagAlternate,
        59 | 62 => CGEventFlags::CGEventFlagControl,
        57 => CGEventFlags::CGEventFlagAlphaShift,
        63 => CGEventFlags::CGEventFlagSecondaryFn,
        _ => CGEventFlags::empty(),
    };
    f.bits()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escape_needs_all_three_modifiers() {
        let all = CGEventFlags::CGEventFlagControl | CGEventFlags::CGEventFlagAlternate | CGEventFlags::CGEventFlagCommand;
        assert!(is_escape(51, all));
        assert!(!is_escape(51, CGEventFlags::CGEventFlagCommand));
        assert!(!is_escape(53, all));
    }
}
