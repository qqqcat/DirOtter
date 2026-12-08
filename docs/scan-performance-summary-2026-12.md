# DirOtter 扫描优化与验证记录

2026-12-07，基线为提交 `e85a4af`。同机热缓存对照中，Windows Quick 扫描 32,768 个文件的单目录，从调用扫描入口到收到完整结果的中位数从 **1,585 ms 降至 478 ms（3.31×）**。文件分散和深目录的获益较小，目录密集的真实 Gradle 样本核心扫描耗时接近基线。快照大小在对照场景下降约 **50%–54%**。

## 实现

- **精确元数据查询并行化。** Windows Quick 在可确认的本地盘上，将大目录中最多 32 项一批的元数据任务借给已有的空闲工作线程。目录所有者按枚举顺序交付结果，每个工作线程同时最多持有一个目录迭代器。文件类型、逻辑长度、重解析点行为、错误和重试继续由原有逐路径接口决定。Deep、LargeDisk、远程路径和其他未确认路径保留逐项查询及发布。驱动器类型检查用于排除远程盘等路径，无法识别固定盘的物理介质。 [扫描调度](../crates/dirotter-scan/src/walker.rs) · [扫描入口](../crates/dirotter-scan/src/lib.rs)
- **减少聚合重复工作。** 扫描事件、树、路径索引和批次复用路径字符串。节点统计沿祖先更新时合并多次操作，排行保留已有同分规则。实时快照直接使用排名缓存，省去扫描整棵树清除脏标记的工作。 [节点存储](../crates/dirotter-core/src/lib.rs) · [扫描聚合](../crates/dirotter-scan/src/aggregator.rs)
- **降低清理分析和持久化成本。** 清理范围通过路径前缀索引判断，保留原有边界和大小写语义。紧凑快照采用流式编码和压缩，恢复时重建路径和名称索引。历史格式仍可读取，包含额外路径键的树使用兼容格式。写入使用同目录临时文件和一次替换，写入失败时保留上次快照。扫描收尾复用后台线程完成分析、排行和保存，按实际扫描根关联结果。 [清理判定](../crates/dirotter-ui/src/cleanup.rs) · [快照读写](../crates/dirotter-cache/src/lib.rs) · [界面收尾](../crates/dirotter-ui/src/lib.rs)
- **保证按需回载与已完成操作一致。** 继续使用当前扫描结果的根和会话，回载过程中按已成功删除的目标裁剪树，保留失败项。重扫、取消和手动释放内存时废弃旧加载任务。删除收尾完成后才可启动下一轮扫描。 [后台回载](../crates/dirotter-ui/src/controller.rs) · [界面状态](../crates/dirotter-ui/src/lib.rs)
- **补足过程计时。** 记录最近一次扫描的目录读取、元数据查询、发送、归并和收尾耗时。发送计时涵盖实际调用，多个工作线程的累计时长可能重叠。GUI 帧计时覆盖 `App::update` 的应用处理与界面构建，屏幕呈现耗时需要外部测量。 [扫描遥测](../crates/dirotter-telemetry/src/lib.rs) · [GUI 帧计时](../crates/dirotter-ui/src/lib.rs)

## 性能对照

环境为 Windows 11、i5-10400（6 核 12 线程）、本地 NTFS SSD、Rust 1.94.0 `x86_64-pc-windows-gnu` Release。两版使用相同依赖版本和输入。每组预热后交替运行前后版本，各记录七次，表中为中位数。树摘要按路径比较父子关系、类型、逻辑尺寸、子树统计和错误数，另核对清理输出与快照往返。

| 负载 | 文件 / 子目录 | `Finished` 前 / 后 | 倍率 | 清理和保存也计入的探针耗时前 / 后 |
|---|---:|---:|---:|---:|
| Quick，单目录 | 32,768 / 0 | 1,585 / 478 ms | **3.31×** | 1,641 / 526 ms |
| Quick，文件分布于 128 个目录 | 32,768 / 128 | 453 / 403 ms | 1.12× | 499 / 442 ms |
| Quick，20 层目录 | 30,720 / 320 | 437 / 399 ms | 1.10× | 481 / 436 ms |
| Quick，真实 Gradle transforms | 26,391 / 17,144 | 1,152 / 1,151 ms | 1.00× | 1,254 / 1,228 ms |
| Deep，单目录 | 32,768 / 0 | 1,629 / 1,631 ms | 1.00× | 1,682 / 1,675 ms |
| LargeDisk，单目录 | 32,768 / 0 | 1,635 / 1,636 ms | 1.00× | 1,690 / 1,685 ms |

