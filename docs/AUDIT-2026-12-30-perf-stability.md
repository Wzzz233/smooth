# Smooth Rust 仓库只读审计：性能与稳定性

- 审计日期：2026-12-30
- 修改者：Wzzz233（Claude Code 协助整理）
- 审计基线：`eddcb43 fix(ime): query focused child window via GetGUIThreadInfo`
- 范围：`crates/shell`、`crates/platform`、`crates/core`、`crates/compose`、`crates/shapes`、`crates/motion` 的非测试代码
- 约束：只读审计，未修改任何业务代码；忽略测试代码与固定小规模数据场景

## 结论摘要

- 未发现 P0（正常路径立即崩溃、死锁或必然 OOM）。
- 仓库没有 `async` 运行时（无 `async fn` / tokio），因此“async 中混用同步阻塞调用”一项不适用；跨 `.await` 持锁也不适用。
- 未发现可证实的死锁；锁临界区普遍很短，例外见 P1-6、P1-7。
- 找出的主要风险集中在：跨进程/外部数据进入 `unsafe` 与解码边界（P1-1、P1-2、P1-3）、每帧/每键热路径上的重复计算与分配（P1-4、P1-5、P2-4~P2-12）、以及常驻轮询与无界后台线程（P1-6、P1-8、P2-15~P2-18）。
- P1：8 项；P2：18 项。

---

## P1（高优先级）

### P1-1 [稳定性 / unsafe] `WM_COPYDATA` 转发 AppBar 消息时信任跨进程字段与共享块大小

- 位置：`crates/platform/src/tray.rs:431-486`（入口 `tray.rs:747-755`；`ChangeWindowMessageFilterEx(..., WM_COPYDATA, MSGFLT_ALLOW, ...)` 在 `tray.rs:882`）
- 根因：`forward_appbar` 只检查 `cbData`、`data.size` 是否为结构体大小以及 `shared/source_pid != 0`，随后直接用调用方给出的 `msg.shared` 与 `msg.source_pid` 调用 `SHLockShared`，再用 `SHAllocShared(old, 40, explorer_pid)` 从 `old` 读取 40 字节，并在返回后 `copy_nonoverlapping(back, old, 40)` 向 `old` 写入 40 字节。没有校验发送消息的窗口/进程是否就是 `msg.source_pid`，也没有校验共享块实际大小是否达到 40 字节。
- 影响：同用户会话内任意进程（或错误消息）发送伪造的 `dwData == 0` `WM_COPYDATA`，可让宿主在共享内存上越界读写，导致访问冲突或内存损坏。
- 修复建议：用 `wParam`（发送窗口 HWND）取得 PID 并与 `msg.source_pid` 比对，同时校验窗口归属；不要假设 `old` 至少有 40 字节，校验失败直接回退 `forward(...)`；拷贝回写仅在确认新块/旧块大小后执行。

### P1-2 [稳定性 / unsafe] 窗口过程对 `PBT_POWERSETTINGCHANGE` 的 `lParam` 未判空、未判长度

- 位置：`crates/shell/src/win.rs:247-254`
- 根因：`let s = &*(l.0 as *const POWERBROADCAST_SETTING);` 直接解引用 `lParam`，读取 `s.PowerSetting` 后无检查地取 `s.Data[0]`，既未检查 `l.0 != 0`，也未检查 `s.DataLength >= size_of::<u32>()`。
- 影响：格式不正确或 `lParam == 0` 的 `WM_POWERBROADCAST` 会在 UI 线程窗口过程内触发空指针/越界读，直接崩溃；此时正常退出流程来不及恢复任务栏。
- 修复建议：先检查 `l.0 != 0`，再检查 `s.DataLength as usize >= size_of::<u32>()` 且 `PowerSetting` 匹配后才读取 `Data[0]`。

### P1-3 [稳定性 / OOM] 外部图片与剪贴板数据在限额检查前被整块拷贝/按头部尺寸分配

- 位置：
  - `crates/platform/src/image.rs:78-99`（`copy_out`，仅当 `max > 0` 才限尺寸）
  - 调用方 `crates/platform/src/clipboard.rs:260` 与 `crates/shell/src/jobs.rs:155` 使用 `image::decode(&b, 0)`
  - `crates/platform/src/clipboard.rs:67-85`（`copy` 按 `GlobalSize` 整块 `to_vec`）、`clipboard.rs:128-147`、`clipboard.rs:167-199`（`dib` 允许 20000×20000）
  - `crates/platform/src/clipboard.rs:69-70`（`LONGEST` 在完成 `Vec<u16>`/`String` 转换后才检查）
