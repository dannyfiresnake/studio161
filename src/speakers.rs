//! Dutch & Dutch speaker control: power (sleep/wake) for rooms linked to
//! Wing outputs, forcing the XLR/AES input on wake.
//!
//! Protocol and discovery follow ../DutchDutchBar-MacOS (docs/PROTOCOL.md and
//! docs/DISCOVERY.md); the parts that matter here:
//!
//! - JSON over WebSocket on port 8768. 8Cs advertise `_x-clerk._tcp` on 8765
//!   (an older protocol), so the advertised port is ignored.
//! - 8C (v2) and 6C (v3) form separate networks. Any speaker's `read network`
//!   returns every room on its network, so we ask each discovered speaker for
//!   its `master` and keep one connection per master.
//! - A 6C reports a "ghost" duplicate room with no `documentId`; skip it.
//! - v2 and v3 differ in sleep and input payloads; see `power_commands`.

use futures_util::{SinkExt, StreamExt};
use serde::Serialize;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::net::Ipv4Addr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{broadcast, mpsc};
use tokio_tungstenite::tungstenite::Message;

const CONTROL_PORT: u16 = 8768;
const SERVICE_TYPES: [&str; 2] = ["_x-clerk._tcp.local.", "_x-clerk2._tcp.local."];

#[derive(Clone, Copy, PartialEq, Debug)]
enum Proto {
    V2, // 8C
    V3, // 6C
}

#[derive(Clone, Debug)]
struct Room {
    id: String,
    name: String,
    proto: Proto,
    sleep: bool,
    /// Master id of the connection that reports this room.
    network: String,
    // v2 input state
    selected_input: Option<String>,
    input_mode: Option<String>,
    // v3 input state
    selected_source: Option<String>,
    /// The source to select on wake: the one wired to a digital (AES) XLR.
    aes_source: Option<String>,
    streamer: Option<String>,
}

/// What the UI sees.
#[derive(Serialize, Clone)]
pub struct RoomView {
    pub id: String,
    pub name: String,
    pub model: &'static str,
    pub on: bool,
}

#[derive(Default)]
struct Inner {
    rooms: HashMap<String, Room>,
    /// master id → outgoing message channel
    networks: HashMap<String, mpsc::UnboundedSender<String>>,
    /// discovered speaker IPs
    speakers: HashSet<Ipv4Addr>,
    /// speaker IP → master id, for speakers already covered by a connection
    covered: HashMap<Ipv4Addr, String>,
}

pub struct Hub {
    inner: Mutex<Inner>,
    changed: broadcast::Sender<()>,
}

static MSG_ID: AtomicU64 = AtomicU64::new(1);

fn msg_id() -> String {
    format!("studio161-{}", MSG_ID.fetch_add(1, Ordering::Relaxed))
}

fn request(method: &str, endpoint: &str, room: Option<&str>, data: Value) -> String {
    let mut meta = json!({ "id": msg_id(), "method": method, "endpoint": endpoint });
    if let Some(r) = room {
        meta["targetType"] = json!("room");
        meta["target"] = json!(r);
    }
    json!({ "meta": meta, "data": data }).to_string()
}

impl Hub {
    pub fn start() -> Arc<Hub> {
        let (changed, _) = broadcast::channel(16);
        let hub = Arc::new(Hub { inner: Mutex::new(Inner::default()), changed });
        start_discovery(hub.clone());
        tauri::async_runtime::spawn(manage_networks(hub.clone()));
        hub
    }

    pub fn subscribe(&self) -> broadcast::Receiver<()> {
        self.changed.subscribe()
    }

    fn notify(&self) {
        let _ = self.changed.send(());
    }

    pub fn rooms(&self) -> Vec<RoomView> {
        let inner = self.inner.lock().unwrap();
        let mut rooms: Vec<RoomView> = inner
            .rooms
            .values()
            .map(|r| RoomView {
                id: r.id.clone(),
                name: r.name.clone(),
                model: match r.proto {
                    Proto::V2 => "8C",
                    Proto::V3 => "6C",
                },
                on: !r.sleep,
            })
            .collect();
        rooms.sort_by(|a, b| a.name.cmp(&b.name));
        rooms
    }

