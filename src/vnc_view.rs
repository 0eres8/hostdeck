//! An egui widget that shows a built-in VNC session and passes keyboard, mouse and
//! clipboard through to the remote screen.

use std::collections::BTreeSet;

use eframe::egui::{
    self, Color32, CursorIcon, EventFilter, Key, MouseWheelUnit, PointerButton, Pos2, Rect, Sense, TextureHandle,
    Vec2,
};
use vnc::X11Event;

use crate::screen::{fit, update_texture, Phase};
use crate::vnc::{Input, VncSession};

/// Mouse button bits of an RFB pointer event.
const BUTTON_LEFT: u8 = 1;
const BUTTON_MIDDLE: u8 = 2;
const BUTTON_RIGHT: u8 = 4;
const WHEEL_UP: u8 = 8;
const WHEEL_DOWN: u8 = 16;
const WHEEL_LEFT: u8 = 32;
const WHEEL_RIGHT: u8 = 64;

pub struct VncView {
    pub session: VncSession,
    texture: Option<TextureHandle>,
    /// Keysyms held down on the remote side.
    keys_down: BTreeSet<u32>,
    /// Mouse buttons pressed inside the view, which keep the pointer captured.
    buttons: u8,
    pointer: (u16, u16),
    wheel: Vec2,
    had_focus: bool,
    pub focus_requested: bool,
}

impl VncView {
    pub fn new(session: VncSession) -> Self {
        Self {
            session,
            texture: None,
            keys_down: BTreeSet::new(),
            buttons: 0,
            pointer: (0, 0),
            wheel: Vec2::ZERO,
            had_focus: false,
            focus_requested: true,
        }
    }

    pub fn phase(&self) -> Phase {
        self.session.shared().phase.clone()
    }

    pub fn is_running(&self) -> bool {
        self.session.is_running()
    }

    pub fn log_lines(&self) -> Vec<String> {
        self.session.shared().log.clone()
    }

    pub fn disconnect(&self) {
        self.session.send(Input::Disconnect);
    }

    /// Ask for the whole screen again.
    pub fn refresh(&self) {
        self.session.send(Input::FullRefresh);
    }

    /// Send Ctrl+Alt+Del, which the local desktop would otherwise intercept.
    pub fn ctrl_alt_del(&mut self) {
        let keys = [CONTROL_L, ALT_L, DELETE];
        let mut events: Vec<X11Event> = keys.iter().map(|&k| key_event(k, true)).collect();
        events.extend(keys.iter().rev().map(|&k| key_event(k, false)));
        self.session.send(Input::Events(events));
    }

