//! Device model and the Razer mouse polling chain.

use std::collections::BTreeSet;
use std::sync::atomic::{AtomicU64, Ordering};

use self::hid::HidColl;
use crate::logging;

/// One battery-powered mouse, as seen during a single poll.
#[derive(Clone, Debug)]
pub struct DeviceStatus {
    /// Stable identity across polls.
    pub key: String,
    pub name: String,
    /// Mouse brand read from the HID manufacturer string (with a vendor fallback).
    pub brand: String,
    /// 0..=100, or -1 when unknown right now.
    pub percent: i32,
    /// false: receiver present, mouse switched off.
    pub connected: bool,
    /// Keep showing the last value this long if the device stops answering.
    pub grace_sec: u32,
    /// The USB / HID product (vid, pid) the device is read through - its receiver or cable.
    /// When that hardware is gone, the device is gone too (not "asleep").
    pub hw: Option<(u16, u16)>,
}

impl Default for DeviceStatus {
    fn default() -> Self {
        Self {
            key: String::new(),
            name: String::new(),
            brand: String::new(),
            percent: -1,
            connected: true,
            grace_sec: 0,
            hw: None,
        }
    }
}

/// Brand used as the tray icon's accessibility (UIA) name. The HID manufacturer string is used
/// directly; only when it is empty or unavailable does the Razer vendor id fall back to the known
/// brand name.
pub fn mouse_brand(manufacturer: &str, vid: u16) -> String {
    let manufacturer = manufacturer.trim();
    if !manufacturer.is_empty() {
        return manufacturer.to_owned();
    }
    match vid {
        0x1532 => "Razer".to_owned(),
        _ => String::new(),
    }
}

/// Shared state handed to the driver. A driver claims a (vid, pid) once it has handled it.
#[derive(Default)]
pub struct PollContext {
    pub colls: Vec<HidColl>,
    pub claimed: BTreeSet<(u16, u16)>,
    pub out: Vec<DeviceStatus>,
}

impl PollContext {
    pub fn is_claimed(&self, vid: u16, pid: u16) -> bool {
        self.claimed.contains(&(vid, pid))
    }
    pub fn claim(&mut self, vid: u16, pid: u16) {
        self.claimed.insert((vid, pid));
    }
    pub fn add(&mut self, mut s: DeviceStatus, vid: u16, pid: u16) {
        if s.hw.is_none() {
            s.hw = Some((vid, pid));
        }
        self.out.push(s);
        self.claim(vid, pid);
    }
    /// Distinct (vid, pid) pairs of one vendor that are not claimed yet.
    pub fn products(&self, vid: u16) -> Vec<(u16, u16)> {
        let set: BTreeSet<(u16, u16)> = self
            .colls
            .iter()
            .filter(|c| c.vid == vid && !self.is_claimed(c.vid, c.pid))
            .map(|c| (c.vid, c.pid))
            .collect();
        set.into_iter().collect()
    }
    /// Collections of one product matching `pred` (cloned so the driver can mutate the context).
    pub fn find(&self, vid: u16, pid: u16, pred: impl Fn(&HidColl) -> bool) -> Vec<HidColl> {
        self.colls
            .iter()
            .filter(|c| c.vid == vid && c.pid == pid && pred(c))
            .cloned()
            .collect()
    }
}

/// HID collections from the last enumeration. Enumerating opens every HID device on the system,
/// so a periodic battery read reuses this list; it is rebuilt on a rescan (device change, manual
/// "Refresh devices", start-up) and at least every RESCAN_AFTER.
static HID_CACHE: std::sync::Mutex<Option<HidCache>> = std::sync::Mutex::new(None);
/// Monotonic token for enumeration attempts. Enumeration runs outside the cache lock so a slow
/// or stuck worker cannot block the UI or newer polls; a result may only replace the cache if it
/// is the newest attempt, or if every newer attempt failed and this one is the newest trusted
/// result that actually committed.
static HID_ENUM_ATTEMPT: AtomicU64 = AtomicU64::new(0);
/// Highest attempt that supplied a trustworthy (path list + collections) result. A slow older
/// attempt may still fill an empty/stale cache if the newer attempt failed, but must never replace
/// a newer committed result.
static HID_ENUM_COMMITTED: AtomicU64 = AtomicU64::new(0);
const RESCAN_AFTER: std::time::Duration = std::time::Duration::from_secs(10 * 60);

struct HidCache {
    at: std::time::Instant,
    /// Retry the enumeration on the next poll after a transient failure instead of trusting the
    /// previous list for the full rescan interval.
    stale: bool,
    /// Razer interface paths present at the last enumeration (sorted).
    paths: Vec<String>,
    colls: Vec<HidColl>,
}

fn hid_collections(rescan: bool) -> Vec<HidColl> {
    // This build only reads Razer devices. Restricting the path comparison to the Razer VID
    // keeps unrelated HID changes from invalidating the Razer cache. The SetupAPI path query
    // does not open devices and runs outside the cache lock.
    let paths = hid::interface_paths(Some(0x1532));
    let Some(paths) = paths else {
        // `enum_hid` could still run, but a successful enumeration would be discarded because
        // there is no path snapshot to validate it against. Keep the last good cache and mark
        // it stale instead of doing pointless device I/O on every poll.
        let mut cache = HID_CACHE.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(c) = cache.as_mut() {
            c.stale = true;
        }
        logging::warn(
            "HID interface path list unavailable; keeping cached HID collections and marking cache stale",
        );
        return cache.as_ref().map(|c| c.colls.clone()).unwrap_or_default();
    };
    {
        let cache = HID_CACHE.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(c) = cache.as_ref()
            && !rescan
            && !c.stale
            && c.at.elapsed() < RESCAN_AFTER
            && c.paths.as_slice() == paths.as_slice()
        {
            logging::info(&format!(
                "HID cache hit: {} Razer collection(s), age {:.1}s",
                c.colls.len(),
                c.at.elapsed().as_secs_f32()
            ));
            return c.colls.clone();
        }
    }
    // Only Razer devices have a driver here. Filtering by vendor avoids opening every HID
    // collection on the system during a rescan (notably right after wake or reconnecting). The
    // cache lock is released while interfaces are opened, so a hung open cannot stall other
    // polls or UI cache reads; attempt ordering prevents an older result from overwriting a newer
    // one.
    logging::info(&format!(
        "enumerating Razer HID collections (rescan={rescan}, path_count={})",
        paths.len()
    ));
    let attempt = HID_ENUM_ATTEMPT
        .fetch_add(1, Ordering::SeqCst)
        .wrapping_add(1);
    let colls = hid::enum_hid(Some(0x1532));
    let mut cache = HID_CACHE.lock().unwrap_or_else(|e| e.into_inner());
    let latest = HID_ENUM_ATTEMPT.load(Ordering::SeqCst);
    let committed = HID_ENUM_COMMITTED.load(Ordering::SeqCst);
    let (result, committed) =
        commit_hid_enumeration(&mut cache, attempt, latest, committed, Some(paths), colls);
    HID_ENUM_COMMITTED.store(committed, Ordering::SeqCst);
    logging::info(&format!(
        "HID enumeration complete: {} collection(s), stale={}",
        result.len(),
        cache.as_ref().is_some_and(|c| c.stale)
    ));
    result
}

