//! 行流归约：把 `--json` 的逐行输出折叠成一个回合的结果。

use serde_json::Value;

use crate::config::{MAX_GRAPHEMES, MAX_TURN_BUFFER_BYTES};
use crate::render::clip_for_message;

/// 一个回合的最终结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TurnOutcome {
    pub text: String,
    pub usage: Usage,
    pub rounds: u32,
    pub stop: TurnStop,
    /// 由调用方填入（bridge 比对 generation 用）
    pub r#gen: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Usage {
    pub input_tokens: u64,
    pub output_tokens: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TurnStop {
    Completed,
    MaxRounds,
    Truncated,
    Cancelled,
    /// 子进程没吐任何终局事件就退出了
    Crashed {
        exit_code: Option<i32>,
        stderr_tail: String,
    },
    /// 启动期失败：stdout 空 + 非 0 退出（配置错，不是崩溃）
    StartupFailed(String),
    /// RunFailed{error}
    Failed(String),
    /// RunFinished{NoOutput}
    NoOutput,
}

/// 行流累积器。
#[derive(Debug, Default)]
pub struct Reducer {
    /// 当前回合的正文（`ModelStreamDiscarded` 即清空）
    text_buf: String,
    /// 最近一个 `RunFinished` 定格的正文（追问回合取最后一个）
    last_text: Option<String>,
    usage: Usage,
    rounds: u32,
    stop: Option<TurnStop>,
    session_id: Option<String>,
    bad_lines: u32,
    /// 非空行的总数（判定「stdout 完全为空」）
    lines: u32,
}

impl Reducer {
    pub fn new() -> Self {
        Self::default()
    }

    /// 喂一行（不含换行）。非法 JSON 只计数不中断。
    pub fn push_line(&mut self, line: &str) {
        let line = line.trim();
        if line.is_empty() {
            return;
        }
        self.lines += 1;
        let Ok(v) = serde_json::from_str::<Value>(line) else {
            self.bad_lines += 1;
            return;
        };
        if v.get("type").and_then(Value::as_str) == Some("session") {
            match v.get("id").and_then(Value::as_str) {
                Some(id) => self.session_id = Some(id.to_string()),
                None => self.bad_lines += 1,
            }
            return;
        }
        let Some(event) = v.get("event").and_then(Value::as_object) else {
            self.bad_lines += 1;
            return;
        };
        let mut fields = event.iter();
        let (Some((name, payload)), None) = (fields.next(), fields.next()) else {
            self.bad_lines += 1;
            return;
        };
        self.apply(name, payload);
    }

    pub fn session_id(&self) -> Option<&str> {
        self.session_id.as_deref()
    }

    pub fn bad_lines(&self) -> u32 {
        self.bad_lines
    }

    #[cfg(test)]
    pub fn finished(&self) -> bool {
        self.stop.is_some()
    }

    /// 收尾：若没拿到终局事件，按 exit_code/stderr/是否见过任何行 判定 Crashed 还是 StartupFailed。
    pub fn finish(self, exit_code: Option<i32>, stderr_tail: &str) -> TurnOutcome {
        let Reducer {
            text_buf,
            last_text,
            usage,
            rounds,
            stop,
            lines,
            ..
        } = self;
        // 截断作用在最终选定的正文上，追问回合的 `last_text` 分支同受影响。
        let text = if text_buf.is_empty() {
            last_text.unwrap_or_default()
        } else {
            text_buf
        };
        let text = clip_for_message(&text, MAX_GRAPHEMES);
        let stop = match stop {
            Some(stop) => stop,
            None if lines == 0 && exit_code != Some(0) => {
                TurnStop::StartupFailed(startup_reason(stderr_tail, exit_code))
            }
            None => TurnStop::Crashed {
                exit_code,
                stderr_tail: stderr_tail.to_string(),
            },
        };
        TurnOutcome {
            text,
            usage,
            rounds,
            stop,
            r#gen: 0,
        }
    }

