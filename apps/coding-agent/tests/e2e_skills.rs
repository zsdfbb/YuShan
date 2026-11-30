//! T15 / R8 对账：skill 目录段的真实 input token 成本 —— 只校准不判定，`#[ignore]`，运行需 `YUSHAN_API_BASE` + `YUSHAN_API_KEY`；无 usage 时打印「未校准」，绝不用估算值顶上。

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use ys_core::Usage;
use ys_event::NoopEventSink;
use ys_loop::AgentInput;
use ys_loop::token::estimate_text_tokens;
use ys_model_openai_compat::{
    OpenAICompatibleConfig, OpenAICompatibleModel, compat::ProviderCompat,
};
use ys_runtime::{AgentBuilder, AgentPorts};
use ys_session::MemorySession;
use ys_tools_basic::ReadTool;

/// 单次 `run_turn` 的上限（真实网络调用，给足余量）。
const TURN_TIMEOUT: Duration = Duration::from_secs(120);

/// 两次运行共用的用户消息：一句话、不触发工具 ⇒ 恰好一轮模型调用，`usage` 才对得上一次请求的完整 prompt。
const TASK: &str = "Reply with exactly the two characters: ok";

/// 生产 `prompt.rs` 的 `skill_section` 的逐字镜像（`apps/coding-agent` 只有 bin target，`tests/` import 不到）。
fn skill_section(lines: &str) -> String {
    format!(
        "<available_skills>\n\
         The following skills are available. Each entry is `- <command>: <description> (location: <absolute path>)`.\n\
         To use a skill, open its `location` with the read tool and follow the instructions in that file.\n\
         Relative paths inside a skill body (e.g. `references/...`, or a sibling skill) resolve \
         relative to that skill's own directory, not the current working directory.\n\
         This runtime has no subagents and no plan mode — ignore instructions that ask for them.\n\
         \n\
         {lines}\n\
         </available_skills>"
    )
}

/// `render_line` 的镜像：不含 `escape_xml`，故仅当 [`FIXTURES`] 的 `description` 不含 `& < > " '` 时与生产逐字一致。
fn render_line(command: &str, description: &str, path: &Path) -> String {
    format!("- {command}: {description} (location: {})", path.display())
}

/// 一份评测用 skill：description 刻意写成与真实语料同密度的中文，否则测不出 CJK 分支（每字 1.5 token）的偏差。
struct Fixture {
    command: &'static str,
    description: &'static str,
}

/// 评测语料（会真落到 `<workspace>/.yushan/skills/<command>/SKILL.md`，12 条，正文长度参差）。
const FIXTURES: [Fixture; 12] = [
    Fixture {
        command: "git-status",
        description: "显示当前 Git 仓库状态：分支、未提交的改动与暂存区差异 (Use when: 想知道改了哪些文件、或在提交前检查工作区)",
    },
    Fixture {
        command: "arch-design",
        description: "多方案架构设计与选择：用并行子代理生成多个截然不同的候选架构，对比分析后推荐方案并记录决策 (Use when: 设计新的模块或系统架构、面对多个方案需要做选择、需要从不同角度探索设计空间)",
    },
    Fixture {
        command: "tdd",
        description: "测试驱动开发，红-绿-重构循环：先写失败的测试再实现 (Use when: 想要使用 TDD 构建功能或修复 bug、提到 red-green-refactor、需要集成测试或要求测试先行开发)",
    },
    Fixture {
        command: "diagnose",
        description: "针对疑难 Bug 和性能回退的规范化诊断循环：复现 → 最小化 → 假设 → 探测 → 修复 → 回归测试 (Use when: 用户报告 Bug、说某个东西坏了或抛出异常、或描述性能回退)",
    },
    Fixture {
        command: "handoff",
        description: "将当前对话压缩成交接文档，供另一个 agent 接手继续工作 (Use when: 需要把上下文交给另一个会话、或对话过长需要换手)",
    },
    Fixture {
        command: "deep-research",
        description: "深度研究harness：扇出网络搜索、抓取来源、对抗式核验结论、综合成带引用的报告 (Use when: 需要多来源、可核查的研究报告；若问题过于宽泛，先澄清 2-3 个关键问题再动手)",
    },
    Fixture {
        command: "grill-me",
        description: "反复深入地访谈用户的每个计划或设计，直到达成共同理解，解决决策树的每个分支 (Use when: 想压力测试某个计划、被拷问设计、或提到 grill me)",
    },
    Fixture {
        command: "caveman",
        description: "超精简沟通模式：通过去除填充词、冠词和客套话，将 token 消耗减少约 75%，同时保持完整的技术准确性 (Use when: 用户说 caveman mode、talk like caveman、be brief 或 less tokens)",
    },
    Fixture {
        command: "to-prd",
        description: "将当前对话上下文转为产品需求文档并发布到项目的 issue 跟踪器 (Use when: 想从当前上下文创建 PRD、或需要把讨论固化成可执行的需求说明)",
    },
    Fixture {
        command: "security-review",
        description: "对当前分支上的待提交改动做安全审查，覆盖注入、鉴权、密钥泄漏与依赖风险 (Use when: 提交前想做一次安全体检、或改动涉及认证与数据边界)",
    },
    Fixture {
        command: "request-refactor-plan",
        description: "通过用户访谈创建包含小提交的详细重构计划，然后将其提交为 GitHub Issue (Use when: 想规划重构、创建重构 RFC、或把重构拆分为安全的增量步骤)",
    },
    Fixture {
        command: "write-a-skill",
        description: "以正确的结构、渐进式披露和捆绑资源创建新的代理技能 (Use when: 想创建、编写或构建新技能时使用)",
    },
];

