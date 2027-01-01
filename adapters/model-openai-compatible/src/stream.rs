use super::response::{ChatCompletionChunk, ChatUsage, ChunkToolCall};
use futures::StreamExt;
use reqwest::Response;
use ys_model::ModelError;

/// SSE 流事件
pub enum StreamEvent {
    Delta {
        content: Option<String>,
        /// DeepSeek 等 provider 的思考内容增量（`reasoning_content`）。
        reasoning_content: Option<String>,
        tool_calls: Option<Vec<ChunkToolCall>>,
        /// 该 chunk 的 `finish_reason`（最后一个非 `None` 值即终止原因）。
        finish_reason: Option<String>,
        /// 该 chunk 携带的 usage：仅当服务端在流式末包附带统计时出现（OpenAI 系需请求 `stream_options.include_usage`）。
        usage: Option<ChatUsage>,
    },
    Done,
    Error(String),
}

/// 把一段字节喂入行缓冲，每解析出一行就立即回调；返回 `Ok(true)` 表示已收到 `data: [DONE]`。
pub fn feed_sse_bytes<F>(
    buffer: &mut Vec<u8>,
    chunk: &[u8],
    on_event: &mut F,
) -> Result<bool, ModelError>
where
    F: FnMut(StreamEvent) -> Result<(), ModelError>,
{
    buffer.extend_from_slice(chunk);

    // 在字节层面定位行边界；未闭合的尾部字节留在 buffer 里等下一片。
    while let Some(line_end) = buffer.iter().position(|&b| b == b'\n') {
        // 只取走完整的一行（含行尾 `\n`），此时行内不跨片。
        let line_bytes: Vec<u8> = buffer.drain(..=line_end).collect();
        // 行内已是完整 UTF-8；用 lossy 仅为兜底（真正非法字节也不 panic）。
        let line = String::from_utf8_lossy(&line_bytes).trim().to_string();

        if line.is_empty() {
            continue;
        }
        // SSE 规范允许 `data:{...}`（无空格）；统一 strip 后再 trim 前导空白。
        if let Some(data) = line.strip_prefix("data:") {
            let data = data.trim_start();
            if data == "[DONE]" {
                on_event(StreamEvent::Done)?;
                return Ok(true);
            }
            // 非 JSON 行跳过（现状如此），不影响后续行
            let Ok(parsed) = serde_json::from_str::<ChatCompletionChunk>(data) else {
                // 网关会在 200 的 SSE 里插 `{"error": …}`（限流 / 上游失败）：反序列化不进 chunk 形状，跳过等于把整条流当「什么都没说」，故转成流错。
                if let Some(message) = sse_error_line(data) {
                    on_event(StreamEvent::Error(message))?;
                }
                continue;
            };
            let usage = parsed.usage.clone();
            if let Some(choice) = parsed.choices.first() {
                on_event(StreamEvent::Delta {
                    content: choice.delta.content.clone(),
                    reasoning_content: choice.delta.reasoning_content.clone(),
                    tool_calls: choice.delta.tool_calls.clone(),
                    finish_reason: choice.finish_reason.clone(),
                    usage,
                })?;
            } else if let Some(usage) = usage {
                // usage 尾包通常 `choices: []`，没有 delta 可发但统计必须上报，否则流式 token 计数会丢失。
                on_event(StreamEvent::Delta {
                    content: None,
                    reasoning_content: None,
                    tool_calls: None,
                    finish_reason: None,
                    usage: Some(usage),
                })?;
            }
        }
    }
    Ok(false)
}

/// 错误链的诊断深度上限（含首段）：必须有上限，`source()` 的某个实现可能返回自引用链，无界跟进会死循环。
const ERROR_CHAIN_MAX_DEPTH: usize = 8;

/// 把错误连同 `source()` 链拼成一行诊断 `外层 ← 内层 ← 最内层`，相邻同文层只留一层（有些 crate 的 `source()` 回指自身）。
fn describe_error_chain(error: &dyn std::error::Error) -> String {
    let mut described = error.to_string();
    let mut last = described.clone();
    let mut source = error.source();
    // 首段已计入，故从 1 起算。
    let mut visited: usize = 1;
    while let Some(current) = source {
        if visited >= ERROR_CHAIN_MAX_DEPTH {
            break;
        }
        visited += 1;
        let text = current.to_string();
        if text != last {
            described.push_str(" ← ");
            described.push_str(&text);
            last = text;
        }
        source = current.source();
    }
    described
}

