//! `MemoryStore` —— 磁盘是**真值**，内存只是它的镜像（设计 §4.5 / §4.8）。
//!
//! # 两层位置键（设计 §4.3）
//!
//! `roots[0]` = 项目级（`<cwd>/.yushan/memory`）、`roots[1]` = 用户级（`<home>/.yushan/memory`），
//! 每层一个目录，里面放 [`MEMORY_FILE`]（真值）与 [`RETIRED_FILE`]（`retire` 归档）。
//! 同 `id` ⇒ 项目级**整条替换**用户级（不字段合并），合并视图**按 `id` 升序**。
//! [`MemoryStore::add`] 一律写项目级；`revise` / `retire` 改**可见的那一条**所在的层。
//! `roots` 为空 ⇒ 纯内存（测试用），一个字节都不落盘。
//!
//! # 六道护栏都在写路径上（设计 §4.4 / §4.6）
//!
//! | # | 手段 | 落点 |
//! |---|---|---|
//! | 1 | 单条 ≤ [`MAX_TEXT_BYTES`] 且强制单行 | [`MemoryStore::apply`] 的 `normalize_text` + 长度检查 |
//! | 2 | `add` 撞 id ⇒ [`MemoryReject::DuplicateId`]；`revise`/`retire` 未恰好命中一条 ⇒ `NotFound` / `Ambiguous` | `apply` + [`locate`] |
//! | 3 | 合并后 ≤ [`MAX_ENTRIES`] **且**渲染块放得下这一条（4 KB） | [`over_capacity`] |
//! | 4 | `source` 只存不渲 | 写盘走 [`render_disk_line`]，索引走 [`render::index_block_with_path`] |
//! | 5 | 两层合并：同 id 项目级整条替换 | [`merged`] |
//! | 6 | 落盘失败 ⇒ `Err`，**内存不动** | `apply` 里「先落盘、后提交」的顺序 |
//!
//! # 与 `TodoStore` 的三处**有意分歧**
//!
//! 1. **落盘失败返回 `Err`**，不静默吞。`TodoStore` 的落盘函数无返回值、且所有 IO 错误
//!    静默丢弃 —— 那边**内存是本次进程的真值**，丢的只是一份清单。这边**磁盘是真值**，
//!    静默吞 ⇒ 模型与用户都以为记住了，进程退出后这条记忆蒸发（设计 §4.8）。
//! 2. **绝不换目标目录**。`TodoStore` 随会话切换（`/new` 换清单路径并清空），记忆**绝不**：
//!    跨会话存活是它的全部意义，作用域键是 `open` 时定下的进程内常量。本类型刻意**没有**
//!    任何「切换会话 / 清空」入口（`tests::there_is_no_retarget_and_content_survives_reopen`
//!    把这条约定变成可测）。
//! 3. **tmp 文件名含 `pid`**：`<stem>.<pid>.<进程内原子序号>.tmp`。只有序号没有 pid 时，
//!    同目录的两个进程 / 并行测试会撞名并互相截断（`AGENTS.md` 的硬约定）。
//!
//! # 锁纪律：`inner` 只护镜像，`fs` 一律在它之外
//!
//! 写路径不能把 `fs` 放进 `inner` 锁（设计 §8 风险 5：那就是「锁内 IO」）。但「算完状态 →
//! 落盘 → 提交」若完全没有互斥，第二个写入者会在两者之间提交，于是后 `rename` 的那份
//! **覆盖掉前一个写入**（torn write，且丢的是被覆盖者的条目）。
//!
//! 所以写路径分两步持两把锁，**锁序恒为 `write_gate` → `inner`**：
//!
//! 1. 取 `write_gate`（整段独占，写入者之间串行）；
//! 2. 持 `inner` **只克隆**镜像、立刻放锁；候选状态与 `fs` 都在锁外算/做；
//! 3. `fs` 成功后重新持 `inner` 提交（此时镜像不可能已被改动 —— 唯一的变更来源是写入者，
//!    而它们都被 `write_gate` 挡在 1 之外）。
//!
//! 不会死锁：两把锁都是**叶子锁** —— 持锁期间只做 `fs` 与内存运算，绝不回调本类型的任何
//! 加锁方法，故无环。不会撕裂：镜像的每一次替换都是「整分量赋值」，且只在 `rename` 成功
//! 之后进行；读路径（[`MemoryStore::snapshot`] / `index_block`）只持 `inner`，看到的是某个
//! **提交完成**的整份状态。并发用例见 `tests::concurrent_adds_stay_consistent`。
//!
//! 跨进程并发写仍可能丢一次写入（最后一次 `rename` 胜）—— 这是设计 §8 风险 5 的**已知
//! 局限**：不引锁文件，极端情况下丢一条记忆，而不是坏数据。

use std::collections::HashSet;
use std::fs;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use crate::entry::{
    MemoryEntry, is_valid_id, normalize_text, parse_line, render_disk_line, render_line,
};
use crate::render::{self, MAX_BLOCK_BYTES};

/// 单条正文的字节上限（设计 §4.6）。
pub const MAX_TEXT_BYTES: usize = 160;

/// 两层合并后的条目总数上限（设计 §4.6）。
pub const MAX_ENTRIES: usize = 24;

/// 每层的真值文件名。
const MEMORY_FILE: &str = "MEMORY.md";

/// `retire` 的归档文件名（只追加，读路径不碰它）。
const RETIRED_FILE: &str = "MEMORY.retired.md";

/// 写入被拒绝的原因。**每一条都是模型可见文案**，见 [`MemoryReject::message`]。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MemoryReject {
    /// `id` 不是非空的 `[A-Za-z0-9._-]`。
    InvalidId(String),
    /// `add` 撞上已存在的 `id`（任一层）。
    DuplicateId(String),
    /// `revise` / `retire` 没命中任何一条；`index` 是回喂用的当前索引。
    NotFound {
        /// 未命中的 `id`。
        id: String,
        /// 回喂给模型的当前索引块。
        index: String,
    },
    /// 同一层里有 `count` 行用了同一个 `id`（手写文件造成），改哪一条都不确定。
    Ambiguous {
        /// 重复的 `id`。
        id: String,
        /// 命中条数。
        count: usize,
    },
    /// 正文超过 [`MAX_TEXT_BYTES`]（折行之后）。
    TextTooLong {
        /// 实际字节数。
        bytes: usize,
        /// 上限。
        limit: usize,
    },
    /// 正文折行后为空。
    EmptyText,
    /// 条数或渲染块放不下这一条；`index` 是回喂用的当前索引。
    Full {
        /// 当前条数（**不含**本次被拒的那条）。
        count: usize,
        /// 条数上限。
        limit: usize,
        /// 回喂给模型的当前索引块。
        index: String,
    },
    /// 磁盘写失败；`String` 是给日志的原始错误，**不进**模型可见文案。
    Io(String),
}

