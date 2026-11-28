# CUSTOS-SETUX-002 验收证据

每页独立 commit + 截图（改前 → 改后）。改前状态：**桌面侧没有任何 GUI 设置面板**
（`setux-002-plan.md` §1 现状核查：tray 的「打开控制台」只拉终端跑 CLI，无 tray↔engine
通信面）。本目录只收「改后」：由真实 webview 进程（wry + webkit2gtk 2.52.6，Xvfb + openbox
下的 `custos-panel` 真实二进制，非浏览器模拟）截取，配套引擎为 `custos start`
（`/tmp/custos-panel-demo/`，真实 IPC socket）。

## 服务设置页（01-service.png 对照）——commit 见台账

| 文件 | 内容 |
|---|---|
| `01-service-panel.png` | 服务设置页：四行表单（启用开关/检查周期秒/监控配置路径/状态库路径）值来自实时 `settings.get`（非静态）；绿点徽标 `服务运行中`（socket 应答即活体，非静态）；琥珀「保存后会发生什么」卡；配置来源徽章（运行参数=进程参数/资源与恢复策略=Custos TOML）；底部「查看改动并应用」 |
| `01-service-review.png` | 两段式第一步：`settings.diff` 真实校验（检查周期 5 秒 → 2 秒的真实差异行）；生效顺序 chips（验证候选 TOML→备份当前文件→替换并重启→确认服务状态） |
| `01-service-applied.png` | 两段式第二步：`settings.apply` 真实执行——结果文案「已写入 · 未检测到服务管理器，重启后生效。」（前台引擎无 init 管理器时的如实回退；受管部署为「已应用 · 服务重启中，稍后自动确认状态。」） |
| `01-service-status.png` | 运行与配置来源页：`status` 实时（运行中徽标/监控配置路径/最后校验=启动时刻/最后启动时间） |
| `01-service-disconnected.png` | 断连态：引擎进程被杀后 3 秒轮询翻转——徽标红 `引擎未响应`、侧栏 `本机引擎 · 未连接`（绿徽语义的反向证明） |

## 监控资源页（02-resources.png 对照）

演示环境（`/tmp/custos-panel-demo/`）4 个真实探测资源：net/worker 存活 PID 文件、
ghost 无 PID 文件、watcher 以完整 `[[resources.dependencies]]` 表依赖 ghost。

| 文件 | 内容 |
|---|---|
| `02-resources-panel.png` | 资源表 4 行实时状态：健康（绿）/检测失败（琥珀）/等待依赖（灰，上游失败联动）各态齐现；编辑器初始为空（不显示样例数据） |
| `02-resources-editor.png` | 编辑 工作进程：ID/探测类型固定（灰）、依赖下拉=真实边 网络探测、探测间隔/超时=实时值；右侧「依赖 网络探测 / 没有资源依赖此资源。」「有 1 个已配置的恢复计划。」 |
| `02-resources-dep-locked.png` | 编辑 看门进程：完整 dependencies 表格式的资源依赖下拉被禁用（灰显）——面板拒绝建模它无法往返写回的形态 |
| `02-resources-add.png` | 添加资源：编辑器清空 + 如实提示「面板暂只支持编辑已有资源」（v1 不做新建，指向 TOML） |
| `02-resources-review.png` | 两段式第一步：`resources.diff` 真实差异行（资源探测间隔 3 秒→6 秒；依赖资源 网络探测→无）；生效顺序 chips；失败处理卡 |
| `02-resources-applied.png` | 两段式第二步：结果文案「已写入 · 未检测到服务管理器，重启后生效。」（前台引擎如实回退） |
| `02-resources-after-apply.png` | 应用后返回：实时翻转——net 探测进程过期→检测失败，worker 因上游失败联动→等待依赖（等待依赖语义的活体证明）；编辑器显示**运行中**引擎的旧值（改动已落盘待重启，如实分离） |
| `02-resources-invalid.png` | 校验失败路径：探测间隔 0 → 引擎真实结论「校验失败 · 检查资源 ID、探测间隔、超时与自身依赖。」（原型文案逐字） |

## 通知设置页（03-notify.png 对照）

演示环境 TOML 预置 `[notification]`：catch-all 规则（`severity_min = "warning"`）+
local-log/telegram 渠道（telegram 令牌为 /tmp 演示假令牌，不入库）。

| 文件 | 内容 |
|---|---|
| `03-notifications-live.png` | 页面实时显示 TOML 通知段：最低通知级别=警告及以上（TOML 实值）、本地日志勾选、Telegram 接收会话 ID 预填 `-100999demo` 而**令牌框为空**（引擎只回令牌在场标志，从不回显）；「当前谁在生效」注记带实时规则数（1 条通知规则）；来源徽章=跟随 TOML |
| `03-notifications-override.png` | 覆盖开关打开：徽章/注记翻转为面板覆盖文案，表单控件解禁（原型开关语义逐字） |
| `03-notifications-review.png` | 两段式第一步：`notifications.diff` 真实差异行——最低通知级别 警告及以上→信息及以上、Herald 未配置→已配置、通知规则 1 条规则→面板覆盖（1 条规则）；**Telegram 无差异行**（会话 ID 预填+令牌框留空 = 保留已存令牌的 keep 语义，面板不回显的令牌不被覆盖丢失） |
| `03-notifications-applied.png` | 两段式第二步：「已写入 · 未检测到服务管理器，重启后生效。」 |
| `03-notifications-after-apply.png` | 引擎重启后回到页面：表单显示**新**通知段（信息及以上、Herald 服务地址/应用 ID 预填、Telegram 会话保留）——落盘→重启→面板如实显示的闭环 |
| `03-notifications-invalid.png` | 校验失败路径：演示校验失败经 `notifications.diff` 发送半填 Telegram 对 → 引擎真实结论「校验失败 · 同时填写机器人令牌和接收会话 ID。」（原型字段说明逐字）；同时截图展示覆盖关闭时核对页如实显示「当前没有改动」（面板不管理通知段，无可写内容） |