- 根因：`max == 0` 时 `copy_out` 直接用图片头里的 `w/h` 执行 `vec![0u8; w*h*4]`；剪贴板 `copy()` 对任意 `HGLOBAL` 先整体复制再判断大小；DIB 上限 20000×20000 经 `from_hbitmap` 会分配约 1.6 GB。
- 影响：其他进程在剪贴板放入超大文本、PNG（含伪造超大头部）或 DIB，即可让剪贴板监听线程/UI 进程产生数 GB 瞬时分配，触发分配器 abort（Rust OOM 直接终止进程）或长时间卡顿。
- 修复建议：在 `copy_out`/`from_hbitmap` 统一强制像素总数上限，并用 `checked_mul` 计算字节数；`copy()` 在 `GlobalSize` 超过格式上限（文本/PNG/DIB 分别设限）时直接拒绝，文本先截断再转换；`dib` 的尺寸上限改为像素预算而非 20000×20000。

### P1-4 [性能] 滚动列表每个可见条带都从第 0 项重画整个视图，且离屏项先做分配与 spot 注册

- 位置：
  - `crates/shell/src/surface.rs:94-134`（`Body::paint`，`for i in from..=to` 每次调用整个 `views::body`，`again` 时重画所有可见条带）
  - `crates/shell/src/views/clips.rs:103-110, 149-166`（`choice()` 在 `sees` 检查之前执行 `title(i)`、`ago()`、`format!`、`ui.spot`）
  - `crates/shell/src/views/start.rs:102-137`（`body` 遍历全部应用，`tile()` 在可见性检查前完成 `app_name`/`spot`）
  - `crates/shell/src/views/home.rs`、`crates/shell/src/views/quick.rs` 的 `body` 同样无条件为所有项建 spot
  - 放大点：`crates/shell/src/uia.rs:115` 的 `page.order()` 与 `uia.rs:126-136` 遍历全部 spot（含离屏项）
- 根因：`Body::paint` 以 `p.inner(rect(0, -y, ...))` 方式把整份视图平移到条带中裁剪绘制；`Painter` 内的 `sees()` 只能省掉最终绘制，视图代码在此之前已经为所有项创建字符串、`Spot` 并写入 `out.spots`。
- 影响：设可见条带数为 k、列表项数为 N，每次重绘约 O(k·N) 次字符串分配和 N 次 spot 压入；滚动到新条带时单次 O(N)。Start 应用列表、Clips（150+ 项）、Home 列表和 Quick 列表在键入/刷新时都会明显放大 UI 线程开销，并连带放大 `uia::publish` 的节点构建量。
- 修复建议：为 `views::body` 传入当前条带的可见 y 区间，只遍历落在 `[y, y + h)` 的项（或按行/列计算可见下标范围）；把 `title()/ago()/format!/ui.spot()` 放到可见性判断之后；`spot` 仅对可见项注册。

### P1-5 [性能] 拖动 Tint / IconSize 滑块时每个鼠标移动事件克隆整个 Config 并触发全量重绘与重建

- 位置：`crates/shell/src/input.rs:552-553`（由 `input.rs:166-169` 的 `Grab::Slide` 在每次移动时调用 `slide_to`）；`crates/shell/src/app.rs:2161-2240`（`App::set`）
- 根因：`Slide::Tint` / `Slide::IconSize` 走 `self.set(...)`；`set()` 每次调用 `self.st.cfg.clone()` 两次做前后比较，执行 `repair()`，`Tint` 还会调用 `look()`（其中 `util::typed_languages()` 每次获取键盘布局列表并生成字符串、更新 palette/locale）并调度 `Tick::Restyle`，最后设置 `dirty = topic::ALL`。
- 影响：拖动滑块期间 125 Hz 级鼠标事件带来持续的双份配置深拷贝、全页重绘和 DirectComposition 页面重建，容易卡顿并显著抬高瞬时 CPU/分配。
- 修复建议：为实时滑块提供不经过通用 `set()` 的路径：直接修改目标字段并只标记受影响的 topic；`IconSize` 先更新尺寸再在松开时（或经 `later` 合并后）持久化；`Tint` 直接更新 palette 与阴影参数，避免整份 Config 克隆与 `look()` 的全部重算。

