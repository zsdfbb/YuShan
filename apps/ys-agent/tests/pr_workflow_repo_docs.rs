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
    ] {
        let content = read_repo_file(rel);
        assert!(!content.trim().is_empty(), "{rel} 不应为空");
    }
}

#[test]
fn review_pr_command_lines_never_touch_mainline_or_remote() {
    let content = read_repo_file(".yushan/skills/pr-review/SKILL.md");
    let command_lines: Vec<&str> = content.lines().filter(|l| l.contains("command=")).collect();
    assert!(!command_lines.is_empty(), "pr-review 应有 command= 行");
    for line in command_lines {
        for forbidden in ["git push"] {
            assert!(
                !line.contains(forbidden),
                "pr-review 的 command= 行不得含 {forbidden:?}：{line}"
            );
        }
        if line.contains("git commit") || line.contains("git reset") || line.contains("git merge --") {
            assert!(
                line.contains("worktree:\"pr-<N>\""),
                "pr-review 写树（commit / reset / merge）的命令必须带 worktree 入参，不得写主仓：{line}"
            );
        }
    }
}

#[test]
fn review_pr_uses_email_and_two_linear_commits() {
    let content = read_repo_file(".yushan/skills/pr-review/SKILL.md");
    assert!(
        content.contains("git config user.email"),
        "pr-review 应取 git 配置的邮箱作为作者判据"
    );
    assert!(
        content.contains("origin/<主线>"),
        "pr-review 应以主线为基线重排"
    );
    assert!(
        content.contains("rev-list --count origin/<主线>..HEAD"),
        "pr-review 应校验两条 commit 结构"
    );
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
fn merge_pr_body_checks_clean_tree_and_full_gate() {
    let content = read_repo_file(".yushan/skills/pr-merge/SKILL.md");
    assert!(
        content.contains("git status --porcelain"),
        "pr-merge 正文应含干净检查 git status --porcelain"
    );
    assert!(
        content.contains("verify.sh"),
        "pr-merge 正文应含完整门 verify.sh"
    );
    assert!(
        content.contains("git rebase worktree-pr-<N>"),
        "pr-merge 应以 rebase 保留两条 commit 合入主线"
    );
    assert!(
        !content.contains("git merge --squash"),
        "pr-merge 不应再 squash 掉作者边界"
    );
    assert!(
        content.contains("gh pr close <N>"),
        "pr-merge 推送成功后应关闭 GitHub PR"
    );
    assert!(
        !content.contains("gh pr delete"),
        "pr-merge 不应删除 GitHub PR 或源分支"
    );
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
            content.contains("command -v gh"),
            "{rel} 应在动手前检查 gh 是否已安装"
        );
        assert!(
            content.contains("python3 .yushan/skills/pr-review/scripts/setup_env.py"),
            "{rel} 应提醒用户执行共用的环境脚本"
        );
        assert!(
            content.contains("cli.github.com"),
            "{rel} 应提醒使用 GitHub 官方维护的安装源"
        );
    }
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
