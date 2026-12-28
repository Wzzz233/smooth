//! Foreground input method (IME) and CapsLock state watcher.
//! Polls lightweight Win32 APIs without installing hooks or injecting into other processes.
use crate::Post;
use std::time::Duration;
use windows::Win32::Foundation::{LPARAM, WPARAM};
use windows::Win32::UI::Input::Ime::ImmGetDefaultIMEWnd;
use windows::Win32::UI::Input::KeyboardAndMouse::{GetKeyState, GetKeyboardLayout, VK_CAPITAL};
use windows::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, GetWindowThreadProcessId, SendMessageTimeoutW, SMTO_ABORTIFHUNG};

const WM_IME_CONTROL: u32 = 0x0283;
const IMC_GETCONVERSIONMODE: usize = 0x0001;
const IMC_GETOPENSTATUS: usize = 0x0005;

const IME_CMODE_NATIVE: u32 = 0x0001;
const IME_CMODE_KATAKANA: u32 = 0x0002;
const IME_CMODE_FULLSHAPE: u32 = 0x0008;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ImeState {
    pub lang_id: u16,
    pub open: bool,
    pub conversion: u32,
    pub caps: bool,
}

impl ImeState {
    /// Primary language identifier (low 10 bits of LANGID).
    pub fn primary_lang(self) -> u16 {
        self.lang_id & 0x03FF
    }

    /// Whether the IME is currently in a native-script conversion mode (e.g. 中 / あ / ア / 한).
    pub fn native_active(self) -> bool {
        match self.primary_lang() {
            0x04 | 0x11 | 0x12 => self.open && (self.conversion & IME_CMODE_NATIVE != 0),
            _ => false,
        }
    }

    /// Short glyph/tag shown inside the pill badge.
    pub fn badge(self) -> &'static str {
        match self.primary_lang() {
            // Chinese (Simplified / Traditional)
            0x04 => {
                if self.open && (self.conversion & IME_CMODE_NATIVE != 0) {
                    "中"
                } else {
                    "英"
                }
            }
            // Japanese
            0x11 => {
                if !self.open || (self.conversion & IME_CMODE_NATIVE == 0) {
                    "A"
                } else if self.conversion & IME_CMODE_KATAKANA != 0 {
                    "ア"
                } else {
                    "あ"
                }
            }
            // Korean
            0x12 => {
                if self.open && (self.conversion & IME_CMODE_NATIVE != 0) {
                    "한"
                } else {
                    "A"
                }
            }
            0x09 => "EN",
            0x07 => "DE",
            0x0C => "FR",
            0x0A => "ES",
            0x19 => "RU",
            _ => "AB",
        }
    }

    /// Readable label shown beside the badge.
    pub fn label(self) -> &'static str {
        match self.lang_id {
            0x0804 | 0x1004 => "简体中文",
            0x0404 | 0x0C04 | 0x1404 => "繁體中文",
            _ => match self.primary_lang() {
                0x04 => "中文",
                0x11 => {
                    if !self.open || (self.conversion & IME_CMODE_NATIVE == 0) {
                        "英数"
                    } else if self.conversion & IME_CMODE_KATAKANA != 0 {
                        "カタカナ"
                    } else {
                        "ひらがな"
                    }
                }
                0x12 => "한국어",
                0x09 => "English",
                0x07 => "Deutsch",
                0x0C => "Français",
                0x0A => "Español",
                0x19 => "Русский",
                _ => "Keyboard",
            },
        }
    }

    /// Extra compact status marker (e.g. full-width punctuation/characters).
    pub fn fullshape(self) -> bool {
        self.open && (self.conversion & IME_CMODE_FULLSHAPE != 0)
    }

    /// Display-relevant equality: ignores irrelevant IME flags so the bubble only pops when the user notices a change.
    pub fn visible_eq(self, other: Self) -> bool {
        self.badge() == other.badge() && self.label() == other.label() && self.caps == other.caps && self.fullshape() == other.fullshape()
    }
}

