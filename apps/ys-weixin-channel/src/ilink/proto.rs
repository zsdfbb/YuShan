//! iLink 协议类型：只做 serde，不含业务判断。

use serde::{Deserialize, Serialize};

use crate::config::CHANNEL_VERSION;

pub const BOT_AGENT: &str = "ys-weixin-channel/0.0.2";
pub const SESSION_EXPIRED_CODE: i64 = -14;

/// 每个 POST body 都带的公共字段。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BaseInfo {
    pub channel_version: String,
    pub bot_agent: String,
}

impl Default for BaseInfo {
    fn default() -> Self {
        Self {
            channel_version: CHANNEL_VERSION.to_string(),
            bot_agent: BOT_AGENT.to_string(),
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct GetUpdatesReq {
    #[serde(default)]
    pub get_updates_buf: String,
    #[serde(default)]
    pub base_info: BaseInfo,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct GetUpdatesResp {
    #[serde(default)]
    pub ret: Option<i64>,
    #[serde(default)]
    pub errcode: Option<i64>,
    #[serde(default)]
    pub errmsg: Option<String>,
    #[serde(default)]
    pub msgs: Vec<WeixinMessage>,
    #[serde(default)]
    pub get_updates_buf: Option<String>,
    #[serde(default)]
    pub longpolling_timeout_ms: Option<u64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct WeixinMessage {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seq: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message_id: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from_user_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to_user_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub create_time_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message_type: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message_state: Option<i32>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub item_list: Vec<MessageItem>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_token: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_id: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct MessageItem {
    #[serde(rename = "type", default, skip_serializing_if = "Option::is_none")]
    pub item_type: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text_item: Option<TextItem>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image_item: Option<ImageItem>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub voice_item: Option<VoiceItem>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file_item: Option<FileItem>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub video_item: Option<VideoItem>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TextItem {
    #[serde(default)]
    pub text: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ImageItem {}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct VoiceItem {}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct FileItem {}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct VideoItem {}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SendMessageReq {
    pub msg: WeixinMessage,
    #[serde(default)]
    pub base_info: BaseInfo,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SendMessageResp {
    #[serde(default)]
    pub ret: Option<i64>,
    #[serde(default)]
    pub errcode: Option<i64>,
    #[serde(default)]
    pub errmsg: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GetConfigReq {
    pub ilink_user_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_token: Option<String>,
    #[serde(default)]
    pub base_info: BaseInfo,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct GetConfigResp {
    #[serde(default)]
    pub ret: Option<i64>,
    #[serde(default)]
    pub errcode: Option<i64>,
    #[serde(default)]
    pub errmsg: Option<String>,
    #[serde(default)]
    pub typing_ticket: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SendTypingReq {
    pub ilink_user_id: String,
    pub typing_ticket: String,
    /// 1 = 开始输入，2 = 停止输入。
    pub status: i32,
    #[serde(default)]
    pub base_info: BaseInfo,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SendTypingResp {
    #[serde(default)]
    pub ret: Option<i64>,
    #[serde(default)]
    pub errcode: Option<i64>,
    #[serde(default)]
    pub errmsg: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct QRCodeResp {
    #[serde(default)]
    pub ret: Option<i64>,
    #[serde(default)]
    pub errcode: Option<i64>,
    #[serde(default)]
    pub errmsg: Option<String>,
    #[serde(default)]
    pub qrcode: String,
    #[serde(default)]
    pub qrcode_img_content: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QRStatusReq {
    pub qrcode: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct QRStatusResp {
    #[serde(default)]
    pub ret: Option<i64>,
    #[serde(default)]
    pub errcode: Option<i64>,
    #[serde(default)]
    pub errmsg: Option<String>,
    #[serde(default)]
    pub status: LoginStatus,
    #[serde(default)]
    pub bot_token: Option<String>,
    #[serde(default)]
    pub ilink_bot_id: Option<String>,
    #[serde(default)]
    pub ilink_user_id: Option<String>,
    #[serde(default)]
    pub baseurl: Option<String>,
    #[serde(default)]
    pub redirect_host: Option<String>,
}

/// 扫码状态机取值。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LoginStatus {
    Wait,
    Scaned,
    Confirmed,
    Expired,
    ScanedButRedirect,
    NeedVerifycode,
    VerifyCodeBlocked,
    BindedRedirect,
    #[default]
    #[serde(other)]
    Unknown,
}

/// body 业务码命中 -14 即登录失效。
pub fn is_session_expired(ret: Option<i64>, errcode: Option<i64>) -> bool {
    ret == Some(SESSION_EXPIRED_CODE) || errcode == Some(SESSION_EXPIRED_CODE)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_expired_reads_both_codes() {
        assert!(is_session_expired(Some(-14), None));
        assert!(is_session_expired(None, Some(-14)));
        assert!(!is_session_expired(Some(0), Some(0)));
        assert!(!is_session_expired(None, None));
    }

    #[test]
    fn login_status_takes_eight_values_plus_unknown() {
        for (s, want) in [
            ("\"wait\"", LoginStatus::Wait),
            ("\"scaned\"", LoginStatus::Scaned),
            ("\"confirmed\"", LoginStatus::Confirmed),
            ("\"expired\"", LoginStatus::Expired),
            ("\"scaned_but_redirect\"", LoginStatus::ScanedButRedirect),
            ("\"need_verifycode\"", LoginStatus::NeedVerifycode),
            ("\"verify_code_blocked\"", LoginStatus::VerifyCodeBlocked),
            ("\"binded_redirect\"", LoginStatus::BindedRedirect),
            ("\"whatever\"", LoginStatus::Unknown),
        ] {
            assert_eq!(serde_json::from_str::<LoginStatus>(s).unwrap(), want, "{s}");
        }
    }

    #[test]
    fn message_tolerates_missing_fields() {
        let msg: WeixinMessage = serde_json::from_str(r#"{"message_id":7}"#).unwrap();
        assert_eq!(msg.message_id, Some(7));
        assert!(msg.from_user_id.is_none());
        assert!(msg.item_list.is_empty());

        let msg: WeixinMessage = serde_json::from_str(
            r#"{"from_user_id":"u1","group_id":"g1","context_token":"c1",
                "item_list":[{"type":1,"text_item":{"text":"hi"}}]}"#,
        )
        .unwrap();
        assert_eq!(msg.group_id.as_deref(), Some("g1"));
        assert_eq!(msg.item_list[0].text_item.as_ref().unwrap().text, "hi");
    }
}
