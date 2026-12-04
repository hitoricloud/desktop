//! The prebuilt Xray core: finding it, the config the app generates for it, and running it.
//! Proxy and system-proxy modes run it as the user with SOCKS/HTTP listeners; TUN mode hands it to the privileged
//! helper (`tun.rs` on Linux, `elevated.rs` on Windows and macOS) through `helper.rs`.
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::data::{AppRule, Protocol, RuleMode, Server, processes};

/// The SOCKS5 and HTTP listeners of proxy and system-proxy modes.
#[derive(Clone, PartialEq, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct LocalProxy {
    /// 127.0.0.1, this computer's address on the LAN, or 0.0.0.0 for every network.
    pub listen: String,
    pub socks: u16,
    pub http: u16,
}

impl Default for LocalProxy {
    fn default() -> Self {
        Self { listen: "127.0.0.1".into(), socks: 10808, http: 10809 }
    }
}

impl LocalProxy {
    pub fn check(&self) -> Result<(), String> {
        if self.listen.parse::<Ipv4Addr>().is_err() {
            return Err(t!("xray.error.not_ipv4", ip = self.listen));
        }
        if self.socks == 0 || self.http == 0 {
            return Err(t!("xray.error.ports_range").into());
        }
        if self.socks == self.http {
            return Err(t!("xray.error.ports_different").into());
        }
        Ok(())
    }

    /// Other devices may connect: the listeners are not on loopback, and stay up in TUN mode too.
    pub fn lan(&self) -> bool {
        self.listen != "127.0.0.1"
    }

    /// Where apps on this computer reach the listeners.
    pub fn host(&self) -> &str {
        if self.listen == "0.0.0.0" { "127.0.0.1" } else { &self.listen }
    }
}
/// How the core resolves names.
#[derive(Clone, Copy, PartialEq, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DnsMode {
    /// The servers the subscription sets.
    #[default]
    Subscription,
    Https,
    /// Xray has no DoT client: DNS over TCP to the server, wrapped in TLS by the `dns-tls` outbound.
    Tls,
}

/// Name, DoH URL, DoT server.
pub const DNS_PRESETS: [(&str, &str, &str); 3] =
    [("Cloudflare", "https://1.1.1.1/dns-query", "1.1.1.1"), ("Google", "https://8.8.8.8/dns-query", "8.8.8.8"), ("Quad9", "https://9.9.9.9/dns-query", "9.9.9.9")];

#[derive(Clone, PartialEq, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct Dns {
    pub mode: DnsMode,
    /// DoH URL.
    pub https: String,
    /// DoT server: host, host:port or [IPv6]:port.
    pub tls: String,
    /// Queries leave from this computer instead of through the tunnel.
    pub direct: bool,
}

impl Default for Dns {
    fn default() -> Self {
        Self { mode: DnsMode::Subscription, https: DNS_PRESETS[0].1.into(), tls: DNS_PRESETS[0].2.into(), direct: false }
    }
}

/// `host`, `host:port`, `[IPv6]`, `[IPv6]:port` or a bare IPv6 address.
fn host_port(s: &str, default: u16) -> Option<(&str, u16)> {
    if s.parse::<std::net::Ipv6Addr>().is_ok() {
        return Some((s, default));
    }
    let (host, port) = match s.strip_prefix('[') {
        Some(v6) => v6.split_once(']')?,
        None => s.find(':').map_or((s, ""), |i| s.split_at(i)),
    };
    let port = match port {
        "" => default,
        p => p.strip_prefix(':')?.parse().ok().filter(|p| *p > 0)?,
    };
    let valid = !host.is_empty() && host.chars().all(|c| c.is_ascii_alphanumeric() || ".-_:".contains(c));
    valid.then_some((host, port))
}

impl Dns {
    pub fn https_host(&self) -> Option<&str> {
        let rest = self.https.trim().strip_prefix("https://")?;
        host_port(rest.split(['/', '?', '#']).next()?, 443).map(|(h, _)| h)
    }

    pub fn tls_target(&self) -> Option<(&str, u16)> {
        let s = self.tls.trim();
        host_port(s.strip_prefix("tls://").unwrap_or(s).trim_end_matches('/'), 853)
    }

    /// A typed server: an `https://` URL is DoH, anything else (`host`, `host:port`, `tls://…`) DoT.
    pub fn set_server(&mut self, server: &str) {
        let server = server.trim();
        if server.starts_with("https://") {
            (self.mode, self.https) = (DnsMode::Https, server.into());
        } else {
            (self.mode, self.tls) = (DnsMode::Tls, server.into());
        }
    }

    pub fn check(&self) -> Result<(), String> {
        match self.mode {
            DnsMode::Subscription => Ok(()),
            DnsMode::Https => self.https_host().map(|_| ()).ok_or_else(|| t!("xray.error.dns_https").into()),
            DnsMode::Tls => self.tls_target().map(|_| ()).ok_or_else(|| t!("xray.error.dns_tls").into()),
        }
    }

    /// The core's DNS: the subscription's, or with its servers replaced by the chosen one.
    fn config(&self, sub: &Value) -> Value {
        let mut dns = sub.clone();
        match (self.mode, self.tls_target()) {
            (DnsMode::Https, _) => dns["servers"] = json!([self.https.trim()]),
            (DnsMode::Tls, Some((host, port))) => dns["servers"] = json!([format!("tcp://{}:{port}", if host.contains(':') { format!("[{host}]") } else { host.into() })]),
            _ => {}
        }
        dns["tag"] = json!("dns-internal");
        dns
    }

    /// The resolver the system is given in TUN mode: the chosen server's IPv4 address where there is one. Queries
    /// to any address through the TUN are answered by the core.
    pub fn resolver(&self, sub: &Value) -> String {
        let ipv4 = |a: &&str| a.parse::<Ipv4Addr>().is_ok();
        let found = match self.mode {
            DnsMode::Subscription => sub["servers"].as_array().into_iter().flatten().filter_map(|s| s.as_str().or(s["address"].as_str())).find(ipv4),
            DnsMode::Https => self.https_host().filter(ipv4),
            DnsMode::Tls => self.tls_target().map(|(h, _)| h).filter(ipv4),
        };
        found.unwrap_or(TUN_DNS).to_owned()
    }
}

/// The TUN device (Linux), the wintun adapter (Windows); macOS names utun devices itself.
pub const TUN_NAME: &str = if cfg!(windows) { "Hitori" } else { "hitori0" };
/// Firewall mark on the core's own sockets, so they skip the TUN routing table (Linux).
pub const MARK: u32 = 0x6869;
/// Plain HTTP: a probe costs the proxy handshake plus one request from the server, not another TLS handshake.
const PROBE_URL: &str = "http://www.gstatic.com/generate_204";
const PROBE_TARGET: &str = "www.gstatic.com:80";
/// Latency test answers within this or counts as a timeout.
const PING_LIMIT: Duration = Duration::from_secs(5);
/// Windows and macOS: the TUN's addresses, the routes into it (halves, so they win over any default route) and the
/// resolver given to the system. DNS to any address through the TUN is answered by the core.
pub const TUN_ADDRS: [&str; 2] = ["172.19.0.1/30", "fdfe:dcba:9876::1/126"];
pub const TUN_ROUTES: [&str; 4] = ["0.0.0.0/1", "128.0.0.0/1", "::/1", "8000::/1"];
pub const TUN_DNS: &str = "1.1.1.1";

/// `HITORI_XRAY`, next to the executable (also inside a macOS bundle), `../libexec/hitori/xray`, then the checkout's
/// `bin/xray` (scripts/fetch-xray.sh); `xray.exe` on Windows.
pub fn xray_path() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok();
    let dir = exe.as_ref().and_then(|e| e.parent().map(PathBuf::from));
    let name = format!("xray{}", std::env::consts::EXE_SUFFIX);
    let candidates = [
        std::env::var_os("HITORI_XRAY").map(PathBuf::from),
        dir.as_ref().map(|d| d.join(&name)),
        dir.as_ref().map(|d| d.join("../libexec/hitori").join(&name)),
        Some(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("bin").join(&name)),
    ];
    candidates.into_iter().flatten().find(|p| p.is_file()).and_then(|p| p.canonicalize().ok())
}

/// What to connect to and how to route, as chosen in the app.
#[derive(Clone)]
pub struct Plan {
    pub exit: &'static Server,
    /// First hop chosen by hand.
    pub entry: Option<&'static Server>,
    /// Exits the chosen transport does not reach directly → the server they are reached through.
    pub cascades: HashMap<&'static str, &'static Server>,
    pub protocol: Protocol,
    pub default_route: RuleMode,
    /// Every app through a TUN run by the privileged helper.
    pub tun: bool,
    /// The system proxy at the core (Windows, macOS).
    pub system_proxy: bool,
    pub kill_switch: bool,
    pub proxy: LocalProxy,
    pub apps: Vec<(&'static str, AppRule)>,
    pub sites: Vec<(&'static str, AppRule)>,
    pub servers: Vec<&'static Server>,
    pub tunnel_rules: Arc<Vec<Value>>,
    pub base_rules: Arc<Vec<Value>>,
    /// The subscription's DNS block.
    pub sub_dns: Arc<Value>,
    pub dns: Dns,
}

impl Plan {
    /// The first hop, unless it is the exit itself: the chosen one, else the exit's planned cascade.
    pub fn cascade_entry(&self) -> Option<&'static Server> {
        self.entry.or_else(|| self.cascades.get(self.exit.id).copied()).filter(|e| e.id != self.exit.id)
    }
}

#[derive(Clone, Copy, Debug)]
pub struct Ports {
    pub probe: u16,
    pub metrics: u16,
    /// `ping-in`: the proxy user names a server and the request leaves through that server alone.
    pub ping: u16,
    /// `bypass-in` (TUN mode): a SOCKS listener that sends everything out directly, past the TUN, for the measuring
    /// core's first hops.
    pub bypass: u16,
}

/// A route to measure: `exit` directly, or chained inside `entry`.
#[derive(Clone, Copy)]
pub struct Route {
    pub entry: Option<&'static Server>,
    pub exit: &'static Server,
}

impl Route {
    pub fn direct(exit: &'static Server) -> Self {
        Self { entry: None, exit }
    }

    pub fn through(entry: &'static Server, exit: &'static Server) -> Self {
        Self { entry: Some(entry), exit }
    }
}

pub fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0").and_then(|l| l.local_addr()).map(|a| a.port()).unwrap_or(0)
}

const PRIVATE: &[&str] =
    &["10.0.0.0/8", "100.64.0.0/10", "127.0.0.0/8", "169.254.0.0/16", "172.16.0.0/12", "192.168.0.0/16", "224.0.0.0/4", "255.255.255.255/32", "::1/128", "fc00::/7", "fe80::/10", "ff00::/8"];

fn with_sockopt(mut outbound: Value, key: &str, value: Value) -> Value {
    let stream = outbound.as_object_mut().unwrap().entry("streamSettings").or_insert_with(|| json!({}));
    stream.as_object_mut().unwrap().entry("sockopt").or_insert_with(|| json!({}))[key] = value;
    outbound
}

fn tagged(mut outbound: Value, tag: &str) -> Value {
    outbound["tag"] = json!(tag);
    outbound
}

/// Outbounds by tag, built once each: `proxy` (+ `entry`), `p-<id>` per server, and per-app routes.
struct Outbounds {
    list: Vec<Value>,
    protocol: Protocol,
}

impl Outbounds {
    fn has(&self, tag: &str) -> bool {
        self.list.iter().any(|o| o["tag"] == tag)
    }

