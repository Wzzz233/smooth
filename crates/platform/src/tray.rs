//! Notification-area icons. Programs send them to whatever window is called `Shell_TrayWnd`;
//! this one stands in front of Explorer's, keeps a copy, and passes every message on.
use crate::image::{self, Pixels};
use crate::util::{hwnd, id, text};
use crate::Post;
use std::cell::RefCell;
use std::collections::HashMap;
use std::ffi::c_void;
use std::sync::atomic::{AtomicIsize, AtomicU32, AtomicU64, Ordering::Relaxed};
use std::sync::mpsc::{self, Sender};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};
use windows::core::*;
use windows::Win32::Foundation::*;
use windows::Win32::System::DataExchange::COPYDATASTRUCT;
use windows::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress, LoadLibraryExW, LOAD_LIBRARY_SEARCH_SYSTEM32};
use windows::Win32::System::Memory::{VirtualQuery, MEMORY_BASIC_INFORMATION, MEM_COMMIT, PAGE_EXECUTE_READWRITE, PAGE_EXECUTE_WRITECOPY, PAGE_READWRITE, PAGE_WRITECOPY};
use windows::Win32::UI::Input::KeyboardAndMouse::GetDoubleClickTime;
use windows::Win32::UI::Shell::*;
use windows::Win32::UI::WindowsAndMessaging::*;

/// Why an icon is not on the taskbar. `AppHidden` is what the program asked for with
/// `NIS_HIDDEN`; `Overflow` is only Explorer's overflow layout, never the program's wish.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Visibility {
    #[default]
    Visible,
    AppHidden,
    Overflow,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Icon {
    pub hwnd: isize,
    pub uid: u32,
    guid: u128,
    /// Window handles, list positions and tooltips can all change during a session.
    pub pin_key: String,
    /// Prior key kept when a seeded icon learns its GUID, so existing pins never drop.
    legacy_pin_key: Option<String>,
    /// True while the entry comes solely from Explorer's toolbar without a live message.
    seeded: bool,
    pub tip: String,
    pub image: Option<std::sync::Arc<Pixels>>,
    pub visibility: Visibility,
    callback: u32,
    version: u32,
}

impl Icon {
    /// Icons shown in the background area and the pin chooser. Hiding by the program or by
    /// Explorer's overflow does not remove a background app from where users look for it.
    pub fn listed(&self) -> bool {
        !self.of_windows() && self.image.is_some()
    }

    /// Icons that may stand on the pinned bar. Only the program itself can hide one there.
    pub fn available(&self) -> bool {
        self.visibility != Visibility::AppHidden && !self.of_windows() && self.image.is_some()
    }

    /// Volume, network, battery and notifications, which Windows itself puts there.
    pub fn of_windows(&self) -> bool {
        (0x7820_AE73..=0x7820_AE76).contains(&(self.guid as u32))
    }

    pub fn matches_pin(&self, key: &str) -> bool {
        self.pin_key == key || self.legacy_pin_key.as_deref() == Some(key)
    }

    /// Prefer the key already stored in `pins` when a seeded icon gained a GUID mid-session.
    pub fn effective_pin_key<'a>(&'a self, pins: &'a [String]) -> &'a str {
        if let Some(old) = self.legacy_pin_key.as_deref() {
            if pins.iter().any(|k| k == old) {
                return old;
            }
        }
        &self.pin_key
    }

    fn matches(&self, guid: u128, hwnd: isize, uid: u32) -> bool {
        if guid != 0 {
            self.guid == guid
        } else {
            self.guid == 0 && self.hwnd == hwnd && self.uid == uid
        }
    }
}

fn pin_key(r: &Request, by_guid: bool) -> String {
    if by_guid {
        return format!("guid:{:032x}", r.guid);
    }
    let h = hwnd(r.hwnd);
    if let Some(path) = crate::util::process_path(crate::wins::pid(h)) {
        return format!("app:{}:{}", crate::util::file_stem(&path).to_lowercase(), r.uid);
    }
    // A higher-integrity process may not allow a query for its executable.
    class_pin_key(h, r.uid)
}

fn class_pin_key(h: HWND, uid: u32) -> String {
    let mut name = [0u16; 256];
    let len = unsafe { GetClassNameW(h, &mut name) };
    format!("class:{}:{}", String::from_utf16_lossy(&name[..len.max(0) as usize]), uid)
}