/// Applies an enumeration result if it is still the newest attempt. A superseded attempt
/// (typically a worker that stalled past the poll watchdog and woke after a fresh poll started)
/// must keep its hands off the cache and returns the current cached collections instead.
///
/// The exception is an older *trusted* result when no newer attempt has committed a trusted
/// result yet (for example the newer attempt's SetupAPI enumeration failed): that older result
/// fills the cache instead of being thrown away. `committed` is the highest trusted attempt
/// already applied; the returned value updates it.
fn commit_hid_enumeration(
    cache: &mut Option<HidCache>,
    attempt: u64,
    latest: u64,
    committed: u64,
    paths: Option<Vec<String>>,
    colls: Option<Vec<HidColl>>,
) -> (Vec<HidColl>, u64) {
    let trusted = paths.is_some() && colls.is_some();
    if attempt != latest && (!trusted || attempt <= committed) {
        logging::warn(&format!(
            "discarding superseded HID enumeration attempt {attempt} (latest={latest}, committed={committed}, trusted={trusted})"
        ));
        let current = cache.as_ref().map(|c| c.colls.clone()).unwrap_or_default();
        return (current, committed);
    }
    let result = update_hid_cache(cache, paths, colls);
    let committed = if trusted {
        committed.max(attempt)
    } else {
        committed
    };
    (result, committed)
}

/// Replaces the cache only with a trustworthy result. A missing path list, or a non-empty path
/// list that produced no collections, is treated as a transient enumeration failure: the previous
/// devices stay visible until a later poll can confirm that the hardware really disappeared.
fn update_hid_cache(
    cache: &mut Option<HidCache>,
    paths: Option<Vec<String>>,
    colls: Option<Vec<HidColl>>,
) -> Vec<HidColl> {
    fn keep_and_retry(cache: &mut Option<HidCache>) -> Vec<HidColl> {
        if let Some(c) = cache.as_mut() {
            c.stale = true;
        }
        cache.as_ref().map(|c| c.colls.clone()).unwrap_or_default()
    }

    let Some(paths) = paths else {
        logging::warn(
            "HID interface path list unavailable; keeping cached HID collections and marking cache stale",
        );
        return keep_and_retry(cache);
    };
    let Some(mut colls) = colls else {
        logging::warn(&format!(
            "HID enumeration failed (path_count={}); keeping cached HID collections and marking cache stale",
            paths.len()
        ));
        return keep_and_retry(cache);
    };

    // A successful-looking but partial enumeration must not evict a device whose interface path
    // is still present. This happens when one HID open/attribute query fails while another succeeds.
    // Only paths that unambiguously belong to Razer can make the cache stale: unparseable paths are
    // deliberately kept in `interface_paths`, and `enum_hid` may skip them as non-Razer forever.
    let mut stale = false;
    let mut reused = 0usize;
    if let Some(previous) = cache.as_ref() {
        for old in &previous.colls {
            let still_present = paths
                .iter()
                .any(|path| path.eq_ignore_ascii_case(&old.path));
            let enumerated = colls
                .iter()
                .any(|new| new.path.eq_ignore_ascii_case(&old.path));
            if still_present && !enumerated {
                reused += 1;
                colls.push(old.clone());
                // Every cached collection is Razer-only. Check the stored VID as well as the
                // path text so a reused collection with an unparseable path still forces a
                // quick retry instead of being trusted for the full rescan interval.
                stale |= old.vid == 0x1532 || hid::path_vid(&old.path) == Some(0x1532);
            }
        }
    }
    let unenumerated_razer = paths
        .iter()
        .filter(|path| {
            hid::path_vid(path) == Some(0x1532)
                && !colls
                    .iter()
                    .any(|coll| coll.path.eq_ignore_ascii_case(path))
        })
        .count();
    if unenumerated_razer > 0 {
        // There is no previous collection to reuse yet; retry the enumeration next time instead of
        // caching the partial result as if it were complete.
        stale = true;
    }
    if reused > 0 || unenumerated_razer > 0 {
        logging::warn(&format!(
            "HID enumeration partial: path_count={}, collections={}, reused={reused}, unenumerated_razer_paths={unenumerated_razer}, stale={stale}; will retry",
            paths.len(),
            colls.len()
        ));
    }

    *cache = Some(HidCache {
        at: std::time::Instant::now(),
        stale,
        paths,
        colls: colls.clone(),
    });
    colls
}

/// What to do with a device that was shown before but is missing from the latest read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Missing {
    /// Gone: unplugged receiver / cable.
    Remove,
    /// Its receiver is still there and the mouse sleeps: keep the last value, dimmed.
    Asleep,
    /// Its hardware is still there and it missed one answer: keep the last value as it was.
    Keep,
}

/// Decides about a device missing from a read. `hw` is the hardware it is read through and
/// `hw_present` whether that hardware is still plugged in; `age_sec` is the time since it last
/// answered.
pub fn missing_device(
    hw: Option<(u16, u16)>,
    hw_present: bool,
    grace_sec: u32,
    age_sec: u64,
    min_grace_sec: u64,
) -> Missing {
    if hw.is_none() || !hw_present {
        return Missing::Remove;
    }
    if grace_sec > 0 && age_sec < grace_sec as u64 {
        Missing::Asleep
    } else if age_sec < min_grace_sec {
        Missing::Keep
    } else {
        Missing::Remove
    }
}

/// Whether a HID product (vid, pid) was present in the latest device enumeration.
pub fn hid_present(id: (u16, u16)) -> bool {
    let cache = HID_CACHE.lock().unwrap_or_else(|e| e.into_inner());
    cache
        .as_ref()
        .is_some_and(|c| c.colls.iter().any(|c| (c.vid, c.pid) == id))
}

/// Whether the hardware for a particular status was present in the latest enumeration.
pub fn hid_device_present(status: &DeviceStatus) -> bool {
    status.hw.is_some_and(hid_present)
}

/// Whether the last HID enumeration was partial/untrusted and should be retried quickly after
/// a physical device-change event.
pub fn hid_cache_stale() -> bool {
    let cache = HID_CACHE.lock().unwrap_or_else(|e| e.into_inner());
    cache.as_ref().is_some_and(|c| c.stale)
}

/// Queries Razer mice. `rescan` = enumerate the HID devices again; otherwise the list from the
/// last enumeration is reused (only the battery levels are read). Blocking; call from a worker
/// thread.
pub fn poll_devices(rescan: bool) -> Vec<DeviceStatus> {
    let mut ctx = PollContext {
        colls: hid_collections(rescan),
        ..Default::default()
    };
    razer::poll(&mut ctx);
    logging::info(&format!(
        "device poll finished (rescan={rescan}): {} collection(s) available, {} device(s) reported",
        ctx.colls.len(),
        ctx.out.len()
    ));
    ctx.out
}

#[cfg(test)]
mod missing_tests {
    use super::*;
    const RX: Option<(u16, u16)> = Some((0x1532, 0x00B8));

    #[test]
    fn unplugged_receiver_removes_at_once() {
        assert_eq!(missing_device(RX, false, 1800, 5, 150), Missing::Remove);
    }

    #[test]
    fn sleeping_mouse_on_a_plugged_receiver_is_asleep() {
        assert_eq!(missing_device(RX, true, 1800, 120, 150), Missing::Asleep);
        assert_eq!(missing_device(RX, true, 1800, 1801, 150), Missing::Remove);
    }