### P1-6 [性能 / 稳定性] 限额刷新每 60 秒新建线程且无在途保护，`fetched` 持全局锁跨阻塞网络请求

- 位置：`crates/shell/src/app.rs:694-696`（`Tick::Limits` 每 60 秒调用 `jobs::limits`）；`crates/shell/src/jobs.rs:409-455`（`limits` 每次 `util::thread` 新建线程）；`jobs.rs:457-467`（`fetched`）
- 根因：`limits()` 每次触发直接 `thread("limits", ...)`，没有 in-flight 标记或代次校验；自定义来源 `cfg.sources` 在工作线程里串行执行 `os::web::get`，而 `fetched()` 在整个缓存查找、`os::web::get(url)`（WinHTTP 超时 5/5/5/10 秒）期间始终持有 `static KEPT: Mutex`。慢源/离线时上一线程尚未结束，下一轮 60 秒定时又启动新线程；旧线程结果返回后除 `codex_since` 外没有代次保护。
- 影响：慢速或离线网络下有界之外的线程/内存增长，多个工作线程堆在 `KEPT` 锁上；迟到的 `Msg::Limits` 可能覆盖较新的账户数据。
- 修复建议：加入原子代次/在途标志，上一轮未结束则跳过或延后本轮；`fetched` 只在读取/写入缓存时短期持锁，网络请求在锁外完成；`Msg::Limits` 携带代次并在 UI 端丢弃过期结果。

### P1-7 [稳定性 / 启动性能] 核心存储层在 UI 线程同步重试与 fsync，且持全局锁做重命名

- 位置：`crates/core/src/store.rs:15-38`（`read` 对 `[0, 50, 150, 400, 900]` ms 逐个 `sleep` 重试）；`store.rs:54-72`（`write_atomic` 在持有 `UNREAD` 锁时执行 `rename`，`UNREAD.lock().unwrap()`）；调用方 `crates/shell/src/app.rs:269, 278-281, 352, 2071`（启动时连续加载 7 个文件）与 `app.rs:2243-2261`（`Tick::Save`）
- 根因：任一文件被同步盘/杀毒/备份短暂占用时，`read` 会在调用线程（启动阶段即 UI 线程）最多睡 1.5 秒再放弃；启动依次加载多个文件最坏可叠加数秒。保存路径每个文件都做 `sync_all()` 原子写，也在 UI 线程执行。
- 影响：启动指标（目标 120–150 ms）可能被拉长数秒；保存时卡住消息循环。`UNREAD` 的 `.unwrap()` 在任一线程 panic 导致锁中毒后，后续保存/读取会连续 panic。
- 修复建议：启动读取不在 UI 线程做长重试（或把总等待上限压到几十毫秒并异步重试）；`write_atomic` 仅在锁内判定/维护 `UNREAD`，`rename` 放到锁外；使用 `lock().unwrap_or_else(|e| e.into_inner())` 或去掉 Poison 依赖；`sync_all` 可移至工作线程或批量保存。

### P1-8 [性能 / 设计约束] 托盘线程保持永不停止的 2 秒定时器，空闲时也做跨进程查询

- 位置：`crates/platform/src/tray.rs:891`（`SetTimer(Some(h), RAISE, 2000, None)`）；`tray.rs:802-837`（`WM_TIMER` 处理）；`tray.rs:490-499`（`lend_tasks`）；`crates/platform/src/taskbar.rs:23-39`（`explorer_bars`）
- 根因：每 2 秒 `WM_TIMER` 都会执行 `lend_tasks` → `explorer()` → `explorer_bars()`：两轮 `FindWindowExW` 遍历 `Shell_TrayWnd`/`Shell_SecondaryTrayWnd`，对每个候选调用 `process_path(pid)`（`OpenProcess` + `QueryFullProcessImageNameW` + `CloseHandle` 并转小写），随后还会执行 `FindWindowW`、对图标列表 `retain(IsWindow)`、`restart.tick` 和 seed gate 判断；即使没有图标变化或挂起重启也在重复执行。
- 影响：违反 DESIGN 规则 2（没有事情发生时不定期醒来）；空闲常驻 0.5 Hz 的跨进程句柄打开与窗口枚举，增加基线 CPU/句柄活动，也违背 0.4–0.9% 空闲 CPU 目标。`docs/AUDIT.md` 已记录该模式，当前代码仍保留周期定时器。
- 修复建议：改为事件驱动（`TaskbarCreated`/Explorer 窗口变化/`EVENT_OBJECT_SHOW` 等触发 Z 序修复），仅在存在挂起的 seed/restart 时启用一次性短定时；缓存 Explorer 栏窗口与 PID，避免每 tick 重查进程路径。