Deep、LargeDisk 两行在同一 SSD 上验证配置回退，实物 HDD 和 SMB 性能需要对应环境。首个含排名的 Quick 快照仍约为 75–76 ms。探针耗时由扫描、清理和保存三段组成，屏幕首帧及完整 GUI 任务耗时另行计量。

| 分项 | 优化前 | 优化后 |
|---|---:|---:|
| 单目录 Quick 扫描进程 CPU 时间 | 1,813 ms | 1,594 ms |
| 单目录 Quick 扫描阶段峰值工作集 | 22.2 MiB | 22.8 MiB |
| 单目录 Quick 计入持久化的峰值工作集 | 36.5 MiB | 23.5 MiB |
| Gradle 快照大小 | 2,601,742 B | 1,302,562 B |
| Gradle 快照保存 / 加载 | 70.5 / 69.9 ms | 45.6 / 42.9 ms |
| Gradle 计入持久化的峰值工作集 | 59.8 MiB | 32.6 MiB |
| 256 个缓存范围的专门清理夹具 | 63.7 ms | 27.3 ms |

工作线程上限保持原配置。单目录在扫描期间的探针工作集增加约 0.6 MiB，清理和保存计入后整次探针的峰值更低。快照占用和 CPU 时间按同一负载比较。

## 复扫与 100×

本轮 Windows 实验中，同一文件保持打开时，从 1,048,589 B 再扩大到 2,097,179 B，逐句柄读取的文件长度已变化，文件的 USN 值却保持不变，直到关闭后才推进。仅依据游标增量复用会漏掉这类变化。当前扫描仍逐路径校验，100× 复扫需要能证明覆盖这些在途变化的可信变更来源，以及足够低的加载和发布成本。 [微软变更日志记录](https://learn.microsoft.com/en-us/windows/win32/fileio/change-journal-records)

本轮倍率适用于已测试负载。冷盘、百万级扫描、实际 HDD/SMB 和正式 MSVC 包需要独立采样。

## 构建与验证

在隔离的 Windows GNU 工具链中重新构建了整个工作区。Release 可执行文件为 `target/scan-optimized/release/dirotter-app.exe`，SHA-256 为 `41738301A0D24655E3063C4DEBB71252147925EDB3FDDD1A7B5800AC6B2E7CCD`。从常规 Windows PowerShell 环境以隔离配置启动，找到属于测试进程的 DirOtter 窗口并确认它响应消息。界面自动化无法确认手动路径输入值，扫描行为通过应用状态回归和扫描入口对照验证。 [Release 可执行文件](../target/scan-optimized/release/dirotter-app.exe) · [启动记录](../target/scan-optimized/verification/native-smoke.json)

以下检查通过。工作区 Release 测试共 **116 项通过，0 失败，0 忽略**。真实 Windows junction 对照保留链接项并跳过目标子树，内部暂存目录继续排除。扫描不存在的根在两版均报告两次错误。 [测试日志](../target/scan-optimized/verification/tests.txt) · [构建日志](../target/scan-optimized/verification/build.txt) · [Clippy 日志](../target/scan-optimized/verification/clippy.txt) · [文件系统边界记录](../target/scan-optimized/verification/filesystem-edges.json)

```powershell
cargo fmt --all -- --check
cargo test --release --locked --offline --workspace -- --test-threads=1
cargo build --release --locked --offline --workspace
cargo clippy --release --locked --offline --workspace --all-targets -- -D warnings
git diff --check
```

最终 A/B 原始记录共 112 条，其中预热 14 条，计量 98 条。两个探针分别链接基线和本次变更的代码，依赖锁定，固定夹具路径，轮换前后版本的运行顺序。源代码、夹具生成器和运行脚本同原始数据放在 `target/scan-optimized/performance`。 [逐次样本](../target/scan-optimized/performance/comparison-final.jsonl) · [统计汇总](../target/scan-optimized/performance/summary.json) · [USN 探针结果](../target/scan-optimized/performance/repeat-usn.txt)