    #[test]
    fn one_missed_answer_keeps_the_value_briefly() {
        assert_eq!(missing_device(RX, true, 0, 60, 150), Missing::Keep);
        assert_eq!(missing_device(RX, true, 0, 151, 150), Missing::Remove);
    }

    #[test]
    fn missing_hardware_is_removed() {
        assert_eq!(missing_device(None, false, 300, 1, 150), Missing::Remove);
    }
}

#[cfg(test)]
mod brand_tests {
    use super::mouse_brand;

    #[test]
    fn manufacturer_string_is_used_directly() {
        assert_eq!(mouse_brand("Razer", 0x1532), "Razer");
        assert_eq!(mouse_brand("  Logitech  ", 0x046D), "Logitech");
    }

    #[test]
    fn empty_manufacturer_falls_back_by_vendor() {
        assert_eq!(mouse_brand("", 0x1532), "Razer");
        assert_eq!(mouse_brand("   ", 0x1532), "Razer");
        assert_eq!(mouse_brand("", 0x046D), "");
    }
}

#[cfg(test)]
mod cache_tests {
    use super::{HidCache, commit_hid_enumeration, update_hid_cache};
    use crate::device::hid::HidColl;
    use std::time::Instant;

    fn coll(path: &str) -> HidColl {
        HidColl {
            path: path.to_string(),
            ..Default::default()
        }
    }

    fn cache(path: &str) -> Option<HidCache> {
        Some(HidCache {
            at: Instant::now(),
            stale: false,
            paths: vec![path.to_string()],
            colls: vec![coll(path)],
        })
    }

    #[test]
    fn failed_or_empty_enumeration_keeps_the_previous_devices() {
        let mut cached = cache("old");
        let old = update_hid_cache(&mut cached, Some(vec!["old".to_string()]), Some(Vec::new()));
        assert_eq!(old.len(), 1);
        assert_eq!(old[0].path, "old");

        let old = update_hid_cache(&mut cached, None, None);
        assert_eq!(old.len(), 1);
        assert_eq!(old[0].path, "old");
        assert!(
            cached
                .as_ref()
                .is_some_and(|c| c.colls.len() == 1 && c.stale)
        );
    }

    #[test]
    fn confirmed_empty_enumeration_clears_the_cache() {
        let mut cached = cache("old");
        let empty = update_hid_cache(&mut cached, Some(Vec::new()), Some(Vec::new()));
        assert!(empty.is_empty());
        assert!(
            cached
                .as_ref()
                .is_some_and(|c| c.paths.is_empty() && c.colls.is_empty())
        );
    }

    #[test]
    fn partial_enumeration_keeps_the_missing_present_path() {
        const FIRST: &str = r"\\?\HID#VID_1532&PID_00B8&MI_02&Col01#7&1&0&0000";
        const SECOND: &str = r"\\?\HID#VID_1532&PID_00B8&MI_02&Col02#7&2&0&0000";
        let mut cached = Some(HidCache {
            at: Instant::now(),
            stale: false,
            paths: vec![FIRST.to_string(), SECOND.to_string()],
            colls: vec![coll(FIRST), coll(SECOND)],
        });
        let merged = update_hid_cache(
            &mut cached,
            Some(vec![FIRST.to_string(), SECOND.to_string()]),
            Some(vec![coll(FIRST)]),
        );
        assert_eq!(merged.len(), 2);
        assert!(merged.iter().any(|c| c.path == SECOND));
        assert!(cached.as_ref().is_some_and(|c| c.stale));
    }

    #[test]
    fn unparseable_non_razer_path_does_not_keep_the_cache_stale() {
        const UNKNOWN: &str = r"\\?\HID#NoVendorInThisPath#7&3&0&0000";
        let mut cached = Some(HidCache {
            at: Instant::now(),
            stale: false,
            paths: vec![UNKNOWN.to_string()],
            colls: vec![coll(UNKNOWN)],
        });
        let merged = update_hid_cache(
            &mut cached,
            Some(vec![UNKNOWN.to_string()]),
            Some(Vec::new()),
        );
        assert_eq!(merged.len(), 1);
        assert!(cached.as_ref().is_some_and(|c| !c.stale));
    }

    #[test]
    fn reused_razer_collection_is_stale_even_with_an_unparseable_path() {
        const UNKNOWN: &str = r"\\?\HID#NoVendorInThisPath#7&3&0&0000";
        let mut old = coll(UNKNOWN);
        old.vid = 0x1532;
        let mut cached = Some(HidCache {
            at: Instant::now(),
            stale: false,
            paths: vec![UNKNOWN.to_string()],
            colls: vec![old],
        });
        let merged = update_hid_cache(
            &mut cached,
            Some(vec![UNKNOWN.to_string()]),
            Some(Vec::new()),
        );
        assert_eq!(merged.len(), 1);
        assert!(cached.as_ref().is_some_and(|c| c.stale));
    }

    #[test]
    fn superseded_enumeration_does_not_overwrite_a_newer_committed_cache() {
        let mut cached = cache("old");
        let (stale, committed) = commit_hid_enumeration(
            &mut cached,
            1,
            2,
            2,
            Some(vec!["new".to_string()]),
            Some(vec![coll("new")]),
        );
        assert_eq!(stale.len(), 1);
        assert_eq!(stale[0].path, "old");
        assert_eq!(committed, 2);
        assert!(cached.as_ref().is_some_and(|c| {
            c.colls.len() == 1 && c.colls[0].path == "old" && c.paths == ["old"]
        }));

        let (fresh, committed) = commit_hid_enumeration(
            &mut cached,
            2,
            2,
            committed,
            Some(vec!["new".to_string()]),
            Some(vec![coll("new")]),
        );
        assert_eq!(fresh.len(), 1);
        assert_eq!(fresh[0].path, "new");
        assert_eq!(committed, 2);
        assert!(cached.as_ref().is_some_and(|c| {
            c.colls.len() == 1 && c.colls[0].path == "new" && c.paths == ["new"]
        }));
    }

    #[test]
    fn older_trusted_enumeration_fills_cache_when_newer_attempt_failed() {
        let mut cached = cache("old");
        // Attempt 2 is newest but fails before producing collections: cache stays stale/old and
        // the committed marker must not advance.
        let (kept, committed) =
            commit_hid_enumeration(&mut cached, 2, 2, 0, Some(vec!["old".to_string()]), None);
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0].path, "old");
        assert_eq!(committed, 0);
        assert!(cached.as_ref().is_some_and(|c| c.stale));

        // The older attempt (1) finally returns a trusted enumeration. Since no newer attempt
        // committed anything, it is applied instead of being discarded.
        let (fresh, committed) = commit_hid_enumeration(
            &mut cached,
            1,
            2,
            committed,
            Some(vec!["new".to_string()]),
            Some(vec![coll("new")]),
        );
        assert_eq!(fresh.len(), 1);
        assert_eq!(fresh[0].path, "new");
        assert_eq!(committed, 1);
        assert!(
            cached
                .as_ref()
                .is_some_and(|c| { !c.stale && c.colls.len() == 1 && c.colls[0].path == "new" })
        );
    }

    #[test]
    fn older_failed_enumeration_does_not_touch_the_cache() {
        let mut cached = cache("old");
        let (kept, committed) =
            commit_hid_enumeration(&mut cached, 1, 2, 0, Some(vec!["old".to_string()]), None);
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0].path, "old");
        assert_eq!(committed, 0);
        assert!(cached.as_ref().is_some_and(|c| !c.stale));
    }
}

