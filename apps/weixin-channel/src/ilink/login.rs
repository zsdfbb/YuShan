//! 扫码登录 8 态机。

use std::io::Write;

use super::proto::{LoginStatus, QRStatusResp, is_session_expired};
use super::{IlinkClient, IlinkError};

const POLL_INTERVAL: std::time::Duration = std::time::Duration::from_secs(1);
const MAX_REFRESH: u32 = 3;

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
) -> Result<LoginOutcome, IlinkError> {
    let home = client.base_url().to_string();
    let mut host = home.clone();
    let mut refresh = 0u32;
    let mut qrcode = String::new();

    loop {
        if qrcode.is_empty() {
            let qr = client.get_bot_qrcode().await?;
            if qr.qrcode.is_empty() {
                return Ok(LoginOutcome::Blocked("服务端未返回二维码".into()));
            }
            let _ = writeln!(out, "请用微信扫描二维码登录：{}", qr.qrcode_img_content);
            let _ = out.flush();
            qrcode = qr.qrcode;
            host = home.clone();
        }

        tokio::time::sleep(POLL_INTERVAL).await;
        let alt = (host != home).then_some(host.as_str());
        let resp = client.get_qrcode_status(&qrcode, alt).await?;
        match resp.status {
            LoginStatus::Wait | LoginStatus::Unknown => {}
            LoginStatus::Scaned => {
                let _ = writeln!(out, "已扫码，等待手机确认");
                let _ = out.flush();
            }
            LoginStatus::ScanedButRedirect => {
                if let Some(h) = resp.redirect_host.as_deref().filter(|h| !h.is_empty()) {
                    let _ = writeln!(out, "切换轮询主机：{h}");
                    let _ = out.flush();
                    host = h.to_string();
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
                let _ = writeln!(out, "需要输入验证码，请在手机端完成");
                let _ = out.flush();
            }
            LoginStatus::VerifyCodeBlocked | LoginStatus::BindedRedirect => {
                return Ok(LoginOutcome::Blocked(format!("{:?}", resp.status)));
            }
        }

        if refresh > MAX_REFRESH {
            return Ok(LoginOutcome::Expired);
        }
    }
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
}
