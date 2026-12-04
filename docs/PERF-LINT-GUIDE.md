# rtcl 高性能 Rust Lint 机制与工程规范

本文档定义 `rtcl` 的高性能 Rust 静态约束体系，目标是在编译期与门禁期拦截低内存效率的数据结构与反模式（例如 `Rc<str>`、`Rc<Vec<T>>`、`Rc<RefCell<T>>`、散落堆对象集合、小对象堆化、`Box::leak` 永不释放、默认 SipHash、热结构体未按 Cache Line 对齐等）。

---

## 1. Crate 分级

| 级别 | 涵盖 Crate | 规则要求 |
|---|---|---|
| **Strict（严格）** | `rtcl-vm`, `rtcl-ir`, `rtcl-parser`, `rtcl-core`, `rtcl-regexp-spencer`, `rtcl-unicode`, `rtcl-native`, `perf-guard` | 全部 L1/L2/L3 规则生效；默认禁止 `Rc`/`Arc`/`RefCell`/`std::collections::{HashMap,HashSet,LinkedList}`/`Box::leak`/`std::env::var`，例外必须显式 `#[expect(..., reason = "...")]` |
| **Relaxed（宽松）** | `rtcl-cli`, `rtcl-expect`, `rtcl-data`, `rtcl-wasm`, `rtcl-jit`, `rtcl-towasm`, `rtcl-tk-*` | 仍禁 `clippy::perf`、`Box::leak`/`Vec::leak`/`String::leak`、`LinkedList`、`Rc<str>`、`Rc<Vec<T>>`、`Box<Vec<T>>`；放行边界层 `std::env::var` 与非热路径 `HashMap`/`Rc`/`Arc` |

---

## 2. 四层防线总览

### L1：原生 Clippy（`Cargo.toml` `[workspace.lints.clippy]` + `tools/perf-lint/config/{strict,relaxed}/clippy.toml`）
- **一刀切禁 `Rc`/`Arc`/`RefCell`/`SipHash`/`LinkedList`**（方案 2）：从 `rustc` 类型解析层封死，即使经过 `type Alias = Rc<str>` 或跨模块重导出也无法逃逸。合法的只读大对象共享（如 `Rc<ByteCode>`、`Rc<BigInt>`）必须写明：
  ```rust
  #[expect(clippy::disallowed_types, reason = "shared read-only compiled bytecode unit")]
  ```
- **禁用永久泄漏、逐行堆分配与热路径环境/日志探测**：`Box::leak`、`Vec::leak`、`String::leak`、`core::mem::forget`、`std::env::var`、`std::env::var_os`、`std::io::BufRead::lines`、`std::dbg`、`std::eprintln`、`std::eprint`。
- **值传递/克隆/字符串/集合细粒度 perf lint**：`result_large_err`（`large-error-threshold = 64`，避免热路径 `Ok` 返回搬运巨大 `Err`）、`assigning_clones`（强制 `clone_from` 复用堆容量）、`cloned_ref_to_slice_refs`、`format_push_string`（禁 `push_str(&format!(...))`）、`string_add`、`string_add_assign`、`redundant_clone`、`inefficient_to_string`、`manual_string_new`、`trivially_copy_pass_by_ref`（≤ 16B `Copy` 按值走寄存器）、`needless_pass_by_value`、`unnecessary_box_returns`、`collection_is_never_read`、`zero_sized_map_values`（禁 `Map<K, ()>`）、`mutex_atomic`、`mutex_integer`、`significant_drop_tightening`、`large_include_file`、`suboptimal_flops`、`vec_box`。
- **紧缩布局阈值**：
  - `avoid-breaking-exported-api = false`（对 `pub` 项同样生效）
  - `enum-variant-size-threshold = 64`（1 条 Cache Line）
  - `large-error-threshold = 64`（`Result<T, E>` 的 `Err` 上限 1 条 Cache Line）
  - `pass-by-value-size-limit = 64`
  - `trivial-copy-size-limit = 16`（`u32`/`u64`/`SymId`/`Handle`/`Value` 直接按值传参）
  - `too-large-for-stack = 128`（小对象必须在栈上，`boxed_local`/`useless_vec` 拦截无谓堆化）
  - `vec-box-size-threshold = 512`（拦截 `Vec<Box<T>>`）
