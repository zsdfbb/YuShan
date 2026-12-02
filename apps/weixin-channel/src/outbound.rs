//! 出站：markdown 降级 → 分段 → 串行发送，以及 typing 心跳的时间判定。

#![allow(dead_code)]

use std::time::Duration;

use crate::config::{TYPING_INTERVAL_SECS, TYPING_MAX_SECS};
use crate::ilink::{IlinkClient, IlinkError, MessageItem, SendTypingReq, TextItem, WeixinMessage};
use crate::render::{degrade_markdown, split_message};

/// 段间隔：连续消息需要间隔，否则服务端节流。
const SEGMENT_GAP: Duration = Duration::from_millis(80);
/// message_type：1 = 用户，2 = BOT。
const MSG_TYPE_BOT: i32 = 2;
/// message_state：2 = FINISH。
const MSG_STATE_FINISH: i32 = 2;
/// item type：1 = 文本。
const ITEM_TYPE_TEXT: i32 = 1;
const TYPING_START: i32 = 1;
const TYPING_STOP: i32 = 2;

/// 降级 + 分段；全空白 ⇒ 空 vec（一条都不发）。
pub fn plan_segments(text: &str, limit: usize) -> Vec<String> {
    let degraded = degrade_markdown(text);
    if degraded.trim().is_empty() {
        return Vec::new();
    }
    split_message(&degraded, limit)
}

/// 分段串行发送；段间 80ms。返回实际发出的段数。
pub async fn send_text(
    client: &IlinkClient,
    to_user_id: &str,
    context_token: &str,
    text: &str,
    limit: usize,
) -> Result<usize, IlinkError> {
    let segments = plan_segments(text, limit);
    for (index, segment) in segments.iter().enumerate() {
        if index > 0 {
            tokio::time::sleep(SEGMENT_GAP).await;
        }
        client
            .send_message(&text_message(to_user_id, context_token, segment.clone()))
            .await?;
    }
    Ok(segments.len())
}

/// typing 该不该在 `elapsed_secs` 这一刻发：间隔满 25s 且累计未到 150s。
pub fn typing_should_fire(elapsed_secs: u64, last_sent: u64) -> bool {
    elapsed_secs < TYPING_MAX_SECS && elapsed_secs.saturating_sub(last_sent) >= TYPING_INTERVAL_SECS
}

/// 发送「正在输入」。
pub async fn send_typing(
    client: &IlinkClient,
    ilink_user_id: &str,
    ticket: &str,
    typing: bool,
) -> Result<(), IlinkError> {
    let req = SendTypingReq {
        ilink_user_id: ilink_user_id.to_string(),
        typing_ticket: ticket.to_string(),
        status: if typing { TYPING_START } else { TYPING_STOP },
        base_info: Default::default(),
    };
    client.send_typing(&req).await
}

fn text_message(to_user_id: &str, context_token: &str, text: String) -> WeixinMessage {
    WeixinMessage {
        to_user_id: Some(to_user_id.to_string()),
        client_id: Some(crate::ilink::new_client_id()),
        context_token: Some(context_token.to_string()),
        message_type: Some(MSG_TYPE_BOT),
        message_state: Some(MSG_STATE_FINISH),
        item_list: vec![MessageItem {
            item_type: Some(ITEM_TYPE_TEXT),
            text_item: Some(TextItem { text }),
            ..MessageItem::default()
        }],
        ..WeixinMessage::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::MAX_GRAPHEMES;

    #[test]
    fn plan_segments_blank_sends_nothing() {
        assert!(plan_segments("", MAX_GRAPHEMES).is_empty());
        assert!(plan_segments("   \n\t ", MAX_GRAPHEMES).is_empty());
    }

    #[test]
    fn plan_segments_degrades_then_keeps_single_segment() {
        assert_eq!(
            plan_segments("**粗体**", MAX_GRAPHEMES),
            vec!["粗体".to_string()]
        );
        assert_eq!(
            plan_segments("看![图](http://a/b.png)吧", MAX_GRAPHEMES),
            vec!["看吧".to_string()]
        );
    }

    #[test]
    fn plan_segments_splits_over_limit() {
        let text = "a".repeat(MAX_GRAPHEMES + 10);
        let segments = plan_segments(&text, MAX_GRAPHEMES);
        assert!(
            segments.len() >= 2,
            "越界文本应切多段，实际 {}",
            segments.len()
        );
        assert_eq!(segments.concat(), text, "拼接后应还原");
        for segment in &segments {
            assert!(segment.chars().count() <= MAX_GRAPHEMES, "段内字符越界");
        }
    }

    /// 服务端按 client_id 去重：缺了它或两条同 id 都会被当重复丢弃。
    #[test]
    fn every_message_carries_a_unique_client_id() {
        let a = text_message("u", "ctx", "一".to_string());
        let b = text_message("u", "ctx", "二".to_string());
        let id_a = a.client_id.expect("必须带 client_id");
        let id_b = b.client_id.expect("必须带 client_id");
        assert!(!id_a.trim().is_empty(), "client_id 不得为空串");
        assert_ne!(id_a, id_b, "同 id 会被服务端当重复丢弃");
    }

    #[test]
    fn typing_fires_every_25s_and_stops_at_150s() {
        assert!(!typing_should_fire(0, 0), "起点由 spawn 前那次发送覆盖");
        assert!(!typing_should_fire(24, 0), "不足 25s 不该发");
        assert!(typing_should_fire(25, 0), "满 25s 该发");
        assert!(!typing_should_fire(25, 25), "同一秒不该重复发");
        assert!(typing_should_fire(50, 25));
        assert!(typing_should_fire(149, 124), "149s 仍在上限内");
        assert!(!typing_should_fire(149, 125), "间隔不足 25s");
        assert!(!typing_should_fire(150, 125), "累计到 150s 停发");
        assert!(!typing_should_fire(200, 125), "超过上限永不发");
    }
}
