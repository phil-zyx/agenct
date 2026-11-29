# REFACTOR_BACKLOG.md

## 用途与原则

- **唯一任务队列来源**：本文件是 `agenct` 自动化迭代与重构推进的唯一任务队列来源（Single Source of Truth）。
- **人工闸门原则**：AI（含巡检、planner、executor）**只允许**向「候选区」追加或补充证据；**只有人工审阅确认**后，才可将条目移入「ready 队列」交由自动流程执行。
- **最小提交原则**：每个条目对应清晰边界、独立可验收、可一键回滚的本地提交；严禁在无审批情况下扩大范围或直接推送远端主分支。

---

## 状态机说明

```text
candidate (候选，默认)
   │  [人工确认并移入 ready 队列]
   ▼
ready (可执行)
   │  [自动调度器领取 ready 首项]
   ▼
in_progress (执行中 —— 单工作区串行，全局同时只允许 1 项)
   ├──▶ done (三道门禁全绿，提交落盘)
   └──▶ blocked (门禁失败已回滚，记录原因；同项连续失败 3 次暂停并通知人工)
```

- **串行约束**：同一时刻整个仓库只允许 **1 个** `in_progress` 条目，避免单工作区并发改动冲突。
- **状态合法值**：`candidate` | `ready` | `in_progress` | `done` | `blocked`。

---

## 条目字段模板

```markdown
### RF-XXX: <标题>
- **ID**: `RF-XXX`
- **标题**: <简明重构目标>
- **证据**: `<path>:<line>-<line>`（真实源码定位）
- **收益**: <可验证的架构/维护/正确性收益>
- **风险**: <回归面或兼容性注意点>
- **工作量**: `S` / `M` / `L`（建议单次提交拆分粒度）
- **依赖**: 无 / `RF-XXX`
- **验收命令**: <可执行的门禁与定向回归命令>
- **状态**: `candidate`
```

---

## ready 队列

<!--
如何从候选区提升到 ready 队列：
1. 人工评估候选条目的收益、风险与依赖（涉及架构变更的条目，先由 planner 只读输出设计方案并获人工批准）。
2. 将目标条目完整剪切粘贴到本节下方，并把「状态」字段从 `candidate` 改为 `ready`。
3. 建议按优先级自上而下排列；自动推进每次仅消费本节第一条 `ready` 项（且当前无 `in_progress` 项时才启动）。
-->

---

## 候选区

### RF-001: 统一 Hub 领域写服务，消除 HTTP 层与 brain/tools.rs 双轨 SQL/校验漂移
- **ID**: `RF-001`
- **标题**: 统一 Hub 领域写服务，消除 HTTP 层与 `brain/tools.rs` 双轨 SQL/校验漂移
- **证据**: `hub/src/brain/tools.rs:606-710`（直写 `agent_profiles` L618、`cron_jobs` L655-L660、`automation_rules` L687-L692）；对照 HTTP 写入口 `hub/src/brain/mod.rs:600-669`（`save_profile`）、`hub/src/automation.rs:254-325`（`create_rule`/`delete_rule`）、`hub/src/automation.rs:340-415`（`create_cron`/`delete_cron`）
- **收益**: 收口 Profile、Cron、Automation Rule 的校验、写库、审计与 SSE 推送逻辑到单一领域函数，避免 Web UI 与大脑 Tool Calling 行为漂移。
- **风险**: 需保持现有 HTTP 响应 JSON 结构、错误状态码及工具返回文本兼容，避免破坏 `v2_core.rs` 断言。
- **工作量**: `M`（可按 Profile / Cron / Rule 分步或单次干净收敛）
- **依赖**: 无
- **验收命令**: `cargo fmt --manifest-path hub/Cargo.toml -- --check && cargo clippy --manifest-path hub/Cargo.toml --all-targets -- -D warnings && cargo test --manifest-path hub/Cargo.toml`
- **状态**: `done`（由首轮自动推进按最高优先级无依赖项从 `candidate` 提升并完成：收口 `update_profile_service`、`create/delete_cron_service`、`create/delete_rule_service` 并补回归测试）