- **防 AI 静默绕过**：启用 `clippy::allow_attributes = "deny"` 与 `clippy::allow_attributes_without_reason = "deny"`，强制使用带 `reason` 的 `#[expect(...)]`。

### L2：定制 AST 静态检查器（`tools/perf-lint`，基于 `syn`）
Clippy 的 `disallowed-types` 无法匹配泛型实参，也无法感知项目级 Cache Line 标签；`perf-lint` 补齐语义级检查：

| 规则 | 拦截模式 | 正确替代 |
|---|---|---|
| `PERF001` | **堆字符串等价类**：`{Rc,Arc,Box} × {str,String}` 全部六个组合共用同一规则号（`Rc<str>`, `Arc<str>`, `Rc<String>`, `Arc<String>`, `Box<str>`, `Box<String>`；不分 tier） | `perf_guard::StringArena` + 4B `SymId` 或 `&str` |
| `PERF002` | `Rc<Vec<T>>`, `Arc<Vec<T>>`, `Box<Vec<T>>`, `Rc<Box<T>>` | `Rc<[T]>`, `Box<[T]>`, `Vec<T>`, 或 Arena `(off, len)` |
| `PERF003` | `Rc<RefCell<T>>`, `Arc<Mutex<T>>`, `Arc<RwLock<T>>`（Strict） | 拆分所有权字段，或 `PoolArena<T>` + 4B `Handle<T>` |
| `PERF004` | `Vec<Box<T>>`, `Vec<Rc<T>>`, `SmallVec<[Box<T>; N]>`, `*Map<_, Box<V>>`, `*Map<_, Rc<V>>`（排除 `dyn Trait`） | **Arena / 内存池**：`DenseArena<T>` / `PoolArena<T>` + 4B `Handle<T>` |
| `PERF005` | `Box<u64>`, `Box<Option<SymId>>`, `Box<(u32,u32)>`, `Box::new(literal)` | **小对象栈上存储**：直接值语义或内联字段（≤ 64B） |
| `PERF006` | `*Map<String, _>`, `*Set<String>`（Strict） | 驻留进 `StringArena`，用 4B `SymId` 作键 |
| `PERF007` | `std::collections::{HashMap, HashSet, LinkedList}` | `FxHashMap` / `hashbrown` / `Vec` / `VecDeque` |
| `PERF008` | `Box::leak`, `Vec::leak`, `String::leak`, `.leak()`, `mem::forget` | 绑定到 `Interp` 生命周期的 Arena，随 `Drop` 释放 |
| `PERF009` | 函数签名中的 `&Rc<T>`, `&Arc<T>`, `&Box<T>`, `&String`, `&Vec<T>` | 改为 `&T` / `&str` / `&[T]` |
| `PERF010` | 标注 `/// @hot-layout` 或 `/// @cache-line` 的类型未满足 64B Cache Line 对齐（或子行整除对齐 + 编译期断言 / `@cache-line-exempt(...)`） | `#[repr(C, align(64))]` + `assert_cache_line_aligned!` 或子行 `assert_cache_line_packed!` |
| `PERF011` | 裸 `#[allow(clippy::...)]` 绕过性能/禁用 lint | 改用 `#[expect(..., reason = "...")]` |
| `PERF012` | 循环内重复编译正则（`Regex::new`）、循环内无缓冲 `println!`/`eprintln!` 反复加锁、Strict 热循环内 `format!`（自动放行 `Err(...)` 与 `#[cold]`） | 提升正则编译到循环外 / `OnceLock`；循环外 `BufWriter::new(stdout().lock())`；复用 `String` 缓冲 + `buf.clear(); write!(buf, ...)` |
| `PERF013` | `map.get(&k.to_string())` / `contains_key(&format!(...))` / `remove(&k.to_owned())` 仅为查表做一次性堆分配 | 直接传 `&str`（`Borrow<str>`），或走 `perf_guard::StringArena::lookup(&str) -> Option<SymId>` |
| `PERF014` | `vec.remove(0)` 头部 O(N) 搬移（循环内退化为 O(N²)） | 改用 `VecDeque::pop_front()`、无序时 `swap_remove(0)` 或反转后 `pop()` |
| `PERF015` | `sort_by_key` / `sort_unstable_by_key` 闭包内 `.to_string()`/`.clone()`/`format!`（O(N log N) 次分配） | 改用 `sort_by_cached_key`（O(N)）或零分配 `sort_unstable_by` |
| `PERF016` | `.chars().collect::<Vec<char>>()`（4× UTF-8 堆膨胀）与循环内 `.chars().nth(...)`（O(N²) 重复扫描） | 直接流式迭代 `.bytes()` / `.chars()` / `.char_indices()` |
| `PERF017` | `.to_lowercase() == ...` / `.to_ascii_uppercase() != ...` 仅为比较做堆分配 | 改用零分配 `.eq_ignore_ascii_case(...)` 或预归一化一次 |
| `PERF018` | 超过 25 行的大函数标注 `#[inline(always)]`（撑大 i-cache 与 wasm 576KiB shadow stack） | 改用 `#[inline]` 或把慢路径拆为 `#[cold] #[inline(never)]` |
| `PERF019` | `type` 别名解析到堆字符串等价类（含别名链），文件内所有模块（含 `#[cfg(test)]`）的别名与 `use ... as` 重命名导入均会被展开回原类型后再匹配 | 别名不是豁免手段：直接按 `PERF001` 建议整改 |
| `PERF020` | 浮点 `.sum()` 空迭代器陷阱：`.sum::<f32|f64>()`（turbofish 形态）与 `let x: f32\|f64 = ….sum();`（类型标注形态）——std 的浮点 `Sum` 以 `-0.0` 为幺元，空迭代器求和得 `-0.0`，打印为 `-0` 且过不了符号敏感比较（移植保真陷阱，见 [PORTING-TO-RUST.md](PORTING-TO-RUST.md) §2.3；无类型标注也无 turbofish 的裸 `.sum()` 无法从语法判型，不在覆盖范围） | 改用 `.fold(0.0, \|a, x\| a + x)`，空输入即 `+0.0`（对齐 Python/JavaScript `sum` 语义） |

