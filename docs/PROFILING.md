# PROFILING — CPU 火焰图 / 堆剖析 / 分配记账 / 墙钟对比

本仓库作为公用 Rust 程序优化工具仓库的四件剖析工具：CPU 火焰图（`scripts/flamegraph.sh`）、
分配记账（`crates/alloc-probe`，从 rtcl 生产实践抽取）、类型尺寸审计（`scripts/type-size-audit.sh`，
L4）、双二进制墙钟对比（`scripts/perf-compare.sh`，从 graphviz-rs 的 T9 官方协议泛化）。堆剖析
走 jemalloc 管线（配方见 §2）。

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

perf 通道旋钮：`PERF_CALL_GRAPH`（默认 `dwarf`——没有 call graph 折叠栈只剩单帧，
火焰图是平的；可选 `fp`/`lbr`/`none`）、`PERF_FREQ`（默认 997，审计口径的采样率）。
`-d secs` 用 `timeout` 给 perf 通道的采样窗口封顶（不自行终止的负载用）。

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

**读数红线——分配计数不是墙钟时间。** graphviz-rs 的 T10 波次是本仓库的判例：
落地 7 项整改后 block 总数 −34%（单文件 −40/−47/−23%），墙钟时间**纹丝不动**
（TOTAL ratio 0.79/0.78 → 0.77/0.78，噪声以内）。在 glibc tcache 地板之下，
block 计数不是墙钟的代理——"少分配"只在你证明了分配器本身是瓶颈（或目标是
峰值内存/字节数）时才值钱。任何分配形状的整改，先用 §5 的协议量一次墙钟再立项；
alloc-probe 的正确用法是定位"谁在分配"，墙钟归因交给采样器（§1）与 A/B 对比（§5）。

## 4. 类型尺寸审计（L4）

`bash scripts/type-size-audit.sh`——nightly `-Zprint-type-sizes` Top-N 尺寸、
cache-line 计数与 padding 审计（结构体布局问题在分配之前解决）。

## 5. 双二进制墙钟对比（perf-compare.sh）

回答"这版比那版快多少"（或"移植版比参照版慢多少"）。协议从 graphviz-rs 的
T9 官方门禁（cross-validate/perf_harness.sh，把 ratio 从 1.75 做到 0.74 的那套）
泛化而来，两边是任意命令模板：

```bash
bash scripts/perf-compare.sh \
  -a 'target/perf/dot -Tsvg -o /dev/null {file}' \
  -b 'cross-validate/ref-root/bin/dot -Tsvg -o /dev/null {file}' \
  --files cross-validate/corpus-perf/perf-*.gv \
  -r 5 -c 2,3 --ceiling 2.0
```

协议要点（都有血泪出处）：

- **A/B 交错计时**：每文件每边 1 次预热 + N 轮交错（a/b 交替跑），抵消
  thermal/频率漂移——powersave governor 下单文件 run-to-run 波动实测 ~40%，
  只有交错能把漂移变成两边共有的噪声。
- **MIN 是统计量**（MEDIAN 并报）：powersave 的首轮慢尾用 min 滤掉；
  验收口径只对 TOTAL（各文件 min 之和）谈 ~10%，不对单文件谈。
- **taskset 钉核**（`-c`，如 2,3）：两边跑同一组固定核，录进报告头。
- **追加式 TSV + MD 基线**（`-o` 目录下 COMPARE.tsv/COMPARE.md）：每次 run
  追加一个带机器头（CPU/内核/governor/日期）的日期节——历史即交付物，
  优化前后的基线序列是审计证据。
- **`--ceiling`**：TOTAL a/b 超限即 exit 1（graphviz-rs 的 ≤2× 门禁形状），
  可直接做 CI 门。

产物判读：per-file ratio 是归因入口（哪类负载慢），TOTAL 是门禁数字；
配合 §1 的火焰图定位到函数，配合 §3 的分配记账定位到形状。
