//! Native `org.kde.StatusNotifierWatcher` tray, `com.canonical.dbusmenu` popover
//! menus, `xdg_activation_v1` + `focus_map` click activation, and built-in Steam
//! Friends toggle/menu.
//!
//! Avoids zbus's 64x `Variant` materialization on icon pixmaps, composites overlays
//! off the GTK thread into shared `Arc<RgbaIcon>`, caches GPU `gdk::Paintable`s
//! across all monitors, diffs tray pill buttons in place, coalesces SNI signal
//! bursts, filters `NameOwnerChanged` and `dbusmenu` `GetLayout`, and skips unread
//! `NewToolTip` refreshes.

use gantry_core::config::TrayConfig;
use gtk::{gdk, glib, prelude::*};
use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::process::{Child, Command, Stdio};
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};
use zbus::{Connection, MatchRule, MessageStream, OwnedVariant, Variant, interface};

static NEXT_ICON_REV: AtomicU64 = AtomicU64::new(1);

fn next_icon_rev() -> u64 {
    NEXT_ICON_REV.fetch_add(1, Ordering::Relaxed)
}

const MAX_PIXMAP_DIM: i32 = 512;
const MAX_ICON_FILE_DIM: i32 = 2048;
const MAX_DBUSMENU_DEPTH: usize = 16;

const WATCHER_NAME: &str = "org.kde.StatusNotifierWatcher";
const WATCHER_PATH: &str = "/StatusNotifierWatcher";
const SNI_IFACE: &str = "org.kde.StatusNotifierItem";
const MENU_IFACE: &str = "com.canonical.dbusmenu";
const PROPS_IFACE: &str = "org.freedesktop.DBus.Properties";
const REFRESH_COALESCE: Duration = Duration::from_millis(20);
const HYDRATE_COALESCE: Duration = Duration::from_millis(25);
/// Waits before asking a tray app again when it registered but did not answer.
const REGISTER_RETRY_SECS: [u64; 3] = [1, 3, 8];

const MASK_TITLE: u8 = 1 << 0;
const MASK_STATUS: u8 = 1 << 1;
const MASK_ICON: u8 = 1 << 2;
const MASK_OVERLAY: u8 = 1 << 3;
const MASK_ALL: u8 = MASK_TITLE | MASK_STATUS | MASK_ICON | MASK_OVERLAY;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RgbaIcon {
    pub width: i32,
    pub height: i32,
    pub data: Vec<u8>,
}

#[derive(Debug, Clone)]
pub struct TrayItem {
    pub key: String,
    pub bus: String,
    pub unique_owner: String,
    pub path: String,
    pub id: String,
    pub title: String,
    pub status: String,
    pub icon_name: String,
    pub icon_theme_path: String,
    /// Pre-composited icon+overlay RGBA buffer shared across monitors and snapshots.
    pub icon_pixmap: Option<Arc<RgbaIcon>>,
    pub raw_icon_pixmap: Option<Arc<RgbaIcon>>,
    pub overlay_pixmap: Option<Arc<RgbaIcon>>,
    pub icon_rev: u64,
    pub menu_path: String,
    pub item_is_menu: bool,
    pub tooltip: String,
}