行内结构化豁免（仅在确有必要时使用，必须带非空 `reason`）：
```rust
// perf-lint:expect(PERF001, reason = "temporary compatibility bridge during oo refactor")
```
豁免会被**记账而非隐藏**：以 `<RULE>-SUPPRESSED` 伪条目出现在每份报告里，并进入 ratchet baseline——超过基线新增豁免同样使 gate 失败。

### L2b：架构级 lint（`ARCH001`–`ARCH012`，移植自 [deslop-please](https://github.com/deterministic-machines/deslop-please)，MIT 并追加扩展）

PERF001–PERF020 检查单文件内的数据形态；架构级 lint 在**整个 workspace 的模块图**上检查结构问题。提取器（`syn`，逐文件纯函数 `FileSummary`）→ 解析器（模块树 / 符号 / 导入 / 局部类型传播 / wrapper 检测 / 逃逸标记）→ 图（thing/use/Tarjan 环）→ 十二条规则。诊断走与 PERF 规则相同的 `perf-lint:expect(ARCH…, reason = "…")` 记账豁免、baseline 棘轮与 suppression index 机制。判定阈值遵循 Miller 1956：读者一次能记住 **7** 个东西（`HELD_IN_MIND`）。

| 规则 | 拦截模式 | 正确替代 |
|---|---|---|
| `ARCH001` | **同级模块互相引用成环**（`socket` 用 `kinds`，`kinds` 又用 `socket`），没有可读的顺序。跨 crate 与父/子引用不算；`impl` 写在哪个模块就计在哪个模块 | 决定谁在哪一层：把共享项下移一层，或拆分模块，使存在阅读顺序 |
| `ARCH002` | **things（类型/自由函数/常量）互相知道对方成环**，且环写在 >1 个模块，或成员 >7 个（单模块内 2 个成员的小环不报——那是一次能记住的量） | 拆掉一边：移动成员、反转依赖方向，或合并模块 |
| `ARCH003` | **字段泄漏**：外部代码在操作某类型的字段（写入、`&mut`、调用会深入的方法），而该类型本应守护字段（它有方法在用自己的字段、且至少有 1 个字段未暴露）。只拷贝值的读取（`let n = queue.limit`）与按值 getter 不算泄漏；经过 `&mut` 借出的 wrapper（如 `items_mut()`）会计入并点名（"through `RunQueue::items_mut`"） | 整体修复泄漏：给类型提供干活的方法，把字段藏在这个窄接口后面，不要一处一处补 |
| `ARCH004` | **浅模块**：crate 或含子模块的模块，对外展示 >7 个函数且隐藏的 ≤ 展示的。自由函数按它知道的类型归组（`fn f(s: &Store)` 计入 `Store` 的展示清单） | 让模块变深：把功能收进接口之内或拆分，使隐藏的多于展示的 |
| `ARCH005` | **宽目录**：一个目录下源文件 + 含源文件的子目录超过 15 个成员——清单靠搜索而不是靠读，文件想要按主题分目录。定位在该目录的 `mod.rs`/`lib.rs`/`main.rs` 或旁边的 `<dir>.rs` | 按文件的主题分命名子目录 |
| `ARCH006` | **长文件**：单文件超过 2000 行（空行注释都算，测试代码同样算）——文件里藏着想要独立成文件的部分 | 把内聚的小节抽成独立模块 |
| `ARCH007` | **测试用真实时钟**：`std::thread::{sleep, sleep_ms, park_timeout}`、`std::time::{Instant, SystemTime}::now`、`tokio::time::{sleep, sleep_until, interval, interval_at, Instant::now}`、`async_std::task::sleep`、`chrono::{Utc, Local}::now`——睡一会儿等事情发生，过得慢还 flaky；读时钟每次跑测的东西都不一样。豁免：`tokio::time::pause`/`advance` 或 `#[tokio::test(start_paused = true)]` 覆盖的范围、`sleep(0)`（只是让出）、benchmark；`tokio::time::timeout` 故意不报（它只是给等待设上限） | 测试在等什么就等什么（channel、join handle、barrier），或把时钟传进去让测试自己拨 |
| `ARCH008` | **过宽的 `pub`**（仅 binary crate）：整个 crate 没人用的 `pub` 项，或只有本模块子树在用的 `pub` 项。lib crate 不查——它的 `pub` 可能服务 linter 看不见的外部消费者。方法、字段、变体不查；`fn main` 豁免；类型的方法/变体被外部使用视为类型被外部使用 | 去掉 `pub`：Rust 项默认对所在模块及子代可见，已经覆盖所有使用点；没人用就顺手删掉 |
| `ARCH009` | **hub 模块**：模块的代码直接知道 >7 个外部模块。用自己的子树或祖先不算（子系统内部）；crate 根豁免（组合根，接线是它的工作） | 把使用归组到更窄的模块后面，或按各部分实际需要拆开 |
| `ARCH010` | **impl 碎片化**：类型的 inherent 方法写在它的 home 子树之外（总数 ≥2 且至少 1 个在外）。trait impl 与测试代码不算 | `impl` 块放回类型旁边，或把类型搬过去——散落的 impl 让人无法在一处读完类型的接口 |
| `ARCH011` | **层级违规**（需配置 opt-in）：下层模块引用上层模块。模块的层 = 它在层名单里的最外层祖先（crate 名也算）；同层与向下引用放行 | 把共享项下移、反转依赖方向，或重新归层 |
| `ARCH012` | **嵌套过深**：模块在 crate 下嵌套超过 4 层——读者得先把整条路径装进脑子，任何文件才有意义。只报每条过深链最深处的模块 | 拍平：合并近空的层级，或把叶子模块往上提 |

