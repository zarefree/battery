//! Battery level notification-area icon for Razer wireless mice.
//!
//! The widget is a notification-area icon: a filled rounded mouse glyph with a soft highlight,
//! coloured by the remaining charge. Left-clicking the icon opens a card with the exact percentage
//! and the usual actions.
//! Levels are read every minute and when a device is plugged in, removed, or the PC resumes.
#![windows_subsystem = "windows"]

use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::ffi::c_void;
use std::hash::{Hash, Hasher};
use std::process::ExitCode;
use std::rc::Rc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

use battery::device::{DeviceStatus, Missing, hid_cache_stale, hid_device_present, missing_device};
use battery::logging;
use battery::platform::ui::{self, AutostartState, rgb, split};
use battery::platform::{util, window_results};
use windows::Win32::Foundation::{
    COLORREF, ERROR_ALREADY_EXISTS, ERROR_SUCCESS, GetLastError, HANDLE, HINSTANCE, HWND, LPARAM,
    LRESULT, POINT, RECT, SIZE, SetLastError, TRUE, WPARAM,
};
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::CreateMutexW;
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, GetDpiForMonitor, GetDpiForSystem, GetDpiForWindow,
    GetSystemMetricsForDpi, MDT_EFFECTIVE_DPI, SetProcessDpiAwarenessContext,
};
use windows::Win32::UI::Shell::{
    NIF_ICON, NIF_MESSAGE, NIF_SHOWTIP, NIF_TIP, NIM_ADD, NIM_DELETE, NIM_MODIFY, NIM_SETVERSION,
    NOTIFYICON_VERSION_4, NOTIFYICONDATAW, NOTIFYICONDATAW_0, NOTIFYICONIDENTIFIER,
    Shell_NotifyIconGetRect, Shell_NotifyIconW,
};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{GUID, HSTRING, PCWSTR, w};

const WM_TRAY: u32 = WM_APP + 1;
const WM_POLL_DONE: u32 = WM_APP + 2;
const WM_AUTOSTART_DONE: u32 = WM_APP + 3;
const WM_DISMISS_CARD: u32 = WM_APP + 4;
const WM_AUTOSTART_SET_DONE: u32 = WM_APP + 5;
const WM_DEVICECHANGE_MSG: u32 = 0x0219;
const WM_POWERBROADCAST_MSG: u32 = 0x0218;
const DBT_DEVNODES_CHANGED: usize = 0x0007;
const DBT_DEVICEARRIVAL: usize = 0x8000;
const DBT_DEVICEREMOVECOMPLETE: usize = 0x8004;
const PBT_APMRESUMESUSPEND: usize = 0x0007;
const PBT_APMRESUMEAUTOMATIC: usize = 0x0012;

const TIMER_POLL: usize = 1;
const TIMER_DEVCHANGE: usize = 2;
const TIMER_POLL_RETRY: usize = 4;
const TIMER_SWITCH_ANIM: usize = 5;
const TIMER_HID_RETRY: usize = 6;
const TIMER_POLL_WATCHDOG: usize = 7;
const TIMER_AUTOSTART_QUERY_WATCHDOG: usize = 8;
const TIMER_AUTOSTART_SET_WATCHDOG: usize = 9;
const TIMER_TRAY_RETRY: usize = 10;
const SWITCH_ANIM_MS: u32 = 160;
const SWITCH_ANIM_FRAME_MS: u32 = 16;
/// After a physical HID change, retry a still-stale cache or an empty device result quickly.
/// Six one-second retries cover a slow Windows HID stack without waiting for the normal minute poll.
const HID_RETRY_MS: u32 = 1_000;
const HID_RETRY_MAX: u8 = 6;
const REFRESH_MS: u32 = 60_000;
/// One-shot retry backoff for a failed notification-icon update (Explorer can be busy).
const TRAY_RETRY_MIN_MS: u32 = 2_000;
const TRAY_RETRY_MAX_MS: u32 = 30_000;
/// Let Windows finish enumerating the HID stack after a mouse is connected or switched on.
const DEVCHANGE_SETTLE_MS: u32 = 1_500;
/// Resume needs the longest settle window: USB/HID devices are still coming back when the
/// session is restored.
const RESUME_SETTLE_MS: u32 = 5_000;
/// A worker that has not posted anything after this long is treated as lost. A one-shot watchdog
/// timer is armed only while a poll is in flight and cancelled when its result arrives. Releasing
/// `polling` lets the scheduled retry start a fresh generation.
const POLL_STUCK_AFTER: Duration = Duration::from_secs(30);
/// Task Scheduler helpers run outside the UI thread, but their result gate still needs a bound in
/// case `schtasks.exe` hangs or a window message cannot be delivered. Disabling can make two
/// helper calls (delete then fallback query), so this must stay above 2 * TOOL_TIMEOUT plus margin
/// or the watchdog would discard a real result. One-shot watchdogs are armed only while a query
/// or set worker is in flight.
const AUTOSTART_STUCK_AFTER: Duration = Duration::from_secs(45);
/// A failed poll gets a faster retry than the normal one-minute timer, with exponential backoff
/// so a persistent failure cannot create a tight thread-spawning loop.
const POLL_RETRY_MIN_MS: u32 = 5_000;
const POLL_RETRY_MAX_MS: u32 = 60_000;

const MAIN_CLASS: PCWSTR = w!("Battery.Tray.Main");
const CARD_CLASS: PCWSTR = w!("Battery.Tray.Card");
const TRAY_UID: u32 = 1;
/// Capacity of `NOTIFYICONDATAW::szTip`, including the terminating NUL.
const TIP_CAPACITY: usize = 128;
/// Name stored in `szTip` (`NIF_TIP`): shown as Explorer's standard hover tooltip and
/// exposed as the icon's accessibility (UIA) name.
const TRAY_NAME: &str = "Battery";

/// Cached `RegisterWindowMessageW("TaskbarCreated")` value so the main window procedure can
/// recognise that broadcast even while the app state is temporarily borrowed by an outer message.
static TASKBAR_CREATED: AtomicU32 = AtomicU32::new(0);

const ORANGE_LEVEL: i32 = 15;
const PURPLE_LEVEL: i32 = 30;
const GREEN_LEVEL: i32 = 50;

// ---- application state -------------------------------------------------------------------------

struct Tracked {
    status: DeviceStatus,
    seen: Instant,
}

#[derive(Clone, Copy)]
struct SwitchAnim {
    from: f32,
    to: f32,
    started: Instant,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct TrayKey {
    /// Only the colour band changes the icon, not every one-percent battery step.
    band: u8,
    connected: bool,
    size: i32,
}

/// Screen-space anchor frozen when the card opens. Keeping `(center2, top, bottom)` stable for
/// the whole card session means hover, battery updates and tray/layout maintenance cannot move an
/// open card; only a real `WM_SETTINGCHANGE` / `WM_DISPLAYCHANGE` re-anchors it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct CardAnchor {
    center2: i32,
    top: i32,
    bottom: i32,
}

impl CardAnchor {
    fn from_rect(rect: RECT) -> Option<Self> {
        (rect.right > rect.left && rect.bottom > rect.top).then_some(Self {
            center2: rect.left + rect.right,
            top: rect.top,
            bottom: rect.bottom,
        })
    }

    fn from_point(pt: POINT) -> Self {
        Self {
            center2: pt.x * 2,
            top: pt.y,
            bottom: pt.y,
        }
    }

    /// Screen point used for layout and per-monitor DPI lookup.
    fn point(self) -> POINT {
        POINT {
            x: self.center2.div_euclid(2),
            y: self.top,
        }
    }
}

/// One in-flight Task Scheduler query. A result is applied only if its sequence still matches;
/// reopening the card while a query runs reuses that query instead of starting another process.
#[derive(Default)]
struct AutostartQuery {
    next: u64,
    active: Option<u64>,
    started: Option<Instant>,
}

impl AutostartQuery {
    fn start(&mut self) -> Option<u64> {
        if self.active.is_some() {
            return None;
        }
        self.next = self.next.wrapping_add(1);
        self.active = Some(self.next);
        self.started = Some(Instant::now());
        Some(self.next)
    }

    fn finish(&mut self, seq: u64) -> bool {
        if self.active == Some(seq) {
            self.active = None;
            self.started = None;
            true
        } else {
            false
        }
    }

    fn cancel(&mut self) {
        self.active = None;
        self.started = None;
        self.next = self.next.wrapping_add(1);
    }