    /// `exit` reached directly or through `via`, over `protocol`; returns its tag.
    fn route(&mut self, exit: &'static Server, via: Option<&'static Server>, protocol: Protocol) -> Option<String> {
        let suffix = |p: Protocol| if p == self.protocol { String::new() } else { format!("-{p:?}") };
        let Some(via) = via.filter(|v| v.id != exit.id) else {
            let (p, outbound) = exit.variant(protocol)?;
            let tag = format!("p-{}{}", exit.id, suffix(p));
            if !self.has(&tag) {
                self.list.push(tagged(outbound.clone(), &tag));
            }
            return Some(tag);
        };
        let (p, last) = exit.variant(protocol)?;
        let tag = format!("c-{}-{}{}", via.id, exit.id, suffix(p));
        if self.has(&tag) {
            return Some(tag);
        }
        let (hp, first) = via.hop(protocol)?;
        let hop = format!("h-{}{}", via.id, suffix(hp));
        if !self.has(&hop) {
            self.list.push(tagged(first.clone(), &hop));
        }
        self.list.push(with_sockopt(tagged(last.clone(), &tag), "dialerProxy", json!(hop)));
        Some(tag)
    }
}

fn field(extra: Value, outbound: &str) -> Value {
    let mut rule = json!({"type": "field", "outboundTag": outbound});
    rule.as_object_mut().unwrap().extend(extra.as_object().cloned().unwrap_or_default());
    rule
}

/// The complete core config. Rule order: DNS and app probes, LAN, provider rules, blocked apps, sites, other apps,
/// then the default route (the autorouting lists and their direct catch-all for Auto).
pub fn config(plan: &Plan, ports: Ports) -> Result<Value, String> {
    let exit = plan.exit;
    // App rules only where the core can tell apps apart.
    let tun = plan.tun;
    if !tun {
        plan.proxy.check()?;
    }
    plan.dns.check()?;
    let apps: &[(&'static str, AppRule)] = if crate::os::PER_APP { &plan.apps } else { &[] };
    let entry = plan.cascade_entry();
    let mut out = Outbounds { list: vec![], protocol: plan.protocol };
    // The exit's tunnel runs inside the first hop's (client-side cascade).
    let main = match entry {
        Some(e) => {
            let hop = e.hop(plan.protocol).ok_or(t!("xray.error.first_no_transport"))?.1.clone();
            out.list.push(tagged(hop, "entry"));
            let last = exit.variant(plan.protocol).ok_or(t!("xray.error.exit_no_transport"))?.1.clone();
            with_sockopt(tagged(last, "proxy"), "dialerProxy", json!("entry"))
        }
        None => tagged(exit.variant(plan.protocol).ok_or(t!("xray.error.no_transport"))?.1.clone(), "proxy"),
    };
    out.list.insert(0, main);
    // Every server straight from here; routes through first hops are measured by a throwaway core.
    let direct: Vec<Route> = plan.servers.iter().map(|s| Route::direct(s)).collect();
    let routed = ping_routes(&mut out, &direct);
    let (ping_in, ping_rules) = ping_in(&routed, ports.ping);

    let mut rules = vec![];
    if tun {
        rules.push(json!({"type": "field", "inboundTag": ["tun"], "port": "53", "outboundTag": "dns-out"}));
        rules.push(field(json!({"inboundTag": ["bypass-in"]}), "direct"));
    }
    rules.extend(ping_rules);
    let dns_route = match (plan.dns.mode, plan.dns.direct) {
        (DnsMode::Tls, _) => "dns-tls",
        (_, true) => "direct",
        (_, false) => "proxy",
    };
    rules.push(field(json!({"inboundTag": ["dns-internal"]}), dns_route));
    rules.push(field(json!({"inboundTag": ["probe-in"]}), "proxy"));
    rules.push(field(json!({"ip": PRIVATE}), "direct"));
    rules.push(field(json!({"domain": ["domain:localhost"]}), "direct"));
    // The provider's rules send some traffic direct (torrents), which an allowlist must not do.
    if plan.default_route != RuleMode::Block {
        rules.extend(plan.base_rules.iter().cloned());
    }

    let names = |app: &str| processes(app);
    for (app, _) in apps.iter().filter(|(_, r)| r.mode == RuleMode::Block) {
        rules.push(field(json!({"process": names(app)}), "block"));
    }
    // Where a rule's tunnelled traffic goes: the main route, or the rule's own exit, cascade and protocol.
    let tag = |out: &mut Outbounds, r: &AppRule| -> Option<String> {
        if r.exit.is_none() && r.via.is_none() && r.protocol.is_none() {
            return Some("proxy".into());
        }
        let find = |id: &str| plan.servers.iter().copied().find(|s| s.id == id);
        let exit = match r.exit {
            Some(id) => find(id)?,
            None => exit,
        };
        let via = match (r.via, r.exit) {
            (Some(v), _) => Some(find(v)?),
            (None, None) => entry,
            // An exit of its own goes through its planned cascade, when it follows the main transport.
            (None, Some(_)) if r.protocol.is_none_or(|p| p == plan.protocol) => plan.cascades.get(exit.id).copied(),
            (None, Some(_)) => None,
        };
        out.route(exit, via, r.protocol.unwrap_or(plan.protocol))
    };
    for (site, r) in &plan.sites {
        let domain = json!({"domain": [format!("domain:{site}")]});
        match r.mode {
            RuleMode::Block => rules.push(field(domain, "block")),
            RuleMode::Direct => rules.push(field(domain, "direct")),
            RuleMode::Vpn => {
                if let Some(t) = tag(&mut out, r) {
                    rules.push(field(domain, &t));
                }
            }
            RuleMode::Auto => {}
        }
    }
    for (app, r) in apps {
        let custom = r.exit.is_some() || r.via.is_some() || r.protocol.is_some();
        match r.mode {
            RuleMode::Block => {}
            RuleMode::Direct => rules.push(field(json!({"process": names(app)}), "direct")),
            RuleMode::Vpn => {
                if let Some(t) = tag(&mut out, r) {
                    rules.push(field(json!({"process": names(app)}), &t));
                }
            }
            // Under the Auto default a plain Auto app needs no rules of its own.
            RuleMode::Auto if !custom && plan.default_route == RuleMode::Auto => {}
            // What needs the tunnel goes to the app's exit, the rest of the app direct.
            RuleMode::Auto => {
                if let Some(t) = tag(&mut out, r) {
                    for list in plan.tunnel_rules.iter() {
                        let mut rule = list.clone();
                        rule["process"] = json!(names(app));
                        rule["outboundTag"] = json!(t);
                        rules.push(rule);
                    }
                    if plan.default_route != RuleMode::Auto {
                        rules.push(field(json!({"process": names(app)}), "direct"));
                    }
                }
            }
        }
    }
    if plan.default_route == RuleMode::Auto {
        rules.extend(plan.tunnel_rules.iter().cloned());
    }
    let last = match plan.default_route {
        RuleMode::Auto | RuleMode::Direct => "direct",
        RuleMode::Vpn => "proxy",
        RuleMode::Block => "block",
    };
    rules.push(field(json!({"network": "tcp,udp"}), last));

    if let (DnsMode::Tls, Some((host, _))) = (plan.dns.mode, plan.dns.tls_target()) {
        let tls = json!({"tag": "dns-tls", "protocol": "freedom", "streamSettings": {"security": "tls", "tlsSettings": {"serverName": host, "alpn": ["dot"]}}});
        out.list.push(if plan.dns.direct { tls } else { with_sockopt(tls, "dialerProxy", json!("proxy")) });
    }
    out.list.push(json!({"tag": "direct", "protocol": "freedom"}));
    out.list.push(json!({"tag": "block", "protocol": "blackhole"}));
    if tun {
        out.list.push(json!({"tag": "dns-out", "protocol": "dns"}));
    }
    if tun && cfg!(target_os = "linux") {
        out.list = out.list.into_iter().map(|o| if o["tag"] == "block" { o } else { with_sockopt(o, "mark", json!(MARK)) }).collect();
    }

    let sniff = json!({"enabled": true, "destOverride": ["http", "tls", "quic"], "routeOnly": false});
    let mut inbounds = vec![json!({"tag": "probe-in", "listen": "127.0.0.1", "port": ports.probe, "protocol": "http"}), ping_in];
    if tun {
        inbounds.push(json!({"tag": "tun", "port": 0, "protocol": "tun", "settings": tun_settings(&plan.dns.resolver(&plan.sub_dns)), "sniffing": sniff}));
        let account = json!({"user": "bypass", "pass": bypass_pass()});
        inbounds.push(json!({"tag": "bypass-in", "listen": "127.0.0.1", "port": ports.bypass, "protocol": "socks", "settings": {"auth": "password", "accounts": [account], "udp": true}}));
    }
    if !tun || plan.proxy.lan() {
        let p = &plan.proxy;
        inbounds.push(json!({"tag": "socks", "listen": p.listen, "port": p.socks, "protocol": "socks", "settings": {"udp": true}, "sniffing": sniff}));
        inbounds.push(json!({"tag": "http", "listen": p.listen, "port": p.http, "protocol": "http", "sniffing": sniff}));
    }
    let dns = plan.dns.config(&plan.sub_dns);
    Ok(json!({
        // Info carries the failed direct dials that autorouting suggestions come from.
        "log": {"loglevel": if plan.default_route.tries_direct() { "info" } else { "warning" }},
        "dns": dns,
        "inbounds": inbounds,
        "outbounds": out.list,
        "routing": {"domainStrategy": "IPIfNonMatch", "domainMatcher": "hybrid", "rules": rules},
        "observatory": {"subjectSelector": ["proxy"], "probeUrl": PROBE_URL, "probeInterval": "5s"},
        "stats": {},
        "policy": {"system": {"statsOutboundUplink": true, "statsOutboundDownlink": true}},
        "metrics": {"tag": "metrics", "listen": format!("127.0.0.1:{}", ports.metrics)},
    }))
}

/// The TUN inbound. Windows: the core sets the adapter's addresses, routes and DNS itself; macOS: the helper opens the
/// utun and sets them. Both bind the core's own sockets to the uplink (`autoOutboundsInterface`, filled in by the
/// helper), so its traffic to the servers never loops back into the TUN. `dns` is the system's resolver: set by the
/// core on Windows, read by the helper on macOS.
fn tun_settings(dns: &str) -> Value {
    if cfg!(windows) {
        json!({"name": TUN_NAME, "mtu": 1500, "gateway": TUN_ADDRS, "dns": [dns], "autoSystemRoutingTable": TUN_ROUTES})
    } else if cfg!(target_os = "macos") {
        json!({"name": TUN_NAME, "mtu": 1500, "dns": [dns]})
    } else {
        json!({"name": TUN_NAME, "mtu": 1500})
    }
}

/// `--tun-selftest`: a TUN that sends everything direct, to check routing, DNS and teardown on a real machine (CI).
#[cfg(not(target_os = "linux"))]
pub fn selftest_config(metrics: u16) -> Value {
    json!({
        "log": {"loglevel": "info"},
        "dns": {"servers": [TUN_DNS], "tag": "dns-internal"},
        "inbounds": [{"tag": "tun", "port": 0, "protocol": "tun", "settings": tun_settings(TUN_DNS), "sniffing": {"enabled": true, "destOverride": ["http", "tls"]}}],
        "outbounds": [{"tag": "direct", "protocol": "freedom"}, {"tag": "dns-out", "protocol": "dns"}],
        "routing": {"rules": [{"type": "field", "inboundTag": ["tun"], "port": "53", "outboundTag": "dns-out"}]},
        "stats": {},
        "policy": {"system": {"statsOutboundUplink": true, "statsOutboundDownlink": true}},
        "metrics": {"tag": "metrics", "listen": format!("127.0.0.1:{metrics}")},
    })
}

const PING_PASS: &str = "ping";

/// Password of the running core's `bypass-in`, new every launch, so other programs cannot use it to leave past the
/// TUN.
fn bypass_pass() -> &'static str {
    static PASS: LazyLock<String> = LazyLock::new(|| {
        let mut bytes = [0u8; 16];
        getrandom::getrandom(&mut bytes).expect("system randomness");
        bytes.iter().map(|b| format!("{b:02x}")).collect()
    });
    &PASS
}

/// `ping-in` user for one route over one transport: `ee-1-Hy2`, through a first hop `de-2>ee-1-Hy2`.
fn ping_user(r: Route, p: Protocol) -> &'static str {
    let exit = r.exit.id;
    crate::data::intern(&match r.entry {
        Some(e) => format!("{}>{exit}-{p:?}", e.id),
        None => format!("{exit}-{p:?}"),
    })
}