逐条开关（默认全开）：
```toml
[rules.arch]
module_cycle = true       # ARCH001
tangle = true             # ARCH002
field_leak = true         # ARCH003
shallow_module = true     # ARCH004
wide_directory = true     # ARCH005
long_file = true          # ARCH006
time_in_test = true       # ARCH007
unused_pub = true         # ARCH008
hub_module = true         # ARCH009
impl_fragmentation = true # ARCH010
layer_violation = true    # ARCH011（还需 layers 名单才激活）
deep_nesting = true       # ARCH012
# ARCH011 的分层名单，从高到低；空名单 = 该规则关闭
layers = ["app", "domain", "infra"]
```

实现要点（误报防线）：`pub` 字段与作用域内出现不可解析外部访问的字段标记为 `may_escape`（仍可被报泄漏，但不计为"守护住的字段"，全 `pub` 类型不会触发 ARCH003）；局部变量即使类型不可解析也会遮蔽模块级符号；`#[cfg(test)]` 与 `tests/` 目录不参与环与泄漏（`--include-tests` 除外）；ARCH007 的时钟调用按 import 解析到完整路径后查表（`use std::thread` 后写 `thread::sleep` 也命中），假时钟按声明范围豁免；ARCH008 只限 binary crate 以避开 lib 的不可见外部消费者。已知残留：宏展开内的引用不可见；不可解析的接收者方法调用按保守逃逸处理。

