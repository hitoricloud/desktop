//! Servers (from the subscription), apps (running processes and ones with rules), and the rule types.
//! Entries are interned for the life of the process, so views can keep `&'static` references to them.
use std::collections::{HashMap, HashSet};
use std::sync::{LazyLock, Mutex, RwLock};
use std::time::Instant;

use crate::theme::{AMBER, CYAN, EMERALD, INDIGO, RED, SKY, VIOLET};

/// Leak a string once and hand out the same reference afterwards.
pub fn intern(s: &str) -> &'static str {
    static ALL: LazyLock<Mutex<HashSet<&'static str>>> = LazyLock::new(Default::default);
    let mut all = ALL.lock().unwrap();
    if let Some(found) = all.get(s) {
        return found;
    }
    let leaked: &'static str = Box::leak(s.to_owned().into_boxed_str());
    all.insert(leaked);
    leaked
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash)]
pub enum Protocol {
    Tls,
    Grpc,
    Hy2,
    /// VLESS over TLS inside a Minecraft Java login (the `hmc` finalmask).
    Hmc,
}

impl Protocol {
    pub const ALL: [Protocol; 4] = [Protocol::Tls, Protocol::Grpc, Protocol::Hy2, Protocol::Hmc];
    pub fn label(self) -> &'static str {
        match self {
            Protocol::Tls => "TLS",
            Protocol::Grpc => "gRPC",
            Protocol::Hy2 => "Hysteria2",
            Protocol::Hmc => "HMC",
        }
    }
}

#[derive(Clone)]
pub struct Server {
    pub id: &'static str,
    pub country: &'static str,
    pub code: &'static str,
    /// Exit city once seen through the tunnel, else the subscription's name for the node ("Server #2").
    pub city: &'static str,
    /// Exit address once seen through the tunnel.
    pub ip: &'static str,
    pub lat: f64,
    pub lon: f64,
    /// Core outbound per transport, as the subscription published it.
    pub variants: Vec<(Protocol, serde_json::Value)>,
    /// Backend node name of this exit (Hitori backend), "" when unknown.
    pub node: &'static str,
    /// What the backend's nodes measured to this exit; ranks the first hops tried for automatic cascades.
    pub entries: Vec<Entry>,
}

/// Dial `address:port` with `sni` to reach the exit through cascade entry `node`; the app only uses what `node`
/// measured to the exit.
#[derive(Clone, Debug, PartialEq)]
pub struct Entry {
    /// `None`: an inbound the app does not connect to (XHTTP); only its measurement counts.
    pub protocol: Option<Protocol>,
    pub node: &'static str,
    pub address: String,
    pub port: u16,
    pub sni: String,
    /// The exit's address (`host:port`) the config dials directly: what the entry node measures.
    pub target: String,
    /// What the entry node measured to the exit: `Some(Some(ms))`, `Some(None)` when it could not reach it, `None`
    /// when not measured.
    pub rtt: Option<Option<u32>>,
}

impl Server {
    /// The chosen transport, else the first one this node offers in TLS, gRPC, Hysteria2 order.
    pub fn variant(&self, want: Protocol) -> Option<(Protocol, &serde_json::Value)> {
        let pick = |p: Protocol| self.variants.iter().find(|(q, _)| *q == p).map(|(q, v)| (*q, v));
        pick(want).or_else(|| Protocol::ALL.iter().find_map(|p| pick(*p)))
    }

    /// `EE-4821`: the country and a number no other server in the list has.
    pub fn tag(&self) -> String {
        let n = NUMBERS.read().unwrap().get(self.id).copied().unwrap_or_else(|| (fnv(self.id) % 10_000) as u16);
        format!("{}-{n:04}", self.code)
    }

    /// Whether the subscription published this transport for this server.
    pub fn has(&self, p: Protocol) -> bool {
        self.variants.iter().any(|(q, _)| *q == p)
    }

    /// The transport this server carries another hop over (client-side cascade): the chosen one when it runs over
    /// TCP, else TLS, gRPC, HMC. Hysteria2 cannot carry a hop, but an exit behind a hop may use it (UDP inside the
    /// tunnel).
    pub fn hop(&self, want: Protocol) -> Option<(Protocol, &serde_json::Value)> {
        let pick = |p: Protocol| self.variants.iter().find(|(q, _)| *q == p && p != Protocol::Hy2).map(|(q, v)| (*q, v));
        pick(want).or_else(|| [Protocol::Tls, Protocol::Grpc, Protocol::Hmc].into_iter().find_map(pick))
    }

    /// Whether it can be the first hop of a cascade.
    pub fn carries(&self, p: Protocol) -> bool {
        self.hop(p).is_some()
    }

    /// What `via`'s node measured to this exit's inbound for transport `p` (any inbound when it measured none for
    /// `p`): the fastest, `Some(None)` when none answered, `None` when it reported nothing.
    pub fn reach(&self, via: &Server, p: Protocol) -> Option<Option<u32>> {
        if via.node.is_empty() {
            return None;
        }
        let live = LIVE_PEERS.read().unwrap();
        let rtt = |e: &Entry| match live.as_ref() {
            Some(peers) => peers.get(e.node).and_then(|t| t.get(&e.target)).copied(),
            None => e.rtt,
        };
        let measured = |only: bool| -> Vec<Option<u32>> { self.entries.iter().filter(|e| e.node == via.node && (!only || e.protocol == Some(p))).filter_map(rtt).collect() };
        let got = Some(measured(true)).filter(|g| !g.is_empty()).unwrap_or_else(|| measured(false));
        got.iter().flatten().min().map(|ms| Some(*ms)).or_else(|| (!got.is_empty()).then_some(None))
    }

}

