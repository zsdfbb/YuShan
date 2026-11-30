//! 把文本编成终端可画的二维码（纯函数，零 IO）。

use qrcodegen::{QrCode, QrCodeEcc};

const QUIET_ZONE: i32 = 2;

/// 编成半角块字符（每个字符格子表示上下两个模块，省一半行数）。
/// 编码失败（内容过长等）返回 None —— 调用方必须仍能打印原 URL。
pub fn render_terminal(text: &str) -> Option<String> {
    if text.is_empty() {
        return None;
    }
    let code = QrCode::encode_text(text, QrCodeEcc::Medium).ok()?;
    let side = code.size() + QUIET_ZONE * 2;
    let dark = |x: i32, y: i32| code.get_module(x - QUIET_ZONE, y - QUIET_ZONE);

    let mut out = String::new();
    let mut y = 0;
    while y < side {
        let mut line = String::new();
        for x in 0..side {
            let bottom = y + 1 < side && dark(x, y + 1);
            line.push(match (dark(x, y), bottom) {
                (true, true) => '█',
                (true, false) => '▀',
                (false, true) => '▄',
                (false, false) => ' ',
            });
        }
        // 不裁尾随空格：每行等宽，终端里外框才是矩形。
        out.push_str(&line);
        out.push('\n');
        y += 2;
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    const URL: &str = "https://ilinkai.weixin.qq.com/ilink/q/abc123";

    fn lines(art: &str) -> Vec<&str> {
        art.lines().collect()
    }

    #[test]
    fn renders_uniform_width_lines() {
        let art = render_terminal(URL).expect("URL 必须能编码");
        assert!(art.ends_with('\n'));
        let lines = lines(&art);
        assert!(lines.len() > 5, "行数 {}", lines.len());
        let width = lines[0].chars().count();
        assert!(width > 0);
        for (i, line) in lines.iter().enumerate() {
            assert_eq!(line.chars().count(), width, "第 {i} 行宽度不一致");
        }
    }

    #[test]
    fn top_left_finder_pattern_is_drawn() {
        let art = render_terminal(URL).expect("URL 必须能编码");
        let lines = lines(&art);
        assert!(lines[0].trim().is_empty(), "首行应为上留白");
        assert!(
            lines.last().expect("非空").trim().is_empty(),
            "末行应为下留白"
        );

        let row: Vec<char> = lines[1].chars().collect();
        assert!(row[..2].iter().all(|c| *c == ' '), "左侧应有 2 模块留白");
        // 定位图形首两行：整行黑 + 左下角继续黑 ⇒ 前 7 格全是块字符。
        assert!(
            row[2..9].iter().all(|c| matches!(c, '█' | '▀' | '▄')),
            "左上定位图形缺失：{:?}",
            lines[1]
        );
        // 定位图形与数据区之间是 1 模块白色分隔带。
        for line in &lines[1..5] {
            assert_eq!(line.chars().nth(2 + 7), Some(' '), "分隔带缺失：{line:?}");
        }
    }

    #[test]
    fn empty_and_huge_text_fail_softly() {
        assert!(render_terminal("").is_none());
        assert!(render_terminal(&"a".repeat(5000)).is_none());
    }

    #[test]
    fn render_is_pure() {
        assert_eq!(render_terminal(URL), render_terminal(URL));
    }
}
