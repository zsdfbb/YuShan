# memory-footprint — 架构设计

## 1. 做成什么样子

一句话：**同一份内容在内存里只有一份，其余位置拿的都是指向它的句柄** —— 于是长会话（几十轮、正文累计几十 MB）的 RSS 只随「一份历史 + 一屏渲染行」增长，不再随「搬了几次」翻倍。

做完之后，用户看到的界面**一个字都不变**：滚动、拖选、`/resume`、`/clear`、后台命令输出，全部与今天逐字节一致。变的是 `ps` 里的数字和每帧的分配次数。

**做完之后新增两件东西**：① TUI 渲染产物从两份变一份（共享 `Arc<Vec<Line>>`）；② 一个 `read_head_tail` 函数（有界读文件头尾）。另一项是删掉一次整表深拷（`plan_elisions`）与一次跨信道拷贝（`/resume`）。下面各节都是它们的论证。

> **修订记录（v2，2026-12-22）**：初版还有一条「`MAX_CACHED_BYTES` 总量上限 + 逐出」。审核发现它与 D1 互相拆台（见 §8 D2），已**撤销**；初版的 `Arc<[Line]>` 已改为 `Arc<Vec<Line>>`（前者每帧多一次全量 memcpy）。审核报告：`review.md`。

### 1.1 产物一：渲染产物从两份变一份

今天（`crates/ys-tui-coding/src/`）内存里同时存在这两份**内容相同**的行数据：

```
RenderCache.slots[i].lines : Vec<Line<'static>>   // 缓存命中产物     ← 副本 ①
layout.entries[i].lines    : Vec<Line<'static>>   // 布局记忆（每帧从 ① cloned() 而来） ← 副本 ②
```

改造后只剩一份，两处各持一个指向它的句柄：

```
RenderCache.slots[i].lines : Arc<Vec<Line<'static>>>  ← 唯一的行数据
layout.entries[i].lines    : Arc<Vec<Line<'static>>>  ← 同一块内存，引用计数 +1
```

**必须是 `Arc<Vec<Line>>` 而不是 `Arc<[Line]>`**：`Arc::from(Vec<T>)` 要把数据与引用计数放进同一块分配，**必须重新分配并 memcpy**；`Arc::new(vec)` 则零拷贝。实测（本机 `rustc -O`，40 MB）：

```
Arc<[u64]>   from Vec : 2.113 ms   ← 全量拷贝，指针不同
Arc<Vec<u64>> new     : 0.000 ms   ← 零拷贝，指针相同
```

`lines_for` 未命中时手里正是一份 `Vec<Line>`，用 `Arc<Vec<Line>>` 就不用为「共享」多付一次拷贝（与 ADR-0071 对 `ModelRequest.messages` 的选择一致）。

看代码上的差别（`render_entry` 的返回值形状）：

```rust
// 今天：Vec，每帧从 cache 深拷一份进 layout（draw.rs:1150）
out.extend(rendered.lines.iter().cloned());

// 改造后：Arc，交给 layout 只是指针递增，零拷贝
out = Arc::clone(&rendered.lines);   // 无 extend、无 cloned
```

`Window` 保持今天的形状（`Vec<Line>`，**每帧只克隆视窗覆盖的那几十行**，`layout.rs:324`）—— 它本来就是视口高度有界的，不动。

量级（**估算**，非实测）：一条 1 MB 的 assistant 正文，今天在内存里约占 `1 MB 源文本 + 约 2 MB 渲染产物 × 2 份 ≈ 5 MB`（`Line` 是 `Vec<Span>` + `Cow<'static, str>`，每 span 带 `Style`）；改造后约 `1 + 2 = 3 MB`。会话越长，省得越多。

### 1.2 为什么没有总量上限（初版有，已撤）

`RenderCache` 今天只有**单条**上限、没有**总量**上限（`cache.rs:15` 的 `MAX_CACHED_SRC = 256 KiB` 只管一条）。初版加了一个 `MAX_CACHED_BYTES = 64 MiB` + 逐出最旧槽，**现已撤销**：

