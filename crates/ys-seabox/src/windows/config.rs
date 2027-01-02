//! Windows AppContainer 沙箱配置。
//!
//! 与 [`crate::macos::config`] 同构：**无条件编译**，Linux / macOS 的 CI 也能单测。
//! 配置面与 Linux / macOS 双向互斥（`create_sandbox_impl` 负责判）。
//!
//! 决策：`docs/adr/0103-windows-sandbox-backend.md`。

use std::path::{Path, PathBuf};

/// 读模式。与 [`crate::macos::config::MacReadMode`] 同名同义，但**实现相反**：
/// macOS 的 `All` 是 `(allow file-read*)`，Windows 的 `All` 是「显式授一组系统读根」——
/// AppContainer 默认拒读，没有「读全盘」这条捷径（design §2.1）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum WindowsReadMode {
    /// 系统读根（`%SystemRoot%` / `%SystemRoot%\System32` / `Program Files` 两处）+ 白名单目录。
    /// 默认值。注意**不等于** Linux 的 `/:ro` 或 macOS 的 `All`：用户目录仍不可读。
    #[default]
    All,
    /// 只读白名单（显式列出的路径）。
    Only(Vec<PathBuf>),
}

/// Windows AppContainer 配置（`--windows-*`）。仅在 Windows 生效。
///
/// 全空不是「直通」：`WinSandbox::new` 不查 [`is_configured`](Self::is_configured)，
/// 建沙箱后总是按 `resolve()` 定型的读写根施加限制（fail-closed）。
/// `credential_paths` 尚未生效（Windows 侧无凭据拒绝清单）。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct WindowsConfig {
    /// 可写目录根（递归，含删除权）。对应 `--windows-write`。
    pub write: Vec<PathBuf>,
    /// workspace 写根（`--windows-workspace`）。语义是**替换**而非追加（与 `--mac-workspace` 一致）。
    pub workspace: Option<PathBuf>,
    /// 读白名单（`--windows-read`）。出现的路径进 `WindowsReadMode::Only`。
    pub read: Vec<PathBuf>,
    /// 读模式。`None` = 跟随默认（[`WindowsReadMode::All`]）。
    pub read_mode: Option<WindowsReadMode>,
    /// 凭据拒绝清单的替换值（`None` = 用默认清单；空列表 = 一条都不拒）。
    pub credential_paths: Option<Vec<PathBuf>>,
}

impl WindowsConfig {
    /// 用户是否**真的**配了 Windows 策略（诊断用，不参与是否进沙箱的判定）。
    ///
    /// **逐字段显式检查，严禁 `self != &Self::default()`**：值相等不等于「未配」
    /// （与 `MacOsConfig::is_configured` 同一条理由，design §4.2）。
    pub fn is_configured(&self) -> bool {
        !self.write.is_empty()
            || self.workspace.is_some()
            || !self.read.is_empty()
            || self.read_mode.is_some()
            || self.credential_paths.is_some()
    }

    /// 追加一个可写目录根（等价于 `--windows-write PATH`）。
    pub fn with_write(mut self, path: impl Into<PathBuf>) -> Self {
        self.write.push(path.into());
        self
    }

    /// 设置 workspace 写根（等价于 `--windows-workspace PATH`）。
    pub fn with_workspace(mut self, path: impl Into<PathBuf>) -> Self {
        self.workspace = Some(path.into());
        self
    }

    /// 追加一条读白名单（等价于 `--windows-read PATH`，出现即切到 `Only` 模式）。
    pub fn with_read(mut self, path: impl Into<PathBuf>) -> Self {
        let path = path.into();
        match self.read_mode.take() {
            Some(WindowsReadMode::Only(mut paths)) => {
                if !paths.contains(&path) {
                    paths.push(path);
                }
                self.read_mode = Some(WindowsReadMode::Only(paths));
            }
            // 未设或已是 `All`（`with_read_all`）⇒ 切到 Only 并只留本路径，与 macOS `--mac-read` 同规。
            _ => self.read_mode = Some(WindowsReadMode::Only(vec![path])),
        }
        self
    }

    /// 读全开（等价于 `--windows-read-all`）。
    pub fn with_read_all(mut self) -> Self {
        self.read_mode = Some(WindowsReadMode::All);
        self
    }

    /// 直接换整份凭据拒绝清单（`None` = 回默认清单）。
    pub fn with_credential_paths<I, P>(mut self, paths: I) -> Self
    where
        I: IntoIterator<Item = P>,
        P: Into<PathBuf>,
    {
        self.credential_paths = Some(paths.into_iter().map(Into::into).collect());
        self
    }

