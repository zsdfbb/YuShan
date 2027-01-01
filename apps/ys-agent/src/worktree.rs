//! git worktree 的**唯一调用点**（全仓仅此模块 spawn `git`）：落点是 `<仓库根>/.yushan/worktree/<name>`（树在仓库写根内），主仓根取 `--git-common-dir` 的父目录而非 `--show-toplevel`（后者在 linked worktree 内返回树根）。

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

/// 受管工作树在仓内的父目录的**文本**形式（写 `info/exclude` 用：git 的 exclude 只认正斜杠）；路径拼接走 [`worktree_parent`]。
const WORKTREE_PARENT_TEXT: &str = ".yushan/worktree";

/// 路径拼接用的父目录：**按平台分隔符**拼（Windows 上 `root.join(".yushan/worktree")` 会得到混用分隔符的路径，它会原样进模型看到的提示与 `bash` 的 cwd）。
fn worktree_parent() -> PathBuf {
    Path::new(".yushan").join("worktree")
}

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
    /// 落点或 exclude 的路径不安全（不在仓库内 / 路径上有软链）：树会被建到或删到仓外。
    UnsafeLocation(String),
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
            WorktreeError::UnsafeLocation(msg) => write!(f, "{msg}"),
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

/// 落点：`<仓库根>/.yushan/worktree/<name>`。返回前校验链上无软链分量、规范化后仍在仓库内。
pub fn path_for(repo: &Path, name: &str) -> Result<PathBuf, WorktreeError> {
    validate_name(name)?;
    let root = canonical(repo);
    let path = root.join(worktree_parent()).join(name);
    verify_inside(&root, &path)?;
    Ok(path)
}

/// 落点安全校验（防仓内可写的软链把树带到仓外）：逐级看 `symlink_metadata` 不是软链，且规范化后仍在仓库根内。
fn verify_inside(root: &Path, path: &Path) -> Result<(), WorktreeError> {
    let Ok(rel) = path.strip_prefix(root) else {
        return Err(outside_error(root, path));
    };
    let mut cursor = root.to_path_buf();
    for comp in rel.components() {
        cursor.push(comp.as_os_str());
        match std::fs::symlink_metadata(&cursor) {
            Ok(meta) if meta.file_type().is_symlink() => {
                return Err(WorktreeError::UnsafeLocation(format!(
                    "落点 `{}` 的路径分量 `{}` 是软链（UnsafeLocation）；拒绝在软链后缀下建树或删目录",
                    path.display(),
                    cursor.display()
                )));
            }
            Ok(_) => {}
            Err(_) => break,
        }
    }
    // 不存在的路径 `canonicalize` 不再解析软链 ⇒ 先找最近的已存在祖先再规范化。
    if !canonical(&deepest_existing(path)).starts_with(root) {
        return Err(outside_error(root, path));
    }
    Ok(())
}

/// 落点在仓库外的统一文案（规范化以后不在仓库根内）。
fn outside_error(root: &Path, path: &Path) -> WorktreeError {
    WorktreeError::UnsafeLocation(format!(
        "落点 `{}` 不在仓库 `{}` 内（UnsafeLocation）；拒绝在仓外建树或删目录",
        path.display(),
        root.display()
    ))
}

