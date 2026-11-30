//! SSRF 守卫（纯函数、零 IO）：只校验**模型给的** URL，绝不作用于配置里的后端地址（自建 SearXNG 常在回环）；只判字面量不解析 DNS，是输入校验不是安全边界。

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use reqwest::Url;

/// 判定模型给的 URL 是否允许抓取（生产路径不放行任何回环）；`Err` 的理由可直接展示给模型。
pub fn vet_url(u: &Url) -> Result<(), String> {
    vet_url_with(u, false)
}

/// [`vet_url`] 的可配置版本：`allow_loopback` **只**放行回环，不放行私有段/链路本地；测试专用，且是构造参数而非 env（用户配置无法绕过这道闸）。
pub fn vet_url_with(u: &Url, allow_loopback: bool) -> Result<(), String> {
    match u.scheme() {
        "http" | "https" => {}
        other => {
            return Err(format!(
                "blocked: scheme `{other}` is not allowed (only http/https)"
            ));
        }
    }

    // 任何 userinfo 都拒：`http://trusted@169.254.169.254/` 的 host 是后者。
    if !u.username().is_empty() || u.password().is_some() {
        return Err(
            "blocked: URL contains userinfo (`user@host`) — the text before `@` is not the host"
                .to_string(),
        );
    }

    let Some(host) = u.host_str() else {
        return Err("blocked: URL has no host".to_string());
    };

    // IPv6 字面量在 `url` 的 `host_str()` 里带方括号（`[::1]`）→ 剥掉再解析。
    let bare = host
        .strip_prefix('[')
        .and_then(|h| h.strip_suffix(']'))
        .unwrap_or(host);

    if let Ok(ip) = bare.parse::<IpAddr>() {
        return vet_ip(ip, allow_loopback).map_err(|why| format!("blocked: {why}"));
    }

    vet_domain(host, allow_loopback).map_err(|why| format!("blocked: {why}"))
}

/// 主机名判据。**IP 字面量不走这里**（`vet_url_with` 已先行分派）。
fn vet_domain(host: &str, allow_loopback: bool) -> Result<(), String> {
    // 末尾根点与大小写先归一，否则 `http://LOCALHOST./` 会溜过 `ends_with(".localhost")`。
    let h = host.trim_end_matches('.').to_ascii_lowercase();
    if h.is_empty() {
        return Err("empty host".to_string());
    }

    let is_localhost = h == "localhost" || h.ends_with(".localhost");
    if is_localhost {
        return if allow_loopback {
            Ok(())
        } else {
            Err(format!("`{h}` is loopback"))
        };
    }
    if h.ends_with(".local") {
        return Err(format!(
            "`{h}` is in the `*.local` (mDNS / LAN discovery) space"
        ));
    }
    // 无点单标签是内网名字：公网域名必然含点。
    if !h.contains('.') {
        return Err(format!(
            "`{h}` is a single-label host (no dot) — intranet hostnames are not fetchable"
        ));
    }
    Ok(())
}

/// IP 字面量分派。
fn vet_ip(ip: IpAddr, allow_loopback: bool) -> Result<(), String> {
    match ip {
        IpAddr::V4(v4) => vet_v4(v4, allow_loopback),
        IpAddr::V6(v6) => vet_v6(v6, allow_loopback),
    }
}

/// IPv4 段表（`Err` 带段名）；明写区间因为 `Ipv4Addr::is_private()` 少了 `100.64/10`、`192.0.0/24`、`198.18/15`。
fn vet_v4(ip: Ipv4Addr, allow_loopback: bool) -> Result<(), String> {
    if ip.is_loopback() && allow_loopback {
        return Ok(());
    }
    let blocked = match ip.octets() {
        [0, ..] => Some("0.0.0.0/8 (this network)"),
        [10, ..] => Some("10.0.0.0/8 (private)"),
        [100, 64..=127, ..] => Some("100.64.0.0/10 (CGNAT)"),
        [127, ..] => Some("127.0.0.0/8 (loopback)"),
        [169, 254, ..] => Some("169.254.0.0/16 (link-local / cloud metadata)"),
        [172, 16..=31, ..] => Some("172.16.0.0/12 (private)"),
        [192, 0, 0, ..] => Some("192.0.0.0/24 (IETF protocol assignments)"),
        [192, 168, ..] => Some("192.168.0.0/16 (private)"),
        [198, 18..=19, ..] => Some("198.18.0.0/15 (benchmarking)"),
        [224..=239, ..] => Some("224.0.0.0/4 (multicast)"),
        [240..=255, ..] => Some("240.0.0.0/4 (reserved / broadcast)"),
        _ => None,
    };
    match blocked {
        Some(range) => Err(format!("`{ip}` is in {range}")),
        None => Ok(()),
    }
}

/// IPv6 判据。**顺序是关键**，见下面 `to_ipv4()` 那段的注释。
fn vet_v6(ip: Ipv6Addr, allow_loopback: bool) -> Result<(), String> {
    if ip.is_unspecified() {
        return Err("`::` (unspecified address)".to_string());
    }
    if ip.is_loopback() {
        return if allow_loopback {
            Ok(())
        } else {
            Err("`::1` is loopback".to_string())
        };
    }

    // IPv4-mapped（`::ffff:a.b.c.d`）在 TCP 层就是那个 v4 地址，必须递归按 v4 判；`to_ipv4()` 比 `to_ipv4_mapped()` 更宽，且须放在 `::1` 之后、fc00::/7 之前。
    if let Some(v4) = ip.to_ipv4() {
        return vet_v4(v4, allow_loopback)
            .map_err(|why| format!("`{ip}` is IPv4-mapped (`::ffff:…`) and maps to {why}"));
    }

    let seg = ip.segments();
    if seg[0] & 0xff00 == 0xff00 {
        return Err(format!("`{ip}` is in ff00::/8 (multicast)"));
    }
    if seg[0] & 0xfe00 == 0xfc00 {
        return Err(format!("`{ip}` is in fc00::/7 (unique local)"));
    }
    if seg[0] & 0xffc0 == 0xfe80 {
        return Err(format!("`{ip}` is in fe80::/10 (link-local)"));
    }
    Ok(())
}
