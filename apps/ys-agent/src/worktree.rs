//! git worktree 的**唯一调用点**（全仓仅此模块 spawn `git`）：落点是 `[worktrees_dir]/<仓库的 HOME 相对路径逐分量>/<name>`（产物在仓库外），主仓根取 `--git-common-dir` 的父目录而非 `--show-toplevel`（后者在 linked worktree 内返回树根）。

use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

/// worktree 操作错误：`Display` 为带上下文的文案 + 一个稳定标识（`NotARepo` / `GitUnavailable` / …），供脚本与测试断言。
#[derive(Debug)]
pub enum WorktreeError {
    /// 当前目录不在 git 仓库内（或 `rev-parse` 非零退出）。
    NotARepo,
    /// 找不到 `git` 可执行文件（spawn 失败）。
    GitUnavailable,
    /// `name` 非法（空、含路径分隔符、`. ` / `..`）。
    InvalidName(String),
    /// 指定的工作树不存在。
    NotFound(String),
    /// 无法自动选定 `attach` 目标：`Display` 就是完整提示；刻意不复用 [`Self::NotFound`]（其外壳会套反引号并拼出无意义的 `create <提示>` 退路）。
    NoAttachTarget(String),
    /// git 命令非零退出（附 stderr 原因）。
    Git(String),
}

impl std::fmt::Display for WorktreeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            WorktreeError::NotARepo => write!(
                f,
                "当前目录不是 git 仓库（NotARepo）；worktree 只能在 git 仓库内使用"
            ),
            WorktreeError::GitUnavailable => write!(
                f,
                "找不到 git 可执行文件（GitUnavailable）；请先安装 git 并确保它在 PATH 中"
            ),
            WorktreeError::InvalidName(name) => write!(
                f,
                "非法的 worktree 名 `{name}`（InvalidName）：不得为空、不得含 `/` 或 `\\`，也不得是 `.` 或 `..`"
            ),
            WorktreeError::NotFound(name) => write!(
                f,
                "未找到 worktree `{name}`（NotFound）；可先 `ys-agent worktree create {name}`"
            ),
            WorktreeError::NoAttachTarget(msg) => write!(f, "{msg}"),
            WorktreeError::Git(msg) => write!(f, "git 命令失败（Git）：{msg}"),
        }
    }
}

impl std::error::Error for WorktreeError {}

/// 主仓信息：仓库根（`--git-common-dir` 的父目录）与其目录名。
#[derive(Debug, Clone)]
pub struct RepoInfo {
    pub root: PathBuf,
    pub name: String,
}

/// 一棵受管工作树的记录。
#[derive(Debug, Clone)]
pub struct Entry {
    pub name: String,
    pub path: PathBuf,
    pub branch: Option<String>,
    pub dirty: bool,
}

/// 进程级工作树根：装配期由 `main` 从 `ConfigPaths` 写入，此后只读。
static WORKTREES_ROOT: std::sync::RwLock<Option<PathBuf>> = std::sync::RwLock::new(None);

/// 装配期定死工作树父目录（来自 `[paths].worktrees` 或 `--config` 派生）。
pub fn set_worktrees_root(path: PathBuf) {
    if let Ok(mut slot) = WORKTREES_ROOT.write() {
        *slot = Some(path);
    }
}

/// 清空根（仅测试）。
#[cfg(test)]
pub(crate) fn clear_worktrees_root() {
    if let Ok(mut slot) = WORKTREES_ROOT.write() {
        *slot = None;
    }
}

/// 受管工作树的父目录：装配期写入的根优先，否则 `$HOME/.yushan/worktrees`；HOME 缺失时回退到**绝对**临时目录 —— 相对路径会解析到 CWD 并把树建进用户仓库。
pub fn worktrees_dir() -> PathBuf {
    if let Ok(slot) = WORKTREES_ROOT.read()
        && let Some(dir) = slot.clone()
    {
        return dir;
    }
    if let Some(home) = home_dir()
        && home.is_absolute()
    {
        return home.join(".yushan").join("worktrees");
    }
    // `TMPDIR` 被设成相对路径时 `temp_dir()` 会原样返回它 ⇒ 需要恒为绝对的兜底。
    let base = std::env::temp_dir();
    let base = if base.is_absolute() {
        base
    } else {
        fallback_tmp()
    };
    base.join(format!("yushan-worktrees-{}", std::process::id()))
}

