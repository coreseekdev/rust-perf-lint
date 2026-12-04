# PORTING-TO-RUST — 把其他语言的热点函数移植到 Rust（摘自 fast-anything）

> **来源与致谢（Credit）**
>
> 本文档提炼自 **[EL4CTEO/fast-anything](https://github.com/EL4CTEO/fast-anything)**
> （License: MIT OR Apache-2.0，Copyright (c) 2026 EL4CTEO and contributors）。
> 核心思想来自它的口号：**"Don't rewrite it in Rust. Rewrite the 5% that's
> slow."** —— 不重写整个应用，只把被真实调用数据验证过的热点纯函数移植到
> Rust，逐步、可逆地换入。
> 摘录基线：`v1.5.1` @ commit `37d3e1692827eb116ac5af0013b2e36578bbf04a`
> （2026-12-04 提取，pin 见 `docs/upstream/fast-anything.toml`）。
>
> **更新检查**：`bash scripts/check-upstream.sh`（见 PERF-PLAYBOOK.md §6）。

fast-anything 的完整闭环是 **scan → port → verify → enable → bench**
（`skills/fast-anything/SKILL.md`）。本文抽取其中与工具无关、可手工执行的知识：
怎么挑函数、逐语言的语义陷阱、怎么证明移植等价、怎么安全换入。

---

## 1. 挑什么移植：候选筛选

- **只移热点**：函数占运行时长 < 2% 的不要动——移植它不可能产生可见差异
  （`hotspot.rs` 的 `WORTH_IT = 0.02`）。用真实工作负载（不是测试套件）
  做 profiling 来排序。
- **只移纯函数**。以下任一条即 blocker（`hotspot.rs` 的 `PASSED_ON`）：
  做 I/O、改变解释器状态、非确定性（随机/时间/时钟）、写全局/静态/实例/
  包级变量。**helper 会传染**：被调 helper 有 blocker，其调用者也无法整体
  移植——verify 只比对结果，跳过副作用的移植照样"通过"，所以必须人工排除。
- **优先移"最外层可移植调用者"**（`covered_by`）：如果外层调用者同样
  可移植且耗时可比，移植外层——每次调用省一次 宿主↔Rust 的 FFI 跨越。
  目标是"一次跨越边界，而不是百万次"。
- **本来就快的语言不值得移**：已经编译到原生码的（Zig/Nim/D/Crystal/V/
  Fortran/Haskell/OCaml）同循环移植 rarely wins——"verify 会告诉你"。
  GPU kernel、shell 函数同理不适用（`docs/LANGUAGES.md` 的 not-planned 表）。

## 2. 语义保真：逐语言陷阱对照表

移植的第一死因不是慢，而是**语义漂移**。以下是 fast-anything 各语言后端
写给移植者的规则（各 `src/*.rs` 的 `rules:` / TASK.md 模板），按主题归并：

### 2.1 整数宽度与溢出

| 源语言 | 语义 | Rust 侧 |
|---|---|---|
| Python | int 无界不溢出 | `i64` 通常够；录制的真实值更大时再上 `i128`/大数 |
| Ruby | Integer 无界；Integer/Float 要区分 | `i64` 通常够；保持整/浮区分，别一律 `f64` |
| Go | `int` = i64，**回绕** | 原代码可能依赖回绕 → `wrapping_*` |
| Java / Kotlin | `Int` = i32、`Long` = i64，**回绕** | 同上；Kotlin `T?` → `Option<T>` |
| C# | `int` = i32（默认 unchecked 回绕）、`long` = i64、`byte` = u8 | 同上 |
| C / C++ | `int` = i32、`long`/`long long`/`int64_t` = i64、`size_t` = u64；unsigned 回绕 | 同上 |
| JavaScript | number = f64；整数精确只到 2^53 | 默认 `f64`，确证小整数才用整型 |

### 2.2 字符串编码与索引（最高频 bug 源）

| 源语言 | 长度/索引单位 | Rust 侧 |
|---|---|---|
| Python / Ruby | Unicode **码位**（code point） | `.chars()`；确认 `is_ascii()` 后才允许走字节快路径 |
| JS/TS、Java、Kotlin、C#、PowerShell | **UTF-16 code unit**（`length`/`charAt`/`Length`/`s[i]`） | `s.encode_utf16()` 后再索引/计长；`is_ascii()` 快路径 |
| Go | `len(s)`、`s[i]` 是**字节**；`for _, r := range s`、`[]rune(s)` 是字符 | `as_bytes()` 或 `.chars()`，**原代码用哪种就匹配哪种** |
| PHP | `strlen`/`substr`/`$s[$i]` 是字节；`mb_*` 是字符 | 同上，匹配原代码 |
| C / C++ | `strlen`/`size()`/`s[i]` 是字节（`const char*` 按 UTF-8 到达） | `as_bytes()` |

### 2.3 算术与舍入

- Java/Kotlin 整数 `/`、`%` **向零截断**——与 Rust 一致，直接映射。
- Java `Math.round` 是 **half-up**（-1.5 → -1）：`(x + 0.5).floor()`。
- Kotlin `lowercase()` / `uppercase()` 与 locale 无关——Rust 的
  `to_lowercase()` 语义对齐，但不要引入 locale 相关 crate。
- 浮点三铁律（所有语言通用）：**保持运算顺序**；空迭代器求和用
  `fold(0.0, |a,x| a+x)`（`.sum()` 给 `-0.0`）；**-0.0 ≠ 0.0**，符号要保。
  详见 PERF-PLAYBOOK.md §3。

### 2.4 容器、错误与调用约定

- C 的 `const T* + length` 参数 → `Vec<T>`（**长度参数仍会单独到达**，
  别丢）；`const char*` → UTF-8 `String`。
- Ruby 的 Hash 键到达时是 `String`。
- Kotlin 扩展函数的 receiver = 第一个参数。
- PowerShell 的输出语义特殊：函数写进管道的就是返回值——零个是 `null`，
  一个是值本身，多个是数组；`, $array` 整体写一个值。比较运算符
  （`-eq`/`-lt`/`-like`/`-match`/`-replace`）**默认忽略大小写**，
  `-ceq` 等 `-c` 形式才区分。
- **错误对齐**：源语言 raise/throw 的地方，Rust 也要失败——
  `Err(message)`（PyO3 用 `PyValueError::new_err(...)` / `PyKeyError`；
  napi-rs 用 `Err(Error::from_reason(...))`）。录制用例里带 `raises`
  标记的用例专门验证这一点。
- **保留函数名与模块名**：换入/换出和问题定位都依赖名字一致。

## 3. 等价性验证协议（"Proof, not vibes"）

这是 fast-anything 最有价值的部分——一套可手工复现的移植验收协议
（`src/native.rs` 的 replay + `src/python/runner.py` 的派生用例）：

1. **录制真实调用**：用代表性工作负载跑真实应用，录制目标函数至多
   **500 条**真实调用（`{"args": [...], "result": ...}` 或 `raises`）。
   涉及敏感数据时改用合成/脱敏的工作负载录制。**录音文件是金标准，
   绝不手改。**
2. **留出集（held-out）**：每第 5 条调用对实现者不可见——移植不能靠
   特化"见过的输入"过关。
3. **派生边界用例**：录制结束时让**原函数**回答一批边界输入，答案作为
   金标准（按已见值的类型派生）：
   - int → `0, 1, -1`
   - float → `NaN, +∞, -∞, -0.0, 0.0, 1e308, 5e-324`（最小次正规数）
   - str → 中段/尾部/首部插入非 ASCII 字符、空串
   - bytes → 空、追加 `0x00`、`0xFF` 前缀
   - list/tuple → 空、首元素替换为边界值
   - **bigger**：把输入重复数倍（带上限），测规模行为
4. **浮点判定**：`|x−y| ≤ 1e-9 · max(|x|, |y|, 同数组最大绝对值)`；
   `NaN` 只匹配 `NaN`；`±∞` 精确相等；`-0.0 ≠ 0.0`（比完相等再比符号位）。
5. **回放架构**：移植产物是 `cdylib`，入口 `fa_call`（JSON 数组进，
   `{"ok": result}` / `{"error": msg}` 出）；`catch_unwind` 兜住 panic；
   **在子进程里回放**——崩溃的移植带不垮验证器，且回放不需要源语言运行时。
   NaN/∞ 走 JSON 时用标签 `{"$float": "NaN"|"Infinity"|"-Infinity"}` 传输。
6. **放行条件**：全部用例通过才允许启用；**单调用更慢的移植不启用**
   （verify 顺带做 min-of-N 单调用计时，见 PERF-PLAYBOOK.md §4）。

## 4. 桥接架构速查

| 宿主 | 桥 | 备注 |
|---|---|---|
| Python 3.10+ | PyO3 扩展模块 | 直接持有 Python 类型，转换最省 |
| JS / TS（node 22+, bun, deno） | napi-rs addon | 每次调用都跨越 JS↔Rust：转换要便宜，别克隆大输入 |
| Ruby / Java / Kotlin / Go / PHP / C# / R / PowerShell | **C 入口点**（Fiddle / FFM API / cgo / FFI 扩展 / P/Invoke / `.C()` / C# bridge） | 统一 `fa_call` JSON 协议 |
| C / C++ | C 入口点，typed | 可跳过 JSON 直传 C 值 |

工程约定：**生成的 glue 与可编辑文件分离**（`src/lib.rs` 是生成的
JSON↔C 胶水，`src/port.rs` 才是要写的移植体）；crate 独立成 workspace
成员（空 `[workspace]` 表）；`target-cpu=native` 仅限本机重建产物
（见 PERF-PLAYBOOK.md §1）。

## 5. 可逆性与运行纪律

- **不改原函数本体**：换入逻辑以 marker 注释块追加（如
  `>>> fast-anything: <id> >>>` / `<<< ... <<<`），`disable` 字节级还原；
  临时改动（录制用）走备份目录，进程被杀也能在下一次运行时恢复。
- **运行时 kill switch**：环境变量（`FAST_ANYTHING_DISABLE=1`）单次运行
  强制走原实现。任何移植系统都该有等价开关。
- **一次一个函数**：每个移植独立 verify/enable/disable——出了问题的回滚
  粒度是单个函数。
- **bench 报告要诚实**：全程序加速比必须带 A/A 噪声带判定与机器线程数
  （PERF-PLAYBOOK.md §4）；"函数级 11×、全程序 3×（JVM 启动）"是正常且
  应被说清的现象。

## 6. 手工移植清单（脱离 fast-anything 工具时使用）

1. 用 L5 工具（`flamegraph.sh` / `alloc-probe`）确认目标函数 ≥2% 且为纯函数。
2. 在真实工作负载下录制 ≥100 条真实调用（含结果/异常）。
3. 按 §2 对照表写 Rust；按 PERF-PLAYBOOK.md §2 写快；`cargo check` 过。
4. 过静态门禁：移植 crate 按 PERF-LINT-GUIDE.md §3.1 的 port 配方配置（tier 归 strict、`strict_excluded_lints` 豁免 flops 类 lint、Cargo.toml 粘贴 `config/port/lints.toml` 的 cast/float_cmp 四条 deny）；L2 的 `PERF020` 会直接拦住 §2.3 的浮点 `.sum()` 空迭代器 `-0.0` 陷阱。
5. 派生边界用例（§3.3），全部回放；浮点按 §3.4 判定。
6. min-of-N 单调用计时，更慢就不启用。
7. 用 marker 块换入 + kill switch；A/A 对照 bench 后出报告。
