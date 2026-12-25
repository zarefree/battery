# Battery 技术说明

本文档记录 Battery 的实现细节、排错线索、验证覆盖和已知限制，供后续维护和修改代码时参考。面向使用者的简短说明见根目录 [`README.md`](../README.md)；更早的详细说明保留在 [`README.md.old`](../README.md.old)。如果文档与代码不一致，以代码和单元测试为准。

- 当前版本：`1.0.0`
- 程序形态：单个便携 exe，纯通知区域应用，没有普通应用窗口，不显示任务栏运行图标
- 支持设备：USB 有线或 2.4 GHz 接收器连接的雷蛇鼠标（VID `0x1532`），只显示第一只检测到的雷蛇鼠标
- 运行环境：Windows 10/11；release 默认请求管理员权限，按 `PerMonitorV2` 处理 DPI
- 界面语言：简体中文，全部编译进可执行文件，无语言文件

## 功能边界与用户可见行为

- 托盘只显示一个图标，代表当前主雷蛇鼠标；图标为带柔和亮部的圆角鼠标轮廓，颜色随电量变化；悬停时显示 Explorer 标准系统 tooltip **`Battery`**（不随设备品牌变化，程序不自绘气泡）。图标注册时 `szTip` 固定为 `Battery`，同时作为无障碍（UIA）名称。
- 左键单击托盘图标打开一张不抢焦点的小卡片，显示：
  - 绿色/灰色连接圆点
  - 设备名称
  - 电量条
  - 连接时的精确电量百分比
  - **自启**（自动启动开关）、**刷新**（立即刷新电量）、**退出** 三个按钮
- 点击卡片外部、再次点击托盘图标或设备被移除时关闭卡片。
- 电量颜色固定分档：绿色 ≥ 50%，紫色 30%–49%，橙色 15%–29%，红色 < 15%；未连接或电量未知时为灰色。卡片和托盘图标共用同一套阈值。
- 断开/休眠时：托盘图标变灰；卡片圆点变灰、电量条变灰、百分比隐藏且不显示额外文字；“刷新”仍可使用。即使没有连接设备，托盘图标也一直存在。
- 刷新节奏固定：每 60 秒一次；设备连接/移除后等待 1.5 秒；系统从睡眠恢复后等待 5 秒。等待期间的刷新请求会合并成一次读取。
- 只显示第一只检测到的雷蛇鼠标：在第一只鼠标的接收器或线缆真正断开之前，其他雷蛇鼠标不会替换它；接收器仍在、鼠标休眠或关机时仍保持第一只设备的选中状态。下一次刷新时才可能切换到下一只。
- 自启动默认关闭。在卡片中点击 **自启** 会创建名为 `Battery` 的 Windows 任务计划程序任务（最高权限，登录触发），之后登录时自动提权启动，不再弹出 UAC；再次点击删除该任务。
- 不提供：任务栏内嵌电量条、历史记录、统计、仪表盘、电量提醒、DPI 控制、CPU/GPU/内存/网络/温度监控、更新检查、按设备设置、语言菜单、充电动画。刷新间隔和低电量阈值均固定。
- 不安装文件、不写卸载项、没有配置模式；唯一的可选用户级持久状态是任务计划程序中的 `Battery` 自启动任务。通知区域图标的固定/隐藏由 Windows 管理。

## 目录结构与模块职责

| 路径 | 说明 |
| --- | --- |
| `src/main.rs` | 程序入口、`App` 状态机、托盘图标绘制与对账（启用 Explorer 标准 `Battery` tooltip：`NOTIFYICON_VERSION_4` + `NIF_TIP | NIF_SHOWTIP`）、电量卡片渲染/布局/交互、轮询与自启的 UI 线程调度、窗口过程、消息循环及 41 个单元测试 |
| `src/lib.rs` | 库入口（`battery`），导出 `device`、`platform`，并重导出 `DeviceStatus` 和 `logging` |
| `src/device.rs` | 设备模型、HID 缓存、缺失设备判定、鼠标品牌提取与回退；内联 `mod hid`（Win32 HID 枚举与 feature report）和 `mod razer`（雷蛇协议、TID 缓存、鼠标过滤）；27 个单元测试 |
| `src/platform.rs` | 内联 `mod logging`（文件日志）、`mod util`、`mod autostart`（任务计划程序）、`mod ui`（颜色、异步轮询、exe 路径与自启辅助）、`mod window_results`（窗口消息票据结果投递）；12 个单元测试 |
| `build.rs` | 读取图标和 manifest 模板，生成 `.rc` 并嵌入图标、清单和版本资源；两个资源改动都会触发重新构建 |
| `.cargo/config.toml` | MSVC 目标静态链接 CRT（`+crt-static`，不依赖 VCRUNTIME140.dll）；crates.io 使用 `rsproxy` 镜像 |
| `assets/battery.ico` | exe 应用图标，由 `build.rs` 嵌入 |
| `assets/battery.exe.manifest` | 独立 manifest 模板；构建时替换执行级别和程序集版本后嵌入 exe |
| `assets/preview.png` | 界面截图（324×162）：80% 绿色电量卡片与任务栏通知区域 |
| `assets/states.png` | 状态示意图（1520×768）：托盘五种图标状态（绿/紫/橙/红/灰）及卡片已连接/已断开对比 |
| `assets/技术说明.md` | 本文档 |
| `README.md` / `README.md.old` | 当前简短用户说明 / 历史详细说明；均不参与构建 |

## 启动、单实例与窗口模型

- `main` 开头先调用 `SetProcessDpiAwarenessContext(PER_MONITOR_AWARE_V2)`，然后创建命名互斥量 `Battery.Taskbar.Single`。
  - 互斥量在日志初始化**之前**获取，避免第二个实例初始化日志时轮转或截断主实例正在写的 `Battery.log`。
  - 若返回 `ERROR_ALREADY_EXISTS`，第二个实例直接以成功退出码退出；Battery 不像 Legion 那样通过命名事件唤出已运行实例的卡片。
  - 若创建互斥量失败，先初始化日志并记录错误，再以失败退出码退出。
- 初始化日志后记录版本、是否已提权、exe 路径。
- 注册两个窗口类：隐藏主窗口 `Battery.Tray.Main` 和卡片窗口 `Battery.Tray.Card`。
  - 主窗口：`WS_POPUP | WS_EX_TOOLWINDOW`，不可见、不进任务栏和 Alt+Tab，负责接收托盘回调、设备/电源广播、定时器与后台结果消息。
  - 卡片窗口：`WS_POPUP | WS_EX_LAYERED | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW | WS_EX_TOPMOST`，初始 1×1，不抢焦点、不激活。
  - 不创建悬停提示窗口；没有 `Battery.Tray.Tooltip` 窗口类。
- 启动顺序：`window_results::open(main)` → 启动一次自启状态后台查询 → 注册 `TaskbarCreated` 广播 → 调用 `ChangeWindowMessageFilterEx` 放行 `WM_TRAY` 和 `TaskbarCreated` → 注册 HID 设备通知（`RegisterDeviceNotificationW`，HID GUID）→ 设置 60 秒轮询定时器 → 先同步一次托盘（此时无设备，灰色图标）→ 启动首次 `rescan=true` 设备轮询 → 进入消息循环。
- **UIPI 注意点**：release 以管理员权限运行，而 Explorer 是中等完整性进程；不放行 `WM_TRAY` 和 `TaskbarCreated` 会导致提权后的窗口收不到托盘点击和 Explorer 重启广播。托盘图标使用 `NOTIFYICON_VERSION_4`（见下文“托盘悬停提示”）：`WM_TRAY` 在 `LOWORD(lParam)` 中报告事件，只处理 `WM_LBUTTONUP`（开关卡片）；`NIN_POPUPOPEN` / `NIN_POPUPCLOSE` 等悬停事件直接忽略（标准 tooltip 由 Explorer 绘制）；没有右键菜单。
- 消息循环使用 `GetMessageW`：返回 0 正常退出，返回 -1 视为队列错误，记录日志并以失败退出，避免满 CPU 空转。
- **重入保护**：`App` 放在线程局部 `RefCell<Option<App>>` 中，窗口过程通过 `with_app` 借用。Win32 嵌套调用可能让消息在借用期间重入：
  - `main_proc` 对状态类消息（后台结果、托盘点击、定时器、关闭，以及设备/电源/显示/设置广播和 `TaskbarCreated`）调用 `deferred_main_lparam` 后重新 `PostMessage`；携带指针的广播重投时 `lParam` 清零，因为处理逻辑只用 `wParam`。
  - `card_proc` 对鼠标移动/按下/抬起等消息重新投递，避免丢失点击。
- 退出流程：卡片“退出” → 隐藏卡片、删除托盘图标 → `PostMessage(main, WM_CLOSE)` → `WM_DESTROY` 中 `shutdown()`、`window_results::close`、`PostQuitMessage(0)` → 消息循环结束后释放 `App` 中 GDI 资源并记录 `Battery exited`。不直接 `ExitProcess`，以便正常清理托盘和句柄。

## 设备发现：HID 缓存与雷蛇协议

### 设备状态与主设备选择

- `DeviceStatus` 字段：`key`（跨轮询稳定标识）、`name`、`brand`（HID 厂商字符串，供托盘图标无障碍名称使用；空时由 `mouse_brand` 或托盘回退）、`percent`（0..=100，未知为 -1）、`connected`、`grace_sec`、`hw: Option<(vid, pid)>`（读取所经过的接收器/线缆 USB 产品）。
- 雷蛇设备的 `key` 为 `razer:<PID 四位十六进制>`，`grace_sec=120`。
- `App` 维护 `devices: BTreeMap<key, Tracked>`、发现顺序 `order` 和当前 `active`：
  - `refresh_active()` 只有在当前 `active` 已从 `devices` 删除时才清空；清空后取 `order.first()`。
  - 当前设备仅休眠/断开（接收器仍在）时不会切换；只有接收器/线缆真正从 HID 枚举中消失并删除条目后，下一次才会选择下一只雷蛇鼠标。
  - 所有检测到的雷蛇产品仍会被轮询并记录，只是界面始终显示 `active` 对应的一只。
- 无任何设备时，托盘点击只记录日志、不弹卡片；卡片无法打开。
- 卡片打开期间若其设备条目被删除（硬件移除），`on_result` 会主动隐藏卡片。
- `PollContext` 用 `claimed: BTreeSet<(vid, pid)>` 保证每个产品只由一个驱动处理；`publish_device` 按设备名去重（同一设备的线缆和接收器可能同时出现）：已存在断开的占位条目而新读数连接时，更新 `connected`、`percent`，并在在线条目的 `brand` 非空时一并更新 `brand`，保留先出现的设备身份；随后 `claim(vid,pid)`。

### HID 枚举与缓存

- 静态缓存 `HID_CACHE` 保存 `at`、`stale`、排序后的雷蛇接口路径列表 `paths` 和 `HidColl` 列表；`RESCAN_AFTER = 10 分钟`。
- 普通 60 秒轮询只读取电量并复用列表；以下情况会重新枚举：启动、手动“刷新”、路径快照变化、缓存被标为 `stale`、距上次枚举超过 10 分钟。枚举只针对雷蛇 VID `0x1532`。
- `hid_collections(rescan)` 流程：
  1. 先用 SetupAPI 获取当前雷蛇接口路径快照（`interface_paths(Some(0x1532))`，只查询不打开设备，最多重试 3 次，路径排序，保留无法解析 VID 的路径）。这样其他品牌/类型 HID 变化不会使雷蛇缓存失效，同时避免唤醒/重连时打开系统上所有 HID 设备。
  2. 命中条件：`!rescan && !stale && age < 10 分钟 && 路径列表完全相同`，命中时记录 `HID cache hit` 并返回克隆列表。
  3. 未命中时释放缓存锁再枚举（`enum_hid(Some(0x1532))`），枚举前按路径中的 VID 跳过非雷蛇接口；缓存锁只在检查/提交结果时持有，避免卡死的打开操作阻塞 UI 或其他轮询。