---

## P2（中优先级）

### P2-1 [稳定性] ICS 时长与事件结束时间存在未检查的 `i64` 加法

- 位置：`crates/core/src/ics.rs:160-185`（`length`）、`ics.rs:240`（`start + l`）、`ics.rs:254`（`s + len`）
- 根因：`length()` 用 `checked_add/checked_mul` 解析时长，但解析结果与 `start` 相加、以及 `s + len` 均未做溢出检查。`DURATION:P106751991167300D` 这类值可通过解析，与正常 `DTSTART` 相加即溢出。
- 影响：debug/开启溢出检查时日历工作线程 panic，日历刷新中断；release 下静默回绕，得到负数或异常大的 `end`，错误影响事件筛选。
- 修复建议：`start.checked_add(l)`、`s + len` 改为 `checked_add`/`saturating_add`，放不下时跳过该事件；`end.or(length)` 的差值同样用 `saturating_sub`。

### P2-2 [性能 / 算法] T3 Code agents 的父链查找为 O(n²)~O(n³)

- 位置：`crates/core/src/agents.rs:92-102`
- 根因：对每个“等待中”的 helper，最多执行 `rows.len()` 次循环，每次 `rows.iter().find(|p| p.id == top.parent)` 线性扫描；找到根后又在 `out.iter_mut().find(...)` 线性查找。
- 影响：`rows` 由外部 T3 Code 状态文件提供，线程数多且大量 helper 等待时，每次 `jobs::agents` 轮询都会产生平方/立方级比较。
- 修复建议：先建 `HashMap<&str, &Row>` 做父链查表并带 visited/深度限制；再建 `id -> out 下标` 映射完成根线程阶段更新。

### P2-3 [性能] Clips 搜索每次键入都重新折叠所有条目的全文

- 位置：`crates/core/src/stash.rs:117-135`（`StashItem::words`）、`stash.rs:256-267`（`Stash::find`）；调用链 `crates/shell/src/input.rs:777-782` → `crates/shell/src/clips.rs:140-147`
- 根因：`find()` 对每个条目调用 `words()`，为 `Text` 截取/复制 20,000 字符后逐字符 `fold`（`fold` 内部调用 `to_lowercase`），并叠加多次 `format!`/`+=`；`Files`/`Code` 分支甚至未截断。该路径在 `Field::Clips` 每次字符输入时同步执行。
- 影响：满容量 Stash（150 条文本 + 置顶项）且包含长文本时，每次按键都可能分配/折叠数 MB 字符并做数百次堆分配，带来输入延迟。
- 修复建议：为 `StashItem` 预存或在插入/变更时惰性缓存折叠后的搜索文本；对 `Files`/`Code` 同样截断；查询只追加字符时可复用上一次过滤结果。

### P2-4 [性能] 窗口列表更新时 `match_app` 对每个候选应用反复做小写化与字符串切分

- 位置：`crates/core/src/tasks.rs:105-119`；`crates/shell/src/app.rs:1427-1467`（`App::windows`）；`crates/platform/src/wins.rs:130-150`（`Lister::list`）
- 根因：`match_app` 在精确匹配失败后，对每个应用执行 `split(a.1)` 两次（每次生成两个小写 `String`），而 `App::windows` 对每个未按 AUMID 命中的窗口调用它；同一循环内还有 `st.apps.iter().any(...)` 的 O(窗口数×应用数) 扫描。`Lister::list` 每次窗口事件会对每个窗口克隆缓存的 `Owner` 两个 `String`，并对每个可见窗口 `class()` 分配字符串。
- 影响：窗口切换/焦点变化触发的列表更新在应用列表较大、存在若干未知 exe 窗口时产生大量临时字符串分配和 O(W×A) 比较。
- 修复建议：为应用列表预计算小写目标路径组件/哈希映射，`match_app` 用无分配的 `eq_ignore_ascii_case` 与预切分结果比较；`App::windows` 用临时 `HashSet` 判断 `apps` 是否存在；`Lister` 用 `Arc<Owner>` 或借用返回，避免每窗口克隆。