    /// Show the remote screen in all of the available space.
    pub fn ui(&mut self, ui: &mut egui::Ui, background: Color32) {
        let ctx = ui.ctx().clone();
        let outer = ui.available_rect_before_wrap();
        let response = ui.allocate_rect(outer, Sense::click_and_drag());
        let ppp = ctx.pixels_per_point();
        ui.painter().rect_filled(outer, 0.0, background);

        update_texture(&mut self.texture, "vnc-screen", &mut self.session.shared().frame, &ctx);
        if let Some(text) = self.session.shared().remote_clipboard.take() {
            ctx.copy_text(text);
        }

        let image_rect = self.texture.as_ref().map(|t| fit(outer, t.size_vec2() / ppp, ppp));
        if let (Some(t), Some(r)) = (&self.texture, image_rect) {
            ui.painter().image(t.id(), r, Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)), Color32::WHITE);
        }

        if self.focus_requested || response.clicked() || response.drag_started() {
            response.request_focus();
        }
        if self.focus_requested && response.has_focus() && !ui.input(|i| i.pointer.any_down() || i.pointer.any_released()) {
            self.focus_requested = false;
        }
        let focused = response.has_focus();
        if focused {
            ui.memory_mut(|m| {
                m.set_focus_lock_filter(
                    response.id,
                    EventFilter { tab: true, horizontal_arrows: true, vertical_arrows: true, escape: true },
                )
            });
        } else if self.had_focus {
            self.release_keys();
        }
        self.had_focus = focused;

        if self.phase() != Phase::Connected {
            return;
        }
        if let Some(r) = image_rect {
            let remote = self.texture.as_ref().map(|t| t.size_vec2()).unwrap_or(Vec2::ZERO);
            if response.hovered() {
                // Without the cursor pseudo-encoding the server draws the pointer into the
                // screen itself, so the local one would only be a second pointer.
                ctx.set_cursor_icon(CursorIcon::None);
            }
            self.handle_input(ui, &response, r, remote, focused);
        }
    }

    fn handle_input(&mut self, ui: &egui::Ui, response: &egui::Response, image: Rect, remote: Vec2, focused: bool) {
        let to_remote = |pos: Pos2| -> (u16, u16) {
            let rel = (pos - image.min) / image.size();
            (
                (rel.x * remote.x).clamp(0.0, (remote.x - 1.0).max(0.0)) as u16,
                (rel.y * remote.y).clamp(0.0, (remote.y - 1.0).max(0.0)) as u16,
            )
        };
        let hovered = response.hovered();
        let mut events: Vec<X11Event> = Vec::new();

        for event in ui.input(|i| i.events.clone()) {
            match event {
                egui::Event::PointerMoved(pos) if hovered || self.buttons != 0 => {
                    self.pointer = to_remote(pos);
                    events.push(pointer_event(self.pointer, self.buttons));
                }
                egui::Event::PointerButton { pos, button, pressed, .. } => {
                    let Some(bit) = mouse_button(button) else { continue };
                    if pressed && !image.contains(pos) {
                        continue;
                    }
                    if !pressed && self.buttons & bit == 0 {
                        continue;
                    }
                    self.pointer = to_remote(pos);
                    if pressed {
                        self.buttons |= bit;
                    } else {
                        self.buttons &= !bit;
                    }
                    events.push(pointer_event(self.pointer, self.buttons));
                }
                egui::Event::MouseWheel { unit, delta, .. } if hovered => {
                    let notches = match unit {
                        MouseWheelUnit::Line => delta,
                        MouseWheelUnit::Page => delta * 3.0,
                        MouseWheelUnit::Point => delta / 50.0,
                    };
                    self.wheel += notches;
                    // RFB has no wheel axis: a scroll is a click of button 4 to 7.
                    for (amount, up, down) in [
                        (&mut self.wheel.y, WHEEL_UP, WHEEL_DOWN),
                        (&mut self.wheel.x, WHEEL_LEFT, WHEEL_RIGHT),
                    ] {
                        let steps = amount.trunc().clamp(-10.0, 10.0);
                        *amount -= steps;
                        let bit = if steps > 0.0 { up } else { down };
                        for _ in 0..steps.abs() as u8 {
                            events.push(pointer_event(self.pointer, self.buttons | bit));
                            events.push(pointer_event(self.pointer, self.buttons));
                        }
                    }
                }
                // Printable characters carry their own keysym, so the remote keyboard
                // layout cannot change what was typed here.
                egui::Event::Text(text) if focused => {
                    for c in text.chars() {
                        if let Some(ks) = char_keysym(c) {
                            events.push(self.key(ks, true));
                            events.push(self.key(ks, false));
                        }
                    }
                }
                egui::Event::Key { key, pressed, modifiers, .. } if focused => {
                    let Some(ks) = keysym(key) else { continue };
                    if !pressed {
                        // Always let go of a key that is held on the remote side, whatever
                        // the modifiers say now: releasing Ctrl before the letter of a
                        // shortcut would otherwise leave the letter stuck down.
                        if self.keys_down.contains(&ks) {
                            events.push(self.key(ks, false));
                        }
                        continue;
                    }
                    // A key that produced text above must not be sent twice.
                    if is_text_key(key) && !(modifiers.ctrl || modifiers.alt || modifiers.command) {
                        continue;
                    }
                    events.push(self.key(ks, true));
                }
                // egui turns Ctrl+C, Ctrl+X and Ctrl+V into clipboard events; Ctrl is already
                // held on the remote side, so press the letter. Its release arrives as a key event.
                egui::Event::Copy if focused => events.push(self.key(0x63, true)),
                egui::Event::Cut if focused => events.push(self.key(0x78, true)),
                egui::Event::Paste(text) if focused => {
                    self.session.send(Input::LocalClipboard(text));
                    events.push(self.key(0x76, true));
                }
                _ => {}
            }
        }
        if !events.is_empty() {
            self.session.send(Input::Events(events));
        }
    }

    fn key(&mut self, keysym: u32, pressed: bool) -> X11Event {
        if pressed {
            self.keys_down.insert(keysym);
        } else {
            self.keys_down.remove(&keysym);
        }
        key_event(keysym, pressed)
    }

    /// Release everything held on the remote side, so no key or button stays stuck after
    /// focus moves away.
    fn release_keys(&mut self) {
        let mut events: Vec<X11Event> =
            std::mem::take(&mut self.keys_down).into_iter().map(|ks| key_event(ks, false)).collect();
        if self.buttons != 0 {
            self.buttons = 0;
            events.push(pointer_event(self.pointer, 0));
        }
        if !events.is_empty() {
            self.session.send(Input::Events(events));
        }
    }
}