/// `temp_dir()` 也不是绝对路径时的最后兜底：unix `/tmp`，Windows 先看 `TEMP`/`TMP` 再看系统目录。
#[cfg(windows)]
fn fallback_tmp() -> PathBuf {
    std::env::var_os("TEMP")
        .or_else(|| std::env::var_os("TMP"))
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .unwrap_or_else(|| PathBuf::from(r"C:\Windows\Temp"))
}

#[cfg(not(windows))]
fn fallback_tmp() -> PathBuf {
    PathBuf::from("/tmp")
}

/// `$HOME`（回退 `$USERPROFILE`，与 `config::Config` 的解析保持一致）。
fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
}

/// 取规范化路径；路径不存在时原样返回（不报错）。
fn canonical(path: &Path) -> PathBuf {
    let p = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    strip_verbatim(p)
}

/// Windows 的 `canonicalize` 返回 `\\?\C:\…` 逐字路径：git worktree 不认这种前缀，本仓的路径拼接也跟着带上它 ⇒ 一律去掉。
#[cfg(windows)]
pub(crate) fn strip_verbatim(p: PathBuf) -> PathBuf {
    let s = p.to_string_lossy();
    if let Some(rest) = s.strip_prefix(r"\\?\") {
        if let Some(unc) = rest.strip_prefix(r"UNC\") {
            return PathBuf::from(format!(r"\\{unc}"));
        }
        return PathBuf::from(rest);
    }
    p
}

#[cfg(not(windows))]
pub(crate) fn strip_verbatim(p: PathBuf) -> PathBuf {
    p
}

/// 校验 `name`：`path_for` 直接拼路径，未校验的 `../x` 会把落点带出 ys 目录。
pub fn validate_name(name: &str) -> Result<(), WorktreeError> {
    if name.is_empty() || name == "." || name == ".." || name.contains('/') || name.contains('\\') {
        return Err(WorktreeError::InvalidName(name.to_string()));
    }
    Ok(())
}

/// 按「仓库的 HOME 相对路径」算落点（`<dir>/<分量…>/<name>`）：逐分量**嵌套**而拼成单个目录名 ⇒ `~/a/b` 与 `~/a-b` 落点不同。
pub fn path_for(repo: &Path, name: &str) -> Result<PathBuf, WorktreeError> {
    validate_name(name)?;
    let mut path = worktrees_dir();
    for comp in repo_components(repo) {
        path.push(comp);
    }
    path.push(name);
    Ok(path)
}

/// 仓库路径的落点分量（见 [`path_for`]）：HOME 下取相对分量，HOME 外取绝对分量。
fn repo_components(repo: &Path) -> Vec<String> {
    let repo = canonical(repo);
    let relative = home_dir()
        .map(|home| canonical(&home))
        .and_then(|home| repo.strip_prefix(&home).ok().map(Path::to_path_buf))
        .filter(|rel| !rel.as_os_str().is_empty());
    let basis = relative.as_deref().unwrap_or(repo.as_path());
    basis
        .components()
        .filter_map(|c| match c {
            Component::Normal(s) => Some(s.to_string_lossy().into_owned()),
            _ => None,
        })
        .collect()
}

/// 自动命名：复用会话 id 形态 `{unix 秒}_{纳秒零填充}`，并用全局原子量兜底 — macOS 时钟精度只到微秒，同一时刻可能重名。
pub fn auto_name() -> String {
    static LAST: AtomicU64 = AtomicU64::new(0);
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let now = now
        .as_secs()
        .saturating_mul(1_000_000_000)
        .saturating_add(now.subsec_nanos() as u64);
    let key = loop {
        let last = LAST.load(Ordering::Relaxed);
        let next = if now > last {
            now
        } else {
            last.saturating_add(1)
        };
        if LAST
            .compare_exchange_weak(last, next, Ordering::Relaxed, Ordering::Relaxed)
            .is_ok()
        {
            break next;
        }
    };
    format!("{}_{:09}", key / 1_000_000_000, key % 1_000_000_000)
}

