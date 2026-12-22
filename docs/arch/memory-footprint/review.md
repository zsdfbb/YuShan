# memory-footprint — 架构质量分析报告

## 分析范围

- 对象：`docs/arch/memory-footprint/design.md`（D1–D6）+ `docs/adr/0089-memory-footprint-single-copy.md`
- 维度：全量（含简洁性与反过度设计必查项）
- 来源：`context.md`、`design.md`，逐条对照源码核实（所有 `path:line` 已 `sed -n` 复核）；另做了两个小实验验证 `Arc` 分配行为

## 各维度判断

| 维度 | 判断 | 关键发现 |
|------|------|----------|
| 1.1 技术可实现性 | 🟢 | 全部改动在既有类型上；`Arc<[Line]>` / 手写 serde 都有本仓先例（`envelope.rs:8`） |
| 1.2 依赖成熟度 | 🟢 | 零新依赖 |
| 1.3 实现周期 | 🟢 | D1+D2 同 crate；D3/D5 独立可并行；D4 一处字段 + 一个新类型 |
| 2.1 模块边界 | 🟢 | 依赖方向不变（`ys-tui-coding` 仍不依赖 `ys-runtime`；`ys-protocol` 仍无 tokio） |
| 2.2 接口稳定性 | 🟡 | D4 改 `Outbound::SessionResumed` 的字段类型 —— 跨 crate 公开枚举，`request.rs:400/:467` 有形状断言必须同步改 |
| 2.3 错误处理 | 🟢 | 新增的只有 `read_head_tail` 的 IO 失败分支，沿用今天「不可读」文案 |
| 2.4 并发安全 | 🟢 | 无新锁；`Arc` 是单线程 TUI 内部共享（`RefCell` 之外无并发） |
| 2.5 资源管理 | 🔴 | **D1 + D2 组合后，逐出省不掉内存**（见下，本次最大发现） |
| 3.1 概念一致性 | 🟢 | 只加 1 个新类型（`SharedHistory`）+ 1 个常量 |
| 3.2 上手成本 | 🟢 | 「一份数据 + 句柄」比现在的「两份 + 各自失效」更容易讲清 |
| 4. 简洁性 / 反过度设计 | 🟡 | D2 的逐出策略、D2 的「预算配 0 关闭缓存」都是**无证据机制**；D6 的「不做」判断正确 |
| 5.1 性能模型 | 🔴 | §5 的成本表只算了「省」，没算 D1 引入的**每帧新成本**（见下） |
| 5.2 故障模式 | 🟢 | 降级路径（重算）今天已存在；M1–M6 覆盖 |
| 5.3 可观测性 | 🟡 | 说要用 `md::render_calls()` 观测命中率，但它是 `#[cfg(test)]` 的计数器（`md.rs:115`），生产读不到 |

## 风险排序

| 风险 | 影响 | 可能性 | 优先级 | 建议 |
|------|------|--------|--------|------|
| **A · D2 的逐出在 D1 之后失效** | 高 | 高 | **P0** | 见下面「发现 1」——先重想 D2 的去留 |
| **B · `Arc::from(Vec)` 复制一次全量产物** | 中 | 高 | **P1** | 见「发现 2」——用 `Arc<Vec<Line>>` 而非 `Arc<[Line]>` |
| **C · §5 成本表漏算每帧成本** | 中 | 中 | **P1** | 见「发现 3」——补一行，且它可能推翻 D1 的收益口径 |
| D · `render_calls()` 生产不可读 | 低 | 高 | **P2** | 观测手段改成别的，或删掉这句承诺 |
| E · `Outbound` 形状断言需同步改 | 低 | 高 | **P2** | 已知；改字段时一起改 `request.rs:400/:467` |

## 关键发现

### 发现 1（P0）：D1 与 D2 互相拆台 —— 逐出省不掉内存

D1 让 `EntryMemo` 持同一个 `Arc`。那么 D2 逐出某个 `RenderCache` 槽位（置 `None`）时：

- 那个 `Arc` 的引用计数从 2 降到 1，**行数据不会释放** —— `EntryMemo` 还拿着它；
- 而 `EntryMemo` 是 `Vec<Option<EntryMemo>>` 按 transcript 等长增长的（`layout.rs:138` 的 `resize_with` ⇒ 变短时才截断），实际会话里 transcript 只增不减，只有 `reset()`（`layout.rs:101`）与 `reset_for_replay`（`crates/ys-tui-coding/src/app.rs:578`）才清空它。

