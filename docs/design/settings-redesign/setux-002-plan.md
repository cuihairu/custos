# CUSTOS-SETUX-002 实施方案：设置界面按原型重实现

派单：CUSTOS-SETUX-002（2026-11-28「根本没有重新实现」）。原型权威：
本目录 4 张 PNG + `prototype.html`。本方案确定技术选型、IPC 协议、页面映射、
平台与 CI 策略、验收证据方式；实施按"每页独立 commit+截图"推进。

## 1. 现状缺口（编排方已核查，本文确认）

- 桌面侧没有任何 GUI 设置面板：`custos-tray` 的"打开控制台"只是拉终端跑
  `custos status` CLI（`crates/custos-tray/src/main.rs` `default_console_command`）。
- tray↔engine 之间没有任何本机通信面：tray 只轮询 SQLite 状态库
  （2 秒一次读 store），engine 侧不提供服务。
- LuCI 网页设置走的是 CBI 表单（packaging/openwrt/luci/），与原型的
  信息架构、文案、两段式应用流程均不一致。

## 2. 技术选型：wry 系统内嵌 webview（含选型理由）

派单给定三个方向：tauri / winit+egui / 系统 webview 挂本地页，要求本文定选并给理由。

**选型：`wry` + `tao`（tauri 的内核层，直接用，不经 tauri 全家桶），
页面 = `prototype.html` 逐字改编的内嵌资产，经自定义协议 `custos://panel/`
装载。**

理由：

1. **像素级还原与 CJK 都是免费的**。原型是密集 CSS（grid 表单、徽章、表格、
   details 折叠、checkbox 样式），系统 webview 按 CSS 语义渲染，布局/字体回退
   （Noto Sans CJK / Microsoft YaHei / PingFang，原型 font 栈本身就写了这三个）
   全部走 OS 既有结果——"文案一字不差、控件一比一"在这个路径上是自然成立的。
2. **egui 被否**：CSS 原型→即时模式 GUI 是整页手工重建，像素对齐基本不可达；
   CJK 需要打包/发现字体（ab_glyph 不读 .ttc 集合，Windows 的 msyh.ttc、
   macOS 的 PingFang.ttc 都读不了），文案与观感都会偏离原型。
3. **tauri 被否**：tauri-build/CLI/bundler/schema 代码生成是一整套工具链，
   我们只需要"一个窗口 + 一个 webview + IPC 桥"，wry+tao 直接给，依赖面小得多。
4. **不依赖外网浏览器（红线）**：webview 是 OS 组件（Windows WebView2 /
   macOS WKWebView / Linux webkit2gtk），页面从内嵌资产经 `custos://` 自定义
   协议装载，不落盘临时 HTML、不开 http 端口、不调外部浏览器。
5. 平台一致性：三个桌面平台同一份 HTML/CSS/JS，行为由 webview 引擎保证；
   控件（checkbox、select、details）全是标准元素，无浏览器差异面。

### 与已否决方案的差异点（备查）

| 方案 | 还原度 | CJK | 依赖/工具链 | 结论 |
|------|--------|-----|-------------|------|
| wry+tao 系统内嵌 | CSS 语义直渲，≈1:1 | 系统字体栈 | wry/tao 两个 crate | **选定** |
| tauri | 同上 | 同上 | + tauri-cli/build/bundler | 过重 |
| winit+egui | 手工重建，偏离 | 需打包字体，ttc 读不了 | 纯 rust | 还原不达标 |
| 外部浏览器打开页 | — | — | — | 违反派单红线 |

## 3. 通信底座：unix socket（长度前缀 JSON，私有本机 IPC）

新 crate `crates/custos-ipc`。engine（`custos start`）是 server；tray 与
设置面板是 client。这是本机私有 IPC（派单明确：rmcp 无关，非公开协议）。

### 3.1 socket 路径解析（`socket_path()`）

1. 环境变量 `CUSTOS_SOCKET`（显式覆盖，测试/多实例用）；
2. `/run/custos/custos.sock`（父目录存在即用，系统服务场景）；
3. `$XDG_RUNTIME_DIR/custos.sock`（用户会话场景）;
4. 回退 `/tmp/custos-{uid}.sock`，权限 0600（防越权连接）。

### 3.2 帧协议

- 每帧 = 4 字节大端 u32 长度 + JSON UTF-8 载荷；单帧上限 1 MiB，超限断开
  （防内存放大）。
- 请求：`{"id": <u64>, "method": "...", "params": {...}}`
- 响应：`{"id": <u64>, "ok": true, "result": {...}}` 或
  `{"id": <u64>, "ok": false, "error": "..."}`

### 3.3 方法面（v1）

| method | 语义 | result 要点 |
|--------|------|-------------|
| `status` | 存活与基本事实 | `{pid, version, uptime_ms, config_path, db_path}`；**socket 能应答本身就是"服务运行中"的实时证据**（绿点语义=IPC 探测成功，非静态） |
| `settings.get` | 当前运行参数与来源 | service 四项 + `sources`（运行参数=UCI 或文件、资源=TOML）+ 通知来源 |
| `settings.diff` | 两段式第一步 | 提交候选参数 → 返回逐行 `[设置, 当前值, 新值]` + 校验结论 |
| `settings.apply` | 两段式第二步 | 写配置并按平台重启服务 → `{restarted: true}` 或带错误详情失败（失败保留当前配置） |
| `resources.list` | 监控资源表 | 资源、当前健康（引擎实时）、依赖、恢复计划 |
| `notify.get` | 通知来源与渠道 | 来源（跟随 TOML / 覆盖）、渠道清单；**令牌只回 `present: true/false`，绝不明文**（凭据不入日志/IPC 明文） |