pub mod hid {
    //! Thin Win32 HID layer (feature reports only).
    use std::ffi::c_void;
    use std::mem::size_of;

    use windows::Win32::Devices::DeviceAndDriverInstallation::{
        CM_GET_DEVICE_INTERFACE_LIST_PRESENT, CM_Get_Device_Interface_List_SizeW,
        CM_Get_Device_Interface_ListW, CR_SUCCESS, DIGCF_DEVICEINTERFACE, DIGCF_PRESENT,
        SP_DEVICE_INTERFACE_DATA, SP_DEVICE_INTERFACE_DETAIL_DATA_W, SetupDiDestroyDeviceInfoList,
        SetupDiEnumDeviceInterfaces, SetupDiGetClassDevsW, SetupDiGetDeviceInterfaceDetailW,
    };
    use windows::Win32::Devices::HumanInterfaceDevice::{
        HIDD_ATTRIBUTES, HIDP_CAPS, HIDP_STATUS_SUCCESS, HidD_FreePreparsedData,
        HidD_GetAttributes, HidD_GetFeature, HidD_GetHidGuid, HidD_GetManufacturerString,
        HidD_GetPreparsedData, HidD_GetProductString, HidD_SetFeature, HidP_GetCaps,
        PHIDP_PREPARSED_DATA,
    };
    use windows::Win32::Foundation::{CloseHandle, HANDLE};
    use windows::Win32::Storage::FileSystem::{
        CreateFileW, FILE_FLAGS_AND_ATTRIBUTES, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
    };
    use windows::core::{HSTRING, PCWSTR};

    use crate::logging;

    /// One HID top-level collection.
    #[derive(Clone, Debug, Default)]
    pub struct HidColl {
        pub path: String,
        /// Product string, read while enumeration already has the handle open.
        pub product: String,
        /// Manufacturer string (mouse brand), read while enumeration has the handle open.
        pub manufacturer: String,
        pub vid: u16,
        pub pid: u16,
        pub usage_page: u16,
        pub usage_id: u16,
        pub feature_len: u16,
    }

    impl HidColl {
        pub fn page(&self) -> u16 {
            self.usage_page
        }
        pub fn usage(&self) -> u16 {
            self.usage_id
        }
        pub fn feat_len(&self) -> u16 {
            self.feature_len
        }
    }

    /// Vendor id embedded in a HID interface path (e.g. `\\?\HID#VID_1532&PID_00B8...`).
    /// Used to skip opening every HID collection on the system just to read its ids.
    pub(super) fn path_vid(path: &str) -> Option<u16> {
        let lower = path.to_ascii_lowercase();
        let start = lower.find("vid_")? + 4;
        u16::from_str_radix(lower.get(start..start + 4)?, 16).ok()
    }

    fn open_raw(path: &str) -> Option<HANDLE> {
        unsafe {
            CreateFileW(
                &HSTRING::from(path),
                0,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                None,
                OPEN_EXISTING,
                FILE_FLAGS_AND_ATTRIBUTES(0),
                None,
            )
            .ok()
            .filter(|h| !h.is_invalid())
        }
    }

    /// Paths of present HID interfaces (sorted). With `vendor`, only paths for that vendor are
    /// returned, so a cache used by a single-vendor driver is not invalidated by unrelated devices.
    /// Cheap: SetupAPI only, no device is opened - used to notice that a device was plugged in or
    /// removed between two reads. `None` means the interface list could not be queried; it must not
    /// be confused with an empty list.
    pub fn interface_paths(vendor: Option<u16>) -> Option<Vec<String>> {
        let flags = CM_GET_DEVICE_INTERFACE_LIST_PRESENT;
        let guid = unsafe { HidD_GetHidGuid() };
        let mut out = Vec::new();
        let mut success = false;
        // The list can grow between the two calls: ask again then.
        for _ in 0..3 {
            let mut len = 0;
            let size_status = unsafe {
                CM_Get_Device_Interface_List_SizeW(&mut len, &guid, PCWSTR::null(), flags)
            };
            if size_status != CR_SUCCESS {
                logging::warn(&format!(
                    "CM_Get_Device_Interface_List_SizeW failed: status={size_status:?}"
                ));
                break;
            }
            let mut buf = vec![0u16; len as usize];
            let list_status =
                unsafe { CM_Get_Device_Interface_ListW(&guid, PCWSTR::null(), &mut buf, flags) };
            if list_status == CR_SUCCESS {
                out.extend(
                    buf.split(|&c| c == 0)
                        .filter(|p| !p.is_empty())
                        .map(String::from_utf16_lossy)
                        // A path without a parseable VID is kept: enum_hid still opens it and checks
                        // the attributes, so it must not disappear from the path cache.
                        .filter(|path| match (vendor, path_vid(path)) {
                            (Some(want), Some(vid)) => vid == want,
                            _ => true,
                        }),
                );
                success = true;
                break;
            }
            logging::warn(&format!(
                "CM_Get_Device_Interface_ListW failed: status={list_status:?}"
            ));
        }
        out.sort();
        success.then_some(out)
    }

    /// Enumerates HID collections. With `vendor`, non-matching paths are skipped before they are
    /// opened, which keeps a rescan from touching every HID device on the system during wake/connect.
    /// `None` means SetupAPI could not even open the device list; an empty `Some` is a valid result.
    pub fn enum_hid(vendor: Option<u16>) -> Option<Vec<HidColl>> {
        let mut out = Vec::new();
        unsafe {
            let guid = HidD_GetHidGuid();
            let Ok(di) = SetupDiGetClassDevsW(
                Some(&guid),
                PCWSTR::null(),
                None,
                DIGCF_PRESENT | DIGCF_DEVICEINTERFACE,
            ) else {
                logging::error(&format!(
                    "SetupDiGetClassDevsW failed: win32_error={}",
                    windows::Win32::Foundation::GetLastError().0
                ));
                return None;
            };
            let mut ifd = SP_DEVICE_INTERFACE_DATA {
                cbSize: size_of::<SP_DEVICE_INTERFACE_DATA>() as u32,
                ..Default::default()
            };
            let mut i = 0;
            while SetupDiEnumDeviceInterfaces(di, None, &guid, i, &mut ifd).is_ok() {
                i += 1;
                let mut need = 0u32;
                let _ = SetupDiGetDeviceInterfaceDetailW(di, &ifd, None, 0, Some(&mut need), None);
                if need == 0 {
                    continue;
                }
                // u32-aligned buffer for the variable-length detail struct.
                let mut buf = vec![0u32; (need as usize).div_ceil(4)];
                let det = buf.as_mut_ptr() as *mut SP_DEVICE_INTERFACE_DETAIL_DATA_W;
                (*det).cbSize = size_of::<SP_DEVICE_INTERFACE_DETAIL_DATA_W>() as u32;
                if SetupDiGetDeviceInterfaceDetailW(di, &ifd, Some(det), need, None, None).is_err()
                {
                    continue;
                }
                let path = PCWSTR((*det).DevicePath.as_ptr())
                    .to_string()
                    .unwrap_or_default();
                if let (Some(want), Some(vid)) = (vendor, path_vid(&path))
                    && vid != want
                {
                    continue;
                }
                let Some(h) = open_raw(&path) else {
                    if vendor.is_some() {
                        logging::warn(&format!("failed to open HID interface: {path}"));
                    }
                    continue;
                };
                let mut c = HidColl {
                    path,
                    ..Default::default()
                };
                let mut a = HIDD_ATTRIBUTES {
                    Size: size_of::<HIDD_ATTRIBUTES>() as u32,
                    ..Default::default()
                };
                if HidD_GetAttributes(h, &mut a) {
                    c.vid = a.VendorID;
                    c.pid = a.ProductID;
                }
                if vendor.is_some_and(|want| c.vid != want) {
                    let _ = CloseHandle(h);
                    continue;
                }
                let mut pp = PHIDP_PREPARSED_DATA::default();
                if !HidD_GetPreparsedData(h, &mut pp) {
                    // Do not cache a collection with a zero feature length: that would hide a
                    // transient HID failure for the entire cache lifetime instead of letting
                    // the partial-enumeration check mark the cache stale and retry.
                    logging::warn(&format!(
                        "failed to get HID preparsed data (win32_error={}): {}",
                        windows::Win32::Foundation::GetLastError().0,
                        c.path
                    ));
                    let _ = CloseHandle(h);
                    continue;
                }
                let mut caps = HIDP_CAPS::default();
                let caps_status = HidP_GetCaps(pp, &mut caps);
                let _ = HidD_FreePreparsedData(pp);
                if caps_status != HIDP_STATUS_SUCCESS {
                    logging::warn(&format!(
                        "HidP_GetCaps failed (status={:#X}): {}",
                        caps_status.0, c.path
                    ));
                    let _ = CloseHandle(h);
                    continue;
                }
                c.usage_page = caps.UsagePage;
                c.usage_id = caps.Usage;
                c.feature_len = caps.FeatureReportByteLength;
                c.product = read_product_string(h);
                c.manufacturer = read_manufacturer_string(h);
                let _ = CloseHandle(h);
                out.push(c);
            }
            let _ = SetupDiDestroyDeviceInfoList(di);
        }
        Some(out)
    }