    /// 校验 Windows 侧配置能否送进 AppContainer 构造器。
    ///
    /// 检查：路径必须是**绝对路径**（AppContainer 的 ACL 授予只认绝对路径）。
    /// 与 Linux 字段的双向互斥检查由 `src/lib.rs` 的 `create_sandbox_impl` 负责。
    pub fn validate(&self) -> anyhow::Result<()> {
        for p in self
            .write
            .iter()
            .chain(self.workspace.iter())
            .chain(self.read.iter())
            .chain(self.credential_paths.iter().flatten())
        {
            check_abs(p)?;
        }
        if let Some(WindowsReadMode::Only(paths)) = &self.read_mode {
            if paths.is_empty() {
                anyhow::bail!(
                    "Windows read mode `Only` requires at least one path (`--windows-read PATH`)"
                );
            }
            for p in paths {
                check_abs(p)?;
            }
        }
        Ok(())
    }

    /// 定型成可执行的策略。
    ///
    /// `read_roots` / `write_roots` 是**需要显式授 ACE 的路径**；系统目录（`%SystemRoot%` 等）
    /// 天然带 `ALL APPLICATION PACKAGES` 读权限，不列入（也不该去改系统目录 DACL —— 那会报 error 5）。
    pub fn resolve(&self, cwd: &Path) -> anyhow::Result<ResolvedPolicy> {
        let mut read_roots: Vec<PathBuf> = self.read.clone();
        if let Some(WindowsReadMode::Only(paths)) = &self.read_mode {
            read_roots.extend(paths.clone());
        }

        let mut write_roots: Vec<PathBuf> = self.write.clone();
        if let Some(ws) = &self.workspace {
            if !write_roots.contains(ws) {
                write_roots.push(ws.clone());
            }
        }
        // workspace 默认写根（与 macOS `workspace-write` 预设同规）。
        if write_roots.is_empty() {
            write_roots.push(cwd.to_path_buf());
        }
        // 可写目录必须同时可读：Windows ACL 里读写是两组权限，只授写等于写不了。
        for w in &write_roots {
            if !read_roots.contains(w) {
                read_roots.push(w.clone());
            }
        }
        // 临时目录可写也是必备（构建工具、`TMPDIR` 落盘）。
        if let Ok(tmp) = std::env::var("TEMP") {
            let tmp = PathBuf::from(tmp);
            if !tmp.as_os_str().is_empty() && !write_roots.contains(&tmp) {
                write_roots.push(tmp.clone());
                if !read_roots.contains(&tmp) {
                    read_roots.push(tmp);
                }
            }
        }

        Ok(ResolvedPolicy {
            read_roots,
            write_roots,
        })
    }
}

/// 定型后的策略：一组读根 + 一组写根。AppContainer 的 ACL 授予就按这两张表来。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ResolvedPolicy {
    pub read_roots: Vec<PathBuf>,
    pub write_roots: Vec<PathBuf>,
}

/// AppContainer 的 ACL 授予只认绝对路径。
fn check_abs(p: &Path) -> anyhow::Result<()> {
    if !p.is_absolute() {
        anyhow::bail!(
            "Windows sandbox path must be absolute (AppContainer ACL grants reject relative paths): {}",
            p.display()
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_is_not_configured() {
        assert!(!WindowsConfig::default().is_configured());
        // 读全开是「显式配置」的一种（与 macOS 的 `net` 只判 is_some 同规）。
        assert!(WindowsConfig::default().with_read_all().is_configured());
    }

    #[test]
    fn read_switches_to_only_and_sets_configured() {
        let cfg = WindowsConfig::default().with_read("/x");
        assert!(cfg.is_configured());
        assert_eq!(
            cfg.read_mode,
            Some(WindowsReadMode::Only(vec![PathBuf::from("/x")]))
        );
    }

    /// 平台原生绝对路径：`C:\work` 在 unix 上是相对路径（`\` 只是普通字符）⇒ `is_absolute()` 为假。
    fn abs(name: &str) -> PathBuf {
        if cfg!(windows) {
            PathBuf::from(format!(r"C:\{name}"))
        } else {
            PathBuf::from(format!("/{name}"))
        }
    }

    #[test]
    fn validate_rejects_relative_paths() {
        assert!(
            WindowsConfig::default()
                .with_write("relative/dir")
                .validate()
                .is_err()
        );
        assert!(WindowsConfig::default().with_write(abs("work")).validate().is_ok());
    }

    #[test]
    fn resolve_makes_write_roots_readable_too() {
        let cfg = WindowsConfig::default().with_write("C:\\work");
        let p = cfg.resolve(Path::new("C:\\cwd")).unwrap();
        assert!(p.write_roots.contains(&PathBuf::from("C:\\work")));
        assert!(p.read_roots.contains(&PathBuf::from("C:\\work")));
    }

    #[test]
    fn only_mode_keeps_explicit_read_roots() {
        let cfg = WindowsConfig::default().with_read("C:\\only");
        let p = cfg.resolve(Path::new("C:\\cwd")).unwrap();
        assert!(p.read_roots.contains(&PathBuf::from("C:\\only")));
        // `Only` 不补系统读根：白名单只由用户给的路径组成（cwd 例外——它是默认 workspace 写根）。
        assert!(!p.read_roots.iter().any(|r| r.ends_with("ProgramFiles")));
    }
}