- **枚举结果的一致性保护**：
  - 用原子计数 `HID_ENUM_ATTEMPT` 和 `HID_ENUM_COMMITTED` 排序并发/迟到的枚举；`commit_hid_enumeration` 拒绝被更新尝试取代的旧结果，防止卡住的旧 worker 覆盖新结果；但若更新的尝试失败且尚无任何已提交的可信尝试，较旧的“可信结果”（路径列表和集合都成功返回）仍可填充缓存。
  - 路径列表拿不到或枚举失败：保留旧缓存并标记 `stale=true`，下次重试；空路径列表 + 空集合是确认设备真的不存在，会清空缓存。
  - 非空路径列表却得到空/部分集合视为瞬时失败：仍存在但这次没枚举到的旧集合会被复用以避免设备闪没，同时标记 `stale=true` 让下次快速重试；存在未解析到的雷蛇路径但无旧集合可复用时也标 `stale=true`。
  - 枚举时单个接口打开/属性/预解析数据/能力查询失败会跳过该集合（不缓存 `feature_len=0` 的坏条目），由上述部分枚举逻辑置 stale 并重试。
- `HidColl` 保存路径、产品字符串、厂商字符串（`manufacturer`，即鼠标品牌）、VID/PID、usage page/usage id、`FeatureReportByteLength`。打开 HID 接口使用 `CreateFileW` 的**零访问权限**（`dwDesiredAccess=0`，共享读写，`OPEN_EXISTING`），对 Windows 独占持有的鼠标/键盘也可用；枚举时顺便通过 `HidD_GetProductString` / `HidD_GetManufacturerString` 读取产品字符串和厂商字符串后关闭句柄。
- `mouse_brand(manufacturer, vid)`：优先使用 HID 厂商字符串（去除首尾空白）；为空或不可用时仅对雷蛇 VID `0x1532` 回退 `Razer`，其他 VID 返回空字符串。本机 Razer Viper V3 HyperSpeed 的 `HidD_GetManufacturerString` 返回精确的 `Razer`（产品字符串为 `Razer Viper V3 HyperSpeed`；PnP 节点上的 `Razer Inc` / `Microsoft` 不参与品牌判断）。
- `HidDev::open_feature_only` 同样零访问打开；`get_feature`/`set_feature` 按 `feat_len` 分配缓冲区。`get_feature(report_id=0)` 把 `out[0]` 设为 report ID。

### 雷蛇 90 字节 feature report 协议

- 仅处理 `VID=0x1532` 且 `feature_len == 91`（1 字节 report ID + 90 字节报告）的集合；参考 OpenRazer 协议。
- 报告布局（`r = resp[1..]`）：
  - `r[0]` status；`r[1]` transaction id；`r[2..3]` remaining packets；`r[4]` protocol type；`r[5]` data size；`r[6]` command class；`r[7]` command id；`r[8..87]` 参数区；`r[88]` CRC（`r[2..88]` 逐字节 XOR）；`r[89]` 保留。
  - 发送缓冲区共 91 字节，首字节 report ID 为 0；`args` 最多拷贝 80 字节到 `r[8..]`。
- 事务 `command_args`：
  - 最多尝试 8 次。首次发送后等待 15ms；之后每次等待 40ms 并读取应答。
  - 校验应答 `get_feature(0)` 长度 ≥ 91，且 `r[1..7]` 对应字段（TID、remaining=0、protocol=0、size、class、id）和 `r[88]` CRC 全部匹配；不匹配时继续重试（Synapse 等软件共享同一邮箱，可能读到别人的应答）。
  - 状态处理：`0x01` busy → 不再重发，只继续轮询应答；`0x02` → 成功，返回 `r[8..88]`；`0x04` → `Offline`（立即返回，不对同一 TID 重试，避免休眠鼠标每次刷新耗时约 1.6 秒）；`0x03`/`0x05` → `Unsupported`；其他值继续尝试。
- 电量命令：class `0x07`、id `0x80`、size `0x02`；成功时 `percent = clamp100(args[1] * 100 / 255)`，**向下取整**（原始 254 得 99%，不是 100%）。协议注释还记录了充电查询 class `0x07` id `0x84`（`args[1]==1`），但当前代码不使用，也没有充电动画。
- **TID（transaction ID）缓存**：
  - 候选顺序 `TIDS = [0x1F, 0x3F, 0xFF, 0x08, 0x9F]`；命中过的 TID 按 HID 路径缓存，后续先试缓存值，再按原顺序试其余值（不重复）。
  - `try_tids` 依次尝试；全部失败时只要有一个返回过 `Offline` 就汇总为 `Offline`，否则 `NoReply`；同时保留每个 TID 的尝试结果用于日志。
  - 成功才更新缓存；`Offline` 不会删除缓存条目（接收器仍在、鼠标休眠时路径不变，下次仍优先试旧 TID）。
  - 缓存按路径保存：某路径从枚举结果消失后保留 `10 分钟`（覆盖同 USB 口拔插/短时枚举缺失），超时清除；换 USB 口导致路径变化时新路径冷启动。条目上限 `64`，超限时优先淘汰已消失最久的路径，再淘汰任意旧条目（保护刚记住的路径）。

### 鼠标识别与轮询流程

- `razer::poll`：
  1. 先用本轮集合路径调用 `TidCache::retain_present` 清理/标记缓存。
  2. 对 `ctx.products(0x1532)` 中每个未认领的 `(vid,pid)` 遍历其 `feat_len()==91` 集合。
  3. 用 `clean_name` 去掉常见后缀（` Dongle`、` (Wired)`、` (Wireless)`、` Wireless Receiver`、` Receiver`、` HyperSpeed Dongle`），空名回退 `Razer mouse`。
  4. `is_mouse` 过滤非鼠标设备：先排除已知键盘 PID 列表（16 个）和名称包含 `keyboard`/`blackwidow`/`huntsman`/`ornata`/`deathstalker`/`keypad` 的设备；若同 VID/PID 集合中存在 usage page `0x01` / usage `0x02`（鼠标）则接受；否则名称需包含 `mouse` 或已知系列名（`viper`、`deathadder`、`basilisk`、`naga`、`mamba`、`orochi`、`lancehead`、`abyssus`、`krait`、`cobra`、`harpoon`、`atheris`）。
  5. 只打开通过过滤的集合，用集合的 `manufacturer` 经 `mouse_brand(&c.manufacturer, vid)` 得到 `brand`，尝试 TID 和电量命令；成功则发布带品牌的在线设备并更新 TID 缓存，记录读取日志；同一产品找到第一个在线读数后 `break`。
  6. 若某产品所有集合都只返回 `Offline`，在尝试完所有集合后发布一个离线占位条目（`connected=false`、`percent=-1`、带 `brand`、`grace_sec=120`）；若之后又找到在线集合，在线结果优先并清除离线占位。
  7. 打开失败、协议失败、离线都会写日志，包含设备名、PID、TID 尝试列表和路径，便于排查接收器/鼠标状态。

### 设备缺失、休眠与硬件移除

- `missing_device(hw, hw_present, grace_sec, age_sec, min_grace_sec)` 判定：
  - `hw` 为空或硬件不在最新 HID 枚举缓存中 → `Remove`（接收器/线缆已拔除，不等于鼠标休眠）。
  - `grace_sec > 0 && age_sec < grace_sec` → `Asleep`（接收器仍在，鼠标休眠/关机：保留设备条目，界面变灰）。
  - 否则 `age_sec < min_grace_sec`（当前调用为 `150` 秒）→ `Keep`（偶发一次未应答先保持原值）。
  - 否则 `Remove`。
- `on_result` 中对未在本轮 `fresh` 出现的已跟踪设备：先看 `hid_device_present`（其 `hw` 是否仍在 HID 缓存）；硬件不在就真正从 `devices/order` 删除，这是唯一允许主设备切换和隐藏对应卡片的路径。硬件仍在则调用 `missing_device`，`Asleep` 或 `Remove` 都会把条目置为 `connected=false`、`percent=-1`（保留条目并显示灰色，不会删除）；`Keep` 保持原状态。日志区分 `device removed (hardware gone)` 与 `device marked disconnected/asleep`。
- `fresh` 条目若 `!connected && hw.is_none()` 会被立即遗忘；状态变化会记录 `device added/updated/forgotten` 日志。

## 轮询调度、重试与超时

### 异步 worker 与结果投递

- 所有阻塞操作（设备轮询、自启查询、自启创建/删除）都放到后台线程，UI 线程只处理消息；所有 `catch_unwind` 包住 worker 主体，panic 转成失败结果并记录日志，不拖垮托盘进程。
- `platform::window_results` 为每个窗口维护带 generation 的收件箱（`BTreeMap<ticket, (msg, Box<dyn Any+Send>)>`）：
  - 后台线程只通过 `PostMessageW(msg, WPARAM(ticket), 0)` 通知 UI，不往 `lParam` 塞指针或在锁外共享结果。
  - 入队和 `PostMessage` 在同一把锁内完成；投递失败立即移除待取项；窗口关闭时丢弃全部待取并让旧目标失效，迟到结果无法再投递。
  - `take::<T>(hwnd, msg, ticket)` 校验窗口、消息类型、`ticket` 和 payload 类型，且只能取一次。
- 轮询 worker 最多同时存在 `MAX_ACTIVE_POLL_WORKERS = 4` 个（原子计数 + RAII guard）；卡死的旧 worker 仍阻塞内核 I/O 时，后续超时不会无限创建新线程/句柄。达到上限时 `poll_async` 返回 false，UI 记录日志并走轮询重试退避。
- 每次轮询递增 `poll_generation`；看门狗释放旧代后，`on_result` 只接受当前代结果，过期结果只记录 `ignoring stale poll result`。

### 定时器与消息

| 消息/定时器 | 值 | 作用 |
| --- | --- | --- |
| `WM_TRAY` | `WM_APP + 1` | 托盘回调（v4 事件在 `LOWORD(lParam)`：只处理 `WM_LBUTTONUP` 开关卡片；`NIN_POPUPOPEN` / `NIN_POPUPCLOSE` 等悬停事件被忽略，标准 `Battery` tooltip 由 Explorer 绘制） |
| `WM_POLL_DONE` / `WM_AUTOSTART_DONE` / `WM_AUTOSTART_SET_DONE` | `WM_APP + 2/3/5` | worker 结果票据 |
| `WM_DISMISS_CARD` | `WM_APP + 4` | 鼠标钩子请求关闭卡片 |
| `TIMER_POLL` | 1 | 60 秒周期安全网：检查各看门狗并发起一次非强制 rescan 轮询（该定时器本身不 Kill） |
| `TIMER_DEVCHANGE` | 2 | 设备变化/恢复的延迟合并轮询（触发时 Kill） |
| `TIMER_POLL_RETRY` | 4 | 轮询失败/超时后的退避重试 |
| `TIMER_SWITCH_ANIM` | 5 | 自启开关切换动画帧（16ms，单次） |
| `TIMER_HID_RETRY` | 6 | 物理 HID 变化后的快速重试（1 秒，单次） |
| `TIMER_POLL_WATCHDOG` / `TIMER_AUTOSTART_QUERY_WATCHDOG` / `TIMER_AUTOSTART_SET_WATCHDOG` | 7/8/9 | 在途轮询/自启查询/自启设置的 30 秒或 45 秒超时看门狗 |
| `TIMER_TRAY_RETRY` | 10 | 托盘图标更新失败后的退避重试 |

