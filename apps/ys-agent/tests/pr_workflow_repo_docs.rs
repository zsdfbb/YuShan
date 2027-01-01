use std::path::{Path, PathBuf};

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .unwrap()
}

fn read_repo_file(rel: &str) -> String {
    let path = repo_root().join(rel);
    std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("读取 {rel} 失败：{e}"))
}

#[test]
fn pr_workflow_skill_files_exist_and_non_empty() {
    for rel in [
        ".yushan/skills/pr-review/SKILL.md",
        ".yushan/skills/pr-merge/SKILL.md",
        ".yushan/skills/pr-create/SKILL.md",
    ] {
        let content = read_repo_file(rel);
        assert!(!content.trim().is_empty(), "{rel} 不应为空");
    }
}

#[test]
fn pr_review_body_points_at_script_and_never_writes_mainline() {
    let content = read_repo_file(".yushan/skills/pr-review/SKILL.md");
    assert!(
        content.contains(".yushan/skills/pr-review/scripts/pr_flow.py"),
        "pr-review 应把确定性步骤指给 pr_flow.py"
    );
    // 正文不贴命令：确定性步骤归脚本，写树与推远端的字面量不该出现在正文。
    for forbidden in ["git push", "git reset --hard", "git cherry-pick", "git merge --"] {
        assert!(
            !content.contains(forbidden),
            "pr-review 正文不应出现 {forbidden:?}"
        );
    }
}

#[test]
fn pr_flow_script_takes_facts_rearranges_and_checks() {
    let script = read_repo_file(".yushan/skills/pr-review/scripts/pr_flow.py");
    for need in [
        "user.email",
        "merge-base",
        "rev-list",
        "--count",
        "cherry-pick",
        "--git-common-dir",
    ] {
        assert!(script.contains(need), "pr_flow.py 应含 {need}");
    }
    for sub in ["prep", "restack", "check"] {
        assert!(script.contains(sub), "pr_flow.py 应有子命令 {sub}");
    }
}

#[test]
fn pr_flow_script_never_touches_mainline_or_remote() {
    let script = read_repo_file(".yushan/skills/pr-review/scripts/pr_flow.py");
    for forbidden in ["git push", "merge --squash", "merge --no-commit", "--force"] {
        assert!(
            !script.contains(forbidden),
            "pr_flow.py 不得出现 {forbidden:?}（不写主线、不推远端、不 squash）"
        );
    }
}

#[test]
fn pr_flow_script_is_stdlib_only() {
    let script = read_repo_file(".yushan/skills/pr-review/scripts/pr_flow.py");
    assert!(script.starts_with("#!/usr/bin/env python3"), "脚本首行应是 python3 解释器");
    for dep in ["import requests", "import yaml", "import git"] {
        assert!(!script.contains(dep), "pr_flow.py 不得引入第三方依赖 {dep:?}");
    }
}

#[test]
fn merge_pr_frontmatter_disables_model_invocation() {
    let content = read_repo_file(".yushan/skills/pr-merge/SKILL.md");
    let frontmatter: Vec<&str> = content
        .lines()
        .skip(1)
        .take_while(|l| *l != "---")
        .collect();
    assert!(
        frontmatter
            .iter()
            .any(|l| l.trim() == "disable-model-invocation: true"),
        "pr-merge frontmatter 必须含 disable-model-invocation: true：{frontmatter:?}"
    );
}

#[test]
fn merge_pr_body_points_at_script_and_gates_full_gate() {
    let content = read_repo_file(".yushan/skills/pr-merge/SKILL.md");
    assert!(
        content.contains("pr_flow.py"),
        "pr-merge 应把确定性校验指给 pr_flow.py"
    );
    assert!(
        content.contains("verify.sh"),
        "pr-merge 正文应含完整门 verify.sh"
    );
    assert!(
        content.contains("bash_bg"),
        "pr-merge 应说明完整门靠 bash_bg 跑"
    );
    assert!(
        !content.contains("git merge --squash"),
        "pr-merge 不应再 squash 掉作者边界"
    );
    assert!(
        !content.contains("gh pr delete"),
        "pr-merge 不应删除 GitHub PR 或源分支"
    );
    // 正文不贴命令：写主线的字面量不该出现在正文。
    for forbidden in ["git push", "git rebase", "git reset --hard"] {
        assert!(
            !content.contains(forbidden),
            "pr-merge 正文不应出现 {forbidden:?}"
        );
    }
}

