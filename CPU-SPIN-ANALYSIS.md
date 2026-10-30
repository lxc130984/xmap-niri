# nirimap CPU 占满 / 风扇狂转问题分析报告

- **日期**:2026-10-30
- **环境**:Arch Linux,niri(Wayland,wayland-1),ASUS 笔记本(RTX 4060 Max-Q + AMD HawkPoint 核显),fcitx5 会话
- **分析对象**:`~/.cargo/bin/nirimap`(本仓库 2026-10-23 10:18 `cargo install --release` 产物,notify 8.2.0 / calloop 0.13 / wayland-client 0.31,二进制已 strip)
- **结论置信度**:高(~90%)。反馈环机制由代码路径 + 全部运行时数据定量复算闭环;唯一未能 100% 直接观测的是活进程内每条 inotify 事件的掩码(见 §8 局限)。

---

## 1. TL;DR

`nirimap` 的**配置热重载存在一个自激反馈循环**:

配置监视线程(`notify` crate,inotify 后端)监控 `~/.config/nirimap/` 目录,回调**只按路径过滤、完全不检查事件类型**(`config.rs:163-168`)。而 inotify 对目录内文件的 **打开(OPEN)、读取(ACCESS)、关闭(CLOSE_NOWRITE)** 也会产生事件。于是:

```
UI 线程 on_config_reload
  → Config::load() → fs::read_to_string("…/nirimap/config.toml")   // 打开+读+关闭配置文件
  → 内核 inotify 投递 IN_OPEN / IN_ACCESS / IN_CLOSE_NOWRITE        // 文件内容没变,mtime 不变
  → notify-rs 线程读到事件,路径匹配 config.toml
  → tx.send(UiMsg::ConfigReload)                                    // eventfd 唤醒 UI 线程
  → on_config_reload → Config::load() → fs::read_to_string → …      // 回到起点,永续循环
```

每秒自旋约 **5~6 万次**,烧满一颗 CPU 核心(~100%),加上 notify 线程 ~20%,风扇被拉到 5100/4900 RPM、CPU 69°C。这个循环**不需要配置文件真的被修改**,只需要任何程序(编辑器、`cat`、备份/索引工具)对 `config.toml` 做一次打开/读取即可"点火",之后永不熄灭。

30fps 的重绘节流(`max_fps`,app.rs)设计是正确的,但它位于 `pump()` 内部,而反馈环发生在 `pump()` **上游**——环本身的 read/write 风暴完全不受节流约束。

用户于 17:36 手动 `pkill` 后约 20 分钟内:风扇 5100→3100 RPM,Tctl 69.1→52.6°C,load 2.46→1.82。因果确认。

---

## 2. 现象与时间线

| 时间 | 事件 |
|---|---|
| 10-28 12:34 | 进程随 niri 会话启动(`spawn-at-startup "nirimap"`,config.kdl:256) |
| 10-30 17:25 | 用户报告风扇狂转。实测:主线程 121.8% CPU,cpu_fan 5100 RPM,gpu_fan 4900 RPM,Tctl 69.1°C,load 2.46 |
| 10-30 17:36:03 | 用户 `pkill`,systemd 记录 scope 退出:累计消耗 **2h33m24s CPU**、内存峰值仅 15.4M |
| 10-30 17:54 | 复测:cpu_fan 3100 / gpu_fan 2800 RPM,Tctl 52.6°C,load 1.82 |

两个关键旁证:

- systemd 累计 CPU 2h33m ÷ 存活约 53h ≈ **平均 4.8% 单核** —— 说明循环**不是开机即转**,而是运行途中被某次对配置文件的访问"点燃",之后持续到进程被杀。
- 配置文件 mtime/ctime 停在 **2026-10-23 10:21:59**(首次生成默认配置),尺寸 1097 字节从未变过 —— 循环期间**没有任何真实写入**。

---

## 3. 测量数据汇总

### 3.1 进程与线程画像(top -H)

| PID/线程 | 角色 | CPU | 说明 |
|---|---|---|---|
| 3072(主线程)| calloop UI 事件循环 + WaylandSource | **99.6~121.8%** | utime:stime ≈ 71:28,用户态解析 + 系统调用风暴并存 |
| 3145 | notify-rs inotify 内部线程 | **19.9~24.9%** | 名字 `notify-rs inoti…`,perf 中在内核态采样命中 |
| 3143 | `nirimap-ipc`(niri 事件流)| ~0%(累计 0.51s)| **niri 事件流被排除**——若窗口/布局风暴,此线程必然高负载 |
| 3144 | `nirimap-config`(park 常驻)| 0.00% | `thread::park()` 死等,符合代码 |

