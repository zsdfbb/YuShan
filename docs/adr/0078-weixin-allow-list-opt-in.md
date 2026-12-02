# 0078 微信通道白名单改为可选校验

## 状态

已采纳（2026-12-02），替换 `docs/arch/weixin-channel/design.md` §8 的 D6。

## 背景

D6 原定「`state.json` 无 `allowed_users` ⇒ 拒绝所有消息」，理由是
「能给 bot 发消息 = 能在本机执行命令」。这在多用户共享一个 bot 时成立。

但实际部署形态是**单用户私有 ClawBot**：协议上每个 ClawBot 绑定一个微信用户、
只能连一个 agent 实例（`docs/arch/weixin-channel/design.md` R9）。能给它发消息的
本来就只有绑定的那个人。默认全拒在这个形态下拦不住任何人，只制造了两个问题：

1. **首次使用死锁**。`login` 只写 `bot_token` / `ilink_user_id` / `base_url`，
   不碰 `allowed_users`；白名单因此为空，用户发的第一条消息必被拒。
   而被拒提示（`REPLY_DENIED`）既不给自己的 `from_user_id`，也不给命令，
   用户唯一能查到 id 的途径是读 `bridge.log` —— 没有任何文档提过这一点。
   评审 A3（`docs/arch/weixin-channel/review.md`）预警过这个死锁，
   D6 自己写的「拒绝提示必须给出路」也没实现。

2. **白名单填什么不可知**。协议里没有微信号 / 昵称 / 别名字段
   （`tmp/openclaw-weixin/docs/protocol_zh_CN.md` 全文无 `微信号` / `alias` / `wxid`），
   `WeixinMessage` 只给 `from_user_id`。用户拿到的是
   `o9cq...@im.wechat` 这种形态，与他手机上的微信号毫无关系。

## 决策

**默认不校验白名单；`run --allow-list` 显式开启。**

- `login` 成功后把扫码者（`ilink_user_id`）幂等写入 `allowed_users`。
  这是唯一可信任的「自己」—— 服务端在登录响应里给出的扫码授权人。
- `BridgeConfig.allow_list` 控制 `route` 是否拦截；关闭时陌生人照样进。
- 开启且名单为空时，`run` 往 stderr 打一次警告并给出加人命令。

## 理由

- 安全边界本来就该由「谁绑了这个 ClawBot」决定，而不是一份需要手工维护的名单。
  协议层面单用户绑定是可用的隔离。
- 白名单作为**可选加固**仍然有用：显式开启后，即使 ClawBot 被转给别人，
  未在名单里的人进不来。这保留了 D6 的安全意图，只是从「默认」改成「显式」。
- 自动把扫码者加入名单消除了死锁：默认配置下 `run` 立刻可用。

## 后果

- **默认不再拦人**。若把 ClawBot 分享出去，任何能给它发消息的人都能驱动本机 agent，
  且 `/cd` 不做路径限制。需要隔离时必须记得加 `--allow-list`。
  这一取捨在 `apps/weixin-channel/README.md` 的白名单一节写明。
- `allowed_users` 字段保留，语义从「默认门」变成「启用后的名单」。
  `state.json` 格式不变，已有状态无需迁移。
- `status` 在名单为空时明确打印「默认不校验」，避免用户误以为已被保护。