### L2.5：防糊弄门禁（gate 反规避设计）

目标是让"绕过校验"的收益归零。威胁模型与对应机制：

| 糊弄手法 | 机制 |
|---|---|
| 等价类内换型（`Rc<str>` → `Box<str>` 只消除引用计数，堆分配依旧） | 全类共用 `PERF001` 规则号，换型计数不变，永不显示为进展；且 `Box<str>` 在 relaxed tier 同样命中 |
| `type N = Box<str>` 别名隐藏 | 文件级别名预扫描 + 使用点展开（`PERF019` + `PERF001` 双重命中，含别名链与 `#[cfg(test)]` 内模块） |
| `use std::rc::Rc as Foo` 导入重命名 | `use` 树预扫描，按原始名归类、绑定名回填，使用点照常命中 |
| 喷 `perf-lint:expect(..., reason)` 豁免 | 豁免记账 + baseline 棘轮：新增豁免即回归；另有**豁免索引**（`perf-lint-suppressions.json`，`--suppressions`）：每条豁免登记 (file, rule, message, reason)，陈旧条目（底层违例已消失而注释残留——未满足的 `#[expect]` 语义）与未登记的新豁免都强制失败。`--write-suppressions` 生成/刷新 |
| 基线/索引改动本身就是一次策略放宽 | **严格单调下降自动放行**：`--policy-decrease OLD NEW` 判定新文件是否逐键不增——只还债（下降）静默放行并打印 note，任何回升/新负债仍要求 `--allow-policy-edit` |
| 新建/移动 crate 逃出 tier 覆盖 | scope integrity check：workspace 全部 members 必须归类到 strict/relaxed/excluded；tier 指向不存在的路径、一 crate 双 tier 均为配置错误（exit 2） |
| 改 `perf-lint.toml` 降 tier、重置 ratchet baseline | `perf-lint.sh --policy-guard`（默认开启）：策略文件相对 merge-base 有改动即失败，需 `--allow-policy-edit` 显式确认；新增策略文件不算 drift |
| 本地改弱 lint 工具（它是 submodule，gate 自己住在里面） | `perf-lint.sh` 启动即检查工具 checkout：dirty（`--allow-dirty-tool` 可越）或 HEAD 含 origin/main 之外的提交（`--allow-tool-bump` 可越）均失败；宿主可在 `[tool] pin = "<sha>"` 钉死工具版本 |
| 干脆不跑 gate | 文档级防线：CI 必须从**独立克隆**（非宿主内 submodule）调用本脚本运行 enforce——见下 |

**CI 部署建议（消除"既当运动员又当裁判"）**：gate 脚本与工具同库，攻击者理论上可整体替换。CI 应在独立目录维护一份受控的 rust-perf-lint 克隆（`git pull` 后按上面完整性检查运行）：

```bash
# 在受控目录（非宿主仓库内）执行：
bash /opt/rust-perf-lint/scripts/perf-lint.sh \
    --workspace "$CI_PROJECT_DIR" --mode enforce --tier all \
    --baseline "$CI_PROJECT_DIR/perf-lint-baseline.json"
```

**残留风险（已知、暂接受）**：跨文件的类型别名（工具是单文件 AST 分析）只在使用文件本文件内解析；newtype 包装（`struct W(Box<Node>)`）对 `PERF004` 仍有一跳逃逸空间；`#[path]` 从 tier 外引入文件不在扫描范围。这些出现在报告中的人工 review 环节兜底。

### L3：编译期布局断言与零泄漏 Arena（`crates/perf-guard`，`#![no_std]` + 零依赖）

1. **关键数据结构 Cache Line 对齐规则（64B）**：
   - **独立热结构体（≥ 64B，如 VM 热态、Arena 头、Freelist 头、CallFrame 块）**：
     加 `#[repr(C, align(64))]`（或用 `CacheLineAligned<T>` 包装）+ `assert_cache_line_aligned!(MyHotStruct, max_size = 128);`。
   - **密集子行对象（< 64B，如 `Value` = 8B、`OpCode` = 16B、`ValueInner` = 32B）**：
     不可强行 padding 到 64B（会浪费 2×–8× 内存），必须满足**整除 64B**（8 / 16 / 32B）以保证连续存储不跨行：
     - 严格对齐：`assert_cache_line_packed!(Value, exact_size = 8);`（同时校验 `align >= size`）
     - 已知过渡例外（如当前 `ValueInner` 32B 大小、8B 对齐）：
       `assert_cache_line_packed_relaxed!(ValueInner, exact_size = 32, min_align = 8, reason = "...");`
     - 文档标记：`/// @hot-layout` + `/// @cache-line-exempt(reason)`。