`arm_one_shot` 统一调用 `SetTimer` 并记录失败日志；除 `TIMER_POLL` 外各处理分支触发时都会 `KillTimer`。看门狗 timer 可能提前送达：`watchdog_poll(rearm=true)` 等函数会在尚未到期时按剩余时间重新武装，而不是提前释放 worker；若 `SetTimer` 失败，调用方立即清理状态并走即时轮询/重试，绝不会把 `polling` 永久锁住。

### 设备变化、恢复与合并

- `WM_DEVICECHANGE` 只响应影响 HID 的 `DBT_DEVNODES_CHANGED (0x0007)`、`DBT_DEVICEARRIVAL (0x8000)`、`DBT_DEVICEREMOVECOMPLETE (0x8004)`；其他音量/介质通知被忽略。
  - 设置 `settle_pending=true`、`device_change_pending=true`，清零 `hid_retry_attempts` 并取消 `TIMER_HID_RETRY`。
  - 延迟 `DEVCHANGE_SETTLE_MS = 1500ms`；若处于 `resume_pending` 则延迟 `RESUME_SETTLE_MS = 5000ms` 并重新计时（从最近一次设备消息延长 5 秒）。
  - 定时器创建失败时清除 settle/resume 状态并立即轮询，避免后续请求永远排队。
- `WM_POWERBROADCAST` 的 `PBT_APMRESUMEAUTOMATIC (0x0012)` / `PBT_APMRESUMESUSPEND (0x0007)`：
  - 将两次恢复通知及随后的设备变化通知合并到一个 5000ms 的 `TIMER_DEVCHANGE`；`resume_pending=true` 使后续设备消息仍按 5 秒延长窗口。
  - 同样置 `device_change_pending=true`、清零 `hid_retry_attempts`（把恢复当作物理变化，缺失接收器随后可走快速重试预算）。
- 合并规则（`take_poll_request`）：若 `settle_pending` 或 `polling` 为真，新请求只置 `pending_poll=true` 并 `pending_rescan |= rescan`，不启动 worker；否则取 `rescan || pending_rescan || !scanned` 作为本轮是否强制重枚举，然后清空 pending。手动“刷新”的 `pending_rescan` 在合并/等待期间不会丢失，不会被降级成仅读电量。
- `TIMER_DEVCHANGE` 触发时清除 `settle_pending/resume_pending` 并 `start_poll(false)`（是否真正重枚举由 HID 路径/缓存规则决定；之前排队的手动 rescan 会被保留）。
- `TIMER_POLL` 每 60 秒检查看门狗后调用 `start_poll(false)`；普通周期读取复用 HID 缓存路径快照，但路径变化或超过 10 分钟会触发重新枚举。

### 失败重试、HID 快速重试与看门狗

- **轮询失败退避**：worker 启动失败、worker panic（结果 `None`）、看门狗超时都会保留旧状态、设置 `pending_poll=true`（超时/panic 同时 `pending_rescan=true`）并安排 `TIMER_POLL_RETRY`：
  - 延迟 `(POLL_RETRY_MIN_MS=5000 << min(attempts, 4)).min(POLL_RETRY_MAX_MS=60000)`，即 5s、10s、20s、40s、60s 封顶；`poll_retry_attempts` 在成功结果时清零。
  - `TIMER_POLL_RETRY` 触发后 Kill 并 `start_poll(false)`（`take_poll_request` 会带出 pending rescan）。
  - `POLL_STUCK_AFTER = 30s`：`start_poll` 成功后武装一次性 `TIMER_POLL_WATCHDOG`；到期后若已超过 30 秒则释放 `polling`、递增 generation、设置 pending 并安排退避，让迟到 worker 结果被 generation 校验丢弃。
- **物理变化后的 HID 快速重试**：`evaluate_device_change_after_poll` 仅在 `device_change_pending && !settle_pending && 本轮没有新排队轮询` 时评估；若当前没有任何 `connected` 设备或 HID 缓存仍 `stale`，且 `hid_retry_attempts < HID_RETRY_MAX=6`，则递增并安排 1 秒后的 `TIMER_HID_RETRY`（最多 6 次，覆盖接收器先枚举、鼠标稍后才应答的慢 HID 栈）。达到上限或状态正常时清除 `device_change_pending` 与计数。在 settle 窗口内返回的轮询或已有新轮询排队时不得消费重试次数，由更新的一轮评估。
- **手动“刷新”**：`card_click(Refresh)` 清除挂起的自启点击，调用 `start_poll(true)` 强制重新枚举 Razer HID（可使新接入型号的产品名刷新），并保留卡片打开。
- 轮询完成后更新设备表、`refresh_active`、必要时隐藏卡片、处理 pending 轮询（`start_poll(false)`）、评估 HID 重试、`sync_tray()`、`refresh_card()`；若存在 pending 请求会先发起下一轮再评估当前轮。

## 托盘图标

### 图标绘制

- 文件：`src/main.rs` 的 `tray_icon_pixels` / `make_tray_icon` / `icon_mask_bits`，颜色函数 `level_color_for` / `tray_band`。
- 图形为带柔和亮部的圆角鼠标轮廓，使用归一化坐标绘制（画布比例 160:224，SDF 圆角矩形主体 `(48,16)-(208,240) r=58`、内壁 `(64,32)-(192,224) r=44`、滚轮 `(120.5,60)-(135.5,116) r=7.5`），每像素 16×16 超采样；在 2 倍源图上相当于比 1× 源图更高的采样密度，Explorer 拖拽放大预览更平滑。
- 填充：主体内部先铺不透明、同色系的极浅竖向晕染（顶部略亮、底部略深，参数 `top=tint-8`、`bottom=tint+14`，限制 8..60），避免任务栏或背后窗口透出白块/黑字线；再叠加中心 `(128,102)`、半径约 80/105 的柔和径向高光（最高增加 16% 白色）。内壁和滚轮使用档位颜色；连接时 `alpha=255`，断开/未知时 `alpha=175` 并改用灰色。
- 档位与阈值：

| 状态 | 条件 | 托盘/卡片颜色 | `tray_band` |
| --- | --- | --- | --- |
| 绿色 | `connected && percent >= 50` | `rgb(46,125,50)` | 4 |
| 紫色 | `30 <= percent < 50` | `rgb(123,31,162)` | 3 |
| 橙色 | `15 <= percent < 30` | `rgb(239,108,0)` | 2 |
| 红色 | `0 <= percent < 15` | `rgb(198,40,40)` | 1 |
| 灰色 | 未连接或 `percent < 0` | `rgb(120,120,120)` | 0 |

  常量：`ORANGE_LEVEL=15`、`PURPLE_LEVEL=30`、`GREEN_LEVEL=50`。卡片中连接圆点为 `rgb(46,125,50)`，断开圆点为 `rgb(128,128,128)`；卡片文字主色 `rgb(70,70,70)`、次要色 `rgb(96,96,96)`。
- 托盘源尺寸：`tray_icon_size` 先根据托盘图标中心点取 DPI（`GetDpiForWindow(WindowFromPoint)`，回退 `GetDpiForMonitor`，再回退系统 DPI），取 `GetSystemMetricsForDpi(SM_CXSMICON, dpi).clamp(16, 64)`；再经 `tray_render_size(icon_size) = (icon_size * 2).clamp(32, 128)` 得到 2 倍源尺寸（例如 16→32、20→40、24→48、32→64、96→128）。Explorer 自己会缩小到通知区域尺寸，2 倍源图用于溢出区拖拽放大预览不出现锯齿。
- HICON 创建：`tray_icon_pixels` 生成 32 位 BGRA（alpha 在高 8 位）直通 alpha 像素，复制到 top-down 32bpp `CreateDIBSection`；`icon_mask_bits` 按 `alpha == 0` 生成 1bpp 单色掩码。**掩码行跨度必须按 WORD 对齐**：`stride = size.div_ceil(16) * 2` 字节，最左像素占字节高位 `0x80 >> (x % 8)`；不能按 DWORD 对齐，否则 40/48px（125%/150% DPI 常见尺寸）会逐行错位。`CreateIconIndirect` 后清理 DIB/掩码/DC；`delete_gdi_object` / `delete_gdi_dc` 先用 `GetObjectType` 确认句柄类型再删除，避免旧句柄或已删除句柄触发 GDI 异常。
- `sync_tray_pass` 计算 `TrayKey { band, connected, size: render_size }`。仅当 `band`、连接状态或源尺寸变化时才重建图标，同档位内百分比 80%→79% 不会重建；设备品牌/名称不再参与托盘 key 与 `szTip`。当前没有设备时使用 `(-1, false)` 生成灰色图标，托盘图标始终存在。

### 托盘对账、失败回滚与生命周期

- `NOTIFYICONDATAW`：`hWnd=main`、`uID=1`、`uFlags=NIF_MESSAGE | NIF_ICON | NIF_TIP | NIF_SHOWTIP`、`uCallbackMessage=WM_TRAY`、`hIcon=tray_icon`、`szTip=tip_field("Battery")`；`tip_field` 将 UTF-8 文本编码为 UTF-16，最多 127 个代码单元，其余补 0 并以 NUL 结尾（`NOTIFYICONDATAW::szTip` 容量 128）。`NIF_SHOWTIP` 启用 Explorer 标准悬停提示（显示 `Battery`），`NIF_TIP` 同时作为无障碍（UIA）图标名称；程序不自绘提示框。图标添加后会调用 `NIM_SETVERSION` 设置为 `NOTIFYICON_VERSION_4`（`set_tray_version`）。
- `reconcile_tray(present, changed, notify)` 决策：
  1. `present && !changed`：直接视作已接受，不调用 Shell，避免每分钟构造大结构体。
  2. 已存在且需要更新：先 `NIM_MODIFY`；成功即返回。
  3. 否则尝试 `NIM_ADD`；成功则标记 `readded=true`。
  4. 若 Add 失败，再尝试一次 `NIM_MODIFY`（`TaskbarCreated` 重放时旧图标可能仍注册，Modify 可恢复）；仍失败才保留 `present` 原值、标记未更新。
  - 目的：失败的 Modify 不代表图标真被移除（Explorer 可能正忙）；不能因 Add 失败就把 `tray_added` 永久锁为 false。
- 图标句柄替换：当 `band` / `connected` / `size` 变化（或当前图标为空）时先生成新 HICON。若 Shell 接受（Modify/Add）才销毁旧图标、写入新 `TrayKey` 并取消重试计时。若 Shell 更新失败，则恢复旧图标、销毁新图标并保留旧 `TrayKey`，不销毁可能仍被通知区域使用的句柄；即使 Shell 操作失败也不重建位图，重试只重试 Shell 调用。失败时按 `tray_retry_delay_ms(attempts) = (2000 << min(attempts,4)).min(30000)` 退避（2s、4s、8s、16s、30s 封顶），由 `TIMER_TRAY_RETRY` 调用 `sync_tray`；成功后记录 `tray icon update recovered after N retries` 并取消定时器。HICON 创建本身失败也走同一退避。
- 缓存托盘矩形 `tray_rect`：通过 `Shell_NotifyIconGetRect`（`NOTIFYICONIDENTIFIER { main, uID=1 }`）查询，有效矩形会设置 `tray_added=true`，可用作 Shell 仍持有该图标的证据；卡片打开时查询失败只记录警告。首次 Add 或重试 Add 成功会使矩形缓存失效，`sync_tray` 立刻查一次，若拿到矩形会再跑一轮 `sync_tray`，使图标按真实托盘所在显示器 DPI 刷新。
- `TaskbarCreated` 广播：记录日志 → `tray_added=false`、清空 `tray_rect`、隐藏卡片 → `sync_tray()`；由于先 Modify 后 Add，即使在 DPI 变更后旧图标仍在也能恢复；重新 Add 后会再次调用 `NIM_SETVERSION`。
- `WM_SETTINGCHANGE` / `WM_DISPLAYCHANGE`：调用 `on_layout_change()`：清空 `tray_rect` → `sync_tray()`（必要时按新 DPI 重建）→ 若卡片打开则 `reanchor_card()`。
- `remove_tray()`：无论 `tray_added` 是否为真都发送 `NIM_DELETE`（避免瞬时失败或 `TaskbarCreated` 重放留下幽灵图标），销毁 HICON、清空 key/rect 并取消重试定时器。首次 Add 的图标位置、大小和 `TrayKey` 变化触发点见 `sync_tray`；日常轮询结果只在状态改变时重建图标。