fn key_event(keysym: u32, pressed: bool) -> X11Event {
    X11Event::KeyEvent((keysym, pressed).into())
}

fn pointer_event((x, y): (u16, u16), buttons: u8) -> X11Event {
    X11Event::PointerEvent((x, y, buttons).into())
}

fn mouse_button(b: PointerButton) -> Option<u8> {
    match b {
        PointerButton::Primary => Some(BUTTON_LEFT),
        PointerButton::Middle => Some(BUTTON_MIDDLE),
        PointerButton::Secondary => Some(BUTTON_RIGHT),
        _ => None,
    }
}

const CONTROL_L: u32 = 0xFFE3;
const ALT_L: u32 = 0xFFE9;
const DELETE: u32 = 0xFFFF;

/// The X11 keysym of a typed character, as RFB expects it.
fn char_keysym(c: char) -> Option<u32> {
    match u32::from(c) {
        // Control characters arrive as key presses instead.
        cp if cp < 0x20 || cp == 0x7f => None,
        cp if cp < 0x100 => Some(cp),
        cp => Some(0x0100_0000 + cp),
    }
}

/// The keysym of a letter key, `a` to `z`. egui keeps the letters in one block.
fn letter_keysym(key: Key) -> Option<u32> {
    let (first, last, code) = (Key::A as u32, Key::Z as u32, key as u32);
    (first..=last).contains(&code).then(|| 0x61 + code - first)
}

fn digit_keysym(key: Key) -> Option<u32> {
    let (first, last, code) = (Key::Num0 as u32, Key::Num9 as u32, key as u32);
    (first..=last).contains(&code).then(|| 0x30 + code - first)
}

/// Keys whose character already arrives as text, so their key press is not sent as well
/// unless a modifier turns it into a shortcut.
fn is_text_key(key: Key) -> bool {
    use Key::*;
    letter_keysym(key).is_some()
        || digit_keysym(key).is_some()
        || matches!(
            key,
            Space
                | Minus
                | Plus
                | Equals
                | Comma
                | Period
                | Semicolon
                | Colon
                | Backslash
                | Slash
                | Pipe
                | Questionmark
                | Quote
                | Backtick
                | OpenBracket
                | CloseBracket
                | OpenCurlyBracket
                | CloseCurlyBracket
                | Exclamationmark
                | IntlBackslash
        )
}