### 3.2 系统调用与流量(/proc/3072/io,2 秒增量)

| 指标 | 2 秒增量 | 折算 | 
|---|---|---|
| `syscr`(read 类)| 464,038 | ≈ 232,000 次/秒 |
| `syscw`(write 类)| 115,909 | ≈ 58,000 次/秒 |
| `rchar` | 130.9 MB | ≈ **65 MB/s**(平均每次 read ≈ 282 B)|
| `wchar` | 0.93 MB | ≈ 0.46 MB/s(平均每次 write ≈ **8 B**)|

8 字节写 + 高频读是 **eventfd 唤醒 + 小对象读写**的组合特征,不是渲染(goodpath 会是大块 `memcpy` 进 memfd)也不是 niri 事件流(IPC 线程空闲)。

### 3.3 文件描述符与 socket 归属

```
fd 3  → /run/user/1000/wayland-1                 (Wayland 连接,主线程 calloop 持有)
fd 8  → /run/user/1000/niri.wayland-1.3003.sock  (niri IPC,ipc.rs 线程持有,空闲)
fd 9  → anon_inode:inotify                       (配置监视)
fd 6  → timerfd                                  (calloop 定时器,含 30fps defer_commit)
fd 13/14 → memfd:nirimap-shm ×2                  (双缓冲,正常)
```

### 3.4 perf 采样(perf record -F99 -p 3072,4 秒,553 样本)

用户态热点集中在 libc 内存/串函数(同一函数族多个偏移合计 ~25%)、`malloc`/`free`/`realloc`,以及散布的 nirimap 内部地址 —— **高频小对象分配 + 解析**的画像,与"每周期 parse TOML + clone Config"一致(二进制 strip,无自身符号)。

### 3.5 文件系统侧(进程死后复测)

- 自建 inotify 探针盯 `~/.config/nirimap/` 10 秒:**0 事件**。
- `stat` 多次采样:config.toml 与目录 mtime/ctime 恒为 2026-10-23 10:21:59。

即:**目录本身安静、内容从未变过**,但进程活着时 notify 线程却在烧 20% —— 只有"进程自己读配置产生的事件"这一种解释能同时满足两边的观测。

---

## 4. 根因:配置热重载的自激反馈环

### 4.1 涉事代码

**① 监视端 —— 回调不区分事件类型(`config.rs:153-185`)**

```rust
let mut watcher = match notify::recommended_watcher(
    move |res: notify::Result<notify::Event>| {
        if let Ok(ev) = res {
            if ev.paths.iter().any(|p| p == &path) {   // ← 只看路径,不看 ev.kind
                tx.send(UiMsg::ConfigReload).ok();      // ← Access 类事件照样放行
            }
        }
    }) { … };
watcher.watch(&parent, RecursiveMode::NonRecursive)?;   // ← 监视的是父目录
```

notify 8.2.0 的 inotify 后端会把 `IN_OPEN / IN_ACCESS / IN_CLOSE_NOWRITE` 映射为 `EventKind::Access(Open/Read/Close(NotWrite))` 投递给回调。这些事件**不代表文件被修改**,只是"有人打开了它"。而文件监视的经典陷阱恰恰是:**监视者自己读取目标文件,也会收到这些事件**。

**② 消费端 —— 每条消息都无条件重读文件(`app.rs:225-244`)**

```rust
fn on_config_reload(&mut self) {
    let Ok(new) = Config::load() else { return };       // ← fs::read_to_string,必然触发 IN_OPEN/ACCESS
    …
    *self.config.write()… = new.clone();
    self.dirty = true;
    self.pump();
}
```

`Config::load()`(`config.rs:132-149`)内部 `fs::read_to_string(&path)` = `open + read(1097B) + read(→0) + close`,在受监视目录内产生 3 个事件。没有任何 mtime 比对、内容比对或去抖。

**③ 通道 —— calloop channel 的 eventfd(`main.rs:53-63`)**

每次 `tx.send` 向 eventfd 写 8 字节唤醒主线程 —— 这就是实测 58,000 次/秒 × 8 字节写流量的来源。

### 4.2 反馈环全图