/// Stand-in while there are no servers, in the current language.
fn none() -> &'static Server {
    static ALL: Mutex<Vec<&'static Server>> = Mutex::new(Vec::new());
    let (country, city) = (t!("data.none.country"), t!("data.none.city"));
    let mut all = ALL.lock().unwrap();
    if let Some(s) = all.iter().find(|s| s.country == country && s.city == city) {
        return s;
    }
    let s: &'static Server = Box::leak(Box::new(Server { id: "none", country, code: "", city, ip: "", lat: 52., lon: 30., variants: vec![], node: "", entries: vec![] }));
    all.push(s);
    s
}
static SERVERS: RwLock<Vec<&'static Server>> = RwLock::new(Vec::new());
static NUMBERS: LazyLock<RwLock<HashMap<&'static str, u16>>> = LazyLock::new(Default::default);
/// Last latency test result per server; `None` when it timed out.
static PINGS: LazyLock<RwLock<HashMap<&'static str, Option<u32>>>> = LazyLock::new(Default::default);
/// Whether the transport itself answered in the last test of a server, not only another one it offers.
static DIRECT: LazyLock<RwLock<HashMap<(&'static str, Protocol), bool>>> = LazyLock::new(Default::default);
/// Measured round trips through a first hop: (entry, exit) → ms, `None` when nothing answered.
static ROUTES: LazyLock<RwLock<HashMap<(&'static str, &'static str), Option<u32>>>> = LazyLock::new(Default::default);
/// Exits the chosen transport does not reach directly → the first hop whose measured route was fastest.
static CASCADES: LazyLock<RwLock<HashMap<&'static str, Cascade>>> = LazyLock::new(Default::default);
/// The first hop chosen by hand; latencies are the ones through it.
static ENTRY: RwLock<Option<&'static str>> = RwLock::new(None);

/// Node name → exit `host:port` → what the node measured (`None`: could not reach it).
pub type Peers = HashMap<String, HashMap<String, Option<u32>>>;
/// The latest measurements from the live socket; they replace the subscription's once they arrive.
static LIVE_PEERS: RwLock<Option<Peers>> = RwLock::new(None);

/// Newer measurements of the nodes than the subscription's; `None` goes back to the subscription's. Whether they
/// changed.
pub fn set_peers(peers: Option<Peers>) -> bool {
    let mut live = LIVE_PEERS.write().unwrap();
    if *live == peers {
        return false;
    }
    *live = peers;
    true
}

/// A server the chosen transport does not reach directly, the first hop the app goes through to it, and that route's
/// measured round trip.
#[derive(Clone, Copy)]
pub struct Cascade {
    pub via: &'static Server,
    /// `None` only for a pinned cascade whose route was not measured.
    pub ms: Option<u32>,
}

pub fn servers() -> Vec<&'static Server> {
    SERVERS.read().unwrap().clone()
}

/// Exactly this server, no stand-in.
pub fn find(id: &str) -> Option<&'static Server> {
    SERVERS.read().unwrap().iter().find(|s| s.id == id).copied()
}

/// Whether `entry` can be the first hop to `exit`: the app chains the exit's tunnel inside the entry's.
pub fn can_enter(entry: &str, exit: &str, p: Protocol) -> bool {
    match (find(entry), find(exit)) {
        (Some(e), Some(x)) => e.id != x.id && e.carries(p) && x.variant(p).is_some(),
        _ => false,
    }
}

/// Every server that can be the first hop to `exit` over `p`.
pub fn first_hops(exit: &str, p: Protocol) -> Vec<&'static Server> {
    servers().into_iter().filter(|e| can_enter(e.id, exit, p)).collect()
}

/// Keep `id` going through `via` (the running tunnel does), whatever the latest plan prefers.
pub fn pin_cascade(id: &'static str, via: &'static Server) {
    let mut cascades = CASCADES.write().unwrap();
    if cascades.get(id).is_some_and(|c| c.via.id == via.id) {
        return;
    }
    cascades.insert(id, Cascade { via, ms: route(via.id, id) });
}

/// How the app reaches `id` when the chosen transport does not reach it directly.
pub fn cascade(id: &str) -> Option<Cascade> {
    CASCADES.read().unwrap().get(id).copied()
}

/// Every planned cascade: exit → the server it goes through.
pub fn cascades() -> HashMap<&'static str, &'static Server> {
    CASCADES.read().unwrap().iter().map(|(id, c)| (*id, c.via)).collect()
}