fn bind_guid(o: &mut Icon, r: &Request, guid: u128) {
    if o.guid == 0 && guid != 0 {
        let new_key = pin_key(r, true);
        if o.pin_key != new_key && o.legacy_pin_key.is_none() && !o.pin_key.is_empty() {
            o.legacy_pin_key = Some(std::mem::replace(&mut o.pin_key, new_key));
        } else {
            o.pin_key = new_key;
        }
        o.guid = guid;
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum Event {
    Icons(Vec<Icon>),
    /// An old-style balloon: icon owner, title, text.
    Balloon {
        hwnd: isize,
        title: String,
        body: String,
    },
}

/// One request to add, change or remove an icon, as it travels between processes.
#[derive(Debug, PartialEq)]
struct Request {
    what: u32,
    hwnd: isize,
    uid: u32,
    flags: u32,
    callback: u32,
    hicon: isize,
    tip: String,
    state: u32,
    mask: u32,
    info: String,
    version: u32,
    title: String,
    guid: u128,
}
fn parse(b: &[u8]) -> Option<Request> {
    let u = |at: usize| b.get(at..at + 4).map(|x| u32::from_le_bytes(x.try_into().unwrap()));
    let s = |at: usize, n: usize| b.get(at..at + n * 2).map(|x| text(&x.as_chunks::<2>().0.iter().map(|c| u16::from_le_bytes(*c)).collect::<Vec<_>>())).unwrap_or_default();
    if u(0)? != 0x3475_3423 {
        return None;
    }
    const N: usize = 8;
    Some(Request {
        what: u(4)?,
        // Handles travel as 32 bits and are sign-extended.
        hwnd: u(N + 4)? as i32 as isize,
        uid: u(N + 8)?,
        flags: u(N + 12)?,
        callback: u(N + 16)?,
        hicon: u(N + 20)? as i32 as isize,
        tip: s(N + 24, 128),
        state: u(N + 280).unwrap_or(0),
        mask: u(N + 284).unwrap_or(0),
        info: s(N + 288, 256),
        version: u(N + 800).unwrap_or(0),
        title: s(N + 804, 64),
        guid: b.get(N + 936..N + 952).map_or(0, |x| u128::from_le_bytes(x.try_into().unwrap())),
    })
}

/// The icon clicked last and its place on screen.
struct Clicked {
    hwnd: isize,
    uid: u32,
    guid: u128,
    place: RECT,
}
static CLICKED: Mutex<Option<Clicked>> = Mutex::new(None);

/// A program asks where its icon is (`Shell_NotifyIconGetRect`), often to put a menu there. It asks
/// twice, for the corner and for the size. Explorer would name a place on its hidden taskbar.
/// Only the icon clicked last is known. Questions about others still go to Explorer.
fn whereabouts(b: &[u8], clicked: &Clicked) -> Option<isize> {
    let u = |at: usize| b.get(at..at + 4).map(|x| u32::from_le_bytes(x.try_into().unwrap()));
    if u(0)? != 0x3475_3423 {
        return None;
    }
    let guid = u128::from_le_bytes(b.get(24..40)?.try_into().unwrap());
    let same = if guid != 0 { guid == clicked.guid } else { (u(16)? as i32 as isize, u(20)?) == (clicked.hwnd, clicked.uid) };
    let (x, y) = match u(4)? {
        1 => (clicked.place.left, clicked.place.top),
        2 => (clicked.place.right - clicked.place.left, clicked.place.bottom - clicked.place.top),
        _ => return None,
    };
    same.then_some(((y as i16 as i32) << 16 | x as u16 as i32) as isize)
}

const ADD: u32 = 0;
const MODIFY: u32 = 1;
const DELETE: u32 = 2;
const SETVERSION: u32 = 4;

const MAX_ICONS: usize = 256;

/// Last picture and metadata of icons that were removed, in case the same icon comes back
/// without them (WeChat and WeCom delete and re-add their icon briefly around window changes).
#[derive(Default)]
struct RetiredCache {
    entries: Vec<Retired>,
}
struct Retired {
    pin_key: String,
    image: Option<std::sync::Arc<Pixels>>,
    tip: String,
    callback: u32,
    version: u32,
}
const RETIRED_MAX: usize = 64;
impl RetiredCache {
    fn remember(&mut self, icon: &Icon) {
        if icon.image.is_none() && icon.tip.is_empty() && icon.callback == 0 && icon.version == 0 {
            return;
        }
        self.entries.retain(|e| e.pin_key != icon.pin_key);
        if self.entries.len() >= RETIRED_MAX {
            self.entries.remove(0);
        }
        self.entries.push(Retired { pin_key: icon.pin_key.clone(), image: icon.image.clone(), tip: icon.tip.clone(), callback: icon.callback, version: icon.version });
    }

    /// Fill only empty fields; live values always win.
    fn restore(&self, icon: &mut Icon) -> bool {
        let Some(old) = self.entries.iter().rev().find(|e| e.pin_key == icon.pin_key) else { return false };
        let mut changed = false;
        if icon.image.is_none() && old.image.is_some() {
            icon.image = old.image.clone();
            changed = true;
        }
        if icon.tip.is_empty() && !old.tip.is_empty() {
            icon.tip = old.tip.clone();
            changed = true;
        }
        if icon.callback == 0 && old.callback != 0 {
            icon.callback = old.callback;
            changed = true;
        }
        if icon.version == 0 && old.version != 0 {
            icon.version = old.version;
            changed = true;
        }
        changed
    }
}

/// `NIM_SETVERSION` can arrive before `NIM_ADD`. Keep it so the icon still speaks version 4.
#[derive(Default)]
struct PendingVersions {
    entries: Vec<PendingVersion>,
}
struct PendingVersion {
    guid: u128,
    hwnd: isize,
    uid: u32,
    version: u32,
}
const PENDING_VERSIONS_MAX: usize = 64;
impl PendingVersions {
    fn remember(&mut self, r: &Request) {
        let same = |e: &PendingVersion| {
            if r.guid != 0 {
                e.guid == r.guid
            } else {
                e.guid == 0 && e.hwnd == r.hwnd && e.uid == r.uid
            }
        };
        if let Some(e) = self.entries.iter_mut().find(|e| same(e)) {
            e.version = r.version;
            return;
        }
        if self.entries.len() >= PENDING_VERSIONS_MAX {
            self.entries.remove(0);
        }
        self.entries.push(PendingVersion { guid: if r.flags & NIF_GUID.0 != 0 && r.guid != 0 { r.guid } else { 0 }, hwnd: r.hwnd, uid: r.uid, version: r.version });
    }

    fn take(&mut self, icon: &Icon) -> Option<u32> {
        let at = self.entries.iter().position(|e| {
            if e.guid != 0 {
                e.guid == icon.guid
            } else {
                icon.guid == 0 && e.hwnd == icon.hwnd && e.uid == icon.uid
            }
        })?;
        Some(self.entries.remove(at).version)
    }
}

#[derive(Default)]
struct IconLedger {
    retired: RetiredCache,
    versions: PendingVersions,
}

/// An icon still without a picture after its request; ask its window outside the host borrow.
#[derive(Debug, Clone, PartialEq, Eq)]
struct FallbackIcon {
    pin_key: String,
    hwnd: isize,
}

#[derive(Debug, Default, PartialEq)]
struct Applied {
    changed: bool,
    fallback: Option<FallbackIcon>,
}

fn adoptable(r: &Request) -> bool {
    r.what == MODIFY && r.hwnd != 0 && r.flags & (NIF_MESSAGE.0 | NIF_ICON.0) == (NIF_MESSAGE.0 | NIF_ICON.0)
}

/// Apply a request. Returns whether the list changed, or `None` if there was no such icon.
fn apply(
    list: &mut Vec<Icon>,
    r: &Request,
    image: impl Fn(isize) -> Option<Pixels>,
    ledger: &mut IconLedger,
    removed: impl FnOnce(Icon),
) -> Option<Applied> {
    let by_guid = r.flags & NIF_GUID.0 != 0 && r.guid != 0;
    let guid = if by_guid { r.guid } else { 0 };
    let at =
        list.iter().position(|i| i.matches(guid, r.hwnd, r.uid)).or_else(|| (by_guid && r.hwnd != 0).then(|| list.iter().position(|i| i.seeded && i.guid == 0 && i.hwnd == r.hwnd && i.uid == r.uid)).flatten());
    match r.what {
        DELETE => at.map(|i| {
            let old = list.remove(i);
            ledger.retired.remember(&old);
            removed(old);
            Applied { changed: true, fallback: None }
        }),
        SETVERSION => match at {
            Some(i) => {
                let o = &mut list[i];
                if by_guid {
                    bind_guid(o, r, guid);
                }
                if r.hwnd != 0 {
                    (o.hwnd, o.uid) = (r.hwnd, r.uid);
                }
                let _ = ledger.versions.take(o);
                o.version = r.version;
                Some(Applied::default())
            }
            None => {
                ledger.versions.remember(r);
                None
            }
        },
        ADD | MODIFY => {
            if r.what == MODIFY && at.is_none() && !adoptable(r) {
                return None;
            }
            if at.is_none() && list.len() >= MAX_ICONS {
                return None;
            }
            let created = at.is_none();
            let i = at.unwrap_or_else(|| {
                list.push(Icon { hwnd: r.hwnd, uid: r.uid, guid, pin_key: pin_key(r, by_guid), ..Default::default() });
                list.len() - 1
            });
            let before = list[i].clone();
            let o = &mut list[i];
            if by_guid {
                bind_guid(o, r, guid);
            }
            o.seeded = false;
            // A program that names its icon by GUID may leave its window out of later requests.
            // Keep the one we know, or the icon is taken for dead and removed.
            if r.hwnd != 0 {
                (o.hwnd, o.uid) = (r.hwnd, r.uid);
            }
            if r.flags & NIF_MESSAGE.0 != 0 {
                o.callback = r.callback;
            }
            if r.flags & NIF_TIP.0 != 0 {
                o.tip = r.tip.clone();
            }
            if r.flags & NIF_ICON.0 != 0 && r.hicon != 0 {
                // No picture is one half of blinking, or a re-add without one: keep what we had.
                if let Some(p) = image(r.hicon) {
                    if o.image.as_deref() != Some(&p) {
                        o.image = Some(p.into());
                    }
                }
            }
            if r.flags & NIF_STATE.0 != 0 && r.mask & NIS_HIDDEN.0 != 0 {
                o.visibility = if r.state & NIS_HIDDEN.0 != 0 { Visibility::AppHidden } else { Visibility::Visible };
            }
            ledger.retired.restore(o);
            if o.version == 0 {
                if let Some(v) = ledger.versions.take(o) {
                    o.version = v;
                }
            }
            let fallback = (o.image.is_none() && r.flags & NIF_ICON.0 != 0 && o.hwnd != 0).then(|| FallbackIcon { pin_key: o.pin_key.clone(), hwnd: o.hwnd });
            Some(Applied { changed: before != list[i] || created, fallback })
        }
        _ => Some(Applied::default()),
    }
}

/// On TaskbarCreated some programs (e.g. Proton VPN) delete their icon before adding it
/// again. The delete can come to us and the add go to Explorer's new window.
#[derive(Default)]
struct Restart {
    bar: isize,
    wait: u8,
    removed: Vec<Removed>,
}
struct Removed {
    guid: u128,
    hwnd: isize,
    uid: u32,
    pid: u32,
}
impl Restart {
    fn remember(&mut self, i: &Icon, owner: impl Fn(isize) -> u32) {
        // A delete can precede the first tick of a restart. Ignore ordinary deletes
        // while the taskbar from the last tick is still alive.
        if !i.available() || (self.wait == 0 && owner(self.bar) != 0) {
            return;
        }
        let pid = owner(i.hwnd);
        if pid != 0 && pid != std::process::id() {
            self.removed.push(Removed { guid: i.guid, hwnd: i.hwnd, uid: i.uid, pid });
        }
    }

    /// Once the new taskbar has settled, ask only owners whose icons never came back.
    fn tick(&mut self, bar: isize, in_front: bool, icons: &[Icon], pid: impl Fn(isize) -> u32) -> Vec<isize> {
        if bar != self.bar {
            self.bar = bar;
            self.wait = 2;
            return vec![];
        }
        if self.wait == 0 {
            self.removed.clear();
            return vec![];
        }
        self.wait -= 1;
        if self.wait > 0 {
            return vec![];
        }
        let mut ask = vec![];
        for r in self.removed.drain(..) {
            if bar == 0 || !in_front || icons.iter().any(|i| i.matches(r.guid, r.hwnd, r.uid)) {
                continue;
            }
            if !ask.contains(&r.hwnd) && pid(r.hwnd) == r.pid {
                ask.push(r.hwnd);
            }
        }
        ask
    }
}

/// While Explorer's window is in front, icons go there and never reach us. Afterwards the programs without an
/// icon here are asked again. Only icons that can actually be listed count as present: a blank placeholder
/// must not silence the ask. Icons that are already here are refreshed separately after a raise.
fn without_icon(windows: impl IntoIterator<Item = isize>, icons: &[Icon], pid: impl Fn(isize) -> u32) -> Vec<isize> {
    let known: Vec<u32> = icons.iter().filter(|i| i.listed()).map(|i| pid(i.hwnd)).chain([std::process::id()]).collect();
    windows.into_iter().filter(|w| !known.contains(&pid(*w))).collect()
}

/// All windows that may own a tray icon, including message-only ones, without Explorer and ourselves.
fn owners(
    top: impl IntoIterator<Item = isize>,
    message_only: impl IntoIterator<Item = isize>,
    pid: impl Fn(isize) -> u32,
    shell: u32,
    ours: u32,
) -> Vec<isize> {
    let mut out = vec![];
    for w in top.into_iter().chain(message_only) {
        if out.contains(&w) {
            continue;
        }
        let p = pid(w);
        if p == 0 || p == shell || p == ours {
            continue;
        }
        out.push(w);
    }
    out
}

/// After Smooth regained precedence from Explorer, ask missing owners and refresh known callbacks once.
fn reask_after_raise(
    pending: Vec<isize>,
    missing: impl IntoIterator<Item = isize>,
    known: impl IntoIterator<Item = isize>,
    ours: u32,
    explorer: u32,
    pid: impl Fn(isize) -> u32,
) -> Vec<isize> {
    let mut out = pending;
    let mut push = |w: isize| {
        if !out.contains(&w) {
            out.push(w);
        }
    };
    for w in missing {
        push(w);
    }
    for w in known {
        let p = pid(w);
        if p != 0 && p != ours && p != explorer {
            push(w);
        }
    }
    out
}

const SEED_COOLDOWN: Duration = Duration::from_millis(1500);
const WM_APP_SEEDED: u32 = WM_APP + 1;

#[derive(Default)]
struct SeedGate {
    last_bar: isize,
    last_scan: Option<Instant>,
    pending: bool,
}

impl SeedGate {
    fn bar_changed(&self, bar: isize) -> bool {
        bar != 0 && bar != self.last_bar
    }

    /// True when a scan may start now. Otherwise the request is remembered and coalesced into
    /// one trailing scan, so a recovery request inside the cooldown is never silently lost.
    fn request(&mut self, now: Instant, bar: isize, force: bool) -> bool {
        let cooled = self.last_scan.is_none_or(|t| now.saturating_duration_since(t) >= SEED_COOLDOWN);
        if force || self.bar_changed(bar) || cooled {
            if bar != 0 {
                self.last_bar = bar;
            }
            self.last_scan = Some(now);
            self.pending = false;
            true
        } else {
            self.pending = true;
            false
        }
    }

    /// True once when a pending trailing scan has cooled down.
    fn take_due(&mut self, now: Instant) -> bool {
        if !self.pending {
            return false;
        }
        if self.last_scan.is_some_and(|t| now.saturating_duration_since(t) < SEED_COOLDOWN) {
            return false;
        }
        self.pending = false;
        self.last_scan = Some(now);
        true
    }
}

struct SeedJob {
    generation: u64,
    target: isize,
}

static SEED_GEN: AtomicU64 = AtomicU64::new(0);
static SEEDED: Mutex<Option<(u64, Vec<Icon>)>> = Mutex::new(None);
struct Host {
    icons: Vec<Icon>,
    ledger: IconLedger,
    post: Post<Event>,
    restart: Restart,
    seed_gate: SeedGate,
    seed_tx: Sender<SeedJob>,
}
impl Host {
    fn dispatch_seed(&mut self, target: HWND) {
        let generation = SEED_GEN.fetch_add(1, Relaxed) + 1;
        let _ = self.seed_tx.send(SeedJob { generation, target: id(target) });
    }

    fn request_seed(&mut self, target: HWND, bar: isize, force: bool) {
        if self.seed_gate.request(Instant::now(), bar, force) {
            self.dispatch_seed(target);
        }
    }

    fn seed_bar_changed(&self, bar: isize) -> bool {
        self.seed_gate.bar_changed(bar)
    }

    fn seed_tick(&mut self, target: HWND) {
        if self.seed_gate.take_due(Instant::now()) {
            self.dispatch_seed(target);
        }
    }
}
thread_local!(static HOST: RefCell<Option<Host>> = const { RefCell::new(None) });
static WINDOW: AtomicIsize = AtomicIsize::new(0);
static EXPLORER: AtomicIsize = AtomicIsize::new(0);
static EXPLORER_PID: AtomicU32 = AtomicU32::new(0);

fn is_tray_class(h: HWND) -> bool {
    let mut buf = [0u16; 32];
    let n = unsafe { GetClassNameW(h, &mut buf) } as usize;
    let name = String::from_utf16_lossy(&buf[..n]);
    name == "Shell_TrayWnd" || name == "Shell_SecondaryTrayWnd"
}

fn explorer() -> Option<HWND> {
    let cached = EXPLORER.load(Relaxed);
    let pid = EXPLORER_PID.load(Relaxed);
    if cached != 0 && pid != 0 && cached != WINDOW.load(Relaxed) {
        let h = hwnd(cached);
        if unsafe { IsWindow(Some(h)).as_bool() } && window_pid(cached) == pid && is_tray_class(h) {
            return Some(h);
        }
    }
    let found = crate::taskbar::explorer_bars().into_iter().next();
    let (fh, fpid) = found.map_or((0, 0), |h| (id(h), window_pid(id(h))));
    EXPLORER.store(fh, Relaxed);
    EXPLORER_PID.store(fpid, Relaxed);
    found
}
/// Explorer sends this to whichever window is called `Shell_TrayWnd` while it starts its taskbar.
/// Forwarded with `SendMessage`, Explorer runs the startup inside our synchronous send and
/// aborts; posted, Explorer handles it in its own loop, as it expects.
const START_TASKBAR: u32 = 0x574;
fn forward(m: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    let Some(h) = explorer() else { return LRESULT(0) };
    if m == START_TASKBAR {
        let _ = unsafe { PostMessageW(Some(h), m, w, l) };
        return LRESULT(0);
    }
    let mut out = 0usize;
    unsafe {
        SendMessageTimeoutW(h, m, w, l, SMTO_ABORTIFHUNG | SMTO_NOTIMEOUTIFNOTHUNG, 1500, Some(&mut out));
    }
    LRESULT(out as isize)
}

#[repr(C)]
#[derive(Clone, Copy)]
struct AppBarDataV2 {
    size: u32,
    hwnd: u32,
    callback: u32,
    edge: u32,
    rect: RECT,
    param: i64,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct AppBarMsg {
    data: AppBarDataV2,
    message: u32,
    _pad0: u32,
    shared: i64,
    source_pid: u32,
    _pad1: u32,
}

type FarProc = unsafe extern "system" fn() -> isize;
type ShAllocSharedFn = unsafe extern "system" fn(*const c_void, u32, u32) -> *mut c_void;
type ShLockSharedFn = unsafe extern "system" fn(*mut c_void, u32) -> *mut c_void;
type ShUnlockSharedFn = unsafe extern "system" fn(*mut c_void) -> BOOL;
type ShFreeSharedFn = unsafe extern "system" fn(*mut c_void, u32) -> BOOL;

struct ShShared {
    alloc: ShAllocSharedFn,
    lock: ShLockSharedFn,
    unlock: ShUnlockSharedFn,
    free: ShFreeSharedFn,
}

fn sh_shared() -> Option<&'static ShShared> {
    static API: OnceLock<Option<ShShared>> = OnceLock::new();
    API.get_or_init(|| unsafe {
        let m = LoadLibraryExW(w!("shlwapi.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32).ok()?;
        let alloc = std::mem::transmute::<FarProc, ShAllocSharedFn>(GetProcAddress(m, s!("SHAllocShared"))?);
        let lock = std::mem::transmute::<FarProc, ShLockSharedFn>(GetProcAddress(m, s!("SHLockShared"))?);
        let unlock = std::mem::transmute::<FarProc, ShUnlockSharedFn>(GetProcAddress(m, s!("SHUnlockShared"))?);
        let free = std::mem::transmute::<FarProc, ShFreeSharedFn>(GetProcAddress(m, s!("SHFreeShared"))?);
        Some(ShShared { alloc, lock, unlock, free })
    })
    .as_ref()
}

fn appbar_needs_remarshal(cb_data: u32, msg: &AppBarMsg) -> bool {
    cb_data as usize == size_of::<AppBarMsg>() && msg.data.size as usize == size_of::<AppBarDataV2>() && msg.shared != 0 && msg.source_pid != 0
}

/// `SHAppBarMessage` allocates its shared `APPBARDATA` block for whichever process owns the
/// topmost `Shell_TrayWnd` (us). Re-allocate it for Explorer's process before forwarding so
/// in-process, elevated, and third-party AppBar calls (`ABM_QUERYPOS`, `ABM_SETPOS`, etc.) all
/// succeed and receive Explorer's updated rectangle back.
unsafe fn forward_appbar(w: WPARAM, c: &COPYDATASTRUCT) -> LRESULT {
    let raw = || forward(WM_COPYDATA, w, LPARAM(c as *const _ as isize));
    if c.lpData.is_null() || c.cbData as usize != size_of::<AppBarMsg>() {
        return raw();
    }
    let mut msg = unsafe { std::ptr::read_unaligned(c.lpData as *const AppBarMsg) };
    if !appbar_needs_remarshal(c.cbData, &msg) {
        return raw();
    }
    let sender = if w.0 != 0 {
        w.0 as isize
    } else {
        msg.data.hwnd as isize
    };
    if sender == 0 || window_pid(sender) != msg.source_pid {
        return raw();
    }
    let (Some(eh), Some(sh)) = (explorer(), sh_shared()) else {
        return raw();
    };
    let mut explorer_pid = 0u32;
    unsafe { GetWindowThreadProcessId(eh, Some(&mut explorer_pid)) };
    if explorer_pid == 0 {
        return raw();
    }
    let old = unsafe { (sh.lock)(msg.shared as *mut c_void, msg.source_pid) };
    if old.is_null() {
        return raw();
    }
    let mut mbi = MEMORY_BASIC_INFORMATION::default();
    let queried = unsafe { VirtualQuery(Some(old), &mut mbi, size_of::<MEMORY_BASIC_INFORMATION>()) };
    let offset = (old as usize).saturating_sub(mbi.BaseAddress as usize);
    let writable = matches!(mbi.Protect, PAGE_READWRITE | PAGE_EXECUTE_READWRITE | PAGE_WRITECOPY | PAGE_EXECUTE_WRITECOPY);
    if queried == 0 || mbi.State != MEM_COMMIT || !writable || mbi.RegionSize.saturating_sub(offset) < size_of::<AppBarDataV2>() {
        unsafe {
            let _ = (sh.unlock)(old);
        }
        return raw();
    }
    let new_h = unsafe { (sh.alloc)(old, size_of::<AppBarDataV2>() as u32, explorer_pid) };
    if new_h.is_null() {
        unsafe {
            let _ = (sh.unlock)(old);
        }
        return raw();
    }
    msg.shared = new_h as isize as i64;
    msg.source_pid = explorer_pid;
    let fwd = COPYDATASTRUCT { dwData: c.dwData, cbData: size_of::<AppBarMsg>() as u32, lpData: &mut msg as *mut _ as *mut c_void };
    let mut out = 0usize;
    let sent = unsafe { SendMessageTimeoutW(eh, WM_COPYDATA, w, LPARAM(&fwd as *const _ as isize), SMTO_ABORTIFHUNG | SMTO_NOTIMEOUTIFNOTHUNG, 1500, Some(&mut out)) };
    if sent.0 != 0 {
        let back = unsafe { (sh.lock)(new_h, explorer_pid) };
        if !back.is_null() {
            unsafe {
                std::ptr::copy_nonoverlapping(back as *const u8, old as *mut u8, size_of::<AppBarDataV2>());
                let _ = (sh.unlock)(back);
            }
        }
    }
    unsafe {
        let _ = (sh.free)(new_h, explorer_pid);
        let _ = (sh.unlock)(old);
    }
    LRESULT(out as isize)
}

/// Programs look on the first taskbar for the window that keeps the list of tasks. Without it `ITaskbarList` refuses to
/// work at all, which some programs do not survive. Explorer still has one, and a new one whenever it starts again.
unsafe fn lend_tasks(h: HWND) -> isize {
    const NAME: PCWSTR = w!("TaskbandHWND");
    unsafe {
        let bar = explorer();
        let real = bar.map(|e| GetPropW(e, NAME)).unwrap_or_default();
        if real != GetPropW(h, NAME) {
            let _ = if real.is_invalid() { RemovePropW(h, NAME).map(|_| ()) } else { SetPropW(h, NAME, Some(real)) };
        }
        bar.map_or(0, id)
    }
}

const RAISE: usize = 1;

/// Seed icons that already live in Explorer's notification-area toolbars (main + overflow)
/// so programs that never answer `TaskbarCreated` or only send `NIM_MODIFY` still appear.
#[cfg(target_pointer_width = "64")]
#[repr(C)]
#[derive(Clone, Copy)]
struct TbButton64 {
    _i_bitmap: i32,
    id_command: i32,
    fs_state: u8,
    _fs_style: u8,
    _reserved: [u8; 6],
    dw_data: usize,
    i_string: isize,
}

#[cfg(target_pointer_width = "64")]
#[repr(C)]
#[derive(Clone, Copy)]
struct ExplorerTrayData {
    hwnd: usize,
    uid: u32,
    callback: u32,
    _reserved0: u32,
    _reserved1: u32,
    hicon: usize,
}

#[cfg(target_pointer_width = "64")]
const TB_GETBUTTON_MSG: u32 = 0x0417;
#[cfg(target_pointer_width = "64")]
const TB_BUTTONCOUNT_MSG: u32 = 0x0418;
#[cfg(target_pointer_width = "64")]
const TB_GETBUTTONTEXTW_MSG: u32 = 0x044B;
#[cfg(target_pointer_width = "64")]
const TBSTATE_HIDDEN_FLAG: u8 = 0x08;

#[cfg(target_pointer_width = "64")]
fn read_explorer_toolbar(tb: HWND, exe_cache: &mut HashMap<u32, Option<String>>) -> Vec<Icon> {
    use windows::Win32::System::Diagnostics::Debug::ReadProcessMemory;
    use windows::Win32::System::Memory::{VirtualAllocEx, VirtualFreeEx, MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_READWRITE};
    use windows::Win32::System::Threading::{OpenProcess, PROCESS_VM_OPERATION, PROCESS_VM_READ};

    const TEXT_OFFSET: usize = 64;
    const TEXT_MAX_CHARS: usize = 512;

    let mut out = vec![];
    unsafe {
        let mut count_raw = 0usize;
        if SendMessageTimeoutW(tb, TB_BUTTONCOUNT_MSG, WPARAM(0), LPARAM(0), SMTO_ABORTIFHUNG, 1000, Some(&mut count_raw)).0 == 0 {
            return out;
        }
        let count = count_raw.min(256);
        if count == 0 {
            return out;
        }
        let mut pid = 0u32;
        GetWindowThreadProcessId(tb, Some(&mut pid));
        if pid == 0 {
            return out;
        }
        let Ok(proc_h) = OpenProcess(PROCESS_VM_READ | PROCESS_VM_OPERATION, false, pid) else {
            return out;
        };
        let remote = VirtualAllocEx(proc_h, None, 4096, MEM_COMMIT | MEM_RESERVE, PAGE_READWRITE);
        if remote.is_null() {
            let _ = CloseHandle(proc_h);
            return out;
        }
        let remote_text = (remote as *mut u8).add(TEXT_OFFSET) as *mut c_void;
        let mut buf = [0u16; TEXT_MAX_CHARS];

        for idx in 0..count {
            let mut res = 0usize;
            if SendMessageTimeoutW(tb, TB_GETBUTTON_MSG, WPARAM(idx), LPARAM(remote as isize), SMTO_ABORTIFHUNG, 500, Some(&mut res)).0 == 0 || res == 0 {
                continue;
            }
            let mut btn = std::mem::MaybeUninit::<TbButton64>::zeroed();
            let mut read = 0usize;
            if ReadProcessMemory(proc_h, remote, btn.as_mut_ptr() as *mut c_void, size_of::<TbButton64>(), Some(&mut read)).is_err() || read < size_of::<TbButton64>() {
                continue;
            }
            let btn = btn.assume_init();
            if btn.dw_data == 0 {
                continue;
            }
            let mut td = std::mem::MaybeUninit::<ExplorerTrayData>::zeroed();
            if ReadProcessMemory(proc_h, btn.dw_data as *const c_void, td.as_mut_ptr() as *mut c_void, size_of::<ExplorerTrayData>(), Some(&mut read)).is_err() || read < size_of::<ExplorerTrayData>()
            {
                continue;
            }
            let td = td.assume_init();
            if td.hwnd == 0 {
                continue;
            }
            let owner = hwnd(td.hwnd as isize);
            if !IsWindow(Some(owner)).as_bool() {
                continue;
            }
            let owner_pid = window_pid(td.hwnd as isize);
            if owner_pid == 0 || owner_pid == pid || owner_pid == std::process::id() {
                // Skip dead owners, Explorer's own system icons (volume/network/battery), and ourselves.
                continue;
            }
            let mut tip = String::new();
            let mut tlen_raw = 0usize;
            if SendMessageTimeoutW(tb, TB_GETBUTTONTEXTW_MSG, WPARAM(btn.id_command as usize), LPARAM(remote_text as isize), SMTO_ABORTIFHUNG, 250, Some(&mut tlen_raw)).0 != 0 {
                let tlen = tlen_raw as isize;
                if tlen > 0 {
                    let chars = (tlen as usize).min(TEXT_MAX_CHARS);
                    buf[..chars].fill(0);
                    if ReadProcessMemory(proc_h, remote_text, buf.as_mut_ptr() as *mut c_void, chars * 2, Some(&mut read)).is_ok() && read >= 2 {
                        tip = text(&buf[..(read / 2).min(chars)]);
                    }
                }
            }
            if tip.is_empty() && btn.i_string > 0x10000 {
                // Explorer stores notification tooltips as remote UTF-16 pointers in iString.
                for chars in [256usize, 64] {
                    buf[..chars].fill(0);
                    if ReadProcessMemory(proc_h, btn.i_string as *const c_void, buf.as_mut_ptr() as *mut c_void, chars * 2, Some(&mut read)).is_ok() && read >= 2 {
                        tip = text(&buf[..(read / 2).min(chars)]);
                        break;
                    }
                }
            }
            let img = if td.hicon != 0 { image::from_hicon(HICON(td.hicon as _)).map(std::sync::Arc::new) } else { None };
            let exe = exe_cache.entry(owner_pid).or_insert_with(|| crate::util::process_path(owner_pid));
            let pk = match exe.as_deref() {
                Some(path) => format!("app:{}:{}", crate::util::file_stem(path).to_lowercase(), td.uid),
                None => class_pin_key(owner, td.uid),
            };
            out.push(Icon {
                hwnd: td.hwnd as isize,
                uid: td.uid,
                guid: 0,
                pin_key: pk,
                legacy_pin_key: None,
                seeded: true,
                tip,
                image: img,
                visibility: if btn.fs_state & TBSTATE_HIDDEN_FLAG != 0 { Visibility::Overflow } else { Visibility::Visible },
                callback: td.callback,
                version: 0,
            });
        }

        let _ = VirtualFreeEx(proc_h, remote, 0, MEM_RELEASE);
        let _ = CloseHandle(proc_h);
    }
    out
}

#[cfg(not(target_pointer_width = "64"))]
fn read_explorer_toolbar(_tb: HWND, _exe_cache: &mut HashMap<u32, Option<String>>) -> Vec<Icon> {
    vec![]
}

fn dedup_seeded(out: &mut Vec<Icon>, icon: Icon) {
    if let Some(existing) = out.iter_mut().find(|e| e.hwnd == icon.hwnd && e.uid == icon.uid) {
        // An icon visible in either toolbar (main or overflow) must stay visible.
        existing.visibility = if existing.visibility == Visibility::Visible || icon.visibility == Visibility::Visible { Visibility::Visible } else { Visibility::Overflow };
        if existing.image.is_none() && icon.image.is_some() {
            existing.image = icon.image;
        }
        if existing.tip.is_empty() && !icon.tip.is_empty() {
            existing.tip = icon.tip;
        }
        if existing.callback == 0 && icon.callback != 0 {
            existing.callback = icon.callback;
        }
    } else {
        out.push(icon);
    }
}

fn read_explorer_icons() -> Vec<Icon> {
    let mut out = vec![];
    let mut toolbars = vec![];
    let mut exe_cache = HashMap::new();
    unsafe {
        if let Some(ex) = explorer() {
            if let Ok(notify) = FindWindowExW(Some(ex), None, w!("TrayNotifyWnd"), None) {
                if let Ok(pager) = FindWindowExW(Some(notify), None, w!("SysPager"), None) {
                    if let Ok(tb) = FindWindowExW(Some(pager), None, w!("ToolbarWindow32"), None) {
                        toolbars.push(tb);
                    }
                }
            }
        }
        if let Ok(ov) = FindWindowW(w!("NotifyIconOverflowWindow"), None) {
            if let Ok(tb) = FindWindowExW(Some(ov), None, w!("ToolbarWindow32"), None) {
                toolbars.push(tb);
            }
        }
    }
    for tb in toolbars {
        for icon in read_explorer_toolbar(tb, &mut exe_cache) {
            dedup_seeded(&mut out, icon);
        }
    }
    out
}

fn merge_seeded(list: &mut Vec<Icon>, seeded: Vec<Icon>) -> bool {
    let mut changed = false;
    for icon in seeded {
        if let Some(existing) = list.iter_mut().find(|e| e.hwnd == icon.hwnd && e.uid == icon.uid) {
            if existing.image.is_none() && icon.image.is_some() {
                existing.image = icon.image.clone();
                changed = true;
            }
            if existing.tip.is_empty() && !icon.tip.is_empty() {
                existing.tip = icon.tip.clone();
                changed = true;
            }
            if existing.callback == 0 && icon.callback != 0 {
                existing.callback = icon.callback;
            }
            if existing.seeded {
                if existing.visibility != icon.visibility {
                    existing.visibility = icon.visibility;
                    changed = true;
                }
                if icon.image.is_some() && existing.image.as_deref() != icon.image.as_deref() {
                    existing.image = icon.image;
                    changed = true;
                }
                if !icon.tip.is_empty() && existing.tip != icon.tip {
                    existing.tip = icon.tip;
                    changed = true;
                }
            } else if existing.visibility == Visibility::AppHidden && icon.visibility == Visibility::Visible {
                // The program's unhide (or re-add) was missed while Explorer was in front.
                // Explorer showing the icon now repairs the stale live hidden state.
                existing.visibility = Visibility::Visible;
                changed = true;
            }
        } else {
            list.push(icon);
            changed = true;
        }
    }
    changed
}

unsafe extern "system" fn proc(h: HWND, m: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    unsafe {
        match m {
            WM_COPYDATA => {
                let c = &*(l.0 as *const COPYDATASTRUCT);
                if c.dwData == 3 && !c.lpData.is_null() {
                    let bytes = std::slice::from_raw_parts(c.lpData as *const u8, c.cbData as usize);
                    if let Some(at) = CLICKED.lock().unwrap().as_ref().and_then(|i| whereabouts(bytes, i)) {
                        return LRESULT(at);
                    }
                }
                let through = if c.dwData == 0 { forward_appbar(w, c) } else { forward(m, w, l) };
                if c.dwData != 1 || c.lpData.is_null() {
                    return through;
                }
                let bytes = std::slice::from_raw_parts(c.lpData as *const u8, c.cbData as usize);
                let Some(r) = parse(bytes) else { return through };
                let mut ok = through;
                let mut events = vec![];
                let mut fallback = None;
                HOST.with_borrow_mut(|host| {
                    let Some(host) = host else { return };
                    let result = {
                        let Host { icons, ledger, restart, .. } = &mut *host;
                        apply(icons, &r, |i| image::from_hicon(HICON(i as _)), ledger, |i| restart.remember(&i, window_pid))
                    };
                    match result {
                        Some(a) => {
                            ok = LRESULT(1);
                            fallback = a.fallback;
                            if a.changed {
                                events.push((host.post.clone(), Event::Icons(host.icons.clone())));
                            }
                        }
                        None => {
                            // Explorer's answer stays: an unknown icon must not be told FALSE.
                            if matches!(r.what, MODIFY | DELETE | SETVERSION) {
                                host.request_seed(h, 0, false);
                            }
                        }
                    }
                    if r.what <= MODIFY && r.flags & NIF_INFO.0 != 0 && !r.info.is_empty() {
                        events.push((host.post.clone(), Event::Balloon { hwnd: r.hwnd, title: r.title.clone(), body: r.info.clone() }));
                    }
                });
                if let Some(fb) = fallback {
                    if let Some(p) = crate::wins::icon(fb.hwnd) {
                        let found = HOST.with_borrow_mut(|host| {
                            let host = host.as_mut()?;
                            let icon = host.icons.iter_mut().find(|i| i.pin_key == fb.pin_key && i.image.is_none())?;
                            icon.image = Some(std::sync::Arc::new(p));
                            Some((host.post.clone(), host.icons.clone()))
                        });
                        if let Some((p, icons)) = found {
                            p(Event::Icons(icons));
                        }
                    }
                }
                for (p, e) in events {
                    p(e);
                }
                ok
            }
            WM_APP_SEEDED => {
                let Some((generation, seeded)) = SEEDED.lock().unwrap().take() else { return LRESULT(0) };
                if generation != SEED_GEN.load(Relaxed) {
                    return LRESULT(0);
                }
                let ev = HOST.with_borrow_mut(|host| {
                    let host = host.as_mut()?;
                    merge_seeded(&mut host.icons, seeded).then(|| (host.post.clone(), host.icons.clone()))
                });
                if let Some((p, i)) = ev {
                    p(Event::Icons(i));
                }
                LRESULT(0)
            }
            WM_TIMER => {
                let bar = lend_tasks(h);
                // Explorer raises its own window now and then; whoever is in front gets the icons.
                let mut first = FindWindowW(w!("Shell_TrayWnd"), None).ok();
                let mut back = false;
                if first.is_some_and(|f| f != h) {
                    let _ = SetWindowPos(h, Some(HWND_TOPMOST), 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE);
                    first = FindWindowW(w!("Shell_TrayWnd"), None).ok();
                    back = first == Some(h);
                }
                let mut ask = vec![];
                let changed = HOST.with_borrow_mut(|host| {
                    let host = host.as_mut()?;
                    let n = host.icons.len();
                    host.icons.retain(|i| IsWindow(Some(hwnd(i.hwnd))).as_bool());
                    ask = host.restart.tick(bar, first == Some(h), &host.icons, window_pid);
                    if back {
                        let all = owners(crate::wins::all().into_iter().map(id), crate::wins::message_only().into_iter().map(id), window_pid, window_pid(bar), std::process::id());
                        let missing = without_icon(all, &host.icons, window_pid);
                        ask = reask_after_raise(std::mem::take(&mut ask), missing, host.icons.iter().filter(|i| i.listed()).map(|i| i.hwnd), std::process::id(), window_pid(bar), window_pid);
                        host.request_seed(h, bar, false);
                    } else if host.seed_bar_changed(bar) {
                        host.request_seed(h, bar, true);
                    } else if !ask.is_empty() {
                        host.request_seed(h, bar, false);
                    }
                    host.seed_tick(h);
                    (n != host.icons.len()).then(|| (host.post.clone(), host.icons.clone()))
                });
                if let Some((p, i)) = changed {
                    p(Event::Icons(i));
                }
                for owner in ask {
                    let _ = PostMessageW(Some(hwnd(owner)), RegisterWindowMessageW(w!("TaskbarCreated")), WPARAM(0), LPARAM(0));
                }
                LRESULT(0)
            }
            WM_CLOSE => {
                let _ = DestroyWindow(h);
                LRESULT(0)
            }
            WM_DESTROY => {
                HOST.set(None);
                let _ = RemovePropW(h, w!("TaskbandHWND"));
                PostQuitMessage(0);
                LRESULT(0)
            }
            // Everything else that programs ask of the taskbar goes to the real one.
            _ if m >= WM_USER => forward(m, w, l),
            _ => DefWindowProcW(h, m, w, l),
        }
    }
}

/// Start collecting icons. Programs are asked to send theirs again.
pub fn start(post: Post<Event>) {
    if WINDOW.load(Relaxed) != 0 {
        return;
    }
    crate::util::thread("tray", move || unsafe {
        let Ok(hi) = GetModuleHandleW(None) else { return };
        let wc = WNDCLASSW { lpfnWndProc: Some(proc), hInstance: hi.into(), lpszClassName: w!("Shell_TrayWnd"), ..Default::default() };
        RegisterClassW(&wc);
        let (seed_tx, seed_rx) = mpsc::channel::<SeedJob>();
        crate::util::thread("tray-seed", move || {
            while let Ok(mut job) = seed_rx.recv() {
                while let Ok(newer) = seed_rx.try_recv() {
                    job = newer;
                }
                let icons = read_explorer_icons();
                if job.generation == SEED_GEN.load(Relaxed) {
                    *SEEDED.lock().unwrap() = Some((job.generation, icons));
                    let _ = PostMessageW(Some(hwnd(job.target)), WM_APP_SEEDED, WPARAM(0), LPARAM(0));
                }
            }
        });
        HOST.set(Some(Host { icons: vec![], ledger: IconLedger::default(), post, restart: Restart::default(), seed_gate: SeedGate::default(), seed_tx }));
        let Ok(h) = CreateWindowExW(WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE, w!("Shell_TrayWnd"), None, WS_POPUP, 0, 0, 0, 0, None, None, Some(hi.into()), None) else { return };
        // Programs look for the notification area inside.
        let _ = CreateWindowExW(Default::default(), w!("Static"), None, WS_CHILD, 0, 0, 0, 0, Some(h), None, Some(hi.into()), None);
        // Programs running as administrator are allowed to talk to us, and so are the ones below.
        let _ = ChangeWindowMessageFilterEx(h, WM_COPYDATA, MSGFLT_ALLOW, None);
        let bar = lend_tasks(h);
        HOST.with_borrow_mut(|host| {
            let Some(host) = host.as_mut() else { return };
            host.restart.bar = bar;
            host.request_seed(h, bar, true);
        });
        let _ = SetWindowPos(h, Some(HWND_TOPMOST), 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE);
        WINDOW.store(id(h), Relaxed);
        SetTimer(Some(h), RAISE, 2000, None);
        let _ = SendNotifyMessageW(HWND_BROADCAST, RegisterWindowMessageW(w!("TaskbarCreated")), WPARAM(0), LPARAM(0));
        let mut m = MSG::default();
        while GetMessageW(&mut m, None, 0, 0).as_bool() {
            DispatchMessageW(&m);
        }
        WINDOW.store(0, Relaxed);
        HOST.set(None);
        let _ = UnregisterClassW(w!("Shell_TrayWnd"), Some(hi.into()));
    });
}
pub fn stop() {
    let h = WINDOW.load(Relaxed);
    if h != 0 {
        unsafe {
            let _ = PostMessageW(Some(hwnd(h)), WM_CLOSE, WPARAM(0), LPARAM(0));
        }
        for _ in 0..100 {
            if WINDOW.load(Relaxed) == 0 {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Click {
    Left,
    /// The second click; the first was already sent.
    Double,
    Right,
    Middle,
}

/// Tell the icon's owner it was clicked at a point on screen. `place`: where the icon itself is.
pub fn click(i: &Icon, c: Click, x: i32, y: i32, place: RECT) {
    unsafe {
        if i.callback == 0 || !IsWindow(Some(hwnd(i.hwnd))).as_bool() {
            return;
        }
        *CLICKED.lock().unwrap() = Some(Clicked { hwnd: i.hwnd, uid: i.uid, guid: i.guid, place });
        let mut pid = 0;
        GetWindowThreadProcessId(hwnd(i.hwnd), Some(&mut pid));
        let _ = AllowSetForegroundWindow(pid);
        let modern = i.version >= 4;
        let send = |msg: u32| {
            let (w, l) = if modern { (((y as u16 as usize) << 16) | x as u16 as usize, ((i.uid << 16) | msg) as isize) } else { (i.uid as usize, msg as isize) };
            let _ = SendNotifyMessageW(hwnd(i.hwnd), i.callback, WPARAM(w), LPARAM(l));
        };
        send(WM_MOUSEMOVE);
        match c {
            Click::Left => {
                send(WM_LBUTTONDOWN);
                send(WM_LBUTTONUP);
                if i.version >= 3 {
                    send(NIN_SELECT);
                }
            }
            Click::Double => {
                send(WM_LBUTTONDBLCLK);
                send(WM_LBUTTONUP);
            }
            Click::Right => {
                send(WM_RBUTTONDOWN);
                send(WM_RBUTTONUP);
                if i.version >= 3 {
                    send(WM_CONTEXTMENU);
                }
            }
            Click::Middle => {
                send(WM_MBUTTONDOWN);
                send(WM_MBUTTONUP);
            }
        }
    }
}
fn window_pid(w: isize) -> u32 {
    crate::wins::pid(hwnd(w))
}
pub fn owner_pid(i: &Icon) -> u32 {
    window_pid(i.hwnd)
}
pub fn double_click_time() -> std::time::Duration {
    std::time::Duration::from_millis(unsafe { GetDoubleClickTime() } as u64)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn wire(what: u32, uid: u32, flags: u32, tip: &str) -> Vec<u8> {
        let mut b = vec![0u8; 8 + 956];
        let mut put = |at: usize, v: u32| b[at..at + 4].copy_from_slice(&v.to_le_bytes());
        put(0, 0x3475_3423);
        put(4, what);
        put(8 + 4, 0xFFFF_FF00);
        put(8 + 8, uid);
        put(8 + 12, flags);
        put(8 + 16, 1234);
        for (i, u) in tip.encode_utf16().enumerate() {
            b[8 + 24 + i * 2..][..2].copy_from_slice(&u.to_le_bytes());
        }
        b
    }
    fn changed(o: Option<Applied>) -> Option<bool> {
        o.map(|a| a.changed)
    }
    fn go(list: &mut Vec<Icon>, r: &Request, image: impl Fn(isize) -> Option<Pixels>, ledger: &mut IconLedger, removed: impl FnOnce(Icon)) -> Option<bool> {
        changed(apply(list, r, image, ledger, removed))
    }
    #[test]
    fn life_of_an_icon() {
        let mut l = vec![];
        let mut ledger = IconLedger::default();
        let mut go = |l: &mut Vec<Icon>, b: Vec<u8>| changed(apply(l, &parse(&b).unwrap(), |_| None, &mut ledger, drop));
        assert_eq!(go(&mut l, wire(MODIFY, 7, 5, "x")), None, "changing an unknown icon fails");
        assert_eq!(go(&mut l, wire(ADD, 7, 5, "Zażółć")), Some(true));
        assert_eq!((l[0].tip.as_str(), l[0].hwnd, l[0].callback), ("Zażółć", -256, 1234));
        assert_eq!(go(&mut l, wire(MODIFY, 7, 4, "Zażółć")), Some(false), "same tip, nothing to redraw");
        assert_eq!(go(&mut l, wire(DELETE, 7, 0, "")), Some(true));
        assert!(l.is_empty());
    }
    /// As Proton VPN does it: the window comes with the icon and is left out afterwards.
    #[test]
    fn an_icon_named_by_guid_keeps_its_window() {
        let named = |what: u32, window: u32, state: u32| {
            let mut b = wire(what, 0, NIF_GUID.0 | NIF_STATE.0, "");
            let mut put = |at: usize, v: u32| b[8 + at..][..4].copy_from_slice(&v.to_le_bytes());
            put(4, window);
            put(280, state);
            put(284, NIS_HIDDEN.0);
            put(936, 0x5048_7227);
            b
        };
        let mut l = vec![];
        let mut ledger = IconLedger::default();
        let mut go = |l: &mut Vec<Icon>, b: Vec<u8>| changed(apply(l, &parse(&b).unwrap(), |_| None, &mut ledger, drop));
        assert_eq!(go(&mut l, named(ADD, 67296, NIS_HIDDEN.0)), Some(true));
        let key = l[0].pin_key.clone();
        assert_eq!(go(&mut l, named(MODIFY, 0, 0)), Some(true), "it comes out of hiding");
        assert_eq!((l.len(), l[0].hwnd, l[0].visibility), (1, 67296, Visibility::Visible));
        go(&mut l, named(DELETE, 67296, 0));
        go(&mut l, named(ADD, 72951, 0));
        assert_eq!(l[0].pin_key, key);
    }
    #[test]
    fn ask_once_for_an_icon_that_went_to_explorer() {
        let mut restart = Restart { bar: 10, ..Default::default() };
        let owner = |h| if h == 42 { 7 } else { 0 };
        let icon = Icon { hwnd: 42, guid: 123, image: Some(Pixels { w: 1, h: 1, bgra: vec![0; 4] }.into()), ..Default::default() };
        let mut list = vec![icon.clone()];
        let mut delete = parse(&wire(DELETE, 0, NIF_GUID.0, "")).unwrap();
        delete.hwnd = 0;
        delete.guid = 123;
        // The old bar is gone, but we haven't had a timer tick yet.
        let mut ledger = IconLedger::default();
        assert_eq!(go(&mut list, &delete, |_| None, &mut ledger, |i| restart.remember(&i, owner)), Some(true));
        assert!(list.is_empty());
        assert_eq!(restart.removed.len(), 1);
        assert!(restart.tick(0, true, &list, owner).is_empty());
        assert!(restart.tick(0, true, &list, owner).is_empty());
        assert!(restart.tick(11, false, &list, owner).is_empty());
        restart.remember(&Icon { guid: 456, ..icon }, owner);
        assert!(restart.tick(12, false, &list, owner).is_empty());
        assert!(restart.tick(12, true, &list, owner).is_empty());
        assert_eq!(restart.tick(12, true, &list, owner), [42], "one message even for two icons");
        assert!(restart.tick(12, true, &list, owner).is_empty());
    }
    #[test]
    fn ask_again_only_who_has_no_icon() {
        // Two windows each of a program whose icon came and one whose icon did not, and one of our own.
        let owner = |h| match h {
            1 | 2 => 7,
            3 | 4 => 8,
            _ => std::process::id(),
        };
        let img = std::sync::Arc::new(Pixels { w: 1, h: 1, bgra: vec![255; 4] });
        let icon = Icon { hwnd: 2, image: Some(img.clone()), ..Default::default() };
        assert_eq!(without_icon(1..=5, std::slice::from_ref(&icon), owner), [3, 4]);
        // A hidden but listable icon still counts; a blank placeholder must not silence the ask.
        let hidden = Icon { hwnd: 2, visibility: Visibility::AppHidden, image: Some(img), ..Default::default() };
        assert_eq!(without_icon(1..=5, &[hidden], owner), [3, 4]);
        let blank = Icon { hwnd: 2, ..Default::default() };
        assert_eq!(without_icon(1..=5, &[blank], owner), [1, 2, 3, 4]);
        assert_eq!(without_icon(1..=5, &[], owner), [1, 2, 3, 4]);
    }
    #[test]
    fn message_only_owners_are_merged_deduped_and_exclude_shell_and_self() {
        let pid = |h: isize| match h {
            1 | 2 => 7,
            3 => 8,
            4 => 9,
            5 => 10,
            _ => 0,
        };
        let own = 9;
        let shell = 10;
        assert_eq!(owners([1, 2, 3, 4], [2, 5, 6], pid, shell, own), [1, 2, 3]);
        assert!(owners([], [], pid, shell, own).is_empty());
    }
    #[test]
    fn raising_after_explorer_reasks_known_callbacks_without_duplicates() {
        let own = 100;
        let explorer = 200;
        let pid = |h: isize| match h {
            42 | 43 => 7,
            50 => 8,
            60 => own,
            70 => explorer,
            _ => 0,
        };
        let ask = reask_after_raise(vec![43, 10], [10, 50], [42, 42, 43, 60, 70, 99], own, explorer, pid);
        assert_eq!(ask, [43, 10, 50, 42], "known callbacks are added once, own/explorer/unknown skipped");
    }
    #[test]
    fn skip_normal_deletes_returned_icons_and_reused_windows() {
        let mut restart = Restart { bar: 10, ..Default::default() };
        let icon = Icon { hwnd: 42, guid: 123, image: Some(Pixels { w: 1, h: 1, bgra: vec![0; 4] }.into()), ..Default::default() };
        restart.remember(&icon, |_| 7);
        assert!(restart.removed.is_empty(), "old taskbar still alive");
        let owner = |h| if h == 10 { 0 } else { 7 };
        restart.remember(&icon, owner);
        restart.remember(&Icon { hwnd: 43, guid: 0, ..icon.clone() }, owner);
        assert_eq!(restart.removed.len(), 2);
        let list = [Icon { hwnd: 44, ..icon }];
        for _ in 0..3 {
            assert!(restart.tick(11, true, &list, |h| if h == 43 { 8 } else { 7 }).is_empty());
        }
        assert!(restart.removed.is_empty());
    }
    #[test]
    fn a_program_learns_where_its_icon_was_clicked() {
        let ask = |what: u32, window: u32, uid: u32, guid: u128| {
            let mut b: Vec<u8> = [0x3475_3423, what, 40, 0, window, uid].iter().flat_map(|v: &u32| v.to_le_bytes()).collect();
            b.extend(guid.to_le_bytes());
            b
        };
        // On a screen to the left of the main one.
        let mut i = Clicked { hwnd: -256, uid: 7, guid: 0, place: RECT { left: -300, top: 1030, right: -268, bottom: 1062 } };
        let pair = |v: Option<isize>| v.map(|v| (v as i16, (v >> 16) as i16));
        assert_eq!(pair(whereabouts(&ask(1, 0xFFFF_FF00, 7, 0), &i)), Some((-300, 1030)));
        assert_eq!(pair(whereabouts(&ask(2, 0xFFFF_FF00, 7, 0), &i)), Some((32, 32)), "the size and not the other corner");
        assert_eq!(whereabouts(&ask(1, 0xFFFF_FF00, 8, 0), &i), None, "another icon");
        assert_eq!(whereabouts(&ask(1, 0, 0, 5), &i), None);
        i.guid = 5;
        assert_eq!(pair(whereabouts(&ask(1, 0, 0, 5), &i)), Some((-300, 1030)));
        assert_eq!(whereabouts(&ask(1, 0, 0, 5)[..30], &i), None);
        assert_eq!(whereabouts(&[], &i), None);
    }
    #[test]
    fn rubbish_is_refused() {
        assert_eq!(parse(&[]), None);
        assert_eq!(parse(&[1; 40]), None);
        assert!(parse(&wire(ADD, 1, 0, "a")[..40]).is_some_and(|r| r.tip.is_empty()));
    }
    #[test]
    fn appbar_wire_layout_matches_windows() {
        assert_eq!(size_of::<AppBarDataV2>(), 40);
        assert_eq!(size_of::<AppBarMsg>(), 64);
        assert_eq!(std::mem::offset_of!(AppBarDataV2, rect), 16);
        assert_eq!(std::mem::offset_of!(AppBarMsg, message), 40);
        assert_eq!(std::mem::offset_of!(AppBarMsg, shared), 48);
        assert_eq!(std::mem::offset_of!(AppBarMsg, source_pid), 56);
        let mut msg =
            AppBarMsg { data: AppBarDataV2 { size: 40, hwnd: 1, callback: 0, edge: 3, rect: RECT::default(), param: 0 }, message: ABM_SETPOS, _pad0: 0, shared: 0x1234, source_pid: 42, _pad1: 0 };
        assert!(appbar_needs_remarshal(64, &msg));
        assert!(!appbar_needs_remarshal(32, &msg));
        msg.shared = 0;
        assert!(!appbar_needs_remarshal(64, &msg));
        msg.shared = 0x1234;
        msg.data.size = 48;
        assert!(!appbar_needs_remarshal(64, &msg));
    }
    #[test]
    fn seeded_icon_survives_guid_bind_setversion_and_delete() {
        let mut list = vec![Icon { hwnd: 500, uid: 7, guid: 0, pin_key: "app:chat:7".into(), seeded: true, tip: "Chat".into(), ..Default::default() }];
        let req = |what: u32, flags: u32, version: u32| {
            let mut b = wire(what, 7, NIF_GUID.0 | flags, "Chat 2");
            let mut put = |at: usize, v: u32| b[8 + at..][..4].copy_from_slice(&v.to_le_bytes());
            put(4, 500);
            put(800, version);
            put(936, 0xABCD_1234);
            parse(&b).unwrap()
        };
        let mut ledger = IconLedger::default();
        // SETVERSION attaches GUID while preserving the prior seeded key.
        assert_eq!(go(&mut list, &req(SETVERSION, 0, 4), |_| None, &mut ledger, drop), Some(false));
        assert_eq!((list[0].guid, list[0].version), (0xABCD_1234, 4));
        assert!(list[0].matches_pin("app:chat:7"));
        assert!(list[0].matches_pin(&list[0].pin_key));
        assert_eq!(list[0].effective_pin_key(&["app:chat:7".into()]), "app:chat:7");
        assert_eq!(list[0].effective_pin_key(&[]), list[0].pin_key.as_str());
        // Follow-up MODIFY without hwnd now matches by bound GUID.
        let mut no_hwnd = req(MODIFY, NIF_TIP.0, 0);
        no_hwnd.hwnd = 0;
        assert_eq!(go(&mut list, &no_hwnd, |_| None, &mut ledger, drop), Some(true));
        assert_eq!(list[0].tip, "Chat 2");
        assert!(!list[0].seeded);
        // DELETE with GUID and hwnd removes the icon cleanly.
        assert_eq!(go(&mut list, &req(DELETE, 0, 0), |_| None, &mut ledger, drop), Some(true));
        assert!(list.is_empty());
    }
    #[test]
    fn dedup_and_merge_seeded_fill_missing_and_prefer_visible() {
        let img = std::sync::Arc::new(Pixels { w: 1, h: 1, bgra: vec![1, 2, 3, 4] });
        let mut deduped = vec![];
        dedup_seeded(&mut deduped, Icon { hwnd: 10, uid: 1, seeded: true, visibility: Visibility::Overflow, ..Default::default() });
        dedup_seeded(&mut deduped, Icon { hwnd: 10, uid: 1, seeded: true, visibility: Visibility::Visible, tip: "App".into(), image: Some(img.clone()), callback: 99, ..Default::default() });
        assert_eq!(deduped.len(), 1);
        assert_eq!(deduped[0].visibility, Visibility::Visible);
        assert_eq!((deduped[0].tip.as_str(), deduped[0].callback, deduped[0].image.is_some()), ("App", 99, true));

        // merge_seeded fills missing fields on live icons without clobbering existing live state.
        // A stale live AppHidden is repaired when Explorer currently shows the icon; an Overflow
        // snapshot cannot tell hidden-by-app from hidden-by-overflow and leaves it alone.
        let mut live = vec![Icon { hwnd: 10, uid: 1, seeded: false, visibility: Visibility::AppHidden, tip: String::new(), image: None, callback: 0, ..Default::default() }];
        assert!(merge_seeded(&mut live, vec![Icon { hwnd: 10, uid: 1, seeded: true, visibility: Visibility::Overflow, tip: "App".into(), image: Some(img.clone()), callback: 77, ..Default::default() }]));
        assert_eq!(live[0].visibility, Visibility::AppHidden, "overflow does not clear app hidden");
        assert_eq!((live[0].tip.as_str(), live[0].callback, live[0].image.is_some()), ("App", 77, true));
        assert!(merge_seeded(&mut live, vec![Icon { hwnd: 10, uid: 1, seeded: true, visibility: Visibility::Visible, tip: "App".into(), image: Some(img.clone()), callback: 77, ..Default::default() }]));
        assert_eq!(live[0].visibility, Visibility::Visible, "explorer showing it repairs a stale live hidden flag");
        // Second identical seed changes nothing.
        assert!(!merge_seeded(&mut live, vec![Icon { hwnd: 10, uid: 1, seeded: true, visibility: Visibility::Visible, tip: "Other".into(), image: Some(img), callback: 88, ..Default::default() }]));
        assert_eq!((live[0].tip.as_str(), live[0].callback), ("App", 77));
    }
    #[test]
    fn seed_gate_debounces_and_fires_on_bar_change() {
        let mut g = SeedGate::default();
        let t0 = Instant::now();
        assert!(g.request(t0, 100, true));
        assert!(!g.request(t0 + Duration::from_millis(200), 100, false), "debounced inside cooldown");
        assert!(!g.take_due(t0 + Duration::from_millis(300)), "trailing scan waits for cooldown");
        assert!(g.request(t0 + Duration::from_millis(200), 200, false), "Explorer taskbar handle changed");
        assert!(!g.request(t0 + Duration::from_millis(500), 200, false));
        assert!(g.take_due(t0 + SEED_COOLDOWN + Duration::from_millis(600)), "trailing scan fires once");
        assert!(!g.take_due(t0 + SEED_COOLDOWN + Duration::from_millis(700)), "only once");
        assert!(g.request(t0 + SEED_COOLDOWN * 2 + Duration::from_millis(1000), 200, false), "cooldown elapsed");
    }
    #[test]
    fn tray_icon_list_is_bounded() {
        let mut list = vec![];
        let mut ledger = IconLedger::default();
        for uid in 0..300u32 {
            let r = parse(&wire(ADD, uid, 0, "")).unwrap();
            let got = apply(&mut list, &r, |_| None, &mut ledger, |_| {});
            assert_eq!(got.is_some(), uid < 256);
        }
        assert_eq!(list.len(), 256);
        let modify = parse(&wire(MODIFY, 0, NIF_TIP.0, "updated")).unwrap();
        assert_eq!(go(&mut list, &modify, |_| None, &mut ledger, |_| {}), Some(true));
        assert_eq!(list[0].tip, "updated");
    }
    #[cfg(target_pointer_width = "64")]
    #[test]
    fn explorer_toolbar_layout_matches_x64() {
        assert_eq!(size_of::<TbButton64>(), 32);
        assert_eq!(std::mem::offset_of!(TbButton64, id_command), 4);
        assert_eq!(std::mem::offset_of!(TbButton64, fs_state), 8);
        assert_eq!(std::mem::offset_of!(TbButton64, dw_data), 16);
        assert_eq!(std::mem::offset_of!(TbButton64, i_string), 24);
        assert_eq!(size_of::<ExplorerTrayData>(), 32);
        assert_eq!(std::mem::offset_of!(ExplorerTrayData, hwnd), 0);
        assert_eq!(std::mem::offset_of!(ExplorerTrayData, uid), 8);
        assert_eq!(std::mem::offset_of!(ExplorerTrayData, callback), 12);
        assert_eq!(std::mem::offset_of!(ExplorerTrayData, hicon), 24);
    }
    #[test]
    fn listed_ignores_app_hidden_but_available_does_not() {
        let img = std::sync::Arc::new(Pixels { w: 1, h: 1, bgra: vec![1, 2, 3, 255] });
        let mut icon = Icon { hwnd: 10, uid: 1, image: Some(img), ..Default::default() };
        assert!(icon.listed() && icon.available());
        icon.visibility = Visibility::AppHidden;
        assert!(icon.listed(), "background area still lists a program-hidden icon");
        assert!(!icon.available(), "pinned bar respects app hidden");
        icon.visibility = Visibility::Overflow;
        assert!(icon.listed() && icon.available(), "explorer overflow is not app intent");
        icon.image = None;
        assert!(!icon.listed() && !icon.available());
    }
    #[test]
    fn overflow_from_explorer_never_hides_smooth_icons() {
        let img = std::sync::Arc::new(Pixels { w: 1, h: 1, bgra: vec![1, 2, 3, 255] });
        let mut deduped = vec![];
        dedup_seeded(&mut deduped, Icon { hwnd: 10, uid: 1, seeded: true, visibility: Visibility::Overflow, image: Some(img), ..Default::default() });
        assert_eq!(deduped[0].visibility, Visibility::Overflow);
        assert!(deduped[0].listed() && deduped[0].available(), "overflow icons remain listed and pinnable");
        assert!(deduped.iter().all(|i| i.visibility != Visibility::AppHidden));
    }
    #[test]
    fn deleted_icon_readded_without_picture_restores_last_image() {
        let img = Pixels { w: 1, h: 1, bgra: vec![9, 8, 7, 255] };
        let mut list = vec![];
        let mut ledger = IconLedger::default();
        let req = |what: u32, flags: u32, hicon: u32| {
            let mut b = wire(what, 7, flags, "WeChat");
            let mut put = |at: usize, v: u32| b[8 + at..][..4].copy_from_slice(&v.to_le_bytes());
            put(4, 0x100);
            put(20, hicon);
            parse(&b).unwrap()
        };
        let add = req(ADD, NIF_MESSAGE.0 | NIF_ICON.0 | NIF_TIP.0, 7);
        assert_eq!(go(&mut list, &add, |_| Some(img.clone()), &mut ledger, drop), Some(true));
        assert!(list[0].listed() && list[0].image.is_some());
        let del = req(DELETE, 0, 0);
        assert_eq!(go(&mut list, &del, |_| None, &mut ledger, drop), Some(true));
        assert!(list.is_empty());
        // Re-add without a picture (no NIF_ICON): the last picture comes back.
        let again = req(ADD, NIF_MESSAGE.0 | NIF_TIP.0, 0);
        assert_eq!(go(&mut list, &again, |_| None, &mut ledger, drop), Some(true));
        assert!(list[0].listed() && list[0].image.is_some());
        assert_eq!(list[0].tip, "WeChat");
        // A later add with hIcon = 0 keeps the restored picture too.
        assert_eq!(go(&mut list, &del, |_| None, &mut ledger, drop), Some(true));
        let blank = req(ADD, NIF_MESSAGE.0 | NIF_ICON.0 | NIF_TIP.0, 0);
        assert_eq!(go(&mut list, &blank, |_| None, &mut ledger, drop), Some(true));
        assert!(list[0].listed() && list[0].image.is_some());
    }
    #[test]
    fn retired_cache_is_bounded_and_only_fills_empty_fields() {
        let img = std::sync::Arc::new(Pixels { w: 1, h: 1, bgra: vec![1; 4] });
        let mut cache = RetiredCache::default();
        for i in 0..70 {
            let icon = Icon { pin_key: format!("app:a:{i}"), image: Some(img.clone()), tip: format!("t{i}"), callback: 1, version: 4, ..Default::default() };
            cache.remember(&icon);
        }
        assert_eq!(cache.entries.len(), RETIRED_MAX);
        let mut evicted = Icon { pin_key: "app:a:0".into(), ..Default::default() };
        assert!(!cache.restore(&mut evicted));
        let mut kept = Icon { pin_key: "app:a:69".into(), tip: "live".into(), callback: 5, ..Default::default() };
        assert!(cache.restore(&mut kept));
        assert_eq!(kept.tip, "live", "non-empty live values win");
        assert_eq!(kept.callback, 5);
        assert!(kept.image.is_some() && kept.version == 4);
    }
    #[test]
    fn icon_without_picture_requests_window_fallback() {
        let mut list = vec![];
        let mut ledger = IconLedger::default();
        let mut r = parse(&wire(ADD, 7, NIF_MESSAGE.0 | NIF_ICON.0 | NIF_TIP.0, "Chat")).unwrap();
        r.hicon = 123;
        let a = apply(&mut list, &r, |_| None, &mut ledger, drop).unwrap();
        assert!(a.changed);
        assert_eq!(a.fallback, Some(FallbackIcon { pin_key: list[0].pin_key.clone(), hwnd: r.hwnd }));
        assert!(list[0].image.is_none());
        // A real picture means no fallback.
        let mut list = vec![];
        let mut ledger = IconLedger::default();
        let a = apply(&mut list, &r, |_| Some(Pixels { w: 1, h: 1, bgra: vec![1; 4] }), &mut ledger, drop).unwrap();
        assert_eq!(a.fallback, None);
    }
    #[test]
    fn unknown_modify_with_message_and_icon_is_adopted() {
        let mut list = vec![];
        let mut ledger = IconLedger::default();
        let r = parse(&wire(MODIFY, 7, NIF_MESSAGE.0 | NIF_ICON.0 | NIF_TIP.0, "Chat")).unwrap();
        assert_eq!(go(&mut list, &r, |_| Some(Pixels { w: 1, h: 1, bgra: vec![1; 4] }), &mut ledger, drop), Some(true));
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].tip, "Chat");
        // Without an icon flag a lone MODIFY still cannot create an entry.
        let mut list = vec![];
        let r = parse(&wire(MODIFY, 7, NIF_MESSAGE.0 | NIF_TIP.0, "Chat")).unwrap();
        assert_eq!(go(&mut list, &r, |_| None, &mut ledger, drop), None);
        assert!(list.is_empty());
    }
    #[test]
    fn guid_and_numbered_icon_with_same_uid_stay_apart() {
        let mut list = vec![];
        let mut ledger = IconLedger::default();
        let mut numbered = parse(&wire(ADD, 0, NIF_TIP.0, "number")).unwrap();
        numbered.hwnd = 0x200;
        assert_eq!(go(&mut list, &numbered, |_| None, &mut ledger, drop), Some(true));
        let mut b = wire(ADD, 0, NIF_GUID.0 | NIF_TIP.0, "guid");
        let mut put = |at: usize, v: u32| b[8 + at..][..4].copy_from_slice(&v.to_le_bytes());
        put(4, 0x200);
        put(936, 0x1234);
        let named = parse(&b).unwrap();
        assert_eq!(go(&mut list, &named, |_| None, &mut ledger, drop), Some(true));
        assert_eq!(list.len(), 2);
        let mut modify = parse(&wire(MODIFY, 0, NIF_TIP.0, "number2")).unwrap();
        modify.hwnd = 0x200;
        assert_eq!(go(&mut list, &modify, |_| None, &mut ledger, drop), Some(true));
        assert_eq!(list.iter().filter(|i| i.guid == 0 && i.tip == "number2").count(), 1);
        assert_eq!(list.iter().filter(|i| i.guid == 0x1234 && i.tip == "guid").count(), 1);
    }
    #[test]
    fn delete_by_guid_removes_seeded_icon() {
        let mut list = vec![Icon { hwnd: 500, uid: 7, guid: 0, pin_key: "app:chat:7".into(), seeded: true, ..Default::default() }];
        let mut b = wire(DELETE, 7, NIF_GUID.0, "");
        let mut put = |at: usize, v: u32| b[8 + at..][..4].copy_from_slice(&v.to_le_bytes());
        put(4, 500);
        put(936, 0xABCD);
        let r = parse(&b).unwrap();
        let mut ledger = IconLedger::default();
        assert_eq!(go(&mut list, &r, |_| None, &mut ledger, drop), Some(true));
        assert!(list.is_empty());
    }
    #[test]
    fn setversion_before_add_is_replayed() {
        let mut list = vec![];
        let mut ledger = IconLedger::default();
        let mut sv = wire(SETVERSION, 3, 0, "");
        let mut put = |at: usize, v: u32| sv[8 + at..][..4].copy_from_slice(&v.to_le_bytes());
        put(4, 0x300);
        put(800, 4);
        let sv = parse(&sv).unwrap();
        assert_eq!(go(&mut list, &sv, |_| None, &mut ledger, drop), None);
        let mut add = wire(ADD, 3, NIF_TIP.0, "Chat");
        let mut put = |at: usize, v: u32| add[8 + at..][..4].copy_from_slice(&v.to_le_bytes());
        put(4, 0x300);
        let add = parse(&add).unwrap();
        assert_eq!(go(&mut list, &add, |_| None, &mut ledger, drop), Some(true));
        assert_eq!(list[0].version, 4);
    }
    #[test]
    #[ignore = "reads live Explorer notification area toolbars"]
    fn seed_from_explorer_live() {
        let icons = read_explorer_icons();
        println!("Seeded {} icons from Explorer:", icons.len());
        for i in &icons {
            println!("  pin_key={} hwnd=0x{:X} uid={} visibility={:?} img={} tip={:?}", i.pin_key, i.hwnd, i.uid, i.visibility, i.image.is_some(), i.tip);
        }
        assert!(!icons.is_empty());
    }
}
