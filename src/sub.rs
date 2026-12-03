//! The subscription: Remnawave's Xray-JSON format (one complete config per host) plus the public `/info` endpoint.
use std::io::Read;
use std::time::Duration;

use serde_json::{Value, json};

use crate::data::{self, Account, Protocol, Server};

pub struct Subscription {
    pub servers: Vec<Server>,
    /// Lists that need the tunnel (the Auto profile's balancer rules), retargeted at `proxy`.
    pub tunnel_rules: Vec<Value>,
    /// Provider rules every profile carries (e.g. BitTorrent direct).
    pub base_rules: Vec<Value>,
    pub dns: Value,
}

pub struct Fetched {
    pub body: Vec<u8>,
    pub title: Option<String>,
    pub support: Option<String>,
}

const FORMATS: &[&str] = &["json", "v2ray-json", "xray-json", "singbox", "sing-box", "mihomo", "stash", "clash", "v2ray", "info"];

/// The subscription link without a format suffix or query.
pub fn base(url: &str) -> Result<String, String> {
    let url = url.trim();
    let url = url.split(['?', '#']).next().unwrap_or(url).trim_end_matches('/');
    if !url.starts_with("https://") && !url.starts_with("http://") {
        return Err(t!("sub.error.paste_full_link").into());
    }
    match url.rsplit_once('/') {
        Some((head, last)) if FORMATS.contains(&last) && head.matches('/').count() > 3 => Ok(head.to_owned()),
        _ => Ok(url.to_owned()),
    }
}

/// The system as the panel (`x-device-os`) and the device card name it.
pub const OS: &str = if cfg!(target_os = "macos") {
    "macOS"
} else if cfg!(windows) {
    "Windows"
} else {
    "Linux"
};

/// Trimmed output of a system tool; no console window flashes up on Windows.
#[cfg(not(target_os = "linux"))]
fn tool(cmd: &str, args: &[&str]) -> Option<String> {
    let mut c = std::process::Command::new(cmd);
    c.args(args).stdin(std::process::Stdio::null()).stderr(std::process::Stdio::null());
    #[cfg(windows)]
    std::os::windows::process::CommandExt::creation_flags(&mut c, 0x0800_0000);
    let out = c.output().ok().filter(|o| o.status.success())?;
    Some(String::from_utf8_lossy(&out.stdout).trim().to_owned()).filter(|s| !s.is_empty())
}

/// `reg query <key> /v <name>`: the value after the type column.
#[cfg(windows)]
fn registry(key: &str, name: &str) -> Option<String> {
    let out = tool("reg", &["query", key, "/v", name])?;
    out.lines().find(|l| l.trim_start().starts_with(name))?.split_whitespace().nth(2).map(str::to_owned)
}

fn machine_id() -> Option<String> {
    #[cfg(target_os = "linux")]
    let id = std::fs::read_to_string("/etc/machine-id").or_else(|_| std::fs::read_to_string("/var/lib/dbus/machine-id")).ok();
    #[cfg(target_os = "macos")]
    let id = tool("ioreg", &["-rd1", "-c", "IOPlatformExpertDevice"])
        .and_then(|o| o.lines().find(|l| l.contains("\"IOPlatformUUID\""))?.rsplit('"').nth(1).map(str::to_owned));
    #[cfg(windows)]
    let id = registry(r"HKLM\SOFTWARE\Microsoft\Cryptography", "MachineGuid");
    id.map(|s| s.trim().to_owned()).filter(|s| !s.is_empty())
}

/// Stable per-machine id for the panel's device limit (Remnawave `x-hwid`).
pub fn hwid() -> String {
    use std::hash::{Hash, Hasher};
    static HWID: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    HWID.get_or_init(|| {
        let seed = machine_id().unwrap_or_else(hostname);
        let half = |salt: &str| {
            let mut h = std::collections::hash_map::DefaultHasher::new();
            (salt, seed.as_str()).hash(&mut h);
            h.finish()
        };
        format!("{:016x}{:016x}", half("hitori-hwid-a"), half("hitori-hwid-b"))
    })
    .clone()
}

pub fn hostname() -> String {
    static NAME: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    NAME.get_or_init(|| {
        #[cfg(target_os = "linux")]
        let name = std::fs::read_to_string("/proc/sys/kernel/hostname").ok();
        #[cfg(target_os = "macos")]
        let name = tool("scutil", &["--get", "ComputerName"]);
        #[cfg(windows)]
        let name = std::env::var("COMPUTERNAME").ok();
        name.map(|s| s.trim().to_owned()).filter(|s| !s.is_empty()).unwrap_or_else(|| OS.to_lowercase())
    })
    .clone()
}