/// Record whether `p` itself answered for a server (not only another of its transports).
pub fn set_direct(results: impl IntoIterator<Item = (&'static str, Protocol, bool)>) {
    DIRECT.write().unwrap().extend(results.into_iter().map(|(id, p, ok)| ((id, p), ok)));
}

/// Record measured routes: (entry, exit) → ms, `None` when nothing answered.
pub fn set_routes(results: impl IntoIterator<Item = ((&'static str, &'static str), Option<u32>)>) {
    ROUTES.write().unwrap().extend(results);
}

/// The route `entry` → `exit`: measured ms, `None` when it did not answer or was not measured (`route_measured`).
pub fn route(entry: &'static str, exit: &'static str) -> Option<u32> {
    ROUTES.read().unwrap().get(&(entry, exit)).copied().flatten()
}

pub fn route_measured(entry: &'static str, exit: &'static str) -> bool {
    ROUTES.read().unwrap().contains_key(&(entry, exit))
}

/// Measurements that depend on the transport: after it changes they are stale.
pub fn clear_routes() {
    ROUTES.write().unwrap().clear();
    CASCADES.write().unwrap().clear();
}

/// The first hop chosen by hand (`None`: straight to the exit or through its automatic cascade).
pub fn set_entry(entry: Option<&'static str>) {
    *ENTRY.write().unwrap() = entry;
}

/// It was measured directly and `p` does not get there: nothing answered, or only another of its transports did.
pub fn needs_cascade(x: &Server, p: Protocol) -> bool {
    let direct_failed = x.has(p) && DIRECT.read().unwrap().get(&(x.id, p)) == Some(&false);
    match PINGS.read().unwrap().get(x.id) {
        Some(None) => true,
        Some(Some(_)) => direct_failed,
        None => false,
    }
}

/// First hops worth measuring for an exit `p` does not reach: servers that answered directly and can carry a hop, the
/// ones the backend's nodes measured as close to the exit first, then by their own latency.
pub fn cascade_candidates(x: &'static Server, p: Protocol, limit: usize) -> Vec<&'static Server> {
    let Some((q, _)) = x.variant(p) else { return vec![] };
    let mut list: Vec<_> = servers().into_iter().filter(|e| e.id != x.id && ping(e.id).is_some() && e.carries(p) && !needs_cascade(e, p)).collect();
    list.sort_by_key(|e| (x.reach(e, q).flatten().unwrap_or(u32::MAX), ping(e.id)));
    list.truncate(limit);
    list
}

/// Every exit `p` does not reach directly goes through the first hop whose measured route was fastest. `auto` off (a
/// first hop chosen by hand) plans nothing.
pub fn plan_cascades(p: Protocol, auto: bool) {
    let all = servers();
    let mut out = HashMap::new();
    if auto {
        let routes = ROUTES.read().unwrap();
        for x in all.iter().filter(|x| needs_cascade(x, p)) {
            let best = all.iter().filter(|e| e.id != x.id).filter_map(|e| routes.get(&(e.id, x.id)).copied().flatten().map(|ms| Cascade { via: e, ms: Some(ms) })).min_by_key(|c| c.ms);
            if let Some(c) = best {
                out.insert(x.id, c);
            }
        }
    }
    *CASCADES.write().unwrap() = out;
}

/// Transports at least one server publishes, in menu order.
pub fn protocols() -> Vec<Protocol> {
    let all = servers();
    Protocol::ALL.into_iter().filter(|p| all.iter().any(|s| s.has(*p))).collect()
}

/// Replace the server list; whether any server or its outbounds changed.
pub fn set_servers(list: Vec<Server>) -> bool {
    let same = {
        let old = SERVERS.read().unwrap();
        old.len() == list.len() && old.iter().zip(&list).all(|(a, b)| a.id == b.id && a.variants == b.variants)
    };
    *NUMBERS.write().unwrap() = numbers(&list.iter().map(|s| s.id).collect::<Vec<_>>());
    *SERVERS.write().unwrap() = list.into_iter().map(|s| &*Box::leak(Box::new(s))).collect();
    // Routes go through outbounds that may have changed; they are measured again.
    if !same {
        clear_routes();
    }
    !same
}

/// FNV-1a: the same on every run and Rust version, unlike the std hasher.
fn fnv(s: &str) -> u32 {
    s.bytes().fold(0x811c_9dc5, |h, b| (h ^ b as u32).wrapping_mul(0x0100_0193))
}

/// Server numbers from their subscription ids, so they stay put between launches; a clash takes the next free number.
fn numbers(ids: &[&'static str]) -> HashMap<&'static str, u16> {
    let mut sorted = ids.to_vec();
    sorted.sort_unstable();
    let mut taken = HashSet::new();
    sorted
        .into_iter()
        .map(|id| {
            let mut n = (fnv(id) % 10_000) as u16;
            while !taken.insert(n) {
                n = (n + 1) % 10_000;
            }
            (id, n)
        })
        .collect()
}

pub fn server(id: &str) -> &'static Server {
    let all = SERVERS.read().unwrap();
    all.iter().find(|s| s.id == id).copied().or_else(|| all.first().copied()).unwrap_or_else(none)
}

pub fn has_server(id: &str) -> bool {
    SERVERS.read().unwrap().iter().any(|s| s.id == id)
}

/// Replace one server's exit details after seeing them through the tunnel.
pub fn learn_exit(id: &str, ip: &str, city: Option<&str>, lat: f64, lon: f64) {
    let mut all = SERVERS.write().unwrap();
    if let Some(slot) = all.iter_mut().find(|s| s.id == id) {
        let s = *slot;
        let city = city.map(intern).unwrap_or(s.city);
        if s.ip == ip && s.city == city && s.lat == lat && s.lon == lon {
            return;
        }
        *slot = Box::leak(Box::new(Server { ip: intern(ip), city, lat, lon, variants: s.variants.clone(), entries: s.entries.clone(), ..*s }));
    }
}

/// Country names in the current language, after it changes.
pub fn relabel() {
    let mut all = SERVERS.write().unwrap();
    for slot in all.iter_mut() {
        let s = *slot;
        if let Some((country, ..)) = country(s.code)
            && country != s.country
        {
            *slot = Box::leak(Box::new(Server { country, variants: s.variants.clone(), entries: s.entries.clone(), ..*s }));
        }
    }
}

/// Measured straight to the server, no first hop, if it answered.
pub fn ping(id: &str) -> Option<u32> {
    PINGS.read().unwrap().get(id).copied().flatten()
}

static LOADS: LazyLock<RwLock<HashMap<&'static str, u8>>> = LazyLock::new(Default::default);

/// How busy the server is, 0–100 %, when the provider reports it.
pub fn load(id: &str) -> Option<u8> {
    LOADS.read().unwrap().get(id).copied()
}

pub fn set_loads(loads: impl IntoIterator<Item = (&'static str, u8)>) {
    LOADS.write().unwrap().extend(loads.into_iter().map(|(id, l)| (id, l.min(100))));
}

/// The first hop chosen by hand, unless it is `id` itself.
fn entry_for(id: &str) -> Option<&'static str> {
    ENTRY.read().unwrap().filter(|e| *e != id)
}

/// The route to `id` was measured and did not answer: through the chosen first hop, else directly with no cascade
/// to take its place.
pub fn timed_out(id: &'static str) -> bool {
    match entry_for(id) {
        Some(e) => route_measured(e, id) && route(e, id).is_none(),
        None => PINGS.read().unwrap().get(id).is_some_and(Option::is_none) && cascade(id).is_none(),
    }
}

/// The round trip a connection to `id` would have now: through the chosen first hop, else directly or through its
/// automatic cascade.
pub fn latency(id: &'static str) -> Option<u32> {
    match (entry_for(id), cascade(id)) {
        (Some(e), _) => route(e, id),
        (None, Some(c)) => c.ms,
        (None, None) => ping(id),
    }
}

/// Order for picking a server: reached directly, then through a cascade, then not measured, then timed out.
fn rank(id: &'static str) -> (u8, u32) {
    match latency(id) {
        Some(ms) if cascade(id).is_some() && entry_for(id).is_none() => (1, ms),
        Some(ms) => (0, ms),
        None if timed_out(id) => (3, 0),
        None => (2, 0),
    }
}

pub fn set_pings(pings: impl IntoIterator<Item = (&'static str, Option<u32>)>) {
    PINGS.write().unwrap().extend(pings);
}

/// Fastest first (directly or through a cascade), then timeouts, then servers never measured; otherwise in
/// subscription order.
pub fn by_latency(list: &mut [&'static Server]) {
    list.sort_by_key(|s| match latency(s.id) {
        Some(ms) => (0, ms),
        None if timed_out(s.id) => (1, 0),
        None => (2, 0),
    });
}

/// Lowest measured latency, reached directly before through a cascade; the first server until something is
/// measured.
pub fn fastest() -> &'static Server {
    let all = servers();
    all.iter().map(|s| (rank(s.id), *s)).filter(|((tier, _), _)| *tier < 2).min_by_key(|(r, _)| *r).map(|(_, s)| s).or_else(|| all.first().copied()).unwrap_or_else(none)
}

/// A country's best server: lowest measured latency (direct before cascades), then lowest load among the ones that
/// did not time out.
pub fn best_in(code: &str) -> &'static str {
    let all: Vec<_> = servers().into_iter().filter(|s| s.code == code).collect();
    let loads = LOADS.read().unwrap();
    all.iter()
        .min_by_key(|s| {
            let (tier, ms) = rank(s.id);
            (tier, ms, if tier == 3 { 0 } else { loads.get(s.id).copied().unwrap_or(100) })
        })
        .map_or("none", |s| s.id)
}

/// Name and capital of the countries nodes are likely to be in, for the list and the map before an exit is seen.
pub fn country(code: &str) -> Option<(&'static str, f64, f64)> {
    Some(match code {
        "AE" => (t!("data.country.ae"), 24.45, 54.38),
        "AM" => (t!("data.country.am"), 40.18, 44.51),
        "AT" => (t!("data.country.at"), 48.21, 16.37),
        "AU" => (t!("data.country.au"), -33.87, 151.21),
        "BE" => (t!("data.country.be"), 50.85, 4.35),
        "BG" => (t!("data.country.bg"), 42.70, 23.32),
        "BR" => (t!("data.country.br"), -23.55, -46.63),
        "BY" => (t!("data.country.by"), 53.90, 27.57),
        "CA" => (t!("data.country.ca"), 43.65, -79.38),
        "CH" => (t!("data.country.ch"), 47.37, 8.54),
        "CZ" => (t!("data.country.cz"), 50.08, 14.44),
        "DE" => (t!("data.country.de"), 50.11, 8.68),
        "DK" => (t!("data.country.dk"), 55.68, 12.57),
        "EE" => (t!("data.country.ee"), 59.44, 24.75),
        "ES" => (t!("data.country.es"), 40.42, -3.70),
        "FI" => (t!("data.country.fi"), 60.17, 24.94),
        "FR" => (t!("data.country.fr"), 48.86, 2.35),
        "GB" => (t!("data.country.gb"), 51.51, -0.13),
        "GE" => (t!("data.country.ge"), 41.72, 44.79),
        "GR" => (t!("data.country.gr"), 37.98, 23.73),
        "HK" => (t!("data.country.hk"), 22.32, 114.17),
        "HU" => (t!("data.country.hu"), 47.50, 19.04),
        "IE" => (t!("data.country.ie"), 53.35, -6.26),
        "IL" => (t!("data.country.il"), 32.09, 34.78),
        "IN" => (t!("data.country.in"), 19.08, 72.88),
        "IS" => (t!("data.country.is"), 64.15, -21.94),
        "IT" => (t!("data.country.it"), 45.46, 9.19),
        "JP" => (t!("data.country.jp"), 35.68, 139.69),
        "KR" => (t!("data.country.kr"), 37.57, 126.98),
        "KZ" => (t!("data.country.kz"), 43.24, 76.89),
        "LT" => (t!("data.country.lt"), 54.69, 25.28),
        "LU" => (t!("data.country.lu"), 49.61, 6.13),
        "LV" => (t!("data.country.lv"), 56.95, 24.11),
        "MD" => (t!("data.country.md"), 47.01, 28.86),
        "NL" => (t!("data.country.nl"), 52.37, 4.90),
        "NO" => (t!("data.country.no"), 59.91, 10.75),
        "PL" => (t!("data.country.pl"), 52.23, 21.01),
        "PT" => (t!("data.country.pt"), 38.72, -9.14),
        "RO" => (t!("data.country.ro"), 44.43, 26.10),
        "RS" => (t!("data.country.rs"), 44.79, 20.45),
        "RU" => (t!("data.country.ru"), 55.76, 37.62),
        "SE" => (t!("data.country.se"), 59.33, 18.07),
        "SG" => (t!("data.country.sg"), 1.35, 103.82),
        "TR" => (t!("data.country.tr"), 41.01, 28.98),
        "UA" => (t!("data.country.ua"), 50.45, 30.52),
        "US" => (t!("data.country.us"), 40.71, -74.01),
        _ => return None,
    })
}

// ---------- apps ----------

pub struct AppInfo {
    /// Normalised executable name; rules are keyed by it.
    pub id: &'static str,
    pub name: &'static str,
    /// Executable as the core sees it (`/proc/<pid>/exe` basename).
    pub process: &'static str,
    pub initials: &'static str,
    /// Badge: background colour (shown at 20%) and text colour.
    pub badge: (u32, u32),
}

/// Apps that run under several executables, and nicer names for common ones.
const KNOWN: &[(&str, &str, &[&str], (u32, u32))] = &[
    ("helium", "Helium", &["helium"], (SKY, 0x00bcff)),
    ("chromium", "Chromium", &["chromium", "chrome"], (SKY, 0x00bcff)),
    ("firefox", "Firefox", &["firefox", "firefox-bin"], (AMBER, 0xffd230)),
    ("telegram", "Telegram", &["telegram-desktop", "Telegram"], (CYAN, 0x53eafd)),
    ("materialgram", "Materialgram", &["materialgram"], (CYAN, 0x53eafd)),
    ("steam", "Steam", &["steam", "steamwebhelper"], (INDIGO, 0xa3b3ff)),
    ("discord", "Discord", &["Discord", "discord", "DiscordCanary", "vesktop"], (VIOLET, 0xc4b4ff)),
    ("sunshine", "Sunshine", &["sunshine"], (AMBER, 0xffd230)),
    ("qbittorrent", "qBittorrent", &["qbittorrent", "qbittorrent-nox"], (RED, 0xff6467)),
    ("spotify", "Spotify", &["spotify", "Spotify"], (EMERALD, 0x5ee9b5)),
    ("edge", "Microsoft Edge", &["msedge"], (SKY, 0x00bcff)),
];

const BADGES: [(u32, u32); 7] = [(SKY, 0x00bcff), (CYAN, 0x53eafd), (INDIGO, 0xa3b3ff), (VIOLET, 0xc4b4ff), (AMBER, 0xffd230), (RED, 0xff6467), (EMERALD, 0x5ee9b5)];

/// Background services that talk to the network but are not apps anyone routes.
const HIDDEN: &[&str] = &["xray", "hitori", "bash", "sh", "coreutils", "ssh", "pipewire", "wireplumber", "node", "python3", "srt-logger", "p11-kit-server", "Xwayland"];

/// `.Telegram-wrapped` (NixOS wrappers) → `telegram`; known aliases → their app.
pub fn app_id(exe: &str) -> String {
    let base = exe.trim_start_matches('.').trim_end_matches("-wrapped").trim_end_matches("-bin");
    KNOWN
        .iter()
        .find(|(_, _, names, _)| names.contains(&base) || names.contains(&exe))
        .map(|(id, ..)| (*id).to_owned())
        .unwrap_or_else(|| base.to_lowercase())
}

/// Every executable name an app's traffic can come from.
pub fn processes(id: &str) -> Vec<String> {
    let mut names: Vec<String> = KNOWN.iter().find(|k| k.0 == id).map(|k| k.2.iter().map(|s| (*s).to_owned()).collect()).unwrap_or_default();
    names.extend(SEEN.read().unwrap().iter().filter(|(exe, _)| app_id(exe) == id).map(|(exe, _)| (*exe).to_owned()));
    for base in names.clone().iter().chain(std::iter::once(&id.to_owned())) {
        names.push(base.clone());
        names.push(format!(".{base}-wrapped"));
    }
    names.sort();
    names.dedup();
    names
}

static APPS: LazyLock<RwLock<HashMap<&'static str, &'static AppInfo>>> = LazyLock::new(Default::default);
/// Executable → when it last had an internet socket open.
static SEEN: LazyLock<RwLock<HashMap<&'static str, Instant>>> = LazyLock::new(Default::default);

pub fn app(id: &str) -> &'static AppInfo {
    if let Some(a) = APPS.read().unwrap().get(id) {
        return a;
    }
    let known = KNOWN.iter().find(|k| k.0 == id);
    let name = known.map(|k| k.1.to_owned()).unwrap_or_else(|| {
        let mut c = id.chars();
        c.next().map(|f| f.to_uppercase().chain(c).collect()).unwrap_or_default()
    });
    let letters: String = name.chars().filter(|c| c.is_alphanumeric()).take(2).collect::<String>().to_uppercase();
    let badge = known.map(|k| k.3).unwrap_or_else(|| BADGES[id.bytes().fold(0usize, |h, b| h.wrapping_mul(31).wrapping_add(b as usize)) % BADGES.len()]);
    let process = SEEN.read().unwrap().keys().find(|exe| app_id(exe) == id).copied().or(known.map(|k| k.2[0])).unwrap_or(intern(id));
    let info: &'static AppInfo = Box::leak(Box::new(AppInfo { id: intern(id), name: intern(&name), process, initials: intern(&letters), badge }));
    APPS.write().unwrap().insert(info.id, info);
    info
}

/// Record executables that have internet sockets now (see `apps::scan`).
pub fn saw(exes: &[String]) {
    let now = Instant::now();
    let mut seen = SEEN.write().unwrap();
    for exe in exes {
        if !HIDDEN.contains(&app_id(exe).as_str()) {
            seen.insert(intern(exe), now);
        }
    }
}

/// How long an app counts as in use after the last scan that saw a connection, so a quiet moment does not hide it.
const ACTIVE_FOR: std::time::Duration = std::time::Duration::from_secs(60);

/// The app had a connection open within the last minute.
pub fn active(id: &str) -> bool {
    SEEN.read().unwrap().iter().any(|(exe, t)| t.elapsed() < ACTIVE_FOR && app_id(exe) == id)
}

/// Minutes since any of the app's executables had a connection open; `None` if not seen this session.
pub fn seen_min(id: &str) -> Option<u32> {
    let seen = SEEN.read().unwrap();
    seen.iter().filter(|(exe, _)| app_id(exe) == id).map(|(_, t)| (t.elapsed().as_secs() / 60) as u32).min()
}

/// Apps seen this session, most recent first.
pub fn running() -> Vec<&'static AppInfo> {
    let mut ids: Vec<(String, Instant)> = vec![];
    for (exe, t) in SEEN.read().unwrap().iter() {
        let id = app_id(exe);
        match ids.iter_mut().find(|(i, _)| *i == id) {
            Some(slot) => slot.1 = slot.1.max(*t),
            None => ids.push((id, *t)),
        }
    }
    ids.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
    ids.into_iter().map(|(id, _)| app(&id)).collect()
}

// ---------- rules ----------

/// Auto: direct first, VPN when it fails · Vpn: always tunnelled · Direct: never tunnelled · Block: no network.
/// Also the default route: where traffic without a rule goes.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum RuleMode {
    Auto,
    Vpn,
    Direct,
    Block,
}

