# PERF-PLAYBOOK — Rust 性能优化实战知识（摘自 fast-anything）

> **来源与致谢（Credit）**
>
> 本文档提炼自 **[EL4CTEO/fast-anything](https://github.com/EL4CTEO/fast-anything)**
> （License: MIT OR Apache-2.0，Copyright (c) 2026 EL4CTEO and contributors），
> 一个"只把应用最热的 5% 移植到 Rust、并用真实调用回放证明等价"的工具。
> 摘录基线：`v1.5.1` @ commit `37d3e1692827eb116ac5af0013b2e36578bbf04a`
> （2026-12-04 提取，pin 见 `docs/upstream/fast-anything.toml`）。
>
> **更新检查**：上游相关文件变动时请重新评审本文档——
> `bash scripts/check-upstream.sh`（机制见文末 §6）。
>
> 本文是本库 L1–L5（静态门禁与剖析工具链）之外的"打法层"补充：
> 门禁告诉你什么不能写，本文告诉你热路径应该怎么写、怎么量。

---

## 1. 构建配置：迭代期与发布期分开调

fast-anything 生成的每个移植 crate 都带两份固定配置（`src/backend.rs` 的
`CARGO_CONFIG` / `RELEASE_PROFILE`），其取舍值得任何 Rust 项目借鉴：

```toml
# .cargo/config.toml —— 为本机构建，产物随机器重建、绝不外发
[build]
rustflags = ["-C", "target-cpu=native"]

# Cargo.toml
[profile.release]
opt-level = 3
lto = false

[workspace]   # 空表：即使落在别的 workspace 目录树下也保持独立
```

- **`target-cpu=native` 只给"本机重建"的产物**。开启后二进制不可移植；
  fast-anything 的原则是 `.fast/lib` 随机器重建、从不随仓库/CI 产物分发。
  需要跨机器分发的 release 不要开。
- **热循环自成一个 crate 时，关掉 LTO**：跨 crate 内联买不到可观收益，
  而每次改完重编译快 4–9×（实测 4.1s → 1.1s；PyO3 crate 3.5s → 0.37s，
  运行时差异在噪声以内）。迭代期的最优配置 ≠ 发布期的最优配置。
- **共享 `CARGO_TARGET_DIR`**：同一项目的所有移植 crate 复用一个 target
  目录，依赖只编译一次。
- macOS 上构建供宿主加载的扩展/动态库，需要
  `-C link-arg=-undefined -C link-arg=dynamic_lookup`（符号在加载期由宿主解析）。

## 2. 热路径写法：参考移植展示的标准动作

fast-anything 的参考移植（`examples/fuzzy-dedupe-go/reference/port.rs`，
模糊去重：归一化 + 全对 Levenshtein）把一批教科书级优化压进了 60 行：

- **缓冲区跨迭代复用**：每个线程只分配一个 DP 行向量，循环内 `row.clear()`
  后重写，而不是每对比较分配一次。
- **单行 DP**：编辑距离只保留一行（O(min(m,n)) 空间），并在计算前裁剪
  公共前缀与公共后缀。
- **廉价早退（early-out）剪枝**：先做 `abs_diff(len_a, len_b) <= max`
  的长度差预检——长度差超界的对根本不进 DP。
- **`with_capacity` 预分配**：输出按输入上界预估容量。
- **线程并行用标准库就够**：`std::thread::scope` +
  `available_parallelism()`，按 `i = t, t+threads, ...` 交错分片（`step_by`），
  各线程收集结果后合并 **`sort_unstable`** ——输出顺序确定，与单线程一致。
  线程数钳制到工作量（`min(threads, len)`）。
- **确定性优先于炫技**：结果必须可与原实现逐字节对比，所以合并后排序、
  不依赖线程完成顺序。

加上它给所有移植任务的通用要求（TASK.md 模板）：

- **借用而不是克隆**：输入尽量 `&str` / `&[T]`，消除无谓分配与 clone。
- **ASCII 快路径**：先 `is_ascii()`，命中就走字节级逻辑，否则退回
  `.chars()` / `encode_utf16()` 的正确语义路径。
- **"std only, unless a crate clearly pays off"**：默认只用标准库，
  引入依赖要有明确收益。

## 3. 数值与整数：正确性是性能的前提

这些规则出现在每个移植任务的 TASK.md 里——违反它们，再快也是错的：

- **保持浮点运算顺序**：重排浮点加法会改变结果；`verify` 按 1e-9 相对误差
  判定，重排很容易超差。
- **空迭代器 `.sum()` 陷阱**：Rust 里空 `f64` 迭代器求和得 `-0.0`
  （而 `-0.0 ≠ 0.0`，打印也不同）。浮点求和一律写
  `fold(0.0, |a, x| a + x)`。
- **`-0.0` 保号**：比较时 `x == y` 之后还要比对符号位。
- **溢出语义对齐源语言**：Go/Java/C#/C 的定宽整数回绕——原代码可能依赖
  回绕时，Rust 侧用 `wrapping_*`（debug 构建下直接 `+` 会 panic，
  这本身就是行为差异）。
- **移植最外层可移植循环**：让程序"一次跨越 FFI 边界，而不是百万次"
  （fast-anything 的 `covered_by` 概念——见 PORTING-TO-RUST.md §1）。

## 4. 测量方法学：min-of-N、时钟校准与 A/A 噪声带

fast-anything 的 `verify`（单次调用计时）与 `bench`（全程序计时）协议，
与本库 L5（`scripts/perf-compare.sh`、`docs/PROFILING.md`）互为印证和补充：

- **min-of-N**：在时间预算内重复整个用例集，取**最小**总耗时除以用例数
  作为单调用耗时（最少 3 轮，预算内最多 2000 轮）。最小值对抖动最稳健。
- **`black_box` 保住被测调用**：`std::hint::black_box(invoke(input))`，
  防止结果被优化掉。
- **时钟开销校准**：连读 10,000 次 `Instant::now()` 取平均，得到单次读钟
  成本（`clock_ns`）。粗时钟平台单次读数可能为 0（如 macOS 的部分时钟源），
  录制端"调用前后各读一次"的计时里天生包含两份读钟开销——
  微基准下不可忽略。
- **A/A 噪声对照**：每轮跑 original / original+A（A/A 对照）/ original+Rust，
  三轮轮转使热漂移/频率漂移均匀落在每一侧。判定时取各轮变化的
  四分位区间（Q1–Q3）：**只有 Rust 侧变化的中段一半完全越出 A/A 噪声带
  才判 faster/slower，否则判 Noise**——不报告噪声里的"加速"。
- **单函数加速 ≠ 全程序加速**（Amdahl）：Java 例子里函数级 11×、全程序
  只有 3×，差额被 JVM 启动吃掉。报告全程序数字时必须注明机器线程数
  （并行移植的加速比随核数缩放）。

## 5. 与本库工具链的衔接

| 场景 | 用哪个 |
|---|---|
| 写热路径前自查反模式 | L1/L2 门禁（`docs/PERF-LINT-GUIDE.md`） |
| 热路径布局（cache line / arena / 句柄） | L3 `perf-guard`、L4 `type-size-audit.sh` |
| 找热点、看火焰图、记账分配 | L5 `flamegraph.sh` / `alloc-probe` / `docs/PROFILING.md` |
| A/B 墙钟对比（协议与本文 §4 同族） | L5 `scripts/perf-compare.sh` |
| 把别的语言的热点函数搬进 Rust | `docs/PORTING-TO-RUST.md` |

## 6. 更新检查机制

本文档与 `docs/PORTING-TO-RUST.md` 共同 pin 在
`docs/upstream/fast-anything.toml`（上游 commit、tag、tracked 文件清单）。

```bash
bash scripts/check-upstream.sh            # 检查本地 ../fast-anything 检出与远端是否有漂移
bash scripts/check-upstream.sh --offline  # 只查本地检出，不访问网络
bash scripts/check-upstream.sh --bump     # 重新评审并刷新文档后，更新 pin
```

任何 tracked 文件在上游的变动都会触发"需要重新评审"的提示（退出码 1）；
评审并同步文档后用 `--bump` 落定新基线。建议每个季度或每次大版本升级
本库时跑一次。
