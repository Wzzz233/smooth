# Fork 审计：托盘补种与 IME/CapsLock 指示

> 审计基线：上游 `fursonek/smooth` v0.6.0（`f8599a8`）
> 当前分支：`feat/ime-pill`（`a028337` + `dc4e943`）
> 审计目标：在不牺牲上游性能与视觉一致性的前提下，确认托盘图标不丢失，并清除反复轮询补种这类低级实现。
> 本文件只记录审计结论与整改方向，不包含代码修改。

## 1. 审计标准

来自 `docs/DESIGN.md` 与 `README.md` 的硬性约束：

1. **任务栏永远可以恢复**：触及任务栏的逻辑必须能承受任意时刻退出（DESIGN 规则 1）。
2. **没有事情发生就不运行**：程序睡在 `GetMessageW`；不为能够主动通知的事情轮询；必须轮询的内容也只在屏幕上显示时轮询（DESIGN 规则 2）。
3. **移动交给合成器**：视图只描述终态，动效由 compositor 完成（DESIGN 规则 3）。
4. **无 Windows 依赖的决策放在 `core` 并有测试**（DESIGN 规则 4）。
5. **不向其他程序注入代码、不安装进程内钩子**（DESIGN 规则 5）。
6. **性能与观感**：空闲时 CPU 0.4–0.9%（16 核之一）、启动 120–150 ms、内存 25 MB 量级；新增 UI 必须沿用现有 palette、排版、圆角、动效与 i18n 约定（README「What it costs」「What it does」，DESIGN「Glass」「Movement」「Painting」）。

## 2. Fork 变更清单

| 提交 | 范围 | 摘要 |
|---|---|---|
| `a028337` | `crates/platform/src/tray.rs` | 启动及 `WM_TIMER` 时跨进程读取 Explorer 通知区域 toolbar，补种已有图标；GUID 请求可绑定到补种条目 |
| `dc4e943` | `platform/ime.rs`（新增）、`shell/{app,jobs,state,views/bar}.rs` | 90 ms 常驻轮询前台 IME/CapsLock，变化时在 pill 显示 1.6 秒指示 |

改动文件之外没有版本号、CHANGELOG、翻译或配置变更。

---

## 3. 托盘补种（`a028337`）

### 3.1 它试图修复的问题

部分程序不响应 `TaskbarCreated`，或只发送 `NIM_MODIFY`；Smooth 接管任务栏后收不到它们完整的 `NIM_ADD`，图标就消失。补种从 Explorer 现有 toolbar 读取 `hwnd / uid / callback / hIcon / tip / hidden` 直接构造 `Icon`。

### 3.2 与目标冲突的结论

**结论：当前实现不能接受。它既违背性能规则，又没有真正保证“托盘图标不丢失”。**

#### P0 — 反复轮询补种属于低级实现，直接违反 DESIGN 规则 2

- `proc()` 的 `WM_TIMER`（`crates/platform/src/tray.rs:635-673`）每 2 秒检查一次，只要 `raised` 或 `restart.tick()` 的 `ask` 非空，就调用 `read_explorer_toolbar`（`tray.rs:646,652,658-669`）。Explorer 抢 Z 序时会在每个 tick 重复全套扫描。
- 启动时 `start()` 同步调用 `read_explorer_icons()`（`tray.rs:707-715`），也在 tray 线程上完成。
- `read_explorer_toolbar` 对每个按钮执行 `SendMessageTimeoutW(..., TB_GETBUTTON, ..., 500ms)`，最多 256 个按钮（`tray.rs:449-473`），再加两次 `ReadProcessMemory`；全在承载 `Shell_TrayWnd` 的消息循环线程上执行。Explorer 卡顿或挂起时可能阻塞数秒到分钟，连带拖慢 `WM_COPYDATA` 图标消息、`TaskbarCreated` 转发和启动就绪，破坏 120–150 ms 启动指标。
- 这正是“没有事情发生也定期醒来 + 重复做重活”的模式，必须删除周期扫描，改为**一次性、事件驱动、离线程**。