impl RuleMode {
    pub const ALL: [RuleMode; 4] = [RuleMode::Auto, RuleMode::Vpn, RuleMode::Direct, RuleMode::Block];
    /// A website has no "direct first" of its own: it goes through the VPN, direct, or nowhere.
    pub const SITE: [RuleMode; 3] = [RuleMode::Vpn, RuleMode::Direct, RuleMode::Block];

    pub fn key(self) -> &'static str {
        match self {
            RuleMode::Auto => "auto",
            RuleMode::Vpn => "vpn",
            RuleMode::Direct => "direct",
            RuleMode::Block => "block",
        }
    }

    pub fn parse(key: &str) -> Self {
        RuleMode::ALL.into_iter().find(|m| m.key() == key).unwrap_or(RuleMode::Auto)
    }

    pub fn label(self) -> &'static str {
        match self {
            RuleMode::Auto => t!("data.mode.auto"),
            RuleMode::Vpn => t!("data.mode.vpn"),
            RuleMode::Direct => t!("data.mode.direct"),
            RuleMode::Block => t!("data.mode.block"),
        }
    }

    pub fn icon(self) -> &'static str {
        match self {
            RuleMode::Auto => "wand-sparkles",
            RuleMode::Vpn => "shield-check",
            RuleMode::Direct => "globe",
            RuleMode::Block => "ban",
        }
    }

    /// Unruled traffic goes out directly first, so failures there can become suggestions.
    pub fn tries_direct(self) -> bool {
        matches!(self, RuleMode::Auto | RuleMode::Direct)
    }

    /// As the default route.
    pub fn default_hint(self) -> &'static str {
        match self {
            RuleMode::Auto => t!("data.mode_hint.auto"),
            RuleMode::Vpn => t!("data.mode_hint.vpn"),
            RuleMode::Direct => t!("data.mode_hint.direct"),
            RuleMode::Block => t!("data.mode_hint.block"),
        }
    }
}

