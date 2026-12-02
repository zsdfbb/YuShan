//! iLink 协议类型：只做 serde，不含业务判断。

use serde::{Deserialize, Serialize};

use crate::config::CHANNEL_VERSION;

pub const BOT_AGENT: &str = "ys-weixin-channel/0.0.2";
pub const SESSION_EXPIRED_CODE: i64 = -14;

/// MessageItemType：IMAGE=2 VOICE=3 FILE=4 VIDEO=5
pub const ITEM_TYPE_IMAGE: i32 = 2;
pub const ITEM_TYPE_VOICE: i32 = 3;
pub const ITEM_TYPE_FILE: i32 = 4;
pub const ITEM_TYPE_VIDEO: i32 = 5;

/// UploadMediaType：IMAGE=1 VIDEO=2 FILE=3
pub const UPLOAD_TYPE_IMAGE: i32 = 1;
pub const UPLOAD_TYPE_VIDEO: i32 = 2;
pub const UPLOAD_TYPE_FILE: i32 = 3;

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

/// CDN 媒体引用。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CDNMedia {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub encrypt_query_param: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub aes_key: Option<String>,
    /// 0 = 只加密 fileid，1 = 打包缩略图/中图等信息。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub encrypt_type: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub full_url: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ImageItem {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub media: Option<CDNMedia>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thumb_media: Option<CDNMedia>,
    /// 原图 AES-128 key 的 hex 字符串，入站解密优先于 media.aes_key。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub aeskey: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mid_size: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thumb_size: Option<u64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct VoiceItem {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub media: Option<CDNMedia>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub encode_type: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sample_rate: Option<i32>,
    /// 语音长度（毫秒）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub playtime: Option<u64>,
    /// 服务端语音转文字结果。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct FileItem {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub media: Option<CDNMedia>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub md5: Option<String>,
    /// 明文字节数的字符串形式（协议里是 string）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub len: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct VideoItem {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub media: Option<CDNMedia>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub video_size: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub play_length: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thumb_media: Option<CDNMedia>,
}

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