/// A `ping-in` user and its outbound for every transport of every route, so the latency is the one a connection
/// there would have.
fn ping_routes(out: &mut Outbounds, routes: &[Route]) -> Vec<(&'static str, String)> {
    let mut routed = vec![];
    for r in routes {
        for p in ping_protocols(*r, out.protocol) {
            if let Some(tag) = out.route(r.exit, r.entry, p) {
                routed.push((ping_user(*r, p), tag));
            }
        }
    }
    routed
}

/// Transports a route is measured over, the one a connection would use first; none when the first hop cannot carry
/// another.
fn ping_protocols(r: Route, protocol: Protocol) -> Vec<Protocol> {
    if r.entry.is_some_and(|e| e.id != r.exit.id && !e.carries(protocol)) {
        return vec![];
    }
    let mut list: Vec<Protocol> = vec![];
    for p in r.exit.variant(protocol).map(|(p, _)| p).into_iter().chain(r.exit.variants.iter().map(|(p, _)| *p)) {
        if !list.contains(&p) {
            list.push(p);
        }
    }
    list
}

/// The route's `ping-in` users, the transport a connection would use first.
fn ping_users(r: Route, protocol: Protocol) -> Vec<&'static str> {
    ping_protocols(r, protocol).into_iter().map(|p| ping_user(r, p)).collect()
}