### 托盘悬停提示（Explorer 标准 `Battery` 提示）

- **注册选项**：`tray_data` 设置 `NIF_MESSAGE | NIF_ICON | NIF_TIP | NIF_SHOWTIP`；每次 `NIM_ADD` 后调用 `NIM_SETVERSION` 设置为 `NOTIFYICON_VERSION_4`。`szTip` 固定为 `Battery`（`tip_field(TRAY_NAME)`），`NIF_TIP` 作为无障碍（UIA）名称、`NIF_SHOWTIP` 启用 Explorer 标准悬停提示；不再随当前主鼠标品牌变化，也不再发送仅品牌变化的 `NIM_MODIFY`。
- **行为**：鼠标停在托盘图标上时由 Explorer 绘制标准 XAML 提示气泡，内容为 `Battery`。Explorer 仍会发送 `NIN_POPUPOPEN`（0x406）/ `NIN_POPUPCLOSE`（0x407），但 `WM_TRAY` 只处理 `WM_LBUTTONUP`，直接忽略这些悬停事件。程序不创建 `Battery.Tray.Tooltip` 窗口类或分层提示窗口，也不自绘任何气泡。
- **边界**：这是对 Battery 自己的托盘图标启用系统标准提示，不影响其他应用。`NIM_SETVERSION` 失败时记录 WARN。
- **历史**：2026-12-25 曾先后实现并部署过自绘居中气泡（`Battery.Tray.Tooltip`、`show_tooltip`/`hide_tooltip`、`TooltipLayout` 与 `tooltip_origin`）以及禁用标准提示方案，随后按新需求整体移除/替换；相关历史验证记录保留在下方“单元测试与验证覆盖”。

## 电量卡片

### 打开、锚点、DPI 与定位

- 托盘左键 `toggle_card`：卡片已显示则隐藏；没有 `<active_key>` 时只记录日志并返回；否则把 `card_key` 固定为当前活动设备，重置签名，刷新托盘矩形，然后**冻结**本次会话的锚点和缩放：
  - `CardAnchor` 保存 `center2 = left + right`（图标水平中心两倍，避免半像素损失）、`top`、`bottom`；优先来自有效 `tray_rect`，拿不到矩形时退回当前鼠标位置 `CardAnchor::from_point(cursor)`。
  - 缩放 `scale = dpi_at_point(anchor.point()) / 96.0`，优先 `GetDpiForWindow(WindowFromPoint)`，回退 `GetDpiForMonitor(MDT_EFFECTIVE_DPI)`，最后系统 DPI；进程声明 Per-Monitor-V2，因此托盘在其他显示器时卡片按该显示器 DPI 绘制。
  - `ensure_fonts(scale)` 在缩放变化时重建字体并清空文字掩码缓存。
  - 打开时调用 `request_autostart_refresh()` 查询自启状态，然后渲染。
- 卡片位置由 `card_origin(center2, anchor_top, anchor_bottom, w, h, scale)` 计算：
  - `gap = round(8 * scale)`；默认放图标正上方：`x = round((center2 - w) / 2)`，`y = anchor_top - h - gap`。
  - 用图标水平中心、`anchor_top` 所在显示器的工作区（`MonitorFromPoint` + `GetMonitorInfoW.rcWork`）判断：若上方放不下（`y < rcWork.top + pad`），翻转到图标下方 `y = anchor_bottom + gap`（例如顶部任务栏）。
  - `pad = round(8 * scale)`；`x` 夹取到 `[rcWork.left + pad, max(rcWork.right - w - pad, rcWork.left + pad)]`，`y` 夹取到 `[rcWork.top + pad, max(rcWork.bottom - h - pad, rcWork.top + pad)]`。
- **锚点冻结**：卡片打开期间，悬停重绘、轮询结果、自启状态变化、托盘重试和其他定时器都不会重新查询托盘矩形或移动卡片；只有真正的 `WM_SETTINGCHANGE` / `WM_DISPLAYCHANGE` 触发 `on_layout_change → reanchor_card` 才会重新解析新矩形/DPI 并 `position_card`。若 `Shell_NotifyIconGetRect` 此时仍失败，保留原锚点，不会退回鼠标位置。
- 卡片窗口已显示时，如果状态签名和缩放都没变，`render_card` 只检查窗口是否被隐藏（`IsWindowVisible`，必要时 `SW_SHOWNOACTIVATE`）并跳过整帧重绘；打开状态下设备被删除则直接 `hide_card`。

### 渲染布局与视觉

- `CardLayout::new(scale)` 将逻辑像素四舍五入缩放（`round(v * scale)`），逻辑尺寸 300×112（150% 下 450×168）：

| 字段 | 逻辑值（1×） | 说明 |
| --- | --- | --- |
| `w` / `h` | 300 / 112 | `h = btn_y + btn_h + pad` |
| `pad` | 16 | 四周边距；`name_y = pad`，底边距同样为 `pad` |
| `bar_y` / `bar_h` | 42 / 6（最小 2） | 电量条；偶数高度便于与文字墨迹共享视觉中心 |
| `line_y` | 58 | 1px 分隔线 |
| `btn_y` / `btn_h` | 68 / 28 | 三个按钮 |
| `btn_gap` / `btn_radius` / `radius` | 9 / 6 / 8 | 按钮间距、按钮圆角、面板圆角 |

  - 三个按钮等分剩余宽度（100% 下 83/83/84px，150% 下 124/124/126px，余数给第三个按钮）；单测覆盖 1.0/1.25/1.5/2.0 缩放下的外边距相等与最后一列按钮右对齐。
- 面板颜色：背景 `rgb(249,249,249)`、1px 边框 `rgb(214,214,214)`、圆角 `radius`；先画整个圆角边框，再内缩 1px 画背景。卡片内没有外阴影。
- 内容：
  - 连接圆点：直径 `round(6*scale).max(2)`，间距 `round(6*scale).max(1)`；圆点圆心为 `(pad + dot/2, name_y + name.visual_center_y())`，用 `fill_circle` 以 8×8 子采样绘制，允许小数圆心以对齐文字墨迹中心（文字墨迹中心由 `Mask::visual_center_y` 以行墨量峰值/8 为阈值取上下边界，忽略 `p`/`y` 的淡尾行）。
  - 设备名：起始 x 为 `pad + dot + dot_gap`，可用宽度 `w - 2*pad - dot - dot_gap`；`fit_mask` 用二分查找最长前缀 + `…` 适配超长名称。
  - 电量条：行内右侧在有百分比时预留 `pct_gap_x = round(8*scale)`；`bar_w = w - 2*pad - pct_w - pct_gap_x`；灰色轨道 `rgb(214,214,214)` 圆角 `bar_h/2`。仅当 `connected && percent >= 0 && percent > 0` 时画填充色，宽度 `ceil(bar_w * percent / 100)` 且至少 2px。
  - 百分比：仅 `connected && percent >= 0` 时显示；`percent_mask` 将数字和 `%` 之间插入 `max(round(scale), 1)` 像素间距；x 为 `pad + bar_w + pct_gap_x`，y 按 `percent.visual_center_y()` 对齐电量条中心。设备名/百分比颜色均使用电量档位色（见托盘颜色表）。
  - 分隔线：`y=line_y`，宽 `w-2*pad`，高 1px，颜色 `rgb(214,214,214)`。
  - 三个按钮按 `span = w - 2*pad` 等分：`base=(span - 2*gap)/3`，余数全部加到第三个“退出”按钮，从而右边缘严格对齐 `w-pad`；按钮背景默认 `rgb(238,238,238)`、悬停 `rgb(226,226,226)`、边框 `rgb(214,214,214)`，圆角 `btn_radius`，先画边框再内缩 1px 画填充。悬停状态由 `card_button_hover` 决定。
- **自启按钮**：左侧文字 `自启`；右侧是 `sw=round(22*scale)`、`sh=round(12*scale)` 的胶囊开关，距按钮右侧 `side=round(8*scale)`，垂直居中。轨道颜色在 `rgb(190,190,190)` 与 `rgb(46,125,50)` 之间按 `switch_pos (0..1)` 线性混合；旋钮半径 `max(sh/2 - round(2*scale), 1)`，水平位置从 `sx + sh/2` 到 `sx + sw - sh/2` 按 `switch_pos` 插值后取整，白色填充。文字 `自启` 可用宽度为 `sx - bx - 2*side`。
- **刷新/退出按钮**：文字分别为 `刷新`、`退出`，按 `bw - round(12*scale)` 可用宽度 `fit_mask` 后居中。
- **字体**：`Fonts::new(scale)` 创建 12px 逻辑字号、字重 400 的 `Consolas`（百分比，回退 `Cascadia Mono`）和 `Microsoft YaHei UI`（其余文字，回退 `Segoe UI`）；`make_font` 创建后实际用 `GetTextFaceW` 检查主字体是否生效，未生效则尝试回退字体。字体随 `scale` 重建，`Drop` 删除 HFONT。
- **文字掩码与缓存**：`draw_mask_parts` 在临时 DC/32bpp DIB 上用 GDI `TextOutW` 绘制黑字白底、透明背景，以 `255 - 平均 RGB` 取覆盖率并按非零包围盒裁剪；`cached_mask` 按 `(HFONT 指针, 文本)` 存在线程局部 `HashMap`，预算 `64 KiB`，超出清空；仅缓存 ≤4 KiB 的小掩码。百分比使用带 `gap` 的专门 key。`percent_mask` 对百分比数字与 `%` 之间额外留空隙。字体缩放变化时 `forget_masks` 清空缓存。

### 渲染推送与图形基础

- `Canvas` 保存 `Vec<u32>` 像素缓冲区：`fill_rrect` 用圆角覆盖率抗锯齿；`fill_circle` 8×8 超采样；`blend` 按 alpha 混合并写入预乘 BGRA（32bpp DIB 内存布局 B,G,R,A）。所有绘制在 UI 线程同步完成。
- `push_layered` 每次创建兼容 DC 和 top-down 32bpp DIB，将像素拷入后用 `UpdateLayeredWindow(..., ULW_ALPHA, AC_SRC_OVER, AC_SRC_ALPHA)` 推送到分层窗口；**先推 alpha=254，再推 alpha=255**，避免 Explorer 重绘任务栏后合成器保留空白分层窗口。随后调用 `SetWindowPos(HWND_TOPMOST, SWP_NOMOVE|SWP_NOSIZE|SWP_NOACTIVATE)` 与 `ShowWindow(SW_SHOWNOACTIVATE)`。
- `card_signature` 把设备 key/name/percent/connected、悬停按钮、`switch_pos.to_bits()`、`scale.to_bits()` 哈希；只有签名变化才重新渲染。

### 交互、开关动画与关闭