#### P0 — 现有补种路径仍会造成图标丢失、重复和残留

1. **GUID 图标无法完整对齐**
   - `apply()` 的补种回退匹配要求 `r.hwnd != 0`（`tray.rs:154-157`），但代码注释明确说明按 GUID 命名的程序后续 MODIFY 可能不带 `hwnd`（`tray.rs:181-182`）。
   - 补种条目 `guid == 0`。当程序发来 `hwnd == 0` 的 GUID 请求时：
     - `NIM_MODIFY` 找不到条目，返回 `None`，图标状态不再更新（可能缺失/错误）；
     - `NIM_ADD` 新增 `guid != 0` 条目，原补种条目残留成重复图标；
     - `NIM_DELETE` 按 GUID 只匹配 `guid == guid` 的条目，删不掉补种条目；只有宿主窗口销毁后 `retain(IsWindow)` 才清除（`tray.rs:650`）。
   - `SETVERSION` 分支（`tray.rs:163-166`）不做 GUID / `pin_key` 绑定，现代版本图标可能一直以 `version = 0` 的旧点击协议交互，右键/左键行为可能异常。
2. **`pin_key` 会在运行中变化**
   - 补种条目 `pin_key` 由 `pin_key(r, false)` 生成（`app:<exe>:<uid>` / `class:...`，`tray.rs:533`），收到 GUID 请求后被改成 `guid:<hex>`（`tray.rs:177-180`）。
   - `cfg.bar.tray_pins` 按字符串匹配（`crates/shell/src/views/bar.rs:239-241`），用户固定过的图标会因此掉出 bar；反过来历史 `guid:` 固定项在绑定前也匹配不上。
3. **`merge_seeded` 只增不改**
   - `tray.rs:585-594` 只检查 `hwnd + uid` 是否存在，存在就跳过。已有条目若缺少图标、tip 或隐藏状态，补种数据不会补全；同一 `hwnd+uid` 但 `guid` 不同的旧条目也会阻止刷新。
4. **`hidden` 过滤可能让补种图标在 Smooth 中不可见**
   - 补种用 `btn.fs_state & TBSTATE_HIDDEN` 作为 `hidden`（`tray.rs:541`），而 Smooth UI 的 `Icon::available()` 要求 `!hidden`（`tray.rs:33-35`、`views/quick.rs:15`、`views/bar.rs:240`）。
   - 如果 Windows 溢出区域 toolbar 的按钮带有 hidden 状态，这些图标补种后依然不会出现在 Smooth 的托盘/固定项里——对用户来说仍是“图标丢失”。
   - 另外 `read_explorer_icons` 过滤 `icon.of_windows()`（`tray.rs:574`）对 `guid == 0` 的补种条目永远为 false，是无效判断（系统图标实际靠 `owner_pid == explorer pid` 排除）。
5. **读取结果依赖 x64 逆向布局且失败静默**
   - `TbButton64` / `ExplorerTrayData`（`tray.rs:414-435`）硬编码 x64 布局；`TRAYDATA` 的 `reserved0 / reserved1 / hicon` 偏移未做运行期校验，测试只断言 `size_of == 32`（`tray.rs:935-944`）。
   - Win11 不同版本/溢出区域的 `TrayNotifyWnd → SysPager → ToolbarWindow32`、`NotifyIconOverflowWindow` 路径不保证一致；`OpenProcess` 权限不足、`from_hicon` 失败、`ReadProcessMemory` 失败都直接跳过，无日志无回退，表现就是图标继续缺失。
6. **tooltip 读取方式错误**
   - `tray.rs:503-512` 把 `TBBUTTON.i_string` 当作远端字符串指针并固定读取 512 字节。`iString` 常规是字符串索引（小整数），`ReadProcessMemory` 会失败并得到空 tip；若确为指针，跨页定长读取也可能整次失败。补种图标的 tooltip 很可能是空的（UI 回退为 "App in the background"）。