/// One app's or website's route. `None` fields follow the main connection; without a rule the default route applies.
#[derive(Clone, PartialEq, Debug)]
pub struct AppRule {
    pub mode: RuleMode,
    /// Own exit server instead of the main connection's.
    pub exit: Option<&'static str>,
    /// Server traffic passes through before the exit (per-app cascade).
    pub via: Option<&'static str>,
    pub protocol: Option<Protocol>,
    /// Block this app while the tunnel is down.
    pub kill: bool,
}

impl AppRule {
    pub const AUTO: AppRule = AppRule { mode: RuleMode::Auto, exit: None, via: None, protocol: None, kill: false };
    pub fn mode(mode: RuleMode) -> Self {
        Self { mode, ..Self::AUTO }
    }
    /// Changes nothing: the app just follows the default route.
    pub fn is_default(&self, default: RuleMode) -> bool {
        *self == Self::mode(default)
    }
}

/// `https://www.Example.com/path` → `example.com`; `None` unless it looks like a domain.
pub fn domain(input: &str) -> Option<String> {
    let s = input.trim().to_lowercase();
    let s = s.split_once("://").map_or(s.as_str(), |(_, r)| r);
    let host = s.split(['/', '?', '#', ':']).next()?.trim_start_matches("www.").trim_end_matches('.');
    let ok = host.contains('.')
        && host.len() <= 253
        && host.split('.').all(|l| !l.is_empty() && l.len() <= 63 && !l.starts_with('-') && !l.ends_with('-'))
        && host.chars().all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-');
    ok.then(|| host.to_owned())
}