    /// An open HID collection. Closed on drop.
    pub struct HidDev {
        h: HANDLE,
        feat_len: u16,
    }

    // HANDLEs are plain kernel handles; the device is only used from one thread at a time.
    unsafe impl Send for HidDev {}

    impl HidDev {
        /// Zero access: enough for feature reports, works on mice/keyboards Windows holds exclusively.
        pub fn open_feature_only(c: &HidColl) -> Option<Self> {
            open_raw(&c.path).map(|h| Self {
                h,
                feat_len: c.feat_len(),
            })
        }

        pub fn set_feature(&self, data: &[u8]) -> bool {
            let len = self.feat_len as usize;
            if len == 0 {
                return false;
            }
            let mut buf = vec![0u8; len];
            let n = data.len().min(len);
            buf[..n].copy_from_slice(&data[..n]);
            unsafe { HidD_SetFeature(self.h, buf.as_ptr() as *const c_void, buf.len() as u32) }
        }

        /// out[0] = report ID.
        pub fn get_feature(&self, report_id: u8) -> Option<Vec<u8>> {
            let len = self.feat_len as usize;
            if len == 0 {
                return None;
            }
            let mut out = vec![0u8; len];
            out[0] = report_id;
            unsafe { HidD_GetFeature(self.h, out.as_mut_ptr() as *mut c_void, len as u32) }
                .then_some(out)
        }
    }

    impl Drop for HidDev {
        fn drop(&mut self) {
            unsafe {
                let _ = CloseHandle(self.h);
            }
        }
    }

    fn read_hid_string(h: HANDLE, read: unsafe fn(HANDLE, *mut c_void, u32) -> bool) -> String {
        let mut buf = [0u16; 128];
        let ok = unsafe {
            read(
                h,
                buf.as_mut_ptr() as *mut c_void,
                (buf.len() * 2 - 2) as u32,
            )
        };
        if !ok {
            return String::new();
        }
        crate::platform::util::from_wide(&buf)
            .trim_end()
            .to_string()
    }

    fn read_product_string(h: HANDLE) -> String {
        read_hid_string(h, HidD_GetProductString)
    }

    fn read_manufacturer_string(h: HANDLE) -> String {
        read_hid_string(h, HidD_GetManufacturerString)
    }

    #[cfg(test)]
    mod tests {
        /// The cached HID list is renewed when these change, so they must name what enumeration opens
        /// (on a machine without HID devices both are empty).
        #[test]
        fn interface_paths_cover_the_enumeration() {
            let all: Vec<String> = super::interface_paths(None)
                .expect("HID interface list")
                .iter()
                .map(|p| p.to_ascii_lowercase())
                .collect();
            assert!(
                super::enum_hid(None)
                    .expect("HID enumeration")
                    .iter()
                    .all(|c| all.contains(&c.path.to_ascii_lowercase()))
            );
            let razer: Vec<String> = super::interface_paths(Some(0x1532))
                .expect("Razer interface list")
                .iter()
                .map(|p| p.to_ascii_lowercase())
                .collect();
            assert!(
                super::enum_hid(Some(0x1532))
                    .expect("Razer enumeration")
                    .iter()
                    .all(|c| c.vid == 0x1532 && razer.contains(&c.path.to_ascii_lowercase()))
            );
            assert_eq!(
                super::path_vid(r"\\?\HID#VID_1532&PID_00B8&MI_02&Col01#7&1234&0&0000"),
                Some(0x1532)
            );
        }
    }
}

pub mod razer {
    //! Razer wireless mice and their dongles (VID 1532), 90-byte feature report protocol:
    //!   [0] status  [1] transaction id  [2..3] remaining packets  [4] protocol type  [5] data size
    //!   [6] command class  [7] command id  [8..87] arguments  [88] crc (xor of 2..87)  [89] reserved
    //! Battery: class 07 id 80 -> args[1] = 0..255. Charging: class 07 id 84 -> args[1] = 1.
    //! Reference: OpenRazer.
    use std::collections::{BTreeMap, BTreeSet};
    use std::sync::Mutex;
    use std::time::{Duration, Instant};

    use super::hid::{HidColl, HidDev};
    use crate::device::{DeviceStatus, PollContext, mouse_brand};
    use crate::logging;
    use crate::platform::util::{clamp100, hex4, sleep_ms};

    /// Transaction IDs a Razer receiver/device may answer on. The successful one is normally stable
    /// for a given HID collection, so it is cached by path and tried first on later reads.
    const TIDS: [u8; 5] = [0x1F, 0x3F, 0xFF, 0x08, 0x9F];

    /// How long a cached TID survives after its HID path disappears. This covers a receiver being
    /// unplugged and put back into the same USB port, while still dropping paths that are truly gone.
    const TID_CACHE_RETENTION: Duration = Duration::from_secs(10 * 60);
    /// Upper bound even while many unique paths are being discovered. Real Razer setups stay far below
    /// this; the cap only prevents a pathological burst from growing the map without limit.
    const TID_CACHE_MAX: usize = 64;

    struct TidEntry {
        tid: u8,
        absent_since: Option<Instant>,
    }

    #[derive(Default)]
    struct TidCache {
        entries: BTreeMap<String, TidEntry>,
    }