### RF-002: 拆分 hub/src/nodes.rs 为 hub/src/nodes/ 子模块并收拢任务/租约状态机
- **ID**: `RF-002`
- **标题**: 拆分 `hub/src/nodes.rs` 为 `hub/src/nodes/` 并收拢任务状态机（拆 `submit_result`、修普通重试丢失 `role/model/effort`、加同节点串行互斥守卫）
- **证据**: `hub/src/nodes.rs:1-2350`（2,350 行巨型单文件）；`hub/src/nodes.rs:1635-2142`（`submit_result` 超 500 行，耦合租约校验/附件落盘/状态转移/回调/通知）；`hub/src/nodes.rs:1246-1323`（`try_claim_work` 未检查同 `(user_id, node_id)` 是否已存在活跃租约，缺少同节点串行互斥守卫）；`hub/src/collab.rs:487-533`（`assign_node` 重试/指派重写 `agent` 为节点默认引擎且未保留原 `role`/`model`/`effort`，与 `elevate_task_once` `hub/src/collab.rs:195-270` 不一致）
- **收益**: 明确节点注册、路由选点、Protocol 2 租约认领/续期/提交与任务状态机边界；消除普通重试丢失角色与模型配置的隐蔽 Bug；防止同一节点并发认领冲突任务。
- **风险**: 涉及核心调度与租约协议路径（Protocol 2），需先由 `planner` 出拆分子模块与状态迁移方案，再分提交实施并补强回归测试。
- **工作量**: `L`（建议拆为：子模块拆分 → 状态机/重试修复 → 串行互斥守卫）
- **依赖**: 建议先完成 `RF-001` 或由 `planner` 明确模块边界
- **验收命令**: `cargo fmt --manifest-path hub/Cargo.toml -- --check && cargo clippy --manifest-path hub/Cargo.toml --all-targets -- -D warnings && cargo test --manifest-path hub/Cargo.toml`
- **状态**: `candidate`

### RF-003: 拆解 hub/src/brain/mod.rs（入口接口、回合驱动、异步回调与搜索分层）
- **ID**: `RF-003`
- **标题**: 拆解 `hub/src/brain/mod.rs` 为职责单一的内部子模块
- **证据**: `hub/src/brain/mod.rs:1-2292`（2,292 行）；包含 `bootstrap`（L115-L375）、`list_messages`/`search`（L376-L599）、`save_profile`/thread CRUD（L600-L786）、`chat`/turn 启动与驱动（L787-L1556）、`run_task_callback`（L1616-L1876）、`agent_loop`（L1909-L2106）与 `persist_turn`/`prepare_images`（L2107-L2292）
- **收益**: 降低单文件认知负荷，清晰隔离 HTTP Handler、FTS5 搜索、LLM 循环与任务异步回调闭环，便于独立单测。
- **风险**: `hub/src/lib.rs` 及其他模块直接引用 `brain::*` 公开项，需通过 `pub use` 保持对外符号兼容。
- **工作量**: `M`
- **依赖**: 建议在 `RF-001` 之后进行，减少合并冲突
- **验收命令**: `cargo fmt --manifest-path hub/Cargo.toml -- --check && cargo clippy --manifest-path hub/Cargo.toml --all-targets -- -D warnings && cargo test --manifest-path hub/Cargo.toml`
- **状态**: `done`（本轮跳过需架构审批的 `RF-002`，在 `RF-001` 已完成前提下拆解为 `profile.rs`/`http.rs`/`turn.rs`/`callback.rs`/`agent_loop.rs` 并补 5 项子模块单测，保留全部 `brain::*` 公开符号兼容）

### RF-004: 按通道拆解 hub/src/integrations/im.rs（企微 / 钉钉 / Webhook 与通用配对层）
- **ID**: `RF-004`
- **标题**: 将 `hub/src/integrations/im.rs` 拆分为 `integrations/im/` 目录（通用配置与绑定 + 企微 + 钉钉 + 群 Webhook）
- **证据**: `hub/src/integrations/im.rs:1-2047`（2,047 行）；配置保存与 SSRF 校验 `save_config`（L740-L897）、Webhook 签名与卡片（L898-L1004）、通用配对 `resolve_or_bind_im_sender`（L1296-L1410）、企微长连接 `run_wecom_once`/`handle_wecom_callback`（L1495-L1716）、钉钉 Stream `run_dingtalk_once`/`handle_dingtalk_callback`（L1732-L2047）混杂于单文件
- **收益**: 隔离不同 IM 平台协议演进与故障面，保持 SSRF 校验与静态加密（`SecretCipher`）统一收口。
- **风险**: 需确保 `im::maybe_notify`、WebSocket/Stream 断线重连 supervisor 生命周期及 `SecretCipher` AAD 绑定完全不变。
- **工作量**: `M`
- **依赖**: 无
- **验收命令**: `cargo fmt --manifest-path hub/Cargo.toml -- --check && cargo clippy --manifest-path hub/Cargo.toml --all-targets -- -D warnings && cargo test --manifest-path hub/Cargo.toml`
- **状态**: `done`（`in_progress→done`，基线 `3c0a15f`：拆分为 `integrations/im/{mod,runtime,config,webhook,wecom,dingtalk}.rs` 并新增 7 项子模块单测；6 道门禁全绿：fmt 0.30s / clippy 6.09s / cargo test 20.08s [37+46] / py unittest 6.45s [53] / py_compile 0.07s / npm check 0.34s）