#[derive(Clone, Copy, PartialEq)]
pub enum Scope {
    App,
    Site,
}

/// A site that failed directly and answered through the tunnel.
#[derive(Clone, PartialEq)]
pub struct Suggestion {
    pub id: &'static str,
    /// App the traffic came from; empty when unknown.
    pub app_id: &'static str,
    pub target: &'static str,
    pub scope: Scope,
    pub reason: &'static str,
    pub via_id: &'static str,
    pub hits: u32,
    pub at: Instant,
    pub speed: Option<(f64, f64)>,
}

// ---------- account ----------

#[derive(Clone, PartialEq, Default)]
pub struct Account {
    /// Panel username (the Telegram id for bot-created accounts).
    pub name: String,
    pub title: String,
    pub active: bool,
    pub status: String,
    pub days_left: Option<u32>,
    pub expires: Option<String>,
    pub used: u64,
    pub limit: u64,
    pub support: Option<String>,
}

impl Account {
    pub fn plan(&self) -> String {
        if !self.active {
            return title_case(&self.status);
        }
        if self.title.is_empty() { t!("data.plan_active").into() } else { self.title.clone() }
    }

    pub fn summary(&self) -> String {
        match self.days_left {
            Some(d) => t!("data.days_left", n = d, plan = self.plan()),
            None => self.plan(),
        }
    }
}