- 卡片过程 `card_proc`：
  - `WM_MOUSEACTIVATE` 返回 `MA_NOACTIVATE`，不抢焦点；`WM_ERASEBKGND` 返回 1。
  - `WM_MOUSEMOVE`：按按钮矩形更新 `card_button_hover`，变化时立即重绘；按钮上显示手型光标 `IDC_HAND`，其余 `IDC_ARROW`。`WM_SETCURSOR` 也根据当前屏幕坐标重算光标。
  - `WM_LBUTTONDOWN`：坐标在卡片外则隐藏；卡片内不处理按下状态。
  - `WM_LBUTTONUP`：卡片内命中按钮才触发 `card_click`，否则隐藏。按钮热区就是 `card_buttons` 中保存的矩形；点击标题/电量条/空白区域无动作。
  - `WM_RBUTTONDOWN`：卡片外隐藏，卡片内无动作（无右键菜单）。
- `card_click`：
  - `Autostart` → `toggle_autostart()`（见自启章节）。
  - `Refresh` → 清除待处理自启点击，`start_poll(true)` 强制重枚举 Razer HID 并读取电量；卡片保持打开。
  - `Exit` → 隐藏卡片、`remove_tray()`、`PostMessage(main, WM_CLOSE)`，走正常关闭流程。
- **外部点击关闭**：卡片打开时安装 `WH_MOUSE_LL` 低级鼠标钩子（`set_card_hook(true)`，仅在从隐藏变为可见时安装；`hide_card` 时卸载）。钩子在 `HC_ACTION` 下处理 `WM_LBUTTONDOWN`/`WM_RBUTTONDOWN`/`WM_MBUTTONDOWN`：若卡片可见且点击不在卡片屏幕矩形内、也不在托盘图标 `tray_rect` 内，就 `PostMessage(main, WM_DISMISS_CARD)`，主窗口隐藏卡片。钩子始终调用 `CallNextHookEx`，只观察不吞点击，原点击照常传给下方窗口。原因是 `WS_EX_NOACTIVATE` 弹出窗口在后台时无法可靠使用 `SetCapture`。
- **自启开关动画**：
  - `switch_target()`：若 `autostart_set` 在途，取乐观目标 `want`，否则取缓存状态 `ui::autostart_enabled()`；0.0 关闭，1.0 开启。
  - 首次同步（`switch_initialized == false`，包括每次卡片重新打开）直接把 `switch_pos` 设为目标，不播放动画，因此重新打开卡片时显示稳定对勾状态。
  - 之后目标变化时，从当前插值位置出发，在 `SWITCH_ANIM_MS=160ms` 内用 smoothstep `t*t*(3-2*t)` 缓动；`TIMER_SWITCH_ANIM` 每 `16ms` 触发一帧并重绘。卡片打开期间定时器武装失败会直接吸附到目标并停止；卡片隐藏时停止定时器并清除动画。
  - 自启操作成功后缓存更新，开关保持目标位置；失败时缓存不变，目标回退，开关动画回原状态。
- **隐藏与清理**（`hide_card`）：卸载钩子、`ShowWindow(SW_HIDE)`、停止绘画定时器，清空 `card_visible`、`card_key`、悬停、按钮矩形、锚点、`card_scale=1.0`、待处理自启点击、开关动画与 `switch_initialized`。关闭卡片不退出程序；托盘图标继续存在。

## 开机自启（任务计划程序）

### 任务定义与账户

- 任务名固定 `Battery`（URI `\Battery`），描述 `Battery 开机自启动`；默认关闭，不写 Run 注册表项，也不做其他自启回退。
- 启用时要求进程已提权：`autostart::is_elevated` 用 `OpenProcessToken(TOKEN_QUERY)` + `GetTokenInformation(TokenElevation)` 判断；未提权直接记录错误并返回失败。关闭仅删除任务，不做提权检查（实际 release 运行在提权令牌下）。
- 任务 XML 由 `task_xml(exe, user)` 生成，所有路径和用户名做 XML 转义：
  - `Triggers/LogonTrigger`：`Enabled=true`，`UserId` 为当前账户。
  - `Principals/Principal id="Author"`：`UserId` 同上、`LogonType=InteractiveToken`、`RunLevel=HighestAvailable`（因此登录自启不会弹 UAC，直接以最高权限运行）。
  - `Settings`：`MultipleInstancesPolicy=IgnoreNew`、`DisallowStartIfOnBatteries=false`、`StopIfGoingOnBatteries=false`、`AllowHardTerminate=true`、`StartWhenAvailable=true`、`RunOnlyIfNetworkAvailable=false`、`IdleSettings` 均不停止/不重启、`AllowStartOnDemand=true`、`Enabled=true`、`Hidden=false`、`RunOnlyIfIdle=false`、`WakeToRun=false`、`ExecutionTimeLimit=PT0S`、`Priority=7`。
  - `Actions/Exec`：`Command` 为当前 exe 绝对路径（**不带参数**，Battery 没有 `--minimized` 之类参数），`WorkingDirectory` 为 exe 所在目录。路径指向创建时的绝对位置，移动/重命名 exe 后旧任务会被查询判定为过期。
- **账户解析**：`token_account` 优先通过 `OpenProcessToken` + `GetTokenInformation(TokenUser)`（8 字节对齐缓冲区）+ `LookupAccountSidW` 得到当前进程令牌的真实 `DOMAIN\user`（尤其在 UAC 用其他管理员凭据提权或环境变量被改写时比环境变量可靠）；失败才警告并回退 `USERNAME` / `USERDOMAIN`。
- 任务 XML 临时文件：
  - 位置 `%TEMP%`，文件名 `battery-task-<pid>-<纳秒十六进制>-<尝试序号>.xml`，尝试 0..16。
  - 先创建 UTF-16LE（带 `FF FE` BOM）字节内容；用 `create_new(true)`（禁止覆盖/跟随预创建链接）+ `share_mode(0)` 独占写入；`write_all` + `flush` 后关闭写句柄。
  - 再以只读、仅 `FILE_SHARE_READ` 共享重新打开（允许 `schtasks` 读取，但拒绝其他进程写入/删除），逐字节回读验证与预期一致；句柄保存在 `TempTaskXml` 中直到调用结束。
  - `Drop` 先关闭句柄再删除文件；任何失败路径和 `schtasks /Create` 失败也会在 drop 时清理临时 XML。16 次文件名冲突则失败。
- 调用 `schtasks.exe` 的安全细节：
  - `system_tool("schtasks.exe")` 通过 `GetSystemDirectoryW` 动态缓冲获取 `%SystemRoot%\System32\schtasks.exe` 绝对路径（查询失败才回退 `SystemRoot\System32` 或 `C:\Windows\System32`），绝不让 `Command` 在 exe 所在目录或当前目录搜索可执行文件，避免提权令牌下被同名程序劫持。
  - `Command::new` 加 `CREATE_NO_WINDOW (0x08000000)`、`stdin=null`、`stdout/stderr=piped`；stdout 和 stderr 各由独立线程 `battery-schtasks-pipe` 排空，防止大量输出填满管道导致子进程死锁；线程创建失败则 kill+wait 子进程并报错。
  - 每 10ms `try_wait`，硬超时 `TOOL_TIMEOUT=15s`；超时或等待错误时 `kill` + `wait` 回收，返回如 `schtasks timed out after 15s`，不留下孤儿进程。
  - 创建命令：`/Create /TN Battery /XML <temp file> /F`；删除：`/Delete /F /TN Battery`。

### 状态查询与判定

- `query_task(exe)` 调用 `schtasks /Query /TN Battery /XML`；查询失败时不能仅凭退出码判断任务不存在（该命令对“任务不存在”和任务服务错误使用相同失败码），因此再看 `%SystemRoot%\System32\Tasks\Battery` 文件：
  - 文件确定不存在（`NotFound`）→ `AutostartState::Off`；
  - 文件存在或无法判断（权限/IO 错误）→ `AutostartState::Unknown`，并记录警告。