### P2-5 [性能] Home 月历每个日期格重复调用 `st.agenda(d)` 多次，每次都扫描并克隆所有事件

- 位置：`crates/shell/src/views/home.rs:395-403`；`crates/shell/src/state.rs:654-665`（`State::agenda`）
- 根因：每个日期格循环条件 `0..st.agenda(d).len().min(3)`、循环体内再次 `st.agenda(d).len().min(3)`，共调用约 4 次；`agenda` 每次全量过滤 `events/own` 并 `clone` 每条匹配事件的 `title/place`、排序。月历最多 42 格，单次绘制约 168 次全量扫描。
- 影响：Home 的每次重绘（分钟跳秒、计时器每秒、输入动态）都承担 O(天数×事件数) 的事件扫描和字符串克隆。
- 修复建议：一次绘制前先把事件按日期索引/聚合，日期格只读取数量；圆点判断不需要构造完整 `title/place`，可用只计数的轻量查询。

### P2-6 [性能] Clips 文本标题与正文预览在截断前做全量字符串处理

- 位置：`crates/core/src/stash.rs:98-107`（`StashItem::line` 取前 400 字符后 `split_whitespace().collect::<Vec<_>>().join(" ")`）；`crates/shell/src/views/clips.rs:155-157, 160-166`；`crates/shell/src/views/clips.rs:339-342`（`replace('\t', "    ")` 后再 `take(1600)`）
- 根因：`line()` 每次调用都新建 400 字符前缀、`Vec<&str>` 再 `join`，且 `choice()` 在可见性判断前调用；正文预览先把可能达 1.5 MB 的整段存储文本做 `replace`（整串扫描并分配），之后才 `take(1600)`。
- 影响：选中的长文本在 Clips 每次重绘都产生大块临时分配；列表项即使离屏也支付 `title()` 分配成本。
- 修复建议：先按字符数截断再做制表符替换与拼接；为 `StashItem` 缓存展示标题（变更时失效）；把标题构造移到可见性检查之后。

### P2-7 [性能] 每次刷新都构建完整无障碍树，未监听时也无条件执行

- 位置：`crates/shell/src/uia.rs:105-158`（`publish`）；调用点 `crates/shell/src/app.rs:506-508`
- 根因：`publish` 遍历每个可见 surface 的 `page.order()` 和全部 spot（包含离屏项），克隆 `label`、拼接 `name`、复制草稿文本、构造 `HashMap` 与 `Vec<Node>`，完全没有检查 `UiaClientsAreListening`（`listening()` 只在 `announce`/`focused` 中使用）。
- 影响：没有屏幕阅读器时，每次键入/时钟跳变/Stats tick 刷新仍重建 O(总项数) 的节点与字符串，与 P1-4 的 spot 数量叠加。
- 修复建议：`publish` 开头检查 `!listening()` 时清空一次旧快照并直接返回；只为 `in_view` 的节点创建 `Node`；`views::title` 结果按窗口缓存。

### P2-8 [稳定性] UIA 提供程序声明 `UseComThreading`，但状态全部是 UI 线程 `thread_local!`

- 位置：`crates/shell/src/uia.rs:224-226, 305-307`（`ProviderOptions` 返回 `ProviderOptions_UseComThreading`）；`uia.rs:67-74`（`thread_local! SNAPS`）；`uia.rs:214-218`（`ask` 写入 `win::push` 的线程本地队列）
- 根因：声明 `UseComThreading` 后 UIA 客户端可能在自己的 COM 线程直接回调提供程序，而 `snap()` 读取的 `SNAPS`、`ask()` 写入的 `win::QUEUE` 都属于 UI 线程本地存储；在别的线程上得到的是空快照，`Ask` 事件也不会被主循环消费。
- 影响：辅助工具可能拿到空/过期节点，Invoke/SetValue/SetFocus 请求静默丢失；该线程的本地队列还会积压无人消费的事件。
- 修复建议：去掉 `ProviderOptions_UseComThreading` 让 UIA 回到 UI 线程调用；或将 `SNAPS` 改为共享容器，并用宿主窗口消息/共享通道投递 `Ask`。