fn title_case(s: &str) -> String {
    let lower = s.to_lowercase();
    let mut c = lower.chars();
    c.next().map(|f| f.to_uppercase().chain(c).collect()).unwrap_or_default()
}

/// `2029-02-04T13:30:14Z` → `4 Feb 2029`.
pub fn date(iso: &str) -> Option<String> {
    let months = [
        t!("data.month.jan"), t!("data.month.feb"), t!("data.month.mar"), t!("data.month.apr"), t!("data.month.may"), t!("data.month.jun"),
        t!("data.month.jul"), t!("data.month.aug"), t!("data.month.sep"), t!("data.month.oct"), t!("data.month.nov"), t!("data.month.dec"),
    ];
    let mut parts = iso.get(..10)?.split('-');
    let (y, m, d): (u32, usize, u32) = (parts.next()?.parse().ok()?, parts.next()?.parse().ok()?, parts.next()?.parse().ok()?);
    Some(t!("data.date", day = d, month = months.get(m.checked_sub(1)?)?, year = y))
}

pub fn bytes(n: u64) -> String {
    let units = [t!("data.unit.b"), t!("data.unit.kb"), t!("data.unit.mb"), t!("data.unit.gb"), t!("data.unit.tb")];
    let mut v = n as f64;
    let mut i = 0;
    while v >= 1024. && i < units.len() - 1 {
        v /= 1024.;
        i += 1;
    }
    if i == 0 { format!("{n} {}", units[0]) } else { format!("{v:.1} {}", units[i]) }
}

pub fn ago(min: u32) -> String {
    if min == 0 { t!("data.ago.now").into() } else if min < 60 { t!("data.ago.minutes", n = min) } else { t!("data.ago.hours", n = min / 60) }
}

/// JS-style `String(number)` for one-decimal values: `3` rather than `3.0`.
pub fn fixed1(v: f64) -> String {
    format!("{v:.1}")
}