fn os_version() -> String {
    #[cfg(target_os = "linux")]
    let v = std::fs::read_to_string("/proc/sys/kernel/osrelease").ok();
    #[cfg(target_os = "macos")]
    let v = tool("sw_vers", &["-productVersion"]);
    #[cfg(windows)]
    let v = registry(r"HKLM\SOFTWARE\Microsoft\Windows NT\CurrentVersion", "CurrentBuild");
    v.map(|s| s.trim().to_owned()).unwrap_or_default()
}

/// Header values must be visible ASCII (ureq rejects the rest with `BadHeader`): percent-encode UTF-8, controls and `%`.
fn header_value(s: &str) -> String {
    const SET: &percent_encoding::AsciiSet = &percent_encoding::CONTROLS.add(b'%');
    percent_encoding::utf8_percent_encode(s, SET).to_string()
}

fn request(url: &str) -> ureq::Request {
    ureq::AgentBuilder::new()
        .timeout(Duration::from_secs(25))
        .build()
        .get(url)
        .set("User-Agent", &format!("Hitori/{} ({OS})", env!("CARGO_PKG_VERSION")))
        .set("x-hwid", &hwid())
        .set("x-device-os", OS)
        .set("x-ver-os", &header_value(&os_version()))
        .set("x-device-model", &header_value(&hostname()))
}

fn decode_title(v: &str) -> String {
    use base64::Engine;
    match v.strip_prefix("base64:") {
        Some(b) => base64::engine::general_purpose::STANDARD.decode(b.trim()).ok().and_then(|b| String::from_utf8(b).ok()).unwrap_or_default(),
        None => v.to_owned(),
    }
}

fn status_error(e: ureq::Error) -> String {
    match e {
        ureq::Error::Status(404, _) => t!("sub.error.not_found").into(),
        ureq::Error::Status(403, _) => t!("sub.error.refused_device").into(),
        ureq::Error::Status(code, _) => t!("sub.error.server_answered", code = code),
        ureq::Error::Transport(t) => t!("sub.error.cannot_reach", kind = t.kind()),
    }
}

pub fn fetch(base: &str) -> Result<Fetched, String> {
    let resp = request(&format!("{base}/json")).call().map_err(status_error)?;
    let title = resp.header("profile-title").map(decode_title).filter(|t| !t.is_empty());
    let support = resp.header("support-url").map(str::to_owned);
    let mut body = Vec::new();
    resp.into_reader().take(16 << 20).read_to_end(&mut body).map_err(|e| e.to_string())?;
    Ok(Fetched { body, title, support })
}

/// Account details from the panel's public `/info` (no credentials beyond the link itself).
pub fn info(base: &str, title: Option<String>, support: Option<String>) -> Option<Account> {
    let v: Value = request(&format!("{base}/info")).call().ok()?.into_json().ok()?;
    let u = &v["response"]["user"];
    let num = |v: &Value| v.as_u64().or_else(|| v.as_str().and_then(|s| s.parse().ok())).unwrap_or(0);
    Some(Account {
        name: u["username"].as_str().unwrap_or_default().to_owned(),
        title: title.unwrap_or_default(),
        active: u["isActive"].as_bool().unwrap_or(false),
        status: u["userStatus"].as_str().unwrap_or_default().to_owned(),
        days_left: u["daysLeft"].as_u64().map(|d| d as u32),
        expires: u["expiresAt"].as_str().and_then(data::date),
        used: num(&u["trafficUsedBytes"]),
        limit: num(&u["trafficLimitBytes"]),
        support,
    })
}

/// 🇪🇪 → "EE".
fn flag_code(s: &str) -> Option<(String, &str)> {
    let mut chars = s.char_indices();
    let mut code = String::new();
    for _ in 0..2 {
        let (_, c) = chars.next()?;
        let n = c as u32;
        if !(0x1F1E6..=0x1F1FF).contains(&n) {
            return None;
        }
        code.push(char::from_u32(n - 0x1F1E6 + 'A' as u32)?);
    }
    let rest = chars.next().map(|(i, _)| &s[i..]).unwrap_or("");
    Some((code, rest.trim()))
}