```
┌─────────────────────────── UI 主线程 (~100% CPU) ───────────────────────────┐
│ on_config_reload                                                            │
│   └─ Config::load()                                                         │
│       └─ open/read/close config.toml          ── 产生 IN_OPEN/ACCESS/CLOSE  │
│       └─ toml 解析 + Config clone + RwLock 写   ── malloc/free 风暴          │
│       └─ dirty=true; pump()  ── 30fps 节流生效,实际重绘 ≤30fps(设计正常)  │
└──────────────────────────────────┬──────────────────────────────────────────┘
                                   │ 内核 inotify(目录 watch)
┌─────────────────── notify-rs 线程 (~20% CPU) ──────────────────────────────┐
│ read(inotify fd) → 路径匹配 config.toml → tx.send(ConfigReload)            │
│   └─ 向 calloop channel 的 eventfd write(8B)  ── 唤醒主线程               │
└──────────────────────────────────┬──────────────────────────────────────────┘
                                   └──────────→ 回到主线程,永续 ──→ ♻
```

环上没有任何睡眠、去抖、回声抑制或变化检测 —— 一次点火,永久自旋。

### 4.3 为什么 30fps 节流救不了它

`pump()`/`defer_commit`(`app.rs:540-604`)节流的是 **surface commit/重绘**,这层设计工作正常(所以 niri 合成器只占 9.3%,实际重绘确实 ≤30fps)。但反馈环发生在节流**上游**的消息层:每个周期主线程仍然要完整执行 open/read/parse/clone,notify 线程仍然要 read inotify + 发 eventfd。风扇烧的是这部分纯 CPU,不是渲染。

### 4.4 点火条件:为什么"平时安静、某天突然狂转"

主线程只在 `on_config_reload` 里读配置,而它只被 UiMsg 触发;启动时 `main.rs:26` 的那次 `Config::load()` 发生在 watcher 创建(55 行)**之前**,不会点火。因此点火需要**进程启动后任何一次来自外部的打开/读取** `config.toml`,例如:

- 用编辑器/kate/micro 打开过配置;
- `cat`/`less`/`grep` 过它;
- 备份、同步、索引、安全扫描类工具遍历读取。

一旦点火,后续事件全部由 nirimap 自己的 reload 读产生,自给自足。这解释了"平均只有 4.8%,但一旦烧起来就一直在烧"。

---

## 5. 定量对账(实测 ↔ 推算)

以一个反馈周期为单位(主线程 1 次 reload + notify 线程 1 次投递),实测周期率 ≈ **57,500 次/秒**:

| 实测量 | 推算 | 结果 |
|---|---|---|
| wchar 0.46 MB/s ÷ 8 B | 57,500 次 eventfd 写/秒 = 57,500 周期/秒 | ✅ 每周期恰 1 次 `tx.send` |
| rchar 65 MB/s ÷ 57.5k | ≈ 1.13 KB/周期 | ✅ config.toml 1097 B + inotify 事件字节 |
| syscr 232k/s ÷ 57.5k | ≈ 4 次 read/周期 | ✅ 1×inotify + 2×配置文件(read 数据 + read EOF)+ 1×eventfd |
| syscw 58k/s ÷ 57.5k | ≈ 1 次 write/周期 | ✅ eventfd |
| 主线程 utime 偏高 | 每周期 TOML 解析 + clone + 锁 | ✅ perf 的 malloc/free/realloc 热点 |
| notify 线程 ~20% | 每周期 ~3.5 µs(读事件+比对+发送)| ✅ 57.5k × 3.5µs ≈ 0.2 核 |
| niri 仅 9.3% | pump() 30fps 节流正常 | ✅ 风扇烧在消息层,不在合成层 |
| mtime 恒定 / 死后目录 0 事件 | IN_OPEN/ACCESS/CLOSE 不改 mtime;进程死则环断 | ✅ |

四项独立指标(读写次数、字节数、双线程 CPU 配比、mtime 静止)与单一机制完全吻合,无矛盾观测。

---

## 6. 修复建议(按优先级)

### 6.1 【主修】回调过滤事件类型 —— 掐断点火源与自激源

```rust
use notify::EventKind;

move |res: notify::Result<notify::Event>| {
    let Ok(ev) = res else { return };
    // Access(Open/Read/Close) = "有人打开/读了它",不代表内容变化。
    // 这是本反馈环的入口,必须丢弃。
    if matches!(ev.kind, EventKind::Access(_)) {
        return;
    }
    if ev.paths.iter().any(|p| p == &path) {
        tx.send(UiMsg::ConfigReload).ok();
    }
}
```