/// 请求 CDN 上传预签名 URL。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct GetUploadUrlReq {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub filekey: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub media_type: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to_user_id: Option<String>,
    /// 原文件明文大小。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rawsize: Option<u64>,
    /// 原文件明文 MD5。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rawfilemd5: Option<String>,
    /// 原文件密文大小（AES-128-ECB 加密后）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub filesize: Option<u64>,
    /// 不需要缩略图上传 URL。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub no_need_thumb: Option<bool>,
    /// 加密 key（hex）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub aeskey: Option<String>,
    #[serde(default)]
    pub base_info: BaseInfo,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct GetUploadUrlResp {
    #[serde(default)]
    pub ret: Option<i64>,
    #[serde(default)]
    pub errcode: Option<i64>,
    #[serde(default)]
    pub errmsg: Option<String>,
    /// 原图上传加密参数。
    #[serde(default)]
    pub upload_param: Option<String>,
    /// 完整上传 URL（服务端直接返回）。
    #[serde(default)]
    pub upload_full_url: Option<String>,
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

#[derive(Debug, Clone, Default, Deserialize)]
pub struct QRStatusResp {
    #[serde(default)]
    pub ret: Option<i64>,
    #[serde(default)]
    pub errcode: Option<i64>,
    #[serde(default)]
    pub errmsg: Option<String>,
    #[serde(default, deserialize_with = "de_status")]
    pub status: LoginStatus,
    #[serde(default)]
    pub bot_token: Option<String>,
    #[serde(default)]
    pub ilink_user_id: Option<String>,
    #[serde(default)]
    pub baseurl: Option<String>,
    #[serde(default)]
    pub redirect_host: Option<String>,
}

/// 扫码状态机取值。
///
/// 服务端会下发 `confirmed_but_need_verifycode` 这类复合状态，故按前缀降级到原子状态。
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

impl LoginStatus {
    pub fn parse(raw: &str) -> Self {
        let lower = raw.trim().to_ascii_lowercase();
        if lower.contains("need_verifycode") {
            return Self::NeedVerifycode;
        }
        match lower.as_str() {
            "wait" => Self::Wait,
            "scaned" => Self::Scaned,
            "confirmed" => Self::Confirmed,
            "expired" => Self::Expired,
            "scaned_but_redirect" => Self::ScanedButRedirect,
            "verify_code_blocked" => Self::VerifyCodeBlocked,
            "binded_redirect" => Self::BindedRedirect,
            _ => Self::Unknown,
        }
    }
}

/// body 业务码命中 -14 即登录失效。
pub fn is_session_expired(ret: Option<i64>, errcode: Option<i64>) -> bool {
    ret == Some(SESSION_EXPIRED_CODE) || errcode == Some(SESSION_EXPIRED_CODE)
}

fn de_status<'de, D: serde::Deserializer<'de>>(d: D) -> Result<LoginStatus, D::Error> {
    let raw = Option::<String>::deserialize(d)?;
    Ok(raw.as_deref().map(LoginStatus::parse).unwrap_or_default())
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
            ("wait", LoginStatus::Wait),
            ("scaned", LoginStatus::Scaned),
            ("confirmed", LoginStatus::Confirmed),
            ("expired", LoginStatus::Expired),
            ("scaned_but_redirect", LoginStatus::ScanedButRedirect),
            ("need_verifycode", LoginStatus::NeedVerifycode),
            ("verify_code_blocked", LoginStatus::VerifyCodeBlocked),
            ("binded_redirect", LoginStatus::BindedRedirect),
            ("whatever", LoginStatus::Unknown),
        ] {
            assert_eq!(LoginStatus::parse(s), want, "{s}");
            assert_eq!(
                serde_json::from_str::<LoginStatus>(&format!("\"{s}\"")).unwrap(),
                want
            );
        }
    }

    #[test]
    fn status_with_pin_suffix_degrades_to_need_verifycode() {
        for s in ["need_verifycode", "confirmed_but_need_verifycode"] {
            let resp: QRStatusResp =
                serde_json::from_str(&format!(r#"{{"ret":0,"status":"{s}"}}"#)).unwrap();
            assert_eq!(resp.status, LoginStatus::NeedVerifycode, "{s}");
        }
        let resp: QRStatusResp = serde_json::from_str(r#"{"ret":0}"#).unwrap();
        assert_eq!(resp.status, LoginStatus::Unknown);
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

    fn sample_media() -> CDNMedia {
        CDNMedia {
            encrypt_query_param: Some("param=1".into()),
            aes_key: Some("00112233".into()),
            encrypt_type: Some(1),
            full_url: Some("https://cdn/x".into()),
        }
    }

    #[test]
    fn cdn_media_roundtrip() {
        let media = sample_media();
        let json = serde_json::to_string(&media).unwrap();
        assert_eq!(
            serde_json::from_str::<CDNMedia>(&json).unwrap().aes_key,
            media.aes_key
        );
        assert_eq!(
            serde_json::from_str::<CDNMedia>(&json)
                .unwrap()
                .encrypt_type,
            Some(1)
        );
        assert_eq!(
            serde_json::from_str::<CDNMedia>(&json).unwrap().full_url,
            media.full_url
        );
        assert_eq!(
            serde_json::from_str::<CDNMedia>(&json)
                .unwrap()
                .encrypt_query_param,
            media.encrypt_query_param
        );
    }

    #[test]
    fn image_item_roundtrip() {
        let item = ImageItem {
            media: Some(sample_media()),
            thumb_media: Some(sample_media()),
            aeskey: Some("aabbcc".into()),
            url: Some("https://cdn/img".into()),
            mid_size: Some(4096),
            thumb_size: Some(512),
        };
        let json = serde_json::to_string(&item).unwrap();
        let back: ImageItem = serde_json::from_str(&json).unwrap();
        assert_eq!(back.aeskey.as_deref(), Some("aabbcc"));
        assert_eq!(back.mid_size, Some(4096));
        assert_eq!(back.thumb_size, Some(512));
        assert_eq!(back.url.as_deref(), Some("https://cdn/img"));
        assert_eq!(back.media.unwrap().aes_key.as_deref(), Some("00112233"));
        assert_eq!(back.thumb_media.unwrap().encrypt_type, Some(1));
    }

    #[test]
    fn file_item_len_is_string() {
        let item: FileItem =
            serde_json::from_str(r#"{"file_name":"a.pdf","len":"12345"}"#).unwrap();
        assert_eq!(item.len.as_deref(), Some("12345"));
        let json = serde_json::to_string(&item).unwrap();
        assert!(json.contains(r#""len":"12345""#), "{json}");
        assert!(
            serde_json::from_str::<FileItem>(r#"{"len":12345}"#).is_err(),
            "数字形式的 len 不应被接受"
        );
    }

    #[test]
    fn voice_item_text_roundtrip() {
        let item = VoiceItem {
            media: Some(sample_media()),
            encode_type: Some(4),
            sample_rate: Some(16000),
            playtime: Some(1200),
            text: Some("语音转文字".into()),
        };
        let json = serde_json::to_string(&item).unwrap();
        let back: VoiceItem = serde_json::from_str(&json).unwrap();
        assert_eq!(back.text.as_deref(), Some("语音转文字"));
        assert_eq!(back.playtime, Some(1200));
        assert_eq!(back.sample_rate, Some(16000));
        assert_eq!(back.encode_type, Some(4));
        assert!(back.media.is_some());
    }

    #[test]
    fn video_item_roundtrip() {
        let item = VideoItem {
            media: Some(sample_media()),
            video_size: Some(8192),
            play_length: Some(3000),
            thumb_media: Some(sample_media()),
        };
        let json = serde_json::to_string(&item).unwrap();
        let back: VideoItem = serde_json::from_str(&json).unwrap();
        assert_eq!(back.video_size, Some(8192));
        assert_eq!(back.play_length, Some(3000));
        assert!(back.media.is_some());
        assert!(back.thumb_media.is_some());
    }

    #[test]
    fn missing_media_fields_use_default() {
        let item: MessageItem = serde_json::from_str(r#"{"type":2}"#).unwrap();
        assert_eq!(item.item_type, Some(ITEM_TYPE_IMAGE));
        assert!(item.image_item.is_none());

        let item: MessageItem = serde_json::from_str(r#"{"type":2,"image_item":{}}"#).unwrap();
        let image = item.image_item.unwrap();
        assert!(image.media.is_none());
        assert!(image.aeskey.is_none());
        assert!(image.mid_size.is_none());
        assert_eq!(serde_json::to_string(&image).unwrap(), "{}");
    }

    #[test]
    fn unknown_fields_are_ignored() {
        let item: ImageItem = serde_json::from_str(r#"{"aeskey":"ff","bogus":123}"#).unwrap();
        assert_eq!(item.aeskey.as_deref(), Some("ff"));

        let resp: GetUploadUrlResp =
            serde_json::from_str(r#"{"ret":0,"upload_full_url":"https://u","extra":{"x":1}}"#)
                .unwrap();
        assert_eq!(resp.upload_full_url.as_deref(), Some("https://u"));
    }

    #[test]
    fn get_upload_url_req_serializes_expected_keys() {
        let req = GetUploadUrlReq {
            filekey: Some("k1".into()),
            media_type: Some(UPLOAD_TYPE_IMAGE),
            to_user_id: Some("u1".into()),
            rawsize: Some(100),
            rawfilemd5: Some("md5".into()),
            filesize: Some(112),
            no_need_thumb: Some(true),
            aeskey: Some("aes".into()),
            base_info: BaseInfo::default(),
        };
        let value = serde_json::to_value(&req).unwrap();
        let obj = value.as_object().unwrap();
        for key in [
            "filekey",
            "media_type",
            "to_user_id",
            "rawsize",
            "rawfilemd5",
            "filesize",
            "no_need_thumb",
            "aeskey",
        ] {
            assert!(obj.contains_key(key), "缺少键 {key}");
        }
        assert_eq!(value["media_type"], serde_json::json!(1));
        assert_eq!(value["rawsize"], serde_json::json!(100));
        assert_eq!(value["no_need_thumb"], serde_json::json!(true));
        assert_eq!(
            value["base_info"]["channel_version"],
            serde_json::json!(CHANNEL_VERSION)
        );
    }

    #[test]
    fn get_upload_url_resp_parses_both_url_forms() {
        let full: GetUploadUrlResp =
            serde_json::from_str(r#"{"ret":0,"upload_full_url":"https://u/full"}"#).unwrap();
        assert_eq!(full.upload_full_url.as_deref(), Some("https://u/full"));
        assert!(full.upload_param.is_none());

        let param: GetUploadUrlResp =
            serde_json::from_str(r#"{"ret":0,"upload_param":"p=1"}"#).unwrap();
        assert_eq!(param.upload_param.as_deref(), Some("p=1"));
        assert!(param.upload_full_url.is_none());
    }
}