    /// Drops a query that never produced a result, without waiting for its worker forever. A
    /// missing start time is inconsistent state, so treat it as expired rather than latching.
    fn timed_out_at(&mut self, after: Duration, now: Instant) -> bool {
        if self.active.is_none() {
            return false;
        }
        let expired = self
            .started
            .is_none_or(|started| now.saturating_duration_since(started) >= after);
        if expired {
            self.active = None;
            self.started = None;
            self.next = self.next.wrapping_add(1);
            true
        } else {
            false
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum CardButton {
    Autostart,
    Refresh,
    Exit,
}

/// Scaled card geometry. Keeping the magic numbers in one place makes the outer-margin invariant
/// testable and keeps `render_card` focused on drawing.
#[derive(Clone, Copy)]
struct CardLayout {
    w: i32,
    h: i32,
    pad: i32,
    name_y: i32,
    bar_y: i32,
    bar_h: i32,
    line_y: i32,
    btn_y: i32,
    btn_h: i32,
    btn_gap: i32,
    btn_radius: i32,
    radius: i32,
}

impl CardLayout {
    fn new(scale: f32) -> Self {
        let px = |v: f32| (v * scale).round() as i32;
        let pad = px(16.0);
        let btn_h = px(28.0);
        let btn_y = px(68.0);
        Self {
            w: px(300.0),
            h: btn_y + btn_h + pad,
            pad,
            name_y: pad,
            bar_y: px(42.0),
            // Even height matches the even-height text ink box at 100% scaling, so the bar and
            // percentage can share an exact visual center instead of a half-pixel offset.
            bar_h: px(6.0).max(2),
            line_y: px(58.0),
            btn_y,
            btn_h,
            btn_gap: px(9.0),
            btn_radius: px(6.0),
            radius: px(8.0),
        }
    }
}

struct Fonts {
    scale: f32,
    card_pct: HFONT,
    card_small: HFONT,
}

impl Fonts {
    fn new(s: f32) -> Self {
        let px = |v: f32| (v * s).round().max(1.0) as i32;
        Self {
            scale: s,
            card_pct: make_font(px(12.0), 400, "Consolas", "Cascadia Mono"),
            card_small: make_font(px(12.0), 400, "Microsoft YaHei UI", "Segoe UI"),
        }
    }
}

impl Drop for Fonts {
    fn drop(&mut self) {
        for f in [self.card_pct, self.card_small] {
            unsafe {
                delete_gdi_object(HGDIOBJ(f.0));
            }
        }
    }
}

/// Delete only handles GDI still knows about. A stale or already deleted object must never reach
/// `DeleteObject`; some Windows GDI builds can fault inside its handle lookup.
unsafe fn delete_gdi_object(object: HGDIOBJ) {
    if !object.0.is_null() && unsafe { GetObjectType(object) } != 0 {
        let _ = unsafe { DeleteObject(object) };
    }
}

unsafe fn delete_gdi_dc(dc: HDC) {
    if !dc.0.is_null() {
        let kind = unsafe { GetObjectType(HGDIOBJ(dc.0)) };
        if kind == OBJ_DC.0 as u32 || kind == OBJ_MEMDC.0 as u32 {
            let _ = unsafe { DeleteDC(dc) };
        }
    }
}

struct App {
    main: HWND,
    card: HWND,
    devices: BTreeMap<String, Tracked>,
    order: Vec<String>,
    /// The first Razer device seen stays selected until its receiver/cable is actually gone.
    /// Other devices may be tracked in `order`, but they do not replace it.
    active: Option<String>,
    polling: bool,
    /// Monotonic token attached to each worker. A late result from a watchdog-expired worker is
    /// ignored instead of clearing the state of a newer poll.
    poll_generation: u64,
    poll_started: Option<Instant>,
    poll_retry_attempts: u32,
    /// A physical HID change arrived; if its poll leaves no connected device or a stale cache,
    /// retry it quickly instead of waiting for the next minute poll.
    device_change_pending: bool,
    hid_retry_attempts: u8,
    pending_poll: bool,
    /// A manual refresh must survive the coalescing of a busy poll or settle window.
    pending_rescan: bool,
    /// A device-change or resume poll is waiting for the HID stack to settle. Until the timer
    /// fires, other periodic or manual polls are folded into that one delayed read.
    settle_pending: bool,
    /// The pending settle timer belongs to a system resume, so device-change messages may not
    /// shorten its 5 s window.
    resume_pending: bool,
    scanned: bool,
    fonts: Option<Fonts>,
    card_visible: bool,
    card_key: Option<String>,
    card_sig: u64,
    card_buttons: Vec<(CardButton, RECT)>,
    card_button_hover: Option<CardButton>,
    card_pos: (i32, i32),
    card_size: (i32, i32),
    /// Frozen screen anchor and scale for the current card session; cleared when the card hides.
    card_anchor: Option<CardAnchor>,
    card_scale: f32,
    tray_added: bool,
    tray_icon: HICON,
    tray_key: Option<TrayKey>,
    tray_rect: RECT,
    /// Failed notification-icon updates use a one-shot retrying timer with bounded backoff.
    tray_retry_attempts: u32,
    autostart_query: AutostartQuery,
    /// Target state from a click made before the first query finished. Apply only after the query
    /// tells us the current state, so a shown-off switch cannot accidentally disable a live task.
    autostart_toggle_pending: Option<bool>,
    /// In-flight asynchronous create/delete: sequence and desired state. The switch may show the
    /// desired state optimistically, but only the result makes it authoritative.
    autostart_set: Option<(u64, bool)>,
    autostart_set_started: Option<Instant>,
    autostart_set_next: u64,
    /// 0.0 = off, 1.0 = on. Animated while the card is open.
    switch_pos: f32,
    switch_initialized: bool,
    switch_anim: Option<SwitchAnim>,
    /// Low-level mouse hook, installed only while the click card is open. It lets an outside
    /// click dismiss the no-activate card without swallowing the click.
    mouse_hook: HHOOK,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TrayCall {
    Add,
    Modify,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct TrayOutcome {
    /// The shell still has an icon for this window/id after the reconciliation.
    present: bool,
    /// The requested icon was accepted by the shell.
    updated: bool,
    /// An Add succeeded, so any cached rectangle may belong to the previous icon instance.
    readded: bool,
}

/// Decides which `Shell_NotifyIcon` calls are needed and what they mean for the app's belief.
///
/// A failed Modify does not prove that the icon was removed: Explorer can be busy. `TaskbarCreated`
/// can also arrive while the old icon is still registered, for example after a primary-display DPI
/// change. A blind Add then fails because the same window/id already exists. Trying Modify after a
/// failed Add recovers the retained icon instead of latching `tray_added` to false forever.
fn reconcile_tray(
    present: bool,
    icon_changed: bool,
    mut notify: impl FnMut(TrayCall) -> bool,
) -> TrayOutcome {
    if present && !icon_changed {
        return TrayOutcome {
            present: true,
            updated: true,
            readded: false,
        };
    }
    if present && notify(TrayCall::Modify) {
        return TrayOutcome {
            present: true,
            updated: true,
            readded: false,
        };
    }
    if notify(TrayCall::Add) {
        return TrayOutcome {
            present: true,
            updated: true,
            readded: true,
        };
    }
    if notify(TrayCall::Modify) {
        return TrayOutcome {
            present: true,
            updated: true,
            readded: false,
        };
    }
    TrayOutcome {
        present,
        updated: false,
        readded: false,
    }
}

impl App {
    fn new(main: HWND, card: HWND) -> Self {
        Self {
            main,
            card,
            devices: BTreeMap::new(),
            order: Vec::new(),
            active: None,
            polling: false,
            poll_generation: 0,
            poll_started: None,
            poll_retry_attempts: 0,
            device_change_pending: false,
            hid_retry_attempts: 0,
            pending_poll: false,
            pending_rescan: false,
            settle_pending: false,
            resume_pending: false,
            scanned: false,
            fonts: None,
            card_visible: false,
            card_key: None,
            card_sig: 0,
            card_buttons: Vec::new(),
            card_button_hover: None,
            card_pos: (0, 0),
            card_size: (0, 0),
            card_anchor: None,
            card_scale: 1.0,
            tray_added: false,
            tray_icon: HICON::default(),
            tray_key: None,
            tray_rect: RECT::default(),
            tray_retry_attempts: 0,
            autostart_query: AutostartQuery::default(),
            autostart_toggle_pending: None,
            autostart_set: None,
            autostart_set_started: None,
            autostart_set_next: 0,
            switch_pos: 0.0,
            switch_initialized: false,
            switch_anim: None,
            mouse_hook: HHOOK::default(),
        }
    }

    fn ensure_fonts(&mut self, scale: f32) {
        if self.fonts.as_ref().map(|f| f.scale) != Some(scale) {
            forget_masks();
            self.fonts = Some(Fonts::new(scale));
        }
    }

    fn switch_target(&self) -> f32 {
        let on = self
            .autostart_set
            .map(|(_, want)| want)
            .unwrap_or_else(ui::autostart_enabled);
        if on { 1.0 } else { 0.0 }
    }

    fn switch_value_at(&self, now: Instant) -> f32 {
        let Some(anim) = self.switch_anim else {
            return self.switch_pos;
        };
        let elapsed = now.saturating_duration_since(anim.started).as_secs_f32();
        let t = (elapsed / (SWITCH_ANIM_MS as f32 / 1000.0)).clamp(0.0, 1.0);
        if t >= 1.0 {
            anim.to
        } else {
            let eased = t * t * (3.0 - 2.0 * t);
            anim.from + (anim.to - anim.from) * eased
        }
    }

    fn stop_switch_timer(&self) {
        unsafe {
            let _ = KillTimer(Some(self.main), TIMER_SWITCH_ANIM);
        }
    }

    fn sync_switch_animation(&mut self, target: f32) {
        if !self.switch_initialized {
            self.switch_pos = target;
            self.switch_initialized = true;
            self.switch_anim = None;
            self.stop_switch_timer();
            return;
        }
        let now = Instant::now();
        let current = self.switch_value_at(now);
        if let Some(anim) = self.switch_anim
            && (anim.to - target).abs() < f32::EPSILON
        {
            return;
        }
        if (current - target).abs() < f32::EPSILON {
            self.switch_pos = target;
            self.switch_anim = None;
            self.stop_switch_timer();
            return;
        }
        self.switch_pos = current;
        self.switch_anim = Some(SwitchAnim {
            from: current,
            to: target,
            started: now,
        });
        if self.card_visible && !self.arm_one_shot(TIMER_SWITCH_ANIM, SWITCH_ANIM_FRAME_MS) {
            // Never leave an animation waiting for a timer Windows did not create.
            self.switch_pos = target;
            self.switch_anim = None;
            self.stop_switch_timer();
        }
    }

    fn tick_switch_animation(&mut self) {
        let Some(anim) = self.switch_anim else {
            self.stop_switch_timer();
            return;
        };
        let now = Instant::now();
        let elapsed = now.saturating_duration_since(anim.started).as_secs_f32();
        let t = (elapsed / (SWITCH_ANIM_MS as f32 / 1000.0)).clamp(0.0, 1.0);
        if t >= 1.0 {
            self.switch_pos = anim.to;
            self.switch_anim = None;
            self.stop_switch_timer();
        } else {
            let eased = t * t * (3.0 - 2.0 * t);
            self.switch_pos = anim.from + (anim.to - anim.from) * eased;
        }
        if self.card_visible {
            self.render_card();
        } else {
            self.switch_anim = None;
            self.stop_switch_timer();
        }
    }

    fn active_key(&self) -> Option<&str> {
        if let Some(key) = self.active.as_deref()
            && self.devices.contains_key(key)
        {
            return Some(key);
        }
        self.order.first().map(String::as_str)
    }

    fn primary_key(&self) -> Option<String> {
        self.active_key().map(str::to_owned)
    }

    /// Selects a new active device only when the previous one is gone. A receiver that is still
    /// present keeps its device selected even if the mouse itself is asleep or switched off.
    fn refresh_active(&mut self) {
        let previous = self.active.clone();
        if self
            .active
            .as_ref()
            .is_some_and(|key| !self.devices.contains_key(key))
        {
            self.active = None;
        }
        if self.active.is_none() {
            self.active = self.order.first().cloned();
        }
        if self.active != previous {
            logging::info(&format!(
                "active device changed: {:?} -> {:?}",
                previous, self.active
            ));
        }
    }

    /// Reads the icon state without cloning the device key or status. Called for each tray and
    /// card refresh.
    fn tray_state(&self) -> (i32, bool) {
        let Some(key) = self.active_key() else {
            return (-1, false);
        };
        let Some(t) = self.devices.get(key) else {
            return (-1, false);
        };
        (t.status.percent.clamp(-1, 100), t.status.connected)
    }

    /// Arms a one-shot timer and logs if Windows refuses it. Callers either handle the false
    /// result directly or rely on the periodic poll as a safety net; no busy flag is left to rely
    /// on a timer that was never created.
    fn arm_one_shot(&self, id: usize, ms: u32) -> bool {
        let armed = unsafe { SetTimer(Some(self.main), id, ms.max(1), None) };
        if armed == 0 {
            let error = unsafe { GetLastError() };
            logging::warn(&format!(
                "failed to arm one-shot timer {id} ({ms} ms): {error:?}"
            ));
            false
        } else {
            true
        }
    }

    // ---- polling -------------------------------------------------------------------------------

    fn start_poll(&mut self, rescan: bool) {
        let Some(rescan) = self.take_poll_request(rescan) else {
            return;
        };
        // A normal or manual start supersedes any pending failure or HID-change retry.
        unsafe {
            let _ = KillTimer(Some(self.main), TIMER_POLL_RETRY);
            let _ = KillTimer(Some(self.main), TIMER_HID_RETRY);
            let _ = KillTimer(Some(self.main), TIMER_POLL_WATCHDOG);
        }
        self.polling = true;
        self.poll_generation = self.poll_generation.wrapping_add(1);
        self.poll_started = Some(Instant::now());
        logging::info(&format!(
            "starting device poll: generation={} rescan={rescan}",
            self.poll_generation
        ));
        if !ui::poll_async(self.main, WM_POLL_DONE, rescan, self.poll_generation) {
            // The worker could not be started (for example the window is going away). Do not
            // leave the refresh path latched until the next timer.
            logging::error(&format!(
                "failed to start device poll worker (generation={})",
                self.poll_generation
            ));
            self.polling = false;
            self.poll_started = None;
            self.pending_poll = true;
            self.pending_rescan |= rescan;
            self.schedule_poll_retry();
        } else {
            let _ = self.arm_one_shot(TIMER_POLL_WATCHDOG, watchdog_ms(POLL_STUCK_AFTER));
        }
    }

    fn schedule_poll_retry(&mut self) {
        let shift = self.poll_retry_attempts.min(4);
        let delay = (POLL_RETRY_MIN_MS << shift).min(POLL_RETRY_MAX_MS);
        self.poll_retry_attempts = self.poll_retry_attempts.saturating_add(1);
        logging::warn(&format!(
            "scheduling poll retry #{} in {delay} ms",
            self.poll_retry_attempts
        ));
        unsafe {
            let _ = KillTimer(Some(self.main), TIMER_POLL_WATCHDOG);
        }
        let _ = self.arm_one_shot(TIMER_POLL_RETRY, delay);
    }

    fn schedule_hid_retry(&mut self) {
        logging::info(&format!(
            "scheduling HID retry {}/{} in {HID_RETRY_MS} ms",
            self.hid_retry_attempts, HID_RETRY_MAX
        ));
        let _ = self.arm_one_shot(TIMER_HID_RETRY, HID_RETRY_MS);
    }

    /// Releases a poll whose worker disappeared without posting a result. The generation bump
    /// makes any late result from that worker harmless. When invoked from the one-shot watchdog
    /// (`rearm`), an early timer delivery re-arms the remaining time instead of losing the watch.
    fn watchdog_poll(&mut self, rearm: bool) {
        if !self.polling {
            return;
        }
        let elapsed = self.poll_started.map(|started| started.elapsed());
        if let Some(elapsed) = elapsed
            && elapsed < POLL_STUCK_AFTER
        {
            if rearm {
                let _ =
                    self.arm_one_shot(TIMER_POLL_WATCHDOG, watchdog_ms(POLL_STUCK_AFTER - elapsed));
            }
            return;
        }
        logging::error(&format!(
            "device poll generation {} timed out after {}s; releasing worker and scheduling retry",
            self.poll_generation,
            POLL_STUCK_AFTER.as_secs()
        ));
        unsafe {
            let _ = KillTimer(Some(self.main), TIMER_POLL_WATCHDOG);
        }
        self.polling = false;
        self.poll_started = None;
        self.poll_generation = self.poll_generation.wrapping_add(1);
        self.pending_poll = true;
        self.pending_rescan = true;
        self.schedule_poll_retry();
    }

    /// Releases the Task Scheduler query gate if its watchdog fired without a result.
    /// A late result is harmless because its sequence no longer matches.
    fn watchdog_autostart_query(&mut self, rearm: bool) {
        if self.autostart_query.active.is_none() {
            return;
        }
        let elapsed = self
            .autostart_query
            .started
            .map(|started| started.elapsed());
        if let Some(elapsed) = elapsed
            && elapsed < AUTOSTART_STUCK_AFTER
        {
            if rearm {
                let _ = self.arm_one_shot(
                    TIMER_AUTOSTART_QUERY_WATCHDOG,
                    watchdog_ms(AUTOSTART_STUCK_AFTER - elapsed),
                );
            }
            return;
        }
        if !self
            .autostart_query
            .timed_out_at(AUTOSTART_STUCK_AFTER, Instant::now())
        {
            return;
        }
        unsafe {
            let _ = KillTimer(Some(self.main), TIMER_AUTOSTART_QUERY_WATCHDOG);
        }
        logging::warn(&format!(
            "autostart query worker timed out after {}s",
            AUTOSTART_STUCK_AFTER.as_secs()
        ));
        self.autostart_toggle_pending = None;
        self.refresh_card();
    }

    /// Releases the Task Scheduler set gate if its watchdog fired without a result. The
    /// stale result is rejected by sequence number if it ever arrives.
    fn watchdog_autostart_set(&mut self, rearm: bool) {
        if self.autostart_set.is_none() {
            return;
        }
        let elapsed = self.autostart_set_started.map(|started| started.elapsed());
        if let Some(elapsed) = elapsed
            && elapsed < AUTOSTART_STUCK_AFTER
        {
            if rearm {
                let _ = self.arm_one_shot(
                    TIMER_AUTOSTART_SET_WATCHDOG,
                    watchdog_ms(AUTOSTART_STUCK_AFTER - elapsed),
                );
            }
            return;
        }
        unsafe {
            let _ = KillTimer(Some(self.main), TIMER_AUTOSTART_SET_WATCHDOG);
        }
        logging::warn(&format!(
            "autostart set worker timed out after {}s",
            AUTOSTART_STUCK_AFTER.as_secs()
        ));
        self.autostart_set = None;
        self.autostart_set_started = None;
        self.autostart_set_next = self.autostart_set_next.wrapping_add(1);
        self.refresh_card();
    }

    /// Returns the effective rescan flag when a poll can start, or queues the request while a
    /// settle timer or another poll is in flight. A manual rescan is sticky: coalescing must not
    /// turn it into a battery-only read.
    fn take_poll_request(&mut self, rescan: bool) -> Option<bool> {
        if self.settle_pending || self.polling {
            self.pending_poll = true;
            self.pending_rescan |= rescan;
            return None;
        }
        let rescan = rescan || self.pending_rescan || !self.scanned;
        self.pending_poll = false;
        self.pending_rescan = false;
        self.scanned = true;
        Some(rescan)
    }

    fn on_result(&mut self, generation: u64, fresh: Option<Vec<DeviceStatus>>) {
        if generation != self.poll_generation {
            // A watchdog or a newer poll has already superseded this worker.
            logging::info(&format!(
                "ignoring stale poll result: generation={generation}, current={}",
                self.poll_generation
            ));
            return;
        }
        self.polling = false;
        self.poll_started = None;
        unsafe {
            let _ = KillTimer(Some(self.main), TIMER_POLL_WATCHDOG);
        }

        let Some(fresh) = fresh else {
            // The worker panicked. Keep the last known values and retry on the next timer or
            // manual refresh instead of leaving `polling` stuck forever.
            logging::error(&format!(
                "device poll generation {generation} panicked; keeping previous state and scheduling retry"
            ));
            self.pending_poll = true;
            self.pending_rescan = true;
            self.schedule_poll_retry();
            self.sync_tray();
            return;
        };
        self.poll_retry_attempts = 0;

        let now = Instant::now();
        let mut seen = HashSet::new();
        for s in fresh {
            let new_connected = s.connected;
            let new_percent = s.percent;
            if !s.connected && s.hw.is_none() {
                // A receiver/cable that disappeared is not a sleeping mouse.
                if self.devices.remove(&s.key).is_some() {
                    logging::info(&format!(
                        "device forgotten (no hardware): key={} name={:?}",
                        s.key, s.name
                    ));
                }
                continue;
            }
            let prev = self.devices.get(&s.key).map(|t| {
                (
                    t.status.connected,
                    t.status.percent,
                    t.status.name == s.name,
                )
            });
            let state_changed = match prev {
                None => true,
                Some((c, p, same_name)) => c != new_connected || p != new_percent || !same_name,
            };
            // A receiver/cable device that is switched off stays in the list, greyed out,
            // instead of disappearing without a trace.
            match prev {
                None => {
                    if new_connected {
                        logging::info(&format!(
                            "device added: key={} name={:?} percent={new_percent}%",
                            s.key, s.name
                        ));
                    } else {
                        logging::info(&format!(
                            "device added (disconnected): key={} name={:?} percent={new_percent}%",
                            s.key, s.name
                        ));
                    }
                }
                Some((c, p, _)) if state_changed => {
                    let old = self
                        .devices
                        .get(&s.key)
                        .map(|t| t.status.name.as_str())
                        .unwrap_or_default();
                    if new_connected {
                        logging::info(&format!(
                            "device updated: key={} connected={c}->{new_connected} percent={p}%->{new_percent}% name={old:?}->{:?}",
                            s.key, s.name
                        ));
                    } else {
                        logging::info(&format!(
                            "device updated (disconnected): key={} connected={c}->{new_connected} percent={p}%->{new_percent}% name={old:?}->{:?}",
                            s.key, s.name
                        ));
                    }
                }
                _ => {}
            }
            seen.insert(s.key.clone());
            if let Some(t) = self.devices.get_mut(&s.key) {
                t.status = s;
                t.seen = now;
            } else {
                if !self.order.contains(&s.key) {
                    self.order.push(s.key.clone());
                }
                self.devices.insert(
                    s.key.clone(),
                    Tracked {
                        status: s,
                        seen: now,
                    },
                );
            }
        }

        let mut remove = Vec::new();
        let mut disconnect = Vec::new();
        for (key, t) in &self.devices {
            if seen.contains(key) {
                continue;
            }
            let present = hid_device_present(&t.status);
            if !present {
                // The receiver/cable itself is gone. This is the only event that may advance
                // the active device to the next Razer mouse.
                remove.push(key.clone());
                continue;
            }
            match missing_device(
                t.status.hw,
                true,
                t.status.grace_sec,
                t.seen.elapsed().as_secs(),
                150,
            ) {
                Missing::Remove | Missing::Asleep => disconnect.push(key.clone()),
                Missing::Keep => {}
            }
        }
        for key in remove {
            if self.devices.remove(&key).is_some() {
                logging::info(&format!("device removed (hardware gone): key={key}"));
            }
        }
        for key in disconnect {
            if let Some(t) = self.devices.get_mut(&key) {
                let was_connected = t.status.connected;
                t.status.connected = false;
                t.status.percent = -1;
                if was_connected {
                    logging::info(&format!(
                        "device marked disconnected/asleep: key={key} name={:?}",
                        t.status.name
                    ));
                }
            }
        }

        self.order.retain(|key| self.devices.contains_key(key));
        self.refresh_active();
        if self
            .card_key
            .as_ref()
            .is_some_and(|key| !self.devices.contains_key(key))
        {
            logging::info("hiding card: its device was removed");
            self.hide_card();
        }

        let had_pending_poll = self.pending_poll;
        if had_pending_poll {
            // `take_poll_request` preserves a manual rescan; ordinary queued wake/connect polls
            // still let the path check decide whether a second enumeration is needed.
            self.start_poll(false);
        }
        self.evaluate_device_change_after_poll(had_pending_poll);
        let active_summary = self
            .active_key()
            .and_then(|key| {
                self.devices.get(key).map(|t| {
                    format!(
                        "{key} name={:?} connected={} percent={}%",
                        t.status.name, t.status.connected, t.status.percent
                    )
                })
            })
            .unwrap_or_else(|| "none".to_owned());
        logging::info(&format!(
            "device poll complete: generation={generation} devices={} active={active_summary}",
            self.devices.len()
        ));
        self.sync_tray();
        self.refresh_card();
    }

    /// Decides whether a completed poll should schedule another quick HID retry. A poll that
    /// returns while a device-change/resume settle window is still pending, or while another poll
    /// has already been queued, does not describe the final hardware state: it must not clear
    /// `device_change_pending` or consume retry attempts. That newer poll performs this check.
    fn evaluate_device_change_after_poll(&mut self, poll_queued: bool) {
        if !self.device_change_pending || self.settle_pending || poll_queued {
            return;
        }
        // A receiver can enumerate before the mouse answers its first battery command. Retry
        // briefly for that case too; a mouse that is truly off reaches the retry cap and keeps
        // the correct grey state until the next normal poll.
        let has_connected = self.devices.values().any(|t| t.status.connected);
        let cache_stale = hid_cache_stale();
        if !has_connected || cache_stale {
            if self.hid_retry_attempts < HID_RETRY_MAX {
                self.hid_retry_attempts = self.hid_retry_attempts.saturating_add(1);
                logging::info(&format!(
                    "HID retry requested (connected={has_connected}, cache_stale={cache_stale})"
                ));
                self.schedule_hid_retry();
            } else {
                logging::info(&format!(
                    "HID retry limit reached or gave up (connected={has_connected}, cache_stale={cache_stale}); clearing retry state"
                ));
                self.device_change_pending = false;
                self.hid_retry_attempts = 0;
            }
        } else {
            logging::info("HID cache is fresh and connected; clearing device-change retry state");
            self.device_change_pending = false;
            self.hid_retry_attempts = 0;
        }
    }

    // ---- notification-area icon ----------------------------------------------------------------

    fn sync_tray(&mut self) {
        let (updated, rect_invalidated) = self.sync_tray_pass();
        if !updated {
            return;
        }
        // A first Add (or a re-Add after a failed Modify) invalidates the cached rectangle.
        // Query it once now so the icon picks up the real tray monitor DPI immediately instead
        // of waiting for the next minute poll or card click.
        if rect_invalidated && self.tray_added {
            self.update_tray_rect();
            if self.tray_rect_valid() {
                let _ = self.sync_tray_pass();
            }
        }
    }

    /// One notification-area reconciliation pass. Returns `(accepted, rect_invalidated)`; the
    /// cached icon rectangle becomes invalid when the shell registers a fresh icon instance.
    fn sync_tray_pass(&mut self) -> (bool, bool) {
        if !self.tray_rect_valid() {
            self.update_tray_rect();
        }
        let size = self.tray_icon_size();
        let render_size = tray_render_size(size);
        let (percent, connected) = self.tray_state();
        let key = TrayKey {
            band: tray_band(percent, connected),
            connected,
            size: render_size,
        };
        let key_changed = self.tray_key.as_ref() != Some(&key);
        let icon_changed = self.tray_icon.0.is_null()
            || self.tray_key.as_ref().is_none_or(|old| {
                old.band != key.band || old.connected != key.connected || old.size != key.size
            });
        let mut old_icon = None;
        if icon_changed {
            let icon = make_tray_icon(render_size, percent, connected);
            if icon.0.is_null() {
                logging::error(&format!(
                    "failed to create tray icon (size={render_size}, percent={percent}, connected={connected})"
                ));
                self.schedule_tray_retry();
                return (false, false);
            }
            old_icon = Some(std::mem::replace(&mut self.tray_icon, icon));
        }

        let changed = icon_changed || key_changed;
        let (updated, rect_invalidated) = self.commit_tray(changed);
        if updated {
            if let Some(old) = old_icon.filter(|icon| !icon.0.is_null()) {
                unsafe {
                    let _ = DestroyIcon(old);
                }
            }
            self.tray_key = Some(key);
            self.cancel_tray_retry();
            return (true, rect_invalidated);
        }

        // The shell may still be using the previous icon. Put it back and destroy the
        // replacement instead of destroying a handle that the notification area owns.
        // `tray_key` was not replaced yet, so the update is retried.
        if let Some(old) = old_icon.filter(|icon| !icon.0.is_null()) {
            let replacement = std::mem::replace(&mut self.tray_icon, old);
            unsafe {
                let _ = DestroyIcon(replacement);
            }
        }
        // Do not latch `tray_added` to false here. A failed Modify can mean Explorer is busy
        // while the old icon is still registered.
        self.schedule_tray_retry();
        (false, false)
    }

    fn schedule_tray_retry(&mut self) {
        let delay = tray_retry_delay_ms(self.tray_retry_attempts);
        self.tray_retry_attempts = self.tray_retry_attempts.saturating_add(1);
        logging::warn(&format!(
            "scheduling tray icon update retry #{} in {delay} ms",
            self.tray_retry_attempts
        ));
        let _ = self.arm_one_shot(TIMER_TRAY_RETRY, delay);
    }

    fn cancel_tray_retry(&mut self) {
        if self.tray_retry_attempts == 0 {
            return;
        }
        unsafe {
            let _ = KillTimer(Some(self.main), TIMER_TRAY_RETRY);
        }
        logging::info(&format!(
            "tray icon update recovered after {} retries",
            self.tray_retry_attempts
        ));
        self.tray_retry_attempts = 0;
    }

    fn tray_rect_valid(&self) -> bool {
        let r = self.tray_rect;
        r.right > r.left && r.bottom > r.top
    }

    fn tray_rect_anchor(&self) -> Option<CardAnchor> {
        CardAnchor::from_rect(self.tray_rect)
    }

    fn tray_point(&self) -> Option<POINT> {
        let r = self.tray_rect;
        self.tray_rect_valid().then_some(POINT {
            x: r.left + (r.right - r.left) / 2,
            y: r.top + (r.bottom - r.top) / 2,
        })
    }

    fn tray_icon_size(&self) -> i32 {
        let dpi = self
            .tray_point()
            .map(dpi_at_point)
            .unwrap_or_else(system_dpi);
        unsafe { GetSystemMetricsForDpi(SM_CXSMICON, dpi) }.clamp(16, 64)
    }

    /// `szTip` holds `Battery`; `NIF_TIP` exposes it as the UIA name and `NIF_SHOWTIP` enables
    /// Explorer's standard hover tooltip under `NOTIFYICON_VERSION_4`.
    fn tray_data(&self) -> NOTIFYICONDATAW {
        NOTIFYICONDATAW {
            cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: self.main,
            uID: TRAY_UID,
            uFlags: NIF_MESSAGE | NIF_ICON | NIF_TIP | NIF_SHOWTIP,
            uCallbackMessage: WM_TRAY,
            hIcon: self.tray_icon,
            szTip: tip_field(TRAY_NAME),
            ..Default::default()
        }
    }

    /// Switches a newly added icon to `NOTIFYICON_VERSION_4`. The shell then reports events in
    /// `LOWORD(lParam)` (see `tray_event`); `NIF_SHOWTIP` in `tray_data` enables Explorer's
    /// standard `Battery` tooltip.
    fn set_tray_version(&self) {
        let data = NOTIFYICONDATAW {
            cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: self.main,
            uID: TRAY_UID,
            uCallbackMessage: WM_TRAY,
            Anonymous: NOTIFYICONDATAW_0 {
                uVersion: NOTIFYICON_VERSION_4,
            },
            ..Default::default()
        };
        if !unsafe { Shell_NotifyIconW(NIM_SETVERSION, &data) }.as_bool() {
            logging::warn("failed to set tray icon version 4");
        }
    }

    /// Applies the current icon and reconciles the app's belief with the shell. A failed Add is
    /// not treated as final: the same window/id can still be registered after a TaskbarCreated
    /// replay, in which case Modify is the operation that succeeds.
    fn commit_tray(&mut self, changed: bool) -> (bool, bool) {
        if self.tray_icon.0.is_null() {
            return (false, false);
        }
        let was_present = self.tray_added;
        if was_present && !changed {
            // `reconcile_tray` treats this as an accepted no-op; skip building the large
            // NOTIFYICONDATAW payload on the common minute-poll path.
            return (true, false);
        }
        let d = self.tray_data();
        let outcome = reconcile_tray(was_present, changed, |call| {
            let message = match call {
                TrayCall::Add => NIM_ADD,
                TrayCall::Modify => NIM_MODIFY,
            };
            unsafe { Shell_NotifyIconW(message, &d) }.as_bool()
        });
        self.tray_added = outcome.present;
        let rect_invalidated = outcome.readded || (!was_present && outcome.updated);
        if rect_invalidated {
            // The cached rectangle belongs to a previous icon instance, or to an icon we had
            // stopped tracking. Query it again before positioning the card.
            self.tray_rect = RECT::default();
            // NIM_SETVERSION must follow every NIM_ADD. Only do this for a fresh icon instance:
            // a plain Modify keeps the version already registered by the shell.
            self.set_tray_version();
        }
        if outcome.updated {
            if changed || outcome.readded || !was_present {
                let (percent, connected) = self.tray_state();
                logging::info(&format!(
                    "tray icon updated: was_present={was_present} changed={changed} readded={} connected={connected} percent={percent}",
                    outcome.readded
                ));
            }
        } else {
            logging::warn(&format!(
                "tray icon update failed: was_present={was_present} changed={changed} present={}",
                outcome.present
            ));
        }
        (outcome.updated, rect_invalidated)
    }

    fn remove_tray(&mut self) {
        // Delete even when `tray_added` is false. A transient Modify failure or a TaskbarCreated
        // replay can leave the shell owning an icon that the app stopped tracking; deleting an
        // absent icon is harmless, while skipping it would leave a ghost in the notification area.
        logging::info("removing tray icon");
        let d = NOTIFYICONDATAW {
            cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: self.main,
            uID: TRAY_UID,
            ..Default::default()
        };
        unsafe {
            let _ = Shell_NotifyIconW(NIM_DELETE, &d);
        }
        self.tray_added = false;
        if !self.tray_icon.0.is_null() {
            unsafe {
                let _ = DestroyIcon(self.tray_icon);
            }
            self.tray_icon = HICON::default();
        }
        self.tray_key = None;
        self.tray_rect = RECT::default();
        if self.tray_retry_attempts > 0 {
            unsafe {
                let _ = KillTimer(Some(self.main), TIMER_TRAY_RETRY);
            }
            self.tray_retry_attempts = 0;
        }
    }

    fn on_taskbar_created(&mut self) {
        // This can also arrive after a DPI/taskbar change while the shell still owns
        // the icon. sync_tray reconciles with Modify before treating it as gone.
        logging::info("TaskbarCreated received; reconciling tray icon");
        self.tray_added = false;
        self.tray_rect = RECT::default();
        self.hide_card();
        self.sync_tray();
    }

    fn update_tray_rect(&mut self) {
        if self.tray_icon.0.is_null() {
            return;
        }
        let id = NOTIFYICONIDENTIFIER {
            cbSize: std::mem::size_of::<NOTIFYICONIDENTIFIER>() as u32,
            hWnd: self.main,
            uID: TRAY_UID,
            guidItem: GUID::default(),
        };
        let rect = unsafe { Shell_NotifyIconGetRect(&id) };
        match rect {
            Ok(rect) if rect.right > rect.left && rect.bottom > rect.top => {
                self.tray_rect = rect;
                // A valid rectangle proves that the shell still has this window/id, even after a
                // TaskbarCreated replay or a transient Modify failure.
                self.tray_added = true;
            }
            Ok(_) => {}
            Err(error) => {
                if self.card_visible {
                    logging::warn(&format!(
                        "tray icon rectangle unavailable while card is open: {error}"
                    ));
                }
            }
        }
    }

    // ---- card ----------------------------------------------------------------------------------

    /// Starts one Task Scheduler query on a worker thread. Like Legion's menu refresh, the state is
    /// queried only at app startup and when the card opens; no timer or button click refreshes it.
    /// The card renders from the cached state immediately and updates when `WM_AUTOSTART_DONE`
    /// arrives.
    fn request_autostart_refresh(&mut self) {
        // The set operation is authoritative while it runs. Querying at the same time could
        // overwrite its newly written cached state with the old task definition.
        if self.autostart_set.is_some() {
            return;
        }
        let Some(seq) = self.autostart_query.start() else {
            return;
        };
        logging::info(&format!("querying autostart state (seq={seq})"));
        if !window_results::spawn(self.main, WM_AUTOSTART_DONE, move || {
            let result =
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(ui::query_autostart));
            if result.is_err() {
                logging::error(&format!("autostart query worker panicked (seq={seq})"));
            }
            (seq, result.unwrap_or(AutostartState::Unknown))
        }) {
            logging::error("failed to start autostart query worker");
            self.cancel_autostart_query();
        } else {
            let _ = self.arm_one_shot(
                TIMER_AUTOSTART_QUERY_WATCHDOG,
                watchdog_ms(AUTOSTART_STUCK_AFTER),
            );
        }
    }

    fn cancel_autostart_query(&mut self) {
        self.autostart_query.cancel();
        unsafe {
            let _ = KillTimer(Some(self.main), TIMER_AUTOSTART_QUERY_WATCHDOG);
        }
    }

    /// Applies an autostart change on a worker. The UI thread never waits for `schtasks.exe`.
    fn start_autostart_set(&mut self, want: bool) {
        if self.autostart_set.is_some() {
            return;
        }
        self.autostart_set_next = self.autostart_set_next.wrapping_add(1);
        let seq = self.autostart_set_next;
        self.autostart_set = Some((seq, want));
        self.autostart_set_started = Some(Instant::now());
        logging::info(&format!("setting autostart: want={want} (seq={seq})"));
        if !window_results::spawn(self.main, WM_AUTOSTART_SET_DONE, move || {
            let result =
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| ui::set_autostart(want)));
            if result.is_err() {
                logging::error(&format!(
                    "autostart set worker panicked (want={want}, seq={seq})"
                ));
            }
            (seq, want, result.unwrap_or(false))
        }) {
            logging::error("failed to start autostart set worker");
            self.autostart_set = None;
            self.autostart_set_started = None;
            unsafe {
                let _ = KillTimer(Some(self.main), TIMER_AUTOSTART_SET_WATCHDOG);
            }
        } else {
            let _ = self.arm_one_shot(
                TIMER_AUTOSTART_SET_WATCHDOG,
                watchdog_ms(AUTOSTART_STUCK_AFTER),
            );
        }
    }

    fn on_autostart_set_result(&mut self, seq: u64, want: bool, ok: bool) {
        if self.autostart_set != Some((seq, want)) {
            logging::info(&format!(
                "ignoring stale autostart set result: seq={seq} want={want} ok={ok}"
            ));
            return;
        }
        unsafe {
            let _ = KillTimer(Some(self.main), TIMER_AUTOSTART_SET_WATCHDOG);
        }
        if ok {
            logging::info(&format!("autostart set to {want} succeeded (seq={seq})"));
        } else {
            logging::warn(&format!("autostart set to {want} failed (seq={seq})"));
        }
        self.autostart_set = None;
        self.autostart_set_started = None;
        self.autostart_toggle_pending = None;
        if ok {
            // The worker never writes the shared cache itself; only the current request may do so.
            ui::remember_autostart(if want {
                AutostartState::On
            } else {
                AutostartState::Off
            });
        }
        self.refresh_card();
    }

    fn on_autostart_result(&mut self, seq: u64, state: AutostartState) {
        if !self.autostart_query.finish(seq) {
            logging::info(&format!(
                "ignoring stale autostart query result: seq={seq} state={state:?}"
            ));
            return;
        }
        unsafe {
            let _ = KillTimer(Some(self.main), TIMER_AUTOSTART_QUERY_WATCHDOG);
        }
        logging::info(&format!("autostart state: {state:?} (seq={seq})"));
        ui::remember_autostart(state);
        if !self.card_visible {
            self.autostart_toggle_pending = None;
            return;
        }
        if let Some(want) = self.autostart_toggle_pending.take()
            && state != AutostartState::Unknown
            && (state == AutostartState::On) != want
        {
            self.start_autostart_set(want);
        }
        self.refresh_card();
    }

    fn toggle_card(&mut self) {
        logging::info("tray icon clicked");
        if self.card_visible {
            logging::info("hiding card");
            self.hide_card();
            return;
        }
        let Some(key) = self.primary_key() else {
            logging::info("tray icon clicked but no device is available; card not shown");
            return;
        };
        logging::info(&format!("showing card for {key}"));
        self.card_key = Some(key);
        self.card_sig = 0;
        self.update_tray_rect();
        // Freeze the anchor and scale for this card session. If the shell rectangle disappears
        // later, hover, tray maintenance and scheduled refreshes must not move or resize the card.
        let mut cursor = POINT::default();
        let cursor_ok = unsafe { GetCursorPos(&mut cursor) }.is_ok();
        let anchor = self
            .tray_rect_anchor()
            .or_else(|| cursor_ok.then(|| CardAnchor::from_point(cursor)))
            .unwrap_or_default();
        self.card_anchor = Some(anchor);
        self.card_scale = scale_for_anchor(anchor);
        self.ensure_fonts(self.card_scale);
        self.request_autostart_refresh();
        self.render_card();
    }

    fn card_contains(&self, x: i32, y: i32) -> bool {
        self.card_visible && x >= 0 && y >= 0 && x < self.card_size.0 && y < self.card_size.1
    }

    fn card_contains_screen(&self, x: i32, y: i32) -> bool {
        self.card_visible
            && x >= self.card_pos.0
            && y >= self.card_pos.1
            && x < self.card_pos.0 + self.card_size.0
            && y < self.card_pos.1 + self.card_size.1
    }

    fn tray_contains_screen(&self, x: i32, y: i32) -> bool {
        if !self.tray_rect_valid() {
            return false;
        }
        let r = self.tray_rect;
        x >= r.left && x < r.right && y >= r.top && y < r.bottom
    }

    /// A no-activate popup cannot hold `SetCapture` when our process is in the background, so a
    /// low-level hook watches for an outside press while the card is open. The hook only observes;
    /// the original click still goes to the window under the cursor.
    fn set_card_hook(&mut self, on: bool) {
        unsafe {
            if on {
                if self.mouse_hook.0.is_null() {
                    let hinst = GetModuleHandleW(None).unwrap_or_default();
                    match SetWindowsHookExW(
                        WH_MOUSE_LL,
                        Some(mouse_hook),
                        Some(HINSTANCE(hinst.0)),
                        0,
                    ) {
                        Ok(hook) => self.mouse_hook = hook,
                        Err(_) => logging::warn("failed to install card dismissal mouse hook"),
                    }
                }
            } else if !self.mouse_hook.0.is_null() {
                let _ = UnhookWindowsHookEx(self.mouse_hook);
                self.mouse_hook = HHOOK::default();
            }
        }
    }

    /// The card is opened by clicking the notification icon. A low-level mouse hook dismisses it
    /// when a press lands outside both the card and the tray icon.
    fn card_mouse(&mut self, x: i32, y: i32) {
        let hover = self
            .card_buttons
            .iter()
            .find(|(_, r)| x >= r.left && x < r.right && y >= r.top && y < r.bottom)
            .map(|(btn, _)| *btn);
        if hover != self.card_button_hover {
            self.card_button_hover = hover;
            self.render_card();
        }
        self.card_set_cursor(x, y);
    }

    /// Uses a hand over card buttons and the normal arrow elsewhere on the card.
    fn card_set_cursor(&self, x: i32, y: i32) -> bool {
        let over = self
            .card_buttons
            .iter()
            .any(|(_, r)| x >= r.left && x < r.right && y >= r.top && y < r.bottom);
        let cursor = if over { IDC_HAND } else { IDC_ARROW };
        unsafe {
            if let Ok(handle) = LoadCursorW(None, cursor) {
                SetCursor(Some(handle));
                return true;
            }
        }
        false
    }

    /// Left click on the card: toggle autostart, force a battery refresh, or exit.
    fn card_click(&mut self, x: i32, y: i32) {
        let Some(btn) = self
            .card_buttons
            .iter()
            .find(|(_, r)| x >= r.left && x < r.right && y >= r.top && y < r.bottom)
            .map(|(btn, _)| *btn)
        else {
            return;
        };
        match btn {
            CardButton::Autostart => {
                logging::info("card button: autostart");
                self.toggle_autostart();
            }
            CardButton::Refresh => {
                logging::info("card button: refresh");
                self.autostart_toggle_pending = None;
                // A manual refresh should re-enumerate Razer HID collections, not just reuse the
                // cached list, so a newly connected mouse model updates its product name too.
                self.start_poll(true);
            }
            CardButton::Exit => {
                logging::info("card button: exit");
                self.hide_card();
                self.remove_tray();
                // Close the main window through the normal message path instead of terminating
                // the process abruptly, so WM_DESTROY can run shutdown and the message loop can
                // drop the app state cleanly.
                unsafe {
                    let _ = PostMessageW(Some(self.main), WM_CLOSE, WPARAM(0), LPARAM(0));
                }
            }
        }
    }

    fn toggle_autostart(&mut self) {
        if self.autostart_set.is_some() {
            logging::info("autostart switch ignored: a change is already in progress");
            return;
        }
        self.toggle_autostart_state(ui::autostart_known());
    }

    fn toggle_autostart_state(&mut self, state: Option<AutostartState>) {
        let Some(state) = state else {
            // The switch is drawn off until the current startup/card-open query finishes, so a
            // click meanwhile means "on". Apply it after that already-running query, but never
            // start another query from the switch. Without a running query there is nothing to
            // apply it to; the next card open will refresh the state.
            if self.autostart_query.active.is_some() {
                logging::info(
                    "autostart switch clicked while query is in progress; queuing ON after query",
                );
                self.autostart_toggle_pending = Some(true);
            } else {
                logging::info("autostart switch ignored: autostart state is not available yet");
            }
            return;
        };
        logging::info(&format!("autostart switch clicked (known state={state:?})"));
        self.cancel_autostart_query();
        self.autostart_toggle_pending = None;
        // Unknown is also drawn as off, so the next click creates a fresh task.
        self.start_autostart_set(state != AutostartState::On);
        self.render_card();
    }

    fn render_card(&mut self) {
        let missing_device = match self.card_key.as_deref() {
            Some(key) => !self.devices.contains_key(key),
            None => true,
        };
        if missing_device {
            self.hide_card();
            return;
        }
        // Show the target while a create/delete is in flight; the result message will either keep
        // it (the worker updated the cache) or animate back to the previous state on failure.
        let target = self.switch_target();
        self.sync_switch_animation(target);
        let switch_pos = self.switch_pos.clamp(0.0, 1.0);
        let scale = self.card_scale;
        let sig = {
            let key = self
                .card_key
                .as_deref()
                .expect("card key was checked above");
            card_signature(
                &self.devices[key].status,
                scale,
                self.card_button_hover,
                switch_pos,
            )
        };
        if self.card_visible && self.card_sig == sig {
            if !unsafe { IsWindowVisible(self.card).as_bool() } {
                unsafe {
                    let _ = ShowWindow(self.card, SW_SHOWNOACTIVATE);
                }
            }
            return;
        }
        let Some(anchor) = self.card_anchor else {
            self.hide_card();
            return;
        };
        let (card_pct, card_small) = {
            let Some(f) = self.fonts.as_ref() else {
                self.hide_card();
                return;
            };
            (f.card_pct, f.card_small)
        };
        let bg = rgb(249, 249, 249);
        let border = rgb(214, 214, 214);
        let fg = rgb(70, 70, 70);
        let dim = rgb(96, 96, 96);
        let track = rgb(214, 214, 214);
        let (btn_bg, btn_hover, btn_border) =
            (rgb(238, 238, 238), rgb(226, 226, 226), rgb(214, 214, 214));
        let CardLayout {
            w,
            h,
            pad,
            name_y,
            bar_y,
            bar_h,
            line_y,
            btn_y,
            btn_h,
            btn_gap,
            btn_radius,
            radius,
        } = CardLayout::new(scale);
        let mut canvas = Canvas::new(w, h);
        canvas.fill_rrect(0, 0, w, h, radius, border, 255);
        canvas.fill_rrect(1, 1, w - 1, h - 1, (radius - 1).max(0), bg, 255);

        let dot = ((6.0 * scale).round() as i32).max(2);
        let dot_gap = ((6.0 * scale).round() as i32).max(1);
        let pct_gap = (scale.round() as i32).max(1);
        let name_room = (w - 2 * pad - dot - dot_gap).max(1);
        let (percent, show_pct, accent, dot_color, pct, name) = {
            let key = self
                .card_key
                .as_deref()
                .expect("card key was checked above");
            let s = &self.devices[key].status;
            let percent = s.percent;
            let show_pct = s.connected && percent >= 0;
            let pct = show_pct.then(|| percent_mask(percent, card_pct, pct_gap));
            let name = fit_mask(&s.name, card_small, name_room);
            let dot_color = if s.connected {
                rgb(46, 125, 50)
            } else {
                rgb(128, 128, 128)
            };
            (percent, show_pct, level_color(s), dot_color, pct, name)
        };
        let pct_gap_x = if pct.is_some() {
            (8.0 * scale).round() as i32
        } else {
            0
        };
        let pct_w = pct.as_ref().map_or(0, |p| p.w);

        // The font body centre is often on a half pixel. Draw the dot at that exact position so
        // integer rounding cannot leave it visibly below the name.
        let dot_cx = pad as f32 + dot as f32 * 0.5;
        let dot_cy = name_y as f32 + name.visual_center_y();
        canvas.fill_circle(dot_cx, dot_cy, dot as f32 * 0.5, dot_color, 255);
        canvas.draw(&name, pad + dot + dot_gap, name_y, dim, 255);

        let bar_w = (w - 2 * pad - pct_w - pct_gap_x).max(1);
        canvas.fill_rrect(
            pad,
            bar_y,
            pad + bar_w,
            bar_y + bar_h,
            bar_h / 2,
            track,
            255,
        );
        if show_pct && percent > 0 {
            let fw = (bar_w * percent.clamp(0, 100) + 99) / 100;
            canvas.fill_rrect(
                pad,
                bar_y,
                pad + fw.max(2),
                bar_y + bar_h,
                bar_h / 2,
                accent,
                255,
            );
        }
        if let Some(pct) = &pct {
            let pct_x = pad + bar_w + pct_gap_x;
            // Use the ink center, not the font box center, so the digits and "%" share the bar's
            // visual center the same way the dot is centered against the name.
            let pct_y = (bar_y as f32 + bar_h as f32 * 0.5 - pct.visual_center_y()).round() as i32;
            canvas.draw(pct, pct_x, pct_y, accent, 255);
        }

        canvas.fill_rrect(pad, line_y, w - pad, line_y + 1, 0, track, 255);

        let btn_span = (w - 2 * pad).max(1);
        let btn_base = (btn_span - 2 * btn_gap).max(3) / 3;
        let btn_rem = (btn_span - 2 * btn_gap).max(3) - 3 * btn_base;
        self.card_buttons.clear();
        for (i, btn) in [CardButton::Autostart, CardButton::Refresh, CardButton::Exit]
            .into_iter()
            .enumerate()
        {
            let bw = btn_base + i32::from(i == 2) * btn_rem;
            let bx = pad + i as i32 * (btn_base + btn_gap);
            let hovered = self.card_button_hover == Some(btn);
            let fill = if hovered { btn_hover } else { btn_bg };
            canvas.fill_rrect(
                bx,
                btn_y,
                bx + bw,
                btn_y + btn_h,
                btn_radius,
                btn_border,
                255,
            );
            canvas.fill_rrect(
                bx + 1,
                btn_y + 1,
                bx + bw - 1,
                btn_y + btn_h - 1,
                (btn_radius - 1).max(0),
                fill,
                255,
            );
            if btn == CardButton::Autostart {
                let side = (8.0 * scale).round() as i32;
                let sw = (22.0 * scale).round() as i32;
                let sh = (12.0 * scale).round() as i32;
                let sx = bx + bw - side - sw;
                let sy = btn_y + (btn_h - sh) / 2;
                let room = (sx - bx - 2 * side).max(1);
                let label = fit_mask("自启", card_small, room);
                canvas.draw(&label, bx + side, btn_y + (btn_h - label.h) / 2, fg, 255);
                let switch_t = switch_pos.clamp(0.0, 1.0);
                let switch_track = mix_color(rgb(190, 190, 190), rgb(46, 125, 50), switch_t);
                canvas.fill_rrect(sx, sy, sx + sw, sy + sh, sh / 2, switch_track, 255);
                let kr = (sh / 2 - (2.0 * scale).round() as i32).max(1);
                let kx = (sx as f32 + sh as f32 * 0.5 + (sw - sh) as f32 * switch_t).round() as i32;
                let cy = sy + sh / 2;
                let knob = rgb(255, 255, 255);
                canvas.fill_rrect(kx - kr, cy - kr, kx + kr, cy + kr, kr, knob, 255);
            } else {
                let text = if btn == CardButton::Refresh {
                    "刷新"
                } else {
                    "退出"
                };
                let label = fit_mask(text, card_small, bw - (12.0 * scale).round() as i32);
                canvas.draw(
                    &label,
                    bx + (bw - label.w) / 2,
                    btn_y + (btn_h - label.h) / 2,
                    fg,
                    255,
                );
            }
            self.card_buttons.push((
                btn,
                RECT {
                    left: bx,
                    top: btn_y,
                    right: bx + bw,
                    bottom: btn_y + btn_h,
                },
            ));
        }

        let (x, y) = card_origin(anchor.center2, anchor.top, anchor.bottom, w, h, scale);
        let was_visible = self.card_visible;
        self.card_pos = (x, y);
        self.card_size = (w, h);
        push_layered(self.card, &canvas, Some((x, y)));
        unsafe {
            let _ = SetWindowPos(
                self.card,
                Some(HWND_TOPMOST),
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
            );
            let _ = ShowWindow(self.card, SW_SHOWNOACTIVATE);
        }
        if !was_visible {
            self.set_card_hook(true);
        }
        self.card_sig = sig;
        self.card_visible = true;
    }

    fn position_card(&mut self) {
        if !self.card_visible || self.card_size.0 == 0 {
            return;
        }
        let Some(anchor) = self.card_anchor else {
            return;
        };
        let (x, y) = card_origin(
            anchor.center2,
            anchor.top,
            anchor.bottom,
            self.card_size.0,
            self.card_size.1,
            self.card_scale,
        );
        if (x, y) != self.card_pos {
            self.card_pos = (x, y);
            unsafe {
                let _ = SetWindowPos(
                    self.card,
                    Some(HWND_TOPMOST),
                    x,
                    y,
                    0,
                    0,
                    SWP_NOSIZE | SWP_NOACTIVATE,
                );
            }
        }
    }

    /// Re-resolves the frozen anchor and scale after a real layout/DPI change. Ordinary tray
    /// maintenance and timers never call this while the card is open.
    fn reanchor_card(&mut self) {
        if !self.card_visible {
            return;
        }
        if let Some(anchor) = self.tray_rect_anchor() {
            self.card_anchor = Some(anchor);
        }
        let Some(anchor) = self.card_anchor else {
            return;
        };
        let scale = scale_for_anchor(anchor);
        if (scale - self.card_scale).abs() > f32::EPSILON {
            self.card_scale = scale;
            self.ensure_fonts(scale);
        }
        self.render_card();
        self.position_card();
    }

    fn on_layout_change(&mut self) {
        // The icon may move to another monitor/DPI; drop the cached rectangle so the card and
        // tray icon size resolve from the fresh position.
        self.tray_rect = RECT::default();
        self.sync_tray();
        self.reanchor_card();
    }

    fn refresh_card(&mut self) {
        if self.card_visible {
            self.render_card();
        }
    }

    fn hide_card(&mut self) {
        if self.card_visible {
            logging::info("hiding card window");
        }
        self.set_card_hook(false);
        unsafe {
            if self.card_visible {
                let _ = ShowWindow(self.card, SW_HIDE);
            }
        }
        self.stop_switch_timer();
        self.card_visible = false;
        self.card_key = None;
        self.card_button_hover = None;
        self.card_buttons.clear();
        self.card_anchor = None;
        self.card_scale = 1.0;
        self.autostart_toggle_pending = None;
        self.switch_anim = None;
        self.switch_initialized = false;
    }

    fn shutdown(&mut self) {
        logging::info("shutting down");
        self.hide_card();
        self.remove_tray();
    }
}

fn mix_color(a: COLORREF, b: COLORREF, t: f32) -> COLORREF {
    let (ar, ag, ab) = split(a);
    let (br, bg, bb) = split(b);
    let t = t.clamp(0.0, 1.0);
    rgb(
        (ar as f32 + (br as f32 - ar as f32) * t).round() as u8,
        (ag as f32 + (bg as f32 - ag as f32) * t).round() as u8,
        (ab as f32 + (bb as f32 - ab as f32) * t).round() as u8,
    )
}

fn card_signature(s: &DeviceStatus, scale: f32, hover: Option<CardButton>, switch_pos: f32) -> u64 {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    s.key.hash(&mut h);
    s.name.hash(&mut h);
    s.percent.hash(&mut h);
    s.connected.hash(&mut h);
    hover.hash(&mut h);
    switch_pos.to_bits().hash(&mut h);
    scale.to_bits().hash(&mut h);
    h.finish()
}

fn dim_color() -> COLORREF {
    rgb(120, 120, 120)
}

fn level_color_for(percent: i32, connected: bool) -> COLORREF {
    if !connected || percent < 0 {
        return dim_color();
    }
    if percent >= GREEN_LEVEL {
        rgb(46, 125, 50)
    } else if percent >= PURPLE_LEVEL {
        rgb(123, 31, 162)
    } else if percent >= ORANGE_LEVEL {
        rgb(239, 108, 0)
    } else {
        rgb(198, 40, 40)
    }
}

fn level_color(s: &DeviceStatus) -> COLORREF {
    level_color_for(s.percent, s.connected && s.percent >= 0)
}

/// Extracts the notification-area event from a `WM_TRAY` callback. With
/// `NOTIFYICON_VERSION_4`, `LOWORD(lParam)` is the event and `HIWORD(lParam)` is the icon id;
/// legacy callbacks put the mouse message directly in `lParam`. Mouse messages fit in 16 bits,
/// so masking the low word covers both cases.
fn tray_event(lp: LPARAM) -> u32 {
    (lp.0 as u32) & 0xFFFF
}

/// Signed client coordinates carried by `WM_MOUSEMOVE` / button messages.
fn mouse_pos(lp: LPARAM) -> (i32, i32) {
    let x = (lp.0 & 0xFFFF) as u16 as i16 as i32;
    let y = ((lp.0 >> 16) & 0xFFFF) as u16 as i16 as i32;
    (x, y)
}

/// Encodes text for `NOTIFYICONDATAW::szTip` (the icon's accessibility name), truncating to
/// 127 UTF-16 code units and NUL-padding the fixed-size buffer. The shell requires the
/// terminating NUL for a valid `szTip` string.
fn tip_field(text: &str) -> [u16; TIP_CAPACITY] {
    let mut field = [0u16; TIP_CAPACITY];
    for (slot, unit) in field
        .iter_mut()
        .take(TIP_CAPACITY - 1)
        .zip(text.encode_utf16())
    {
        *slot = unit;
    }
    field
}

/// Every appearance change in the tray icon is covered by these bands.
fn tray_band(percent: i32, connected: bool) -> u8 {
    if !connected || percent < 0 {
        0
    } else if percent >= GREEN_LEVEL {
        4
    } else if percent >= PURPLE_LEVEL {
        3
    } else if percent >= ORANGE_LEVEL {
        2
    } else {
        1
    }
}

fn centered_x(center2: i32, w: i32) -> i32 {
    ((center2 - w) as f32 * 0.5).round() as i32
}

/// Work area of the monitor containing `(x, y)`, if the monitor info query succeeds.
fn monitor_work_area(x: i32, y: i32) -> Option<RECT> {
    unsafe {
        let mon = MonitorFromPoint(POINT { x, y }, MONITOR_DEFAULTTONEAREST);
        let mut mi = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        GetMonitorInfoW(mon, &mut mi).as_bool().then_some(mi.rcWork)
    }
}

/// Places a popup of `w`×`h` centred horizontally on an icon whose doubled centre is `center2`
/// (`left + right`) and whose vertical bounds are `top`/`bottom`. It sits above the icon, or below
/// it when there is no room above (top taskbar), and is clamped inside `work` by `pad`. There is
/// deliberately no cursor parameter: the popup's x never depends on where inside the icon the
/// pointer happens to be.
#[allow(clippy::too_many_arguments)]
fn anchored_popup_origin(
    center2: i32,
    top: i32,
    bottom: i32,
    w: i32,
    h: i32,
    gap: i32,
    work: Option<RECT>,
    pad: i32,
) -> (i32, i32) {
    let mut x = centered_x(center2, w);
    let mut y = top - h - gap;
    if let Some(work) = work {
        if y < work.top + pad {
            y = bottom + gap;
        }
        x = x.clamp(work.left + pad, (work.right - w - pad).max(work.left + pad));
        y = y.clamp(work.top + pad, (work.bottom - h - pad).max(work.top + pad));
    }
    (x, y)
}

/// Where the card goes relative to the notification-area icon. Normally above it; if the taskbar
/// is at the top of the screen (or there is no room), below it.
fn card_origin(
    center2: i32,
    anchor_top: i32,
    anchor_bottom: i32,
    w: i32,
    h: i32,
    scale: f32,
) -> (i32, i32) {
    let gap = (8.0 * scale).round() as i32;
    let pad = (8.0 * scale).round() as i32;
    let work = monitor_work_area(center2.div_euclid(2), anchor_top);
    anchored_popup_origin(center2, anchor_top, anchor_bottom, w, h, gap, work, pad)
}

// ---- notification-area icon drawing ------------------------------------------------------------

fn system_dpi() -> u32 {
    let dpi = unsafe { GetDpiForSystem() };
    if dpi == 0 { 96 } else { dpi }
}

/// DPI of the monitor containing `pt`. `GetDpiForWindow` is preferred because this process is
/// Per-Monitor-V2 aware; the window under the point may belong to Explorer's taskbar. The
/// monitor API is a fallback for points without a window, and the system DPI is the last resort.
fn dpi_at_point(pt: POINT) -> u32 {
    unsafe {
        let hwnd = WindowFromPoint(pt);
        if !hwnd.0.is_null() {
            let dpi = GetDpiForWindow(hwnd);
            if dpi > 0 {
                return dpi;
            }
        }
        let monitor = MonitorFromPoint(pt, MONITOR_DEFAULTTONEAREST);
        if !monitor.0.is_null() {
            let mut x = 0;
            let mut y = 0;
            if GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut x, &mut y).is_ok() && x > 0 {
                return x;
            }
        }
    }
    system_dpi()
}

fn scale_for_dpi(dpi: u32) -> f32 {
    if dpi == 0 { 1.0 } else { dpi as f32 / 96.0 }
}

fn scale_for_anchor(anchor: CardAnchor) -> f32 {
    scale_for_dpi(dpi_at_point(anchor.point()))
}

fn tray_retry_delay_ms(attempts: u32) -> u32 {
    (TRAY_RETRY_MIN_MS << attempts.min(4)).min(TRAY_RETRY_MAX_MS)
}

/// Converts the remaining watchdog duration to a timer interval, never arming a zero-delay timer.
fn watchdog_ms(remaining: Duration) -> u32 {
    remaining.as_millis().clamp(1, u32::MAX as u128) as u32
}

/// The shell draws the tray icon at the small-icon size, but Explorer enlarges the same source
/// bitmap for its drag preview. Keep the source at 2x so dragging does not stretch a 16px image
/// into visible stair steps; Explorer downscales it for the notification area itself.
fn tray_render_size(icon_size: i32) -> i32 {
    (icon_size * 2).clamp(32, 128)
}

/// A filled rounded mouse glyph with a soft radial highlight, coloured by the battery level. The
/// interior uses an opaque, very light tint of the same colour so the taskbar or a window behind it
/// cannot show through as white blocks or black text lines. The icon is generated as straight-alpha
/// BGRA pixels and handed to the shell as an HICON.
fn tray_icon_pixels(size: i32, percent: i32, connected: bool) -> Vec<u32> {
    // 16 samples per axis on the 2x source gives the same effective sampling density as 32 samples
    // on a 1x source, so the drag preview gains spatial detail without increasing icon-build cost.
    const SS: i32 = 16;
    let size = size.max(8);
    let s = size as f32;
    // Keep the old glyph's slim 160:224 silhouette. Match the canvas parity as well, so the glyph
    // is centred on whole pixels.
    let mut w = ((s * 160.0 / 224.0).round() as i32).max(6);
    if (w & 1) != (size & 1) {
        w += 1;
    }
    let x_off = (s - w as f32) * 0.5;
    let color = level_color_for(percent, connected);
    let (cr, cg, cb) = split(color);
    // Opaque interior tint for the slim mouse. The per-level strengths keep the five
    // backgrounds at a similar perceived lightness: present but not heavy, and not near-white.
    let tint_strength = if !connected || percent < 0 {
        30 // grey / unknown
    } else if percent >= GREEN_LEVEL {
        26
    } else if percent >= PURPLE_LEVEL {
        25
    } else if percent >= ORANGE_LEVEL {
        33
    } else {
        24
    };
    // A vertical wash: slightly lighter at the top and deeper at the bottom, like the shaded
    // OneDrive cloud, instead of one flat rectangular fill.
    let top_strength = (tint_strength - 8).clamp(8, 60);
    let bottom_strength = (tint_strength + 14).clamp(8, 60);
    let tint = |v: u8, strength: i32| {
        ((v as u32 * strength as u32 + 255 * (100 - strength as u32)) / 100) as u8
    };
    let (ftr, ftg, ftb) = (
        tint(cr, top_strength),
        tint(cg, top_strength),
        tint(cb, top_strength),
    );
    let (fbr, fbg, fbb) = (
        tint(cr, bottom_strength),
        tint(cg, bottom_strength),
        tint(cb, bottom_strength),
    );
    let alpha = if connected { 255 } else { 175 };

    let mut out = vec![0u32; (size * size) as usize];
    for y in 0..size {
        for x in 0..size {
            let mut sum_a = 0u32;
            let mut sum_r = 0u32;
            let mut sum_g = 0u32;
            let mut sum_b = 0u32;
            for oy in 0..SS {
                for ox in 0..SS {
                    let ux = (x as f32 + (ox as f32 + 0.5) / SS as f32 - x_off) / w as f32;
                    let uy = (y as f32 + (oy as f32 + 0.5) / SS as f32) / s;
                    let px = 48.0 + ux * 160.0;
                    let py = 16.0 + uy * 224.0;
                    let body = rrect_sdf(px, py, 48.0, 16.0, 208.0, 240.0, 58.0);
                    let inner = rrect_sdf(px, py, 64.0, 32.0, 192.0, 224.0, 44.0);
                    let wheel = rrect_sdf(px, py, 120.5, 60.0, 135.5, 116.0, 7.5);
                    let (mut r, mut g, mut b, mut a) = (0u8, 0u8, 0u8, 0u8);
                    // Fill the whole body before drawing the coloured wall. This closes any
                    // anti-aliased gap between the interior tint and the wall.
                    if body <= 0.0 {
                        let t = ((py - 16.0) / 224.0).clamp(0.0, 1.0);
                        let mut fr = ftr as f32 * (1.0 - t) + fbr as f32 * t;
                        let mut fg = ftg as f32 * (1.0 - t) + fbg as f32 * t;
                        let mut fb = ftb as f32 * (1.0 - t) + fbb as f32 * t;
                        // Break up the flat inner rectangle with a soft radial highlight and a
                        // slightly deeper rim inside the wall. The wall itself is unchanged.
                        let nx = (px - 128.0) / 80.0;
                        let ny = (py - 102.0) / 105.0;
                        let d = (nx * nx + ny * ny).sqrt();
                        let center = (1.0 - d).clamp(0.0, 1.0);
                        let center = center * center * (3.0 - 2.0 * center);
                        let light = 0.16 * center;
                        fr += (255.0 - fr) * light;
                        fg += (255.0 - fg) * light;
                        fb += (255.0 - fb) * light;
                        r = fr as u8;
                        g = fg as u8;
                        b = fb as u8;
                        a = 255;
                    }
                    if body <= 0.0 && inner > 0.0 {
                        r = cr;
                        g = cg;
                        b = cb;
                        a = alpha;
                    }
                    if wheel <= 0.0 {
                        r = cr;
                        g = cg;
                        b = cb;
                        a = alpha;
                    }
                    let aa = a as u32;
                    sum_a += aa;
                    sum_r += r as u32 * aa;
                    sum_g += g as u32 * aa;
                    sum_b += b as u32 * aa;
                }
            }
            let total = (SS * SS) as u32;
            let a = sum_a / total;
            let r = sum_r.checked_div(sum_a).unwrap_or(0) as u8;
            let g = sum_g.checked_div(sum_a).unwrap_or(0) as u8;
            let b = sum_b.checked_div(sum_a).unwrap_or(0) as u8;
            out[(y * size + x) as usize] = a << 24 | (r as u32) << 16 | (g as u32) << 8 | b as u32;
        }
    }
    out
}

/// Creates a shell-compatible HICON. The shell takes its own copy of both bitmaps.
fn make_tray_icon(size: i32, percent: i32, connected: bool) -> HICON {
    let size = size.max(8);
    let pixels = tray_icon_pixels(size, percent, connected);
    unsafe {
        let dc = CreateCompatibleDC(None);
        if dc.0.is_null() {
            return HICON::default();
        }
        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: size,
                biHeight: -size,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits: *mut c_void = std::ptr::null_mut();
        let Ok(color) = CreateDIBSection(Some(dc), &bmi, DIB_RGB_COLORS, &mut bits, None, 0) else {
            delete_gdi_dc(dc);
            return HICON::default();
        };
        if bits.is_null() {
            delete_gdi_object(HGDIOBJ(color.0));
            delete_gdi_dc(dc);
            return HICON::default();
        }
        std::ptr::copy_nonoverlapping(pixels.as_ptr(), bits as *mut u32, pixels.len());
        let _ = GdiFlush();

        let mask = icon_mask_bits(size, &pixels);
        let mask_bmp = CreateBitmap(size, size, 1, 1, Some(mask.as_ptr().cast()));
        if mask_bmp.0.is_null() {
            delete_gdi_object(HGDIOBJ(color.0));
            delete_gdi_dc(dc);
            return HICON::default();
        }
        let info = ICONINFO {
            fIcon: TRUE,
            xHotspot: 0,
            yHotspot: 0,
            hbmMask: mask_bmp,
            hbmColor: color,
        };
        let icon = CreateIconIndirect(&info).ok().unwrap_or_default();
        delete_gdi_object(HGDIOBJ(mask_bmp.0));
        delete_gdi_object(HGDIOBJ(color.0));
        delete_gdi_dc(dc);
        icon
    }
}

/// Builds the monochrome icon mask. `CreateBitmap` scan lines are WORD-aligned (not DWORD-
/// aligned), and a DWORD stride shifts every row for sizes such as 40 or 48 pixels (common at
/// 125%/150% DPI). Leftmost pixels occupy the high bits of each byte.
fn icon_mask_bits(size: i32, pixels: &[u32]) -> Vec<u8> {
    let size = size.max(8) as usize;
    let stride = size.div_ceil(16) * 2;
    let mut mask = vec![0u8; stride * size];
    for y in 0..size {
        for x in 0..size {
            if pixels[y * size + x] >> 24 == 0 {
                mask[y * stride + x / 8] |= 0x80 >> (x % 8);
            }
        }
    }
    mask
}

// ---- drawing primitives ------------------------------------------------------------------------

struct Canvas {
    w: i32,
    h: i32,
    px: Vec<u32>,
}

impl Canvas {
    fn new(w: i32, h: i32) -> Self {
        Self {
            w: w.max(1),
            h: h.max(1),
            px: vec![0; (w.max(1) * h.max(1)) as usize],
        }
    }