    /// Wake (forcing the XLR/AES input) or sleep a room. Returns false if the
    /// room is unknown or its network is not connected.
    pub fn set_power(&self, room_id: &str, on: bool) -> bool {
        let mut inner = self.inner.lock().unwrap();
        let Some(room) = inner.rooms.get(room_id).cloned() else { return false };
        let Some(tx) = inner.networks.get(&room.network).cloned() else { return false };
        for msg in power_commands(&room, on) {
            let _ = tx.send(msg);
        }
        // Optimistic: the speaker's notify confirms (or corrects) it shortly.
        if let Some(r) = inner.rooms.get_mut(room_id) {
            r.sleep = !on;
        }
        drop(inner);
        self.notify();
        true
    }
}

fn power_commands(room: &Room, on: bool) -> Vec<String> {
    let id = Some(room.id.as_str());
    let mut out = Vec::new();
    match room.proto {
        Proto::V2 => {
            out.push(request("update", "sleep", id, json!({ "enable": !on })));
            if on {
                if room.selected_input.as_deref() != Some("XLR") {
                    out.push(request("update", "selectedInput", id, json!({ "input": "XLR" })));
                }
                if room.input_mode.as_deref() != Some("aes") {
                    out.push(request("update", "selectedXLR", id, json!({ "xlr": "aes" })));
                }
            }
        }
        Proto::V3 => {
            out.push(request("update", "sleep", id, json!(!on)));
            if on {
                if room.streamer.is_some() {
                    // An empty selection makes streaming stand down.
                    out.push(request("select", "streaming-selection", id, json!({})));
                }
                if let Some(src) = &room.aes_source {
                    if room.selected_source.as_deref() != Some(src.as_str()) {
                        out.push(request("select", "source", id, json!(src)));
                    }
                }
            }
        }
    }
    out
}

// ── Parsing ──

fn str_field(v: &Value) -> Option<String> {
    v.as_str().map(str::to_owned)
}

/// The v3 source wired to a digital XLR (AES), else the first source.
fn find_aes_source(sources: &Value) -> Option<String> {
    let map = sources.as_object()?;
    let is_digital = |s: &Value| {
        s["hw"].as_object().is_some_and(|hw| {
            hw.values().any(|dev| {
                dev.as_object()
                    .is_some_and(|ports| ports.values().any(|p| p["mode"] == "digital"))
            })
        })
    };
    map.iter()
        .find(|(_, s)| is_digital(s))
        .or_else(|| map.iter().next())
        .map(|(id, _)| id.clone())
}

/// Fold a `data.state` map (from a read or a notify) into the room table.
/// Returns whether anything visible changed.
fn apply_state(inner: &mut Inner, network: &str, state: &Value, full: bool) -> bool {
    let Some(entities) = state.as_object() else { return false };
    let mut changed = false;
    for entity in entities.values() {
        let d = &entity["data"];
        if d["type"] != "room" {
            continue;
        }
        let Some(id) = d["id"].as_str() else { continue };
        let known = inner.rooms.contains_key(id);
        // Ghost rooms (6C) have no documentId; only real rooms get created.
        if !known && entity.get("documentId").is_none() {
            continue;
        }
        let proto = if d["sleep"].is_boolean() {
            Proto::V2
        } else if d["sleep"].is_object() {
            Proto::V3
        } else if let Some(r) = inner.rooms.get(id) {
            r.proto
        } else {
            continue; // can't classify a new room without its sleep field
        };
        let room = inner.rooms.entry(id.to_owned()).or_insert_with(|| {
            changed = true;
            Room {
                id: id.to_owned(),
                name: String::new(),
                proto,
                sleep: false,
                network: network.to_owned(),
                selected_input: None,
                input_mode: None,
                selected_source: None,
                aes_source: None,
                streamer: None,
            }
        });
        room.network = network.to_owned();

        // v2 notifies are trusted only for the field they name (the
        // DutchDutchBar app found other fields unreliable there); v3 notifies
        // carry the whole room document, so take whatever is present.
        let path = entity["lastChange"]["request"]["path"].as_str().unwrap_or("");
        let take = |field: &str| full || proto == Proto::V3 || path == field;

        if take("name") {
            if let Some(n) = str_field(&d["name"]) {
                changed |= room.name != n;
                room.name = n;
            }
        }
        if take("sleep") {
            let sleep = match proto {
                Proto::V2 => d["sleep"].as_bool(),
                Proto::V3 => d["sleep"]["enabled"].as_bool(),
            };
            if let Some(s) = sleep {
                changed |= room.sleep != s;
                room.sleep = s;
            }
        }
        match proto {
            Proto::V2 => {
                if take("selectedInput") && d.get("selectedInput").is_some() {
                    room.selected_input = str_field(&d["selectedInput"]);
                }
                if take("inputMode") && d.get("inputMode").is_some() {
                    room.input_mode = str_field(&d["inputMode"]);
                }
            }
            Proto::V3 => {
                if d.get("selectedSource").is_some() {
                    room.selected_source = str_field(&d["selectedSource"]);
                }
                if d.get("sources").is_some() {
                    if let Some(src) = find_aes_source(&d["sources"]) {
                        room.aes_source = Some(src);
                    }
                }
                if d.get("streaming").is_some() {
                    room.streamer = str_field(&d["streaming"]["selectedStreamer"]);
                }
            }
        }
    }
    changed
}