impl PartialEq for TrayItem {
    fn eq(&self, other: &Self) -> bool {
        self.key == other.key
            && self.bus == other.bus
            && self.unique_owner == other.unique_owner
            && self.path == other.path
            && self.id == other.id
            && self.title == other.title
            && self.status == other.status
            && self.icon_name == other.icon_name
            && self.icon_theme_path == other.icon_theme_path
            && self.icon_rev == other.icon_rev
            && self.menu_path == other.menu_path
            && self.item_is_menu == other.item_is_menu
            && self.tooltip == other.tooltip
            && match (&self.icon_pixmap, &other.icon_pixmap) {
                (Some(a), Some(b)) => Arc::ptr_eq(a, b) || a == b,
                (None, None) => true,
                _ => false,
            }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct MenuEntry {
    pub id: i32,
    pub label: String,
    pub enabled: bool,
    pub is_separator: bool,
    pub toggle_state: Option<bool>,
    pub children: Vec<MenuEntry>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct TraySnapshot {
    pub items: Vec<TrayItem>,
    pub steam_running: bool,
}

pub fn matches_bus_name(item: &TrayItem, name: &str) -> bool {
    item.bus == name || (!item.unique_owner.is_empty() && item.unique_owner == name)
}

/// Parses `RegisterStatusNotifierItem(service)` into `(bus_name, object_path)`.
pub fn parse_sni_service(sender: Option<&str>, service: &str) -> Option<(String, String)> {
    let s = service.trim();
    if s.is_empty() {
        return None;
    }
    if s.starts_with('/') {
        let bus = sender?.trim();
        if bus.is_empty() {
            return None;
        }
        return Some((bus.to_owned(), s.to_owned()));
    }
    if let Some((bus, rest)) = s.split_once('/') {
        let bus = bus.trim();
        if bus.is_empty() {
            return None;
        }
        return Some((bus.to_owned(), format!("/{rest}")));
    }
    Some((s.to_owned(), "/StatusNotifierItem".to_owned()))
}

/// Converts network-byte-order ARGB32 SNI pixmap bytes to straight RGBA8 in place.
fn decode_argb_pixmap_owned(width: i32, height: i32, mut bytes: Vec<u8>) -> Option<RgbaIcon> {
    if width <= 0 || height <= 0 {
        return None;
    }
    let expected = (width as usize)
        .checked_mul(height as usize)?
        .checked_mul(4)?;
    if bytes.len() < expected {
        return None;
    }
    bytes.truncate(expected);
    for px in bytes.as_chunks_mut::<4>().0 {
        // Big-endian [A, R, G, B] -> [R, G, B, A].
        px.rotate_left(1);
    }
    Some(RgbaIcon {
        width,
        height,
        data: bytes,
    })
}

/// Converts network-byte-order ARGB32 SNI pixmap bytes to straight RGBA8.
#[cfg(test)]
pub fn decode_argb_pixmap(width: i32, height: i32, bytes: &[u8]) -> Option<RgbaIcon> {
    decode_argb_pixmap_owned(width, height, bytes.to_vec())
}

/// Alpha-composites `overlay` onto `base` (when dimensions match) with fast paths
/// for fully transparent (`sa == 0`) and fully opaque (`sa == 255`) pixels.
pub fn composite_overlay(base: &RgbaIcon, overlay: &RgbaIcon) -> RgbaIcon {
    if base.width != overlay.width || base.height != overlay.height {
        return base.clone();
    }
    let mut out = base.data.clone();
    for (dst, src) in out
        .as_chunks_mut::<4>()
        .0
        .iter_mut()
        .zip(overlay.data.as_chunks::<4>().0)
    {
        let sa_u8 = src[3];
        if sa_u8 == 0 {
            continue;
        }
        if sa_u8 == 255 {
            dst.copy_from_slice(src);
            continue;
        }
        let sa = sa_u8 as f32 / 255.0;
        let da = dst[3] as f32 / 255.0;
        let oa = sa + da * (1.0 - sa);
        if oa <= 0.0001 {
            dst[0] = 0;
            dst[1] = 0;
            dst[2] = 0;
            dst[3] = 0;
            continue;
        }
        for c in 0..3 {
            let v = (src[c] as f32 * sa + dst[c] as f32 * da * (1.0 - sa)) / oa;
            dst[c] = v.round().clamp(0.0, 255.0) as u8;
        }
        dst[3] = (oa * 255.0).round().clamp(0.0, 255.0) as u8;
    }
    RgbaIcon {
        width: base.width,
        height: base.height,
        data: out,
    }
}

fn build_composited_icon(
    base: &Option<Arc<RgbaIcon>>,
    overlay: &Option<Arc<RgbaIcon>>,
) -> Option<Arc<RgbaIcon>> {
    match (base, overlay) {
        (Some(b), Some(ov)) => Some(Arc::new(composite_overlay(b, ov))),
        (Some(b), None) => Some(Arc::clone(b)),
        (None, _) => None,
    }
}

/// Resolves a configured `focus_map` workspace for an SNI `Id` (prefix match, case-insensitive).
pub fn focus_workspace_for_item(item_id: &str, focus_map: &BTreeMap<String, i64>) -> Option<i64> {
    let low = item_id.to_ascii_lowercase();
    focus_map
        .iter()
        .find(|(prefix, _)| low.starts_with(&prefix.to_ascii_lowercase()))
        .map(|(_, ws)| *ws)
}

#[derive(Default)]
struct WatcherState {
    items: BTreeMap<String, (String, String)>,
    hosts: Vec<String>,
}

struct WatcherObj {
    shared: Arc<Mutex<WatcherState>>,
    tracked: Arc<Mutex<HashSet<String>>>,
    tx: mpsc::Sender<TrayBusEvent>,
}

/// A tray app that registered but has not answered yet.
struct RegisterRetry {
    due: Instant,
    tries: usize,
    bus: String,
    path: String,
    sender: Option<String>,
}

enum TrayBusEvent {
    Registered(String, String, Option<String>),
    UnregisteredKey(String),
    OwnerChanged {
        name: String,
        old_owner: String,
        new_owner: String,
    },
    Refresh {
        sender: String,
        path: Option<String>,
        mask: u8,
        status_hint: Option<String>,
    },
}

#[interface(name = "org.kde.StatusNotifierWatcher")]
impl WatcherObj {
    async fn register_status_notifier_item(
        &self,
        #[zbus(header)] header: zbus::message::Header<'_>,
        service: String,
    ) {
        let sender = header.sender().map(|u| u.as_str());
        if let Some((bus, path)) = parse_sni_service(sender, &service) {
            let key = format!("{bus}{path}");
            {
                let mut st = self.shared.lock().unwrap_or_else(|e| e.into_inner());
                st.items.insert(key, (bus.clone(), path.clone()));
            }
            {
                let mut tracked = self.tracked.lock().unwrap_or_else(|e| e.into_inner());
                tracked.insert(bus.clone());
                if let Some(s) = sender {
                    tracked.insert(s.to_owned());
                }
            }
            let _ = self.tx.send(TrayBusEvent::Registered(
                bus,
                path,
                sender.map(str::to_owned),
            ));
        }
    }

    async fn register_status_notifier_host(&self, service: String) {
        let mut st = self.shared.lock().unwrap_or_else(|e| e.into_inner());
        if !st.hosts.contains(&service) {
            st.hosts.push(service);
        }
    }

    #[zbus(property)]
    async fn registered_status_notifier_items(&self) -> Vec<String> {
        self.shared
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .items
            .keys()
            .cloned()
            .collect()
    }

    #[zbus(property)]
    async fn is_status_notifier_host_registered(&self) -> bool {
        true
    }

    #[zbus(property)]
    async fn protocol_version(&self) -> i32 {
        0
    }
}

#[derive(Clone)]
struct TrayClickMeta {
    bus: String,
    path: String,
    menu_path: String,
    item_is_menu: bool,
    focus_ws: Option<i64>,
}

#[derive(Clone)]
pub struct TrayHandle {
    conn: Arc<Mutex<Option<Connection>>>,
    steam_enabled: Arc<(Mutex<bool>, Condvar)>,
}

impl TrayHandle {
    pub fn inert() -> Self {
        Self {
            conn: Arc::new(Mutex::new(None)),
            steam_enabled: Arc::new((Mutex::new(false), Condvar::new())),
        }
    }

    /// Enables or pauses the background Steam `/proc` watcher without waking when disabled.
    pub fn set_steam_enabled(&self, enabled: bool) {
        let mut st = self
            .steam_enabled
            .0
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if *st != enabled {
            *st = enabled;
            self.steam_enabled.1.notify_all();
        }
    }

    fn activate_meta(&self, meta: &TrayClickMeta, x: i32, y: i32, token: Option<String>) {
        let bus = meta.bus.clone();
        let path = meta.path.clone();
        let is_menu = meta.item_is_menu;
        let focus_ws = meta.focus_ws;
        let conn_arc = Arc::clone(&self.conn);
        thread::spawn(move || {
            let conn = conn_arc.lock().unwrap_or_else(|e| e.into_inner()).clone();
            if let Some(conn) = conn {
                if let Some(tok) = token {
                    let _ = zbus::block_on(conn.call_method(
                        Some(bus.as_str()),
                        path.as_str(),
                        Some(SNI_IFACE),
                        "ProvideXdgActivationToken",
                        &(tok,),
                    ));
                }
                if !is_menu {
                    let _ = zbus::block_on(conn.call_method(
                        Some(bus.as_str()),
                        path.as_str(),
                        Some(SNI_IFACE),
                        "Activate",
                        &(x, y),
                    ));
                }
            }
            if let Some(ws) = focus_ws {
                crate::compositor::focus_workspace(ws);
            }
        });
    }

    fn fetch_menu_meta(&self, bus: &str, menu_path: &str) -> Vec<MenuEntry> {
        if menu_path.is_empty() {
            return Vec::new();
        }
        let Some(conn) = self.conn.lock().unwrap_or_else(|e| e.into_inner()).clone() else {
            return Vec::new();
        };
        let _ = zbus::block_on(conn.call_method(
            Some(bus),
            menu_path,
            Some(MENU_IFACE),
            "AboutToShow",
            &(0i32,),
        ));
        // Request only the properties we actually render (avoiding embedded PNG icon-data payloads).
        let prop_names: &[&str] = &[
            "label",
            "enabled",
            "visible",
            "type",
            "toggle-state",
            "children-display",
        ];
        let msg = zbus::block_on(conn.call_method(
            Some(bus),
            menu_path,
            Some(MENU_IFACE),
            "GetLayout",
            &(0i32, -1i32, prop_names),
        ))
        .or_else(|_| {
            let empty: Vec<&str> = Vec::new();
            zbus::block_on(conn.call_method(
                Some(bus),
                menu_path,
                Some(MENU_IFACE),
                "GetLayout",
                &(0i32, -1i32, empty),
            ))
        });
        let Ok(msg) = msg else {
            return Vec::new();
        };
        let Ok((_, (id, props, children))) = msg
            .body()
            .deserialize::<(u32, (i32, HashMap<String, OwnedVariant>, Vec<OwnedVariant>))>()
        else {
            return Vec::new();
        };
        parse_dbusmenu_tuple(id, &props, &children, 0)
            .map(|e| e.children)
            .unwrap_or_default()
    }

    pub fn send_menu_click(&self, bus: String, menu_path: String, entry_id: i32) {
        let conn_arc = Arc::clone(&self.conn);
        thread::spawn(move || {
            let Some(conn) = conn_arc.lock().unwrap_or_else(|e| e.into_inner()).clone() else {
                return;
            };
            let ts = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs() as u32)
                .unwrap_or(0);
            let _ = zbus::block_on(conn.call_method(
                Some(bus.as_str()),
                menu_path.as_str(),
                Some(MENU_IFACE),
                "Event",
                &(entry_id, "clicked", Variant::I32(0), ts),
            ));
        });
    }
}

/// Starts the native SNI watcher + Steam `/proc` detector on background threads.
pub fn start<F>(steam_friends_enabled: bool, on_update: F) -> TrayHandle
where
    F: Fn(TraySnapshot) + Send + Sync + 'static,
{
    let on_update = Arc::new(on_update);
    let conn_slot: Arc<Mutex<Option<Connection>>> = Arc::new(Mutex::new(None));
    let items_map: Arc<Mutex<BTreeMap<String, TrayItem>>> = Arc::new(Mutex::new(BTreeMap::new()));
    let steam_flag: Arc<Mutex<bool>> = Arc::new(Mutex::new(false));
    let steam_enabled = Arc::new((Mutex::new(steam_friends_enabled), Condvar::new()));

    let emit_snapshot = {
        let items_map = Arc::clone(&items_map);
        let steam_flag = Arc::clone(&steam_flag);
        let cb = Arc::clone(&on_update);
        move || {
            let items: Vec<TrayItem> = items_map
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .values()
                .cloned()
                .collect();
            let steam_running = *steam_flag.lock().unwrap_or_else(|e| e.into_inner());
            cb(TraySnapshot {
                items,
                steam_running,
            });
        }
    };

    // Steam process watcher: sleeps indefinitely on Condvar when `steam_friends` is disabled.
    {
        let steam_flag = Arc::clone(&steam_flag);
        let steam_gate = Arc::clone(&steam_enabled);
        let emit = emit_snapshot.clone();
        thread::spawn(move || {
            let mut cached_pid: Option<u32> = None;
            // Defer initial `/proc` scan briefly so it never competes with first-frame paint.
            {
                let guard = steam_gate.0.lock().unwrap_or_else(|e| e.into_inner());
                if *guard {
                    drop(
                        steam_gate
                            .1
                            .wait_timeout_while(guard, Duration::from_millis(150), |en| *en)
                            .unwrap_or_else(|e| e.into_inner()),
                    );
                }
            }
            loop {
                {
                    let guard = steam_gate.0.lock().unwrap_or_else(|e| e.into_inner());
                    if !*guard {
                        cached_pid = None;
                        let was_running = {
                            let mut st = steam_flag.lock().unwrap_or_else(|e| e.into_inner());
                            let c = *st;
                            *st = false;
                            c
                        };
                        drop(guard);
                        if was_running {
                            emit();
                        }
                        let guard = steam_gate.0.lock().unwrap_or_else(|e| e.into_inner());
                        drop(
                            steam_gate
                                .1
                                .wait_while(guard, |en| !*en)
                                .unwrap_or_else(|e| e.into_inner()),
                        );
                        continue;
                    }
                }
                let alive = cached_pid.is_some_and(is_pid_steam);
                if !alive {
                    cached_pid = find_steam_pid();
                }
                let running = cached_pid.is_some();
                let changed = {
                    let mut st = steam_flag.lock().unwrap_or_else(|e| e.into_inner());
                    let c = *st != running;
                    *st = running;
                    c
                };
                if changed {
                    emit();
                }
                let sleep_dur = if running {
                    Duration::from_secs(5)
                } else {
                    Duration::from_secs(30)
                };
                let guard = steam_gate.0.lock().unwrap_or_else(|e| e.into_inner());
                let _ = steam_gate
                    .1
                    .wait_timeout_while(guard, sleep_dur, |en| *en)
                    .unwrap_or_else(|e| e.into_inner());
            }
        });
    }

    // D-Bus SNI watcher thread.
    {
        let conn_slot_bg = Arc::clone(&conn_slot);
        let items_bg = Arc::clone(&items_map);
        let emit = emit_snapshot;
        thread::spawn(move || {
            let (ev_tx, ev_rx) = mpsc::channel::<TrayBusEvent>();
            let shared = Arc::new(Mutex::new(WatcherState::default()));
            let tracked = Arc::new(Mutex::new(HashSet::<String>::new()));
            let conn = match zbus::block_on(
                zbus::connection::Builder::session()
                    .method_timeout(Duration::from_millis(800))
                    .serve_at(
                        WATCHER_PATH,
                        WatcherObj {
                            shared: Arc::clone(&shared),
                            tracked: Arc::clone(&tracked),
                            tx: ev_tx.clone(),
                        },
                    )
                    .build(),
            ) {
                Ok(c) => c,
                Err(e) => {
                    eprintln!("gantry-bar: tray session bus unavailable: {e}");
                    return;
                }
            };
            *conn_slot_bg.lock().unwrap_or_else(|e| e.into_inner()) = Some(conn.clone());

            let flags = zbus::fdo::RequestNameFlags::DO_NOT_QUEUE
                | zbus::fdo::RequestNameFlags::REPLACE_EXISTING
                | zbus::fdo::RequestNameFlags::ALLOW_REPLACEMENT;
            let is_primary_watcher = match zbus::block_on(
                conn.request_name_with_flags(WATCHER_NAME, flags),
            ) {
                Ok(
                    zbus::fdo::RequestNameReply::PrimaryOwner
                    | zbus::fdo::RequestNameReply::AlreadyOwner,
                ) => true,
                Ok(reply) => {
                    eprintln!(
                        "gantry-bar: StatusNotifierWatcher owned elsewhere ({reply}); joining as host"
                    );
                    false
                }
                Err(e) => {
                    eprintln!(
                        "gantry-bar: failed to claim StatusNotifierWatcher ({e}); joining as host"
                    );
                    false
                }
            };
            let host_name = format!("org.kde.StatusNotifierHost-{}-1", std::process::id());
            let _ = zbus::block_on(conn.request_name_with_flags(host_name.as_str(), flags));
            if is_primary_watcher {
                shared
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .hosts
                    .push(host_name.clone());
                let _ = zbus::block_on(conn.emit_signal(
                    Option::<&str>::None,
                    WATCHER_PATH,
                    WATCHER_NAME,
                    "StatusNotifierHostRegistered",
                    &(),
                ));
            } else {
                let _ = zbus::block_on(conn.call_method(
                    Some(WATCHER_NAME),
                    WATCHER_PATH,
                    Some(WATCHER_NAME),
                    "RegisterStatusNotifierHost",
                    &(host_name.as_str(),),
                ));
                if let Ok(msg) = zbus::block_on(conn.call_method(
                    Some(WATCHER_NAME),
                    WATCHER_PATH,
                    Some(PROPS_IFACE),
                    "Get",
                    &(WATCHER_NAME, "RegisteredStatusNotifierItems"),
                )) && let Ok(val) = msg.body().deserialize::<OwnedVariant>()
                    && let Variant::Array(arr) = Variant::from(val)
                    && let Ok(elems) = Vec::<Variant<'_>>::try_from(arr)
                {
                    for elem in elems {
                        if let Variant::Str(s) = elem
                            && let Some((bus, path)) = parse_sni_service(None, s.as_str())
                        {
                            let _ = ev_tx.send(TrayBusEvent::Registered(bus, path, None));
                        }
                    }
                }
            }

            let opt_sw = if !is_primary_watcher {
                MatchRule::builder()
                    .msg_type(zbus::message::Type::Signal)
                    .interface(WATCHER_NAME)
                    .build()
                    .ok()
                    .and_then(|rule| {
                        zbus::block_on(MessageStream::for_match_rule(rule, &conn, None)).ok()
                    })
            } else {
                None
            };

            // Keep all NameOwnerChanged signals for tracked names (both disconnects and transfers).
            let opt_s1 = MatchRule::builder()
                .msg_type(zbus::message::Type::Signal)
                .interface("org.freedesktop.DBus")
                .member("NameOwnerChanged")
                .build()
                .ok()
                .and_then(|rule| {
                    zbus::block_on(MessageStream::for_match_rule(rule, &conn, None)).ok()
                });

            let opt_s2 = MatchRule::builder()
                .msg_type(zbus::message::Type::Signal)
                .interface(SNI_IFACE)
                .build()
                .ok()
                .and_then(|rule| {
                    zbus::block_on(MessageStream::for_match_rule(rule, &conn, None)).ok()
                });

            // Single async pump thread polling all zbus MessageStreams together.
            if opt_sw.is_some() || opt_s1.is_some() || opt_s2.is_some() {
                let tx_pump = ev_tx.clone();
                let tracked_owner = Arc::clone(&tracked);
                thread::spawn(move || {
                    let mut sw = opt_sw;
                    let mut s1 = opt_s1;
                    let mut s2 = opt_s2;
                    zbus::block_on(async move {
                        loop {
                            if sw.is_none() && s1.is_none() && s2.is_none() {
                                break;
                            }
                            let ev_opt = std::future::poll_fn(|cx| {
                                use futures_core::Stream;
                                use std::pin::Pin;
                                use std::task::Poll;

                                if let Some(stream) = sw.as_mut() {
                                    loop {
                                        match Pin::new(&mut *stream).poll_next(cx) {
                                            Poll::Ready(Some(Ok(msg))) => {
                                                let member = msg
                                                    .header()
                                                    .member()
                                                    .map(|m| m.as_str().to_owned());
                                                if let Ok(service) =
                                                    msg.body().deserialize::<String>()
                                                    && let Some((bus, path)) =
                                                        parse_sni_service(None, &service)
                                                {
                                                    let ev = match member.as_deref() {
                                                        Some("StatusNotifierItemRegistered") => {
                                                            Some(TrayBusEvent::Registered(
                                                                bus, path, None,
                                                            ))
                                                        }
                                                        Some("StatusNotifierItemUnregistered") => {
                                                            Some(TrayBusEvent::UnregisteredKey(
                                                                format!("{bus}{path}"),
                                                            ))
                                                        }
                                                        _ => None,
                                                    };
                                                    if let Some(ev) = ev {
                                                        return Poll::Ready(Some(ev));
                                                    }
                                                }
                                            }
                                            Poll::Ready(Some(Err(_))) => continue,
                                            Poll::Ready(None) => {
                                                sw = None;
                                                break;
                                            }
                                            Poll::Pending => break,
                                        }
                                    }
                                }

                                if let Some(stream) = s1.as_mut() {
                                    loop {
                                        match Pin::new(&mut *stream).poll_next(cx) {
                                            Poll::Ready(Some(Ok(msg))) => {
                                                if let Ok((name, old_owner, new_owner)) = msg
                                                    .body()
                                                    .deserialize::<(String, String, String)>()
                                                {
                                                    let is_tracked = {
                                                        let set = tracked_owner
                                                            .lock()
                                                            .unwrap_or_else(|e| e.into_inner());
                                                        (!old_owner.is_empty()
                                                            && set.contains(&old_owner))
                                                            || (!name.is_empty()
                                                                && set.contains(&name))
                                                    };
                                                    if !is_tracked {
                                                        continue;
                                                    }
                                                    if new_owner.is_empty() && old_owner.is_empty()
                                                    {
                                                        continue;
                                                    }
                                                    return Poll::Ready(Some(
                                                        TrayBusEvent::OwnerChanged {
                                                            name,
                                                            old_owner,
                                                            new_owner,
                                                        },
                                                    ));
                                                }
                                            }
                                            Poll::Ready(Some(Err(_))) => continue,
                                            Poll::Ready(None) => {
                                                s1 = None;
                                                break;
                                            }
                                            Poll::Pending => break,
                                        }
                                    }
                                }

                                if let Some(stream) = s2.as_mut() {
                                    loop {
                                        match Pin::new(&mut *stream).poll_next(cx) {
                                            Poll::Ready(Some(Ok(msg))) => {
                                                let header = msg.header();
                                                let member = header.member().map(|m| m.as_str());
                                                let (mask, status_hint) = match member {
                                                    // Unread property: skip D-Bus round-trip completely.
                                                    Some("NewToolTip") => continue,
                                                    Some("NewTitle") => (MASK_TITLE, None),
                                                    Some("NewIcon") | Some("NewAttentionIcon") => {
                                                        (MASK_ICON, None)
                                                    }
                                                    Some("NewOverlayIcon") => (MASK_OVERLAY, None),
                                                    Some("NewStatus") => {
                                                        let st =
                                                            msg.body().deserialize::<String>().ok();
                                                        (MASK_STATUS, st)
                                                    }
                                                    _ => (MASK_ALL, None),
                                                };
                                                let path = msg
                                                    .header()
                                                    .path()
                                                    .map(|p| p.as_str().to_owned());
                                                if let Some(sender) = msg.header().sender() {
                                                    return Poll::Ready(Some(
                                                        TrayBusEvent::Refresh {
                                                            sender: sender.to_string(),
                                                            path,
                                                            mask,
                                                            status_hint,
                                                        },
                                                    ));
                                                }
                                            }
                                            Poll::Ready(Some(Err(_))) => continue,
                                            Poll::Ready(None) => {
                                                s2 = None;
                                                break;
                                            }
                                            Poll::Pending => break,
                                        }
                                    }
                                }

                                if sw.is_none() && s1.is_none() && s2.is_none() {
                                    Poll::Ready(None)
                                } else {
                                    Poll::Pending
                                }
                            })
                            .await;

                            match ev_opt {
                                Some(ev) => {
                                    if tx_pump.send(ev).is_err() {
                                        break;
                                    }
                                }
                                None => break,
                            }
                        }
                    });
                });
            }

            // Coalesced event loop: exact recv_timeout (no 5ms polling sleep).
            let mut pending_emit = false;
            let mut emit_deadline = Instant::now();
            let mut pending_refreshes: HashMap<(String, Option<String>), (u8, Option<String>)> =
                HashMap::new();
            let mut refresh_deadline: Option<Instant> = None;
            let mut retries: HashMap<String, RegisterRetry> = HashMap::new();

            loop {
                let next_dl = pending_emit
                    .then_some(emit_deadline)
                    .into_iter()
                    .chain(refresh_deadline)
                    .chain(retries.values().map(|r| r.due))
                    .min();
                let first_ev = if let Some(next_dl) = next_dl {
                    let wait = next_dl.saturating_duration_since(Instant::now());
                    if wait.is_zero() {
                        None
                    } else {
                        match ev_rx.recv_timeout(wait) {
                            Ok(ev) => Some(ev),
                            Err(mpsc::RecvTimeoutError::Timeout) => None,
                            Err(mpsc::RecvTimeoutError::Disconnected) => break,
                        }
                    }
                } else {
                    match ev_rx.recv() {
                        Ok(ev) => Some(ev),
                        Err(_) => break,
                    }
                };

                let remove_by_keys =
                    |keys: Vec<String>, pending_emit: &mut bool, emit_deadline: &mut Instant| {
                        if keys.is_empty() {
                            return;
                        }
                        let stale_names = {
                            let mut map = items_bg.lock().unwrap_or_else(|e| e.into_inner());
                            let mut dropped_names = HashSet::new();
                            for k in &keys {
                                if let Some(it) = map.remove(k) {
                                    dropped_names.insert(it.bus);
                                    if !it.unique_owner.is_empty() {
                                        dropped_names.insert(it.unique_owner);
                                    }
                                }
                            }
                            if !dropped_names.is_empty() {
                                for it in map.values() {
                                    dropped_names.remove(&it.bus);
                                    if !it.unique_owner.is_empty() {
                                        dropped_names.remove(&it.unique_owner);
                                    }
                                }
                            }
                            dropped_names
                        };
                        if !stale_names.is_empty() {
                            let mut set = tracked.lock().unwrap_or_else(|e| e.into_inner());
                            for n in &stale_names {
                                set.remove(n);
                            }
                        }
                        {
                            // Drop WatcherState lock before emitting D-Bus signals.
                            let mut st = shared.lock().unwrap_or_else(|e| e.into_inner());
                            for k in &keys {
                                st.items.remove(k);
                            }
                        }
                        if is_primary_watcher {
                            for k in &keys {
                                let _ = zbus::block_on(conn.emit_signal(
                                    Option::<&str>::None,
                                    WATCHER_PATH,
                                    WATCHER_NAME,
                                    "StatusNotifierItemUnregistered",
                                    &(k.as_str(),),
                                ));
                            }
                        }
                        if !*pending_emit {
                            *pending_emit = true;
                            *emit_deadline = Instant::now() + REFRESH_COALESCE;
                        }
                    };

                let now = Instant::now();
                let due: Vec<_> = retries
                    .values()
                    .filter(|r| now >= r.due)
                    .map(|r| (r.bus.clone(), r.path.clone(), r.sender.clone()))
                    .collect();

                let mut process = |ev: TrayBusEvent| match ev {
                    TrayBusEvent::Registered(bus, path, sender) => {
                        let key = format!("{bus}{path}");
                        let tries = retries.remove(&key).map_or(0, |r| r.tries);
                        if let Some(item) = query_sni_item(&conn, &bus, &path) {
                            let key = item.key.clone();
                            {
                                let mut set = tracked.lock().unwrap_or_else(|e| e.into_inner());
                                set.insert(item.bus.clone());
                                if !item.unique_owner.is_empty() {
                                    set.insert(item.unique_owner.clone());
                                }
                            }
                            items_bg
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .insert(key, item);
                            if is_primary_watcher {
                                let _ = zbus::block_on(conn.emit_signal(
                                    Option::<&str>::None,
                                    WATCHER_PATH,
                                    WATCHER_NAME,
                                    "StatusNotifierItemRegistered",
                                    &(format!("{bus}{path}"),),
                                ));
                            }
                            if !pending_emit {
                                pending_emit = true;
                                emit_deadline = Instant::now() + HYDRATE_COALESCE;
                            }
                        } else if let Some(&secs) = REGISTER_RETRY_SECS.get(tries) {
                            // An app that registers while it is still starting may not
                            // answer yet, and it will not register twice.
                            let retry = RegisterRetry {
                                due: Instant::now() + Duration::from_secs(secs),
                                tries: tries + 1,
                                bus,
                                path,
                                sender,
                            };
                            retries.insert(key, retry);
                        } else {
                            let (has_live, bus_used, sender_used) = {
                                let map = items_bg.lock().unwrap_or_else(|e| e.into_inner());
                                let live = map.contains_key(&key);
                                let bu = map.values().any(|it| matches_bus_name(it, &bus));
                                let su = sender.as_deref().is_some_and(|s| {
                                    map.values().any(|it| matches_bus_name(it, s))
                                });
                                (live, bu, su)
                            };
                            if !has_live {
                                shared
                                    .lock()
                                    .unwrap_or_else(|e| e.into_inner())
                                    .items
                                    .remove(&key);
                                if !bus_used || !sender_used {
                                    let mut set = tracked.lock().unwrap_or_else(|e| e.into_inner());
                                    if !bus_used {
                                        set.remove(&bus);
                                    }
                                    if !sender_used && let Some(s) = sender.as_deref() {
                                        set.remove(s);
                                    }
                                }
                            }
                        }
                    }
                    TrayBusEvent::UnregisteredKey(key) => {
                        retries.remove(&key);
                        let present = items_bg
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .contains_key(&key);
                        if present {
                            remove_by_keys(vec![key], &mut pending_emit, &mut emit_deadline);
                        } else {
                            shared
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .items
                                .remove(&key);
                        }
                    }
                    TrayBusEvent::OwnerChanged {
                        name,
                        old_owner,
                        new_owner,
                    } => {
                        if new_owner.is_empty() {
                            // An app that quit before it answered: ask once more now, which
                            // fails at once and forgets it.
                            for r in retries.values_mut() {
                                if r.bus == name || r.sender.as_deref() == Some(name.as_str()) {
                                    r.due = Instant::now();
                                    r.tries = REGISTER_RETRY_SECS.len();
                                }
                            }
                            // If `name == old_owner`, the unique connection closed; otherwise
                            // only an individual well-known name was released (keep unrelated
                            // SNI items on the same connection alive).
                            let keys: Vec<String> = items_bg
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .iter()
                                .filter(|(_, it)| {
                                    if name == old_owner && !old_owner.is_empty() {
                                        matches_bus_name(it, &old_owner)
                                    } else {
                                        !name.is_empty() && it.bus == name
                                    }
                                })
                                .map(|(k, _)| k.clone())
                                .collect();
                            remove_by_keys(keys, &mut pending_emit, &mut emit_deadline);
                        } else if !name.is_empty() {
                            let (transferred_paths, old_still_used) = {
                                let mut map = items_bg.lock().unwrap_or_else(|e| e.into_inner());
                                let mut paths = Vec::new();
                                for it in map.values_mut() {
                                    if it.bus == name && it.unique_owner != new_owner {
                                        it.unique_owner.clone_from(&new_owner);
                                        paths.push(it.path.clone());
                                    }
                                }
                                let still = !old_owner.is_empty()
                                    && map.values().any(|it| matches_bus_name(it, &old_owner));
                                (paths, still)
                            };
                            if !transferred_paths.is_empty() {
                                {
                                    let mut set = tracked.lock().unwrap_or_else(|e| e.into_inner());
                                    set.insert(new_owner.clone());
                                    if !old_owner.is_empty() && !old_still_used {
                                        set.remove(&old_owner);
                                    }
                                }
                                // Re-query all properties from the new owner process.
                                for path in transferred_paths {
                                    let entry = pending_refreshes
                                        .entry((new_owner.clone(), Some(path)))
                                        .or_insert((0, None));
                                    entry.0 |= MASK_ALL;
                                    entry.1 = None;
                                }
                                if refresh_deadline.is_none() {
                                    refresh_deadline = Some(Instant::now() + REFRESH_COALESCE);
                                }
                                if !pending_emit {
                                    pending_emit = true;
                                    emit_deadline = Instant::now() + REFRESH_COALESCE;
                                }
                            }
                        }
                    }
                    TrayBusEvent::Refresh {
                        sender,
                        path,
                        mask,
                        status_hint,
                    } => {
                        let entry = pending_refreshes.entry((sender, path)).or_insert((0, None));
                        entry.0 |= mask;
                        if status_hint.is_some() {
                            entry.1 = status_hint;
                        }
                        if refresh_deadline.is_none() {
                            refresh_deadline = Some(Instant::now() + REFRESH_COALESCE);
                        }
                    }
                };

                for (bus, path, sender) in due {
                    process(TrayBusEvent::Registered(bus, path, sender));
                }
                if let Some(ev) = first_ev {
                    process(ev);
                    while let Ok(more) = ev_rx.try_recv() {
                        process(more);
                    }
                }

                let now = Instant::now();
                if let Some(rdl) = refresh_deadline
                    && now >= rdl
                {
                    refresh_deadline = None;
                    let batch: Vec<_> = pending_refreshes.drain().collect();
                    let mut changed = false;
                    for ((sender, path_opt), (mask, status_hint)) in batch {
                        let targets: Vec<TrayItem> = {
                            let map = items_bg.lock().unwrap_or_else(|e| e.into_inner());
                            let exact: Vec<TrayItem> = if let Some(ref p) = path_opt {
                                map.values()
                                    .filter(|it| matches_bus_name(it, &sender) && it.path == *p)
                                    .cloned()
                                    .collect()
                            } else {
                                Vec::new()
                            };
                            if !exact.is_empty() {
                                exact
                            } else {
                                map.values()
                                    .filter(|it| matches_bus_name(it, &sender))
                                    .cloned()
                                    .collect()
                            }
                        };
                        for cur in targets {
                            if let Some(updated) =
                                refresh_sni_item(&conn, &cur, mask, status_hint.as_deref())
                            {
                                let mut map = items_bg.lock().unwrap_or_else(|e| e.into_inner());
                                if map.get(&updated.key) != Some(&updated) {
                                    map.insert(updated.key.clone(), updated);
                                    changed = true;
                                }
                            }
                        }
                    }
                    if changed {
                        pending_emit = true;
                        emit_deadline = now;
                    }
                }

                if pending_emit && now >= emit_deadline {
                    pending_emit = false;
                    emit();
                }
            }
        });
    }

    TrayHandle {
        conn: conn_slot,
        steam_enabled,
    }
}

fn get_all_props(
    conn: &Connection,
    bus: &str,
    path: &str,
) -> Option<HashMap<String, OwnedVariant>> {
    let msg = zbus::block_on(conn.call_method(
        Some(bus),
        path,
        Some(PROPS_IFACE),
        "GetAll",
        &(SNI_IFACE,),
    ))
    .ok()?;
    msg.body()
        .deserialize::<HashMap<String, OwnedVariant>>()
        .ok()
}

fn get_prop(conn: &Connection, bus: &str, path: &str, prop: &str) -> Option<OwnedVariant> {
    let msg = zbus::block_on(conn.call_method(
        Some(bus),
        path,
        Some(PROPS_IFACE),
        "Get",
        &(SNI_IFACE, prop),
    ))
    .ok()?;
    msg.body().deserialize::<OwnedVariant>().ok()
}

fn variant_string(v: &Variant<'_>) -> Option<String> {
    match v {
        Variant::Str(s) => Some(s.to_string()),
        Variant::ObjectPath(p) => Some(p.to_string()),
        Variant::Variant(inner) => variant_string(inner),
        _ => None,
    }
}

fn variant_bool(v: &Variant<'_>) -> Option<bool> {
    match v {
        Variant::Bool(b) => Some(*b),
        Variant::Variant(inner) => variant_bool(inner),
        _ => None,
    }
}

/// Selects the best pixmap size FIRST (rejecting absurd dimensions > 512) and
/// extracts ONLY that entry's bytes via `Vec::<u8>::try_from(Array)` so zbus
/// never materializes 64-byte `Variant`s per byte. Falls back to the next
/// candidate if conversion or decoding fails.
fn variant_pixmap_owned(v: Variant<'_>) -> Option<RgbaIcon> {
    let mut cur = v;
    let arr = loop {
        match cur {
            Variant::Array(a) => break a,
            Variant::Variant(inner) => cur = *inner,
            _ => return None,
        }
    };
    let mut entries = Vec::<Variant<'_>>::try_from(arr).ok()?;
    let mut candidates: Vec<(i32, bool, usize)> = Vec::new();
    for (idx, elem) in entries.iter().enumerate() {
        let Variant::Structure(st) = elem else {
            continue;
        };
        let fields = st.fields();
        if fields.len() != 3 {
            continue;
        }
        let (Variant::I32(w), Variant::I32(h), Variant::Array(ba)) =
            (&fields[0], &fields[1], &fields[2])
        else {
            continue;
        };
        if *w <= 0 || *h <= 0 || *w > MAX_PIXMAP_DIM || *h > MAX_PIXMAP_DIM {
            continue;
        }
        let Some(expected) = (*w as usize)
            .checked_mul(*h as usize)
            .and_then(|n| n.checked_mul(4))
        else {
            continue;
        };
        if ba.len() < expected {
            continue;
        }
        let dist = (*w - 24).abs() + (*h - 24).abs();
        let too_small = *w < 22 || *h < 22;
        candidates.push((dist, too_small, idx));
    }
    candidates.sort_by_key(|&(dist, too_small, _)| (dist, too_small));
    for (_, _, idx) in candidates {
        let Variant::Structure(st) = std::mem::replace(&mut entries[idx], Variant::I32(0)) else {
            continue;
        };
        let mut fields = st.into_fields();
        let Some(Variant::Array(ba)) = fields.pop() else {
            continue;
        };
        let Some(Variant::I32(h)) = fields.pop() else {
            continue;
        };
        let Some(Variant::I32(w)) = fields.pop() else {
            continue;
        };
        if let Ok(bytes) = Vec::<u8>::try_from(ba)
            && let Some(icon) = decode_argb_pixmap_owned(w, h, bytes)
        {
            return Some(icon);
        }
    }
    None
}

fn take_prop_string(
    all: &mut Option<HashMap<String, OwnedVariant>>,
    conn: &Connection,
    bus: &str,
    path: &str,
    prop: &str,
) -> String {
    if let Some(map) = all.as_mut() {
        return map
            .remove(prop)
            .and_then(|v| variant_string(&v))
            .unwrap_or_default();
    }
    get_prop(conn, bus, path, prop)
        .and_then(|v| variant_string(&v))
        .unwrap_or_default()
}

fn take_prop_bool(
    all: &mut Option<HashMap<String, OwnedVariant>>,
    conn: &Connection,
    bus: &str,
    path: &str,
    prop: &str,
) -> bool {
    if let Some(map) = all.as_mut() {
        return map
            .remove(prop)
            .and_then(|v| variant_bool(&v))
            .unwrap_or(false);
    }
    get_prop(conn, bus, path, prop)
        .and_then(|v| variant_bool(&v))
        .unwrap_or(false)
}

fn take_prop_pixmap(
    all: &mut Option<HashMap<String, OwnedVariant>>,
    conn: &Connection,
    bus: &str,
    path: &str,
    prop: &str,
) -> Option<Arc<RgbaIcon>> {
    let val = if let Some(map) = all.as_mut() {
        map.remove(prop)?
    } else {
        get_prop(conn, bus, path, prop)?
    };
    variant_pixmap_owned(Variant::from(val)).map(Arc::new)
}

fn resolve_unique_owner(conn: &Connection, bus: &str) -> String {
    if bus.starts_with(':') {
        return bus.to_owned();
    }
    zbus::block_on(conn.call_method(
        Some("org.freedesktop.DBus"),
        "/org/freedesktop/DBus",
        Some("org.freedesktop.DBus"),
        "GetNameOwner",
        &(bus,),
    ))
    .ok()
    .and_then(|msg| msg.body().deserialize::<String>().ok())
    .unwrap_or_else(|| bus.to_owned())
}

fn opt_icon_eq(a: &Option<Arc<RgbaIcon>>, b: &Option<Arc<RgbaIcon>>) -> bool {
    match (a, b) {
        (Some(x), Some(y)) => Arc::ptr_eq(x, y) || x == y,
        (None, None) => true,
        _ => false,
    }
}

fn try_get_prop_string(conn: &Connection, bus: &str, path: &str, prop: &str) -> Option<String> {
    get_prop(conn, bus, path, prop).and_then(|v| variant_string(&v))
}

fn try_get_prop_pixmap(
    conn: &Connection,
    bus: &str,
    path: &str,
    prop: &str,
) -> Option<Option<Arc<RgbaIcon>>> {
    let val = get_prop(conn, bus, path, prop)?;
    Some(variant_pixmap_owned(Variant::from(val)).map(Arc::new))
}

fn refresh_sni_item(
    conn: &Connection,
    cur: &TrayItem,
    mask: u8,
    status_hint: Option<&str>,
) -> Option<TrayItem> {
    let mut next = cur.clone();
    let bus = cur.bus.as_str();
    let path = cur.path.as_str();

    if mask == MASK_ALL {
        let mut updated = query_sni_item_with_owner(conn, bus, path, Some(&cur.unique_owner))?;
        let abs_icon = std::path::Path::new(&updated.icon_name).is_absolute();
        let icon_same = !abs_icon
            && updated.icon_name == cur.icon_name
            && updated.icon_theme_path == cur.icon_theme_path
            && opt_icon_eq(&updated.raw_icon_pixmap, &cur.raw_icon_pixmap)
            && opt_icon_eq(&updated.overlay_pixmap, &cur.overlay_pixmap);
        if icon_same {
            updated.icon_rev = cur.icon_rev;
        }
        return Some(updated);
    }
    if (mask & MASK_TITLE) != 0
        && let Some(title) = try_get_prop_string(conn, bus, path, "Title")
    {
        next.tooltip = if title.is_empty() {
            next.id.clone()
        } else {
            title.clone()
        };
        next.title = title;
    }
    let mut attention_flipped = false;
    if (mask & MASK_STATUS) != 0 {
        let was_att = cur.status.eq_ignore_ascii_case("NeedsAttention");
        let status = match status_hint {
            Some(s) => s.to_owned(),
            None => {
                try_get_prop_string(conn, bus, path, "Status").unwrap_or_else(|| cur.status.clone())
            }
        };
        let is_att = status.eq_ignore_ascii_case("NeedsAttention");
        next.status = status;
        attention_flipped = was_att != is_att;
    }
    let is_attention = next.status.eq_ignore_ascii_case("NeedsAttention");
    if (mask & MASK_ICON) != 0 || attention_flipped {
        let icon_name_opt = if is_attention {
            match try_get_prop_string(conn, bus, path, "AttentionIconName") {
                Some(att) if !att.is_empty() => Some(att),
                Some(_) => try_get_prop_string(conn, bus, path, "IconName"),
                None => try_get_prop_string(conn, bus, path, "IconName"),
            }
        } else {
            try_get_prop_string(conn, bus, path, "IconName")
        };
        if let Some(icon_name) = icon_name_opt {
            next.icon_name = icon_name;
        }
        if let Some(icon_theme_path) = try_get_prop_string(conn, bus, path, "IconThemePath") {
            next.icon_theme_path = icon_theme_path;
        }
        let raw_opt = if is_attention {
            match try_get_prop_pixmap(conn, bus, path, "AttentionIconPixmap") {
                Some(Some(px)) => Some(Some(px)),
                Some(None) | None => try_get_prop_pixmap(conn, bus, path, "IconPixmap"),
            }
        } else {
            try_get_prop_pixmap(conn, bus, path, "IconPixmap")
        };
        if let Some(raw_pixmap) = raw_opt {
            next.raw_icon_pixmap = raw_pixmap;
        }
    }
    if (mask & MASK_OVERLAY) != 0
        && let Some(ov) = try_get_prop_pixmap(conn, bus, path, "OverlayIconPixmap")
    {
        next.overlay_pixmap = ov;
    }
    let abs_icon_refreshed = ((mask & MASK_ICON) != 0 || mask == MASK_ALL || attention_flipped)
        && std::path::Path::new(&next.icon_name).is_absolute();
    let icon_changed = abs_icon_refreshed
        || next.icon_name != cur.icon_name
        || next.icon_theme_path != cur.icon_theme_path
        || !opt_icon_eq(&next.raw_icon_pixmap, &cur.raw_icon_pixmap)
        || !opt_icon_eq(&next.overlay_pixmap, &cur.overlay_pixmap);
    if icon_changed {
        next.icon_pixmap = build_composited_icon(&next.raw_icon_pixmap, &next.overlay_pixmap);
        next.icon_rev = next_icon_rev();
    }
    Some(next)
}

fn query_sni_item(conn: &Connection, bus: &str, path: &str) -> Option<TrayItem> {
    query_sni_item_with_owner(conn, bus, path, None)
}

fn query_sni_item_with_owner(
    conn: &Connection,
    bus: &str,
    path: &str,
    cached_owner: Option<&str>,
) -> Option<TrayItem> {
    let mut all = get_all_props(conn, bus, path).filter(|m| m.contains_key("Id"));
    let id = if let Some(map) = all.as_mut() {
        map.remove("Id")
            .and_then(|v| variant_string(&v))
            .unwrap_or_default()
    } else {
        // Bail out immediately if both GetAll and Get("Id") fail (avoids 11x 800ms stall).
        try_get_prop_string(conn, bus, path, "Id")?
    };
    if id.is_empty() {
        return None;
    }
    let unique_owner = match cached_owner.filter(|s| !s.is_empty()) {
        Some(o) => o.to_owned(),
        None => resolve_unique_owner(conn, bus),
    };
    let title = take_prop_string(&mut all, conn, bus, path, "Title");
    let status = take_prop_string(&mut all, conn, bus, path, "Status");
    let is_attention = status.eq_ignore_ascii_case("NeedsAttention");
    let icon_name = if is_attention {
        let att = take_prop_string(&mut all, conn, bus, path, "AttentionIconName");
        if att.is_empty() {
            take_prop_string(&mut all, conn, bus, path, "IconName")
        } else {
            att
        }
    } else {
        take_prop_string(&mut all, conn, bus, path, "IconName")
    };
    let icon_theme_path = take_prop_string(&mut all, conn, bus, path, "IconThemePath");
    let raw_icon_pixmap = if is_attention {
        take_prop_pixmap(&mut all, conn, bus, path, "AttentionIconPixmap")
            .or_else(|| take_prop_pixmap(&mut all, conn, bus, path, "IconPixmap"))
    } else {
        take_prop_pixmap(&mut all, conn, bus, path, "IconPixmap")
    };
    let overlay_pixmap = take_prop_pixmap(&mut all, conn, bus, path, "OverlayIconPixmap");
    let icon_pixmap = build_composited_icon(&raw_icon_pixmap, &overlay_pixmap);
    let menu_path = take_prop_string(&mut all, conn, bus, path, "Menu");
    let item_is_menu = take_prop_bool(&mut all, conn, bus, path, "ItemIsMenu");
    let tooltip = if title.is_empty() {
        id.clone()
    } else {
        title.clone()
    };

    Some(TrayItem {
        key: format!("{bus}{path}"),
        bus: bus.to_owned(),
        unique_owner,
        path: path.to_owned(),
        id,
        title,
        status,
        icon_name,
        icon_theme_path,
        icon_pixmap,
        raw_icon_pixmap,
        overlay_pixmap,
        icon_rev: next_icon_rev(),
        menu_path,
        item_is_menu,
        tooltip,
    })
}

fn parse_dbusmenu_tuple(
    id: i32,
    props: &HashMap<String, OwnedVariant>,
    children_raw: &[OwnedVariant],
    depth: usize,
) -> Option<MenuEntry> {
    if depth > MAX_DBUSMENU_DEPTH {
        return None;
    }
    let mut label = String::new();
    let mut enabled = true;
    let mut visible = true;
    let mut is_separator = false;
    let mut toggle_state = None;
    for (key, val) in props {
        let mut inner: &Variant<'_> = val;
        while let Variant::Variant(b) = inner {
            inner = b.as_ref();
        }
        match key.as_str() {
            "label" => {
                if let Variant::Str(s) = inner {
                    label = s.replace('_', "");
                }
            }
            "enabled" => {
                if let Variant::Bool(b) = inner {
                    enabled = *b;
                }
            }
            "visible" => {
                if let Variant::Bool(b) = inner {
                    visible = *b;
                }
            }
            "type" => {
                if let Variant::Str(s) = inner
                    && s == "separator"
                {
                    is_separator = true;
                }
            }
            "toggle-state" => {
                if let Variant::I32(n) = inner
                    && *n >= 0
                {
                    toggle_state = Some(*n == 1);
                }
            }
            _ => {}
        }
    }
    if !visible {
        return None;
    }
    let mut children = Vec::new();
    for c in children_raw {
        let mut node: &Variant<'_> = c;
        while let Variant::Variant(b) = node {
            node = b.as_ref();
        }
        if let Some(entry) = parse_dbusmenu_node(node, depth + 1) {
            children.push(entry);
        }
    }
    Some(MenuEntry {
        id,
        label,
        enabled,
        is_separator,
        toggle_state,
        children,
    })
}

fn parse_dbusmenu_node(v: &Variant<'_>, depth: usize) -> Option<MenuEntry> {
    if depth > MAX_DBUSMENU_DEPTH {
        return None;
    }
    let Variant::Structure(st) = v else {
        return None;
    };
    let fields = st.fields();
    if fields.len() != 3 {
        return None;
    }
    let id = match &fields[0] {
        Variant::I32(n) => *n,
        _ => return None,
    };
    let mut label = String::new();
    let mut enabled = true;
    let mut visible = true;
    let mut is_separator = false;
    let mut toggle_state = None;
    if let Variant::Dict(dict) = &fields[1] {
        for (k, val) in dict.iter() {
            let Variant::Str(key) = k else { continue };
            let inner = match val {
                Variant::Variant(b) => b.as_ref(),
                other => other,
            };
            match key.as_str() {
                "label" => {
                    if let Variant::Str(s) = inner {
                        label = s.replace('_', "");
                    }
                }
                "enabled" => {
                    if let Variant::Bool(b) = inner {
                        enabled = *b;
                    }
                }
                "visible" => {
                    if let Variant::Bool(b) = inner {
                        visible = *b;
                    }
                }
                "type" => {
                    if let Variant::Str(s) = inner
                        && s == "separator"
                    {
                        is_separator = true;
                    }
                }
                "toggle-state" => {
                    if let Variant::I32(n) = inner
                        && *n >= 0
                    {
                        toggle_state = Some(*n == 1);
                    }
                }
                _ => {}
            }
        }
    }
    if !visible {
        return None;
    }
    let mut children = Vec::new();
    if let Variant::Array(arr) = &fields[2] {
        for c in arr.iter() {
            let node = match c {
                Variant::Variant(b) => b.as_ref(),
                other => other,
            };
            if let Some(entry) = parse_dbusmenu_node(node, depth + 1) {
                children.push(entry);
            }
        }
    }
    Some(MenuEntry {
        id,
        label,
        enabled,
        is_separator,
        toggle_state,
        children,
    })
}

fn is_pid_steam(pid: u32) -> bool {
    use std::io::Read;
    let Ok(mut f) = std::fs::File::open(format!("/proc/{pid}/comm")) else {
        return false;
    };
    let mut buf = [0u8; 64];
    let Ok(n) = f.read(&mut buf) else {
        return false;
    };
    buf[..n].trim_ascii() == b"steam"
}

fn find_steam_pid() -> Option<u32> {
    let entries = std::fs::read_dir("/proc").ok()?;
    for e in entries.flatten() {
        let name = e.file_name();
        let Some(s) = name.to_str() else { continue };
        if !s.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let Ok(pid) = s.parse::<u32>() else { continue };
        if is_pid_steam(pid) {
            return Some(pid);
        }
    }
    None
}

#[allow(dead_code)]
pub fn is_steam_running() -> bool {
    find_steam_pid().is_some()
}

/// Toggles Steam's floating Friends List via typed `bar-anchor` compositor APIs.
pub fn toggle_steam_friends() {
    thread::spawn(|| {
        let windows = bar_anchor::windows().unwrap_or_default();
        if let Some(friends) = windows.iter().find(|w| {
            w.mapped
                && w.app_id.eq_ignore_ascii_case("steam")
                && (w.title == "Friends List" || w.title.contains("Friends"))
        }) {
            let monitors = bar_anchor::monitors().unwrap_or_default();
            let visible = monitors.iter().any(|m| {
                m.active_workspace
                    .as_ref()
                    .is_some_and(|ws| ws.id == friends.workspace_id)
            });
            let target = bar_anchor::WindowTarget::Id(friends.id.clone());
            if visible {
                let _ = bar_anchor::close(&target);
            } else if let Some(active_ws) = monitors
                .iter()
                .find(|m| m.focused)
                .and_then(|m| m.active_workspace.as_ref())
                .map(|ws| ws.id)
            {
                let _ = bar_anchor::move_window(
                    &target,
                    &bar_anchor::WorkspaceRef::Id(active_ws),
                    true,
                );
            }
            return;
        }
        if let Some(child) = spawn_detached("steam", &["steam://open/friends"]) {
            crate::reap_child(child);
        }
    });
}

fn spawn_detached(bin: &str, args: &[&str]) -> Option<Child> {
    let mut cmd = Command::new(bin);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    if gantry::runner::strip_gsk_renderer_enabled() {
        cmd.env_remove("GSK_RENDERER");
    }
    cmd.spawn().ok()
}

struct IconCacheEntry {
    icon_name: String,
    icon_theme_path: String,
    icon_rev: u64,
    icon_px: i32,
    icon: CachedIcon,
}

#[derive(Default)]
struct TrayIconCacheInner {
    added_theme_paths: HashSet<String>,
    paintables: HashMap<String, Vec<IconCacheEntry>>,
    total_entries: usize,
}

#[derive(Clone)]
enum CachedIcon {
    Paintable(gdk::Paintable),
    IconName(String),
    None,
}

/// Shared across all monitor surfaces so each tray icon decodes and uploads once.
#[derive(Clone, Default)]
pub struct TrayIconCache {
    inner: Rc<RefCell<TrayIconCacheInner>>,
}

impl TrayIconCache {
    fn resolve(&self, item: &TrayItem, icon_px: i32) -> CachedIcon {
        if let Some(entries) = self.inner.borrow().paintables.get(item.key.as_str())
            && let Some(hit) = entries.iter().find(|e| {
                e.icon_rev == item.icon_rev
                    && e.icon_px == icon_px
                    && e.icon_name == item.icon_name
                    && e.icon_theme_path == item.icon_theme_path
            })
        {
            return hit.icon.clone();
        }
        let resolved = self.build_icon(item);
        let mut inner = self.inner.borrow_mut();
        if inner.total_entries > 128 {
            inner.paintables.clear();
            inner.total_entries = 0;
        }
        let mut dropped = 0usize;
        let bucket = inner.paintables.entry(item.key.clone()).or_default();
        if bucket.len() >= 4 {
            dropped = bucket.len();
            bucket.clear();
        }
        bucket.push(IconCacheEntry {
            icon_name: item.icon_name.clone(),
            icon_theme_path: item.icon_theme_path.clone(),
            icon_rev: item.icon_rev,
            icon_px,
            icon: resolved.clone(),
        });
        inner.total_entries = inner.total_entries.saturating_sub(dropped) + 1;
        resolved
    }

    fn build_icon(&self, item: &TrayItem) -> CachedIcon {
        if !item.icon_name.is_empty() {
            let p = std::path::Path::new(&item.icon_name);
            if p.is_absolute()
                && p.exists()
                && let Some((_, w, h)) = gtk::gdk_pixbuf::Pixbuf::file_info(p)
                && w > 0
                && h > 0
                && w <= MAX_ICON_FILE_DIM
                && h <= MAX_ICON_FILE_DIM
                && let Ok(tex) = gdk::Texture::from_filename(p)
            {
                return CachedIcon::Paintable(tex.upcast());
            }
            if let Some(display) = gdk::Display::default() {
                let theme = gtk::IconTheme::for_display(&display);
                if !item.icon_theme_path.is_empty() {
                    let need_add = self
                        .inner
                        .borrow_mut()
                        .added_theme_paths
                        .insert(item.icon_theme_path.clone());
                    if need_add {
                        theme.add_search_path(&item.icon_theme_path);
                    }
                }
                if theme.has_icon(&item.icon_name) {
                    return CachedIcon::IconName(item.icon_name.clone());
                }
            }
        }
        if let Some(icon) = &item.icon_pixmap {
            let bytes = glib::Bytes::from(&icon.data);
            let tex = gdk::MemoryTexture::new(
                icon.width,
                icon.height,
                gdk::MemoryFormat::R8g8b8a8,
                &bytes,
                (icon.width * 4) as usize,
            );
            return CachedIcon::Paintable(tex.upcast());
        }
        CachedIcon::None
    }
}

struct TrayButtonSlot {
    btn: gtk::Button,
    img: Option<gtk::Image>,
    meta: Rc<RefCell<TrayClickMeta>>,
    tooltip: String,
    icon_name: String,
    icon_theme_path: String,
    icon_rev: u64,
    icon_px: i32,
}

/// Diffs tray buttons in place per monitor surface without tearing down open popovers.
pub struct TrayPillController {
    pill: gtk::Box,
    steam_btn: Option<gtk::Button>,
    slots: HashMap<String, TrayButtonSlot>,
    order: Vec<String>,
    icon_cache: TrayIconCache,
}

impl TrayPillController {
    pub fn new(pill: gtk::Box, icon_cache: TrayIconCache) -> Self {
        Self {
            pill,
            steam_btn: None,
            slots: HashMap::new(),
            order: Vec::new(),
            icon_cache,
        }
    }

    /// Dismisses any active popover parented to this controller's tray buttons before teardown.
    pub fn dispose(&self) {
        let _ = bump_menu_req();
        for slot in self.slots.values() {
            popdown_if_parent(&slot.btn);
        }
        if let Some(sb) = self.steam_btn.as_ref() {
            popdown_if_parent(sb);
        }
    }

    pub fn update(
        &mut self,
        snapshot: &TraySnapshot,
        cfg: &TrayConfig,
        handle: &TrayHandle,
        bar_height: i32,
    ) -> bool {
        let icon_px = (bar_height - 16).clamp(18, 22);
        let show_steam = cfg.steam_friends && snapshot.steam_running;
        let visible_items: Vec<&TrayItem> = snapshot
            .items
            .iter()
            .filter(|it| !(cfg.steam_friends && it.id.eq_ignore_ascii_case("steam")))
            .filter(|it| !it.status.eq_ignore_ascii_case("Passive"))
            .collect();

        if visible_items.is_empty() && !show_steam {
            if self.pill.get_visible() {
                self.pill.set_visible(false);
            }
            // Drop removed buttons (closing any active popover parented to them).
            for (_, slot) in self.slots.drain() {
                popdown_if_parent(&slot.btn);
                self.pill.remove(&slot.btn);
            }
            self.order.clear();
            if let Some(sb) = self.steam_btn.take() {
                popdown_if_parent(&sb);
                self.pill.remove(&sb);
            }
            return false;
        }

        if show_steam && self.steam_btn.is_none() {
            let btn = gtk::Button::with_label("\u{f1b6}");
            btn.add_css_class("gantry-mod");
            btn.add_css_class("gantry-tray-btn");
            btn.add_css_class("gantry-icon");
            btn.set_valign(gtk::Align::Center);
            btn.set_tooltip_text(Some("Steam\nLeft: toggle Friends List · Right: menu"));
            btn.connect_clicked(|_| {
                toggle_steam_friends();
            });
            let right = gtk::GestureClick::new();
            right.set_button(3);
            right.connect_pressed(|g, _, _, _| {
                if let Some(w) = g.widget()
                    && let Ok(b) = w.downcast::<gtk::Button>()
                {
                    show_steam_menu(&b);
                }
            });
            btn.add_controller(right);
            self.pill.prepend(&btn);
            self.steam_btn = Some(btn);
        } else if !show_steam && let Some(sb) = self.steam_btn.take() {
            popdown_if_parent(&sb);
            self.pill.remove(&sb);
        }

        let next_keys: HashSet<&str> = visible_items.iter().map(|i| i.key.as_str()).collect();
        let stale: Vec<String> = self
            .slots
            .keys()
            .filter(|k| !next_keys.contains(k.as_str()))
            .cloned()
            .collect();
        for k in stale {
            if let Some(slot) = self.slots.remove(&k) {
                popdown_if_parent(&slot.btn);
                self.pill.remove(&slot.btn);
            }
        }

        let mut new_order = Vec::with_capacity(visible_items.len());
        let mut order_changed = visible_items.len() != self.order.len();
        for (idx, item) in visible_items.iter().enumerate() {
            if self.order.get(idx).map(String::as_str) != Some(item.key.as_str()) {
                order_changed = true;
            }
            new_order.push(item.key.clone());

            let next_meta = TrayClickMeta {
                bus: item.bus.clone(),
                path: item.path.clone(),
                menu_path: item.menu_path.clone(),
                item_is_menu: item.item_is_menu,
                focus_ws: focus_workspace_for_item(&item.id, &cfg.focus_map),
            };
            if let Some(slot) = self.slots.get_mut(&item.key) {
                if slot.tooltip != item.tooltip {
                    slot.btn.set_tooltip_text(Some(&item.tooltip));
                    slot.tooltip.clear();
                    slot.tooltip.push_str(&item.tooltip);
                }
                *slot.meta.borrow_mut() = next_meta;
                let icon_changed = slot.icon_rev != item.icon_rev
                    || slot.icon_px != icon_px
                    || slot.icon_name != item.icon_name
                    || slot.icon_theme_path != item.icon_theme_path;
                if icon_changed {
                    apply_tray_icon(&slot.btn, &mut slot.img, item, icon_px, &self.icon_cache);
                    slot.icon_name.clone_from(&item.icon_name);
                    slot.icon_theme_path.clone_from(&item.icon_theme_path);
                    slot.icon_rev = item.icon_rev;
                    slot.icon_px = icon_px;
                }
            } else {
                let btn = gtk::Button::new();
                btn.add_css_class("gantry-mod");
                btn.add_css_class("gantry-tray-btn");
                btn.set_valign(gtk::Align::Center);
                btn.set_tooltip_text(Some(&item.tooltip));
                let mut img = None;
                apply_tray_icon(&btn, &mut img, item, icon_px, &self.icon_cache);
                let meta = Rc::new(RefCell::new(next_meta));
                {
                    let h = handle.clone();
                    let m = Rc::clone(&meta);
                    btn.connect_clicked(move |btn| {
                        let token = gdk::Display::default().and_then(|d| {
                            let ctx = d.app_launch_context();
                            ctx.startup_notify_id(None::<&gtk::gio::AppInfo>, &[])
                                .map(|g| g.to_string())
                        });
                        let snap_m = m.borrow().clone();
                        if snap_m.item_is_menu {
                            open_sni_menu(btn, &h, &snap_m.bus, &snap_m.menu_path);
                        } else {
                            h.activate_meta(&snap_m, 0, 0, token);
                        }
                    });
                }
                {
                    let h = handle.clone();
                    let m = Rc::clone(&meta);
                    let right = gtk::GestureClick::new();
                    right.set_button(3);
                    right.connect_pressed(move |g, _, _, _| {
                        if let Some(w) = g.widget()
                            && let Ok(b) = w.downcast::<gtk::Button>()
                        {
                            let snap_m = m.borrow().clone();
                            open_sni_menu(&b, &h, &snap_m.bus, &snap_m.menu_path);
                        }
                    });
                    btn.add_controller(right);
                }
                self.pill.append(&btn);
                self.slots.insert(
                    item.key.clone(),
                    TrayButtonSlot {
                        btn,
                        img,
                        meta,
                        tooltip: item.tooltip.clone(),
                        icon_name: item.icon_name.clone(),
                        icon_theme_path: item.icon_theme_path.clone(),
                        icon_rev: item.icon_rev,
                        icon_px,
                    },
                );
            }
        }

        if order_changed {
            let mut prev: Option<gtk::Widget> = self.steam_btn.clone().map(|b| b.upcast());
            for key in &new_order {
                if let Some(slot) = self.slots.get(key) {
                    let w: gtk::Widget = slot.btn.clone().upcast();
                    self.pill.reorder_child_after(&w, prev.as_ref());
                    prev = Some(w);
                }
            }
        }
        self.order = new_order;

        if !self.pill.get_visible() {
            self.pill.set_visible(true);
        }
        true
    }
}

fn apply_tray_icon(
    btn: &gtk::Button,
    img_slot: &mut Option<gtk::Image>,
    item: &TrayItem,
    icon_px: i32,
    cache: &TrayIconCache,
) {
    match cache.resolve(item, icon_px) {
        CachedIcon::Paintable(p) => {
            if let Some(img) = img_slot {
                img.set_paintable(Some(&p));
                img.set_pixel_size(icon_px);
            } else {
                let img = gtk::Image::from_paintable(Some(&p));
                img.set_pixel_size(icon_px);
                btn.set_child(Some(&img));
                *img_slot = Some(img);
            }
        }
        CachedIcon::IconName(name) => {
            if let Some(img) = img_slot {
                img.set_icon_name(Some(&name));
                img.set_pixel_size(icon_px);
            } else {
                let img = gtk::Image::from_icon_name(&name);
                img.set_pixel_size(icon_px);
                btn.set_child(Some(&img));
                *img_slot = Some(img);
            }
        }
        CachedIcon::None => {
            *img_slot = None;
            let short: String = item.id.chars().take(1).collect();
            btn.set_label(&short);
        }
    }
}

fn spawn_and_reap(bin: &str, args: &[&str]) {
    if let Some(child) = spawn_detached(bin, args) {
        crate::reap_child(child);
    }
}

thread_local! {
    static ACTIVE_TRAY_POPOVER: RefCell<Option<glib::WeakRef<gtk::Popover>>> =
        const { RefCell::new(None) };
}

fn popdown_if_parent(parent: &gtk::Button) {
    let to_close = ACTIVE_TRAY_POPOVER.with(|slot| {
        let cur = slot.borrow();
        let pop = cur.as_ref().and_then(|w| w.upgrade())?;
        if pop.parent().as_ref() == Some(parent.upcast_ref::<gtk::Widget>()) {
            Some(pop)
        } else {
            None
        }
    });
    if let Some(pop) = to_close {
        pop.popdown();
    }
}

fn replace_active_tray_popover(next: &gtk::Popover) {
    // Drop the RefMut borrow BEFORE calling popdown(), which synchronously fires `closed`.
    let old = ACTIVE_TRAY_POPOVER.with(|slot| {
        slot.borrow_mut()
            .replace(next.downgrade())
            .and_then(|w| w.upgrade())
    });
    if let Some(old) = old {
        old.popdown();
    }
}

fn show_steam_menu(parent: &gtk::Button) {
    let _ = bump_menu_req();
    let pop = gtk::Popover::new();
    pop.set_parent(parent);
    pop.add_css_class("gantry-popover");
    let box_ = gtk::Box::new(gtk::Orientation::Vertical, 2);
    let entries: &[(&str, fn())] = &[
        ("Friends List", toggle_steam_friends),
        ("Library", || {
            spawn_and_reap("steam", &["steam://open/games"])
        }),
        ("Store", || spawn_and_reap("steam", &["steam://open/store"])),
        ("Settings", || {
            spawn_and_reap("steam", &["steam://open/settings"])
        }),
        ("Exit Steam", || spawn_and_reap("steam", &["-shutdown"])),
    ];
    for (idx, (label, action)) in entries.iter().enumerate() {
        if idx == 4 {
            box_.append(&gtk::Separator::new(gtk::Orientation::Horizontal));
        }
        let b = gtk::Button::with_label(label);
        b.add_css_class("gantry-menu-item");
        let pop_weak = pop.downgrade();
        let act = *action;
        b.connect_clicked(move |_| {
            if let Some(p) = pop_weak.upgrade() {
                p.popdown();
            }
            act();
        });
        box_.append(&b);
    }
    pop.set_child(Some(&box_));
    pop.connect_closed(|p| {
        ACTIVE_TRAY_POPOVER.with(|slot| {
            let mut cur = slot.borrow_mut();
            if cur.as_ref().and_then(|w| w.upgrade()).as_ref() == Some(p) {
                *cur = None;
            }
        });
        p.unparent();
    });
    replace_active_tray_popover(&pop);
    pop.popup();
}

thread_local! {
    static ACTIVE_MENU_REQ: Cell<u64> = const { Cell::new(0) };
}

fn bump_menu_req() -> u64 {
    ACTIVE_MENU_REQ.with(|c| {
        let next = c.get().wrapping_add(1);
        c.set(next);
        next
    })
}

fn open_sni_menu(parent: &gtk::Button, handle: &TrayHandle, bus: &str, menu_path: &str) {
    let req_id = bump_menu_req();
    let parent_weak = parent.downgrade();
    let h_fetch = handle.clone();
    let bus_f = bus.to_owned();
    let menu_f = menu_path.to_owned();
    let (tx, rx) = async_channel::bounded::<Vec<MenuEntry>>(1);
    thread::spawn(move || {
        let entries = h_fetch.fetch_menu_meta(&bus_f, &menu_f);
        let _ = tx.send_blocking(entries);
    });
    let h_ui = handle.clone();
    let bus_ui = bus.to_owned();
    let menu_ui = menu_path.to_owned();
    glib::spawn_future_local(async move {
        let Ok(entries) = rx.recv().await else {
            return;
        };
        if ACTIVE_MENU_REQ.with(Cell::get) != req_id {
            return;
        }
        if entries.is_empty() {
            return;
        }
        let Some(parent) = parent_weak.upgrade() else {
            return;
        };
        if !parent.is_mapped() {
            return;
        }
        let pop = gtk::Popover::new();
        pop.set_parent(&parent);
        pop.add_css_class("gantry-popover");
        let box_ = gtk::Box::new(gtk::Orientation::Vertical, 2);
        populate_menu_box(&box_, &entries, &pop, &h_ui, &bus_ui, &menu_ui);
        pop.set_child(Some(&box_));
        pop.connect_closed(|p| {
            ACTIVE_TRAY_POPOVER.with(|slot| {
                let mut cur = slot.borrow_mut();
                if cur.as_ref().and_then(|w| w.upgrade()).as_ref() == Some(p) {
                    *cur = None;
                }
            });
            p.unparent();
        });
        replace_active_tray_popover(&pop);
        pop.popup();
    });
}

fn populate_menu_box(
    container: &gtk::Box,
    entries: &[MenuEntry],
    root_pop: &gtk::Popover,
    handle: &TrayHandle,
    bus: &str,
    menu_path: &str,
) {
    for entry in entries {
        if entry.is_separator {
            container.append(&gtk::Separator::new(gtk::Orientation::Horizontal));
            continue;
        }
        if entry.label.is_empty() {
            continue;
        }
        let prefix = match entry.toggle_state {
            Some(true) => "✓ ",
            Some(false) => "  ",
            None => "",
        };
        let b = gtk::Button::with_label(&format!("{prefix}{}", entry.label));
        b.add_css_class("gantry-menu-item");
        b.set_sensitive(entry.enabled);
        let h = handle.clone();
        let pop_weak = root_pop.downgrade();
        let b_str = bus.to_owned();
        let m_str = menu_path.to_owned();
        let eid = entry.id;
        b.connect_clicked(move |_| {
            if let Some(p) = pop_weak.upgrade() {
                p.popdown();
            }
            h.send_menu_click(b_str.clone(), m_str.clone(), eid);
        });
        container.append(&b);
        if !entry.children.is_empty() {
            let sub = gtk::Box::new(gtk::Orientation::Vertical, 1);
            sub.set_margin_start(12);
            populate_menu_box(&sub, &entry.children, root_pop, handle, bus, menu_path);
            container.append(&sub);
        }
    }
}

#[allow(dead_code)]
pub fn demo_tray_snapshot() -> TraySnapshot {
    TraySnapshot {
        items: vec![],
        steam_running: false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_electron_combined_and_standard_sni_registrations() {
        assert_eq!(
            parse_sni_service(
                Some(":1.42"),
                ":1.42/org/ayatana/NotificationItem/Slack_status_icon_1"
            ),
            Some((
                ":1.42".into(),
                "/org/ayatana/NotificationItem/Slack_status_icon_1".into()
            ))
        );
        assert_eq!(
            parse_sni_service(Some(":1.99"), "/StatusNotifierItem"),
            Some((":1.99".into(), "/StatusNotifierItem".into()))
        );
        assert_eq!(
            parse_sni_service(Some(":1.10"), "org.kde.ExampleApp"),
            Some(("org.kde.ExampleApp".into(), "/StatusNotifierItem".into()))
        );
        assert_eq!(parse_sni_service(None, "/StatusNotifierItem"), None);
    }

    #[test]
    fn decodes_argb_and_composites_overlay_dot() {
        let base = decode_argb_pixmap(1, 1, &[255, 0, 0, 255]).unwrap();
        assert_eq!(base.data, vec![0, 0, 255, 255]);
        let ov = decode_argb_pixmap(1, 1, &[255, 255, 0, 0]).unwrap();
        let merged = composite_overlay(&base, &ov);
        assert_eq!(merged.data, vec![255, 0, 0, 255]);
        let transparent = decode_argb_pixmap(1, 1, &[0, 10, 20, 30]).unwrap();
        assert_eq!(
            composite_overlay(&base, &transparent).data,
            vec![0, 0, 255, 255]
        );
        assert!(decode_argb_pixmap(2, 2, &[0; 4]).is_none());
    }

    #[test]
    fn focus_map_matches_case_insensitive_prefixes() {
        let mut map = BTreeMap::new();
        map.insert("slack".into(), 2);
        map.insert("discord".into(), 3);
        assert_eq!(
            focus_workspace_for_item("Slack_status_icon_1", &map),
            Some(2)
        );
        assert_eq!(
            focus_workspace_for_item("discord_status_icon", &map),
            Some(3)
        );
        assert_eq!(focus_workspace_for_item("steam", &map), None);
    }

    #[test]
    fn matches_well_known_and_unique_bus_owners() {
        let item = TrayItem {
            key: "org.example.App/StatusNotifierItem".into(),
            bus: "org.example.App".into(),
            unique_owner: ":1.77".into(),
            path: "/StatusNotifierItem".into(),
            id: "example".into(),
            title: "Example".into(),
            status: "Active".into(),
            icon_name: String::new(),
            icon_theme_path: String::new(),
            icon_pixmap: None,
            raw_icon_pixmap: None,
            overlay_pixmap: None,
            icon_rev: 1,
            menu_path: String::new(),
            item_is_menu: false,
            tooltip: "Example".into(),
        };
        assert!(matches_bus_name(&item, "org.example.App"));
        assert!(matches_bus_name(&item, ":1.77"));
        assert!(!matches_bus_name(&item, ":1.88"));
    }

    #[test]
    fn pixmap_selector_rejects_oversized_and_picks_nearest_24() {
        let make_entry = |w: i32, h: i32| {
            let n = (w as usize) * (h as usize) * 4;
            let bytes = vec![255u8; n];
            let st = zbus::wire::StructureBuilder::new()
                .add_field(w)
                .add_field(h)
                .add_field(bytes)
                .build()
                .unwrap();
            Variant::from(st)
        };
        let sig = zbus::Signature::try_from("(iiay)").unwrap();
        let mut arr = zbus::Array::new(&sig);
        arr.append(make_entry(16, 16)).unwrap();
        arr.append(make_entry(24, 24)).unwrap();
        arr.append(make_entry(600, 600)).unwrap();
        let icon = variant_pixmap_owned(Variant::Array(arr)).expect("should select 24x24");
        assert_eq!((icon.width, icon.height), (24, 24));

        let mut bomb = zbus::Array::new(&sig);
        bomb.append(make_entry(513, 513)).unwrap();
        assert!(variant_pixmap_owned(Variant::Array(bomb)).is_none());
    }

    #[test]
    fn dbusmenu_depth_is_capped() {
        let make_dict = || zbus::Dict::new(&zbus::Signature::Str, &zbus::Signature::Variant);
        let empty_arr = zbus::Array::new(&zbus::Signature::Variant);
        let mut node = zbus::wire::StructureBuilder::new()
            .add_field(1i32)
            .append_field(Variant::Dict(make_dict()))
            .add_field(empty_arr)
            .build()
            .unwrap();
        for i in 2..=20i32 {
            let mut arr = zbus::Array::new(&zbus::Signature::Variant);
            arr.append(Variant::Variant(Box::new(Variant::from(node))))
                .unwrap();
            node = zbus::wire::StructureBuilder::new()
                .add_field(i)
                .append_field(Variant::Dict(make_dict()))
                .add_field(arr)
                .build()
                .unwrap();
        }
        let mut cur = parse_dbusmenu_node(&Variant::from(node), 0).expect("root parses");
        let mut depth = 0usize;
        while let Some(child) = cur.children.into_iter().next() {
            depth += 1;
            cur = child;
        }
        assert_eq!(depth, MAX_DBUSMENU_DEPTH);
    }

    #[test]
    fn dbusmenu_tuple_parses_child_entries() {
        let mut props = HashMap::new();
        props.insert(
            "label".into(),
            Variant::from("_Quit").try_to_owned().unwrap(),
        );
        props.insert("enabled".into(), OwnedVariant::from(true));
        let child_props = zbus::Dict::new(&zbus::Signature::Str, &zbus::Signature::Variant);
        let child_arr = zbus::Array::new(&zbus::Signature::Variant);
        let child_struct = zbus::wire::StructureBuilder::new()
            .add_field(7i32)
            .append_field(Variant::Dict(child_props))
            .add_field(child_arr)
            .build()
            .unwrap();
        let owned_child = Variant::from(child_struct).try_to_owned().unwrap();
        let root = parse_dbusmenu_tuple(0, &props, &[owned_child], 0).unwrap();
        assert_eq!(root.label, "Quit");
        assert_eq!(root.children.len(), 1);
        assert_eq!(root.children[0].id, 7);
    }
}