在 D1 下，逐出槽位只是把 `Arc` 的引用计数从 2 降到 1（`EntryMemo` 还持着它），**行数据不会释放**；而 `EntryMemo` 按 transcript 等长增长（`layout.rs:138`）且只在 `reset()` 时清空。结果就是「占着内存 + 把命中退化成每帧重算」—— 主动破坏 `RENDER_THROTTLE`（M14）本来保护的东西。

真上限是 **transcript 长度**，不是渲染缓存 —— 而那属产品决策（见 §9）。

### 1.3 产物二：有界读（新增的一个函数）

```rust
// crates/ys-tool/src/truncate.rs
/// 只读文件头尾有限字节，产出与「整份读进来再 head_tail」**逐字节相同**的结果。
pub fn read_head_tail(path: &Path, max_lines: usize, max_bytes: usize, head_bytes: usize)
    -> io::Result<HeadTail>;
```

调用点替换（两处）：

```rust
// adapters/tools-basic/src/bg_output.rs:130  今天
match std::fs::read_to_string(&c.output_path) { ... assemble(&text, ...) }

// 改造后
match ys_tool::read_head_tail(&c.output_path, MAX_LINES, MAX_BYTES, HEAD_BYTES) { ... }
```

以及 `adapters/model-openai-compatible/src/lib.rs:762` / `:933` 的两处 `response.text()` → 改用同文件已有的
`read_bounded_body(response, NON_SSE_BODY_LIMIT, idle)`（定义在 `:858`，上限 8 KiB 在 `:839`，
已在 `:673` 那条非 SSE 路径上用过）—— **纯删代码，不新增函数**。

### 1.4 跨信道的历史（P3）

`Outbound` 参与 serde 往返（`crates/ys-protocol/src/request.rs:400` 有用例），直接把字段写成 `Arc<Vec<Message>>` 会撞「serde 序列化 `Arc` 需要 `rc` 特性」。照本仓已有先例（`crates/ys-protocol/src/envelope.rs:8` 的 `Source(Arc<str>)`）**手写 serde 的新类型**，不改任何 `Cargo.toml`：

```rust
/// 跨信道传递的只读历史：句柄共享，序列化时照旧摊成数组（`--json` 与测试的 roundtrip 不变）。
#[derive(Clone, Debug, PartialEq)]
pub struct SharedHistory(Arc<Vec<Message>>);
// impl Serialize：serializer.collect_seq(self.0.iter())
// impl Deserialize：Vec::<Message>::deserialize(d).map(|v| Self(Arc::new(v)))
```

```rust
SessionResumed { summary: SessionSummary, thinking_visible: bool, history: SharedHistory }
```

### 1.5 用户看到的一次会话

1. 用户在一个已跑 800 轮的长会话里按 `Ctrl+C` 退出，`ps` 看到 RSS 比改前少了一个「渲染产物总量」的量级（**估算**：省掉全部 assistant 渲染产物的第二份，每 MB 正文约省 2 MB）。**注意**：这里没有上限 —— 上限仍在 transcript 长度（见 D2）。
2. 重新 `ys-agent --resume <id>`：界面与退出前**逐行一致**，滚动位置、拖选复制、`/thinking on` 出的思考行都不变；只有恢复瞬间的峰值少了「整份历史深拷一份」这次拷贝。
3. 用户 `/clear` 或 `/resume` 到别的会话：`RenderCache::reset()` 与 `EntryMemo` 同时清空 ⇒ 不会留下已脱离的 `Arc`（这是本次改动**唯一**新增的正确性义务，见 §4 的 M2）。
4. 后台命令跑完 2 MiB 输出，`bg` 结果里给模型的那段（头 12.5 KiB + 省略提示 + 尾 37.5 KiB）与今天**逐字节相同** —— 因为 `read_head_tail` 的产物被用例钉成与「整份读 + `head_tail`」一致。
5. 用户发现某个后台输出文件被外部改写（编辑器追加过），今天的整份读会看到新内容、有界读只读头尾 ⇒ 头尾仍是文件的头尾，`omitted_bytes` 按真实文件大小算。**这是唯一可见的差异**，且只影响超长文件。
6. 绕过新能力的兜底路径：真值仍在磁盘上 —— 后台输出的完整文件路径照旧在结果里报出（`bg_output.rs` 的 `full output: <path>` 行），`read` 工具仍可整份读。

