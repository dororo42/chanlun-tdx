# AGENTS.md

基于 YuYuKunKun/chanlun.py（MIT）缠论算法，移植为通达信（TDX）Rust 插件 DLL 的项目。

## 长期规则

- 语言使用 Rust（核心算法在 `src/chan.rs`，TDX FFI 在 `src/lib.rs`）。
- 算法口径以本地 `docs/semantics.md` 为准（该文档不入库）。算法改动前后都要重跑 `cargo test --test parity`：分型/笔/中枢/MACD 与 chan.py 逐项对齐，线段为结构不变量验证。
- 基本约定：不提交 `target/`、`tools/.venv/`、任何 `*.dll` 构建产物、任何凭证（`.env`、`ghp_*`、私钥）。
- commit message 用中文 + `M<编号>` 前缀（延续 M1…M14 风格），一条逻辑单元一次提交。
- 发布用的 DLL 由 GitHub Actions 构建（`push main` 出构建产物，`push v* 标签` 发布到 Releases）。本地构建只用于自测，不作为发布物。

## 不可破坏的约束（每一条都对应一次真实事故或已验证的缺陷）

- `PluginTCalcFuncInfo` 必须是 `#[repr(C, packed(1))]` 的「u16 mark + 函数指针」两字段，末项 mark=0 哨兵。非 packed 布局会让通达信读到 padding 后跳转非法地址、整进程退出（v0.1.x 事故）。
- `[profile.release]` 的 `panic = "unwind"` 与 `overflow-checks = true` 不可关闭：前者是 `catch_unwind` FFI 防护的前提，后者让整数溢出被接住并降级为全零，而不是静默回绕后输出错位标记。
- `.cargo/config.toml` 的 `+crt-static` 不可删除：否则 DLL 依赖 `VCRUNTIME140.dll`，没装 VC++ 运行库的机器上通达信加载失败（v0.2.1 及更早的发布物都有此问题）。
- 所有计算必须经 `run_calc` 入口：输入先过 `sanitize`（非法 bar 剔除，不是置 0），全程在 `catch_unwind` 内。不要新增裸的 `extern "C"` 计算导出。
- 改 mark 表（增删/换号）必须同步四处：`src/lib.rs` 的 `mark` / `FUNC_TABLE` / `FUNC_COUNT`、`formulas/*.txt`、README 函数表、`tools/precheck.py` 的期望集合。
- 公式里不要写 `NOT X` / `NOT(X)`（通达信报「操作数没有相应的操作符匹配」），取反一律写 `X=0`（precheck 第 7 项拦截）。

## 工作约定

- 开始任何任务前先跑质量门禁确认基线：
  `cargo fmt --check && cargo clippy --all-targets -- -D warnings && python tools/precheck.py && cargo test && cargo test --release -- --ignored`
- 修改前先读相关文件，不要凭猜测改代码；`src/chan.rs` 里每个函数注释都带 chan.py 原文行号，改前对照。
- `build_strokes` 依赖 `fxs` 按缠K序号**严格升序**（内部二分定位）。改动 `collect_fractals` 必须保持该不变量——违反后笔划分会出错且不报错。
- 动了 `src/` 之后，对 CI 产出的 DLL 跑 `python tools/smoke_dll.py <dll>`。这是真 DLL 层的验证（加载、读函数表、依赖检查），`cargo test` 覆盖不到。
- 调试临时文件（如 `tests/dbg.rs`）不入库，交付前清理；交付后本地 `cargo clean`。
- 不主动 commit/push；push 到 GitHub 需用户确认后再做，且 PAT 不落盘入库（只出现在临时 git 命令里）。
- `REPORT.md`、`PLAN.md`、`docs/` 与 `handoffs/` 为内部文档，不入库（见 `.gitignore`）；状态同步以本地会话为准。

## Current Handoff

- Latest: `handoffs/2026-12-12-1013-code-review-hardening-ci-cache/HANDOFF.md`（本地文件，不入库）
- Branch: main
- 无 skill 框架的 agent 接手：粘贴同目录的 `RESUME_PROMPT.md`

任何 agent 开始工作前，先读上面的 HANDOFF.md。这份指针由 agent-handoff 维护，手工交接时请同步更新。