impl MemoryReject {
    /// 模型可见文案（设计 §1.3 的表，逐字）。
    pub fn message(&self) -> String {
        match self {
            Self::InvalidId(id) => {
                format!("id 不合法 ({id})：只能是非空的字母、数字与 `.` `_` `-`")
            }
            Self::DuplicateId(id) => format!("id 已存在 ({id})，用 revise 改，或换个 id"),
            Self::NotFound { id, index } => format!("revise 未命中 ({id})；当前索引：{index}"),
            Self::Ambiguous { id, count } => format!(
                "id 有 {count} 条重复 ({id})；重启 agent 后再编辑 MEMORY.md 删掉多余的那条\
                 （进程运行期间直接改会在下次写入时被覆盖）"
            ),
            Self::TextTooLong { bytes, limit } => {
                format!("这条 {bytes} B 超过 {limit} B，请压成一句")
            }
            Self::EmptyText => "正文为空，写一句话摘要".to_string(),
            Self::Full {
                count,
                limit,
                index,
            } => format!("已满 {count}/{limit}，先 retire 一条再写；当前索引：{index}"),
            Self::Io(_) => "写入失败（磁盘），本条未保存".to_string(),
        }
    }
}

impl std::fmt::Display for MemoryReject {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message())
    }
}

impl std::error::Error for MemoryReject {}

/// 一次写操作（三个动作的闭集，设计 §4.2）。
#[derive(Debug, Clone, Copy)]
enum Op<'a> {
    Add {
        id: &'a str,
        text: &'a str,
        source: Option<&'a str>,
    },
    Revise {
        id: &'a str,
        text: &'a str,
        source: Option<&'a str>,
    },
    Retire {
        id: &'a str,
        source: Option<&'a str>,
    },
}

impl<'a> Op<'a> {
    fn id(self) -> &'a str {
        match self {
            Self::Add { id, .. } | Self::Revise { id, .. } | Self::Retire { id, .. } => id,
        }
    }

    fn source(self) -> Option<&'a str> {
        match self {
            Self::Add { source, .. }
            | Self::Revise { source, .. }
            | Self::Retire { source, .. } => source,
        }
    }
}

/// 条目所在的层。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Layer {
    /// `roots[0]`。
    Project,
    /// `roots[1]`。
    User,
}

impl Layer {
    fn index(self) -> usize {
        match self {
            Self::Project => 0,
            Self::User => 1,
        }
    }
}

/// `locate` 的两种未命中（由调用方补上回喂索引）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Miss {
    NotFound,
    Ambiguous(usize),
}

impl Miss {
    fn into_reject(self, id: &str, index: impl FnOnce() -> String) -> MemoryReject {
        match self {
            Self::NotFound => MemoryReject::NotFound {
                id: id.to_owned(),
                index: index(),
            },
            Self::Ambiguous(count) => MemoryReject::Ambiguous {
                id: id.to_owned(),
                count,
            },
        }
    }
}

/// 跨会话长期记忆的**唯一写入口**：内存镜像 + 两层合并 + 原子重写。
///
/// 生命周期由接线器持有（`Arc`）；`/new` / `/resume` **不**换目标目录（模块头分歧 2）。
pub struct MemoryStore {
    inner: Mutex<Inner>,
    /// 写入串行化（模块头的「锁纪律」）。读路径不碰它。
    write_gate: Mutex<()>,
}

struct Inner {
    /// `roots[0]` 的镜像。
    project: Vec<MemoryEntry>,
    /// `roots[1]` 的镜像。
    user: Vec<MemoryEntry>,
    /// 两层目录，`[]` ⇒ 纯内存。
    roots: Vec<PathBuf>,
    /// 启动期提示（读失败 / 两层遮蔽）。**只给一次**。
    degraded: Option<String>,
}

impl MemoryStore {
    /// 打开两层；`roots` 为空 ⇒ 纯内存（不落盘）。
    ///
    /// 读失败 ⇒ 该层按空清单继续 + 一句提示（[`Self::take_degraded_hint`]），**绝不 panic**：
    /// 记忆是辅助状态，为它挡住整个进程启动是拿主功能换副功能。
    pub fn open(roots: &[PathBuf]) -> Arc<Self> {
        let roots: Vec<PathBuf> = roots.to_vec();
        let (project, user, notes) = read_roots(&roots);

        Arc::new(Self {
            inner: Mutex::new(Inner {
                project,
                user,
                roots,
                degraded: if notes.is_empty() {
                    None
                } else {
                    Some(notes.join("；"))
                },
            }),
            write_gate: Mutex::new(()),
        })
    }

    /// 重设作用域根并按新根重读两层（`/resume` 换工作区时调，设计 §4.3）。
    ///
    /// 根与当前相同时直接返回：`build` 在启动期也会调它，恒重读会让哈希无谓抖动。
    /// **纯内存 store（`roots` 为空）恒不重设** —— 它表示「不读不写盘」，
    /// 变成读盘会让调用方（测试 harness、开关关的降级态）意外看到真实用户记忆。
    /// 降级提示**累积**而不清空 —— 新根可能带来新诊断，旧提示尚未被取走。
    pub fn reopen(&self, roots: &[PathBuf]) {
        let _gate = self.gate();
        let unchanged = {
            let inner = self.lock_inner();
            inner.roots.is_empty() || inner.roots == roots
        };
        if unchanged {
            return;
        }

        let (project, user, notes) = read_roots(roots);
        let mut inner = self.lock_inner();
        inner.project = project;
        inner.user = user;
        inner.roots = roots.to_vec();
        if !notes.is_empty() {
            let fresh = notes.join("；");
            inner.degraded = Some(match inner.degraded.take() {
                Some(previous) => format!("{previous}；{fresh}"),
                None => fresh,
            });
        }
    }

    /// 合并后的条目视图：项目级同 `id` 整条替换用户级，按 `id` 升序。
    pub fn snapshot(&self) -> Vec<MemoryEntry> {
        let inner = self.lock_inner();
        merged(&inner.project, &inner.user)
    }

    /// 合并视图为空（不是「文件为空」—— 坏行同样不算条目）。
    pub fn is_empty(&self) -> bool {
        self.snapshot().is_empty()
    }

    /// 渲染好的注入块；省略行里的路径用**项目级**那份真值。
    pub fn index_block(&self) -> String {
        let inner = self.lock_inner();
        render::index_block_with_path(
            &merged(&inner.project, &inner.user),
            &memory_path(&inner.roots),
        )
    }

    /// 当前内容哈希，供 `should_inject` 比较；空索引 ⇒ `0`。
    ///
    /// 取的是块**正文**（首行标记里那个数的同一份字节），因此与 `fnv1a:` 标记同源。
    pub fn index_hash(&self) -> u64 {
        let block = self.index_block();
        match block_body(&block) {
            Some(body) => render::index_hash(body),
            None => 0,
        }
    }

    /// 取走启动期提示（**只给一次**）。去处由接线器决定 —— 本 crate 绝不 `print`。
    pub fn take_degraded_hint(&self) -> Option<String> {
        self.lock_inner().degraded.take()
    }

    /// 新增一条（写项目级）。
    pub fn add(
        &self,
        id: &str,
        text: &str,
        source: Option<&str>,
    ) -> Result<MemoryEntry, MemoryReject> {
        self.apply(Op::Add { id, text, source })
    }

    /// 改写唯一命中的那条（正文与 `source` 一并替换；`source` 为 `None` ⇒ 该条不再带来源）。
    pub fn revise(
        &self,
        id: &str,
        text: &str,
        source: Option<&str>,
    ) -> Result<MemoryEntry, MemoryReject> {
        self.apply(Op::Revise { id, text, source })
    }