只放行 `EventKind::Modify(Data/…)`、`Create`、`Modify(Name)`(原子替换写法),忽略 `Remove` 由重载逻辑自兜底(读失败已有 fallback)。

### 6.2 【消费端闸门】mtime 比对,双保险

```rust
fn on_config_reload(&mut self) {
    let Ok(meta) = fs::metadata(Config::path()) else { return };
    let mtime = meta.modified().ok();
    if mtime == self.last_config_mtime { return; }   // 新增字段 last_config_mtime: Option<SystemTime>
    self.last_config_mtime = mtime;
    …
}
```

`stat` 不产生任何 inotify 事件,因此即使上游滤网漏了,这一闸也能物理打断循环(不 load → 不 open → 不产生新事件)。两者叠加后,环在任何一环被剪断。

### 6.3 【防御纵深】内容未变则不脏

`Config` 目前 `derive(Clone)` 但没有 `PartialEq`。加上 `PartialEq` 后:

```rust
if new == old { return; }   // 放在 *self.config.write() 赋值与 dirty=true 之前
```

注意:**单独使用此项不能破环**(load 产生的 IN_OPEN 仍会触发下一轮),但能消除"重载无变化却重绘"的浪费,必须与 6.1/6.2 配合。

### 6.4 【可选】去抖合并

配置编辑器常以"写临时文件 + rename"连续产生 3~5 个事件。可用 `notify-debouncer-mini` 或在 UI 侧用 calloop 定时器把 200ms 内的 ConfigReload 合并成一次,顺带覆盖 6.1 未枚举到的事件形态。

### 6.5 回归测试 / 验收

- **最小复现(修复前)**:启动 nirimap → `cat ~/.config/nirimap/config.toml` 一次 → `top -p $(pgrep nirimap)` 应在数秒内爬到 ~100% 并永不回落。
- **验收(修复后)**:同样 `cat` 一次,CPU 应回落至 ~0%;`echo … >> config.toml` 真实修改应触发一次重载并稳定;`mv` 原子替换写法应触发一次重载。
- 建议给回调过滤逻辑加单测:构造 `EventKind::Access(Open)` 的 notify::Event,断言不发送消息。

---

## 7. 附录 A:排查中排除的嫌疑

| 嫌疑 | 排除依据 |
|---|---|
| niri 事件流风暴(窗口/布局抖动) | `nirimap-ipc` 线程累计 CPU 仅 0.51s;socket fd 8 空闲 |
| Wayland commit/frame 回调环 | 30fps 节流在 pump() 内生效,每周期重绘 ≤30fps;niri 仅 9.3% |
| GPU(NVIDIA 4060 / AMD 核显) | P8 休眠态、0% 利用率、1W;核显 7% / 17W |
| keyd / fcitx5 / 浏览器等其它进程 | 全系统 CPU 排序中远低于 nirimap |
| 配置文件被外部反复改写 | mtime 恒定;死后 10 秒 inotify 探针 0 事件 |
| 内存泄漏/OOM | 内存峰值 15.4M,稳定 |

## 8. 附录 B:方法与局限

- 探针均为只读:`top -b`/`ps`、`/proc/*/io`、`/proc/*/task/*/stat`、`/proc/*/fd`+`ss -xp`、`sensors`、`perf record`(输出至 /tmp)、自建 ctypes inotify 探针、`coredumpctl`/`journalctl --user`。
- **局限**:① `strace` 未安装且 `kernel.yama.ptrace_scope=1` 阻止了 `/proc/*/syscall` 探针,未能逐条列出环内事件掩码;② 二进制 strip,perf 无自身符号;③ perf 受 `perf_event_paranoid=2` 限制仅用户态样本;④ 进程在排查中途被终止(17:36),死后无法补采活体数据 —— 但终止恰好构成因果验证(§2 时间线)。
- 置信度声明:§4 机制由代码路径直接确认(回调不滤 `EventKind` + 消费端无条件重读 + 监视自身读取的目录);数值层面 §5 四项指标无矛盾吻合。剩余 ~10% 不确定性仅在于"每周期具体投递哪个/哪些 Access 子类掩码"这一细节,不影响根因结论与修复方案。

---

*报告由现场测量生成于 2026-10-30;测量期间的原始 top 快照与 perf 数据保存在 `/tmp/fan-check-top.txt`、`/tmp/perf-nirimap.data`。*