/// JS number to string (no trailing `.0`).
pub fn js_num(v: f64) -> String {
    if v.fract() == 0. { format!("{}", v as i64) } else { format!("{v}") }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn domains_from_what_people_paste() {
        assert_eq!(domain("https://www.YouTube.com/watch?v=1").as_deref(), Some("youtube.com"));
        assert_eq!(domain("chatgpt.com").as_deref(), Some("chatgpt.com"));
        assert_eq!(domain("sub.example.org:8443/x").as_deref(), Some("sub.example.org"));
        for bad in ["", "localhost", "exa mple.com", "a..b", "-x.com", "x\".com", "домен.рф"] {
            assert_eq!(domain(bad), None, "{bad}");
        }
    }

    #[test]
    fn app_ids_fold_wrappers_and_aliases() {
        assert_eq!(app_id(".Telegram-wrapped"), "telegram");
        assert_eq!(app_id("steamwebhelper"), "steam");
        assert_eq!(app_id("helium"), "helium");
        assert_eq!(app_id(".foot-wrapped"), "foot");
        let steam = processes("steam");
        assert!(steam.contains(&"steamwebhelper".to_owned()) && steam.contains(&".steam-wrapped".to_owned()));
    }

    /// The only test that sets the global server list and the chosen first hop.
    #[test]
    fn cascades_are_measured_routes() {
        let bare = |id: &'static str| &*Box::leak(Box::new(Server { id, country: "", code: "", city: "", ip: "", lat: 0., lon: 0., variants: vec![], node: "", entries: vec![] }));
        let mut list = vec![bare("t-never"), bare("t-dead"), bare("t-slow"), bare("t-fast")];
        set_pings([("t-dead", None), ("t-slow", Some(300)), ("t-fast", Some(40))]);
        by_latency(&mut list);
        assert_eq!(list.iter().map(|s| s.id).collect::<Vec<_>>(), ["t-fast", "t-slow", "t-dead", "t-never"]);
        assert!(timed_out("t-dead") && !timed_out("t-never") && !timed_out("t-fast"));
        assert_eq!((ping("t-dead"), ping("t-fast")), (None, Some(40)));
        set_pings([("t-dead", Some(90))]);
        assert!(!timed_out("t-dead"), "a later answer replaces the timeout");

        use Protocol::*;
        let node = |id: &str, code: &str, protos: &[Protocol], entries: Vec<Entry>| Server {
            id: intern(id),
            country: "",
            code: intern(code),
            city: "",
            ip: "",
            lat: 0.,
            lon: 0.,
            variants: protos.iter().map(|p| (*p, serde_json::Value::Null)).collect(),
            node: intern(&id[2..].to_uppercase()),
            entries,
        };
        let at = |n: &'static str, rtt: Option<Option<u32>>| Entry { protocol: Some(Tls), node: n, address: String::new(), port: 443, sni: String::new(), target: String::new(), rtt };
        let list = || {
            vec![
                node("c-ee-1", "EE", &[Hmc, Tls], vec![]),
                node("c-de-2", "DE", &[Tls, Grpc], vec![at("EE-1", Some(Some(10))), at("LV-1", Some(None))]),
                node("c-lv-1", "LV", &[Hmc], vec![]),
                node("c-ru-3", "RU", &[Hy2], vec![]),
                node("c-us-4", "US", &[Hmc, Tls], vec![]),
            ]
        };
        assert!(set_servers(list()));
        let ids = |v: Vec<&'static Server>| v.iter().map(|s| s.id).collect::<Vec<_>>();

        // Any TCP transport carries a hop; the exit behind it may use any of its own, Hysteria2 included.
        let de = server("c-de-2");
        assert_eq!((de.hop(Hmc).map(|h| h.0), de.hop(Grpc).map(|h| h.0), de.hop(Hy2).map(|h| h.0)), (Some(Tls), Some(Grpc), Some(Tls)));
        assert!(!server("c-ru-3").carries(Tls), "Hysteria2 only: no hop");
        assert!(can_enter("c-ee-1", "c-ru-3", Hmc) && !can_enter("c-ru-3", "c-ee-1", Hmc) && !can_enter("c-ee-1", "c-ee-1", Hmc));
        assert_eq!(ids(first_hops("c-ru-3", Hmc)), ["c-ee-1", "c-de-2", "c-lv-1", "c-us-4"]);
        assert_eq!(protocols(), Protocol::ALL);

        set_pings([("c-ee-1", Some(20)), ("c-de-2", None), ("c-lv-1", Some(5)), ("c-ru-3", Some(40)), ("c-us-4", Some(60))]);
        set_direct([("c-ee-1", Hmc, true), ("c-lv-1", Hmc, true), ("c-us-4", Hmc, false)]);
        let needs = |id| needs_cascade(server(id), Hmc);
        assert!(needs("c-de-2") && needs("c-us-4"), "no answer; HMC itself did not get through");
        assert!(!needs("c-ee-1") && !needs("c-ru-3"), "answered; without HMC it connects over its own");
        assert_eq!(ids(cascade_candidates(de, Hmc, 3)), ["c-ee-1", "c-lv-1"], "EE-1 measured DE-2 close; LV-1 could not reach it; US-4 needs a cascade itself");
        assert_eq!(ids(cascade_candidates(de, Hmc, 1)), ["c-ee-1"]);

        plan_cascades(Hmc, true);
        assert!(cascade("c-de-2").is_none(), "nothing measured through a first hop yet: no guesses");
        set_routes([(("c-ee-1", "c-de-2"), Some(70)), (("c-lv-1", "c-de-2"), Some(50)), (("c-ee-1", "c-us-4"), None), (("c-lv-1", "c-us-4"), Some(90))]);
        plan_cascades(Hmc, true);
        let via = |id| cascade(id).map(|c| (c.via.id, c.ms));
        assert_eq!((via("c-de-2"), via("c-us-4")), (Some(("c-lv-1", Some(50))), Some(("c-lv-1", Some(90)))), "the fastest measured route");
        assert_eq!((via("c-ee-1"), via("c-ru-3")), (None, None));
        assert_eq!((latency("c-de-2"), latency("c-ru-3"), timed_out("c-de-2")), (Some(50), Some(40), false));
        assert_eq!(fastest().id, "c-lv-1");
        set_pings([("c-lv-1", Some(500))]);
        assert_eq!(fastest().id, "c-ee-1", "reached directly before a faster cascade");
        assert_eq!((best_in("DE"), best_in("FR")), ("c-de-2", "none"));

        // A first hop chosen by hand: every latency is the route through it, no automatic cascades.
        set_entry(Some("c-ee-1"));
        plan_cascades(Hmc, false);
        assert_eq!((latency("c-de-2"), latency("c-ee-1"), latency("c-ru-3")), (Some(70), Some(20), None));
        assert!(timed_out("c-us-4") && !timed_out("c-ru-3"), "measured without an answer; not measured");
        set_entry(None);

        pin_cascade("c-de-2", server("c-ee-1"));
        assert_eq!(via("c-de-2"), Some(("c-ee-1", Some(70))), "the running tunnel's cascade stays shown");
        assert!(!set_servers(list()) && route_measured("c-ee-1", "c-de-2"), "the same servers keep their routes");
        let mut other = list();
        other[1].variants[0].1 = serde_json::json!({"rotated": true});
        assert!(set_servers(other) && !route_measured("c-ee-1", "c-de-2") && cascade("c-de-2").is_none(), "new keys: routes measured again");
        set_servers(vec![]);
    }

    #[test]
    fn server_numbers_are_unique_and_stable() {
        let ids: Vec<&'static str> = (0..3000).map(|i| intern(&format!("x{}-{}", i % 40, i / 40))).collect();
        let got = numbers(&ids);
        let distinct: HashSet<u16> = got.values().copied().collect();
        assert_eq!(distinct.len(), ids.len(), "every server its own number, clashes included");
        let mut reversed = ids.clone();
        reversed.reverse();
        assert_eq!(numbers(&reversed), got, "subscription order does not matter");
        let pair = numbers(&["fi-2", "de-2"]);
        assert_ne!(pair["fi-2"], pair["de-2"]);
        assert_eq!(pair["fi-2"], (fnv("fi-2") % 10_000) as u16, "same number every launch");
    }

    #[test]
    fn dates_and_sizes() {
        assert_eq!(date("2029-02-04T13:30:14.755Z").as_deref(), Some("4 Feb 2029"));
        assert_eq!(date("bad"), None);
        assert_eq!(bytes(240390509781), "223.9 GB");
        assert_eq!(bytes(12), "12 B");
    }
}