2. **小数据对象栈上存储**：
   - `assert_stack_object!(MySmallStruct);`（默认上限 `64B` = 1 Cache Line）。
   - 配合 Clippy `too-large-for-stack = 128` 与 `PERF005`，杜绝把标量/句柄/小结构 `Box::new` 到堆上。
3. **大量小对象统一用 Arena（内存池）**：
   - `DenseArena<T>`：只追加连续池（AST/IR/常量块），4B `Handle<T>`（`Option<Handle<T>>` 同为 4B）。
   - `PoolArena<T>`：可回收空闲链表连续池（OO 对象/通道/动态实体），O(1) 分配与释放，零逐对象 `malloc`/`free`，随宿主 `Drop` 整体回收。
   - `StringArena`：单段连续 `Vec<u8>` + 8B `(off, len)` + 开放寻址 FxHash 表，返回 4B `SymId`——零 `Rc<str>`、零 `Box::leak`、零 `HashMap<u64, Vec<u32>>`。

---

## 3. 使用方式

```bash
# 1. 运行工具自身全套红绿验证（L1 正反夹具 + L2 全规则与 L2b 架构 lint 单测 + L3 布局与 Arena 单测）
bash judge/gates/perf-lint.sh --self-test

# 2. 审计模式（扫描现状并按规则/crate 汇总，退出码 0；适合重构期摸底）
bash judge/gates/perf-lint.sh --mode report --tier strict
bash judge/gates/perf-lint.sh --mode report --tier all --skip-clippy

# 3. 强门禁模式（任何违例直接失败）
bash judge/gates/perf-lint.sh --mode enforce --tier strict

# 4. 未来确立棘轮基线（仅在重构稳定后执行，禁止新增任何违例）
cargo run -p perf-lint -- --tier strict --write-baseline judge/gates/perf-lint-baseline.json
bash judge/gates/perf-lint.sh --mode enforce --tier strict --baseline judge/gates/perf-lint-baseline.json

# 5. 类型体积与 Padding 审计（依赖本机 nightly rustc -Zprint-type-sizes）
bash judge/gates/type-size-audit.sh rtcl-vm 30
```

### 3.1 字节保真移植（port）crate 配方

当一个 crate 的职责是**精确复现另一门语言的语义**（fast-anything 式移植：
Go/Java/C#/JS 函数搬进 Rust、按录制调用回放验证，见 [PORTING-TO-RUST.md](PORTING-TO-RUST.md)），通用性能纪律要加三条移植专用调整：

1. **tier 归类**：`perf-lint.toml [tiers]` 里照常归 `strict`（移植体就是热路径，全部 L1/L2 规则适用；`PERF020` 的浮点 `.sum()` 空迭代器 `-0.0` 陷阱即为此类 crate 设计）。
2. **豁免 flops 类 lint**（门禁 flag list 层面，tier 级 policy）：FMA 合并会重排浮点运算、改变结果，而移植必须保持源语言的运算顺序。在 `perf-lint.toml` 写明裁决理由：
   ```toml
   [clippy]
   # byte-fidelity ports: FMA contraction reassociates float ops and changes
   # results — ports keep the source's operation order (PORTING-TO-RUST §2.3)
   strict_excluded_lints = ["clippy::suboptimal_flops"]
   ```
   （若宿主机在 nightly 上还开了 nursery 的 `clippy::imprecise_flops`，同理一并豁免。）
3. **crate 级 `[lints.clippy]` 补强**：把 [`config/port/lints.toml`](../config/port/lints.toml) 粘贴进移植 crate 自己的 `Cargo.toml` —— `cast_possible_truncation` / `cast_possible_wrap` / `cast_sign_loss` / `float_cmp` 四条 deny（`as` 截断、回绕、符号翻转、浮点裸 `==` 是移植语义漂移的前四大来源），外加 `suboptimal_flops = allow` 覆盖 workspace 继承。合法点（哨兵判等、有意截断）用 `#[expect(..., reason = "...")]` 留存审计。