fn protocol(outbound: &Value) -> Option<Protocol> {
    let stream = &outbound["streamSettings"];
    let hmc = stream["finalmask"]["tcp"].as_array().is_some_and(|m| m.iter().any(|m| m["type"] == "hmc"));
    match (outbound["protocol"].as_str()?, stream["network"].as_str().unwrap_or("tcp")) {
        ("hysteria", _) => Some(Protocol::Hy2),
        ("vless", "tcp" | "raw") if hmc => Some(Protocol::Hmc),
        ("vless" | "trojan" | "vmess", "grpc") => Some(Protocol::Grpc),
        ("vless" | "trojan" | "vmess", "tcp" | "raw") => Some(Protocol::Tls),
        _ => None,
    }
}

/// `host:port` an outbound dials (IPv6 in brackets), as the backend names relay targets.
fn dial_target(outbound: &Value) -> Option<String> {
    let s = &outbound["settings"];
    let server = if s["vnext"].is_array() { &s["vnext"][0] } else if s["servers"].is_array() { &s["servers"][0] } else { s };
    let (host, port) = (server["address"].as_str()?, server["port"].as_u64()?);
    Some(if host.contains(':') { format!("[{host}]:{port}") } else { format!("{host}:{port}") })
}

/// A rule for one of the provider's balancers goes to `proxy` instead: the app's config has no balancers.
fn to_proxy(rule: &mut Value) -> bool {
    let Some(obj) = rule.as_object_mut() else { return false };
    if obj.remove("balancerTag").is_none() {
        return false;
    }
    obj.insert("outboundTag".into(), json!("proxy"));
    true
}

