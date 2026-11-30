//! 单飞长轮询：游标仅在响应带非空 buf 时推进。

use std::time::Duration;

use super::proto::{GetUpdatesResp, WeixinMessage};
use super::{IlinkClient, IlinkError};

use crate::config::LONG_POLL_TIMEOUT_MS;

const BACKOFF: [u64; 3] = [1, 2, 4];

pub struct Poller {
    cursor: String,
    timeout_ms: u64,
}

impl Default for Poller {
    fn default() -> Self {
        Self::new()
    }
}

impl Poller {
    pub fn new() -> Self {
        Self {
            cursor: String::new(),
            timeout_ms: LONG_POLL_TIMEOUT_MS,
        }
    }

    pub fn cursor(&self) -> &str {
        &self.cursor
    }

    /// 拉一次；网络错误按 1/2/4s 退避，3 次后上抛。
    pub async fn next_batch(
        &mut self,
        client: &IlinkClient,
    ) -> Result<Vec<WeixinMessage>, IlinkError> {
        let mut attempt = 0usize;
        loop {
            match client.get_updates(&self.cursor, self.timeout_ms).await {
                Ok(resp) => {
                    self.cursor = advance(&self.cursor, &resp);
                    return Ok(resp.msgs);
                }
                Err(e) if retryable(&e) && attempt < BACKOFF.len() => {
                    tokio::time::sleep(Duration::from_secs(BACKOFF[attempt])).await;
                    attempt += 1;
                }
                Err(e) => return Err(e),
            }
        }
    }
}

fn retryable(e: &IlinkError) -> bool {
    matches!(e, IlinkError::Http(_) | IlinkError::Json(_))
}

/// 空 buf 不得覆盖游标。
pub(super) fn advance(cursor: &str, resp: &GetUpdatesResp) -> String {
    match resp.get_updates_buf.as_deref() {
        Some(buf) if !buf.is_empty() => buf.to_string(),
        _ => cursor.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_buf_keeps_cursor() {
        let resp = GetUpdatesResp::default();
        assert_eq!(advance("c1", &resp), "c1");
        let resp = GetUpdatesResp {
            get_updates_buf: Some(String::new()),
            ..Default::default()
        };
        assert_eq!(advance("c1", &resp), "c1");
        assert_eq!(advance("", &resp), "");
    }

    #[test]
    fn non_empty_buf_moves_cursor() {
        let resp = GetUpdatesResp {
            get_updates_buf: Some("c2".into()),
            ..Default::default()
        };
        assert_eq!(advance("c1", &resp), "c2");
    }

    #[test]
    fn batch_carries_messages() {
        let resp: GetUpdatesResp = serde_json::from_str(
            r#"{"msgs":[{"message_id":1},{"message_id":2}],"get_updates_buf":"n"}"#,
        )
        .unwrap();
        assert_eq!(resp.msgs.len(), 2);
        assert_eq!(advance("o", &resp), "n");
    }
}