### 1.6 决策摘要

| # | 决策 | 一句话 |
|---|---|---|
| **D1** | 渲染产物改 `Arc<Vec<Line>>`，`EntryMemo` 共享同一份，删掉 `draw.rs:1150` 的每帧 `cloned()` | 内容只有一份就不可能不一致；必须是 `Vec` 不是 `[Line]`（后者多一次全量 memcpy） |
| **D2** | **不做**渲染产物的总量上限（初版的 `MAX_CACHED_BYTES` 已撤） | 逐出在 D1 下不放内存（`EntryMemo` 还持 `Arc`）且破坏节流；真上限是 transcript 长度 |
| **D3** | `turn_budget::plan_elisions` 不复制整表，只扫 token 数 | 只需要「降级后还剩多少 token」，不需要那份 `Message` 副本 |
| **D4** | `/resume` 的 `history` 改 `SharedHistory`（`Arc<Vec<Message>>` + 手写 serde） | 跨信道送的是句柄；手写 serde 照 `Source` 的先例，wire 形状不变、不动 `Cargo.toml` |
| **D5** | 后台输出与错误响应体改有界读 | 读 2 MiB 交 50 KiB 是纯浪费；且 2 MiB 上限今天就存在 |
| **D6** | 压缩 / `translate_request` 的瞬时峰值**不动** | 不常驻；动它的收益要实测才知，而风险在请求正确性上 |

## 2. 模块划分与落点

```mermaid
graph TD
  subgraph tui[ys-tui-coding]
    C[cache.rs<br/>RenderCache 唯一 owner] --> L[layout.rs<br/>EntryMemo 只持句柄]
    L --> W[draw.rs<br/>Window 切片消费]
  end
  subgraph loop[ys-loop]
    TB[turn_budget.rs<br/>只扫 token 数]
  end
  subgraph tool[ys-tool]
    HT[truncate.rs<br/>read_head_tail]
  end
  BG[adapters/tools-basic<br/>bg_output.rs] --> HT
  APP[apps/ys-agent<br/>capabilities.rs] --> P[ys-protocol<br/>SessionResumed.history]
```

| 模块 | 职责 | 新/改 | 落点 |
|---|---|---|---|
| `ys-tui-coding::cache` | 渲染产物的**唯一 owner**（槽位改 `Arc<Vec<Line>>`） | 改 | `crates/ys-tui-coding/src/cache.rs:24,49` |
| `ys-tui-coding::layout` | `EntryMemo` 只持 `Arc` 句柄 + `row_starts` | 改 | `crates/ys-tui-coding/src/layout.rs:13,21` |
| `ys-tui-coding::draw` | 删每帧 `cloned()`；`Window` 按区间借行 | 改 | `crates/ys-tui-coding/src/draw.rs:1150` |
| `ys-loop::turn_budget` | `plan_elisions` 不复制 `Vec<Message>` | 改 | `crates/ys-loop/src/turn_budget.rs:89,99` |
| `ys-tool::truncate` | 新增 `read_head_tail`（有界读） | 新 | `crates/ys-tool/src/truncate.rs` |
| `adapters/tools-basic::bg_output` | 换有界读 | 改 | `adapters/tools-basic/src/bg_output.rs:130` |
| `adapters/model-openai-compatible` | 两处 `response.text()` 换已有有界读 | 改 | `adapters/model-openai-compatible/src/lib.rs:762,933` |
| `ys-protocol` | `SessionResumed.history` 换 `SharedHistory`（手写 serde 新类型） | 改 | `crates/ys-protocol/src/request.rs:86`、新类型照 `envelope.rs:8` |
| `apps/ys-agent` | 构造方传 `Arc`；`bg` 路径接过 `HeadTail` | 改 | `apps/ys-agent/src/capabilities.rs:632`、`main.rs:2705` |

依赖方向不变：`ys-tui-coding` 仍不依赖 `ys-runtime`；`ys-protocol` 仍不含 tokio（`Arc` 是 `std`）。