/// 进程内唯一临时目录：**原子序号 + `process::id()`**（并行安全，项目硬约定）。
fn unique_dir(tag: &str) -> PathBuf {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "yushan_e2e_skills_{tag}_{}_{seq}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// 把评测语料的真实 `SKILL.md` 落盘（三模式共用同一份扫描结果），返回目录段。
fn write_corpus(workspace: &Path) -> String {
    let root = workspace.join(".yushan").join("skills");
    let mut lines = Vec::with_capacity(FIXTURES.len());
    for fixture in &FIXTURES {
        let dir = root.join(fixture.command);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("SKILL.md");
        // frontmatter 形态照抄真实语料：`name` + `description`，正文随各 skill 不同。
        std::fs::write(
            &path,
            format!(
                "---\nname: {}\ndescription: {}\n---\n\n# {}\n\n这是 {} 的正文占位。\
                 真实语料里这里是完整的操作指引，正文只在激活时读取，不进启动期内存。\n",
                fixture.command, fixture.description, fixture.command, fixture.command
            ),
        )
        .unwrap();
        lines.push(render_line(fixture.command, fixture.description, &path));
    }
    lines.join("\n")
}

/// 两次运行共用的基础系统提示（不含 skill 段）：刻意短而固定，对本测量只贡献一个常量偏移。
fn base_prompt(workspace: &Path) -> String {
    format!(
        "You are a minimal coding agent runtime.\n\
         Working directory: {}\n\
         Use the read tool to examine files. Be concise in your responses.",
        workspace.display()
    )
}

/// 跑一次真实 `run_turn`；工具表两次相同（工具 spec 也进 prompt，必须是常量）。
async fn measure(model: &OpenAICompatibleModel, workspace: &Path, prompt: &str) -> (Usage, u32) {
    let mut agent = AgentBuilder::new()
        .tool(ReadTool::new(workspace.to_path_buf()))
        .system_prompt(prompt)
        .build()
        .expect("failed to build agent");

    let mut session = MemorySession::new();
    let mut events = NoopEventSink;
    let result = tokio::time::timeout(
        TURN_TIMEOUT,
        agent.run_turn(
            AgentInput::text(TASK),
            AgentPorts::new(Some(model), &mut session, &mut events, None),
        ),
    )
    .await
    .expect("run_turn timed out")
    .expect("run_turn failed");

    (result.usage, result.rounds)
}

/// R8 对账主用例：同请求跑两次（第二次前落盘 12 份 SKILL.md 并把目录段追加到系统提示末尾），打印真实差值、估算与比值；唯一断言 `delta > 0`。
#[tokio::test]
#[ignore] // 需要真实 API 凭证。运行：cargo test -p ys-coding-agent --test e2e_skills -- --ignored --nocapture
async fn e2e_skills_section_input_token_delta() {
    let api_base = std::env::var("YUSHAN_API_BASE")
        .or_else(|_| std::env::var("OPENAI_API_BASE"))
        .expect("Set YUSHAN_API_BASE or OPENAI_API_BASE env var");
    let api_key = std::env::var("YUSHAN_API_KEY")
        .or_else(|_| std::env::var("OPENAI_API_KEY"))
        .expect("Set YUSHAN_API_KEY or OPENAI_API_KEY env var");
    let model_name = std::env::var("YUSHAN_MODEL").unwrap_or_else(|_| "deepseek-chat".to_string());

    let workspace = unique_dir("delta");

    // 低温 + 固定的基础提示 ⇒ 两次请求的外部变量只剩「有没有 skill 段」。
    let model = OpenAICompatibleModel::new(OpenAICompatibleConfig {
        api_base,
        api_key,
        model: model_name.clone(),
        max_tokens: Some(4096),
        temperature: Some(0.0),
        reasoning_effort: None,
        disable_thinking: false,
        compat: ProviderCompat::deepseek(),
    });

    // ── 跑 ①：**无** `<available_skills>`（工作区里此刻还没有 skills 目录）──
    let bare_prompt = base_prompt(&workspace);
    assert!(
        !workspace.join(".yushan").join("skills").exists(),
        "前置：第一次运行前工作区里不得有 skills 目录"
    );
    let (bare_usage, bare_rounds) = measure(&model, &workspace, &bare_prompt).await;

    // ── 落盘语料，构造含 skill 段的提示（段**追加在末尾**，与生产形状一致）──
    let lines = write_corpus(&workspace);
    let section = skill_section(&lines);
    let with_prompt = format!("{bare_prompt}\n\n{section}");
    assert!(
        with_prompt.starts_with(&bare_prompt),
        "含 skill 的提示必须是含 skill 之前的**逐字节前缀** + 追加段"
    );

    // ── 跑 ②：**有** `<available_skills>` ──
    let (with_usage, with_rounds) = measure(&model, &workspace, &with_prompt).await;

    // ── 对账输出（**给人看**，不是断言）──
    let estimate = estimate_text_tokens(&section);
    let delta = with_usage
        .input_tokens
        .saturating_sub(bare_usage.input_tokens);

    println!("\n──────── R8 对账：skill 目录段的 input token 成本 ────────");
    println!("model                = {model_name}");
    println!("skill 条数           = {} 条", FIXTURES.len());
    println!(
        "段字节数             = {} B（含 <available_skills> wrapper）",
        section.len()
    );
    println!("段字符数(CJK 占比)   = {} chars", section.chars().count());
    println!("───── 真实 usage（provider 回报）─────");
    println!(
        "无 skill 段 input    = {} token（rounds = {bare_rounds}）",
        bare_usage.input_tokens
    );
    println!(
        "有 skill 段 input    = {} token（rounds = {with_rounds}）",
        with_usage.input_tokens
    );
    println!("真实增量             = {delta} token");
    println!("───── 静态估算（estimate_text_tokens，同一段文本）─────");
    println!("估算增量             = {estimate} token");
    if estimate > 0 {
        println!(
            "真实 / 估算          = {:.3}",
            delta as f64 / estimate as f64
        );
    }
    println!(
        "（output_tokens：无 = {}，有 = {}）",
        bare_usage.output_tokens, with_usage.output_tokens
    );
    println!("──────────────────────────────────────────────────────\n");

    // ── 仅当 provider 真的回报了 usage 才做（极宽的）判定 ──
    if bare_usage.input_tokens == 0 || with_usage.input_tokens == 0 {
        println!(
            "⚠ 本次**未校准**：provider 未回报 usage（input_tokens = 0），\
             不得据此回看 Budget.total_bytes，也不得用上面的估算值顶替真实 usage。"
        );
        workspace_cleanup(&workspace);
        return;
    }
    if bare_rounds > 1 || with_rounds > 1 {
        println!(
            "⚠ 注意：rounds > 1 说明模型调用了工具 ⇒ usage 跨轮累加，本次增量**不纯**，\
             回看数据时须打折看待（可把 TASK 改得更不易触发工具后重跑）。"
        );
    }

    // 唯一的断言，刻意极宽：目录段确实进了请求（真实增量必须为正）。
    assert!(
        delta > 0,
        "含 <available_skills> 的请求 input_tokens 应大于不含的（真实增量 = {delta}）：\
         无 = {}，有 = {}",
        bare_usage.input_tokens,
        with_usage.input_tokens
    );

    workspace_cleanup(&workspace);
}

/// 自清理（测试不留临时目录）。
fn workspace_cleanup(workspace: &Path) {
    let _ = std::fs::remove_dir_all(workspace);
}
