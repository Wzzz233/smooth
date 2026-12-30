# Smooth 性能与稳定性定向修复记录

- 修复日期：2026-12-30
- 对应审计：`docs/AUDIT-2026-12-30-perf-stability.md`
- 分支基线：`audit/perf-stability-2026-12-30`（`3e2eeb6`）
- 版本变更：无（保持当前版本，不迭代版本号）

## 一、已实施的修复

### 稳定性与内存/并发安全

1. **P1-1 AppBar `WM_COPYDATA` 发送方 PID 校验**（`crates/platform/src/tray.rs`）
   - 在 `forward_appbar` 中校验 `wParam`（回退 `msg.data.hwnd`）对应窗口 PID 是否与 `msg.source_pid` 一致，不匹配则回退 `forward(...)`。
2. **P1-2 `PBT_POWERSETTINGCHANGE` 空指针与长度守卫**（`crates/shell/src/win.rs`）
   - 解引用 `lParam` 前检查 `l.0 != 0`，读取 `s.Data[0]` 前检查 `s.DataLength >= 1`。
3. **P1-3 外部图片与剪贴板分配上限**（`crates/platform/src/image.rs`、`crates/platform/src/clipboard.rs`）
   - `image::copy_out` 与 `image::from_hbitmap` 统一通过 `checked_bgra_len` 限制总像素（≤ 64M 像素，覆盖 8K 截图）并使用 `checked_mul` 防溢出。
   - `clipboard::copy` 在 `GlobalLock`/拷贝前先按格式上限校验 `GlobalSize`（文本 `LONGEST * 2 + 64`、PNG 32 MB、DIB 144 MB、元数据 4 KB）。
   - `clipboard::dib` 增加像素总数上限（36M 像素）并以 `checked_add`/`checked_mul` 计算偏移与步长。
4. **P1-6 `limits` 防重入与锁外网络请求**（`crates/shell/src/jobs.rs`）
   - `limits()` 增加原子在途守卫（`BUSY` + `Drop` guard）和代次校验（`GEN`），避免慢网/离线时每 60s 堆积线程或过期结果覆盖新数据。
   - `fetched()` 仅在查/写缓存时短时持锁，将 `os::web::get` 移到锁外，并使用 `unwrap_or_else(|e| e.into_inner())` 防止锁中毒。
5. **P1-7 `UNREAD` 锁中毒与持锁重命名收窄**（`crates/core/src/store.rs`）
   - `UNREAD.lock()` 改用 `unwrap_or_else(|e| e.into_inner())`；`write_atomic` 将最终 `rename(&tmp, path)` 移出锁作用域。
6. **P2-1 ICS `i64` 溢出检查**（`crates/core/src/ics.rs`）
   - `start + l`、`s + len` 改为 `checked_add`，溢出时安全跳过该事件；`lo - len - APART` 与 `hi + APART` 改为饱和算术。
7. **P2-8 UIA 去除 `ProviderOptions_UseComThreading`**（`crates/shell/src/uia.rs`）
   - `Root_Impl` 与 `Item_Impl` 仅返回 `ProviderOptions_ServerSideProvider`，避免跨 COM 线程读取 UI 线程 `thread_local!` 快照/队列导致静默失效。
8. **P2-14 剪贴板写入失败释放 `HGLOBAL`**（`crates/platform/src/clipboard.rs`）
   - `put()` 在 `GlobalLock` 为空或 `SetClipboardData` 失败时调用 `GlobalFree`。
9. **P2-15 键盘钩子安装失败不阻塞后续重试**（`crates/platform/src/keys.rs`）
   - `keys::start` 仅在 `SetWindowsHookExW` 成功后写入 `THREAD` 并进入消息循环，失败时清理状态并返回。
10. **P2-17 托盘图标列表上限**（`crates/platform/src/tray.rs`）
    - `apply()` 对新增图标增加上限（`MAX_ICONS = 256`），防止异常进程反复 `NIM_ADD` 无界增长。

### 性能与空闲唤醒控制

11. **P1-8 缓存 Explorer 任务栏 `HWND`**（`crates/platform/src/tray.rs`）
    - `explorer()` 使用原子缓存上次确认的 Explorer `Shell_TrayWnd`，通过 `IsWindow` 快速校验，避免 2s 定时器每次都执行 `FindWindowExW` + `OpenProcess` + `QueryFullProcessImageNameW`。
12. **P2-3 Clips 搜索折叠结果惰性缓存**（`crates/core/src/stash.rs`）
    - 在 `StashItem` 中增加 `#[serde(skip)]` 的 `OnceLock<String>` 缓存 `kind` 的折叠文本（含 `Files`/`Code` 统一 20,000 字符截断），动态语言标签按需匹配，消除每次按键全量折叠。
13. **P2-5 Home 月历日期计数免克隆**（`crates/shell/src/state.rs`、`crates/shell/src/views/home.rs`）
    - 新增 `State::agenda_count(day)` 零分配计数，月历每格只调用一次，消除单次重绘上百次 `agenda()` 克隆与排序。
14. **P2-6 Clips 预览先截断再替换制表符**（`crates/shell/src/views/clips.rs`）
    - 将 `.chars().take(1600)` 移到 `.replace('\t', "    ")` 之前，避免对整段长文本做全串扫描与分配。
15. **P2-7 `uia::publish` 无监听时早退**（`crates/shell/src/uia.rs`）
    - 开头检查 `!listening()`，无屏幕阅读器时仅清空一次旧快照后直接返回。
16. **P2-9 布局阶段免克隆任务列表**（`crates/shell/src/state.rs`、`crates/shell/src/layout.rs`）
    - 新增 `State::task_count(monitor)` 供 `layout::islands` 获取任务数量。