    /// Filled rounded rectangle [x0, x1) x [y0, y1) with anti-aliased corners.
    #[allow(clippy::too_many_arguments)]
    fn fill_rrect(&mut self, x0: i32, y0: i32, x1: i32, y1: i32, radius: i32, c: COLORREF, a: u32) {
        let r = radius.max(0).min((x1 - x0) / 2).min((y1 - y0) / 2);
        for y in y0..y1 {
            let edge_y = (y - y0).min(y1 - 1 - y);
            for x in x0..x1 {
                let edge_x = (x - x0).min(x1 - 1 - x);
                let coverage = rounded_corner_coverage(edge_x, edge_y, r);
                self.blend(x, y, c, a * coverage / 256);
            }
        }
    }

    /// Filled circle with a fractional centre. Used for the status dot so it can sit exactly on the
    /// half-pixel centre of the name without integer rounding.
    fn fill_circle(&mut self, cx: f32, cy: f32, radius: f32, c: COLORREF, alpha: u32) {
        const SAMPLES: i32 = 8;
        if radius <= 0.0 {
            return;
        }
        let x0 = (cx - radius).floor() as i32;
        let x1 = (cx + radius).ceil() as i32;
        let y0 = (cy - radius).floor() as i32;
        let y1 = (cy + radius).ceil() as i32;
        let r2 = radius * radius;
        for y in y0..y1 {
            for x in x0..x1 {
                let mut hits = 0u32;
                for sy in 0..SAMPLES {
                    for sx in 0..SAMPLES {
                        let px = x as f32 + (sx as f32 + 0.5) / SAMPLES as f32;
                        let py = y as f32 + (sy as f32 + 0.5) / SAMPLES as f32;
                        let dx = px - cx;
                        let dy = py - cy;
                        if dx * dx + dy * dy <= r2 {
                            hits += 1;
                        }
                    }
                }
                if hits > 0 {
                    self.blend(x, y, c, alpha * hits / (SAMPLES * SAMPLES) as u32);
                }
            }
        }
    }