7. **启动时机会丢失补种点**
   - 只在 `start()`、`raised`、`ask` 非空时补种；其他时刻新出现在 Explorer 的图标不会被发现，而未命中的 `NIM_MODIFY` 又不会触发补种，仍有缺口。

#### P1 — 结构与 CI 风险

- CI 使用 `RUSTFLAGS: -Dwarnings`、`clippy --all-targets`（`.github/workflows/ci.yml`）。两个私有 FFI 结构体中从未读取的字段（`i_bitmap`、`id_command`、`fs_style`、`reserved`、`reserved0`、`reserved1`）很可能触发 `dead_code` 警告；本次审计未编译，需本地 `cargo clippy` 确认。
- `seed_from_explorer_live`（`tray.rs:935-944`）在 `cargo test` 中直接读取真实 Explorer，只断言结构体大小：既不能在无桌面/无权限环境稳定通过，也不验证布局偏移与解析逻辑，应改为纯解析单元测试，live 测试标记 `#[ignore]`。
- 每次补种对每个图标调用 `pin_key` → `process_path`（`tray.rs:56`，`OpenProcess + QueryFullProcessImageNameW`），同一进程会重复查询；且全在 tray 线程上。

### 3.3 必须达到的整改方向

1. **删除 `WM_TIMER` 中的补种**：周期扫描一律去掉，补种不再依赖定时器。
2. **只保留一次性、事件驱动的触发点**：
   - 启动后一次（读取已有图标必须解决的历史状态，无轮询）；
   - Explorer 任务栏窗口变化（Explorer 重启 / 新 `Shell_TrayWnd`）时一次，可按 Explorer taskbar HWND 去重；
   - 收到未知图标的 `NIM_MODIFY` / `NIM_DELETE` / `NIM_SETVERSION` 时触发一次“按需补种”（先转发给 Explorer，再读取），并做短时间去抖；这刚好覆盖“只发 NIM_MODIFY 的程序”这一原始故障场景。
3. **把跨进程读取移出 tray 消息循环线程**：worker 完成后通过 `Post<Event>` 回主线程合并，并带 generation/epoch 防止旧结果覆盖新列表；启动路径不等待它。
4. **补齐状态机修正**：补种条目在 ADD/MODIFY/DELETE/SETVERSION 上都能按 GUID 或无 `hwnd` 请求正确匹配；`pin_key` 一旦分配不再漂移；`merge_seeded` 对已存在条目刷新 icon/tip/hidden；明确删除/去重规则，避免残留。
5. **降低读取风险**：校验 TBBUTTON/TRAYDATA 字段偏移；用 `TB_GETBUTTONTEXT` 或按长度安全读取 tip；失败时保留旧状态而不是静默丢；缓存 PID→exe 路径；按需读取，不扫描 256 个按钮之外的内容。
6. **保证不丢图标**：不把 overflow 图标误判为 `hidden` 后从 Smooth UI 排除；保留无 icon 条目的占位行为与重试机会；不因结构读取失败就永久跳过。
7. **测试**：把解析/合并/匹配抽成不触 Windows 的纯逻辑并单测（参考 DESIGN 规则 4），覆盖无 `hwnd` 的 GUID 全套 ADD/MODIFY/SETVERSION/DELETE、`pin_key` 稳定、重复补种去重。

---

## 4. IME / CapsLock 指示（`dc4e943`）

### 4.1 功能与现状

- `platform/ime.rs` 每 90 ms 查询一次前台窗口线程的键盘布局、CapsLock 状态和 `ImmGetDefaultIMEWnd` 的 IME open/conversion 状态（`ime.rs:116-169`）。
- `App::new` 无条件启动该线程（`shell/src/app.rs:349`），状态变化时发送 `Msg::Ime`，设置 `ime_until = now + 1600 ms`（`app.rs:983-986`），新增 `Pill::Ime` 且仅低于音量（`state.rs:605-606`）。
- UI 在 `views/bar.rs:722-751` 绘制 badge、语言名、`全`、`CAPS`；点击整块 pill 打开 Home（`bar.rs:131`）。

