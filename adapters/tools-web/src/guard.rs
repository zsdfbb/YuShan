//! SSRF 守卫（纯函数、零 IO）：只校验**模型给的** URL，绝不作用于配置里的后端地址；只判字面量不解析 DNS，是输入校验不是安全边界。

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
                "拒绝：scheme `{other}` 不允许（只允许 http/https）"
            ));
        }
    }

    // 任何 userinfo 都拒：`http://trusted@169.254.169.254/` 的 host 是后者。
    if !u.username().is_empty() || u.password().is_some() {
        return Err(
            "拒绝：URL 含 userinfo（`user@host`）—— `@` 之前的文字不是 host"
                .to_string(),
        );
    }

    let Some(host) = u.host_str() else {
        return Err("拒绝：URL 没有 host".to_string());
    };

    // IPv6 字面量在 `url` 的 `host_str()` 里带方括号（`[::1]`）→ 剥掉再解析。
    let bare = host
        .strip_prefix('[')
        .and_then(|h| h.strip_suffix(']'))
        .unwrap_or(host);

    if let Ok(ip) = bare.parse::<IpAddr>() {
        return vet_ip(ip, allow_loopback).map_err(|why| format!("拒绝：{why}"));
    }

    vet_domain(host, allow_loopback).map_err(|why| format!("拒绝：{why}"))
}

/// 主机名判据。**IP 字面量不走这里**（`vet_url_with` 已先行分派）。
fn vet_domain(host: &str, allow_loopback: bool) -> Result<(), String> {
    // 末尾根点与大小写先归一，否则 `http://LOCALHOST./` 会溜过 `ends_with(".localhost")`。
    let h = host.trim_end_matches('.').to_ascii_lowercase();
    if h.is_empty() {
        return Err("空 host".to_string());
    }

    let is_localhost = h == "localhost" || h.ends_with(".localhost");
    if is_localhost {
        return if allow_loopback {
            Ok(())
        } else {
            Err(format!("`{h}` 是回环地址"))
        };
    }
    if h.ends_with(".local") {
        return Err(format!(
            "`{h}` 属于 `*.local`（mDNS / 局域网发现）段"
        ));
    }
    // 无点单标签是内网名字：公网域名必然含点。
    if !h.contains('.') {
        return Err(format!(
            "`{h}` 是单标签主机名（没有点）—— 内网主机名不可抓取"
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
        [0, ..] => Some("0.0.0.0/8（本网络）"),
        [10, ..] => Some("10.0.0.0/8（私有）"),
        [100, 64..=127, ..] => Some("100.64.0.0/10（CGNAT）"),
        [127, ..] => Some("127.0.0.0/8（回环）"),
        [169, 254, ..] => Some("169.254.0.0/16（链路本地 / 云元数据）"),
        [172, 16..=31, ..] => Some("172.16.0.0/12（私有）"),
        [192, 0, 0, ..] => Some("192.0.0.0/24（IETF 协议保留）"),
        [192, 168, ..] => Some("192.168.0.0/16（私有）"),
        [198, 18..=19, ..] => Some("198.18.0.0/15（基准测试）"),
        [224..=239, ..] => Some("224.0.0.0/4（多播）"),
        [240..=255, ..] => Some("240.0.0.0/4（保留 / 广播）"),
        _ => None,
    };
    match blocked {
        Some(range) => Err(format!("`{ip}` 位于 {range}")),
        None => Ok(()),
    }
}

/// IPv6 判据。**顺序是关键**，见下面 `to_ipv4()` 那段的注释。
fn vet_v6(ip: Ipv6Addr, allow_loopback: bool) -> Result<(), String> {
    if ip.is_unspecified() {
        return Err("`::`（未指定地址）".to_string());
    }
    if ip.is_loopback() {
        return if allow_loopback {
            Ok(())
        } else {
            Err("`::1` 是回环地址".to_string())
        };
    }

    // IPv4-mapped（`::ffff:a.b.c.d`）在 TCP 层就是那个 v4 地址，必须递归按 v4 判；`to_ipv4()` 比 `to_ipv4_mapped()` 更宽，且须放在 `::1` 之后、fc00::/7 之前。
    if let Some(v4) = ip.to_ipv4() {
        return vet_v4(v4, allow_loopback)
            .map_err(|why| format!("`{ip}` 是 IPv4-mapped（`::ffff:…`），映射到 {why}"));
    }

    let seg = ip.segments();
    if seg[0] & 0xff00 == 0xff00 {
        return Err(format!("`{ip}` 位于 ff00::/8（多播）"));
    }
    if seg[0] & 0xfe00 == 0xfc00 {
        return Err(format!("`{ip}` 位于 fc00::/7（唯一本地）"));
    }
    if seg[0] & 0xffc0 == 0xfe80 {
        return Err(format!("`{ip}` 位于 fe80::/10（链路本地）"));
    }
    Ok(())
}