    fn draw(&mut self, m: &Mask, x: i32, y: i32, c: COLORREF, alpha: u32) {
        for yy in 0..m.h {
            for xx in 0..m.w {
                let a = m.a[(yy * m.w + xx) as usize] as u32 * alpha / 255;
                self.blend(x + xx, y + yy, c, a);
            }
        }
    }

    fn blend(&mut self, x: i32, y: i32, c: COLORREF, a: u32) {
        if x < 0 || y < 0 || x >= self.w || y >= self.h || a == 0 {
            return;
        }
        let (r, g, b) = split(c);
        let d = &mut self.px[(y * self.w + x) as usize];
        let inv = 255 - a;
        let ch =
            |src: u8, shift: u32| ((src as u32 * a + ((*d >> shift) & 0xFF) * inv) / 255) & 0xFF;
        let na = (a + ((*d >> 24) & 0xFF) * inv / 255).min(255);
        *d = na << 24 | ch(r, 16) << 16 | ch(g, 8) << 8 | ch(b, 0);
    }
}

fn rounded_corner_coverage(x: i32, y: i32, radius: i32) -> u32 {
    if x >= radius || y >= radius {
        return 256;
    }
    let (dx, dy) = ((radius - x) as f32 - 0.5, (radius - y) as f32 - 0.5);
    let distance = (dx * dx + dy * dy).sqrt();
    ((radius as f32 + 0.5 - distance).clamp(0.0, 1.0) * 256.0).round() as u32
}

#[derive(Clone)]
struct Mask {
    w: i32,
    h: i32,
    a: Vec<u8>,
}

impl Mask {
    /// Vertical centre of the solid text body in local pixels. Faint trailing descender rows are
    /// ignored so a dot centred on the name lines up with the capitals and x-height, not with the
    /// tail of "p"/"y".
    fn visual_center_y(&self) -> f32 {
        let width = self.w.max(0) as usize;
        let rows = self.h.max(0) as usize;
        if width == 0 || rows == 0 {
            return self.h.max(0) as f32 * 0.5;
        }
        let row_ink = |row: usize| -> u64 {
            self.a
                .get(row * width..(row + 1) * width)
                .map_or(0, |r| r.iter().map(|&a| a as u64).sum())
        };
        let mut peak = 0u64;
        for row in 0..rows {
            peak = peak.max(row_ink(row));
        }
        if peak == 0 {
            return self.h as f32 * 0.5;
        }
        let threshold = (peak / 8).max(1);
        let top = (0..rows).find(|&row| row_ink(row) >= threshold);
        let bottom = (0..rows).rev().find(|&row| row_ink(row) >= threshold);
        match (top, bottom) {
            (Some(top), Some(bottom)) => (top + bottom + 1) as f32 * 0.5,
            _ => self.h as f32 * 0.5,
        }
    }
}

type MaskKey = (isize, String);
type MaskCache = (HashMap<MaskKey, Rc<Mask>>, usize);

thread_local! {
    static MASKS: RefCell<MaskCache> = RefCell::default();
}

const MASK_CACHE_BYTES: usize = 64 * 1024;

fn cached_mask(key: MaskKey, draw: impl FnOnce() -> Mask) -> Rc<Mask> {
    if let Some(m) = MASKS
        .try_with(|c| c.try_borrow().ok().and_then(|c| c.0.get(&key).cloned()))
        .ok()
        .flatten()
    {
        return m;
    }
    let m = Rc::new(draw());
    if !m.a.is_empty() && m.a.len() <= MASK_CACHE_BYTES / 16 {
        let _ = MASKS.try_with(|c| {
            let Ok(mut c) = c.try_borrow_mut() else {
                return;
            };
            if c.1 + m.a.len() > MASK_CACHE_BYTES {
                *c = Default::default();
            }
            c.1 += m.a.len();
            c.0.insert(key, Rc::clone(&m));
        });
    }
    m
}

fn forget_masks() {
    let _ = MASKS.try_with(|c| {
        if let Ok(mut c) = c.try_borrow_mut() {
            *c = Default::default();
        }
    });
}

fn rrect_sdf(x: f32, y: f32, x0: f32, y0: f32, x1: f32, y1: f32, r: f32) -> f32 {
    let cx = (x0 + x1) * 0.5;
    let cy = (y0 + y1) * 0.5;
    let hx = (x1 - x0) * 0.5 - r;
    let hy = (y1 - y0) * 0.5 - r;
    let qx = (x - cx).abs() - hx;
    let qy = (y - cy).abs() - hy;
    let ox = qx.max(0.0);
    let oy = qy.max(0.0);
    (ox * ox + oy * oy).sqrt() + qx.max(qy).min(0.0) - r
}

fn mask(text: &str, font: HFONT) -> Rc<Mask> {
    cached_mask((font.0 as isize, text.into()), || draw_mask(text, font))
}

fn fit_mask(text: &str, font: HFONT, room: i32) -> Rc<Mask> {
    let full = mask(text, font);
    if full.w <= room || room <= 0 {
        return full;
    }
    // A long device name is rare, but fitting it one character at a time means rendering every
    // prefix through GDI. Find the longest prefix that still leaves room for the ellipsis with a
    // binary search instead; widths grow monotonically with the prefix.
    let chars: Vec<char> = text.chars().collect();
    let (mut lo, mut hi) = (0usize, chars.len());
    let mut best = mask("…", font);
    while lo < hi {
        let mid = (lo + hi).div_ceil(2);
        let mut candidate: String = chars[..mid].iter().collect();
        let trimmed = candidate.trim_end().len();
        candidate.truncate(trimmed);
        candidate.push('…');
        let clipped = mask(&candidate, font);
        if clipped.w <= room {
            lo = mid;
            best = clipped;
        } else {
            hi = mid - 1;
        }
    }
    best
}

fn draw_mask(text: &str, font: HFONT) -> Mask {
    draw_mask_parts(&[(text, 0)], font)
}

/// Renders a percentage with extra space between the number and "%".
fn percent_mask(percent: i32, font: HFONT, gap: i32) -> Rc<Mask> {
    let digits = percent.to_string();
    let key = format!("\u{0}pct|{percent}|{gap}");
    cached_mask((font.0 as isize, key), || {
        draw_mask_parts(&[(&digits, gap), ("%", 0)], font)
    })
}

fn draw_mask_parts(parts: &[(&str, i32)], font: HFONT) -> Mask {
    unsafe {
        let dc = CreateCompatibleDC(None);
        if dc.0.is_null() || font.0.is_null() {
            delete_gdi_dc(dc);
            return Mask {
                w: 0,
                h: 0,
                a: Vec::new(),
            };
        }
        let old_f = SelectObject(dc, HGDIOBJ(font.0));
        if old_f.0.is_null() || old_f.0 as isize == -1 {
            delete_gdi_dc(dc);
            return Mask {
                w: 0,
                h: 0,
                a: Vec::new(),
            };
        }
        let mut measured = Vec::with_capacity(parts.len());
        let mut total_w = 0i32;
        let mut max_cy = 0i32;
        for (text, gap) in parts {
            let wtext: Vec<u16> = text.encode_utf16().collect();
            let mut sz = SIZE::default();
            let _ = GetTextExtentPoint32W(dc, &wtext, &mut sz);
            let cx = sz.cx.max(0);
            total_w += cx + (*gap).max(0);
            max_cy = max_cy.max(sz.cy.max(0));
            measured.push((wtext, cx, (*gap).max(0)));
        }
        let (w, h) = ((total_w + 8).max(8), (max_cy + 8).max(8));
        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w,
                biHeight: -h,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits: *mut c_void = std::ptr::null_mut();
        let mut out = Mask {
            w: 0,
            h: 0,
            a: Vec::new(),
        };
        if let Ok(bmp) = CreateDIBSection(Some(dc), &bmi, DIB_RGB_COLORS, &mut bits, None, 0) {
            let old_b = SelectObject(dc, HGDIOBJ(bmp.0));
            if !old_b.0.is_null() && old_b.0 as isize != -1 && !bits.is_null() {
                let px = std::slice::from_raw_parts_mut(bits as *mut u32, (w * h) as usize);
                px.fill(0xFFFF_FFFF);
                SetBkMode(dc, TRANSPARENT);
                SetTextColor(dc, rgb(0, 0, 0));
                let mut x = 4;
                for (wtext, cx, gap) in &measured {
                    if !wtext.is_empty() {
                        let _ = TextOutW(dc, x, 4, wtext);
                    }
                    x += cx + gap;
                }
                let _ = GdiFlush();
                let cover = |v: u32| -> u8 {
                    let c = ((v & 0xFF) + ((v >> 8) & 0xFF) + ((v >> 16) & 0xFF)) / 3;
                    (255 - c) as u8
                };
                let (mut x0, mut y0, mut x1, mut y1) = (w, h, -1, -1);
                for y in 0..h {
                    for x in 0..w {
                        if cover(px[(y * w + x) as usize]) != 0 {
                            x0 = x0.min(x);
                            x1 = x1.max(x);
                            y0 = y0.min(y);
                            y1 = y1.max(y);
                        }
                    }
                }
                if x1 >= 0 {
                    out.w = x1 - x0 + 1;
                    out.h = y1 - y0 + 1;
                    out.a = Vec::with_capacity((out.w * out.h) as usize);
                    for y in 0..out.h {
                        for x in 0..out.w {
                            out.a.push(cover(px[((y0 + y) * w + x0 + x) as usize]));
                        }
                    }
                }
                SelectObject(dc, old_b);
            }
            delete_gdi_object(HGDIOBJ(bmp.0));
        }
        SelectObject(dc, old_f);
        delete_gdi_dc(dc);
        out
    }
}

fn make_font(px: i32, weight: i32, face: &str, fallback: &str) -> HFONT {
    for f in [face, fallback] {
        unsafe {
            let h = CreateFontW(
                -px,
                0,
                0,
                0,
                weight,
                0,
                0,
                0,
                DEFAULT_CHARSET,
                OUT_DEFAULT_PRECIS,
                CLIP_DEFAULT_PRECIS,
                CLEARTYPE_QUALITY,
                0,
                &HSTRING::from(f),
            );
            if h.0.is_null() {
                continue;
            }
            if f == fallback {
                return h;
            }
            let dc = CreateCompatibleDC(None);
            if dc.0.is_null() {
                return h;
            }
            let o = SelectObject(dc, HGDIOBJ(h.0));
            if o.0.is_null() || o.0 as isize == -1 {
                delete_gdi_dc(dc);
                delete_gdi_object(HGDIOBJ(h.0));
                continue;
            }
            let mut got = [0u16; 64];
            GetTextFaceW(dc, Some(&mut got));
            SelectObject(dc, o);
            delete_gdi_dc(dc);
            if util::from_wide(&got).eq_ignore_ascii_case(f) {
                return h;
            }
            delete_gdi_object(HGDIOBJ(h.0));
        }
    }
    HFONT::default()
}

fn push_layered(hwnd: HWND, canvas: &Canvas, at: Option<(i32, i32)>) {
    if hwnd.0.is_null() || canvas.w <= 0 || canvas.h <= 0 {
        return;
    }
    unsafe {
        let screen = GetDC(None);
        if screen.0.is_null() {
            return;
        }
        let mem = CreateCompatibleDC(Some(screen));
        if mem.0.is_null() {
            ReleaseDC(None, screen);
            return;
        }
        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: canvas.w,
                biHeight: -canvas.h,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits: *mut c_void = std::ptr::null_mut();
        if let Ok(bmp) = CreateDIBSection(Some(mem), &bmi, DIB_RGB_COLORS, &mut bits, None, 0) {
            if !bits.is_null() {
                std::ptr::copy_nonoverlapping(
                    canvas.px.as_ptr(),
                    bits as *mut u32,
                    canvas.px.len(),
                );
                let old = SelectObject(mem, HGDIOBJ(bmp.0));
                if !old.0.is_null() && old.0 as isize != -1 {
                    let src = POINT::default();
                    let size = SIZE {
                        cx: canvas.w,
                        cy: canvas.h,
                    };
                    let at = at.map(|(x, y)| POINT { x, y });
                    let at = at.as_ref().map(|p| p as *const POINT);
                    // Push a step fainter first: the compositor can otherwise keep an unchanged
                    // layered window blank after Explorer redraws the taskbar.
                    for alpha in [254u8, 255] {
                        let bf = BLENDFUNCTION {
                            BlendOp: AC_SRC_OVER as u8,
                            BlendFlags: 0,
                            SourceConstantAlpha: alpha,
                            AlphaFormat: AC_SRC_ALPHA as u8,
                        };
                        let _ = UpdateLayeredWindow(
                            hwnd,
                            Some(screen),
                            at,
                            Some(&size),
                            Some(mem),
                            Some(&src),
                            COLORREF(0),
                            Some(&bf),
                            ULW_ALPHA,
                        );
                    }
                    SelectObject(mem, old);
                }
            }
            delete_gdi_object(HGDIOBJ(bmp.0));
        }
        delete_gdi_dc(mem);
        ReleaseDC(None, screen);
    }
}

// ---- window procedures -------------------------------------------------------------------------

unsafe extern "system" fn main_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    unsafe {
        let taskbar_created = TASKBAR_CREATED.load(Ordering::Relaxed);
        if app_is_borrowed() {
            // A nested message arrived while an outer window procedure is still borrowing App.
            // Re-post state-changing notifications instead of dropping them; they will run as
            // normal queued messages once the outer call has returned.
            if let Some(deferred_lp) = deferred_main_lparam(msg, lp, taskbar_created) {
                let _ = PostMessageW(Some(hwnd), msg, wp, deferred_lp);
                return LRESULT(0);
            }
        }
        if taskbar_created != 0 && msg == taskbar_created {
            let _ = with_app(App::on_taskbar_created);
            return LRESULT(0);
        }
        let handled = with_app(|a| {
            match msg {
                WM_POLL_DONE => {
                    if let Some((generation, fresh)) =
                        window_results::take::<(u64, Option<Vec<DeviceStatus>>)>(hwnd, msg, wp)
                    {
                        a.on_result(generation, fresh);
                    }
                    true
                }
                WM_AUTOSTART_DONE => {
                    if let Some((seq, state)) =
                        window_results::take::<(u64, AutostartState)>(hwnd, msg, wp)
                    {
                        a.on_autostart_result(seq, state);
                    }
                    true
                }
                WM_AUTOSTART_SET_DONE => {
                    if let Some((seq, want, ok)) =
                        window_results::take::<(u64, bool, bool)>(hwnd, msg, wp)
                    {
                        a.on_autostart_set_result(seq, want, ok);
                    }
                    true
                }
                WM_TRAY => {
                    // NOTIFYICON_VERSION_4 reports the event in LOWORD(lParam) and the icon id
                    // in HIWORD(lParam); mouse messages also fit in the low word, so the same
                    // extraction still handles a legacy callback if NIM_SETVERSION failed.
                    // Hover popup events are ignored: Explorer draws the standard "Battery"
                    // tooltip and the app draws no hover tooltip of its own.
                    // A left click opens or closes the detail card.
                    if tray_event(lp) == WM_LBUTTONUP {
                        a.toggle_card();
                    }
                    true
                }
                WM_TIMER => {
                    match wp.0 {
                        TIMER_POLL => {
                            // Safety net for the one-shot watchdogs: also releases any worker whose
                            // watchdog timer could not be armed or whose timer message was lost.
                            a.watchdog_poll(false);
                            a.watchdog_autostart_query(false);
                            a.watchdog_autostart_set(false);
                            a.start_poll(false);
                        }
                        TIMER_POLL_RETRY => {
                            let _ = KillTimer(Some(hwnd), TIMER_POLL_RETRY);
                            a.start_poll(false);
                        }
                        TIMER_SWITCH_ANIM => a.tick_switch_animation(),
                        TIMER_HID_RETRY => {
                            let _ = KillTimer(Some(hwnd), TIMER_HID_RETRY);
                            a.start_poll(false);
                        }
                        TIMER_DEVCHANGE => {
                            let _ = KillTimer(Some(hwnd), TIMER_DEVCHANGE);
                            a.settle_pending = false;
                            a.resume_pending = false;
                            // Requests made while settling are satisfied by this one read;
                            // `start_poll` carries forward a manual rescan.
                            a.start_poll(false);
                        }
                        TIMER_POLL_WATCHDOG => a.watchdog_poll(true),
                        TIMER_AUTOSTART_QUERY_WATCHDOG => a.watchdog_autostart_query(true),
                        TIMER_AUTOSTART_SET_WATCHDOG => a.watchdog_autostart_set(true),
                        TIMER_TRAY_RETRY => {
                            let _ = KillTimer(Some(hwnd), TIMER_TRAY_RETRY);
                            a.sync_tray();
                        }
                        _ => {}
                    }
                    true
                }
                WM_DEVICECHANGE_MSG => {
                    // Only these messages affect the set of usable HID interfaces. Other
                    // WM_DEVICECHANGE notifications (volume, media, power) must not trigger HID
                    // work. During resume, keep the full 5 s window and extend it from the most
                    // recent device message so a late arrival cannot shorten the settle time.
                    if matches!(
                        wp.0,
                        DBT_DEVNODES_CHANGED | DBT_DEVICEARRIVAL | DBT_DEVICEREMOVECOMPLETE
                    ) {
                        a.settle_pending = true;
                        a.device_change_pending = true;
                        a.hid_retry_attempts = 0;
                        let _ = KillTimer(Some(hwnd), TIMER_HID_RETRY);
                        let delay = if a.resume_pending {
                            RESUME_SETTLE_MS
                        } else {
                            DEVCHANGE_SETTLE_MS
                        };
                        logging::info(&format!(
                            "device change event 0x{:X}; scheduling poll in {delay} ms (resume_pending={})",
                            wp.0, a.resume_pending
                        ));
                        if !a.arm_one_shot(TIMER_DEVCHANGE, delay) {
                            // A refused timer must not leave every later poll queued behind a
                            // settle window that will never expire.
                            a.settle_pending = false;
                            a.resume_pending = false;
                            a.start_poll(false);
                        }
                    }
                    true
                }
                WM_POWERBROADCAST_MSG => {
                    if wp.0 == PBT_APMRESUMEAUTOMATIC || wp.0 == PBT_APMRESUMESUSPEND {
                        // Coalesce the two resume notifications and the device-change messages
                        // that follow. A single delayed poll lets the HID stack settle and avoids
                        // querying the mouse twice while it is still waking. Treat resume like a
                        // physical device change so a still-missing receiver gets the quick retry
                        // budget after the settle window.
                        a.settle_pending = true;
                        a.resume_pending = true;
                        a.device_change_pending = true;
                        a.hid_retry_attempts = 0;
                        let _ = KillTimer(Some(hwnd), TIMER_HID_RETRY);
                        logging::info(&format!(
                            "system resume event 0x{:X}; scheduling poll in {RESUME_SETTLE_MS} ms",
                            wp.0
                        ));
                        if !a.arm_one_shot(TIMER_DEVCHANGE, RESUME_SETTLE_MS) {
                            a.settle_pending = false;
                            a.resume_pending = false;
                            a.start_poll(false);
                        }
                    }
                    true
                }
                WM_DISMISS_CARD => {
                    logging::info("dismissing card (outside click)");
                    a.hide_card();
                    true
                }
                WM_SETTINGCHANGE => {
                    // Taskbar position/DPI may have changed. This is a real layout event, so the
                    // cached rectangle is refreshed and an open card may re-anchor once.
                    logging::info("WM_SETTINGCHANGE received; refreshing tray layout");
                    a.on_layout_change();
                    true
                }
                WM_DISPLAYCHANGE => {
                    // Resolution or monitor layout changed; refresh the tray rectangle and
                    // re-anchor an open card at the new layout/DPI.
                    logging::info("WM_DISPLAYCHANGE received; refreshing tray layout");
                    a.on_layout_change();
                    true
                }
                WM_DESTROY => {
                    logging::info("main window destroyed");
                    a.shutdown();
                    window_results::close(hwnd);
                    PostQuitMessage(0);
                    true
                }
                _ => false,
            }
        });
        if handled == Some(true) {
            LRESULT(0)
        } else {
            DefWindowProcW(hwnd, msg, wp, lp)
        }
    }
}