---

## 4. 静态 Lint 之外的高性能 Rust 实践清单（架构 / 剖析期）

以下实践依赖运行期画像或编译器优化判断，无法无误报静态封死，应在 code review 与性能调优时配合落实（另见姊妹篇 [PERF-PLAYBOOK.md](PERF-PLAYBOOK.md)：摘自 fast-anything 的热路径写法与测量方法学，以及 [PORTING-TO-RUST.md](PORTING-TO-RUST.md)：把其他语言热点函数搬进 Rust 的语义陷阱表与验证协议）：

1. **迭代器与边界检查消除**：优先使用迭代器与 `slice::chunks_exact`（而非 `chunks`），循环前先将 `Vec` 切片化（`let s = &v[..n]`）或在循环外加 `assert!(idx < s.len())` 帮 LLVM 消除每次边界检查；自定义迭代器务必实现 `size_hint` / `ExactSizeIterator`。
2. **缓冲复用与容量预留**：循环前预分配 `Vec::with_capacity` / `String::with_capacity`，复用已有集合时优先 `dst.clone_from(&src)` 与 `.clear()`；函数优先收 `&mut Vec<T>` 填充或返回 `impl Iterator` 而非每层新分配 `Vec`。
3. **热/冷路径分离（Outlining）**：将错误处理、罕见回退分支抽离为 `#[cold] #[inline(never)]` 函数，避免撑大热循环指令缓存（i-cache）与挤占寄存器。
4. **排序与 I/O**：不要求稳定性时优先 `sort_unstable` / `sort_unstable_by`（免辅助堆缓冲）；大批量文件/网络读写必包 `BufReader` / `BufWriter` 并显式 `flush()`；纯 ASCII/二进制按行读用 `BufRead::read_until` 跳过 UTF-8 校验。
5. **分配器与编译配置**：对外发布的 Release 保持 `lto = true` + `codegen-units = 1` + `panic = "abort"`；但**迭代调优期**的独立热点 crate 反过来（`opt-level = 3` + `lto = false`，重编译快 4–9×），以及 `target-cpu=native` 仅限本机重建、不外发的产物——两阶段配置分离的依据见 [PERF-PLAYBOOK.md](PERF-PLAYBOOK.md) §1。用分配计数探针 / DHAT / `judge/gates/type-size-audit.sh` 周期性核验热点分配与结构体体积。

---

## 5. 后续演进（TBD，暂不落地）

- **Dylint（`rustc_middle::ty::Ty` 编译器插件自定义 Lint）— TBD**：
  - **暂缓原因**：Dylint 强绑定特定 `nightly` 工具链版本，每次升级 Rust 工具链都需重编动态库，维护成本高；且当前 L1（`disallowed-types` 一刀切封禁 `Rc`/`Arc`/`RefCell`/`SipHash`）+ L2（`syn` AST `PERF001`–`PERF020`）+ L2b（模块图架构 lint `ARCH001`–`ARCH012`）+ L3（编译期布局断言）在 stable 上已覆盖绝大部分场景。
  - **未来解锁能力**：若后续需要按真实编译期 `size_of::<T>()` 拦截任意自定义小结构体的 `Box<SmallStruct>`，或按 trait 自动约束所有实现满足 `align_of::<T>() >= 64`，再引入 Dylint 作为 L2-B 补强层。
- **L4 运行期分配预算门禁（Allocation Budget Gate）— TBD**：
  - 将 `specs/PERFARCH-2026-12.md` 的 `#[global_allocator]` 计数探针固化到 `judge/gates/`，对 `expr100k`、`ensloop`、`list160k_int`、`oo1000` 等核心负载设 `allocs/op` 红线，在 OO 与值表示重构收敛后确立基线。
- **perf-compare.sh A/A 噪声带判定（Noise-Band Verdict）— TBD**：
  - 现脚本已做交错 A/B 与 min-of-N；fast-anything `bench.rs` 更进一步加了 **A/A 对照组**（original vs original 轮转，漂移均匀落两侧）与**四分位噪声带 verdict**：仅当变化的中段四分位区间（Q1–Q3）完全越出 A/A 噪声带才判 faster/slower，否则判 `Noise`（见 [PERF-PLAYBOOK.md](PERF-PLAYBOOK.md) §4）。可演进为 `--aa` 控制组 + 报告输出 verdict 字段，避免把噪声报成加速。