### 4.2 与目标冲突的结论

**结论：视觉基础方向正确，但轮询实现不可接受，且状态读取可靠性不足。**

#### P0 — 90 ms 永久轮询直接违反 DESIGN 规则 2 与 README 性能指标

- `ime::watch` 是 `loop { sleep(90ms); current() }`（`ime.rs:151-169`）：约 11 次/秒永久唤醒，且每次最多发 2 个跨进程同步 `SendMessageTimeoutW`（各 50 ms 超时，`ime.rs:136-142`），即使处于无输入、全屏视频、游戏、`--try` 或用户不需要该提示时也一直运行。
- 后台线程只要前台 IME 窗口响应慢，每轮可阻塞 100 ms；还会阻止线程真正休眠，直接拉高空闲 CPU/电量开销，与 README “Processor while nothing is touched 0.4–0.9%” 的目标冲突。
- 必须改为事件驱动：状态只在**可能变化的事件**发生时读取，不常驻轮询。

  - 前台切换：已有 `wins::watch` 的 `EVENT_SYSTEM_FOREGROUND` WinEvent（`platform/wins.rs:553-622`，`WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS`），无需新钩子即可复用。
  - 同一前台的 IME/CapsLock 切换：复用现有低层键盘来源（`platform/keys.rs` 已有 `WH_KEYBOARD_LL` 状态机；或事件驱动的 Raw Input），仅在 CapsLock / IME 切换相关按键上读取状态；不要因此把常驻轮询换到另一个线程。
  - 查询结果按前台 HWND/线程缓存，只读一次；查询失败沿用旧状态。

#### P0 — CapsLock 读取方式不可靠

- `ime.rs:129` 在工作线程调用 `GetKeyState(VK_CAPITAL)`。`GetKeyState` 的键盘状态与调用线程消息队列同步，而该线程从不读取自己的消息队列（只 `sleep` 和向其他窗口发消息），很可能长期返回陈旧值，CAPS 指示不更新或恒为 false。
- 应改用 `GetAsyncKeyState(VK_CAPITAL)` 或在有消息循环的宿主线程/消息窗口读取；这是需真机验证的缺陷。

#### P0 — IME 状态误判会制造错误提示

- `ImmGetDefaultIMEWnd` + `WM_IME_CONTROL` 属 IMM32 路径，纯 TSF / UWP / 部分现代输入法或浏览器可能不通过它报告状态。
- 前台窗口属于管理员进程时，UIPI 可能阻止 `SendMessageTimeoutW`；超时或失败时代码把 `open = false, conversion = 0` 当真实状态（`ime.rs:136-142`），会错误显示“英”并弹出 pill。
- 读取失败必须与“IME 关闭”区分：区分 `Option`/错误，失败保留上次状态，不触发 pill。

#### P1 — UI / 行为与上游约定的一致性

- **视觉**：复用 `Flow`、`Palette`、`c.accent.alpha(0.22)`、`c.warn.alpha(0.20)`、26 px 圆角徽章与 46 px pill 高度，与 Volume/Toast 的绘制方式一致，基础观感符合上游。`views/mod.rs:136-142` 使 `Pill::Ime` 状态变化原地重绘，不会破坏动效。
- **不好/需改**：
  - `全`、`CAPS` 及语言名称硬编码（`ime.rs:41-103`、`views/bar.rs:739,743`），未走 `tr()` 与语言文件；“全”在日文 fullshape 下也会出现，语义/本地化不一致。
  - 优先级仅低于 Volume、高于 Toast/Shot/Code/Timer（`state.rs:605-606`），1.6 秒内会遮挡截图、验证码、通知等重要 pill。
  - 全屏视频时 `news()` 抑制自动弹出（`app.rs:1552`），但 `pill()` 仍可返回 `Pill::Ime`，与其他 pill 的行为不完全对称。
  - 点击 IME pill 绑定为 `Act::Toggle(What::Home)`（`views/bar.rs:131`），与“输入法状态”语义无直接关系；无障碍文案 `"label · badge"` 可用，但最好明确。
  - 仅 2 个纯函数单测（`ime.rs:175-206`），缺少事件触发、失败回退、去抖/并发测试。