/// 主仓根与名：`git rev-parse --git-common-dir` 的父目录（**不是** `--show-toplevel`）。
pub fn main_repo(cwd: &Path) -> Result<RepoInfo, WorktreeError> {
    let out = git(cwd, &["rev-parse", "--git-common-dir"])?;
    if !out.ok {
        return Err(WorktreeError::NotARepo);
    }
    let raw = out.stdout.trim();
    if raw.is_empty() {
        return Err(WorktreeError::NotARepo);
    }
    // `--git-common-dir` 在仓根给出 `.git`、在子目录给出 `../.git` ⇒ 相对值须对 cwd 解析。
    let common = PathBuf::from(raw);
    let common = if common.is_absolute() {
        common
    } else {
        cwd.join(common)
    };
    let root = canonical(&common)
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map(Path::to_path_buf)
        .ok_or(WorktreeError::NotARepo)?;
    let name = root
        .file_name()
        .and_then(|s| s.to_str())
        .map(str::to_string)
        .ok_or(WorktreeError::NotARepo)?;
    Ok(RepoInfo { root, name })
}

/// 建一棵工作树（只 `git worktree add`，不建软链）：失败提示区分「同名分支/落点已存在 ⇒ 换名」与「陈旧登记 ⇒ `prune` 后重试一次」。
pub fn create(repo: &Path, name: Option<&str>) -> Result<Entry, WorktreeError> {
    let name = match name {
        Some(n) => {
            validate_name(n)?;
            n.to_string()
        }
        None => auto_name(),
    };
    let path = path_for(repo, &name)?;
    let root = canonical(repo);
    let branch = format!("worktree-{name}");
    let path_str = path.to_string_lossy().into_owned();

    // 落点父目录（worktrees 根到该仓子树）先建好，git 才好在其中建树。
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }

    let mut out = git(
        &root,
        &["worktree", "add", "-b", &branch, &path_str, "HEAD"],
    )?;
    if !out.ok {
        // 仅当落点**已登记但目录不存在**才 prune 重试一次；分支/落点冲突时 prune 无效（还可能误清）⇒ 直接报错。
        if is_stale_registration(&root, &path) {
            let _ = git(&root, &["worktree", "prune"]);
            out = git(
                &root,
                &["worktree", "add", "-b", &branch, &path_str, "HEAD"],
            )?;
        }
        if !out.ok {
            let msg = reason(&out);
            return Err(WorktreeError::Git(format!(
                "{msg}；{}",
                create_error_hint(&root, &name, &branch, &path)
            )));
        }
    }

    Ok(Entry {
        name,
        path,
        branch: Some(branch),
        dirty: false,
    })
}

/// `create` 的失败是否为**陈旧登记**：按**状态**（登记在、目录不在）而非 git 的 stderr 文案判定 —— 文案随版本 / locale 变。
fn is_stale_registration(root: &Path, path: &Path) -> bool {
    if path.exists() {
        return false;
    }
    git(root, &["worktree", "list", "--porcelain"])
        .map(|out| {
            out.stdout
                .lines()
                .filter_map(|line| line.strip_prefix("worktree "))
                .any(|p| canonical(Path::new(p.trim())) == canonical(path))
        })
        .unwrap_or(false)
}

/// `create` 失败的**下一步**提示：冲突类型按**状态**（分支是否已存在、落点是否已占用）而不是 git 的 stderr 文案 —— 后者随版本 / locale 变。
fn create_error_hint(root: &Path, name: &str, branch: &str, path: &Path) -> String {
    // 先判分支：`worktree add -b` 先碰分支，分支冲突时落点根本没被创建。
    if branch_exists(root, branch) {
        format!("分支 `{branch}` 已存在；请换一个名字")
    } else if path.exists() {
        format!("落点已存在同名条目；请换一个名字，或先清理 `{name}` 的既有目录")
    } else {
        "若提示该路径已被登记，可先执行 `git worktree prune` 后重试".to_string()
    }
}