    impl TidCache {
        fn get(&self, path: &str) -> Option<u8> {
            self.entries.get(path).map(|entry| entry.tid)
        }

        fn remember(&mut self, path: &str, tid: u8) {
            self.entries.insert(
                path.to_string(),
                TidEntry {
                    tid,
                    absent_since: None,
                },
            );
            self.enforce_limit(Some(path));
        }

        /// Evicts absent paths first, then arbitrary present paths if a pathological burst exceeds the
        /// cap. `keep` protects the path that was just remembered.
        fn enforce_limit(&mut self, keep: Option<&str>) {
            while self.entries.len() > TID_CACHE_MAX {
                let by_absence = self
                    .entries
                    .iter()
                    .filter(|(path, entry)| {
                        Some(path.as_str()) != keep && entry.absent_since.is_some()
                    })
                    .min_by_key(|(_, entry)| entry.absent_since)
                    .map(|(path, _)| path.clone());
                let fallback = self
                    .entries
                    .keys()
                    .find(|path| Some(path.as_str()) != keep)
                    .cloned();
                let Some(victim) = by_absence.or(fallback) else {
                    break;
                };
                self.entries.remove(&victim);
            }
        }

        /// Marks current paths present. A path that disappears is kept for
        /// `TID_CACHE_RETENTION`, so a quick same-port replug can reuse its TID instead of probing
        /// from scratch. Sleeping/offline mice normally keep the receiver path and never expire.
        fn retain_present<'a>(&mut self, paths: impl IntoIterator<Item = &'a str>) {
            self.retain_present_at(paths, Instant::now());
        }