// ── Discovery ──

/// Browse Bonjour on a plain thread (mdns-sd hands out blocking receivers).
fn start_discovery(hub: Arc<Hub>) {
    std::thread::spawn(move || {
        let daemon = match mdns_sd::ServiceDaemon::new() {
            Ok(d) => d,
            Err(e) => {
                eprintln!("Speakers: mDNS unavailable: {}", e);
                return;
            }
        };
        let _ = daemon.disable_interface(mdns_sd::IfKind::IPv6);
        for ty in SERVICE_TYPES {
            let rx = match daemon.browse(ty) {
                Ok(rx) => rx,
                Err(e) => {
                    eprintln!("Speakers: cannot browse {}: {}", ty, e);
                    continue;
                }
            };
            let hub = hub.clone();
            std::thread::spawn(move || {
                while let Ok(event) = rx.recv() {
                    if let mdns_sd::ServiceEvent::ServiceResolved(info) = event {
                        let mut inner = hub.inner.lock().unwrap();
                        for addr in &info.addresses {
                            if let std::net::IpAddr::V4(v4) = addr.to_ip_addr() {
                                if inner.speakers.insert(v4) {
                                    println!("Speakers: found {} at {}", info.fullname, v4);
                                }
                            }
                        }
                    }
                }
            });
        }
        // Keep the daemon alive for the life of the app.
        loop {
            std::thread::park();
        }
    });
}

/// Ask one speaker for its network's master: (master id, master IPv4).
async fn read_master(ip: Ipv4Addr) -> Option<(String, Ipv4Addr)> {
    let url = format!("ws://{}:{}", ip, CONTROL_PORT);
    let fut = async {
        let (mut ws, _) = tokio_tungstenite::connect_async(&url).await.ok()?;
        let req = request("read", "master", None, json!({}));
        let id = serde_json::from_str::<Value>(&req).ok()?["meta"]["id"].clone();
        ws.send(Message::Text(req.into())).await.ok()?;
        while let Some(Ok(msg)) = ws.next().await {
            let Message::Text(text) = msg else { continue };
            let Ok(v) = serde_json::from_str::<Value>(&text) else { continue };
            if v["meta"]["id"] != id {
                continue;
            }
            let _ = ws.close(None).await;
            let master = v["data"]["target"].as_str()?.to_owned();
            // `address.ipv4` mixes IPv4, link-local IPv6 and hostnames.
            let master_ip = v["data"]["address"]["ipv4"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|a| a.as_str()?.parse::<Ipv4Addr>().ok())
                .find(|a| !a.is_link_local())
                .unwrap_or(ip);
            return Some((master, master_ip));
        }
        None
    };
    tokio::time::timeout(Duration::from_secs(5), fut).await.ok().flatten()
}