/// The `ping-in` inbound (one proxy user per server and transport) and the rules sending each user out through its
/// route only.
fn ping_in(routed: &[(&'static str, String)], port: u16) -> (Value, Vec<Value>) {
    let accounts: Vec<Value> = routed.iter().map(|(id, _)| json!({"user": id, "pass": PING_PASS})).collect();
    let mut rules: Vec<Value> = routed.iter().map(|(id, tag)| field(json!({"inboundTag": ["ping-in"], "user": [id]}), tag)).collect();
    rules.push(field(json!({"inboundTag": ["ping-in"]}), "block"));
    (json!({"tag": "ping-in", "listen": "127.0.0.1", "port": port, "protocol": "http", "settings": {"accounts": accounts}}), rules)
}

/// One-off core that only measures routes. Beside a TUN its first hops leave through the running core's `bypass-in`
/// (`bypass`: that port), which sends them out directly.
pub fn probe_config(routes: &[Route], protocol: Protocol, ping: u16, bypass: Option<u16>) -> Value {
    let mut out = Outbounds { list: vec![], protocol };
    let routed = ping_routes(&mut out, routes);
    let (inbound, rules) = ping_in(&routed, ping);
    if let Some(port) = bypass {
        // Chained outbounds dial through their hop, which dials through the bypass.
        out.list = out.list.into_iter().map(|o| if o["streamSettings"]["sockopt"]["dialerProxy"].is_string() { o } else { with_sockopt(o, "dialerProxy", json!("bypass")) }).collect();
        let server = json!({"address": "127.0.0.1", "port": port, "users": [{"user": "bypass", "pass": bypass_pass()}]});
        out.list.push(json!({"tag": "bypass", "protocol": "socks", "settings": {"servers": [server]}}));
    }
    out.list.push(json!({"tag": "block", "protocol": "blackhole"}));
    json!({"log": {"loglevel": "error"}, "inbounds": [inbound], "outbounds": out.list, "routing": {"rules": rules}})
}

#[derive(Default, Debug)]
pub struct Metrics {
    /// Bytes through the tunnel (every outbound except direct/block/dns).
    pub down: u64,
    pub up: u64,
    /// Probe round trip by outbound tag; `None` when the last probe failed.
    pub delays: HashMap<String, Option<u32>>,
}

pub fn metrics(port: u16) -> Option<Metrics> {
    let v: Value = ureq::get(&format!("http://127.0.0.1:{port}/debug/vars")).timeout(Duration::from_secs(2)).call().ok()?.into_json().ok()?;
    let mut m = Metrics::default();
    if let Some(out) = v["stats"]["outbound"].as_object() {
        for (tag, c) in out.iter().filter(|(t, _)| !matches!(t.as_str(), "direct" | "block" | "dns-out" | "dns-tls")) {
            // Chained hops count the same bytes again.
            if tag == "entry" || tag.starts_with("h-") {
                continue;
            }
            m.down += c["downlink"].as_u64().unwrap_or(0);
            m.up += c["uplink"].as_u64().unwrap_or(0);
        }
    }
    if let Some(obs) = v["observatory"].as_object() {
        for (tag, s) in obs {
            let alive = s["alive"].as_bool().unwrap_or(false);
            m.delays.insert(tag.clone(), alive.then(|| s["delay"].as_u64().unwrap_or(0) as u32));
        }
    }
    Some(m)
}

pub fn write_config(path: &PathBuf, config: &Value) -> Result<(), String> {
    crate::store::write(path, &serde_json::to_vec(config).unwrap(), true).map_err(|e| t!("xray.error.cannot_write_config", error = e))
}

/// Latest core log lines, kept for error messages, and lines handed to whoever watches for failures.
#[derive(Clone, Default)]
pub struct Log {
    tail: Arc<Mutex<Vec<String>>>,
    fresh: Arc<Mutex<Vec<String>>>,
}

impl Log {
    pub fn follow(&self, stream: impl std::io::Read + Send + 'static) {
        let log = self.clone();
        std::thread::spawn(move || {
            for line in BufReader::new(stream).lines().map_while(Result::ok) {
                log.push(line);
            }
        });
    }

    pub fn push(&self, line: String) {
        let mut tail = self.tail.lock().unwrap();
        tail.push(line.clone());
        if tail.len() > 200 {
            tail.remove(0);
        }
        drop(tail);
        let mut fresh = self.fresh.lock().unwrap();
        if fresh.len() < 2000 {
            fresh.push(line);
        }
    }

    pub fn lines(&self) -> Vec<String> {
        self.tail.lock().unwrap().clone()
    }

    pub fn take(&self) -> Vec<String> {
        std::mem::take(&mut *self.fresh.lock().unwrap())
    }

    /// The most telling recent error, without the timestamp.
    pub fn last_error(&self) -> Option<String> {
        let tail = self.tail.lock().unwrap();
        let line = tail
            .iter()
            .rev()
            .find(|l| l.contains("[Error]") || l.contains("Failed to start") || l.contains("panic:"))
            .or_else(|| tail.iter().rev().find(|l| l.contains("[Warning]")))?;
        let text = line.split_once("] ").map(|(_, t)| t).unwrap_or(line);
        Some(text.chars().take(160).collect())
    }
}

pub struct Core {
    /// Proxy and system-proxy modes: the core itself.
    child: Option<Child>,
    /// TUN mode: the privileged helper running the core; parked (idle, no routing) when the core stops.
    helper: Option<crate::helper::Link>,
    pub ports: Ports,
    /// Started in TUN mode.
    pub tun: bool,
    proxy: LocalProxy,
    /// The system proxy points at this core until this is dropped.
    system_proxy: Option<crate::sysproxy::Active>,
    pub log: Log,
    path: PathBuf,
}

impl Core {
    /// Start and wait until it serves, writing its output to `log`; TUN mode may wait for the administrator's password.
    pub fn start(plan: &Plan, log: Log) -> Result<Core, String> {
        let xray = xray_path().ok_or(t!("xray.error.core_missing"))?;
        let ports = Ports { probe: free_port(), metrics: free_port(), ping: free_port(), bypass: free_port() };
        let path = crate::store::runtime_dir().join("core.json");
        let config = config(plan, ports)?;
        let assets = crate::geo::ensure(&config);
        if plan.tun {
            let helper = crate::helper::Link::open(&xray, &path, &config, plan.kill_switch, &assets, &log)?;
            return Ok(Core { child: None, helper: Some(helper), ports, tun: true, proxy: plan.proxy.clone(), system_proxy: None, log, path });
        }
        write_config(&path, &config)?;
        let mut cmd = Command::new(&xray);
        cmd.args(["run", "-c"]).arg(&path).env("XRAY_LOCATION_ASSET", &assets).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
        let mut child = crate::os::spawn_core(&mut cmd).map_err(|e| t!("xray.error.cannot_start_core", error = e))?;
        // The core logs to stdout; stderr carries Go panics.
        log.follow(child.stdout.take().unwrap());
        log.follow(child.stderr.take().unwrap());
        let mut core = Core { child: Some(child), helper: None, ports, tun: false, proxy: plan.proxy.clone(), system_proxy: None, log, path };
        core.wait_serving(Duration::from_secs(10))?;
        if plan.system_proxy {
            let p = &plan.proxy;
            core.system_proxy = Some(crate::sysproxy::set(p.host(), p.http, p.socks).map_err(|e| t!("xray.error.cannot_set_system_proxy", error = e))?);
        }
        Ok(core)
    }

    fn wait_serving(&mut self, limit: Duration) -> Result<(), String> {
        let start = Instant::now();
        let addr = SocketAddr::from(([127, 0, 0, 1], self.ports.metrics));
        while start.elapsed() < limit {
            if let Some(Ok(Some(status))) = self.child.as_mut().map(|c| c.try_wait()) {
                return Err(self.log.last_error().unwrap_or_else(|| t!("xray.error.core_stopped", status = status)));
            }
            if TcpStream::connect_timeout(&addr, Duration::from_millis(200)).is_ok() {
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        Err(t!("xray.error.did_not_start").into())
    }

    /// Apply a new plan: the helper restarts the core under the same routing; otherwise the core is restarted.
    pub fn reload(&mut self, plan: &Plan) -> Result<(), String> {
        if plan.tun != self.tun || plan.system_proxy != self.system_proxy.is_some() || (!plan.tun && plan.proxy != self.proxy) {
            return Err(t!("xray.error.mode_changed").into());
        }
        let config = config(plan, self.ports)?;
        if let Some(helper) = self.helper.as_mut() {
            // The helper has the directory since it started; the files may only be needed now.
            crate::geo::ensure(&config);
            helper.reload(&self.path, &config)?;
            return Ok(());
        }
        self.stop_child();
        // The system proxy stays in place for the core that replaces this one.
        let proxy = self.system_proxy.take();
        let mut fresh = Core::start(&Plan { system_proxy: false, ..plan.clone() }, self.log.clone())?;
        fresh.system_proxy = proxy;
        std::mem::swap(self, &mut fresh);
        Ok(())
    }

    /// What latency tests use while it runs.
    pub fn running(&self) -> Running {
        Running { ping: self.ports.ping, bypass: self.tun.then_some(self.ports.bypass) }
    }

    pub fn set_kill_switch(&mut self, on: bool) {
        if let Some(helper) = self.helper.as_mut() {
            let _ = helper.send(if on { "kill 1" } else { "kill 0" });
        }
    }

    /// Still running? In TUN mode the helper outlives a crashed core and reports it.
    pub fn alive(&mut self) -> bool {
        match (self.helper.as_mut(), self.child.as_mut()) {
            (Some(helper), _) => helper.alive(),
            (None, Some(child)) => !matches!(child.try_wait(), Ok(Some(_))),
            (None, None) => false,
        }
    }

    pub fn stop(mut self) {
        self.shutdown();
    }

    fn stop_child(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
            crate::os::reaped(&child);
        }
    }

    fn shutdown(&mut self) {
        // The system proxy first, so apps never point at a core that is gone.
        self.system_proxy = None;
        if let Some(helper) = self.helper.take() {
            helper.park();
        }
        self.stop_child();
        let _ = std::fs::remove_file(&self.path);
    }
}

impl Drop for Core {
    /// Also when the core died on its own: the config holds server credentials.
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// Exit address through the tunnel itself (the `probe-in` listener always goes through `proxy`).
pub fn exit_ip(probe: u16) -> Option<String> {
    // Socket timeouts also bound the proxy's CONNECT handshake, which the overall timeout does not.
    let agent = ureq::AgentBuilder::new()
        .proxy(ureq::Proxy::new(format!("http://127.0.0.1:{probe}")).ok()?)
        .timeout(Duration::from_secs(15))
        .timeout_read(Duration::from_secs(10))
        .timeout_write(Duration::from_secs(10))
        .build();
    let v: Value = agent.get("https://stat.ripe.net/data/whats-my-ip/data.json").call().ok()?.into_json().ok()?;
    v["data"]["ip"].as_str().map(str::to_owned)
}

/// Through the tunnel: can `host:443` be reached? (Confirms a suggestion before showing it.)
pub fn reachable(probe: u16, host: &str) -> bool {
    let Ok(mut s) = TcpStream::connect_timeout(&SocketAddr::from(([127, 0, 0, 1], probe)), Duration::from_secs(2)) else { return false };
    let _ = s.set_read_timeout(Some(Duration::from_secs(10)));
    if write!(s, "CONNECT {host}:443 HTTP/1.1\r\nHost: {host}:443\r\n\r\n").is_err() {
        return false;
    }
    let mut line = String::new();
    BufReader::new(s).read_line(&mut line).is_ok() && line.split_whitespace().nth(1) == Some("200")
}

/// Round trip of one probe request through `id`'s server, from a core's `ping-in`: the proxy protocol's own handshake
/// with the server, then the server fetching `target`. `None` when it does not answer within `PING_LIMIT`.
fn ping_one(port: u16, id: &str, target: &str) -> Option<u32> {
    use base64::Engine;
    let start = Instant::now();
    let mut s = TcpStream::connect_timeout(&SocketAddr::from(([127, 0, 0, 1], port)), Duration::from_secs(1)).ok()?;
    s.set_read_timeout(Some(PING_LIMIT)).ok()?;
    s.set_write_timeout(Some(PING_LIMIT)).ok()?;
    let auth = base64::engine::general_purpose::STANDARD.encode(format!("{id}:{PING_PASS}"));
    let host = target.rsplit_once(':').map_or(target, |(h, _)| h);
    write!(s, "CONNECT {target} HTTP/1.1\r\nHost: {target}\r\nProxy-Authorization: Basic {auth}\r\n\r\nGET /generate_204 HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n").ok()?;
    let mut lines = BufReader::new(s).lines();
    // The core's `200 Connection established` and its headers, then the target's own status line.
    if !lines.next()?.ok()?.contains(" 200") {
        return None;
    }
    while !lines.next()?.ok()?.is_empty() {}
    let answered = lines.next()?.ok()?.starts_with("HTTP/");
    let ms = start.elapsed();
    (answered && ms < PING_LIMIT).then(|| (ms.as_millis() as u32).max(1))
}

/// A second attempt starts if the first has not answered by then, so one lost packet is not a timeout. Each
/// attempt reports its own round trip.
fn ping_server(port: u16, id: &'static str, target: &'static str) -> Option<u32> {
    const HEDGE: Duration = Duration::from_millis(1500);
    let start = Instant::now();
    let (tx, rx) = std::sync::mpsc::channel();
    let attempt = |tx: std::sync::mpsc::Sender<Option<u32>>| std::thread::spawn(move || tx.send(ping_one(port, id, target)));
    attempt(tx.clone());
    match rx.recv_timeout(HEDGE) {
        Ok(Some(ms)) => return Some(ms),
        Ok(None) => {
            attempt(tx);
            return rx.recv_timeout(PING_LIMIT).ok().flatten();
        }
        Err(_) => attempt(tx),
    };
    let deadline = start + HEDGE + PING_LIMIT;
    for _ in 0..2 {
        if let Some(ms) = rx.recv_timeout(deadline.saturating_duration_since(Instant::now())).ok()? {
            return Some(ms);
        }
    }
    None
}

/// Every transport of a server at once: the first one's round trip when it answers, else the fastest other's, so a
/// server is not offline just because the chosen transport is blocked to it. Also whether the first one answered.
fn ping_any(port: u16, users: &[&'static str], target: &'static str) -> (Option<u32>, bool) {
    let (tx, rx) = std::sync::mpsc::channel();
    for (i, user) in users.iter().copied().enumerate() {
        let tx = tx.clone();
        std::thread::spawn(move || tx.send((i, ping_server(port, user, target))));
    }
    drop(tx);
    let mut others = vec![];
    for (i, ms) in rx {
        match (i, ms) {
            (0, Some(_)) => return (ms, true),
            (_, Some(ms)) => others.push(ms),
            _ => {}
        }
    }
    (others.into_iter().min(), false)
}

/// The running core, for latency tests: its `ping-in` measures every server directly (Hysteria2 included); beside a
/// TUN the throwaway core's first hops leave through its `bypass-in`.
#[derive(Clone, Copy, PartialEq, Debug)]
pub struct Running {
    pub ping: u16,
    pub bypass: Option<u16>,
}

/// One measured route: its round trip, whether the transport a connection would use first answered, and the running
/// core's `ping-in` port when that core measured it.
#[derive(Clone, Copy)]
pub struct Measured {
    pub route: Route,
    pub ms: Option<u32>,
    pub first: bool,
    pub by: Option<u16>,
}

pub type Pinged = Result<Measured, String>;

/// Latency test of every route at once with a real handshake, each result sent as it comes. Connected, the running
/// core measures the direct ones beside the tunnel (its sockets already bypass the TUN); everything else goes through
/// a throwaway core.
fn ping(routes: Vec<Route>, protocol: Protocol, running: Option<Running>, target: &'static str) -> async_channel::Receiver<Pinged> {
    let (tx, rx) = async_channel::unbounded();
    std::thread::spawn(move || {
        let (served, rest): (Vec<Route>, Vec<Route>) = routes.into_iter().partition(|r| running.is_some() && r.entry.is_none());
        let mut own = None;
        if !rest.is_empty() {
            match probe_core(&rest, protocol, running.and_then(|r| r.bypass)) {
                Ok(started) => own = Some(started),
                Err(e) => {
                    let _ = tx.send_blocking(Err(e));
                }
            }
        }
        let mut jobs: Vec<(u16, Route, bool)> = vec![];
        if let Some(r) = running {
            jobs.extend(served.iter().map(|route| (r.ping, *route, true)));
        }
        if let Some((_, _, port)) = own.as_ref() {
            jobs.extend(rest.iter().map(|route| (*port, *route, false)));
        }
        std::thread::scope(|scope| {
            for (port, route, by_running) in jobs {
                let tx = tx.clone();
                scope.spawn(move || {
                    let users = ping_users(route, protocol);
                    let (ms, first) = if users.is_empty() { (None, false) } else { ping_any(port, &users, target) };
                    tx.send_blocking(Ok(Measured { route, ms, first, by: by_running.then_some(port) }))
                });
            }
        });
        if let Some((mut child, path, _)) = own {
            let _ = child.kill();
            let _ = child.wait();
            crate::os::reaped(&child);
            let _ = std::fs::remove_file(&path);
        }
    });
    rx
}

pub fn measure(routes: Vec<Route>, protocol: Protocol, running: Option<Running>) -> async_channel::Receiver<Pinged> {
    ping(routes, protocol, running, PROBE_TARGET)
}

/// A core with only `ping-in` and the routes' outbounds, serving once its port accepts.
fn probe_core(routes: &[Route], protocol: Protocol, bypass: Option<u16>) -> Result<(Child, PathBuf, u16), String> {
    let xray = xray_path().ok_or(t!("xray.error.core_missing"))?;
    let port = free_port();
    let path = crate::store::runtime_dir().join(format!("probe-{port}.json"));
    write_config(&path, &probe_config(routes, protocol, port, bypass))?;
    let mut cmd = Command::new(xray);
    cmd.args(["run", "-c"]).arg(&path).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    let mut child = crate::os::spawn_core(&mut cmd).map_err(|e| t!("xray.error.cannot_start_latency_test", error = e))?;
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(10) {
        if matches!(child.try_wait(), Ok(Some(_))) {
            break;
        }
        if TcpStream::connect_timeout(&SocketAddr::from(([127, 0, 0, 1], port)), Duration::from_millis(200)).is_ok() {
            return Ok((child, path, port));
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let _ = child.kill();
    let _ = child.wait();
    crate::os::reaped(&child);
    let _ = std::fs::remove_file(&path);
    Err(t!("xray.error.latency_core_did_not_start").into())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn node(id: &'static str, protos: &[Protocol]) -> &'static Server {
        let variants = protos
            .iter()
            .map(|p| {
                let o = match p {
                    Protocol::Hy2 => json!({"protocol": "hysteria", "streamSettings": {"network": "hysteria"}}),
                    Protocol::Grpc => json!({"protocol": "vless", "settings": {"n": id}, "streamSettings": {"network": "grpc"}}),
                    Protocol::Tls => json!({"protocol": "vless", "settings": {"n": id}, "streamSettings": {"network": "tcp"}}),
                    Protocol::Hmc => json!({"protocol": "vless", "settings": {"n": id}, "streamSettings": {"network": "tcp", "finalmask": {"tcp": [{"type": "hmc"}]}}}),
                };
                (*p, o)
            })
            .collect();
        Box::leak(Box::new(Server { id, country: "X", code: "XX", city: "", ip: "", lat: 0., lon: 0., variants, node: "", entries: vec![] }))
    }

    fn plan() -> Plan {
        let a = node("aa-1", &[Protocol::Tls, Protocol::Hy2]);
        let b = node("bb-2", &[Protocol::Grpc]);
        Plan {
            exit: a,
            entry: None,
            cascades: HashMap::new(),
            protocol: Protocol::Tls,
            default_route: RuleMode::Auto,
            tun: false,
            system_proxy: false,
            kill_switch: true,
            proxy: LocalProxy::default(),
            apps: vec![],
            sites: vec![],
            servers: vec![a, b],
            tunnel_rules: Arc::new(vec![json!({"type": "field", "domain": ["domain:blocked.example"], "outboundTag": "proxy"})]),
            base_rules: Arc::new(vec![json!({"type": "field", "protocol": ["bittorrent"], "outboundTag": "direct"})]),
            sub_dns: Arc::new(json!({"servers": ["1.1.1.1"]})),
            dns: Dns::default(),
        }
    }

    /// Every result of a latency test, in arrival order.
    fn probe(servers: &[&'static Server], protocol: Protocol) -> Result<Vec<(&'static str, Option<u32>)>, String> {
        let rx = measure(servers.iter().map(|s| Route::direct(s)).collect(), protocol, None);
        std::iter::from_fn(|| rx.recv_blocking().ok()).map(|r| r.map(|m| (m.route.exit.id, m.ms))).collect()
    }

    fn position(c: &Value, key: &str, value: &str) -> Option<usize> {
        c["routing"]["rules"].as_array().unwrap().iter().position(|r| r[key].as_array().is_some_and(|v| v.iter().any(|x| x == value)))
    }

    fn rule_for<'a>(c: &'a Value, key: &str, value: &str) -> Option<&'a Value> {
        position(c, key, value).map(|i| &c["routing"]["rules"][i])
    }

    #[test]
    fn autoroute_sends_lists_through_the_tunnel_and_the_rest_direct() {
        let c = config(&plan(), Ports { probe: 1, metrics: 2, ping: 3, bypass: 4 }).unwrap();
        let rules = c["routing"]["rules"].as_array().unwrap();
        assert_eq!(rules.last().unwrap()["outboundTag"], "direct");
        assert_eq!(rule_for(&c, "domain", "domain:blocked.example").unwrap()["outboundTag"], "proxy");
        assert_eq!(rule_for(&c, "protocol", "bittorrent").unwrap()["outboundTag"], "direct");
        let tags: Vec<_> = c["outbounds"].as_array().unwrap().iter().map(|o| o["tag"].as_str().unwrap().to_owned()).collect();
        assert_eq!(tags, ["proxy", "p-aa-1", "p-aa-1-Hy2", "p-bb-2-Grpc", "direct", "block"]);
        assert!(c["inbounds"].as_array().unwrap().iter().any(|i| i["port"] == LocalProxy::default().socks));
    }

    #[test]
    fn ping_in_sends_each_user_through_its_own_server_only() {
        let c = config(&plan(), Ports { probe: 1, metrics: 2, ping: 3, bypass: 4 }).unwrap();
        let ping = c["inbounds"].as_array().unwrap().iter().find(|i| i["tag"] == "ping-in").unwrap();
        assert_eq!((ping["port"].as_u64(), ping["listen"].as_str()), (Some(3), Some("127.0.0.1")));
        let users: Vec<_> = ping["settings"]["accounts"].as_array().unwrap().iter().map(|a| a["user"].as_str().unwrap()).collect();
        assert_eq!(users, ["aa-1-Tls", "aa-1-Hy2", "bb-2-Grpc"]);
        let rules = c["routing"]["rules"].as_array().unwrap();
        let to = |user: &str| rule_for(&c, "user", user).map(|r| r["outboundTag"].as_str().unwrap().to_owned());
        assert_eq!(["aa-1-Tls", "aa-1-Hy2", "bb-2-Grpc"].map(to).map(Option::unwrap), ["p-aa-1", "p-aa-1-Hy2", "p-bb-2-Grpc"]);
        let p = plan();
        assert_eq!(ping_users(Route::direct(p.servers[0]), Protocol::Hy2), ["aa-1-Hy2", "aa-1-Tls"], "the chosen transport first");
        assert_eq!(ping_users(Route::direct(p.servers[1]), Protocol::Tls), ["bb-2-Grpc"]);
        let last_ping = rules.iter().rposition(|r| r["inboundTag"][0] == "ping-in").unwrap();
        assert_eq!(rules[last_ping]["outboundTag"], "block", "an unknown user never leaves through another route");
        assert!(last_ping < position(&c, "ip", "10.0.0.0/8").unwrap(), "before the LAN and default rules");
        assert_eq!(c["observatory"]["subjectSelector"], json!(["proxy"]));

        let p = plan();
        let direct: Vec<Route> = p.servers.iter().map(|s| Route::direct(s)).collect();
        let probe = probe_config(&direct, Protocol::Tls, 4, None);
        assert_eq!(probe["inbounds"][0]["port"], 4);
        assert_eq!(rule_for(&probe, "user", "bb-2-Grpc").unwrap()["outboundTag"], "p-bb-2-Grpc");
        let tags: Vec<_> = probe["outbounds"].as_array().unwrap().iter().map(|o| o["tag"].as_str().unwrap()).collect();
        assert_eq!(tags, ["p-aa-1", "p-aa-1-Hy2", "p-bb-2-Grpc", "block"]);
    }

    /// The running core measures every server directly, a chosen first hop or not; routes through first hops go to a
    /// throwaway core, whose hops leave through the running core's `bypass-in` beside a TUN.
    #[test]
    fn routes_through_a_first_hop_are_measured_by_a_throwaway_core() {
        let mut p = plan();
        let (a, b) = (p.servers[0], p.servers[1]);
        p.entry = Some(b);
        let c = config(&p, Ports { probe: 1, metrics: 2, ping: 3, bypass: 4 }).unwrap();
        let to = |user: &str| rule_for(&c, "user", user).map(|r| r["outboundTag"].as_str().unwrap().to_owned());
        assert_eq!((to("aa-1-Tls").as_deref(), to("aa-1-Hy2").as_deref()), (Some("p-aa-1"), Some("p-aa-1-Hy2")), "straight to the server");
        assert!(c["inbounds"].as_array().unwrap().iter().all(|i| i["tag"] != "bypass-in"), "no bypass without a TUN");

        let through = Route::through(b, a);
        assert_eq!(ping_users(through, Protocol::Hy2), ["bb-2>aa-1-Hy2", "bb-2>aa-1-Tls"], "Hysteria2 runs inside the hop");
        let hy2_only = node("hy-3", &[Protocol::Hy2]);
        assert!(ping_users(Route::through(hy2_only, a), Protocol::Tls).is_empty(), "Hysteria2 cannot carry a hop");
        let probe = probe_config(&[through, Route::direct(b)], Protocol::Tls, 4, None);
        let rule = |user: &str| rule_for(&probe, "user", user).unwrap()["outboundTag"].as_str().unwrap().to_owned();
        assert_eq!((rule("bb-2>aa-1-Tls"), rule("bb-2>aa-1-Hy2"), rule("bb-2-Grpc")), ("c-bb-2-aa-1".into(), "c-bb-2-aa-1-Hy2".into(), "p-bb-2-Grpc".into()));
        let out = |c: &Value, tag: &str| c["outbounds"].as_array().unwrap().iter().find(|o| o["tag"] == tag).cloned().unwrap();
        assert_eq!(out(&probe, "c-bb-2-aa-1-Hy2")["streamSettings"]["sockopt"]["dialerProxy"], "h-bb-2-Grpc");

        let probe = probe_config(&[through, Route::direct(b)], Protocol::Tls, 4, Some(9));
        assert_eq!(out(&probe, "h-bb-2-Grpc")["streamSettings"]["sockopt"]["dialerProxy"], "bypass", "the hop leaves past the TUN");
        assert_eq!(out(&probe, "p-bb-2-Grpc")["streamSettings"]["sockopt"]["dialerProxy"], "bypass");
        assert_eq!(out(&probe, "c-bb-2-aa-1")["streamSettings"]["sockopt"]["dialerProxy"], "h-bb-2-Grpc", "the exit stays inside its hop");
        let bypass = out(&probe, "bypass");
        assert_eq!((bypass["protocol"].as_str(), bypass["settings"]["servers"][0]["port"].as_u64()), (Some("socks"), Some(9)));

        p.tun = true;
        let c = config(&p, Ports { probe: 1, metrics: 2, ping: 3, bypass: 4 }).unwrap();
        let inbound = c["inbounds"].as_array().unwrap().iter().find(|i| i["tag"] == "bypass-in").unwrap().clone();
        assert_eq!((inbound["listen"].as_str(), inbound["port"].as_u64(), inbound["settings"]["auth"].as_str()), (Some("127.0.0.1"), Some(4), Some("password")));
        assert_eq!(inbound["settings"]["accounts"][0]["pass"], bypass["settings"]["servers"][0]["users"][0]["pass"], "the same secret on both sides");
        assert_eq!(rule_for(&c, "inboundTag", "bypass-in").unwrap()["outboundTag"], "direct");
    }

    #[test]
    fn cascade_routes_differ_by_transport() {
        let a = node("aa-1", &[Protocol::Tls, Protocol::Grpc]);
        let e = node("ee-1", &[Protocol::Tls]);
        let mut out = Outbounds { list: vec![], protocol: Protocol::Tls };
        let tls = out.route(a, Some(e), Protocol::Tls).unwrap();
        let grpc = out.route(a, Some(e), Protocol::Grpc).unwrap();
        assert_eq!((tls.as_str(), grpc.as_str()), ("c-ee-1-aa-1", "c-ee-1-aa-1-Grpc"));
        let network = |tag: &str| out.list.iter().find(|o| o["tag"] == tag).unwrap()["streamSettings"]["network"].clone();
        assert_eq!((network(&tls), network(&grpc)), (json!("tcp"), json!("grpc")));
    }

    const UUID: &str = "5783a3e7-e373-51cd-8642-c83782b807c5";

    /// A server reached over VLESS on plain TCP at `port`.
    fn local(id: &'static str, port: u16) -> &'static Server {
        let user = json!({"id": UUID, "encryption": "none"});
        let o = json!({"protocol": "vless", "settings": {"vnext": [{"address": "127.0.0.1", "port": port, "users": [user]}]}, "streamSettings": {"network": "tcp"}});
        Box::leak(Box::new(Server { id, country: "X", code: "XX", city: "", ip: "", lat: 0., lon: 0., variants: vec![(Protocol::Tls, o)], node: "", entries: vec![] }))
    }

    /// A VLESS server core on this machine and a target answering 204 (loopback allowed), for latency tests offline.
    struct Fixture(Child);

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    fn fixture(xray: &PathBuf) -> (Fixture, u16, &'static str) {
        let port = free_port();
        let path = std::env::temp_dir().join(format!("hitori-server-{port}.json"));
        let inbound = json!({"listen": "127.0.0.1", "port": port, "protocol": "vless", "settings": {"clients": [{"id": UUID}], "decryption": "none"}, "streamSettings": {"network": "tcp"}});
        let freedom = json!({"protocol": "freedom", "settings": {"finalRules": [{"action": "allow", "ip": ["127.0.0.1/32"]}]}});
        let server = json!({"log": {"loglevel": "error"}, "inbounds": [inbound], "outbounds": [freedom]});
        crate::store::write(&path, &serde_json::to_vec(&server).unwrap(), true).unwrap();
        let child = Fixture(Command::new(xray).args(["run", "-c"]).arg(&path).stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap());
        let target = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr: &'static str = Box::leak(target.local_addr().unwrap().to_string().into_boxed_str());
        std::thread::spawn(move || {
            for mut s in target.incoming().map_while(Result::ok) {
                let mut buf = [0; 1024];
                let _ = std::io::Read::read(&mut s, &mut buf);
                let _ = s.write_all(b"HTTP/1.1 204 No Content\r\nContent-Length: 0\r\n\r\n");
            }
        });
        let start = Instant::now();
        while TcpStream::connect(SocketAddr::from(([127, 0, 0, 1], port))).is_err() && start.elapsed() < Duration::from_secs(10) {
            std::thread::sleep(Duration::from_millis(50));
        }
        let _ = std::fs::remove_file(&path);
        (child, port, addr)
    }

    /// Results by route: `exit`, or `entry>exit` through a first hop.
    fn results(rx: async_channel::Receiver<Pinged>) -> HashMap<String, Option<u32>> {
        let name = |r: Route| r.entry.map_or(r.exit.id.to_owned(), |e| format!("{}>{}", e.id, r.exit.id));
        std::iter::from_fn(|| rx.recv_blocking().ok()).map(|r| r.map(|m| (name(m.route), m.ms)).unwrap()).collect()
    }

    fn direct(servers: &[&'static Server]) -> Vec<Route> {
        servers.iter().map(|s| Route::direct(s)).collect()
    }

    /// Real handshakes with a local server: disconnected through a throwaway core, connected through the running one.
    #[test]
    fn latency_test_through_real_cores() {
        let Some(xray) = xray_path() else { return eprintln!("skipped: no Xray core (scripts/fetch-xray.sh)") };
        let (_server, port, target) = fixture(&xray);
        let (up, down) = (local("up-1", port), local("down-2", free_port()));
        let other = local("other-3", port);
        let dead = local("other-3", free_port()).variants[0].1.clone();
        let other: &'static Server = Box::leak(Box::new(Server { variants: vec![(Protocol::Tls, dead), (Protocol::Grpc, other.variants[0].1.clone())], ..other.clone() }));
        let got = results(ping(direct(&[up, down, other]), Protocol::Tls, None, target));
        assert!(got["up-1"].is_some_and(|ms| ms < 5000), "{got:?}");
        assert_eq!(got["down-2"], None, "a dead server is a timeout, not another route");
        assert!(got["other-3"].is_some(), "another transport answers for a blocked one: {got:?}");
        // Through a first hop the exit's tunnel runs inside the hop's: a live hop answers, a dead one times out.
        let (live, dead) = (local("entry-4", port), local("entry-5", free_port()));
        let got = results(ping(vec![Route::through(live, up), Route::direct(live)], Protocol::Tls, None, target));
        assert!(got["entry-4>up-1"].is_some() && got["entry-4"].is_some(), "{got:?}");
        let got = results(ping(vec![Route::through(dead, up), Route::through(live, down)], Protocol::Tls, None, target));
        assert_eq!((got["entry-5>up-1"], got["entry-4>down-2"]), (None, None), "a dead hop, a dead exit: {got:?}");
        // Beside a TUN the hop leaves through the running core's bypass listener (SOCKS with its password).
        let bypass = free_port();
        let account = json!({"user": "bypass", "pass": bypass_pass()});
        let inbound = json!({"tag": "bypass-in", "listen": "127.0.0.1", "port": bypass, "protocol": "socks", "settings": {"auth": "password", "accounts": [account], "udp": true}});
        let freedom = json!({"protocol": "freedom", "settings": {"finalRules": [{"action": "allow", "ip": ["127.0.0.1/32"]}]}});
        let path = std::env::temp_dir().join(format!("hitori-bypass-{bypass}.json"));
        crate::store::write(&path, &serde_json::to_vec(&json!({"log": {"loglevel": "error"}, "inbounds": [inbound], "outbounds": [freedom]})).unwrap(), true).unwrap();
        let _running = Fixture(Command::new(&xray).args(["run", "-c"]).arg(&path).stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap());
        let start = Instant::now();
        while TcpStream::connect(SocketAddr::from(([127, 0, 0, 1], bypass))).is_err() && start.elapsed() < Duration::from_secs(10) {
            std::thread::sleep(Duration::from_millis(50));
        }
        let _ = std::fs::remove_file(&path);
        let beside = |port| Some(Running { ping: free_port(), bypass: Some(port) });
        let got = results(ping(vec![Route::through(live, up)], Protocol::Tls, beside(bypass), target));
        assert!(got["entry-4>up-1"].is_some(), "hop through the bypass: {got:?}");
        let got = results(ping(vec![Route::through(live, up)], Protocol::Tls, beside(free_port()), target));
        assert_eq!(got["entry-4>up-1"], None, "it really goes through the bypass");
        assert!(!std::fs::read_dir(crate::store::runtime_dir()).unwrap().flatten().any(|e| e.file_name().to_string_lossy().starts_with("probe-")), "throwaway config removed");

        let socks = LocalProxy::default().socks;
        if TcpListener::bind(("127.0.0.1", socks)).is_err() {
            return eprintln!("skipped the connected half: port {socks} is in use");
        }
        let mut p = plan();
        (p.exit, p.servers, p.default_route) = (up, vec![up, down], RuleMode::Vpn);
        assert!(!p.tun, "proxy mode: never the system-wide helper in tests");
        let mut core = Core::start(&p, Log::default()).unwrap();
        let through = |core: &Core| {
            let proxy = ureq::Proxy::new(format!("http://127.0.0.1:{}", core.ports.probe)).unwrap();
            ureq::AgentBuilder::new().proxy(proxy).timeout(Duration::from_secs(5)).build().get(&format!("http://{target}/")).call().map(|r| r.status())
        };
        assert_eq!(through(&core).ok(), Some(204));
        let rx = ping(direct(&[up, down]), Protocol::Tls, Some(core.running()), target);
        let by: Vec<_> = std::iter::from_fn(|| rx.recv_blocking().ok()).map(|r| r.unwrap()).collect();
        assert!(by.iter().all(|m| m.by == Some(core.ports.ping)), "direct routes through the running core");
        let got: HashMap<_, _> = by.iter().map(|m| (m.route.exit.id, m.ms)).collect();
        assert!(got["up-1"].is_some() && got["down-2"].is_none(), "{got:?}");
        let got = results(ping(vec![Route::through(live, up)], Protocol::Tls, Some(core.running()), target));
        assert!(got["entry-4>up-1"].is_some(), "connected without a TUN, chained routes go straight out: {got:?}");
        assert_eq!(ping_one(core.ports.ping, "nobody", target), None, "unknown users are refused");
        assert!(core.alive());
        assert_eq!(through(&core).ok(), Some(204), "the tunnel still works after the test");
        core.stop();
    }


    /// An HMC server core like the panel's (VLESS, TLS, `hmc` mask, no flow) and its client outbound as the subscription has it.
    fn hmc_fixture(xray: &PathBuf) -> (Fixture, Value) {
        let port = free_port();
        let dir = std::env::temp_dir().join(format!("hitori-hmc-{port}"));
        std::fs::create_dir_all(&dir).unwrap();
        let cert = dir.join("c");
        assert!(Command::new(xray).args(["tls", "cert", "--domain", "localhost", "--file"]).arg(&cert).output().unwrap().status.success());
        let hash = String::from_utf8(Command::new(xray).args(["tls", "hash", "--cert"]).arg(dir.join("c.crt")).output().unwrap().stdout).unwrap();
        let hash = hash.split_whitespace().last().unwrap().to_owned();
        let password = "0123456789abcdef0123456789abcdef-hitori-desktop-test";
        let tls = json!({"certificates": [{"certificateFile": dir.join("c.crt"), "keyFile": dir.join("c.key")}]});
        let inbound = json!({"listen": "127.0.0.1", "port": port, "protocol": "vless", "settings": {"clients": [{"id": UUID}], "decryption": "none"},
            "streamSettings": {"network": "raw", "security": "tls", "tlsSettings": tls, "finalmask": {"tcp": [{"type": "hmc", "settings": {"password": password}}]}}});
        let freedom = json!({"protocol": "freedom", "settings": {"finalRules": [{"action": "allow", "ip": ["127.0.0.1/32"]}]}});
        let path = dir.join("server.json");
        crate::store::write(&path, &serde_json::to_vec(&json!({"log": {"loglevel": "error"}, "inbounds": [inbound], "outbounds": [freedom]})).unwrap(), true).unwrap();
        let child = Fixture(Command::new(xray).args(["run", "-c"]).arg(&path).stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap());
        let start = Instant::now();
        while TcpStream::connect(SocketAddr::from(([127, 0, 0, 1], port))).is_err() && start.elapsed() < Duration::from_secs(10) {
            std::thread::sleep(Duration::from_millis(50));
        }
        let _ = std::fs::remove_dir_all(&dir);
        let user = json!({"id": UUID, "encryption": "none", "flow": ""});
        let outbound = json!({"protocol": "vless", "settings": {"vnext": [{"address": "127.0.0.1", "port": port, "users": [user]}]},
            "mux": {"enabled": true, "concurrency": 8},
            "streamSettings": {"network": "tcp", "security": "tls", "tlsSettings": {"serverName": "localhost", "pinnedPeerCertSha256": hash},
                "finalmask": {"tcp": [{"type": "hmc", "settings": {"hostname": "hypixel.net", "password": password}}]}}});
        (child, outbound)
    }

    /// HMC end to end: the latency test, the tunnel itself, and HMC as the last hop of a cascade.
    #[test]
    fn hmc_through_real_cores() {
        let Some(xray) = xray_path() else { return eprintln!("skipped: no Xray core (scripts/fetch-xray.sh)") };
        let (_server, target) = {
            let (s, _, t) = fixture(&xray);
            (s, t)
        };
        let (_hmc, outbound) = hmc_fixture(&xray);
        let dead = local("de-2", free_port()).variants[0].1.clone();
        let de: &'static Server = Box::leak(Box::new(Server { id: "de-2", country: "X", code: "XX", city: "", ip: "", lat: 0., lon: 0., variants: vec![(Protocol::Tls, dead), (Protocol::Hmc, outbound)], node: "", entries: vec![] }));
        let got = results(ping(direct(&[de]), Protocol::Hmc, None, target));
        assert!(got["de-2"].is_some_and(|ms| ms < 5000), "HMC handshake answers: {got:?}");

        let socks = LocalProxy::default().socks;
        if TcpListener::bind(("127.0.0.1", socks)).is_err() {
            return eprintln!("skipped the connected half: port {socks} is in use");
        }
        let (_entry, entry_port, _) = fixture(&xray);
        let entry = local("aa-1", entry_port);
        for via in [None, Some(entry)] {
            let mut p = plan();
            (p.exit, p.entry, p.servers, p.default_route, p.protocol) = (de, via, vec![de, entry], RuleMode::Vpn, Protocol::Hmc);
            let core = Core::start(&p, Log::default()).unwrap();
            let proxy = ureq::Proxy::new(format!("http://127.0.0.1:{}", core.ports.probe)).unwrap();
            let agent = ureq::AgentBuilder::new().proxy(proxy).timeout(Duration::from_secs(10)).build();
            for _ in 0..3 {
                assert_eq!(agent.get(&format!("http://{target}/")).call().map(|r| r.status()).ok(), Some(204), "through HMC, entry {:?}", via.map(|v| v.id));
            }
            core.stop();
        }
    }

    #[test]
    fn local_proxy_listens_where_and_on_the_ports_chosen() {
        let inbound = |c: &Value, tag: &str| c["inbounds"].as_array().unwrap().iter().find(|i| i["tag"] == tag).cloned().unwrap();
        let c = config(&plan(), Ports { probe: 1, metrics: 2, ping: 3, bypass: 4 }).unwrap();
        let (socks, http) = (inbound(&c, "socks"), inbound(&c, "http"));
        assert_eq!((socks["listen"].as_str(), socks["port"].as_u64()), (Some("127.0.0.1"), Some(10808)));
        assert_eq!((http["listen"].as_str(), http["port"].as_u64()), (Some("127.0.0.1"), Some(10809)));

        let mut p = plan();
        p.proxy = LocalProxy { listen: "192.168.0.10".into(), socks: 1080, http: 8080 };
        let c = config(&p, Ports { probe: 1, metrics: 2, ping: 3, bypass: 4 }).unwrap();
        let (socks, http) = (inbound(&c, "socks"), inbound(&c, "http"));
        assert_eq!((socks["listen"].as_str(), socks["port"].as_u64()), (Some("192.168.0.10"), Some(1080)));
        assert_eq!((http["listen"].as_str(), http["port"].as_u64()), (Some("192.168.0.10"), Some(8080)));
        assert_eq!(inbound(&c, "probe-in")["listen"], "127.0.0.1", "internal listeners stay on loopback");
        assert_eq!(p.proxy.host(), "192.168.0.10");

        p.proxy.listen = "0.0.0.0".into();
        assert_eq!(inbound(&config(&p, Ports { probe: 1, metrics: 2, ping: 3, bypass: 4 }).unwrap(), "socks")["listen"], "0.0.0.0");
        assert_eq!(p.proxy.host(), "127.0.0.1", "the system proxy uses loopback");

        p.proxy.http = 1080;
        assert!(config(&p, Ports { probe: 1, metrics: 2, ping: 3, bypass: 4 }).unwrap_err().contains("different ports"));
        p.proxy = LocalProxy { socks: 0, ..LocalProxy::default() };
        assert!(config(&p, Ports { probe: 1, metrics: 2, ping: 3, bypass: 4 }).is_err());
        p.proxy = LocalProxy { listen: "lan".into(), ..LocalProxy::default() };
        assert!(config(&p, Ports { probe: 1, metrics: 2, ping: 3, bypass: 4 }).is_err());
        p.tun = true;
        assert!(config(&p, Ports { probe: 1, metrics: 2, ping: 3, bypass: 4 }).is_ok(), "TUN mode has no proxy listeners");
    }

    #[test]
    fn dns_choice_sets_servers_route_and_tun_resolver() {
        let with = |dns: Dns| {
            let mut p = plan();
            p.dns = dns;
            config(&p, Ports { probe: 1, metrics: 2, ping: 3, bypass: 4 })
        };
        let route = |c: &Value| rule_for(c, "inboundTag", "dns-internal").unwrap()["outboundTag"].clone();
        let outbound = |c: &Value, tag: &str| c["outbounds"].as_array().unwrap().iter().find(|o| o["tag"] == tag).cloned();

        let sub = with(Dns::default()).unwrap();
        assert_eq!(sub["dns"], json!({"servers": ["1.1.1.1"], "tag": "dns-internal"}), "the subscription's, as before");
        assert_eq!(route(&sub), "proxy");
        assert_eq!(rule_for(&sub, "inboundTag", "probe-in").unwrap()["outboundTag"], "proxy");
        assert!(outbound(&sub, "dns-tls").is_none());

        let doh = with(Dns { mode: DnsMode::Https, https: "https://8.8.8.8/dns-query".into(), direct: true, ..Dns::default() }).unwrap();
        assert_eq!(doh["dns"], json!({"servers": ["https://8.8.8.8/dns-query"], "tag": "dns-internal"}));
        assert_eq!(route(&doh), "direct");

        let dot = with(Dns { mode: DnsMode::Tls, tls: "dns.quad9.net".into(), ..Dns::default() }).unwrap();
        assert_eq!(dot["dns"]["servers"], json!(["tcp://dns.quad9.net:853"]));
        assert_eq!(route(&dot), "dns-tls");
        let tls = outbound(&dot, "dns-tls").unwrap();
        assert_eq!((tls["protocol"].as_str(), tls["streamSettings"]["security"].as_str()), (Some("freedom"), Some("tls")));
        assert_eq!(tls["streamSettings"]["tlsSettings"]["serverName"], "dns.quad9.net");
        assert_eq!(tls["streamSettings"]["sockopt"]["dialerProxy"], "proxy", "through the tunnel");

        let v6 = with(Dns { mode: DnsMode::Tls, tls: "tls://[2606:4700:4700::1111]:8853".into(), direct: true, ..Dns::default() }).unwrap();
        assert_eq!(v6["dns"]["servers"], json!(["tcp://[2606:4700:4700::1111]:8853"]));
        assert!(outbound(&v6, "dns-tls").unwrap()["streamSettings"]["sockopt"].is_null(), "direct: no dialer proxy");

        for bad in [Dns { mode: DnsMode::Https, https: "http://1.1.1.1/dns-query".into(), ..Dns::default() }, Dns { mode: DnsMode::Tls, tls: "a b".into(), ..Dns::default() }, Dns { mode: DnsMode::Tls, tls: "1.1.1.1:0".into(), ..Dns::default() }] {
            assert!(with(bad.clone()).is_err(), "{bad:?}");
        }
        assert!(with(Dns { mode: DnsMode::Subscription, https: "junk".into(), ..Dns::default() }).is_ok(), "unused fields are not checked");

        let sub_dns = json!({"servers": [{"address": "https://dns.example/q"}, "77.88.8.8"]});
        assert_eq!(Dns::default().resolver(&sub_dns), "77.88.8.8");
        assert_eq!(Dns::default().resolver(&Value::Null), TUN_DNS);
        assert_eq!(Dns { mode: DnsMode::Https, https: "https://9.9.9.9/dns-query".into(), ..Dns::default() }.resolver(&sub_dns), "9.9.9.9");
        assert_eq!(Dns { mode: DnsMode::Tls, tls: "8.8.8.8:853".into(), ..Dns::default() }.resolver(&sub_dns), "8.8.8.8");
        assert_eq!(Dns { mode: DnsMode::Tls, tls: "dns.google".into(), ..Dns::default() }.resolver(&sub_dns), TUN_DNS);

        let mut p = plan();
        (p.tun, p.dns) = (true, Dns { mode: DnsMode::Https, https: "https://9.9.9.9/dns-query".into(), ..Dns::default() });
        let c = config(&p, Ports { probe: 1, metrics: 2, ping: 3, bypass: 4 }).unwrap();
        assert_eq!(c["routing"]["rules"][0]["outboundTag"], "dns-out", "the system's queries still go to the core");
        let tun = c["inbounds"].as_array().unwrap().iter().find(|i| i["tag"] == "tun").unwrap();
        if cfg!(not(target_os = "linux")) {
            assert_eq!(tun["settings"]["dns"], json!(["9.9.9.9"]));
        }
    }

    /// Every DNS choice passes the real core's own validation.
    #[test]
    fn dns_choices_load_in_the_core() {
        let Some(xray) = xray_path() else { return eprintln!("skipped: no Xray core (scripts/fetch-xray.sh)") };
        let server = local("up-1", 1);
        let choices = [
            Dns::default(),
            Dns { mode: DnsMode::Https, direct: true, ..Dns::default() },
            Dns { mode: DnsMode::Tls, ..Dns::default() },
            Dns { mode: DnsMode::Tls, tls: "dns.google:853".into(), direct: true, ..Dns::default() },
        ];
        for (i, dns) in choices.into_iter().enumerate() {
            for tun in [false, true] {
                let mut p = plan();
                (p.exit, p.servers, p.tun, p.dns) = (server, vec![server], tun, dns.clone());
                let path = std::env::temp_dir().join(format!("hitori-dns-{}-{i}-{tun}.json", std::process::id()));
                crate::store::write(&path, &serde_json::to_vec(&config(&p, Ports { probe: 1, metrics: 2, ping: 3, bypass: 4 }).unwrap()).unwrap(), true).unwrap();
                let out = Command::new(&xray).args(["run", "-test", "-c"]).arg(&path).output().unwrap();
                std::fs::remove_file(&path).unwrap();
                assert!(out.status.success(), "{dns:?} tun={tun}: {}", String::from_utf8_lossy(&out.stdout));
            }
        }
    }

    #[test]
    fn default_route_decides_the_catch_all() {
        let last = |p: &Plan| config(p, Ports { probe: 1, metrics: 2, ping: 3, bypass: 4 }).unwrap()["routing"]["rules"].as_array().unwrap().last().unwrap()["outboundTag"].clone();
        for (mode, out) in [(RuleMode::Vpn, "proxy"), (RuleMode::Direct, "direct"), (RuleMode::Block, "block")] {
            let mut p = plan();
            p.default_route = mode;
            let c = config(&p, Ports { probe: 1, metrics: 2, ping: 3, bypass: 4 }).unwrap();
            assert_eq!(last(&p), out, "{mode:?}");
            assert!(rule_for(&c, "domain", "domain:blocked.example").is_none(), "{mode:?}: lists only for Auto");
            assert_eq!(rule_for(&c, "protocol", "bittorrent").is_some(), mode != RuleMode::Block, "{mode:?}: provider rules");
            assert_eq!(rule_for(&c, "inboundTag", "probe-in").unwrap()["outboundTag"], "proxy", "{mode:?}: probes always tunnelled");
        }
    }

    #[test]
    fn auto_app_under_another_default_gets_its_own_lists() {
        let mut p = plan();
        p.default_route = RuleMode::Vpn;
        p.apps = vec![("steam", AppRule::mode(RuleMode::Auto))];
        let c = config(&p, Ports { probe: 1, metrics: 2, ping: 3, bypass: 4 }).unwrap();
        let rules = c["routing"]["rules"].as_array().unwrap();
        let listed = rules.iter().position(|r| r["process"].as_array().is_some_and(|v| v.iter().any(|x| x == "steam")) && r["domain"].is_array()).unwrap();
        assert_eq!(rules[listed]["outboundTag"], "proxy");
        let rest = rules.iter().position(|r| r["process"].as_array().is_some_and(|v| v.iter().any(|x| x == "steam")) && r["domain"].is_null()).unwrap();
        assert_eq!(rules[rest]["outboundTag"], "direct");
        assert!(listed < rest);
        p.default_route = RuleMode::Auto;
        let c = config(&p, Ports { probe: 1, metrics: 2, ping: 3, bypass: 4 }).unwrap();
        assert!(rule_for(&c, "process", "steam").is_none(), "follows the Auto default without rules");
    }

    /// A planned cascade: the exit's tunnel runs inside the first hop's over the chosen transport, whatever the
    /// backend's nodes relay. Latency tests stay direct.
    #[test]
    fn planned_cascade_is_chained_by_the_app() {
        let mut p = plan();
        let ee: &'static Server = Box::leak(Box::new(Server { node: "EE-1", ..node("ee-1", &[Protocol::Hmc, Protocol::Tls]).clone() }));
        let entry = |proto| crate::data::Entry { protocol: Some(proto), node: "EE-1", address: "ee".into(), port: 443, sni: "via.example".into(), target: String::new(), rtt: Some(Some(9)) };
        let de: &'static Server = Box::leak(Box::new(Server { node: "DE-2", entries: vec![entry(Protocol::Tls)], ..node("de-2", &[Protocol::Tls]).clone() }));
        let us: &'static Server = Box::leak(Box::new(Server { node: "US-4", entries: vec![entry(Protocol::Hmc)], ..node("us-4", &[Protocol::Hmc]).clone() }));
        (p.exit, p.protocol, p.servers) = (de, Protocol::Hmc, vec![ee, de, us]);
        p.cascades = HashMap::from([("de-2", ee), ("us-4", ee)]);
        p.sites = vec![("video.example", AppRule { exit: Some("us-4"), ..AppRule::mode(RuleMode::Vpn) })];
        assert_eq!(p.cascade_entry().map(|e| e.id), Some("ee-1"));
        let c = config(&p, Ports { probe: 1, metrics: 2, ping: 3, bypass: 4 }).unwrap();
        let outs = c["outbounds"].as_array().unwrap();
        let tag = |t: &str| outs.iter().find(|o| o["tag"] == t).cloned();
        assert_eq!(tag("proxy").unwrap()["streamSettings"]["sockopt"]["dialerProxy"], "entry", "TLS-only exit behind an HMC hop");
        assert_eq!(tag("entry").unwrap()["streamSettings"]["finalmask"]["tcp"][0]["type"], "hmc");
        let site = rule_for(&c, "domain", "domain:video.example").unwrap()["outboundTag"].as_str().unwrap().to_owned();
        assert_eq!(site, "c-ee-1-us-4");
        let chained = tag(&site).unwrap();
        assert_eq!(chained["streamSettings"]["sockopt"]["dialerProxy"], "h-ee-1", "chained even where EE-1 relays US-4");
        assert!(chained["settings"]["address"].is_null(), "the exit is dialled as published");
        assert_eq!(rule_for(&c, "user", "de-2-Tls").unwrap()["outboundTag"], "p-de-2-Tls", "measured directly, not through the cascade");
    }

    /// A first hop chosen by hand carries any exit, a Hysteria2 one included (UDP inside the hop's tunnel).
    #[test]
    fn hysteria2_exit_inside_a_hop() {
        let mut p = plan();
        let ru = node("ru-5", &[Protocol::Hy2]);
        let ee = node("ee-6", &[Protocol::Hmc, Protocol::Hy2]);
        (p.exit, p.entry, p.servers, p.protocol) = (ru, Some(ee), vec![ru, ee], Protocol::Hy2);
        let c = config(&p, Ports { probe: 1, metrics: 2, ping: 3, bypass: 4 }).unwrap();
        let outs = c["outbounds"].as_array().unwrap();
        let tag = |t: &str| outs.iter().find(|o| o["tag"] == t).cloned().unwrap();
        assert_eq!((tag("proxy")["protocol"].as_str(), tag("proxy")["streamSettings"]["sockopt"]["dialerProxy"].as_str()), (Some("hysteria"), Some("entry")));
        assert_eq!(tag("entry")["streamSettings"]["finalmask"]["tcp"][0]["type"], "hmc", "under Hysteria2 the hop goes over another transport");
        p.entry = Some(ru);
        p.exit = ee;
        assert_eq!(config(&p, Ports { probe: 1, metrics: 2, ping: 3, bypass: 4 }).unwrap_err(), t!("xray.error.first_no_transport"), "a Hysteria2-only first hop");
    }

    #[test]
    fn cascade_and_app_rules() {
        let mut p = plan();
        let b = p.servers[1];
        p.entry = Some(b);
        p.sites = vec![("bank.example", AppRule::mode(RuleMode::Direct)), ("video.example", AppRule { exit: Some("bb-2"), ..AppRule::mode(RuleMode::Vpn) }), ("ads.example", AppRule::mode(RuleMode::Block))];
        p.apps = vec![
            ("steam", AppRule::mode(RuleMode::Direct)),
            ("qbittorrent", AppRule::mode(RuleMode::Block)),
            ("helium", AppRule { exit: Some("bb-2"), ..AppRule::mode(RuleMode::Vpn) }),
        ];
        let c = config(&p, Ports { probe: 1, metrics: 2, ping: 3, bypass: 4 }).unwrap();
        let outs = c["outbounds"].as_array().unwrap();
        let proxy = outs.iter().find(|o| o["tag"] == "proxy").unwrap();
        assert_eq!(proxy["streamSettings"]["sockopt"]["dialerProxy"], "entry");
        assert_eq!(outs.iter().find(|o| o["tag"] == "entry").unwrap()["streamSettings"]["network"], "grpc");
        assert_eq!(rule_for(&c, "process", "steamwebhelper").unwrap()["outboundTag"], "direct");
        assert_eq!(rule_for(&c, "process", "qbittorrent").unwrap()["outboundTag"], "block");
        assert_eq!(rule_for(&c, "process", "helium").map(|r| r["outboundTag"].clone()), Some(json!("p-bb-2-Grpc")), "{:#}", c["routing"]["rules"]);
        assert_eq!(rule_for(&c, "domain", "domain:bank.example").unwrap()["outboundTag"], "direct");
        assert_eq!(rule_for(&c, "domain", "domain:video.example").unwrap()["outboundTag"], "p-bb-2-Grpc", "a website's own exit");
        assert_eq!(rule_for(&c, "domain", "domain:ads.example").unwrap()["outboundTag"], "block");
        let (block, site, direct) = (position(&c, "process", "qbittorrent").unwrap(), position(&c, "domain", "domain:bank.example").unwrap(), position(&c, "process", "steam").unwrap());
        assert!(block < site && site < direct, "blocked apps, then sites, then other apps");
    }

    #[test]
    fn system_wide_marks_every_socket_and_hijacks_dns() {
        let mut p = plan();
        p.tun = true;
        let c = config(&p, Ports { probe: 1, metrics: 2, ping: 3, bypass: 4 }).unwrap();
        for o in c["outbounds"].as_array().unwrap() {
            let mark = &o["streamSettings"]["sockopt"]["mark"];
            if o["tag"] == "block" { assert!(mark.is_null()) } else { assert_eq!(mark, MARK) }
        }
        assert_eq!(c["routing"]["rules"][0]["outboundTag"], "dns-out");
        assert!(c["inbounds"].as_array().unwrap().iter().any(|i| i["protocol"] == "tun" && i["settings"]["name"] == TUN_NAME));
        assert!(!c["inbounds"].as_array().unwrap().iter().any(|i| i["port"] == LocalProxy::default().socks));
        p.proxy.listen = "192.168.1.248".into();
        let c = config(&p, Ports { probe: 1, metrics: 2, ping: 3, bypass: 4 }).unwrap();
        let socks = c["inbounds"].as_array().unwrap().iter().find(|i| i["tag"] == "socks").expect("LAN listeners stay up in TUN mode");
        assert_eq!(socks["listen"], "192.168.1.248");
    }

    #[test]
    fn a_typed_dns_server_picks_doh_or_dot() {
        let mut d = Dns::default();
        d.set_server(" https://dns.google/dns-query ");
        assert_eq!((d.mode, d.https.as_str()), (DnsMode::Https, "https://dns.google/dns-query"));
        d.set_server("1.1.1.1:853");
        assert_eq!((d.mode, d.tls_target()), (DnsMode::Tls, Some(("1.1.1.1", 853))));
        d.set_server("tls://dns.quad9.net");
        assert_eq!(d.tls_target(), Some(("dns.quad9.net", 853)));
        d.set_server("http://x/");
        assert!(d.check().is_err());
    }

    /// Against the real subscription and core: HITORI_TEST_SUB=<subscription JSON> cargo test live -- --ignored --nocapture
    #[test]
    #[ignore]
    fn live_subscription_through_the_real_core() {
        let Ok(path) = std::env::var("HITORI_TEST_SUB") else { return };
        let sub = crate::sub::parse(&std::fs::read(path).unwrap()).unwrap();
        crate::data::set_servers(sub.servers);
        let servers = crate::data::servers();
        let xray = xray_path().expect("bin/xray");
        let pings = probe(&servers, Protocol::Tls).unwrap();
        eprintln!("probe: {pings:?}");
        assert!(pings.iter().filter(|(_, p)| p.is_some()).count() >= servers.len() / 2);
        let mut up: Vec<_> = pings.iter().filter_map(|(id, p)| Some((*p.as_ref()?, *id))).collect();
        up.sort();
        let pick = |i: usize| servers.iter().copied().find(|s| s.id == up[i].1).unwrap();
        // Two answering servers in different countries.
        let ee = pick(0);
        let ch = (1..up.len()).map(pick).find(|s| s.code != ee.code).unwrap();
        let (main_loc, other_loc) = (format!("loc={}", ee.code), format!("loc={}", ch.code));
        eprintln!("exit {} other {}", ee.id, ch.id);
        let mut plan = Plan {
            exit: ee,
            entry: None,
            cascades: HashMap::new(),
            protocol: Protocol::Tls,
            default_route: RuleMode::Vpn,
            tun: false,
            system_proxy: false,
            kill_switch: true,
            proxy: LocalProxy::default(),
            apps: vec![("curl", AppRule { exit: Some(ch.id), ..AppRule::mode(RuleMode::Vpn) })],
            sites: vec![("example.org", AppRule::mode(RuleMode::Direct))],
            servers: servers.clone(),
            tunnel_rules: Arc::new(sub.tunnel_rules),
            base_rules: Arc::new(sub.base_rules),
            sub_dns: Arc::new(sub.dns),
            dns: Dns::default(),
        };
        // Every generated variant must pass the core's own validation.
        for (tun, entry, route, proto) in [(false, None, RuleMode::Vpn, Protocol::Tls), (true, None, RuleMode::Auto, Protocol::Hy2), (false, Some(ch), RuleMode::Block, Protocol::Grpc)] {
            let mut p = plan.clone();
            (p.tun, p.entry, p.default_route, p.protocol) = (tun, entry, route, proto);
            let path = std::env::temp_dir().join(format!("hitori-test-{}.json", std::process::id()));
            let c = config(&p, Ports { probe: free_port(), metrics: free_port(), ping: free_port(), bypass: free_port() }).unwrap();
            crate::store::write(&path, &serde_json::to_vec(&c).unwrap(), true).unwrap();
            let out = Command::new(&xray).args(["run", "-test", "-c"]).arg(&path).env("XRAY_LOCATION_ASSET", crate::geo::ensure(&c)).output().unwrap();
            std::fs::remove_file(&path).unwrap();
            assert!(out.status.success(), "tun={tun} entry={} route={route:?}: {}", entry.is_some(), String::from_utf8_lossy(&out.stdout));
        }
        plan.apps.clear();
        let core = Core::start(&plan, Log::default()).unwrap();
        let ip = exit_ip(core.ports.probe).expect("exit ip through the tunnel");
        eprintln!("exit ip via {}: {ip}", ee.id);
        let trace = |args: &[&str]| {
            let out = Command::new("curl").args(args).args(["-sS", "-m", "15", "https://1.1.1.1/cdn-cgi/trace"]).output().unwrap();
            format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr))
        };
        let got = trace(&["--socks5-hostname", &format!("127.0.0.1:{}", LocalProxy::default().socks)]);
        assert!(got.contains(&main_loc), "{main_loc}: {got:?} / {:?}", core.log.last_error());
        std::thread::sleep(Duration::from_secs(4));
        let m = metrics(core.ports.metrics).unwrap();
        eprintln!("metrics: down {} up {} proxy delay {:?}", m.down, m.up, m.delays.get("proxy"));
        assert!(m.down > 0 && m.up > 0);
        assert!(reachable(core.ports.probe, "www.gstatic.com"));
        // Per-app exit: curl's traffic goes to Switzerland while the main exit stays Estonia.
        let mut per_app = plan.clone();
        per_app.apps = vec![("curl", AppRule { exit: Some(ch.id), ..AppRule::mode(RuleMode::Vpn) })];
        let mut core = core;
        core.reload(&per_app).unwrap();
        assert!(trace(&["--socks5-hostname", &format!("127.0.0.1:{}", LocalProxy::default().socks)]).contains(&other_loc));
        // Cascade: Switzerland exit through Estonia.
        let mut cascade = plan.clone();
        (cascade.exit, cascade.entry) = (ch, Some(ee));
        core.reload(&cascade).unwrap();
        assert!(trace(&["--proxy", &format!("http://127.0.0.1:{}", LocalProxy::default().http)]).contains(&other_loc));
        let config = core.path.clone();
        core.stop();
        assert!(!config.exists(), "config with credentials removed");
    }

    /// System-wide mode on this machine through pkexec (asks for the password; build target/debug/hitori first):
    /// HITORI_TEST_SUB=<subscription JSON> cargo test live_system_wide -- --ignored --nocapture
    #[test]
    #[ignore]
    fn live_system_wide() {
        let Ok(path) = std::env::var("HITORI_TEST_SUB") else { return };
        let sub = crate::sub::parse(&std::fs::read(path).unwrap()).unwrap();
        crate::data::set_servers(sub.servers);
        let servers = crate::data::servers();
        let sh = |cmd: &str| String::from_utf8_lossy(&Command::new("sh").args(["-c", cmd]).output().unwrap().stdout).into_owned();
        let loc = |tries: u32| {
            let mut got = String::new();
            for _ in 0..tries {
                got = sh("curl -s -m 10 https://1.1.1.1/cdn-cgi/trace | grep ^loc=");
                if !got.is_empty() {
                    break;
                }
            }
            got.trim().to_owned()
        };
        let country = || {
            let mut got = String::new();
            for _ in 0..3 {
                let start = Instant::now();
                got = sh("curl -4 -sS -m 15 https://ipinfo.io/country 2>&1").trim().to_owned();
                eprintln!("ipinfo.io: {got:?} in {:?}", start.elapsed());
                if got.len() == 2 {
                    break;
                }
            }
            got
        };
        let rules = || sh("ip rule; ip -6 rule").lines().filter(|l| l.starts_with("733")).count();
        let before = loc(3);
        assert_eq!(rules(), 0, "leftover rules from an earlier run");
        let mut up: Vec<_> = probe(&servers, Protocol::Tls).unwrap().into_iter().filter_map(|(id, p)| Some((p?, id))).collect();
        up.sort();
        // The fastest server in another country, so the exit is visible.
        let exit = up.iter().filter_map(|(_, id)| servers.iter().copied().find(|s| s.id == *id)).find(|s| format!("loc={}", s.code) != before).unwrap();
        let want = format!("loc={}", exit.code);
        eprintln!("direct {before}, exit {} ({})", exit.id, exit.code);

        let plan = Plan {
            exit,
            entry: None,
            cascades: HashMap::new(),
            protocol: Protocol::Tls,
            default_route: RuleMode::Vpn,
            tun: true,
            system_proxy: false,
            kill_switch: true,
            proxy: LocalProxy::default(),
            apps: vec![],
            sites: vec![],
            servers: servers.clone(),
            tunnel_rules: Arc::new(sub.tunnel_rules),
            base_rules: Arc::new(sub.base_rules),
            sub_dns: Arc::new(sub.dns),
            dns: Dns::default(),
        };
        let mut core = Core::start(&plan, Log::default()).unwrap();
        assert!(rules() >= 5, "policy rules installed");
        assert_eq!(loc(3), want, "plain curl goes through the tunnel");
        assert_eq!(format!("loc={}", country()), want, "names resolve and connect through the tunnel");
        assert!(sh("ip route show table 26869").contains("unreachable default"), "kill switch on");
        core.set_kill_switch(false);
        std::thread::sleep(Duration::from_millis(500));
        assert!(!sh("ip route show table 26869").contains("unreachable"), "kill switch off");
        core.set_kill_switch(true);
        core.reload(&plan).unwrap();
        assert!(core.alive());
        assert_eq!(loc(3), want, "still tunneled after a restart");
        eprintln!("system-wide: {want}, restart and kill switch ok");

        let config = core.path.clone();
        core.stop();
        assert!(!config.exists(), "config with credentials removed");
        assert_eq!(rules(), 0, "rules removed");
        assert!(sh("ip route show table 26869").is_empty(), "table flushed");
        assert!(sh("ip -br link show dev hitori0 2>&1").contains("does not exist"), "tun gone");
        assert_eq!(loc(3), before, "direct again");

        // The idle helper serves the next connection: no second password prompt.
        let start = Instant::now();
        let core = Core::start(&plan, Log::default()).unwrap();
        assert!(start.elapsed() < Duration::from_secs(15), "reconnected without asking again");
        assert_eq!(loc(3), want, "tunneled again");
        core.stop();
        crate::helper::close();
        assert_eq!(rules(), 0, "rules removed after the helper ends");
        assert_eq!(loc(3), before, "direct after the helper ends");
    }
}
