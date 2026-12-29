//! Foreground input method (IME) and CapsLock state watcher.
//! Event-driven: sleeps until a foreground switch or IME/CapsLock key arrives,
//! never polls, installs no extra hooks, and never injects into other processes.
use crate::Post;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::mpsc::{self, SyncSender};
use std::sync::OnceLock;
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::UI::Input::Ime::ImmGetDefaultIMEWnd;
use windows::Win32::UI::Input::KeyboardAndMouse::{GetKeyState, GetKeyboardLayout, VK_CAPITAL};
use windows::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, GetGUIThreadInfo, GetWindowThreadProcessId, PeekMessageW, SendMessageTimeoutW, GUITHREADINFO, MSG, PM_NOREMOVE, SMTO_ABORTIFHUNG};

const WM_IME_CONTROL: u32 = 0x0283;
const IMC_GETCONVERSIONMODE: usize = 0x0001;
const IMC_GETOPENSTATUS: usize = 0x0005;

const IME_CMODE_NATIVE: u32 = 0x0001;
const IME_CMODE_KATAKANA: u32 = 0x0002;
const IME_CMODE_FULLSHAPE: u32 = 0x0008;

const DEBOUNCE: Duration = Duration::from_millis(50);
const MAX_WAIT: Duration = Duration::from_millis(160);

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

    /// Native endonym label shown beside the badge.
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

