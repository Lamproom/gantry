//! Native `org.kde.StatusNotifierWatcher` tray, `com.canonical.dbusmenu` popover
//! menus, `xdg_activation_v1` + `focus_map` click activation, and built-in Steam
//! Friends toggle/menu (retiring `tray-activate.py`, `steam-friends.sh`, and
//! `steam-menu.xml`).

use gantry_core::config::TrayConfig;
use gantry_core::workspace::{parse_hypr_clients, parse_hypr_monitors};
use gtk::{gdk, glib, prelude::*};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;
use zbus::{Connection, MatchRule, MessageStream, OwnedVariant, Variant, interface};

const WATCHER_NAME: &str = "org.kde.StatusNotifierWatcher";
const WATCHER_PATH: &str = "/StatusNotifierWatcher";
const SNI_IFACE: &str = "org.kde.StatusNotifierItem";
const MENU_IFACE: &str = "com.canonical.dbusmenu";
const PROPS_IFACE: &str = "org.freedesktop.DBus.Properties";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RgbaIcon {
    pub width: i32,
    pub height: i32,
    pub data: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq)]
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
    pub icon_pixmap: Option<RgbaIcon>,
    pub overlay_pixmap: Option<RgbaIcon>,
    pub menu_path: String,
    pub item_is_menu: bool,
    pub tooltip: String,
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
/// Handles:
/// - Electron >= 43.4 combined registration: `":1.42/org/ayatana/NotificationItem/..."`
/// - Standard object-path registration: `"/StatusNotifierItem"` (paired with sender bus name)
/// - Standard bus-name registration: `":1.42"` or `"org.example.App"` (path defaults to `/StatusNotifierItem`)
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

/// Converts network-byte-order ARGB32 SNI pixmap bytes to straight RGBA8.
pub fn decode_argb_pixmap(width: i32, height: i32, bytes: &[u8]) -> Option<RgbaIcon> {
    if width <= 0 || height <= 0 {
        return None;
    }
    let expected = (width as usize)
        .checked_mul(height as usize)?
        .checked_mul(4)?;
    if bytes.len() < expected {
        return None;
    }
    let mut out = Vec::with_capacity(expected);
    for px in bytes[..expected].as_chunks::<4>().0 {
        // SNI IconPixmap is big-endian ARGB.
        let a = px[0];
        let r = px[1];
        let g = px[2];
        let b = px[3];
        out.extend_from_slice(&[r, g, b, a]);
    }
    Some(RgbaIcon {
        width,
        height,
        data: out,
    })
}

/// Alpha-composites `overlay` onto `base` (when dimensions match).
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
        let sa = src[3] as f32 / 255.0;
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
    items: BTreeMap<String, (String, String)>, // key -> (bus, path)
    hosts: Vec<String>,
}

struct WatcherObj {
    shared: Arc<Mutex<WatcherState>>,
    tracked: Arc<Mutex<HashSet<String>>>,
    tx: async_channel::Sender<TrayBusEvent>,
}

enum TrayBusEvent {
    Registered(String, String),
    Unregistered(String),
    Refresh(String),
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
            let _ = self.tx.send_blocking(TrayBusEvent::Registered(bus, path));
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
pub struct TrayHandle {
    conn: Arc<Mutex<Option<Connection>>>,
}

impl TrayHandle {
    /// Inert handle with no session bus connection, used for `--shoot --demo`.
    pub fn inert() -> Self {
        Self {
            conn: Arc::new(Mutex::new(None)),
        }
    }