/// 在**已存在**的分支 `worktree-<name>` 上重建工作树：`worktree::remove` 留分支，再同名建树时 `create` 的 `-b` 必撞「分支已存在」，故此处**不带 `-b`**。
pub(crate) fn recreate_on_branch(repo: &Path, name: &str) -> Result<Entry, WorktreeError> {
    validate_name(name)?;
    let path = path_for(repo, name)?;
    let root = canonical(repo);
    let branch = format!("worktree-{name}");
    let path_str = path.to_string_lossy().into_owned();

    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }

    let args = ["worktree", "add", &path_str, &branch];
    let mut out = git(&root, &args)?;
    if !out.ok {
        // 与 `create` 同款：仅陈旧登记（登记在、目录不在）才 prune 重试一次。
        if is_stale_registration(&root, &path) {
            let _ = git(&root, &["worktree", "prune"]);
            out = git(&root, &args)?;
        }
        if !out.ok {
            let msg = reason(&out);
            return Err(WorktreeError::Git(format!(
                "{msg}；落点 `{name}` 不可建（分支 `{branch}` 已在）；先 `git worktree prune`，或换一个树名"
            )));
        }
    }

    Ok(Entry {
        name: name.to_string(),
        path,
        branch: Some(branch),
        dirty: false,
    })
}

/// 分支是否已存在（`git show-ref --verify` 的退出码，不解析输出）。
pub(crate) fn branch_exists(root: &Path, branch: &str) -> bool {
    let refname = format!("refs/heads/{branch}");
    git(root, &["show-ref", "--verify", "--quiet", &refname])
        .map(|out| out.ok)
        .unwrap_or(false)
}

/// 列出落在**本仓落点子树**下的工作树（含路径 / 分支 / 是否脏）。
pub fn list(repo: &Path) -> Result<Vec<Entry>, WorktreeError> {
    let root = canonical(repo);
    let out = git(&root, &["worktree", "list", "--porcelain"])?;
    if !out.ok {
        return Err(WorktreeError::Git(reason(&out)));
    }
    let mut base = canonical(&worktrees_dir());
    for comp in repo_components(&root) {
        base.push(comp);
    }

    let mut entries = Vec::new();
    for block in out.stdout.split("\n\n") {
        let block = block.trim();
        if block.is_empty() {
            continue;
        }
        let mut raw_path: Option<PathBuf> = None;
        let mut branch: Option<String> = None;
        for line in block.lines() {
            if let Some(p) = line.strip_prefix("worktree ") {
                raw_path = Some(PathBuf::from(p.trim()));
            } else if let Some(b) = line.strip_prefix("branch ") {
                let b = b.trim();
                branch = Some(b.strip_prefix("refs/heads/").unwrap_or(b).to_string());
            }
        }
        let Some(raw_path) = raw_path else { continue };
        let path = canonical(&raw_path);
        // 只留本仓子树下的**直接子目录**；用 parent 精确比对，避免 `~/a/b` 与 `~/a-b` 互相串台。
        if path.parent() != Some(base.as_path()) {
            continue;
        }
        let name = path
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default();
        let dirty = is_dirty(&path);
        entries.push(Entry {
            name,
            path,
            branch,
            dirty,
        });
    }
    Ok(entries)
}

/// 删一棵工作树：直套 `git worktree remove`（留分支、脏则拒删），失败原因原样透传；仅显式 `force` 才加 `--force` —— 丢弃改动由用户决定。
pub fn remove(repo: &Path, name: &str, force: bool) -> Result<(), WorktreeError> {
    validate_name(name)?;
    let path = path_for(repo, name)?;
    let root = canonical(repo);
    let path_str = path.to_string_lossy().into_owned();
    let args = if force {
        vec!["worktree", "remove", "--force", &path_str]
    } else {
        vec!["worktree", "remove", &path_str]
    };
    let out = git(&root, &args)?;
    if !out.ok {
        return Err(WorktreeError::Git(reason(&out)));
    }
    Ok(())
}

/// 定位 `attach` 的目标：非 git / git 不可用 ⇒ 相应错误；树不存在 ⇒ [`WorktreeError::NotFound`]。
pub fn attach_target(cwd: &Path, name: &str) -> Result<PathBuf, WorktreeError> {
    validate_name(name)?;
    let repo = main_repo(cwd)?;
    let path = path_for(&repo.root, name)?;
    if !path.is_dir() {
        return Err(WorktreeError::NotFound(name.to_string()));
    }
    Ok(path)
}

