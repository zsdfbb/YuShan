# ADR-0090: 函数名长度 lint —— 非测试 fn 名 ≤ 32 字符，测试函数豁免

- 状态：accepted
- 日期：2026-12-22

## 背景

非测试函数名基本都在 20 字符内，但 `build_tools_filtered_with_budget_and_plugins`（44 字符）
这类名字是**参数表从签名里漏进标识符**的症状：同一个动作被剖成 6 层
`build_tools_filtered*` 变体，每加一个参数就套一层 `_with_X`，读调用点先要背一遍参数表。

全仓实测（`crates` / `adapters` / `apps` 的 `.rs`）：

| 类别 | 数量 | 最长 | >32 字符 |
| --- | --- | --- | --- |
| 非测试 fn | 3928 | 44 | 10（0.3%） |
| 测试 fn | 4111 | 83 | 2536（62%） |

测试函数名长是**刻意的规格句**（例：`test_effective_deadline_takes_the_smaller_of_model_value_and_outer_minus_margin`），
`cargo test` 失败只打用例名，名字就是定位 + 断言说明；`scripts/mutation.py` 还有 20 处
`expect_red` 以函数名为锚点，压缩测试名会静默让变异锚点失效。

## 决策

1. **新增 `scripts/lint-fn-name.py`**（只读、零依赖）：扫描 `crates` / `adapters` / `apps`
   的 `.rs`，非测试 `fn` 名超过 **32 字符**即退出码 1。复用 `lint-fn-length.py` 的 Rust
   掩码器（注释 / 字符串 / 字符字面量置空），注释里的 `fn` 不误报。
2. **测试函数四重豁免**：`tests/` 目录、`#[test]` / `#[tokio::test(...)]`（含路径形态）属性、
   函数前 `#[cfg(test)]`、`#[cfg(test)] mod X { … }` 整个块（花括号配平求范围）。
3. **接入 `./scripts/par-test.sh`**：与函数长度 lint 同处、构建之前跑，自测 + 正式扫描，
   失败即中止；`--no-lint` 一并跳过两条。不挂 `verify.sh`（它已跑 `par-test.sh`）。
4. **不得用 `#[allow(dead_code)]` 之类的名字绕路**：超限就改名；参数表过宽则折成
   `ToolOpts` 类结构体，把「每加一个参数就套一层 `_with_X`」从源头去掉。

## 理由

- **为什么不是 48**：非测试 fn 名最长 44、>48 为零 ⇒ 48 什么也抓不到；32 才对应
  「3–4 个词以内」的可读性目标，且存量只有 10 处。
- **为什么测试函数必须豁免**：62% 的测试名超 32；压缩只能丢场景信息或加 `_2` 式编号，
  收益为负，还会动 `mutation.py` 的锚点。
- **为什么与长度 lint 同挂 `par-test.sh`**：先跑再构建，秒级、失败不必白等编译；
  `par-test.sh` 已覆盖测试 / pre-push / 完整门三条路径。

## 后果

- 存量 6 处非测试超限已折平：`toolset.rs` 的 6 层 `build_tools_filtered*` 收敛为
  `ToolOpts` + `build_tools_with` + `build_tools_using_exec` + `flatten_tools`；
  `config.rs` 的 `context_window_with_source_in_for` → `context_window_source_in_for`、
  `sanitize_sandbox_credential_paths` → `sanitize_credential_paths`；
  `edit.rs` 的 `apply_edits_to_normalized_content` → `apply_edits_to_normalized`。
- 另 4 处超 32 的非测试函数都在 `#[cfg(test)] mod` 内或 `#[test]` 上，按豁免不改。
- 新代码一旦非测试 fn 名超 32 字符，`./scripts/par-test.sh` 会立刻拦下。
- 扫描器是词法级的，不理解宏展开：`macro_rules!` 里生成的 `fn` 不计（与长度 lint 同口径）。