## 3. 关键数据流

**A. 渲染产物（帧路径）**

```
1. 事件到达 → TranscriptLine 更新 → layout.sync(transcript, …)
2. 逐条目 render_entry：
     assistant → RenderCache::lines_for(idx, src, width) → Arc<Vec<Line>>
                  ↘ 未命中：md::render → Arc::new（零拷贝）→ 写入 slot
                  ↘ 超 MAX_CACHED_SRC：写 scratch（Arc），slot 保持 None
3. EntryMemo 收下同一个 Arc + 重算 row_starts（sig 未变则复用旧 row_starts）
4. 帧路径：Window 从 memo 的行里克隆视窗那几十行（`layout.rs:324`，视口有界）
5. 失败分支：/clear、/resume → RenderCache::reset() 与 EntryMemo 同步清空
```

**B. 回合预算（每回合）**

```
1. basic.rs:1210 调 plan_elisions(messages, turn_start, budget)
2. 早退：budget == 0 || turn_start >= len → 空计划
3. 早退：tool_result_tokens(turn_start..) <= budget → 空计划
4. 否则只扫描：逐条累加「降级后会省下的 token」直到 <= budget
     （不要 to_vec、不要 elide_message 的产物）
5. 真降级：basic.rs 对 session 的 Arc 做一次 make_mut → 只改受影响下标 → 写回
6. 失败分支：写回失败（JsonlSession::flush_to_file 出错）⇒ 与今天同样的 LoopError
```

**C. 有界读（后台输出）**

```
stat 文件大小 len
  ↘ len 全放得下（<= max_bytes 且行数 <= max_lines）⇒ 整份读（路径与今天一致）
  ↘ 否则：read 头 head_bytes → 行界切齐
          seek(len - tail_bytes) → 读到尾 → 行界切齐
          omitted_bytes = len - (头字节 + 尾字节)
  ↘ 读失败：与今天同样的「不可读」文案（bg_output.rs:135）
```

## 4. 有界性与可测不变量

- **M1 · 产物只有一份**：`layout` 里每条 assistant 的行与 `RenderCache` 对应槽位是**同一块内存**（`Arc::ptr_eq`）。变异靶：把 `EntryMemo` 换回独立 `Vec`（即 `cloned()`）⇒ 指针相等用例红。
- **M2 · 清缓存不留孤儿**：`RenderCache::reset()` 后 `layout` 的 `EntryMemo` 同时为空 ⇒ 不会持有已脱离的 `Arc`。变异靶：`reset` 只清 slots 不清 `entries` ⇒ 用例红。
- **M3 · 有界读等价**：对任意文件，`read_head_tail(path, …)` 的 `HeadTail` 与 `head_tail(&read_to_string(path)?, …)` **逐字段相同**（`head` / `tail` / `omitted_lines` / `omitted_bytes` / `total_lines` / `shown_lines`）。变异靶：尾读少一个字节 / 行界切错 ⇒ 用例红。
- **M4 · 预算计划不复制历史**：`plan_elisions` 返回的下标集与今天实现**相同**（同一输入同一输出）；**且不构造 `Vec<Message>` 副本** —— 用可观测的分配量上限钉（`#[global_allocator]` 计数 或 `Message` 的 `String` 堆缓冲位址不变），**不许写成 `Arc::strong_count`**（`plan_elisions` 入参是 `&[Message]`，拿不到 `Arc`，该断言观测不了）。变异靶：① 下标算错一条 ⇒ 等价用例红；② 整段换回 `messages.to_vec()` 版 ⇒ 分配量用例红。
- **M5 · resume 零拷贝**：`SessionResumed.history` 与 `wiring.shared_messages()` 同一 `Arc`（`Arc::ptr_eq(&sr.history.0, &wiring.shared_messages())`）。变异靶：改回 `to_vec()` ⇒ 指针相等用例红。
- **M6 · 共享不拷贝**：`lines_for` 未命中之后槽位与返回值是同一个 `Arc` 分配（`Arc::ptr_eq`），且**没有**因转换而重新分配。变异靶：改成 `Arc::from(vec)`（`Arc<[Line]>`）⇒ 缓冲位址变化 ⇒ 用例红。