    /// 退役：追加到同层 [`RETIRED_FILE`]，再从 [`MEMORY_FILE`] 移除。
    ///
    /// 归档那次写入**先做**（设计 §4.4）；主文件重写失败时归档里会多一行、而该条仍在册 ——
    /// 宁可多一行历史，也不丢条目。
    pub fn retire(&self, id: &str, source: Option<&str>) -> Result<MemoryEntry, MemoryReject> {
        self.apply(Op::Retire { id, source })
    }

    fn apply(&self, op: Op<'_>) -> Result<MemoryEntry, MemoryReject> {
        // ── 1. 串行化写入者（`fs` 绝不进 `inner` 锁，模块头的锁纪律）──────────────
        let _gate = self.gate();

        let id = op.id().to_owned();
        if !is_valid_id(&id) {
            return Err(MemoryReject::InvalidId(id));
        }

        // 护栏 1：折行 + 单条字节上限。
        let text = match op {
            Op::Retire { .. } => String::new(),
            Op::Add { text, .. } | Op::Revise { text, .. } => normalize_text(text),
        };
        if !matches!(op, Op::Retire { .. }) {
            if text.is_empty() {
                return Err(MemoryReject::EmptyText);
            }
            if text.len() > MAX_TEXT_BYTES {
                return Err(MemoryReject::TextTooLong {
                    bytes: text.len(),
                    limit: MAX_TEXT_BYTES,
                });
            }
        }

        // ── 2. 持 `inner` 只做克隆，接着就放锁 ─────────────────────────────────
        let (roots, mut project, mut user) = {
            let inner = self.lock_inner();
            (
                inner.roots.clone(),
                inner.project.clone(),
                inner.user.clone(),
            )
        };
        let path = memory_path(&roots);
        let index_of = |p: &[MemoryEntry], u: &[MemoryEntry]| {
            render::index_block_with_path(&merged(p, u), &path)
        };
        let source = op.source().map(str::to_owned);
        // 「已满 n/24」里的 n 是**本次尝试之前**的条数。
        let current = merged(&project, &user).len();
        let mut archived: Option<MemoryEntry> = None;

        // ── 3. 在候选状态上过护栏 2 / 3（`fs` 与 `inner` 都不在手上）───────────
        let (layer, written) = match op {
            Op::Add { .. } => {
                if project.iter().any(|e| e.id == id) || user.iter().any(|e| e.id == id) {
                    return Err(MemoryReject::DuplicateId(id));
                }
                let entry = MemoryEntry {
                    id: id.clone(),
                    text,
                    source,
                };
                project.push(entry.clone());
                if over_capacity(&project, &user, &entry, &path) {
                    project.pop();
                    return Err(MemoryReject::Full {
                        count: current,
                        limit: MAX_ENTRIES,
                        index: index_of(&project, &user),
                    });
                }
                (Layer::Project, entry)
            }
            Op::Revise { .. } => {
                let (layer, slot) = locate(&project, &user, &id)
                    .map_err(|miss| miss.into_reject(&id, || index_of(&project, &user)))?;
                let entry = MemoryEntry {
                    id: id.clone(),
                    text,
                    source,
                };
                let (mut project_candidate, mut user_candidate) = (project.clone(), user.clone());
                match layer {
                    Layer::Project => project_candidate[slot] = entry.clone(),
                    Layer::User => user_candidate[slot] = entry.clone(),
                }
                if over_capacity(&project_candidate, &user_candidate, &entry, &path) {
                    return Err(MemoryReject::Full {
                        count: current,
                        limit: MAX_ENTRIES,
                        index: index_of(&project, &user),
                    });
                }
                project = project_candidate;
                user = user_candidate;
                (layer, entry)
            }
            Op::Retire { .. } => {
                let (layer, slot) = locate(&project, &user, &id)
                    .map_err(|miss| miss.into_reject(&id, || index_of(&project, &user)))?;
                let target = match layer {
                    Layer::Project => &mut project,
                    Layer::User => &mut user,
                };
                let mut entry = target.remove(slot);
                if source.is_some() {
                    entry.source = source;
                }
                archived = Some(entry.clone());
                (layer, entry)
            }
        };

        // ── 4. 落盘（`inner` 不在手上）；成功之前镜像一字不动 ──────────────────
        if let Some(root) = roots.get(layer.index()) {
            if let Some(entry) = &archived {
                let path = root.join(RETIRED_FILE);
                append_archive(&path, entry)
                    .map_err(|err| MemoryReject::Io(format!("{}：{err}", path.display())))?;
            }
            let entries = match layer {
                Layer::Project => &project,
                Layer::User => &user,
            };
            let path = root.join(MEMORY_FILE);
            write_atomic(&path, &render_file(entries))
                .map_err(|err| MemoryReject::Io(format!("{}：{err}", path.display())))?;
        }

        // ── 5. 提交镜像（`rename` 已成功）───────────────────────────────────────
        {
            let mut inner = self.lock_inner();
            inner.project = project;
            inner.user = user;
        }
        Ok(written)
    }

    fn lock_inner(&self) -> MutexGuard<'_, Inner> {
        // 锁中毒 ⇒ 前一个持锁者 panic 了。镜像是「能从磁盘重建」的派生物，继续用不会更糟。
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn gate(&self) -> MutexGuard<'_, ()> {
        self.write_gate
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }
}

/// 两层合并：先项目级、后用户级，同 `id` 只取先出现的那一条（整条替换）。
///
/// 层内重复 `id`（手写文件造成）取第一行；`revise` / `retire` 会把它判成 [`Miss::Ambiguous`]。
fn merged(project: &[MemoryEntry], user: &[MemoryEntry]) -> Vec<MemoryEntry> {
    let mut seen: HashSet<&str> = HashSet::with_capacity(project.len() + user.len());
    let mut out: Vec<MemoryEntry> = Vec::with_capacity(project.len() + user.len());
    for entry in project.iter().chain(user.iter()) {
        if seen.insert(entry.id.as_str()) {
            out.push(entry.clone());
        }
    }
    out.sort_by(|a, b| a.id.cmp(&b.id));
    out
}

/// 定位唯一一条 `id`：项目级命中即定（它遮住用户级），否则看用户级。
///
/// 只在**同一层**出现多行时才算歧义 —— 跨层重复是正常遮蔽，不算歧义。
fn locate(project: &[MemoryEntry], user: &[MemoryEntry], id: &str) -> Result<(Layer, usize), Miss> {
    let hits = |layer: &[MemoryEntry]| -> Vec<usize> {
        layer
            .iter()
            .enumerate()
            .filter(|(_, entry)| entry.id == id)
            .map(|(index, _)| index)
            .collect()
    };

    let in_project = hits(project);
    match in_project.len() {
        1 => return Ok((Layer::Project, in_project[0])),
        n if n > 1 => return Err(Miss::Ambiguous(n)),
        _ => {}
    }
    let in_user = hits(user);
    match in_user.len() {
        1 => Ok((Layer::User, in_user[0])),
        n if n > 1 => Err(Miss::Ambiguous(n)),
        _ => Err(Miss::NotFound),
    }
}