- `decode_task_output` 兼容 UTF-16LE BOM、UTF-16BE BOM、UTF-8 BOM 和无 BOM UTF-8（注释指出 `schtasks /XML` 通常输出 UTF-8 字节但声明写 UTF-16）。
- `state_from_task_xml(xml, exe)` 为简化的字符串解析（不是完整 XML 解析器）：
  1. 必须同时包含 `<Task` 和 `</Task>`，否则 `Unknown`。
  2. 提取第一个 `<Command>...</Command>`，对 `&amp; &lt; &gt; &quot; &apos;` 反转义并去首尾空白；缺失则 `Unknown`。
  3. 必须包含 `<LogonTrigger>`（不区分大小写）；否则 `Off`（说明没有登录触发器，不能用于登录自启）。`schtasks /Query /XML` 会省略 `<Enabled>true</Enabled>`，只在禁用时保留 `<Enabled>false</Enabled>`，因此代码同时检查不存在 `<enabled>false</enabled>`。
  4. `Command` 路径规范化（去空白、去包裹引号、`/` 替换为 `\`）后与当前 exe 绝对路径大小写不敏感比较；不一致视为 `Off`（旧路径/残留任务，需要重新创建）。
  5. 全部通过才是 `On`。所以 `Off` 涵盖“不存在、被禁用、路径过期”，下次点击会重新创建新任务；`Unknown` 表示查询/解析不可靠，界面按关闭绘制。
- 缓存：`AutostartState` 保存在 `OnceLock<Mutex<Option<AutostartState>>>`。`autostart_enabled()` 仅在缓存为 `On` 时返回 true（`Off` 和 `Unknown` 都绘制为关闭）；`cached_task()` 返回原始状态用于点击决策。后台 worker 不直接写缓存，只有 UI 确认结果对应最新请求序号后才写入。
- 流程上只在**程序启动**和**每次打开卡片**时请求一次查询；没有周期查询，也不会由自启按钮触发查询。设置操作在途时跳过查询，避免旧任务定义覆盖新状态。

### 自启设置的异步流程与看门狗

- `AutostartQuery` 管理查询序号：`next` 递增，`active: Option<u64>`、`started: Option<Instant>`。
  - `start()` 在已有查询在途时返回 `None`（复用已有查询，不重复起进程）；否则生成新序号并记录开始时间。
  - `finish(seq)` 只有当前 `active == Some(seq)` 才接受并清除；`cancel()` 递增 `next` 使在途结果失效；`timed_out_at(after, now)` 到期释放并递增序号（`started` 缺失也按过期处理，防止永久锁死）。
- `request_autostart_refresh()`：
  - 若 `autostart_set.is_some()` 直接返回。
  - 取 `seq` 后记录 `querying autostart state`，用 `window_results::spawn(main, WM_AUTOSTART_DONE, ...)` 在 worker 中调用 `ui::query_autostart()`（内部带 `catch_unwind`），返回 `(seq, state)`；worker 启动失败则 `cancel_autostart_query()`；成功则武装 45 秒 `TIMER_AUTOSTART_QUERY_WATCHDOG`。
- `on_autostart_result(seq, state)`：
  - `autostart_query.finish(seq)` 失败（旧结果/已取消/看门狗已释放）→ 记 `ignoring stale autostart query result` 返回。
  - 取消看门狗、记录 `autostart state: ...`、`ui::remember_autostart(state)`。
  - 若卡片已隐藏：清除 `autostart_toggle_pending` 并返回。
  - 卡片可见且存在 `autostart_toggle_pending = Some(true)`、状态不是 `Unknown`、且当前状态不等于目标时，调用 `start_autostart_set(want)`；最后 `refresh_card()`。
- 点击自启（`toggle_autostart` / `toggle_autostart_state`）：
  - 已有 `autostart_set` 在途 → 记 `autostart switch ignored: a change is already in progress`，忽略点击。
  - `autostart_known() == None`（首次查询未完成/未查询过）→ 开关当前按关闭绘制；若此时有查询在途，点击表示“想开启”，只记 `autostart_toggle_pending = Some(true)`，等查询结果回来后按实际状态决定是否需要创建任务；若没有查询在途则记 `autostart state is not available yet` 并忽略；**绝不因开关点击启动查询**。
  - 已知状态 `Some(On/Off/Unknown)`：取消在途查询、清除待处理项，`want = state != On`（Off 或 Unknown 都执行“创建”；On 执行“删除”），启动设置 worker，并让开关乐观显示 `want`（`start_autostart_set` 内 `switch_target` 使用在途目标，失败再回退）。
- `start_autostart_set(want)`：
  - 若已有设置在途直接返回；递增 `autostart_set_next` 取 `seq`，保存 `autostart_set = Some((seq, want))` 和开始时间，记录 `setting autostart: want=... (seq=...)`。
  - worker 执行 `ui::set_autostart(want)`（带 `catch_unwind`）返回 `(seq, want, ok)`，通过 `WM_AUTOSTART_SET_DONE` 投递；启动失败清空在途状态并取消看门狗（不发结果），成功武装 45 秒 `TIMER_AUTOSTART_SET_WATCHDOG`（必须大于 2 × 15s，因为关闭操作可能先删除失败再回退查询一次）。
- `set_autostart(exe, on)`（platform 层）：
  - `on=true`：检查 `is_elevated` → `create_task`（获取账户、生成 XML、写临时文件、`schtasks /Create ... /F`）→ 成功日志 `autostart task created`，失败记 error。
  - `on=false`：`delete_task()` 成功即权威返回 true（日志 `autostart task deleted`）；失败才回退 `query_task(exe)` 并检查任务文件是否真实不存在：仅当 `state == Off && task_file_exists == Some(false)` 才认为“本来就不存在”返回 true，否则记录警告返回 false。防止被禁用/路径过期的旧任务被误判成“已成功禁用”。
- `on_autostart_set_result(seq, want, ok)`：
  - 若 `autostart_set != Some((seq, want))`（看门狗已释放/序号不匹配）→ 记 `ignoring stale autostart set result` 忽略。
  - 取消看门狗，记录成功/失败日志；清空 `autostart_set`、开始时间与 `autostart_toggle_pending`。
  - 仅 `ok` 时把状态写入缓存（`On` 或 `Off`）；失败不改缓存，`refresh_card()` 使开关动画回到原状态。
- 看门狗：`AUTOSTART_STUCK_AFTER = 45s`。查询看门狗到期后 `autostart_query.timed_out_at` 失效、清 `autostart_toggle_pending` 并刷新卡片；设置看门狗到期后清 `autostart_set`、开始时间、递增序号并刷新卡片。迟到的后台结果因序号不匹配被丢弃。`TIMER_POLL` 每分钟也会以 `rearm=false` 兜底检查这两个看门狗，无论其一次性定时器是否武装/丢失。

## 日志

- 文件：`logging::init` 通过 `current_exe().parent()` 取 exe 同级目录的 `Battery.log`（无法取得 exe 路径时回退当前目录 `.`）；例如 `target\release\Battery.exe` → `target\release\Battery.log`，`release\Battery.exe` → `release\Battery.log`。初始化时尝试创建父目录。
- 启动与轮转：
  - `rotate_if_needed` 在打开前先检查已有 `Battery.log` 是否 `> 2 MiB`（`MAX_LOG_BYTES = 2 * 1024 * 1024`）；若是则删除 `Battery.log.old`（不存在忽略）并把当前日志重命名为 `Battery.log.old`；此阶段失败直接忽略并继续。
  - `Logger::open` 以创建+追加方式打开；启动阶段设置 panic hook，以 `error` 级别记录线程名、位置和 `info`，然后记录 `logger initialized: <path>`。
- 写入格式：`[<Unix 秒>.<毫秒三位>] [INFO|WARN|ERROR] <message>\n`；debug 构建（`cfg(debug_assertions)`）额外 `eprint!` 到标准错误；release 没有控制台（`#![windows_subsystem = "windows"]`）。日志模块初始化前（例如互斥量获取阶段）的日志调用会被丢弃；互斥量创建失败时会先初始化日志再记录错误。
- 运行期轮转与失败退避：
  - `Logger` 保存 `file: Option<File>`、已写字节数 `bytes`、重试时间 `retry_at`。
  - 每行写入前 `ensure_open`；写入 `write_all` 成功后调用 `flush()`（flush 错误忽略）并累加字节数；若 `bytes > 2 MiB` 且不在退避窗口则 `rotate`。
  - `rotate`：先删 `Battery.log.old`（非 NotFound 错误 → 保持当前文件继续写，60 秒后再试）；关闭当前文件句柄（Windows 必须在关闭后才能改名）、把 `Battery.log` 重命名为 `Battery.log.old`（失败则重新打开原日志、恢复字节数并退避 60 秒）；重新打开新 `Battery.log`（失败则无句柄并退避 60 秒）。
  - 写入失败：关闭句柄、字节数归零、`retry_at = now + 60s`；退避期间日志行直接丢弃，到期后再尝试打开，避免每行都做文件系统操作。
  - 启动时的 `rotate_if_needed` 与运行期 `Logger::rotate` 是两套路径：前者只做启动前清理，后者负责实时轮转和恢复。常量 `RETRY_AFTER = 60s`。
- 日志覆盖范围（README 与代码一致）：启动/退出与单实例、设备枚举与 HID 缓存命中/枚举失败/部分枚举、雷蛇 TID 发现与切换、电量读数、协议失败尝试列表、离线原因、设备新增/更新/移除/断开/休眠、轮询合并/重试/超时/看门狗、托盘图标创建/对账/失败重试、卡片操作与自启动画/钩子安装与关闭、自启查询/创建/删除与看门狗、panic 位置。定位问题时通常先看 `Battery.log` 中 `Razer ...`、`device ...`、`tray ...`、`autostart ...` 和 `device poll ...` 前缀。

## 构建、资源与 manifest

### Cargo 配置与产物

- 包名 `battery`、版本 `1.0.0`、Edition 2024、许可证 `GPL-3.0-or-later`；库名 `battery`，可执行目标 `Battery`（`default-run = "Battery"`）。
- 主要依赖 `windows = 0.62.2`（启用 Foundation、Security、HID、设备安装、文件系统、线程、系统信息、窗口消息、Shell、HiDPI、GDI 等特性）；构建依赖 `embed-resource = 3.0.12`。
- `[profile.release]`：`opt-level = "z"`、`lto = true`、`codegen-units = 1`、`panic = "unwind"`、`strip = true`。体积优先；保留 unwind 是为了让后台 worker 的 `catch_unwind` 捕获 panic，使托盘进程在 worker 崩溃后仍可恢复。
- `.cargo/config.toml`：对 `x86_64-pc-windows-msvc` 设置 `rustflags = ["-C", "target-feature=+crt-static"]`，静态链接 C 运行时，干净 Windows 无需 VCRUNTIME140.dll；同时把 crates-io 替换为 `sparse+https://rsproxy.cn/index/` 镜像。
- 构建：
  - `cargo build --release` → `target\release\Battery.exe`。
  - 仓库已有便携副本 `release\Battery.exe`，需手动复制替换：**先退出正在运行的 Battery**（exe 被占用时无法覆盖），再把新构建复制到 `release\Battery.exe`；构建脚本不会自动更新该目录。
  - 设置环境变量 `BATTERY_NO_ADMIN=1` 后执行 `cargo build --release` 可生成不提权的 release 预览版（清单为 `asInvoker`），用于在不便弹 UAC 的环境中预览界面/日志；该预览版不保证能读取雷蛇电量或管理任务，正式使用仍应构建默认的提权版本。

### `build.rs` 与 `assets/battery.exe.manifest`

- `build.rs` 读取 `assets/battery.ico` 和 `assets/battery.exe.manifest`，在 `OUT_DIR` 生成 `app.manifest` 和 `Battery.rc`，再交给 `embed-resource` 链接：
  - 占位符替换：`__EXECUTION_LEVEL__` 在 Release 且未定义任何 `BATTERY_NO_ADMIN` 环境变量（`var_os(...).is_none()`）时为 `requireAdministrator`；Debug、测试或设置 `BATTERY_NO_ADMIN` 时（即使值不是 `1`，只要变量存在）为 `asInvoker`。`__ASSEMBLY_VERSION__` 由 `CARGO_PKG_VERSION` 补足为四段，例如 `1.0.0` → `1.0.0.0`。
  - 生成 `.rc`：`#pragma code_page(65001)`；图标资源 `1 ICON`；清单资源 `1 24`；`VERSIONINFO` 写入 `FILEVERSION`/`PRODUCTVERSION`（逗号分隔四段）、`FileOS 0x40004`、`FILETYPE 0x1`，`080404B0` 块包含 `CompanyName=Battery`、`FileDescription=Battery`、`FileVersion`/`ProductVersion=1.0.0`、`ProductName=Battery`、`LegalCopyright=Copyright @ 2026 zhangjl`，`Translation=0x804, 1200`（简体中文/Unicode）。所有路径先转成绝对路径再写入，反斜杠转义。
  - `cargo:rerun-if-changed` 追踪 `build.rs`、`battery.ico`、`battery.exe.manifest`；修改 manifest 模板会触发重建。
  - `embed_resource::compile_for(&rc_path, ["Battery"], NONE).manifest_required()` 只把资源链接进真正的 `Battery` 二进制目标，不链接测试 harness，避免 `cargo test` 继承 `requireAdministrator` 清单后以错误 740（需要提权）启动失败。
- manifest 内容（模板见 `assets/battery.exe.manifest`，**不要直接修改 `OUT_DIR` 中的生成文件**）：
  - `assemblyIdentity`：`type=win32`、`name=Battery`、`version=__ASSEMBLY_VERSION__`。
  - `trustInfo/requestedPrivileges/requestedExecutionLevel level=__EXECUTION_LEVEL__ uiAccess=false`：正式 release 让资源管理器图标带 UAC 盾牌，双击先弹 UAC 确认框，并以管理员身份运行以访问 HID/任务计划程序；Debug/测试为 `asInvoker`。
  - `compatibility/supportedOS`：Windows 10/11 GUID `{8e0f7a12-bfb3-4fe8-b9a5-48fd50a15a9a}`。
  - `windowsSettings`：`dpiAware=true/pm`、`dpiAwareness=PerMonitorV2`（分层卡片和逐显示器 DPI 需要）、`heapType=SegmentHeap`（使用较新的堆分配器；注释记录本程序实测约少 0.4 MB 常驻内存）。
- 其他资源说明：
  - `assets/preview.png` 与 `assets/states.png` 只作为 `README.md` 中的静态示意图，不参与构建也不在运行时加载；前者是 80% 绿色卡片与任务栏图标截图，后者展示绿/紫/橙/红/灰五种托盘图标和卡片“已连接/已断开”对比。修改阈值、配色、布局或文案后应同步更新这些图片与本说明书。
  - `README.md.old` 是历史详细说明，不参与构建或运行，应保持原样；当前对用户的简短说明在 `README.md`。

## 关键常量速查