## 5. 成本基线

| 形态 | 每会话 | 每轮 | 依据 |
|---|---|---|---|
| 今天（assistant 渲染产物 × 2 份） | 约 5 MB / 1 MB 正文 | 每帧 1 次全量 `cloned()` | 估算（`Line` 结构） |
| D1（一份，`Arc<Vec<Line>>`） | 约 3 MB / 1 MB 正文 | 每帧 0 次全量 `cloned()` | 估算 |
| 今天（`plan_elisions` 触发时） | — | 1~2 次整表 `to_vec()` | 代码事实（`turn_budget.rs:99`、`basic.rs:1212`） |
| D3 | — | 0 次（只扫 token） | 设计 |
| 今天（`/resume` 长会话） | +1 份完整历史 | — | 代码事实（`capabilities.rs:632`） |
| D4 | 0（`Arc::clone`） | — | 设计 |
| 后台输出「看结果」峰值 | 今天 2 MiB 整份读 | — | 代码事实（`background.rs:224` 上限 2 MiB） |
| D5 | 头 12.5 KiB + 尾 37.5 KiB | — | 设计 |

**每帧仍有、本次不动**（D1 不改善它们，写在这里免得误以为每帧只剩视口开销）：

| 成本 | 量级 | 依据 |
|---|---|---|
| `layout.sync` 逐条遍历整个 transcript（无源 sig 早期短路） | 每帧 O(条数) | `layout.rs:150-174` |
| 非 assistant 条目每帧重建 `Vec<Line>`（push_non_assistant） | 每帧 O(全部历史字节) | `draw.rs:1174` |
| `remember` 里 `lines_hash` 逐字节哈希整份产物 | 每帧 O(全部历史字节) | `layout.rs:436`、`:564` |

这三条比 `draw.rs:1150` 的 `cloned()` 更大；优化它们需要动 `remember` 的 `render_sig` 语义（M14 不变量），**超出本次边界**，列入 §10。

**启动基线**已实测：`ys-agent --help` 峰值 RSS 7 MiB（`/usr/bin/time -l`，macOS），不在本次范围。

## 6. 风险

| 风险 | 影响 | 触发条件 | 处置 |
|---|---|---|---|
| `Arc<Vec<Line>>` 让 `EntryMemo` 也持所有权 ⇒ 清缓存漏一处就留孤儿 | 内存白占、渲染串味 | `/clear` 或 `/resume` 后 | M2 用例钉住；`reset` 与 `sync_len` 的缩短分支同时清 `EntryMemo` |
| 误用 `Arc<[Line]>` ⇒ 每帧多一次全量 memcpy | 帧率 | 把 `Arc::new(v)` 写成 `Arc::from(v)` | M6（缓冲位址变化）钉住；实测 40 MB ≈ 2.1 ms |
| `read_head_tail` 与 `head_tail` 有细微差异 | 模型看到的后台输出变了 | 行界切点、`\r\n`、无尾换行 | M3 用例对多组夹具做逐字段比对（含无尾换行、超长单行、CJK） |
| 文件在两次读之间被改写 | `omitted_bytes` 偏大或偏小 | 用户在外部编辑后台输出文件 | 接受：仅影响超长文件，真值在磁盘上（§1.5 第 6 条） |
| 纯空白大文件不再报 `(no output)`（U4 review P2-1） | 模型看到一份空白正文而不是 `(no output)` | 后台输出**全是空白字符**且超过 50 KiB / 2000 行（正常命令不会这么干） | 接受：旧行为本身也是退化输出；已实测分歧并记此 |
| `Outbound` 的 serde 往返形状变了 | 测试或 `--json` 输出变 | `SessionResumed` 的 `history` 换新类型 | 已核实：`request.rs:400` 有 roundtrip 用例、`request.rs:467` 直接比 JSON 值 ⇒ 手写 serde 保持数组形状（照 `envelope.rs:8` 的 `Source`） |

## 7. 测试矩阵