### 通知段 keep 语义（截图之外的落盘证据）

面板从不回显令牌（`notify.get` 只回 `token_present`）。应用时令牌框留空 =
**保留已存令牌**。上表 review→apply 链路落盘后的配置文件 diff
（`custos.toml.bak` 备份 vs 新文件）：severity 翻转、Herald 渠道新增，
**`bot_token` 行不在 diff 中**（逐字保留）：

```diff
84,85c84,85
< severity_min = "warning"
< channels = ["local-log", "telegram"]
---
> severity_min = "info"
> channels = ["local-log", "telegram", "herald"]
95a98,102
>
> [notification.channels.herald]
> type = "herald"
> base_url = "http://127.0.0.1:8080"
> app = "custos"
```

（`bot_token = "123456:demo-not-a-real-token"` 与 `chat_id` 行无 diff——
keep 语义的落盘证明。）重启后 `notify.get` 实测：`severity_min=info`、
`herald={base_url, app, token_present=false}`、`telegram.chat_id` 保留、规则数 1。

边界如实留档：Telegram 真实投递需要真实机器人令牌（本环境无，不伪造闭环）；
面板覆盖应用会整体重写 `[notification]` 表（段内注释随替换消失，原文完整保留在
`.toml.bak`）。

## 应用前核对页（04-apply-review.png 对照）

同一张核对页被三个来源页共用（服务/资源/通知），每个入口的截图都是引擎真实结论，
原型「示例」横幅与「仅模拟」footer 均按桌面真值如实化（panel.html 头注释改编 4/5）：

| 真实证据（复用上表截图） | 内容 |
|---|---|
| `01-service-review.png` | 服务来源：desc=预览「服务设置」的改动及重启影响。+ 引擎真实差异行 + 生效顺序 chips |
| `02-resources-review.png` | 资源来源：desc=预览「监控资源」的改动及重启影响。（原型 JS 逐字）；差异行 资源探测间隔 6 秒→9 秒（真实 `resources.diff`） |
| `03-notifications-review.png` | 通知来源：desc=预览「通知设置」的改动及重启影响。；差异行含 keep 语义（Telegram 无差异行） |
| `02-resources-invalid.png` | 失败路径：演示校验失败按 origin 发真实非法候选（探测间隔 6 秒→0 秒）→ 引擎结论「校验失败 · 检查资源 ID、探测间隔、超时与自身依赖。」逐字，确认应用禁用 |
| `03-notifications-invalid.png` | 失败路径：半填 Telegram 对 → 「校验失败 · 同时填写机器人令牌和接收会话 ID。」逐字 |

与原型逐字一致的部分：面包屑/标题/返回编辑/即将保存表头（设置·当前值·新值）/
生效顺序 chips（验证候选 TOML→备份当前文件→替换并重启→确认服务状态）/失败时如何
处理卡片/footer 三件（状态文案+演示校验失败+确认应用）。差异仅两处且均为桌面真值
如实化：横幅去掉「示例」二字（校验是真引擎结论，不再是假演示）、footer 状态文案
显示真实 apply 结果（如「已写入 · 未检测到服务管理器，重启后生效。」）。

## 应用链真实证据（截图之外）

- `settings.apply` 后配置文件 diff（`custos.toml.bak` 备份 vs 新文件）：

```diff
> [service]
> interval_ms = 2000
```

- 资源页 `resources.apply` 后配置文件 diff（`custos.toml.bak` 备份 vs 新文件）：
  工作进程探测间隔 3000→6000、`depends_on = ["net"]` 边删除，注释逐字保留：

```diff
22d21
< depends_on = ["net"]
26c25
< interval_ms = 3000
---
> interval_ms = 6000
```

- 首行用户注释 `# Basic process supervision: watch a PID file and restart via plan.`
  逐字保留（toml_edit 注释保留写盘）；写盘前经 `custos_config::load` 真解析器校验。
- IPC 协议实测（python 手工帧）：`status` / `settings.get` 返回真实 pid、路径与来源。
- socket 权限 `srw-------`（0600，`ls -l` 实查）。

## 与原型的差异（全部留档于 `crates/custos-panel/assets/panel.html` 头注释与 plan §4.3）

- 环境串替换（侧栏/顶栏/模拟提示等 11 处，均为「沙盒演示或 OpenWrt/LuCI 专属措辞 →
  桌面真值」类；资源页另有 3 处 v1 边界如实化：新建入口指向 TOML、探测类型只读、
  依赖下拉限真实边；通知页 2 处：覆盖关闭=面板不写通知段（核对显示「当前没有改动」）、
  令牌只进不出（预填在场标志、应用时空=保留已存值））——逐条权威清单以
  `crates/custos-panel/assets/panel.html` 头注释（16 条）为准；数据驱动值
  （路径、周期、来源徽章、规则数）来自引擎实时应答。
- 其余布局、控件、文案（表头/按钮/卡片/footer）与 `prototype.html` 逐字一致。