unsafe extern "system" fn card_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    unsafe {
        if app_is_borrowed()
            && matches!(
                msg,
                WM_MOUSEMOVE | WM_LBUTTONDOWN | WM_LBUTTONUP | WM_RBUTTONDOWN
            )
        {
            // Card clicks/hover arrived re-entrantly; queue them instead of losing a click.
            let _ = PostMessageW(Some(hwnd), msg, wp, lp);
            return LRESULT(0);
        }
        match msg {
            WM_MOUSEMOVE => {
                let (x, y) = mouse_pos(lp);
                with_app(|a| a.card_mouse(x, y));
                LRESULT(0)
            }
            WM_LBUTTONDOWN => {
                let (x, y) = mouse_pos(lp);
                with_app(|a| {
                    if !a.card_contains(x, y) {
                        a.hide_card();
                    }
                });
                LRESULT(0)
            }
            WM_LBUTTONUP => {
                let (x, y) = mouse_pos(lp);
                with_app(|a| {
                    if a.card_contains(x, y) {
                        a.card_click(x, y);
                    } else {
                        a.hide_card();
                    }
                });
                LRESULT(0)
            }
            WM_RBUTTONDOWN => {
                let (x, y) = mouse_pos(lp);
                with_app(|a| {
                    if !a.card_contains(x, y) {
                        a.hide_card();
                    }
                });
                LRESULT(0)
            }
            WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
            WM_SETCURSOR => {
                let handled = with_app(|a| {
                    let mut pt = POINT::default();
                    if GetCursorPos(&mut pt).is_err() {
                        return false;
                    }
                    let _ = ScreenToClient(hwnd, &mut pt);
                    a.card_set_cursor(pt.x, pt.y)
                })
                .unwrap_or(false);
                if handled {
                    LRESULT(1)
                } else {
                    DefWindowProcW(hwnd, msg, wp, lp)
                }
            }
            WM_ERASEBKGND => LRESULT(1),
            _ => DefWindowProcW(hwnd, msg, wp, lp),
        }
    }
}