/// 护栏 3：合并后 ≤ [`MAX_ENTRIES`] **且**渲染块里还得容得下 `entry` 这一行（4 KB）。
///
/// 两条上界**同时生效、先到先拒**（设计 §4.6）。渲染本身是有界截断的，所以「块放不下」
/// 的判据是「这一行会被收进省略行」—— 写路径不静默截断。
fn over_capacity(
    project: &[MemoryEntry],
    user: &[MemoryEntry],
    entry: &MemoryEntry,
    path: &str,
) -> bool {
    let entries = merged(project, user);
    if entries.len() > MAX_ENTRIES {
        return true;
    }
    let line = render_line(entry);
    let block = render::index_block_with_path(&entries, path);
    block.len() > MAX_BLOCK_BYTES || !block.lines().any(|kept| kept == line)
}

/// 磁盘形态的整份内容（`id` 升序 ⇒ 文件稳定，diff 友好）。空清单 ⇒ 空文件。
fn render_file(entries: &[MemoryEntry]) -> String {
    let mut ordered: Vec<&MemoryEntry> = entries.iter().collect();
    ordered.sort_by(|a, b| a.id.cmp(&b.id));
    let mut out = String::new();
    for entry in ordered {
        out.push_str(&render_disk_line(entry));
        out.push('\n');
    }
    out
}

/// 项目级的真值路径；纯内存时退成渲染层的默认路径（省略行仍要指个地方）。
/// 按 `roots` 读两层，返回合并前镜像与诊断。
///
/// `open` 与 [`MemoryStore::reopen`] 共用 —— 两份合并/诊断逻辑会漂移。
fn read_roots(roots: &[PathBuf]) -> (Vec<MemoryEntry>, Vec<MemoryEntry>, Vec<String>) {
    let mut notes: Vec<String> = Vec::new();
    let project = read_layer(roots.first().map(PathBuf::as_path), &mut notes);
    let user = read_layer(roots.get(1).map(PathBuf::as_path), &mut notes);

    // 两层遮蔽必须可诊断（设计 §8 风险 6）：静默替换会让「用户级记忆失效了」不可观测。
    let project_ids: HashSet<&str> = project.iter().map(|entry| entry.id.as_str()).collect();
    let shadowed = user
        .iter()
        .filter(|entry| project_ids.contains(entry.id.as_str()))
        .count();
    if shadowed > 0 {
        notes.push(format!(
            "memory：{shadowed} 条用户级记忆被项目级同 id 覆盖（整条替换，项目级优先）"
        ));
    }

    (project, user, notes)
}

fn memory_path(roots: &[PathBuf]) -> String {
    match roots.first() {
        Some(root) => root.join(MEMORY_FILE).display().to_string(),
        None => render::MEMORY_PATH.to_string(),
    }
}

/// 块正文：首行之后、**最后一个**闭合标签之前。
///
/// 正文（用户记的 `text`）允许逐字含 `</memory_index>` ⇒ 只能 `rfind`。结构闭合标签
/// 恒在正文之后（`index_block_with_path` 渲成 `<body>\n</memory_index>\n<自验句>`），
/// 所以最后一个匹配一定是结构闭合标签，`rfind` 不会漏掉任何正文。
fn block_body(block: &str) -> Option<&str> {
    let start = block.find('\n')? + 1;
    let end = block.rfind("</memory_index>")?;
    Some(block[start..end].trim_end_matches('\n'))
}

/// 读一层。`Err` 是一句**降级提示**（不是给调用方处理的错误类型）—— 调用方退化为空清单。
fn read_layer(root: Option<&Path>, notes: &mut Vec<String>) -> Vec<MemoryEntry> {
    let Some(root) = root else {
        return Vec::new();
    };
    match load(&root.join(MEMORY_FILE)) {
        Ok(entries) => entries,
        Err(reason) => {
            notes.push(reason);
            Vec::new()
        }
    }
}

/// 读盘：一行一条，**坏行静默丢弃**（同 `skills::scan` 的降级取向）。
fn load(path: &Path) -> Result<Vec<MemoryEntry>, String> {
    let raw = match fs::read_to_string(path) {
        Ok(raw) => raw,
        // 不存在 = 还没写过，不是降级。
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => {
            return Err(format!(
                "memory：读取失败（{}）：{err}；已按空清单继续",
                path.display()
            ));
        }
    };
    Ok(raw.lines().filter_map(parse_line).collect())
}

/// 原子写：同目录唯一 tmp → `rename`。读者永远看不到半个文件。
///
/// 两个失败路径都 best-effort 清掉 tmp，且**不掩盖**原始错误（清不掉就留个 `.tmp`，
/// 那比把真正的失败原因换成删文件的失败要好）。
fn write_atomic(path: &Path, body: &str) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    let tmp = unique_tmp_path(path);
    if let Err(err) = fs::write(&tmp, body.as_bytes()) {
        let _ = fs::remove_file(&tmp);
        return Err(err);
    }
    if let Err(err) = fs::rename(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        return Err(err);
    }
    Ok(())
}

/// 归档**只追加**：一次 `O_APPEND` 写一行，不重写历史（用户能直接看、也不付全量重写的代价）。
///
/// 手工编辑过的归档可能没有结尾换行 —— 先补一个，否则新行会粘在上一条后面、下次读不出来。
fn append_archive(path: &Path, entry: &MemoryEntry) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    let mut file = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .read(true)
        .open(path)?;
    if file.metadata()?.len() > 0 {
        let mut last = [0u8; 1];
        file.seek(SeekFrom::End(-1))?;
        file.read_exact(&mut last)?;
        if last[0] != b'\n' {
            file.write_all(b"\n")?;
        }
    }
    file.write_all(format!("{}\n", render_disk_line(entry)).as_bytes())
}