        fn retain_present_at<'a>(
            &mut self,
            paths: impl IntoIterator<Item = &'a str>,
            now: Instant,
        ) {
            let present: BTreeSet<&str> = paths.into_iter().collect();
            for (path, entry) in &mut self.entries {
                if present.contains(path.as_str()) {
                    entry.absent_since = None;
                } else if entry.absent_since.is_none() {
                    entry.absent_since = Some(now);
                }
            }
            self.entries.retain(|_, entry| {
                entry
                    .absent_since
                    .is_none_or(|since| now.saturating_duration_since(since) < TID_CACHE_RETENTION)
            });
            self.enforce_limit(None);
        }
    }

    static TID_CACHE: Mutex<TidCache> = Mutex::new(TidCache {
        entries: BTreeMap::new(),
    });

    fn cached_tid(path: &str) -> Option<u8> {
        TID_CACHE
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(path)
    }

    fn remember_tid(path: &str, tid: u8) {
        TID_CACHE
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remember(path, tid);
    }

    /// Cached TID first, then the normal list; a cached TID that is also in the list is not repeated.
    fn tid_order(cached: Option<u8>) -> Vec<u8> {
        let mut out = Vec::with_capacity(TIDS.len() + 1);
        if let Some(tid) = cached {
            out.push(tid);
        }
        out.extend(TIDS.into_iter().filter(|&tid| Some(tid) != cached));
        out
    }

    type TidOutcome<T> = (Rz, Option<T>, Option<u8>, Vec<(u8, Rz)>);

    /// Runs the TID candidates until one answers. Returns the overall result, the successful payload,
    /// the successful TID (if any), and every attempted TID with its result.
    fn try_tids<T>(cached: Option<u8>, mut probe: impl FnMut(u8) -> (Rz, T)) -> TidOutcome<T> {
        let mut attempts = Vec::new();
        let mut saw_offline = false;
        for tid in tid_order(cached) {
            let (result, payload) = probe(tid);
            attempts.push((tid, result));
            if result == Rz::Ok {
                return (result, Some(payload), Some(tid), attempts);
            }
            saw_offline |= result == Rz::Offline;
        }
        let result = if saw_offline {
            Rz::Offline
        } else {
            Rz::NoReply
        };
        (result, None, None, attempts)
    }

    #[derive(PartialEq, Clone, Copy, Debug)]
    enum Rz {
        Ok,
        Offline,
        Unsupported,
        NoReply,
    }

    fn command(d: &HidDev, tid: u8, cls: u8, id: u8, size: u8) -> (Rz, Vec<u8>) {
        command_args(d, tid, cls, id, size, &[])
    }

    /// One transaction; `args` go into the report's argument area (bytes 8..88). The response's
    /// argument area is returned on success.
    fn command_args(d: &HidDev, tid: u8, cls: u8, id: u8, size: u8, args: &[u8]) -> (Rz, Vec<u8>) {
        let mut rep = vec![0u8; 91]; // [0] = report id 0, then the 90-byte report
        {
            let r = &mut rep[1..];
            r[1] = tid;
            r[5] = size;
            r[6] = cls;
            r[7] = id;
            let n = args.len().min(80);
            r[8..8 + n].copy_from_slice(&args[..n]);
            let crc = r[2..88].iter().fold(0u8, |a, b| a ^ b);
            r[88] = crc;
        }
        let mut send = true;
        for attempt in 0..8 {
            if send && !d.set_feature(&rep) {
                logging::warn(&format!(
                    "Razer set_feature failed (tid=0x{tid:02X}, class=0x{cls:02X}, id=0x{id:02X}, size={size})"
                ));
                return (Rz::NoReply, vec![]);
            }
            sleep_ms(if attempt == 0 { 15 } else { 40 });
            send = true;
            let Some(resp) = d.get_feature(0).filter(|r| r.len() >= 91) else {
                continue;
            };
            let a = &resp[1..];
            let crc = a[2..88].iter().fold(0u8, |x, y| x ^ y);
            if a[1] != tid
                || a[2] != 0
                || a[3] != 0
                || a[4] != 0
                || a[5] != size
                || a[6] != cls
                || a[7] != id
                || a[88] != crc
            {
                continue; // Synapse shares the mailbox
            }
            match a[0] {
                0x01 => send = false, // busy
                0x02 => return (Rz::Ok, a[8..88].to_vec()),
                // The device answered "offline"; retrying the same transaction only makes a
                // disconnected/asleep mouse take ~1.6 s to refresh. Other transaction IDs are
                // still tried by the caller in case the mouse answers on a different one.
                0x04 => return (Rz::Offline, vec![]),
                0x03 | 0x05 => return (Rz::Unsupported, vec![]),
                _ => {}
            }
        }
        (Rz::NoReply, vec![])
    }

    fn clean_name(n: &str) -> String {
        let mut n = n.trim_end().to_string();
        for suf in [
            " Dongle",
            " (Wired)",
            " (Wireless)",
            " Wireless Receiver",
            " Receiver",
            " HyperSpeed Dongle",
        ] {
            if n.len() > suf.len() && n.ends_with(suf) {
                n.truncate(n.len() - suf.len());
            }
        }
        if n.is_empty() {
            "Razer mouse".into()
        } else {
            n
        }
    }

    /// Keyboard product ids that also expose a mouse collection. They are excluded here; this driver
    /// only opens mice.
    fn is_keyboard(pid: u16) -> bool {
        matches!(
            pid,
            0x025C
                | 0x0271
                | 0x0290
                | 0x0296
                | 0x02BA
                | 0x02C9
                | 0x02D2
                | 0x02D5
                | 0x0258
                | 0x0292
                | 0x0298
                | 0x02B9
                | 0x02CD
                | 0x02D4
                | 0x02D7
                | 0x025A
        )
    }

    /// Razer dongles often expose a keyboard usage next to the mouse one, so a keyboard usage alone is
    /// not enough to reject a mouse. Reject known keyboards by product id or name, then accept mice
    /// whose product name lacks "mouse".
    fn is_mouse(colls: &[HidColl], vid: u16, pid: u16, name: &str) -> bool {
        let n = name.to_lowercase();
        if is_keyboard(pid)
            || [
                "keyboard",
                "blackwidow",
                "huntsman",
                "ornata",
                "deathstalker",
                "keypad",
            ]
            .iter()
            .any(|s| n.contains(s))
        {
            return false;
        }
        if colls
            .iter()
            .any(|c| c.vid == vid && c.pid == pid && c.page() == 0x01 && c.usage() == 0x02)
        {
            return true;
        }
        [
            "mouse",
            "viper",
            "deathadder",
            "basilisk",
            "naga",
            "mamba",
            "orochi",
            "lancehead",
            "abyssus",
            "krait",
            "cobra",
            "harpoon",
            "atheris",
        ]
        .iter()
        .any(|s| n.contains(s))
    }

    /// Records a device from this poll. A cable and a receiver can report the same device; a live
    /// reading replaces an offline placeholder while keeping the first device identity.
    fn publish_device(ctx: &mut PollContext, first: usize, vid: u16, pid: u16, s: DeviceStatus) {
        if let Some(existing) = ctx.out[first..].iter_mut().find(|o| o.name == s.name) {
            if !existing.connected && s.connected {
                existing.connected = true;
                existing.percent = s.percent;
                if !s.brand.is_empty() {
                    existing.brand = s.brand;
                }
            }
            ctx.claim(vid, pid);
        } else {
            ctx.add(s, vid, pid);
        }
    }

    pub fn poll(ctx: &mut PollContext) {
        let first = ctx.out.len();
        {
            // `ctx.colls` is the latest enumeration snapshot. Present paths keep their cached TID;
            // paths that disappear survive for a short grace period for same-port replugs, then expire.
            let mut cache = TID_CACHE.lock().unwrap_or_else(|e| e.into_inner());
            cache.retain_present(ctx.colls.iter().map(|c| c.path.as_str()));
        }
        for (vid, pid) in ctx.products(0x1532) {
            // If every matching collection is offline, publish that state once after all
            // collections were tried. An offline collection must not hide a later live one.
            let mut offline_fallback = None;
            for c in ctx.find(vid, pid, |c| c.feat_len() == 91) {
                let name = clean_name(&c.product);
                if !is_mouse(&ctx.colls, vid, pid, &name) {
                    continue;
                }
                let brand = mouse_brand(&c.manufacturer, vid);
                let Some(d) = HidDev::open_feature_only(&c) else {
                    logging::warn(&format!(
                        "Razer: failed to open feature interface: {name} (PID {}) path={}",
                        hex4(pid),
                        c.path
                    ));
                    continue;
                };
                let cached = cached_tid(&c.path);
                let (res, args, success, attempts) =
                    try_tids(cached, |tid| command(&d, tid, 0x07, 0x80, 0x02));
                if let Some(tid) = success {
                    if cached != Some(tid) {
                        logging::info(&format!(
                            "Razer TID for {name} (PID {}) {} -> 0x{tid:02X} (path {})",
                            hex4(pid),
                            cached
                                .map(|old| format!("0x{old:02X}"))
                                .unwrap_or_else(|| "none".to_owned()),
                            c.path
                        ));
                    }
                    remember_tid(&c.path, tid);
                }
                if res != Rz::Ok {
                    let attempt_text = attempts
                        .iter()
                        .map(|(tid, result)| format!("0x{tid:02X}:{result:?}"))
                        .collect::<Vec<_>>()
                        .join(",");
                    let success_text = success
                        .map(|tid| format!("0x{tid:02X}"))
                        .unwrap_or_else(|| "none".to_owned());
                    if res == Rz::Offline {
                        logging::info(&format!(
                            "Razer device offline: {name} (PID {}) tid={success_text} attempts=[{attempt_text}] path={}",
                            hex4(pid),
                            c.path
                        ));
                        if offline_fallback.is_none() {
                            offline_fallback = Some(DeviceStatus {
                                key: format!("razer:{}", hex4(pid)),
                                name,
                                brand,
                                grace_sec: 120,
                                connected: false,
                                ..Default::default()
                            });
                        }
                    } else {
                        logging::warn(&format!(
                            "Razer read failed: {name} (PID {}) result={res:?} tid={success_text} attempts=[{attempt_text}] path={}",
                            hex4(pid),
                            c.path
                        ));
                    }
                    continue;
                }
                let args = args.unwrap_or_default();
                let tid = success.unwrap_or(0);
                // Truncate instead of rounding up: raw 254 is 99%, not 100%.
                let percent = clamp100(args[1] as i32 * 100 / 255);
                logging::info(&format!(
                    "Razer battery read: {name} (PID {}) = {percent}% tid=0x{tid:02X} path={}",
                    hex4(pid),
                    c.path
                ));
                publish_device(
                    ctx,
                    first,
                    vid,
                    pid,
                    DeviceStatus {
                        key: format!("razer:{}", hex4(pid)),
                        name,
                        brand,
                        percent,
                        grace_sec: 120,
                        ..Default::default()
                    },
                );
                // A live collection wins over an earlier offline one for the same product.
                offline_fallback = None;
                break;
            }
            if let Some(s) = offline_fallback {
                publish_device(ctx, first, vid, pid, s);
            }
        }
    }

    #[cfg(test)]
    mod tests {
        use super::{
            Rz, TID_CACHE_MAX, TID_CACHE_RETENTION, TIDS, TidCache, is_mouse, tid_order, try_tids,
        };
        use crate::device::hid::HidColl;
        use std::time::{Duration, Instant};

        const PATH_A: &str = r"\\?\HID#VID_1532&PID_00B8&MI_02&Col01#7&1&0&0000";
        const PATH_B: &str = r"\\?\HID#VID_1532&PID_00B8&MI_02&Col01#7&2&0&0000";

        #[test]
        fn cached_tid_is_tried_first() {
            let mut cache = TidCache::default();
            cache.remember(PATH_A, 0x3F);
            let cached = cache.get(PATH_A);
            assert_eq!(cached, Some(0x3F));
            assert_eq!(tid_order(cached)[0], 0x3F);
            assert_eq!(
                tid_order(cached).iter().filter(|&&tid| tid == 0x3F).count(),
                1
            );

            let mut probed = Vec::new();
            let (result, payload, success, attempts) = try_tids(cached, |tid| {
                probed.push(tid);
                if tid == 0x3F {
                    (Rz::Ok, vec![42u8])
                } else {
                    (Rz::NoReply, Vec::new())
                }
            });

            assert_eq!(result, Rz::Ok);
            assert_eq!(payload, Some(vec![42]));
            assert_eq!(success, Some(0x3F));
            assert_eq!(probed, vec![0x3F]);
            assert_eq!(attempts, vec![(0x3F, Rz::Ok)]);
        }

        #[test]
        fn failed_cached_tid_falls_back_and_updates_the_cache() {
            let mut cache = TidCache::default();
            cache.remember(PATH_A, 0x1F);
            let cached = cache.get(PATH_A);

            let mut probed = Vec::new();
            let (result, payload, success, attempts) = try_tids(cached, |tid| {
                probed.push(tid);
                if tid == 0x3F {
                    (Rz::Ok, vec![77u8])
                } else {
                    (Rz::NoReply, Vec::new())
                }
            });

            assert_eq!(result, Rz::Ok);
            assert_eq!(payload, Some(vec![77]));
            assert_eq!(success, Some(0x3F));
            assert_eq!(probed, vec![0x1F, 0x3F]);
            assert_eq!(attempts, vec![(0x1F, Rz::NoReply), (0x3F, Rz::Ok)]);

            if let Some(tid) = success {
                cache.remember(PATH_A, tid);
            }
            assert_eq!(cache.get(PATH_A), Some(0x3F));
        }

        #[test]
        fn cached_failure_falls_back_to_ok_and_updates_the_cache() {
            for cached_result in [Rz::Offline, Rz::Unsupported] {
                let mut cache = TidCache::default();
                cache.remember(PATH_A, 0x1F);

                let mut probed = Vec::new();
                let (result, payload, success, attempts) = try_tids(cache.get(PATH_A), |tid| {
                    probed.push(tid);
                    if tid == 0x08 {
                        (Rz::Ok, vec![88u8])
                    } else if tid == 0x1F {
                        (cached_result, Vec::new())
                    } else {
                        (Rz::NoReply, Vec::new())
                    }
                });

                assert_eq!(result, Rz::Ok);
                assert_eq!(payload, Some(vec![88]));
                assert_eq!(success, Some(0x08));
                assert_eq!(probed, vec![0x1F, 0x3F, 0xFF, 0x08]);
                assert_eq!(attempts[0], (0x1F, cached_result));

                if let Some(tid) = success {
                    cache.remember(PATH_A, tid);
                }
                assert_eq!(cache.get(PATH_A), Some(0x08));
            }
        }

        #[test]
        fn different_paths_keep_independent_cached_tids() {
            let mut cache = TidCache::default();
            cache.remember(PATH_A, 0x3F);
            cache.remember(PATH_B, 0xFF);

            let now = Instant::now();
            cache.retain_present_at([PATH_A, PATH_B], now);
            assert_eq!(cache.get(PATH_A), Some(0x3F));
            assert_eq!(cache.get(PATH_B), Some(0xFF));
            assert_ne!(cache.get(PATH_A), cache.get(PATH_B));
        }

        #[test]
        fn same_path_reappearing_within_grace_reuses_the_cached_tid() {
            let mut cache = TidCache::default();
            cache.remember(PATH_A, 0x9F);
            let now = Instant::now();

            // A transient disappearance (unplug/replug or a missed enumeration) does not discard it.
            cache.retain_present_at([PATH_B], now);
            assert_eq!(cache.get(PATH_A), Some(0x9F));

            // The same path is back before the grace period ends, so it is still a cache hit.
            cache.retain_present_at([PATH_A], now + Duration::from_secs(1));
            assert_eq!(cache.get(PATH_A), Some(0x9F));
            assert_eq!(tid_order(cache.get(PATH_A))[0], 0x9F);
        }

        #[test]
        fn offline_does_not_delete_a_valid_cache_entry() {
            let mut cache = TidCache::default();
            cache.remember(PATH_A, 0x9F);

            let (result, payload, success, _) = try_tids(cache.get(PATH_A), |_| (Rz::Offline, ()));
            assert_eq!(result, Rz::Offline);
            assert_eq!(payload, None);
            assert_eq!(success, None);

            // The receiver is still enumerated while the mouse sleeps, so pruning keeps the TID.
            cache.retain_present([PATH_A]);
            assert_eq!(cache.get(PATH_A), Some(0x9F));
            assert_eq!(tid_order(cache.get(PATH_A))[0], 0x9F);
        }

        #[test]
        fn changed_path_does_not_reuse_old_tid_and_expires() {
            let mut cache = TidCache::default();
            cache.remember(PATH_A, 0x1F);
            let now = Instant::now();

            // Moving the receiver to another USB port changes the HID path. The old path gets a
            // short grace period for a same-port replug, but the new path must start cold.
            cache.retain_present_at([PATH_B], now);
            assert_eq!(cache.get(PATH_A), Some(0x1F));
            assert_eq!(cache.get(PATH_B), None);
            assert_eq!(tid_order(cache.get(PATH_B))[0], TIDS[0]);

            cache.retain_present_at([PATH_B], now + TID_CACHE_RETENTION + Duration::from_secs(1));
            assert_eq!(cache.get(PATH_A), None);

            let (result, _, success, attempts) = try_tids(cache.get(PATH_B), |tid| {
                if tid == 0x08 {
                    (Rz::Ok, ())
                } else {
                    (Rz::NoReply, ())
                }
            });
            assert_eq!(result, Rz::Ok);
            assert_eq!(success, Some(0x08));
            assert_eq!(attempts[0].0, TIDS[0]);
            cache.remember(PATH_B, success.unwrap());
            assert_eq!(cache.get(PATH_B), Some(0x08));
        }

        #[test]
        fn absent_path_expires_but_present_path_is_kept() {
            let mut cache = TidCache::default();
            cache.remember(PATH_A, 0x3F);
            cache.remember(PATH_B, 0xFF);

            let now = Instant::now();
            cache.retain_present_at([PATH_A], now);
            assert_eq!(cache.get(PATH_A), Some(0x3F));
            // PATH_B just disappeared and remains available for a quick replug.
            assert_eq!(cache.get(PATH_B), Some(0xFF));

            cache.retain_present_at([PATH_A], now + TID_CACHE_RETENTION + Duration::from_secs(1));
            assert_eq!(cache.get(PATH_A), Some(0x3F));
            assert_eq!(cache.get(PATH_B), None);
        }

        #[test]
        fn mouse_collection_is_accepted() {
            let mouse = HidColl {
                vid: 0x1532,
                pid: 0x00B8,
                usage_page: 0x01,
                usage_id: 0x02,
                ..Default::default()
            };
            assert!(is_mouse(
                &[mouse],
                0x1532,
                0x00B8,
                "Razer Viper V3 HyperSpeed"
            ));
        }

        #[test]
        fn keyboard_with_a_mouse_collection_is_rejected() {
            let mouse = HidColl {
                vid: 0x1532,
                pid: 0x0290,
                usage_page: 0x01,
                usage_id: 0x02,
                ..Default::default()
            };
            let keys = HidColl {
                vid: 0x1532,
                pid: 0x0290,
                usage_page: 0x01,
                usage_id: 0x06,
                ..Default::default()
            };
            assert!(!is_mouse(&[mouse, keys], 0x1532, 0x0290, "DSV2 Pro"));
        }

        #[test]
        fn known_mouse_name_is_accepted_without_a_mouse_collection() {
            assert!(is_mouse(
                &[],
                0x1532,
                0x00B8,
                "Razer Viper V3 HyperSpeed Dongle"
            ));
        }

        #[test]
        fn cache_entries_have_a_hard_cap() {
            let mut cache = TidCache::default();
            for i in 0..TID_CACHE_MAX + 5 {
                cache.remember(&format!("path-{i}"), TIDS[0]);
            }
            assert_eq!(cache.entries.len(), TID_CACHE_MAX);
            assert!(cache.get(&format!("path-{}", TID_CACHE_MAX + 4)).is_some());
        }
    }
}