/// 路径上最深的已存在祖先（路径自身不存在时逐级上退）。
fn deepest_existing(path: &Path) -> PathBuf {
    let mut cursor = path.to_path_buf();
    loop {
        if cursor.exists() {
            return cursor;
        }
        if !cursor.pop() {
            return path.to_path_buf();
        }
    }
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
    let common = resolve_common(cwd, raw);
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

/// `--git-common-dir` 的输出（可能是相对值）解析成绝对路径。
fn resolve_common(cwd: &Path, raw: &str) -> PathBuf {
    let common = PathBuf::from(raw);
    if common.is_absolute() {
        common
    } else {
        cwd.join(common)
    }
}

/// 本仓真正的 git 目录：`.git` 是文件（linked worktree）时也指向公共目录，不能写死 `<repo>/.git`。
fn git_dir(repo: &Path) -> Result<PathBuf, WorktreeError> {
    let out = git(repo, &["rev-parse", "--git-common-dir"])?;
    if !out.ok {
        return Err(WorktreeError::NotARepo);
    }
    let raw = out.stdout.trim();
    if raw.is_empty() {
        return Err(WorktreeError::NotARepo);
    }
    Ok(canonical(&resolve_common(repo, raw)))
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

    // 落点父目录先建好，git 才好在其中建树。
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

    // 树进仓库内 ⇒ 得让它对主仓 `git status` 不可见。
    ensure_excluded(&root)?;
    Ok(Entry {
        name,
        path,
        branch: Some(branch),
        dirty: false,
    })
}

/// 幂等追加 `.yushan/worktree/` 到 `<git 目录>/info/exclude`（不进 `.gitignore`、不进 PR diff）；`info/exclude` 是软链则拒写。
pub(crate) fn ensure_excluded(repo: &Path) -> Result<(), WorktreeError> {
    let line = format!("{WORKTREE_PARENT_TEXT}/");
    let info = git_dir(repo)?.join("info");
    let exclude = info.join("exclude");
    if let Ok(meta) = std::fs::symlink_metadata(&exclude)
        && meta.file_type().is_symlink()
    {
        return Err(WorktreeError::UnsafeLocation(format!(
            "`{}` 是软链（UnsafeLocation）；拒绝向软链写 exclude 行",
            exclude.display()
        )));
    }
    let existing = std::fs::read_to_string(&exclude).unwrap_or_default();
    if existing.lines().any(|l| l.trim() == line) {
        return Ok(());
    }
    std::fs::create_dir_all(&info)
        .map_err(|e| WorktreeError::Git(format!("无法创建 `{}`：{e}", info.display())))?;
    let sep = if existing.is_empty() || existing.ends_with('\n') {
        ""
    } else {
        "\n"
    };
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&exclude)
        .map_err(|e| WorktreeError::Git(format!("无法写 `{}`：{e}", exclude.display())))?;
    use std::io::Write;
    write!(file, "{sep}{line}\n")
        .map_err(|e| WorktreeError::Git(format!("无法写 `{}`：{e}", exclude.display())))?;
    Ok(())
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

    ensure_excluded(&root)?;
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
    let base = root.join(worktree_parent());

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
        // 只留本仓落点下的**直接子目录**（主仓自己与仓外树都被这一条滤掉）。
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

/// 删一棵工作树：默认 `--force`，两级兜底（`-f -f` → 删目录 + prune）—— 脏树/锁定的树不肯删就等于永远占盘；分支一律保留。
pub fn remove(repo: &Path, name: &str, force: bool) -> Result<(), WorktreeError> {
    validate_name(name)?;
    let path = path_for(repo, name)?;
    let root = canonical(repo);
    let path_str = path.to_string_lossy().into_owned();
    let args: Vec<&str> = if force {
        vec!["worktree", "remove", "--force", &path_str]
    } else {
        vec!["worktree", "remove", &path_str]
    };
    let mut out = git(&root, &args)?;
    if !out.ok {
        // locked 与脏树同时存在时单个 `--force` 不够，git 要两个。
        out = git(&root, &["worktree", "remove", "-f", "-f", &path_str])?;
    }
    if !out.ok {
        // git 仍拒绝 ⇒ 自己删目录（先过软链校验）再 prune 掉登记。
        verify_inside(&root, &path)?;
        let _ = std::fs::remove_dir_all(&path);
        let _ = git(&root, &["worktree", "prune"]);
    }
    if path.exists() {
        return Err(WorktreeError::Git(format!(
            "已删除 `{}` 但目录仍存在（{}）；再试：git worktree prune",
            name,
            path.display()
        )));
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

/// 主仓是否存在项目级配置（`.yushan/skills` 或 `.yushan/SYSTEM.md`）：它们不随 `git worktree` 迁入，`main.rs` 据此打缺失警告。
/// 不看 `.yushan` 目录本身 —— 建树必定造出 `.yushan/worktree`（D1），看它会让警告恒成立。
pub fn has_project_config(repo_root: &Path) -> bool {
    let dir = repo_root.join(".yushan");
    dir.join("skills").is_dir() || dir.join("SYSTEM.md").is_file()
}

/// `git -C <dir> <args>` 的输出快照。
struct GitOutput {
    ok: bool,
    stdout: String,
    stderr: String,
}

/// spawn `git`：剥掉 `GIT_DIR` / `GIT_WORK_TREE`（会盖过 `-C`），并用 `-c` 关掉仓内配置里的 fsmonitor / hooks —— `.git` 在写根内，模型可写它们，宿主的 git 不得执行。
fn git(dir: &Path, args: &[&str]) -> Result<GitOutput, WorktreeError> {
    let mut cmd = Command::new("git");
    cmd.arg("-C")
        .arg(dir)
        .args(["-c", "core.fsmonitor=false", "-c", "core.hooksPath=/dev/null"])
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

    /// 一个带一次提交的临时 git 仓（`worktree add … HEAD` 需要 HEAD 存在）。
    fn init_repo(tag: &str) -> PathBuf {
        let repo = canonical(&unique_tmp_dir(tag));
        assert!(test_git(&repo, &["init", "-q"]).status.success(), "git init 应成功");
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
        repo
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

    /// M1：落点恒为 `<仓库根>/.yushan/worktree/<name>`，与 HOME 无关。
    #[test]
    fn path_for_lands_inside_repo_without_home() {
        let _guard = env_lock();
        let _restore = EnvRestore::capture(&["HOME", "USERPROFILE"]);

        let home = unique_tmp_dir("m1_home");
        let other_home = unique_tmp_dir("m1_home2");
        // SAFETY: 持有 env_lock。
        unsafe {
            std::env::set_var("HOME", &home);
            std::env::remove_var("USERPROFILE");
        }
        let repo = canonical(&unique_tmp_dir("m1_repo"));
        let first = path_for(&repo, "feat").unwrap();
        assert_eq!(
            first,
            repo.join(".yushan").join("worktree").join("feat"),
            "落点应在仓库内的 `.yushan/worktree/<名>`"
        );
        assert!(!first.starts_with(&home), "落点不得含 HOME：{first:?}");

        // 换 HOME 不改变落点（落点只由仓库根算）。
        let repo2 = canonical(&unique_tmp_dir("m1_repo2"));
        unsafe { std::env::set_var("HOME", &other_home) };
        let second = path_for(&repo2, "feat").unwrap();
        assert_eq!(second, repo2.join(".yushan").join("worktree").join("feat"));
        assert!(!second.starts_with(&other_home), "落点不得含 HOME：{second:?}");

        // 非法名仍被拒（先于任何拼接）。
        assert!(matches!(
            path_for(&repo, "../evil"),
            Err(WorktreeError::InvalidName(_))
        ));
    }

    /// M2：建树后 `.git/info/exclude` 含 `.yushan/worktree/`、主仓 `git status --porcelain` 为空，且重复调用不重复写。
    #[test]
    fn create_excludes_tree_from_repo_status() {
        let _guard = env_lock();
        let repo = init_repo("m2");
        let entry = create(&repo, Some("feat")).expect("建树应成功");
        assert!(entry.path.is_dir(), "树目录应存在：{:?}", entry.path);

        let exclude = repo.join(".git").join("info").join("exclude");
        let text = std::fs::read_to_string(&exclude).expect("exclude 应已写出");
        assert!(
            text.lines().any(|l| l.trim() == ".yushan/worktree/"),
            "exclude 应含 `.yushan/worktree/`：\n{text}"
        );

        let status = test_git(&repo, &["status", "--porcelain"]);
        assert!(
            String::from_utf8_lossy(&status.stdout).trim().is_empty(),
            "建树后主仓 status 应为空：\n{}",
            String::from_utf8_lossy(&status.stdout)
        );

        // 幂等：再建一棵树只多一行（不重复追加）。
        create(&repo, Some("bug")).expect("第二棵树应成功");
        ensure_excluded(&repo).expect("再次调用应成功");
        let after = std::fs::read_to_string(&exclude).unwrap();
        let hits = after
            .lines()
            .filter(|l| l.trim() == ".yushan/worktree/")
            .count();
        assert_eq!(hits, 1, "exclude 行不得重复：\n{after}");
    }

    /// M6：脏树与 locked 树 `remove` 后目录消失、`git worktree list` 不再列它，分支仍保留。
    #[test]
    fn remove_frees_dirty_and_locked_trees() {
        let _guard = env_lock();
        let repo = init_repo("m6");

        // ① 脏树：默认（force=false）也走强制删除。
        let dirty = create(&repo, Some("dirty")).expect("建脏树");
        std::fs::write(dirty.path.join("uncommitted.txt"), "x\n").unwrap();
        remove(&repo, "dirty", false).expect("脏树应被删掉");
        assert!(!dirty.path.exists(), "脏树目录应消失：{:?}", dirty.path);
        assert!(branch_exists(&repo, "worktree-dirty"), "分支应保留");

        // ② locked 树（同时有未提交改动）：两级兜底。
        let locked = create(&repo, Some("locked")).expect("建 locked 树");
        std::fs::write(locked.path.join("uncommitted.txt"), "x\n").unwrap();
        let lock = test_git(&repo, &["worktree", "lock", &locked.path.to_string_lossy()]);
        assert!(
            lock.status.success(),
            "lock 应成功：{}",
            String::from_utf8_lossy(&lock.stderr)
        );
        remove(&repo, "locked", true).expect("locked 树应被删掉");
        assert!(!locked.path.exists(), "locked 树目录应消失：{:?}", locked.path);
        assert!(
            list(&repo).unwrap().is_empty(),
            "list 不应再列出已删的树：{:?}",
            list(&repo).unwrap()
        );
    }

    /// M13：往 `.git/config` 写 `core.fsmonitor` 后宿主 git 调用不得执行它（`.git` 在写根内，模型可写）。
    #[test]
    #[cfg(unix)]
    fn host_git_never_runs_repo_config_fsmonitor() {
        use std::os::unix::fs::PermissionsExt;

        let _guard = env_lock();
        let repo = init_repo("m13");
        let marker = unique_tmp_dir("m13_marker").join("ran");
        let script = repo.join("fsmon.sh");
        std::fs::write(
            &script,
            format!("#!/bin/sh\ntouch '{}'\nexit 0\n", marker.display()),
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let cfg = test_git(
            &repo,
            &["config", "core.fsmonitor", &script.to_string_lossy()],
        );
        assert!(cfg.status.success(), "写 core.fsmonitor 应成功");

        // 前提：不关掉 fsmonitor 时它真会被执行（否则本用例不证明任何东西）。
        let control = test_git(&repo, &["status", "--porcelain"]);
        assert!(
            control.status.success() && marker.exists(),
            "前提：裸 git 会产生该标记文件（fsmonitor 被 core.fsmonitor 拉起）"
        );
        std::fs::remove_file(&marker).unwrap();

        // 被测：走 `worktree::git()` 的调用不执行仓内 fsmonitor。
        create(&repo, Some("feat")).expect("建树应成功");
        assert!(
            !marker.exists(),
            "宿主 git 不得执行仓内配置的 core.fsmonitor（标记文件 {:?} 不应出现）",
            marker
        );
    }

    /// M14：`.yushan/worktree` 是指向仓外的软链 ⇒ `path_for` / `create` 报错，树不得建到仓外。
    #[test]
    #[cfg(unix)]
    fn symlinked_worktree_parent_is_rejected() {
        let _guard = env_lock();
        let repo = init_repo("m14");
        let outside = unique_tmp_dir("m14_outside");

        let parent = repo.join(".yushan").join("worktree");
        std::fs::create_dir_all(parent.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(&outside, &parent).unwrap();

        let err = path_for(&repo, "feat").expect_err("软链后缀必须被拒");
        let text = err.to_string();
        assert!(
            text.contains("软链") || text.contains("不在仓库"),
            "文案应说清是软链 / 不在仓库内：{text}"
        );
        let err = create(&repo, Some("feat")).expect_err("create 必须被拒");
        assert!(
            !outside.join("feat").exists(),
            "树不得被建到仓外：{err}"
        );

        // 落点自身是软链同样被拒。
        std::fs::remove_file(&parent).unwrap();
        std::fs::create_dir_all(&parent).unwrap();
        std::os::unix::fs::symlink(outside.join("elsewhere"), parent.join("evil")).unwrap();
        assert!(
            path_for(&repo, "evil").is_err(),
            "落点自身是软链 ⇒ path_for 应报错"
        );
    }

    /// `is_stale_registration` —— `create` 的 prune 重试判据。成功的重试在本机 git 下**不可达**（首次 add 已留下同名分支，prune 不删分支），故在此钉谓词、prune 的执行由 `tests/worktree_cli.rs` 断言。
    #[test]
    fn is_stale_registration_tracks_registered_but_missing_dir() {
        let _guard = env_lock();
        let repo = init_repo("stale");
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
        let repo = init_repo("hint");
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

    /// `attach_target`：仓内已建同名树 ⇒ 返回该树路径；树不存在 ⇒ `NotFound`；非 git ⇒ `NotARepo`。
    #[test]
    fn attach_target_resolves_existing_tree_and_reports_missing() {
        let _guard = env_lock();
        let repo = init_repo("attach");

        let want = path_for(&repo, "feat").unwrap();
        std::fs::create_dir_all(&want).unwrap();
        assert_eq!(
            attach_target(&repo, "feat").unwrap(),
            want,
            "应返回既有树路径"
        );

        assert!(
            matches!(
                attach_target(&repo, "ghost"),
                Err(WorktreeError::NotFound(_))
            ),
            "不存在的树应报 NotFound"
        );

        let plain = unique_tmp_dir("attach_plain");
        assert!(
            matches!(attach_target(&plain, "feat"), Err(WorktreeError::NotARepo)),
            "非 git 目录应报 NotARepo"
        );
    }

    /// 回归：测试里的 `git init` 不得改写**调用者自己的**仓库 —— 变体：删掉 [`test_git`] 的 `env_remove` ⇒ 被指向的仓被写上 `core.bare = true`。
    #[test]
    fn a_git_init_in_a_test_does_not_flip_bare_on_the_caller_repo() {
        let _guard = env_lock();
        let _restore = EnvRestore::capture(&["GIT_DIR", "GIT_WORK_TREE"]);

        // 受害者仓（= 用户自己的仓）：正常非裸库，且带一棵 linked worktree。
        let victim = init_repo("bare_victim");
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

    /// `WorktreeError` 的 `Display` 非空，且带上可供定位的上下文。
    #[test]
    fn error_display_is_nonempty_and_contextual() {
        let cases = [
            WorktreeError::NotARepo,
            WorktreeError::GitUnavailable,
            WorktreeError::InvalidName("bad/name".into()),
            WorktreeError::NotFound("ghost".into()),
            WorktreeError::NoAttachTarget("本仓还没有工作树".into()),
            WorktreeError::UnsafeLocation("落点不在仓库内".into()),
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