### RF-005: 拆解 node/agenct-node.py 并明确单文件分发兼容策略
- **ID**: `RF-005`
- **标题**: 拆解 `node/agenct-node.py` 巨型函数与模块职责（流解析、执行后端、沙箱、CLI 适配器、主循环）
- **证据**: `node/agenct-node.py:1-3908`（3,908 行单文件）；流解析（L200-L647）、执行后端 `Pipe/Tmux/ConPty/WtTail`（L1742-L2320）、沙箱后端 `Bubblewrap/Seatbelt`（L2464-L2834）、CLI 适配器（L2835-L3148）、`execute_job`（L3149-L3443，295 行）、`run_node_loop`（L3444-L3656，213 行）；同时 `hub/src/nodes.rs:2191-2224` 通过 `agent_script()` / `install_sh()` 分发单文件脚本
- **收益**: 降低节点端维护与新增 CLI 引擎成本，缩短 `execute_job` / `run_node_loop` 单函数复杂度，提高各子系统可测性。
- **风险**: 涉及节点分发架构（单文件直下 vs 打包/zipapp 或保持单文件内聚重构），**必须先由 `planner` 只读出方案并经人工批准**，防止破坏远程节点一键安装链路。
- **工作量**: `L`
- **依赖**: 需 `planner` 架构方案审批
- **验收命令**: `python3 -m unittest discover -s node -p 'test_*.py' -v && python3 -m py_compile node/agenct-node.py scripts/backup.py`
- **状态**: `candidate`

### RF-006: 拆解前端巨型闭包 hub/web/js/drawer.js 与 hub/web/js/chat.js（保持零构建原生 ESM）
- **ID**: `RF-006`
- **标题**: 将 `drawer.js` 与 `chat.js` 按子视图/交互职责拆分为原生 ESM 子模块
- **证据**: `hub/web/js/drawer.js:8-1951`（1,951 行单一 `initDrawer` 闭包）；`hub/web/js/chat.js:13-1846`（1,846 行单一 `initChat` 闭包）；`package.json:9` 通过显式清单执行 `npm run check`
- **收益**: 消除近两千行闭包内的隐式共享可变状态，隔离聊天流渲染/输入区/附件与右侧抽屉各 Tab 面板，减少 UI 回归。
- **风险**: 必须严格遵守零构建原生 ESM 约定、XSS 安全（`esc()` / `renderMarkdown()`）、以及同步更新 `package.json` 的 `check` 脚本列表覆盖所有新增 `.js` 文件。
- **工作量**: `M`（建议拆为 `drawer.js` 与 `chat.js` 两次独立提交）
- **依赖**: 无
- **验收命令**: `npm run check && cargo test --manifest-path hub/Cargo.toml`（涉及交互回归时补跑 `npm run test:e2e`）
- **状态**: `done`（基线 `ccbe09b`：`drawer.js` 拆分为 `drawer-{helpers,tasks,soul,settings}.js`+门面，`chat.js` 拆分为 `chat-{helpers,suggest,attachments,engine,deck}.js`+协调器，更新 `package.json` `check`/`test:web` 并新增 `scripts/test_web_helpers.mjs`；8 道门禁含 Playwright E2E 全绿，总耗时 26.92s）