17. **P2-18 通知监控失败回退退避与批内名称缓存**（`crates/platform/src/notify.rs`）
    - `watch()` 在 `FindFirstChangeNotificationW` 不可用时回退为 `IDLE`（60s）而非 1.5s；`notes()` 为单批通知建立 `HashMap` 缓存 `sender_name`。

---

## 二、评估后有意跳过或未扩大范围的审计项

- **P1-4（`Body::paint` 离屏 spot）**：`Body::paint` 按条带覆写 `*out = ui.out`，简单将 `ui.spot()` 移到可见性判断之后会导致非末条带丢失 spot、破坏点击与键盘导航；暂保持结构不变。
- **P1-5（Tint/IconSize 滑块走 `App::set`）**：极低频设置交互且拖动期间本就需要全量重绘与 Restyle，拆旁路容易与 `set()` 副作用失步。
- **P1-7（启动读取重试 / `sync_all` 异步化）**：正常路径无重试（0ms），重试与 `sync_all` 是防同步盘/杀毒锁文件与断电丢数据的有意权衡；仅修复了锁中毒与持锁 rename。
- **P2-2 / P2-4 / P2-10 / P2-11 / P2-12 / P2-13**：小规模数据或非逐帧路径上的微优化（Direct2D WARP 仅在脏时重绘，动画由 DirectComposition 驱动），引入额外缓存/复杂度收益不足。
- **P2-16（`taskbar::finish` 5ms 轮询）**：仅在启动/退出时短暂执行，且 `PeekMessageW(PM_QS_SENDMESSAGE)` 用于防止 Explorer 反向 `SendMessage` 死锁。
- **P2-17（跳过相同 `HICON` 解码）**：Windows 可能复用已销毁的 `HICON` 句柄值，按句柄值跳过解码存在图标不更新风险，因此未采用。
- **P2-18（`audio.rs` 900ms / `net.rs` `later`）**：`audio.rs` 仅在混音面板可见（`watch == true`）时轮询，符合 DESIGN 规则 2；`net.rs` 仅在手动连接失败时偶发创建短线程。

---

## 三、验证

- 新增单元测试：
  - `smooth_core`: `ics::tests::length_from_duration` 补充超大 `DURATION:P106751991167300D` 溢出跳过用例。
  - `smooth_platform`: `image::tests::checked_bgra_len_rejects_oversized_and_overflow`。
  - `smooth_platform`: `tray::tests::tray_icon_list_is_bounded`。
- 执行结果：
  - `cargo test --workspace`：全量通过（308 passed, 0 failed, 4 ignored）。
  - `cargo clippy --workspace --all-targets`：0 warnings。

---

## 四、复审跟进修复（R1–R7）

针对基于 `3e2eeb6..71779c3` 的只读复审意见，补齐了以下 7 项：

1. **R1（UIA 后启动屏幕阅读器回归）**（`crates/shell/src/uia.rs`、`win.rs`、`app.rs`）
   - 在 `uia.rs` 增加轻量 `WINDOWS` 集合记录活跃 input 窗口；`publish()` 在 `!listening()` 时仅同步 `WINDOWS` 并清空重快照。
   - `answer()` 按 `WINDOWS` 判定并返回 `Root` 提供程序；若对应快照尚不存在，则推送 `Ev::Uia` + `win::nudge` 触发主循环立即调用 `uia::publish_now()` 构建快照，彻底解决后启动屏幕阅读器拿不到提供程序的问题。
2. **R2（AppBar `sender == 0` 与共享块内存校验）**（`crates/platform/src/tray.rs`）
   - `forward_appbar` 中 `sender == 0` 直接回退 `raw()`，不再跳过 PID 校验。
   - `SHLockShared` 返回 `old` 后，通过 `VirtualQuery` 校验该区域为已提交（`MEM_COMMIT`）、可写保护且剩余长度 `>= size_of::<AppBarDataV2>()`，不满足则解锁并回退 `raw()`。
3. **R3（`PBT_POWERSETTINGCHANGE` 按完整 DWORD 读取）**（`crates/shell/src/win.rs`）
   - 将长度检查改为 `s.DataLength as usize >= size_of::<u32>()`，并使用 `read_unaligned` 读取完整 `u32`。
4. **R4（`limits()` 忙碌时不丢失配置变更）**（`crates/shell/src/jobs.rs`）
   - 用单锁 `Queue { running, pending }` + `GEN` 替代 `AtomicBool` 丢弃策略：在途时先递增 `GEN` 作废旧结果并将最新 `(link, cfg)` 存入 `pending`，工作线程结束前排空 `pending` 并以单锁原子收尾，无竞态窗口。
5. **R5（`explorer()` 缓存防句柄复用）**（`crates/platform/src/tray.rs`）
   - 同步缓存 Explorer `HWND` 与 `PID`，命中前校验 `IsWindow`、`window_pid` 一致及窗口类名为 `Shell_TrayWnd`/`Shell_SecondaryTrayWnd`。
6. **R6（DIB 字节上限预留头部余量）**（`crates/platform/src/clipboard.rs`）
   - `MAX_DIB_BYTES` 调整为 `MAX_DIB_PIXELS * 4 + 4096`，避免合法 36M 像素 DIB 因头部/调色板略超上限被拒。
7. **R7（`media` 初始化失败退避重试）**（`crates/platform/src/media.rs`）
   - `Manager::RequestAsync` 失败时按 `[0, 1000, 3000, 5000]` ms 退避重试，避免瞬时 WinRT 异常直接导致媒体控制永久失效。