    fn apply(&mut self, name: &str, payload: &Value) {
        match name {
            "ModelTextDelta" => {
                if let Some(text) = payload.get("text").and_then(Value::as_str) {
                    self.push_text(text);
                }
            }
            // C2：丢弃即清空已累积的正文，不是只标记。
            "ModelStreamDiscarded" => self.text_buf.clear(),
            // C1：单轮增量，绝不累加进总量。
            "RoundUsage" => {}
            "RunFinished" => {
                self.last_text = Some(std::mem::take(&mut self.text_buf));
                let usage = payload.get("usage");
                self.usage.input_tokens += usage
                    .and_then(|u| u.get("input_tokens"))
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                self.usage.output_tokens += usage
                    .and_then(|u| u.get("output_tokens"))
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                self.rounds = self.rounds.saturating_add(
                    payload.get("rounds").and_then(Value::as_u64).unwrap_or(0) as u32,
                );
                let reason = payload
                    .get("stop_reason")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                self.stop = Some(stop_of(reason));
            }
            "RunFailed" => {
                let error = payload
                    .get("error")
                    .and_then(Value::as_str)
                    .unwrap_or("未知错误");
                self.stop = Some(TurnStop::Failed(error.to_string()));
            }
            _ => {}
        }
    }

    fn push_text(&mut self, text: &str) {
        let room = MAX_TURN_BUFFER_BYTES.saturating_sub(self.text_buf.len());
        if text.len() <= room {
            self.text_buf.push_str(text);
            return;
        }
        let cut = text
            .char_indices()
            .map(|(i, c)| i + c.len_utf8())
            .take_while(|&end| end <= room)
            .last()
            .unwrap_or(0);
        self.text_buf.push_str(&text[..cut]);
    }
}

fn stop_of(reason: &str) -> TurnStop {
    match reason {
        "Completed" => TurnStop::Completed,
        "MaxRounds" => TurnStop::MaxRounds,
        "Truncated" => TurnStop::Truncated,
        "Cancelled" => TurnStop::Cancelled,
        "NoOutput" => TurnStop::NoOutput,
        other => TurnStop::Failed(format!("stop_reason={other}")),
    }
}