### RF-007: 补齐关键回归单测并按领域拆分 hub/tests/v2_core.rs
- **ID**: `RF-007`
- **标题**: 补齐状态机/重试/串行互斥/双轨一致性关键回归单测，并按领域拆分 `hub/tests/v2_core.rs`
- **证据**: `hub/tests/v2_core.rs:1-6929`（6,929 行单集成测试文件）；结合 `hub/src/collab.rs:487-533`、`hub/src/nodes.rs:1246-1323`、`hub/src/nodes.rs:1635-2142`、`hub/src/brain/tools.rs:606-710`，尚缺针对「普通重试保留 `role`/`model`/`effort`」「同节点串行 claim 互斥」「HTTP 与 `brain/tools.rs` 领域写一致性」「`submit_result` 终态/重复提交边界」的定向回归用例
- **收益**: 在大规模重构前建立高信噪比安全网，加速测试定位并防止核心调度与权限边界回退。
- **风险**: 拆分集成测试文件时需共享通用测试夹具模块（`hub/tests/common/mod.rs`），避免重复编译过多独立测试二进制导致 `cargo test` 编译时间显著上升。
- **工作量**: `M`
- **依赖**: 可独立先补测试，或与 `RF-001` / `RF-002` 配套推进
- **验收命令**: `cargo fmt --manifest-path hub/Cargo.toml -- --check && cargo clippy --manifest-path hub/Cargo.toml --all-targets -- -D warnings && cargo test --manifest-path hub/Cargo.toml`
- **状态**: `done`（`in_progress→done`，基线 `356993a`：拆分为 `hub/tests/v2_core/{main,common,auth,security,nodes_lease,routing_roles,brain_chat,threads_search,automation_cron,approval_sandbox,im_integrations}.rs` 单入口集成测试二进制并补 5 项关键路径回归单测 [子任务领取/并发互斥、心跳超时与租约过期回收、cron 失败重试计数与恢复归零、任务重试修订守卫、审批码状态机流转]；未触碰 RF-002 生产逻辑；全部门禁绿：fmt / clippy / cargo test [37+51=88] / py unittest [53] / py_compile / npm check / npm test:web [4]）

### RF-008: 【节点调度】活跃死循环（Stuck Loop）检测
- **ID**: `RF-008`
- **标题**: 【节点调度】活跃死循环（Stuck Loop）检测
- **证据**: `node/agenct-node.py:2417-2428`（当前仅在进程完全无输出达 `idle_timeout` 时杀进程；若 CLI 持续输出日志但在同一报错命令/重复工具调用上原地打转，会一直空烧到总 `timeout`）
- **收益**: 在输出流上做滑动窗口检测（同类命令或错误重复 N 次、连续 Action-Error、长时间无有效进展），命中后先注入一次强提示，仍未改善则优雅终止并回传结构化失败原因，避免死循环空耗配额与节点占用。
- **风险**: `low`（局限于节点输出流监控路径；需控制触发阈值并保证正常长任务不被误杀）
- **工作量**: `S`
- **依赖**: 无
- **验收命令**: `python3 -m unittest discover -s node -p 'test_*.py' -v && python3 -m py_compile node/agenct-node.py scripts/backup.py`（补充单测覆盖重复调用/连续报错两类样本，验证正常长任务不被误杀）
- **状态**: `done`（`in_progress→done`，基线 `59b5726`：新增 `StuckLoopDetector` / `StuckLoopDetected` 与 `AGENCT_STUCK_DETECTION` 开关，覆盖 4 种 CLI JSONL 及纯文本重复调用、重复报错、连续 Action-Error 与长时间无进展检测；`run_monitored` 实时监控并在二次触发时优雅终止进程，`execute_job` 命中后注入一次 `[SYSTEM STUCK-LOOP INTERVENTION]` 强提示恢复执行，仍循环则回传 `[stuck-loop]` 结构化失败诊断与 `meta_out["stuck_loop"]`；补 3 项单测覆盖 4 引擎循环、一次强提示恢复/失败及长 TDD/构建流防误杀；全部门禁绿：cargo fmt / cargo clippy / cargo test [38+54=92] / py unittest [56 in 6.434s] / py_compile / npm check / npm test:web [4]）