### P2-9 [性能] `tasks_on()` 在布局/尺寸测量中反复克隆整个任务列表

- 位置：`crates/shell/src/state.rs:583-588`；`crates/shell/src/layout.rs:25`（只为取 `.len()`）；`crates/shell/src/views/bar.rs:485`（`bar::size` 测量路径）；`crates/shell/src/views/widgets.rs:38,145`
- 根因：`own_only(monitor)` 为 false（默认 `AppsOn::Everywhere`）时 `tasks_on` 直接返回 `self.tasks.clone()`，每个 `Task` 含 `String` 和 `Vec<isize>`；布局与测量只需要数量或遍历。
- 影响：每次刷新/测量会发生多次完整任务列表深拷贝，位于常驻任务栏路径。
- 修复建议：提供 `task_count(monitor)` 与借用迭代器（或 `Cow`）；仅在真正绘制 Apps 岛时物化 `Vec<Task>`。

### P2-10 [性能] 指针移动与刷新路径上的高频小分配

- 位置：`crates/shell/src/overlay.rs:678-692`（每次 `hit()` 构造 `vec![Slot::Menu, ...]` 并用 `partition` 生成两个 `Vec`，而 `input.rs:227` 每次 `WM_MOUSEMOVE` 都调用 `hit`）；`overlay.rs:321-322, 408, 425`（刷新时克隆 `Panel` 以过滤）；`crates/shell/src/surface.rs:816-823`（每次 `Surface::update` 用 `format!("{i:?}")` 等构造 `views::key` 字符串并 `what.clone()`）
- 根因：命中测试和刷新被设计成逐次分配临时容器；`views::key` 对每个 surface 每次刷新重新格式化调试名称。
- 影响：常驻任务栏在鼠标移动和定时刷新时持续产生临时堆分配与小对象释放，增加 UI 线程抖动。
- 修复建议：`hit` 改为固定小数组/迭代器直接遍历而不 `partition`；`refresh` 借用 `Panel` 引用；`views::key` 改为静态标识/枚举或仅在 `What` 变化时更新。

### P2-11 [性能] 绘制基础件每次调用都新建画刷/渐变/文本布局与测量键

- 位置：`crates/compose/src/painter.rs:141-157`（`measure` 每次 `text.to_string()` 生成键，即使缓存命中）；`painter.rs:233-242`（`brush`/`gradient` 每次 `fill/stroke/circle/text/icon` 创建 COM 对象）；`painter.rs:353-371`（每次文本创建 `Vec<u16>` 与 `IDWriteTextLayout`）
- 根因：`Painter` 没有按颜色缓存 solid brush；渐变每次重建 stop collection；文本布局不复用；测量缓存键用拥有所有权的 `String` 构造。
- 影响：任务栏一次重绘会产生几十到上百个短生命周期 COM 对象和堆缓冲，增加帧延迟与分配器压力（悬停、编辑、时钟刷新都会触发）。
- 修复建议：在 `Painter` 内维护颜色到画刷的小缓存（Drop 时随画布释放）；`measure` 缓存键使用借用/哈希键或先按 `&str` 查找；文本布局按 `(文本, 样式)` 做有限缓存；常量渐变的 stop collection 复用。

### P2-12 [性能] 启动/键入搜索时 `search::score` 每项/每次查询多次分配 `Vec<char>`

- 位置：`crates/core/src/search.rs:24-35, 62`；调用方 `crates/shell/src/search.rs:116,141,146,152`
- 根因：`score` 为 `name` 和折叠后的 `low` 各分配一个 `Vec<char>`，每个查询词再分配 `Vec<char>`；未命中子串匹配的项还会在 `word_score` 中构建 `initials: Vec<char>`。
- 影响：应用、命令、窗口、设置页都在每次按键被扫描，应用/窗口多时每次键入产生数千次堆分配和重复折叠。
- 修复建议：加载应用/窗口列表时预计算折叠后的名称与首字母（`Arc<[char]>` 或 `String`），`score` 接收预计算切片；按字节/字符索引比较，避免每词 `Vec<char>`。

