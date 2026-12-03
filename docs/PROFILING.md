# PROFILING — CPU 火焰图 / 堆剖析 / 分配记账

本仓库作为公用 Rust 程序优化工具仓库的三件剖析工具：CPU 火焰图（`scripts/flamegraph.sh`）、
分配记账（`crates/alloc-probe`，从 rtcl 生产实践抽取）、类型尺寸审计（`scripts/type-size-audit.sh`，
L4）。堆剖析走 jemalloc 管线（配方见 §2）。

## 1. CPU 火焰图

```bash
# 符号前置：release 去 strip
CARGO_PROFILE_RELEASE_STRIP=none cargo build --release

# 任意命令（示例：跑一个基准负载 8 秒）
bash scripts/flamegraph.sh -o profile-out/cpu -- ./target/release/myapp --bench
# 循环拉长采样窗口（gdb 通道需要）
bash scripts/flamegraph.sh -n 20 -o profile-out/cpu -- ./target/release/myapp -f work.tcl
```

三通道自适应：perf（最准）→ gdb SIGABRT 用户态采样（`perf_event_paranoid` 4 的
机器可用）→ 解锁指引。产物：`cpu_flame.svg` + `cpu_collapsed.txt`（可 diff 两个
版本的 collapsed 做回归对比）+ `cpu_perf.data`。

渲染器：装了 `inferno`（`cargo install inferno --locked`）直接出 svg；没装也会
产出 collapsed 栈（本身可读可 diff）。

## 2. 堆剖析（jemalloc 管线）

适合"内存涨了但不知道谁分配的"。宿主程序加可选 feature（以 rtcl 为例）：

```toml
# Cargo.toml
[features]
jemalloc = ["dep:tikv-jemallocator"]

[target.'cfg(all(target_os = "linux"))'.dependencies]
tikv-jemallocator = { version = "*", optional = true }
```

```rust
// jemalloc 以 --enable-prof 构建——运行期 MALLOC_CONF="prof:true,..." 出堆
// 快照，jeprof 折叠后接火焰图。默认（无 feature）构建零影响。
#[cfg(all(target_os = "linux", feature = "jemalloc"))]
#[global_allocator]
static GLOBAL: tikv_jemallocator::Jemalloc = tikv_jemallocator::Jemalloc;
```

```bash
CARGO_PROFILE_RELEASE_STRIP=none cargo build --release --features jemalloc
MALLOC_CONF="prof:true,lg_prof_interval=30,lg_prof_sample=17,prof_prefix=jeprof" \
    ./target/release/myapp --workload
jeprof --show-bytes ./target/release/myapp ./jeprof.*.heap --text | head -30   # 存活 TopN
jeprof --collapsed ./target/release/myapp ./jeprof.*.heap | inferno-flamegraph > heap_flame.svg
```

要点：`lg_prof_sample=17`（2^17 字节采样间隔，开销 ~1%）；`jeprof --focus=模块名`
滤掉分配器自身帧；对照快照用 `--base=jeprof.<early>.heap` 看**增量**。

## 3. 分配记账（alloc-probe）

回答"这段代码分配了多少、是什么形状"。三行接入：

```rust
#[global_allocator]
static GLOBAL: alloc_probe::CountingAlloc = alloc_probe::CountingAlloc;

// 进程任意处：
let before = alloc_probe::stats();
run_the_loop();
let delta = alloc_probe::stats().delta_since(&before);
println!("loop allocated {} bytes in {} allocs (live +{})",
         delta.alloc_bytes, delta.alloc_count, delta.live_bytes);
```

读数指南：

- `alloc_count` 巨大而 `alloc_bytes` 小 → 一堆小对象（`Box<T>` 散布——对应
  PERF004/PERF005 的整改面：Arena/内联）。
- `live_delta > 0` 循环结束后仍为正 → 泄漏或 Arena 只增不减（对照 PERF008）。
- `peak_bytes` 是进程峰值（不随 `reset_counts` 清零——它描述进程而非窗口；
  窗口内用 `delta_since`）。
- 尺寸桶直方图（<=16/32/48/64/128/256/>256）定位"每元素装箱"的典型形状
  （`Box<SmallType>` 的 <=48 桶尖峰）。
- 退出总账一行输出：`alloc_probe::print_stats_if_env("MYAPP_ALLOC_STATS")`
  （env 门控，release 常驻零成本）。

与 lint 的闭环：alloc-probe 的桶尖峰定位到"谁"，对应规则（PERF001/2/4/5/8/13）
给出"怎么改"，改完桶回落即验证。

## 4. 类型尺寸审计（L4）

`bash scripts/type-size-audit.sh`——nightly `-Zprint-type-sizes` Top-N 尺寸、
cache-line 计数与 padding 审计（结构体布局问题在分配之前解决）。
