use std::collections::BTreeSet;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

use crate::api::{IceCandidateJson, ServerDetails};

pub const CONSOLE_DEFAULT_PORT: u16 = 9002;

pub fn teredo_client(addr: Ipv6Addr) -> Option<(Ipv4Addr, u16)> {
    let s = addr.segments();
    if s[0] != 0x2001 || s[1] != 0x0000 {
        return None;
    }
    let port = s[5] ^ 0xffff;
    let hi = s[6] ^ 0xffff;
    let lo = s[7] ^ 0xffff;
    let ip = Ipv4Addr::new((hi >> 8) as u8, hi as u8, (lo >> 8) as u8, lo as u8);
    Some((ip, port))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct RemoteCandidate {
    pub addr: SocketAddr,
    pub priority: u32,
}

pub fn parse_candidate_line(line: &str) -> Option<RemoteCandidate> {
    let line = line.trim();
    let line = line.strip_prefix("a=").unwrap_or(line);
    let rest = line.strip_prefix("candidate:")?;
    let parts: Vec<&str> = rest.split_whitespace().collect();
    if parts.len() < 6 {
        return None;
    }
    let component: u32 = parts[1].parse().ok()?;
    if component != 1 || !parts[2].eq_ignore_ascii_case("udp") {
        return None;
    }
    let priority: u32 = parts[3].parse().ok()?;
    let ip: IpAddr = parts[4].parse().ok()?;
    let port: u16 = parts[5].parse().ok()?;
    Some(RemoteCandidate {
        addr: SocketAddr::new(ip, port),
        priority,
    })
}

pub fn remote_candidates(
    candidates: &[IceCandidateJson],
    server: Option<&ServerDetails>,
) -> Vec<RemoteCandidate> {
    let mut out: Vec<RemoteCandidate> = Vec::new();
    let mut push = |c: RemoteCandidate| {
        if !out.iter().any(|o| o.addr == c.addr) {
            out.push(c);
        }
    };

    for c in candidates {
        if c.candidate.contains("end-of-candidates") {
            continue;
        }
        let Some(rc) = parse_candidate_line(&c.candidate) else {
            tracing::debug!(candidate = %c.candidate, "ignoring unparsable candidate");
            continue;
        };
        if let IpAddr::V6(v6) = rc.addr.ip()
            && let Some((ip, port)) = teredo_client(v6)
        {
            tracing::info!(%ip, port, "expanded Teredo candidate");
            push(RemoteCandidate {
                addr: SocketAddr::new(ip.into(), port),
                priority: rc.priority.saturating_add(1),
            });
            push(RemoteCandidate {
                addr: SocketAddr::new(ip.into(), CONSOLE_DEFAULT_PORT),
                priority: rc.priority,
            });
        }
        push(rc);
    }

    if let Some(s) = server {
        let pairs = [
            (&s.ip_address, s.port),
            (&s.ipv4_address, s.ipv4_port),
            (&s.ipv6_address, s.ipv6_port),
        ];
        for (ip, port) in pairs {
            let Some(ip) = ip.as_deref().and_then(|ip| ip.parse::<IpAddr>().ok()) else {
                continue;
            };
            let ports: BTreeSet<u16> = port.into_iter().chain([CONSOLE_DEFAULT_PORT]).collect();
            for p in ports {
                push(RemoteCandidate {
                    addr: SocketAddr::new(ip, p),
                    priority: 1,
                });
            }
        }
    }

    out
}

fn is_usable(ip: &IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => !v4.is_loopback() && !v4.is_link_local() && !v4.is_unspecified(),
        IpAddr::V6(v6) => {
            let first = v6.segments()[0];
            (first & 0xe000) == 0x2000
        }
    }
}

pub fn local_addresses() -> Vec<IpAddr> {
    let mut v4 = Vec::new();
    let mut v6 = Vec::new();
    match if_addrs::get_if_addrs() {
        Ok(ifaces) => {
            for iface in ifaces {
                let ip = iface.ip();
                if !is_usable(&ip) {
                    continue;
                }
                let name = iface.name.as_str();
                if name.starts_with("docker") || name.starts_with("br-") || name.starts_with("veth")
                {
                    continue;
                }
                match ip {
                    IpAddr::V4(_) if !v4.contains(&ip) => v4.push(ip),
                    IpAddr::V6(_) if !v6.contains(&ip) => v6.push(ip),
                    _ => {}
                }
            }
        }
        Err(e) => tracing::warn!("failed to list interfaces: {e}"),
    }
    v4.truncate(4);
    v6.truncate(2);
    v4.extend(v6);
    v4
}

pub mod stun {
    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

    const MAGIC: u32 = 0x2112_A442;

    pub const SERVERS: &[&str] = &["stun.l.google.com:19302", "stun.cloudflare.com:3478"];

    pub fn binding_request(tid: [u8; 12]) -> [u8; 20] {
        let mut b = [0u8; 20];
        b[0..2].copy_from_slice(&0x0001u16.to_be_bytes());
        b[2..4].copy_from_slice(&0u16.to_be_bytes());
        b[4..8].copy_from_slice(&MAGIC.to_be_bytes());
        b[8..20].copy_from_slice(&tid);
        b
    }

    pub fn parse_response(data: &[u8], tid: &[u8; 12]) -> Option<SocketAddr> {
        if data.len() < 20 || data[0..2] != [0x01, 0x01] || data[4..8] != MAGIC.to_be_bytes() {
            return None;
        }
        if &data[8..20] != tid {
            return None;
        }
        let len = u16::from_be_bytes([data[2], data[3]]) as usize;
        let body = data.get(20..20 + len)?;
        let mut i = 0;
        while i + 4 <= body.len() {
            let kind = u16::from_be_bytes([body[i], body[i + 1]]);
            let alen = u16::from_be_bytes([body[i + 2], body[i + 3]]) as usize;
            let v = body.get(i + 4..i + 4 + alen)?;
            if kind == 0x0020 && v.len() >= 8 {
                let port = u16::from_be_bytes([v[2], v[3]]) ^ (MAGIC >> 16) as u16;
                let ip: IpAddr = match v[1] {
                    0x01 => {
                        let x = u32::from_be_bytes([v[4], v[5], v[6], v[7]]) ^ MAGIC;
                        Ipv4Addr::from(x).into()
                    }
                    0x02 if v.len() >= 20 => {
                        let mut key = [0u8; 16];
                        key[..4].copy_from_slice(&MAGIC.to_be_bytes());
                        key[4..].copy_from_slice(tid);
                        let mut a = [0u8; 16];
                        for k in 0..16 {
                            a[k] = v[4 + k] ^ key[k];
                        }
                        Ipv6Addr::from(a).into()
                    }
                    _ => return None,
                };
                return Some(SocketAddr::new(ip, port));
            }
            i += 4 + alen.div_ceil(4) * 4;
        }
        None
    }
}