### 4.3 必须达到的整改方向

1. 删除常驻 90 ms 轮询线程和跨进程定时消息；改为复用 `wins::watch` 前台事件 + 键盘事件驱动读取，空闲时零唤醒。
2. 区分查询失败与关闭状态；失败保留上次结果；UIPI/TSF 限制写入已知限制或提供可用回退。
3. CapsLock 使用可靠 API（`GetAsyncKeyState` 或消息循环线程）。
4. 调整优先级，避免覆盖更高价值的 Toast/Shot/Code；只在实际展示时触发重绘/尺寸更新（已有 `Tick::Pill` 可复用）。
5. 文案走 i18n（至少 `CAPS`/`全` 的说明），配色/尺寸/动效继续沿用现有组件；`Pill::Ime` 的点击动作改成语义明确的行为或保持与 Media 一致但补文档。
6. 补只依赖 `core` 的状态映射与事件决策单测；Windows 查询保持薄封装。

---

## 5. 验收清单（整改完成后逐项核对）

- [ ] `tray.rs`、`ime.rs` 中不存在常驻 `sleep` 轮询或 `WM_TIMER` 周期补种；所有状态变化由事件触发。
- [ ] 空闲 CPU 回到上游基线（16 核之一 0.4–0.9%），启动无明显新增延迟，tray 线程不执行跨进程读取。
- [ ] 托盘：不响应 `TaskbarCreated`、只发 `NIM_MODIFY`、按 GUID 且省略 `hwnd`、`NIM_SETVERSION`、删除/重启 Explorer、溢出区域、管理员进程图标均不丢失、不重复、不残留；固定项 `pin_key` 全程稳定。
- [ ] IME：前台切换、中文/日文/韩文切换、CapsLock、查询失败/超时、UIPI/TSF 应用下状态正确且不误弹；无轮询开销。
- [ ] UI：与现有 pill 一样使用通用组件、palette、i18n、动效；不遮挡更高优先级 pill。
- [ ] `cargo fmt --check`、`cargo clippy --workspace --all-targets --locked`（`-Dwarnings`）、`cargo test --workspace --locked` 通过；live 测试已隔离为 `#[ignore]`。

## 6. 审计结论

- 托盘补种解决了症状，但当前“定时器反复扫描 + tray 线程同步跨进程读 + 不完整的 GUID/`pin_key`/隐藏态处理”既违反性能原则，也仍会丢失或重复图标，**不能作为最终方案合入**；需要重做为一次性、事件驱动、异步扫描的状态机。
- IME 指示的视觉接入方式符合上游结构，但 90 ms 永久轮询和 `GetKeyState`/IMM32 查询可靠性问题，**同样不能按现状合入**；需要改为复用现有前台/键盘事件驱动并按需查询。
- 以上问题修改并满足第 5 节验收清单前，本 fork 分支不应视为达到“保留原仓库高性能与美观性、且不丢托盘图标”的目标。

---

## 7. 整改结果与审计口径核验（v0.6.1）

### 7.1 实机核验对原审计口径的修正

