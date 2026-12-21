# `tests/fixtures/` —— 三家搜索后端的冻结响应

> **状态：按官方文档手写，未经真实响应校验。**
> 采集脚本 `tests/harvest.rs` 存在的唯一目的，就是把它们**替换成真的**
> （见本文末「怎么换成真的」）。在此之前，T10 的 mapper 测试验的是
> 「**我们对文档的理解**」，不是「对端的实际行为」。

## 一、信封形态：`{status, headers, body}`

```json
{
  "status": 200,
  "headers": { "content-type": "application/json; charset=utf-8" },
  "body": "<响应正文，按 UTF-8 解码后的原样文本>"
}
```

三个字段缺一不可，理由不是「完整」，而是：

- **`status` + `headers` 是信封的一部分**：**哪一份 fixture 是错误态**只有 `status` 说得清；
- `body` 是**字符串**（不是嵌套的 JSON 对象），因为它代表**字节**（UTF-8 解码后）：
  HTML 与 JSON 一视同仁，`harvest` 写出来和手写的形状完全一致，读的一方也不必分支判断。

`headers` 只保留解析用得上的那些（手写件里只有 `content-type`）。
`harvest` 会写入**对端真实返回的响应头**，但**排除 `set-cookie`**（唯一会带会话信息的一项）。

## 二、10 份 fixture 与各自覆盖的解析分支

| 文件 | 模拟的响应 | 覆盖的解析分支 | `parse()` 期望 |
|---|---|---|---|
| `deepseek_ok.json` | `200 + application/json` | `results[]{title,url,snippet,summary,...}`；`summary` 优先、`snippet` 回退；空 url 条目跳过；`rerank_score`/`authority`/`site_name` 等忽略 | `Ok(2 条)` |
| `deepseek_empty.json` | `200`，`results: []` | 空结果 | `Ok(0 条)` |
| `deepseek_error.json` | **`400`** + OpenAI 兼容 `{"error":{"message",...}}` | 错误信封识别（`error.message`）；**状态码这一层 `parse` 看不到**（`fetch_capped` 已拦 4xx） | `Err`，文案含 message |
| `tavily_ok.json` | `200 + application/json` | `results[]{title,url,content}`；`answer`/`images`/`raw_content` 忽略 | `Ok(2 条)` |
| `tavily_empty.json` | `200`，`results: []` | 空结果 | `Ok(0 条)` |
| `tavily_missing_results.json` | `200`，**没有 `results`**（只有一个网关式的 `error` 字段） | ★ **「形状不对」≠「空结果」**：`take_array` 取不到数组 → `Err`（链**继续**试下一家，而不是提前停） | `Err`，且文案含 `results` |
| `tavily_error.json` | **`401`** + `{"detail":{...}}` | 错误信封识别（`detail`）；**状态码这一层 `parse` 看不到**（`fetch_capped` 已拦 4xx） | `Err`，文案含 `Unauthorized` |
| `yuanbao_ok.json` | `200 + application/json` | `Response.Pages[]` 是 JSON 文本数组，需二次解析；`passage` 优先、`content` 回退；空 url 条目跳过；`site`/`score`/`date` 忽略 | `Ok(2 条)` |
| `yuanbao_empty.json` | `200`，`Response.Pages: []` | 空结果 | `Ok(0 条)` |
| `yuanbao_error.json` | **`401`** + `Response.Error.{Code,Message}` | 错误信封识别（`Code` + `Message`）；**状态码这一层 `parse` 看不到** | `Err`，文案含 `UnauthorizedOperation` |

### 刻意**没有**覆盖的形态（以及理由）

- **非 UTF-8 正文 / 二进制**：搜索 API 恒返 UTF-8 文本；抓取侧的编码问题归 `fetch.rs`。
- **`429` / `5xx`**：非 2xx 在 `fetch_capped` 里就成 `FetchError::Status` 了，**不读体**，
  `parse` 永远看不到 —— 给它们造 fixture 会让「`parse` 会处理限流」变成一个**假印象**。

> 「`results` 整个缺失 / 是 `null` / 不是数组」这三兄弟走的是**同一条** `take_array → None → Err` 路径
> （见 `tavily_missing_results.json`）—— 它**不是**空结果：`Err` 让链**继续**试下一家，
> 「空结果」会让链**停**（设计 §1.2）。

## 三、三家响应形状的置信度（诚实标注）

| backend | 字段路径 | 结论 | 依据 |
|---|---|---|---|
| DeepSeek | `results[]{title, url, snippet, summary}` | **响应字段已核、错误信封未核** | 响应字段来自官方 Search API 文档给出的完整响应样例（含 `rerank_score`/`content`/`site_name`/`date`/`authority` 等）；错误信封按官方 OpenAI 兼容格式 `{"error":{"message",...}}` 书写，**未经真实响应校验** |
| Tavily | `results[]{title, url, content}` | **已核** | 官方文档与 SDK 示例一致（`response["results"]` 的 `title`/`url`/`content`）。**错误体 `{"detail": {...}}` 未核**：文档没给错误 schema，依据是 SDK 与社区报错样例 |
| 元宝搜索 | `Response.Pages[]`（JSON 文本）里 `title, url, passage, content` | **按官方文档手写，未经真实响应校验** | 官方 SearchPro 文档与 API KEY 接入页的输出示例（`Response.Pages` 字符串数组、`passage`/`content`/`score`/`date`/`site`）；`Response.Error.{Code,Message}` 来自错误码表 |

## 四、怎么换成真的（`tests/harvest.rs`）

```bash
# 一条命令跑全部（缺哪个键就红哪一条，红的文案告诉你要配什么）
~/.yushan/config.toml 里加一段：
[websearch]
deepseek_key = "sk-…"
tavily_key = "tvly-…"
yuanbao_key = "sk-…"
cargo test -p ys-tools-web --test harvest -- --ignored --nocapture
```

- **harvest 不认环境变量**：与产品同源，只读 `~/.yushan/config.toml` 的 `websearch` 段。
- **脚本不硬编码端点**：每家的地址都从**产品那份 `TABLE`**
  经 `resolve_backends` 取 —— 「改了表、忘了改脚本」不会再静默地继续打旧地址。
- **不进 CI**：每个采集测试都带 `#[ignore]`（要真实 key / 真实实例 / 真实网络）。
- **跑完请检查 fixture 里有没有个人信息**：脚本会拒收 `set-cookie` 头、并在写盘前
  **断言 key 不出现在响应里**，但**响应正文本身**（查询词、站点名、`request_id`/`log_id`）
  是我们控制不了的 —— 一眼扫过再提交。
- 覆写后请回头改本文件的第二节（真实响应可能有这次没料到的形态）。

## 五、消费者

- `tests/mapper.rs`（T10）：读这些 fixture → `parse()` → 断言三态与容错。
- 想手工看一眼 `body` 解码后长什么样：

  ```bash
  python3 -c "import json,sys;print(json.load(open(sys.argv[1]))['body'])" tests/fixtures/deepseek_ok.json
  ```