于是：**槽位被逐出、但内存没还**，只是把「命中」变成「下一帧重算」—— 逐出一旦触发，每帧都在重算，把今天 `RENDER_THROTTLE`（M14）保护的东西**主动破掉**，而内存一点没省。

唯一能真正释放的路径是让 `EntryMemo` 也放弃那个 `Arc`（即逐出时同步清 `EntryMemo` 的行）。但那会**打破 `EntryMemo` 的 `render_sig` 复用判定**（`layout.rs:436-439`）：`row_starts` 要跟着重算，逐出 → 重算 → 又占内存 → 又逐出，形成抖动。

已有的验证：D2 的 A/B 候选（候选 B「两份 + LRU」）被否决的理由正是「淘汰会让两层分叉」；**同一个理由在 D1 下依然部分成立** —— 只是从「分叉」变成「逐出无效」。

**结论**：`MAX_CACHED_BYTES` 在 D1 落地后是个**无收益机制**。按 skill 的删除测试问：移掉它，哪条需求或故障场景会失败？答不上来（内存上限已由「transcript 本身常驻」决定，且 D1 没有减少 transcript 的长度）。

**建议**：要么（a）删掉 D2，把「transcript 无裁剪」列进 §9 明确不做；要么（b）D2 改成「给 `transcript` 本身设水位」（那才是真上限，但属于 UI 可见行为变更，需产品判断）。**二者都不做**才是当前设计的诚实状态。

### 发现 2（P1）：`Arc<[Line]>` 会多付一次全量拷贝

实测（本机，`rustc -O`，40 MB）：

```
Arc<[u64]>  from Vec : 2.113 ms   ← 复制
Arc<Vec<u64>> new    : 0.000 ms   ← 零拷贝，且指针相同
```

`Arc::from(Vec<T>)` 需要「数据与引用计数在同一块分配里」，所以**必须重新分配并 memcpy**（我验证了指针不同：`a.as_ptr() != p`）。换成 `Arc<Vec<Line>>` 则零拷贝（指针相同）。

D1 的设计是「在 `lines_for` 每帧未命中时渲染一份 `Vec<Line>`，然后转成 `Arc<[Line]>`」—— 这会把 `md::render` 的产物**再拷一遍**，每帧未命中都多一份全量拷贝（正是本次要消灭的东西）。

**建议**：用 `Arc<Vec<Line>>`，`Draw` 侧读 `&arc[..]` 一样能用。**注意**：`Arc<Vec<T>>` 的 `deref` 链是 `Arc<Vec<T>> → Vec<T> → [T]`，与 ADR-0071 对 `ModelRequest.messages` 的选择一致 —— 本仓已有先例。

### 发现 3（P1）：§5 成本表漏算 D1 的每帧新成本

§5 只写了「每帧 0 次全量深拷」（省），没写**增加**了什么。看 `layout.sync` 的实际形状（`layout.rs:150-174`）：

```
for (idx, item) in transcript.iter().enumerate() {
    if !is_visible { entries[slot] = None; continue; }
    let sig = entry_sig(item);
    let lines = render_entry(...);          // ← 每个条目每帧都调，无 sig 短路
    let (memo, recomputed) = remember(previous, sig, lines, …);   // remember 里调 lines_hash
}
```

- **非 assistant 条目今天每帧就地重建 `Vec<Line>`**（`push_non_assistant`，`draw.rs:1174`），然后 `remember` 里 `lines_hash`（`layout.rs:564`）**逐字节**哈希整份产物。这两件事**本次设计没动**，且它们与 transcript 长度成正比（每帧 O(全部历史)）。
- D1 之后 `render_entry` 的返回值从 `Vec` 变成 `Arc`，成本不变，**但 §5 的表格会让人以为每帧只剩视口那点开销**。

真正的每帧大头是「全量遍历 + 全量 `lines_hash`」，**不是** `draw.rs:1150` 的那次 `cloned()`。§5 应该补一行，否则口径误导。

**这同时说明**：如果目标是「长会话帧率」，该优化的是 `sync` 的早期短路（源 sig 未变就跳过 `render_entry` + `lines_hash`）；**这才是本次漏掉的最大项**，且它不在 D1 范围内。