/// 主仓是否存在项目级配置目录 `<主仓根>/.yushan`：它是未跟踪文件、不随 `git worktree` 迁入，`main.rs` 据此打缺失警告。
pub fn has_project_config(repo_root: &Path) -> bool {
    repo_root.join(".yushan").is_dir()
}

/// `git -C <dir> <args>` 的输出快照。
struct GitOutput {
    ok: bool,
    stdout: String,
    stderr: String,
}

/// spawn `git`：先剥掉 `GIT_DIR` / `GIT_WORK_TREE` —— 父进程导出它们会盖过 `-C <dir>` 的定位；spawn 失败 ⇒ [`WorktreeError::GitUnavailable`]。
fn git(dir: &Path, args: &[&str]) -> Result<GitOutput, WorktreeError> {
    let mut cmd = Command::new("git");
    cmd.arg("-C")
        .arg(dir)
        .args(args)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE");
    crate::detach::detach_from_terminal(&mut cmd);
    let out = cmd.output().map_err(|_| WorktreeError::GitUnavailable)?;
    Ok(GitOutput {
        ok: out.status.success(),
        stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
    })
}

/// 提取失败原因（优先 stderr，回退 stdout），空则给一句占位。
fn reason(out: &GitOutput) -> String {
    let s = if out.stderr.trim().is_empty() {
        out.stdout.trim()
    } else {
        out.stderr.trim()
    };
    if s.is_empty() {
        "（git 未输出原因）".to_string()
    } else {
        s.to_string()
    }
}