1. **`TBBUTTON.i_string` 在 Windows 11 实机并非空字符串**：在当前主机（Windows 11 x64）运行 `seed_from_explorer_live` 读出 19 个真实图标（含 NVIDIA 提权进程），全部 `img=true`、`hidden=false`，且完整返回中英文/emoji/多行 tooltip，耗时 ~10 ms。仍按更稳妥的方案改为优先 `TB_GETBUTTONTEXTW`（写入远端缓冲区）、失败再按指针回退读取。
2. **`GetAsyncKeyState(VK_CAPITAL)` 不适合判断 CapsLock 开关态**：它报告按下状态而非可靠的锁存位。整改改为在拥有消息队列的主线程启动时 `sync_caps()` 初始化，并由现有 `WH_KEYBOARD_LL` 钩子在非重复 `VK_CAPITAL` 按下时原子翻转；无钩子模式下再回退到带队列线程的 `GetKeyState`。
3. **`news(full)` 已在全屏视频时抑制 `Pill::Ime`**：`crates/shell/src/app.rs` 中 `Pill::Ime` 原本就在 `!full && (...)` 分支内，与 `Toast`/`Shot`/`Code` 对称。
4. **语言名称保持原生自称（endonyms）**：如 `简体中文`、`Deutsch`、`Français`、`English`，与 `crates/core/src/lang/*.txt` 的 `@name` 约定一致，不做二次翻译。
5. **已知系统边界**：Explorer 的 32 字节 `TRAYDATA` 不含 GUID，因此当程序在省略 `hwnd` 的情况下发来 GUID 请求时，无法仅凭 `TRAYDATA` 匹配尚未见过任何带 `hwnd` 请求的补种条目；一旦收到过任意一次带 `hwnd` 的 `ADD/MODIFY/SETVERSION`，后续无 `hwnd` 的 GUID 请求即可完整命中。

### 7.2 已落地修改

- **托盘补种（`crates/platform/src/tray.rs`、`crates/shell/src/{input,views/bar,views/quick}.rs`）**
  - 移除 `start()` 同步扫描和 `WM_TIMER` 中的周期扫描；改为独立后台线程 `tray-seed`（空闲阻塞在 `mpsc::recv()`），通过 `WM_APP_SEEDED` 和 generation 序号回到 tray 线程合并。
  - 仅在启动后一次、Explorer taskbar HWND 变化、`Restart::tick` 收尾有 `ask`、以及未知图标的 `NIM_MODIFY`/`NIM_DELETE`/`NIM_SETVERSION` 到达（带 1.5 s `SeedGate` 去抖）时触发。
  - `SETVERSION` / `ADD` / `MODIFY` 统一通过 `bind_guid` 绑定 GUID 并保留 `legacy_pin_key`；新增 `matches_pin` / `effective_pin_key`，确保固定前后的 `app:` 与 `guid:` key 均不会掉出 bar 或无法取消固定。
  - 新增 `dedup_seeded`（主栏/溢出栏任一可见即视为非隐藏）与 `merge_seeded`（补全缺失的 icon/tip/callback，刷新未确认的补种条目但不覆盖在线条目）。
  - 缓存 PID→exe 路径；保留 `image: None` 的补种占位供后续 `NIM_MODIFY` 命中；为 x64 结构体添加 `offset_of!` 单测；将 `seed_from_explorer_live` 标记为 `#[ignore]`；修复 FFI 结构体 `dead_code` 风险。
- **IME / CapsLock（`crates/platform/src/ime.rs`、`crates/platform/src/keys.rs`、`crates/shell/src/{app,state,views/bar}.rs`、`crates/core/src/lang/*.txt`）**
  - 删除 90 ms 永久轮询循环，改为复用 `wins::watch`（`Change::Foreground`）与 `keys::hook`（仅在 CapsLock/IME 相关按键上发送非阻塞 `try_send`）驱动的空闲零唤醒 worker，并做 50 ms 合包去抖。
  - 仅对 CJK 布局（0x04/0x11/0x12）发起跨进程 `WM_IME_CONTROL` 查询；引入 `QueryIme::{NotNeeded, Ok, Failed}` 与 `Tracker`，查询失败或受 UIPI 阻塞时保留旧状态，绝不误判为 `英` 误弹。
  - 下调 `Pill::Ime` 优先级至 `Volume` / `Shot` / `Toast` / `Code` 之后、`Timer` / `Media` / `Next` / `Agents` / `Idle` 之前。
  - 将 `全` 改为 `tr("Full")` 并补齐全部 15 个非英语语言目录，无障碍文案同步包含 `Full` / `CAPS`。
  - 补充 `Tracker`、按键过滤、CJK 判定、`SeedGate`、GUID `SETVERSION`/`DELETE`/pin 稳定性、`dedup`/`merge_seeded`、以及 `Pill::Ime` 优先级单测。