fn startup_reason(stderr_tail: &str, exit_code: Option<i32>) -> String {
    stderr_tail
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| match exit_code {
            Some(code) => format!("启动失败（退出码 {code}）"),
            None => "启动失败（退出码未知）".to_string(),
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use unicode_segmentation::UnicodeSegmentation;

    use crate::render::REPLY_TRUNCATED;

    fn envelope(event: &str) -> String {
        format!(r#"{{"source":"agent","turn":1,"event":{event}}}"#)
    }

    fn run_finished(stop_reason: &str, input: u64, output: u64, rounds: u32) -> String {
        envelope(&format!(
            r#"{{"RunFinished":{{"stop_reason":"{stop_reason}","usage":{{"input_tokens":{input},"output_tokens":{output},"prompt_cache_hit_tokens":13696,"reasoning_tokens":0}},"rounds":{rounds}}}}}"#
        ))
    }

    fn delta(text: &str) -> String {
        envelope(&format!(r#"{{"ModelTextDelta":{{"text":"{text}"}}}}"#))
    }

    /// 变异：`RoundUsage` 也累加进 `usage` ⇒ 断言变红。
    #[test]
    fn round_usage_never_accumulated() {
        let mut r = Reducer::new();
        r.push_line(&envelope(
            r#"{"RoundUsage":{"purpose":"turn","round":1,"usage":{"input_tokens":100,"output_tokens":7}}}"#,
        ));
        r.push_line(&run_finished("Completed", 100, 3, 1));
        let out = r.finish(Some(0), "");
        assert_eq!(
            out.usage,
            Usage {
                input_tokens: 100,
                output_tokens: 3
            },
            "只认 RunFinished 的累计用量"
        );
        assert_eq!(out.stop, TurnStop::Completed);
        assert_eq!(out.rounds, 1);
    }

    /// 变异：删掉 `ModelStreamDiscarded` 的清空 ⇒ 正文变成 "ABAB"。
    #[test]
    fn stream_discarded_clears_accumulated_text() {
        let mut r = Reducer::new();
        r.push_line(&delta("AB"));
        r.push_line(&envelope(
            r#"{"ModelStreamDiscarded":{"reason":"tool_call"}}"#,
        ));
        r.push_line(&delta("AB"));
        r.push_line(&run_finished("Completed", 1, 1, 1));
        assert_eq!(r.finish(Some(0), "").text, "AB");
    }

    #[test]
    fn crash_and_startup_failure_are_distinguishable() {
        let mut r = Reducer::new();
        r.push_line(&envelope(r#"{"RoundStarted":{"round":1}}"#));
        let out = r.finish(Some(1), "thread 'main' panicked");
        assert_eq!(
            out.stop,
            TurnStop::Crashed {
                exit_code: Some(1),
                stderr_tail: "thread 'main' panicked".to_string()
            }
        );

        let out = Reducer::new().finish(Some(1), "配置错误：缺少 YUSHAN_API_KEY\n第二行");
        assert_eq!(
            out.stop,
            TurnStop::StartupFailed("配置错误：缺少 YUSHAN_API_KEY".to_string())
        );
    }

    #[test]
    fn terminal_reason_decides_stop_not_exit_code() {
        let mut r = Reducer::new();
        r.push_line(&run_finished("Cancelled", 1, 1, 1));
        assert_eq!(r.finish(Some(75), "").stop, TurnStop::Cancelled);

        let mut r = Reducer::new();
        r.push_line(&run_finished("NoOutput", 1, 1, 1));
        assert_eq!(r.finish(Some(75), "").stop, TurnStop::NoOutput);

        let mut r = Reducer::new();
        r.push_line(&envelope(r#"{"RunFailed":{"error":"boom"}}"#));
        assert_eq!(
            r.finish(Some(0), "").stop,
            TurnStop::Failed("boom".to_string())
        );
    }

    #[test]
    fn follow_up_turns_take_last_text_and_sum_totals() {
        let mut r = Reducer::new();
        r.push_line(&delta("A"));
        r.push_line(&run_finished("Completed", 10, 2, 1));
        r.push_line(&delta("B"));
        r.push_line(&run_finished("MaxRounds", 5, 4, 2));
        let out = r.finish(Some(0), "");
        assert_eq!(out.text, "B");
        assert_eq!(
            out.usage,
            Usage {
                input_tokens: 15,
                output_tokens: 6
            }
        );
        assert_eq!(out.rounds, 3);
        assert_eq!(out.stop, TurnStop::MaxRounds);
    }

    /// 无终局事件时正文走 `text_buf` 分支，超限仍需截断。
    #[test]
    fn overlong_text_buf_is_clipped() {
        // 用多字节字符：按字节断言就抓不到「按字素截」的回归。
        let long = format!("{}尾", "中".repeat(MAX_GRAPHEMES + 10));
        let mut r = Reducer::new();
        r.push_line(&delta(&long));
        let out = r.finish(Some(1), "boom").text;
        assert!(out.contains(REPLY_TRUNCATED), "缺截断标注：{out:.80}");
        assert!(out.ends_with('尾'), "应保留尾部：{out:.80}");
        assert!(
            out.graphemes(true).count() <= MAX_GRAPHEMES,
            "截断后仍装不进一条消息：{}",
            out.graphemes(true).count()
        );
    }

    /// 追问回合取 `last_text`，截断必须作用在最终选定的正文上。
    #[test]
    fn overlong_last_text_is_clipped() {
        let long = format!("{}尾", "中".repeat(MAX_GRAPHEMES + 10));
        let mut r = Reducer::new();
        r.push_line(&delta(&long));
        r.push_line(&run_finished("Completed", 1, 1, 1));
        let out = r.finish(Some(0), "").text;
        assert!(out.contains(REPLY_TRUNCATED), "缺截断标注：{out:.80}");
        assert!(out.ends_with('尾'), "应保留尾部：{out:.80}");
        assert!(
            out.graphemes(true).count() <= MAX_GRAPHEMES,
            "截断后仍装不进一条消息：{}",
            out.graphemes(true).count()
        );
    }

    #[test]
    fn bad_line_is_counted_and_does_not_stop_stream() {
        let mut r = Reducer::new();
        r.push_line("not json at all");
        assert_eq!(r.bad_lines(), 1);
        assert!(!r.finished());
        r.push_line(&run_finished("Completed", 1, 1, 1));
        assert!(r.finished());
        assert_eq!(r.bad_lines(), 1);
    }

    #[test]
    fn session_line_yields_session_id() {
        let mut r = Reducer::new();
        r.push_line(r#"{"id":"x","type":"session"}"#);
        assert_eq!(r.session_id(), Some("x"));
        assert_eq!(r.bad_lines(), 0);
        r.push_line(&delta("OK"));
        r.push_line(&run_finished("Completed", 1, 1, 1));
        assert_eq!(r.finish(Some(0), "").text, "OK");
    }
}