/// 流空闲超时错误消息的标记子串：`complete` 用它区分出可重试的空闲超时，构造与匹配共用同一常量避免措辞漂移。
pub const IDLE_TIMEOUT_MARKER: &str = "stream idle timeout";

/// 从 OpenAI 兼容 API 解析 SSE 流，边解析边回调 `on_event`：传输层错误回调 [`StreamEvent::Error`] 不在此返回 `Err`，`on_event` 自身的错误原样上抛。
pub async fn parse_sse_stream<F, B>(
    response: Response,
    idle: std::time::Duration,
    mut on_event: F,
    mut on_first_byte: B,
) -> Result<(), ModelError>
where
    F: FnMut(StreamEvent) -> Result<(), ModelError>,
    B: FnMut(),
{
    // 字节级缓冲：`Bytes` 直接按字节喂入，绝不在喂入前转 String。
    let mut buffer: Vec<u8> = Vec::new();
    let mut stream = response.bytes_stream();
    let mut saw_first_byte = false;

    loop {
        match tokio::time::timeout(idle, stream.next()).await {
            Err(_) => {
                return Err(ModelError::Provider(format!(
                    "{IDLE_TIMEOUT_MARKER} after {}s",
                    idle.as_secs()
                )));
            }
            Ok(None) => return Ok(()),
            Ok(Some(Ok(chunk))) => {
                if !chunk.is_empty() && !saw_first_byte {
                    saw_first_byte = true;
                    on_first_byte();
                }
                if feed_sse_bytes(&mut buffer, &chunk, &mut on_event)? {
                    return Ok(());
                }
            }
            Ok(Some(Err(e))) => {
                // 带出 `source()` 链：裸 `Display` 只有「解码响应体失败」这句空壳。
                on_event(StreamEvent::Error(describe_error_chain(&e)))?;
                return Ok(());
            }
        }
    }
}

