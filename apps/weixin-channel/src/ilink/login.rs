//! 扫码登录 8 态机。

use std::io::Write;

#[cfg(test)]
use super::proto::is_session_expired;
use super::proto::{LoginStatus, QRStatusResp};
use super::{IlinkClient, IlinkError};

const POLL_INTERVAL: std::time::Duration = std::time::Duration::from_secs(1);
const MAX_REFRESH: u32 = 3;

/// 向用户取配对码；返回空串表示未填。
pub type LoginPrompt = dyn FnMut(&str) -> std::io::Result<String>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LoginOutcome {
    Confirmed {
        bot_token: String,
        ilink_user_id: String,
        base_url: String,
    },
    /// 二维码刷新超 3 次。
    Expired,
    Blocked(String),
}

pub async fn login_flow(
    client: &IlinkClient,
    out: &mut impl Write,
    prompt: &mut LoginPrompt,
) -> Result<LoginOutcome, IlinkError> {
    let home = client.base_url().to_string();
    let mut host = home.clone();
    let mut refresh = 0u32;
    let mut qrcode = String::new();
    let mut pending_code: Option<String> = None;

    loop {
        if qrcode.is_empty() {
            let qr = client.get_bot_qrcode().await?;
            if qr.qrcode.is_empty() {
                return Ok(LoginOutcome::Blocked("服务端未返回二维码".into()));
            }
            announce_qrcode(out, &qr.qrcode_img_content);
            let _ = out.flush();
            qrcode = qr.qrcode;
            host = home.clone();
            pending_code = None;
        }

        tokio::time::sleep(POLL_INTERVAL).await;
        let alt = (host != home).then_some(host.as_str());
        let resp = client
            .get_qrcode_status(&qrcode, pending_code.as_deref(), alt)
            .await?;
        match resp.status {
            LoginStatus::Wait | LoginStatus::Unknown => {}
            LoginStatus::Scaned => {
                pending_code = None;
                let _ = writeln!(out, "已扫码，等待手机确认");
                let _ = out.flush();
            }
            LoginStatus::ScanedButRedirect => {
                if let Some(h) = resp.redirect_host.as_deref().filter(|h| !h.is_empty()) {
                    let next = with_scheme(h);
                    let _ = writeln!(out, "切换轮询主机：{next}");
                    let _ = out.flush();
                    host = next;
                }
            }
            LoginStatus::Confirmed => match confirmed(resp, &host) {
                Some(outcome) => return Ok(outcome),
                None => refresh += 1,
            },
            LoginStatus::Expired => {
                qrcode.clear();
                refresh += 1;
            }
            LoginStatus::NeedVerifycode => {
                let ask = if pending_code.is_some() {
                    "数字不匹配，请重新输入手机微信显示的数字："
                } else {
                    "请输入手机微信显示的数字："
                };
                let input = prompt(ask)?;
                let code = input.trim();
                pending_code = (!code.is_empty()).then(|| code.to_string());
            }
            LoginStatus::VerifyCodeBlocked => {
                let _ = writeln!(out, "数字错误次数过多，刷新二维码");
                let _ = out.flush();
                qrcode.clear();
                pending_code = None;
                refresh += 1;
            }
            LoginStatus::BindedRedirect => {
                return Ok(LoginOutcome::Blocked(
                    "该 ClawBot 已绑定其它 agent 实例，先解绑再登录".into(),
                ));
            }
        }

        if refresh > MAX_REFRESH {
            return Ok(LoginOutcome::Expired);
        }
    }
}

/// `redirect_host` 是裸主机（`host:port`），缺 scheme 时补 `https`。
fn with_scheme(host: &str) -> String {
    if host.contains("://") {
        host.to_string()
    } else {
        format!("https://{host}")
    }
}

/// 画码失败也照样给 URL：终端不支持块字符、管道输出时用户还能手抄。
fn announce_qrcode(out: &mut impl Write, url: &str) {
    if let Some(art) = crate::qr::render_terminal(url) {
        let _ = write!(out, "{art}");
        let _ = out.flush();
    }
    let _ = writeln!(out, "若二维码无法显示或被遮挡，用浏览器打开：{url}");
}

fn confirmed(resp: QRStatusResp, host: &str) -> Option<LoginOutcome> {
    let bot_token = resp.bot_token.filter(|t| !t.is_empty())?;
    let ilink_user_id = resp.ilink_user_id.filter(|u| !u.is_empty())?;
    let base_url = resp
        .baseurl
        .filter(|b| !b.is_empty())
        .unwrap_or_else(|| host.to_string());
    Some(LoginOutcome::Confirmed {
        bot_token,
        ilink_user_id,
        base_url,
    })
}

#[cfg(test)]
pub(super) fn check_expired(resp: &QRStatusResp) -> Result<(), IlinkError> {
    if is_session_expired(resp.ret, resp.errcode) {
        Err(IlinkError::SessionExpired)
    } else {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn resp(status: LoginStatus) -> QRStatusResp {
        QRStatusResp {
            status,
            ..Default::default()
        }
    }

    #[test]
    fn confirmed_needs_token_and_user() {
        let mut r = resp(LoginStatus::Confirmed);
        assert!(confirmed(r.clone(), "https://a").is_none());
        r.bot_token = Some("t".into());
        assert!(confirmed(r.clone(), "https://a").is_none());
        r.ilink_user_id = Some("u".into());
        assert_eq!(
            confirmed(r.clone(), "https://a"),
            Some(LoginOutcome::Confirmed {
                bot_token: "t".into(),
                ilink_user_id: "u".into(),
                base_url: "https://a".into()
            })
        );
        r.baseurl = Some("https://b".into());
        assert_eq!(
            confirmed(r, "https://a"),
            Some(LoginOutcome::Confirmed {
                bot_token: "t".into(),
                ilink_user_id: "u".into(),
                base_url: "https://b".into()
            })
        );
    }

    #[test]
    fn expired_code_is_session_expiry() {
        let mut r = resp(LoginStatus::Unknown);
        r.errcode = Some(-14);
        assert!(matches!(check_expired(&r), Err(IlinkError::SessionExpired)));
        r.errcode = Some(0);
        assert!(check_expired(&r).is_ok());
    }

    #[test]
    fn announce_prints_qr_and_url() {
        for url in [
            "https://ilinkai.weixin.qq.com/ilink/q/abc123",
            "",
            &"a".repeat(5000),
        ] {
            let mut out = Vec::new();
            announce_qrcode(&mut out, url);
            let printed = String::from_utf8(out).expect("输出为 UTF-8");
            assert!(printed.contains(url), "URL 必须在：{printed}");
            let has_blocks = printed.contains(['▀', '▄', '█']);
            assert_eq!(
                has_blocks,
                !url.is_empty() && url.len() < 100,
                "块字符只在可编码时出现"
            );
        }
    }

    #[test]
    fn refresh_limit_is_three() {
        let mut refresh = 0u32;
        let mut rounds = 0;
        loop {
            refresh += 1;
            rounds += 1;
            if refresh > MAX_REFRESH {
                break;
            }
        }
        assert_eq!(rounds, 4);
    }

    #[test]
    fn redirect_host_gets_https_scheme() {
        assert_eq!(with_scheme("h.example.com"), "https://h.example.com");
        assert_eq!(
            with_scheme("h.example.com:8443"),
            "https://h.example.com:8443"
        );
        assert_eq!(with_scheme("http://h"), "http://h");
    }
}