对应 `docs/design.md` §12。

| 层 | 用例 | 变异靶 |
|---|---|---|
| 单元（`ys-tui-coding::layout`） | `EntryMemo` 的行与槽 `Arc::ptr_eq`；`reset()` 后 entries 为空 | M1、M2 |
| 单元（`ys-tui-coding::cache`） | `lines_for` 返回的 `Arc` 与槽位同分配（`ptr_eq`），且渲染后缓冲位址不变 | M6 |
| 集成（`ys-tui-coding::draw`） | `test_windowed_render_matches_full_render` 仍绿（等价性守卫） | M1 |
| 单元（`ys-loop::turn_budget`） | `plan_elisions` 输出与今天一致（黄金用例）；`strong_count` 不增 | M4 |
| 单元（`ys-tool::truncate`） | `read_head_tail == head_tail(整份读)`，逐字段 | M3 |
| 集成（`ys-agent`） | `SessionResumed.history` 与 `shared_messages()` 同 `Arc` | M5 |

## 8. 决策与否决理由

### D1 渲染产物改 `Arc<Vec<Line>>`，两处共享同一份

**否决「用 `Arc<[Line]>`」**：`Arc::from(Vec<T>)` 需把数据与引用计数放进同一块分配，**必须重新分配并 memcpy**；本机实测 40 MB 约 2.1 ms（`Arc::new(vec)` 为 0 ms，指针相同）。`lines_for` 未命中时手里正是一份 `Vec<Line>`，用 `Vec` 就不用为「共享」多付一次拷贝。

**否决「保持两份 + 给 `RenderCache` 加 LRU 淘汰」**：淘汰会让「同一帧里渲染层与布局层读到不同版本」。今天 `EntryMemo` 的行就是自己那份，逐出后它仍留着旧行，`window()` 会继续画内存里的旧行，而 `RenderCache` 已经重算了新行 —— 两层的 `render_sig` 与行内容会静默分叉。

| 若选「两份 + LRU」，会观察到 | 依据 |
|---|---|
| 同一帧内 `window()` 画的行与 `lines_hash` 算的行不是同一份 | `layout.rs:322`、`:436` |
| 内存只是被 LRU 压到上限，**不是**省掉一份 | `cache.rs:24`、`layout.rs:21` |

### D2 **不做**渲染产物的总量上限（初版有，已撤销）

初版加了 `MAX_CACHED_BYTES = 64 MiB` + 逐出最旧槽。审核发现它与 D1 **互相拆台**：

- D1 后 `EntryMemo` 持同一个 `Arc` ⇒ 逐出槽位只是引用计数从 2 降到 1，**行数据不释放**；
- `EntryMemo` 按 transcript 等长增长（`layout.rs:138`）且只在 `reset()` 时清空 ⇒ 实际会话里它只增不减；
- 于是逐出后：内存没还，命中却变成每帧重算 —— 主动破坏 `RENDER_THROTTLE`（M14）保护的东西。

**删除测试**：移掉 `MAX_CACHED_BYTES`，哪条需求或故障会失败？答不上来。真上限是 **transcript 长度**（`app.rs:26` 的 `Vec<TranscriptLine>`），而不是渲染缓存。

**否决「给 `RenderCache` 加总量上限」**：见上 —— 在 D1 下它不放内存。若将来要给上限，该做的是给 transcript 设水位（折叠头部），那是 UI 可见行为变更，列入 §9。

**否决「把上限做成 `config.toml` 键」**：新增键要同时改 `config.rs` / `init.rs` / `help.rs` 三处，而无上限可调的东西。

### D3 `plan_elisions` 只扫 token 数，不复制整表

**否决「保留 `to_vec()` 但把 `Message` 改成 `Arc<Message>`」**：那会把 `ys-core::Message` 这个最基础的类型改成 `Arc` 包裹，所有构造点（`ys-loop` / `ys-session` / 各 adapter / 全部测试）都要跟着改，只为省一次罕见路径上的拷贝。

