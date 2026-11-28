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

## 应用链真实证据（截图之外）

- `settings.apply` 后配置文件 diff（`custos.toml.bak` 备份 vs 新文件）：

```diff
> [service]
> interval_ms = 2000
```

- 首行用户注释 `# Basic process supervision: watch a PID file and restart via plan.`
  逐字保留（toml_edit 注释保留写盘）；写盘前经 `custos_config::load` 真解析器校验。
- IPC 协议实测（python 手工帧）：`status` / `settings.get` 返回真实 pid、路径与来源。
- socket 权限 `srw-------`（0600，`ls -l` 实查）。

## 与原型的差异（全部留档于 `crates/custos-panel/assets/panel.html` 头注释与 plan §4.3）

- 环境串替换（侧栏/顶栏/模拟提示等 11 处，均为「沙盒演示或 OpenWrt/LuCI 专属措辞 →
  桌面真值」类）；数据驱动值（路径、周期、来源徽章）来自引擎实时应答。
- 其余布局、控件、文案（表头/按钮/卡片/footer）与 `prototype.html` 逐字一致。