| 常量 | 值 | 说明 |
| --- | --- | --- |
| `REFRESH_MS` | `60_000` ms | 周期轮询与安全网定时器间隔 |
| `DEVCHANGE_SETTLE_MS` / `RESUME_SETTLE_MS` | `1_500` / `5_000` ms | 设备变化 / 睡眠恢复后的稳定等待 |
| `HID_RETRY_MS` / `HID_RETRY_MAX` | `1_000` ms × 6 | 物理变化后 HID 缺失或缓存仍 stale 时的快速重试 |
| `POLL_STUCK_AFTER` | `30s` | 轮询 worker 看门狗 |
| `AUTOSTART_STUCK_AFTER` | `45s` | 自启查询/设置 worker 看门狗（大于 2×15s 工具超时） |
| `POLL_RETRY_MIN_MS` / `POLL_RETRY_MAX_MS` | `5_000` / `60_000` ms | 轮询失败指数退避 5/10/20/40/60s |
| `TRAY_RETRY_MIN_MS` / `TRAY_RETRY_MAX_MS` | `2_000` / `30_000` ms | 托盘更新失败退避 2/4/8/16/30s |
| `SWITCH_ANIM_MS` / `SWITCH_ANIM_FRAME_MS` | `160` / `16` ms | 自启开关缓动时长 / 帧间隔 |
| `RESCAN_AFTER` | `10 分钟` | HID 缓存最长复用时间 |
| TID 缓存保留 / 上限 | `10 分钟` / `64` | 路径消失后的保留时间 / 最大条目数 |
| Razer `grace_sec` / `min_grace_sec` | `120s` / `150s` | 设备声明宽限 / 单次漏读最小保持时间 |
| `MAX_ACTIVE_POLL_WORKERS` | `4` | 同时存活的轮询 worker 上限 |
| `MASK_CACHE_BYTES` | `64 KiB` | 线程局部文字掩码缓存预算 |
| `MAX_LOG_BYTES` / `RETRY_AFTER` | `2 MiB` / `60s` | 单日志文件上限 / 轮转或打开失败后的退避 |
| `TOOL_TIMEOUT` | `15s` | `schtasks.exe` 调用超时 |
| `ORANGE_LEVEL` / `PURPLE_LEVEL` / `GREEN_LEVEL` | `15` / `30` / `50` | 电量颜色阈值（百分比） |

## 单元测试与验证覆盖

- 当前源码共 **81 个单元测试**（`cargo test -- --list` 可列出）：
  - `src/device.rs` 27 个：缺失设备判定（硬件消失/休眠宽限/最小保持）、HID 缓存（枚举失败或空结果保留旧值、确认空清空、部分枚举复用、被更新枚举取代、旧可信结果回填、旧失败不写入）、接口路径解析、TID 缓存（命中优先、失败回退并更新、Offline 汇总、Unsupported 汇总、不同路径隔离、宽限过期、64 条上限淘汰）、鼠标/键盘识别过滤、鼠标品牌（HID 厂商字符串优先、空厂商字符串按 VID `0x1532` 回退 `Razer`、其他 VID 不回退）。
  - `src/main.rs` 42 个：活动设备选择与推进、轮询合并与手动 rescan 保持、worker 启动失败恢复、看门狗释放与迟到结果丢弃、设备变化重试计数、自启查询/设置看门狗与过期结果、待处理自启点击、托盘对账分支与退避、档位阈值、2× 源尺寸、掩码 WORD 行跨度、卡片布局边距/居中 x/锚点冻结/光标回退锚点/DPI 缩放/文字墨迹中心、鼠标消息有符号客户端坐标解码、消息嵌套重入延迟与借用检测、托盘名称与注册（活动设备品牌、空品牌/无设备回退 `Razer`、`szTip` UTF-16 NUL 终止与截断、仅品牌变化触发 `NIM_MODIFY`、v4 事件低 16 位解析、`NIF_TIP` 保留而不设 `NIF_SHOWTIP`）。
  - `src/platform.rs` 12 个：日志路径与超限轮转、自启 XML 状态判定（On/Off/Unknown、禁用、无登录触发器、路径不匹配、格式损坏、实体反转义、大小写不敏感）、临时 XML 创建与清理、`schtasks` 系统路径、账户解析，以及 `window_results` 结果只取一次/窗口关闭后丢弃迟到结果。
- 仓库没有真实鼠标、Explorer 重启、睡眠恢复或任务计划程序服务的自动化集成测试，这些路径需实机验证；单元测试重点锁住了容易回归的协议/缓存/退避/布局/消息重入逻辑。
- 构建检查记录（2026-12-21，拆分 manifest 后）：`cargo fmt --check`、`cargo check`、`cargo check --release` 通过；确认 Debug 清单生成 `asInvoker`，Release 默认生成 `requireAdministrator`，定义 `BATTERY_NO_ADMIN=1` 时 Release 生成 `asInvoker`。
- 居中悬停提示与构建验证（2026-12-25，历史记录：自绘居中气泡随后按需求整体移除，当前行为见下一节“禁用悬停提示与构建验证”）：`cargo fmt --all -- --check`、`cargo clippy --all-targets -- -D warnings`、`cargo test`（当时 82 个单元测试）、`cargo build --release` 全部通过；release 部署为 `D:\Battery\Battery.exe`（643,584 字节，SHA-256 `8E2C3C1A0B201725C544A9955634F502CD06F467523741DD6D3605FFDC7FFF1E`，与 `target\release\Battery.exe` 一致）。
  - 品牌来源：HID 顶层集合厂商字符串实测为 `Razer`，直接作为 `brand` 缓存并用于 `szTip`（`NIF_TIP`）；即使鼠标处于离线状态（图标为灰色），活动设备仍保留枚举到的品牌并显示 `Razer`。UIA 中托盘项名称为 `Razer`。
  - 居中验证（本机 Y7000P 2024，Windows 11 26300，150% DPI，托盘图标矩形 `(2145,1528)-(2193,1600)`，centerX 2169）：光标分别位于图标中心、中心右 18px、中心左 18px 悬停时，自绘提示框均为 `(2133,1475)-(2206,1522)`、centerX 2170、73×47 px，不随光标偏移；鼠标移出图标后提示框隐藏（`NIN_POPUPCLOSE`）。对比实验中启用 `NIF_SHOWTIP` 的 v4 构建和传统构建同样跟随光标，未设置 `NIF_SHOWTIP` 时 Shell 不再绘制 `Xaml_WindowedPopupClass` 标准提示框，但 `NIN_POPUPOPEN`/`NIN_POPUPCLOSE` 仍正常到达。
  - 交互验证：悬停后左键单击，提示立即隐藏、卡片打开；再次单击卡片关闭、提示未残留；移出后无提示框。部署后 `D:\Battery\Battery.log` 无 WARN/ERROR 记录。
- 禁用悬停提示与构建验证（2026-12-25）：按新需求明确不启用 Explorer 标准悬停提示，也不自绘任何气泡；移除 `Battery.Tray.Tooltip` 窗口类、提示窗口过程、`show_tooltip` / `hide_tooltip` / `refresh_tooltip`、`TooltipLayout`、`tooltip_origin` / `tooltip_origin_in`、`Fonts::tooltip` 及 `NIN_POPUPOPEN` / `NIN_POPUPCLOSE` 处理，并删除提示布局与提示定位 2 个测试。`cargo fmt --all -- --check`、`cargo clippy --all-targets -- -D warnings`、`cargo test`（80 个单元测试：39 个库测试 + 41 个主程序测试）、`cargo build --release` 全部通过；release 部署为 `D:\Battery\Battery.exe`（640,512 字节，SHA-256 `943251761823CAFD48CAA1CF888F05CDCB6206160C6BAAC573977F57444BD7A8`，与 `target\release\Battery.exe` 一致）。
  - 注册与名称：`tray_data` 仍使用 `NIF_MESSAGE | NIF_ICON | NIF_TIP`、不设置 `NIF_SHOWTIP`，并在 `NIM_ADD` 后调用 `NIM_SETVERSION` 设为 `NOTIFYICON_VERSION_4`；`szTip` 由 `tip_field(tray_name())` 写入当前主鼠标品牌（本机 `Razer`），仅用于无障碍（UIA）名称，品牌变化仍触发 `NIM_MODIFY`。
  - 部署：先向旧 `Battery.Tray.Main`（旧 PID 16092）投递 `WM_CLOSE`，旧进程正常退出（旧版 `Battery.Tray.Tooltip` 窗口随之消失）；复制新 exe 并核对 SHA-256，通过计划任务 `Battery` 启动，新进程 PID 15052，任务状态 Running。Legion Vane 的对应部署与验证记录见 Legion 仓库 `assets/docs.md`。
  - 实机验证（本机 Y7000P 2024，Windows 11 26300，2560×1600，150% DPI，托盘图标矩形 `(2145,1528)-(2193,1600)`，中心 `(2169,1564)`）：分别从图标左缘进入并停在 `(2169,1564)`（中心）、`(2187,1564)`（+18px）、`(2151,1564)`（−18px），每次轮询 2.8 秒，可见的 `Xaml_WindowedPopupClass`、`Battery.Tray.Tooltip`、`tooltips_class32`、`#32768` 窗口数量始终为 0，卡片保持隐藏；移开光标后仍为 0。相关窗口枚举中不再存在 `Battery.Tray.Tooltip` 类。
  - 交互与无障碍回归：左键单击 Battery 打开 `Battery.Tray.Card` 450×168，位于 `(1944,1348)-(2394,1516)`，再次单击隐藏；UIA 中托盘按钮名称为 `Razer`（矩形 `2145,1528,48,72`）。部署后 `D:\Battery\Battery.log` 最新运行段无 `WARN` / `ERROR`，也没有 `tray tooltip shown` / `hidden` 记录。内部标识 `Battery.Tray.Main` / `Battery.Tray.Card` 保持不变。