unsafe extern "system" fn mouse_hook(code: i32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    unsafe {
        if code == HC_ACTION as i32 && lp.0 != 0 {
            let info = &*(lp.0 as *const MSLLHOOKSTRUCT);
            let button = wp.0 as u32;
            if matches!(button, WM_LBUTTONDOWN | WM_RBUTTONDOWN | WM_MBUTTONDOWN) {
                with_app(|a| {
                    let in_card = a.card_contains_screen(info.pt.x, info.pt.y);
                    let in_tray = a.tray_contains_screen(info.pt.x, info.pt.y);
                    if !a.card_visible || in_card || in_tray {
                        return;
                    }
                    let _ = PostMessageW(Some(a.main), WM_DISMISS_CARD, WPARAM(0), LPARAM(0));
                });
            }
        }
        CallNextHookEx(None, code, wp, lp)
    }
}

thread_local! {
    static APP: RefCell<Option<App>> = const { RefCell::new(None) };
}

fn app_is_borrowed() -> bool {
    APP.with(|cell| cell.try_borrow().is_err())
}

/// Returns the lParam to use when re-posting a main-window message that arrived while App was
/// borrowed. Pointer-bearing broadcasts are re-posted with lParam 0 because the pointed-to data
/// is only valid for the original synchronous notification (our handlers only use wParam for
/// those messages).
fn deferred_main_lparam(msg: u32, lp: LPARAM, taskbar_created: u32) -> Option<LPARAM> {
    match msg {
        WM_POLL_DONE
        | WM_AUTOSTART_DONE
        | WM_AUTOSTART_SET_DONE
        | WM_TRAY
        | WM_DISMISS_CARD
        | WM_TIMER
        | WM_CLOSE => Some(lp),
        WM_DEVICECHANGE_MSG | WM_POWERBROADCAST_MSG | WM_SETTINGCHANGE | WM_DISPLAYCHANGE => {
            Some(LPARAM(0))
        }
        _ if taskbar_created != 0 && msg == taskbar_created => Some(LPARAM(0)),
        _ => None,
    }
}