/// `data:` 行不是正常 chunk 时判断它是不是错误包（顶层带 `error` 的合法 JSON）；是则给出可读摘要，其余仍跳过。
fn sse_error_line(data: &str) -> Option<String> {
    let value: serde_json::Value = serde_json::from_str(data).ok()?;
    let error = value.get("error")?;
    // 错误对象常见形状 `{"message":…,"type":…}`：`message` 优先，抽不到就拿整包的紧凑文本。
    if let Some(message) = error.get("message").and_then(|v| v.as_str()) {
        return Some(message.to_string());
    }
    if let Some(message) = error.as_str() {
        return Some(message.to_string());
    }
    Some(error.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 收集回调序列，便于断言。
    fn feed_all(chunks: &[&[u8]]) -> (Vec<&'static str>, Vec<Option<String>>, bool) {
        let mut buffer: Vec<u8> = Vec::new();
        let mut kinds: Vec<&'static str> = Vec::new();
        let mut contents: Vec<Option<String>> = Vec::new();
        let mut done = false;
        for chunk in chunks {
            let stream_done = feed_sse_bytes(&mut buffer, chunk, &mut |ev| {
                match ev {
                    StreamEvent::Delta { content, .. } => {
                        kinds.push("delta");
                        contents.push(content);
                    }
                    StreamEvent::Done => kinds.push("done"),
                    StreamEvent::Error(_) => kinds.push("error"),
                }
                Ok(())
            })
            .unwrap();
            if stream_done {
                done = true;
                break;
            }
        }
        (kinds, contents, done)
    }

    /// 1. 行边界跨 chunk：一条 `data:` 行被切成两半喂入，仍解析出完整 delta。
    #[test]
    fn feed_sse_bytes_handles_split_line_boundary() {
        let first = br#"data: {"choices":[{"index":0,"delta":{"content":"Hel"#;
        let second = br#"lo"}}]}"#;
        let third = b"\n";
        let (kinds, contents, done) = feed_all(&[first, second, third]);
        assert!(!done);
        assert_eq!(kinds, vec!["delta"]);
        assert_eq!(contents, vec![Some("Hello".to_string())]);
    }

    /// 2. 单个 chunk 内含多行 `data:`：逐行回调，且 `[DONE]` 终止。
    #[test]
    fn feed_sse_bytes_multiple_data_lines_then_done() {
        let chunk = b"data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"a\"}}]}\n\
data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"b\"}}]}\n\
data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\
data: [DONE]\n";
        let (kinds, contents, done) = feed_all(&[chunk]);
        assert!(done);
        assert_eq!(kinds, vec!["delta", "delta", "delta", "done"]);
        assert_eq!(
            contents,
            vec![Some("a".to_string()), Some("b".to_string()), None]
        );
    }

    /// 3. 非 JSON 行被跳过，其后合法行仍能解析。
    #[test]
    fn feed_sse_bytes_skips_non_json_lines() {
        let chunk = b": keep-alive comment\n\
data: not-json\n\
data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"ok\"}}]}\n";
        let (kinds, contents, done) = feed_all(&[chunk]);
        assert!(!done);
        assert_eq!(kinds, vec!["delta"]);
        assert_eq!(contents, vec![Some("ok".to_string())]);
    }

    /// 4. `reasoning_content` 字段被解析进事件（是否采用由适配器的 compat 决定）。
    #[test]
    fn feed_sse_bytes_parses_reasoning_content() {
        let chunk =
            b"data: {\"choices\":[{\"index\":0,\"delta\":{\"reasoning_content\":\"think\"}}]}\n";
        let mut buffer: Vec<u8> = Vec::new();
        let mut seen: Option<Option<String>> = None;
        feed_sse_bytes(&mut buffer, chunk, &mut |ev| {
            if let StreamEvent::Delta {
                reasoning_content, ..
            } = ev
            {
                seen = Some(reasoning_content);
            }
            Ok(())
        })
        .unwrap();
        assert_eq!(seen, Some(Some("think".to_string())));
    }

    /// `data:` 行是网关的 `{"error": …}` 错误包 ⇒ 转 [`StreamEvent::Error`] 交给错误分类，不得静默跳过。
    #[test]
    fn feed_sse_bytes_reports_error_object() {
        let chunk = b"data: {\"error\":{\"message\":\"rate limited\",\"type\":\"rate_limit\"}}\n";
        let mut buffer: Vec<u8> = Vec::new();
        let mut seen: Option<String> = None;
        feed_sse_bytes(&mut buffer, chunk, &mut |ev| {
            if let StreamEvent::Error(message) = ev {
                seen = Some(message);
            }
            Ok(())
        })
        .unwrap();
        assert_eq!(seen.as_deref(), Some("rate limited"));
    }

    /// 顶层没有 `error` 字段的合法 JSON 仍按「跳过」处理，不得被误判成流错。
    #[test]
    fn feed_sse_bytes_ignores_non_chunk_json_without_error_field() {
        let chunk = b"data: {\"other\":1}\n";
        let mut buffer: Vec<u8> = Vec::new();
        let mut kinds: Vec<&'static str> = Vec::new();
        feed_sse_bytes(&mut buffer, chunk, &mut |ev| {
            match ev {
                StreamEvent::Error(_) => kinds.push("error"),
                StreamEvent::Done => kinds.push("done"),
                StreamEvent::Delta { .. } => kinds.push("delta"),
            }
            Ok(())
        })
        .unwrap();
        assert!(kinds.is_empty(), "kinds = {kinds:?}");
    }

    /// 5. 未闭合的行留在缓冲里，不产生事件（等下一片）。
    #[test]
    fn feed_sse_bytes_buffers_incomplete_line() {
        let mut buffer: Vec<u8> = Vec::new();
        let mut count = 0;
        feed_sse_bytes(&mut buffer, b"data: {\"choices\":[{\"inde", &mut |_| {
            count += 1;
            Ok(())
        })
        .unwrap();
        assert_eq!(count, 0);
        assert!(!buffer.is_empty());
    }

    /// 6. 跨分片多字节 UTF-8 回归：`你` 的 3 字节被 TCP 切在中间也不得出现 U+FFFD（须按字节缓冲、只为完整行解码）。
    #[test]
    fn feed_sse_bytes_preserves_multibyte_utf8_split_across_chunks() {
        let body = "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"你好世界\"}}]}\n"
            .as_bytes()
            .to_vec();
        // 切在「你」与「世」两个字符的中间（各取首字节之后）
        let ni = body
            .windows(3)
            .position(|w| w == "你".as_bytes())
            .expect("应含「你」");
        let shi = body
            .windows(3)
            .position(|w| w == "世".as_bytes())
            .expect("应含「世」");
        let (a, b, c) = (&body[..ni + 1], &body[ni + 1..shi + 1], &body[shi + 1..]);

        let (kinds, contents, done) = feed_all(&[a, b, c]);
        assert!(!done);
        assert_eq!(kinds, vec!["delta"]);
        assert_eq!(
            contents,
            vec![Some("你好世界".to_string())],
            "跨分片多字节字符不得被替换为 U+FFFD"
        );
        assert!(
            !contents[0].as_deref().unwrap().contains('\u{FFFD}'),
            "输出不应含替换字符"
        );
    }

    /// 7. SSE 前缀容错：规范允许 `data:{...}`（无空格），也应被解析。
    #[test]
    fn feed_sse_bytes_accepts_data_prefix_without_space() {
        let chunk = b"data:{\"choices\":[{\"index\":0,\"delta\":{\"content\":\"nospace\"}}]}\n";
        let (kinds, contents, done) = feed_all(&[chunk]);
        assert!(!done);
        assert_eq!(kinds, vec!["delta"]);
        assert_eq!(contents, vec![Some("nospace".to_string())]);
    }

    /// 8. 末包只给 `finish_reason`、不含 `delta` 字段时仍能解析且 `finish_reason` 被捕获。
    #[test]
    fn feed_sse_bytes_parses_chunk_without_delta_field() {
        // 注意：JSON 里**没有** `"delta"` 键
        let chunk = b"data: {\"choices\":[{\"index\":0,\"finish_reason\":\"stop\"}]}\n";
        let mut buffer: Vec<u8> = Vec::new();
        let mut finish: Option<Option<String>> = None;
        feed_sse_bytes(&mut buffer, chunk, &mut |ev| {
            if let StreamEvent::Delta { finish_reason, .. } = ev {
                finish = Some(finish_reason);
            }
            Ok(())
        })
        .unwrap();
        assert_eq!(finish, Some(Some("stop".to_string())));
    }

    /// 9. 兼容端点不返回 `total_tokens` 时，`ChatUsage` 仍能反序列化（按 0 计）。
    #[test]
    fn chat_usage_tolerates_missing_total_tokens() {
        let parsed: ChatCompletionChunk = serde_json::from_str(
            r#"{"choices":[],"usage":{"prompt_tokens":3,"completion_tokens":4}}"#,
        )
        .expect("缺 total_tokens 不应导致反序列化失败");
        let usage = parsed.usage.expect("usage 应存在");
        assert_eq!(usage.prompt_tokens, 3);
        assert_eq!(usage.completion_tokens, 4);
        assert_eq!(usage.total_tokens, 0);
    }

    /// 测试用错误层：`source()` 返回下一层，用于构造任意深度的错误链。
    #[derive(Debug)]
    struct Layer {
        text: String,
        inner: Option<Box<Layer>>,
    }

    impl std::fmt::Display for Layer {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str(&self.text)
        }
    }

    impl std::error::Error for Layer {
        fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
            self.inner
                .as_ref()
                .map(|inner| inner.as_ref() as &(dyn std::error::Error + 'static))
        }
    }

    /// 按「外层 → 内层」顺序构造错误链。
    fn error_chain(layers: &[&str]) -> Layer {
        let mut rest = layers.iter().rev();
        let mut layer = Layer {
            text: rest.next().expect("至少一层").to_string(),
            inner: None,
        };
        for text in rest {
            layer = Layer {
                text: (*text).to_string(),
                inner: Some(Box::new(layer)),
            };
        }
        layer
    }

    /// 10. `source()` 链按 `外层 ← 内层` 拼成一行，底层根因不得被丢弃。
    #[test]
    fn describe_error_chain_joins_source_chain() {
        let error = error_chain(&["outer", "middle", "root cause"]);
        assert_eq!(describe_error_chain(&error), "outer ← middle ← root cause");
    }

    /// 11. 相邻层同文不重复拼接（自指 `source()` 不得变成 `x ← x ← x`）。
    #[test]
    fn describe_error_chain_skips_duplicate_adjacent_layers() {
        let error = error_chain(&["same text", "same text", "leaf"]);
        assert_eq!(describe_error_chain(&error), "same text ← leaf");
    }

    /// 12. 超深链被截断到上限层数（防自引用链死循环，也防诊断行无界膨胀）。
    #[test]
    fn describe_error_chain_caps_depth() {
        let labels: Vec<String> = (0..ERROR_CHAIN_MAX_DEPTH + 5)
            .map(|i| format!("layer{i}"))
            .collect();
        let refs: Vec<&str> = labels.iter().map(String::as_str).collect();
        let error = error_chain(&refs);

        let described = describe_error_chain(&error);
        let segments: Vec<&str> = described.split(" ← ").collect();
        assert_eq!(
            segments.len(),
            ERROR_CHAIN_MAX_DEPTH,
            "层数必须恰好截到上限：{described}"
        );
        assert_eq!(segments[0], "layer0", "首段是外层错误");
        assert_eq!(
            segments[ERROR_CHAIN_MAX_DEPTH - 1],
            format!("layer{}", ERROR_CHAIN_MAX_DEPTH - 1),
            "最后一层是上限处的那层"
        );
    }
}