### 3.4 安全

- socket 文件权限 0600（/run 下由 systemd/服务目录管控；用户态在
  XDG_RUNTIME_DIR 内天然 0700 父目录）。
- 本机 AF_UNIX，无网络暴露面；不做序列化反序列化外的鉴权。
- Windows 10+ 走 afunix.sys（`std::os::unix::net` 在 windows 目标可用），
  与派单"unix socket"口径一致。

## 4. GUI 设置面板（crates/custos-panel）

### 4.1 进程与桥

- 二进制 `custos-panel`：tao 建窗口 → wry webview 装载
  `custos://panel/index.html`（内嵌资产 `include_str!`）。
- webview↔Rust 桥：wry `ipc_handler`；JS 侧 `call(method, params)` 返回
  Promise，宿主在 IPC 线程收发 unix socket（不阻塞 UI 线程），经
  `evaluate_script("window.__custosResolve(id, json)")` 回填。
- 页面 JS 把 `prototype.html` 的演示逻辑替换为真实 RPC（页面文案与结构不动）。

### 4.2 页面映射（原型 article → 面板页，文案逐字复用）

| 原型 | 面板页 | 数据来源 |
|------|--------|----------|
| `#service` 01-service.png | 服务设置 | `settings.get` 四行表单 + 琥珀"保存后会发生什么"卡 + 来源徽章（UCI/TOML）+ 绿点=IPC 实时 + `settings.diff`/`apply` 两段式 |
| `#resources` 02-resources.png | 监控资源 | `resources.list` 表格 + 结构化表单 + 依赖/恢复卡 |
| `#notifications` 03-notifications.png | 通知设置 | `notify.get`；覆盖开关、渠道表单（令牌 password 框，预览不回显） |
| `#review` 04-apply-review.png | 应用前核对 | `settings.diff` 的行 + 生效顺序 chips + 失败处理卡 |
| `#status` | 运行与配置来源 | `status` + 配置来源（只读页） |

- 左导航 4 项与原型一致（复核页不进导航，由"查看改动并应用"进入，与原型
  行为一致）；trail 文案逐字复用。

### 4.3 环境串替换（记录在案，页面文案不受影响）

原型为沙盒演示，环境说明串换成实时事实，其余文案（含表头、
按钮、卡片、footer 逐字）不动。落地时该类替换共 11 处（同类扩展：
OpenWrt/LuCI 专属措辞→桌面真值、模拟提示→真实结果），**逐条权威清单
以 `crates/custos-panel/assets/panel.html` 头注释为准**；最初规划的三处：

| 原型串 | 面板替换 | 理由 |
|--------|----------|------|
| 侧栏 `演示环境 · 不会连接路由器` | `本机引擎 · 实时连接`（断连显示断连态） | 沙盒声明→真实状态 |
| 顶栏 `OpenWrt · LuCI 设置原型` | `Custos · 桌面设置面板` | 原型标题→产品标题 |
| `原型仅模拟保存与重启。` | 实际应用结果（`已应用 · 服务状态已确认` / 错误详情） | 模拟→真实 |

## 5. 平台与 CI

- **check 腿（ubuntu）**：面板 crate 需 `libwebkit2gtk-4.1-dev`（apt 一步，
  rust-cache 兜编译缓存）；IPC/引擎接线正常跑测试。
- **mingw 腿（windows-gnu 交叉）**：本机先实测 wry→webview2-com-sys 能否
  交叉编译；若不可，mingw 腿 `--exclude custos-panel` 并注明理由
  （WebView2 无法从 linux 交叉检查，msvc 发布构建覆盖它）。
- **macos 腿**：原生 WKWebView，直接编过（真跑 cfg(target_os) 路径）。
- 本机（Linux 桌面 webkit2gtk）可用 Xvfb 起 webview 截真面板截图作开发侧
  证据；用户真机目验为闭项标准（派单纪律）。

## 6. 交付序列（每点独立 commit+push，测试绿才推）

1. 本方案文档（本文）。
2. `custos-ipc` crate + 帧协议/路径解析测试。
3. engine 侧：`custos start` 起 IPC 服务线程，实现 v1 方法面。
4. 面板壳 + 服务设置页（01-service.png 对照）+ 截图入
   `docs/acceptance-evidence/setux-002/`。
5. 监控资源页（02）+ 截图。
6. 通知设置页（03）+ 截图；C-SET-UX-03 闭合尝试（真配置揭示；Telegram
   实发验证仍受令牌缺失阻塞，如实标注，不伪造闭合）。
7. 应用前核对页（04，两段式闭环）+ 截图。
8. tray"打开控制台"改为拉起面板，保留 CLI 备选菜单项 + tray 证据。

## 7. 验收证据

- `docs/acceptance-evidence/setux-002/`：每页"改前（现状：无桌面面板/LuCI
  旧页）→改后（本面板逐页截图）"；面板截图由真实 webview 进程在 Xvfb 下
  截取（非浏览器模拟）。
- 逐屏对照原型 PNG：布局、控件、文案一字不差；差异仅限 §4.3 表列三处。
- 用户真机（Windows/macOS）目验 + tray 拉起链路为最终闭项条件。