### P2-13 [性能] 弹簧动画的 `Animated::left` 用 4 ms 步长反向采样并对 5 个值逐个求值

- 位置：`crates/motion/src/lib.rs:100-109`；`crates/compose/src/glass.rs:334-338`；调用点 `crates/shell/src/overlay.rs:565-569`
- 根因：`left()` 从不收敛时间按 4 ms 步长从后向前调用 `Spring::sample`（含 `exp`/`sin_cos`），直到找到超出 `eps` 的步数；`Glass::left` 对 5 个形状值逐一执行，而 `overlay.pictures()` 在每次刷新/指针更新时都会调用。
- 影响：弹簧在途的 0.5 秒左右内，每次调用会产生约 600 次超越函数求值，叠加到指针移动路径。
- 修复建议：在 `go()` 时一次性解析/二分求得到达 `eps` 的时刻并缓存，`left()` 只做时间比较；或按弹簧参数使用闭式包络估算。

### P2-14 [稳定性] 剪贴板写入失败路径泄漏 `HGLOBAL`

- 位置：`crates/platform/src/clipboard.rs:215-225`（`put`）
- 根因：`GlobalAlloc(GMEM_MOVEABLE, ...)` 成功后，若 `GlobalLock` 返回空指针提前 `return false`，或 `SetClipboardData` 失败（仅成功时系统接管所有权），都没有调用 `GlobalFree`。
- 影响：剪贴板写入失败（剪贴板被占用、内存紧张）时每次泄漏一块全局内存；失败频繁时可累积。
- 修复建议：用带 `Drop` 的所有权守卫包裹 HGLOBAL，仅在 `SetClipboardData` 成功后释放所有权。

### P2-15 [稳定性] Windows 媒体/键盘钩子工作线程失败被静默吞掉，通道存活但功能永久失效

- 位置：`crates/platform/src/media.rs:229-230`；`crates/platform/src/keys.rs:425-444`
- 根因：`media::start` 中 `Manager::RequestAsync().and_then(|a| a.join())` 失败时线程直接 `return`，调用方仍持有 `Sender`，后续所有媒体命令进入无人接收的通道并被静默丢弃；`keys::start` 先 `THREAD.store(GetCurrentThreadId())` 并发送就绪信号，之后不检查 `SetWindowsHookExW` 是否失败，后续 `start()` 因 `THREAD != 0` 直接返回，钩子永不重试。
- 影响：一次瞬时 WinRT 失败或钩子安装失败后，媒体控制/快捷键（Win、Alt+Tab、音量等）在本次会话内永久失效且无任何提示。
- 修复建议：`media` 初始化失败时带退避重试或向 UI 上报不可用状态；`keys` 在 `SetWindowsHookExW` 失败时保持 `THREAD = 0`、通知调用方并允许重试，成功后才写入线程 ID 与就绪信号。

### P2-16 [稳定性 / 性能] 任务栏请求队列无界，`finish()` 以 5 ms 轮询等待

- 位置：`crates/platform/src/taskbar.rs:100-109`（`ask` 使用无界 `channel::<Job>()`）；`taskbar.rs:111-127`（`finish`）
- 根因：所有 hide/restore/cover/`Strip::set` 请求串行发送给单工作线程，该线程可能阻塞在 Explorer 的 `SHAppBarMessage` 上；阻塞期间新请求不断入队，无合并、无上限，隐藏/恢复命令排队堆积。`finish()` 循环每 5 ms `recv_timeout` 一次并调用 `PeekMessageW` 空转到超时（`take_over` 300 ms、启动/退出可达 2 秒）。
- 影响：Explorer 卡死时任务栏恢复命令被无限延后且队列持续占用内存；`finish()` 在等待期间制造 200 Hz 轮询唤醒。
- 修复建议：改为“最新状态”合并式队列（仅保留最后一次期望状态，hide/restore 可直接覆盖），并保证恢复路径有独立超时/兜底；`finish()` 用事件通知或单次带超时的等待，同时只在有消息时泵 `PeekMessage`。

### P2-17 [稳定性 / 性能] 托盘图标列表缺少上限，且每条消息整表克隆与重复解码图标