fn with_app<R>(f: impl FnOnce(&mut App) -> R) -> Option<R> {
    // Window procedures can re-enter while a nested Win32 call dispatches messages. Ignore such
    // nested events instead of panicking on an already-borrowed RefCell; state-changing messages
    // are re-posted by the window procedures before reaching this fallback.
    APP.with(|cell| {
        cell.try_borrow_mut()
            .ok()
            .and_then(|mut app| app.as_mut().map(f))
    })
}

fn main() -> ExitCode {
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        SetLastError(ERROR_SUCCESS);
        // 0.1.x used this name; keeping it makes the two release lines mutually exclusive.
        // Acquire it before initializing logging so a secondary process can never rotate or
        // truncate the log file the primary instance still has open.
        let _mutex = match CreateMutexW(None, true, w!("Battery.Taskbar.Single")) {
            Ok(mutex) => mutex,
            Err(error) => {
                logging::init();
                logging::error(&format!("CreateMutexW failed: {error}"));
                return ExitCode::FAILURE;
            }
        };
        if GetLastError() == ERROR_ALREADY_EXISTS {
            // Another instance already owns the tray icon and log; exit successfully.
            return ExitCode::SUCCESS;
        }
        logging::init();
        logging::info(&format!(
            "starting Battery {} (elevated={}, exe={})",
            env!("CARGO_PKG_VERSION"),
            battery::platform::autostart::is_elevated(),
            battery::platform::ui::exe_path()
        ));
        let hinst = GetModuleHandleW(None).unwrap_or_default();
        let arrow = LoadCursorW(None, IDC_ARROW).unwrap_or_default();
        type WndProcFn = unsafe extern "system" fn(HWND, u32, WPARAM, LPARAM) -> LRESULT;
        for (class, proc_) in [
            (MAIN_CLASS, Some(main_proc as WndProcFn)),
            (CARD_CLASS, Some(card_proc as WndProcFn)),
        ] {
            let wc = WNDCLASSEXW {
                cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
                lpfnWndProc: proc_,
                hInstance: hinst.into(),
                hCursor: arrow,
                lpszClassName: class,
                ..Default::default()
            };
            if RegisterClassExW(&wc) == 0 {
                logging::error(&format!(
                    "failed to register window class {}: {:?}",
                    class.to_string().unwrap_or_default(),
                    GetLastError()
                ));
                return ExitCode::FAILURE;
            }
        }

        let Ok(main) = CreateWindowExW(
            WS_EX_TOOLWINDOW,
            MAIN_CLASS,
            w!("Battery"),
            WS_POPUP,
            0,
            0,
            0,
            0,
            None,
            None,
            Some(hinst.into()),
            None,
        ) else {
            logging::error("failed to create hidden main window");
            return ExitCode::FAILURE;
        };
        let Ok(card) = CreateWindowExW(
            WS_EX_LAYERED | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW | WS_EX_TOPMOST,
            CARD_CLASS,
            w!(""),
            WS_POPUP,
            0,
            0,
            1,
            1,
            None,
            None,
            Some(hinst.into()),
            None,
        ) else {
            logging::error("failed to create card window");
            return ExitCode::FAILURE;
        };
        APP.with(|cell| *cell.borrow_mut() = Some(App::new(main, card)));
        window_results::open(main);
        // Query the cached autostart state once at startup, mirroring Legion's initial load.
        // The only other refresh is when the card opens.
        with_app(App::request_autostart_refresh);

        let taskbar_created = RegisterWindowMessageW(w!("TaskbarCreated"));
        if taskbar_created == 0 {
            logging::warn("RegisterWindowMessageW(TaskbarCreated) failed");
        }
        TASKBAR_CREATED.store(taskbar_created, Ordering::Relaxed);
        // Explorer runs at medium integrity. Without these filters an elevated process does not
        // receive tray clicks or the TaskbarCreated broadcast (changing WM_TRAY to an arbitrary
        // message or launching without elevation works around it only by accident).
        if let Err(error) = ChangeWindowMessageFilterEx(main, WM_TRAY, MSGFLT_ALLOW, None) {
            logging::warn(&format!(
                "ChangeWindowMessageFilterEx(WM_TRAY) failed: {error}"
            ));
        }
        if taskbar_created != 0
            && let Err(error) =
                ChangeWindowMessageFilterEx(main, taskbar_created, MSGFLT_ALLOW, None)
        {
            logging::warn(&format!(
                "ChangeWindowMessageFilterEx(TaskbarCreated) failed: {error}"
            ));
        }

        let mut filter = DEV_BROADCAST_DEVICEINTERFACE_W {
            dbcc_size: std::mem::size_of::<DEV_BROADCAST_DEVICEINTERFACE_W>() as u32,
            dbcc_devicetype: DBT_DEVTYP_DEVICEINTERFACE.0,
            dbcc_classguid: windows::Win32::Devices::HumanInterfaceDevice::HidD_GetHidGuid(),
            ..Default::default()
        };
        if let Err(error) = RegisterDeviceNotificationW(
            HANDLE(main.0),
            &mut filter as *mut _ as *const c_void,
            DEVICE_NOTIFY_WINDOW_HANDLE,
        ) {
            logging::warn(&format!("RegisterDeviceNotificationW failed: {error}"));
        }

        with_app(|a| {
            if !a.arm_one_shot(TIMER_POLL, REFRESH_MS) {
                logging::error("failed to arm the periodic device poll timer");
            }
        });
        with_app(App::sync_tray);
        with_app(|a| a.start_poll(true));
        logging::info("startup complete; entering message loop");

        let mut msg = MSG::default();
        let mut exit = ExitCode::SUCCESS;
        loop {
            let result = GetMessageW(&mut msg, None, 0, 0);
            if result.0 == 0 {
                break;
            }
            if result.0 < 0 {
                // Unlike a normal nonzero result, -1 means the queue failed. Treating it as
                // success would spin forever at full CPU; stop and report instead.
                let error = GetLastError();
                logging::error(&format!("GetMessageW failed: {error:?}"));
                exit = ExitCode::FAILURE;
                break;
            }
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        window_results::close(main);
        // Drop the window/GDI resources owned by the app instead of relying on process teardown.
        APP.with(|cell| {
            if let Ok(mut slot) = cell.try_borrow_mut() {
                let _ = slot.take();
            }
        });
        logging::info("message loop ended");
        logging::info("Battery exited");
        exit
    }
}

#[cfg(test)]
mod tests {
    use super::{
        APP, AUTOSTART_STUCK_AFTER, App, AutostartQuery, CardAnchor, CardLayout, Mask,
        POLL_STUCK_AFTER, Tracked, TrayCall, TrayKey, WM_AUTOSTART_DONE, WM_AUTOSTART_SET_DONE,
        WM_DEVICECHANGE_MSG, WM_DISMISS_CARD, WM_DISPLAYCHANGE, WM_POLL_DONE,
        WM_POWERBROADCAST_MSG, WM_SETTINGCHANGE, WM_TIMER, WM_TRAY, app_is_borrowed, centered_x,
        deferred_main_lparam, icon_mask_bits, mouse_pos, reconcile_tray, scale_for_dpi, tip_field,
        tray_band, tray_event, tray_render_size, tray_retry_delay_ms, watchdog_ms,
    };
    use battery::device::DeviceStatus;
    use std::time::{Duration, Instant};
    use windows::Win32::Foundation::{HWND, LPARAM, POINT, RECT};
    use windows::Win32::UI::Shell::{
        NIF_ICON, NIF_MESSAGE, NIF_SHOWTIP, NIF_TIP, NIN_POPUPCLOSE, NIN_POPUPOPEN,
    };
    use windows::Win32::UI::WindowsAndMessaging::{WM_LBUTTONUP, WM_MOUSEMOVE};

    fn tracked(key: &str, connected: bool, percent: i32) -> Tracked {
        Tracked {
            status: DeviceStatus {
                key: key.to_string(),
                connected,
                percent,
                ..Default::default()
            },
            seen: Instant::now(),
        }
    }

    #[test]
    fn first_device_stays_active_when_it_is_disconnected() {
        let mut app = App::new(HWND::default(), HWND::default());
        app.order = vec!["first".into(), "second".into()];
        app.devices
            .insert("first".into(), tracked("first", false, -1));
        app.devices
            .insert("second".into(), tracked("second", true, 80));
        app.active = Some("first".into());
        app.refresh_active();

        assert_eq!(app.primary_key().as_deref(), Some("first"));
        assert_eq!(app.tray_state(), (-1, false));
    }

    #[test]
    fn startup_chooses_the_first_device_even_when_a_later_one_is_connected() {
        let mut app = App::new(HWND::default(), HWND::default());
        app.order = vec!["first".into(), "second".into()];
        app.devices
            .insert("first".into(), tracked("first", false, -1));
        app.devices
            .insert("second".into(), tracked("second", true, 80));

        app.refresh_active();

        assert_eq!(app.primary_key().as_deref(), Some("first"));
        assert_eq!(app.tray_state(), (-1, false));
    }

    #[test]
    fn active_advances_only_after_the_first_device_is_removed() {
        let mut app = App::new(HWND::default(), HWND::default());
        app.order = vec!["first".into(), "second".into()];
        app.devices
            .insert("first".into(), tracked("first", true, 40));
        app.devices
            .insert("second".into(), tracked("second", true, 80));
        app.active = Some("first".into());

        assert_eq!(app.primary_key().as_deref(), Some("first"));
        app.devices.remove("first");
        app.order.retain(|key| app.devices.contains_key(key));
        app.refresh_active();

        assert_eq!(app.primary_key().as_deref(), Some("second"));
        assert_eq!(app.tray_state(), (80, true));
    }

    #[test]
    fn tid_cache_reuse_does_not_replace_the_active_device() {
        // Reusing a cached Razer TID only shortens polling. Selection must still follow the first
        // device, even when a later device is connected and would have a cache hit too.
        let mut app = App::new(HWND::default(), HWND::default());
        app.order = vec!["first".into(), "second".into()];
        app.devices
            .insert("first".into(), tracked("first", true, 35));
        app.devices
            .insert("second".into(), tracked("second", true, 95));
        app.active = Some("first".into());

        for _ in 0..3 {
            app.refresh_active();
        }

        assert_eq!(app.primary_key().as_deref(), Some("first"));
        assert_eq!(app.tray_state(), (35, true));
    }

    #[test]
    fn tray_key_changes_with_icon_band_connection_and_size() {
        let key = TrayKey {
            band: 4,
            connected: true,
            size: 48,
        };
        assert_ne!(
            key,
            TrayKey {
                band: 3,
                ..key.clone()
            }
        );
        assert_ne!(
            key,
            TrayKey {
                connected: false,
                ..key.clone()
            }
        );
        assert_ne!(
            key,
            TrayKey {
                size: 32,
                ..key.clone()
            }
        );
    }

    #[test]
    fn tip_field_is_nul_terminated_utf16() {
        let field = tip_field("Battery");
        let expected: Vec<u16> = "Battery".encode_utf16().chain(std::iter::once(0)).collect();
        assert_eq!(&field[..expected.len()], expected.as_slice());
        assert!(field[expected.len()..].iter().all(|&unit| unit == 0));
        assert_eq!(field[field.len() - 1], 0);
    }