### 发现 4（P2）：观测手段在生产读不到

§6 写「先用 `md::render_calls()` 计数器观测」。查 `crates/ys-tui-coding/src/md.rs:115`：它标着 `#[cfg(test)]`。生产构建里这个函数不存在 —— 要么删掉这句承诺，要么另找观测手段。

## 改进建议

### 易修复（低风险快速改进）

- **§5 补一行**：把「每帧仍有的成本」写清楚（全量遍历 `transcript` + 每条目 `render_entry` + `lines_hash` 逐字节），并注明 D1 不改善它。
- **§6 的观测手段**：删掉 `md::render_calls()` 那句（`#[cfg(test)]`），或改成「用 `scripts/audit.py ram` 采 RSS 对比 + `#[ignore]` 基准（已有 `n13_first_frame_baseline`）」。
- **D1 的类型**：`Arc<[Line<'static>]>` → `Arc<Vec<Line<'static>>>`（发现 2，避免每帧一次全量 memcpy）。

### 需讨论（需要团队决策）

- **D2 去留**（发现 1）：这是本次设计最需要改的一处。三个选项：
  1. **删掉 D2**，把「transcript / 渲染产物无总量上限」写进 §9「明确不做」，理由是「真上限是 transcript 长度，而那是产品决策」；
  2. **D2 改成给 transcript 设水位**（折叠头部），属 UI 可见行为变更 ⇒ 需要产品确认；
  3. **保留 D2 但改语义**：只对「非在用槽」逐出且同步清 `EntryMemo`，并接受抖动 —— 我不推荐，等于用复杂度换一个几乎不会触发的上限（64 MiB 的渲染产物对应约 20 MB 正文，那种会话早就被压缩截断了）。
- **是否把 `sync` 的早期短路纳入本次**（发现 3）：那是比 D1 更大的每帧收益，但会动 `layout.rs` 的核心不变量（`remember` 的 `render_sig` 语义），风险比 D1 高。

### 架构级（影响面大，需要跨 phase 规划）

- 无。D3–D6 都是局部改动，方案边界是干净的。

### 可删除 / 可简化项（按收益排序）

| 机制 | 删除依据 | 删除风险 | 建议 |
|------|----------|----------|------|
| `MAX_CACHED_BYTES` + 逐出策略（D2） | **无需求**（发现 1：逐出在 D1 下不释放内存，且真上限由 transcript 长度决定） | 低 —— 删掉后内存上限回到「transcript 长度」，与今天的语义一致 | **删除**，并在 §9 写明 |
| 「预算配 0 等价于关闭缓存」（§1.2） | **无需求** —— 没有任何调用方会配 0 | 低 | 删除这句承诺；测试需要「关缓存」直接构造空 cache |
| D6 声称要「先量测再谈」 | 不是机制，是一句待办 | — | 保留（诚实），但挪到 §9 更合适 |
| `read_head_tail` 复用 `head_tail` 而非独立实现 | 若做成独立实现即重复 | 中 —— 重复实现会有等价性风险 | 已在 M4 钉住；实现时**必须**复用 `head_tail` 与 `tail()`，只换「文本来源」 |

## 总体评价

**整体健康度：黄。** 三条「一份数据 + 句柄」的主线（D1/D3/D4）方向正确、落点准确、依赖方向干净，`path:line` 引用复核全部准确。D5（有界读）是纯删代码，收益确定。

**最大风险点**：**D2 与 D1 互相拆台** —— 加上 `MAX_CACHED_BYTES` 后，逐出既不释放内存（`EntryMemo` 还持 `Arc`），又让 `lines_for` 从「命中」退化成「每帧重算」，等于主动破坏 `RENDER_THROTTLE` 保护的东西。这是设计里唯一一处**机制与其目的矛盾**的地方，建议在动手前先删掉它。

**第二个风险**：`Arc<[Line]>` 会让每帧未命中多一次全量 memcpy（实测 40 MB ≈ 2.1 ms），而 §5 的成本表只算了省的、没算花的 —— 改成 `Arc<Vec<Line>>` 即可零成本拿到同样效果。

**推荐下一步**：按「发现 1 → 发现 2 → 发现 3」修订 `design.md` 与 ADR（删 D2、换 `Arc<Vec<Line>>`、补每帧成本行），再进入实现。D3/D5 可以先做（独立、无争议）。D1 在修订后再动手。