pub fn parse(body: &[u8]) -> Result<Subscription, String> {
    let configs: Value = serde_json::from_slice(body).map_err(|_| t!("sub.error.no_profiles").to_owned())?;
    let configs = configs.as_array().ok_or(t!("sub.error.no_profiles"))?;
    let mut servers: Vec<Server> = vec![];
    let mut tunnel_rules = vec![];
    let mut base_rules = None;
    let mut dns = None;
    let mut measured: std::collections::HashMap<&'static str, Vec<data::Entry>> = Default::default();
    for c in configs {
        let remarks = c["remarks"].as_str().unwrap_or_default();
        // The core refuses a ruleTag twice, and the tunnel and base rules (copied per app) may carry the same ones.
        let rules: Vec<Value> = c["routing"]["rules"]
            .as_array()
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .map(|mut r| {
                r.as_object_mut().map(|o| o.remove("ruleTag"));
                r
            })
            .collect();
        let balanced = c["routing"]["balancers"].as_array().is_some_and(|b| !b.is_empty());
        // Balancers without a real country (no flag, or 🇪🇺) make the Auto profile: its balanced rules need the tunnel.
        // A country's profile may balance its own servers too; it is still that country's server.
        let Some((code, rest)) = flag_code(remarks).filter(|(code, _)| !balanced || data::country(code).is_some()) else {
            if balanced && tunnel_rules.is_empty() {
                tunnel_rules = rules.into_iter().filter_map(|mut r| to_proxy(&mut r).then_some(r)).collect();
            }
            // Other hosts without a country flag are dividers or special-purpose (e.g. mobile-only) profiles.
            continue;
        };
        let Some(outbound) = c["outbounds"].as_array().and_then(|o| o.iter().find(|o| o["tag"] == "proxy")) else { continue };
        let name = rest.split(" - ").next().unwrap_or(rest).trim();
        let number = name.rsplit_once('#').and_then(|(_, n)| n.trim().parse::<u32>().ok());
        let id = data::intern(&match number {
            Some(n) => format!("{}-{n}", code.to_lowercase()),
            None => code.to_lowercase(),
        });
        // Hitori backend: the exit's node and the nodes that carry it as a cascade entry.
        let hitori = &c["meta"]["hitori"];
        let node = hitori["node"].as_str().map(data::intern).unwrap_or("");
        let proto = protocol(outbound);
        let target = dial_target(outbound).unwrap_or_default();
        let entries: Vec<data::Entry> = hitori["entries"]
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|e| {
                        Some(data::Entry {
                            protocol: proto,
                            node: data::intern(e["node"].as_str()?),
                            address: e["address"].as_str()?.to_owned(),
                            port: u16::try_from(e["port"].as_u64()?).ok()?,
                            sni: e["sni"].as_str()?.to_owned(),
                            target: target.clone(),
                            rtt: match &e["rtt"] {
                                Value::Null if e.get("rtt").is_some() => Some(None),
                                v => v.as_u64().map(|ms| Some(ms.min(u32::MAX as u64) as u32)),
                            },
                        })
                    })
                    .collect()
            })
            .unwrap_or_default();
        // A transport the app does not speak (XHTTP) still tells which nodes reach this exit.
        let Some(proto) = proto else {
            measured.entry(id).or_default().extend(entries);
            continue;
        };
        base_rules.get_or_insert_with(|| {
            let mut rules = rules;
            rules.iter_mut().for_each(|r| {
                to_proxy(r);
            });
            rules
        });
        dns.get_or_insert(c["dns"].clone());
        let mut outbound = outbound.clone();
        outbound.as_object_mut().map(|o| o.remove("tag"));
        if let Some(s) = servers.iter_mut().find(|s| s.id == id) {
            if s.variants.iter().all(|(p, _)| *p != proto) {
                s.variants.push((proto, outbound));
                s.entries.extend(entries);
            }
            if s.node.is_empty() {
                s.node = node;
            }
            continue;
        }
        let (country, lat, lon) = data::country(&code).unwrap_or(("", 50., 10.));
        let country = if country.is_empty() { data::intern(name.split('#').next().unwrap_or(name).trim()) } else { country };
        let city = data::intern(&number.map(|n| t!("sub.label.server_number", n = n)).unwrap_or_else(|| t!("sub.label.server").into()));
        servers.push(Server { id, country, code: data::intern(&code), city, ip: "", lat, lon, variants: vec![(proto, outbound)], node, entries });
    }
    if servers.is_empty() {
        return Err(t!("sub.error.no_servers").into());
    }
    for s in &mut servers {
        s.entries.extend(measured.remove(s.id).unwrap_or_default());
        s.variants.sort_by_key(|(p, _)| Protocol::ALL.iter().position(|q| q == p));
    }
    Ok(Subscription { servers, tunnel_rules, base_rules: base_rules.unwrap_or_default(), dns: dns.unwrap_or_else(|| json!({"servers": ["1.1.1.1", "1.0.0.1"]})) })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn host(remarks: &str, outbound: Value) -> Value {
        json!({"remarks": remarks, "dns": {"servers": ["1.1.1.1"]}, "routing": {"rules": [{"type": "field", "protocol": ["bittorrent"], "outboundTag": "direct"}]},
               "outbounds": [outbound, {"tag": "direct", "protocol": "freedom"}]})
    }

    /// France through Estonia: one server per exit; the entry is how the app dials, one tunnel when the backend
    /// lists the entry, two (chained) otherwise.
    #[test]
    fn server_side_cascade_entries() {
        let fr = json!({"tag": "proxy", "protocol": "vless", "settings": {"vnext": [{"address": "185.253.54.133", "port": 443, "users": [{"id": "u"}]}]},
            "streamSettings": {"network": "tcp", "security": "reality", "realitySettings": {"serverName": "instance-100.prismix.cc", "publicKey": "k"}}});
        let ee = json!({"tag": "proxy", "protocol": "vless", "settings": {"vnext": [{"address": "217.60.100.139", "port": 443, "users": [{"id": "u"}]}]},
            "streamSettings": {"network": "tcp", "security": "reality", "realitySettings": {"serverName": "ee3.meph.space"}}});
        let lv = ee.clone();
        let mut fr_c = host("🇫🇷 Франция #10", fr);
        fr_c["meta"] = json!({"hitori": {"node": "FR-10", "entries": [{"node": "EE-3", "address": "217.60.100.139", "port": 443, "sni": "spare.example"}]}});
        let mut ee_c = host("🇪🇪 Эстония #3", ee);
        ee_c["meta"] = json!({"hitori": {"node": "EE-3", "entries": []}});
        let mut lv_c = host("🇱🇻 Латвия #1", lv);
        lv_c["meta"] = json!({"hitori": {"node": "LV-1", "entries": []}});
        let sub = parse(&serde_json::to_vec(&json!([fr_c, ee_c, lv_c])).unwrap()).unwrap();
        assert_eq!(sub.servers.iter().map(|s| (s.id, s.node)).collect::<Vec<_>>(), [("fr-10", "FR-10"), ("ee-3", "EE-3"), ("lv-1", "LV-1")]);
        let (fr, ee, lv) = (Box::leak(Box::new(sub.servers[0].clone())), &sub.servers[1], &sub.servers[2]);
        let relayed = fr.relayed(ee, Protocol::Tls).expect("EE-3 carries FR-10");
        assert_eq!(relayed["settings"]["vnext"][0]["address"], "217.60.100.139");
        assert_eq!(relayed["settings"]["vnext"][0]["port"], 443);
        assert_eq!(relayed["streamSettings"]["realitySettings"]["serverName"], "spare.example");
        assert_eq!(relayed["streamSettings"]["realitySettings"]["publicKey"], "k");
        assert!(fr.relayed(lv, Protocol::Tls).is_none(), "LV-1 is not an entry for FR-10");
    }

    /// HMC through an entry: the entry picks the exit by the handshake host, so the hostname changes, not the SNI.
    #[test]
    fn hmc_cascade_sets_the_handshake_host() {
        let hmc = |address: &str, name: &str| json!({"tag": "proxy", "protocol": "vless", "settings": {"vnext": [{"address": address, "port": 25565, "users": [{"id": "u"}]}]},
            "streamSettings": {"network": "tcp", "security": "tls", "tlsSettings": {"serverName": "localhost"},
                "finalmask": {"tcp": [{"type": "hmc", "settings": {"hostname": name, "password": "p"}}]}}});
        let mut fr_c = host("🇫🇷 Франция #10 - HMC", hmc("185.253.54.133", "play.pika-network.net"));
        fr_c["meta"] = json!({"hitori": {"node": "FR-10", "entries": [{"node": "UA-1", "address": "95.135.228.26", "port": 25577, "sni": "play.pika-network.net"}]}});
        let mut ua_c = host("🇺🇦 Украина #1 - HMC", hmc("95.135.228.26", "mc.hypixel.net"));
        ua_c["meta"] = json!({"hitori": {"node": "UA-1", "entries": []}});
        let sub = parse(&serde_json::to_vec(&json!([fr_c, ua_c])).unwrap()).unwrap();
        let (fr, ua) = (&sub.servers[0], &sub.servers[1]);
        let relayed = fr.relayed(ua, Protocol::Hmc).expect("UA-1 carries FR-10 over HMC");
        assert_eq!(relayed["settings"]["vnext"][0]["address"], "95.135.228.26");
        assert_eq!(relayed["settings"]["vnext"][0]["port"], 25577);
        assert_eq!(relayed["streamSettings"]["finalmask"]["tcp"][0]["settings"]["hostname"], "play.pika-network.net");
        assert_eq!(relayed["streamSettings"]["tlsSettings"]["serverName"], "localhost");
    }

    /// What the nodes measured comes with every config, also ones over a transport the app does not use.
    #[test]
    fn measurements_from_every_transport() {
        let xhttp = json!({"tag": "proxy", "protocol": "vless", "streamSettings": {"network": "xhttp", "security": "reality"}});
        let hmc = json!({"tag": "proxy", "protocol": "vless", "streamSettings": {"network": "tcp", "security": "reality", "finalmask": {"tcp": [{"type": "hmc"}]}}});
        let mut a = host("🇫🇷 Франция #10", xhttp);
        a["meta"] = json!({"hitori": {"node": "FR-10", "entries": [{"node": "UA-1", "address": "u", "port": 443, "sni": "x", "rtt": 30}, {"node": "EE-3", "address": "e", "port": 443, "sni": "x", "rtt": null}, {"node": "LV-1", "address": "l", "port": 443, "sni": "x"}]}});
        let mut b = host("🇫🇷 Франция #10 - HMC", hmc);
        b["meta"] = json!({"hitori": {"node": "FR-10", "entries": [{"node": "RU-1", "address": "r", "port": 25566, "sni": "", "rtt": 12}]}});
        let sub = parse(&serde_json::to_vec(&json!([a, b])).unwrap()).unwrap();
        let fr = &sub.servers[0];
        assert_eq!(fr.variants.iter().map(|(p, _)| *p).collect::<Vec<_>>(), [Protocol::Hmc], "XHTTP is not a variant");
        let got: Vec<_> = fr.entries.iter().map(|e| (e.protocol, e.node, e.rtt)).collect();
        assert_eq!(got, [(Some(Protocol::Hmc), "RU-1", Some(Some(12))), (None, "UA-1", Some(Some(30))), (None, "EE-3", Some(None)), (None, "LV-1", None)]);
        assert_eq!(dial_target(&json!({"settings": {"vnext": [{"address": "185.253.54.133", "port": 443}]}})).as_deref(), Some("185.253.54.133:443"));
        assert_eq!(dial_target(&json!({"settings": {"address": "2001:db8::1", "port": 8443}})).as_deref(), Some("[2001:db8::1]:8443"));
    }

    #[test]
    fn groups_hosts_into_servers() {
        let tcp = json!({"tag": "proxy", "protocol": "vless", "streamSettings": {"network": "tcp", "security": "reality"}});
        let grpc = json!({"tag": "proxy", "protocol": "vless", "streamSettings": {"network": "grpc", "security": "reality"}});
        let hy = json!({"tag": "proxy", "protocol": "hysteria", "streamSettings": {"network": "hysteria"}});
        let xhttp = json!({"tag": "proxy", "protocol": "vless", "streamSettings": {"network": "xhttp"}});
        let auto = json!({"remarks": "Автоматический", "routing": {"balancers": [{"tag": "auto-proxy"}],
            "rules": [{"type": "field", "domain": ["domain:ua"], "balancerTag": "auto-proxy"}, {"type": "field", "network": "tcp,udp", "outboundTag": "direct"}]}, "outbounds": []});
        let body = serde_json::to_vec(&json!([
            auto,
            host("Обход белых списков ", xhttp.clone()),
            host("🇪🇪 Эстония #1", tcp.clone()),
            host("🇪🇪 Эстония #1 - Hysteria2", hy),
            host("🇪🇪 Эстония #1 - GRPC", grpc.clone()),
            host("🇱🇻 Latvia #2 - GRPC", grpc),
            host("⬇ Для доверенных ⬇", tcp.clone()),
            host("🇩🇪 Германия #2", xhttp),
        ]))
        .unwrap();
        let sub = parse(&body).unwrap();
        let ids: Vec<_> = sub.servers.iter().map(|s| s.id).collect();
        assert_eq!(ids, ["ee-1", "lv-2"]);
        let ee = &sub.servers[0];
        assert_eq!((ee.country, ee.code, ee.city), ("Estonia", "EE", "Server #1"));
        assert_eq!(ee.variants.iter().map(|v| v.0).collect::<Vec<_>>(), [Protocol::Tls, Protocol::Grpc, Protocol::Hy2]);
        assert!(ee.variants[0].1.get("tag").is_none());
        assert_eq!(ee.variants[0].1["streamSettings"]["security"], "reality");
        let lv = &sub.servers[1];
        assert_eq!(lv.variant(Protocol::Hy2).unwrap().0, Protocol::Grpc);
        assert_eq!(sub.tunnel_rules, vec![json!({"type": "field", "domain": ["domain:ua"], "outboundTag": "proxy"})]);
        assert_eq!(sub.base_rules[0]["protocol"][0], "bittorrent");
    }

    #[test]
    fn country_profiles_with_balancers_are_servers() {
        let out = |proto: &str, net: &str| json!({"tag": "proxy", "protocol": proto, "streamSettings": {"network": net}});
        let balanced = |remarks: &str, outbound: Value, balancer: &str| {
            json!({"remarks": remarks, "routing": {"balancers": [{"tag": balancer, "selector": ["proxy"]}],
                   "rules": [{"type": "field", "domain": ["domain:example.org"], "balancerTag": balancer}, {"type": "field", "protocol": ["bittorrent"], "outboundTag": "direct"}]},
                   "outbounds": [outbound, {"tag": "proxy-2", "protocol": "vless"}, {"tag": "direct", "protocol": "freedom"}]})
        };
        let body = serde_json::to_vec(&json!([
            balanced("🇪🇺 Автовыбор", out("vless", "tcp"), "auto"),
            balanced("🇩🇪 Германия", out("vless", "tcp"), "de"),
            balanced("🇫🇮 Финляндия", out("vless", "tcp"), "fi"),
            balanced("🇫🇮 Финляндия (Hysteria2)", out("hysteria", "hysteria"), "fi-hy2"),
        ]))
        .unwrap();
        let sub = parse(&body).unwrap();
        assert_eq!(sub.servers.iter().map(|s| s.id).collect::<Vec<_>>(), ["de", "fi"]);
        assert_eq!(sub.servers[1].variants.iter().map(|v| v.0).collect::<Vec<_>>(), [Protocol::Tls, Protocol::Hy2]);
        assert_eq!(sub.tunnel_rules, vec![json!({"type": "field", "domain": ["domain:example.org"], "outboundTag": "proxy"})]);
        assert_eq!(sub.base_rules[0], json!({"type": "field", "domain": ["domain:example.org"], "outboundTag": "proxy"}));
        assert_eq!(sub.base_rules[1]["outboundTag"], "direct");
    }

    #[test]
    fn provider_rule_tags_are_dropped() {
        let tls = json!({"tag": "proxy", "protocol": "vless", "streamSettings": {"network": "tcp"}});
        let dns = json!({"type": "field", "ruleTag": "DNS via Tunnel", "ip": ["1.1.1.1"], "outboundTag": "proxy"});
        let auto = json!({"remarks": "🇪🇺 Auto", "routing": {"balancers": [{"tag": "b"}], "rules": [{"type": "field", "ruleTag": "DNS via Tunnel", "ip": ["1.1.1.1"], "balancerTag": "b"}]}, "outbounds": []});
        let mut de = host("🇩🇪 Germany", tls);
        de["routing"]["rules"] = json!([dns]);
        let sub = parse(&serde_json::to_vec(&json!([auto, de])).unwrap()).unwrap();
        assert_eq!(sub.tunnel_rules, vec![json!({"type": "field", "ip": ["1.1.1.1"], "outboundTag": "proxy"})]);
        assert_eq!(sub.base_rules, vec![json!({"type": "field", "ip": ["1.1.1.1"], "outboundTag": "proxy"})]);
    }

    #[test]
    fn hmc_host_is_its_own_variant() {
        let tls = json!({"tag": "proxy", "protocol": "vless", "streamSettings": {"network": "tcp", "security": "reality"}});
        let hmc = json!({"tag": "proxy", "protocol": "vless", "mux": {"enabled": true, "concurrency": 8},
            "streamSettings": {"network": "tcp", "security": "tls", "finalmask": {"tcp": [{"type": "hmc", "settings": {"hostname": "hypixel.net"}}]}}});
        let body = serde_json::to_vec(&json!([host("🇩🇪 Германия #2", tls), host("🇩🇪 Германия #2 - HMC (тест)", hmc.clone())])).unwrap();
        let sub = parse(&body).unwrap();
        assert_eq!(sub.servers.len(), 1);
        let de = &sub.servers[0];
        assert_eq!(de.id, "de-2");
        assert_eq!(de.variants.iter().map(|v| v.0).collect::<Vec<_>>(), [Protocol::Tls, Protocol::Hmc]);
        assert_eq!(de.variant(Protocol::Hmc).unwrap().1["mux"], hmc["mux"]);
        assert_eq!(de.variant(Protocol::Grpc).unwrap().0, Protocol::Tls, "HMC is the last fallback");

        let only = serde_json::to_vec(&json!([host("🇩🇪 Германия #2 - HMC (тест)", hmc)])).unwrap();
        assert_eq!(parse(&only).unwrap().servers[0].variant(Protocol::Tls).unwrap().0, Protocol::Hmc);
    }

    #[test]
    fn link_normalisation() {
        assert_eq!(base("https://sub.example/api/sub/AbC/json?x=1").unwrap(), "https://sub.example/api/sub/AbC");
        assert_eq!(base(" https://sub.example/sub/AbC/ ").unwrap(), "https://sub.example/sub/AbC");
        assert_eq!(base("https://sub.example/json").unwrap(), "https://sub.example/json");
        assert!(base("sub.example/sub/x").is_err());
        assert_eq!(flag_code("🇨🇭 Швейцария #7").unwrap(), ("CH".to_owned(), "Швейцария #7"));
        assert!(flag_code("Автоматический").is_none());
        assert_eq!(decode_title("base64:aGl0b3JpdnBu"), "hitorivpn");
    }

    #[test]
    fn header_values_are_ascii() {
        assert_eq!(header_value("MacBook Air — oki"), "MacBook Air %E2%80%94 oki");
        assert_eq!(header_value("ПК"), "%D0%9F%D0%9A");
        assert_eq!(header_value("100% Mac\t1"), "100%25 Mac%091");
        assert_eq!(header_value("MacBook-Pro"), "MacBook-Pro");
    }
}