| 若选「`Arc<Message>`」，会观察到 | 依据 |
|---|---|
| 每个 `Message { role, content }` 字面量都要改成 `Arc::new(...)` | `crates/ys-core/src/message.rs:16` |
| `ContentBlock` 里的 `String` 仍需深拷（`Arc` 只包住外层） | 同上 `:23` |

### D4 `SessionResumed.history` 改 `SharedHistory`（`Arc<Vec<Message>>` + 手写 serde）

**否决「改成只传 session id，UI 自己回查」**：UI（`ys-tui-coding`）不依赖 `ys-runtime`，**拿不到 session** —— 那要新增一条跨 crate 的查询协议，比多传个 `Arc` 重。

**否决「保留 `Vec<Message>` 并在 UI 侧尽早 `drop`」**：峰值问题没有解决 —— 拷贝已经发生。

**否决「直接写 `Arc<Vec<Message>>` 字段」**：serde 需要 `rc` 特性才肯序列化 `Arc`，而本仓所有 crate 都只开 `derive`（`grep features = ["derive"]` 全仓一致），为一个字段翻这个开关不如照 `Source` 手写（`envelope.rs:8`）。

### D5 后台输出与错误响应体改有界读

**否决「给 `read.rs:86` 的整文件读也加限制」**：`read` 读的是用户自己的文件，且可见语义受 `docs/design-final/tool-result-recoverability.md` 约束（截断通知 + 续读指针）。后台输出那条不同：它**今天就已经被限制在 2 MiB**（`background.rs:224`），所以有界读不改任何已有上限，只是不再读整份。

### D6 压缩 / `translate_request` 的瞬时峰值不动

**否决「现在就做」**：那是瞬时峰值、不是常驻；`translate_request` 的中间结构是请求构造的必要产物，改它要动 `model-openai-compatible` 的核心路径，收益需要先量测（本次未测，只估算）。留到有实测数据再谈。

## 9. 明确不做

- 不动 `crates/ys-wiring/src/channel.rs:81` 的 overflow 上限 —— 那会改「事件不丢」契约（ADR-0009/0011/0013），需要先改设计文档。
- 不给 `transcript: Vec<TranscriptLine>` 加水位折叠 —— 折叠会改 UI 可见行为（历史行消失），需产品判断；它也是**唯一**真正的内存上限源（见 D2）。
- 不给渲染产物加总量上限 —— 逐出在 D1 下不放内存（D2）。
- 不给 `read.rs` 的整文件读加限制 —— 见 D5。
- 不优化 `layout.sync` 的每帧全量遍历 / `lines_hash`（§5 末表）—— 要动 `remember` 的 `render_sig` 语义（M14），超出本次边界。
- 不引入新分配器（jemalloc / mimalloc）。
- 不加 `config.toml` 键。
- 不做启动期优化（基线 7 MiB）。
- 不动 `worker_threads` 默认值（把配置写进文档即可，见 §10）。

## 10. 若将来要动，接口在哪

- **`sync` 的早期短路**（最大漏项，§5 末表）：`layout.rs:150-174` 是唯一逐条遍历整个 transcript 的地方。要加「源 sig 未变就跳过 `render_entry` + `lines_hash`」，改这一处；但 `render_sig` 的「滞后不得推进 sig」语义（`layout.rs:454`）必须保住。
- **transcript 水位**（真正的内存上限）：`app.rs:26` 的 `Vec<TranscriptLine>`；折叠头部会让 `layout` 的槽位下标整体移位，`RenderCache` 的键含槽下标 ⇒ 必须同时 `reset_from`。
- **`Window` 切片**：`Window` 今天是 `lines: Vec<Line>`（每帧只克隆视口那几十行，已有界）；要接 `Paragraph` 零拷贝可改成「`Arc` + 区间」。
- **`read_head_tail`**：`ys-tool` 居中，`bash` 输出、`grep` 结果将来都可复用同一条有界读。

## 11. 相关文档

- `context.md` — 上下文与约束（本轮）
- `../../adr/0089-memory-footprint-single-copy.md` — 决策记录
- `../../design-final/coding-agent-tui.md:531`（M14）— 缓存键与节流不变量
- `../../design-final/tool-result-recoverability.md` — 截断通知与续读指针
