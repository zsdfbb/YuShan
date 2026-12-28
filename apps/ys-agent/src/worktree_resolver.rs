//! `ys_tool::WorktreeResolver` 的宿主实现：树名 → 受管 worktree 落点（复用 / 硬失败 / 重建 / 建树 / 失败清理）。`git` 的 spawn 全在 `worktree` 模块。

use std::path::{Path, PathBuf};

use ys_tool::WorktreeResolver;

use crate::worktree::{self, WorktreeError};

/// 宿主侧解析器：所有受管 worktree 都落在主仓 `repo` 的 worktrees 子树下。
pub struct HostWorktrees {
    repo: PathBuf,
}

impl HostWorktrees {
    pub fn new(repo: PathBuf) -> Self {
        Self { repo }
    }
}

impl WorktreeResolver for HostWorktrees {
    fn resolve(&self, name: &str) -> Result<PathBuf, String> {
        resolve(&self.repo, name)
    }
}

/// 判定顺序见 `docs/arch/pr-review-workflow/design.md` §3：校验 → 查登记 → 复用 / 硬失败 / 重建 / 建树。
fn resolve(repo: &Path, name: &str) -> Result<PathBuf, String> {
    check_name(name)?;
    let path = worktree::path_for(repo, name).map_err(|e| e.to_string())?;
    let branch = format!("worktree-{name}");

    let entries = worktree::list(repo).map_err(|e| e.to_string())?;
    if let Some(entry) = entries.into_iter().find(|e| e.name == name)
        && let Some(found) = reuse_or_reject(entry, name, &path, &branch)?
    {
        return Ok(found);
    }
    if path.exists() {
        return Err(format!(
            "落点 `{}` 已被普通目录或文件占用（不是受管 worktree）；可先执行 `git worktree prune`，或换一个树名",
            path.display()
        ));
    }

    // 到此处落点必不存在 ⇒ 建树后若它出现就是本次刚建出的半成品。
    let built = if worktree::branch_exists(repo, &branch) {
        worktree::recreate_on_branch(repo, name)
    } else {
        worktree::create(repo, Some(name))
    };
    match built {
        Ok(_) => Ok(path),
        Err(err) => {
            if path.exists() {
                let _ = worktree::remove(repo, name, true);
            }
            Err(err.to_string())
        }
    }
}

/// 名字校验**先于任何 IO**：`validate_name` 再审首字符 `-`（`git worktree add` 会把它当开关）。
fn check_name(name: &str) -> Result<(), String> {
    worktree::validate_name(name).map_err(|e| e.to_string())?;
    if name.starts_with('-') {
        return Err(format!(
            "{}，也不得以 - 开头",
            WorktreeError::InvalidName(name.to_string())
        ));
    }
    Ok(())
}