    #[test]
    fn tip_field_truncates_before_the_terminator() {
        let long = "鼠".repeat(field_capacity() + 10);
        let field = tip_field(&long);
        assert!(field[..field.len() - 1].iter().all(|&unit| unit == 0x9F20));
        assert_eq!(field[field.len() - 1], 0);
    }

    fn field_capacity() -> usize {
        tip_field("").len()
    }

    #[test]
    fn tray_event_reads_the_low_word_for_version_4_and_legacy_callbacks() {
        // NOTIFYICON_VERSION_4: LOWORD(lParam) is the event, HIWORD(lParam) is the icon id.
        assert_eq!(tray_event(LPARAM(0x0001_0202)), WM_LBUTTONUP);
        assert_eq!(tray_event(LPARAM(0x0001_0406)), NIN_POPUPOPEN);
        assert_eq!(tray_event(LPARAM(0x0001_0407)), NIN_POPUPCLOSE);
        // Legacy callback: lParam is the mouse message itself.
        assert_eq!(tray_event(LPARAM(0x0202)), WM_LBUTTONUP);
        assert_eq!(tray_event(LPARAM(0x0001_0200)), WM_MOUSEMOVE);
    }

    #[test]
    fn tray_data_enables_the_standard_tooltip_with_the_battery_name() {
        let app = App::new(HWND::default(), HWND::default());
        let data = app.tray_data();
        let flags = data.uFlags;
        assert_eq!(flags & NIF_MESSAGE, NIF_MESSAGE);
        assert_eq!(flags & NIF_ICON, NIF_ICON);
        assert_eq!(flags & NIF_TIP, NIF_TIP);
        // NIF_SHOWTIP enables Explorer's standard hover tooltip under version 4; NIF_TIP
        // also exposes "Battery" as the icon's UIA name.
        assert_eq!(flags & NIF_SHOWTIP, NIF_SHOWTIP);
        assert_eq!(data.uCallbackMessage, WM_TRAY);
        let expected: Vec<u16> = "Battery".encode_utf16().chain(std::iter::once(0)).collect();
        assert_eq!(&data.szTip[..expected.len()], expected.as_slice());
    }

    #[test]
    fn manual_rescan_survives_poll_coalescing() {
        let mut app = App::new(HWND::default(), HWND::default());
        app.scanned = true;
        app.polling = true;
        app.start_poll(true);
        assert!(app.pending_poll);
        assert!(app.pending_rescan);
        app.polling = false;
        assert_eq!(app.take_poll_request(false), Some(true));
        assert!(!app.pending_poll);
        assert!(!app.pending_rescan);

        let mut app = App::new(HWND::default(), HWND::default());
        app.scanned = true;
        app.settle_pending = true;
        app.start_poll(true);
        app.settle_pending = false;
        assert_eq!(app.take_poll_request(false), Some(true));
    }

    #[test]
    fn ordinary_queued_poll_does_not_force_a_rescan() {
        let mut app = App::new(HWND::default(), HWND::default());
        app.scanned = true;
        app.polling = true;
        app.start_poll(false);
        app.polling = false;
        assert_eq!(app.take_poll_request(false), Some(false));
    }

    #[test]
    fn autostart_query_ignores_stale_results_and_coalesces_requests() {
        let mut query = AutostartQuery::default();
        let first = query.start().unwrap();
        assert_eq!(query.start(), None);
        query.cancel();
        let second = query.start().unwrap();
        assert!(!query.finish(first));
        assert!(query.finish(second));
        assert!(!query.finish(second));
    }

    #[test]
    fn autostart_query_releases_a_worker_that_never_returns() {
        let mut query = AutostartQuery::default();
        let stale = query.start().unwrap();
        let future = Instant::now() + AUTOSTART_STUCK_AFTER + Duration::from_secs(1);
        assert!(query.timed_out_at(AUTOSTART_STUCK_AFTER, future));
        assert!(!query.finish(stale));
        assert!(query.start().is_some());
    }

    #[test]
    fn autostart_query_without_a_start_time_expires_instead_of_latching() {
        let mut query = AutostartQuery {
            active: Some(7),
            ..Default::default()
        };
        assert!(query.timed_out_at(AUTOSTART_STUCK_AFTER, Instant::now()));
        assert!(query.active.is_none());
    }

    #[test]
    fn poll_result_during_settle_window_keeps_device_change_retry_state() {
        let mut app = App::new(HWND::default(), HWND::default());
        app.settle_pending = true;
        app.device_change_pending = true;
        app.hid_retry_attempts = 1;

        app.evaluate_device_change_after_poll(false);

        assert!(app.device_change_pending);
        assert_eq!(app.hid_retry_attempts, 1);

        app.settle_pending = false;
        app.evaluate_device_change_after_poll(true);

        assert!(app.device_change_pending);
        assert_eq!(app.hid_retry_attempts, 1);
    }

    #[test]
    fn tray_mask_uses_word_aligned_rows() {
        let size = 40usize;
        let mut pixels = vec![0xFF00_0000u32; size * size];
        pixels[0] = 0; // top-left
        pixels[39] = 0; // top-right
        pixels[size + 1] = 0; // row 1, column 1

        let mask = icon_mask_bits(size as i32, &pixels);
        assert_eq!(mask.len(), size * 6);
        assert_eq!(mask[0], 0x80);
        assert_eq!(mask[4], 0x01);
        assert_eq!(mask[6], 0x40);
        assert_eq!(mask[12], 0);
    }

    #[test]
    fn watchdog_timer_delay_never_becomes_zero() {
        assert_eq!(watchdog_ms(Duration::ZERO), 1);
        assert_eq!(watchdog_ms(Duration::from_millis(1500)), 1500);
    }

    #[test]
    fn card_layout_has_equal_outer_margins() {
        for scale in [1.0, 1.25, 1.5, 2.0] {
            let layout = CardLayout::new(scale);
            assert_eq!(layout.name_y, layout.pad);
            assert_eq!(layout.btn_y + layout.btn_h + layout.pad, layout.h);
            let span = layout.w - 2 * layout.pad;
            let base = (span - 2 * layout.btn_gap) / 3;
            let rem = span - 2 * layout.btn_gap - 3 * base;
            let last_right = layout.pad + 2 * (base + layout.btn_gap) + base + rem;
            assert_eq!(layout.w - layout.pad, last_right);
        }
    }

    #[test]
    fn centered_x_uses_the_full_icon_rect_centre() {
        assert_eq!(centered_x(3424, 320), 1552);
        for center2 in [101, 3425] {
            let error = 2 * centered_x(center2, 320) + 320 - center2;
            assert!(error.abs() <= 1);
        }
    }

    #[test]
    fn tray_band_only_changes_at_colour_thresholds() {
        assert_eq!(tray_band(100, true), 4);
        assert_eq!(tray_band(50, true), 4);
        assert_eq!(tray_band(49, true), 3);
        assert_eq!(tray_band(30, true), 3);
        assert_eq!(tray_band(29, true), 2);
        assert_eq!(tray_band(15, true), 2);
        assert_eq!(tray_band(14, true), 1);
        assert_eq!(tray_band(-1, true), 0);
        assert_eq!(tray_band(80, false), 0);
    }

    #[test]
    fn tray_source_is_twice_the_shell_size_for_a_smooth_drag_preview() {
        assert_eq!(tray_render_size(16), 32);
        assert_eq!(tray_render_size(20), 40);
        assert_eq!(tray_render_size(24), 48);
        assert_eq!(tray_render_size(32), 64);
        assert_eq!(tray_render_size(8), 32);
        assert_eq!(tray_render_size(96), 128);
    }

    #[test]
    fn unchanged_retained_icon_does_not_touch_the_shell() {
        let mut calls = Vec::new();
        let outcome = reconcile_tray(true, false, |call| {
            calls.push(call);
            true
        });

        assert!(calls.is_empty());
        assert!(outcome.present);
        assert!(outcome.updated);
        assert!(!outcome.readded);
    }

    #[test]
    fn startup_adds_the_first_icon() {
        let mut calls = Vec::new();
        let outcome = reconcile_tray(false, true, |call| {
            calls.push(call);
            call == TrayCall::Add
        });

        assert_eq!(calls, vec![TrayCall::Add]);
        assert!(outcome.present);
        assert!(outcome.updated);
        assert!(outcome.readded);
    }

    #[test]
    fn taskbar_created_replay_keeps_a_retained_icon_tracked() {
        let mut calls = Vec::new();
        let outcome = reconcile_tray(false, false, |call| {
            calls.push(call);
            call == TrayCall::Modify
        });

        assert_eq!(calls, vec![TrayCall::Add, TrayCall::Modify]);
        assert!(outcome.present);
        assert!(outcome.updated);
        assert!(!outcome.readded);
    }

    #[test]
    fn transient_modify_failure_does_not_forget_a_retained_icon() {
        let mut calls = Vec::new();
        let outcome = reconcile_tray(true, true, |call| {
            calls.push(call);
            false
        });

        assert_eq!(
            calls,
            vec![TrayCall::Modify, TrayCall::Add, TrayCall::Modify]
        );
        assert!(outcome.present);
        assert!(!outcome.updated);
        assert!(!outcome.readded);
    }

    #[test]
    fn a_missing_icon_is_re_added_after_modify_fails() {
        let outcome = reconcile_tray(true, true, |call| call == TrayCall::Add);

        assert!(outcome.present);
        assert!(outcome.updated);
        assert!(outcome.readded);
    }

    #[test]
    fn card_anchor_is_frozen_until_a_real_layout_change() {
        let mut app = App::new(HWND::default(), HWND::default());
        app.tray_rect = RECT {
            left: 100,
            top: 20,
            right: 140,
            bottom: 60,
        };
        let opened = app.tray_rect_anchor().unwrap();
        app.card_anchor = Some(opened);
        assert_eq!(
            opened,
            CardAnchor {
                center2: 240,
                top: 20,
                bottom: 60,
            }
        );

        // Timer/tray maintenance can update the live rectangle; the open card keeps its anchor.
        app.tray_rect = RECT {
            left: 900,
            top: 500,
            right: 940,
            bottom: 540,
        };
        assert_eq!(app.card_anchor, Some(opened));

        // Only an explicit layout/DPI re-anchor resolves the new live rectangle.
        app.card_anchor = app.tray_rect_anchor();
        assert_eq!(
            app.card_anchor,
            Some(CardAnchor {
                center2: 1840,
                top: 500,
                bottom: 540,
            })
        );
    }

    #[test]
    fn cursor_anchor_is_a_centered_point() {
        let anchor = CardAnchor::from_point(POINT { x: 700, y: 40 });
        assert_eq!(
            anchor,
            CardAnchor {
                center2: 1400,
                top: 40,
                bottom: 40,
            }
        );
        assert_eq!(anchor.point(), POINT { x: 700, y: 40 });
    }

    #[test]
    fn tray_retry_backoff_is_bounded() {
        assert_eq!(tray_retry_delay_ms(0), 2_000);
        assert_eq!(tray_retry_delay_ms(1), 4_000);
        assert_eq!(tray_retry_delay_ms(2), 8_000);
        assert_eq!(tray_retry_delay_ms(3), 16_000);
        assert_eq!(tray_retry_delay_ms(4), 30_000);
        assert_eq!(tray_retry_delay_ms(50), 30_000);
    }

    #[test]
    fn autostart_query_watchdog_clears_pending_after_timeout() {
        let mut app = App::new(HWND::default(), HWND::default());
        let stale = app.autostart_query.start().unwrap();
        app.autostart_query.started = Some(Instant::now() - AUTOSTART_STUCK_AFTER);
        app.autostart_toggle_pending = Some(true);

        app.watchdog_autostart_query(false);

        assert!(app.autostart_query.active.is_none());
        assert_eq!(app.autostart_toggle_pending, None);
        // A late result from the expired query is ignored.
        app.on_autostart_result(stale, battery::platform::ui::AutostartState::On);
        assert!(app.autostart_query.active.is_none());
    }

    #[test]
    fn autostart_set_watchdog_clears_in_flight_state_after_timeout() {
        let mut app = App::new(HWND::default(), HWND::default());
        app.autostart_set = Some((3, true));
        app.autostart_set_started = Some(Instant::now() - AUTOSTART_STUCK_AFTER);

        app.watchdog_autostart_set(false);

        assert!(app.autostart_set.is_none());
        assert!(app.autostart_set_started.is_none());
        assert_eq!(app.autostart_set_next, 1);
    }

    #[test]
    fn scale_comes_from_the_monitor_dpi() {
        assert_eq!(scale_for_dpi(96), 1.0);
        assert_eq!(scale_for_dpi(120), 1.25);
        assert_eq!(scale_for_dpi(144), 1.5);
        assert_eq!(scale_for_dpi(192), 2.0);
        assert_eq!(scale_for_dpi(0), 1.0);
    }

    #[test]
    fn watchdog_releases_a_lost_poll_and_ignores_its_late_result() {
        let mut app = App::new(HWND::default(), HWND::default());
        app.polling = true;
        app.poll_generation = 7;
        app.poll_started = Some(Instant::now() - POLL_STUCK_AFTER);
        app.watchdog_poll(false);

        assert!(!app.polling);
        assert!(app.pending_poll);
        assert!(app.pending_rescan);
        assert_eq!(app.poll_generation, 8);

        // The old worker may still finish; its generation is no longer current.
        app.on_result(7, Some(Vec::new()));
        assert!(app.pending_poll);
        assert!(!app.polling);
    }

    #[test]
    fn start_poll_recovers_when_no_worker_can_be_started() {
        let mut app = App::new(HWND::default(), HWND::default());
        app.scanned = true;
        app.start_poll(true);

        assert!(!app.polling);
        assert!(app.pending_poll);
        assert!(app.pending_rescan);
    }

    #[test]
    fn autostart_switch_click_never_starts_a_state_query() {
        let mut app = App::new(HWND::default(), HWND::default());

        app.toggle_autostart_state(None);
        assert!(app.autostart_query.active.is_none());
        assert_eq!(app.autostart_query.next, 0);
        assert!(app.autostart_query.started.is_none());
        assert_eq!(app.autostart_toggle_pending, None);

        let seq = app.autostart_query.start().unwrap();
        app.toggle_autostart_state(None);
        assert_eq!(app.autostart_query.active, Some(seq));
        assert_eq!(app.autostart_query.next, seq);
        assert_eq!(app.autostart_toggle_pending, Some(true));
    }

    #[test]
    fn autostart_workers_release_their_busy_state_when_they_cannot_start() {
        let mut app = App::new(HWND::default(), HWND::default());

        app.start_autostart_set(true);
        assert!(app.autostart_set.is_none());

        app.request_autostart_refresh();
        assert!(app.autostart_query.active.is_none());
    }

    #[test]
    fn dot_center_ignores_faint_descender_rows() {
        let m = Mask {
            w: 1,
            h: 5,
            a: vec![255, 255, 255, 8, 8],
        };
        assert_eq!(m.visual_center_y(), 1.5);
    }

    #[test]
    fn empty_mask_uses_its_geometric_center() {
        let m = Mask {
            w: 2,
            h: 6,
            a: vec![0; 12],
        };
        assert_eq!(m.visual_center_y(), 3.0);
    }

    #[test]
    fn mouse_pos_decodes_signed_client_coordinates() {
        assert_eq!(mouse_pos(LPARAM(0x0040_0030)), (0x30, 0x40));
        let negative =
            LPARAM(((-5i16 as u16 as u32) | ((-10i16 as u16 as u32) << 16)) as i32 as isize);
        assert_eq!(mouse_pos(negative), (-5, -10));
        assert_eq!(mouse_pos(LPARAM(0)), (0, 0));
    }

    #[test]
    fn nested_main_messages_are_deferred_without_stale_lparams() {
        let lp = LPARAM(0x1234);
        for msg in [
            WM_POLL_DONE,
            WM_AUTOSTART_DONE,
            WM_AUTOSTART_SET_DONE,
            WM_TRAY,
            WM_DISMISS_CARD,
            WM_TIMER,
        ] {
            assert_eq!(deferred_main_lparam(msg, lp, 0), Some(lp));
        }
        for msg in [
            WM_DEVICECHANGE_MSG,
            WM_POWERBROADCAST_MSG,
            WM_SETTINGCHANGE,
            WM_DISPLAYCHANGE,
        ] {
            assert_eq!(deferred_main_lparam(msg, lp, 0), Some(LPARAM(0)));
        }
        assert_eq!(deferred_main_lparam(0xC123, lp, 0xC123), Some(LPARAM(0)));
        assert_eq!(deferred_main_lparam(0xC123, lp, 0), None);
        assert_eq!(deferred_main_lparam(0x9999, lp, 0xC123), None);
    }

    #[test]
    fn nested_window_procedures_can_detect_an_active_app_borrow() {
        APP.with(|cell| {
            assert!(!app_is_borrowed());
            let guard = cell.borrow_mut();
            assert!(app_is_borrowed());
            drop(guard);
            assert!(!app_is_borrowed());
        });
    }
}