    pub fn activate(
        &self,
        item: &TrayItem,
        x: i32,
        y: i32,
        token: Option<String>,
        focus_ws: Option<i64>,
    ) {
        let bus = item.bus.clone();
        let path = item.path.clone();
        let is_menu = item.item_is_menu;
        let conn_arc = Arc::clone(&self.conn);
        thread::spawn(move || {
            if let Some(conn) = conn_arc.lock().unwrap_or_else(|e| e.into_inner()).clone() {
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

    pub fn fetch_menu(&self, item: &TrayItem) -> Vec<MenuEntry> {
        if item.menu_path.is_empty() {
            return Vec::new();
        }
        let Some(conn) = self.conn.lock().unwrap_or_else(|e| e.into_inner()).clone() else {
            return Vec::new();
        };
        let _ = zbus::block_on(conn.call_method(
            Some(item.bus.as_str()),
            item.menu_path.as_str(),
            Some(MENU_IFACE),
            "AboutToShow",
            &(0i32,),
        ));
        let empty: Vec<&str> = Vec::new();
        let Ok(msg) = zbus::block_on(conn.call_method(
            Some(item.bus.as_str()),
            item.menu_path.as_str(),
            Some(MENU_IFACE),
            "GetLayout",
            &(0i32, -1i32, empty),
        )) else {
            return Vec::new();
        };
        let Ok((_, root)) = msg.body().deserialize::<(u32, OwnedVariant)>() else {
            return Vec::new();
        };
        parse_dbusmenu_node(&root)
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
pub fn start<F>(on_update: F) -> TrayHandle
where
    F: Fn(TraySnapshot) + Send + Sync + 'static,
{
    let on_update = Arc::new(on_update);
    let conn_slot: Arc<Mutex<Option<Connection>>> = Arc::new(Mutex::new(None));
    let items_map: Arc<Mutex<BTreeMap<String, TrayItem>>> = Arc::new(Mutex::new(BTreeMap::new()));
    let steam_flag: Arc<Mutex<bool>> = Arc::new(Mutex::new(false));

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

    // Steam process watcher (cached PID check when running, 30s /proc scan fallback when absent).
    {
        let steam_flag = Arc::clone(&steam_flag);
        let emit = emit_snapshot.clone();
        thread::spawn(move || {
            let mut cached_pid: Option<u32> = None;
            loop {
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
                thread::sleep(sleep_dur);
            }
        });
    }

    // D-Bus SNI watcher thread.
    {
        let conn_slot_bg = Arc::clone(&conn_slot);
        let items_bg = Arc::clone(&items_map);
        let emit = emit_snapshot;
        thread::spawn(move || {
            let (ev_tx, ev_rx) = async_channel::unbounded::<TrayBusEvent>();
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
                // Register as a StatusNotifierHost against the active watcher and hydrate items.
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
                    && let Variant::Array(arr) = &*val
                {
                    for elem in arr.iter() {
                        if let Variant::Str(s) = elem
                            && let Some((bus, path)) = parse_sni_service(None, s.as_str())
                        {
                            let _ = ev_tx.send_blocking(TrayBusEvent::Registered(bus, path));
                        }
                    }
                }
                if let Ok(rule_watcher) = MatchRule::builder()
                    .msg_type(zbus::message::Type::Signal)
                    .interface(WATCHER_NAME)
                    .build()
                    && let Ok(mut sw) =
                        zbus::block_on(MessageStream::for_match_rule(rule_watcher, &conn, None))
                {
                    let tx_w = ev_tx.clone();
                    thread::spawn(move || {
                        loop {
                            let next = zbus::block_on(std::future::poll_fn(|cx| {
                                use futures_core::Stream;
                                use std::pin::Pin;
                                Pin::new(&mut sw).poll_next(cx)
                            }));
                            match next {
                                Some(Ok(msg)) => {
                                    let member =
                                        msg.header().member().map(|m| m.as_str().to_owned());
                                    if let Ok(service) = msg.body().deserialize::<String>()
                                        && let Some((bus, path)) = parse_sni_service(None, &service)
                                    {
                                        let ev = match member.as_deref() {
                                            Some("StatusNotifierItemRegistered") => {
                                                Some(TrayBusEvent::Registered(bus, path))
                                            }
                                            Some("StatusNotifierItemUnregistered") => {
                                                Some(TrayBusEvent::Unregistered(bus))
                                            }
                                            _ => None,
                                        };
                                        if let Some(ev) = ev
                                            && tx_w.send_blocking(ev).is_err()
                                        {
                                            break;
                                        }
                                    }
                                }
                                Some(Err(_)) => continue,
                                None => break,
                            }
                        }
                    });
                }
            }

            // Two blocking signal-reader threads: 0 Hz idle CPU with instant wakeup.
            if let Ok(rule_owner) = MatchRule::builder()
                .msg_type(zbus::message::Type::Signal)
                .interface("org.freedesktop.DBus")
                .member("NameOwnerChanged")
                .build()
                && let Ok(mut s1) =
                    zbus::block_on(MessageStream::for_match_rule(rule_owner, &conn, None))
            {
                let tx_owner = ev_tx.clone();
                let tracked_owner = Arc::clone(&tracked);
                thread::spawn(move || {
                    loop {
                        let next = zbus::block_on(std::future::poll_fn(|cx| {
                            use futures_core::Stream;
                            use std::pin::Pin;
                            Pin::new(&mut s1).poll_next(cx)
                        }));
                        match next {
                            Some(Ok(msg)) => {
                                if let Ok((name, old_owner, new_owner)) =
                                    msg.body().deserialize::<(String, String, String)>()
                                    && !old_owner.is_empty()
                                    && new_owner.is_empty()
                                {
                                    let is_tracked = {
                                        let set =
                                            tracked_owner.lock().unwrap_or_else(|e| e.into_inner());
                                        set.contains(&old_owner)
                                            || (!name.is_empty() && set.contains(&name))
                                    };
                                    if !is_tracked {
                                        continue;
                                    }
                                    let send_old = tx_owner
                                        .send_blocking(TrayBusEvent::Unregistered(
                                            old_owner.clone(),
                                        ))
                                        .is_ok();
                                    let send_name = if name != old_owner && !name.is_empty() {
                                        tx_owner
                                            .send_blocking(TrayBusEvent::Unregistered(name))
                                            .is_ok()
                                    } else {
                                        true
                                    };
                                    if !send_old || !send_name {
                                        break;
                                    }
                                }
                            }
                            Some(Err(_)) => continue,
                            None => break,
                        }
                    }
                });
            }

            if let Ok(rule_sni) = MatchRule::builder()
                .msg_type(zbus::message::Type::Signal)
                .interface(SNI_IFACE)
                .build()
                && let Ok(mut s2) =
                    zbus::block_on(MessageStream::for_match_rule(rule_sni, &conn, None))
            {
                let tx_sni = ev_tx.clone();
                thread::spawn(move || {
                    loop {
                        let next = zbus::block_on(std::future::poll_fn(|cx| {
                            use futures_core::Stream;
                            use std::pin::Pin;
                            Pin::new(&mut s2).poll_next(cx)
                        }));
                        match next {
                            Some(Ok(msg)) => {
                                if let Some(sender) = msg.header().sender()
                                    && tx_sni
                                        .send_blocking(TrayBusEvent::Refresh(sender.to_string()))
                                        .is_err()
                                {
                                    break;
                                }
                            }
                            Some(Err(_)) => continue,
                            None => break,
                        }
                    }
                });
            }

            // Process registration/refresh events.
            while let Ok(ev) = zbus::block_on(ev_rx.recv()) {
                match ev {
                    TrayBusEvent::Registered(bus, path) => {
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
                            emit();
                        }
                    }
                    TrayBusEvent::Unregistered(bus) => {
                        let (removed, stale_names) = {
                            let mut map = items_bg.lock().unwrap_or_else(|e| e.into_inner());
                            let keys: Vec<String> = map
                                .iter()
                                .filter(|(_, it)| matches_bus_name(it, &bus))
                                .map(|(k, _)| k.clone())
                                .collect();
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
                            (keys, dropped_names)
                        };
                        if !removed.is_empty() {
                            if !stale_names.is_empty() {
                                let mut set = tracked.lock().unwrap_or_else(|e| e.into_inner());
                                for n in &stale_names {
                                    set.remove(n);
                                }
                            }
                            let mut st = shared.lock().unwrap_or_else(|e| e.into_inner());
                            for k in &removed {
                                st.items.remove(k);
                                if is_primary_watcher {
                                    let _ = zbus::block_on(conn.emit_signal(
                                        Option::<&str>::None,
                                        WATCHER_PATH,
                                        WATCHER_NAME,
                                        "StatusNotifierItemUnregistered",
                                        &(k.as_str(),),
                                    ));
                                }
                            }
                            drop(st);
                            emit();
                        }
                    }
                    TrayBusEvent::Refresh(bus) => {
                        let targets: Vec<(String, String)> = items_bg
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .values()
                            .filter(|it| matches_bus_name(it, &bus))
                            .map(|it| (it.bus.clone(), it.path.clone()))
                            .collect();
                        let mut changed = false;
                        for (b, p) in targets {
                            if let Some(updated) = query_sni_item(&conn, &b, &p) {
                                let mut map = items_bg.lock().unwrap_or_else(|e| e.into_inner());
                                if map.get(&updated.key) != Some(&updated) {
                                    {
                                        let mut set =
                                            tracked.lock().unwrap_or_else(|e| e.into_inner());
                                        set.insert(updated.bus.clone());
                                        if !updated.unique_owner.is_empty() {
                                            set.insert(updated.unique_owner.clone());
                                        }
                                    }
                                    map.insert(updated.key.clone(), updated);
                                    changed = true;
                                }
                            }
                        }
                        if changed {
                            emit();
                        }
                    }
                }
            }
        });
    }

    TrayHandle { conn: conn_slot }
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

fn variant_pixmap(v: &Variant<'_>) -> Option<RgbaIcon> {
    let arr = match v {
        Variant::Array(a) => a,
        Variant::Variant(inner) => return variant_pixmap(inner),
        _ => return None,
    };
    // Pick the pixmap closest to 22-32 px.
    let mut best: Option<RgbaIcon> = None;
    for elem in arr.iter() {
        let Variant::Structure(st) = elem else {
            continue;
        };
        let fields = st.fields();
        if fields.len() != 3 {
            continue;
        }
        let w = match &fields[0] {
            Variant::I32(n) => *n,
            _ => continue,
        };
        let h = match &fields[1] {
            Variant::I32(n) => *n,
            _ => continue,
        };
        let bytes: Vec<u8> = match &fields[2] {
            Variant::Array(ba) => ba
                .iter()
                .filter_map(|x| match x {
                    Variant::U8(b) => Some(*b),
                    _ => None,
                })
                .collect(),
            _ => continue,
        };
        if let Some(icon) = decode_argb_pixmap(w, h, &bytes) {
            let pick = best
                .as_ref()
                .is_none_or(|cur| (icon.width - 24).abs() < (cur.width - 24).abs());
            if pick {
                best = Some(icon);
            }
        }
    }
    best
}

fn prop_string(
    all: Option<&HashMap<String, OwnedVariant>>,
    conn: &Connection,
    bus: &str,
    path: &str,
    prop: &str,
) -> String {
    if let Some(map) = all {
        return map
            .get(prop)
            .and_then(|v| variant_string(v))
            .unwrap_or_default();
    }
    get_prop(conn, bus, path, prop)
        .and_then(|v| variant_string(&v))
        .unwrap_or_default()
}

fn prop_bool(
    all: Option<&HashMap<String, OwnedVariant>>,
    conn: &Connection,
    bus: &str,
    path: &str,
    prop: &str,
) -> bool {
    if let Some(map) = all {
        return map.get(prop).and_then(|v| variant_bool(v)).unwrap_or(false);
    }
    get_prop(conn, bus, path, prop)
        .and_then(|v| variant_bool(&v))
        .unwrap_or(false)
}

fn prop_pixmap(
    all: Option<&HashMap<String, OwnedVariant>>,
    conn: &Connection,
    bus: &str,
    path: &str,
    prop: &str,
) -> Option<RgbaIcon> {
    if let Some(map) = all {
        return map.get(prop).and_then(|v| variant_pixmap(v));
    }
    get_prop(conn, bus, path, prop).and_then(|v| variant_pixmap(&v))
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

fn query_sni_item(conn: &Connection, bus: &str, path: &str) -> Option<TrayItem> {
    let unique_owner = resolve_unique_owner(conn, bus);
    let all = get_all_props(conn, bus, path).filter(|m| m.contains_key("Id"));
    let all_ref = all.as_ref();
    let id = prop_string(all_ref, conn, bus, path, "Id");
    if id.is_empty() {
        return None;
    }
    let title = prop_string(all_ref, conn, bus, path, "Title");
    let status = prop_string(all_ref, conn, bus, path, "Status");
    let is_attention = status.eq_ignore_ascii_case("NeedsAttention");
    let icon_name = if is_attention {
        let att = prop_string(all_ref, conn, bus, path, "AttentionIconName");
        if att.is_empty() {
            prop_string(all_ref, conn, bus, path, "IconName")
        } else {
            att
        }
    } else {
        prop_string(all_ref, conn, bus, path, "IconName")
    };
    let icon_theme_path = prop_string(all_ref, conn, bus, path, "IconThemePath");
    let icon_pixmap = if is_attention {
        prop_pixmap(all_ref, conn, bus, path, "AttentionIconPixmap")
            .or_else(|| prop_pixmap(all_ref, conn, bus, path, "IconPixmap"))
    } else {
        prop_pixmap(all_ref, conn, bus, path, "IconPixmap")
    };
    let overlay_pixmap = prop_pixmap(all_ref, conn, bus, path, "OverlayIconPixmap");
    let menu_path = prop_string(all_ref, conn, bus, path, "Menu");
    let item_is_menu = prop_bool(all_ref, conn, bus, path, "ItemIsMenu");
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
        overlay_pixmap,
        menu_path,
        item_is_menu,
        tooltip,
    })
}

fn parse_dbusmenu_node(v: &Variant<'_>) -> Option<MenuEntry> {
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
            if let Some(entry) = parse_dbusmenu_node(node) {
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
    std::fs::read_to_string(format!("/proc/{pid}/comm")).is_ok_and(|comm| comm.trim() == "steam")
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

/// Checks `/proc/<pid>/comm == "steam"` directly (zero `pgrep` forks).
#[allow(dead_code)]
pub fn is_steam_running() -> bool {
    find_steam_pid().is_some()
}

/// Toggles Steam's floating Friends List directly via Hyprland IPC (retires `steam-friends.sh`).
pub fn toggle_steam_friends() {
    thread::spawn(|| {
        let clients = bar_anchor::hypr::query("j/clients")
            .ok()
            .and_then(|r| parse_hypr_clients(&r).ok())
            .unwrap_or_default();
        if let Some(friends) = clients.iter().find(|c| {
            c.class == "steam" && (c.title == "Friends List" || c.title.contains("Friends"))
        }) {
            let monitors = bar_anchor::hypr::query("j/monitors")
                .ok()
                .and_then(|r| parse_hypr_monitors(&r).ok())
                .unwrap_or_default();
            let visible = monitors
                .iter()
                .any(|m| m.active_workspace_id == friends.workspace_id);
            if visible {
                let cmd = format!(
                    "dispatch hl.dsp.window.close({{ window = \"address:{}\" }})",
                    friends.address
                );
                let _ = bar_anchor::hypr::query(&cmd);
            } else if let Some(active_ws) = monitors
                .iter()
                .find(|m| m.focused)
                .map(|m| m.active_workspace_id)
            {
                let cmd = format!(
                    "dispatch hl.dsp.window.move({{ window = \"address:{}\", workspace = {active_ws}, follow = true }})",
                    friends.address
                );
                let _ = bar_anchor::hypr::query(&cmd);
            }
            return;
        }
        if let Some(child) = spawn_detached("steam", &["steam://open/friends"]) {
            crate::reap_child(child);
        }
    });
}

fn spawn_detached(bin: &str, args: &[&str]) -> Option<Child> {
    Command::new(bin)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .ok()
}

/// Populates a persistent tray pill container in-place and toggles its visibility.
pub fn populate_tray_pill(
    pill: &gtk::Box,
    snapshot: &TraySnapshot,
    cfg: &TrayConfig,
    handle: &TrayHandle,
    bar_height: i32,
) -> bool {
    while let Some(child) = pill.first_child() {
        pill.remove(&child);
    }

    let visible_items: Vec<&TrayItem> = snapshot
        .items
        .iter()
        .filter(|it| !(cfg.steam_friends && it.id.eq_ignore_ascii_case("steam")))
        .filter(|it| !it.status.eq_ignore_ascii_case("Passive"))
        .collect();

    if visible_items.is_empty() && !(cfg.steam_friends && snapshot.steam_running) {
        pill.set_visible(false);
        return false;
    }

    let icon_px = (bar_height - 16).clamp(18, 22);

    if cfg.steam_friends && snapshot.steam_running {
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
        pill.append(&btn);
    }

    for item in visible_items {
        let btn = gtk::Button::new();
        btn.add_css_class("gantry-mod");
        btn.add_css_class("gantry-tray-btn");
        btn.set_valign(gtk::Align::Center);
        btn.set_tooltip_text(Some(&item.tooltip));
        if let Some(w) = render_tray_icon(item, icon_px) {
            btn.set_child(Some(&w));
        } else {
            let short: String = item.id.chars().take(1).collect();
            btn.set_label(&short);
        }

        // Left-click: send xdg_activation_v1 token, Activate, and apply focus_map fallback.
        {
            let h = handle.clone();
            let it = item.clone();
            let focus_ws = focus_workspace_for_item(&item.id, &cfg.focus_map);
            btn.connect_clicked(move |btn| {
                let token = gdk::Display::default().and_then(|d| {
                    let ctx = d.app_launch_context();
                    ctx.startup_notify_id(None::<&gtk::gio::AppInfo>, &[])
                        .map(|g| g.to_string())
                });
                if it.item_is_menu {
                    open_sni_menu(btn, &h, &it);
                } else {
                    h.activate(&it, 0, 0, token, focus_ws);
                }
            });
        }

        // Right-click: open native themed GTK4 dbusmenu popover.
        {
            let h = handle.clone();
            let it = item.clone();
            let right = gtk::GestureClick::new();
            right.set_button(3);
            right.connect_pressed(move |g, _, _, _| {
                if let Some(w) = g.widget()
                    && let Ok(b) = w.downcast::<gtk::Button>()
                {
                    open_sni_menu(&b, &h, &it);
                }
            });
            btn.add_controller(right);
        }

        pill.append(&btn);
    }

    pill.set_visible(true);
    true
}

fn render_tray_icon(item: &TrayItem, icon_px: i32) -> Option<gtk::Widget> {
    if !item.icon_name.is_empty() {
        if std::path::Path::new(&item.icon_name).exists() {
            let img = gtk::Image::from_file(&item.icon_name);
            img.set_pixel_size(icon_px);
            return Some(img.upcast());
        }
        if let Some(display) = gdk::Display::default() {
            let theme = gtk::IconTheme::for_display(&display);
            if !item.icon_theme_path.is_empty() {
                let already = theme
                    .search_path()
                    .iter()
                    .any(|p| p.as_os_str() == item.icon_theme_path.as_str());
                if !already {
                    theme.add_search_path(&item.icon_theme_path);
                }
            }
            if theme.has_icon(&item.icon_name) {
                let img = gtk::Image::from_icon_name(&item.icon_name);
                img.set_pixel_size(icon_px);
                return Some(img.upcast());
            }
        }
    }
    if let Some(base) = &item.icon_pixmap {
        let final_icon = match &item.overlay_pixmap {
            Some(ov) => composite_overlay(base, ov),
            None => base.clone(),
        };
        let bytes = glib::Bytes::from(&final_icon.data);
        let tex = gdk::MemoryTexture::new(
            final_icon.width,
            final_icon.height,
            gdk::MemoryFormat::R8g8b8a8,
            &bytes,
            (final_icon.width * 4) as usize,
        );
        let img = gtk::Image::from_paintable(Some(&tex));
        img.set_pixel_size(icon_px);
        return Some(img.upcast());
    }
    None
}

fn spawn_and_reap(bin: &str, args: &[&str]) {
    if let Some(child) = spawn_detached(bin, args) {
        crate::reap_child(child);
    }
}

fn show_steam_menu(parent: &gtk::Button) {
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
    pop.connect_closed(|p| p.unparent());
    pop.popup();
}

fn open_sni_menu(parent: &gtk::Button, handle: &TrayHandle, item: &TrayItem) {
    let parent_weak = parent.downgrade();
    let h_fetch = handle.clone();
    let it = item.clone();
    let (tx, rx) = async_channel::bounded::<Vec<MenuEntry>>(1);
    thread::spawn(move || {
        let entries = h_fetch.fetch_menu(&it);
        let _ = tx.send_blocking(entries);
    });
    let h_ui = handle.clone();
    let bus = item.bus.clone();
    let menu_path = item.menu_path.clone();
    glib::spawn_future_local(async move {
        let Ok(entries) = rx.recv().await else {
            return;
        };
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
        populate_menu_box(&box_, &entries, &pop, &h_ui, &bus, &menu_path);
        pop.set_child(Some(&box_));
        pop.connect_closed(|p| p.unparent());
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

/// Keeps helper alive for non-tray builds / tests.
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
        // 1x1 blue base pixel (A=255, R=0, G=0, B=255)
        let base = decode_argb_pixmap(1, 1, &[255, 0, 0, 255]).unwrap();
        assert_eq!(base.data, vec![0, 0, 255, 255]);
        // 1x1 red semi-transparent overlay (A=255, R=255, G=0, B=0)
        let ov = decode_argb_pixmap(1, 1, &[255, 255, 0, 0]).unwrap();
        let merged = composite_overlay(&base, &ov);
        assert_eq!(merged.data, vec![255, 0, 0, 255]);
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
            overlay_pixmap: None,
            menu_path: String::new(),
            item_is_menu: false,
            tooltip: "Example".into(),
        };
        assert!(matches_bus_name(&item, "org.example.App"));
        assert!(matches_bus_name(&item, ":1.77"));
        assert!(!matches_bus_name(&item, ":1.88"));
    }
}