/// Whether a layout uses an IMM32/CJK open+conversion state worth querying.
pub fn uses_cjk_ime(lang_id: u16) -> bool {
    matches!(lang_id & 0x03FF, 0x04 | 0x11 | 0x12)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum QueryIme {
    /// Non-CJK layout: no cross-process IME query is needed.
    NotNeeded,
    /// IME responded with live status.
    Ok { open: bool, conversion: u32 },
    /// No default IME window (pure TSF/UWP) or message blocked/timed out (e.g. UIPI).
    Failed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Reading {
    pub lang_id: u16,
    pub caps: bool,
    pub ime: QueryIme,
}

/// Merges raw readings while refusing to treat a failed IME query as "closed / 英".
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Tracker {
    last: Option<ImeState>,
}

impl Tracker {
    pub fn apply(&mut self, r: Reading) -> Option<ImeState> {
        let now = match r.ime {
            QueryIme::NotNeeded => ImeState { lang_id: r.lang_id, open: false, conversion: 0, caps: r.caps },
            QueryIme::Ok { open, conversion } => ImeState { lang_id: r.lang_id, open, conversion, caps: r.caps },
            QueryIme::Failed => {
                // Never fabricate open=false / conversion=0 when IMM32 fails or is blocked by UIPI.
                let prev = self.last?;
                if prev.lang_id != r.lang_id {
                    return None;
                }
                ImeState { caps: r.caps, ..prev }
            }
        };
        match self.last {
            None => {
                self.last = Some(now);
                None
            }
            Some(prev) if prev.visible_eq(now) => {
                self.last = Some(now);
                None
            }
            Some(_) => {
                self.last = Some(now);
                Some(now)
            }
        }
    }
}

/// Pure filter used inside the low-level keyboard hook: only wake the IME worker on keys
/// that can toggle CapsLock, layout, or CJK conversion mode.
pub fn might_switch(vk: u16, down: bool) -> bool {
    if down {
        matches!(
            vk,
            0x14 // VK_CAPITAL
                | 0x20 // VK_SPACE (Ctrl+Space, Win+Space)
                | 0xC0 // VK_OEM_3 (Alt+`)
                | 0x15..=0x1A // KANA/HANGUL, IME_ON, JUNJA, FINAL, HANJA/KANJI, IME_OFF
                | 0x1C..=0x1F // CONVERT, NONCONVERT, ACCEPT, MODECHANGE
                | 0xF3 | 0xF4 // OEM_AUTO, OEM_ENLW
        )
    } else {
        matches!(
            vk,
            0x10..=0x12 // SHIFT, CONTROL, MENU
                | 0x5B | 0x5C // LWIN, RWIN
                | 0xA0..=0xA5 // L/R SHIFT, CONTROL, MENU
        )
    }
}

static TRIGGER: OnceLock<SyncSender<()>> = OnceLock::new();
static CAPS_TRACKED: AtomicBool = AtomicBool::new(false);
static CAPS_STATE: AtomicBool = AtomicBool::new(false);

/// Seed the CapsLock toggle bit from a thread that owns a message queue (e.g. the main UI thread).
pub fn sync_caps() {
    let on = unsafe { GetKeyState(VK_CAPITAL.0 as i32) & 1 != 0 };
    CAPS_STATE.store(on, Relaxed);
    CAPS_TRACKED.store(true, Relaxed);
}

/// Wait-free signal called from the low-level keyboard hook thread.
pub fn on_key(vk: u16, down: bool, was_down: bool) {
    if !might_switch(vk, down) {
        return;
    }
    if down && !was_down && vk == VK_CAPITAL.0 && CAPS_TRACKED.load(Relaxed) {
        CAPS_STATE.fetch_xor(true, Relaxed);
    }
    if let Some(tx) = TRIGGER.get() {
        let _ = tx.try_send(());
    }
}

/// Signal called when the foreground window changes (from `wins::watch`).
pub fn check() {
    if let Some(tx) = TRIGGER.get() {
        let _ = tx.try_send(());
    }
}

fn read_caps() -> bool {
    if CAPS_TRACKED.load(Relaxed) {
        CAPS_STATE.load(Relaxed)
    } else {
        unsafe { GetKeyState(VK_CAPITAL.0 as i32) & 1 != 0 }
    }
}

/// Pick the keyboard-focus window over the active top-level window when both are reported.
fn pick_focus(focus: isize, active: isize) -> Option<isize> {
    (focus != 0).then_some(focus).or((active != 0).then_some(active))
}

/// Ask the kernel for the foreground thread's actual keyboard-focus window (crosses process
/// boundaries for embedded hosts such as WebView2 in a single call), falling back to the
/// foreground top-level window when unavailable.
fn focus_window() -> HWND {
    unsafe {
        let mut gti = GUITHREADINFO { cbSize: size_of::<GUITHREADINFO>() as u32, ..Default::default() };
        if GetGUIThreadInfo(0, &mut gti).is_ok() {
            if let Some(h) = pick_focus(gti.hwndFocus.0 as isize, gti.hwndActive.0 as isize) {
                return HWND(h as _);
            }
        }
        GetForegroundWindow()
    }
}

pub fn current() -> Option<Reading> {
    unsafe {
        let target = focus_window();
        if target.is_invalid() {
            return None;
        }
        let mut pid = 0u32;
        let tid = GetWindowThreadProcessId(target, Some(&mut pid));
        if tid == 0 || pid == std::process::id() {
            return None;
        }
        let hkl = GetKeyboardLayout(tid);
        let lang_id = (hkl.0 as usize & 0xFFFF) as u16;
        let caps = read_caps();

        let ime = if !uses_cjk_ime(lang_id) {
            QueryIme::NotNeeded
        } else {
            let ime_wnd = ImmGetDefaultIMEWnd(target);
            if ime_wnd.is_invalid() {
                QueryIme::Failed
            } else {
                let mut open_raw = 0usize;
                let mut conv_raw = 0usize;
                let ok_open = SendMessageTimeoutW(ime_wnd, WM_IME_CONTROL, WPARAM(IMC_GETOPENSTATUS), LPARAM(0), SMTO_ABORTIFHUNG, 50, Some(&mut open_raw)).0 != 0;
                let ok_conv = SendMessageTimeoutW(ime_wnd, WM_IME_CONTROL, WPARAM(IMC_GETCONVERSIONMODE), LPARAM(0), SMTO_ABORTIFHUNG, 50, Some(&mut conv_raw)).0 != 0;
                if ok_open && ok_conv {
                    QueryIme::Ok { open: open_raw != 0, conversion: conv_raw as u32 }
                } else {
                    QueryIme::Failed
                }
            }
        };

        Some(Reading { lang_id, caps, ime })
    }
}

/// Start the event-driven IME/CapsLock watcher.
/// The worker sleeps on a channel until `check()` or `on_key()` wakes it.
/// The initial reading is recorded silently; subsequent visible changes are posted.
pub fn watch(post: Post<ImeState>) {
    if TRIGGER.get().is_some() {
        return;
    }
    let (tx, rx) = mpsc::sync_channel::<()>(1);
    if TRIGGER.set(tx).is_err() {
        return;
    }
    crate::util::thread("ime", move || {
        unsafe {
            // Ensure this thread has a USER message queue before any GetKeyState fallback.
            let mut m = MSG::default();
            let _ = PeekMessageW(&mut m, None, 0, 0, PM_NOREMOVE);
        }
        let mut tracker = Tracker::default();
        if let Some(r) = current() {
            let _ = tracker.apply(r);
        }
        while rx.recv().is_ok() {
            // Give the IME a brief moment to apply the switch and coalesce key chords.
            let start = Instant::now();
            while start.elapsed() < MAX_WAIT {
                if rx.recv_timeout(DEBOUNCE).is_err() {
                    break;
                }
            }
            if let Some(r) = current() {
                if let Some(now) = tracker.apply(r) {
                    post(now);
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

    #[test]
    fn tracker_ignores_failed_queries_and_preserves_last_state() {
        let mut t = Tracker::default();
        // Failed first reading does not invent a baseline.
        assert_eq!(t.apply(Reading { lang_id: 0x0804, caps: false, ime: QueryIme::Failed }), None);
        // Valid baseline is recorded silently.
        assert_eq!(t.apply(Reading { lang_id: 0x0804, caps: false, ime: QueryIme::Ok { open: true, conversion: IME_CMODE_NATIVE } }), None);
        // Failed query on same layout (e.g. UIPI/timeout) must NOT pop a bogus "英" pill.
        assert_eq!(t.apply(Reading { lang_id: 0x0804, caps: false, ime: QueryIme::Failed }), None);
        // CapsLock change on same layout with failed IME query keeps previous Chinese state.
        let caps = t.apply(Reading { lang_id: 0x0804, caps: true, ime: QueryIme::Failed }).unwrap();
        assert_eq!((caps.badge(), caps.caps), ("中", true));
        // Failed query when switching to a different CJK layout does not fabricate "英".
        assert_eq!(t.apply(Reading { lang_id: 0x0411, caps: true, ime: QueryIme::Failed }), None);
        // Non-CJK layout needs no IME query and updates immediately.
        let en = t.apply(Reading { lang_id: 0x0409, caps: true, ime: QueryIme::NotNeeded }).unwrap();
        assert_eq!((en.badge(), en.caps), ("EN", true));
    }

    #[test]
    fn switch_key_filter_ignores_typing() {
        assert!(!might_switch(b'A' as u16, true));
        assert!(!might_switch(b'A' as u16, false));
        assert!(!might_switch(0x0D, true)); // Enter
        assert!(might_switch(0x14, true)); // CapsLock down
        assert!(!might_switch(0x14, false));
        assert!(might_switch(0xA0, false)); // LShift up
        assert!(might_switch(0x20, true)); // Space down (Ctrl/Win+Space)
        assert!(might_switch(0x16, true)); // VK_IME_ON
        assert!(might_switch(0x1A, true)); // VK_IME_OFF
    }

    #[test]
    fn cjk_detection_limits_cross_process_messages() {
        assert!(uses_cjk_ime(0x0804));
        assert!(uses_cjk_ime(0x0404));
        assert!(uses_cjk_ime(0x0411));
        assert!(uses_cjk_ime(0x0412));
        assert!(!uses_cjk_ime(0x0409));
        assert!(!uses_cjk_ime(0x0407));
        assert!(!uses_cjk_ime(0x0419));
    }

    #[test]
    fn pick_focus_prefers_focus_then_active() {
        assert_eq!(pick_focus(0x9015C, 0xB0A0A), Some(0x9015C));
        assert_eq!(pick_focus(0, 0xB0A0A), Some(0xB0A0A));
        assert_eq!(pick_focus(0, 0), None);
    }
}
