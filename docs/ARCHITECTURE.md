# Agenct 目标架构规格（Goal-Driven Harness Architecture）

> 本文件是 **Agenct** 面向「个人 + 群体」自主交付平台的唯一长期架构准绳。所有模块演进、协议升级与减法重构均以本文档为准。

---

## 1. 核心目标与第一性原理

- **北极星目标**：打造一个以 **「最小化人工介入（Human Touchpoints per Delivered Goal）」** 为核心指标的 Goal 驱动型自主交付 Harness。给它一个目标（`Goal`），系统自主完成「取信源 → 派活（机器执行者或真人同事）→ 客观门禁 + 独立/找人验收 → 在同一持久化产物上自我迭代」，人只在**高风险拍板**与**最终验收交付**时出现 1～2 次。
- **核心架构哲学：固化「底线与真相」，放开「路径与方法」**
  - **放开策略路径（How）**：不在代码里写死线性 SOP（例如强行规定必须走「调研 → 规划 → 执行 → 验收」5 步）；大脑根据当前结构化事实自由决定先查还是先做、并行还是串行、派机器还是问同事、迭代几轮。常见工程套路仅作为可选软规范（Playbook / Skill）。
  - **写死系统底座（Invariants & Truth）**：原子能力、强类型结构化回执、安全与预算护栏、控制面完成判据，100% 由确定性代码守住，大模型不可绕过、不可篡改。

---

## 2. 极简 4 状态 Goal 内核（取代固化流程机）

任意 Goal（代码研发、Bug 急救、竞品调研、跨人协作、定时巡检）共用同一套 4 状态内核：

```text
active   ──▶ 大脑读取「目标 + 完成判据 + 结构化事实 + 剩余预算」，自主调用原子能力推进
waiting  ──▶ 挂起等待异步回流（机器执行 / 同事协办或验收 / 高危人工审批），结果到达自动唤醒
blocked  ──▶ 触发硬熔断（env/auth/sandbox 故障、预算耗尽、歧义待裁决），保产物并如实报人
done     ──▶ 仅当控制面校验满足「完成判据」的硬证据时放行（或 canceled）
```

### 底座写死的 4 根硬支柱

1. **正交原子能力（Primitives，不绑定顺序）**
   - **取信源**：读代码/日志、查 GitLab、受 SSRF 保护的联网检索与文档抓取、向同事发轻量信息询问单；
   - **做产出**：在持久隔离分支/沙箱里执行修改或实验；
   - **做校验**：跑项目客观硬门禁、唤起独立只读评审、或发结构化验收卡请指定人拍板；
   - **触达人**：静默推进，仅在「高危拍板 / 失败阻塞 / 最终可验收」三类节点通知。
2. **强类型结构化事实层（Truth / Structured Receipt）**
   - 状态机、故障分流、前端卡片与最终交付摘要**100% 直读代码生成的结构化 JSON**，彻底消灭“截断散文 + 大模型当传声筒猜结果”。
3. **硬护栏（Policy & Guardrails）**
   - **风险分级自治**：Tier 0（调研/巡检/有完备校验的局部改动，0 介入）；Tier 1（常规研发，隔离分支跑完等 1 次合入拍板）；Tier 2（Schema/协议/安全边界/push/上线/对外发言，必停人工确认）。
   - **故障精准分流**：严格区分 `env / auth / sandbox` 与 `code_verify / review_rejected`——环境、鉴权、沙箱故障 1 秒熔断直报真因，**严禁消耗预算让 AI 盲目自修**。
   - **成果保护红线**：可写代码任务一律绑定持久隔离分支（`agenct/<id>`），微步落 checkpoint；无论成功或失败均**保留分支**（永不静默 `branch -D` 销毁心血，主分支永不被污染）。
   - **预算上限**：每个 Goal 强制绑定最大迭代轮数 / 工单数 / 时长，超限必停。
4. **控制面完成判据（Done Contract）**
   - Goal 想转入 `done`，由控制面核验硬证据（例如代码类须有门禁绿灯回执与独立评审裁决；调研类须附信源证据；协作类须有对方交付/验收记录）。

---

## 3. 个人 + 群体权限边界

- **个人私有域（严格隔离）**：个人对话流、个人长期记忆、个人电脑节点与本机凭据仅本人可控；同事不可越权操控他人节点。
- **群体共享域（可控协作）**：共享 `projects`（仓库路径、基线分支、客观门禁命令）、共享团队规范；跨人通过 `WorkOrder`（信息询问 / 协办）与 `Review`（结构化验收卡，一键通过或打回附意见）异步协作，回流结果自动唤醒发起者的 Goal。

---

## 4. 强类型执行回执契约（Protocol 2 Structured Receipt）

节点在 `POST /node/v1/tasks/{id}/submit` 中除可读正文 `content` 外，附加不可由模型伪造的宿主机生成 `receipt` JSON：

```json
{
  "outcome": "ok | failed | blocked",
  "failure_kind": "none | env | auth | sandbox | code_verify | merge_conflict | timeout | stuck | agent",
  "repo": "agenct",
  "repo_path": "/abs/path/to/repo",
  "base_branch": "master",
  "base_commit": "6649bd5",
  "branch": "agenct/tsk_xxx",
  "branch_kept": true,
  "merged": false,
  "head_commit": "abc1234",
  "files_changed": ["hub/src/db.rs"],
  "diff_stat": "1 file changed, 20 insertions(+)",
  "gates": [
    {"name": "rust_fmt", "status": "pass", "secs": 0.5, "error": ""},
    {"name": "web_e2e", "status": "skip", "secs": 0.0, "error": "Playwright Chromium 未安装"}
  ],
  "verify_repair_attempts": 0,
  "summary": "外置门禁全绿，已保留分支 agenct/tsk_xxx"
}
```

---

## 5. 分阶段演进路线（单轨收敛，零双轨）

1. **阶段 1 · 控制面事实化 + 项目注册表 + 持久分支（当前阶段）**
   - `projects` 注册表（个人/群体共享项目：`repo_path`、`base_branch`、`verify_cmd`）；
   - Protocol 2 强类型 `receipt` JSON 贯通 Node → Hub SQLite → Callback → Web UI；
   - 持久分支保护（失败保留 checkpoint 分支，永不 `branch -D` 销毁代码）+ `failure_kind` 硬分流（`env/auth/sandbox` 禁自修）+ 节点启动体检；
   - `callback.rs` 头尾保留截断并直出结构化事实区块，彻底根治大模型瞎总结。
2. **阶段 2 · 极简 4 状态 `Goal` 内核（直接替换固化 `task_chains`）**
   - 用 `goals` + `goal_facts` 替换静态线性 `chains.rs`，事件驱动唤醒循环 + 风险分级 + 预算护栏 + 完成判据控制面校验。
3. **阶段 3 · 自主取信源 + 群体找人验收闭环**
   - 受 SSRF 保护的联网检索/抓取信源原语；`collab.rs` 升级接入 Goal 的信息询问与结构化验收卡（Web / 企微 / 钉钉回流唤醒自我迭代）；人工介入沉淀复盘规则。
4. **阶段 4 · Goal 结构化工作台 + 节点瘦身与 Cron 真实熔断**
   - 零构建 ESM 的 Goal 详情工作台（信源 / 门禁红绿灯 / Diff / 合入与打回迭代）；拆解瘦身 `node/agenct-node.py` 并修掉 `automation.rs` 假熔断。