/// Every few seconds, make sure each discovered speaker's network has a
/// connection to its master.
async fn manage_networks(hub: Arc<Hub>) {
    loop {
        let uncovered: Vec<Ipv4Addr> = {
            let inner = hub.inner.lock().unwrap();
            inner.speakers.iter().filter(|ip| !inner.covered.contains_key(ip)).copied().collect()
        };
        for ip in uncovered {
            let Some((master, master_ip)) = read_master(ip).await else { continue };
            let new_network = {
                let mut inner = hub.inner.lock().unwrap();
                inner.covered.insert(ip, master.clone());
                if inner.networks.contains_key(&master) {
                    None
                } else {
                    let (tx, rx) = mpsc::unbounded_channel();
                    inner.networks.insert(master.clone(), tx);
                    Some(rx)
                }
            };
            if let Some(rx) = new_network {
                println!("Speakers: connecting to network master {} at {}", master, master_ip);
                tauri::async_runtime::spawn(run_network(hub.clone(), master, master_ip, rx));
            }
        }
        tokio::time::sleep(Duration::from_secs(5)).await;
    }
}

async fn run_network(
    hub: Arc<Hub>,
    master: String,
    ip: Ipv4Addr,
    mut rx: mpsc::UnboundedReceiver<String>,
) {
    if let Err(e) = network_session(&hub, &master, ip, &mut rx).await {
        eprintln!("Speakers: network {} ({}) dropped: {}", master, ip, e);
    }
    // Forget the network so the manager re-probes (the master may change).
    let mut inner = hub.inner.lock().unwrap();
    inner.networks.remove(&master);
    inner.covered.retain(|_, m| m != &master);
    inner.rooms.retain(|_, r| r.network != master);
    drop(inner);
    hub.notify();
}

async fn network_session(
    hub: &Hub,
    master: &str,
    ip: Ipv4Addr,
    rx: &mut mpsc::UnboundedReceiver<String>,
) -> Result<(), String> {
    let url = format!("ws://{}:{}", ip, CONTROL_PORT);
    let (ws, _) = tokio::time::timeout(Duration::from_secs(5), tokio_tungstenite::connect_async(&url))
        .await
        .map_err(|_| "connect timeout".to_string())?
        .map_err(|e| e.to_string())?;
    let (mut sink, mut stream) = ws.split();

    let read_req = || request("read", "network", None, json!({}));
    sink.send(Message::Text(read_req().into())).await.map_err(|e| e.to_string())?;
    sink.send(Message::Text(request("subscribe", "network", None, json!({})).into()))
        .await
        .map_err(|e| e.to_string())?;

    // A periodic full read heals anything a missed notify left stale, and
    // doubles as a liveness check.
    let mut resync = tokio::time::interval(Duration::from_secs(30));
    resync.tick().await;
    let mut last_rx = tokio::time::Instant::now();

    loop {
        tokio::select! {
            out = rx.recv() => {
                let Some(out) = out else { return Ok(()) };
                sink.send(Message::Text(out.into())).await.map_err(|e| e.to_string())?;
            }
            _ = resync.tick() => {
                if last_rx.elapsed() > Duration::from_secs(90) {
                    return Err("no traffic for 90s".into());
                }
                sink.send(Message::Text(read_req().into())).await.map_err(|e| e.to_string())?;
            }
            msg = stream.next() => {
                let msg = match msg {
                    Some(Ok(m)) => m,
                    Some(Err(e)) => return Err(e.to_string()),
                    None => return Err("closed".into()),
                };
                last_rx = tokio::time::Instant::now();
                let Message::Text(text) = msg else { continue };
                let Ok(v) = serde_json::from_str::<Value>(&text) else { continue };
                if let Some(errs) = v.get("errors") {
                    eprintln!("Speakers: {} rejected {}: {}", master, v["meta"]["endpoint"], errs);
                    continue;
                }
                let state = &v["data"]["state"];
                if state.is_null() {
                    continue; // acks, the v3 "ready" greeting, etc.
                }
                let full = v["meta"]["method"] != "notify";
                let changed = {
                    let mut inner = hub.inner.lock().unwrap();
                    apply_state(&mut inner, master, state, full)
                };
                if changed {
                    hub.notify();
                }
            }
        }
    }
}