/// 唯一 tmp 路径：`<stem>.<pid>.<进程内原子序号>.tmp`（模块头分歧 3）。
fn unique_tmp_path(path: &Path) -> PathBuf {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    let stem = path
        .file_stem()
        .map(|stem| stem.to_string_lossy().into_owned())
        .unwrap_or_else(|| "MEMORY".to_string());
    let name = format!("{stem}.{}.{seq}.tmp", std::process::id());
    match path.parent() {
        Some(dir) => dir.join(name),
        None => PathBuf::from(name),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    fn test_dir(tag: &str) -> PathBuf {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "yushan_tools_memory_store_{tag}_{}_{seq}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("建测试临时目录");
        dir
    }

    fn ids(entries: &[MemoryEntry]) -> Vec<&str> {
        entries.iter().map(|entry| entry.id.as_str()).collect()
    }

    fn disk_lines(dir: &Path) -> Vec<String> {
        let raw = fs::read_to_string(dir.join(MEMORY_FILE)).unwrap_or_default();
        raw.lines()
            .filter(|line| !line.trim().is_empty())
            .map(str::to_owned)
            .collect()
    }

    #[cfg(unix)]
    fn set_mode(dir: &Path, mode: u32) {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(dir, fs::Permissions::from_mode(mode)).expect("改目录权限");
    }

    /// 护栏 2：`add` 撞 id / `revise` 未命中 / 非法 id / `retire` 未命中。
    #[test]
    fn duplicate_id_and_missing_revise_are_rejected() {
        let store = MemoryStore::open(&[]);
        store.add("dup", "第一条", None).expect("首次写入");

        assert_eq!(
            store.add("dup", "第二条", None),
            Err(MemoryReject::DuplicateId("dup".to_string()))
        );
        assert_eq!(store.snapshot()[0].text, "第一条", "拒绝即状态不变");

        let err = store.revise("nope", "改", None).unwrap_err();
        match &err {
            MemoryReject::NotFound { id, index } => {
                assert_eq!(id, "nope");
                assert!(index.contains("(dup)"), "未命中必须回喂当前索引：{index}");
            }
            other => panic!("期望 NotFound，得到 {other:?}"),
        }
        assert!(
            err.message()
                .starts_with("revise 未命中 (nope)；当前索引："),
            "message = {}",
            err.message()
        );

        assert_eq!(
            store.add("bad id", "x", None),
            Err(MemoryReject::InvalidId("bad id".to_string()))
        );
        assert!(matches!(
            store.retire("nope", None),
            Err(MemoryReject::NotFound { .. })
        ));
    }

    /// 护栏 3 + 护栏 1：25 条被拒（回喂索引）、161 B 被拒、160 B 与折行后 160 B 通过。
    #[test]
    fn capacity_and_length_guards() {
        let store = MemoryStore::open(&[]);
        for i in 0..MAX_ENTRIES {
            store
                .add(&format!("id{i:02}"), &format!("第 {i} 条"), None)
                .expect("上限以内应写入");
        }
        let err = store.add("one-more", "第 25 条", None).unwrap_err();
        match &err {
            MemoryReject::Full {
                count,
                limit,
                index,
            } => {
                assert_eq!((*count, *limit), (MAX_ENTRIES, MAX_ENTRIES));
                assert!(index.contains("(id00)"), "回喂索引须含既有条目：{index}");
            }
            other => panic!("期望 Full，得到 {other:?}"),
        }
        assert!(
            err.message()
                .starts_with("已满 24/24，先 retire 一条再写；当前索引："),
            "message = {}",
            err.message()
        );
        assert_eq!(store.snapshot().len(), MAX_ENTRIES, "被拒的那条不得进内存");

        let store = MemoryStore::open(&[]);
        assert_eq!(
            store.add("long", &"x".repeat(MAX_TEXT_BYTES + 1), None),
            Err(MemoryReject::TextTooLong {
                bytes: MAX_TEXT_BYTES + 1,
                limit: MAX_TEXT_BYTES
            })
        );
        assert!(
            store.add("fit", &"x".repeat(MAX_TEXT_BYTES), None).is_ok(),
            "恰好 160 B 应通过"
        );
        // 折行之后才判长度：80 + 空格 + 80 = 161 B。
        let folded = format!("{}\n{}", "a".repeat(80), "b".repeat(80));
        assert_eq!(
            store.add("folded", &folded, None),
            Err(MemoryReject::TextTooLong {
                bytes: MAX_TEXT_BYTES + 1,
                limit: MAX_TEXT_BYTES
            })
        );
        // 含换行但折行后够短 ⇒ 写入且是单行。
        let entry = store
            .add("one-line", "第一行\n第二行", None)
            .expect("应写入");
        assert_eq!(entry.text, "第一行 第二行");
        assert!(!render_disk_line(&entry).contains('\n'), "正文必须单行");
        assert_eq!(
            store.add("empty", "  \n\t ", None),
            Err(MemoryReject::EmptyText)
        );
    }

    /// 护栏 6 / 设计 §4.8：落盘失败 ⇒ `Io`，且镜像一字不动。
    #[cfg(unix)]
    #[test]
    fn disk_failure_returns_io_and_keeps_memory() {
        let dir = test_dir("readonly");
        let store = MemoryStore::open(std::slice::from_ref(&dir));
        store
            .add("kept", "先写进去的一条", None)
            .expect("可写时应成功");
        let before = store.snapshot();

        set_mode(&dir, 0o555);
        let err = store
            .add("lost", "写不进去的一条", None)
            .expect_err("只读目录必须失败");
        assert!(matches!(err, MemoryReject::Io(_)), "得到 {err:?}");
        assert_eq!(err.message(), "写入失败（磁盘），本条未保存");
        assert_eq!(store.snapshot(), before, "落盘失败时内存不得变动");

        set_mode(&dir, 0o755);
        assert!(store.add("after", "恢复后可写", None).is_ok());
        assert_eq!(ids(&store.snapshot()), ["after", "kept"]);

        let _ = fs::remove_dir_all(&dir);
    }

    /// 护栏 5：同 id 项目级整条替换；合并视图按 id 升序；新增只进项目级。
    #[test]
    fn project_layer_overrides_user_layer() {
        let project = test_dir("overlay_project");
        let user = test_dir("overlay_user");
        fs::write(project.join(MEMORY_FILE), "- 项目级正文 (shared)\n").expect("写项目级");
        fs::write(
            user.join(MEMORY_FILE),
            "- 用户级正文 (shared)\n- 只属用户 (user-only)\n",
        )
        .expect("写用户级");

        let store = MemoryStore::open(&[project.clone(), user.clone()]);
        let snap = store.snapshot();
        assert_eq!(ids(&snap), ["shared", "user-only"], "按 id 升序");
        assert_eq!(snap[0].text, "项目级正文", "同 id ⇒ 整条替换，字段不合并");

        // 遮蔽是合并视图的性质：两份文件各自都还在。
        assert!(
            fs::read_to_string(project.join(MEMORY_FILE))
                .unwrap()
                .contains("(shared)")
        );
        assert!(
            fs::read_to_string(user.join(MEMORY_FILE))
                .unwrap()
                .contains("(shared)")
        );

        // 被遮蔽的 id 也算「已存在」—— add 不得造出第二份。
        assert_eq!(
            store.add("user-only", "抢注", None),
            Err(MemoryReject::DuplicateId("user-only".to_string()))
        );

        // revise 改可见的那条（项目级），用户级的正文不动。
        store
            .revise("shared", "改过的项目级正文", None)
            .expect("改项目级");
        assert!(
            fs::read_to_string(user.join(MEMORY_FILE))
                .unwrap()
                .contains("用户级正文")
        );
        assert!(
            fs::read_to_string(project.join(MEMORY_FILE))
                .unwrap()
                .contains("改过的项目级正文")
        );

        // 只命中用户级的 id ⇒ 改的是用户级文件。
        store
            .revise("user-only", "改过的用户级正文", None)
            .expect("改用户级");
        assert!(
            fs::read_to_string(user.join(MEMORY_FILE))
                .unwrap()
                .contains("改过的用户级正文")
        );

        // 新增只写项目级。
        store.add("fresh", "新条目", None).expect("新增");
        let user_raw = fs::read_to_string(user.join(MEMORY_FILE)).unwrap();
        assert!(!user_raw.contains("(fresh)"), "add 只写项目级：{user_raw}");
        assert_eq!(ids(&store.snapshot()), ["fresh", "shared", "user-only"]);

        let _ = fs::remove_dir_all(&project);
        let _ = fs::remove_dir_all(&user);
    }

    /// 分歧 2：**没有**会话切换入口 —— 内容跨「新会话 / 新进程」都在。
    #[test]
    fn there_is_no_retarget_and_content_survives_reopen() {
        let dir = test_dir("no_retarget");
        let store = MemoryStore::open(std::slice::from_ref(&dir));
        store.add("kept", "跨会话存活", None).expect("写入");
        let before = store.snapshot();

        // 「本类型无 retarget」的可测形式：源码里不存在这个函数名。加一个会清空镜像的
        // 会话切换入口 ⇒ 本断言立刻红（设计 §6 的分歧 2：记忆绝不随会话换目标）。
        let needle = concat!("fn retar", "get");
        assert!(
            !include_str!("store.rs").contains(needle),
            "MemoryStore 不得有会话切换入口：跨会话存活是它的全部意义"
        );

        // 同一 Arc 不因任何「新会话」动作变空。
        assert_eq!(store.snapshot(), before);
        // 同一目录再 open（= 下一个进程）也看得见。
        let next = MemoryStore::open(std::slice::from_ref(&dir));
        assert_eq!(next.snapshot(), before);
        assert!(next.index_block().contains("(kept)"));

        let _ = fs::remove_dir_all(&dir);
    }

    /// 护栏 6 的原子写形态：无 `*.tmp` 残留，且目标文件确实被**替换**（新 inode）而不是原地覆写。
    #[cfg(unix)]
    #[test]
    fn writes_are_atomic_and_leave_no_tmp() {
        use std::os::unix::fs::MetadataExt;

        let dir = test_dir("no_tmp");
        let store = MemoryStore::open(std::slice::from_ref(&dir));
        store.add("a", "一", None).expect("add");
        store.add("b", "二", None).expect("add");

        let target = dir.join(MEMORY_FILE);
        let inode_before = fs::metadata(&target).expect("主文件").ino();

        store.revise("a", "一改", None).expect("revise");
        assert_ne!(
            fs::metadata(&target).expect("主文件").ino(),
            inode_before,
            "直接原地覆写会让读者看到半个文件；必须 tmp + rename"
        );

        store.retire("b", None).expect("retire");

        let names: Vec<String> = fs::read_dir(&dir)
            .expect("读目录")
            .filter_map(|entry| entry.ok())
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .collect();
        assert!(
            !names.iter().any(|name| name.ends_with(".tmp")),
            "目录里有 tmp 残留：{names:?}"
        );
        assert!(names.contains(&MEMORY_FILE.to_string()));
        assert!(names.contains(&RETIRED_FILE.to_string()));

        let _ = fs::remove_dir_all(&dir);
    }

    /// 坏行静默丢弃：只有合法行成为条目。
    #[test]
    fn bad_lines_are_dropped_on_load() {
        let dir = test_dir("bad_lines");
        fs::write(
            dir.join(MEMORY_FILE),
            "\u{feff}乱码\n- 合法一 (ok-one)\n- x (bad id!)\n\n- 合法二 (ok-two) {src:1}\n- (no-text)\n",
        )
        .expect("写坏行文件");

        let store = MemoryStore::open(std::slice::from_ref(&dir));
        let snap = store.snapshot();
        assert_eq!(ids(&snap), ["ok-one", "ok-two"]);
        assert_eq!(snap[1].source.as_deref(), Some("1"));

        let _ = fs::remove_dir_all(&dir);
    }

    /// 同一层出现两行同 id ⇒ `Ambiguous`（合并视图仍按第一条去重）。
    #[test]
    fn duplicate_lines_in_one_layer_are_ambiguous() {
        let dir = test_dir("ambiguous");
        fs::write(dir.join(MEMORY_FILE), "- 甲 (dup)\n- 乙 (dup)\n").expect("写重复行");

        let store = MemoryStore::open(std::slice::from_ref(&dir));
        assert_eq!(store.snapshot().len(), 1, "合并视图按 id 去重");
        assert_eq!(store.snapshot()[0].text, "甲");

        assert_eq!(
            store.revise("dup", "丙", None),
            Err(MemoryReject::Ambiguous {
                id: "dup".to_string(),
                count: 2
            })
        );
        assert_eq!(
            store.retire("dup", None),
            Err(MemoryReject::Ambiguous {
                id: "dup".to_string(),
                count: 2
            })
        );
        // 文案不得教用户做会被回滚的事：镜像不重读磁盘，直接改会在下次写入时被覆盖。
        let message = MemoryReject::Ambiguous {
            id: "dup".to_string(),
            count: 2,
        }
        .message();
        assert!(message.contains("重启"), "message = {message}");
        assert!(message.contains("被覆盖"), "message = {message}");

        let _ = fs::remove_dir_all(&dir);
    }

    /// `retire`：从主文件移除、追加到 `MEMORY.retired.md`（只追加），归档不占 24 条名额。
    #[test]
    fn retire_archives_and_removes() {
        let dir = test_dir("retire");
        let store = MemoryStore::open(std::slice::from_ref(&dir));
        store.add("gone", "要退役的一条", Some("111")).expect("add");

        let retired = store.retire("gone", Some("222")).expect("retire");
        assert_eq!(retired.id, "gone");
        assert!(store.is_empty());
        assert!(disk_lines(&dir).is_empty(), "主文件里该条已移除");
        assert_eq!(
            fs::read_to_string(dir.join(RETIRED_FILE)).expect("归档"),
            "- 要退役的一条 (gone) {src:222}\n"
        );

        // 只追加：第二次 retire 不覆盖第一条。
        store.add("gone2", "第二条", None).expect("add");
        store.retire("gone2", None).expect("retire");
        let archive = fs::read_to_string(dir.join(RETIRED_FILE)).expect("归档");
        assert_eq!(archive.lines().count(), 2, "archive = {archive}");
        assert_eq!(
            MemoryStore::open(std::slice::from_ref(&dir))
                .snapshot()
                .len(),
            0,
            "归档不进合并视图"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    /// 纯内存：`roots` 空 ⇒ 一个字节都不落盘，护栏照样生效。
    #[test]
    fn empty_roots_are_memory_only() {
        let store = MemoryStore::open(&[]);
        assert!(store.is_empty());
        assert_eq!(store.index_block(), "");
        assert_eq!(store.index_hash(), 0);
        assert_eq!(store.take_degraded_hint(), None);

        store.add("x", "只在内存里", None).expect("写入");
        assert_eq!(ids(&store.snapshot()), ["x"]);
        assert!(store.index_block().contains("(x)"));

        for i in 0..MAX_ENTRIES {
            let _ = store.add(&format!("m{i:02}"), "填满", None);
        }
        assert_eq!(store.snapshot().len(), MAX_ENTRIES);
    }

    /// `reopen` 换根后读到新根的内容（`/resume` 换工作区的支撑）。
    #[test]
    fn reopen_reads_the_new_roots() {
        let a = test_dir("reopen_a");
        let b = test_dir("reopen_b");
        fs::write(a.join(MEMORY_FILE), "- 属于 A 的事实 (same)\n").expect("写 A");
        fs::write(b.join(MEMORY_FILE), "- 属于 B 的事实 (same)\n").expect("写 B");

        let store = MemoryStore::open(std::slice::from_ref(&a));
        assert!(store.index_block().contains("属于 A 的事实"));
        let before = store.index_hash();

        store.reopen(std::slice::from_ref(&b));
        let block = store.index_block();
        assert!(block.contains("属于 B 的事实"), "换根后读到 B：{block}");
        assert!(
            !block.contains("属于 A 的事实"),
            "A 的内容必须消失：{block}"
        );
        assert_ne!(store.index_hash(), before, "换了内容哈希就得变");
        assert_eq!(ids(&store.snapshot()), ["same"]);
    }

    /// 同根 `reopen` 是 no-op：`build` 在启动期也会调，不能让哈希无谓抖动。
    #[test]
    fn reopen_with_same_roots_is_a_noop() {
        let dir = test_dir("reopen_same");
        let store = MemoryStore::open(std::slice::from_ref(&dir));
        store.add("x", "一条", None).expect("写入");

        // 同根重设不得重读盘：镜像与盘分岔后仍以镜像为准。
        fs::write(dir.join(MEMORY_FILE), "- 盘上变的 (disk)\n").expect("改盘");
        let before = store.index_hash();

        store.reopen(std::slice::from_ref(&dir));
        assert_eq!(store.index_hash(), before, "同根不应重读盘");
        assert_eq!(ids(&store.snapshot()), ["x"], "镜像不得被盘覆盖");
        assert_eq!(store.take_degraded_hint(), None, "no-op 不应产出提示");
    }

    /// 降级提示**累积**：旧提示未被取走时，新根的诊断不能把它盖掉。
    #[cfg(unix)]
    #[test]
    fn reopen_appends_degraded_hints() {
        let a = test_dir("reopen_hint_a");
        let b = test_dir("reopen_hint_b");
        // 先写出文件再上锁：文件不存在是 NotFound，不算降级。
        for dir in [&a, &b] {
            fs::write(dir.join(MEMORY_FILE), "- 一条 (x)\n").expect("写盘");
            set_mode(&dir.join(MEMORY_FILE), 0o000);
        }

        // `open(&[a])` 读失败 ⇒ 第一条提示（未被取走，不消耗它）。
        let store = MemoryStore::open(std::slice::from_ref(&a));

        // 新根重新上锁 ⇒ 第二条。两条必须同时在场。
        store.reopen(std::slice::from_ref(&b));
        let hint = store.take_degraded_hint().expect("两处都要有诊断");
        assert!(
            hint.matches("读取失败").count() >= 2,
            "新旧提示必须累积：{hint}"
        );

        for dir in [&a, &b] {
            set_mode(&dir.join(MEMORY_FILE), 0o644);
        }
    }

    /// 纯内存 store 永不重设根：内容保持在镜像里，不去读盘。
    #[test]
    fn reopen_never_turns_a_memory_only_store_into_a_disk_backed_one() {
        let dir = test_dir("reopen_memory_only");
        fs::write(dir.join(MEMORY_FILE), "- 盘上的事实 (disk)\n").expect("写盘");

        let store = MemoryStore::open(&[]);
        store.add("mem", "只在内存里", None).expect("写入");

        store.reopen(&[dir]);
        let block = store.index_block();
        assert!(block.contains("只在内存里"), "内存条目必须还在：{block}");
        assert!(!block.contains("盘上的事实"), "不得读到盘：{block}");
    }

    /// 哈希随内容走（`should_inject` 的判据底座）。
    #[test]
    fn index_hash_follows_content() {
        let store = MemoryStore::open(&[]);
        assert_eq!(store.index_hash(), 0, "空 ⇒ 0");

        store.add("a", "一", None).expect("add");
        let first = store.index_hash();
        assert_ne!(first, 0);
        assert_eq!(first, store.index_hash(), "两次渲染同哈希");
        // 与首行标记同源（标记只带高 32 位）—— `should_inject` 比的就是它。
        let marker = render::marker(&store.index_block());
        assert!(
            marker.contains(&format!("fnv1a:{:08x}", first >> 32)),
            "marker = {marker}"
        );

        store.revise("a", "二", None).expect("revise");
        assert_ne!(store.index_hash(), first, "改内容 ⇒ 哈希变");

        store.retire("a", None).expect("retire");
        assert_eq!(store.index_hash(), 0);
    }

    /// 降级提示只出一次（两层遮蔽 / 读失败两条来源）。
    #[test]
    fn degraded_hint_is_taken_once() {
        let project = test_dir("hint_project");
        let user = test_dir("hint_user");
        fs::write(project.join(MEMORY_FILE), "- 项目级 (shared)\n").expect("写项目级");
        fs::write(user.join(MEMORY_FILE), "- 用户级 (shared)\n").expect("写用户级");

        let store = MemoryStore::open(&[project.clone(), user.clone()]);
        let hint = store.take_degraded_hint().expect("遮蔽应产出一条提示");
        assert!(hint.contains("覆盖"), "hint = {hint}");
        assert_eq!(store.take_degraded_hint(), None, "只给一次");

        let broken = test_dir("hint_broken");
        fs::write(broken.join(MEMORY_FILE), [0xff, 0xfe, 0x00]).expect("写非 UTF-8");
        let store = MemoryStore::open(std::slice::from_ref(&broken));
        let hint = store.take_degraded_hint().expect("读失败应产出提示");
        assert!(hint.contains("读取失败"), "hint = {hint}");
        assert!(store.is_empty(), "读失败 ⇒ 按空清单继续");
        assert_eq!(store.take_degraded_hint(), None);

        let _ = fs::remove_dir_all(&project);
        let _ = fs::remove_dir_all(&user);
        let _ = fs::remove_dir_all(&broken);
    }

    /// 正文含闭合标签串 ⇒ `index_hash` 仍与块首行标记同源（否则每回合都重注索引）。
    ///
    /// 正文里的标签串会被 [`crate::entry::neutralize_tags`] 转义，但块里仍可能出现第二个
    /// 闭合形态；`block_body` 用 `rfind` 取**最后一个**，它就是结构闭合标签。
    #[test]
    fn body_containing_closing_tag_keeps_hash_from_marker() {
        const TAG: &str = "</memory_index>";
        let store = MemoryStore::open(&[]);
        store
            .add("a", "记一下 memory 块以 </memory_index> 结尾", None)
            .expect("add");
        let block = store.index_block();
        let header = block.lines().next().expect("首行");
        let expect = format!("fnv1a:{:08x}", store.index_hash() >> 32);
        assert!(
            header.contains(&expect),
            "正文含闭合标签串时哈希必须仍与标记同源：{header} vs {expect}"
        );
        let tail = &block[block.rfind(TAG).expect("闭合标签") + TAG.len()..];
        assert!(
            tail.starts_with("\n记忆是过去某次会话的记录"),
            "最后一个闭合标签之后只许是自验句，tail = {tail:?}"
        );
    }

    /// round-trip：`add` / `revise` 后重新 `open` ⇒ 条目与 `source` 完全还原。
    #[test]
    fn round_trip_preserves_entries_and_source() {
        let dir = test_dir("round_trip");
        let store = MemoryStore::open(std::slice::from_ref(&dir));
        store
            .add(
                "build",
                "构建用 ./scripts/cargo-build.sh",
                Some("1792932063_603511477"),
            )
            .expect("add");
        store.add("plain", "没有来源的一条", None).expect("add");
        store
            .revise("plain", "改过的一条", Some("1792937107_804558667"))
            .expect("revise");

        let before = store.snapshot();
        let reopened = MemoryStore::open(std::slice::from_ref(&dir));
        assert_eq!(reopened.snapshot(), before, "条目与 source 都还原");
        assert_eq!(ids(&reopened.snapshot()), ["build", "plain"]);
        assert_eq!(
            reopened.snapshot()[1].source.as_deref(),
            Some("1792937107_804558667")
        );
        assert_eq!(reopened.index_hash(), store.index_hash(), "同内容同哈希");

        // 护栏 4：`source` 只存不渲。
        let block = reopened.index_block();
        assert!(!block.contains("{src:"), "source 不得渲进块：{block}");
        assert!(!block.contains("1792937"), "会话 id 不得渲进块：{block}");

        let _ = fs::remove_dir_all(&dir);
    }

    /// 省略行里的路径指向**项目级**那份真值（纯内存时才退成渲染层的默认路径）。
    ///
    /// 省略行只能出现在**读路径**上：写路径一到 4 KB 就拒写（[`over_capacity`]），
    /// 所以这里用手写的大文件构造。
    #[test]
    fn omission_line_points_to_project_file() {
        let project = test_dir("omission_project");
        let user = test_dir("omission_user");
        let body: String = (0..40)
            .map(|i| format!("- {} (long-{i:02})\n", "长".repeat(53)))
            .collect();
        fs::write(project.join(MEMORY_FILE), body).expect("写大文件");

        let store = MemoryStore::open(&[project.clone(), user.clone()]);
        assert_eq!(store.snapshot().len(), 40, "读路径不截断条目数");

        let block = store.index_block();
        assert!(block.len() <= MAX_BLOCK_BYTES, "len = {}", block.len());
        assert!(
            block.contains(&format!(
                "more; grep {}",
                project.join(MEMORY_FILE).display()
            )),
            "block = {block}"
        );

        let _ = fs::remove_dir_all(&project);
        let _ = fs::remove_dir_all(&user);
    }

    /// 4 KB 先于 24 条生效：此时 `Full` 报的是「当前条数」且拒写不落盘。
    #[test]
    fn block_budget_rejects_before_count_limit() {
        let dir = test_dir("block_budget");
        let store = MemoryStore::open(std::slice::from_ref(&dir));

        let mut accepted = 0usize;
        loop {
            match store.add(&format!("long-{accepted:02}"), &"长".repeat(53), None) {
                Ok(_) => accepted += 1,
                Err(MemoryReject::Full { count, limit, .. }) => {
                    assert_eq!(limit, MAX_ENTRIES);
                    assert_eq!(count, accepted, "报的必须是当前条数");
                    break;
                }
                Err(other) => panic!("非预期拒绝：{other:?}"),
            }
        }
        assert!(
            accepted < MAX_ENTRIES,
            "4 KB 应先于 24 条生效，accepted = {accepted}"
        );
        assert!(store.index_block().len() <= MAX_BLOCK_BYTES);
        assert_eq!(store.snapshot().len(), accepted, "被拒的那条不得进内存");
        assert_eq!(disk_lines(&dir).len(), accepted, "被拒的那条不得落盘");

        let _ = fs::remove_dir_all(&dir);
    }

    /// 并发：两线程各 `add` 12 条（正好 24 条上限）⇒ 一条不丢、磁盘行数一致、读到的一致。
    #[test]
    fn concurrent_adds_stay_consistent() {
        let dir = test_dir("concurrent");
        let store = MemoryStore::open(std::slice::from_ref(&dir));

        let writers: Vec<_> = ["a", "b"]
            .into_iter()
            .map(|prefix| {
                let store = store.clone();
                std::thread::spawn(move || {
                    for i in 0..12 {
                        store
                            .add(
                                &format!("{prefix}{i:02}"),
                                &format!("{prefix} 的第 {i} 条"),
                                None,
                            )
                            .expect("上限以内应写入");
                    }
                })
            })
            .collect();

        // 读者：每一次 `snapshot()` 都必须是某个**提交完成**的整份状态 —— 升序、无重复、
        // 且是最终集合的子集（torn read 会给出「本来不存在」的 id 或半个状态）。
        let reader = {
            let store = store.clone();
            std::thread::spawn(move || {
                let mut observed: Vec<Vec<String>> = Vec::new();
                for _ in 0..500 {
                    let snap = store.snapshot();
                    let mut seen: Vec<&str> = ids(&snap);
                    let mut sorted = seen.clone();
                    sorted.sort_unstable();
                    assert_eq!(seen, sorted, "snapshot 必须按 id 升序");
                    seen.dedup();
                    assert_eq!(seen.len(), snap.len(), "snapshot 出现重复 id");
                    assert!(snap.len() <= MAX_ENTRIES);
                    observed.push(seen.into_iter().map(str::to_owned).collect());
                }
                observed
            })
        };

        for writer in writers {
            writer.join().expect("写入线程");
        }
        let observed = reader.join().expect("读线程");

        let snap = store.snapshot();
        assert_eq!(snap.len(), MAX_ENTRIES, "两线程各 12 条应全部写入");
        let final_ids: HashSet<String> = snap.iter().map(|entry| entry.id.clone()).collect();
        for (round, seen) in observed.iter().enumerate() {
            for id in seen {
                assert!(
                    final_ids.contains(id),
                    "第 {round} 次快照里出现了最终集合没有的 id：{id}"
                );
            }
        }

        let lines = disk_lines(&dir);
        assert_eq!(lines.len(), MAX_ENTRIES, "磁盘行数必须等于内存条数");
        let on_disk: HashSet<String> = lines
            .iter()
            .filter_map(|line| parse_line(line).map(|entry| entry.id))
            .collect();
        let in_memory: HashSet<String> = snap.iter().map(|entry| entry.id.clone()).collect();
        assert_eq!(on_disk, in_memory, "内存与磁盘不得分歧");

        let _ = fs::remove_dir_all(&dir);
    }

    /// 并发 + 上限：两线程各冲 100 次 ⇒ 恰好 24 条被接受，其余全是 `Full`，无丢写无重复。
    #[test]
    fn concurrent_overflow_stops_at_capacity() {
        let dir = test_dir("concurrent_overflow");
        let store = MemoryStore::open(std::slice::from_ref(&dir));

        let writers: Vec<_> = ["p", "q"]
            .into_iter()
            .map(|prefix| {
                let store = store.clone();
                std::thread::spawn(move || {
                    let mut accepted = 0usize;
                    for i in 0..100 {
                        match store.add(&format!("{prefix}{i:03}"), "填满", None) {
                            Ok(_) => accepted += 1,
                            Err(MemoryReject::Full { .. }) => {}
                            Err(other) => panic!("非预期拒绝：{other:?}"),
                        }
                    }
                    accepted
                })
            })
            .collect();

        let accepted: usize = writers
            .into_iter()
            .map(|writer| writer.join().expect("写入线程"))
            .sum();
        assert_eq!(accepted, MAX_ENTRIES, "恰好 24 条被接受");
        assert_eq!(store.snapshot().len(), MAX_ENTRIES);
        assert_eq!(disk_lines(&dir).len(), MAX_ENTRIES);

        let _ = fs::remove_dir_all(&dir);
    }
}