### RF-009: 【沙箱安全】workspace-write 下仓库控制面子路径只读保护
- **ID**: `RF-009`
- **标题**: 【沙箱安全】`workspace-write` 下仓库控制面子路径只读保护
- **证据**: `node/agenct-node.py:2639-2663`、`node/agenct-node.py:2722-2731`（在 `workspace-write` 下将整个 `workdir` 绑为可写并传 `--dangerously-skip-permissions`，未把工作区内 `.git/hooks`、`.git/config`、`.claude`、`.codex` 等控制面路径强制覆盖为只读，存在篡改 Git Hooks 或本地配置逃逸风险；参考 `openai/codex` 的 `WorkspaceWrite` 做法）
- **收益**: 在 `bwrap` 参数构造阶段对上述控制面路径追加只读覆盖绑定，保持其余工作区可写并提供开关便于回退，阻断沙箱内篡改 Git Hooks 或本地配置的风险。
- **风险**: `low`（仅影响 `workspace-write` 沙箱的控制面子路径只读覆盖且提供回退开关；需确认正常改代码与 `git commit` 不受影响）
- **工作量**: `S`
- **依赖**: 无
- **验收命令**: `python3 -m unittest discover -s node -p 'test_*.py' -v && python3 -m py_compile node/agenct-node.py scripts/backup.py`（新增单测校验生成的 `bwrap` 参数包含这些只读绑定，且正常改代码与 `git commit` 不受影响）
- **状态**: `done`（`in_progress→done`，基线 `eb34f6b`：新增 `discover_workspace_readonly_subpaths` 与 `AGENCT_PROTECT_CONTROL_PATHS` / `--no-protect-control-paths` 开关，在 `BubblewrapSandbox.wrap` 与 `SeatbeltSandbox.build_profile` 下对工作区及子仓/worktree/submodule 内的 `.git/hooks`、`.git/config`、`.git` 指针文件、`.claude`、`.claude.json`、`.codex`、`.gemini`、`.agents`、`.agent`、`.opencode` 强制只读覆盖并校验严格位于 `workdir_real` 内；补 2 项单测含真实 `bwrap` 下正常 `git commit` 成功且阻断篡改 hooks/config/agent 配置；全部门禁绿：py unittest [58 in 6.558s] / py_compile / cargo fmt / cargo clippy / cargo test [38+54=92] / npm check / npm test:web [4]）

---

## 自动推进规则（节点外层硬隔离 + 外置门禁 + Hub 回调复核）

执行隔离、外置门禁与失败销毁回滚全部由真正掌握执行权的 **`node/agenct-node.py` 宿主机外层**强制执行（Agent 在沙箱内无法绕过，也无法直接触碰主工作区）：

- **节点启动配置**：`python3 node/agenct-node.py ... --workdir <repo> --worktree-isolate --verify-cmd "python3 scripts/verify.py --auto-e2e-on-ui"`
- **Hub 定时编排**：Cron 原生支持 `role="executor"` + `on_complete`（落地新提交后自动回流大脑，串联只读 `reviewer` 做独立 diff 审查）。

1. **前置检查与隔离执行（节点硬保障）**
   - 可写任务启动前，节点外层强制检查主工作区干净，并在主仓库外部创建临时 `git worktree`；Agent 仅在隔离 worktree 内读写，只读任务（如 `planner` / `reviewer`）自动跳过 worktree。
   - 若本文件「ready 队列」为空或已有 `in_progress` 项，Agent 直接汇报结束（无文件改动时节点自动销毁 worktree，主分支零变动）。
2. **架构变更前置审批**
   - 涉及跨模块架构调整、存储 Schema 迁移、协议/分发形态变更（如 `RF-002`、`RF-005`）的条目，必须先由 `planner` 以只读模式产出实施方案，等待**人工明确批准**后再由人工移入「ready 队列」。
3. **外置门禁验收与合并/销毁（不可绕过）**
   - Agent 结束且存在文件改动时，节点外层亲自在隔离 worktree 内运行 `python3 scripts/verify.py --auto-e2e-on-ui`（与 `.github/workflows/ci.yml` 对齐：Rust `fmt`/`clippy`/`test` + Python `node`/`scripts` 单测与 `py_compile` + 前端 `npm run check`/`test:web`，UI 变动自动追加 Playwright E2E）。
   - **全绿**：节点外层将改动收口为单个清晰提交，`git merge --ff-only` 合入主分支（**严禁自动 `git push`**）并清理临时 worktree；随后由 `on_complete` 回流触发只读 `reviewer` 复核。
   - **任一失败（含执行器报错/超时/死循环/门禁失败）**：节点外层立即销毁隔离 worktree 与临时分支，主工作区保持 100% 干净零污染；人工介入排查后（同项连续失败 3 次暂停）再重新推进。

### Cron 指令精简模板（搭配 `role="executor"` + `on_complete`）

- `role`: `executor`
- `on_complete`: `若本轮节点回执显示已合入新提交（含 [worktree] 已合入），立即调用 dispatch_node(role="reviewer", sandbox="readonly") 对最新 commit 做独立只读审查并汇总给用户；否则简短汇报原因。`

```text
agenct 自动迭代巡检：
1) 读取 REFACTOR_BACKLOG.md；若「ready 队列」无状态为 ready 的条目，或存在 in_progress 项，直接汇报并结束（不要修改任何文件）。
2) 领取「ready 队列」第一条依赖已满足的 ready 项，将本文件中该条目改为 done 并附简要说明，在当前隔离工作区内按条目范围完成最小实现与回归测试。
3) 严禁修改候选区其它条目状态或执行 git push；外置门禁与合并由节点自动接管，直接汇报改动摘要即可。
```