/// 已登记的同名落点：分支不是 `worktree-<name>` ⇒ 硬失败（不 `--force`、不改 HEAD）；目录不在（陈旧登记）⇒ 不复用，交给重建那支去 prune。
fn reuse_or_reject(
    entry: worktree::Entry,
    name: &str,
    path: &Path,
    branch: &str,
) -> Result<Option<PathBuf>, String> {
    let actual = entry.branch.as_deref().unwrap_or("（detached）");
    if actual != branch {
        return Err(format!(
            "受管 worktree {name} 已存在但分支是 {actual}，不是 {branch}；拒绝接管。要复用请先 git worktree remove --force {}，或换一个树名",
            path.display()
        ));
    }
    Ok(entry.path.is_dir().then(|| path.to_path_buf()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_env::{EnvRestore, env_lock};
    use crate::worktree::{clear_worktrees_root, path_for, set_worktrees_root};
    use std::process::Command;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// 测试里 spawn `git`（剥掉 `GIT_*` 定位变量，与 `worktree` 模块的测试同规）。
    fn test_git(dir: &Path, args: &[&str]) -> std::process::Output {
        Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .output()
            .expect("spawn git（测试环境应装有 git）")
    }

    fn unique_tmp_dir(tag: &str) -> PathBuf {
        static COUNTER: AtomicUsize = AtomicUsize::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "yushan_resolver_{tag}_{}_{}",
            std::process::id(),
            n
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    struct RootGuard;

    impl RootGuard {
        fn set(path: PathBuf) -> Self {
            set_worktrees_root(path);
            Self
        }
    }

    impl Drop for RootGuard {
        fn drop(&mut self) {
            clear_worktrees_root();
        }
    }

    /// 一个带一次提交的主仓 + 临时 worktrees 根；调用方须持 `env_lock`。
    struct Fixture {
        repo: PathBuf,
        trees: PathBuf,
        _root: RootGuard,
        _restore: EnvRestore,
    }

    fn fixture(tag: &str) -> Fixture {
        let home = unique_tmp_dir(&format!("{tag}_home"));
        let trees = unique_tmp_dir(&format!("{tag}_trees"));
        let restore = EnvRestore::capture(&["HOME", "USERPROFILE"]);
        let root = RootGuard::set(trees.clone());
        // SAFETY: 调用方持 env_lock。
        unsafe {
            std::env::set_var("HOME", &home);
            std::env::remove_var("USERPROFILE");
        }
        let repo = home.join("Develop").join("YuShan");
        std::fs::create_dir_all(&repo).unwrap();
        assert!(
            test_git(&repo, &["init", "-q"]).status.success(),
            "git init 应成功"
        );
        let commit = test_git(
            &repo,
            &[
                "-c",
                "user.name=ys-test",
                "-c",
                "user.email=ys-test@example.com",
                "commit",
                "-q",
                "--allow-empty",
                "-m",
                "init",
            ],
        );
        assert!(commit.status.success(), "git commit 应成功");
        Fixture {
            repo,
            trees,
            _root: root,
            _restore: restore,
        }
    }

    /// 登记表里该名的分支。
    fn branch_of(repo: &Path, name: &str) -> Option<String> {
        worktree::list(repo)
            .unwrap()
            .into_iter()
            .find(|e| e.name == name)
            .and_then(|e| e.branch)
    }

    /// 树的 HEAD 与分支条数（用于断言「未改动」）。
    fn head_of(tree: &Path) -> String {
        let out = test_git(tree, &["rev-parse", "HEAD"]);
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    fn branch_count(repo: &Path) -> usize {
        let out = test_git(repo, &["for-each-ref", "--format=%(refname)", "refs/heads"]);
        String::from_utf8_lossy(&out.stdout).lines().count()
    }

    /// 1. 新树：落点存在、分支是 `worktree-<name>`。
    #[test]
    fn resolve_creates_new_tree() {
        let _guard = env_lock();
        let fx = fixture("new");
        let host = HostWorktrees::new(fx.repo.clone());

        let path = host.resolve("pr-42").expect("新树应建成功");

        assert_eq!(path, path_for(&fx.repo, "pr-42").unwrap());
        assert!(path.is_dir(), "落点应存在：{path:?}");
        assert_eq!(
            branch_of(&fx.repo, "pr-42").as_deref(),
            Some("worktree-pr-42")
        );
    }

    /// 2. 复用：连调两次 ⇒ HEAD 不变、分支数不增（第二次不再 `worktree add`）。
    #[test]
    fn second_call_reuses_tree() {
        let _guard = env_lock();
        let fx = fixture("reuse");
        let host = HostWorktrees::new(fx.repo.clone());

        let first = host.resolve("pr-42").expect("首次建树");
        let head = head_of(&first);
        let branches = branch_count(&fx.repo);

        let second = host.resolve("pr-42").expect("二次应复用");
        assert_eq!(second, first, "复用应返回同一落点");
        assert_eq!(head_of(&second), head, "复用不得动树 HEAD");
        assert_eq!(branch_count(&fx.repo), branches, "复用不得新建分支");
    }

    /// 3. 分支不对：登记在但分支是 `other` ⇒ `Err`，且树 HEAD 未被改动。
    #[test]
    fn existing_tree_wrong_branch_hard_fails() {
        let _guard = env_lock();
        let fx = fixture("wrong_branch");
        let host = HostWorktrees::new(fx.repo.clone());

        let path = path_for(&fx.repo, "pr-42").unwrap();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let path_str = path.to_string_lossy().into_owned();
        let add = test_git(
            &fx.repo,
            &["worktree", "add", "-b", "other", &path_str, "HEAD"],
        );
        assert!(add.status.success(), "占位建树应成功");
        let head = head_of(&path);

        let err = host.resolve("pr-42").expect_err("分支不对应硬失败");
        assert!(
            err.contains("已存在但分支是 other")
                && err.contains("不是 worktree-pr-42")
                && err.contains("拒绝接管"),
            "文案应写明分支不符并拒绝接管：{err}"
        );
        assert_eq!(head_of(&path), head, "硬失败不得动树 HEAD");
        assert_eq!(branch_of(&fx.repo, "pr-42").as_deref(), Some("other"));
    }

    /// 4. 落点被普通目录占 ⇒ `Err`，目录原样留着。
    #[test]
    fn occupied_path_is_rejected() {
        let _guard = env_lock();
        let fx = fixture("occupied");
        let host = HostWorktrees::new(fx.repo.clone());

        let path = path_for(&fx.repo, "pr-42").unwrap();
        std::fs::create_dir_all(&path).unwrap();

        let err = host.resolve("pr-42").expect_err("落点被占应报错");
        assert!(
            err.contains("prune") && err.contains("换一个树名"),
            "应提示 prune 或换名：{err}"
        );
        assert!(path.is_dir(), "普通目录不得被删：{path:?}");
    }

    /// 5. 回归：删树留分支后重建 ⇒ 成功且分支仍是 `worktree-<name>`。
    #[test]
    fn recreate_after_tree_removed_with_branch_left() {
        let _guard = env_lock();
        let fx = fixture("recreate");
        let host = HostWorktrees::new(fx.repo.clone());

        host.resolve("pr-42").expect("先建树");
        worktree::remove(&fx.repo, "pr-42", true).expect("删树（留分支）");
        let path = path_for(&fx.repo, "pr-42").unwrap();
        assert!(!path.exists(), "树已删：{path:?}");
        assert_eq!(branch_of(&fx.repo, "pr-42"), None, "删树后登记应已清除");
        assert_eq!(
            branch_count(&fx.repo),
            2,
            "分支留着（master + worktree-pr-42）"
        );

        let rebuilt = host.resolve("pr-42").expect("应能重建");
        assert_eq!(rebuilt, path);
        assert!(path.is_dir(), "重建后的落点应存在：{path:?}");
        assert_eq!(
            branch_of(&fx.repo, "pr-42").as_deref(),
            Some("worktree-pr-42"),
            "重建后应挂在既有分支上"
        );
        assert_eq!(branch_count(&fx.repo), 2, "重建不得新建分支");
    }

    /// 6. 名字非法 ⇒ `Err`，且先于任何 IO（worktrees 根下连子树都没建）。
    #[test]
    fn invalid_name_rejected_without_side_effects() {
        let _guard = env_lock();
        let fx = fixture("invalid");
        let host = HostWorktrees::new(fx.repo.clone());
        let base = path_for(&fx.repo, "probe")
            .unwrap()
            .parent()
            .unwrap()
            .to_path_buf();

        for bad in ["", "..", "a/b", "-x"] {
            let err = host.resolve(bad).expect_err("非法名应被拒");
            assert!(
                err.contains("InvalidName"),
                "{bad:?} 的文案应含 InvalidName：{err}"
            );
            assert!(!base.exists(), "{bad:?} 不得产生任何落点目录：{base:?}");
        }
        let dash = host.resolve("-x").unwrap_err();
        assert!(
            dash.contains("不得以 - 开头"),
            "首字符 `-` 的文案应写明不得以 - 开头：{dash}"
        );
    }

    /// 7. 建树失败（post-checkout 钩子退出 1：落点已被建出且登记）⇒ 根下无该落点（清理生效）。
    #[test]
    fn failed_create_leaves_no_tree_dir() {
        let _guard = env_lock();
        let fx = fixture("failed");
        let host = HostWorktrees::new(fx.repo.clone());

        let hook = fx.repo.join(".git").join("hooks").join("post-checkout");
        std::fs::write(&hook, "#!/bin/sh\nexit 1\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
        }

        let err = host.resolve("pr-42").expect_err("钩子失败 ⇒ 建树应失败");
        assert!(err.contains("git 命令失败"), "应透传 git 的失败：{err}");

        let path = path_for(&fx.repo, "pr-42").unwrap();
        assert!(!path.exists(), "失败不得留半棵树：{path:?}");
        assert_eq!(branch_of(&fx.repo, "pr-42"), None, "失败后不得留登记");
        assert!(fx.trees.is_dir(), "worktrees 根本身仍在：{:?}", fx.trees);
    }

    /// 8. 陈旧登记（登记在、目录被删）⇒ 不复用空路径，走重建那支 prune 后重建。
    #[test]
    fn stale_registration_is_pruned_and_rebuilt() {
        let _guard = env_lock();
        let fx = fixture("stale");
        let host = HostWorktrees::new(fx.repo.clone());

        let path = host.resolve("pr-42").expect("先建树");
        std::fs::remove_dir_all(&path).unwrap();
        assert!(!path.exists(), "目录已删掉：{path:?}");

        let rebuilt = host.resolve("pr-42").expect("陈旧登记应 prune 后重建");
        assert_eq!(rebuilt, path);
        assert!(path.is_dir(), "重建后的落点应存在：{path:?}");
        assert_eq!(
            branch_of(&fx.repo, "pr-42").as_deref(),
            Some("worktree-pr-42")
        );
    }
}