/// The X11 keysym of a physical key.
fn keysym(key: Key) -> Option<u32> {
    use Key::*;
    // Letters and digits only reach this point as part of a shortcut such as Ctrl+C.
    if let Some(ks) = letter_keysym(key).or_else(|| digit_keysym(key)) {
        return Some(ks);
    }
    let ks = match key {
        Backspace => 0xFF08,
        Tab => 0xFF09,
        Enter => 0xFF0D,
        Escape => 0xFF1B,
        Insert => 0xFF63,
        Delete => DELETE,
        Home => 0xFF50,
        End => 0xFF57,
        PageUp => 0xFF55,
        PageDown => 0xFF56,
        ArrowLeft => 0xFF51,
        ArrowUp => 0xFF52,
        ArrowRight => 0xFF53,
        ArrowDown => 0xFF54,
        F1 => 0xFFBE,
        F2 => 0xFFBF,
        F3 => 0xFFC0,
        F4 => 0xFFC1,
        F5 => 0xFFC2,
        F6 => 0xFFC3,
        F7 => 0xFFC4,
        F8 => 0xFFC5,
        F9 => 0xFFC6,
        F10 => 0xFFC7,
        F11 => 0xFFC8,
        F12 => 0xFFC9,
        ShiftLeft => 0xFFE1,
        ShiftRight => 0xFFE2,
        ControlLeft => CONTROL_L,
        ControlRight => 0xFFE4,
        AltLeft => ALT_L,
        AltRight => 0xFFEA,
        SuperLeft => 0xFFEB,
        SuperRight => 0xFFEC,
        Space => 0x20,
        IntlBackslash => 0x5C,
        Minus => 0x2D,
        Plus => 0x2B,
        Equals => 0x3D,
        Comma => 0x2C,
        Period => 0x2E,
        Semicolon => 0x3B,
        Colon => 0x3A,
        Slash => 0x2F,
        Backslash => 0x5C,
        Quote => 0x27,
        Backtick => 0x60,
        OpenBracket => 0x5B,
        CloseBracket => 0x5D,
        _ => return None,
    };
    Some(ks)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keysyms_follow_x11() {
        assert_eq!(keysym(Key::A), Some(0x61));
        assert_eq!(keysym(Key::Z), Some(0x7a));
        assert_eq!(keysym(Key::Num0), Some(0x30));
        assert_eq!(keysym(Key::Num9), Some(0x39));
        assert_eq!(keysym(Key::Enter), Some(0xFF0D));
        assert_eq!(keysym(Key::ArrowLeft), Some(0xFF51));
        assert_eq!(keysym(Key::F12), Some(0xFFC9));
        assert_eq!(keysym(Key::ControlLeft), Some(0xFFE3));
        assert_eq!(keysym(Key::F20), None);
    }

    #[test]
    fn typed_characters_carry_their_own_keysym() {
        assert_eq!(char_keysym('a'), Some(0x61));
        assert_eq!(char_keysym('A'), Some(0x41));
        assert_eq!(char_keysym(' '), Some(0x20));
        assert_eq!(char_keysym('€'), Some(0x0100_0000 + 0x20ac));
        assert_eq!(char_keysym('ä'), Some(0xe4));
        assert_eq!(char_keysym('\n'), None);
    }

    #[test]
    fn text_keys_are_not_sent_twice() {
        assert!(is_text_key(Key::A));
        assert!(is_text_key(Key::Space));
        assert!(!is_text_key(Key::Enter));
        assert!(!is_text_key(Key::ControlLeft));
        assert!(!is_text_key(Key::F5));
    }

    #[test]
    fn buttons_map_to_rfb_bits() {
        assert_eq!(mouse_button(PointerButton::Primary), Some(1));
        assert_eq!(mouse_button(PointerButton::Middle), Some(2));
        assert_eq!(mouse_button(PointerButton::Secondary), Some(4));
        assert_eq!(mouse_button(PointerButton::Extra1), None);
    }
}