- 代码审查与回归验证（2026-12-25）：通读 `src/main.rs`、`src/device.rs`、`src/platform.rs`、`build.rs`、`Cargo.toml` 并结合静态检查与实机回归；保持无悬停提示、品牌 UIA 名称与全部既有行为不变。
  - 修复与整理：
    - `src/main.rs`：移除与全局静态 `TASKBAR_CREATED` 重复的 `App.taskbar_created` 字段及主入口中的对应赋值；`TaskbarCreated` 改由 `main_proc` 在借用检查前用静态消息 ID 分派到 `App::on_taskbar_created`，不再在每条消息上比较字段；低级鼠标钩子安装失败改为记录 WARN；`tray_contains_screen` 复用 `tray_rect_valid`。
    - 提取 `mouse_pos(lp)` 统一卡片 `WM_MOUSEMOVE` / `WM_LBUTTONDOWN` / `WM_LBUTTONUP` / `WM_RBUTTONDOWN` 的有符号坐标解码，新增 `mouse_pos_decodes_signed_client_coordinates` 测试（正/负/零坐标）。
    - 删除 `make_font` 中所有调用都传 0 的 `fallback_px` 参数及对应分支；`tray_icon_pixels` / `fill_circle` 的函数内常量移到函数顶部；`Fonts::new` 使用 `Self`，`pct_w` 使用 `map_or`；主入口对无参方法改用 `App::...` 方法引用。
    - `src/device.rs`：`razer::command_args` 移除循环内始终为 `NoReply` 的冗余 `res` 变量，结束后直接返回 `(Rz::NoReply, vec![])`；离线占位条目构造直接移动 `brand`，去掉多余克隆。
    - `src/platform.rs`：`query_failure_state` 对“查询失败且任务缺失未确认”的警告改为统一准确措辞，覆盖任务文件存在与无法判断两种 `Unknown` 情况。
    - 悬停提示复测：复核 Legion 提示复现时发现仅用 `SetCursorPos` 不会触发 Explorer 的悬停提示，不能作为验证手段；改用绝对/相对 `mouse_event` 注入真实鼠标事件后确认 Battery 未显示标准提示或自绘气泡。最终方案保持官方组合而不加定时器兜底：新图标 `Add` 成功后调用 `NIM_SETVERSION` 设置 `NOTIFYICON_VERSION_4`，注册载荷只设 `NIF_MESSAGE | NIF_ICON | NIF_TIP`、不设 `NIF_SHOWTIP`，`szTip` 仅作为 UIA 名称，不创建或绘制任何自绘提示。
  - 构建与测试：`cargo fmt --all -- --check`、`cargo clippy --all-targets -- -D warnings`、`cargo test`、`cargo build --release` 全部通过。`cargo test` 共运行 **81 个单元测试**：库测试 39 个（`device` 27 + `platform` 12）+ 主程序测试 42 个（新增鼠标坐标解码 1 个；此前为 39 + 41 = 80），doc-test 0 个。
  - 构建产物与部署：最终 release `target\release\Battery.exe` 为 **640,000 字节**，SHA-256 `AAAADEE007DEF1A1567B46652A4452DCFB8E56CB1187FC2C9FA141D5C44047A9`；向旧进程的 `Battery.Tray.Main` 投递 `WM_CLOSE` 后均正常退出并移除托盘图标，复制为 `D:\Battery\Battery.exe` 并核对 SHA-256 一致，再由计划任务 `Battery` 启动，当前进程 PID 3512，任务状态 Running。
  - 实机回归（2560×1600，150% DPI）：
    - 无悬停提示（真实鼠标事件）：Battery 图标矩形 `(2145,1528)-(2193,1600)`、中心 `(2169,1564)`；对最终进程（PID 3512）用绝对 `mouse_event` 从屏幕中部移入图标中心并持续微动悬停 6 秒：除 Explorer 位于屏幕左缘的无内容小宿主窗口（12×14，`(-6,1526)-(6,1540)`）外，无可见的 `Xaml_WindowedPopupClass` 提示气泡、`Battery.Tray.Tooltip`、`tooltips_class32` 或 `#32768`，卡片保持隐藏；只调用 `SetCursorPos` 不会触发 Explorer 悬停提示，不能作为验证手段。
    - 卡片与操作：左键打开 `Battery.Tray.Card` 450×168，位于 `(1944,1348)-(2394,1516)`；截图核对设备名 `Razer Viper V3 HyperSpeed`、灰色未连接状态、自启开关开启以及“自启 / 刷新 / 退出”布局正常。点击卡片中间“刷新”按钮 `(2168,1471)` 后卡片保持打开，日志记录 `card button: refresh`、`starting device poll: generation=3 rescan=true`、`HID enumeration complete` 与 `device poll complete: generation=3`；随后点击托盘图标关闭卡片。再次打开后点击 `(300,300)`，低级鼠标钩子触发 `dismissing card (outside click)` 并隐藏卡片。
    - `TaskbarCreated`：卡片打开时向主窗口投递注册消息 `0xC0B4`，卡片隐藏、进程存活、托盘图标矩形仍为 `(2145,1528)-(2193,1600)`，日志记录 `TaskbarCreated received; reconciling tray icon`；随后左键重新打开卡片且位置不变。
    - 单实例与右键：启动第二实例 `Battery.exe`，5 秒内以退出码 0 退出，系统中仍只有一个 Battery 进程，卡片保持隐藏；右键点击托盘图标不弹出菜单（可见 `#32768` 数量为 0）也不打开卡片。
    - 无障碍与日志：UIA 托盘按钮名称为 `Razer`（矩形 `2145,1528,48,72`），Legion 仍在 `(2193,1528,48,72)`。最终部署后 `D:\Battery\Battery.log` 最新运行段 `WARN` / `ERROR` 为 0，无 tooltip 记录，无鼠标钩子安装或动画定时器失败告警。临时验证脚本与卡片截图已清理。

### 恢复 Explorer 标准 `Battery` tooltip（2026-12-25）

> 本节记录最终版本，取代前面关于“悬停提示禁用”“szTip 使用当前主鼠标品牌/Razer”“品牌变化触发 `NIM_MODIFY`”的当前行为描述；历史记录保留原样。

- 改动：`src/main.rs` 新增固定 `TRAY_NAME = "Battery"`（移除 `DEFAULT_BRAND` 与动态 `tray_name()`）；`tray_data` 的 `uFlags` 增加 `NIF_SHOWTIP`（`NIF_MESSAGE | NIF_ICON | NIF_TIP | NIF_SHOWTIP`），`szTip = tip_field("Battery")`；`TrayKey` 移除 `name` 字段，品牌变化不再触发托盘更新；`WM_TRAY` 仍只处理 `WM_LBUTTONUP`，忽略 `NIN_POPUPOPEN` / `NIN_POPUPCLOSE`；保留 `NIM_ADD` 后 `NIM_SETVERSION = NOTIFYICON_VERSION_4`，程序不自绘提示。
- 测试调整：`tray_data_enables_the_standard_tooltip_with_the_battery_name` 断言四个标志含 `NIF_SHOWTIP` 且 `szTip` 为 `Battery`；`tray_key_changes_with_icon_band_connection_and_size` 取代原品牌/仅名称变化测试；`tip_field` 测试改用 `Battery`。
- 构建与测试：`cargo fmt --all -- --check`、`cargo clippy --all-targets -- -D warnings`、`cargo test`（39 库 + 41 主程序 = 80）、`cargo clean --release -p battery` 后 `cargo build --release` 全部通过。release `639,488` 字节，SHA-256 `CFA4DFCF6EB5348866893336B761551D27561E45C6C04B942B124235F930C265`；部署到 `D:\Battery\Battery.exe`（哈希一致），当前进程 PID 10036，计划任务 `Battery` 状态 Running。
- 实机验证（2560×1600，150% DPI）：
  - UIA 托盘按钮名称为 `Battery`（矩形 `(2145,1528)-(2193,1600)`），Legion 为 `Legion`（矩形 `(2193,1528)-(2241,1600)`），无 `Razer` 残留。
  - 真实鼠标事件移入 Battery 图标并微动悬停：出现 Explorer 标准 `Xaml_WindowedPopupClass` 提示框 `(2123,1460)-(2223,1523)`，UIA 文本包含 `Battery`，截图确认气泡显示 “Battery”；移出后隐藏。
  - 完整功能回归：左键卡片打开 `(1944,1348)-(2394,1516)`（450×168），显示 `Razer Viper V3 HyperSpeed` / 61% / 绿色电量条 / 自启开关开启；点击“刷新”触发 `rescan=true` 轮询并回读 61%，卡片保持打开；点击外部由低级鼠标钩子关闭；点击“自启”关闭后任务 `Battery` 被删除，再点击重建为 `D:\Battery\Battery.exe`；点击“退出”进程退出，通过计划任务重启后新进程 PID 10036、任务 Running。第二实例 1.03s 内退出码 0、不唤醒卡片；右键托盘图标不弹菜单/不打开卡片；`TaskbarCreated` 广播后卡片隐藏并恢复图标；连续 5 轮卡片开合句柄 160→160、线程 4→4、工作集约 6.1MB；日志最新运行段 24 行、`WARN` / `ERROR` 为 0，无残留 `battery-task-*.xml`；`README.md` 已同步为标准 `Battery` tooltip 说明。

## 已知限制与维护注意事项

### 行为限制

- 在 Windows 10/11 上读取雷蛇电量需要提权；正式 release 每次启动都会弹 UAC，自启动任务通过最高权限计划任务避免登录时弹 UAC。`BATTERY_NO_ADMIN=1` 只用于预览，不应作为日常替代。
- 仅支持 VID `0x1532` 且具有 91 字节 feature report 的 USB/2.4 GHz 雷蛇鼠标；不读取其他品牌、键盘、耳机和蓝牙设备。只显示第一只检测到的雷蛇鼠标，其他雷蛇设备即使被后台轮询也不会显示，直到当前主设备的接收器/线缆真正消失。
- 只使用电量命令 class `07` id `80`；充电命令 `07/84` 仅存在于协议注释中，没有充电动画或充电状态展示。
- 没有设备时托盘保留灰色图标，但左键单击不会打开卡片（只写日志）；第二次启动 exe 只静默退出，不会像 Legion 那样唤出已运行实例的卡片。
- 卡片和托盘支持的操作固定（托盘左键开关卡片、卡片内左键按钮；悬停托盘图标时显示 Explorer 标准 `Battery` tooltip；无右键菜单）；托盘回调使用 `NOTIFYICON_VERSION_4` 的 `WM_TRAY` 事件，只处理 `WM_LBUTTONUP`，`NIN_POPUPOPEN` / `NIN_POPUPCLOSE` 被忽略（标准提示由 Explorer 绘制）。注册载荷设置 `NIF_TIP | NIF_SHOWTIP`，`szTip` 固定为 `Battery`，同时作为 UIA 名称；卡片定位依赖 `Shell_NotifyIconGetRect` 获取图标矩形。Windows 可能把新通知区域图标放进隐藏图标区，可在“设置 > 个性化 > 任务栏 > 其他系统托盘图标”启用或从溢出区拖出。
- 刷新间隔（60 秒）和颜色阈值（15/30/50）不可配置；无配置文件、语言切换、历史/统计/告警/监控/更新检查等功能。
- 自启动任务绑定当前登录用户（`InteractiveToken`）和启用时的 exe 绝对路径；移动/重命名 exe 后旧任务会被判为 `Off`，需要在卡片里关闭再打开自启（或重新点击自启）重建任务。任务 XML 状态解析采用简化字符串匹配，若 `schtasks /XML` 输出格式变化或本地化导致标签不匹配会显示 `Unknown`（界面按关闭处理）。
- 日志始终写在 exe 同级目录；若所在目录不可写，日志打开失败后会按 60 秒退避重试，期间日志行丢弃。只保留一个旧日志 `Battery.log.old`。
- 轮询/自启后台线程超时后会被逻辑放弃，但阻塞在内核 I/O 的线程可能继续存活；轮询 worker 有 4 个上限兜底，旧结果由 generation/序号和窗口收件箱丢弃。不要依赖超时后系统线程立即退出。

### 修改代码时注意

- 轮询状态机有多组相互配合的不变量：`poll_generation` 防止迟到 worker 覆盖新状态；`pending_poll` / `pending_rescan` 合并且保持手动刷新语义；`hid_retry_attempts` 仅在物理变化后的轮询结果中消费；所有看门狗释放路径都必须同步清理定时器、状态并发起后续轮询/刷新，避免 `polling` 或自启开关锁死。
- 修改 HID 缓存或 TID 缓存时保留“失败保留旧值 + stale 重试”和并发枚举顺序保护；修改雷蛇协议时同步核对 TID 候选顺序、CRC、长包/多包条件与取整方式。
- 修改托盘或卡片 GDI 代码时注意句柄生命周期和错误回滚：失败时不能销毁可能仍被通知区域使用的 HICON；文字掩码依赖 HFONT 指针和 `forget_masks` 的配合；掩码行跨度必须保持 WORD 对齐；分层窗口仍建议保留双次 `UpdateLayeredWindow` 推送。
- 修改自启流程时保持序号校验、在途查询/设置在 UI 线程串行化、45 秒看门狗和 `delete` 失败后的真实不存在校验；`schtasks` 必须继续用绝对系统路径、超时回收和独占临时 XML 文件。
- 若修改阈值、配色、布局、字体、交互文案或删增截图相关界面，请更新 `README.md`、`assets/preview.png`、`assets/states.png` 以及本文对应章节，保持文档与代码/测试一致。
- 修改后建议至少执行：`cargo fmt --check`、`cargo check`、`cargo test`、`cargo build --release`；若验证 Debug/Release 清单，可分别检查生成的 exe 资源或 `OUT_DIR/app.manifest` 中执行级别。更新便携副本前先退出正在运行的 Battery，再替换 `release\Battery.exe`。