/// 树内是否有未提交改动（`git status --porcelain` 判空）。失败视为「不脏」。
fn is_dirty(path: &Path) -> bool {
    git(path, &["status", "--porcelain"])
        .map(|out| out.ok && !out.stdout.trim().is_empty())
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_env::{EnvRestore, env_lock};
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// 测试里 spawn `git`，**剥掉父进程的 `GIT_*` 定位变量** —— 否则 `git init` 会盖过 `-C`，把调用者自己的仓写成 `core.bare = true`。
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

    /// 进程内唯一临时目录（原子序号 + `process::id()`，与 `main.rs` / `toolset.rs` 同规）。
    fn unique_tmp_dir(tag: &str) -> PathBuf {
        static COUNTER: AtomicUsize = AtomicUsize::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "yushan_worktree_{tag}_{}_{}",
            std::process::id(),
            n
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// `auto_name` 形如 `{secs}_{9 位纳秒}`，且连续两次不同。
    #[test]
    fn auto_name_is_unique_and_well_formed() {
        let a = auto_name();
        let b = auto_name();
        assert_ne!(a, b, "两次自动命名不应相同：{a} / {b}");

        let (secs, nanos) = a.split_once('_').expect("应含下划线分隔");
        assert!(secs.chars().all(|c| c.is_ascii_digit()), "秒应为数字：{a}");
        assert_eq!(nanos.len(), 9, "纳秒应为 9 位零填充：{a}");
        assert!(
            nanos.chars().all(|c| c.is_ascii_digit()),
            "纳秒应为数字：{a}"
        );
    }

    /// `validate_name` 拒绝空 / 路径分隔符 / `.` / `..`，接受普通名。
    #[test]
    fn validate_name_rejects_unsafe_and_accepts_simple() {
        for bad in ["", "a/b", "..", "a\\b", "."] {
            assert!(
                matches!(validate_name(bad), Err(WorktreeError::InvalidName(_))),
                "应拒绝：{bad:?}"
            );
        }
        assert!(validate_name("feat").is_ok());
    }

    /// `path_for`：HOME 下按相对路径各分量作目录，`~/a/b` 与 `~/a-b` 不得撞同一落点。
    #[test]
    fn path_for_nests_home_relative_components() {
        let _guard = env_lock();
        let _restore = EnvRestore::capture(&["HOME", "USERPROFILE"]);

        let home = unique_tmp_dir("home");
        let trees = unique_tmp_dir("trees");
        let _root = RootGuard::set(trees.clone());
        // SAFETY: 持有 env_lock。
        unsafe {
            std::env::set_var("HOME", &home);
            std::env::remove_var("USERPROFILE");
        }

        // 仓库在 HOME 下 ⇒ 各分量逐级作目录。
        let inside = home.join("Develop").join("YuShan");
        std::fs::create_dir_all(&inside).unwrap();
        let p = path_for(&inside, "feat").unwrap();
        assert_eq!(
            p,
            trees.join("Develop").join("YuShan").join("feat"),
            "HOME 相对路径应逐分量嵌套"
        );

        // 前缀歧义：`~/a/b` 与 `~/a-b` 落点必须不同。
        let a_b = home.join("a").join("b");
        let a_b_dash = home.join("a-b");
        std::fs::create_dir_all(&a_b).unwrap();
        std::fs::create_dir_all(&a_b_dash).unwrap();
        assert_ne!(
            path_for(&a_b, "feat").unwrap(),
            path_for(&a_b_dash, "feat").unwrap(),
            "`a/b` 与 `a-b` 不得撞同一落点"
        );

        // 仓库在 HOME 外 ⇒ 绝对路径的各分量嵌套（只取 Normal 分量，与 `repo_components` 同口径）。
        let outside = unique_tmp_dir("outside");
        let p = path_for(&outside, "feat").unwrap();
        assert!(p.starts_with(&trees), "落点应在 worktrees 根下：{p:?}");
        assert_eq!(p.file_name().unwrap(), "feat");
        let outside_c = canonical(&outside);
        let rel: PathBuf = outside_c
            .components()
            .filter(|c| matches!(c, Component::Normal(_)))
            .collect();
        assert!(
            p.parent().unwrap().ends_with(&rel),
            "绝对路径分量应原样嵌套：{p:?}（期望尾段 {rel:?}）"
        );

        // 非法名仍被拒（先于任何拼接）。
        assert!(matches!(
            path_for(&inside, "../evil"),
            Err(WorktreeError::InvalidName(_))
        ));
    }

    /// 测试用 RAII：设置工作树根，作用域结束时清空（调用方仍持 `env_lock`）。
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

    /// `worktrees_dir`：无 `HOME` / `USERPROFILE` ⇒ 回退到**绝对**路径（相对路径会把树建进仓库内）。
    #[test]
    fn worktrees_dir_falls_back_to_absolute_without_home() {
        let _guard = env_lock();
        let _restore = EnvRestore::capture(&["HOME", "USERPROFILE"]);
        clear_worktrees_root();
        unsafe {
            std::env::remove_var("HOME");
            std::env::remove_var("USERPROFILE");
        }
        let dir = worktrees_dir();
        assert!(
            dir.is_absolute(),
            "无 HOME 时的回退必须是绝对路径（否则树会落进仓库内）：{dir:?}"
        );
    }

    /// 回归：测试里的 `git init` 不得改写**调用者自己的**仓库 —— 变体：删掉 [`test_git`] 的 `env_remove` ⇒ 被指向的仓被写上 `core.bare = true`。
    #[test]
    fn a_git_init_in_a_test_does_not_flip_bare_on_the_caller_repo() {
        let _guard = env_lock();
        let _restore = EnvRestore::capture(&["GIT_DIR", "GIT_WORK_TREE"]);

        // 受害者仓（= 用户自己的仓）：正常非裸库，且带一棵 linked worktree。
        let victim = canonical(&unique_tmp_dir("bare_victim"));
        assert!(test_git(&victim, &["init", "-q"]).status.success());
        let commit = test_git(
            &victim,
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
        let tree = unique_tmp_dir("bare_victim_tree");
        std::fs::remove_dir_all(&tree).unwrap();
        let tree_str = tree.to_string_lossy().into_owned();
        let add = test_git(&victim, &["worktree", "add", "-b", "wt", &tree_str, "HEAD"]);
        assert!(
            add.status.success(),
            "worktree add 应成功：{}",
            String::from_utf8_lossy(&add.stderr)
        );

        // 前提：受害者此时是可用的非裸库。
        let before = test_git(&victim, &["config", "core.bare"]);
        assert_eq!(
            String::from_utf8_lossy(&before.stdout).trim(),
            "false",
            "前提：受害者的 core.bare 是 false"
        );

        // 复现导入条件：子进程会继承 `GIT_DIR`；登记名是树落点的 basename（不是分支名）。
        let linked = victim
            .join(".git")
            .join("worktrees")
            .join(tree.file_name().unwrap());
        assert!(linked.is_dir(), "受害者应有一棵已登记的树：{linked:?}");
        unsafe { std::env::set_var("GIT_DIR", &linked) };

        // 测试本以为自己在建的仓 —— 它才是 `init` 该落的地方。
        let target = canonical(&unique_tmp_dir("bare_target"));
        assert!(test_git(&target, &["init", "-q"]).status.success());

        // 先断言事故现象：受害者被写成了裸库。
        let after = test_git(&victim, &["config", "core.bare"]);
        assert_eq!(
            String::from_utf8_lossy(&after.stdout).trim(),
            "false",
            "`GIT_DIR` 不得把别处的仓变成裸库"
        );
        let inside = test_git(&victim, &["rev-parse", "--is-inside-work-tree"]);
        assert_eq!(
            String::from_utf8_lossy(&inside.stdout).trim(),
            "true",
            "受害者仓必须仍是可用工作区（否则所有命令报「必须在一个工作区中运行」）"
        );
        assert!(
            target.join(".git").is_dir(),
            "init 应落在 `-C` 指定的目录：{target:?}"
        );
        unsafe { std::env::remove_var("GIT_DIR") };
    }

    /// `attach_target`：仓内已建同名树 ⇒ 返回该树路径；树不存在 ⇒ `NotFound`；非 git ⇒ `NotARepo`。
    #[test]
    fn attach_target_resolves_existing_tree_and_reports_missing() {
        let _guard = env_lock();
        let _restore = EnvRestore::capture(&["HOME", "USERPROFILE"]);

        let home = unique_tmp_dir("attach_home");
        let trees = unique_tmp_dir("attach_trees");
        let _root = RootGuard::set(trees.clone());
        // SAFETY: 持有 env_lock。
        unsafe {
            std::env::set_var("HOME", &home);
            std::env::remove_var("USERPROFILE");
        }

        // 真建一个 git 仓：`attach_target` 先走 `main_repo`（`rev-parse --git-common-dir`）。
        let repo = home.join("Develop").join("YuShan");
        std::fs::create_dir_all(&repo).unwrap();
        let init = test_git(&repo, &["init", "-q"]);
        assert!(init.status.success(), "git init 应成功");

        // 成功：落点上已存在同名目录（`attach_target` 只认 `is_dir`）。
        let want = path_for(&repo, "feat").unwrap();
        std::fs::create_dir_all(&want).unwrap();
        assert_eq!(
            attach_target(&repo, "feat").unwrap(),
            want,
            "应返回既有树路径"
        );

        // 失败：树不存在。
        assert!(
            matches!(
                attach_target(&repo, "ghost"),
                Err(WorktreeError::NotFound(_))
            ),
            "不存在的树应报 NotFound"
        );

        // 失败：非 git 目录。
        let plain = unique_tmp_dir("attach_plain");
        assert!(
            matches!(attach_target(&plain, "feat"), Err(WorktreeError::NotARepo)),
            "非 git 目录应报 NotARepo"
        );
    }

    /// `is_stale_registration` —— `create` 的 prune 重试判据。成功的重试在本机 git 下**不可达**（首次 add 已留下同名分支，prune 不删分支），故在此钉谓词、prune 的执行由 `tests/worktree_cli.rs` 断言。
    #[test]
    fn is_stale_registration_tracks_registered_but_missing_dir() {
        let _guard = env_lock();
        let _restore = EnvRestore::capture(&["HOME", "USERPROFILE"]);

        // 目录取 **canonical**：`temp_dir()` 派生 `/var/…` 而 git 报 `/private/var/…`；且对**已删除**的路径 `canonicalize` 不再解析符号链接。
        let home = canonical(&unique_tmp_dir("stale_home"));
        let trees = canonical(&unique_tmp_dir("stale_trees"));
        let _root = RootGuard::set(trees.clone());
        // SAFETY: 持有 env_lock。
        unsafe {
            std::env::set_var("HOME", &home);
            std::env::remove_var("USERPROFILE");
        }

        // 真建一个带一次提交的仓（`worktree add … HEAD` 需要 HEAD 存在）。
        let repo = home.join("Develop").join("YuShan");
        std::fs::create_dir_all(&repo).unwrap();
        let init = test_git(&repo, &["init", "-q"]);
        assert!(init.status.success(), "git init 应成功");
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

        let path = path_for(&repo, "feat").unwrap();
        let path_str = path.to_string_lossy().into_owned();
        // 尚未登记 ⇒ false。
        assert!(
            !is_stale_registration(&repo, &path),
            "未登记时不应判为陈旧登记：{path:?}"
        );

        // 建树：登记在、目录也在。
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let add = test_git(
            &repo,
            &["worktree", "add", "-b", "worktree-feat", &path_str, "HEAD"],
        );
        assert!(
            add.status.success(),
            "worktree add 应成功：{}",
            String::from_utf8_lossy(&add.stderr)
        );
        assert!(path.is_dir(), "树目录应存在：{path:?}");
        assert!(
            !is_stale_registration(&repo, &path),
            "目录在 ⇒ 不是陈旧登记"
        );

        // `rm -rf` 掉目录（登记仍在 git 里）⇒ true。
        std::fs::remove_dir_all(&path).unwrap();
        assert!(!path.exists(), "目录应已删除：{path:?}");
        assert!(
            is_stale_registration(&repo, &path),
            "登记在、目录不在 ⇒ 应判为陈旧登记"
        );

        // `git worktree prune` 清掉登记 ⇒ false（这正是 create 重试前的一步）。
        let prune = test_git(&repo, &["worktree", "prune"]);
        assert!(prune.status.success(), "prune 应成功");
        assert!(
            !is_stale_registration(&repo, &path),
            "prune 后登记已清除 ⇒ false"
        );
    }

    /// `create_error_hint` 的判据**只来自状态**，不看 git 的报错文案（那随版本 / locale 变）。
    #[test]
    fn create_error_hint_judges_by_state_not_git_message() {
        let _guard = env_lock();
        let _restore = EnvRestore::capture(&["HOME", "USERPROFILE"]);

        let home = canonical(&unique_tmp_dir("hint_home"));
        let trees = canonical(&unique_tmp_dir("hint_trees"));
        let _root = RootGuard::set(trees.clone());
        // SAFETY: 持有 env_lock。
        unsafe {
            std::env::set_var("HOME", &home);
            std::env::remove_var("USERPROFILE");
        }

        let repo = home.join("Develop").join("YuShan");
        std::fs::create_dir_all(&repo).unwrap();
        let init = test_git(&repo, &["init", "-q"]);
        assert!(init.status.success(), "git init 应成功");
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

        let path = path_for(&repo, "feat").unwrap();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();

        // 分支**不存在**、落点也**不存在** ⇒ 两个状态判据都不命中 ⇒ 兵底（prune 建议）。
        let fallback = create_error_hint(&repo, "feat", "worktree-feat", &path);
        assert!(
            fallback.contains("prune"),
            "分支与落点都无冲突 ⇒ 应给 prune 兵底：{fallback}"
        );

        // 建出该分支（不建树）⇒ 只有「分支已存在」这一条命中。
        let create_branch = test_git(&repo, &["branch", "worktree-feat", "HEAD"]);
        assert!(create_branch.status.success(), "git branch 应成功");

        let by_branch = create_error_hint(&repo, "feat", "worktree-feat", &path);
        assert!(
            by_branch.contains("请换一个名字") && by_branch.contains("分支"),
            "分支已存在 ⇒ 必须建议换名（不得依赖 git 的本地化文案）：{by_branch}"
        );
    }

    /// `WorktreeError` 的 `Display` 非空，且带上可供定位的上下文。
    #[test]
    fn error_display_is_nonempty_and_contextual() {
        let cases = [
            WorktreeError::NotARepo,
            WorktreeError::GitUnavailable,
            WorktreeError::InvalidName("bad/name".into()),
            WorktreeError::NotFound("ghost".into()),
            WorktreeError::NoAttachTarget("本仓还没有工作树".into()),
            WorktreeError::Git("fatal: boom".into()),
        ];
        for e in cases {
            let text = e.to_string();
            assert!(!text.is_empty(), "文案不应为空");
        }
        assert!(
            WorktreeError::InvalidName("bad/name".into())
                .to_string()
                .contains("bad/name")
        );
        assert!(
            WorktreeError::Git("fatal: boom".into())
                .to_string()
                .contains("fatal: boom")
        );
    }
}