pub fn current() -> Option<ImeState> {
    unsafe {
        let fg = GetForegroundWindow();
        if fg.is_invalid() {
            return None;
        }
        let mut pid = 0u32;
        let tid = GetWindowThreadProcessId(fg, Some(&mut pid));
        if tid == 0 || pid == std::process::id() {
            return None;
        }
        let hkl = GetKeyboardLayout(tid);
        let lang_id = (hkl.0 as usize & 0xFFFF) as u16;
        let caps = (GetKeyState(VK_CAPITAL.0 as i32) & 1) != 0;

        let mut open = false;
        let mut conversion = 0u32;
        let ime_wnd = ImmGetDefaultIMEWnd(fg);
        if !ime_wnd.is_invalid() {
            let mut out = 0usize;
            if SendMessageTimeoutW(ime_wnd, WM_IME_CONTROL, WPARAM(IMC_GETOPENSTATUS), LPARAM(0), SMTO_ABORTIFHUNG, 50, Some(&mut out)).0 != 0 {
                open = out != 0;
            }
            let mut conv = 0usize;
            if SendMessageTimeoutW(ime_wnd, WM_IME_CONTROL, WPARAM(IMC_GETCONVERSIONMODE), LPARAM(0), SMTO_ABORTIFHUNG, 50, Some(&mut conv)).0 != 0 {
                conversion = conv as u32;
            }
        }

        Some(ImeState { lang_id, open, conversion, caps })
    }
}

/// Start watching the foreground input method and CapsLock state.
/// The initial reading is recorded silently; subsequent visible changes are posted.
pub fn watch(post: Post<ImeState>) {
    crate::util::thread("ime", move || {
        let mut last = current();
        loop {
            std::thread::sleep(Duration::from_millis(90));
            let Some(now) = current() else { continue };
            match last {
                Some(prev) if prev.visible_eq(now) => {}
                Some(_) => {
                    last = Some(now);
                    post(now);
                }
                None => {
                    last = Some(now);
                }
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_common_ime_modes() {
        let zh_cn = ImeState { lang_id: 0x0804, open: true, conversion: IME_CMODE_NATIVE, caps: false };
        assert_eq!((zh_cn.badge(), zh_cn.label(), zh_cn.native_active()), ("中", "简体中文", true));

        let zh_en = ImeState { lang_id: 0x0804, open: true, conversion: 0, caps: false };
        assert_eq!((zh_en.badge(), zh_en.label(), zh_en.native_active()), ("英", "简体中文", false));

        let zh_closed = ImeState { lang_id: 0x0804, open: false, conversion: IME_CMODE_NATIVE, caps: false };
        assert_eq!((zh_closed.badge(), zh_closed.native_active()), ("英", false));

        let ja_hira = ImeState { lang_id: 0x0411, open: true, conversion: IME_CMODE_NATIVE, caps: false };
        assert_eq!((ja_hira.badge(), ja_hira.label(), ja_hira.native_active()), ("あ", "ひらがな", true));

        let ja_kata = ImeState { lang_id: 0x0411, open: true, conversion: IME_CMODE_NATIVE | IME_CMODE_KATAKANA, caps: false };
        assert_eq!((ja_kata.badge(), ja_kata.label(), ja_kata.native_active()), ("ア", "カタカナ", true));

        let ja_alpha = ImeState { lang_id: 0x0411, open: false, conversion: 0, caps: false };
        assert_eq!((ja_alpha.badge(), ja_alpha.label(), ja_alpha.native_active()), ("A", "英数", false));

        let en = ImeState { lang_id: 0x0409, open: false, conversion: 0, caps: false };
        assert_eq!((en.badge(), en.label(), en.native_active()), ("EN", "English", false));
    }

    #[test]
    fn visible_eq_ignores_irrelevant_flags() {
        let a = ImeState { lang_id: 0x0804, open: true, conversion: IME_CMODE_NATIVE, caps: false };
        let b = ImeState { lang_id: 0x0804, open: true, conversion: IME_CMODE_NATIVE | 0x0400, caps: false };
        let c = ImeState { lang_id: 0x0804, open: true, conversion: IME_CMODE_NATIVE | IME_CMODE_FULLSHAPE, caps: false };
        assert!(a.visible_eq(b));
        assert!(!a.visible_eq(c));
    }
}