#[test]
fn gitignore_ignores_yushan_memory() {
    let content = read_repo_file(".gitignore");
    assert!(
        content.lines().any(|l| l.trim() == ".yushan/memory/"),
        ".gitignore 应含独立一行 .yushan/memory/"
    );
}

#[test]
fn contributing_states_squash_and_human_triggered_merge() {
    let content = read_repo_file("CONTRIBUTING.md");
    assert!(
        content.contains("一律 squash"),
        "CONTRIBUTING.md 应含「一律 squash」"
    );
    assert!(
        content.contains("合入由人发话"),
        "CONTRIBUTING.md 应含「合入由人发话」"
    );
}

#[test]
fn pr_workflow_skills_require_gh_before_start() {
    for rel in [
        ".yushan/skills/pr-review/SKILL.md",
        ".yushan/skills/pr-merge/SKILL.md",
    ] {
        let content = read_repo_file(rel);
        assert!(
            content.contains("python3 .yushan/skills/pr-review/scripts/setup_env.py"),
            "{rel} 应提醒用户执行共用的环境脚本"
        );
        assert!(
            content.contains("cli.github.com"),
            "{rel} 应提醒使用 GitHub 官方维护的安装源"
        );
    }
    // 两个 skill 的正文都不再贴命令，gh 的探测归 pr_flow.py。
    assert!(
        read_repo_file(".yushan/skills/pr-review/scripts/pr_flow.py").contains("which(\"gh\")"),
        "pr_flow.py 应在动前探测 gh"
    );
}

#[test]
fn pr_create_body_points_at_script_and_names_result() {
    let content = read_repo_file(".yushan/skills/pr-create/SKILL.md");
    assert!(
        content.contains(".yushan/skills/pr-create/scripts/pr_open.py"),
        "pr-create 应把确定性步骤指给 pr_open.py"
    );
    // 结果必须明说“一条 commit”，PR 正文四段缺一不可。
    for need in ["一条 commit", "为什么", "改了什么", "怎么验的", "文档同步"] {
        assert!(content.contains(need), "pr-create 正文应含 {need}");
    }
    // 正文不贴命令：命令字面量归脚本。
    for forbidden in ["git push", "git reset --soft"] {
        assert!(
            !content.contains(forbidden),
            "pr-create 正文不应出现 {forbidden:?}"
        );
    }
}

#[test]
fn pr_open_script_squashes_to_one_commit_and_opens_pr() {
    let script = read_repo_file(".yushan/skills/pr-create/scripts/pr_open.py");
    for need in ["reset", "--soft", "\"pr\", \"create\""] {
        assert!(script.contains(need), "pr_open.py 应含 {need}");
    }
    // 不得把 force push 写进实际调用（注释里提“不 --force”不算）。
    assert!(
        !script.contains("\"--force\""),
        "pr_open.py 不得向 push / commit 传 --force"
    );
    for sub in ["prep", "squash", "open"] {
        assert!(script.contains(sub), "pr_open.py 应有子命令 {sub}");
    }
    for section in ["为什么", "改了什么", "怎么验的", "文档同步"] {
        assert!(
            script.contains(section),
            "pr_open.py 应校验 PR 正文四段中的 {section}"
        );
    }
}

#[test]
fn pr_open_script_reuses_mainline_probe_from_pr_flow() {
    let script = read_repo_file(".yushan/skills/pr-create/scripts/pr_open.py");
    assert!(
        script.contains("pr_flow"),
        "pr_open.py 应复用 pr_flow 的主线探测与身份判定，不写第二份"
    );
    assert!(
        !script.contains("remote show origin"),
        "主线三路兜底只应在 pr_flow.py 一处实现"
    );
}

#[test]
fn pr_workflow_setup_env_script_covers_all_platforms() {
    let content = read_repo_file(".yushan/skills/pr-review/scripts/setup_env.py");
    assert!(content.contains("cli.github.com"), "脚本应使用官方源");
    assert!(content.contains("gh auth login"), "脚本应提示 gh 认证");
    for platform_marker in ["debian", "rpm", "macos", "windows"] {
        assert!(
            content.contains(platform_marker),
            "脚本应覆盖 {platform_marker} 场景"
        );
    }
}