- 位置：`crates/platform/src/tray.rs:213-216`（`NIM_ADD` 无上限 `push`）；`tray.rs:217`（`let before = list[i].clone()`）；`tray.rs:234-239`（`from_hicon` 在比较前解码）；`tray.rs:769, 795, 828`（每次变化 `host.icons.clone()` 发送整表）
- 根因：按 `hwnd+uid`/GUID 找不到的 `NIM_ADD` 直接追加，既不限制单窗口/总数，也只在 `WM_TIMER` 的 `retain(IsWindow)` 中回收；每次变更先克隆整个 `Icon`（含 `tip`/`pin_key` 等 `String`），有 `NIF_ICON` 时先解码 HICON 再与已有图像比较，事件又深拷贝整份 `Vec<Icon>`（`Icon` 含多个 `String`）。
- 影响：任意本地进程反复以新 `uid` 发送 `NIM_ADD` 即可让列表和事件消息持续增长（每条消息再整表克隆，整体呈平方级开销）；正常应用反复发送 `NIF_ICON` 时也会做无谓的 GDI 解码与分配。
- 修复建议：限制单 HWND/总图标数并在替换/删除/超限时回收；记录上次 HICON 值相同则跳过解码；变更检测改为字段比较而非整结构克隆；事件以 `Arc<Vec<Icon>>`/增量传递。

### P2-18 [性能 / 轮询] 网络延迟命令每次 `thread::spawn`，通知与音频存在空闲轮询回退

- 位置：`crates/platform/src/net.rs:427-433`（`later()` 每个延迟命令 `spawn` 一个线程，失败连接流程约 10 次 `Check` + `Scan` 可产生约 12 个短线程）；`crates/platform/src/notify.rs:143-163`（`FindFirstChangeNotificationW` 不可用时每 1.5 s 发 `Cmd::Changed` 直到永远）；`notify.rs:82-106`（`notes()` 每行 `known.iter().find` 线性查找，未命中再调 `sender_name` 做注册表/COM 查询且无批内缓存）；`crates/platform/src/audio.rs:312`（混音面板可见时即使有事件回调仍每 900 ms 超时刷新，重新枚举所有设备并逐个会话调用 `process_path`）
- 根因：延迟调度用线程替代定时队列；文件视图/音频在无事件机制或回调之外的兜底轮询直接套用较短的固定间隔，且刷新时做重量级全量枚举。
- 影响：失败 Wi-Fi 连接期间线程创建/栈占用抖动；无文件夹变更通知时通知线程永久 1.5 s 唤醒并每轮 `stamp()` 打开两个文件；多条通知首次读取时重复注册表/COM 查询；混音面板打开期间每 900 ms 全量枚举设备/会话。
- 修复建议：网络延迟改为在现有工作线程内维护最近截止时间并统一 `recv_timeout`；通知 watch 失败时退化到 `IDLE`（60 s）节奏而不是 1.5 s；`notes()` 一次性建 `HashMap<&str,&str>` 并缓存 `sender_name`；音频仅在面板可见且确有回调缺口时降低刷新频率，复用已枚举的设备/会话。

---

## 已核查、未列入的问题（避免误报）

- 未测试/固定规模数据上的 `.clone()`、`sort_by_key` 分配、`Vec` 全量扫描（如 `Stash::trim`、`tasks::arrange`）因容量上限固定或调用极低频，按要求跳过。
- `crates/core/src/search.rs`、`codes.rs`、`feeds.rs`、`removal.rs`、`toast.rs`、`ics.rs`、`shell/src/input.rs` 等处的索引访问均有前置长度/范围守卫，未发现可直接触发的越界 panic。
- `crates/platform/src/audio.rs` 的 `Ears` 回调由 COM `AddRef` 保活，虽然缺少 `Unregister*` 清理，但不构成释放后使用；仅作为低影响泄漏观察，未列为问题。
- `crates/shell/src/take.rs` 的 `DwmFlush` 循环按 vsync 阻塞等待，仅在拖拽期间运行，未视为忙等。
- 锁方面未发现跨 `.await` 持锁（仓库无 async），也未发现循环依赖锁顺序；`P1-6`/`P1-7` 的阻塞持锁已单列。

---

审计时间：2026-12-30
修改者：Wzzz233（Claude Code 协助）
